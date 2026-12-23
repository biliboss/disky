//! `disky cleanup --plan FILE` and the plan format (`src/plan.rs`,
//! `schema/plan.schema.json`).
//!
//! Every test works in a throwaway folder with its own HOME and cache
//! variables, and no test runs `--apply`. The plans written by the real
//! binary are read back by `Plan::parse` and checked against the JSON Schema by
//! an independent validator (`boon`), so the types and the schema cannot
//! drift apart without a failure here.

mod common;

use disky::plan::{check_plain_absolute, BytesBasis, Plan, PlanError, PlanSource};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn disky_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_disky"))
}

/// The schema file, compiled by a validator that is not ours.
struct Validator {
    schemas: boon::Schemas,
    whole: boon::SchemaIndex,
    path: boon::SchemaIndex,
}

const SCHEMA_URL: &str = "https://disky.dev/schemas/plan-1.json";

impl Validator {
    fn new() -> Self {
        let document: Value = serde_json::from_str(
            &fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/plan.schema.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let mut compiler = boon::Compiler::new();
        compiler.enable_format_assertions();
        compiler.add_resource(SCHEMA_URL, document).unwrap();
        let mut schemas = boon::Schemas::new();
        let whole = compiler.compile(SCHEMA_URL, &mut schemas).unwrap();
        let path = compiler
            .compile(&format!("{SCHEMA_URL}#/$defs/Path"), &mut schemas)
            .unwrap();
        Validator {
            schemas,
            whole,
            path,
        }
    }

    fn check(&self, document: &Value) -> Result<(), String> {
        self.schemas
            .validate(document, self.whole)
            .map_err(|e| format!("{e:#}"))
    }

    fn accepts_path(&self, path: &str) -> bool {
        self.schemas
            .validate(&Value::String(path.to_string()), self.path)
            .is_ok()
    }
}

fn read_plan_text(file: &Path) -> String {
    fs::read_to_string(file).unwrap_or_else(|e| panic!("{}: {e}", file.display()))
}

/// Everything a plan written by the binary must satisfy: the independent
/// schema check, our own reader, and a byte-exact round trip.
fn assert_plan_is_sound(validator: &Validator, file: &Path) -> (Plan, Value) {
    let text = read_plan_text(file);
    let value: Value = serde_json::from_str(&text).expect("plan is JSON");
    if let Err(why) = validator.check(&value) {
        panic!("the schema refuses a plan the binary wrote: {why}\n{text}");
    }
    let plan = Plan::parse(text.as_bytes()).unwrap_or_else(|e| panic!("{e}\n{text}"));
    assert_eq!(
        plan.to_json_pretty(),
        text,
        "write -> read -> write changed the plan"
    );
    (plan, value)
}

struct Sandbox {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in ["home/work", "xdg", "uv", "data", "config"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        Sandbox { _tmp: tmp, root }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn work(&self) -> PathBuf {
        self.root.join("home/work")
    }

    fn db(&self) -> PathBuf {
        self.root.join("snap.db")
    }

    fn plan_file(&self) -> PathBuf {
        self.root.join("plan.json")
    }

    /// disky, with every place it could read or write inside the sandbox.
    fn disky(&self) -> Command {
        let mut command = Command::new(disky_bin());
        command
            .env("HOME", self.home())
            .env("XDG_CACHE_HOME", self.root.join("xdg"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("UV_CACHE_DIR", self.root.join("uv"))
            .env("DISKY_CONFIG_PATH", self.root.join("config/config.toml"))
            .env_remove("DISKY_FORMAT")
            .env_remove("DISKY_SNAPSHOT");
        command
    }

    fn scan(&self, rel: &str) {
        let out = self
            .disky()
            .arg("scan")
            .arg(self.root.join(rel))
            .arg("--db")
            .arg(self.db())
            .output()
            .unwrap();
        assert!(out.status.success(), "scan: {out:?}");
    }

    fn file(&self, rel: &str, body: &[u8]) -> PathBuf {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        path
    }

    /// A `node_modules` npm left (a lockfile and npm's own file), with a file
    /// in it: the folder cleanup calls `rebuilt`.
    fn rebuilt(&self, rel: &str) -> PathBuf {
        let folder = self.root.join(rel);
        assert_eq!(folder.file_name().unwrap(), "node_modules");
        let project = folder.parent().unwrap();
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("big.js"), vec![0u8; 4096]).unwrap();
        fs::write(folder.join(".package-lock.json"), "{}").unwrap();
        fs::write(project.join("package.json"), "{}").unwrap();
        fs::write(project.join("package-lock.json"), "{}").unwrap();
        folder
    }

    /// `node_modules` with no lockfile: nothing shows a tool rebuilds it.
    fn mystery(&self, rel: &str) -> PathBuf {
        let folder = self.root.join(rel);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("big.js"), vec![0u8; 4096]).unwrap();
        folder
    }

    /// `cleanup --snapshot <db> --format json` plus `extra`.
    fn cleanup(&self, extra: &[&str]) -> Output {
        self.disky()
            .args(["cleanup", "--format", "json", "--snapshot"])
            .arg(self.db())
            .args(extra)
            .output()
            .unwrap()
    }

    fn cleanup_json(&self, extra: &[&str]) -> Value {
        let out = self.cleanup(extra);
        assert!(out.status.success(), "cleanup {extra:?}: {out:?}");
        serde_json::from_slice(&out.stdout).expect("cleanup prints JSON")
    }

    /// `cleanup --path ...`, with `stdin` when `--paths-stdin0`.
    fn cleanup_paths(&self, args: &[&str], stdin: Option<&[u8]>) -> Output {
        let mut command = self.disky();
        command.args(["cleanup", "--format", "json"]).args(args);
        let Some(input) = stdin else {
            return command.output().unwrap();
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    }

    fn git(&self, cwd: &Path, args: &[&str]) {
        fs::write(
            self.home().join(".gitconfig"),
            "[user]\n\tname = t\n\temail = t@example.com\n[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n",
        )
        .unwrap();
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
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

fn git_works() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// A child process that is always killed and reaped.
struct Running(std::process::Child);

impl Running {
    fn sleeping_in(dir: &Path) -> Running {
        Running(
            Command::new("sleep")
                .arg("120")
                .current_dir(dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn kept_reason<'a>(plan: &'a Value, path: &Path) -> Option<&'a str> {
    plan["kept"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["path"] == path.display().to_string())
        .map(|k| k["reason"].as_str().unwrap())
}

fn step_paths(plan: &Plan) -> Vec<String> {
    plan.steps.iter().map(|s| s.hit.path.clone()).collect()
}

// --- a snapshot run with a trap of every kind ----------------------------------

#[test]
fn a_snapshot_plan_has_the_steps_and_every_kept_path_with_its_reason() {
    let sb = Sandbox::new();
    let plain = sb.rebuilt("home/work/ok/node_modules");
    // Spaces, quotes and a newline in the names: JSON must carry them intact.
    let awkward = sb.rebuilt("home/work/my proj \"q\"\nline/node_modules");
    let kept_by_file = sb.rebuilt("home/work/keepme/node_modules");
    let kept_by_flag = sb.rebuilt("home/work/secret-stuff/node_modules");
    let unknown = sb.mystery("home/work/noevidence/node_modules");
    let busy = sb.rebuilt("home/work/busy/node_modules");
    let diskyignore = sb.file("home/work/.diskyignore", b"# folders to keep\nkeepme\n");

    let git_folder = git_works().then(|| {
        let folder = sb.rebuilt("home/work/tracked/node_modules");
        let repo = sb.work().join("tracked");
        sb.git(&repo, &["init", "-q"]);
        sb.git(&repo, &["add", "-A"]);
        sb.git(&repo, &["commit", "-q", "-m", "first"]);
        folder
    });
    if git_folder.is_none() {
        common::tool_missing("git", &["git"], "is not installed: no tracked-files trap");
    }

    sb.scan("home/work");
    let _child = Running::sleeping_in(&busy);

    let plan_file = sb.plan_file();
    let with_plan = sb.cleanup_json(&[
        "--exclude",
        "secret-stuff",
        "--plan",
        plan_file.to_str().unwrap(),
    ]);
    let without_plan = sb.cleanup_json(&["--exclude", "secret-stuff"]);

    // The report on stdout is the one it always was. (Candidates of equal
    // size are listed in no fixed order from run to run: compare sorted.)
    let sorted = |report: &Value, key: &str| -> Value {
        let mut list = report[key].as_array().unwrap().clone();
        list.sort_by_key(|r| r["path"].as_str().unwrap().to_string());
        Value::Array(list)
    };
    for key in ["records", "kept"] {
        assert_eq!(
            sorted(&with_plan, key),
            sorted(&without_plan, key),
            "{key} changed with --plan"
        );
    }
    for key in ["kind", "applied", "summary", "total_bytes"] {
        assert_eq!(
            with_plan[key], without_plan[key],
            "{key} changed with --plan"
        );
    }
    assert!(
        with_plan.get("plan").is_none(),
        "no new key in the envelope"
    );

    let validator = Validator::new();
    let (plan, value) = assert_plan_is_sound(&validator, &plan_file);

    // The steps are the cleanup records, plus why.
    let mut expected = vec![plain.display().to_string(), awkward.display().to_string()];
    expected.sort();
    let mut got = step_paths(&plan);
    got.sort();
    assert_eq!(got, expected, "{value:#}");
    assert!(awkward.display().to_string().contains('\n'));
    let record_of = |path: &str| -> &Value {
        with_plan["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["path"] == path)
            .unwrap()
    };
    for step in &plan.steps {
        let mut flat = serde_json::to_value(step).unwrap();
        let why = flat.as_object_mut().unwrap().remove("why").unwrap();
        assert_eq!(
            &flat,
            record_of(&step.hit.path),
            "a step is its cleanup record"
        );
        assert!(why.as_str().unwrap().contains("node_modules"), "{why}");
        assert_eq!(step.hit.rebuild.as_ref().unwrap().label.as_str(), "rebuilt");
        assert!(step.hit.bytes >= 4096 && step.hit.files == 2);
    }
    assert_eq!(plan.totals.steps, 2);
    assert_eq!(plan.totals.bytes, with_plan["total_bytes"]);

    // Every trap is kept, with the machine reason cleanup gives it.
    assert_eq!(kept_reason(&value, &kept_by_file), Some("excluded"));
    assert_eq!(kept_reason(&value, &kept_by_flag), Some("excluded"));
    assert_eq!(kept_reason(&value, &unknown), Some("unknown_origin"));
    assert_eq!(kept_reason(&value, &busy), Some("in_use"));
    let mut kept_count = 4;
    if let Some(tracked) = &git_folder {
        assert_eq!(kept_reason(&value, tracked), Some("git_tracked"));
        kept_count += 1;
    }
    assert_eq!(plan.kept.len(), kept_count, "{value:#}");
    let kept_json: Vec<Value> = plan
        .kept
        .iter()
        .map(|k| {
            let mut v = serde_json::to_value(k).unwrap();
            v.as_object_mut().unwrap().remove("path_lossy");
            v
        })
        .collect();
    let by_path = |mut list: Vec<Value>| {
        list.sort_by_key(|k| k["path"].as_str().unwrap().to_string());
        list
    };
    assert_eq!(
        by_path(kept_json),
        by_path(with_plan["kept"].as_array().unwrap().clone()),
        "kept entries are the cleanup ones"
    );
    let paths_of_kept: Vec<&str> = plan.kept.iter().map(|k| k.kept.path.as_str()).collect();
    assert!(
        paths_of_kept.windows(2).all(|w| w[0] <= w[1]),
        "kept is ordered by path"
    );

    // The exclusions in force, with where each came from.
    let patterns: Vec<(&str, String)> = plan
        .exclusions
        .iter()
        .map(|e| (e.pattern.as_str(), e.source.clone()))
        .collect();
    assert!(
        patterns.contains(&("keepme", diskyignore.display().to_string())),
        "{patterns:?}"
    );
    assert!(
        patterns.contains(&("secret-stuff", "--exclude".to_string())),
        "{patterns:?}"
    );

    // Where it came from, when, by whom, and what the bytes are.
    assert_eq!(plan.kind, "plan");
    assert_eq!(plan.format_version, "1.0");
    assert_eq!(plan.disky_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(plan.bytes_basis, BytesBasis::SnapshotLogical);
    let made = chrono::DateTime::parse_from_rfc3339(&plan.created_at).unwrap();
    assert!(
        (chrono::Utc::now() - made.with_timezone(&chrono::Utc))
            .num_seconds()
            .abs()
            < 600,
        "{}",
        plan.created_at
    );
    match &plan.source {
        PlanSource::Snapshot {
            snapshot,
            scan_root,
            scan_complete,
            targets,
            limit,
            scanned_at,
        } => {
            assert_eq!(snapshot, &sb.db().display().to_string());
            assert_eq!(scan_root.as_deref(), Some(sb.work().to_str().unwrap()));
            assert_eq!(*scan_complete, Some(true));
            assert!(scanned_at.is_some());
            assert!(targets.contains(&"node_modules".to_string()));
            assert_eq!(*limit, 100);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(value["not_inspected"], with_plan["not_inspected"]);

    // A plan is a dry run: nothing was touched.
    for folder in [
        &plain,
        &awkward,
        &kept_by_file,
        &kept_by_flag,
        &unknown,
        &busy,
    ] {
        assert!(folder.exists(), "{} must survive", folder.display());
    }
}

#[test]
fn the_text_report_says_where_the_plan_went_and_what_it_is_not() {
    let sb = Sandbox::new();
    sb.rebuilt("home/work/ok/node_modules");
    sb.scan("home/work");
    let out = sb
        .disky()
        .args(["cleanup", "--format", "text", "--snapshot"])
        .arg(sb.db())
        .arg("--plan")
        .arg(sb.plan_file())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("Plan written to"), "{text}");
    assert!(text.contains("snapshot_logical"), "{text}");
    assert!(text.contains("not permission"), "{text}");
    assert!(sb.plan_file().exists());
}

#[test]
fn an_empty_plan_is_a_valid_plan() {
    let sb = Sandbox::new();
    sb.file("home/work/a.log", &[0u8; 4096]);
    sb.scan("home/work");
    let plan_file = sb.plan_file();
    sb.cleanup_json(&["--plan", plan_file.to_str().unwrap()]);
    let (plan, value) = assert_plan_is_sound(&Validator::new(), &plan_file);
    assert!(plan.steps.is_empty() && plan.kept.is_empty());
    assert_eq!(value["steps"], json!([]));
    assert_eq!(
        value["totals"],
        json!({"steps": 0, "files": 0, "bytes": 0, "expected_freed_bytes": 0})
    );
    assert_eq!(value["not_inspected"], json!({"own": 0, "other": 0}));
}

// --- a plan from named folders ------------------------------------------------

#[cfg(unix)]
#[test]
fn a_paths_plan_measures_on_disk_and_keeps_links_and_odd_names_honest() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let sb = Sandbox::new();
    let plain = sb.rebuilt("home/work/ok/node_modules");
    let awkward = sb.rebuilt("home/work/my proj \"q\"\nline/node_modules");
    let real = sb.rebuilt("home/work/real/node_modules");
    symlink(sb.work().join("real"), sb.work().join("alias")).unwrap();
    let through_link = sb.work().join("alias/node_modules");
    let unknown = sb.mystery("home/work/noevidence/node_modules");

    let mut stdin = Vec::new();
    for path in [&plain, &awkward] {
        stdin.extend_from_slice(path.as_os_str().as_bytes());
        stdin.push(0);
    }
    // A name that is not text: it cannot be written to a plan as itself.
    stdin.extend_from_slice(b"/home/bad\xff/node_modules\0");

    let plan_file = sb.plan_file();
    let out = sb.cleanup_paths(
        &[
            "--paths-stdin0",
            "--path",
            through_link.to_str().unwrap(),
            "--path",
            unknown.to_str().unwrap(),
            "--path",
            "relative/node_modules",
            "--path",
            sb.work().join("missing/node_modules").to_str().unwrap(),
            "--plan",
            plan_file.to_str().unwrap(),
        ],
        Some(&stdin),
    );
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();

    let (plan, value) = assert_plan_is_sound(&Validator::new(), &plan_file);
    assert_eq!(plan.bytes_basis, BytesBasis::MeasuredOnDisk);
    match &plan.source {
        PlanSource::Paths { paths, tool_cache } => {
            assert!(tool_cache.is_none());
            assert!(paths.contains(&awkward.display().to_string()));
            assert!(paths.contains(&"relative/node_modules".to_string()));
            assert!(
                paths.iter().all(|p| !p.contains('\u{FFFD}')),
                "a name that is not text is not listed as if it were: {paths:?}"
            );
        }
        other => panic!("{other:?}"),
    }

    // The link step says where the delete would land.
    let step = plan
        .steps
        .iter()
        .find(|s| s.hit.path == through_link.display().to_string())
        .unwrap_or_else(|| panic!("{value:#}"));
    assert_eq!(
        step.hit.link.as_deref(),
        Some(sb.work().join("alias").to_str().unwrap())
    );
    assert_eq!(step.hit.real_path.as_deref(), Some(real.to_str().unwrap()));
    assert!(step.why.contains("--path"));
    let mut got = step_paths(&plan);
    got.sort();
    let mut expected = vec![
        plain.display().to_string(),
        awkward.display().to_string(),
        through_link.display().to_string(),
    ];
    expected.sort();
    assert_eq!(got, expected, "{value:#}");
    assert_eq!(plan.totals.bytes, report["total_bytes"]);

    assert_eq!(kept_reason(&value, &unknown), Some("unknown_origin"));
    assert_eq!(
        kept_reason(&value, Path::new("relative/node_modules")),
        Some("relative_path")
    );
    assert_eq!(
        kept_reason(&value, &sb.work().join("missing/node_modules")),
        Some("unresolvable")
    );
    // The bad name: kept, flagged, and not a real name.
    let lossy: Vec<&Value> = value["kept"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|k| k["path_lossy"] == json!(true))
        .collect();
    assert_eq!(lossy.len(), 1, "{value:#}");
    assert_eq!(lossy[0]["reason"], "unresolvable");
    assert!(lossy[0]["path"].as_str().unwrap().contains('\u{FFFD}'));
    assert!(plan.steps.iter().all(|s| !s.hit.path.contains('\u{FFFD}')));

    for folder in [&plain, &awkward, &real, &unknown] {
        assert!(folder.exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_snapshot_name_that_is_not_text_is_never_a_step() {
    use std::os::unix::ffi::OsStrExt;

    let sb = Sandbox::new();
    let bad = sb.work().join(std::ffi::OsStr::from_bytes(b"bad\xff"));
    let folder = bad.join("node_modules");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("big.js"), vec![0u8; 4096]).unwrap();
    fs::write(folder.join(".package-lock.json"), "{}").unwrap();
    fs::write(bad.join("package.json"), "{}").unwrap();
    fs::write(bad.join("package-lock.json"), "{}").unwrap();
    sb.rebuilt("home/work/ok/node_modules");
    sb.scan("home/work");

    let plan_file = sb.plan_file();
    sb.cleanup_json(&["--plan", plan_file.to_str().unwrap()]);
    let (plan, value) = assert_plan_is_sound(&Validator::new(), &plan_file);
    assert_eq!(plan.steps.len(), 1, "{value:#}");
    assert!(plan.steps.iter().all(|s| !s.hit.path.contains('\u{FFFD}')));
    let lossy: Vec<_> = plan.kept.iter().filter(|k| k.path_lossy).collect();
    assert_eq!(lossy.len(), 1, "{value:#}");
    assert!(lossy[0].kept.path.contains('\u{FFFD}'));
    assert_eq!(lossy[0].kept.reason.as_str(), "unresolvable");
    assert!(folder.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_link_to_another_volume_is_kept_in_the_plan() {
    use std::os::unix::fs::{symlink, MetadataExt};

    let sb = Sandbox::new();
    let shm = Path::new("/dev/shm");
    let second = shm
        .is_dir()
        .then(|| tempfile::tempdir_in(shm).ok())
        .flatten();
    let Some(second) = second
        .filter(|d| fs::metadata(d.path()).unwrap().dev() != fs::metadata(&sb.root).unwrap().dev())
    else {
        if common::in_ci() {
            panic!("CI: /dev/shm is not a second volume; this test cannot run");
        }
        common::skip("/dev/shm is not on another device: no second volume");
        return;
    };
    let real = fs::canonicalize(second.path()).unwrap();
    fs::create_dir_all(real.join("proj")).unwrap();
    fs::create_dir_all(real.join("proj/node_modules")).unwrap();
    fs::write(real.join("proj/package.json"), "{}").unwrap();
    fs::write(real.join("proj/package-lock.json"), "{}").unwrap();
    symlink(real.join("proj"), sb.work().join("archive")).unwrap();
    let through = sb.work().join("archive/node_modules");

    let plan_file = sb.plan_file();
    let out = sb.cleanup_paths(
        &[
            "--path",
            through.to_str().unwrap(),
            "--plan",
            plan_file.to_str().unwrap(),
        ],
        None,
    );
    assert!(out.status.success(), "{out:?}");
    let (plan, value) = assert_plan_is_sound(&Validator::new(), &plan_file);
    assert!(plan.steps.is_empty());
    assert_eq!(kept_reason(&value, &through), Some("link_to_other_volume"));
    let kept = &value["kept"][0];
    assert!(
        kept["link"].is_string() && kept["real_path"].is_string() && kept["volume"].is_string()
    );
}

// --- `path_lossy` is about the names, not about the reason ---------------------

/// The flag is on a kept entry whatever its reason: a real folder whose name
/// has the character U+FFFD, kept because a `.diskyignore` excludes it.
#[test]
fn a_real_name_with_the_replacement_character_kept_as_excluded_is_flagged_and_valid() {
    let sb = Sandbox::new();
    let odd = sb.rebuilt("home/work/ign\u{FFFD}/node_modules");
    sb.rebuilt("home/work/ok/node_modules");
    sb.file("home/work/.diskyignore", "ign\u{FFFD}\n".as_bytes());
    sb.scan("home/work");
    let validator = Validator::new();

    // A snapshot run.
    let plan_file = sb.plan_file();
    sb.cleanup_json(&["--plan", plan_file.to_str().unwrap()]);
    let (plan, value) = assert_plan_is_sound(&validator, &plan_file);
    let entry = plan
        .kept
        .iter()
        .find(|k| k.kept.path == odd.display().to_string())
        .unwrap_or_else(|| panic!("{value:#}"));
    assert_eq!(entry.kept.reason.as_str(), "excluded");
    assert!(entry.path_lossy, "{value:#}");
    assert_eq!(plan.steps.len(), 1, "only `ok` is a step: {value:#}");

    // The same folder named with --path.
    let by_path = sb.root.join("by-path.json");
    let out = sb.cleanup_paths(
        &[
            "--path",
            odd.to_str().unwrap(),
            "--plan",
            by_path.to_str().unwrap(),
        ],
        None,
    );
    assert!(out.status.success(), "{out:?}");
    let (plan, value) = assert_plan_is_sound(&validator, &by_path);
    assert!(plan.steps.is_empty());
    assert_eq!(plan.kept.len(), 1, "{value:#}");
    assert_eq!(plan.kept[0].kept.reason.as_str(), "excluded");
    assert!(plan.kept[0].path_lossy);
    assert!(odd.exists());
}

/// A link into another volume whose real folder has U+FFFD in its name: the
/// flag is set by `real_path`, and the reason is `link_to_other_volume`.
#[cfg(target_os = "linux")]
#[test]
fn a_link_to_another_volume_with_the_replacement_character_in_real_path_is_flagged_and_valid() {
    use std::os::unix::fs::{symlink, MetadataExt};

    let sb = Sandbox::new();
    let shm = Path::new("/dev/shm");
    let second = shm
        .is_dir()
        .then(|| tempfile::tempdir_in(shm).ok())
        .flatten();
    let Some(second) = second
        .filter(|d| fs::metadata(d.path()).unwrap().dev() != fs::metadata(&sb.root).unwrap().dev())
    else {
        if common::in_ci() {
            panic!("CI: /dev/shm is not a second volume; this test cannot run");
        }
        common::skip("/dev/shm is not on another device: no second volume");
        return;
    };
    let real = fs::canonicalize(second.path())
        .unwrap()
        .join("proj\u{FFFD}");
    fs::create_dir_all(real.join("node_modules")).unwrap();
    fs::write(real.join("package.json"), "{}").unwrap();
    fs::write(real.join("package-lock.json"), "{}").unwrap();
    symlink(&real, sb.work().join("archive")).unwrap();
    let through = sb.work().join("archive/node_modules");

    let plan_file = sb.plan_file();
    let out = sb.cleanup_paths(
        &[
            "--path",
            through.to_str().unwrap(),
            "--plan",
            plan_file.to_str().unwrap(),
        ],
        None,
    );
    assert!(out.status.success(), "{out:?}");
    let (plan, value) = assert_plan_is_sound(&Validator::new(), &plan_file);
    assert!(plan.steps.is_empty());
    assert_eq!(kept_reason(&value, &through), Some("link_to_other_volume"));
    let entry = &plan.kept[0];
    assert!(!entry.kept.path.contains('\u{FFFD}'));
    assert!(entry.kept.real_path.as_ref().unwrap().contains('\u{FFFD}'));
    assert!(entry.path_lossy, "{value:#}");
    assert!(real.exists());
}

/// What `Plan::build` makes and what the schema accepts must be the same set,
/// for every reason and for U+FFFD in each of the four names.
#[test]
fn build_and_the_schema_agree_on_every_reason_with_and_without_the_replacement_character() {
    use disky::cleanup::NotInspectedCount;
    use disky::keep::{KeepReason, Kept};
    use disky::plan::PlanParts;

    let validator = Validator::new();
    let none = [
        None,
        Some("path"),
        Some("link"),
        Some("real_path"),
        Some("volume"),
    ];
    let mut checked = 0;
    for reason in KeepReason::ALL {
        for lossy_field in none {
            for label in [None, Some("unknown"), Some("gone_for_ever")] {
                let name = |field: &str, plain: &str| {
                    if lossy_field == Some(field) {
                        format!("{plain}\u{FFFD}x")
                    } else {
                        plain.to_string()
                    }
                };
                let mut entry = json!({
                    "path": name("path", "/h/k/node_modules"),
                    "reason": reason.as_str(),
                    "detail": "because",
                    "link": name("link", "/h/k"),
                    "real_path": name("real_path", "/v/k/node_modules"),
                    "volume": name("volume", "/v"),
                });
                if reason == KeepReason::RelativePath {
                    entry["path"] = json!(name("path", "k/node_modules"));
                }
                if reason == KeepReason::Excluded {
                    entry["pattern"] = json!("k");
                    entry["source"] = json!("--exclude");
                }
                if let Some(label) = label {
                    entry["label"] = json!(label);
                }
                let kept: Kept = serde_json::from_value(entry).unwrap();
                let case = format!("{reason:?} lossy={lossy_field:?} label={label:?}");

                let plan = Plan::build(PlanParts {
                    created_at: chrono::Utc::now(),
                    source: PlanSource::Paths {
                        paths: vec![],
                        tool_cache: None,
                    },
                    exclusions: vec![],
                    hits: &[],
                    expected_freed_bytes: Some(0),
                    kept: &[kept],
                    not_inspected: NotInspectedCount::default(),
                })
                .unwrap_or_else(|e| panic!("{case}: build refused it: {e}"));
                let text = plan.to_json_pretty();
                let value: Value = serde_json::from_str(&text).unwrap();
                if let Err(why) = validator.check(&value) {
                    panic!("{case}: build wrote a plan the schema refuses: {why}\n{text}");
                }
                assert_eq!(Plan::parse(text.as_bytes()).unwrap(), plan, "{case}");
                assert_eq!(
                    value["kept"][0].get("path_lossy"),
                    lossy_field.map(|_| &json!(true)),
                    "{case}"
                );

                // A wrong flag is refused by both.
                let mut wrong = value.clone();
                if lossy_field.is_some() {
                    wrong["kept"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("path_lossy");
                } else {
                    wrong["kept"][0]["path_lossy"] = json!(true);
                }
                assert!(
                    validator.check(&wrong).is_err(),
                    "{case}: schema took a wrong flag"
                );
                assert!(
                    Plan::parse(wrong.to_string().as_bytes()).is_err(),
                    "{case}: reader took a wrong flag"
                );
                checked += 1;
            }
        }
    }
    assert_eq!(checked, KeepReason::ALL.len() * 5 * 3);
}

#[test]
fn a_kept_path_is_never_labelled_rebuilt_and_a_version_has_no_leading_zero() {
    let validator = Validator::new();
    let base = base_plan_value();
    for (name, change) in [
        (
            "kept labelled rebuilt",
            (|v: &mut Value| v["kept"][0]["label"] = json!("rebuilt")) as fn(&mut Value),
        ),
        ("major 01", |v| v["format_version"] = json!("01.0")),
    ] {
        let mut doc = base.clone();
        change(&mut doc);
        assert!(validator.check(&doc).is_err(), "{name}: schema");
        assert!(
            Plan::parse(doc.to_string().as_bytes()).is_err(),
            "{name}: reader"
        );
    }
}

// --- the flag itself: what it refuses, what it never does ---------------------

#[test]
fn a_plan_never_replaces_a_file() {
    let sb = Sandbox::new();
    sb.rebuilt("home/work/ok/node_modules");
    sb.scan("home/work");
    let target = sb.file("precious.txt", b"do not overwrite me");
    let out = sb.cleanup(&["--plan", target.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(out.stdout.is_empty(), "no report after a failed plan");
    assert_eq!(fs::read(&target).unwrap(), b"do not overwrite me");
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(
        error["retryable"],
        json!(false),
        "the same command never works against a file that is there: {error}"
    );
    assert!(
        error["detail"].as_str().unwrap().contains("never replaces"),
        "{error}"
    );
    assert!(sb.root.join("home/work/ok/node_modules").exists());
}

#[cfg(unix)]
#[test]
fn a_plan_does_not_follow_a_link_to_write() {
    let sb = Sandbox::new();
    sb.rebuilt("home/work/ok/node_modules");
    sb.scan("home/work");
    let victim = sb.root.join("victim.txt");
    let link = sb.root.join("link.json");
    std::os::unix::fs::symlink(&victim, &link).unwrap();
    let out = sb.cleanup(&["--plan", link.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(!victim.exists());
}

#[test]
fn a_plan_is_a_dry_run_and_cannot_be_combined_with_a_delete() {
    let sb = Sandbox::new();
    let folder = sb.rebuilt("home/work/ok/node_modules");
    sb.scan("home/work");
    let plan_file = sb.plan_file();
    for extra in [
        vec!["--apply"],
        vec!["--apply", "--reversible"],
        vec!["--reversible"],
    ] {
        let mut args = vec!["--plan", plan_file.to_str().unwrap()];
        args.extend(extra.iter().copied());
        let out = sb.cleanup(&args);
        assert_eq!(out.status.code(), Some(2), "{extra:?}: {out:?}");
        assert!(folder.exists(), "{extra:?}");
        assert!(!sb.plan_file().exists(), "{extra:?}");
    }
}

#[test]
fn uv_and_pnpm_caches_are_not_planned() {
    let sb = Sandbox::new();
    let cache = sb.root.join("uv/cache");
    fs::create_dir_all(&cache).unwrap();
    for tool in ["uv", "pnpm"] {
        let out = sb.cleanup_paths(
            &[
                "--path",
                cache.to_str().unwrap(),
                "--tool-cache",
                tool,
                "--plan",
                sb.plan_file().to_str().unwrap(),
            ],
            None,
        );
        assert_eq!(out.status.code(), Some(2), "{tool}: {out:?}");
        assert!(!sb.plan_file().exists(), "{tool}");
    }
}

#[test]
fn a_path_that_cannot_be_written_in_plain_form_stops_the_plan() {
    let sb = Sandbox::new();
    sb.rebuilt("home/work/ok/node_modules");
    fs::create_dir_all(sb.work().join("other")).unwrap();
    let odd = format!("{}/work/other/../ok/node_modules", sb.home().display());
    let out = sb.cleanup_paths(
        &["--path", &odd, "--plan", sb.plan_file().to_str().unwrap()],
        None,
    );
    // `..` is not something a plan can say; nothing is written, nothing printed.
    assert!(!out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty());
    assert!(!sb.plan_file().exists());
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert!(
        error["detail"].as_str().unwrap().contains("/steps/0/path"),
        "{error}"
    );
}

// --- the schema ----------------------------------------------------------------

#[test]
fn disky_schema_gives_the_plan_schema_and_keeps_its_old_output() {
    let sb = Sandbox::new();
    let file: Value = serde_json::from_str(
        &fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/plan.schema.json"))
            .unwrap(),
    )
    .unwrap();

    let alone = sb.disky().args(["schema", "--plan"]).output().unwrap();
    assert!(alone.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&alone.stdout).unwrap(),
        file
    );

    let whole = sb.disky().arg("schema").output().unwrap();
    let document: Value = serde_json::from_slice(&whole.stdout).unwrap();
    assert_eq!(document["plan_schema"], file);
    for key in [
        "schema_version",
        "tool",
        "version",
        "commands",
        "records",
        "errors",
        "snapshot_refs",
    ] {
        assert!(document.get(key).is_some(), "`disky schema` lost {key}");
    }
    let cleanup = document["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "cleanup")
        .unwrap();
    assert!(cleanup["args"]["plan"]
        .as_str()
        .unwrap()
        .contains("never permission"));
}

#[test]
fn the_schema_is_a_valid_schema_and_agrees_with_the_path_rule() {
    let validator = Validator::new();
    let paths = [
        "/",
        "/a",
        "/a/b",
        "/a b/\"q\"",
        "/a\nb",
        "/é/ü",
        "/.a",
        "/..a",
        "/a../b",
        "/...",
        "/a.",
        "",
        "a",
        "./a",
        "../a",
        "/a/",
        "//",
        "//a",
        "/a//b",
        "/a/./b",
        "/a/../b",
        "/.",
        "/..",
        "/a/b/..",
        "/a/\0b",
        "a/b",
        " /a",
    ];
    for path in paths {
        assert_eq!(
            validator.accepts_path(path),
            check_plain_absolute("/x", path).is_ok(),
            "the schema and check_plain_absolute disagree on {path:?}"
        );
    }
}

/// A sound snapshot plan to break in different ways.
fn base_plan_value() -> Value {
    let plan = Plan::parse(
        json!({
            "kind": "plan",
            "format_version": "1.0",
            "created_at": "2026-12-23T12:00:00Z",
            "disky_version": "0.12.0",
            "source": {"kind": "snapshot", "snapshot": "/data/s.db", "scan_root": "/h",
                       "scanned_at": "2026-12-01T10:00:00Z", "scan_complete": true,
                       "targets": ["node_modules"], "limit": 100},
            "bytes_basis": "snapshot_logical",
            "exclusions": [{"pattern": "keepme", "source": "--exclude"}],
            "steps": [
                {"category": "node_modules", "path": "/h/a/node_modules", "bytes": 10, "files": 2,
                 "expected_freed_bytes": 8,
                 "label": "rebuilt", "rebuild_command": "npm ci", "evidence": "lockfile",
                 "why": "matches"},
                {"category": "node_modules", "path": "/h/l/node_modules", "bytes": 5, "files": 1,
                 "expected_freed_bytes": null,
                 "link": "/h/l", "real_path": "/h/r/node_modules",
                 "label": "rebuilt", "rebuild_command": "npm ci", "evidence": "lockfile",
                 "why": "matches"}
            ],
            "kept": [{"path": "/h/k/node_modules", "reason": "in_use", "detail": "in use by node"}],
            "not_inspected": {"own": 0, "other": 1},
            "totals": {"steps": 2, "files": 3, "bytes": 15, "expected_freed_bytes": null}
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    serde_json::to_value(plan).unwrap()
}

#[test]
fn the_schema_and_the_reader_refuse_the_same_wrong_plans() {
    let validator = Validator::new();
    let base = base_plan_value();
    validator.check(&base).unwrap();
    Plan::parse(base.to_string().as_bytes()).unwrap();

    // (name, change, the schema refuses it, the reader refuses it)
    type Change = fn(&mut Value);
    let cases: Vec<(&str, Change, bool, bool)> = vec![
        (
            "unknown top-level field",
            |v| v["apply"] = json!(true),
            true,
            true,
        ),
        (
            "unknown field in a step",
            |v| v["steps"][0]["skip_checks"] = json!(true),
            true,
            true,
        ),
        (
            "unknown field in a kept entry",
            |v| v["kept"][0]["delete"] = json!(true),
            true,
            true,
        ),
        (
            "unknown field in the source",
            |v| v["source"]["write_to"] = json!("/"),
            true,
            true,
        ),
        (
            "unknown field in the totals",
            |v| v["totals"]["freed"] = json!(1),
            true,
            true,
        ),
        (
            "another major version",
            |v| v["format_version"] = json!("2.0"),
            true,
            true,
        ),
        (
            "a version that is not MAJOR.MINOR",
            |v| v["format_version"] = json!("1"),
            true,
            true,
        ),
        ("another kind", |v| v["kind"] = json!("cleanup"), true, true),
        (
            "no totals",
            |v| {
                v.as_object_mut().unwrap().remove("totals");
            },
            true,
            true,
        ),
        (
            "a step with no evidence",
            |v| {
                v["steps"][0].as_object_mut().unwrap().remove("evidence");
            },
            true,
            true,
        ),
        (
            "a step that is not rebuilt",
            |v| v["steps"][0]["label"] = json!("unknown"),
            true,
            true,
        ),
        (
            "a relative step path",
            |v| v["steps"][0]["path"] = json!("h/a/node_modules"),
            true,
            true,
        ),
        (
            "a dot-dot step path",
            |v| v["steps"][0]["path"] = json!("/h/x/../a/node_modules"),
            true,
            true,
        ),
        (
            "a trailing slash",
            |v| v["steps"][0]["path"] = json!("/h/a/node_modules/"),
            true,
            true,
        ),
        (
            "a NUL in a path",
            |v| v["steps"][0]["path"] = json!("/h/a\u{0}/node_modules"),
            true,
            true,
        ),
        (
            "a NUL in a detail",
            |v| v["kept"][0]["detail"] = json!("a\u{0}b"),
            false,
            true,
        ),
        (
            "a link without its real path",
            |v| {
                v["steps"][1].as_object_mut().unwrap().remove("real_path");
            },
            true,
            true,
        ),
        (
            "a relative kept path that is not relative_path",
            |v| v["kept"][0]["path"] = json!("k/node_modules"),
            true,
            true,
        ),
        (
            "an unknown reason",
            |v| v["kept"][0]["reason"] = json!("deleted"),
            true,
            true,
        ),
        (
            "a lossy flag on a clean path",
            |v| v["kept"][0]["path_lossy"] = json!(true),
            true,
            true,
        ),
        (
            "a lossy name with no flag",
            |v| v["kept"][0]["path"] = json!("/h/bad\u{FFFD}"),
            true,
            true,
        ),
        (
            "a made-up basis",
            |v| v["bytes_basis"] = json!("space_that_comes_back"),
            true,
            true,
        ),
        (
            "a negative size",
            |v| v["steps"][0]["bytes"] = json!(-1),
            true,
            true,
        ),
        (
            "a size with a fraction",
            |v| v["steps"][0]["bytes"] = json!(1.5),
            true,
            true,
        ),
        (
            "a time that is not a time",
            |v| v["created_at"] = json!("yesterday"),
            true,
            true,
        ),
        (
            "a tool cache disky does not remove",
            |v| {
                v["source"] = json!({"kind": "paths", "paths": [], "tool_cache": "uv"});
                v["bytes_basis"] = json!("measured_on_disk");
            },
            true,
            true,
        ),
        (
            "a snapshot name with U+FFFD",
            |v| v["source"]["snapshot"] = json!("/data/\u{FFFD}.db"),
            true,
            true,
        ),
        (
            "totals that do not match",
            |v| v["totals"]["bytes"] = json!(1),
            false,
            true,
        ),
        (
            "a step twice",
            |v| {
                let first = v["steps"][0].clone();
                v["steps"].as_array_mut().unwrap().push(first);
            },
            false,
            true,
        ),
        (
            "a basis that does not fit the source",
            |v| v["bytes_basis"] = json!("measured_on_disk"),
            false,
            true,
        ),
    ];
    for (name, change, schema_refuses, reader_refuses) in cases {
        let mut doc = base.clone();
        change(&mut doc);
        assert_eq!(
            validator.check(&doc).is_err(),
            schema_refuses,
            "{name}: the schema {}",
            validator
                .check(&doc)
                .err()
                .unwrap_or_else(|| "accepted it".into())
        );
        assert_eq!(
            Plan::parse(doc.to_string().as_bytes()).is_err(),
            reader_refuses,
            "{name}: the reader said {:?}",
            Plan::parse(doc.to_string().as_bytes()).err()
        );
    }

    // `x_` fields are allowed by both, and mean nothing.
    let mut doc = base.clone();
    doc["x_comment"] = json!("made by a script");
    doc["steps"][0]["x_rank"] = json!(1);
    doc["source"]["x_host"] = json!("laptop");
    doc["kept"][0]["x_note"] = json!([1, 2]);
    validator.check(&doc).unwrap();
    assert_eq!(
        Plan::parse(doc.to_string().as_bytes()).unwrap(),
        Plan::parse(base.to_string().as_bytes()).unwrap()
    );
    // A later minor version of the same major.
    let mut doc = base.clone();
    doc["format_version"] = json!("1.4");
    validator.check(&doc).unwrap();
    assert!(Plan::parse(doc.to_string().as_bytes()).is_ok());

    // A relative path is fine where it names what was left alone.
    let mut doc = base.clone();
    doc["kept"][0] =
        json!({"path": "old/node_modules", "reason": "relative_path", "detail": "old snapshot"});
    validator.check(&doc).unwrap();
    Plan::parse(doc.to_string().as_bytes()).unwrap();

    // A repeated key: only the reader can see it (the validator gets a Value).
    let text = base.to_string().replacen(
        "\"kind\":\"plan\"",
        "\"kind\":\"plan\",\"kind\":\"plan\"",
        1,
    );
    assert!(matches!(
        Plan::parse(text.as_bytes()),
        Err(PlanError::DuplicateField(_))
    ));
}
