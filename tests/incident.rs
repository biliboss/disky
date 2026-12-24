//! A real disk-full cleanup, replayed case by case through the built binary.
//!
//! A Mac with 637 MB free had to get to about 30 GB. Seven things went wrong
//! or nearly did. One test per case says what the person needed; the story test
//! runs the whole job in one home that holds all seven traps: plan, look, dry
//! run, apply, receipt, verify.
//!
//! 1. A delete followed a link to another drive without a word.
//! 2. APFS clones overstate size: a cache that looked like 16 GB gave back
//!    almost nothing.
//! 3. A cache a running process uses must stay.
//! 4. Every path says whether a tool rebuilds it or it is gone for ever; the
//!    second kind is never removed.
//! 5. "Do not clear X" holds in every mode.
//! 6. A goal ("30 GB free") gives an ordered plan: dry run first, the space
//!    each step gives, stop at the goal; out of reach says by how much.
//! 7. A copy that skipped folders by name lost files git tracks: the delete
//!    keeps tracked folders and `disky verify` catches the bad copy.
//!
//! Only the CLI is used, as a person would, inside a throwaway folder that holds
//! HOME, caches, config and snapshots (a `TempDir`: removed when the test ends,
//! also when it fails). The free space is pretended with the debug-build hook
//! `DISKY_TEST_FREE_BYTES` where a goal must be exact (the real volume has
//! hundreds of GB free).
//!
//! What a machine cannot do is skipped with a line the CI shows in the job
//! summary: a second volume (case 1 and the story: `/dev/shm` on Linux, a disk
//! image on macOS) and real APFS clones (case 2 and the story: macOS only; on Linux
//! a hard link and a sparse file stand in, and the run says so).

mod common;

use serde_json::Value;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const MIB: u64 = 1 << 20;
/// What folders, lockfiles and the like add to a file's own blocks.
const SLACK: u64 = 64 * 1024;
/// Free space the pretended volume starts with.
const FREE_NOW: u64 = 100 * MIB;

// --- the throwaway home ----------------------------------------------------------

/// HOME, work folder, caches, config, plans and receipts in one temp folder,
/// and the files that must come out of the test unchanged.
struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    protected: Vec<(PathBuf, Vec<u8>)>,
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Run {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("{e}: {:?} / {:?}", self.stdout, self.stderr))
    }

    /// Exit 0; the JSON it printed.
    fn ok(&self) -> Value {
        assert_eq!(self.code, 0, "{:?} / {:?}", self.stdout, self.stderr);
        self.json()
    }

    /// Exit `code`, a state with nothing on stderr (like exit 8 and 9); the JSON.
    fn state(&self, code: i32) -> Value {
        assert_eq!(self.code, code, "{:?} / {:?}", self.stdout, self.stderr);
        assert_eq!(self.stderr, "", "a state leaves stderr empty");
        self.json()
    }
}

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}

impl Home {
    fn new() -> Home {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in [
            "home/work",
            "home/Library",
            "xdg",
            "data",
            "config",
            "uv",
            "tmp",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        // An identity for the tests that commit; background maintenance off.
        let identity =
            "[user]\n\tname = t\n\temail = t@example.com\n[init]\n\tdefaultBranch = main\n";
        let config = format!("{identity}{}", common::GIT_QUIET_CONFIG);
        fs::write(root.join("home/.gitconfig"), config).unwrap();
        Home {
            _tmp: tmp,
            root,
            protected: Vec::new(),
        }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn work(&self) -> PathBuf {
        self.root.join("home/work")
    }

    /// `disky ARGS`; HOME, caches, config and data are inside the throwaway folder.
    /// `free` pretends the volume has that much free (debug builds only).
    fn run(&self, free: Option<u64>, args: &[&str]) -> Run {
        let mut command = Command::new(env!("CARGO_BIN_EXE_disky"));
        command
            .args(args)
            .env("HOME", self.home())
            .env("XDG_CACHE_HOME", self.root.join("xdg"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("UV_CACHE_DIR", self.root.join("uv"))
            .env("DISKY_CONFIG_PATH", self.root.join("config/config.toml"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("DISKY_FORMAT")
            .env_remove("DISKY_SNAPSHOT")
            .env_remove("DISKY_TEST_FREE_BYTES");
        if let Some(bytes) = free {
            command.env("DISKY_TEST_FREE_BYTES", bytes.to_string());
        }
        let out = command.output().unwrap();
        Run {
            code: out.status.code().expect("exit code"),
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
        }
    }

    /// A project npm made: `<work>/<name>/node_modules` with a lockfile beside it,
    /// npm's own file inside and one file of `mib` MiB. Returns `node_modules`.
    fn project(&self, name: &str, mib: u64) -> PathBuf {
        let project = self.work().join(name);
        let modules = project.join("node_modules");
        fs::create_dir_all(&modules).unwrap();
        fs::write(modules.join(".package-lock.json"), "{}").unwrap();
        fs::write(modules.join("big.bin"), vec![7u8; (mib * MIB) as usize]).unwrap();
        fs::write(project.join("package.json"), "{}").unwrap();
        fs::write(project.join("package-lock.json"), "{}").unwrap();
        modules
    }

    /// Writes a file that must still be there, unchanged, when the test ends.
    fn protect(&mut self, path: &Path, body: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        self.protected.push((path.to_path_buf(), body.to_vec()));
    }

    fn assert_protected_files_are_byte_identical(&self) {
        assert!(!self.protected.is_empty());
        for (path, body) in &self.protected {
            let now = fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(now == *body, "{} changed", path.display());
        }
    }

    /// `disky scan WHAT` into `<root>/snap.db`.
    fn scan(&self, what: &Path) -> PathBuf {
        let db = self.root.join("snap.db");
        let out = self.run(None, &["scan", s(what), "--db", s(&db)]);
        assert_eq!(out.code, 0, "scan: {}", out.stderr);
        db
    }

    /// `disky cleanup --snapshot DB --format json EXTRA`.
    fn cleanup(&self, db: &Path, extra: &[&str]) -> Run {
        let mut args = vec!["cleanup", "--format", "json", "--snapshot", s(db)];
        args.extend_from_slice(extra);
        self.run(None, &args)
    }

    /// `disky plan --free WANTED --format json ARGS`; the volume has `free` free.
    fn plan(&self, free: u64, wanted: &str, args: &[&str]) -> Run {
        let mut all = vec!["plan", "--format", "json", "--free", wanted];
        all.extend_from_slice(args);
        self.run(Some(free), &all)
    }

    fn git(&self, cwd: &Path, args: &[&str]) {
        let out = common::git_command()
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.home())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A repository in `dir` with `tracked` (relative paths) committed.
    fn commit(&self, dir: &Path, tracked: &[&str]) {
        self.git(dir, &["init", "-q"]);
        let mut add = vec!["add", "--"];
        add.extend_from_slice(tracked);
        self.git(dir, &add);
        self.git(dir, &["commit", "-q", "-m", "first"]);
    }
}

// --- reading the JSON ------------------------------------------------------------

fn entries<'a>(report: &'a Value, key: &str) -> &'a Vec<Value> {
    report[key]
        .as_array()
        .unwrap_or_else(|| panic!("no `{key}` list in {report}"))
}

/// The entry of `key` (`records`, `kept`, `steps`, `left_out`) for `path`.
fn entry<'a>(report: &'a Value, key: &str, path: &Path) -> &'a Value {
    let found = entries(report, key).iter().find(|e| e["path"] == s(path));
    found.unwrap_or_else(|| panic!("{} is not in `{key}`: {report:#}", path.display()))
}

/// The `path` of every entry of `key` (or the strings of `removed`), in order.
fn paths(report: &Value, key: &str) -> Vec<String> {
    let text = |e: &Value| e.as_str().or(e["path"].as_str()).unwrap().to_string();
    entries(report, key).iter().map(text).collect()
}

fn strings(list: &[&Path]) -> Vec<String> {
    list.iter().map(|p| s(p).to_string()).collect()
}

fn numbers(report: &Value, key: &str, field: &str) -> Vec<u64> {
    let number = |e: &Value| e[field].as_u64().unwrap();
    entries(report, key).iter().map(number).collect()
}

fn assert_kept(report: &Value, folder: &Path, reason: &str) {
    assert_eq!(
        entry(report, "kept", folder)["reason"],
        reason,
        "{}",
        folder.display()
    );
}

fn assert_between(what: &str, got: u64, low: u64, high: u64) {
    assert!(
        (low..=high).contains(&got),
        "{what}: {got} is not in {low}..={high}"
    );
}

// --- what the cases need from the machine ------------------------------------------

/// A second volume to put a folder on: `/dev/shm` on Linux, a small mounted disk
/// image on macOS. `None` after saying why (in CI it fails instead: a green run
/// there means the test ran).
struct OtherVolume {
    /// A folder on the other volume (canonical).
    path: PathBuf,
    /// The mount point disky reports as `volume`.
    mount: PathBuf,
    detach: bool,
    _scratch: tempfile::TempDir,
}

impl OtherVolume {
    fn attach(home: &Home) -> Option<OtherVolume> {
        let volume = if cfg!(target_os = "macos") {
            Self::disk_image()
        } else {
            Self::dev_shm(home)
        };
        if volume.is_none() && common::in_ci() {
            panic!("CI: no second volume; the test cannot run");
        }
        volume
    }

    fn dev_shm(home: &Home) -> Option<OtherVolume> {
        let shm = Path::new("/dev/shm");
        let scratch = shm
            .is_dir()
            .then(|| tempfile::tempdir_in(shm).ok())
            .flatten();
        let device = |p: &Path| fs::metadata(p).unwrap().dev();
        match scratch.filter(|d| device(d.path()) != device(&home.root)) {
            Some(scratch) => Some(OtherVolume {
                path: fs::canonicalize(scratch.path()).unwrap(),
                mount: shm.to_path_buf(),
                detach: false,
                _scratch: scratch,
            }),
            None => {
                common::skip(
                    "no second volume: /dev/shm is missing or on the temp folder's device",
                );
                None
            }
        }
    }

    fn disk_image() -> Option<OtherVolume> {
        let scratch = tempfile::tempdir().unwrap();
        let (image, mount) = (scratch.path().join("other.dmg"), scratch.path().join("mnt"));
        fs::create_dir(&mount).unwrap();
        let succeeds = |c: &mut Command| c.output().map(|o| o.status.success()).unwrap_or(false);
        let create = [
            "create",
            "-size",
            "20m",
            "-fs",
            "HFS+",
            "-volname",
            "DiskyOther",
        ];
        let attached = succeeds(Command::new("hdiutil").args(create).arg(&image))
            && succeeds(
                Command::new("hdiutil")
                    .args(["attach", "-nobrowse", "-mountpoint"])
                    .arg(&mount)
                    .arg(&image),
            );
        if !attached {
            let why = "could not make and mount a disk image: no second volume";
            common::tool_missing("hdiutil", &["hdiutil"], why);
            return None;
        }
        let mount = fs::canonicalize(mount).unwrap();
        Some(OtherVolume {
            path: mount.clone(),
            mount,
            detach: true,
            _scratch: scratch,
        })
    }
}

impl Drop for OtherVolume {
    fn drop(&mut self) {
        if self.detach {
            let detach = ["detach", "-force"];
            let _ = Command::new("hdiutil")
                .args(detach)
                .arg(&self.mount)
                .output();
        }
    }
}

/// A process whose working directory is `dir`: a dev server, an editor. Killed
/// when dropped, also when the test fails.
struct Running(Child);

impl Running {
    fn in_dir(dir: &Path) -> Running {
        let mut sleep = Command::new("sleep");
        sleep.arg("600").current_dir(dir).stdin(Stdio::null());
        Running(sleep.spawn().unwrap())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Makes `to` share its data with `from`, as a clone does: `cp -c` on macOS, a real
/// APFS clone. Linux file systems have none, so a hard link stands in (deleting
/// one name frees nothing while the other stays) and the run says so. `false`
/// when it could not be made (a failure in CI).
fn share_data(from: &Path, to: &Path) -> bool {
    if !cfg!(target_os = "macos") {
        fs::hard_link(from, to).unwrap();
        common::ran("incident: Linux has no APFS clones; a hard link and a sparse file stand in");
        return true;
    }
    let cloned = Command::new("cp").arg("-c").arg(from).arg(to).status();
    if cloned.map(|c| c.success()).unwrap_or(false) {
        common::ran("incident: the clone is a real APFS clone (`cp -c`)");
        return true;
    }
    common::tool_missing("cp -c", &["cp -c"], "cannot clone here (APFS needed)");
    false
}

fn have_git() -> bool {
    let found = Command::new("git").arg("--version").output().is_ok();
    if !found {
        common::tool_missing("git", &["git"], "is not installed: no tracked-files trap");
    }
    found
}

/// Copies `from` to `to` leaving out every entry whose NAME is in `skip`: what
/// the tool of the real case did.
fn copy_skipping_names(from: &Path, to: &Path, skip: &[&str]) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().map(|e| e.unwrap()) {
        if skip.iter().any(|name| entry.file_name() == *name) {
            continue;
        }
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type().unwrap().is_dir() {
            copy_skipping_names(&source, &target, skip);
        } else {
            fs::copy(&source, &target).unwrap();
        }
    }
}

// --- case 1 ------------------------------------------------------------------------

/// `~/archive` is a link to an external drive. `disky scan ~/archive/proj`, then
/// `cleanup --apply`, deleted the real `node_modules` on the drive and said nothing.
#[test]
fn case_1_a_delete_never_follows_a_link_to_another_drive_and_says_so() {
    let mut h = Home::new();
    let Some(drive) = OtherVolume::attach(&h) else {
        return;
    };
    let proj = drive.path.join("archive/proj");
    h.protect(
        &proj.join("node_modules/precious.js"),
        b"lives on the drive",
    );
    fs::write(proj.join("node_modules/.package-lock.json"), "{}").unwrap();
    fs::write(proj.join("package.json"), "{}").unwrap();
    fs::write(proj.join("package-lock.json"), "{}").unwrap();
    symlink(drive.path.join("archive"), h.home().join("archive")).unwrap();
    let through_the_link = h.home().join("archive/proj/node_modules");
    let db = h.scan(&h.home().join("archive/proj"));

    let report = h.cleanup(&db, &["--apply"]).ok();
    assert!(entries(&report, "removed").is_empty(), "{report:#}");
    let kept = entry(&report, "kept", &through_the_link);
    assert_eq!(kept["reason"], "link_to_other_volume");
    assert_eq!(kept["link"], s(&h.home().join("archive")));
    assert_eq!(kept["real_path"], s(&proj.join("node_modules")));
    assert_eq!(kept["volume"], s(&drive.mount));

    // The person is told, in the table too, not only in the JSON.
    let text = h.run(
        None,
        &[
            "cleanup",
            "--format",
            "text",
            "--apply",
            "--snapshot",
            s(&db),
        ],
    );
    assert!(text.stdout.contains("KEPT"), "{}", text.stdout);
    assert!(
        text.stdout.contains("is a link to another volume"),
        "{}",
        text.stdout
    );
    h.assert_protected_files_are_byte_identical();
    assert!(fs::symlink_metadata(h.home().join("archive"))
        .unwrap()
        .is_symlink());
}

// --- case 2 ------------------------------------------------------------------------

/// A cache that looked like 16 GB gave back almost nothing: clones share their data
/// with a file that stays. Here the cache claims 520 MiB (an 8 MiB clone, a 512 MiB
/// hole, 1 MiB of its own) and 1 MiB comes back. A goal the claim alone would meet is
/// out of reach, and the plan says by how much.
#[test]
fn case_2_a_cache_of_clones_claims_much_and_gives_back_only_what_is_really_freed() {
    let h = Home::new();
    let original = h.home().join("Library/big.bin");
    fs::write(&original, vec![9u8; (8 * MIB) as usize]).unwrap();
    let cache = h.project("app", 1);
    if !share_data(&original, &cache.join("copy.bin")) {
        return;
    }
    fs::File::create(cache.join("hole.bin"))
        .unwrap()
        .set_len(512 * MIB)
        .unwrap();
    let db = h.scan(&h.work());

    let report = h.cleanup(&db, &[]).ok();
    let record = entry(&report, "records", &cache);
    assert!(record["bytes"].as_u64().unwrap() >= 520 * MIB, "{record}");
    let freed = record["expected_freed_bytes"]
        .as_u64()
        .expect("what would come back");
    assert_between("what deleting really frees", freed, MIB, MIB + SLACK);

    // 400 MiB wanted with 100 MiB free: the claimed 520 MiB would do, the real 1 MiB
    // does not. The plan is printed in full (exit 8, nothing on stderr).
    let plan = h.plan(FREE_NOW, "400M", &["--snapshot", s(&db)]).state(8);
    assert_eq!(plan["goal"]["reached"], false);
    let adds = numbers(&plan, "steps", "adds_expected_freed_bytes")[0];
    assert_between("the step adds what is freed", adds, MIB, MIB + SLACK);
    let shortfall = plan["goal"]["shortfall_bytes"].as_u64().unwrap();
    assert_eq!(
        shortfall,
        400 * MIB - FREE_NOW - adds,
        "short by what is missing"
    );
    assert!(original.exists());
}

// --- case 3 ------------------------------------------------------------------------

#[test]
fn case_3_a_cache_a_running_process_uses_stays_and_an_idle_one_goes() {
    let h = Home::new();
    let busy = h.project("busy", 1);
    let idle = h.project("idle", 1);
    let db = h.scan(&h.work());

    let server = Running::in_dir(&busy);
    let report = h.cleanup(&db, &["--apply"]).ok();
    assert_eq!(paths(&report, "removed"), strings(&[&idle]));
    assert_kept(&report, &busy, "in_use");
    let detail = entry(&report, "kept", &busy)["detail"].as_str().unwrap();
    assert!(
        detail.contains(&server.0.id().to_string()),
        "the process is named: {detail}"
    );
    assert!(busy.join("big.bin").exists() && !idle.exists());

    // Once nothing uses it, the same folder goes: the process was what kept it.
    drop(server);
    let report = h.cleanup(&db, &["--apply"]).ok();
    assert!(
        paths(&report, "removed").contains(&s(&busy).to_string()),
        "{report:#}"
    );
    assert!(!busy.exists());
}

// --- case 4 ------------------------------------------------------------------------

#[test]
fn case_4_every_path_says_if_a_tool_rebuilds_it_and_what_is_gone_for_ever_is_never_removed() {
    let mut h = Home::new();
    let rebuilt = h.project("rebuilt", 1);
    let secret = h.project("secret", 1);
    h.protect(&secret.join(".env"), b"TOKEN=only-copy");
    let database = h.project("database", 1);
    h.protect(&database.join("dev.sqlite3"), b"rows nobody can recreate");
    let mystery = h.work().join("mystery/node_modules");
    h.protect(&mystery.join("notes.js"), b"no tool made this");
    let db = h.scan(&h.work());

    let report = h.cleanup(&db, &[]).ok();
    assert_eq!(paths(&report, "records"), strings(&[&rebuilt]));
    let record = entry(&report, "records", &rebuilt);
    assert_eq!(record["label"], "rebuilt");
    assert_eq!(record["rebuild_command"], "npm ci");
    assert!(record["evidence"]
        .as_str()
        .unwrap()
        .contains("package-lock.json"));
    for folder in [&secret, &database] {
        assert_kept(&report, folder, "not_rebuildable");
        assert_eq!(entry(&report, "kept", folder)["label"], "gone_for_ever");
    }
    assert_kept(&report, &mystery, "unknown_origin");
    assert_eq!(entry(&report, "kept", &mystery)["label"], "unknown");

    let applied = h.cleanup(&db, &["--apply"]).ok();
    assert_eq!(paths(&applied, "removed"), strings(&[&rebuilt]));
    assert!(!rebuilt.exists());
    h.assert_protected_files_are_byte_identical();
}

// --- case 5 ------------------------------------------------------------------------

#[test]
fn case_5_do_not_clear_holds_in_every_mode_and_for_a_plan_made_before_it() {
    let modes: [(&str, &[&str]); 3] = [
        ("dry run", &[]),
        ("--apply", &["--apply"]),
        ("--apply --reversible", &["--apply", "--reversible"]),
    ];
    for (mode, flags) in modes {
        let h = Home::new();
        let ordinary = h.project("ordinary", 1);
        let precious = h.project("precious", 1);
        let scratch = h.project("scratch", 1);
        fs::write(h.work().join(".diskyignore"), "precious\n").unwrap();
        let db = h.scan(&h.work());

        let mut args = vec!["--exclude", "scratch"];
        args.extend_from_slice(flags);
        let report = h.cleanup(&db, &args).ok();
        assert_eq!(paths(&report, "records"), strings(&[&ordinary]), "{mode}");
        for (folder, pattern) in [(&precious, "precious"), (&scratch, "scratch")] {
            assert_kept(&report, folder, "excluded");
            assert_eq!(entry(&report, "kept", folder)["pattern"], pattern, "{mode}");
            assert!(folder.exists(), "{mode}: {} must stay", folder.display());
        }
        assert_eq!(
            ordinary.exists(),
            flags.is_empty(),
            "{mode}: only an apply removes"
        );
    }

    // The other ways in: naming the folder, and a plan from a look at the disk.
    let h = Home::new();
    let ordinary = h.project("ordinary", 1);
    let precious = h.project("precious", 1);
    fs::write(h.work().join(".diskyignore"), "precious\n").unwrap();
    let named = h.run(
        None,
        &[
            "cleanup",
            "--format",
            "json",
            "--apply",
            "--path",
            s(&precious),
        ],
    );
    assert_kept(&named.ok(), &precious, "excluded");
    let look = h
        .plan(FREE_NOW, "1000G", &["--root", s(&h.work())])
        .state(8);
    assert_eq!(paths(&look, "steps"), strings(&[&ordinary]));
    assert_kept(&look, &precious, "excluded");

    // "Do not clear it" said AFTER a plan was made: apply asks again.
    let plan_file = h.root.join("before.json");
    let made = h.run(
        None,
        &[
            "cleanup",
            "--format",
            "json",
            "--plan",
            s(&plan_file),
            "--path",
            s(&ordinary),
        ],
    );
    made.ok();
    fs::write(h.work().join(".diskyignore"), "precious\nordinary\n").unwrap();
    let applied = h
        .run(
            None,
            &["apply", "--apply", "--format", "json", s(&plan_file)],
        )
        .ok();
    let step = entry(&applied, "steps", &ordinary);
    assert_eq!(step["outcome"], "skipped");
    assert_eq!(step["reason"], "excluded");
    assert!(ordinary.exists() && precious.exists());
}

// --- case 6 ------------------------------------------------------------------------

#[test]
fn case_6_a_goal_gives_an_ordered_plan_a_dry_run_then_stops_at_the_goal() {
    let h = Home::new();
    let [small, medium, large] = [
        h.project("small", 1),
        h.project("medium", 3),
        h.project("large", 5),
    ];
    let work = h.work();
    let root = s(&work);

    // Out of reach: 12 MiB more wanted, 9 MiB can go. The whole plan is printed,
    // biggest first, with how far short it falls.
    let plan = h.plan(FREE_NOW, "112M", &["--root", root]).state(8);
    assert_eq!(paths(&plan, "steps"), strings(&[&large, &medium, &small]));
    let after = plan["goal"]["expected_free_after_bytes"].as_u64().unwrap();
    assert_between(
        "free after every folder",
        after,
        FREE_NOW + 9 * MIB,
        FREE_NOW + 9 * MIB + 3 * SLACK,
    );
    assert_eq!(plan["goal"]["reached"], false);
    assert_eq!(
        plan["goal"]["shortfall_bytes"].as_u64().unwrap(),
        112 * MIB - after
    );
    let text = h.run(
        Some(FREE_NOW),
        &["plan", "--format", "text", "--free", "112M", "--root", root],
    );
    assert_eq!(text.code, 8);
    assert!(text.stdout.contains("GOAL OUT OF REACH"), "{}", text.stdout);
    assert!(
        text.stdout.contains("MiB short of the 112 MiB wanted"),
        "{}",
        text.stdout
    );

    // Reachable: 106 MiB needs 6 MiB more: the large folder, then the tightest fit
    // for what is left; the last step alone reaches the goal.
    let plan_file = h.root.join("goal.json");
    let args = ["--root", root, "--out", s(&plan_file)];
    let plan = h.plan(FREE_NOW, "106M", &args).ok();
    assert_eq!(paths(&plan, "steps"), strings(&[&large, &small]));
    let adds = numbers(&plan, "steps", "adds_expected_freed_bytes");
    let running = numbers(&plan, "steps", "running_expected_freed_bytes");
    assert_between("large adds", adds[0], 5 * MIB, 5 * MIB + SLACK);
    assert_between("small adds", adds[1], MIB, MIB + SLACK);
    assert_eq!(running, [adds[0], adds[0] + adds[1]]);
    assert!(FREE_NOW + running[0] < 106 * MIB && FREE_NOW + running[1] >= 106 * MIB);
    assert_eq!(plan["goal"]["reached"], true);
    assert_eq!(entry(&plan, "left_out", &medium)["reason"], "goal_reached");

    // Dry run first: every check, nothing removed, no receipt written.
    let dry = h
        .run(
            Some(FREE_NOW),
            &["apply", "--format", "json", s(&plan_file)],
        )
        .ok();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["totals"]["outcomes"]["would_remove"], 2);
    assert!([&small, &medium, &large].iter().all(|f| f.exists()));
    assert_eq!(
        fs::read_dir(h.root.join("data")).unwrap().count(),
        0,
        "a dry run writes no receipt"
    );

    // For real, with space that the first step already brought (other programs freed
    // some): it stops there and the rest is "not needed".
    let receipt = h.root.join("goal.jsonl");
    let args = [
        "apply",
        "--apply",
        "--format",
        "json",
        "--receipt",
        s(&receipt),
        s(&plan_file),
    ];
    let done = h.run(Some(106 * MIB - adds[0]), &args).ok();
    assert_eq!(done["goal_reached"], true);
    assert_eq!(entry(&done, "steps", &large)["outcome"], "removed");
    assert_eq!(entry(&done, "steps", &small)["outcome"], "not_needed");
    assert!(!large.exists() && small.exists() && medium.exists());
}

// --- case 7 ------------------------------------------------------------------------

#[test]
fn case_7_tracked_folders_are_kept_and_verify_catches_a_copy_that_skipped_folders_by_name() {
    if !have_git() {
        return;
    }
    let mut h = Home::new();
    let vendored = h.project("app", 1);
    let repo = h.work().join("app");
    h.protect(&vendored.join("vendored.js"), b"committed on purpose");
    h.protect(&repo.join("build/gen.js"), b"generated, committed");
    h.protect(&repo.join("src/main.js"), b"main");
    let loose = h.project("loose", 1);
    h.commit(
        &repo,
        &[
            "package.json",
            "package-lock.json",
            "node_modules/vendored.js",
            "build/gen.js",
            "src/main.js",
        ],
    );
    let db = h.scan(&h.work());

    let applied = h.cleanup(&db, &["--apply"]).ok();
    assert_eq!(paths(&applied, "removed"), strings(&[&loose]));
    assert_kept(&applied, &vendored, "git_tracked");
    let detail = entry(&applied, "kept", &vendored)["detail"]
        .as_str()
        .unwrap();
    assert!(detail.contains("1 file is tracked by git"), "{detail}");

    // The copy a tool made by skipping `node_modules` and `build` by name.
    let copy = h.root.join("copy");
    copy_skipping_names(&repo, &copy, &["node_modules", "build"]);
    let bad = h
        .run(None, &["verify", "--format", "json", s(&repo), s(&copy)])
        .state(9);
    assert_eq!(bad["verdict"], "different");
    assert_eq!(bad["git"]["tracked_different"], 2);
    let mut lost: Vec<&str> = entries(&bad, "findings")[..2]
        .iter()
        .inspect(|f| {
            assert!(
                f["tracked"] == true && f["kind"] == "missing_in_copy",
                "{f}"
            )
        })
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    lost.sort();
    assert_eq!(lost, ["build/gen.js", "node_modules/vendored.js"]);

    // A complete copy is `equal`: the check does not just always fail.
    let whole = h.root.join("whole");
    copy_skipping_names(&repo, &whole, &[]);
    let good = h
        .run(None, &["verify", "--format", "json", s(&repo), s(&whole)])
        .ok();
    assert_eq!(good["verdict"], "equal");
    h.assert_protected_files_are_byte_identical();
}

// --- the story ----------------------------------------------------------------------

/// The whole job in one home with all seven traps: 108 MiB free wanted, 100 MiB free.
/// From `plan --free` to a verified receipt.
#[test]
fn story_a_full_home_with_all_seven_traps_goes_from_goal_to_verified_receipt() {
    if !have_git() {
        return;
    }
    let mut h = Home::new();
    let Some(drive) = OtherVolume::attach(&h) else {
        return;
    };

    // What may go: 6, 4 and 2 MiB. 8 MiB are missing: alpha and gamma, not beta.
    let [alpha, beta, gamma] = [
        h.project("alpha", 6),
        h.project("beta", 4),
        h.project("gamma", 2),
    ];
    // Trap 1: moved to the external drive after the scan, a link left behind.
    let moved = h.project("moved", 3);
    // Trap 2: a clone and a hole claim over 500 MiB and free almost nothing.
    let original = h.home().join("Library/big.bin");
    h.protect(&original, &vec![9u8; (8 * MIB) as usize]);
    let clones = h.project("clones", 0);
    if !share_data(&original, &clones.join("copy.bin")) {
        return;
    }
    fs::File::create(clones.join("hole.bin"))
        .unwrap()
        .set_len(512 * MIB)
        .unwrap();
    // Trap 3: a process works inside it. Trap 4: a secret, and a folder nothing explains.
    let busy = h.project("busy", 5);
    h.protect(&busy.join("session.js"), b"in use");
    let secret = h.project("secret", 3);
    h.protect(&secret.join(".env"), b"TOKEN=only-copy");
    let mystery = h.work().join("mystery/node_modules");
    h.protect(&mystery.join("notes.js"), b"no tool made this");
    // Trap 5: "do not clear precious", bigger than anything that may go.
    let precious = h.project("precious", 7);
    h.protect(&precious.join("keep.js"), b"asked to stay");
    // Trap 7: a repository that tracks its vendored modules.
    let vendored = h.project("repo", 1);
    let repo = h.work().join("repo");
    h.protect(&vendored.join("vendored.js"), b"committed on purpose");
    h.protect(&repo.join("src/main.js"), b"main");
    h.commit(
        &repo,
        &[
            "package.json",
            "package-lock.json",
            "node_modules/vendored.js",
            "src/main.js",
        ],
    );
    let db = h.scan(&h.work());

    // After the scan: the drive, the process, the instruction.
    fs::remove_dir_all(&moved).unwrap();
    let on_drive = drive.path.join("moved/node_modules");
    h.protect(&on_drive.join("big.bin"), b"on the drive now");
    symlink(&on_drive, &moved).unwrap();
    let mut process = Running::in_dir(&busy);
    fs::write(h.work().join(".diskyignore"), "precious\n").unwrap();

    // 1. plan --free, written to a file and checked by the schema's validator.
    let plan_file = h.root.join("story.json");
    let plan = h
        .plan(
            FREE_NOW,
            "108M",
            &["--snapshot", s(&db), "--out", s(&plan_file)],
        )
        .ok();
    common::assert_plan_is_sound(&common::Validator::new(), &plan_file);
    assert_eq!(
        paths(&plan, "steps"),
        strings(&[&alpha, &gamma]),
        "{plan:#}"
    );
    let adds = numbers(&plan, "steps", "adds_expected_freed_bytes");
    assert_between("alpha", adds[0], 6 * MIB, 6 * MIB + SLACK);
    assert_between("gamma", adds[1], 2 * MIB, 2 * MIB + SLACK);
    assert_eq!(plan["goal"]["reached"], true);
    assert_eq!(
        plan["totals"]["expected_freed_bytes"].as_u64().unwrap(),
        adds[0] + adds[1]
    );
    let traps = [
        (&moved, "link_to_other_volume"),
        (&busy, "in_use"),
        (&secret, "not_rebuildable"),
        (&mystery, "unknown_origin"),
        (&precious, "excluded"),
        (&vendored, "git_tracked"),
    ];
    for (folder, reason) in traps {
        assert_kept(&plan, folder, reason);
    }
    assert_eq!(entry(&plan, "left_out", &beta)["reason"], "goal_reached");
    let claimed = entry(&plan, "left_out", &clones);
    assert!(claimed["bytes"].as_u64().unwrap() >= 500 * MIB);
    assert!(
        claimed["expected_freed_bytes"].as_u64().unwrap() < SLACK,
        "{claimed}"
    );

    // 2. look: the same plan as text.
    let look = h.run(
        Some(FREE_NOW),
        &[
            "plan",
            "--format",
            "text",
            "--free",
            "108M",
            "--snapshot",
            s(&db),
        ],
    );
    assert_eq!(look.code, 0, "{}", look.stderr);
    let wanted_words = [
        "GOAL REACHED",
        "npm ci",
        "link_to_other_volume",
        "in_use",
        "not_rebuildable",
        "git_tracked",
        "excluded",
        "not permission",
    ];
    for word in wanted_words {
        assert!(
            look.stdout.contains(word),
            "{word} is not in:\n{}",
            look.stdout
        );
    }

    // 3. apply, dry run: nothing goes, nothing is written.
    let dry = h
        .run(
            Some(FREE_NOW),
            &["apply", "--format", "json", s(&plan_file)],
        )
        .ok();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["totals"]["outcomes"]["would_remove"], 2);
    assert!(alpha.exists() && gamma.exists());
    assert_eq!(
        fs::read_dir(h.root.join("data")).unwrap().count(),
        0,
        "a dry run writes no receipt"
    );

    // 4. apply --apply, with a receipt.
    let receipt_file = h.root.join("story.jsonl");
    let args = [
        "apply",
        "--apply",
        "--format",
        "json",
        "--receipt",
        s(&receipt_file),
        s(&plan_file),
    ];
    let done = h.run(Some(FREE_NOW), &args).ok();
    assert_eq!(done["goal_reached"], true);
    assert!(done["free_after_bytes"].as_u64().unwrap() >= 108 * MIB);

    // 5. receipt: one line per event, and every line matches the disk.
    let lines: Vec<Value> = fs::read_to_string(&receipt_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let events: Vec<&str> = lines.iter().map(|l| l["event"].as_str().unwrap()).collect();
    assert_eq!(
        events,
        [
            "begin",
            "step_started",
            "step_finished",
            "step_started",
            "step_finished",
            "end"
        ]
    );
    assert_eq!(lines[0]["plan"]["path"], s(&plan_file));
    assert_eq!(
        lines[0]["plan"]["size_bytes"].as_u64().unwrap(),
        fs::metadata(&plan_file).unwrap().len()
    );
    let mut freed = 0;
    for (finished, planned) in lines
        .iter()
        .filter(|l| l["event"] == "step_finished")
        .zip(lines[0]["steps"].as_array().unwrap())
    {
        assert_eq!(finished["outcome"], "removed");
        assert!(
            !Path::new(planned["path"].as_str().unwrap()).exists(),
            "{planned}"
        );
        assert_eq!(
            finished["expected_freed_bytes"],
            planned["plan_expected_freed_bytes"]
        );
        freed += finished["expected_freed_bytes"].as_u64().unwrap();
    }
    assert_eq!(lines[5]["free_after_bytes"], done["free_after_bytes"]);
    assert_eq!(
        lines[5]["free_after_bytes"].as_u64().unwrap(),
        FREE_NOW + freed,
        "free space moved by what the steps gave"
    );

    // 6. verify: the copy a name-skipping tool makes of the repository is caught.
    let copy = h.root.join("copy");
    copy_skipping_names(&repo, &copy, &["node_modules", "build", "dist", "target"]);
    let bad = h
        .run(None, &["verify", "--format", "json", s(&repo), s(&copy)])
        .state(9);
    assert_eq!(bad["verdict"], "different");
    assert_eq!(bad["findings"][0]["path"], "node_modules/vendored.js");
    assert_eq!(bad["findings"][0]["tracked"], true);

    // The end: exactly alpha and gamma are gone; everything else is there, every
    // protected file is byte-identical, and the running process was left alone.
    assert!(!alpha.exists() && !gamma.exists());
    assert!(
        alpha.parent().unwrap().join("package.json").exists(),
        "only node_modules went"
    );
    for folder in [
        &beta, &clones, &busy, &secret, &mystery, &precious, &vendored, &moved,
    ] {
        assert!(folder.exists(), "{} must still be there", folder.display());
    }
    assert!(fs::symlink_metadata(&moved).unwrap().is_symlink());
    h.assert_protected_files_are_byte_identical();
    assert!(
        process.0.try_wait().unwrap().is_none(),
        "the running process is alive"
    );
}
