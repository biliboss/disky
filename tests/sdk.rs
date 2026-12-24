//! `disky::sdk`, the library front (`src/sdk/`).
//!
//! Every test works in a throwaway folder it makes, names that folder as the
//! home (`.home(..)`), and removes only folders it made there. The same
//! folders are also judged by the `disky` binary, and the library's answers are
//! compared with the CLI's (the CLI calls the library, and this holds it to
//! that: a check added to one cannot be missing from the other).

mod common;

use disky::sdk::data::{Outcome, StopReason};
use disky::sdk::{
    self, ApplyOptions, Error, Mode, PathsOptions, ProgressPhase, Receipt, Status, VerifyOptions,
};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

// The example is compiled and run by this test: no second build, no cargo from a test.
#[path = "../examples/plan_and_apply.rs"]
mod example;

// --- a sandbox ----------------------------------------------------------------

struct Sandbox {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Sandbox {
    fn new() -> Sandbox {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        Sandbox {
            _tmp: tmp,
            root,
            home,
        }
    }

    /// An npm project whose `node_modules` disky may remove.
    fn npm_project(&self, name: &str, kib: usize) -> PathBuf {
        let app = self.home.join(name);
        let modules = app.join("node_modules");
        fs::create_dir_all(&modules).unwrap();
        fs::write(app.join("package.json"), "{}").unwrap();
        fs::write(app.join("package-lock.json"), "{}").unwrap();
        fs::write(modules.join(".package-lock.json"), "{}").unwrap();
        fs::write(modules.join("big.bin"), vec![1u8; kib * 1024]).unwrap();
        modules
    }

    /// Folders called `node_modules` that every check must keep, one reason each.
    fn traps(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        // no evidence that a tool made it: unknown_origin
        let unknown = self.home.join("unknown/node_modules");
        fs::create_dir_all(&unknown).unwrap();
        fs::write(unknown.join("mine.txt"), "hand made").unwrap();
        paths.push(unknown);
        // a .diskyignore line
        let protected = self.npm_project("protected", 8);
        fs::write(self.home.join(".diskyignore"), "protected\n").unwrap();
        paths.push(protected);
        // a file git tracks
        let tracked = self.npm_project("tracked", 8);
        let git = |args: &[&str]| {
            common::quiet_gitconfig(&self.home);
            let out = common::git_command()
                .args(args)
                .current_dir(self.home.join("tracked"))
                .env("HOME", &self.home)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "-f", "node_modules/big.bin"]);
        paths.push(tracked);
        // the folder itself is a link
        let target = self.home.join("real_modules");
        fs::create_dir_all(self.home.join("linked")).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("x"), "x").unwrap();
        std::os::unix::fs::symlink(&target, self.home.join("linked/node_modules")).unwrap();
        paths.push(self.home.join("linked/node_modules"));
        paths
    }

    fn plan_file(&self) -> PathBuf {
        self.root.join("plan.json")
    }

    fn receipt_file(&self) -> PathBuf {
        self.root.join("receipt.jsonl")
    }

    /// The plan of `paths` as the library makes it, written to `plan.json`.
    fn plan_with_library(&self, paths: &[PathBuf]) -> sdk::Plan {
        let plan = sdk::plan_paths(&PathsOptions::new(paths).home(&self.home)).unwrap();
        fs::write(self.plan_file(), plan.to_json_pretty()).unwrap();
        plan
    }

    fn options(&self) -> ApplyOptions {
        ApplyOptions::new(self.plan_file())
            .home(&self.home)
            .receipt_file(self.receipt_file())
    }

    /// Every path under the sandbox with its kind and size, for before/after.
    fn listing(&self) -> Vec<String> {
        let mut out = Vec::new();
        fn walk(dir: &Path, out: &mut Vec<String>) {
            let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let meta = fs::symlink_metadata(e.path()).unwrap();
                out.push(format!(
                    "{} {} {}",
                    e.path().display(),
                    if meta.is_dir() { "dir" } else { "file" },
                    meta.len()
                ));
                if meta.is_dir() {
                    walk(&e.path(), out);
                }
            }
        }
        walk(&self.root, &mut out);
        out
    }

    fn cli(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_disky"))
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("DISKY_CONFIG_PATH", self.root.join("config/config.toml"))
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }
}

fn strings(paths: &[PathBuf]) -> Vec<&str> {
    paths.iter().map(|p| p.to_str().unwrap()).collect()
}

/// A JSON document with what differs between two runs removed (times, ids,
/// free space, the sandbox's own folder name).
fn normalised(value: &Value, sandbox: &Sandbox) -> Value {
    const VOLATILE: &[&str] = &[
        "created_at",
        "started_at",
        "ended_at",
        "scanned_at",
        "sha256",
        "size_bytes",
        "free_before_bytes",
        "free_after_bytes",
        "measured_delta_bytes",
        "settle",
        // how many processes of other users refuse inspection: the machine's, not the run's
        "not_inspected",
    ];
    fn strip(value: &mut Value) {
        match value {
            Value::Object(map) => {
                map.retain(|k, _| !VOLATILE.contains(&k.as_str()));
                map.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let mut stripped = value.clone();
    strip(&mut stripped);
    let text = serde_json::to_string(&stripped)
        .unwrap()
        .replace(sandbox.root.to_str().unwrap(), "<ROOT>");
    serde_json::from_str(&text).unwrap()
}

fn json_of<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap()
}

// --- the example ---------------------------------------------------------------

#[test]
fn the_example_runs_and_frees_its_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    // The example only ever works under the folder it is given.
    let receipt = example::run(&base).expect("the example runs");
    assert!(receipt.complete && !receipt.dry_run);
    assert_eq!(receipt.steps[0].outcome, Outcome::Removed);
    assert_eq!(receipt.totals.outcomes.removed, 1);
    assert!(receipt.totals.expected_freed_bytes.unwrap() >= 1 << 20);
    assert!(Path::new(receipt.home.as_deref().unwrap()).starts_with(&base));
    assert!(Path::new(&receipt.steps[0].path).starts_with(&base));
    assert!(!base.join("home/app/node_modules").exists());
    assert!(base.join("home/app/package.json").exists());
}

// --- dry run is the default ----------------------------------------------------

#[test]
fn the_default_is_a_dry_run_that_changes_nothing() {
    assert_eq!(Mode::default(), Mode::DryRun);
    let sb = Sandbox::new();
    let modules = sb.npm_project("app", 64);
    sb.plan_with_library(std::slice::from_ref(&modules));
    let before = sb.listing();
    // No receipt file and no mode: the default.
    let applied =
        sdk::apply(&ApplyOptions::new(sb.plan_file()).home(&sb.home)).expect("a dry run runs");
    assert!(applied.receipt().dry_run);
    assert_eq!(applied.status(), &Status::Completed);
    assert_eq!(applied.receipt().steps[0].outcome, Outcome::WouldRemove);
    assert!(applied.receipt_path().is_none());
    assert_eq!(sb.listing(), before, "a dry run changed the disk");
    // Naming a receipt file does not make it a real run either.
    let _ = sdk::apply(&sb.options()).unwrap();
    assert_eq!(sb.listing(), before);
    assert!(!sb.receipt_file().exists());
    // Planning removes and writes nothing.
    sdk::plan_paths(&PathsOptions::new([&modules]).home(&sb.home)).unwrap();
    assert_eq!(sb.listing(), before);
}

#[test]
fn a_real_run_removes_only_the_step_and_writes_the_receipt() {
    let sb = Sandbox::new();
    let modules = sb.npm_project("app", 64);
    sb.plan_with_library(std::slice::from_ref(&modules));
    let applied = sdk::apply(&sb.options().mode(Mode::Delete)).unwrap();
    assert!(applied.is_completed());
    assert!(!modules.exists());
    assert!(sb.home.join("app/package.json").exists());
    assert_eq!(applied.receipt_path(), Some(sb.receipt_file().as_path()));
    // The receipt file reads back as the same document.
    let read: Receipt = sdk::read_receipt(sb.receipt_file()).unwrap();
    assert_eq!(read.steps, applied.receipt().steps);
    assert_eq!(read.totals.outcomes.removed, 1);
    assert!(read.complete);
    // Default receipt folder named by the caller.
    let sb2 = Sandbox::new();
    let modules2 = sb2.npm_project("app", 4);
    sb2.plan_with_library(std::slice::from_ref(&modules2));
    let receipts = sb2.root.join("receipts");
    fs::create_dir_all(&receipts).unwrap();
    let applied2 = sdk::apply(
        &ApplyOptions::new(sb2.plan_file())
            .home(&sb2.home)
            .receipt_dir(&receipts)
            .mode(Mode::Delete),
    )
    .unwrap();
    let file = applied2.receipt_path().unwrap();
    assert_eq!(file.parent().unwrap(), receipts);
    assert!(file
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("apply-"));
}

// --- the same answers as the CLI -------------------------------------------------

#[test]
fn protected_folders_are_kept_by_the_library_exactly_as_by_the_cli() {
    let lib = Sandbox::new();
    let cli = Sandbox::new();
    for sb in [&lib, &cli] {
        sb.npm_project("ok1", 32);
        sb.npm_project("ok2", 16);
        sb.traps();
    }
    let paths = |sb: &Sandbox| -> Vec<PathBuf> {
        let mut paths = vec![
            sb.home.join("ok1/node_modules"),
            sb.home.join("ok2/node_modules"),
            sb.home.join("unknown/node_modules"),
            sb.home.join("protected/node_modules"),
            sb.home.join("tracked/node_modules"),
            sb.home.join("linked/node_modules"),
        ];
        paths.sort();
        paths
    };

    // plan: the library's, and what `cleanup --path --plan` writes
    let lib_plan = sdk::plan_paths(&PathsOptions::new(paths(&lib)).home(&lib.home)).unwrap();
    fs::write(lib.plan_file(), lib_plan.to_json_pretty()).unwrap();
    let cli_paths = paths(&cli);
    let mut args = vec!["cleanup", "--format", "json", "--plan"];
    let cli_plan_file = cli.plan_file();
    args.push(cli_plan_file.to_str().unwrap());
    for p in strings(&cli_paths) {
        args.push("--path");
        args.push(p);
    }
    let (code, stdout, stderr) = cli.cli(&args);
    assert_eq!(code, 0, "{stderr}");
    let cli_report: Value = serde_json::from_str(&stdout).unwrap();
    let cli_plan: Value =
        serde_json::from_str(&fs::read_to_string(&cli_plan_file).unwrap()).unwrap();
    assert_eq!(
        normalised(&json_of(&lib_plan), &lib),
        normalised(&cli_plan, &cli),
        "the plan differs"
    );
    // The four traps are kept for four different reasons, the two others are steps.
    let reasons: std::collections::BTreeSet<&str> = lib_plan
        .kept
        .iter()
        .map(|k| k.kept.reason.as_str())
        .collect();
    assert_eq!(lib_plan.steps.len(), 2, "{reasons:?}");
    assert_eq!(lib_plan.kept.len(), 4, "{reasons:?}");
    assert_eq!(reasons.len(), 4, "{reasons:?}");
    // the report of the library's inspection equals the CLI's report
    let report = sdk::inspect_paths(&PathsOptions::new(paths(&lib)).home(&lib.home)).unwrap();
    assert_eq!(
        normalised(&json_of(&report.candidates()), &lib),
        normalised(&cli_report["records"], &cli)
    );
    assert_eq!(
        normalised(&json_of(&report.kept()), &lib),
        normalised(&cli_report["kept"], &cli)
    );

    // dry run: same receipt, on the same plan file
    let (code, stdout, stderr) =
        cli.cli(&["apply", cli_plan_file.to_str().unwrap(), "--format", "json"]);
    assert_eq!(code, 0, "{stderr}");
    let cli_dry: Value = serde_json::from_str(&stdout).unwrap();
    let lib_dry = sdk::apply(&ApplyOptions::new(lib.plan_file()).home(&lib.home)).unwrap();
    assert_eq!(
        normalised(&json_of(lib_dry.receipt()), &lib),
        normalised(&cli_dry, &cli),
        "the dry run differs"
    );

    // real run: same receipt, same folders left
    let (code, stdout, stderr) = cli.cli(&[
        "apply",
        cli_plan_file.to_str().unwrap(),
        "--apply",
        "--receipt",
        cli.receipt_file().to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_eq!(code, 0, "{stderr}");
    let cli_real: Value = serde_json::from_str(&stdout).unwrap();
    let lib_real = sdk::apply(&lib.options().mode(Mode::Delete)).unwrap();
    assert_eq!(
        normalised(&json_of(lib_real.receipt()), &lib),
        normalised(&cli_real, &cli),
        "the real run differs"
    );
    let strip = |sb: &Sandbox| -> Vec<String> {
        sb.listing()
            .into_iter()
            .filter(|l| !l.contains("receipt") && !l.contains("plan.json") && !l.contains("/data"))
            .map(|l| l.replace(sb.root.to_str().unwrap(), "<ROOT>"))
            .collect()
    };
    assert_eq!(strip(&lib), strip(&cli));
    for sb in [&lib, &cli] {
        assert!(!sb.home.join("ok1/node_modules").exists());
        assert!(!sb.home.join("ok2/node_modules").exists());
        for kept in ["unknown", "protected", "tracked"] {
            assert!(sb.home.join(kept).join("node_modules").exists(), "{kept}");
        }
        assert!(fs::symlink_metadata(sb.home.join("linked/node_modules")).is_ok());
    }
}

// --- a plan is data, never permission -------------------------------------------

fn tampered(sb: &Sandbox, change: impl FnOnce(&mut Value)) -> Error {
    let modules = sb.npm_project("app", 8);
    let plan = sb.plan_with_library(std::slice::from_ref(&modules));
    let mut doc = json_of(&plan);
    change(&mut doc);
    fs::write(sb.plan_file(), serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    let before = sb.listing();
    let error =
        sdk::apply(&sb.options().mode(Mode::Delete)).expect_err("a tampered plan is refused");
    assert_eq!(sb.listing(), before, "a refused plan touched the disk");
    assert!(modules.exists());
    error
}

#[test]
fn a_tampered_plan_is_refused_before_anything_is_touched() {
    let refused = |error: Error| {
        assert!(matches!(error, Error::PlanRefused(_)), "{error:?}");
        assert_eq!(error.exit_code(), 2);
    };
    // a field the schema does not list
    refused(tampered(&Sandbox::new(), |d| {
        d["steps"][0]["run_this"] = Value::String("rm -rf ~".into());
    }));
    // the plan is for another home
    refused(tampered(&Sandbox::new(), |d| {
        d["made_on"]["home"] = Value::String("/home/someone-else".into());
    }));
    // another host
    refused(tampered(&Sandbox::new(), |d| {
        d["made_on"]["host"] = Value::String("another-machine".into());
    }));
    // a step that is not a folder cleanup removes: the home itself
    let sb = Sandbox::new();
    let home = sb.home.to_str().unwrap().to_string();
    refused(tampered(&sb, |d| {
        d["steps"][0]["path"] = Value::String(home.clone());
        d["steps"][0]["category"] = Value::String("node_modules".into());
    }));
    // a step that is `/`
    refused(tampered(&Sandbox::new(), |d| {
        d["steps"][0]["path"] = Value::String("/".into());
    }));
    // too old
    refused(tampered(&Sandbox::new(), |d| {
        d["created_at"] = Value::String("2020-01-01T00:00:00Z".into());
    }));
    // a major version that does not exist
    refused(tampered(&Sandbox::new(), |d| {
        d["format_version"] = Value::String("9.0".into());
    }));
}

#[test]
fn a_plan_for_one_folder_cannot_be_pointed_at_another() {
    // The plan names a folder that passed no check: the live checks run on the
    // disk, so it is kept, and the receipt says why.
    let sb = Sandbox::new();
    let modules = sb.npm_project("app", 8);
    let victim = sb.home.join("precious/node_modules");
    fs::create_dir_all(&victim).unwrap();
    fs::write(victim.join("thesis.txt"), "years of work").unwrap();
    let plan = sb.plan_with_library(std::slice::from_ref(&modules));
    let mut doc = json_of(&plan);
    doc["steps"][0]["path"] = Value::String(victim.to_str().unwrap().into());
    fs::write(sb.plan_file(), serde_json::to_string(&doc).unwrap()).unwrap();
    match sdk::apply(&sb.options().mode(Mode::Delete)) {
        Ok(applied) => {
            assert_eq!(applied.receipt().steps[0].outcome, Outcome::Skipped);
        }
        Err(error) => assert!(matches!(error, Error::PlanRefused(_)), "{error:?}"),
    }
    assert!(victim.join("thesis.txt").exists());
    assert!(modules.exists());
}

#[test]
fn naming_a_home_does_not_get_around_the_home_checks() {
    let sb = Sandbox::new();
    let modules = sb.npm_project("app", 8);
    sb.plan_with_library(std::slice::from_ref(&modules));
    // The plan was made for `sb.home`: another existing home does not take it.
    let other = Sandbox::new();
    let before = sb.listing();
    let error = sdk::apply(
        &ApplyOptions::new(sb.plan_file())
            .home(&other.home)
            .receipt_file(other.receipt_file())
            .mode(Mode::Delete),
    )
    .unwrap_err();
    assert!(matches!(error, Error::PlanRefused(_)), "{error:?}");
    assert_eq!(sb.listing(), before);
    // The process's own `$HOME` stays protected when another home is named: a
    // plan for the named home that names it as a step is refused for that.
    let own = disky::home::process_home().expect("the test process has a HOME");
    assert_ne!(Path::new(&own), sb.home);
    let mut doc = json_of(&sdk::read_plan(sb.plan_file()).unwrap());
    doc["steps"][0]["path"] = Value::String(own);
    fs::write(sb.plan_file(), serde_json::to_string(&doc).unwrap()).unwrap();
    let error = sdk::apply(&sb.options().mode(Mode::Delete)).unwrap_err();
    assert!(matches!(error, Error::PlanRefused(_)), "{error:?}");
    assert!(
        error
            .problem()
            .detail()
            .contains("$HOME or a folder that holds it"),
        "{error:?}"
    );
    sb.plan_with_library(std::slice::from_ref(&modules));
    // A home must be a plain absolute folder that exists, and not `/`.
    for bad in ["relative/home", "/", "/does/not/exist", "/tmp/../tmp"] {
        let error = sdk::apply(&ApplyOptions::new(sb.plan_file()).home(bad)).unwrap_err();
        assert!(matches!(error, Error::InvalidInput(_)), "{bad}: {error:?}");
    }
    // The Trash is `~/.Trash`: not for another home than the process's.
    let error = sdk::apply(&sb.options().mode(Mode::Trash)).unwrap_err();
    assert!(matches!(error, Error::InvalidInput(_)), "{error:?}");
    // A tool cache is judged under the process's `$HOME`: not for another home.
    let error = sdk::inspect_paths(
        &PathsOptions::new([sb.home.join(".bun/install/cache")])
            .tool_cache(sdk::ToolCache::Bun)
            .home(&sb.home),
    )
    .unwrap_err();
    assert!(matches!(error, Error::InvalidInput(_)), "{error:?}");
    assert_eq!(sb.listing(), before);
    assert!(modules.exists());
}

#[test]
fn a_receipt_inside_a_folder_the_plan_removes_is_refused_and_nothing_goes() {
    let sb = Sandbox::new();
    let modules = sb.npm_project("app", 8);
    sb.plan_with_library(std::slice::from_ref(&modules));
    let before = sb.listing();
    let error = sdk::apply(
        &ApplyOptions::new(sb.plan_file())
            .home(&sb.home)
            .receipt_file(modules.join("receipt.jsonl"))
            .mode(Mode::Delete),
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            Error::PlanRefused(_) | Error::InvalidInput(_) | Error::Io(_)
        ),
        "{error:?}"
    );
    assert_eq!(sb.listing(), before);
}

// --- stopping, progress, a callback that panics -------------------------------------

fn three_folders(sb: &Sandbox) -> Vec<PathBuf> {
    let folders: Vec<PathBuf> = ["a", "b", "c"]
        .iter()
        .zip([64, 32, 16])
        .map(|(name, kib)| sb.npm_project(name, kib))
        .collect();
    sb.plan_with_library(&folders);
    folders
}

/// What the receipt says about each folder must be what the disk shows.
fn assert_receipt_is_the_truth(receipt: &Receipt, folders: &[PathBuf]) {
    for folder in folders {
        let step = receipt
            .steps
            .iter()
            .find(|s| Path::new(&s.path) == folder)
            .expect("every step is in the receipt");
        match step.outcome {
            Outcome::Removed => {
                assert!(!folder.exists(), "{folder:?} is said removed but is there")
            }
            Outcome::NotRun | Outcome::Skipped | Outcome::Interrupted | Outcome::WouldRemove => {
                assert!(
                    folder.exists(),
                    "{folder:?} is {:?} but is gone",
                    step.outcome
                )
            }
            ref other => panic!("unexpected {other:?}"),
        }
    }
}

#[test]
fn the_stop_flag_finishes_the_step_in_hand_and_starts_no_other() {
    let sb = Sandbox::new();
    let folders = three_folders(&sb);
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let finished = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&finished);
    let applied = sdk::apply(
        &sb.options()
            .mode(Mode::Delete)
            .stop_flag(stop)
            .on_progress(move |event| {
                if let ProgressPhase::Finished(Outcome::Removed) = event.phase {
                    counted.fetch_add(1, Ordering::SeqCst);
                    flag.store(true, Ordering::SeqCst); // after the first removal
                }
            }),
    )
    .unwrap();
    assert_eq!(applied.status(), &Status::Interrupted);
    assert_eq!(applied.receipt().stopped, Some(StopReason::Interrupted));
    assert_eq!(finished.load(Ordering::SeqCst), 1);
    assert_eq!(applied.receipt().totals.outcomes.removed, 1);
    assert_eq!(applied.receipt().totals.outcomes.not_run, 2);
    assert_receipt_is_the_truth(applied.receipt(), &folders);
    assert_eq!(folders.iter().filter(|f| f.exists()).count(), 2);
    // The file says the same.
    let read = sdk::read_receipt(sb.receipt_file()).unwrap();
    assert_eq!(read.stopped, Some(StopReason::Interrupted));
    assert_eq!(read.steps, applied.receipt().steps);
    // A flag already set before the run: nothing is removed.
    let sb2 = Sandbox::new();
    let folders2 = three_folders(&sb2);
    let applied = sdk::apply(
        &sb2.options()
            .mode(Mode::Delete)
            .stop_flag(Arc::new(AtomicBool::new(true))),
    )
    .unwrap();
    assert_eq!(applied.status(), &Status::Interrupted);
    assert!(folders2.iter().all(|f| f.exists()));
}

#[test]
fn progress_is_told_in_order_and_sees_every_step() {
    let sb = Sandbox::new();
    let folders = three_folders(&sb);
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    let applied = sdk::apply(&sb.options().mode(Mode::Delete).on_progress(move |e| {
        seen.lock()
            .unwrap()
            .push((e.index, e.total, e.path.clone(), e.phase));
    }))
    .unwrap();
    assert!(applied.is_completed());
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 6);
    for (i, pair) in events.chunks(2).enumerate() {
        assert_eq!(pair[0].0, i);
        assert_eq!(pair[0].1, 3);
        assert_eq!(pair[0].3, ProgressPhase::Starting);
        assert_eq!(pair[1].3, ProgressPhase::Finished(Outcome::Removed));
        assert_eq!(pair[0].2, pair[1].2);
    }
    assert!(folders.iter().all(|f| !f.exists()));
}

#[test]
fn a_callback_that_panics_leaves_a_truthful_receipt() {
    // Before the first removal: nothing went, and the receipt says so.
    let sb = Sandbox::new();
    let folders = three_folders(&sb);
    let before = sb.listing();
    let applied = sdk::apply(&sb.options().mode(Mode::Delete).on_progress(|e| {
        if e.phase == ProgressPhase::Starting {
            panic!("the callback breaks");
        }
    }))
    .expect("a panic in the callback is not a panic of the library");
    assert!(matches!(
        applied.status(),
        Status::CallbackPanicked { message } if message.contains("the callback breaks")
    ));
    assert_eq!(
        applied.receipt().stopped,
        Some(StopReason::CallbackPanicked)
    );
    assert!(!applied
        .receipt()
        .steps
        .iter()
        .any(|s| s.outcome == Outcome::Removed));
    assert_receipt_is_the_truth(applied.receipt(), &folders);
    assert!(applied.receipt().complete);
    assert_eq!(
        sb.listing().len(),
        before.len() + 1,
        "only the receipt was added"
    );

    // After the second removal: two are gone and said so, the third is not run.
    let sb = Sandbox::new();
    let folders = three_folders(&sb);
    let done = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&done);
    let applied = sdk::apply(&sb.options().mode(Mode::Delete).on_progress(move |e| {
        if matches!(e.phase, ProgressPhase::Finished(Outcome::Removed))
            && counter.fetch_add(1, Ordering::SeqCst) == 1
        {
            panic!("late");
        }
    }))
    .unwrap();
    assert!(matches!(applied.status(), Status::CallbackPanicked { .. }));
    assert_eq!(applied.receipt().totals.outcomes.removed, 2);
    assert_eq!(applied.receipt().totals.outcomes.not_run, 1);
    assert_receipt_is_the_truth(applied.receipt(), &folders);
    assert_eq!(folders.iter().filter(|f| f.exists()).count(), 1);
    // The file on disk says exactly that, and its schema knows the reason.
    let read = sdk::read_receipt(sb.receipt_file()).unwrap();
    assert_eq!(read.steps, applied.receipt().steps);
    assert_eq!(read.stopped, Some(StopReason::CallbackPanicked));
    assert!(read.complete);
}

// --- no code of the caller between a check and the removal ----------------------------

/// A progress callback that runs `act` once, when the step at `index` is
/// told to be starting.
fn at_starting(
    index: usize,
    act: impl Fn() + Send + Sync + 'static,
) -> impl Fn(&sdk::ProgressEvent) + Send + Sync + 'static {
    move |e| {
        if e.index == index && e.phase == ProgressPhase::Starting {
            act();
        }
    }
}

#[test]
fn a_diskyignore_written_while_a_step_is_starting_keeps_the_folder() {
    let sb = Sandbox::new();
    let modules = sb.npm_project("app", 64);
    sb.plan_with_library(std::slice::from_ref(&modules));
    let ignore = sb.home.join("app/.diskyignore");
    let applied = sdk::apply(&sb.options().mode(Mode::Delete).on_progress(at_starting(
        0,
        move || {
            // what a caller might do while asking a person: it changes the disk
            fs::write(&ignore, "node_modules\n").unwrap();
            fs::write(ignore.parent().unwrap().join("node_modules/new.txt"), "x").unwrap();
        },
    )))
    .unwrap();
    let step = &applied.receipt().steps[0];
    assert_eq!(step.outcome, Outcome::Skipped, "{step:?}");
    assert_eq!(step.reason.as_deref(), Some("excluded"), "{step:?}");
    assert!(
        modules.join("new.txt").exists(),
        "the folder was removed on stale checks"
    );
    assert!(modules.exists());
    // The same in a dry run: it is judged after the callback too.
    let sb = Sandbox::new();
    let modules = sb.npm_project("app", 64);
    sb.plan_with_library(std::slice::from_ref(&modules));
    let ignore = sb.home.join("app/.diskyignore");
    let applied = sdk::apply(&sb.options().on_progress(at_starting(0, move || {
        fs::write(&ignore, "node_modules\n").unwrap();
    })))
    .unwrap();
    assert_eq!(
        applied.receipt().steps[0].reason.as_deref(),
        Some("excluded")
    );
}

#[test]
fn files_written_while_a_step_is_starting_make_it_grown_since_the_plan() {
    let sb = Sandbox::new();
    let modules = sb.npm_project("app", 64);
    sb.plan_with_library(std::slice::from_ref(&modules));
    let inside = modules.clone();
    let applied = sdk::apply(&sb.options().mode(Mode::Delete).on_progress(at_starting(
        0,
        move || {
            for n in 0..400 {
                fs::write(inside.join(format!("new-{n}.js")), "x").unwrap();
            }
        },
    )))
    .unwrap();
    let step = &applied.receipt().steps[0];
    assert_eq!(step.outcome, Outcome::Skipped, "{step:?}");
    assert_eq!(step.reason.as_deref(), Some("grown_since_plan"), "{step:?}");
    assert!(modules.join("new-399.js").exists());
}

#[test]
fn a_stop_set_while_a_step_is_starting_keeps_that_step_from_starting() {
    let sb = Sandbox::new();
    let folders = three_folders(&sb);
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let applied = sdk::apply(
        &sb.options()
            .mode(Mode::Delete)
            .stop_flag(stop)
            .on_progress(at_starting(1, move || flag.store(true, Ordering::SeqCst))),
    )
    .unwrap();
    assert_eq!(applied.status(), &Status::Interrupted);
    assert_eq!(applied.receipt().stopped, Some(StopReason::Interrupted));
    let outcomes: Vec<Outcome> = applied.receipt().steps.iter().map(|s| s.outcome).collect();
    assert_eq!(
        outcomes,
        [Outcome::Removed, Outcome::NotRun, Outcome::NotRun]
    );
    assert_receipt_is_the_truth(applied.receipt(), &folders);
    assert_eq!(folders.iter().filter(|f| f.exists()).count(), 2);
    // No line says the second step started.
    let journal = fs::read_to_string(sb.receipt_file()).unwrap();
    assert_eq!(
        journal.matches("\"event\":\"step_started\"").count(),
        1,
        "{journal}"
    );
}

#[test]
fn a_panic_while_a_step_is_starting_leaves_it_untouched_and_not_started() {
    let sb = Sandbox::new();
    let folders = three_folders(&sb);
    let applied = sdk::apply(
        &sb.options()
            .mode(Mode::Delete)
            .on_progress(at_starting(1, || panic!("while starting"))),
    )
    .unwrap();
    assert!(matches!(applied.status(), Status::CallbackPanicked { .. }));
    assert_eq!(
        applied.receipt().stopped,
        Some(StopReason::CallbackPanicked)
    );
    let outcomes: Vec<Outcome> = applied.receipt().steps.iter().map(|s| s.outcome).collect();
    assert_eq!(
        outcomes,
        [Outcome::Removed, Outcome::NotRun, Outcome::NotRun]
    );
    assert_receipt_is_the_truth(applied.receipt(), &folders);
    let journal = fs::read_to_string(sb.receipt_file()).unwrap();
    assert_eq!(
        journal.matches("\"event\":\"step_started\"").count(),
        1,
        "{journal}"
    );
}

#[test]
fn a_dry_run_tells_progress_in_the_same_order_as_a_real_run() {
    let order = |mode: Mode| {
        let sb = Sandbox::new();
        let folders = three_folders(&sb);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let applied = sdk::apply(&sb.options().mode(mode).on_progress(move |e| {
            let kind = match e.phase {
                ProgressPhase::Starting => "starting",
                ProgressPhase::Finished(_) => "finished",
                _ => "other",
            };
            log.lock().unwrap().push((e.index, e.total, kind));
        }))
        .unwrap();
        assert!(applied.is_completed());
        let all_there = folders.iter().all(|f| f.exists());
        assert_eq!(all_there, mode == Mode::DryRun);
        let order = seen.lock().unwrap().clone();
        order
    };
    let dry = order(Mode::DryRun);
    assert_eq!(dry, order(Mode::Delete));
    assert_eq!(dry.len(), 6);
    assert_eq!(dry[0], (0, 3, "starting"));
    assert_eq!(dry[1], (0, 3, "finished"));
}

#[test]
fn steps_that_end_up_skipped_are_told_starting_too() {
    let sb = Sandbox::new();
    let modules = sb.npm_project("app", 8);
    sb.plan_with_library(std::slice::from_ref(&modules));
    fs::remove_dir_all(&modules).unwrap(); // gone since the plan
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let applied = sdk::apply(&sb.options().mode(Mode::Delete).on_progress(move |e| {
        log.lock().unwrap().push(e.phase);
    }))
    .unwrap();
    assert_eq!(applied.receipt().steps[0].reason.as_deref(), Some("gone"));
    assert_eq!(
        *seen.lock().unwrap(),
        [
            ProgressPhase::Starting,
            ProgressPhase::Finished(Outcome::Skipped)
        ]
    );
}

// --- the process's own $HOME/.diskyignore, with another home named ------------------------

/// Runs in a child process whose `$HOME` is a folder the parent test made:
/// the process's own home cannot be changed from inside a test of this
/// process, and the real one is never to be written.
const CHILD_BASE: &str = "DISKY_SDK_TEST_CHILD_BASE";

fn make_app_below(parent: &Path) -> PathBuf {
    let app = parent.join("work/app");
    let modules = app.join("node_modules");
    fs::create_dir_all(&modules).unwrap();
    for file in [
        "package.json",
        "package-lock.json",
        "node_modules/.package-lock.json",
    ] {
        fs::write(app.join(file), "{}").unwrap();
    }
    fs::write(modules.join("big.bin"), vec![1u8; 32 * 1024]).unwrap();
    modules
}

#[test]
fn the_process_home_diskyignore_keeps_a_folder_below_it_when_another_home_is_named() {
    if let Some(base) = std::env::var_os(CHILD_BASE) {
        return process_home_diskyignore_child(Path::new(&base));
    }
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    fs::create_dir_all(base.join("process-home")).unwrap();
    fs::create_dir_all(base.join("named-home")).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "the_process_home_diskyignore_keeps_a_folder_below_it_when_another_home_is_named",
            "--test-threads=1",
        ])
        .env("HOME", base.join("process-home"))
        .env(CHILD_BASE, &base)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("1 passed"),
        "the child did not run the test: {stdout}"
    );
}

fn process_home_diskyignore_child(base: &Path) {
    let process_home = base.join("process-home");
    let named = base.join("named-home");
    assert_eq!(
        disky::home::process_home().as_deref(),
        process_home.to_str()
    );
    let modules = make_app_below(&process_home);
    let plan_file = base.join("plan.json");
    let options = || {
        ApplyOptions::new(&plan_file)
            .home(&named)
            .receipt_file(base.join(format!("receipt-{}.jsonl", rand_suffix())))
            .mode(Mode::Delete)
    };
    // 1. The folder is below the process's home, outside the named one: a plan
    //    is made, and a `.diskyignore` written into the process's home after
    //    that keeps the folder when the plan is applied.
    let plan = sdk::plan_paths(&PathsOptions::new([&modules]).home(&named)).unwrap();
    assert_eq!(plan.steps.len(), 1, "{:?}", plan.kept);
    fs::write(&plan_file, plan.to_json_pretty()).unwrap();
    fs::write(process_home.join(".diskyignore"), "app\n").unwrap();
    let applied = sdk::apply(&options()).unwrap();
    let step = &applied.receipt().steps[0];
    assert_eq!(step.outcome, Outcome::Skipped, "{step:?}");
    assert_eq!(step.reason.as_deref(), Some("excluded"), "{step:?}");
    assert!(modules.exists());
    // 2. With the file there from the start, the folder never gets into a plan.
    let plan = sdk::plan_paths(&PathsOptions::new([&modules]).home(&named)).unwrap();
    assert!(plan.steps.is_empty());
    assert_eq!(
        plan.kept[0].kept.reason.as_str(),
        "excluded",
        "{:?}",
        plan.kept
    );
    assert!(modules.exists());
    // 3. Without the file it goes (so the file was what kept it).
    fs::remove_file(process_home.join(".diskyignore")).unwrap();
    let plan = sdk::plan_paths(&PathsOptions::new([&modules]).home(&named)).unwrap();
    fs::write(&plan_file, plan.to_json_pretty()).unwrap();
    let applied = sdk::apply(&options()).unwrap();
    assert!(applied.is_completed());
    assert!(!modules.exists());
}

fn rand_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

// --- one real run per home, also between threads --------------------------------------

#[test]
fn two_threads_applying_at_once_are_stopped_by_the_lock() {
    let sb = Sandbox::new();
    let folders = three_folders(&sb);
    let (reached_tx, reached_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let first_options = sb.options().mode(Mode::Delete).on_progress(move |e| {
        if e.index == 0 && e.phase == ProgressPhase::Starting {
            reached_tx.send(()).unwrap();
            // hold the first run here, lock held, until the test lets it go
            release_rx.lock().unwrap().recv().unwrap();
        }
    });
    let first = std::thread::spawn(move || sdk::apply(&first_options));
    reached_rx
        .recv_timeout(std::time::Duration::from_secs(60))
        .unwrap();

    // Same home, second receipt: refused at once, nothing touched.
    let second = sdk::apply(
        &ApplyOptions::new(sb.plan_file())
            .home(&sb.home)
            .receipt_file(sb.root.join("second.jsonl"))
            .mode(Mode::Delete),
    );
    let error = second.expect_err("a second real run for this home is stopped");
    assert!(matches!(error, Error::Locked(_)), "{error:?}");
    assert_eq!(error.exit_code(), 6);
    assert!(!sb.root.join("second.jsonl").exists());
    assert!(
        folders.iter().all(|f| f.exists()),
        "the second run removed something"
    );
    // A dry run does not lock.
    let dry = sdk::apply(&ApplyOptions::new(sb.plan_file()).home(&sb.home)).unwrap();
    assert!(dry.receipt().dry_run);

    release_tx.send(()).unwrap();
    let first = first.join().unwrap().unwrap();
    assert!(first.is_completed());
    assert!(folders.iter().all(|f| !f.exists()));
    // The lock went with the run: a new one for the same home is not refused.
    let again = sdk::apply(
        &ApplyOptions::new(sb.plan_file())
            .home(&sb.home)
            .receipt_file(sb.root.join("third.jsonl"))
            .mode(Mode::Delete),
    )
    .unwrap();
    assert_eq!(again.receipt().totals.outcomes.removed, 0);
}

// --- reading, verifying, measuring ------------------------------------------------------

#[test]
fn plans_and_receipts_read_back_and_bad_ones_are_errors_not_panics() {
    let sb = Sandbox::new();
    let modules = sb.npm_project("app", 8);
    let plan = sb.plan_with_library(std::slice::from_ref(&modules));
    assert_eq!(sdk::read_plan(sb.plan_file()).unwrap().steps, plan.steps);
    assert_eq!(
        sdk::parse_plan(plan.to_json_pretty().as_bytes())
            .unwrap()
            .steps,
        plan.steps
    );
    for bad in [
        &b""[..],
        b"{",
        b"[]",
        b"{\"kind\":\"plan\"}",
        b"\0\0\0",
        &[0xff, 0xfe][..],
    ] {
        assert!(sdk::parse_plan(bad).is_err());
        let _ = sdk::parse_receipt(bad); // an answer, never a panic
    }
    assert!(matches!(
        sdk::read_plan(sb.root.join("missing.json")),
        Err(Error::NotFound(_))
    ));
    assert!(sdk::read_plan(&sb.root).is_err(), "a folder is not a plan");
    assert!(matches!(
        sdk::read_receipt(sb.root.join("missing.jsonl")),
        Err(Error::NotFound(_))
    ));
    // A plan is never written over a file.
    assert!(sdk::write_plan(&plan, sb.plan_file()).is_err());
    let fresh = sb.root.join("again.json");
    sdk::write_plan(&plan, &fresh).unwrap();
    assert_eq!(sdk::read_plan(&fresh).unwrap().steps, plan.steps);
    // A size, as the CLI reads it.
    assert_eq!(sdk::parse_size("2G").unwrap(), 2 << 30);
    assert!(sdk::parse_size("nonsense").is_err());
}

#[test]
fn a_free_space_plan_comes_from_the_library_too() {
    let sb = Sandbox::new();
    let big = sb.npm_project("big", 512);
    sb.npm_project("small", 4);
    let plan = sdk::plan_free_space(
        &sdk::FreeSpaceOptions::new(1, sdk::Candidates::Walk(sb.home.clone())).home(&sb.home),
    )
    .unwrap();
    // The goal is met already (1 byte free is wanted): a plan with no steps.
    assert!(plan.goal.as_ref().unwrap().reached);
    assert!(plan.steps.is_empty());
    // A goal as large as the volume is out of reach; it is not an error.
    let plan = sdk::plan_free_space(
        &sdk::FreeSpaceOptions::new(u64::MAX / 2, sdk::Candidates::Walk(sb.home.clone()))
            .home(&sb.home),
    )
    .unwrap();
    assert!(!plan.goal.as_ref().unwrap().reached);
    assert!(plan.steps.iter().any(|s| Path::new(&s.hit.path) == big));
    assert!(big.exists(), "planning removes nothing");
    // A folder that is not absolute is an error, not a guess about the working directory.
    let error = sdk::plan_free_space(
        &sdk::FreeSpaceOptions::new(1, sdk::Candidates::Walk("relative".into())).home(&sb.home),
    )
    .unwrap_err();
    assert!(matches!(error, Error::InvalidInput(_)), "{error:?}");
}

#[test]
fn verify_copy_answers_with_the_cli_report() {
    let sb = Sandbox::new();
    let a = sb.root.join("a");
    let b = sb.root.join("b");
    for dir in [&a, &b] {
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/f.txt"), "same").unwrap();
    }
    let report = sdk::verify_copy(&VerifyOptions::new(&a, &b)).unwrap();
    assert_eq!(json_of(&report)["verdict"], "equal");
    fs::write(b.join("sub/f.txt"), "diff").unwrap();
    let report = sdk::verify_copy(&VerifyOptions::new(&a, &b)).unwrap();
    assert_eq!(json_of(&report)["verdict"], "different");
    let (code, stdout, _) = sb.cli(&[
        "verify",
        a.to_str().unwrap(),
        b.to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_eq!(code, 9);
    let cli: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(cli["verdict"], "different");
    // Not a folder: an error.
    assert!(matches!(
        sdk::verify_copy(&VerifyOptions::new(sb.root.join("nope"), &b)),
        Err(Error::NotFound(_))
    ));
    assert!(sdk::verify_copy(&VerifyOptions::new(&a, &a)).is_err());
}

#[test]
fn measure_says_what_a_delete_would_free_and_what_it_cannot_say() {
    let sb = Sandbox::new();
    let modules = sb.npm_project("app", 256);
    let measured = sdk::measure_folders(&[modules.clone(), sb.home.join("missing")]);
    assert_eq!(measured.folders[0].files, 2);
    assert!(measured.folders[0].allocated_bytes >= 256 * 1024);
    assert!(measured.folders[0].expected_freed_bytes.unwrap() >= 256 * 1024);
    assert!(measured.folders[1].error.is_some());
    assert_eq!(measured.folders[1].expected_freed_bytes, None);
    assert_eq!(
        measured.expected_freed_bytes_together, None,
        "an unknown folder gives no total"
    );
    // A hard link to a file outside the folder frees nothing for that file.
    let outside = sb.home.join("outside.bin");
    fs::write(&outside, vec![2u8; 512 * 1024]).unwrap();
    fs::hard_link(&outside, modules.join("linked.bin")).unwrap();
    let with_link = sdk::measure_folders(std::slice::from_ref(&modules));
    let freed = with_link.folders[0].expected_freed_bytes.unwrap();
    assert!(freed < 512 * 1024, "{freed} counts a file that stays");
    assert_eq!(with_link.expected_freed_bytes_together, Some(freed));
    // The same number as the report of the checks.
    let report = sdk::inspect_paths(&PathsOptions::new([&modules]).home(&sb.home)).unwrap();
    assert_eq!(report.candidates()[0].expected_freed_bytes, Some(freed));
}

// --- the public signatures of the front module ---------------------------------------------

/// The text of every public item's signature in `source`: from `pub ` to the
/// `{`, `;` or `,` that ends it. Items marked `#[doc(hidden)]` are for the
/// command-line program and are not part of the documented front.
fn public_signatures(source: &str) -> Vec<String> {
    let lines: Vec<&str> = source.lines().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim_start();
        let is_pub =
            line.starts_with("pub ") && !line.starts_with("pub(") && !line.starts_with("pub mod ");
        if !is_pub || line.starts_with("//") {
            i += 1;
            continue;
        }
        let hidden = (0..i)
            .rev()
            .map(|j| lines[j].trim())
            .take_while(|l| l.starts_with("#[") || l.starts_with("///") || l.is_empty())
            .any(|l| l.starts_with("#[doc(hidden)]"));
        let mut text = String::new();
        let mut depth = 0i32;
        while i < lines.len() {
            let l = lines[i].trim();
            text.push_str(l);
            text.push(' ');
            depth += l.matches(['(', '<']).count() as i32 - l.matches([')', '>']).count() as i32;
            i += 1;
            if depth <= 0 && (l.ends_with('{') || l.ends_with(';') || l.ends_with(',')) {
                break;
            }
        }
        if !hidden {
            found.push(text);
        }
    }
    found
}

const FORBIDDEN: &[&str] = &[
    "duckdb",
    "anyhow",
    "clap",
    "ratatui",
    "crossterm",
    "indicatif",
    "flume",
    "ctrlc",
    "rayon",
];

/// The CLI's own error and exit code types: not in the front's files.
const CLI_ONLY: &[&str] = &["DiskyError", "ExitCode"];

fn assert_names_no_forbidden_type(file: &Path, also: &[&str]) {
    let source = fs::read_to_string(file).unwrap();
    for signature in public_signatures(&source) {
        for word in FORBIDDEN.iter().chain(also) {
            assert!(
                !signature.contains(word),
                "{}: a public signature names `{word}`: {signature}",
                file.display()
            );
        }
    }
}

#[test]
fn the_signature_scanner_finds_what_it_should() {
    let source = "pub fn a(\n    x: anyhow::Error,\n) -> u8 {\n}\n#[doc(hidden)]\npub fn b(x: clap::Command) {}\npub(crate) fn c(x: duckdb::Connection) {}\nfn d(x: duckdb::Connection) {}\npub struct S {\n    pub field: ratatui::Terminal,\n    private: duckdb::Connection,\n}\n";
    let found = public_signatures(source);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].contains("anyhow"));
    assert!(found[1].contains("ratatui"));
}

#[test]
fn the_public_signatures_of_the_front_module_name_no_duckdb_anyhow_clap_or_terminal_type() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let front: Vec<PathBuf> = fs::read_dir(src.join("sdk"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert!(front.len() >= 5, "{front:?}");
    for file in &front {
        // the CLI's error types are not named in the front either (but for
        // the `#[doc(hidden)]` items main.rs calls, which the scan skips)
        assert_names_no_forbidden_type(file, CLI_ONLY);
    }
    // The types the front hands out are the JSON formats; their files too.
    for shared in ["plan.rs", "receipt.rs", "verify.rs", "keep.rs"] {
        assert_names_no_forbidden_type(&src.join(shared), &[]);
    }
    // `cleanup.rs` is large and has `Connection`-taking functions for the CLI:
    // only the types the front re-exports are looked at.
    let cleanup = fs::read_to_string(src.join("cleanup.rs")).unwrap();
    for name in ["CleanupHit", "NotInspectedCount"] {
        let at = cleanup.find(&format!("pub struct {name}")).unwrap();
        let end = at + cleanup[at..].find("\n}\n").unwrap();
        for word in FORBIDDEN {
            assert!(!cleanup[at..end].contains(word), "{name} names {word}");
        }
    }
}
