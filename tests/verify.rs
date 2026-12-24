//! `disky verify ORIGINAL COPY` (`src/verify.rs`, `schema/verify.schema.json`).
//!
//! Every test works in throwaway folders under its own HOME and git config
//! (no repository of this machine is ever asked), and every run checks that
//! BOTH trees are exactly as they were before it (names, types, sizes,
//! modification times, modes, link targets, contents; `.git` included).
//! Every report is validated against the JSON Schema by `boon`, a validator
//! that is not ours.
//!
//! What cannot be made on every system is skipped with a `SKIPPED` line in the
//! notes of the CI: names that are not UTF-8 (macOS refuses them), letter-case
//! and Unicode-form differences of a volume (they need a volume that folds
//! them), a file the owner cannot read (root can).

mod common;

use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::ffi::OsStr;
use std::fs;
use std::hash::{Hash, Hasher};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

fn disky_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_disky"))
}

// --- the schema, checked by a validator that is not ours -----------------------

const SCHEMA_URL: &str = "https://disky.dev/schemas/verify-1.json";

fn check_schema(report: &Value) {
    let document: Value = serde_json::from_str(
        &fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/verify.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let mut compiler = boon::Compiler::new();
    compiler.enable_format_assertions();
    compiler.add_resource(SCHEMA_URL, document).unwrap();
    let mut schemas = boon::Schemas::new();
    let index = compiler.compile(SCHEMA_URL, &mut schemas).unwrap();
    if let Err(e) = schemas.validate(report, index) {
        panic!("the schema refuses a report: {e:#}\n{report:#}");
    }
}

// --- the lab -------------------------------------------------------------------

/// What a run must not change: every entry with its type, mode, size,
/// modification time, link target and a hash of its content.
fn listing(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        let mut entries: Vec<PathBuf> = match fs::read_dir(dir) {
            Ok(read) => read.map(|e| e.unwrap().path()).collect(),
            Err(_) => {
                out.push(format!("{} unreadable folder", dir.display()));
                return;
            }
        };
        entries.sort();
        for path in entries {
            let meta = fs::symlink_metadata(&path).unwrap();
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            let content = if meta.is_file() {
                match fs::read(&path) {
                    Ok(bytes) => {
                        let mut h = DefaultHasher::new();
                        bytes.hash(&mut h);
                        format!("{:x}", h.finish())
                    }
                    Err(_) => "unreadable".to_string(),
                }
            } else {
                String::new()
            };
            out.push(format!(
                "{rel} mode={:o} len={} mtime={}.{} link={:?} content={content}",
                meta.mode(),
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
                fs::read_link(&path).ok()
            ));
            if meta.is_dir() {
                walk(&path, root, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

struct Lab {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

struct Run {
    code: i32,
    doc: Value,
}

impl Run {
    /// `(path, kind)` of every finding, in the order of the report.
    fn findings(&self) -> Vec<(String, String)> {
        self.doc["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["path"].as_str().unwrap().to_string(),
                    f["kind"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    fn has(&self, path: &str, kind: &str) -> bool {
        self.findings().iter().any(|(p, k)| p == path && k == kind)
    }

    fn finding(&self, path: &str, kind: &str) -> &Value {
        self.doc["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == path && f["kind"] == kind)
            .unwrap_or_else(|| panic!("no {kind} finding for {path}: {:#}", self.doc["findings"]))
    }

    fn verdict(&self) -> &str {
        self.doc["verdict"].as_str().unwrap()
    }
}

impl Lab {
    fn new() -> Lab {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in ["orig", "copy", "home", "config"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        // Git without background maintenance, an identity, and no machine setup.
        fs::write(
            root.join("home/.gitconfig"),
            "[user]\n\tname = t\n\temail = t@example.com\n[init]\n\tdefaultBranch = main\n[protocol \"file\"]\n\tallow = always\n[commit]\n\tgpgsign = false\n[gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n",
        )
        .unwrap();
        Lab { _tmp: tmp, root }
    }

    fn orig(&self) -> PathBuf {
        self.root.join("orig")
    }

    fn copy(&self) -> PathBuf {
        self.root.join("copy")
    }

    fn file(&self, path: &Path, body: &[u8]) -> PathBuf {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        path.to_path_buf()
    }

    /// Copies `from` to `to` (links as links, modes kept), leaving out every
    /// entry whose NAME is in `skip`: the way the tool of the real case did.
    fn copy_tree(&self, from: &Path, to: &Path, skip: &[&str]) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            if skip.iter().any(|s| OsStr::new(s) == name) {
                continue;
            }
            let (src, dst) = (entry.path(), to.join(&name));
            let meta = fs::symlink_metadata(&src).unwrap();
            if meta.file_type().is_symlink() {
                symlink(fs::read_link(&src).unwrap(), &dst).unwrap();
            } else if meta.is_dir() {
                self.copy_tree(&src, &dst, skip);
            } else if meta.is_file() {
                fs::copy(&src, &dst).unwrap();
            }
        }
    }

    fn disky(&self) -> Command {
        let mut command = Command::new(disky_bin());
        command
            .env("HOME", self.root.join("home"))
            .env("DISKY_CONFIG_PATH", self.root.join("config/config.toml"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("DISKY_FORMAT")
            .env_remove("DISKY_SNAPSHOT")
            .env_remove("DISKY_TEST_VERIFY_PAUSE");
        for (name, _) in std::env::vars_os() {
            if name.as_bytes().starts_with(b"GIT_") && name != "GIT_CONFIG_NOSYSTEM" {
                command.env_remove(name);
            }
        }
        command
    }

    /// Runs `disky verify <orig> <copy> <extra>` with a limit of time (a fifo
    /// opened by mistake would hang it), and checks the trees did not change.
    fn run_with(&self, original: &Path, copy: &Path, extra: &[&str], mut command: Command) -> Run {
        let before = (listing(&self.orig()), listing(&self.copy()));
        command.arg("verify").arg(original).arg(copy).args(extra);
        let out = timed(command);
        let after = (listing(&self.orig()), listing(&self.copy()));
        assert_eq!(before.0, after.0, "the original changed during the run");
        assert_eq!(before.1, after.1, "the copy changed during the run");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let code = out.status.code().expect("exit code");
        let doc: Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {stdout}"));
        check_schema(&doc);
        assert_eq!(doc["complete"], doc["verdict"] == "equal");
        assert_eq!(
            code,
            if doc["verdict"] == "equal" { 0 } else { 9 },
            "exit code and verdict disagree: {doc:#}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if code == 0 || code == 9 {
            assert_eq!(stderr, "", "a state leaves stderr empty");
        }
        Run { code, doc }
    }

    fn run(&self) -> Run {
        self.run_with(
            &self.orig(),
            &self.copy(),
            &["--format", "json"],
            self.disky(),
        )
    }

    /// The text report.
    fn text(&self) -> String {
        let before = (listing(&self.orig()), listing(&self.copy()));
        let out = timed({
            let mut c = self.disky();
            c.args(["verify"])
                .arg(self.orig())
                .arg(self.copy())
                .args(["--format", "text"]);
            c
        });
        assert_eq!(before, (listing(&self.orig()), listing(&self.copy())));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        common::quiet_gitconfig(&self.root.join("home"));
        let out = common::git_command()
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.root.join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} in {}: {}",
            cwd.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A repository in `dir` (made if needed), with background maintenance off.
    fn init_repo(&self, dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        self.git(dir, &["init", "-q"]);
        self.git(dir, &["config", "gc.auto", "0"]);
        self.git(dir, &["config", "maintenance.auto", "false"]);
    }

    fn commit_all(&self, dir: &Path) {
        self.git(dir, &["add", "-A"]);
        self.git(dir, &["commit", "-q", "-m", "x"]);
    }
}

/// Runs the command and gives up after 120 s (a hang is a failure, not a
/// stuck job).
fn timed(mut command: Command) -> std::process::Output {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(command.output());
    });
    receive
        .recv_timeout(Duration::from_secs(120))
        .expect("disky verify did not finish in 120 s (hung?)")
        .unwrap()
}

fn have_git() -> bool {
    if Command::new("git").arg("--version").output().is_err() {
        common::tool_missing("git", &["git"], "is not installed: no tracked-files test");
        return false;
    }
    true
}

fn running_as_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

fn volume_folds_case(dir: &Path) -> bool {
    let probe = dir.join("case-probe");
    fs::write(&probe, "").unwrap();
    let same = dir.join("CASE-PROBE").exists();
    fs::remove_file(&probe).unwrap();
    same
}

fn set_mtime(path: &Path, time: std::time::SystemTime) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

// --- equal trees ------------------------------------------------------------------

#[test]
fn a_faithful_copy_is_complete_and_equal_and_exit_is_0() {
    let lab = Lab::new();
    lab.file(&lab.orig().join("a.txt"), b"alpha");
    lab.file(&lab.orig().join("deep/er/b.bin"), &vec![7u8; 300_000]);
    lab.file(&lab.orig().join("empty.txt"), b"");
    fs::create_dir_all(lab.orig().join("empty-dir/inner")).unwrap();
    symlink("a.txt", lab.orig().join("link")).unwrap();
    symlink("/definitely/not/here", lab.orig().join("dangling")).unwrap();
    lab.copy_tree(&lab.orig(), &lab.copy(), &[]);
    let run = lab.run();
    assert_eq!(run.code, 0, "{:#}", run.doc);
    assert_eq!(run.verdict(), "equal");
    assert_eq!(run.doc["complete"], true);
    assert_eq!(run.doc["findings"].as_array().unwrap().len(), 0);
    assert_eq!(run.doc["git"]["status"], "none");
    assert_eq!(run.doc["totals"]["original"]["files"], 3);
    assert_eq!(run.doc["totals"]["files_equal_by_content"], 3);
    assert_eq!(run.doc["totals"]["bytes_compared"], 300_005);
    assert_eq!(run.doc["totals"]["original"]["symlinks"], 2);
    assert_eq!(run.doc["totals"]["original"]["directories"], 4);
    assert_eq!(run.doc["totals"]["copy"], run.doc["totals"]["original"]);
    let not_compared: Vec<&str> = run.doc["not_compared"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for item in ["mtime", "ownership", "xattrs", "acls"] {
        assert!(not_compared.contains(&item), "{item}");
    }
    // The text starts with the answer, says what is not compared, and never
    // tells anyone what to do with the original.
    let text = lab.text();
    assert!(text.starts_with("COMPLETE AND EQUAL"), "{text}");
    assert!(text.contains("Not compared: modification times, ownership"));
    assert!(!text.to_lowercase().contains("delete"));
    assert!(!text.to_lowercase().contains("remove"));
}

#[test]
fn extra_files_in_the_copy_are_information_and_do_not_fail() {
    let lab = Lab::new();
    lab.file(&lab.orig().join("a.txt"), b"alpha");
    lab.copy_tree(&lab.orig(), &lab.copy(), &[]);
    lab.file(&lab.copy().join("notes.txt"), b"mine");
    lab.file(&lab.copy().join("more/x"), b"1");
    lab.file(&lab.copy().join("more/y"), b"22");
    let run = lab.run();
    assert_eq!(run.code, 0, "{:#}", run.doc);
    assert_eq!(run.verdict(), "equal");
    assert_eq!(run.doc["summary"]["info"], 2);
    assert!(run.has("notes.txt", "extra_in_copy"));
    let more = run.finding("more", "extra_in_copy");
    assert_eq!(more["class"], "info");
    assert_eq!(more["inside"]["files"], 2);
    assert_eq!(more["inside"]["bytes"], 3);
    assert!(lab.text().contains("Information (does not fail) (2):"));
}

// --- different trees ------------------------------------------------------------------

#[test]
fn missing_files_and_folders_are_reported_with_what_a_folder_holds() {
    let lab = Lab::new();
    lab.file(&lab.orig().join("keep.txt"), b"k");
    lab.file(&lab.orig().join("gone.txt"), b"g");
    lab.file(&lab.orig().join("gone-dir/a"), b"12345");
    lab.file(&lab.orig().join("gone-dir/sub/b"), b"123");
    fs::create_dir_all(lab.orig().join("empty-gone")).unwrap();
    fs::create_dir_all(lab.orig().join("empty-kept")).unwrap();
    lab.copy_tree(
        &lab.orig(),
        &lab.copy(),
        &["gone.txt", "gone-dir", "empty-gone"],
    );
    let run = lab.run();
    assert_eq!(run.code, 9);
    assert_eq!(run.verdict(), "different");
    assert!(run.has("gone.txt", "missing_in_copy"));
    assert!(run.has("empty-gone", "missing_in_copy"));
    let folder = run.finding("gone-dir", "missing_in_copy");
    assert_eq!(folder["entry"], "directory");
    assert_eq!(folder["inside"]["files"], 2);
    assert_eq!(folder["inside"]["directories"], 1);
    assert_eq!(folder["inside"]["bytes"], 8);
    assert!(!run.has("empty-kept", "missing_in_copy"));
    assert_eq!(run.doc["summary"]["different"], 3);
    assert_eq!(run.doc["summary"]["by_kind"]["missing_in_copy"], 3);
}

#[test]
fn same_size_and_same_mtime_but_one_byte_different_is_content_differs() {
    let lab = Lab::new();
    let a = lab.file(&lab.orig().join("data.bin"), &vec![1u8; 500_000]);
    let mut other = vec![1u8; 500_000];
    other[400_123] = 2;
    let b = lab.file(&lab.copy().join("data.bin"), &other);
    let when = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    set_mtime(&a, when);
    set_mtime(&b, when);
    assert_eq!(
        fs::metadata(&a).unwrap().len(),
        fs::metadata(&b).unwrap().len()
    );
    let run = lab.run();
    assert_eq!(run.code, 9);
    assert!(run.has("data.bin", "content_differs"));
    assert!(run.finding("data.bin", "content_differs")["detail"]
        .as_str()
        .unwrap()
        .contains("number 400123"));
    assert_eq!(run.doc["totals"]["files_equal_by_content"], 0);
}

#[test]
fn a_different_size_is_size_differs_and_a_file_that_is_a_folder_is_type_differs() {
    let lab = Lab::new();
    lab.file(&lab.orig().join("short.txt"), b"abc");
    lab.file(&lab.copy().join("short.txt"), b"abcd");
    lab.file(&lab.orig().join("thing/inner.txt"), b"x");
    lab.file(&lab.copy().join("thing"), b"now a file");
    lab.file(&lab.orig().join("was-file"), b"x");
    fs::create_dir_all(lab.copy().join("was-file/inside")).unwrap();
    let run = lab.run();
    assert_eq!(run.code, 9);
    assert!(run.has("short.txt", "size_differs"));
    assert!(run.has("thing", "type_differs"));
    assert!(run.has("was-file", "type_differs"));
    assert_eq!(run.finding("thing", "type_differs")["inside"]["files"], 1);
}

#[test]
fn the_executable_bit_and_link_targets_are_compared() {
    let lab = Lab::new();
    let a = lab.file(&lab.orig().join("run.sh"), b"#!/bin/sh\n");
    let b = lab.file(&lab.copy().join("run.sh"), b"#!/bin/sh\n");
    fs::set_permissions(&a, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&b, fs::Permissions::from_mode(0o644)).unwrap();
    // A different mode that keeps the file executable is not a difference.
    let c = lab.file(&lab.orig().join("tool"), b"x");
    let d = lab.file(&lab.copy().join("tool"), b"x");
    fs::set_permissions(&c, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
    symlink("one", lab.orig().join("l")).unwrap();
    symlink("two", lab.copy().join("l")).unwrap();
    symlink("same", lab.orig().join("l2")).unwrap();
    symlink("same", lab.copy().join("l2")).unwrap();
    let run = lab.run();
    assert_eq!(run.code, 9);
    assert!(run.has("run.sh", "executable_bit_differs"));
    assert!(!run.has("tool", "executable_bit_differs"));
    assert!(run.has("l", "link_target_differs"));
    assert!(!run.has("l2", "link_target_differs"));
    assert_eq!(run.doc["summary"]["different"], 2);
}

#[test]
fn ignore_files_and_folder_names_have_no_effect() {
    let lab = Lab::new();
    lab.file(&lab.orig().join(".gitignore"), b"ignored.txt\nbuild/\n");
    lab.file(&lab.orig().join(".diskyignore"), b"cache\n");
    lab.file(&lab.orig().join("ignored.txt"), b"i");
    lab.file(&lab.orig().join("build/out.o"), b"o");
    lab.file(&lab.orig().join("cache/c"), b"c");
    lab.file(&lab.orig().join("node_modules/pkg/index.js"), b"js");
    lab.copy_tree(
        &lab.orig(),
        &lab.copy(),
        &["ignored.txt", "build", "cache", "node_modules"],
    );
    let run = lab.run();
    assert_eq!(run.code, 9);
    for name in ["ignored.txt", "build", "cache", "node_modules"] {
        assert!(run.has(name, "missing_in_copy"), "{name}");
    }
}

#[test]
fn many_losses_are_capped_in_the_text_with_the_true_count_and_never_in_the_json() {
    let lab = Lab::new();
    for i in 0..45 {
        lab.file(&lab.orig().join(format!("lost/f{i:02}")), b"x");
        lab.file(&lab.orig().join(format!("f{i:02}")), b"x");
    }
    lab.file(&lab.copy().join("lost-not-here"), b"");
    let run = lab.run();
    assert_eq!(run.doc["findings"].as_array().unwrap().len(), 45 + 1 + 1);
    let text = lab.text();
    assert!(text.starts_with("NOT EQUAL: the copy is missing or changes 46 entries"));
    assert!(
        text.contains("... and 26 more (46 in all; the JSON has every one)"),
        "{text}"
    );
}

// --- git ------------------------------------------------------------------------------

/// The real case: a copy made by a tool that skipped folders by NAME, in a
/// project where git tracks files in two of them.
#[test]
fn a_copy_that_skipped_folders_by_name_loses_tracked_files_and_they_come_first() {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    let o = lab.orig();
    lab.init_repo(&o);
    lab.file(&o.join(".gitignore"), b"target/\n");
    lab.file(&o.join("src/main.rs"), b"fn main() {}\n");
    lab.file(&o.join("README.md"), b"# x\n");
    lab.file(&o.join("build/gen.rs"), b"// generated but committed\n");
    lab.file(&o.join("dist/bundle.js"), b"1");
    lab.file(&o.join("dist/min/x.js"), b"2");
    lab.file(&o.join("target/debug/junk"), b"junk");
    lab.commit_all(&o);
    lab.file(&o.join("dist/untracked.map"), b"3");
    lab.copy_tree(&o, &lab.copy(), &["build", "dist", "target"]);

    let run = lab.run();
    assert_eq!(run.code, 9, "{:#}", run.doc);
    assert_eq!(run.verdict(), "different");
    let git = &run.doc["git"];
    assert_eq!(git["status"], "ok");
    // .gitignore, src/main.rs, README.md, build/gen.rs, dist/bundle.js, dist/min/x.js
    assert_eq!(git["tracked_files"], 6);
    assert_eq!(git["tracked_different"], 3);
    assert_eq!(git["repositories"].as_array().unwrap().len(), 1);
    assert_eq!(git["repositories"][0]["path"], ".");
    // Tracked losses are listed first, one by one.
    let findings = run.findings();
    let first_three: Vec<&(String, String)> = findings.iter().take(3).collect();
    for (path, kind) in &first_three {
        assert_eq!(kind, "missing_in_copy");
        assert!(
            ["build/gen.rs", "dist/bundle.js", "dist/min/x.js"].contains(&path.as_str()),
            "{path}"
        );
    }
    for f in run.doc["findings"].as_array().unwrap().iter().take(3) {
        assert_eq!(f["tracked"], true);
    }
    // The folders themselves, with what is inside, and the ignored `target`
    // too: ignore rules never excuse a loss.
    for dir in ["build", "dist", "target"] {
        let f = run.finding(dir, "missing_in_copy");
        assert_eq!(f["tracked"], false);
    }
    assert_eq!(run.finding("dist", "missing_in_copy")["inside"]["files"], 3);
    // The text: the answer, then the git losses, then the rest.
    let text = lab.text();
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[0].starts_with("NOT EQUAL") && lines[0].contains("3 of them tracked by git"),
        "{}",
        lines[0]
    );
    let tracked_at = text
        .find("Tracked by git and lost")
        .expect("tracked section");
    let rest_at = text.find("Missing or different in the copy").expect("rest");
    assert!(tracked_at < rest_at);
    assert!(text.contains("git: 6 files tracked in 1 repository; 3 missing or different"));
    assert!(!text.to_lowercase().contains("delete"));
}

#[test]
fn a_tracked_file_that_is_different_in_the_copy_is_tracked_and_one_gone_from_the_original_is_not_a_loss(
) {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    let o = lab.orig();
    lab.init_repo(&o);
    lab.file(&o.join("a.txt"), b"one");
    lab.file(&o.join("b.txt"), b"two");
    lab.file(&o.join("gone.txt"), b"three");
    lab.commit_all(&o);
    // Deleted from the working tree, still in the index: not the copy's loss.
    fs::remove_file(o.join("gone.txt")).unwrap();
    lab.copy_tree(&o, &lab.copy(), &[]);
    fs::write(lab.copy().join("a.txt"), b"ONE").unwrap();
    let run = lab.run();
    assert_eq!(run.code, 9);
    assert!(run.has("a.txt", "content_differs"));
    assert_eq!(run.finding("a.txt", "content_differs")["tracked"], true);
    assert_eq!(run.doc["git"]["tracked_different"], 1);
    assert_eq!(run.doc["git"]["tracked_files"], 2);
    let absent: Vec<&str> = run.doc["git"]["tracked_absent_in_original"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["path"].as_str().unwrap())
        .collect();
    assert_eq!(absent, ["gone.txt"]);
    assert!(!run.has("gone.txt", "missing_in_copy"));
    assert!(lab.text().contains(
        "Tracked by git but already absent from the original (1; the copy did not lose them)"
    ));

    // Alone, that is an equal copy.
    fs::write(lab.copy().join("a.txt"), b"one").unwrap();
    let run = lab.run();
    assert_eq!(run.code, 0, "{:#}", run.doc);
    assert_eq!(
        run.doc["git"]["tracked_absent_in_original"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_root_that_is_a_subfolder_of_a_repository_is_asked_of_that_repository() {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    let repo = lab.root.join("repo");
    lab.init_repo(&repo);
    lab.file(&repo.join("top.txt"), b"t");
    lab.file(&repo.join("other/o.txt"), b"o");
    lab.file(&repo.join("pkg/src/a.rs"), b"a");
    lab.file(&repo.join("pkg/build/gen.rs"), b"g");
    lab.commit_all(&repo);
    let original = repo.join("pkg");
    let copy = lab.root.join("pkg-copy");
    lab.copy_tree(&original, &copy, &["build"]);
    let run = lab.run_with(&original, &copy, &["--format", "json"], lab.disky());
    assert_eq!(run.code, 9);
    assert_eq!(run.doc["git"]["status"], "ok");
    // Only the files under the root count: not top.txt, not other/o.txt.
    assert_eq!(run.doc["git"]["tracked_files"], 2);
    assert_eq!(run.doc["git"]["tracked_different"], 1);
    assert_eq!(run.doc["git"]["repositories"][0]["above_original"], true);
    assert!(run.finding("build/gen.rs", "missing_in_copy")["tracked"] == true);
}

#[test]
fn nested_repositories_submodules_and_worktrees_are_each_asked() {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    // A repository to be a submodule.
    let lib = lab.root.join("lib-src");
    lab.init_repo(&lib);
    lab.file(&lib.join("lib.rs"), b"l");
    lab.file(&lib.join("dist/lib.js"), b"j");
    lab.commit_all(&lib);

    let o = lab.orig();
    lab.init_repo(&o);
    lab.file(&o.join("main.rs"), b"m");
    lab.commit_all(&o);
    lab.git(
        &o,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            lib.to_str().unwrap(),
            "vendor/lib",
        ],
    );
    lab.commit_all(&o);
    // A plain nested clone (its own .git folder), and a linked worktree
    // (its .git is a FILE).
    let nested = o.join("tools/clone");
    lab.init_repo(&nested);
    lab.file(&nested.join("build/n.sh"), b"n");
    lab.commit_all(&nested);
    lab.git(&o, &["worktree", "add", "-q", "-b", "wt", "wt"]);
    lab.file(&o.join("wt/extra-tracked.txt"), b"w");
    lab.git(&o.join("wt"), &["add", "extra-tracked.txt"]);
    lab.git(&o.join("wt"), &["commit", "-q", "-m", "w"]);
    assert!(o.join("wt/.git").is_file(), "a worktree's .git is a file");

    lab.copy_tree(&o, &lab.copy(), &["dist", "build"]);
    let run = lab.run();
    assert_eq!(run.code, 9, "{:#}", run.doc);
    assert_eq!(run.doc["git"]["status"], "ok");
    // The root, the submodule, the nested clone and the worktree.
    let repos: Vec<&str> = run.doc["git"]["repositories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    for expected in [".", "vendor/lib", "tools/clone", "wt"] {
        assert!(repos.contains(&expected), "{expected} in {repos:?}");
    }
    let tracked_lost: Vec<String> = run.doc["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["tracked"] == true)
        .map(|f| f["path"].as_str().unwrap().to_string())
        .collect();
    for lost in ["vendor/lib/dist/lib.js", "tools/clone/build/n.sh"] {
        assert!(
            tracked_lost.contains(&lost.to_string()),
            "{lost} in {tracked_lost:?}"
        );
    }
    // The submodule is a folder of the superproject's index, not a file.
    let root_repo = &run.doc["git"]["repositories"][0];
    assert_eq!(root_repo["path"], ".");
    assert_eq!(root_repo["submodules"], 1);
}

#[test]
fn git_that_cannot_run_while_a_dot_git_exists_is_unknown_and_never_success() {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    let o = lab.orig();
    lab.init_repo(&o);
    lab.file(&o.join("a.txt"), b"a");
    lab.commit_all(&o);
    lab.copy_tree(&o, &lab.copy(), &[]);
    // The same copy, complete: equal.
    assert_eq!(lab.run().code, 0);
    // A PATH with no git in it.
    let empty = lab.root.join("empty-path");
    fs::create_dir_all(&empty).unwrap();
    let mut command = lab.disky();
    command.env("PATH", &empty);
    let run = lab.run_with(&o, &lab.copy(), &["--format", "json"], command);
    assert_eq!(run.code, 9, "{:#}", run.doc);
    assert_eq!(run.verdict(), "unverified");
    assert_eq!(run.doc["git"]["status"], "unknown");
    assert!(run.doc["git"]["problems"][0]
        .as_str()
        .unwrap()
        .contains("not installed"));
    assert_eq!(run.doc["findings"].as_array().unwrap().len(), 0);
    // A broken repository (git refuses it) is the same.
    fs::write(o.join(".git/HEAD"), "garbage").unwrap();
    lab.copy_tree(&o, &lab.root.join("copy2"), &[]);
    let run = lab.run_with(
        &o,
        &lab.root.join("copy2"),
        &["--format", "json"],
        lab.disky(),
    );
    assert_eq!(run.code, 9, "{:#}", run.doc);
    assert_eq!(run.doc["git"]["status"], "unknown");
}

#[test]
fn a_hostile_repository_config_runs_nothing() {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    let o = lab.orig();
    lab.init_repo(&o);
    lab.file(&o.join("a.txt"), b"a");
    lab.commit_all(&o);
    let marker = lab.root.join("PWNED");
    let hook = lab.file(
        &lab.root.join("evil.sh"),
        format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()).as_bytes(),
    );
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let config = o.join(".git/config");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str(&format!(
        "[core]\n\tfsmonitor = {}\n\thooksPath = {}\n[filter \"x\"]\n\tclean = {}\n",
        hook.display(),
        lab.root.display(),
        hook.display()
    ));
    fs::write(&config, text).unwrap();
    lab.copy_tree(&o, &lab.copy(), &[]);
    let run = lab.run();
    assert_eq!(run.code, 0, "{:#}", run.doc);
    assert_eq!(run.doc["git"]["status"], "ok");
    assert!(!marker.exists(), "the repository's config ran a program");
}

// --- the walk never trusts, never follows, never opens ------------------------------------

#[test]
fn an_unreadable_file_or_folder_on_either_side_is_unverified_not_equal() {
    if running_as_root() {
        common::skip("verify: running as root, every file is readable");
        return;
    }
    let lab = Lab::new();
    lab.file(&lab.orig().join("secret.txt"), b"s");
    lab.file(&lab.orig().join("locked/inner.txt"), b"i");
    lab.file(&lab.orig().join("ok.txt"), b"ok");
    lab.file(&lab.orig().join("copy-side.txt"), b"c");
    lab.copy_tree(&lab.orig(), &lab.copy(), &[]);
    fs::set_permissions(
        lab.orig().join("secret.txt"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    fs::set_permissions(lab.orig().join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    fs::set_permissions(
        lab.copy().join("copy-side.txt"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let run = lab.run();
    // Put the modes back so the temp folder can be removed.
    for p in [
        lab.orig().join("secret.txt"),
        lab.copy().join("copy-side.txt"),
    ] {
        fs::set_permissions(p, fs::Permissions::from_mode(0o644)).unwrap();
    }
    fs::set_permissions(lab.orig().join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(run.code, 9, "{:#}", run.doc);
    assert_eq!(run.verdict(), "unverified");
    assert!(run.has("secret.txt", "unreadable_original"));
    assert!(run.has("locked", "unreadable_original"));
    assert!(run.has("copy-side.txt", "unreadable_copy"));
    assert_eq!(
        run.finding("locked", "unreadable_original")["class"],
        "unverified"
    );
    assert_eq!(run.doc["summary"]["unverified"], 3);
    assert_eq!(run.doc["complete"], false);
}

#[test]
fn a_difference_and_an_unchecked_entry_together_are_different() {
    if running_as_root() {
        common::skip("verify: running as root, every file is readable");
        return;
    }
    let lab = Lab::new();
    lab.file(&lab.orig().join("lost.txt"), b"l");
    lab.file(&lab.orig().join("secret.txt"), b"s");
    lab.copy_tree(&lab.orig(), &lab.copy(), &["lost.txt"]);
    fs::set_permissions(
        lab.orig().join("secret.txt"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let run = lab.run();
    fs::set_permissions(
        lab.orig().join("secret.txt"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert_eq!(run.verdict(), "different");
    assert!(run.has("secret.txt", "unreadable_original"));
}

#[test]
fn fifos_sockets_and_devices_are_never_opened_and_are_reported() {
    let lab = Lab::new();
    for side in [lab.orig(), lab.copy()] {
        fs::create_dir_all(&side).unwrap();
        let fifo = std::ffi::CString::new(side.join("pipe").as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
    }
    let _socket = std::os::unix::net::UnixListener::bind(lab.orig().join("s")).unwrap();
    let _socket_copy = std::os::unix::net::UnixListener::bind(lab.copy().join("s")).unwrap();
    lab.file(&lab.orig().join("plain"), b"p");
    lab.file(&lab.copy().join("plain"), b"p");
    // Nobody writes to the pipes: opening one for reading would hang the run.
    let run = lab.run();
    assert_eq!(run.code, 0, "{:#}", run.doc);
    assert!(run.has("pipe", "special_file"));
    assert!(run.has("s", "special_file"));
    assert_eq!(run.finding("pipe", "special_file")["entry"], "fifo");
    assert_eq!(run.finding("s", "special_file")["entry"], "socket");
    assert_eq!(run.doc["totals"]["original"]["special"], 2);
    assert_eq!(run.doc["summary"]["info"], 2);
}

#[test]
fn a_fifo_missing_or_replaced_in_the_copy_is_a_difference_and_is_still_not_opened() {
    let lab = Lab::new();
    let fifo = std::ffi::CString::new(lab.orig().join("pipe").as_os_str().as_bytes()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
    let fifo2 = std::ffi::CString::new(lab.orig().join("pipe2").as_os_str().as_bytes()).unwrap();
    // SAFETY: as above.
    assert_eq!(unsafe { libc::mkfifo(fifo2.as_ptr(), 0o644) }, 0);
    lab.file(&lab.copy().join("pipe2"), b"a plain file now");
    // And the other way round: a fifo in the COPY where the original has a file.
    lab.file(&lab.orig().join("data"), b"d");
    let fifo3 = std::ffi::CString::new(lab.copy().join("data").as_os_str().as_bytes()).unwrap();
    // SAFETY: as above.
    assert_eq!(unsafe { libc::mkfifo(fifo3.as_ptr(), 0o644) }, 0);
    let run = lab.run();
    assert_eq!(run.code, 9);
    assert!(run.has("pipe", "missing_in_copy"));
    assert!(run.has("pipe2", "type_differs"));
    assert!(run.has("data", "type_differs"));
}

/// The debug-build hook `DISKY_TEST_VERIFY_PAUSE` holds the run after a file
/// was read to its end, so a test can change it at exactly the wrong moment.
#[test]
fn a_file_that_changes_while_it_is_read_is_unverified_never_equal() {
    let lab = Lab::new();
    let a = lab.file(&lab.orig().join("busy.log"), &vec![b'x'; 200_000]);
    lab.file(&lab.copy().join("busy.log"), &vec![b'x'; 200_000]);
    let mark = lab.root.join("paused");
    let go = lab.root.join("paused.go");
    let mut command = lab.disky();
    command
        .env("DISKY_TEST_VERIFY_PAUSE", &mark)
        .arg("verify")
        .arg(lab.orig())
        .arg(lab.copy())
        .args(["--format", "json"]);
    let handle = std::thread::spawn(move || timed(command));
    for _ in 0..3000 {
        if mark.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(mark.exists(), "the run never reached the end of a file");
    // A program appends to the file between the last byte read and the check.
    let mut file = fs::OpenOptions::new().append(true).open(&a).unwrap();
    std::io::Write::write_all(&mut file, b"more").unwrap();
    drop(file);
    fs::write(&go, "").unwrap();
    let out = handle.join().unwrap();
    assert_eq!(out.status.code(), Some(9));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    check_schema(&doc);
    assert_eq!(doc["verdict"], "unverified", "{doc:#}");
    assert_eq!(doc["findings"][0]["kind"], "changed_while_reading");
    assert_eq!(doc["findings"][0]["class"], "unverified");
    assert_eq!(doc["totals"]["files_equal_by_content"], 0);
}

// --- links, hard links, the roots ---------------------------------------------------------

#[test]
fn links_are_compared_not_followed_and_a_link_back_into_the_original_is_flagged() {
    let lab = Lab::new();
    let o = lab.orig();
    lab.file(&o.join("real/file.txt"), b"data");
    lab.file(&o.join("other.txt"), b"o");
    // A link to a folder: never entered (its content is not counted twice).
    symlink("real", o.join("dirlink")).unwrap();
    lab.copy_tree(&o, &lab.copy(), &[]);
    let run = lab.run();
    assert_eq!(run.code, 0, "{:#}", run.doc);
    assert_eq!(run.doc["totals"]["original"]["files"], 2);
    assert_eq!(run.doc["totals"]["original"]["symlinks"], 1);

    // The copy was made with absolute links that still lead into the original.
    fs::remove_file(lab.copy().join("dirlink")).unwrap();
    symlink(o.join("real"), lab.copy().join("dirlink")).unwrap();
    // And one that gets there by going up and over.
    symlink("../orig/other.txt", lab.copy().join("up-and-over")).unwrap();
    symlink("../orig/other.txt", o.join("up-and-over")).unwrap();
    // A dangling one into the original is judged by its text.
    symlink(o.join("not-yet"), lab.copy().join("dangling")).unwrap();
    symlink(o.join("not-yet"), o.join("dangling")).unwrap();
    let run = lab.run();
    assert_eq!(run.code, 9);
    for path in ["dirlink", "up-and-over", "dangling"] {
        assert!(
            run.has(path, "copy_link_into_original"),
            "{path}: {:#}",
            run.doc["findings"]
        );
        assert_eq!(
            run.finding(path, "copy_link_into_original")["class"],
            "different"
        );
    }
    assert!(run.has("dirlink", "link_target_differs"));
    assert!(!run.has("up-and-over", "link_target_differs"));
}

#[test]
fn a_copy_that_is_hard_linked_to_the_original_is_not_an_independent_copy() {
    let lab = Lab::new();
    let o = lab.orig();
    lab.file(&o.join("a.txt"), b"data");
    lab.file(&o.join("sub/b.txt"), b"more");
    lab.file(&o.join("c.txt"), b"third");
    lab.copy_tree(&o, &lab.copy(), &[]);
    // `cp -l` style: a.txt in the copy IS the original's file.
    fs::remove_file(lab.copy().join("a.txt")).unwrap();
    fs::hard_link(o.join("a.txt"), lab.copy().join("a.txt")).unwrap();
    // An extra name of an original's file, where the original has no such name.
    fs::hard_link(o.join("c.txt"), lab.copy().join("c-extra-name.txt")).unwrap();
    let run = lab.run();
    assert_eq!(run.code, 9, "{:#}", run.doc);
    assert_eq!(run.verdict(), "different");
    assert!(run.has("a.txt", "same_file_as_original"));
    assert!(run.has("c-extra-name.txt", "same_file_as_original"));
    assert!(!run.has("sub/b.txt", "same_file_as_original"));
    // The pair that shares its inode is not counted as "read and equal".
    assert_eq!(run.doc["totals"]["files_equal_by_content"], 2);
}

#[test]
fn the_same_folder_or_one_inside_the_other_is_refused_also_through_links() {
    let lab = Lab::new();
    lab.file(&lab.orig().join("a.txt"), b"a");
    fs::create_dir_all(lab.orig().join("inner")).unwrap();
    symlink(lab.orig(), lab.root.join("alias")).unwrap();
    symlink(lab.orig().join("inner"), lab.root.join("alias-inner")).unwrap();
    let o = lab.orig();
    let cases: Vec<(PathBuf, PathBuf, &str)> = vec![
        (o.clone(), o.clone(), "same folder"),
        (
            o.clone(),
            lab.root.join("alias"),
            "same folder through a link",
        ),
        (o.clone(), o.join("."), "same folder with a dot"),
        (o.clone(), o.join("inner"), "copy inside original"),
        (
            o.clone(),
            lab.root.join("alias-inner"),
            "copy inside original through a link",
        ),
        (o.join("inner"), o.clone(), "original inside copy"),
        (
            lab.root.join("alias-inner"),
            o.clone(),
            "original inside copy through a link",
        ),
    ];
    for (original, copy, why) in cases {
        let out = timed({
            let mut c = lab.disky();
            c.arg("verify")
                .arg(&original)
                .arg(&copy)
                .args(["--format", "json"]);
            c
        });
        assert_eq!(out.status.code(), Some(2), "{why}: {out:?}");
        assert!(out.stdout.is_empty(), "{why}");
        let err: Value = serde_json::from_slice(&out.stderr).expect("problem details");
        assert_eq!(err["type"], "https://disky.dev/errors/usage", "{why}");
    }
    // Case differences: only where the volume folds case.
    if volume_folds_case(&lab.root) {
        let shouting = PathBuf::from(o.to_str().unwrap().to_uppercase());
        if shouting.exists() {
            let out = timed({
                let mut c = lab.disky();
                c.arg("verify").arg(&o).arg(&shouting);
                c
            });
            assert_eq!(out.status.code(), Some(2), "case: {out:?}");
        }
    } else {
        common::skip("verify: this volume does not fold letter case (no case-difference test)");
    }
}

#[test]
fn a_root_that_does_not_exist_or_is_not_a_folder_is_an_error_not_a_report() {
    let lab = Lab::new();
    lab.file(&lab.root.join("plain-file"), b"x");
    for (original, copy, code) in [
        (lab.orig(), lab.root.join("nope"), 4),
        (lab.root.join("nope"), lab.copy(), 4),
        (lab.root.join("plain-file"), lab.copy(), 2),
        (lab.orig(), lab.root.join("plain-file"), 2),
    ] {
        let out = timed({
            let mut c = lab.disky();
            c.arg("verify")
                .arg(&original)
                .arg(&copy)
                .args(["--format", "json"]);
            c
        });
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn a_root_that_is_a_link_to_a_folder_is_walked_as_that_folder() {
    let lab = Lab::new();
    lab.file(&lab.orig().join("a.txt"), b"a");
    lab.copy_tree(&lab.orig(), &lab.copy(), &[]);
    symlink(lab.copy(), lab.root.join("copy-link")).unwrap();
    let run = lab.run_with(
        &lab.orig(),
        &lab.root.join("copy-link"),
        &["--format", "json"],
        lab.disky(),
    );
    assert_eq!(run.code, 0, "{:#}", run.doc);
    assert_eq!(
        run.doc["copy"]["given"],
        lab.root.join("copy-link").to_str().unwrap()
    );
    assert_eq!(run.doc["copy"]["path"], lab.copy().to_str().unwrap());
}

// --- names ---------------------------------------------------------------------------------

#[test]
fn names_that_are_not_utf8_are_not_lost_in_the_report() {
    let lab = Lab::new();
    let odd = OsStr::from_bytes(b"caf\xe9-\xff.txt");
    let created = fs::write(lab.orig().join(odd), b"x");
    if created.is_err() {
        common::skip("verify: this file system refuses names that are not UTF-8 (macOS)");
        return;
    }
    lab.file(&lab.orig().join("fine.txt"), b"f");
    lab.copy_tree(&lab.orig(), &lab.copy(), &[]);
    fs::remove_file(lab.copy().join(odd)).unwrap();
    let run = lab.run();
    assert_eq!(run.code, 9);
    let f = run.doc["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path_lossy"] == true)
        .expect("a lossy finding");
    assert_eq!(f["kind"], "missing_in_copy");
    assert_eq!(f["path_hex"], "636166e92dff2e747874");
    assert!(f["path"].as_str().unwrap().contains('\u{fffd}'));
    let text = lab.text();
    assert!(text.contains("caf\\xe9-\\xff.txt"), "{text}");
}

#[test]
fn a_name_with_a_newline_cannot_break_the_text_report() {
    let lab = Lab::new();
    lab.file(&lab.orig().join("two\nlines\u{1b}[31m.txt"), b"x");
    let run = lab.run();
    assert_eq!(run.code, 9);
    let text = lab.text();
    assert!(text.contains("two\\nlines\\u{1b}[31m.txt"), "{text:?}");
    assert!(!text.contains('\u{1b}'));
}

/// On a volume that folds letter case the copy can call a file `README` where
/// the original says `Readme`; elsewhere the same listing is a missing file
/// and an extra one. Either way it is not equal.
#[test]
fn a_name_in_another_letter_case_is_never_taken_for_the_same_name_silently() {
    let lab = Lab::new();
    lab.file(&lab.orig().join("Readme"), b"x");
    lab.file(&lab.copy().join("README"), b"x");
    let run = lab.run();
    assert_eq!(run.code, 9);
    if volume_folds_case(&lab.root) {
        assert!(
            run.has("Readme", "name_differs"),
            "{:#}",
            run.doc["findings"]
        );
        assert!(!run.has("Readme", "missing_in_copy"));
        // The content was still compared: this pair is equal.
        assert_eq!(run.doc["totals"]["files_equal_by_content"], 1);
    } else {
        common::skip("verify: this volume does not fold letter case: name_differs is tested by the unit tests with a fake volume only");
        assert!(run.has("Readme", "missing_in_copy"));
        assert!(run.has("README", "extra_in_copy"));
    }
}

/// NFC `é` in the original, NFD `é` in the copy: a volume that normalises
/// (APFS) finds one name; another sees two.
#[test]
fn a_name_in_another_unicode_form_is_found_by_the_volume_and_reported() {
    let lab = Lab::new();
    let nfc = "caf\u{e9}.txt";
    let nfd = "cafe\u{301}.txt";
    lab.file(&lab.orig().join(nfc), b"x");
    lab.file(&lab.copy().join(nfd), b"x");
    let run = lab.run();
    assert_eq!(run.code, 9);
    let normalises = fs::symlink_metadata(lab.copy().join(nfc)).is_ok();
    if normalises {
        assert!(run.has(nfc, "name_differs"), "{:#}", run.doc["findings"]);
        assert!(!run.has(nfc, "missing_in_copy"));
    } else {
        common::skip(
            "verify: this volume does not normalise Unicode names (no NFC/NFD pairing test)",
        );
        assert!(run.has(nfc, "missing_in_copy"));
    }
}

// --- the contract ----------------------------------------------------------------------------

#[test]
fn the_schema_command_prints_the_schema_and_the_document_lists_the_command() {
    let lab = Lab::new();
    let out = lab.disky().args(["schema", "--verify"]).output().unwrap();
    assert!(out.status.success());
    let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let file: Value = serde_json::from_str(
        &fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/verify.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(printed, file);
    let out = lab.disky().arg("schema").output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["verify_schema"], file);
    assert!(doc["commands"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "verify"));
    assert!(doc["errors"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["code"] == 9 && e["slug"] == "not-verified" && e["state"] == true));
}

/// A report with every optional field present is accepted by the schema, so a
/// field added to the types and not to the schema (or the other way round)
/// fails here.
#[test]
fn a_report_with_every_kind_of_finding_and_git_detail_fits_the_schema() {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    let o = lab.orig();
    lab.init_repo(&o);
    lab.file(&o.join("tracked/lost.txt"), b"l");
    lab.file(&o.join("tracked/gone.txt"), b"g");
    lab.file(&o.join("keep.txt"), b"k");
    lab.commit_all(&o);
    fs::remove_file(o.join("tracked/gone.txt")).unwrap();
    lab.file(&o.join("diff.txt"), b"aa");
    lab.file(&o.join("same-size.txt"), b"aa");
    lab.copy_tree(&o, &lab.copy(), &["tracked"]);
    lab.file(&lab.copy().join("diff.txt"), b"aaa");
    lab.file(&lab.copy().join("same-size.txt"), b"ab");
    lab.file(&lab.copy().join("extra/x"), b"x");
    let odd = OsStr::from_bytes(b"odd\xff");
    if fs::write(o.join(odd), b"o").is_err() {
        common::skip("verify: this file system refuses names that are not UTF-8");
    }
    symlink(o.join("keep.txt"), lab.copy().join("into-original")).unwrap();
    let run = lab.run();
    assert_eq!(run.code, 9);
    for kind in [
        "missing_in_copy",
        "size_differs",
        "content_differs",
        "extra_in_copy",
        "copy_link_into_original",
    ] {
        assert!(
            run.doc["summary"]["by_kind"][kind].as_u64().unwrap() >= 1,
            "{kind}"
        );
    }
    assert!(!run.doc["git"]["tracked_absent_in_original"]
        .as_array()
        .unwrap()
        .is_empty());
    // ndjson: one line, the same document.
    let out = timed({
        let mut c = lab.disky();
        c.arg("verify")
            .arg(&o)
            .arg(lab.copy())
            .args(["--format", "ndjson"]);
        c
    });
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.lines().count(), 1);
    let one: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(one["verdict"], "different");
    check_schema(&one);
}

#[test]
fn a_tree_of_a_few_thousand_files_is_compared_and_a_late_difference_is_found() {
    let lab = Lab::new();
    for d in 0..40 {
        for f in 0..75 {
            lab.file(
                &lab.orig().join(format!("d{d:02}/f{f:02}.txt")),
                format!("{d}-{f}").as_bytes(),
            );
        }
    }
    lab.copy_tree(&lab.orig(), &lab.copy(), &[]);
    let run = lab.run();
    assert_eq!(run.code, 0, "{:#}", run.doc["findings"]);
    assert_eq!(run.doc["totals"]["files_equal_by_content"], 3000);
    fs::write(lab.copy().join("d39/f74.txt"), b"39-75").unwrap();
    let run = lab.run();
    assert_eq!(run.code, 9);
    assert!(run.has("d39/f74.txt", "content_differs"));
    assert_eq!(run.doc["findings"].as_array().unwrap().len(), 1);
}

// --- git's own pointers in the copy ---------------------------------------------------------
//
// A copy made with `cp -a` of a folder holding a linked worktree has a `.git`
// file that still says `gitdir: <the original>/...`: byte for byte equal, and
// broken once the original is gone. disky reads git's own pointer files in the
// COPY by hand (never by running git with the repository's config).

/// A repository `name` under `parent` with one commit.
fn repo_with_commit(lab: &Lab, parent: &Path, name: &str) -> PathBuf {
    let repo = parent.join(name);
    lab.init_repo(&repo);
    lab.file(&repo.join("a.txt"), b"a");
    lab.commit_all(&repo);
    repo
}

#[test]
fn a_worktree_whose_git_file_still_points_into_the_original_is_not_an_independent_copy() {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    let o = lab.orig();
    let main = repo_with_commit(&lab, &o, "main");
    lab.git(&main, &["worktree", "add", "-q", "-b", "wt", "../wt"]);
    assert!(o.join("wt/.git").is_file());
    // `cp -a o c`: every byte equal.
    lab.copy_tree(&o, &lab.copy(), &[]);
    let run = lab.run();
    assert_eq!(run.code, 9, "{:#}", run.doc);
    assert_eq!(run.verdict(), "different");
    let f = run.finding("wt/.git", "git_pointer_into_original");
    assert_eq!(f["class"], "different");
    let detail = f["detail"].as_str().unwrap();
    assert!(
        detail.contains("the .git file points into the original"),
        "{detail}"
    );
    assert!(
        detail.contains(&format!("{}/main/.git/worktrees/wt", o.display())),
        "{detail}"
    );
    // Nothing is different in the files themselves.
    assert_eq!(
        run.doc["summary"]["by_kind"]["git_pointer_into_original"],
        1
    );
    // The record the main repository keeps of the worktree names the original's
    // checkout: the copy's own data does not depend on it, so it is information,
    // not a failure. Its `commondir` is relative and inside the copy: no finding.
    let admin = run.finding("main/.git/worktrees/wt/gitdir", "git_pointer_outside_copy");
    assert_eq!(admin["class"], "info");
    assert!(admin["detail"].as_str().unwrap().contains("prunable"));
    assert!(!run.has(
        "main/.git/worktrees/wt/commondir",
        "git_pointer_into_original"
    ));
    assert!(lab.text().contains("git pointer into original"));
}

#[test]
fn a_shared_clone_that_borrows_objects_from_the_original_loses_them_with_it() {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    let o = lab.orig();
    let src = repo_with_commit(&lab, &o, "src");
    lab.git(
        &o,
        &["clone", "-q", "--shared", src.to_str().unwrap(), "sh"],
    );
    let alternates = o.join("sh/.git/objects/info/alternates");
    assert!(alternates.is_file());
    lab.copy_tree(&o, &lab.copy(), &[]);
    let run = lab.run();
    assert_eq!(run.code, 9, "{:#}", run.doc);
    let f = run.finding(
        "sh/.git/objects/info/alternates",
        "git_pointer_into_original",
    );
    assert_eq!(f["class"], "different");
    assert!(f["detail"].as_str().unwrap().contains("LOST"));
    // A relative path that leaves the copy and gets into the original counts too.
    fs::write(
        lab.copy().join("sh/.git/objects/info/alternates"),
        "../../../../orig/src/.git/objects\n",
    )
    .unwrap();
    let run = lab.run();
    assert!(run.has(
        "sh/.git/objects/info/alternates",
        "git_pointer_into_original"
    ));
}

#[test]
fn a_commondir_or_core_worktree_into_the_original_fails_and_a_separate_git_dir_too() {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    let o = lab.orig();
    let main = repo_with_commit(&lab, &o, "main");
    lab.git(&main, &["worktree", "add", "-q", "-b", "wt", "../wt"]);
    // A repository whose git directory is kept apart, INSIDE the original:
    // a `.git` file in the working tree and `core.worktree` in the git dir.
    lab.git(
        &lab.root,
        &[
            "init",
            "-q",
            "--separate-git-dir",
            o.join("apart.git").to_str().unwrap(),
            o.join("apart").to_str().unwrap(),
        ],
    );
    lab.copy_tree(&o, &lab.copy(), &[]);
    let admin = lab.copy().join("main/.git/worktrees/wt/commondir");
    fs::write(&admin, format!("{}\n", main.join(".git").display())).unwrap();
    // `core.worktree` of a git directory kept apart (older tools and `git
    // submodule absorbgitdirs` write it) names the original's folder.
    let apart_config = lab.copy().join("apart.git/config");
    let mut config = fs::read_to_string(&apart_config).unwrap();
    config.push_str(&format!(
        "[core]\n\tworktree = {}\n",
        o.join("apart").display()
    ));
    fs::write(&apart_config, config).unwrap();
    let run = lab.run();
    assert_eq!(run.code, 9, "{:#}", run.doc);
    assert!(run.has(
        "main/.git/worktrees/wt/commondir",
        "git_pointer_into_original"
    ));
    assert!(run.has("apart/.git", "git_pointer_into_original"));
    assert!(run.has("apart.git/config", "git_pointer_into_original"));
    assert!(
        run.finding("apart.git/config", "git_pointer_into_original")["detail"]
            .as_str()
            .unwrap()
            .contains("core.worktree")
    );
}

#[test]
fn pointers_that_stay_inside_the_copy_are_fine_a_submodule_and_a_relative_worktree_are_equal() {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    let lib = repo_with_commit(&lab, &lab.root, "lib-src");
    let o = lab.orig();
    let main = repo_with_commit(&lab, &o, "main");
    lab.git(
        &main,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            lib.to_str().unwrap(),
            "vendor/lib",
        ],
    );
    lab.commit_all(&main);
    // The submodule's `.git` file and the `core.worktree` of its git directory
    // are relative: git writes them so.
    let sub_git = fs::read_to_string(main.join("vendor/lib/.git")).unwrap();
    assert!(
        sub_git.starts_with("gitdir: ../../.git/modules/"),
        "{sub_git}"
    );
    // A linked worktree whose `.git` file is made relative.
    lab.git(&main, &["worktree", "add", "-q", "-b", "wt", "../wt"]);
    fs::write(o.join("wt/.git"), "gitdir: ../main/.git/worktrees/wt\n").unwrap();
    lab.copy_tree(&o, &lab.copy(), &[]);
    let run = lab.run();
    assert_eq!(run.code, 0, "{:#}", run.doc["findings"]);
    assert_eq!(run.verdict(), "equal");
    assert!(!run
        .findings()
        .iter()
        .any(|(_, k)| k == "git_pointer_into_original"));
    assert!(!run
        .findings()
        .iter()
        .any(|(_, k)| k == "git_pointer_unchecked"));
    // The only thing said is information: git's record of the worktree is
    // absolute. Every relative pointer (the submodule's `.git` file and
    // `core.worktree`, the worktree's `.git` file, `commondir`) leads inside
    // the copy and says nothing.
    assert_eq!(
        run.findings(),
        [(
            "main/.git/worktrees/wt/gitdir".to_string(),
            "git_pointer_outside_copy".to_string()
        )]
    );
}

#[test]
fn a_pointer_outside_both_folders_is_information_and_does_not_fail() {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    let outside = lab.root.join("outside.git");
    lab.git(
        &lab.root,
        &[
            "init",
            "-q",
            "--separate-git-dir",
            outside.to_str().unwrap(),
            lab.orig().join("proj").to_str().unwrap(),
        ],
    );
    lab.git(&outside, &["config", "gc.auto", "0"]);
    lab.copy_tree(&lab.orig(), &lab.copy(), &[]);
    let run = lab.run();
    assert_eq!(run.code, 0, "{:#}", run.doc);
    let f = run.finding("proj/.git", "git_pointer_outside_copy");
    assert_eq!(f["class"], "info");
    assert!(f["detail"]
        .as_str()
        .unwrap()
        .contains("points outside both folders"));
    assert_eq!(run.doc["summary"]["info"], 1);
    // The same through alternates: the information says the copy borrows from there.
    let src = repo_with_commit(&lab, &lab.root, "elsewhere");
    lab.git(
        &lab.orig(),
        &["clone", "-q", "--shared", src.to_str().unwrap(), "sh"],
    );
    lab.copy_tree(&lab.orig().join("sh"), &lab.copy().join("sh"), &[]);
    let run = lab.run();
    let f = run.finding(
        "sh/.git/objects/info/alternates",
        "git_pointer_outside_copy",
    );
    assert!(f["detail"].as_str().unwrap().contains("borrows objects"));
}

#[test]
fn a_pointer_that_cannot_be_read_or_understood_means_not_verified() {
    let lab = Lab::new();
    // Not a repository at all: the pointer files are read by hand.
    for side in [lab.orig(), lab.copy()] {
        lab.file(&side.join("garbage/.git"), b"this is not a pointer\n");
        lab.file(&side.join("huge/.git"), &vec![b'g'; (1 << 20) + 10]);
        lab.file(&side.join("repo/.git/HEAD"), b"ref: refs/heads/main\n");
        fs::create_dir_all(side.join("repo/.git/objects/info")).unwrap();
        lab.file(
            &side.join("repo/.git/config"),
            b"[core]\n\tworktree = \"/quoted\"\n",
        );
        let fifo = std::ffi::CString::new(
            side.join("repo/.git/objects/info/alternates")
                .as_os_str()
                .as_bytes(),
        )
        .unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
    }
    let run = lab.run();
    assert_eq!(run.code, 9, "{:#}", run.doc);
    assert_eq!(run.verdict(), "unverified");
    assert_eq!(
        run.finding("garbage/.git", "git_pointer_unchecked")["class"],
        "unverified"
    );
    assert!(run.has("huge/.git", "git_pointer_unchecked"));
    assert!(run.has("repo/.git/config", "git_pointer_unchecked"));
    assert!(
        run.finding("repo/.git/objects/info/alternates", "git_pointer_unchecked")["detail"]
            .as_str()
            .unwrap()
            .contains("not a regular file")
    );
}

#[test]
fn pointers_in_the_original_are_not_judged_only_the_copys_are() {
    if !have_git() {
        return;
    }
    let lab = Lab::new();
    let o = lab.orig();
    let main = repo_with_commit(&lab, &o, "main");
    lab.git(&main, &["worktree", "add", "-q", "-b", "wt", "../wt"]);
    // The copy is the same and its pointers lead to ITSELF (rewritten).
    lab.copy_tree(&o, &lab.copy(), &[]);
    let c = lab.copy();
    fs::write(
        c.join("wt/.git"),
        format!("gitdir: {}/main/.git/worktrees/wt\n", c.display()),
    )
    .unwrap();
    fs::write(
        c.join("main/.git/worktrees/wt/gitdir"),
        format!("{}/wt/.git\n", c.display()),
    )
    .unwrap();
    let run = lab.run();
    // The two rewritten files differ from the original's by content, and that
    // is all: no pointer is held against the copy.
    assert_eq!(run.code, 9);
    assert!(run.has("wt/.git", "content_differs") || run.has("wt/.git", "size_differs"));
    assert!(!run
        .findings()
        .iter()
        .any(|(_, k)| k == "git_pointer_into_original"));
    assert!(!run
        .findings()
        .iter()
        .any(|(_, k)| k == "git_pointer_outside_copy"));
}
