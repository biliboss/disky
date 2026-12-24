//! The starter hooks of `disky guard`, run for real (the files `guard hooks
//! init` writes) against a throwaway HOME. They must never delete what
//! `disky cleanup` would keep: the hooks only choose candidates and hand them
//! to `disky cleanup --path/--paths-stdin0`.
//!
//! SAFETY: every command here runs with HOME, the tool caches and
//! `DISKY_CONFIG_PATH` inside a throwaway folder, and refuses to start
//! otherwise (`assert_throwaway`). Nothing touches the machine's own files.

mod common;

use serde_json::Value;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const IMPOSSIBLE: &str = "99999999G";
const STARTERS: [&str; 5] = [
    "10-rust-targets",
    "20-deps",
    "30-pnpm",
    "40-uv",
    "50-caches",
];

fn disky_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_disky"))
}

/// A throwaway world: `home/` (marked), `conf/` (the guard's folder), `bin/`.
struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    home_name: &'static str,
}

impl World {
    fn new() -> World {
        World::with_home_named("home")
    }

    /// HOME is a folder with this name inside the throwaway folder (`ubuntu`
    /// contains `bun`: a name in the path must never count as evidence).
    fn with_home_named(home_name: &'static str) -> World {
        let tmp = tempfile::Builder::new()
            .prefix("disky-starters-")
            .tempdir()
            .unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for d in [home_name, "conf", "bin", "tmp"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join(home_name).join(".disky-test-home"), "").unwrap();
        World {
            _tmp: tmp,
            root,
            home_name,
        }
    }

    fn home(&self) -> PathBuf {
        self.root.join(self.home_name)
    }

    fn dev(&self) -> PathBuf {
        self.home().join("Developer")
    }

    fn conf(&self) -> PathBuf {
        self.root.join("conf")
    }

    /// Every command of a test starts here: HOME and everything that names a
    /// cache or a config folder points inside the throwaway folder.
    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        assert_throwaway(&self.home());
        let mut c = Command::new(program);
        c.env("HOME", self.home())
            .env("XDG_CACHE_HOME", self.home().join(".cache"))
            .env("XDG_CONFIG_HOME", self.home().join(".config"))
            .env("XDG_DATA_HOME", self.home().join(".local/share"))
            .env("UV_CACHE_DIR", self.home().join(".cache/uv"))
            .env("UV_NO_CONFIG", "1")
            .env("PNPM_HOME", self.home().join(".pnpm"))
            .env("npm_config_cache", self.home().join(".cache/npm"))
            .env("npm_config_store_dir", self.home().join(".pnpm-store"))
            .env("DISKY_CONFIG_PATH", self.conf().join("config.toml"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("DISKY_BIN")
            .env_remove("DISKY_FORMAT")
            .env_remove("DISKY_SNAPSHOT")
            .current_dir(&self.root);
        c
    }

    fn disky(&self) -> Command {
        self.command(disky_bin())
    }

    fn init_hooks(&self, keep: &[&str]) {
        let out = self
            .disky()
            .args(["guard", "hooks", "init"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out);
        for name in STARTERS {
            if !keep.contains(&name) {
                fs::remove_file(self.conf().join("hooks").join(name)).unwrap();
            }
        }
    }

    /// A starter hook run by hand, with the disky of this build (unless told
    /// otherwise by `bin`).
    fn hook(&self, name: &str, apply: bool, bin: Option<&Path>) -> HookRun {
        let mut c = self.command(self.conf().join("hooks").join(name));
        c.env("DISKY_APPLY", if apply { "1" } else { "0" });
        if let Some(bin) = bin {
            c.env("DISKY_BIN", bin);
        }
        HookRun::of(c.output().unwrap())
    }

    fn hook_with_disky(&self, name: &str, apply: bool) -> HookRun {
        self.hook(name, apply, Some(&disky_bin()))
    }

    /// `disky guard run` over the hooks kept by `init_hooks`; JSON records by hook.
    fn guard_run(&self, apply: bool) -> (i32, Value) {
        let mut c = self.disky();
        c.args([
            "guard",
            "run",
            "--threshold",
            IMPOSSIBLE,
            "--format",
            "json",
        ]);
        if apply {
            c.arg("--apply");
        }
        let out = c.output().unwrap();
        let body = String::from_utf8(out.stdout).unwrap();
        let v: Value = serde_json::from_str(body.trim())
            .unwrap_or_else(|e| panic!("{e}: {body} / {}", String::from_utf8_lossy(&out.stderr)));
        (out.status.code().unwrap(), v)
    }

    /// Fake tools first on PATH.
    fn with_path(&self, c: &mut Command) {
        let path = std::env::var("PATH").unwrap_or_default();
        c.env(
            "PATH",
            format!("{}:{path}", self.root.join("bin").display()),
        );
    }
}

/// Refuses to go on unless `home` is a folder this test made for itself, and
/// not the HOME of whoever runs the tests.
fn assert_throwaway(home: &Path) {
    let canonical = fs::canonicalize(home)
        .unwrap_or_else(|e| panic!("refusing to run: cannot resolve {}: {e}", home.display()));
    assert!(
        canonical.join(".disky-test-home").is_file(),
        "refusing to run: {} is not a throwaway home made by this test",
        canonical.display()
    );
    let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
    assert!(
        canonical.starts_with(&temp) && canonical != temp,
        "refusing to run: {} is not inside {}",
        canonical.display(),
        temp.display()
    );
    let real = std::env::var_os("HOME").and_then(|h| fs::canonicalize(h).ok());
    assert!(
        real.as_deref() != Some(canonical.as_path()),
        "refusing to run: {} is the real HOME",
        canonical.display()
    );
}

#[test]
#[should_panic(expected = "refusing to run")]
fn the_tests_refuse_to_run_on_the_real_home() {
    assert_throwaway(Path::new(&std::env::var("HOME").unwrap()));
}

#[test]
#[should_panic(expected = "refusing to run")]
fn the_tests_refuse_a_folder_that_is_not_marked_as_a_throwaway_home() {
    let tmp = tempfile::tempdir().unwrap();
    assert_throwaway(tmp.path());
}

struct HookRun {
    code: i32,
    stdout: String,
    stderr: String,
}

impl HookRun {
    fn of(out: std::process::Output) -> HookRun {
        HookRun {
            code: out.status.code().unwrap(),
            stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        }
    }

    /// Exit 0, and the last line is the bytes freed: about `file_bytes` (the
    /// folders themselves take a block or two).
    fn assert_freed(&self, file_bytes: u64) {
        assert_eq!(self.code, 0, "{}", self.stderr);
        let freed: u64 = self
            .stdout
            .lines()
            .last()
            .unwrap_or("")
            .parse()
            .unwrap_or_else(|_| panic!("hook prints bytes: {:?}", self.stdout));
        assert!(
            (file_bytes..=file_bytes + (64 << 10)).contains(&freed),
            "expected about {file_bytes} bytes, hook reported {freed}"
        );
    }

    /// Exit 0, and the last line is the bytes freed: `expected`, at most `slack`
    /// more (blocks of the small files and folders).
    fn assert_freed_within(&self, expected: u64, slack: u64) {
        assert_eq!(self.code, 0, "{}", self.stderr);
        let freed: u64 = self
            .stdout
            .lines()
            .last()
            .unwrap_or("")
            .parse()
            .unwrap_or_else(|_| panic!("hook prints bytes: {:?}", self.stdout));
        assert!(
            (expected..=expected + slack).contains(&freed),
            "expected about {expected} bytes, hook reported {freed}"
        );
    }

    fn assert_nothing_freed(&self) {
        assert_eq!(self.code, 0, "{}", self.stderr);
        assert_eq!(self.stdout, "0", "{}", self.stderr);
    }
}

/// The tool runs here (`probe` is any argument that makes it exit quickly).
/// When it does not: in CI a failure for the tools the runners have (lsof, git,
/// pgrep); anywhere else, or for uv, the test is skipped with a visible line.
fn have(tool: &str, probe: &str) -> bool {
    let found = Command::new(tool)
        .arg(probe)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok();
    if !found {
        common::tool_missing(tool, &["lsof", "git", "pgrep"], "is not installed");
    }
    found
}

fn put(root: &Path, rel: &str, bytes: usize) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, vec![7u8; bytes]).unwrap();
}

/// A Rust project with the files cargo leaves, `bytes` in `target/debug`.
fn rust_project(dev: &Path, name: &str, bytes: usize) {
    put(dev, &format!("{name}/Cargo.toml"), 8);
    put(dev, &format!("{name}/target/.rustc_info.json"), 2);
    put(dev, &format!("{name}/target/debug/a.bin"), bytes);
}

/// An npm project with the files npm leaves, `bytes` in `node_modules`.
fn npm_project(dev: &Path, name: &str, bytes: usize) {
    put(dev, &format!("{name}/package.json"), 8);
    put(dev, &format!("{name}/package-lock.json"), 8);
    put(dev, &format!("{name}/src/a.ts"), 64);
    put(dev, &format!("{name}/node_modules/.package-lock.json"), 2);
    put(dev, &format!("{name}/node_modules/x/i.js"), bytes);
}

/// Every file and folder old: the hooks read recent changes as activity.
fn age_tree(root: &Path) {
    let ok = Command::new("find")
        .arg(root)
        .args(["-exec", "touch", "-h", "-t", "202001010000", "{}", "+"])
        .status()
        .unwrap()
        .success();
    assert!(ok, "touch");
}

/// A process with a file of `path` open (and nothing else running in it).
fn hold_open(path: &Path) -> Child {
    let child = Command::new("sh")
        .arg("-c")
        .arg("exec 9<\"$1\"; exec sleep 30")
        .arg("holder")
        .arg(path)
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    child
}

/// A process whose working directory is `dir`.
fn run_in(dir: &Path) -> Child {
    let child = Command::new("sleep")
        .arg("30")
        .current_dir(dir)
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    child
}

fn stop(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn git(dir: &Path, args: &[&str]) {
    let ok = common::git_command()
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn has_lsof() -> bool {
    have("lsof", "-v")
}

// ───────────────────────────── 10-rust-targets ──────────────────────────────

#[test]
fn rust_hook_frees_only_idle_targets_with_evidence_and_reports_what_went() {
    let w = World::new();
    w.init_hooks(&["10-rust-targets"]);
    let dev = w.dev();
    rust_project(&dev, "idle", 2 << 20);
    rust_project(&dev, "fresh", 2 << 20);
    // No evidence cargo made it: kept by cleanup.
    put(&dev, "mine/Cargo.toml", 8);
    put(&dev, "mine/target/notes.txt", 1 << 20);
    // No Cargo.toml: the hook does not even offer it.
    put(&dev, "notrust/target/x.bin", 1 << 20);
    age_tree(&w.home());
    put(&dev, "fresh/target/debug/b.bin", 8);

    let dry = w.hook_with_disky("10-rust-targets", false);
    dry.assert_freed(2 << 20);
    assert!(
        dev.join("idle/target").exists(),
        "a dry run deletes nothing"
    );

    let run = w.hook_with_disky("10-rust-targets", true);
    run.assert_freed(2 << 20);
    assert!(!dev.join("idle/target").exists());
    assert!(dev.join("fresh/target").exists(), "built recently");
    assert!(dev.join("mine/target/notes.txt").exists(), "no evidence");
    assert!(dev.join("notrust/target/x.bin").exists(), "no Cargo.toml");
}

/// The number a starter hook reports as freed is the honest one (what
/// `cleanup --raw` prints), not what the files claim: a sparse file counts the
/// blocks it takes, and a file hard-linked between two targets counts once,
/// when the last link goes.
#[test]
fn rust_hook_reports_the_space_that_comes_back_not_the_size_the_files_claim() {
    let w = World::new();
    w.init_hooks(&["10-rust-targets"]);
    let dev = w.dev();
    rust_project(&dev, "sparse", 2 << 20);
    // Claims 256 MiB, takes (about) nothing.
    let hole = fs::File::create(dev.join("sparse/target/debug/hole.bin")).unwrap();
    hole.set_len(256 << 20).unwrap();
    drop(hole);
    rust_project(&dev, "one", 8);
    rust_project(&dev, "two", 8);
    put(&dev, "one/target/debug/shared.bin", 3 << 20);
    fs::hard_link(
        dev.join("one/target/debug/shared.bin"),
        dev.join("two/target/debug/shared.bin"),
    )
    .unwrap();
    age_tree(&w.home());

    // 2 MiB of the sparse project, 8 + 8 bytes of two files, and the 3 MiB file once.
    let expected = (2 << 20) + (3 << 20);
    let dry = w.hook_with_disky("10-rust-targets", false);
    dry.assert_freed_within(expected, 128 << 10);
    let run = w.hook_with_disky("10-rust-targets", true);
    run.assert_freed_within(expected, 128 << 10);
    for p in ["sparse", "one", "two"] {
        assert!(!dev.join(p).join("target").exists(), "{p}");
    }
}

#[test]
fn rust_hook_keeps_a_target_whose_cargo_lock_is_held_open() {
    let w = World::new();
    w.init_hooks(&["10-rust-targets"]);
    rust_project(&w.dev(), "idle", 1 << 20);
    put(&w.dev(), "idle/target/debug/.cargo-lock", 1);
    age_tree(&w.home());

    let holder = hold_open(&w.dev().join("idle/target/debug/.cargo-lock"));
    let dry = w.hook_with_disky("10-rust-targets", false);
    let run = w.hook_with_disky("10-rust-targets", true);
    stop(holder);
    for r in [&dry, &run] {
        assert_eq!(r.code, 75, "{}", r.stderr);
        assert!(r.stderr.starts_with("in_use "), "{}", r.stderr);
        assert!(r.stderr.contains("holder") || r.stderr.contains("sleep"));
    }
    assert!(w.dev().join("idle/target/debug/a.bin").exists());

    // Through the guard it reads as skipped, and nothing is deleted.
    let holder = hold_open(&w.dev().join("idle/target/debug/.cargo-lock"));
    let (_, v) = w.guard_run(true);
    stop(holder);
    assert_eq!(v["records"][0]["hook"], "10-rust-targets");
    assert_eq!(v["records"][0]["status"], "skipped", "{v}");
    assert!(w.dev().join("idle/target/debug/a.bin").exists());
    assert!(w.dev().join("idle/target/debug/.cargo-lock").exists());

    // Only the open lock kept it: once nothing holds it, the target goes.
    w.hook_with_disky("10-rust-targets", true)
        .assert_freed((1 << 20) + 1);
    assert!(!w.dev().join("idle/target").exists());
}

#[test]
fn rust_hook_spares_a_target_that_git_tracks() {
    if !have("git", "--version") {
        return;
    }
    let w = World::new();
    w.init_hooks(&["10-rust-targets"]);
    rust_project(&w.dev(), "tracked", 1 << 20);
    git(&w.dev().join("tracked"), &["init", "-q"]);
    git(
        &w.dev().join("tracked"),
        &["add", "-f", "target/debug/a.bin"],
    );
    rust_project(&w.dev(), "free", 1 << 20);
    age_tree(&w.home());

    w.hook_with_disky("10-rust-targets", true)
        .assert_freed(1 << 20);
    assert!(w.dev().join("tracked/target/debug/a.bin").exists());
    assert!(!w.dev().join("free/target").exists());
}

#[test]
fn rust_hook_respects_diskyignore_in_home_and_beside_the_project() {
    let w = World::new();
    w.init_hooks(&["10-rust-targets"]);
    for name in ["by-home", "by-folder", "plain"] {
        rust_project(&w.dev(), name, 1 << 20);
    }
    fs::write(w.home().join(".diskyignore"), "by-home\n").unwrap();
    fs::write(w.dev().join(".diskyignore"), "by-folder\n").unwrap();
    age_tree(&w.home());

    let run = w.hook_with_disky("10-rust-targets", true);
    run.assert_freed(1 << 20);
    assert!(w.dev().join("by-home/target").exists());
    assert!(w.dev().join("by-folder/target").exists());
    assert!(!w.dev().join("plain/target").exists());
}

#[test]
fn rust_hook_does_not_follow_a_link_to_a_target_elsewhere() {
    let w = World::new();
    w.init_hooks(&["10-rust-targets"]);
    let elsewhere = w.root.join("elsewhere");
    rust_project(&elsewhere, "p", 1 << 20);
    fs::create_dir_all(w.dev().join("linked")).unwrap();
    put(&w.dev(), "linked/Cargo.toml", 8);
    symlink(elsewhere.join("p/target"), w.dev().join("linked/target")).unwrap();
    // The project itself behind a link.
    symlink(elsewhere.join("p"), w.dev().join("alias")).unwrap();
    age_tree(&w.home());
    age_tree(&elsewhere);

    let run = w.hook_with_disky("10-rust-targets", true);
    run.assert_nothing_freed();
    assert!(elsewhere.join("p/target/debug/a.bin").exists());
}

/// What the hooks hand over is what cleanup keeps for a link through another
/// volume: only possible to build where a second volume is at hand.
#[test]
fn a_path_behind_a_link_to_another_volume_is_kept_by_a_hook() {
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        common::skip("a second volume (/dev/shm) for the link-to-another-volume trap");
        return;
    }
    let w = World::new();
    if fs::metadata(shm).unwrap().dev() == fs::metadata(&w.root).unwrap().dev() {
        common::skip("a second volume: /dev/shm is on the same volume as the temp folder");
        return;
    }
    let outside = shm.join(format!("disky-starters-{}", std::process::id()));
    let _ = fs::remove_dir_all(&outside);
    put(&outside, "install/cache/pkg.bin", 1 << 20);
    symlink(&outside, w.home().join(".bun")).unwrap();
    w.init_hooks(&["50-caches"]);

    let run = w.hook_with_disky("50-caches", true);
    let left = outside.join("install/cache/pkg.bin").exists();
    let cleanup = w
        .disky()
        .args([
            "cleanup",
            "--tool-cache",
            "bun",
            "--format",
            "json",
            "--path",
        ])
        .arg(w.home().join(".bun/install/cache"))
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&outside);
    assert!(left, "a cache reached through a link to another volume");
    run.assert_nothing_freed();
    let v: Value = serde_json::from_slice(&cleanup.stdout).unwrap();
    assert_eq!(v["kept"][0]["reason"], "link_to_other_volume", "{v}");
}

// ───────────────────────────────── 20-deps ──────────────────────────────────

#[test]
fn deps_hook_frees_idle_projects_with_evidence_and_spares_the_rest() {
    if !has_lsof() {
        return;
    }
    let w = World::new();
    w.init_hooks(&["20-deps"]);
    let dev = w.dev();
    npm_project(&dev, "old", 3 << 20);
    npm_project(&dev, "new", 3 << 20);
    // A pnpm-style folder: no marker npm leaves, kept by cleanup.
    put(&dev, "pnpm-proj/package.json", 8);
    put(&dev, "pnpm-proj/pnpm-lock.yaml", 8);
    put(&dev, "pnpm-proj/node_modules/.pnpm/x/i.js", 1 << 20);
    age_tree(&w.home());
    fs::write(dev.join("new/src/a.ts"), b"edited just now").unwrap();

    let dry = w.hook_with_disky("20-deps", false);
    dry.assert_freed(3 << 20);
    assert!(dev.join("old/node_modules").exists());

    let run = w.hook_with_disky("20-deps", true);
    run.assert_freed(3 << 20);
    assert!(!dev.join("old/node_modules").exists());
    assert!(dev.join("new/node_modules").exists(), "edited recently");
    assert!(dev.join("pnpm-proj/node_modules").exists(), "no evidence");
}

#[test]
fn deps_hook_spares_a_node_modules_with_an_open_file_and_a_project_with_a_process_in_it() {
    if !has_lsof() {
        return;
    }
    let w = World::new();
    w.init_hooks(&["20-deps"]);
    npm_project(&w.dev(), "open", 3 << 20);
    age_tree(&w.home());
    let holder = hold_open(&w.dev().join("open/node_modules/x/i.js"));
    let busy = w.hook_with_disky("20-deps", true);
    stop(holder);
    assert_eq!(busy.code, 75, "{}", busy.stderr);
    assert!(busy.stderr.starts_with("in_use "), "{}", busy.stderr);
    assert!(w.dev().join("open/node_modules").exists());

    let daemon = run_in(&w.dev().join("open/src"));
    let busy = w.hook_with_disky("20-deps", true);
    stop(daemon);
    busy.assert_nothing_freed();
    assert!(w.dev().join("open/node_modules").exists());

    w.hook_with_disky("20-deps", true).assert_freed(3 << 20);
    assert!(!w.dev().join("open/node_modules").exists());
}

#[test]
fn deps_hook_counts_an_edit_deep_in_the_project_as_activity() {
    if !has_lsof() {
        return;
    }
    let w = World::new();
    w.init_hooks(&["20-deps"]);
    npm_project(&w.dev(), "deep", 3 << 20);
    age_tree(&w.home());
    w.hook_with_disky("20-deps", false).assert_freed(3 << 20);
    fs::write(w.dev().join("deep/src/a.ts"), b"edited just now").unwrap();
    w.hook_with_disky("20-deps", true).assert_nothing_freed();
    assert!(w.dev().join("deep/node_modules").exists());
}

#[test]
fn deps_hook_respects_diskyignore() {
    if !has_lsof() {
        return;
    }
    let w = World::new();
    w.init_hooks(&["20-deps"]);
    npm_project(&w.dev(), "keep-me", 1 << 20);
    npm_project(&w.dev(), "go", 1 << 20);
    fs::write(w.home().join(".diskyignore"), "keep-me\n").unwrap();
    age_tree(&w.home());
    w.hook_with_disky("20-deps", true).assert_freed(1 << 20);
    assert!(w.dev().join("keep-me/node_modules").exists());
    assert!(!w.dev().join("go/node_modules").exists());
}

// ───────────────────────────────── 30-pnpm ──────────────────────────────────

/// The 30-pnpm hook looks for a running pnpm in the whole process list, so the
/// tests that run it (or start a fake pnpm) go one at a time.
static PNPM: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn one_pnpm_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    PNPM.lock().unwrap_or_else(|e| e.into_inner())
}

/// A `pgrep -f` that only sees processes whose command line mentions this
/// test's folder (the pattern is applied to `ps` output). The hook asks the whole machine whether pnpm runs, and on a
/// shared machine somebody else's pnpm would decide the test.
fn pgrep_of_this_world_only(w: &World) {
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = -f ]; then\n  ps -axo command= | grep -E -- \"$2\" | grep -q '{}'\n  exit $?\nfi\nexec /usr/bin/pgrep \"$@\"\n",
        w.root.display()
    );
    let p = w.root.join("bin/pgrep");
    fs::write(&p, script).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A stand-in `pnpm`. Like the real one it is a script, so a running one shows
/// up as `sh …/pnpm hold`. `store prune` removes `pkg.tgz` (half of the store)
/// and leaves a marker.
fn fake_pnpm(w: &World) -> (PathBuf, PathBuf) {
    let store = w.home().join(".pnpm-store/v3");
    put(&store, "keep.tgz", 1 << 20);
    put(&store, "pkg.tgz", 1 << 20);
    fs::write(store.join(".disky-fake"), "").unwrap();
    pgrep_of_this_world_only(w);
    let marker = w.root.join("pruned");
    let script = format!(
        "#!/bin/sh\ncase \"$1 $2\" in\n  \"store path\") echo {store} ;;\n  \"store prune\") touch {marker}; rm {store}/pkg.tgz ;;\n  \"hold \") sleep 30 ;;\nesac\n",
        store = store.display(),
        marker = marker.display()
    );
    let p = w.root.join("bin/pnpm");
    fs::write(&p, script).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    age_tree(&store);
    (store, marker)
}

impl World {
    fn tool_hook(&self, name: &str, apply: bool, bin: Option<&Path>) -> HookRun {
        let mut c = self.command(self.conf().join("hooks").join(name));
        self.with_path(&mut c);
        c.env("DISKY_APPLY", if apply { "1" } else { "0" });
        if let Some(bin) = bin {
            c.env("DISKY_BIN", bin);
        }
        HookRun::of(c.output().unwrap())
    }
}

#[test]
fn pnpm_hook_prunes_only_when_disky_allows_and_reports_what_went() {
    let _one = one_pnpm_at_a_time();
    let w = World::new();
    w.init_hooks(&["30-pnpm"]);
    let (store, marker) = fake_pnpm(&w);

    let dry = w.tool_hook("30-pnpm", false, Some(&disky_bin()));
    assert_eq!(dry.code, 0, "{}", dry.stderr);
    assert!(!marker.exists(), "a dry run does not prune");

    // A process with a store file open: skipped, tool in use.
    let holder = hold_open(&store.join("keep.tgz"));
    let busy = w.tool_hook("30-pnpm", true, Some(&disky_bin()));
    stop(holder);
    assert_eq!(busy.code, 75, "{}", busy.stderr);
    assert!(busy.stderr.starts_with("in_use "), "{}", busy.stderr);
    assert!(!marker.exists(), "must not prune while the store is in use");

    let run = w.tool_hook("30-pnpm", true, Some(&disky_bin()));
    run.assert_freed(1 << 20);
    assert!(marker.exists());
    assert!(store.join("keep.tgz").exists());
}

#[test]
fn pnpm_hook_skips_while_a_pnpm_script_runs() {
    let _one = one_pnpm_at_a_time();
    if !have("pgrep", "--version") {
        return;
    }
    use std::os::unix::process::CommandExt;
    let w = World::new();
    w.init_hooks(&["30-pnpm"]);
    let (_, marker) = fake_pnpm(&w);
    // A pnpm install in flight: a process named `sh`, command line `…/pnpm hold`.
    let running = Command::new("sh")
        .arg(w.root.join("bin/pnpm"))
        .arg("hold")
        .process_group(0)
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(400));
    let busy = w.tool_hook("30-pnpm", true, Some(&disky_bin()));
    // SAFETY: stops the group this test made.
    unsafe { libc::kill(-(running.id() as i32), libc::SIGKILL) };
    stop(running);
    assert_eq!(busy.code, 75, "{}", busy.stderr);
    assert!(busy.stderr.contains("pnpm is running"), "{}", busy.stderr);
    assert!(!marker.exists());
}

#[test]
fn pnpm_hook_respects_diskyignore_and_a_link_as_the_store() {
    let _one = one_pnpm_at_a_time();
    let w = World::new();
    w.init_hooks(&["30-pnpm"]);
    let (_, marker) = fake_pnpm(&w);
    fs::write(w.home().join(".diskyignore"), ".pnpm-store\n").unwrap();
    let run = w.tool_hook("30-pnpm", true, Some(&disky_bin()));
    run.assert_nothing_freed();
    assert!(!marker.exists(), "an ignored store is not pruned");
    fs::remove_file(w.home().join(".diskyignore")).unwrap();

    // The store path itself is a link: kept, like cleanup keeps a link.
    let real = w.root.join("real-pnpm-store");
    fs::rename(w.home().join(".pnpm-store/v3"), &real).unwrap();
    symlink(&real, w.home().join(".pnpm-store/v3")).unwrap();
    let run = w.tool_hook("30-pnpm", true, Some(&disky_bin()));
    run.assert_nothing_freed();
    assert!(!marker.exists());
}

// ─────────────────────────────────── 40-uv ──────────────────────────────────

/// uv's cache as uv makes it, plus `orphan` bytes nothing uses.
fn uv_cache(w: &World, orphan: usize) -> PathBuf {
    let cache = w.home().join(".cache/uv");
    fs::create_dir_all(&cache).unwrap();
    fs::write(
        cache.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55",
    )
    .unwrap();
    fs::write(cache.join(".lock"), "").unwrap();
    put(&cache, "archive-v0/orphan/y.bin", orphan);
    age_tree(&cache);
    cache
}

#[test]
fn uv_hook_prunes_unused_entries_and_reports_what_went() {
    if !have("uv", "--version") {
        return;
    }
    let w = World::new();
    w.init_hooks(&["40-uv"]);
    let cache = uv_cache(&w, 1 << 20);

    let dry = w.tool_hook("40-uv", false, Some(&disky_bin()));
    assert_eq!(dry.code, 0, "{}", dry.stderr);
    assert!(cache.join("archive-v0/orphan/y.bin").exists());

    let run = w.tool_hook("40-uv", true, Some(&disky_bin()));
    run.assert_freed(1 << 20);
    assert!(!cache.join("archive-v0/orphan/y.bin").exists());
    assert!(cache.join("CACHEDIR.TAG").exists(), "prune, not clean");
}

#[test]
fn uv_hook_skips_while_any_process_uses_anything_in_the_cache() {
    if !have("uv", "--version") {
        return;
    }
    let w = World::new();
    w.init_hooks(&["40-uv"]);
    let cache = uv_cache(&w, 1 << 20);
    let orphan = cache.join("archive-v0/orphan/y.bin");

    // A file of the cache open (a python importing from an environment linked to it).
    let holder = hold_open(&orphan);
    let busy = w.tool_hook("40-uv", true, Some(&disky_bin()));
    stop(holder);
    assert_eq!(busy.code, 75, "{}", busy.stderr);
    assert!(busy.stderr.starts_with("in_use "), "{}", busy.stderr);
    assert!(orphan.exists());

    // A process whose working directory is inside it.
    let sitter = run_in(&cache.join("archive-v0"));
    let busy = w.tool_hook("40-uv", true, Some(&disky_bin()));
    stop(sitter);
    assert_eq!(busy.code, 75, "{}", busy.stderr);
    assert!(orphan.exists());
}

#[test]
fn uv_hook_respects_diskyignore() {
    if !have("uv", "--version") {
        return;
    }
    let w = World::new();
    w.init_hooks(&["40-uv"]);
    let cache = uv_cache(&w, 1 << 20);
    let orphan = cache.join("archive-v0/orphan/y.bin");

    fs::write(w.home().join(".diskyignore"), "uv\n").unwrap();
    w.tool_hook("40-uv", true, Some(&disky_bin()))
        .assert_nothing_freed();
    assert!(orphan.exists(), "an ignored cache is not pruned");
    fs::remove_file(w.home().join(".diskyignore")).unwrap();
}

// ──────────────────────────── --tool-cache evidence ─────────────────────────

/// `disky cleanup --path … --tool-cache TOOL [--apply] --format json`.
fn tool_cache(w: &World, tool: &str, apply: bool, paths: &[&Path]) -> (i32, Value, String) {
    let mut c = w.disky();
    c.args(["cleanup", "--tool-cache", tool, "--format", "json"]);
    if apply {
        c.arg("--apply");
    }
    for p in paths {
        c.arg("--path").arg(p);
    }
    let out = c.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let v = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.code().unwrap(), v, stderr)
}

fn kept_reasons(v: &Value) -> Vec<(String, String)> {
    v["kept"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| {
            (
                k["path"].as_str().unwrap().to_string(),
                k["reason"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// HOME is `…/ubuntu` (it contains `bun`) with things a name in the path used
/// to make deletable.
fn ubuntu_world() -> World {
    let w = World::with_home_named("ubuntu");
    let home = w.home();
    put(&home, "Documents/t.txt", 100_000);
    put(&home, "Developer/pnpm-notes/a.md", 1000);
    put(&home, "Developer/sccache-fork/src/lib.rs", 1000);
    put(&home, "Developer/bun-notes/a.md", 1000);
    put(&home, ".bun/install/cache/pkg/x.tgz", 1 << 20);
    put(&home, ".bun/other/keep.txt", 100);
    put(&home, ".cache/sccache/a/obj.o", 1 << 20);
    put(&home, ".cache/other/keep.txt", 100);
    age_tree(&home);
    w
}

#[test]
fn bun_and_sccache_cache_must_be_the_exact_default_folder_not_a_name_in_the_path() {
    let w = ubuntu_world();
    let home = w.home();
    let not_the_cache: Vec<PathBuf> = vec![
        home.join("Documents"),
        home.join("Developer/pnpm-notes"),
        home.join("Developer/sccache-fork"),
        home.join("Developer/bun-notes"),
        home.clone(),
        w.root.clone(),
        home.join(".bun"),
        home.join(".bun/install"),
        home.join(".bun/other"),
        home.join(".cache"),
        home.join(".cache/other"),
        PathBuf::from("/"),
    ];
    let refs: Vec<&Path> = not_the_cache.iter().map(|p| p.as_path()).collect();
    for tool in ["bun", "sccache"] {
        for apply in [false, true] {
            let (code, v, stderr) = tool_cache(&w, tool, apply, &refs);
            assert_eq!(code, 0, "{tool} apply={apply}: {stderr}");
            assert!(
                v["records"].as_array().unwrap().is_empty(),
                "{tool} apply={apply}: {v}"
            );
            let kept = kept_reasons(&v);
            assert_eq!(kept.len(), refs.len(), "{tool}: {v}");
            // Every one is kept: for `unknown_origin`, or for a reason that
            // comes first (a link, a path that is not a folder to remove).
            for (path, reason) in kept {
                assert!(!reason.is_empty(), "{path}");
                if path.contains("Documents") || path.contains("-notes") || path.ends_with("-fork")
                {
                    assert_eq!(reason, "unknown_origin", "{tool} {path}");
                }
            }
        }
    }
    for p in &not_the_cache {
        assert!(p.exists(), "{} was removed", p.display());
    }
    assert!(home.join("Documents/t.txt").exists());
    assert!(home.join(".bun/install/cache/pkg/x.tgz").exists());
    assert!(home.join(".cache/sccache/a/obj.o").exists());
    // Each tool's own default is what is accepted, and the detail says why.
    for (tool, dir, other) in [
        ("bun", ".bun/install/cache", ".cache/sccache"),
        ("sccache", ".cache/sccache", ".bun/install/cache"),
    ] {
        let (_, v, _) = tool_cache(&w, tool, false, &[&home.join(dir), &home.join(other)]);
        let records = v["records"].as_array().unwrap();
        assert_eq!(records.len(), 1, "{tool}: {v}");
        assert_eq!(records[0]["path"], home.join(dir).to_str().unwrap());
        let evidence = records[0]["evidence"].as_str().unwrap();
        assert!(evidence.contains("default cache folder"), "{evidence}");
        assert!(!evidence.contains("names"), "{evidence}");
        assert_eq!(kept_reasons(&v)[0].1, "unknown_origin", "{v}");
    }
}

#[test]
fn a_link_at_the_bun_default_place_to_another_folder_is_kept() {
    let w = ubuntu_world();
    let home = w.home();
    fs::remove_dir_all(home.join(".bun")).unwrap();
    // The cache itself is a link to Documents.
    fs::create_dir_all(home.join(".bun/install")).unwrap();
    symlink(home.join("Documents"), home.join(".bun/install/cache")).unwrap();
    // …and a second layout: .bun is a link to a folder on the same volume.
    let w2 = ubuntu_world();
    let home2 = w2.home();
    fs::remove_dir_all(home2.join(".bun")).unwrap();
    put(&home2, "Documents/install/cache/t.txt", 1000);
    symlink(home2.join("Documents"), home2.join(".bun")).unwrap();

    for (w, home) in [(&w, &home), (&w2, &home2)] {
        let path = home.join(".bun/install/cache");
        for apply in [false, true] {
            let (code, v, stderr) = tool_cache(w, "bun", apply, &[&path]);
            assert_eq!(code, 0, "{stderr}");
            assert!(v["records"].as_array().unwrap().is_empty(), "{v}");
            assert_eq!(kept_reasons(&v).len(), 1, "{v}");
            assert!(home.join("Documents/t.txt").exists());
        }
    }
    assert!(home2.join("Documents/install/cache/t.txt").exists());
    // Through the hook, too.
    for w in [&w, &w2] {
        w.init_hooks(&["50-caches"]);
        let run = w.hook_with_disky("50-caches", true);
        assert_eq!(run.code, 0, "{}", run.stderr);
        assert!(w.home().join("Documents/t.txt").exists());
        assert!(w.home().join("Documents").exists());
    }
}

#[test]
fn uv_and_pnpm_caches_are_never_removed_by_disky() {
    let w = ubuntu_world();
    let home = w.home();
    // A cargo target handed over as uv's cache, a folder of the person's.
    rust_project(&home.join("Developer"), "app", 1 << 20);
    age_tree(&home);
    let target = home.join("Developer/app/target");
    let docs = home.join("Documents");
    for tool in ["uv", "pnpm"] {
        for folder in [&target, &docs, &home] {
            let (code, v, stderr) = tool_cache(&w, tool, true, &[folder]);
            assert_eq!(code, 2, "{tool} {}: {v}", folder.display());
            assert!(
                stderr.contains("removes its own cache") && stderr.contains("--apply"),
                "{stderr}"
            );
            assert!(folder.exists() && target.join("debug/a.bin").exists());
            assert!(docs.join("t.txt").exists());
        }
        // Without --apply: a measurement that says so, and says what it is
        // worth.
        let (code, v, _) = tool_cache(&w, tool, false, &[&docs]);
        assert_eq!(code, 0);
        assert_eq!(v["measure_only"], tool);
        assert_eq!(v["applied"], false);
        let evidence = v["records"][0]["evidence"].as_str().unwrap();
        assert!(evidence.starts_with("no evidence"), "{evidence}");
        assert!(evidence.contains("never removes it"), "{evidence}");
        assert!(!evidence.contains("CACHEDIR"), "{evidence}");
        let text = w
            .disky()
            .args([
                "cleanup",
                "--tool-cache",
                tool,
                "--format",
                "text",
                "--path",
            ])
            .arg(&docs)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&text.stdout);
        assert!(text.contains("measured only"), "{text}");
        assert!(!text.contains("re-run with --apply to delete"), "{text}");
        assert!(!text.contains("puts it back"), "{text}");
    }
    // Another run kind does not get the --apply refusal.
    let (code, _, _) = tool_cache(&w, "bun", true, &[&docs]);
    assert_eq!(code, 0);
}

// ───────────────────────────────── 50-caches ────────────────────────────────

#[test]
fn caches_hook_frees_sccache_and_bun_and_never_touches_a_browser() {
    let w = World::new();
    w.init_hooks(&["50-caches"]);
    let home = w.home();
    put(&home, "Library/Caches/Mozilla.sccache/a/obj.o", 1 << 20);
    put(&home, ".bun/install/cache/pkg/x.tgz", 2 << 20);
    put(
        &home,
        "Library/Caches/Google/Chrome/Default/Cache/data_0",
        1 << 20,
    );
    put(&home, "Library/Caches/GoogleUpdater/u.bin", 1 << 20);
    put(&home, ".cache/google-chrome/Default/Cache/data_0", 1 << 20);
    age_tree(&home);

    let dry = w.hook_with_disky("50-caches", false);
    dry.assert_freed(3 << 20);
    assert!(home.join(".bun/install/cache/pkg/x.tgz").exists());

    let run = w.hook_with_disky("50-caches", true);
    run.assert_freed(3 << 20);
    assert!(!home.join(".bun/install/cache").exists());
    assert!(!home.join("Library/Caches/Mozilla.sccache").exists());
    for browser in [
        "Library/Caches/Google/Chrome/Default/Cache/data_0",
        "Library/Caches/GoogleUpdater/u.bin",
        ".cache/google-chrome/Default/Cache/data_0",
    ] {
        assert!(home.join(browser).exists(), "{browser}");
    }
}

#[test]
fn caches_hook_skips_a_cache_in_use_and_respects_diskyignore_and_links() {
    let w = World::new();
    w.init_hooks(&["50-caches"]);
    let home = w.home();
    put(&home, ".bun/install/cache/pkg/x.tgz", 2 << 20);
    put(&home, "Library/Caches/Mozilla.sccache/a/obj.o", 1 << 20);
    age_tree(&home);

    // A process with a file open in the bun cache.
    let holder = hold_open(&home.join(".bun/install/cache/pkg/x.tgz"));
    let run = w.hook_with_disky("50-caches", true);
    stop(holder);
    run.assert_freed(1 << 20);
    assert!(home.join(".bun/install/cache/pkg/x.tgz").exists());
    assert!(!home.join("Library/Caches/Mozilla.sccache").exists());

    // Only the busy one is left: the hook says it skipped for use.
    let holder = hold_open(&home.join(".bun/install/cache/pkg/x.tgz"));
    let busy = w.hook_with_disky("50-caches", true);
    stop(holder);
    assert_eq!(busy.code, 75, "{}", busy.stderr);

    // .diskyignore.
    fs::write(home.join(".diskyignore"), ".bun\n").unwrap();
    w.hook_with_disky("50-caches", true).assert_nothing_freed();
    assert!(home.join(".bun/install/cache/pkg/x.tgz").exists());
    fs::remove_file(home.join(".diskyignore")).unwrap();

    // The cache folder is a link: kept.
    let real = w.root.join("real-bun-cache");
    fs::rename(home.join(".bun/install/cache"), &real).unwrap();
    symlink(&real, home.join(".bun/install/cache")).unwrap();
    w.hook_with_disky("50-caches", true).assert_nothing_freed();
    assert!(real.join("pkg/x.tgz").exists());
}

// ─────────────────────── no DISKY_BIN, an old starter ───────────────────────

#[test]
fn every_starter_deletes_nothing_without_a_working_disky_bin() {
    let _one = one_pnpm_at_a_time();
    let w = World::new();
    w.init_hooks(&STARTERS);
    // Everything each hook could delete, and fake tools for the ones that
    // only act when the tool is there.
    rust_project(&w.dev(), "r", 1 << 20);
    npm_project(&w.dev(), "n", 1 << 20);
    put(&w.home(), ".bun/install/cache/pkg/x.tgz", 1 << 20);
    put(&w.home(), "Library/Caches/Mozilla.sccache/a/obj.o", 1 << 20);
    let (store, pnpm_marker) = fake_pnpm(&w);
    let uv_marker = w.root.join("uv-ran");
    let uv_dir = uv_cache(&w, 1 << 20);
    let uv = format!(
        "#!/bin/sh\ncase \"$1 $2\" in\n  \"cache dir\") echo {} ;;\n  *) touch {} ;;\nesac\n",
        uv_dir.display(),
        uv_marker.display()
    );
    fs::write(w.root.join("bin/uv"), uv).unwrap();
    fs::set_permissions(w.root.join("bin/uv"), fs::Permissions::from_mode(0o755)).unwrap();
    age_tree(&w.home());

    let missing = w.root.join("no-such-disky");
    let not_executable = w.root.join("conf/config.toml");
    fs::write(&not_executable, "").unwrap();
    let failing = w.root.join("bin/failing-disky");
    fs::write(&failing, "#!/bin/sh\necho 'error: boom' >&2\nexit 3\n").unwrap();
    fs::set_permissions(&failing, fs::Permissions::from_mode(0o755)).unwrap();

    for bin in [None, Some(missing), Some(not_executable), Some(failing)] {
        for name in STARTERS {
            let r = w.tool_hook(name, true, bin.as_deref());
            assert_eq!(r.code, 1, "{name} with {bin:?}: {r:?}", r = r.stderr);
            assert!(
                r.stderr.contains("DISKY_BIN") || r.stderr.contains("disky cleanup failed"),
                "{name}: {}",
                r.stderr
            );
        }
    }
    assert!(w.dev().join("r/target/debug/a.bin").exists());
    assert!(w.dev().join("n/node_modules/x/i.js").exists());
    assert!(w.home().join(".bun/install/cache/pkg/x.tgz").exists());
    assert!(w
        .home()
        .join("Library/Caches/Mozilla.sccache/a/obj.o")
        .exists());
    assert!(store.join("pkg.tgz").exists() && !pnpm_marker.exists());
    assert!(uv_dir.join("archive-v0/orphan/y.bin").exists() && !uv_marker.exists());
}

#[test]
fn a_failing_hook_is_reported_by_the_guard_as_failed() {
    let w = World::new();
    w.init_hooks(&["10-rust-targets"]);
    rust_project(&w.dev(), "r", 1 << 20);
    age_tree(&w.home());
    // The guard runs hooks with its own binary; make that unusable by a PATH
    // trick is not possible, so check what it reports for a hook that fails
    // the way a missing DISKY_BIN does.
    fs::write(
        w.conf().join("hooks/10-rust-targets"),
        "#!/bin/sh\necho 'DISKY_BIN does not name the disky that runs the guard; nothing was deleted' >&2\nexit 1\n",
    )
    .unwrap();
    let (_, v) = w.guard_run(true);
    assert_eq!(v["records"][0]["status"], "failed", "{v}");
    assert!(v["records"][0]["detail"]
        .as_str()
        .unwrap()
        .contains("DISKY_BIN"));
    assert!(w.dev().join("r/target/debug/a.bin").exists());
}

#[test]
fn an_unedited_old_starter_is_refused_with_apply_and_in_a_dry_run_and_an_edited_one_runs() {
    let w = World::new();
    w.init_hooks(&[]);
    let hooks = w.conf().join("hooks");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/old-starters");
    // The 7-day rust hook of the first release deleted by name and age.
    rust_project(&w.dev(), "idle", 1 << 20);
    age_tree(&w.home());
    let old = hooks.join("10-rust-targets");
    fs::copy(fixtures.join("0456f0d-10-rust-targets"), &old).unwrap();
    fs::set_permissions(&old, fs::Permissions::from_mode(0o755)).unwrap();

    let list = w
        .disky()
        .args(["guard", "hooks", "--format", "json"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(v["records"][0]["status"], "old-starter", "{v}");
    let detail = v["records"][0]["detail"].as_str().unwrap();
    assert!(detail.contains("disky guard hooks init"), "{detail}");
    assert!(detail.contains("10-rust-targets"), "{detail}");

    for apply in [false, true] {
        let (code, run) = w.guard_run(apply);
        if apply {
            assert_eq!(code, 7, "nothing freed: still low");
        }
        assert_eq!(run["records"][0]["status"], "refused", "{run}");
        assert!(
            w.dev().join("idle/target/debug/a.bin").exists(),
            "apply={apply}: an old starter must not run"
        );
    }

    // `hooks init` keeps the file, and says it is old.
    let init = w
        .disky()
        .args(["guard", "hooks", "init", "--format", "json"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&init.stdout).unwrap();
    let rec = v["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["hook"] == "10-rust-targets")
        .unwrap();
    assert_eq!(rec["created"], false);
    assert_eq!(rec["old_starter"], true);
    assert!(
        fs::read(&old).unwrap() == fs::read(fixtures.join("0456f0d-10-rust-targets")).unwrap(),
        "disky never rewrites a hook"
    );

    // One line added and it is the person's own: it runs.
    let mut mine = fs::OpenOptions::new().append(true).open(&old).unwrap();
    mine.write_all(b"# mine\n").unwrap();
    drop(mine);
    let (_, run) = w.guard_run(true);
    assert_ne!(run["records"][0]["status"], "refused", "{run}");
    assert!(
        !w.dev().join("idle/target").exists(),
        "an edited hook is the person's own and runs (here it is the old rm -rf)"
    );
}

// ──────────────────── guard never deletes what cleanup keeps ───────────────────

#[test]
fn guard_apply_deletes_nothing_that_cleanup_keeps() {
    if !has_lsof() || !have("git", "--version") {
        return;
    }
    let w = World::new();
    w.init_hooks(&["10-rust-targets", "20-deps"]);
    let dev = w.dev();
    // Folders cleanup frees…
    rust_project(&dev, "r-ok", 1 << 20);
    npm_project(&dev, "n-ok", 1 << 20);
    // …and every kind it keeps.
    put(&dev, "r-noevidence/Cargo.toml", 8);
    put(&dev, "r-noevidence/target/notes.txt", 1 << 20);
    rust_project(&dev, "r-ignored", 1 << 20);
    rust_project(&dev, "r-tracked", 1 << 20);
    rust_project(&dev, "r-open", 1 << 20);
    rust_project(&dev, "r-nested-repo", 1 << 20);
    npm_project(&dev, "n-ignored", 1 << 20);
    npm_project(&dev, "n-open", 1 << 20);
    put(&dev, "n-pnpm/package.json", 8);
    put(&dev, "n-pnpm/node_modules/.pnpm/x/i.js", 1 << 20);
    let elsewhere = w.root.join("elsewhere");
    npm_project(&elsewhere, "linked", 1 << 20);
    symlink(elsewhere.join("linked"), dev.join("n-linked")).unwrap();
    fs::write(w.home().join(".diskyignore"), "r-ignored\nn-ignored\n").unwrap();
    git(&dev.join("r-tracked"), &["init", "-q"]);
    git(&dev.join("r-tracked"), &["add", "-f", "target/debug/a.bin"]);
    git(&dev.join("r-nested-repo/target/debug"), &["init", "-q"]);
    age_tree(&w.home());
    age_tree(&elsewhere);

    let holders = vec![
        hold_open(&dev.join("r-open/target/debug/a.bin")),
        hold_open(&dev.join("n-open/node_modules/x/i.js")),
    ];

    // What cleanup says about every candidate there is.
    let found = Command::new("find")
        .arg(&dev)
        .args([
            "-name",
            ".git",
            "-prune",
            "-o",
            "-type",
            "d",
            "(",
            "-name",
            "target",
            "-o",
            "-name",
            "node_modules",
            ")",
            "-print0",
            "-prune",
        ])
        .output()
        .unwrap()
        .stdout;
    let mut ask = w
        .disky()
        .args(["cleanup", "--paths-stdin0", "--format", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    ask.stdin.take().unwrap().write_all(&found).unwrap();
    let out = ask.wait_with_output().unwrap();
    let verdict: Value = serde_json::from_slice(&out.stdout).unwrap();
    let kept: Vec<PathBuf> = verdict["kept"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| PathBuf::from(k["path"].as_str().unwrap()))
        .collect();
    let freed: Vec<PathBuf> = verdict["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| PathBuf::from(r["path"].as_str().unwrap()))
        .collect();
    assert!(
        kept.len() >= 7,
        "the trap world must be kept by cleanup: {verdict}"
    );
    assert_eq!(freed.len(), 2, "{verdict}");

    let (_, run) = w.guard_run(true);
    holders.into_iter().for_each(stop);
    for path in &kept {
        assert!(path.exists(), "guard deleted {}: {run}", path.display());
    }
    for path in &freed {
        assert!(!path.exists(), "guard kept {}: {run}", path.display());
    }
    assert!(elsewhere.join("linked/node_modules/x/i.js").exists());
}
