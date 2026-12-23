//! Integration tests for the agent-facing CLI surface. Each test scans a tiny
//! synthetic tree and asserts the JSON shape / exit code contract documented
//! in AGENTS.md.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn disky_bin() -> PathBuf {
    // Cargo builds the binary for integration tests and says where it is,
    // whatever the target-dir layout (the old `current_exe()` walk broke
    // when cargo moved test binaries under `build/<pkg>/<hash>/out/`).
    PathBuf::from(env!("CARGO_BIN_EXE_disky"))
}

static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn temp_dir() -> PathBuf {
    let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut d = std::env::temp_dir();
    d.push(format!("disky-it-{}-{}", std::process::id(), id));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn scan_tiny_tree() -> (PathBuf, PathBuf) {
    let dir = temp_dir();
    fs::create_dir_all(dir.join("sub/inner")).unwrap();
    fs::write(dir.join("a.log"), vec![0u8; 4096]).unwrap();
    fs::write(dir.join("b.txt"), vec![0u8; 1024]).unwrap();
    fs::write(dir.join("sub/c.png"), vec![0u8; 8192]).unwrap();
    let db = dir.join("snap.db");
    let out = Command::new(disky_bin())
        .args(["scan"])
        .arg(&dir)
        .args(["--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(out.status.success(), "scan failed: {:?}", out);
    (dir, db)
}

/// What `disky cleanup` must see before it calls a folder rebuilt (see
/// `src/rebuild.rs`): a lockfile and the package manager's own file for a
/// `node_modules`, `Cargo.toml` and cargo's marker for a `target`, pytest's
/// files for a `.pytest_cache`. Tests that are about links, running programs
/// or ignore files make their folders with this, so they stay candidates.
fn add_evidence(folder: &std::path::Path) {
    fs::create_dir_all(folder).unwrap();
    let project = folder.parent().unwrap();
    match folder.file_name().and_then(|n| n.to_str()) {
        Some("node_modules") => {
            fs::write(project.join("package.json"), "{}").unwrap();
            fs::write(project.join("package-lock.json"), "{}").unwrap();
            fs::write(folder.join(".package-lock.json"), "{}").unwrap();
        }
        Some("target") => {
            fs::write(project.join("Cargo.toml"), "[package]\n").unwrap();
            fs::write(folder.join(".rustc_info.json"), "{}").unwrap();
        }
        Some(".pytest_cache") => {
            fs::write(
                folder.join("CACHEDIR.TAG"),
                "Signature: 8a477f597d28d172789f06886806bc55",
            )
            .unwrap();
            fs::create_dir_all(folder.join("v/cache")).unwrap();
        }
        _ => {}
    }
}

/// [`add_evidence`] for every folder on the way to `path` that cleanup looks at.
fn add_evidence_on_the_way(path: &std::path::Path) {
    for ancestor in path.ancestors() {
        add_evidence_if_candidate(ancestor);
    }
}

fn add_evidence_if_candidate(folder: &std::path::Path) {
    if matches!(
        folder.file_name().and_then(|n| n.to_str()),
        Some("node_modules" | "target" | ".pytest_cache")
    ) {
        add_evidence(folder);
    }
}

fn run_json(args: &[&str]) -> Value {
    let out = Command::new(disky_bin()).args(args).output().unwrap();
    assert!(out.status.success(), "{:?} failed: {:?}", args, out);
    let body = String::from_utf8(out.stdout).unwrap();
    serde_json::from_str(body.trim()).expect("valid JSON")
}

#[test]
fn top_emits_versioned_envelope() {
    let (_dir, db) = scan_tiny_tree();
    let v = run_json(&[
        "top",
        "--snapshot",
        db.to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["kind"], "top");
    let records = v["records"].as_array().unwrap();
    assert!(!records.is_empty());
    let largest = &records[0];
    assert!(largest["size"].as_u64().unwrap() >= 8192);
    assert!(largest["path"].is_string());
}

#[test]
fn stats_reports_partial_flag() {
    let (_dir, db) = scan_tiny_tree();
    let v = run_json(&[
        "stats",
        "--snapshot",
        db.to_str().unwrap(),
        "--format",
        "json",
    ]);
    let r = &v["record"];
    assert_eq!(r["partial"], false);
    assert!(r["scan_root"].is_string(), "scan_root missing: {}", r);
    assert!(r["scanned_at"].is_string(), "scanned_at missing: {}", r);
    assert!(r["scan_duration_s"].is_i64() || r["scan_duration_s"].is_u64());
}

#[test]
fn missing_snapshot_exits_not_found() {
    let out = Command::new(disky_bin())
        .args(["stats", "--snapshot", "no-such-id-xyz", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4), "expected exit 4 not-found");
    let err = String::from_utf8(out.stderr).unwrap();
    let v: Value = serde_json::from_str(err.trim()).expect("RFC 9457 JSON on stderr");
    assert_eq!(v["status"], 4);
    assert_eq!(v["type"], "https://disky.dev/errors/not-found");
}

#[test]
fn schema_emits_descriptor() {
    let v = run_json(&["schema"]);
    assert_eq!(v["tool"], "disky");
    assert!(v["commands"].as_array().unwrap().len() >= 8);
    assert!(v["records"]["FileRow"].is_object());
}

#[test]
fn raw_query_runs() {
    let (_dir, db) = scan_tiny_tree();
    let v = run_json(&[
        "query",
        "SELECT COUNT(*) AS n FROM files",
        "--snapshot",
        db.to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_eq!(v["kind"], "query");
    let n = v["records"][0]["n"].as_u64().unwrap();
    assert!(n >= 4); // 3 files + at least 1 dir
}

#[test]
fn diff_classifies_added_removed_grew() {
    let dir = temp_dir();
    fs::write(dir.join("stay.bin"), vec![0u8; 4096]).unwrap();
    fs::write(dir.join("grew.bin"), vec![0u8; 1024]).unwrap();
    fs::write(dir.join("removed.bin"), vec![0u8; 2048]).unwrap();
    let snap_a = dir.join("a.db");
    let out = Command::new(disky_bin())
        .args(["scan"])
        .arg(&dir)
        .args(["--db"])
        .arg(&snap_a)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out);

    // Now mutate the tree.
    fs::remove_file(dir.join("removed.bin")).unwrap();
    fs::write(dir.join("grew.bin"), vec![0u8; 8192]).unwrap();
    fs::write(dir.join("added.bin"), vec![0u8; 512]).unwrap();
    let snap_b = dir.join("b.db");
    let out = Command::new(disky_bin())
        .args(["scan"])
        .arg(&dir)
        .args(["--db"])
        .arg(&snap_b)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out);

    let v = run_json(&[
        "diff",
        snap_a.to_str().unwrap(),
        snap_b.to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_eq!(v["kind"], "diff");
    let by_path: std::collections::HashMap<&str, &Value> = v["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["path"].as_str().unwrap(), r))
        .collect();
    let added = by_path
        .values()
        .find(|r| r["path"].as_str().unwrap().ends_with("/added.bin"))
        .expect("added.bin missing");
    assert_eq!(added["kind"], "added");
    let removed = by_path
        .values()
        .find(|r| r["path"].as_str().unwrap().ends_with("/removed.bin"))
        .expect("removed.bin missing");
    assert_eq!(removed["kind"], "removed");
    let grew = by_path
        .values()
        .find(|r| r["path"].as_str().unwrap().ends_with("/grew.bin"))
        .expect("grew.bin missing");
    assert_eq!(grew["kind"], "grew");
    assert!(grew["delta"].as_i64().unwrap() > 0);
}

#[test]
fn scan_emit_bundle_includes_top_and_stats() {
    let dir = temp_dir();
    fs::write(dir.join("big.bin"), vec![0u8; 16 * 1024]).unwrap();
    fs::write(dir.join("small.txt"), vec![0u8; 64]).unwrap();
    let db = dir.join("snap.db");
    let out = Command::new(disky_bin())
        .args(["scan"])
        .arg(&dir)
        .args(["--db"])
        .arg(&db)
        .args(["--emit-top", "5", "--emit-ext", "5", "--format", "json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out);
    let body = String::from_utf8(out.stdout).unwrap();
    let v: Value = serde_json::from_str(body.trim()).expect("scan_bundle JSON");
    assert_eq!(v["kind"], "scan_bundle");
    assert_eq!(v["complete"], true);
    assert!(v["stats"]["files"].as_u64().unwrap() >= 2);
    assert!(!v["top"].as_array().unwrap().is_empty());
    assert!(!v["ext"].as_array().unwrap().is_empty());
}

#[test]
fn cleanup_reversible_moves_to_trash() {
    let dir = temp_dir();
    fs::create_dir_all(dir.join("proj/node_modules")).unwrap();
    fs::write(dir.join("proj/node_modules/big.js"), vec![0u8; 1024]).unwrap();
    add_evidence(&dir.join("proj/node_modules"));
    let db = dir.join("snap.db");
    let out = Command::new(disky_bin())
        .args(["scan"])
        .arg(&dir)
        .args(["--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(out.status.success(), "scan: {:?}", out);

    let v = run_json(&[
        "cleanup",
        "--snapshot",
        db.to_str().unwrap(),
        "--apply",
        "--reversible",
        "--target",
        "node_modules",
        "--format",
        "json",
    ]);
    assert_eq!(v["applied"], true);
    let removed = v["removed"].as_array().unwrap();
    assert!(!removed.is_empty(), "removed empty: {}", v);
    let nm = dir.join("proj/node_modules");
    assert!(!nm.exists(), "node_modules should have been moved to trash");

    // Best-effort cleanup of the trash entry we just created so we don't
    // leak across test runs. Match prefix on basename + unix ts suffix.
    if let Some(home) = dirs::home_dir() {
        let trash = home.join(".Trash");
        if let Ok(entries) = fs::read_dir(&trash) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("node_modules-") {
                    let _ = fs::remove_dir_all(e.path());
                }
            }
        }
    }
}

#[test]
fn cleanup_dry_run_finds_nothing_in_clean_tree() {
    let (_dir, db) = scan_tiny_tree();
    let v = run_json(&[
        "cleanup",
        "--snapshot",
        db.to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_eq!(v["kind"], "cleanup");
    assert_eq!(v["applied"], false);
    assert!(v["records"].as_array().unwrap().is_empty());
    assert!(v["kept"].as_array().unwrap().is_empty());
    assert_eq!(v["total_bytes"], 0);
    assert!(v["summary"].as_array().unwrap().is_empty());
}

#[test]
fn cleanup_summarises_by_category() {
    let dir = temp_dir();
    fs::create_dir_all(dir.join("p1/node_modules")).unwrap();
    fs::create_dir_all(dir.join("p2/node_modules")).unwrap();
    fs::create_dir_all(dir.join("p1/target")).unwrap();
    fs::write(dir.join("p1/node_modules/a.js"), vec![0u8; 4096]).unwrap();
    fs::write(dir.join("p2/node_modules/b.js"), vec![0u8; 1024]).unwrap();
    fs::write(dir.join("p1/target/blob"), vec![0u8; 8192]).unwrap();
    for folder in ["p1/node_modules", "p2/node_modules", "p1/target"] {
        add_evidence(&dir.join(folder));
    }
    let db = dir.join("snap.db");
    let out = Command::new(disky_bin())
        .args(["scan"])
        .arg(&dir)
        .args(["--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out);

    let v = run_json(&[
        "cleanup",
        "--snapshot",
        db.to_str().unwrap(),
        "--format",
        "json",
    ]);
    let summary = v["summary"].as_array().unwrap();
    let by_cat: std::collections::HashMap<&str, &Value> = summary
        .iter()
        .map(|s| (s["category"].as_str().unwrap(), s))
        .collect();
    let nm = by_cat["node_modules"];
    assert_eq!(nm["paths"], 2);
    assert!(nm["bytes"].as_u64().unwrap() >= 5120);
    let tg = by_cat["target"];
    assert_eq!(tg["paths"], 1);
    assert!(v["total_bytes"].as_u64().unwrap() >= 13312);
}

/// `cleanup` stages its target list in a TEMP table. On a snapshot opened
/// read-only (mode 0444 here, standing in for another user's `sudo disky
/// scan`) that must still work: the preview is a read, not a write.
#[cfg(unix)]
#[test]
fn cleanup_preview_works_on_a_read_only_snapshot() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir();
    fs::create_dir_all(dir.join("p1/node_modules")).unwrap();
    fs::write(dir.join("p1/node_modules/a.js"), vec![0u8; 4096]).unwrap();
    add_evidence(&dir.join("p1/node_modules"));
    let db = dir.join("snap.db");
    let out = Command::new(disky_bin())
        .args(["scan"])
        .arg(&dir)
        .args(["--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out);
    fs::set_permissions(&db, fs::Permissions::from_mode(0o444)).unwrap();

    let v = run_json(&[
        "cleanup",
        "--snapshot",
        db.to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_eq!(v["summary"][0]["category"], "node_modules");
    assert_eq!(v["applied"], false);
}

#[test]
fn stats_summarize_emits_scalar_envelope() {
    let (_dir, db) = scan_tiny_tree();
    let v = run_json(&["stats", "--snapshot", db.to_str().unwrap(), "--summarize"]);
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["kind"], "scalar");
    let records = v["records"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert!(r["bytes"].as_u64().unwrap() >= 13312);
    assert!(r["files"].as_u64().unwrap() >= 3);
    // Scalar envelope must not leak heavy fields agents do not need.
    assert!(r.get("largest_bytes").is_none());
    assert!(r.get("scan_root").is_none());
}

#[test]
fn stats_raw_emits_bare_integer() {
    let (_dir, db) = scan_tiny_tree();
    let out = Command::new(disky_bin())
        .args(["stats", "--snapshot"])
        .arg(&db)
        .args(["--raw"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out);
    let body = String::from_utf8(out.stdout).unwrap();
    let n: u64 = body
        .trim()
        .parse()
        .expect("--raw must print a bare integer");
    assert!(n >= 13312, "expected total bytes >= 13312, got {}", n);
}

// ---------------------------------------------------------------- guard
//
// Every guard test points DISKY_CONFIG_PATH at its own temp folder, so config
// and hooks never touch this machine's real config folder. Only hooks written
// by the test itself are ever run; the starter hooks are listed, not run.

struct GuardOut {
    code: i32,
    stdout: String,
    stderr: String,
}

fn guard(conf: &std::path::Path, args: &[&str]) -> GuardOut {
    let out = Command::new(disky_bin())
        .env("DISKY_CONFIG_PATH", conf.join("config.toml"))
        .env_remove("DISKY_FORMAT")
        .args(args)
        .output()
        .unwrap();
    GuardOut {
        code: out.status.code().unwrap(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

fn write_hook(conf: &std::path::Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let dir = conf.join("hooks");
    fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    fs::write(&p, format!("#!/bin/sh\n{}\n", body)).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
}

// A threshold no disk reaches, and one every disk is above.
const IMPOSSIBLE: &str = "99999999G";
const TRIVIAL: &str = "1M";

#[test]
fn guard_exits_0_above_and_7_below_the_threshold() {
    let conf = temp_dir();
    let ok = guard(
        &conf,
        &["guard", "--threshold", TRIVIAL, "--format", "text"],
    );
    assert_eq!(ok.code, 0, "{}", ok.stderr);
    assert!(ok.stdout.starts_with("free ") && ok.stdout.trim_end().ends_with("· OK"));

    let low = guard(
        &conf,
        &["guard", "--threshold", IMPOSSIBLE, "--format", "text"],
    );
    assert_eq!(low.code, 7);
    assert!(low.stdout.trim_end().ends_with("· LOW"), "{}", low.stdout);
    assert!(
        low.stderr.is_empty(),
        "exit 7 alone says low: {}",
        low.stderr
    );
}

#[test]
fn guard_json_envelope_has_kind_guard() {
    let conf = temp_dir();
    let low = guard(
        &conf,
        &["guard", "--threshold", IMPOSSIBLE, "--format", "json"],
    );
    assert_eq!(low.code, 7);
    let v: Value = serde_json::from_str(low.stdout.trim()).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["kind"], "guard");
    let r = &v["records"][0];
    assert_eq!(r["low"], true);
    assert!(r["free_bytes"].as_u64().unwrap() <= r["total_bytes"].as_u64().unwrap());
    assert_eq!(
        r["threshold_bytes"].as_u64().unwrap(),
        99_999_999 * (1u64 << 30)
    );
}

#[test]
fn guard_never_writes_anything_when_it_only_reads() {
    let conf = temp_dir();
    let _ = guard(&conf, &["guard", "--threshold", TRIVIAL]);
    let _ = guard(&conf, &["guard", "threshold"]);
    assert_eq!(fs::read_dir(&conf).unwrap().count(), 0);
}

#[test]
fn guard_threshold_shows_saves_overrides_and_resets() {
    let conf = temp_dir();
    let shown = guard(&conf, &["guard", "threshold", "--format", "text"]);
    assert_eq!(shown.code, 0);
    assert_eq!(shown.stdout.trim(), "15 GiB (default)");

    let saved = guard(&conf, &["guard", "threshold", "20G", "--format", "text"]);
    assert_eq!(saved.code, 0, "{}", saved.stderr);
    assert_eq!(saved.stdout.trim(), "20 GiB (config)");
    let toml = fs::read_to_string(conf.join("config.toml")).unwrap();
    assert!(toml.contains("[guard]") && toml.contains("threshold = \"20GiB\""));

    // It stays: a new process sees it.
    let again = guard(&conf, &["guard", "threshold", "--format", "json"]);
    let v: Value = serde_json::from_str(again.stdout.trim()).unwrap();
    assert_eq!(v["kind"], "guard-threshold");
    assert_eq!(
        v["records"][0]["threshold_bytes"].as_u64().unwrap(),
        20 << 30
    );
    assert_eq!(v["records"][0]["source"], "config");

    // --threshold on a command is for that run only.
    let over = guard(&conf, &["guard", "--threshold", IMPOSSIBLE]);
    assert_eq!(over.code, 7);
    let still = guard(&conf, &["guard", "threshold", "--format", "text"]);
    assert_eq!(still.stdout.trim(), "20 GiB (config)");

    let reset = guard(
        &conf,
        &["guard", "threshold", "--reset", "--format", "text"],
    );
    assert_eq!(reset.code, 0);
    assert_eq!(reset.stdout.trim(), "15 GiB (default)");
    assert!(!fs::read_to_string(conf.join("config.toml"))
        .unwrap()
        .contains("threshold"));
}

#[test]
fn guard_saved_threshold_drives_the_exit_code() {
    let conf = temp_dir();
    assert_eq!(guard(&conf, &["guard", "threshold", IMPOSSIBLE]).code, 0);
    assert_eq!(guard(&conf, &["guard"]).code, 7);
    assert_eq!(guard(&conf, &["guard", "--threshold", TRIVIAL]).code, 0);
}

#[test]
fn guard_bad_unit_is_usage_exit_2_and_saves_nothing() {
    let conf = temp_dir();
    for bad in ["20T", "20", "20KB", "abc", "0G"] {
        let r = guard(&conf, &["guard", "threshold", bad]);
        assert_eq!(r.code, 2, "threshold {:?}: {}", bad, r.stderr);
        let r = guard(&conf, &["guard", "--threshold", bad]);
        assert_eq!(r.code, 2, "--threshold {:?}", bad);
    }
    assert!(!conf.join("config.toml").exists());
}

#[test]
fn guard_broken_config_link_is_exit_3_with_a_clear_message() {
    // The real-world case: the config folder is a link to an unmounted volume.
    let tmp = temp_dir();
    let link = tmp.join("disky");
    std::os::unix::fs::symlink("/Volumes/NOT-MOUNTED/disky", &link).unwrap();
    for args in [
        &["guard", "hooks"][..],
        &["guard", "hooks", "init"],
        &["guard", "run"],
        &["guard", "run", "--apply"],
        &["guard", "threshold", "20G"],
    ] {
        let r = guard(&link, args);
        assert_eq!(r.code, 3, "{:?}: {}", args, r.stderr);
        assert!(r.stderr.contains("broken link"), "{:?}: {}", args, r.stderr);
        assert!(
            r.stderr.contains("/Volumes/NOT-MOUNTED/disky"),
            "{}",
            r.stderr
        );
    }
    // Reading the state needs no config folder at all.
    assert_eq!(guard(&link, &["guard", "--threshold", TRIVIAL]).code, 0);
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn guard_missing_folder_is_exit_3_for_hooks_and_run() {
    let tmp = temp_dir();
    let gone = tmp.join("never-created");
    for args in [&["guard", "hooks"][..], &["guard", "run"]] {
        let r = guard(&gone, args);
        assert_eq!(r.code, 3, "{:?}: {}", args, r.stderr);
        assert!(r.stderr.contains("missing"), "{}", r.stderr);
    }
    assert!(!gone.exists(), "a read must not create the folder");
}

#[test]
fn guard_hooks_init_writes_five_starters_then_lists_them_in_order() {
    let conf = temp_dir().join("fresh");
    let init = guard(&conf, &["guard", "hooks", "init", "--format", "json"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    let v: Value = serde_json::from_str(init.stdout.trim()).unwrap();
    assert_eq!(v["kind"], "guard-hooks-init");
    assert_eq!(v["records"].as_array().unwrap().len(), 5);
    assert!(v["records"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["created"] == true));

    let list = guard(&conf, &["guard", "hooks", "--format", "json"]);
    assert_eq!(list.code, 0);
    let v: Value = serde_json::from_str(list.stdout.trim()).unwrap();
    assert_eq!(v["kind"], "guard-hooks");
    let names: Vec<_> = v["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        [
            "10-rust-targets",
            "20-deps",
            "30-pnpm",
            "40-uv",
            "50-caches"
        ]
    );
    assert!(v["records"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["status"] == "ok"));

    // A second init keeps what is there, edits included.
    write_hook(&conf, "30-pnpm", "echo mine");
    let again = guard(&conf, &["guard", "hooks", "init", "--format", "text"]);
    assert!(again.stdout.contains("30-pnpm  kept"), "{}", again.stdout);
    assert!(fs::read_to_string(conf.join("hooks/30-pnpm"))
        .unwrap()
        .contains("echo mine"));
}

#[test]
fn guard_hooks_flags_missing_interpreters_and_non_executables() {
    let conf = temp_dir();
    write_hook(&conf, "10-ok", "true");
    fs::write(
        conf.join("hooks/90-notify.lua"),
        "#!/usr/bin/env no-such-lua-here\nprint('x')\n",
    )
    .unwrap();
    fs::write(conf.join("hooks/20-plain"), "#!/bin/sh\ntrue\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(
        conf.join("hooks/90-notify.lua"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let r = guard(&conf, &["guard", "hooks", "--format", "text"]);
    assert_eq!(r.code, 0);
    let lines: Vec<_> = r.stdout.lines().collect();
    assert_eq!(lines[0], "10-ok  ok");
    assert!(
        lines[1].starts_with("20-plain  not executable"),
        "{:?}",
        lines
    );
    assert!(
        lines[2].starts_with(
            "90-notify.lua  missing interpreter: interpreter missing: no-such-lua-here"
        ),
        "{:?}",
        lines
    );
}

#[test]
fn guard_run_is_a_dry_run_by_default_and_deletes_nothing() {
    let conf = temp_dir();
    let victim = conf.join("victim.txt");
    fs::write(&victim, "keep me").unwrap();
    write_hook(
        &conf,
        "10-a",
        &format!(
            "[ \"$DISKY_APPLY\" = 1 ] && rm -f {}\necho 1073741824",
            victim.display()
        ),
    );
    write_hook(&conf, "20-b", "echo 2147483648");

    let r = guard(
        &conf,
        &[
            "guard",
            "run",
            "--threshold",
            IMPOSSIBLE,
            "--format",
            "json",
        ],
    );
    assert_eq!(r.code, 0, "a dry run is not a failure: {}", r.stderr);
    assert!(victim.exists(), "dry-run must not delete");
    let v: Value = serde_json::from_str(r.stdout.trim()).unwrap();
    assert_eq!(v["kind"], "guard-run");
    assert_eq!(v["applied"], false);
    let recs = v["records"].as_array().unwrap();
    assert_eq!(recs.len(), 2, "dry-run lists every hook");
    assert_eq!(recs[0]["hook"], "10-a");
    assert_eq!(recs[0]["status"], "would-free");
    assert_eq!(recs[0]["bytes"].as_u64().unwrap(), 1 << 30);
    assert_eq!(recs[1]["bytes"].as_u64().unwrap(), 2 << 30);

    let text = guard(
        &conf,
        &[
            "guard",
            "run",
            "--threshold",
            IMPOSSIBLE,
            "--format",
            "text",
        ],
    );
    assert!(
        text.stdout.contains("10-a  would free 1 GiB"),
        "{}",
        text.stdout
    );
    assert!(text.stdout.contains("dry-run: nothing deleted"));
}

#[test]
fn guard_run_apply_runs_hooks_and_reports_one_line_each() {
    let conf = temp_dir();
    let victim = conf.join("victim.txt");
    fs::write(&victim, "x").unwrap();
    write_hook(
        &conf,
        "10-cleaner",
        &format!(
            "[ \"$DISKY_APPLY\" = 1 ] && rm -f {}\necho 4096",
            victim.display()
        ),
    );
    write_hook(
        &conf,
        "20-busy",
        "echo 'cargo holds its build lock' >&2\nexit 75",
    );

    // Never enough room, so every hook gets its turn; the run ends LOW (exit 7).
    let r = guard(
        &conf,
        &[
            "guard",
            "run",
            "--apply",
            "--threshold",
            IMPOSSIBLE,
            "--format",
            "text",
        ],
    );
    assert_eq!(r.code, 7, "{}", r.stdout);
    assert!(!victim.exists(), "--apply runs the hooks");
    assert!(r.stdout.contains("10-cleaner  freed 4 KiB"), "{}", r.stdout);
    assert!(
        r.stdout
            .contains("20-busy  skipped: in use: cargo holds its build lock"),
        "{}",
        r.stdout
    );
    assert!(r.stdout.trim_end().ends_with("· LOW"), "{}", r.stdout);
}

#[test]
fn guard_run_apply_stops_as_soon_as_free_space_is_enough() {
    let conf = temp_dir();
    let marker = conf.join("ran");
    write_hook(&conf, "10-first", "echo 0");
    write_hook(&conf, "20-second", &format!("touch {}", marker.display()));
    // Already above the threshold: no hook has to run, exit 0.
    let r = guard(
        &conf,
        &[
            "guard",
            "run",
            "--apply",
            "--threshold",
            TRIVIAL,
            "--format",
            "json",
        ],
    );
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(!marker.exists());
    let v: Value = serde_json::from_str(r.stdout.trim()).unwrap();
    assert_eq!(v["ok"], true);
    assert!(v["records"]
        .as_array()
        .unwrap()
        .iter()
        .all(|x| x["status"] == "not-needed"));
}

#[test]
fn guard_run_allows_only_one_at_a_time() {
    let conf = temp_dir();
    let started = conf.join("started");
    write_hook(
        &conf,
        "10-slow",
        &format!("touch {}\nsleep 3\necho 0", started.display()),
    );
    let mut first = Command::new(disky_bin())
        .env("DISKY_CONFIG_PATH", conf.join("config.toml"))
        .args(["guard", "run", "--apply", "--threshold", IMPOSSIBLE])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if started.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(started.exists(), "first run never started its hook");
    let second = guard(
        &conf,
        &["guard", "run", "--apply", "--threshold", IMPOSSIBLE],
    );
    assert_eq!(second.code, 6, "{}", second.stderr);
    assert!(
        second.stderr.contains("another `disky guard run`"),
        "{}",
        second.stderr
    );
    first.kill().unwrap();
    let _ = first.wait();
}

#[test]
fn guard_commands_are_in_the_schema_and_exit_7_is_documented() {
    let v = run_json(&["schema", "--format", "json"]);
    let names: Vec<_> = v["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect();
    for n in ["guard", "guard threshold", "guard run", "guard hooks"] {
        assert!(names.contains(&n.to_string()), "schema is missing {}", n);
    }
    assert!(v["errors"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["code"] == 7 && e["slug"] == "low-space" && e["state"] == true));
}

// The starter hooks are shell. These run the real files `guard hooks init`
// writes, against a fake HOME in a temp folder, so nothing here can reach
// this machine's own files.

fn touch_old(path: &std::path::Path) {
    let ok = Command::new("touch")
        .args(["-t", "202001010000"])
        .arg(path)
        .status()
        .unwrap()
        .success();
    assert!(ok, "touch {}", path.display());
}

/// A file of `bytes` bytes, with an old mtime, and every folder above it up
/// to `root` made old too (the hooks read folder mtimes as activity).
fn old_file(root: &std::path::Path, rel: &str, bytes: usize) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, vec![0u8; bytes]).unwrap();
}

fn age_tree(root: &std::path::Path) {
    fn walk(p: &std::path::Path, out: &mut Vec<PathBuf>) {
        out.push(p.to_path_buf());
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    walk(&e.path(), out);
                } else {
                    out.push(e.path());
                }
            }
        }
    }
    let mut all = Vec::new();
    walk(root, &mut all);
    for p in all.iter().rev() {
        touch_old(p);
    }
}

fn run_starter(
    conf: &std::path::Path,
    hook: &str,
    home: &std::path::Path,
    apply: bool,
) -> (i32, String) {
    let out = Command::new(conf.join("hooks").join(hook))
        .env("HOME", home)
        .env("DISKY_APPLY", if apply { "1" } else { "0" })
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8(out.stdout).unwrap().trim().to_string(),
    )
}

/// A starter hook reports `du -sk` of what it frees. `du` counts the folders
/// themselves too (4 KiB each on ext4, 0 on tmpfs and APFS), so compare the
/// file bytes written by the test with a little room for folder blocks.
fn assert_freed(code: i32, reported: &str, file_bytes: u64) {
    assert_eq!(code, 0, "hook exit code");
    let freed: u64 = reported.parse().expect("hook prints bytes");
    assert!(
        (file_bytes..=file_bytes + (64 << 10)).contains(&freed),
        "expected about {file_bytes} bytes freed, hook reported {freed}"
    );
}

#[test]
fn starter_hooks_free_idle_work_and_spare_what_is_in_use() {
    if Command::new("lsof").arg("-v").output().is_err() {
        eprintln!("skipping: lsof not installed");
        return;
    }
    let conf = temp_dir();
    assert_eq!(guard(&conf, &["guard", "hooks", "init"]).code, 0);
    let home = temp_dir().join("home");
    let dev = home.join("Developer");

    // Rust: an idle repo, a repo built just now, and a target/ with no Cargo.toml.
    for p in ["idle", "fresh"] {
        old_file(&dev, &format!("{p}/Cargo.toml"), 8);
    }
    old_file(&dev, "idle/target/debug/a.bin", 2 << 20);
    old_file(&dev, "fresh/target/debug/b.bin", 2 << 20);
    old_file(&dev, "notrust/target/x.bin", 1 << 20);
    // JS/Python: an idle project and one edited just now.
    old_file(&dev, "jsold/package.json", 8);
    old_file(&dev, "jsold/node_modules/x/i.js", 3 << 20);
    old_file(&dev, "jsold/.venv/lib/y.py", 1 << 20);
    old_file(&dev, "jsnew/package.json", 8);
    old_file(&dev, "jsnew/node_modules/x/i.js", 3 << 20);
    age_tree(&home);
    for fresh in ["fresh/target/debug/b.bin", "jsnew/package.json"] {
        fs::write(dev.join(fresh), vec![1u8; 8]).unwrap();
    }

    // Dry run measures and deletes nothing.
    let (code, bytes) = run_starter(&conf, "10-rust-targets", &home, false);
    assert_freed(code, &bytes, 2097152);
    let (code, bytes) = run_starter(&conf, "20-deps", &home, false);
    assert_freed(code, &bytes, 4194304);
    assert!(dev.join("idle/target").exists() && dev.join("jsold/node_modules").exists());

    // Apply: idle goes, recent and non-Rust stay.
    let (code, bytes) = run_starter(&conf, "10-rust-targets", &home, true);
    assert_freed(code, &bytes, 2097152);
    assert!(!dev.join("idle/target").exists());
    assert!(dev.join("fresh/target").exists(), "built recently: kept");
    assert!(dev.join("notrust/target").exists(), "no Cargo.toml: kept");

    // A process holds a file inside node_modules open: that dir is spared,
    // the idle .venv next to it is not.
    let mut holder = Command::new("sh")
        .arg("-c")
        .arg("exec 9<\"$1\"; exec sleep 20")
        .arg("holder")
        .arg(dev.join("jsold/node_modules/x/i.js"))
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let (code, bytes) = run_starter(&conf, "20-deps", &home, true);
    let _ = (holder.kill(), holder.wait());
    // only the .venv
    assert_freed(code, &bytes, 1048576);
    assert!(dev.join("jsold/node_modules").exists(), "open files: kept");
    assert!(!dev.join("jsold/.venv").exists());
    assert!(
        dev.join("jsnew/node_modules").exists(),
        "edited recently: kept"
    );

    // Nothing in use any more: it goes.
    let (code, bytes) = run_starter(&conf, "20-deps", &home, true);
    assert_freed(code, &bytes, 3145728);
    assert!(!dev.join("jsold/node_modules").exists());
    assert!(dev.join("jsnew/node_modules").exists());
}

#[test]
fn starter_rust_hook_skips_while_cargo_holds_its_lock() {
    if Command::new("lsof").arg("-v").output().is_err() {
        eprintln!("skipping: lsof not installed");
        return;
    }
    let conf = temp_dir();
    assert_eq!(guard(&conf, &["guard", "hooks", "init"]).code, 0);
    let home = temp_dir().join("home");
    let dev = home.join("Developer");
    old_file(&dev, "idle/Cargo.toml", 8);
    old_file(&dev, "idle/target/debug/a.bin", 1 << 20);
    old_file(&dev, "idle/target/debug/.cargo-lock", 1);
    age_tree(&home);

    let mut holder = Command::new("sh")
        .arg("-c")
        .arg("exec 9<\"$1\"; exec sleep 20")
        .arg("holder")
        .arg(dev.join("idle/target/debug/.cargo-lock"))
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let (code, _) = run_starter(&conf, "10-rust-targets", &home, true);
    let _ = (holder.kill(), holder.wait());
    assert_eq!(code, 75, "skipped, tool in use");
    assert!(
        dev.join("idle/target/debug/a.bin").exists(),
        "a running build keeps its files"
    );

    // Through the guard it reads as "skipped: in use".
    let mut holder = Command::new("sh")
        .arg("-c")
        .arg("exec 9<\"$1\"; exec sleep 20")
        .arg("holder")
        .arg(dev.join("idle/target/debug/.cargo-lock"))
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    // Keep only the Rust starter so no other hook runs against this machine.
    for h in ["20-deps", "30-pnpm", "40-uv", "50-caches"] {
        fs::remove_file(conf.join("hooks").join(h)).unwrap();
    }
    let out = Command::new(disky_bin())
        .env("DISKY_CONFIG_PATH", conf.join("config.toml"))
        .env("HOME", &home)
        .args([
            "guard",
            "run",
            "--apply",
            "--threshold",
            IMPOSSIBLE,
            "--format",
            "text",
        ])
        .output()
        .unwrap();
    let _ = (holder.kill(), holder.wait());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(
            "10-rust-targets  skipped: in use: cargo holds a build lock in 1 target dir(s)"
        ),
        "{}",
        stdout
    );
    assert!(dev.join("idle/target/debug/a.bin").exists());
}

/// A stand-in `pnpm` on PATH. Like the real one it is a script, so its process
/// is called `sh` (the real one is `node`), never `pnpm`: the command line is
/// the only place the name shows up.
fn fake_pnpm(dir: &std::path::Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    let store = dir.join("store");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&store).unwrap();
    fs::write(store.join("pkg.tgz"), vec![0u8; 1 << 20]).unwrap();
    let marker = dir.join("pruned");
    let script = format!(
        "#!/bin/sh\ncase \"$1 $2\" in\n  \"store path\") echo {store} ;;\n  \"store prune\") touch {marker} ;;\n  \"hold \") sleep 30 ;;\nesac\n",
        store = store.display(),
        marker = marker.display()
    );
    let p = bin.join("pnpm");
    fs::write(&p, script).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    (bin, marker)
}

#[test]
fn starter_pnpm_hook_skips_while_a_pnpm_script_runs() {
    let conf = temp_dir();
    assert_eq!(guard(&conf, &["guard", "hooks", "init"]).code, 0);
    let work = temp_dir();
    let (bin, marker) = fake_pnpm(&work);
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let run = |apply: &str| {
        Command::new(conf.join("hooks/30-pnpm"))
            .env("PATH", &path)
            .env("HOME", &work)
            .env("DISKY_APPLY", apply)
            .output()
            .unwrap()
    };

    // A pnpm install in flight: a process named `sh`, command line `…/pnpm hold`.
    use std::os::unix::process::CommandExt;
    let mut running = Command::new("sh")
        .arg(bin.join("pnpm"))
        .arg("hold")
        .process_group(0)
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(400));
    let busy = run("1");
    // Stop the whole group, so the script's `sleep` does not outlive the test.
    unsafe { libc::kill(-(running.id() as i32), libc::SIGKILL) };
    let _ = running.wait();
    assert_eq!(busy.status.code(), Some(75), "{:?}", busy);
    assert!(String::from_utf8_lossy(&busy.stderr).contains("pnpm is running"));
    assert!(!marker.exists(), "must not prune while pnpm runs");

    // Idle: it prunes.
    let idle = run("1");
    assert_eq!(idle.status.code(), Some(0), "{:?}", idle);
    assert!(marker.exists());
}

/// One idle project with a 3 MiB `node_modules`, in a fake HOME; every mtime old.
fn idle_js_project(name: &str) -> (PathBuf, PathBuf) {
    let home = temp_dir().join("home");
    let dev = home.join("Developer");
    old_file(&dev, &format!("{name}/package.json"), 8);
    old_file(&dev, &format!("{name}/src/a.ts"), 64);
    old_file(&dev, &format!("{name}/node_modules/x/i.js"), 3 << 20);
    age_tree(&home);
    (home, dev)
}

#[test]
fn starter_deps_hook_counts_an_uncommitted_edit_deep_in_the_project_as_activity() {
    if Command::new("lsof").arg("-v").output().is_err() {
        eprintln!("skipping: lsof not installed");
        return;
    }
    let conf = temp_dir();
    assert_eq!(guard(&conf, &["guard", "hooks", "init"]).code, 0);
    let (home, dev) = idle_js_project("deep");

    // Idle for real: it would go.
    let (code, bytes) = run_starter(&conf, "20-deps", &home, false);
    assert_freed(code, &bytes, 3145728);

    // An in-place edit of src/a.ts changes that file's mtime only: not src/,
    // not the project root, and there is no commit to touch the git index.
    fs::write(dev.join("deep/src/a.ts"), b"edited just now").unwrap();
    let (code, bytes) = run_starter(&conf, "20-deps", &home, true);
    assert_eq!((code, bytes.as_str()), (0, "0"), "edited today: not idle");
    assert!(dev.join("deep/node_modules").exists());
}

#[test]
fn starter_deps_hook_spares_a_project_that_is_a_process_working_directory() {
    if Command::new("lsof").arg("-v").output().is_err() {
        eprintln!("skipping: lsof not installed");
        return;
    }
    let conf = temp_dir();
    assert_eq!(guard(&conf, &["guard", "hooks", "init"]).code, 0);
    let (home, dev) = idle_js_project("daemon");

    // A long-running node daemon started in the project (here: in src/) holds
    // no file under node_modules open, only its cwd.
    let mut daemon = Command::new("sh")
        .arg("-c")
        .arg("exec sleep 20")
        .current_dir(dev.join("daemon/src"))
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let (code, bytes) = run_starter(&conf, "20-deps", &home, true);
    let _ = (daemon.kill(), daemon.wait());
    assert_eq!((code, bytes.as_str()), (0, "0"), "a process runs there");
    assert!(dev.join("daemon/node_modules").exists());

    // Stopped: now it is idle and goes.
    let (code, bytes) = run_starter(&conf, "20-deps", &home, true);
    assert_freed(code, &bytes, 3145728);
    assert!(!dev.join("daemon/node_modules").exists());
}

#[test]
fn guard_threshold_flag_works_on_every_guard_command() {
    let conf = temp_dir();
    // `guard threshold --threshold X` shows the value this run uses.
    let r = guard(
        &conf,
        &[
            "guard",
            "threshold",
            "--threshold",
            "20G",
            "--format",
            "text",
        ],
    );
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(r.stdout.trim(), "20 GiB (this run only)");
    let r = guard(
        &conf,
        &[
            "guard",
            "threshold",
            "--threshold",
            "512m",
            "--format",
            "json",
        ],
    );
    let v: Value = serde_json::from_str(r.stdout.trim()).unwrap();
    assert_eq!(v["records"][0]["source"], "override");
    assert_eq!(v["records"][0]["threshold"], "512MiB");
    assert_eq!(
        v["records"][0]["threshold_bytes"].as_u64().unwrap(),
        512 << 20
    );
    assert!(
        !conf.join("config.toml").exists(),
        "an override saves nothing"
    );

    // A bad unit is exit 2 on every one of them, and nothing is created.
    for args in [
        &["guard", "--threshold", "5X"][..],
        &["guard", "threshold", "--threshold", "5X"],
        &["guard", "run", "--threshold", "5X"],
        &["guard", "hooks", "--threshold", "5X"],
        &["guard", "hooks", "init", "--threshold", "5X"],
    ] {
        let r = guard(&conf, args);
        assert_eq!(r.code, 2, "{:?}: {}", args, r.stderr);
    }
    assert_eq!(fs::read_dir(&conf).unwrap().count(), 0);

    // A good one is accepted by hooks and hooks init.
    assert_eq!(
        guard(&conf, &["guard", "hooks", "init", "--threshold", "1G"]).code,
        0
    );
    assert_eq!(
        guard(&conf, &["guard", "hooks", "--threshold", "1G"]).code,
        0
    );

    // Saving and overriding in one command is ambiguous: usage error.
    let r = guard(&conf, &["guard", "threshold", "20G", "--threshold", "1G"]);
    assert_eq!(r.code, 2, "{}", r.stderr);
    assert!(!conf.join("config.toml").exists());
}

#[test]
fn guard_ndjson_is_one_bare_record_per_line() {
    let conf = temp_dir();
    let lines = |out: &GuardOut| -> Vec<Value> {
        out.stdout
            .lines()
            .map(|l| serde_json::from_str(l).expect("each line is JSON"))
            .collect()
    };

    let r = guard(
        &conf,
        &["guard", "--threshold", TRIVIAL, "--format", "ndjson"],
    );
    let rows = lines(&r);
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["free_bytes"].is_u64(), "{}", r.stdout);
    assert!(rows[0].get("kind").is_none() && rows[0].get("records").is_none());

    let r = guard(&conf, &["guard", "threshold", "--format", "ndjson"]);
    assert_eq!(lines(&r)[0]["source"], "default");

    let r = guard(&conf, &["guard", "hooks", "init", "--format", "ndjson"]);
    let rows = lines(&r);
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0]["hook"], "10-rust-targets");

    let r = guard(&conf, &["guard", "hooks", "--format", "ndjson"]);
    let rows = lines(&r);
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[4]["name"], "50-caches");

    // Run it against two hooks of our own, not the starters.
    for h in [
        "10-rust-targets",
        "20-deps",
        "30-pnpm",
        "40-uv",
        "50-caches",
    ] {
        fs::remove_file(conf.join("hooks").join(h)).unwrap();
    }
    write_hook(&conf, "10-a", "echo 1024");
    write_hook(&conf, "20-b", "echo 2048");
    let r = guard(
        &conf,
        &[
            "guard",
            "run",
            "--threshold",
            IMPOSSIBLE,
            "--format",
            "ndjson",
        ],
    );
    let rows = lines(&r);
    assert_eq!(rows.len(), 2, "one line per hook: {}", r.stdout);
    assert_eq!(rows[0]["hook"], "10-a");
    assert_eq!(rows[1]["bytes"], 2048);
    assert!(rows[0].get("records").is_none());
}

// --- cleanup and symlinks --------------------------------------------------
//
// Every file operation below happens inside new temporary folders, including
// the Trash: the child process gets its own HOME.

#[cfg(unix)]
mod cleanup_links {
    use super::*;
    use std::os::unix::fs::symlink;
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    /// The three ways `disky cleanup` can run.
    const MODES: [(&str, &[&str]); 3] = [
        ("dry-run", &[]),
        ("apply", &["--apply"]),
        ("apply --reversible", &["--apply", "--reversible"]),
    ];

    struct Sandbox {
        _tmp: tempfile::TempDir,
        /// Canonical, so expectations match on macOS where /var is a link.
        root: PathBuf,
    }

    impl Sandbox {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            Sandbox { _tmp: tmp, root }
        }
        /// The temp folder exactly as the OS names it. On macOS that is
        /// `/var/folders/…`, and `/var` is a link into `/private`.
        fn not_canonicalized() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().to_path_buf();
            Sandbox { _tmp: tmp, root }
        }
        fn dir(&self, rel: &str) -> PathBuf {
            let p = self.root.join(rel);
            fs::create_dir_all(&p).unwrap();
            p
        }
        /// A folder with a 4 KiB file inside, so it has a size.
        fn filled(&self, rel: &str) -> PathBuf {
            let p = self.dir(rel);
            fs::write(p.join("big.js"), vec![0u8; 4096]).unwrap();
            add_evidence_on_the_way(&p);
            p
        }
        fn db(&self) -> PathBuf {
            self.root.join("snap.db")
        }
        fn scan(&self, what: &Path) {
            let out = Command::new(disky_bin())
                .args(["scan"])
                .arg(what)
                .arg("--db")
                .arg(self.db())
                .output()
                .unwrap();
            assert!(out.status.success(), "scan: {:?}", out);
        }
        /// Run `cleanup` with a private HOME (the Trash lives there).
        fn cleanup_raw(&self, mode: &[&str], extra: &[&str], home: &Path) -> std::process::Output {
            let out = Command::new(disky_bin())
                .env("HOME", home)
                .args(["cleanup", "--target", "node_modules", "--snapshot"])
                .arg(self.db())
                .args(mode)
                .args(extra)
                .output()
                .unwrap();
            assert!(out.status.success(), "cleanup {mode:?}: {out:?}");
            out
        }
        fn cleanup(&self, mode: &[&str], extra: &[&str], home: &Path) -> Value {
            let mut args = vec!["--format", "json"];
            args.extend_from_slice(extra);
            let out = self.cleanup_raw(mode, &args, home);
            serde_json::from_slice(&out.stdout).expect("valid JSON")
        }
        fn home(&self) -> PathBuf {
            self.dir("trash-home")
        }
    }

    fn assert_nothing_counted(v: &Value) {
        assert!(v["records"].as_array().unwrap().is_empty(), "{v}");
        assert!(v["summary"].as_array().unwrap().is_empty(), "{v}");
        assert_eq!(v["total_bytes"], 0, "{v}");
        assert!(v["removed"].as_array().unwrap().is_empty(), "{v}");
    }

    /// A second volume on Linux: /dev/shm against a folder on the disk the
    /// temp dir lives on. `None` (with a message) when they are the same device.
    #[cfg(target_os = "linux")]
    fn second_volume(sb: &Sandbox) -> Option<tempfile::TempDir> {
        let shm = Path::new("/dev/shm");
        let vol2 = shm
            .is_dir()
            .then(|| tempfile::tempdir_in(shm).ok())
            .flatten();
        match vol2 {
            Some(v)
                if fs::metadata(v.path()).unwrap().dev()
                    != fs::metadata(&sb.root).unwrap().dev() =>
            {
                Some(v)
            }
            _ if std::env::var_os("CI").is_some() => {
                // CI has a second volume (ext4 disk against tmpfs /dev/shm).
                // A skip there would let these tests pass without running.
                panic!(
                    "CI: /dev/shm and {} are not on different devices; the second-volume tests cannot run",
                    sb.root.display()
                );
            }
            _ => {
                eprintln!(
                    "SKIP: /dev/shm and {} are on the same device (or /dev/shm is missing); \
                     no second volume to test with",
                    sb.root.display()
                );
                None
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn link_in_a_folder_above_to_another_volume_is_kept_in_every_mode() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            let Some(vol2) = second_volume(&sb) else {
                return;
            };
            let real = fs::canonicalize(vol2.path()).unwrap();
            fs::create_dir_all(real.join("archive/proj/node_modules")).unwrap();
            fs::write(
                real.join("archive/proj/node_modules/big.js"),
                vec![0u8; 4096],
            )
            .unwrap();
            add_evidence(&real.join("archive/proj/node_modules"));
            sb.dir("home");
            symlink(real.join("archive"), sb.root.join("home/archive")).unwrap();
            // The user scans through the link, as in `disky scan ~/archive/proj`.
            sb.scan(&sb.root.join("home/archive/proj"));

            let v = sb.cleanup(mode, &[], &sb.home());
            assert_nothing_counted(&v);
            let kept = v["kept"].as_array().unwrap();
            assert_eq!(kept.len(), 1, "{label}: {v}");
            let link = sb.root.join("home/archive").display().to_string();
            assert_eq!(kept[0]["reason"], "link_to_other_volume", "{label}");
            assert_eq!(kept[0]["link"], link.as_str(), "{label}");
            assert_eq!(
                kept[0]["real_path"],
                real.join("archive/proj/node_modules")
                    .display()
                    .to_string()
                    .as_str(),
                "{label}"
            );
            // The volume is the mount point, /dev/shm, not the temp folder in it.
            assert_eq!(kept[0]["volume"], "/dev/shm", "{label}");
            assert!(
                real.join("archive/proj/node_modules/big.js").exists(),
                "{label}: the folder on the other volume must survive"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn link_at_the_path_itself_to_another_volume_is_kept_in_every_mode() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            let Some(vol2) = second_volume(&sb) else {
                return;
            };
            let real = fs::canonicalize(vol2.path()).unwrap();
            sb.filled("home/proj/node_modules");
            fs::create_dir_all(&real).unwrap();
            fs::write(real.join("keep.js"), vec![0u8; 4096]).unwrap();
            sb.scan(&sb.root.join("home/proj"));
            // After the scan, the folder becomes a link to the other volume.
            fs::remove_dir_all(sb.root.join("home/proj/node_modules")).unwrap();
            symlink(&real, sb.root.join("home/proj/node_modules")).unwrap();

            let v = sb.cleanup(mode, &[], &sb.home());
            assert_nothing_counted(&v);
            assert_eq!(
                v["kept"][0]["reason"], "link_to_other_volume",
                "{label}: {v}"
            );
            assert_eq!(
                v["kept"][0]["link"],
                sb.root
                    .join("home/proj/node_modules")
                    .display()
                    .to_string()
                    .as_str()
            );
            assert!(
                real.join("keep.js").exists(),
                "{label}: other volume untouched"
            );
            assert!(
                fs::symlink_metadata(sb.root.join("home/proj/node_modules")).is_ok(),
                "{label}: the link itself stays"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_on_another_volume_scanned_directly_is_still_cleaned() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            let Some(vol2) = second_volume(&sb) else {
                return;
            };
            let real = fs::canonicalize(vol2.path()).unwrap();
            fs::create_dir_all(real.join("proj/node_modules")).unwrap();
            fs::write(real.join("proj/node_modules/big.js"), vec![0u8; 4096]).unwrap();
            add_evidence(&real.join("proj/node_modules"));
            sb.scan(&real.join("proj"));
            // The Trash must be on that volume too, or the move cannot work.
            let home = real.join("trash-home");
            fs::create_dir_all(&home).unwrap();

            let v = sb.cleanup(mode, &[], &home);
            assert!(v["kept"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert_eq!(v["records"].as_array().unwrap().len(), 1, "{label}: {v}");
            assert!(v["records"][0].get("link").is_none(), "{label}: {v}");
            let gone = mode.contains(&"--apply");
            assert_eq!(
                v["removed"].as_array().unwrap().len(),
                usize::from(gone),
                "{label}: {v}"
            );
            assert_eq!(
                real.join("proj/node_modules").exists(),
                !gone,
                "{label}: folder presence"
            );
        }
    }

    #[test]
    fn same_volume_link_is_allowed_and_reports_the_real_path() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("real/proj/node_modules");
            symlink(sb.root.join("real"), sb.root.join("alias")).unwrap();
            sb.scan(&sb.root.join("alias/proj"));

            let v = sb.cleanup(mode, &[], &sb.home());
            assert!(v["kept"].as_array().unwrap().is_empty(), "{label}: {v}");
            let hit = &v["records"][0];
            assert_eq!(
                hit["link"],
                sb.root.join("alias").display().to_string().as_str()
            );
            assert_eq!(
                hit["real_path"],
                sb.root
                    .join("real/proj/node_modules")
                    .display()
                    .to_string()
                    .as_str()
            );
            assert!(v["total_bytes"].as_u64().unwrap() >= 4096, "{label}: {v}");
            let gone = mode.contains(&"--apply");
            assert_eq!(
                sb.root.join("real/proj/node_modules").exists(),
                !gone,
                "{label}: folder presence"
            );
        }
    }

    #[test]
    fn same_volume_link_at_the_path_itself_is_kept_because_deleting_it_frees_nothing() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("proj/node_modules");
            let target = sb.filled("elsewhere");
            sb.scan(&sb.root.join("proj"));
            fs::remove_dir_all(sb.root.join("proj/node_modules")).unwrap();
            symlink(&target, sb.root.join("proj/node_modules")).unwrap();

            let v = sb.cleanup(mode, &[], &sb.home());
            assert_nothing_counted(&v);
            let kept = &v["kept"][0];
            assert_eq!(kept["reason"], "path_is_link", "{label}: {v}");
            assert_eq!(
                kept["link"],
                sb.root
                    .join("proj/node_modules")
                    .display()
                    .to_string()
                    .as_str()
            );
            assert_eq!(kept["real_path"], target.display().to_string().as_str());
            assert!(target.join("big.js").exists(), "{label}: target untouched");
            assert!(
                fs::symlink_metadata(sb.root.join("proj/node_modules")).is_ok(),
                "{label}: the link stays where it was"
            );
        }
    }

    /// On macOS `/var` (where temp folders live) is a link into `/private`,
    /// on another volume than `/`. Paths through it must still be cleaned.
    #[test]
    fn a_temp_path_that_is_not_canonicalized_is_cleaned() {
        for (label, mode) in MODES {
            let sb = Sandbox::not_canonicalized();
            sb.filled("proj/node_modules");
            sb.scan(&sb.root.join("proj"));

            let v = sb.cleanup(mode, &[], &sb.home());
            assert!(v["kept"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert_eq!(v["records"].as_array().unwrap().len(), 1, "{label}: {v}");
            let gone = mode.contains(&"--apply");
            assert_eq!(
                v["removed"].as_array().unwrap().len(),
                usize::from(gone),
                "{label}: {v}"
            );
            assert_eq!(sb.root.join("proj/node_modules").exists(), !gone, "{label}");
        }
    }

    #[test]
    fn dangling_links_are_kept_at_the_path_and_above_it() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("a/proj/node_modules");
            sb.filled("b/proj/node_modules");
            sb.scan(&sb.root);
            // `a`: the node_modules folder becomes a dangling link.
            fs::remove_dir_all(sb.root.join("a/proj/node_modules")).unwrap();
            symlink(sb.root.join("nowhere"), sb.root.join("a/proj/node_modules")).unwrap();
            // `b`: the folder above becomes a dangling link.
            fs::remove_dir_all(sb.root.join("b/proj")).unwrap();
            symlink(sb.root.join("nowhere"), sb.root.join("b/proj")).unwrap();

            let v = sb.cleanup(mode, &[], &sb.home());
            assert_nothing_counted(&v);
            let kept = v["kept"].as_array().unwrap();
            let reasons: Vec<&str> = kept.iter().map(|k| k["reason"].as_str().unwrap()).collect();
            assert_eq!(reasons, ["unresolvable", "unresolvable"], "{label}: {v}");
        }
    }

    #[test]
    fn a_path_that_is_gone_is_kept_not_deleted() {
        let sb = Sandbox::new();
        sb.filled("proj/node_modules");
        sb.scan(&sb.root.join("proj"));
        fs::remove_dir_all(sb.root.join("proj")).unwrap();
        let v = sb.cleanup(&["--apply"], &[], &sb.home());
        assert_nothing_counted(&v);
        assert_eq!(v["kept"][0]["reason"], "unresolvable");
    }

    #[test]
    fn limit_counts_candidates_so_a_kept_path_never_hides_a_valid_one() {
        let sb = Sandbox::new();
        // `big` is the biggest match, then becomes a dangling link.
        fs::create_dir_all(sb.root.join("big/node_modules")).unwrap();
        fs::write(sb.root.join("big/node_modules/big.js"), vec![0u8; 65536]).unwrap();
        add_evidence(&sb.root.join("big/node_modules"));
        sb.filled("small/node_modules");
        sb.scan(&sb.root);
        fs::remove_dir_all(sb.root.join("big/node_modules")).unwrap();
        symlink(sb.root.join("nowhere"), sb.root.join("big/node_modules")).unwrap();

        let v = sb.cleanup(&[], &["--limit", "1"], &sb.home());
        let records = v["records"].as_array().unwrap();
        assert_eq!(records.len(), 1, "{v}");
        assert_eq!(
            records[0]["path"],
            sb.root
                .join("small/node_modules")
                .display()
                .to_string()
                .as_str()
        );
        assert_eq!(v["kept"].as_array().unwrap().len(), 1, "{v}");
    }

    #[test]
    fn human_table_lists_kept_paths_apart_from_the_totals() {
        let sb = Sandbox::new();
        sb.filled("proj/node_modules");
        sb.scan(&sb.root.join("proj"));
        fs::remove_dir_all(sb.root.join("proj/node_modules")).unwrap();
        symlink(sb.root.join("nowhere"), sb.root.join("proj/node_modules")).unwrap();

        let out = sb.cleanup_raw(&[], &["--format", "text"], &sb.home());
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("KEPT"), "{text}");
        assert!(text.contains("unresolvable"), "{text}");
        assert!(
            text.contains(&sb.root.join("proj/node_modules").display().to_string()),
            "{text}"
        );
        assert!(
            !text.contains("TOTAL"),
            "kept paths are not totalled: {text}"
        );
    }

    #[test]
    fn ndjson_prints_kept_lines_after_the_candidates() {
        let sb = Sandbox::new();
        sb.filled("ok/node_modules");
        sb.filled("gone/node_modules");
        sb.scan(&sb.root);
        fs::remove_dir_all(sb.root.join("gone/node_modules")).unwrap();
        let out = sb.cleanup_raw(&[], &["--format", "ndjson"], &sb.home());
        let lines: Vec<Value> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].get("category").is_some());
        assert_eq!(lines[1]["reason"], "unresolvable");
    }

    #[test]
    fn schema_describes_the_kept_list() {
        let v = run_json(&["schema"]);
        assert!(v["records"]["Kept"]["reason"].is_string());
        let cleanup = v["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "cleanup")
            .unwrap();
        let reasons: Vec<&str> = cleanup["kept_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap())
            .collect();
        assert!(reasons.contains(&"link_to_other_volume"));
    }

    // --- a process is using the candidate ----------------------------------

    /// A child process that is always killed and reaped, even if the test
    /// panics.
    struct Running(std::process::Child);

    impl Running {
        fn pid(&self) -> u32 {
            self.0.id()
        }
        fn end(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.end();
        }
    }

    /// `spawn`, trying again while the file is "text busy": another test thread
    /// that forked while this one still had the freshly copied file open for
    /// writing holds a write handle until its own exec, and the kernel refuses to
    /// run the file meanwhile.
    fn spawn_retrying(command: &mut Command) -> std::io::Result<std::process::Child> {
        let mut tries = 0;
        loop {
            match command.spawn() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 100 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                other => return other,
            }
        }
    }

    fn quiet(mut command: Command) -> Command {
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        command
    }

    /// `sleep` with its working directory inside `dir`.
    fn sleep_in(dir: &Path) -> Running {
        let mut command = quiet(Command::new("sleep"));
        command.arg("120").current_dir(dir);
        Running(command.spawn().expect("spawn sleep"))
    }

    /// A program running from a copy that lives inside `dir`, with nothing else
    /// of `dir` open and its working directory elsewhere: what a program
    /// started from a package cache looks like. First a copy of /bin/sleep; if
    /// that does not run (macOS may refuse a copied system binary) a copy of
    /// this test binary, re-run as a sleeping helper.
    fn run_copy_in(dir: &Path) -> Running {
        let copy = dir.join("tool");
        if fs::copy("/bin/sleep", &copy).is_ok() {
            let mut command = quiet(Command::new(&copy));
            command.arg("120");
            if let Ok(child) = spawn_retrying(&mut command) {
                let mut running = Running(child);
                std::thread::sleep(std::time::Duration::from_millis(300));
                if matches!(running.0.try_wait(), Ok(None)) {
                    return running;
                }
            }
        }
        let copy = dir.join("tool-test-binary");
        fs::copy(std::env::current_exe().unwrap(), &copy).expect("copy test binary");
        let mut command = quiet(Command::new(&copy));
        command
            .args([
                "--exact",
                "cleanup_links::sleeping_helper_for_in_use_tests",
                "--nocapture",
            ])
            .env("DISKY_TEST_SLEEP_HELPER", "1");
        Running(spawn_retrying(&mut command).expect("spawn copied test binary"))
    }

    /// Not a test: the body the copied test binary runs. Without the variable
    /// it does nothing.
    #[test]
    fn sleeping_helper_for_in_use_tests() {
        if std::env::var_os("DISKY_TEST_SLEEP_HELPER").is_some() {
            std::thread::sleep(std::time::Duration::from_secs(120));
        }
    }

    /// The kept entry for the one candidate, asserting it is `in_use` and names
    /// `pid`; nothing is counted.
    fn assert_kept_in_use(v: &Value, label: &str, pid: u32) {
        assert_nothing_counted(v);
        let kept = v["kept"].as_array().unwrap();
        assert_eq!(kept.len(), 1, "{label}: {v}");
        assert_eq!(kept[0]["reason"], "in_use", "{label}: {v}");
        let detail = kept[0]["detail"].as_str().unwrap();
        assert!(
            detail.contains(&format!("(pid {pid})")),
            "{label}: {detail}"
        );
        // The additive counts are always there, as numbers.
        assert!(v["not_inspected"]["own"].is_u64(), "{label}: {v}");
        assert!(v["not_inspected"]["other"].is_u64(), "{label}: {v}");
    }

    /// After the process ended: the dry run lists the candidate, the apply
    /// modes clean it.
    fn assert_cleaned_or_listed(v: &Value, label: &str, apply: bool, folder: &Path) {
        assert!(v["kept"].as_array().unwrap().is_empty(), "{label}: {v}");
        assert_eq!(v["records"].as_array().unwrap().len(), 1, "{label}: {v}");
        if apply {
            assert_eq!(v["removed"].as_array().unwrap().len(), 1, "{label}: {v}");
            assert!(!folder.exists(), "{label}: should be gone");
        } else {
            assert!(v["removed"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert!(folder.exists(), "{label}: a dry run deletes nothing");
        }
    }

    #[test]
    fn node_modules_with_a_process_working_inside_is_kept_until_it_ends() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            let nm = sb.filled("proj/node_modules");
            sb.scan(&sb.root.join("proj"));
            let mut child = sleep_in(&nm);

            let v = sb.cleanup(mode, &[], &sb.home());
            assert_kept_in_use(&v, label, child.pid());
            assert!(nm.join("big.js").exists(), "{label}: must survive");

            child.end();
            let v = sb.cleanup(mode, &[], &sb.home());
            assert_cleaned_or_listed(&v, label, !mode.is_empty(), &nm);
        }
    }

    #[test]
    fn cache_folder_with_a_program_running_from_it_is_kept_until_it_ends() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            // Like uv's archive-v0: nothing is open in there, the program's
            // working directory is elsewhere; only its executable (and the
            // libraries it maps) live in the folder.
            let nm = sb.filled("cache/archive-v0/abc123/node_modules");
            sb.scan(&sb.root.join("cache"));
            let mut child = run_copy_in(&nm);

            let v = sb.cleanup(mode, &[], &sb.home());
            assert_kept_in_use(&v, label, child.pid());
            assert!(nm.join("big.js").exists(), "{label}: must survive");

            child.end();
            let v = sb.cleanup(mode, &[], &sb.home());
            assert_cleaned_or_listed(&v, label, !mode.is_empty(), &nm);
        }
    }

    #[test]
    fn a_busy_candidate_does_not_hide_a_free_one_under_limit() {
        let sb = Sandbox::new();
        fs::create_dir_all(sb.root.join("busy/node_modules")).unwrap();
        fs::write(sb.root.join("busy/node_modules/big.js"), vec![0u8; 65536]).unwrap();
        add_evidence(&sb.root.join("busy/node_modules"));
        let free = sb.filled("free/node_modules");
        sb.scan(&sb.root);
        let _child = sleep_in(&sb.root.join("busy/node_modules"));

        let v = sb.cleanup(&[], &["--limit", "1"], &sb.home());
        let records = v["records"].as_array().unwrap();
        assert_eq!(records.len(), 1, "{v}");
        assert_eq!(records[0]["path"], free.display().to_string().as_str());
        assert_eq!(v["kept"][0]["reason"], "in_use", "{v}");
    }

    #[test]
    fn human_output_names_the_process_and_stays_quiet_about_refusals_by_default() {
        let sb = Sandbox::new();
        let nm = sb.filled("proj/node_modules");
        sb.scan(&sb.root.join("proj"));
        let child = sleep_in(&nm);
        let out = sb.cleanup_raw(&[], &["--format", "text"], &sb.home());
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("in_use"), "{text}");
        assert!(
            text.contains(&format!("sleep (pid {})", child.pid())),
            "{text}"
        );
        assert!(!text.contains("TOTAL"), "{text}");
    }

    #[test]
    fn schema_describes_the_in_use_reasons_and_the_inspection_counts() {
        let v = run_json(&["schema"]);
        let cleanup = v["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "cleanup")
            .unwrap();
        let reasons: Vec<&str> = cleanup["kept_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap())
            .collect();
        assert!(reasons.contains(&"in_use"));
        assert!(reasons.contains(&"in_use_unknown"));
        assert!(v["records"]["NotInspectedCount"]["own"].is_string());
        assert!(cleanup["output"]
            .as_str()
            .unwrap()
            .contains("not_inspected"));
    }
}

// --- cleanup and exclusions (.diskyignore, --exclude) ------------------------
//
// Same rule as above: every file operation, Trash included, happens in new
// temporary folders. The child gets its own HOME inside the sandbox, and that
// HOME is where `~/.diskyignore` lives.

#[cfg(unix)]
mod cleanup_exclude {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::process::Output;

    /// The three ways `disky cleanup` can run.
    const MODES: [(&str, &[&str]); 3] = [
        ("dry-run", &[]),
        ("apply", &["--apply"]),
        ("apply --reversible", &["--apply", "--reversible"]),
    ];

    struct Sandbox {
        _tmp: tempfile::TempDir,
        root: PathBuf,
    }

    impl Sandbox {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            fs::create_dir_all(root.join("home")).unwrap();
            Sandbox { _tmp: tmp, root }
        }
        /// The child's HOME.
        fn home(&self) -> PathBuf {
            self.root.join("home")
        }
        fn filled(&self, rel: &str) -> PathBuf {
            let p = self.root.join(rel);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("big.js"), vec![0u8; 4096]).unwrap();
            add_evidence_on_the_way(&p);
            p
        }
        fn write(&self, rel: &str, body: &str) {
            let p = self.root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        fn db(&self) -> PathBuf {
            self.root.join("snap.db")
        }
        fn scan(&self, rel: &str) {
            let out = Command::new(disky_bin())
                .args(["scan"])
                .arg(self.root.join(rel))
                .arg("--db")
                .arg(self.db())
                .output()
                .unwrap();
            assert!(out.status.success(), "scan: {out:?}");
        }
        /// Run without judging the exit code.
        fn run(&self, mode: &[&str], extra: &[&str]) -> Output {
            Command::new(disky_bin())
                .env("HOME", self.home())
                .args(["cleanup", "--format", "json", "--snapshot"])
                .arg(self.db())
                .args(mode)
                .args(extra)
                .output()
                .unwrap()
        }
        fn json(&self, mode: &[&str], extra: &[&str]) -> Value {
            let out = self.run(mode, extra);
            assert!(out.status.success(), "cleanup {mode:?} {extra:?}: {out:?}");
            serde_json::from_slice(&out.stdout).expect("valid JSON")
        }
        fn exists(&self, rel: &str) -> bool {
            self.root.join(rel).exists()
        }
    }

    fn kept_paths(v: &Value) -> Vec<String> {
        v["kept"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["path"].as_str().unwrap().to_string())
            .collect()
    }

    fn record_paths(v: &Value) -> Vec<String> {
        v["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["path"].as_str().unwrap().to_string())
            .collect()
    }

    /// Every apply mode must leave `kept` on disk and remove `gone`.
    fn assert_effect(sb: &Sandbox, label: &str, mode: &[&str], kept: &[&str], gone: &[&str]) {
        let applied = mode.contains(&"--apply");
        for rel in kept {
            assert!(sb.exists(rel), "{label}: {rel} must survive");
        }
        for rel in gone {
            assert_eq!(sb.exists(rel), !applied, "{label}: {rel} presence");
        }
    }

    /// `disky scan .` from inside the project, then `--exclude ~/work/proj`:
    /// the snapshot used to hold `./node_modules`, which never matched.
    #[test]
    fn scan_dot_and_a_tilde_path_flag_keep_the_folder() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/work/proj/node_modules");
            sb.filled("home/work/other/node_modules");
            let out = Command::new(disky_bin())
                .current_dir(sb.root.join("home/work"))
                .args(["scan", ".", "--db"])
                .arg(sb.db())
                .output()
                .unwrap();
            assert!(out.status.success(), "{label}: {out:?}");
            let v = sb.json(mode, &["--exclude", "~/work/proj"]);
            assert_eq!(
                kept_paths(&v),
                vec![sb
                    .root
                    .join("home/work/proj/node_modules")
                    .display()
                    .to_string()],
                "{label}: {v}"
            );
            assert_eq!(v["kept"][0]["reason"], "excluded", "{label}: {v}");
            assert_effect(
                &sb,
                label,
                mode,
                &["home/work/proj/node_modules"],
                &["home/work/other/node_modules"],
            );
        }
    }

    /// A rule written with the real folder holds for a candidate reached
    /// through a link, with no link-specific flag involved.
    #[test]
    fn a_path_flag_naming_the_real_folder_keeps_a_candidate_reached_through_a_link() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/real/proj/node_modules");
            symlink(sb.root.join("home/real"), sb.root.join("home/alias")).unwrap();
            sb.scan("home/alias");
            let real = sb.root.join("home/real/proj");
            let v = sb.json(mode, &["--exclude", real.to_str().unwrap()]);
            assert!(record_paths(&v).is_empty(), "{label}: {v}");
            assert_eq!(v["kept"][0]["reason"], "excluded", "{label}: {v}");
            assert_effect(&sb, label, mode, &["home/real/proj/node_modules"], &[]);
        }
    }

    /// `.diskyignore` in a folder BETWEEN the scan root and the candidate.
    #[test]
    fn a_file_in_a_folder_between_the_scan_root_and_the_candidate_holds() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/work/proj/node_modules");
            sb.filled("home/work/other/node_modules");
            sb.write("home/work/proj/.diskyignore", "node_modules\n");
            sb.scan("home/work");
            let v = sb.json(mode, &[]);
            assert_eq!(
                kept_paths(&v),
                vec![sb
                    .root
                    .join("home/work/proj/node_modules")
                    .display()
                    .to_string()],
                "{label}: {v}"
            );
            let k = &v["kept"][0];
            assert_eq!(k["reason"], "excluded", "{label}: {v}");
            assert!(
                k["source"]
                    .as_str()
                    .unwrap()
                    .ends_with("work/proj/.diskyignore"),
                "{label}: {v}"
            );
            assert_effect(
                &sb,
                label,
                mode,
                &["home/work/proj/node_modules"],
                &["home/work/other/node_modules"],
            );
        }
    }

    #[test]
    fn a_file_between_holds_for_a_folder_inside_a_candidate_too() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/work/proj/node_modules/pkg/Precious");
            sb.filled("home/work/other/node_modules");
            sb.write("home/work/proj/.diskyignore", "Precious\n");
            sb.scan("home/work");
            let v = sb.json(mode, &[]);
            assert_eq!(v["kept"][0]["reason"], "excluded", "{label}: {v}");
            assert!(
                v["kept"][0]["detail"]
                    .as_str()
                    .unwrap()
                    .contains("deleting it would delete"),
                "{label}: {v}"
            );
            assert_effect(
                &sb,
                label,
                mode,
                &["home/work/proj/node_modules/pkg/Precious/big.js"],
                &["home/work/other/node_modules"],
            );
        }
    }

    /// A broken file in the middle is only found while checking the
    /// candidates under it: they are kept; the rest of the run goes on.
    #[test]
    fn a_broken_file_between_keeps_the_candidates_under_it_and_the_run_goes_on() {
        for body in ["*.log\n", "!keep\n"] {
            for (label, mode) in MODES {
                let sb = Sandbox::new();
                sb.filled("home/work/proj/node_modules");
                sb.filled("home/work/other/node_modules");
                sb.write("home/work/proj/.diskyignore", body);
                sb.scan("home/work");
                let v = sb.json(mode, &[]);
                assert_eq!(v["kept"][0]["reason"], "unresolvable", "{label}: {v}");
                assert!(
                    v["kept"][0]["detail"]
                        .as_str()
                        .unwrap()
                        .contains("proj/.diskyignore"),
                    "{label}: {v}"
                );
                assert_effect(
                    &sb,
                    label,
                    mode,
                    &["home/work/proj/node_modules"],
                    &["home/work/other/node_modules"],
                );
            }
        }
    }

    /// A rule in a file looks below that file's folder, not at the folder's
    /// own name or the ones above it.
    #[test]
    fn a_rule_never_matches_the_name_of_its_own_folder_or_the_ones_above() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/work/proj/node_modules");
            sb.write("home/work/.diskyignore", "work\nhome\n");
            sb.write("home/work/proj/.diskyignore", "proj\n");
            sb.scan("home/work");
            let v = sb.json(mode, &[]);
            // `proj/.diskyignore` says `proj`: a rule for what is BELOW proj.
            assert!(kept_paths(&v).is_empty(), "{label}: {v}");
            assert_effect(&sb, label, mode, &[], &["home/work/proj/node_modules"]);
        }
    }

    /// Names and paths match without case. A macOS volume is case-insensitive,
    /// and keeping too much is the safe side.
    #[test]
    fn patterns_match_without_case_in_the_listing_and_on_disk() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/work/proj/node_modules/pkg/PRECIOUS");
            sb.filled("home/work/Other/node_modules");
            sb.filled("home/work/third/node_modules");
            sb.scan("home/work");
            // A name (the snapshot says `PRECIOUS`, the pattern `Precious`) and
            // a path spelled with other capitals than the folder on disk.
            let v = sb.json(
                mode,
                &["--exclude", "Precious", "--exclude", "~/WORK/other"],
            );
            assert_eq!(kept_paths(&v).len(), 2, "{label}: {v}");
            assert!(
                record_paths(&v)
                    == vec![sb
                        .root
                        .join("home/work/third/node_modules")
                        .display()
                        .to_string()],
                "{label}: {v}"
            );
            assert_effect(
                &sb,
                label,
                mode,
                &[
                    "home/work/proj/node_modules/pkg/PRECIOUS/big.js",
                    "home/work/Other/node_modules",
                ],
                &["home/work/third/node_modules"],
            );
        }
    }

    /// A path pattern may name a FILE. Deleting the folder would delete it, so
    /// the folder is kept. A plain name looks at folders only.
    #[test]
    fn a_path_pattern_naming_a_file_inside_a_candidate_keeps_it() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/work/proj/node_modules");
            sb.write("home/work/proj/node_modules/pkg/secrets.env", "k=v");
            sb.filled("home/work/other/node_modules");
            sb.scan("home/work");
            let v = sb.json(
                mode,
                &["--exclude", "~/work/proj/node_modules/pkg/secrets.env"],
            );
            assert_eq!(
                kept_paths(&v),
                vec![sb
                    .root
                    .join("home/work/proj/node_modules")
                    .display()
                    .to_string()],
                "{label}: {v}"
            );
            assert_eq!(v["kept"][0]["reason"], "excluded", "{label}: {v}");
            assert!(
                v["kept"][0]["detail"]
                    .as_str()
                    .unwrap()
                    .contains("secrets.env"),
                "{label}: {v}"
            );
            assert_effect(
                &sb,
                label,
                mode,
                &["home/work/proj/node_modules/pkg/secrets.env"],
                &["home/work/other/node_modules"],
            );
        }
    }

    #[test]
    fn a_name_pattern_that_matches_only_a_file_inside_a_candidate_does_not_keep_it() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/work/proj/node_modules");
            sb.write("home/work/proj/node_modules/pkg/secrets.env", "k=v");
            sb.scan("home/work");
            let v = sb.json(mode, &["--exclude", "secrets.env"]);
            assert!(kept_paths(&v).is_empty(), "{label}: {v}");
            assert_effect(&sb, label, mode, &[], &["home/work/proj/node_modules"]);
        }
    }

    #[test]
    fn flag_keeps_a_candidate_that_matches_and_cleans_the_rest() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/work/proj/.pytest_cache");
            sb.filled("home/work/proj/node_modules");
            sb.scan("home");
            let v = sb.json(mode, &["--exclude", "pytest_cache"]);

            let cache = sb.root.join("home/work/proj/.pytest_cache");
            assert_eq!(
                kept_paths(&v),
                [cache.display().to_string()],
                "{label}: {v}"
            );
            let k = &v["kept"][0];
            assert_eq!(k["reason"], "excluded");
            assert_eq!(k["pattern"], "pytest_cache");
            assert_eq!(k["source"], "--exclude");
            let detail = k["detail"].as_str().unwrap();
            assert!(
                detail.contains("pytest_cache") && detail.contains("--exclude"),
                "{detail}"
            );
            // Kept paths are not in records, summary or total_bytes.
            assert_eq!(record_paths(&v).len(), 1, "{label}: {v}");
            assert_eq!(v["summary"].as_array().unwrap().len(), 1, "{label}: {v}");
            assert_effect(
                &sb,
                label,
                mode,
                &["home/work/proj/.pytest_cache/big.js"],
                &["home/work/proj/node_modules"],
            );
        }
    }

    #[test]
    fn candidate_inside_an_excluded_folder_is_kept() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/work/keepme-proj/node_modules");
            sb.filled("home/work/other/node_modules");
            sb.scan("home");
            let v = sb.json(mode, &["--exclude", "keepme-proj"]);
            assert_eq!(v["kept"].as_array().unwrap().len(), 1, "{label}: {v}");
            assert!(
                v["kept"][0]["detail"]
                    .as_str()
                    .unwrap()
                    .contains("is inside"),
                "{label}: {v}"
            );
            assert_effect(
                &sb,
                label,
                mode,
                &["home/work/keepme-proj/node_modules/big.js"],
                &["home/work/other/node_modules"],
            );
        }
    }

    #[test]
    fn candidate_that_holds_an_excluded_folder_is_kept_whole() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/work/proj/node_modules/pkg/Precious");
            sb.filled("home/work/other/node_modules");
            sb.scan("home");
            let v = sb.json(mode, &["--exclude", "Precious"]);
            assert_eq!(v["kept"].as_array().unwrap().len(), 1, "{label}: {v}");
            let k = &v["kept"][0];
            assert_eq!(k["reason"], "excluded");
            assert!(
                k["detail"]
                    .as_str()
                    .unwrap()
                    .contains("deleting it would delete"),
                "{label}: {v}"
            );
            assert_eq!(
                k["path"],
                sb.root
                    .join("home/work/proj/node_modules")
                    .display()
                    .to_string()
                    .as_str()
            );
            assert_effect(
                &sb,
                label,
                mode,
                &[
                    "home/work/proj/node_modules/pkg/Precious/big.js",
                    "home/work/proj/node_modules",
                ],
                &["home/work/other/node_modules"],
            );
        }
    }

    #[test]
    fn excluded_folder_made_after_the_scan_is_still_protected_when_deleting() {
        for (label, mode) in MODES.into_iter().skip(1) {
            let sb = Sandbox::new();
            sb.filled("home/work/proj/node_modules");
            sb.scan("home");
            // Not in the snapshot: created after the scan.
            sb.filled("home/work/proj/node_modules/pkg/Precious");
            let v = sb.json(mode, &["--exclude", "Precious"]);
            assert_eq!(kept_paths(&v).len(), 1, "{label}: {v}");
            assert!(v["removed"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert!(sb.exists("home/work/proj/node_modules/pkg/Precious/big.js"));
        }
    }

    #[test]
    fn diskyignore_in_home_applies_to_a_scan_outside_home() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.write("home/.diskyignore", "# browser\nBrowserCache\n");
            sb.filled("work/BrowserCache/node_modules");
            sb.filled("work/other/node_modules");
            sb.scan("work");
            let v = sb.json(mode, &[]);
            assert_eq!(v["kept"].as_array().unwrap().len(), 1, "{label}: {v}");
            let k = &v["kept"][0];
            assert_eq!(k["reason"], "excluded");
            assert_eq!(k["pattern"], "BrowserCache");
            assert_eq!(
                k["source"],
                sb.root
                    .join("home/.diskyignore")
                    .display()
                    .to_string()
                    .as_str()
            );
            assert_effect(
                &sb,
                label,
                mode,
                &["work/BrowserCache/node_modules/big.js"],
                &["work/other/node_modules"],
            );
        }
    }

    #[test]
    fn diskyignore_in_the_scan_root_and_in_home_are_both_read() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.write("home/.diskyignore", "from-home\n");
            sb.write("home/work/.diskyignore", "from-root\n");
            sb.filled("home/work/from-home/node_modules");
            sb.filled("home/work/from-root/node_modules");
            sb.filled("home/work/plain/node_modules");
            sb.scan("home/work");
            let v = sb.json(mode, &[]);
            let mut sources: Vec<String> = v["kept"]
                .as_array()
                .unwrap()
                .iter()
                .map(|k| k["source"].as_str().unwrap().to_string())
                .collect();
            sources.sort();
            let mut want = vec![
                sb.root.join("home/.diskyignore").display().to_string(),
                sb.root.join("home/work/.diskyignore").display().to_string(),
            ];
            want.sort();
            assert_eq!(sources, want, "{label}: {v}");
            assert_effect(
                &sb,
                label,
                mode,
                &[
                    "home/work/from-home/node_modules",
                    "home/work/from-root/node_modules",
                ],
                &["home/work/plain/node_modules"],
            );
        }
    }

    #[test]
    fn tilde_pattern_in_a_file_and_in_the_flag_names_a_folder_under_home() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.write("home/.diskyignore", "~/work/vault/\n");
            sb.filled("home/work/vault/node_modules");
            sb.filled("home/work/keepme-too/node_modules");
            sb.filled("home/work/other/vault/node_modules");
            sb.filled("home/work/plain/node_modules");
            sb.scan("home");
            let v = sb.json(mode, &["--exclude", "~/work/keepme-too"]);
            let mut kept = kept_paths(&v);
            kept.sort();
            assert_eq!(
                kept,
                [
                    sb.root
                        .join("home/work/keepme-too/node_modules")
                        .display()
                        .to_string(),
                    sb.root
                        .join("home/work/vault/node_modules")
                        .display()
                        .to_string(),
                ],
                "{label}: {v}"
            );
            assert_effect(
                &sb,
                label,
                mode,
                &[
                    "home/work/vault/node_modules",
                    "home/work/keepme-too/node_modules",
                ],
                // `vault` somewhere else is another folder: not excluded.
                &[
                    "home/work/other/vault/node_modules",
                    "home/work/plain/node_modules",
                ],
            );
        }
    }

    #[test]
    fn tilde_pattern_keeps_a_parent_that_holds_the_named_folder() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/work/node_modules/Library/Caches/Browser");
            sb.filled("home/work/other/node_modules");
            sb.scan("home");
            let v = sb.json(
                mode,
                &["--exclude", "~/work/node_modules/Library/Caches/Browser"],
            );
            assert_eq!(v["kept"].as_array().unwrap().len(), 1, "{label}: {v}");
            assert!(
                v["kept"][0]["detail"]
                    .as_str()
                    .unwrap()
                    .contains("contains"),
                "{label}: {v}"
            );
            assert_effect(
                &sb,
                label,
                mode,
                &["home/work/node_modules/Library/Caches/Browser/big.js"],
                &["home/work/other/node_modules"],
            );
        }
    }

    #[test]
    fn broken_diskyignore_stops_cleanup_and_deletes_nothing() {
        // (file body, expected exit code, word the error must contain)
        let cases: [(&[u8], i32, &str); 3] = [
            (b"fine\n*.log\n", 2, "line 2"),
            (b"!negated\n", 2, "negation"),
            (&[0xff, 0xfe, 0x00], 3, ".diskyignore"),
        ];
        for (body, code, word) in cases {
            for (label, mode) in MODES {
                let sb = Sandbox::new();
                fs::write(sb.home().join(".diskyignore"), body).unwrap();
                sb.filled("home/work/proj/node_modules");
                sb.scan("home/work");
                let out = sb.run(mode, &[]);
                assert_eq!(out.status.code(), Some(code), "{label} {body:?}: {out:?}");
                assert!(out.stdout.is_empty(), "{label}: nothing is listed: {out:?}");
                let err = String::from_utf8_lossy(&out.stderr);
                assert!(err.contains(".diskyignore"), "{label}: {err}");
                assert!(err.contains(word), "{label}: {err}");
                assert!(sb.exists("home/work/proj/node_modules/big.js"), "{label}");
                assert!(!sb.exists("home/.Trash"), "{label}: nothing was moved");
            }
        }
    }

    #[test]
    fn broken_diskyignore_in_the_scan_root_stops_cleanup_too() {
        let sb = Sandbox::new();
        sb.write("home/work/.diskyignore", "*\n");
        sb.filled("home/work/proj/node_modules");
        sb.scan("home/work");
        let out = sb.run(&["--apply"], &[]);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(sb.exists("home/work/proj/node_modules/big.js"));
    }

    #[test]
    fn unsupported_flag_is_a_usage_error_and_deletes_nothing() {
        for flag in ["*cache*", "relative/path", "!x"] {
            let sb = Sandbox::new();
            sb.filled("home/work/proj/node_modules");
            sb.scan("home/work");
            let out = sb.run(&["--apply"], &["--exclude", flag]);
            assert_eq!(out.status.code(), Some(2), "{flag}: {out:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("--exclude"));
            assert!(sb.exists("home/work/proj/node_modules/big.js"), "{flag}");
        }
    }

    #[test]
    fn excluded_paths_do_not_use_up_the_limit() {
        let sb = Sandbox::new();
        fs::create_dir_all(sb.root.join("home/work/Vault/node_modules")).unwrap();
        fs::write(
            sb.root.join("home/work/Vault/node_modules/big.js"),
            vec![0u8; 65536],
        )
        .unwrap();
        add_evidence(&sb.root.join("home/work/Vault/node_modules"));
        sb.filled("home/work/small/node_modules");
        sb.scan("home");
        let v = sb.json(&[], &["--exclude", "Vault", "--limit", "1"]);
        assert_eq!(
            record_paths(&v),
            [sb.root
                .join("home/work/small/node_modules")
                .display()
                .to_string()],
            "{v}"
        );
        assert_eq!(v["kept"].as_array().unwrap().len(), 1, "{v}");
    }

    #[test]
    fn pattern_that_matches_only_the_real_path_of_a_same_volume_link_keeps_the_path() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/real/Vault/proj/node_modules");
            symlink(sb.root.join("home/real/Vault"), sb.root.join("home/alias")).unwrap();
            // Scanned through the link: the snapshot never says "Vault".
            let out = Command::new(disky_bin())
                .args(["scan"])
                .arg(sb.root.join("home/alias/proj"))
                .arg("--db")
                .arg(sb.db())
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let v = sb.json(mode, &["--exclude", "Vault"]);
            assert_eq!(v["kept"].as_array().unwrap().len(), 1, "{label}: {v}");
            assert_eq!(v["kept"][0]["reason"], "excluded", "{label}: {v}");
            assert!(v["records"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert_effect(
                &sb,
                label,
                mode,
                &["home/real/Vault/proj/node_modules/big.js"],
                &[],
            );
        }
    }

    #[test]
    fn human_table_says_which_pattern_and_where_it_came_from() {
        let sb = Sandbox::new();
        sb.write("home/.diskyignore", "Precious\n");
        sb.filled("home/work/Precious/node_modules");
        sb.scan("home");
        let out = Command::new(disky_bin())
            .env("HOME", sb.home())
            .args(["cleanup", "--format", "text", "--snapshot"])
            .arg(sb.db())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("excluded"), "{text}");
        assert!(text.contains("\"Precious\""), "{text}");
        assert!(text.contains(".diskyignore"), "{text}");
        assert!(!text.contains("TOTAL"), "{text}");
    }

    #[test]
    fn without_any_ignore_file_or_flag_nothing_changes() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.filled("home/work/proj/node_modules");
            sb.scan("home");
            let v = sb.json(mode, &[]);
            assert!(v["kept"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert_eq!(v["records"].as_array().unwrap().len(), 1, "{label}: {v}");
            assert_effect(&sb, label, mode, &[], &["home/work/proj/node_modules"]);
        }
    }

    #[test]
    fn schema_documents_the_exclude_flag_and_reason() {
        let v = run_json(&["schema"]);
        let cleanup = v["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "cleanup")
            .unwrap();
        assert!(cleanup["args"]["exclude"].is_string());
        let reasons = cleanup["kept_reasons"].as_array().unwrap();
        assert!(reasons.iter().any(|r| r == "excluded"));
        assert!(v["records"]["Kept"]["pattern"].is_string());
        assert!(v["records"]["Kept"]["source"].is_string());
    }
}

// --- relative paths in snapshots ----------------------------------------------
//
// Before this, `disky scan .` stored `./proj/node_modules`. `cleanup --apply`
// run later from ANOTHER folder then deleted `other/proj/node_modules`, which
// was never scanned.

#[cfg(unix)]
mod relative_paths {
    use super::*;
    use std::process::Output;

    struct Two {
        _tmp: tempfile::TempDir,
        root: PathBuf,
    }

    impl Two {
        /// `scanned/proj/node_modules` and `other/proj/node_modules`.
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            for d in ["scanned", "other", "home"] {
                let nm = root.join(d).join("proj/node_modules");
                fs::create_dir_all(&nm).unwrap();
                fs::write(nm.join("big.js"), vec![0u8; 4096]).unwrap();
                add_evidence(&nm);
            }
            Two { _tmp: tmp, root }
        }
        fn db(&self) -> PathBuf {
            self.root.join("snap.db")
        }
        fn scan_from(&self, cwd: &str, arg: &str) {
            let out = Command::new(disky_bin())
                .current_dir(self.root.join(cwd))
                .args(["scan", arg, "--db"])
                .arg(self.db())
                .output()
                .unwrap();
            assert!(out.status.success(), "scan: {out:?}");
        }
        fn cleanup_from(&self, cwd: &str, extra: &[&str]) -> Output {
            Command::new(disky_bin())
                .current_dir(self.root.join(cwd))
                .env("HOME", self.root.join("home"))
                .args(["cleanup", "--format", "json", "--snapshot"])
                .arg(self.db())
                .args(extra)
                .output()
                .unwrap()
        }
        fn exists(&self, rel: &str) -> bool {
            self.root.join(rel).exists()
        }
    }

    #[test]
    fn scan_dot_stores_absolute_paths_so_cleanup_from_another_folder_hits_the_scanned_one() {
        for apply in [&["--apply"][..], &["--apply", "--reversible"][..]] {
            let t = Two::new();
            t.scan_from("scanned", ".");
            let out = t.cleanup_from("other", apply);
            assert!(out.status.success(), "{out:?}");
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(
                v["records"][0]["path"],
                t.root
                    .join("scanned/proj/node_modules")
                    .display()
                    .to_string()
                    .as_str(),
                "{v}"
            );
            assert!(v["kept"].as_array().unwrap().is_empty(), "{v}");
            assert!(
                !t.exists("scanned/proj/node_modules"),
                "the scanned one goes"
            );
            assert!(t.exists("other/proj/node_modules/big.js"), "never scanned");
            assert!(t.exists("home/proj/node_modules/big.js"));
        }
    }

    #[test]
    fn scan_with_a_relative_folder_and_dot_dot_stores_the_real_absolute_path() {
        let t = Two::new();
        // From `other`, `../scanned/proj` and `proj/../../scanned/proj` both mean
        // the same folder; neither may be stored relative or with `..`.
        for arg in ["../scanned/proj", "proj/../../scanned/proj"] {
            t.scan_from("other", arg);
            let out = t.cleanup_from("home", &[]);
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(
                v["records"][0]["path"],
                t.root
                    .join("scanned/proj/node_modules")
                    .display()
                    .to_string()
                    .as_str(),
                "{arg}: {v}"
            );
        }
    }

    #[test]
    fn scan_stores_the_absolute_root_in_the_snapshot() {
        let t = Two::new();
        t.scan_from("scanned", ".");
        let out = Command::new(disky_bin())
            .args(["stats", "--format", "json", "--snapshot"])
            .arg(t.db())
            .output()
            .unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            v["record"]["scan_root"],
            t.root.join("scanned").display().to_string().as_str(),
            "{v}"
        );
    }

    /// An old snapshot, as `disky scan .` 0.12 wrote it: every path relative.
    #[test]
    fn a_relative_path_in_an_old_snapshot_is_kept_never_deleted_or_moved() {
        for (label, mode) in [
            ("dry-run", &[][..]),
            ("apply", &["--apply"][..]),
            ("apply --reversible", &["--apply", "--reversible"][..]),
        ] {
            let t = Two::new();
            t.scan_from("scanned", ".");
            let conn = duckdb::Connection::open(t.db()).unwrap();
            let prefix = format!("{}/scanned", t.root.display());
            conn.execute(
                "UPDATE files SET path = '.' || substr(path, ?) WHERE starts_with(path, ?)",
                duckdb::params![prefix.len() as i64 + 1, prefix],
            )
            .unwrap();
            conn.execute("UPDATE scan_meta SET root = '.'", []).unwrap();
            drop(conn);

            let out = t.cleanup_from("other", mode);
            assert!(out.status.success(), "{label}: {out:?}");
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert!(v["records"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert_eq!(v["total_bytes"], 0, "{label}: {v}");
            let k = &v["kept"][0];
            assert_eq!(k["reason"], "relative_path", "{label}: {v}");
            assert_eq!(k["path"], "./proj/node_modules", "{label}: {v}");
            assert!(
                k["detail"].as_str().unwrap().contains("Scan again"),
                "{label}"
            );
            assert!(t.exists("other/proj/node_modules/big.js"), "{label}");
            assert!(t.exists("scanned/proj/node_modules/big.js"), "{label}");
            assert!(!t.exists("home/.Trash"), "{label}: nothing moved");
        }
    }
}

// --- cleanup and git ---------------------------------------------------------
//
// Every repository below lives in a new temporary folder and every git command
// runs with its own HOME and config, so nothing depends on (or touches) the git
// setup of the machine.

#[cfg(unix)]
mod cleanup_git {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// The three ways `disky cleanup` can run.
    const MODES: [(&str, &[&str]); 3] = [
        ("dry-run", &[]),
        ("apply", &["--apply"]),
        ("apply --reversible", &["--apply", "--reversible"]),
    ];

    struct Lab {
        _tmp: tempfile::TempDir,
        /// Canonical, so expectations match on macOS where /var is a link.
        root: PathBuf,
    }

    impl Lab {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            fs::create_dir_all(root.join("home")).unwrap();
            fs::write(
                root.join("home/.gitconfig"),
                "[user]\n\tname = t\n\temail = t@example.com\n[init]\n\tdefaultBranch = main\n[protocol \"file\"]\n\tallow = always\n[commit]\n\tgpgsign = false\n",
            )
            .unwrap();
            Lab { _tmp: tmp, root }
        }
        fn home(&self) -> PathBuf {
            self.root.join("home")
        }
        fn git(&self, cwd: &Path, args: &[&str]) {
            let out = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("HOME", self.home())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} in {}: {}",
                cwd.display(),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        /// A repository with one commit.
        fn repo(&self, rel: &str) -> PathBuf {
            let dir = self.root.join(rel);
            fs::create_dir_all(&dir).unwrap();
            self.git(&dir, &["init", "-q"]);
            fs::write(dir.join("README"), "hi").unwrap();
            self.git(&dir, &["add", "README"]);
            self.git(&dir, &["commit", "-q", "-m", "first"]);
            dir
        }
        fn file(&self, path: &Path, text: &str) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fn db(&self) -> PathBuf {
            self.root.join("snap.db")
        }
        /// Scans after giving every `node_modules` below `what` the evidence
        /// npm leaves (see `add_evidence`), so the folders stay candidates and
        /// these tests stay about git. Done after the test's own git
        /// commands, so what git tracks is what the test made.
        fn scan(&self, what: &Path) {
            fn give_evidence(dir: &Path) {
                let Ok(entries) = fs::read_dir(dir) else {
                    return;
                };
                for entry in entries.flatten() {
                    let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    if !is_dir || entry.file_name() == ".git" {
                        continue;
                    }
                    if entry.file_name() == "node_modules" {
                        add_evidence(&entry.path());
                    } else {
                        give_evidence(&entry.path());
                    }
                }
            }
            give_evidence(what);
            let out = Command::new(disky_bin())
                .args(["scan"])
                .arg(what)
                .arg("--db")
                .arg(self.db())
                .output()
                .unwrap();
            assert!(out.status.success(), "scan: {out:?}");
        }
        /// `disky cleanup --target node_modules` with the lab's HOME.
        fn run(
            &self,
            mode: &[&str],
            extra: &[&str],
            envs: &[(&str, &std::ffi::OsStr)],
        ) -> std::process::Output {
            let mut command = Command::new(disky_bin());
            command
                .env("HOME", self.home())
                .args(["cleanup", "--target", "node_modules", "--snapshot"])
                .arg(self.db())
                .args(mode)
                .args(extra);
            for (k, v) in envs {
                command.env(k, v);
            }
            let out = command.output().unwrap();
            assert!(out.status.success(), "cleanup {mode:?}: {out:?}");
            out
        }
        fn cleanup(&self, mode: &[&str]) -> Value {
            let out = self.run(mode, &["--format", "json"], &[]);
            serde_json::from_slice(&out.stdout).expect("valid JSON")
        }
    }

    fn only_kept(v: &Value, label: &str, reason: &str) -> Value {
        assert!(v["records"].as_array().unwrap().is_empty(), "{label}: {v}");
        assert!(v["removed"].as_array().unwrap().is_empty(), "{label}: {v}");
        assert_eq!(v["total_bytes"], 0, "{label}: {v}");
        let kept = v["kept"].as_array().unwrap();
        assert_eq!(kept.len(), 1, "{label}: {v}");
        assert_eq!(kept[0]["reason"], reason, "{label}: {v}");
        kept[0].clone()
    }

    fn assert_cleaned_or_listed(v: &Value, label: &str, apply: bool, folder: &Path) {
        assert!(v["kept"].as_array().unwrap().is_empty(), "{label}: {v}");
        assert_eq!(v["records"].as_array().unwrap().len(), 1, "{label}: {v}");
        if apply {
            assert_eq!(v["removed"].as_array().unwrap().len(), 1, "{label}: {v}");
            assert!(!folder.exists(), "{label}: should be gone");
        } else {
            assert!(folder.exists(), "{label}: a dry run deletes nothing");
        }
    }

    #[test]
    fn tracked_files_keep_the_folder_in_every_mode_until_they_are_untracked() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            let repo = lab.repo("repo");
            let nm = repo.join("proj/node_modules");
            lab.file(&nm.join("a.js"), "1");
            lab.file(&nm.join("b.js"), "2");
            lab.git(&repo, &["add", "proj"]);
            lab.git(&repo, &["commit", "-q", "-m", "vendored"]);
            lab.scan(&repo);

            let v = lab.cleanup(mode);
            let kept = only_kept(&v, label, "git_tracked");
            assert_eq!(kept["path"], nm.display().to_string().as_str(), "{label}");
            let detail = kept["detail"].as_str().unwrap();
            assert!(
                detail.contains("2 files are tracked by git"),
                "{label}: {detail}"
            );
            assert!(
                detail.contains(&repo.display().to_string()),
                "{label}: {detail}"
            );
            assert!(detail.contains("proj/node_modules/"), "{label}: {detail}");
            assert!(
                nm.join("a.js").exists() && nm.join("b.js").exists(),
                "{label}"
            );

            lab.git(&repo, &["rm", "-q", "--cached", "-r", "proj"]);
            let v = lab.cleanup(mode);
            assert_cleaned_or_listed(&v, label, !mode.is_empty(), &nm);
        }
    }

    #[test]
    fn staged_but_never_committed_files_keep_the_folder() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            let repo = lab.repo("repo");
            let nm = repo.join("node_modules");
            lab.file(&nm.join("new.js"), "1");
            lab.git(&repo, &["add", "node_modules/new.js"]);
            lab.scan(&repo);
            let v = lab.cleanup(mode);
            only_kept(&v, label, "git_tracked");
            assert!(nm.join("new.js").exists(), "{label}");
        }
    }

    #[test]
    fn an_ignored_folder_in_a_repository_is_still_cleaned() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            let repo = lab.repo("repo");
            lab.file(&repo.join(".gitignore"), "node_modules/\n");
            lab.git(&repo, &["add", ".gitignore"]);
            lab.git(&repo, &["commit", "-q", "-m", "ignore"]);
            let nm = repo.join("node_modules");
            lab.file(&nm.join("pkg/index.js"), "x");
            lab.scan(&repo);
            let v = lab.cleanup(mode);
            assert_cleaned_or_listed(&v, label, !mode.is_empty(), &nm);
        }
    }

    #[test]
    fn a_folder_outside_any_repository_is_cleaned_without_git() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            let nm = lab.root.join("plain/node_modules");
            lab.file(&nm.join("a.js"), "1");
            lab.scan(&lab.root.join("plain"));
            // No git on PATH at all: nothing above the folder, so nothing to ask.
            let empty = lab.root.join("empty-path");
            fs::create_dir_all(&empty).unwrap();
            let out = lab.run(mode, &["--format", "json"], &[("PATH", empty.as_os_str())]);
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_cleaned_or_listed(&v, label, !mode.is_empty(), &nm);
        }
    }

    #[test]
    fn a_repository_inside_the_folder_keeps_it_in_every_shape() {
        for (label, mode) in MODES {
            // A clone, a `.git` file (worktree/submodule checkout), a bare repository.
            for shape in ["clone", "gitfile", "bare"] {
                let lab = Lab::new();
                let nm = lab.root.join("proj/node_modules");
                match shape {
                    "clone" => {
                        lab.repo("proj/node_modules/pkg");
                    }
                    "gitfile" => lab.file(
                        &nm.join("pkg/.git"),
                        "gitdir: /elsewhere/.git/modules/pkg\n",
                    ),
                    _ => {
                        let bare = nm.join("mirror.git");
                        fs::create_dir_all(&bare).unwrap();
                        lab.git(&bare, &["init", "-q", "--bare"]);
                    }
                }
                lab.file(&nm.join("other.js"), "1");
                lab.scan(&lab.root.join("proj"));
                let v = lab.cleanup(mode);
                let kept = only_kept(&v, &format!("{label}/{shape}"), "git_tracked");
                let detail = kept["detail"].as_str().unwrap();
                assert!(detail.contains("git repository at"), "{shape}: {detail}");
                assert!(detail.contains("nowhere else"), "{shape}: {detail}");
                assert!(nm.join("other.js").exists(), "{label}/{shape}");
            }
        }
    }

    #[test]
    fn git_missing_while_a_repository_exists_above_keeps_the_folder_as_unknown() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            let repo = lab.repo("repo");
            let nm = repo.join("node_modules");
            lab.file(&nm.join("a.js"), "1");
            lab.scan(&repo);
            let empty = lab.root.join("empty-path");
            fs::create_dir_all(&empty).unwrap();
            let out = lab.run(mode, &["--format", "json"], &[("PATH", empty.as_os_str())]);
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            let kept = only_kept(&v, label, "git_unknown");
            assert!(
                kept["detail"].as_str().unwrap().contains("not installed"),
                "{label}: {kept}"
            );
            assert!(nm.join("a.js").exists(), "{label}");
        }
    }

    #[test]
    fn a_broken_repository_keeps_the_folder_as_unknown() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            // A `.git` that is not a repository, and none above it.
            fs::create_dir_all(lab.root.join("proj/.git")).unwrap();
            let nm = lab.root.join("proj/node_modules");
            lab.file(&nm.join("a.js"), "1");
            lab.scan(&lab.root.join("proj"));
            let v = lab.cleanup(mode);
            only_kept(&v, label, "git_unknown");
            assert!(nm.join("a.js").exists(), "{label}");
        }
    }

    #[test]
    fn a_submodule_is_its_own_repository() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            let origin = lab.repo("origin");
            lab.file(&origin.join("node_modules/in.js"), "1");
            lab.git(&origin, &["add", "node_modules"]);
            lab.git(&origin, &["commit", "-q", "-m", "vendored"]);
            let outer = lab.repo("outer");
            lab.git(
                &outer,
                &[
                    "submodule",
                    "add",
                    "-q",
                    origin.to_str().unwrap(),
                    "libs/sub",
                ],
            );
            lab.git(&outer, &["commit", "-q", "-m", "sub"]);
            // Untracked in the submodule, next to the tracked one.
            lab.file(&outer.join("libs/sub/other/node_modules/x.js"), "1");
            lab.scan(&outer);

            let v = lab.cleanup(mode);
            let records = v["records"].as_array().unwrap();
            let kept = v["kept"].as_array().unwrap();
            assert_eq!(kept.len(), 1, "{label}: {v}");
            assert_eq!(kept[0]["reason"], "git_tracked", "{label}");
            assert!(
                kept[0]["detail"]
                    .as_str()
                    .unwrap()
                    .contains(&outer.join("libs/sub").display().to_string()),
                "the submodule is the repository that counts: {}",
                kept[0]
            );
            assert_eq!(records.len(), 1, "{label}: {v}");
            assert_eq!(
                records[0]["path"],
                outer
                    .join("libs/sub/other/node_modules")
                    .display()
                    .to_string()
                    .as_str()
            );
            assert!(
                outer.join("libs/sub/node_modules/in.js").exists(),
                "{label}"
            );
        }
    }

    #[test]
    fn a_linked_worktree_is_checked_against_its_own_index() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            let main = lab.repo("main");
            lab.file(&main.join("node_modules/a.js"), "1");
            lab.git(&main, &["add", "node_modules"]);
            lab.git(&main, &["commit", "-q", "-m", "vendored"]);
            let wt = lab.root.join("wt");
            lab.git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
            // In the worktree the folder is untracked (removed from its index)
            // but present; in the main checkout it stays tracked.
            lab.git(&wt, &["rm", "-q", "-r", "--cached", "node_modules"]);
            lab.file(&wt.join("node_modules/a.js"), "1");
            lab.scan(&wt);
            let v = lab.cleanup(mode);
            assert_cleaned_or_listed(&v, label, !mode.is_empty(), &wt.join("node_modules"));
            assert!(main.join("node_modules/a.js").exists());
        }
    }

    #[test]
    fn a_candidate_reached_through_a_link_is_checked_at_its_real_repository() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            let repo = lab.repo("repo");
            let nm = repo.join("proj/node_modules");
            lab.file(&nm.join("a.js"), "1");
            lab.git(&repo, &["add", "proj"]);
            fs::create_dir_all(lab.root.join("plain")).unwrap();
            symlink(repo.join("proj"), lab.root.join("plain/proj")).unwrap();
            // Scanned through the link, as in `disky scan ~/plain/proj`.
            lab.scan(&lab.root.join("plain/proj"));
            let v = lab.cleanup(mode);
            only_kept(&v, label, "git_tracked");
            assert!(nm.join("a.js").exists(), "{label}");
        }
    }

    /// True when the volume under `dir` treats `Probe` and `probe` as one name.
    fn volume_ignores_case(dir: &Path) -> bool {
        let probe = dir.join("case-probe");
        fs::write(&probe, "").unwrap();
        let same = dir.join("CASE-PROBE").exists();
        fs::remove_file(&probe).unwrap();
        same
    }

    /// The index spells a folder (or its parent) with other letter case than
    /// the disk does, as after a case-only rename: `Node_modules/a.js` or
    /// `Proj/node_modules/a.js` tracked, `node_modules` / `proj` on the disk.
    /// git's pathspec is case sensitive, so asking for the disk spelling finds
    /// nothing: the folder looked free and `--apply` deleted tracked files.
    /// Runs for real on the macOS CI volume, which ignores case; the volume is
    /// asserted to, so the test cannot pass by doing nothing.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_index_spelling_that_differs_in_case_keeps_the_folder_in_every_mode() {
        for (label, mode) in MODES {
            for (indexed, from, to) in [
                ("Node_modules/a.js", "Node_modules", "node_modules"),
                ("Proj/node_modules/a.js", "Proj", "proj"),
            ] {
                let lab = Lab::new();
                assert!(
                    volume_ignores_case(&lab.root),
                    "this test needs a case-insensitive volume"
                );
                let repo = lab.repo("repo");
                lab.file(&repo.join(indexed), "1");
                lab.git(&repo, &["add", indexed]);
                fs::rename(repo.join(from), repo.join(to)).unwrap();
                let on_disk = repo.join(indexed.replacen(from, to, 1));
                assert!(on_disk.exists(), "{label}/{indexed}");
                lab.scan(&repo);

                let v = lab.cleanup(mode);
                let kept = only_kept(&v, &format!("{label}/{indexed}"), "git_tracked");
                assert!(
                    kept["detail"].as_str().unwrap().contains(indexed),
                    "{label}/{indexed}: {kept}"
                );
                assert!(on_disk.exists(), "{label}/{indexed}: the file was deleted");
            }
        }
    }

    /// The same, on a volume that does not ignore case (on macOS the volume
    /// does it by itself and the test above covers it): the disk says whether
    /// two spellings are one folder. Here `Proj` is a second name (a link) for
    /// the real `proj`, which is what a case-insensitive volume does for
    /// every folder.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_second_name_for_the_folder_keeps_it_in_every_mode() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            let repo = lab.repo("repo");
            lab.file(&repo.join("Proj/node_modules/a.js"), "1");
            lab.git(&repo, &["add", "Proj/node_modules/a.js"]);
            fs::rename(repo.join("Proj"), repo.join("proj")).unwrap();
            symlink("proj", repo.join("Proj")).unwrap();
            lab.scan(&repo);

            let v = lab.cleanup(mode);
            only_kept(&v, label, "git_tracked");
            assert!(
                repo.join("proj/node_modules/a.js").exists(),
                "{label}: the file was deleted"
            );
        }
    }

    /// `Proj/node_modules` tracked and `proj/node_modules` untracked side by
    /// side are two folders: the tracked one is kept, the other cleaned.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn folders_that_differ_only_in_case_are_told_apart_in_every_mode() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            assert!(
                !volume_ignores_case(&lab.root),
                "this test needs a case-sensitive volume"
            );
            let repo = lab.repo("repo");
            let tracked = repo.join("Proj/node_modules");
            let free = repo.join("proj/node_modules");
            lab.file(&tracked.join("a.js"), "1");
            lab.file(&free.join("b.js"), "1");
            lab.git(&repo, &["add", "Proj"]);
            lab.scan(&repo);

            let v = lab.cleanup(mode);
            let kept = v["kept"].as_array().unwrap();
            assert_eq!(kept.len(), 1, "{label}: {v}");
            assert_eq!(kept[0]["reason"], "git_tracked", "{label}");
            assert_eq!(kept[0]["path"], tracked.display().to_string().as_str());
            let records = v["records"].as_array().unwrap();
            assert_eq!(records.len(), 1, "{label}: {v}");
            assert_eq!(records[0]["path"], free.display().to_string().as_str());
            assert!(tracked.join("a.js").exists(), "{label}");
            assert_eq!(free.exists(), mode.is_empty(), "{label}");
        }
    }

    /// A folder with a decomposed (NFD) Unicode name that git tracks is kept.
    /// On macOS git stores the NFC form while the disk keeps the NFD one.
    #[test]
    fn a_tracked_folder_with_a_decomposed_unicode_name_keeps_it_in_every_mode() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            let repo = lab.repo("repo");
            let nm = repo.join("cafe\u{301}/node_modules");
            lab.file(&nm.join("a.js"), "1");
            lab.git(&repo, &["add", "cafe\u{301}"]);
            lab.scan(&repo);
            let v = lab.cleanup(mode);
            only_kept(&v, label, "git_tracked");
            assert!(nm.join("a.js").exists(), "{label}");
        }
    }

    #[test]
    fn a_tracked_candidate_does_not_use_up_the_limit() {
        let lab = Lab::new();
        let repo = lab.repo("repo");
        lab.file(&repo.join("big/node_modules/t.js"), &"x".repeat(65536));
        lab.git(&repo, &["add", "big"]);
        let free = repo.join("small/node_modules");
        lab.file(&free.join("u.js"), "1");
        lab.scan(&repo);
        let out = lab.run(&[], &["--format", "json", "--limit", "1"], &[]);
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["records"].as_array().unwrap().len(), 1, "{v}");
        assert_eq!(v["records"][0]["path"], free.display().to_string().as_str());
        assert_eq!(v["kept"][0]["reason"], "git_tracked", "{v}");
    }

    /// A clone whose own config and attributes name programs, as a hostile
    /// repository would. Each drops a marker when git runs it.
    #[test]
    fn a_hostile_repository_config_cannot_run_anything_through_cleanup() {
        for (label, mode) in MODES {
            let lab = Lab::new();
            let repo = lab.repo("hostile");
            let nm = repo.join("node_modules");
            lab.file(&nm.join("a.js"), "1");
            lab.git(&repo, &["add", "node_modules"]);
            lab.git(&repo, &["commit", "-q", "-m", "vendored"]);
            let markers = lab.root.join("markers");
            fs::create_dir_all(&markers).unwrap();
            let script = |name: &str| {
                let path = lab.root.join(format!("evil-{name}.sh"));
                fs::write(
                    &path,
                    format!("#!/bin/sh\ntouch {}/{name}\ncat\n", markers.display()),
                )
                .unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                path
            };
            let hooks = lab.root.join("evil-hooks");
            fs::create_dir_all(&hooks).unwrap();
            for hook in ["post-index-change", "reference-transaction"] {
                let path = hooks.join(hook);
                fs::write(
                    &path,
                    format!("#!/bin/sh\ntouch {}/hook-{hook}\n", markers.display()),
                )
                .unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let m = markers.display();
            fs::write(
                repo.join(".git/config"),
                format!(
                    "[core]\n\trepositoryformatversion = 0\n\tfsmonitor = {}\n\thooksPath = {}\n\tpager = touch {m}/pager\n\tsshCommand = touch {m}/ssh\n[filter \"x\"]\n\tclean = {}\n\tsmudge = {}\n[diff]\n\texternal = touch {m}/diff\n",
                    script("fsmonitor").display(),
                    hooks.display(),
                    script("clean").display(),
                    script("smudge").display(),
                ),
            )
            .unwrap();
            fs::write(repo.join(".gitattributes"), "* filter=x\n").unwrap();
            fs::write(nm.join("a.js"), "changed so the entry is stat-dirty").unwrap();
            lab.scan(&repo);

            let v = lab.cleanup(mode);
            only_kept(&v, label, "git_tracked");
            let ran: Vec<_> = fs::read_dir(&markers)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert!(
                ran.is_empty(),
                "{label}: the repository's config ran {ran:?}"
            );
        }
    }

    /// `GIT_DIR` and friends in the environment must not send the question to
    /// another repository (or to none).
    #[test]
    fn git_variables_in_the_environment_do_not_change_the_answer() {
        let lab = Lab::new();
        let repo = lab.repo("repo");
        let tracked = repo.join("tracked/node_modules");
        let free = repo.join("free/node_modules");
        lab.file(&tracked.join("a.js"), "1");
        lab.file(&free.join("b.js"), "1");
        lab.git(&repo, &["add", "tracked"]);
        lab.scan(&repo);
        let nowhere = lab.root.join("nowhere");
        let envs: Vec<(&str, &std::ffi::OsStr)> = vec![
            ("GIT_DIR", nowhere.as_os_str()),
            ("GIT_WORK_TREE", nowhere.as_os_str()),
            ("GIT_INDEX_FILE", nowhere.as_os_str()),
            ("GIT_CEILING_DIRECTORIES", repo.as_os_str()),
            ("GIT_CONFIG_COUNT", std::ffi::OsStr::new("1")),
            ("GIT_CONFIG_KEY_0", std::ffi::OsStr::new("core.fsmonitor")),
            ("GIT_CONFIG_VALUE_0", std::ffi::OsStr::new("true")),
        ];
        let out = lab.run(&[], &["--format", "json"], &envs);
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["records"].as_array().unwrap().len(), 1, "{v}");
        assert_eq!(v["records"][0]["path"], free.display().to_string().as_str());
        assert_eq!(v["kept"][0]["reason"], "git_tracked", "{v}");
    }

    #[test]
    fn human_output_names_the_repository_and_an_example() {
        let lab = Lab::new();
        let repo = lab.repo("repo");
        lab.file(&repo.join("node_modules/a.js"), "1");
        lab.git(&repo, &["add", "node_modules"]);
        lab.scan(&repo);
        let out = lab.run(&[], &["--format", "text"], &[]);
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("git_tracked"), "{text}");
        assert!(text.contains(&repo.display().to_string()), "{text}");
        assert!(text.contains("node_modules/a.js"), "{text}");
        assert!(!text.contains("TOTAL"), "{text}");
    }

    #[test]
    fn schema_lists_the_git_reasons() {
        let v = run_json(&["schema"]);
        let cleanup = v["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "cleanup")
            .unwrap();
        let reasons: Vec<&str> = cleanup["kept_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap())
            .collect();
        assert!(reasons.contains(&"git_tracked"));
        assert!(reasons.contains(&"git_unknown"));
        assert!(cleanup["output"].as_str().unwrap().contains("git_tracked"));
        assert!(v["records"]["Kept"]["reason"]
            .as_str()
            .unwrap()
            .contains("git_tracked"));
    }
}

// --- cleanup labels: only folders a tool rebuilds are deleted -----------------
//
// Realistic projects in a temporary folder, scanned and cleaned by the built
// binary. The child gets its own HOME (the Trash lives there). Nothing outside
// the temporary folder is touched.

#[cfg(unix)]
mod cleanup_labels {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    /// The three ways `disky cleanup` can run.
    const MODES: [(&str, &[&str]); 3] = [
        ("dry-run", &[]),
        ("apply", &["--apply"]),
        ("apply --reversible", &["--apply", "--reversible"]),
    ];

    struct Sandbox {
        _tmp: tempfile::TempDir,
        root: PathBuf,
    }

    impl Sandbox {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            fs::create_dir_all(root.join("home")).unwrap();
            Sandbox { _tmp: tmp, root }
        }
        fn path(&self, rel: &str) -> PathBuf {
            self.root.join("work").join(rel)
        }
        fn home(&self) -> PathBuf {
            self.root.join("home")
        }
        fn file(&self, rel: &str, body: &str) -> &Sandbox {
            let p = self.path(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
            self
        }
        fn big(&self, rel: &str) -> &Sandbox {
            self.file(rel, &"x".repeat(4096))
        }
        fn db(&self) -> PathBuf {
            self.root.join("snap.db")
        }
        fn scan(&self) {
            let out = Command::new(disky_bin())
                .args(["scan"])
                .arg(self.root.join("work"))
                .arg("--db")
                .arg(self.db())
                .output()
                .unwrap();
            assert!(out.status.success(), "scan: {out:?}");
        }
        fn run(&self, mode: &[&str], extra: &[&str]) -> std::process::Output {
            Command::new(disky_bin())
                .env("HOME", self.home())
                .args(["cleanup", "--snapshot"])
                .arg(self.db())
                .args(mode)
                .args(extra)
                .output()
                .unwrap()
        }
        fn json(&self, mode: &[&str], extra: &[&str]) -> Value {
            let mut args = vec!["--format", "json"];
            args.extend_from_slice(extra);
            let out = self.run(mode, &args);
            assert!(out.status.success(), "cleanup {mode:?}: {out:?}");
            serde_json::from_slice(&out.stdout).expect("valid JSON")
        }
        fn text(&self, mode: &[&str], extra: &[&str]) -> String {
            let mut args = vec!["--format", "text"];
            args.extend_from_slice(extra);
            let out = self.run(mode, &args);
            assert!(out.status.success(), "cleanup {mode:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap()
        }
        fn exists(&self, rel: &str) -> bool {
            self.path(rel).exists()
        }
    }

    // -- project builders: what a real checkout looks like --

    fn npm_project(sb: &Sandbox, rel: &str) {
        sb.file(&format!("{rel}/package.json"), "{\"name\":\"app\"}")
            .file(
                &format!("{rel}/package-lock.json"),
                "{\"lockfileVersion\":3}",
            )
            .file(&format!("{rel}/node_modules/.package-lock.json"), "{}")
            .big(&format!("{rel}/node_modules/left-pad/index.js"));
    }

    fn cargo_project(sb: &Sandbox, rel: &str) {
        sb.file(&format!("{rel}/Cargo.toml"), "[package]\nname = \"c\"\n")
            .file(&format!("{rel}/src/main.rs"), "fn main() {}")
            .file(
                &format!("{rel}/target/CACHEDIR.TAG"),
                "Signature: 8a477f597d28d172789f06886806bc55",
            )
            .big(&format!("{rel}/target/debug/c"));
    }

    fn python_package(sb: &Sandbox, rel: &str) {
        sb.file(&format!("{rel}/m.py"), "x = 1")
            .file(&format!("{rel}/__pycache__/m.cpython-311.pyc"), "bytecode");
    }

    /// Folders that match a name and must NEVER go: path (relative to the
    /// scan root) and the reason they are kept.
    fn traps(sb: &Sandbox) -> Vec<(&'static str, &'static str)> {
        // node_modules: no lockfile; a lock of another manager; patched; nested.
        sb.file("nolock/package.json", "{}")
            .file("nolock/node_modules/.package-lock.json", "{}")
            .big("nolock/node_modules/a/index.js");
        sb.file("wrongmgr/package.json", "{}")
            .file("wrongmgr/package-lock.json", "{}")
            .file("wrongmgr/node_modules/.modules.yaml", "x")
            .big("wrongmgr/node_modules/a/index.js");
        npm_project(sb, "patched");
        sb.file("patched/patches/dep+1.0.0.patch", "--- a\n+++ b\n");
        sb.file("outer/package.json", "{}")
            .big("outer/node_modules/pkg/index.js")
            .file("outer/node_modules/pkg/package.json", "{}")
            .file("outer/node_modules/pkg/package-lock.json", "{}")
            .file(
                "outer/node_modules/pkg/node_modules/.package-lock.json",
                "{}",
            )
            .big("outer/node_modules/pkg/node_modules/dep/index.js");
        // A secret next to a perfectly good npm install.
        npm_project(sb, "secret");
        sb.file("secret/node_modules/.env", "TOKEN=abc");
        // Generic names, no evidence.
        sb.file("web/package.json", "{}")
            .big("web/build/index.html")
            .big("web/dist/bundle.js");
        sb.big("release/dist/app-1.0.tar.gz");
        sb.file("release/pyproject.toml", "[project]\nname = \"app\"\n");
        // A gradle build that also holds a hand-made database.
        sb.file("g/build.gradle", "plugins {}")
            .big("g/build/classes/Main.class")
            .big("g/build/exports/prod.sqlite");
        // target folders that are not a cargo project's own.
        sb.file("shared/target/.rustc_info.json", "{}")
            .big("shared/target/debug/x");
        sb.file("crate/Cargo.toml", "[package]\n")
            .big("crate/src/target/mod.rs");
        // Gradle's user home.
        sb.file("userhome/.gradle/gradle.properties", "pw=secret")
            .big("userhome/.gradle/caches/x.bin");
        // A venv with a package nobody listed.
        sb.file("py/pyproject.toml", "[project]\nname = \"py\"\n")
            .file(
                "py/uv.lock",
                "version = 1\n[[package]]\nname = \"requests\"\n",
            )
            .file("py/.venv/pyvenv.cfg", "home = /usr/bin\n")
            .big("py/.venv/lib/python3.12/site-packages/numpy/__init__.py");
        fs::create_dir_all(sb.path("py/.venv/lib/python3.12/site-packages/requests-2.0.dist-info"))
            .unwrap();
        fs::create_dir_all(sb.path("py/.venv/lib/python3.12/site-packages/numpy-1.0.dist-info"))
            .unwrap();
        // A venv where everything pip installed is listed, plus a module
        // somebody copied into site-packages.
        venv_with_requests(sb, "py2");
        sb.big("py2/.venv/lib/python3.12/site-packages/mything/__init__.py");
        // Bytecode whose source is gone.
        sb.file("lost/__pycache__/gone.cpython-311.pyc", "only copy");
        // Hand-made files next to what a tool really made: the tool's own
        // command may not remove them, so the folder is not "rebuilt".
        sb.file("ts/package.json", "{}")
            .file("ts/tsconfig.json", "{}")
            .file("ts/dist/tsconfig.tsbuildinfo", "{}")
            .big("ts/dist/index.html")
            .big("ts/dist/logo.psd");
        venv_with_requests(sb, "vapp");
        sb.file("vapp/.venv/myproject/app.py", "print('mine')");
        venv_with_requests(sb, "vdeploy");
        sb.file("vdeploy/.venv/bin/deploy.sh", "#!/bin/sh\n");
        venv_with_requests(sb, "vedit");
        sb.file(
            "vedit/.venv/lib/python3.12/site-packages/requests/__init__.py",
            "patched = True\n",
        );
        sb.file("cm/CMakeLists.txt", "project(x)")
            .file("cm/build/CMakeCache.txt", "x")
            .big("cm/build/my_toolchain.cmake")
            .big("cm/build/src/main.c");
        sb.file("gj/build.gradle", "plugins {}")
            .big("gj/build/libs/only.jar");
        sb.file("gt/build.gradle", "plugins {}")
            .big("gt/build/tmp/notes.txt");
        sb.file("mw/pom.xml", "<project/>")
            .big("mw/target/classes/A.class");
        sb.file("meson/meson.build", "project('x')")
            .big("meson/build/meson-private/x");
        // Managers whose install does not empty node_modules, and caches
        // their tools do not empty either.
        sb.file("pn/package.json", "{}")
            .file("pn/pnpm-lock.yaml", "x")
            .file("pn/node_modules/.modules.yaml", "x")
            .big("pn/node_modules/a/index.js");
        sb.file("ya/package.json", "{}")
            .file("ya/yarn.lock", "x")
            .file("ya/node_modules/.yarn-integrity", "x")
            .big("ya/node_modules/a/index.js");
        sb.file("nx/package.json", "{}")
            .file("nx/.next/BUILD_ID", "abc")
            .big("nx/.next/server/page.js");
        sb.file(
            "pt/.pytest_cache/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .big("pt/.pytest_cache/notes.md");
        sb.file("gd/build.gradle", "plugins {}")
            .file("gd/.gradle/buildOutputCleanup/cache.properties", "x")
            .big("gd/.gradle/file-system.probe");
        vec![
            ("ts/dist", "unknown_origin"),
            ("vapp/.venv", "unknown_origin"),
            ("vdeploy/.venv", "unknown_origin"),
            ("vedit/.venv", "unknown_origin"),
            ("cm/build", "unknown_origin"),
            ("gj/build", "unknown_origin"),
            ("gt/build", "unknown_origin"),
            ("mw/target", "unknown_origin"),
            ("meson/build", "unknown_origin"),
            ("pn/node_modules", "unknown_origin"),
            ("ya/node_modules", "unknown_origin"),
            ("nx/.next", "unknown_origin"),
            ("pt/.pytest_cache", "unknown_origin"),
            ("gd/.gradle", "unknown_origin"),
            ("py2/.venv", "unknown_origin"),
            ("nolock/node_modules", "unknown_origin"),
            ("wrongmgr/node_modules", "unknown_origin"),
            ("patched/node_modules", "unknown_origin"),
            ("outer/node_modules", "unknown_origin"),
            ("outer/node_modules/pkg/node_modules", "unknown_origin"),
            ("secret/node_modules", "not_rebuildable"),
            ("web/build", "unknown_origin"),
            ("web/dist", "unknown_origin"),
            ("release/dist", "unknown_origin"),
            ("g/build", "not_rebuildable"),
            ("shared/target", "unknown_origin"),
            ("crate/src/target", "unknown_origin"),
            ("userhome/.gradle", "not_rebuildable"),
            ("py/.venv", "unknown_origin"),
            ("lost/__pycache__", "not_rebuildable"),
        ]
    }

    /// A uv project whose `.venv` holds exactly what `uv.lock` lists, with the
    /// file list pip/uv leave behind.
    fn venv_with_requests(sb: &Sandbox, rel: &str) {
        let site = format!("{rel}/.venv/lib/python3.12/site-packages");
        sb.file(
            &format!("{rel}/pyproject.toml"),
            "[project]\nname = \"app\"\n",
        )
        .file(
            &format!("{rel}/uv.lock"),
            "version = 1\n[[package]]\nname = \"requests\"\n",
        )
        .file(&format!("{rel}/.venv/pyvenv.cfg"), "home = /usr/bin\n")
        .big(&format!("{site}/requests/__init__.py"))
        .file(
            &format!("{site}/requests-2.0.dist-info/RECORD"),
            "requests/__init__.py,sha256=x,4096\nrequests-2.0.dist-info/RECORD,,\n",
        );
    }

    fn good(sb: &Sandbox) -> Vec<&'static str> {
        venv_with_requests(sb, "py3");
        npm_project(sb, "app");
        cargo_project(sb, "rust");
        python_package(sb, "py_ok/pkg");
        vec![
            "app/node_modules",
            "py3/.venv",
            "rust/target",
            "py_ok/pkg/__pycache__",
        ]
    }

    fn paths_of(list: &Value, root: &Path) -> Vec<String> {
        let mut out: Vec<String> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                r["path"]
                    .as_str()
                    .unwrap()
                    .strip_prefix(&format!("{}/work/", root.display()))
                    .unwrap()
                    .to_string()
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn dry_run_labels_every_candidate_names_command_and_evidence_and_counts_only_rebuilt() {
        let sb = Sandbox::new();
        let good = good(&sb);
        let traps = traps(&sb);
        sb.scan();
        let v = sb.json(&[], &[]);

        let mut want: Vec<String> = good.iter().map(|s| s.to_string()).collect();
        want.sort();
        assert_eq!(paths_of(&v["records"], &sb.root), want, "{v}");

        let by_path: std::collections::HashMap<String, &Value> = v["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let p = r["path"].as_str().unwrap();
                (p.rsplit_once("/work/").unwrap().1.to_string(), r)
            })
            .collect();
        for (path, command, evidence) in [
            ("app/node_modules", "npm ci", "package-lock.json"),
            ("rust/target", "cargo build", "CACHEDIR.TAG"),
            ("py_ok/pkg/__pycache__", "python -m compileall .", ".pyc"),
        ] {
            let r = by_path[path];
            assert_eq!(r["label"], "rebuilt", "{path}");
            assert_eq!(r["rebuild_command"], command, "{path}");
            assert!(
                r["evidence"].as_str().unwrap().contains(evidence),
                "{path}: {r}"
            );
            // Kind (a): honest about what is not looked for.
            if path != "py_ok/pkg/__pycache__" && path != "py3/.venv" {
                let said = match path {
                    "app/node_modules" => "`npm ci` also empties the whole folder",
                    _ => "`cargo clean` also empties the whole folder",
                };
                assert!(
                    r["evidence"].as_str().unwrap().contains(said),
                    "{path}: {r}"
                );
            }
            // Existing fields stay.
            assert!(r["category"].is_string() && r["bytes"].is_u64() && r["files"].is_u64());
        }

        // Every trap is kept, with its own reason and label, and has a detail.
        let kept: std::collections::HashMap<String, &Value> = v["kept"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| {
                let p = k["path"].as_str().unwrap();
                (p.rsplit_once("/work/").unwrap().1.to_string(), k)
            })
            .collect();
        for (path, reason) in &traps {
            let k = kept
                .get(*path)
                .unwrap_or_else(|| panic!("{path} not kept: {v}"));
            assert_eq!(k["reason"], *reason, "{path}: {k}");
            let label = if *reason == "unknown_origin" {
                "unknown"
            } else {
                "gone_for_ever"
            };
            assert_eq!(k["label"], label, "{path}");
            assert!(k["detail"].as_str().unwrap().len() > 20, "{path}");
        }
        // Kept paths are not in the totals.
        let bytes: u64 = v["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["bytes"].as_u64().unwrap())
            .sum();
        assert_eq!(v["total_bytes"], bytes);
        let paths: u64 = v["summary"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["paths"].as_u64().unwrap())
            .sum();
        assert_eq!(paths, good.len() as u64);
    }

    #[test]
    fn every_trap_survives_every_mode_and_only_rebuilt_folders_go() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            let good = good(&sb);
            let traps = traps(&sb);
            sb.scan();
            let v = sb.json(mode, &[]);

            for (path, _) in &traps {
                assert!(sb.exists(path), "{label}: {path} must still exist");
            }
            let applied = !mode.is_empty();
            for path in &good {
                assert_eq!(!sb.exists(path), applied, "{label}: {path}");
            }
            if applied {
                assert_eq!(
                    v["removed"].as_array().unwrap().len(),
                    good.len(),
                    "{label}: {v}"
                );
                if mode.contains(&"--reversible") {
                    let trash = sb.home().join(".Trash");
                    let moved = fs::read_dir(&trash).unwrap().count();
                    assert_eq!(moved, good.len(), "{label}");
                } else {
                    assert!(!sb.home().join(".Trash").exists(), "{label}");
                }
            } else {
                assert!(v["removed"].as_array().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn a_target_flag_does_not_turn_a_folder_without_evidence_into_a_candidate() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.file("web/package.json", "{}")
                .big("web/dist/bundle.js")
                .big("web/build/index.html");
            sb.scan();
            let v = sb.json(mode, &["--target", "dist,build"]);
            assert!(v["records"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert_eq!(v["kept"].as_array().unwrap().len(), 2, "{label}: {v}");
            assert!(sb.exists("web/dist/bundle.js") && sb.exists("web/build/index.html"));
        }
    }

    #[test]
    fn evidence_that_is_gone_now_beats_a_snapshot_that_still_remembers_it() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            npm_project(&sb, "app");
            cargo_project(&sb, "rust");
            sb.scan();
            // After the scan: the lockfile and Cargo's marker are deleted.
            fs::remove_file(sb.path("app/package-lock.json")).unwrap();
            fs::remove_file(sb.path("rust/target/CACHEDIR.TAG")).unwrap();
            let v = sb.json(mode, &[]);
            assert!(v["records"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert_eq!(v["total_bytes"], 0);
            assert!(v["removed"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert!(sb.exists("app/node_modules/left-pad/index.js"), "{label}");
            assert!(sb.exists("rust/target/debug/c"), "{label}");
        }
    }

    #[test]
    fn a_hand_made_file_added_after_the_scan_is_found_before_the_delete() {
        for (label, mode) in [MODES[1], MODES[2]] {
            let sb = Sandbox::new();
            npm_project(&sb, "app");
            npm_project(&sb, "other");
            sb.scan();
            sb.file("app/node_modules/.env", "TOKEN=abc");
            let v = sb.json(mode, &[]);
            // The snapshot knew nothing of the file, so the listing offered
            // both; the check right before the delete kept the first.
            assert_eq!(v["removed"].as_array().unwrap().len(), 1, "{label}: {v}");
            assert!(sb.exists("app/node_modules/.env"), "{label}");
            assert!(!sb.exists("other/node_modules"), "{label}");
            let kept = v["kept"].as_array().unwrap();
            assert_eq!(kept.len(), 1, "{label}: {v}");
            assert_eq!(kept[0]["reason"], "not_rebuildable");
            assert_eq!(kept[0]["label"], "gone_for_ever");
            assert!(kept[0]["detail"].as_str().unwrap().contains(".env"));
            // It does not count as a candidate any more.
            assert_eq!(v["records"].as_array().unwrap().len(), 1, "{label}: {v}");
        }
    }

    #[test]
    fn a_hand_made_file_in_the_snapshot_is_reported_in_the_dry_run_too() {
        let sb = Sandbox::new();
        npm_project(&sb, "app");
        sb.file("app/node_modules/pkg/data.sqlite", "x");
        sb.scan();
        let v = sb.json(&[], &[]);
        assert!(v["records"].as_array().unwrap().is_empty(), "{v}");
        assert_eq!(v["kept"][0]["reason"], "not_rebuildable");
        assert!(v["kept"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("pkg/data.sqlite"));
    }

    #[test]
    fn a_link_in_place_of_the_lockfile_is_not_evidence() {
        let sb = Sandbox::new();
        npm_project(&sb, "app");
        fs::remove_file(sb.path("app/package-lock.json")).unwrap();
        sb.file("elsewhere/lock.json", "{}");
        symlink(
            sb.path("elsewhere/lock.json"),
            sb.path("app/package-lock.json"),
        )
        .unwrap();
        sb.scan();
        for (label, mode) in MODES {
            let v = sb.json(mode, &[]);
            assert!(v["records"].as_array().unwrap().is_empty(), "{label}: {v}");
        }
        assert!(sb.exists("app/node_modules/left-pad/index.js"));
    }

    #[test]
    fn unknown_folders_do_not_use_up_the_limit() {
        let sb = Sandbox::new();
        sb.file("nolock/package.json", "{}")
            .big("nolock/node_modules/a/very/big/index.js");
        fs::write(
            sb.path("nolock/node_modules/a/very/big/more.js"),
            vec![0u8; 100_000],
        )
        .unwrap();
        npm_project(&sb, "app");
        sb.scan();
        let v = sb.json(&[], &["--limit", "1"]);
        assert_eq!(v["records"].as_array().unwrap().len(), 1, "{v}");
        assert!(v["records"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("app/node_modules"));
        assert_eq!(v["kept"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn human_output_shows_the_label_the_command_and_why_a_folder_is_kept() {
        let sb = Sandbox::new();
        npm_project(&sb, "app");
        sb.file("web/package.json", "{}").big("web/dist/bundle.js");
        sb.file("lost/__pycache__/gone.cpython-311.pyc", "only copy");
        sb.scan();
        let out = sb.text(&[], &[]);
        assert!(out.contains("rebuilt: `npm ci` puts it back"), "{out}");
        assert!(out.contains("package-lock.json"), "{out}");
        assert!(out.contains("unknown_origin"), "{out}");
        assert!(out.contains("label:     unknown"), "{out}");
        assert!(out.contains("Looked for"), "{out}");
        assert!(out.contains("not_rebuildable"), "{out}");
        assert!(out.contains("label:     gone_for_ever"), "{out}");
        assert!(out.contains("gone.cpython-311.pyc"), "{out}");
    }

    #[test]
    fn ndjson_records_carry_the_label_and_kept_lines_carry_theirs() {
        let sb = Sandbox::new();
        npm_project(&sb, "app");
        sb.file("web/package.json", "{}").big("web/dist/bundle.js");
        sb.scan();
        let out = sb.run(&[], &["--format", "ndjson"]);
        let text = String::from_utf8(out.stdout).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["label"], "rebuilt");
        assert_eq!(lines[0]["rebuild_command"], "npm ci");
        assert_eq!(lines[1]["reason"], "unknown_origin");
        assert_eq!(lines[1]["label"], "unknown");
    }

    #[test]
    fn schema_documents_the_labels_the_new_reasons_and_the_rules() {
        let v = run_json(&["schema"]);
        let cleanup = v["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "cleanup")
            .unwrap();
        let reasons: Vec<&str> = cleanup["kept_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap())
            .collect();
        assert!(reasons.contains(&"unknown_origin") && reasons.contains(&"not_rebuildable"));
        let labels: Vec<&str> = cleanup["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["rebuilt", "unknown", "gone_for_ever"]);
        let rules = cleanup["rebuild_rules"].as_array().unwrap();
        assert!(rules
            .iter()
            .any(|r| r["id"] == "node_modules-npm" && r["command"] == "npm ci"));
        let hit = &v["records"]["CleanupHit"];
        for field in ["label", "rebuild_command", "evidence"] {
            assert!(hit[field].is_string(), "CleanupHit.{field}");
        }
        assert!(v["records"]["Kept"]["label"].is_string());
        assert!(cleanup["output"]
            .as_str()
            .unwrap()
            .contains("unknown_origin"));
    }

    // -- build / dist inside a git repository --

    impl Sandbox {
        /// Runs git in `work/<rel>` with a HOME and config of its own.
        fn git(&self, rel: &str, args: &[&str]) {
            fs::write(
                self.home().join(".gitconfig"),
                "[user]\n\tname = t\n\temail = t@example.com\n[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n",
            )
            .unwrap();
            let out = Command::new("git")
                .args(args)
                .current_dir(self.path(rel))
                .env("HOME", self.home())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// A gradle project: sources, and an output folder only gradle writes into.
    fn gradle_project(sb: &Sandbox, rel: &str, output: &str) {
        sb.file(&format!("{rel}/build.gradle"), "plugins {}")
            .file(&format!("{rel}/src/Main.java"), "class Main {}")
            .big(&format!("{rel}/{output}/classes/Main.class"));
    }

    #[test]
    fn untracked_build_that_git_does_not_ignore_is_kept_as_unknown_in_every_mode() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            gradle_project(&sb, "repo", "build");
            // A second gradle project in the same repository.
            gradle_project(&sb, "repo/sub", "build");
            sb.git("repo", &["init", "-q"]);
            sb.scan();
            let v = sb.json(mode, &[]);
            assert!(v["records"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert!(v["removed"].as_array().unwrap().is_empty(), "{label}: {v}");
            let kept = v["kept"].as_array().unwrap();
            assert_eq!(kept.len(), 2, "{label}: {v}");
            for k in kept {
                assert_eq!(k["reason"], "unknown_origin", "{label}: {k}");
                assert_eq!(k["label"], "unknown", "{label}: {k}");
                assert!(
                    k["detail"]
                        .as_str()
                        .unwrap()
                        .contains("neither tracks nor ignores"),
                    "{label}: {k}"
                );
            }
            assert!(sb.exists("repo/build/classes/Main.class"), "{label}");
            assert!(sb.exists("repo/sub/build/classes/Main.class"), "{label}");
        }
    }

    #[test]
    fn the_same_build_outside_a_repository_or_ignored_by_git_is_rebuilt() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            gradle_project(&sb, "plain", "build");
            gradle_project(&sb, "repo", "build");
            sb.file("repo/.gitignore", "build/\n");
            sb.git("repo", &["init", "-q"]);
            sb.scan();
            let v = sb.json(mode, &[]);
            assert_eq!(v["records"].as_array().unwrap().len(), 2, "{label}: {v}");
            assert!(v["kept"].as_array().unwrap().is_empty(), "{label}: {v}");
            for r in v["records"].as_array().unwrap() {
                assert_eq!(r["label"], "rebuilt", "{label}");
                assert_eq!(r["rebuild_command"], "gradle build", "{label}");
            }
            assert_eq!(!sb.exists("plain/build"), !mode.is_empty(), "{label}");
            assert_eq!(!sb.exists("repo/build"), !mode.is_empty(), "{label}");
        }
    }

    #[test]
    fn git_ignoring_a_folder_is_not_evidence_that_a_tool_rebuilds_it() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            sb.file("repo/.gitignore", "dist/\nbuild/\n")
                .file("repo/package.json", "{}")
                .big("repo/dist/bundle.js")
                .big("repo/build/notes.txt");
            sb.git("repo", &["init", "-q"]);
            sb.scan();
            let v = sb.json(mode, &[]);
            assert!(v["records"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert_eq!(v["kept"].as_array().unwrap().len(), 2, "{label}: {v}");
            assert!(sb.exists("repo/dist/bundle.js") && sb.exists("repo/build/notes.txt"));
        }
    }

    #[test]
    fn a_folder_renamed_by_mv_so_it_is_untracked_is_kept_even_with_build_evidence() {
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            gradle_project(&sb, "repo", "Build");
            sb.git("repo", &["init", "-q"]);
            sb.git("repo", &["add", "."]);
            sb.git("repo", &["commit", "-q", "-m", "work"]);
            // The user renames it by hand; git has not heard of the new name.
            fs::rename(sb.path("repo/Build"), sb.path("repo/build")).unwrap();
            sb.scan();
            let v = sb.json(mode, &[]);
            assert!(v["records"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert!(v["removed"].as_array().unwrap().is_empty(), "{label}: {v}");
            let reasons: Vec<&str> = v["kept"]
                .as_array()
                .unwrap()
                .iter()
                .map(|k| k["reason"].as_str().unwrap())
                .collect();
            // Case-sensitive disk: untracked and unignored (unknown_origin).
            // Case-insensitive disk (macOS default): still the tracked folder.
            assert!(
                reasons == ["unknown_origin"] || reasons == ["git_tracked"],
                "{label}: {v}"
            );
            assert!(sb.exists("repo/build/classes/Main.class"), "{label}");
        }
    }

    #[test]
    fn work_that_git_can_see_appears_after_the_scan_and_the_delete_is_refused() {
        for (label, mode) in [MODES[1], MODES[2]] {
            let sb = Sandbox::new();
            gradle_project(&sb, "repo", "build");
            sb.file("repo/.gitignore", "build/\n");
            sb.git("repo", &["init", "-q"]);
            sb.scan();
            // Listed as rebuilt while ignored; then the ignore line goes.
            fs::write(sb.path("repo/.gitignore"), "").unwrap();
            let v = sb.json(mode, &[]);
            assert!(v["removed"].as_array().unwrap().is_empty(), "{label}: {v}");
            assert_eq!(v["kept"][0]["reason"], "unknown_origin", "{label}: {v}");
            assert!(sb.exists("repo/build/classes/Main.class"), "{label}");
        }
    }

    #[test]
    fn untracked_node_modules_with_its_lockfile_is_still_cleaned_inside_a_repository() {
        let sb = Sandbox::new();
        npm_project(&sb, "repo");
        sb.git("repo", &["init", "-q"]);
        sb.scan();
        let v = sb.json(&["--apply"], &[]);
        assert_eq!(v["removed"].as_array().unwrap().len(), 1, "{v}");
        assert!(!sb.exists("repo/node_modules"));
    }

    #[test]
    fn a_hostile_repository_config_runs_nothing_when_cleanup_looks_at_build() {
        use std::os::unix::fs::PermissionsExt;
        for (label, mode) in MODES {
            let sb = Sandbox::new();
            gradle_project(&sb, "repo", "build");
            sb.git("repo", &["init", "-q"]);
            let markers = sb.root.join("markers");
            fs::create_dir_all(&markers).unwrap();
            let evil = sb.root.join("evil.sh");
            fs::write(
                &evil,
                format!("#!/bin/sh\ntouch {}/ran\ncat\n", markers.display()),
            )
            .unwrap();
            fs::set_permissions(&evil, fs::Permissions::from_mode(0o755)).unwrap();
            let config = sb.path("repo/.git/config");
            let mut text = fs::read_to_string(&config).unwrap();
            text.push_str(&format!(
                "[core]\n\tfsmonitor = {0}\n\tpager = {0}\n[filter \"x\"]\n\tclean = {0}\n",
                evil.display()
            ));
            fs::write(&config, text).unwrap();
            fs::write(sb.path("repo/.gitattributes"), "* filter=x\n").unwrap();
            sb.scan();
            let v = sb.json(mode, &[]);
            assert_eq!(v["kept"][0]["reason"], "unknown_origin", "{label}: {v}");
            assert!(
                fs::read_dir(&markers).unwrap().next().is_none(),
                "{label}: the repository's config ran a program"
            );
        }
    }

    /// By design: the tool's own ordinary command empties the WHOLE folder
    /// (`npm ci`, `cargo clean`, `mvn clean`, `gradle clean`), so a hand-made
    /// file in it is not looked for, and the output says so. Only files named
    /// like a secret or a database keep such a folder.
    #[test]
    fn a_hand_made_file_in_a_folder_its_tool_empties_is_deleted_by_design_and_the_output_says_so() {
        for (label, mode) in [MODES[1], MODES[2]] {
            let sb = Sandbox::new();
            npm_project(&sb, "js");
            sb.big("js/node_modules/my-own-package/index.js");
            cargo_project(&sb, "rs");
            sb.big("rs/target/my-notes.txt");
            sb.file("jv/pom.xml", "<project/>")
                .big("jv/target/maven-status/x")
                .big("jv/target/my-notes.txt");
            gradle_project(&sb, "gr", "build");
            sb.big("gr/build/my-notes.txt");
            sb.scan();
            let dry = sb.json(&[], &[]);
            for r in dry["records"].as_array().unwrap() {
                let evidence = r["evidence"].as_str().unwrap();
                assert!(evidence.contains("also empties the whole folder"), "{r}");
                assert!(evidence.contains("not looked for"), "{r}");
            }
            let text = sb.text(&[], &[]);
            assert!(text.contains("`mvn clean` also empties"), "{text}");
            let v = sb.json(mode, &[]);
            assert_eq!(v["removed"].as_array().unwrap().len(), 4, "{label}: {v}");
            for gone in ["js/node_modules", "rs/target", "jv/target", "gr/build"] {
                assert!(!sb.exists(gone), "{label}: {gone}");
            }
        }
    }

    #[test]
    fn a_hand_edited_file_in_a_venv_is_named_in_the_kept_detail() {
        let sb = Sandbox::new();
        venv_with_requests(&sb, "v");
        sb.file(
            "v/.venv/lib/python3.12/site-packages/requests/__init__.py",
            "patched = True\n",
        );
        sb.scan();
        let v = sb.json(&["--apply"], &[]);
        let detail = v["kept"][0]["detail"].as_str().unwrap();
        assert!(detail.contains("edited by hand"), "{detail}");
        assert!(sb.exists("v/.venv"));
    }

    /// What `python -m venv` leaves next to the packages.
    fn venv_scripts(sb: &Sandbox, rel: &str) {
        for script in ["activate", "activate.fish", "activate.csh", "Activate.ps1"] {
            sb.file(&format!("{rel}/.venv/bin/{script}"), "# written by venv\n");
        }
        symlink(
            "/usr/bin/python3",
            sb.path(&format!("{rel}/.venv/bin/python3")),
        )
        .unwrap();
        symlink("python3", sb.path(&format!("{rel}/.venv/bin/python"))).unwrap();
        sb.file(&format!("{rel}/.venv/.gitignore"), "*\n").file(
            &format!("{rel}/.venv/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        );
    }

    #[test]
    fn a_venv_nothing_added_to_is_rebuilt() {
        let sb = Sandbox::new();
        venv_with_requests(&sb, "v");
        venv_scripts(&sb, "v");
        sb.scan();
        let v = sb.json(&["--apply"], &[]);
        assert_eq!(v["removed"].as_array().unwrap().len(), 1, "{v}");
        assert!(!sb.exists("v/.venv"));
    }

    /// People put `export API_KEY=...` in `bin/activate`: the name of the
    /// file is not enough to call it "made by the tool".
    #[test]
    fn a_venv_whose_activate_script_was_edited_is_kept_in_every_mode() {
        for file in ["activate", "activate.fish", "Activate.ps1"] {
            for (label, mode) in MODES {
                let sb = Sandbox::new();
                venv_with_requests(&sb, "v");
                venv_scripts(&sb, "v");
                sb.scan();
                // The edit comes ten minutes after the environment was made.
                let path = sb.path(&format!("v/.venv/bin/{file}"));
                fs::write(&path, "# written by venv\nexport API_KEY=abc\n").unwrap();
                fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(
                        std::time::SystemTime::now() + std::time::Duration::from_secs(600),
                    )
                    .unwrap();
                let v = sb.json(mode, &[]);
                assert!(v["records"].as_array().unwrap().is_empty(), "{label}: {v}");
                assert!(v["removed"].as_array().unwrap().is_empty(), "{label}: {v}");
                let detail = v["kept"][0]["detail"].as_str().unwrap();
                assert!(
                    detail.contains(&format!("bin/{file}")) && detail.contains("edited by hand"),
                    "{label}: {detail}"
                );
                assert!(sb.exists("v/.venv/bin/activate"), "{label}");
            }
        }
    }

    #[test]
    fn listing_many_candidates_stays_fast() {
        // 300 real projects with an npm install, 100 without evidence.
        let sb = Sandbox::new();
        for n in 0..300 {
            npm_project(&sb, &format!("good/p{n}"));
        }
        for n in 0..100 {
            sb.file(&format!("bare/p{n}/package.json"), "{}")
                .big(&format!("bare/p{n}/node_modules/a/index.js"));
        }
        sb.scan();
        let start = std::time::Instant::now();
        let v = sb.json(&[], &["--limit", "1000"]);
        let took = start.elapsed();
        eprintln!("cleanup_labels: listing 400 candidates took {took:?}");
        assert_eq!(v["records"].as_array().unwrap().len(), 300);
        assert_eq!(v["kept"].as_array().unwrap().len(), 100);
        assert!(took < std::time::Duration::from_secs(20), "{took:?}");
    }
}
