//! `disky plan --free SIZE` (`src/free_plan.rs`): an ordered plan that gets a
//! volume to a free-space goal and deletes nothing.
//!
//! Every test works in a throwaway folder with its own HOME and cache
//! variables. The free space of the volume is injected with the private
//! `DISKY_TEST_FREE_BYTES` (the real volume has hundreds of GB free), so the
//! goal is exact. Every run is wrapped by a full listing of the sandbox before
//! and after: a plan must leave the tree as it was. Plans are validated against
//! the JSON Schema by `boon` and read back by `Plan::parse`.

mod common;

use common::{assert_plan_text_is_sound, Validator};
use disky::plan::Plan;
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const MIB: u64 = 1 << 20;
/// What folders, lock files and the like add to a file's own blocks.
const SLACK: u64 = 64 * 1024;

fn disky_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_disky"))
}

struct Sandbox {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    validator: Validator,
}

/// Everything under `root` but `skip`: what is there, how big, when it last
/// changed and where a link points. Equal before and after = nothing touched.
/// A mounted volume inside `root` is listed as a mount point but not entered
/// or measured (the system itself writes there: `.fseventsd`).
fn listing(root: &Path, skip: &Path) -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    fn walk(dir: &Path, skip: &Path, device: u64, out: &mut Vec<String>) {
        let read = match fs::read_dir(dir) {
            Ok(read) => read,
            // A folder a test made unreadable: it is there, and that is all
            // that can be said of it.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                out.push(format!("{} unreadable", dir.display()));
                return;
            }
            Err(e) => panic!("{}: {e}", dir.display()),
        };
        let mut entries: Vec<_> = read.map(|e| e.unwrap().path()).collect();
        entries.sort();
        for path in entries {
            if path == skip {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() && meta.dev() != device {
                // The root of a mounted volume: the system writes there
                // (`.fseventsd`, times), so only its being a mount point counts.
                out.push(format!("{} mount point", path.display()));
                continue;
            }
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos());
            let target = fs::read_link(&path).ok();
            out.push(format!(
                "{} dir={} len={} mtime={modified:?} link={target:?}",
                path.display(),
                meta.is_dir(),
                meta.len()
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

impl Sandbox {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in ["home/work", "xdg", "uv", "data", "config", "outside"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        Sandbox {
            _tmp: tmp,
            root,
            validator: Validator::new(),
        }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn work(&self) -> PathBuf {
        self.root.join("home/work")
    }

    fn outside(&self) -> PathBuf {
        self.root.join("outside")
    }

    fn db(&self) -> PathBuf {
        self.root.join("snap.db")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(disky_bin());
        command
            .env("HOME", self.home())
            .env("XDG_CACHE_HOME", self.root.join("xdg"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("UV_CACHE_DIR", self.root.join("uv"))
            .env("DISKY_CONFIG_PATH", self.root.join("config/config.toml"))
            .env_remove("DISKY_FORMAT")
            .env_remove("DISKY_SNAPSHOT")
            .env_remove("DISKY_TEST_FREE_BYTES");
        command
    }

    fn scan(&self, rel: &str) {
        let out = self
            .command()
            .arg("scan")
            .arg(self.root.join(rel))
            .arg("--db")
            .arg(self.db())
            .output()
            .unwrap();
        assert!(out.status.success(), "scan: {out:?}");
    }

    /// `disky plan` with `args`; `free_now` is what the volume pretends to
    /// have free. The tree under the sandbox (but `outside/`) must be the
    /// same after the run.
    fn plan_output(&self, free_now: Option<u64>, args: &[&str]) -> Output {
        let before = listing(&self.root, &self.outside());
        let mut command = self.command();
        command.arg("plan").args(args);
        if let Some(free) = free_now {
            command.env("DISKY_TEST_FREE_BYTES", free.to_string());
        }
        let out = command.output().unwrap();
        let after = listing(&self.root, &self.outside());
        assert_eq!(before, after, "`disky plan {args:?}` changed the tree");
        out
    }

    /// The plan `disky plan --format json` prints, with its exit code, after
    /// the schema and the reader accepted it.
    fn plan(&self, free_now: u64, args: &[&str]) -> (Plan, Value, i32) {
        let mut all = vec!["--format", "json"];
        all.extend_from_slice(args);
        let out = self.plan_output(Some(free_now), &all);
        let code = out.status.code().unwrap();
        assert!(
            code == 0 || code == 8,
            "exit {code}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if code == 8 {
            assert!(
                out.stderr.is_empty(),
                "out of reach is a state: nothing on stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let text = String::from_utf8(out.stdout).unwrap();
        let (plan, value) = assert_plan_text_is_sound(&self.validator, &text);
        (plan, value, code)
    }

    fn file(&self, rel: &str, body: &[u8]) -> PathBuf {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        path
    }

    /// A `node_modules` npm left (a lockfile and npm's own file) with one
    /// file of `size` bytes: the folder cleanup calls `rebuilt`.
    fn rebuilt(&self, rel: &str, size: u64) -> PathBuf {
        let folder = self.rebuilt_empty(rel);
        fs::write(folder.join("big.bin"), vec![7u8; size as usize]).unwrap();
        folder
    }

    fn rebuilt_empty(&self, rel: &str) -> PathBuf {
        let folder = self.root.join(rel);
        assert_eq!(folder.file_name().unwrap(), "node_modules");
        let project = folder.parent().unwrap();
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(".package-lock.json"), "{}").unwrap();
        fs::write(project.join("package.json"), "{}").unwrap();
        fs::write(project.join("package-lock.json"), "{}").unwrap();
        folder
    }

    /// `node_modules` with no lockfile: nothing shows a tool rebuilds it.
    fn mystery(&self, rel: &str, size: u64) -> PathBuf {
        let folder = self.root.join(rel);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("big.bin"), vec![7u8; size as usize]).unwrap();
        folder
    }
}

fn step_paths(plan: &Plan) -> Vec<&str> {
    plan.steps.iter().map(|s| s.hit.path.as_str()).collect()
}

fn adds_of(plan: &Plan) -> Vec<u64> {
    plan.steps
        .iter()
        .map(|s| s.adds_expected_freed_bytes.unwrap())
        .collect()
}

fn left_out_of<'a>(value: &'a Value, reason: &str) -> Vec<&'a str> {
    value["left_out"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["reason"] == reason)
        .map(|e| e["path"].as_str().unwrap())
        .collect()
}

fn kept_reason<'a>(value: &'a Value, path: &Path) -> Option<&'a str> {
    value["kept"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["path"] == path.display().to_string())
        .map(|k| k["reason"].as_str().unwrap())
}

fn alone_of(value: &Value, path: &Path) -> u64 {
    let all = value["steps"]
        .as_array()
        .unwrap()
        .iter()
        .chain(value["left_out"].as_array().unwrap());
    for entry in all {
        if entry["path"] == path.display().to_string() {
            return entry["expected_freed_bytes"].as_u64().unwrap();
        }
    }
    panic!("{} is neither a step nor left out", path.display());
}

/// Three rebuilt folders of 1, 3 and 5 MiB under `home/work`.
fn three_folders(sb: &Sandbox) -> [PathBuf; 3] {
    [
        sb.rebuilt("home/work/small/node_modules", MIB),
        sb.rebuilt("home/work/medium/node_modules", 3 * MIB),
        sb.rebuilt("home/work/large/node_modules", 5 * MIB),
    ]
}

const BASE_FREE: u64 = 200 * MIB;

// --- the goal, and the steps that reach it -------------------------------------

#[test]
fn a_goal_reached_exactly_takes_the_one_folder_that_fits_and_leaves_the_rest_visible() {
    let sb = Sandbox::new();
    let [small, medium, large] = three_folders(&sb);
    // Learn what each frees: an impossible goal lists every folder.
    let (_, learn, code) = sb.plan(BASE_FREE, &["--free", "1000G"]);
    assert_eq!(code, 8);
    let e_large = alone_of(&learn, &large);
    let e_small = alone_of(&learn, &small);
    let e_medium = alone_of(&learn, &medium);
    assert!((5 * MIB..5 * MIB + SLACK).contains(&e_large), "{e_large}");

    // Free now + exactly what the large folder frees = exactly the goal.
    let wanted = 300 * MIB;
    let (plan, value, code) = sb.plan(wanted - e_large, &["--free", "300M"]);
    assert_eq!(code, 0);
    assert_eq!(step_paths(&plan), [large.to_str().unwrap()]);
    let goal = plan.goal.as_ref().unwrap();
    assert!(goal.reached);
    assert_eq!(goal.expected_free_after_bytes, wanted, "exactly the goal");
    assert_eq!(goal.shortfall_bytes, 0);
    assert_eq!(goal.needed_bytes, e_large);
    assert_eq!(goal.free_wanted_bytes, wanted);
    assert_eq!(goal.free_now_bytes, wanted - e_large);
    // Fewer steps than candidates; the others are visible, and say why.
    assert_eq!(
        {
            let mut left = left_out_of(&value, "goal_reached");
            left.sort();
            left
        },
        {
            let mut both = vec![small.to_str().unwrap(), medium.to_str().unwrap()];
            both.sort();
            both
        }
    );
    assert_eq!(goal.left_out_expected_freed_bytes, e_small + e_medium);
    assert!(value["kept"].as_array().unwrap().is_empty());

    // A byte less wanted still takes the large one alone ...
    let (plan, _, code) = sb.plan(wanted - e_large + 1, &["--free", "300M"]);
    assert_eq!(
        (code, step_paths(&plan)),
        (0, vec![large.to_str().unwrap()])
    );
    // ... and a byte more needed takes the large one, then the tightest fit
    // for the byte that is missing: the small one.
    let (plan, _, code) = sb.plan(wanted - e_large - 1, &["--free", "300M"]);
    assert_eq!(code, 0);
    assert_eq!(
        step_paths(&plan),
        [large.to_str().unwrap(), small.to_str().unwrap()]
    );
    assert_eq!(adds_of(&plan), [e_large, e_small]);
    assert_eq!(
        plan.steps[1].running_expected_freed_bytes,
        Some(e_large + e_small)
    );
}

#[test]
fn a_goal_that_takes_more_than_one_folder_lists_them_biggest_first_with_a_running_total() {
    let sb = Sandbox::new();
    let [small, medium, large] = three_folders(&sb);
    let (_, learn, _) = sb.plan(BASE_FREE, &["--free", "1000G"]);
    let total = alone_of(&learn, &small) + alone_of(&learn, &medium) + alone_of(&learn, &large);
    // Needs 7 MiB: large, then the tightest that covers the missing 2 MiB.
    let (plan, _, code) = sb.plan(BASE_FREE, &["--free", "207M"]);
    assert_eq!(code, 0);
    assert_eq!(
        step_paths(&plan),
        [large.to_str().unwrap(), medium.to_str().unwrap()]
    );
    let running: Vec<u64> = plan
        .steps
        .iter()
        .map(|s| s.running_expected_freed_bytes.unwrap())
        .collect();
    assert_eq!(running[0], adds_of(&plan)[0]);
    assert_eq!(running[1], adds_of(&plan)[0] + adds_of(&plan)[1]);
    assert_eq!(plan.totals.expected_freed_bytes, Some(running[1]));
    assert!(running[1] >= 7 * MIB && running[1] < total);
    // Everything is needed: 9 MiB and a bit.
    let (plan, value, code) = sb.plan(BASE_FREE, &["--free", "209M"]);
    assert_eq!(code, 0, "{value}");
    assert_eq!(plan.steps.len(), 3);
    assert!(plan.left_out.as_ref().unwrap().is_empty());
}

#[test]
fn a_goal_out_of_reach_lists_everything_that_helps_and_says_by_how_much_it_falls_short() {
    let sb = Sandbox::new();
    three_folders(&sb);
    let (plan, value, code) = sb.plan(BASE_FREE, &["--free", "1000G"]);
    assert_eq!(code, 8, "exit 8 = out of reach, distinct from 0");
    let goal = plan.goal.as_ref().unwrap();
    assert!(!goal.reached);
    assert_eq!(plan.steps.len(), 3);
    assert!(goal.shortfall_bytes > 0);
    assert_eq!(
        goal.shortfall_bytes,
        1000 * 1024 * MIB - BASE_FREE - plan.totals.expected_freed_bytes.unwrap()
    );
    assert_eq!(value["goal"]["reached"], false);
    // The text says it too.
    let out = sb.plan_output(Some(BASE_FREE), &["--free", "1000G", "--format", "text"]);
    assert_eq!(out.status.code(), Some(8));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("OUT OF REACH"), "{text}");
    assert!(text.contains("short of the 1000 GiB"), "{text}");
    assert!(out.stderr.is_empty());
}

#[test]
fn a_goal_the_volume_already_has_gives_an_empty_plan_and_success() {
    let sb = Sandbox::new();
    let folders = three_folders(&sb);
    let (plan, value, code) = sb.plan(BASE_FREE, &["--free", "100M"]);
    assert_eq!(code, 0);
    assert!(plan.steps.is_empty());
    let goal = plan.goal.as_ref().unwrap();
    assert!(goal.reached);
    assert_eq!(goal.needed_bytes, 0);
    assert_eq!(goal.shortfall_bytes, 0);
    assert_eq!(left_out_of(&value, "goal_reached").len(), folders.len());
    let out = sb.plan_output(Some(BASE_FREE), &["--free", "100M", "--format", "text"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("already at or above the goal"));
    // Exactly the free space wanted is already enough.
    let (plan, _, code) = sb.plan(BASE_FREE, &["--free", "200M"]);
    assert_eq!((code, plan.steps.len()), (0, 0));
}

#[test]
fn with_no_candidate_a_goal_out_of_reach_falls_short_by_all_that_is_missing() {
    let sb = Sandbox::new();
    let (plan, _, code) = sb.plan(BASE_FREE, &["--free", "300M"]);
    assert_eq!(code, 8);
    let goal = plan.goal.as_ref().unwrap();
    assert!(plan.steps.is_empty());
    assert_eq!(goal.shortfall_bytes, 100 * MIB);
    assert_eq!(goal.expected_free_after_bytes, BASE_FREE);
    let (plan, _, code) = sb.plan(BASE_FREE, &["--free", "100M"]);
    assert_eq!((code, plan.steps.len()), (0, 0));
}

#[test]
fn free_is_the_space_wanted_not_the_amount_to_free() {
    let sb = Sandbox::new();
    let [_, medium, _] = three_folders(&sb);
    // 5 MiB free, 6 MiB wanted: about 1 MiB is needed, not 6.
    let (plan, _, code) = sb.plan(5 * MIB, &["--free", "6M"]);
    assert_eq!(code, 0);
    let goal = plan.goal.as_ref().unwrap();
    assert_eq!(goal.needed_bytes, MIB);
    assert_eq!(plan.steps.len(), 1);
    assert!(plan.steps[0].hit.path.ends_with("small/node_modules"));
    assert_ne!(plan.steps[0].hit.path, medium.to_str().unwrap());
    // Help and text say so.
    let help = sb.command().args(["plan", "--help"]).output().unwrap();
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(
        help.contains("free space wanted, NOT the amount to free"),
        "{help}"
    );
    assert!(help.contains("Free space WANTED on the volume"), "{help}");
    let out = sb.plan_output(Some(5 * MIB), &["--free", "6M", "--format", "text"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("the free space WANTED, not the amount to free"));
    assert!(text.contains("Free now: 5 MiB"), "{text}");
    assert!(text.contains("Needed: 1 MiB more"), "{text}");
    assert!(text.contains("An estimate, never a promise"), "{text}");
    assert!(
        text.contains("a plan is data, not permission")
            || text.contains("A plan is data, not permission")
    );
}

// --- folders that share data ----------------------------------------------------

/// Two folders hold hard links to one 4 MiB file: alone each frees about
/// nothing, together the whole file. A folder of 3 MiB of its own is the
/// naive choice by "alone" numbers, and is not enough for a 3.5 MiB goal.
#[test]
fn a_hard_linked_pair_is_chosen_as_one_and_the_first_of_it_adds_about_nothing() {
    let sb = Sandbox::new();
    let first = sb.rebuilt("home/work/one/node_modules", 0);
    let second = sb.rebuilt("home/work/two/node_modules", 0);
    fs::write(first.join("shared.bin"), vec![9u8; 4 * MIB as usize]).unwrap();
    fs::hard_link(first.join("shared.bin"), second.join("shared.bin")).unwrap();
    let private = sb.rebuilt("home/work/private/node_modules", 3 * MIB);
    let tiny = sb.rebuilt("home/work/tiny/node_modules", MIB / 2);

    let (_, learn, _) = sb.plan(BASE_FREE, &["--free", "1000G"]);
    assert!(
        alone_of(&learn, &first) < SLACK,
        "alone, a link frees nothing"
    );
    assert!(alone_of(&learn, &second) < SLACK);

    // 3.5 MiB wanted: the private 3 MiB folder is not enough, the pair is.
    let (plan, value, code) = sb.plan(BASE_FREE, &["--free", "203.5M"]);
    assert_eq!(code, 0);
    let steps = step_paths(&plan);
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert!(steps.contains(&first.to_str().unwrap()) && steps.contains(&second.to_str().unwrap()));
    let adds = adds_of(&plan);
    assert!(
        adds[0] < SLACK,
        "the first of the pair adds about 0: {adds:?}"
    );
    assert!((4 * MIB..4 * MIB + SLACK).contains(&adds[1]), "{adds:?}");
    assert!(
        plan.steps[1].why.contains("shares data"),
        "the second of the pair says it adds more than alone: {}",
        plan.steps[1].why
    );
    let left = left_out_of(&value, "goal_reached");
    assert!(left.contains(&private.to_str().unwrap()) && left.contains(&tiny.to_str().unwrap()));

    // 4.4 MiB wanted: the pair (4 MiB) and the tightest cover for the rest.
    let (plan, _, code) = sb.plan(BASE_FREE, &["--free", "204.4M"]);
    assert_eq!(code, 0);
    assert_eq!(plan.steps.len(), 3);
    assert_eq!(
        plan.steps[2].hit.path,
        tiny.to_str().unwrap(),
        "the 0.5 MiB folder is the tightest fit for the missing 0.4 MiB"
    );
}

/// A file also linked from OUTSIDE the candidates stays on disk when the
/// candidate goes: its 4 MiB are not counted, only the folder's own blocks.
#[test]
fn a_big_file_that_stays_through_a_link_elsewhere_is_not_counted() {
    let sb = Sandbox::new();
    let held = sb.rebuilt("home/work/held/node_modules", 0);
    fs::write(held.join("kept.bin"), vec![9u8; 4 * MIB as usize]).unwrap();
    fs::hard_link(held.join("kept.bin"), sb.root.join("home/elsewhere.bin")).unwrap();
    let plain = sb.rebuilt("home/work/plain/node_modules", MIB);
    let (plan, _, code) = sb.plan(BASE_FREE, &["--free", "1000G"]);
    assert_eq!(code, 8);
    assert_eq!(
        step_paths(&plan),
        [plain.to_str().unwrap(), held.to_str().unwrap()]
    );
    let adds = adds_of(&plan);
    assert!(adds[0] >= MIB, "{adds:?}");
    assert!(adds[1] < SLACK, "the linked 4 MiB stay: {adds:?}");
}

#[cfg(target_os = "macos")]
#[test]
fn a_cloned_pair_is_chosen_as_one_the_first_adds_about_nothing_and_the_second_the_whole_file() {
    let sb = Sandbox::new();
    let first = sb.rebuilt("home/work/one/node_modules", 0);
    let second = sb.rebuilt("home/work/two/node_modules", 0);
    // Not zeros: APFS compression and sparse tricks must not apply.
    let bytes: Vec<u8> = (0..4 * MIB)
        .map(|i| (i.wrapping_mul(2654435761) >> 7) as u8)
        .collect();
    fs::write(first.join("clone.bin"), bytes).unwrap();
    let cloned = Command::new("cp")
        .arg("-c")
        .arg(first.join("clone.bin"))
        .arg(second.join("clone.bin"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !cloned {
        common::tool_missing("cp -c", &["cp -c"], "cannot clone here (APFS needed)");
        return;
    }
    let private = sb.rebuilt("home/work/private/node_modules", 3 * MIB);
    let (_, learn, _) = sb.plan(BASE_FREE, &["--free", "1000G"]);
    assert!(alone_of(&learn, &first) < SLACK + MIB / 2);
    let (plan, value, code) = sb.plan(BASE_FREE, &["--free", "203.5M"]);
    assert_eq!(code, 0);
    assert_eq!(plan.steps.len(), 2, "{value}");
    let adds = adds_of(&plan);
    assert!(adds[0] < SLACK + MIB / 2, "{adds:?}");
    assert!(adds[1] >= 4 * MIB, "{adds:?}");
    assert!(left_out_of(&value, "goal_reached").contains(&private.to_str().unwrap()));
    common::ran("clone pair chosen together by `disky plan --free` on APFS");
}

// --- folders that are never steps ------------------------------------------------

fn git_works() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn excluded_tracked_busy_and_unknown_origin_folders_are_kept_and_never_steps() {
    let sb = Sandbox::new();
    let ok = sb.rebuilt("home/work/ok/node_modules", MIB);
    let by_file = sb.rebuilt("home/work/keepme/node_modules", 8 * MIB);
    let by_flag = sb.rebuilt("home/work/secret-stuff/node_modules", 8 * MIB);
    let unknown = sb.mystery("home/work/noevidence/node_modules", 8 * MIB);
    let busy = sb.rebuilt("home/work/busy/node_modules", 8 * MIB);
    sb.file("home/work/.diskyignore", b"keepme\n");
    let tracked = git_works().then(|| {
        let folder = sb.rebuilt("home/work/tracked/node_modules", 8 * MIB);
        fs::write(
            sb.home().join(".gitconfig"),
            "[user]\n\tname = t\n\temail = t@example.com\n[commit]\n\tgpgsign = false\n",
        )
        .unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", "-A"],
            vec!["commit", "-q", "-m", "first"],
        ] {
            common::quiet_gitconfig(&sb.home());
            let out = common::git_command()
                .args(&args)
                .current_dir(sb.work().join("tracked"))
                .env("HOME", sb.home())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        }
        folder
    });
    if tracked.is_none() {
        common::tool_missing("git", &["git"], "is not installed: no tracked-files trap");
    }
    let _child = Running(
        Command::new("sleep")
            .arg("120")
            .current_dir(&busy)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // A goal only these big folders could meet: it must fall short instead.
    let (plan, value, code) = sb.plan(BASE_FREE, &["--free", "250M", "--exclude", "secret-stuff"]);
    assert_eq!(code, 8, "{value}");
    assert_eq!(step_paths(&plan), [ok.to_str().unwrap()]);
    assert_eq!(kept_reason(&value, &by_file), Some("excluded"));
    assert_eq!(kept_reason(&value, &by_flag), Some("excluded"));
    assert_eq!(kept_reason(&value, &unknown), Some("unknown_origin"));
    assert_eq!(kept_reason(&value, &busy), Some("in_use"));
    if let Some(tracked) = &tracked {
        assert_eq!(kept_reason(&value, tracked), Some("git_tracked"));
    }
    // The exclusions in force are in the plan, and the text groups kept paths.
    let rules: Vec<&str> = value["exclusions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["source"].as_str().unwrap())
        .collect();
    assert!(rules.contains(&"--exclude"), "{rules:?}");
    let out = sb.plan_output(
        Some(BASE_FREE),
        &[
            "--free",
            "250M",
            "--exclude",
            "secret-stuff",
            "--format",
            "text",
        ],
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("Kept ("), "{text}");
    for reason in ["excluded: 2", "unknown_origin: 1", "in_use: 1"] {
        assert!(text.contains(reason), "{reason}: {text}");
    }
}

#[test]
fn names_with_spaces_quotes_and_newlines_are_written_whole() {
    let sb = Sandbox::new();
    let awkward = sb.rebuilt("home/work/my proj \"q\"\nline/node_modules", MIB);
    let (plan, _, code) = sb.plan(BASE_FREE, &["--free", "200.5M"]);
    assert_eq!(code, 0);
    assert_eq!(step_paths(&plan), [awkward.to_str().unwrap()]);
    let out = sb.plan_output(Some(BASE_FREE), &["--free", "200.5M", "--format", "text"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("my proj \"q\"\\nline"),
        "a newline is shown escaped: {text}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_name_that_is_not_text_is_never_a_step_and_is_listed_as_kept() {
    use std::os::unix::ffi::OsStrExt;
    let sb = Sandbox::new();
    let odd = sb
        .work()
        .join(std::ffi::OsStr::from_bytes(b"bad\xffname"))
        .join("node_modules");
    fs::create_dir_all(&odd).unwrap();
    fs::write(odd.join("big.bin"), vec![1u8; MIB as usize]).unwrap();
    let ok = sb.rebuilt("home/work/ok/node_modules", MIB);
    let (plan, value, code) = sb.plan(BASE_FREE, &["--free", "1000G"]);
    assert_eq!(code, 8);
    assert_eq!(step_paths(&plan), [ok.to_str().unwrap()]);
    let kept = value["kept"].as_array().unwrap();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0]["reason"], "unresolvable");
    assert_eq!(kept[0]["path_lossy"], true);
    assert!(kept[0]["path"].as_str().unwrap().contains('\u{FFFD}'));
}

// --- candidates on another volume -----------------------------------------------

/// A plan for a volume holds no folder of another volume: it is left out as
/// `other_volume`, with its space not counted.
#[test]
fn a_folder_on_another_volume_is_left_out_and_does_not_count() {
    use disky::cleanup::Origin;
    use disky::git_check::GitCheck;
    use disky::in_use::{self, ProcessSnapshot};
    use std::os::unix::fs::MetadataExt;

    let sb = Sandbox::new();
    let here = sb.rebuilt("home/work/here/node_modules", 2 * MIB);
    let there_dir = Path::new("/dev/shm");
    let other: Option<PathBuf> = if there_dir.is_dir()
        && fs::metadata(there_dir).unwrap().dev() != fs::metadata(&sb.root).unwrap().dev()
        && !fs::metadata(there_dir).unwrap().permissions().readonly()
    {
        Some(there_dir.to_path_buf())
    } else {
        None
    };
    let Some(other_volume) = other else {
        common::skip(
            "other volume: no second volume (/dev/shm) here; the macOS test mounts an image",
        );
        return;
    };
    // A rebuilt folder in the second volume, in a folder of ours.
    let guard = tempfile::Builder::new()
        .prefix("disky-plan-free-")
        .tempdir_in(&other_volume)
        .unwrap();
    let there = guard.path().join("proj/node_modules");
    fs::create_dir_all(&there).unwrap();
    fs::write(there.join(".package-lock.json"), "{}").unwrap();
    fs::write(guard.path().join("proj/package.json"), "{}").unwrap();
    fs::write(guard.path().join("proj/package-lock.json"), "{}").unwrap();
    fs::write(there.join("big.bin"), vec![3u8; 2 * MIB as usize]).unwrap();

    // The goal is about the volume of the sandbox; both folders are found.
    let paths = vec![
        here.to_str().unwrap().to_string(),
        there.to_str().unwrap().to_string(),
    ];
    // `disky::cleanup_paths::list_paths` reads HOME only for tool caches.
    let listing = disky::cleanup_paths::list_paths(
        &paths,
        Origin::Rules,
        &disky::ignore::Exclusions::default(),
        &|| ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT),
        &GitCheck::new(),
    );
    assert_eq!(listing.hits.len(), 2, "{:?}", listing.kept);
    let plan = disky::free_plan::make_plan(disky::free_plan::GoalRun {
        created_at: chrono::Utc::now(),
        source: disky::plan::PlanSource::Paths {
            paths: paths.clone(),
            tool_cache: None,
        },
        exclusions: vec![],
        wanted: 1000 * MIB,
        volume: sb.root.clone(),
        space: disky::guard::Space {
            free: BASE_FREE,
            total: 2 * BASE_FREE,
        },
        listing,
        kept_extra: vec![],
    })
    .unwrap();
    assert_eq!(step_paths(&plan), [here.to_str().unwrap()]);
    let left = plan.left_out.as_ref().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].reason, disky::plan::LeftOutReason::OtherVolume);
    assert_eq!(left[0].hit.path, there.to_str().unwrap());
    assert!(!plan.goal.as_ref().unwrap().reached);
    // Its space is not in the totals.
    assert!(plan.totals.expected_freed_bytes.unwrap() < 3 * MIB);
    let value: Value = serde_json::to_value(&plan).unwrap();
    if let Err(why) = sb.validator.check(&value) {
        panic!("{why}");
    }
}

/// macOS: a disk image mounted inside the folder that is searched is another
/// volume; the walk goes into it (like `disky scan`), and what it holds is
/// reported as `other_volume`, not counted.
#[cfg(target_os = "macos")]
#[test]
fn a_mounted_image_inside_the_folder_is_another_volume() {
    struct Image(PathBuf);
    impl Drop for Image {
        fn drop(&mut self) {
            let _ = Command::new("hdiutil")
                .args(["detach", "-force"])
                .arg(&self.0)
                .output();
        }
    }
    let sb = Sandbox::new();
    let here = sb.rebuilt("home/work/here/node_modules", 2 * MIB);
    // Outside the listed tree: a mounted image file changes as it is used.
    let image = sb.outside().join("other.dmg");
    let mount = sb.work().join("mnt");
    fs::create_dir(&mount).unwrap();
    let made = Command::new("hdiutil")
        .args([
            "create",
            "-size",
            "20m",
            "-fs",
            "HFS+",
            "-volname",
            "DiskyOther",
        ])
        .arg(&image)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let attached = made
        && Command::new("hdiutil")
            .args(["attach", "-nobrowse", "-mountpoint"])
            .arg(&mount)
            .arg(&image)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    if !attached {
        common::tool_missing("hdiutil", &["hdiutil"], "could not make and mount an image");
        return;
    }
    let _guard = Image(mount.clone());
    let there = sb.rebuilt("home/work/mnt/proj/node_modules", MIB);
    let (plan, value, code) = sb.plan(
        BASE_FREE,
        &["--free", "1000G", "--root", sb.work().to_str().unwrap()],
    );
    assert_eq!(code, 8);
    assert_eq!(step_paths(&plan), [here.to_str().unwrap()]);
    assert_eq!(
        left_out_of(&value, "other_volume"),
        [there.to_str().unwrap()]
    );
    common::ran("a mounted image inside the searched folder is reported as other_volume");
}

// --- a snapshot, new or stale ----------------------------------------------------

#[test]
fn a_snapshot_gives_the_candidates_and_the_plan_says_how_old_it_is() {
    let sb = Sandbox::new();
    let [_, _, large] = three_folders(&sb);
    sb.scan("home/work");
    let db = sb.db();
    let (plan, value, code) = sb.plan(
        BASE_FREE,
        &["--free", "205M", "--snapshot", db.to_str().unwrap()],
    );
    assert_eq!(code, 0);
    assert_eq!(step_paths(&plan), [large.to_str().unwrap()]);
    assert_eq!(value["source"]["kind"], "snapshot");
    assert!(value["source"]["scanned_at"].is_string());
    assert!(
        value["source"].get("limit").is_none(),
        "a limit would hide candidates: none"
    );
    assert_eq!(value["goal"]["volume"], sb.work().to_str().unwrap());
    let out = sb.plan_output(
        Some(BASE_FREE),
        &[
            "--free",
            "205M",
            "--snapshot",
            db.to_str().unwrap(),
            "--format",
            "text",
        ],
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("scanned just now"), "{text}");
    assert!(
        text.contains("every space number below was measured now"),
        "{text}"
    );
}

#[test]
fn a_snapshot_with_more_than_a_hundred_candidates_is_not_cut_at_a_limit() {
    let sb = Sandbox::new();
    for i in 0..130 {
        sb.rebuilt(&format!("home/work/p{i:03}/node_modules"), 4096);
    }
    sb.scan("home/work");
    let db = sb.db();
    let (plan, value, code) = sb.plan(
        BASE_FREE,
        &["--free", "1000G", "--snapshot", db.to_str().unwrap()],
    );
    assert_eq!(code, 8);
    assert_eq!(plan.steps.len(), 130, "cleanup's default limit is 100");
    assert!(value["left_out"].as_array().unwrap().is_empty());
}

/// Space is measured now: a folder that grew after the scan frees what it
/// takes now, one that is gone is not a step.
#[test]
fn a_stale_snapshot_does_not_invent_space() {
    let sb = Sandbox::new();
    let grown = sb.rebuilt("home/work/grown/node_modules", MIB);
    let gone = sb.rebuilt("home/work/gone/node_modules", 5 * MIB);
    let stable = sb.rebuilt("home/work/stable/node_modules", 2 * MIB);
    sb.scan("home/work");
    fs::remove_dir_all(&gone).unwrap();
    fs::write(grown.join("more.bin"), vec![1u8; 6 * MIB as usize]).unwrap();

    let db = sb.db();
    let (plan, value, code) = sb.plan(
        BASE_FREE,
        &["--free", "1000G", "--snapshot", db.to_str().unwrap()],
    );
    assert_eq!(code, 8);
    let paths = step_paths(&plan);
    assert!(!paths.contains(&gone.to_str().unwrap()), "{paths:?}");
    assert!(paths.contains(&grown.to_str().unwrap()) && paths.contains(&stable.to_str().unwrap()));
    // The grown folder frees what it holds NOW, not what the scan saw.
    let now = alone_of(&value, &grown);
    assert!((7 * MIB..7 * MIB + SLACK).contains(&now), "{now}");
    assert_eq!(
        plan.totals.expected_freed_bytes.unwrap(),
        now + alone_of(&value, &stable)
    );
    // The gone folder is not a step or left out as space: it is kept.
    assert!(
        kept_reason(&value, &gone).is_some(),
        "the folder that is gone is reported: {value}"
    );
}

// --- a nearly full disk -------------------------------------------------------------

/// Run `disky plan` as a process that may not make a file bigger than
/// `limit_kb` KiB (the nearest thing to a full disk an ordinary user can make
/// here: every write beyond it fails). Returns the output.
fn plan_with_write_limit(sb: &Sandbox, limit_kb: u32, args: &[&str]) -> Output {
    let before = listing(&sb.root, &sb.outside());
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(format!(
            "trap '' XFSZ; ulimit -f {limit_kb}; exec \"$0\" plan \"$@\""
        ))
        .arg(disky_bin())
        .args(args)
        .env("HOME", sb.home())
        .env("XDG_CACHE_HOME", sb.root.join("xdg"))
        .env("XDG_DATA_HOME", sb.root.join("data"))
        .env("UV_CACHE_DIR", sb.root.join("uv"))
        .env("DISKY_CONFIG_PATH", sb.root.join("config/config.toml"))
        .env("DISKY_TEST_FREE_BYTES", BASE_FREE.to_string());
    let out = command.output().unwrap();
    assert_eq!(before, listing(&sb.root, &sb.outside()), "the tree changed");
    out
}

#[test]
fn a_plan_needs_no_space_to_make_and_a_file_that_does_not_fit_leaves_nothing_behind() {
    let sb = Sandbox::new();
    three_folders(&sb);
    sb.scan("home/work");
    let db = sb.db();
    // A process that cannot write a byte beyond 1 KiB to any file: the plan
    // on stdout still comes out, from a folder walk and from a snapshot.
    for source in [vec![], vec!["--snapshot", db.to_str().unwrap()]] {
        let mut args = vec!["--free", "205M", "--format", "json"];
        args.extend(source);
        let out = plan_with_write_limit(&sb, 1, &args);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let (plan, _) =
            assert_plan_text_is_sound(&sb.validator, &String::from_utf8(out.stdout).unwrap());
        assert_eq!(plan.steps.len(), 1);
    }
    // With `--out`, the file does not fit: an error that names the file,
    // exit 3, nothing on stdout, and no file (never a half plan).
    let file = sb.outside().join("plan.json");
    let out = plan_with_write_limit(
        &sb,
        1,
        &[
            "--free",
            "1000G",
            "--out",
            file.to_str().unwrap(),
            "--format",
            "json",
        ],
    );
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(
        out.stdout.is_empty(),
        "no plan is shown when it cannot be kept"
    );
    let error = String::from_utf8(out.stderr).unwrap();
    assert!(error.contains("cannot write the plan to"), "{error}");
    assert!(!file.exists(), "a half plan was left behind");
    // The same with enough room works.
    let out = sb.plan_output(
        Some(BASE_FREE),
        &[
            "--free",
            "1000G",
            "--out",
            file.to_str().unwrap(),
            "--format",
            "json",
        ],
    );
    assert_eq!(out.status.code(), Some(8));
    let (written, _) = common::assert_plan_is_sound(&sb.validator, &file);
    assert_eq!(written.steps.len(), 3);
}

// --- --out ------------------------------------------------------------------------

#[test]
fn out_writes_the_same_plan_and_never_replaces_a_file_or_follows_a_link() {
    let sb = Sandbox::new();
    three_folders(&sb);
    let file = sb.outside().join("plan.json");
    let out = sb.plan_output(
        Some(BASE_FREE),
        &[
            "--free",
            "205M",
            "--out",
            file.to_str().unwrap(),
            "--format",
            "json",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    let (written, _) = common::assert_plan_is_sound(&sb.validator, &file);
    let shown = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
        written.to_json_pretty(),
        shown,
        "stdout and file are the same plan"
    );

    // Again: the file is there. Exit 3, nothing printed, the file as it was.
    let before = fs::read(&file).unwrap();
    let out = sb.plan_output(
        Some(BASE_FREE),
        &["--free", "205M", "--out", file.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("never replaces"));
    assert_eq!(fs::read(&file).unwrap(), before);

    // A link, even a dangling one, is not followed.
    let link = sb.outside().join("link.json");
    let target = sb.outside().join("target.json");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let out = sb.plan_output(
        Some(BASE_FREE),
        &["--free", "205M", "--out", link.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(3));
    assert!(!target.exists());

    // In text mode the note says where the plan went.
    let second = sb.outside().join("again.json");
    let out = sb.plan_output(
        Some(BASE_FREE),
        &[
            "--free",
            "205M",
            "--out",
            second.to_str().unwrap(),
            "--format",
            "text",
        ],
    );
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains(&format!("also written to {}", second.display())));
}

// --- input ---------------------------------------------------------------------------

#[test]
fn with_no_input_flag_it_looks_in_home_right_now_and_says_so() {
    let sb = Sandbox::new();
    let [_, _, large] = three_folders(&sb);
    let (plan, value, code) = sb.plan(BASE_FREE, &["--free", "205M"]);
    assert_eq!(code, 0);
    assert_eq!(step_paths(&plan), [large.to_str().unwrap()]);
    assert_eq!(value["source"]["kind"], "walk");
    assert_eq!(value["source"]["root"], sb.home().to_str().unwrap());
    assert!(value["source"]["entries_seen"].as_u64().unwrap() > 5);
    let out = sb.plan_output(Some(BASE_FREE), &["--free", "205M", "--format", "text"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("just now"), "{text}");
    assert!(text.contains("nothing was stored"), "{text}");
    // --root narrows the look, and the volume is the one holding it.
    let root = sb.work().join("small");
    let (plan, value, _) = sb.plan(
        BASE_FREE,
        &["--free", "1000G", "--root", root.to_str().unwrap()],
    );
    assert_eq!(plan.steps.len(), 1);
    assert_eq!(value["goal"]["volume"], root.to_str().unwrap());
    // --snapshot and --root together are a usage error.
    let out = sb.plan_output(
        Some(BASE_FREE),
        &["--free", "1G", "--root", "/x", "--snapshot", "@latest"],
    );
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn a_diskyignore_in_the_searched_folder_and_exclude_apply_to_the_walk() {
    let sb = Sandbox::new();
    let kept = sb.rebuilt("home/work/hold-me/node_modules", 2 * MIB);
    let ok = sb.rebuilt("home/work/ok/node_modules", MIB);
    sb.file("home/work/.diskyignore", b"hold-me\n");
    let (plan, value, code) = sb.plan(
        BASE_FREE,
        &["--free", "1000G", "--root", sb.work().to_str().unwrap()],
    );
    assert_eq!(code, 8);
    assert_eq!(step_paths(&plan), [ok.to_str().unwrap()]);
    assert_eq!(kept_reason(&value, &kept), Some("excluded"));
}

// --- the walk and a snapshot find the same candidates ----------------------------------

/// The plan reduced to what has to be equal between a walk and a snapshot of
/// the same tree: the steps in order with what each adds, what was left out and
/// why, and what was kept and why.
#[derive(Debug, PartialEq, Eq)]
struct Judged {
    steps: Vec<(String, u64)>,
    left_out: std::collections::BTreeSet<(String, String)>,
    kept: std::collections::BTreeSet<(String, String)>,
}

fn judged(value: &Value, plan: &Plan) -> Judged {
    let pairs = |key: &str, reason_key: &str| -> std::collections::BTreeSet<(String, String)> {
        value[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["path"].as_str().unwrap().to_string(),
                    e[reason_key].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    Judged {
        steps: plan
            .steps
            .iter()
            .map(|s| (s.hit.path.clone(), s.adds_expected_freed_bytes.unwrap()))
            .collect(),
        left_out: pairs("left_out", "reason"),
        kept: pairs("kept", "reason"),
    }
}

/// What the snapshot lists that the walk, by design, does not: anything INSIDE a
/// folder that passed every check (a step, or left out). Such a folder is
/// removed whole and the walk does not enter it, so a `node_modules` inside an
/// npm `node_modules`, a `build` inside a cargo `target`, are not looked at; a
/// snapshot knows every folder and lists them (kept, or left out as inside).
fn without_what_is_inside_a_candidate(mut judged: Judged, candidates: &[String]) -> Judged {
    let inside = |path: &str| {
        candidates
            .iter()
            .any(|candidate| path.starts_with(&format!("{candidate}/")))
    };
    judged.kept.retain(|(path, _)| !inside(path));
    judged.left_out.retain(|(path, _)| !inside(path));
    judged
}

#[test]
fn the_walk_finds_what_a_snapshot_of_the_same_tree_finds() {
    let sb = Sandbox::new();
    // Folders a person made that happen to be called like a target (`build`,
    // `dist`, `target`) and hold projects: kept as themselves, searched inside.
    let under_build = sb.rebuilt("home/work/build/app/node_modules", 6 * MIB);
    let under_dist = sb.rebuilt("home/work/dist/a/b/node_modules", 3 * MIB);
    let under_target = sb.rebuilt("home/work/target/x/node_modules", 2 * MIB);
    let nested_kept = sb.rebuilt("home/work/build/inner/build/deep/node_modules", MIB);
    // A step with noise inside it: nested `node_modules` (npm's own).
    let proj = sb.rebuilt("home/work/proj/node_modules", 4 * MIB);
    sb.file("home/work/proj/node_modules/pk/node_modules/f.js", b"x");
    // Kept as unknown origin, with a nested one inside it.
    let mystery = sb.mystery("home/work/mystery/node_modules", 2 * MIB);
    sb.file("home/work/mystery/node_modules/pk/node_modules/f.js", b"x");
    // Excluded, by file; and a person's folder holding an excluded one.
    let excluded = sb.rebuilt("home/work/keepme/node_modules", 2 * MIB);
    sb.file("home/work/.diskyignore", b"keepme\n");
    let holds_excluded = sb.rebuilt("home/work/dist/c/node_modules", MIB);
    // Places cleanup never touches: not candidates in either.
    sb.file(
        "home/work/venv/lib/python3.12/site-packages/pkg/build/x.py",
        b"x",
    );
    // A link named like a target is not a folder.
    fs::create_dir_all(sb.work().join("links")).unwrap();
    std::os::unix::fs::symlink(&proj, sb.work().join("links/node_modules")).unwrap();
    // Tracked by git, with an untracked project inside.
    let tracked = git_works().then(|| {
        let ui = sb.rebuilt("home/work/repo/build/ui/node_modules", 2 * MIB);
        sb.file("home/work/repo/build/out.txt", b"committed");
        fs::write(
            sb.home().join(".gitconfig"),
            "[user]\n\tname = t\n\temail = t@example.com\n[commit]\n\tgpgsign = false\n",
        )
        .unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", "build/out.txt"],
            vec!["commit", "-q", "-m", "first"],
        ] {
            common::quiet_gitconfig(&sb.home());
            let out = common::git_command()
                .args(&args)
                .current_dir(sb.work().join("repo"))
                .env("HOME", sb.home())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        }
        ui
    });
    if tracked.is_none() {
        common::tool_missing("git", &["git"], "is not installed: no tracked-files trap");
    }
    sb.scan("home/work");
    let db = sb.db();
    let root = sb.work();

    let mut expected_steps = vec![
        &under_build,
        &under_dist,
        &under_target,
        &nested_kept,
        &proj,
        &holds_excluded,
    ];
    if let Some(ui) = &tracked {
        expected_steps.push(ui);
    }
    for (free, goal) in [
        (BASE_FREE, "1000G"),
        (BASE_FREE, "206M"),
        (BASE_FREE, "212M"),
    ] {
        let (walk_plan, walk_value, walk_code) =
            sb.plan(free, &["--free", goal, "--root", root.to_str().unwrap()]);
        let (snap_plan, snap_value, snap_code) =
            sb.plan(free, &["--free", goal, "--snapshot", db.to_str().unwrap()]);
        assert_eq!(walk_code, snap_code, "{goal}");
        let walked = judged(&walk_value, &walk_plan);
        let candidates: Vec<String> = walked
            .steps
            .iter()
            .map(|(path, _)| path.clone())
            .chain(walked.left_out.iter().map(|(path, _)| path.clone()))
            .collect();
        let snapped =
            without_what_is_inside_a_candidate(judged(&snap_value, &snap_plan), &candidates);
        assert_eq!(walked, snapped, "goal {goal}");
        if goal == "1000G" {
            // Out of reach: every folder that can help is a step, wherever it is.
            let mut got: Vec<&str> = step_paths(&walk_plan);
            got.sort();
            let mut want: Vec<&str> = expected_steps.iter().map(|p| p.to_str().unwrap()).collect();
            want.sort();
            assert_eq!(got, want);
            for (path, reason) in [
                (&mystery, "unknown_origin"),
                (&excluded, "excluded"),
                (&sb.work().join("build"), "unknown_origin"),
                (&sb.work().join("dist"), "unknown_origin"),
                (&sb.work().join("target"), "unknown_origin"),
            ] {
                assert_eq!(kept_reason(&walk_value, path), Some(reason), "{path:?}");
            }
            // Kept inside a kept folder: found by the walk too.
            assert_eq!(
                kept_reason(&walk_value, &mystery.join("pk/node_modules")),
                Some("unknown_origin")
            );
            assert_eq!(
                kept_reason(&walk_value, &sb.work().join("build/inner/build")),
                Some("unknown_origin")
            );
            if tracked.is_some() {
                assert!(kept_reason(&walk_value, &sb.work().join("repo/build")).is_some());
            }
            // The noise inside a step is not looked at by the walk, and is kept
            // by the snapshot: the one difference (also for a folder left out).
            let noise = proj.join("pk/node_modules");
            assert_eq!(kept_reason(&walk_value, &noise), None);
            assert!(kept_reason(&snap_value, &noise).is_some());
        }
    }
}

// --- a kept folder with thousands of folders inside -------------------------------------

/// A pnpm project: `node_modules` that npm did not make (kept), and one
/// `node_modules` inside `.pnpm/<package>` for every package installed, in a
/// repository. The walk and a snapshot keep the same folders, the JSON holds all
/// of them, and the text names three and counts the rest. (That git is asked per
/// level and not per folder is counted in calls by a unit test of
/// `cleanup_paths`: no wall time is compared here.)
#[test]
fn a_kept_folder_with_hundreds_of_folders_inside_is_one_short_line_in_the_text_and_all_in_the_json()
{
    const NESTED: usize = 300;
    let sb = Sandbox::new();
    let project = sb.work().join("app");
    let nm = sb.mystery("home/work/app/node_modules", 1024);
    for n in 0..NESTED {
        sb.file(
            &format!("home/work/app/node_modules/.pnpm/p{n}@1/node_modules/p{n}/package.json"),
            b"{}",
        );
    }
    sb.file("home/work/app/package.json", b"{}");
    sb.file("home/work/app/pnpm-lock.yaml", b"lockfileVersion: '9.0'\n");
    if git_works() {
        fs::write(
            sb.home().join(".gitconfig"),
            "[user]\n\tname = t\n\temail = t@example.com\n[commit]\n\tgpgsign = false\n",
        )
        .unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", "-A"],
            vec!["commit", "-q", "-m", "i"],
        ] {
            common::quiet_gitconfig(&sb.home());
            let out = common::git_command()
                .args(&args)
                .current_dir(&project)
                .env("HOME", sb.home())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        }
    }
    sb.scan("home/work");
    let root = sb.work();
    let (walk_plan, walk_value, _) = sb.plan(
        BASE_FREE,
        &["--free", "1000G", "--root", root.to_str().unwrap()],
    );
    let (snap_plan, snap_value, _) = sb.plan(
        BASE_FREE,
        &["--free", "1000G", "--snapshot", sb.db().to_str().unwrap()],
    );
    let walked = judged(&walk_value, &walk_plan);
    let snapped = judged(&snap_value, &snap_plan);
    assert_eq!(walked, snapped);
    let kept = walk_value["kept"].as_array().unwrap();
    assert_eq!(kept.len(), NESTED + 1, "the folder and every one inside it");
    assert!(kept_reason(&walk_value, &nm).is_some());
    let out = sb.plan_output(
        Some(BASE_FREE),
        &[
            "--free",
            "1000G",
            "--root",
            root.to_str().unwrap(),
            "--format",
            "text",
        ],
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains(&format!(
            "and {} more (all in the JSON plan)",
            NESTED + 1 - 3
        )),
        "{text}"
    );
    assert!(
        text.lines().count() < 30,
        "{} lines:\n{text}",
        text.lines().count()
    );
}

// --- folders that cannot be read --------------------------------------------------------

/// Restores the permissions of a folder when dropped, so the sandbox can be removed.
struct Locked(PathBuf);

impl Drop for Locked {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

fn lock(folder: &Path) -> Locked {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(folder, fs::Permissions::from_mode(0o000)).unwrap();
    Locked(folder.to_path_buf())
}

#[test]
fn a_folder_that_cannot_be_read_is_counted_named_and_said_in_the_text() {
    if fs::read_dir("/root").is_ok() || unsafe { libc::geteuid() } == 0 {
        common::skip("this user can read every folder (root): nothing is unreadable");
        return;
    }
    let sb = Sandbox::new();
    let ok = sb.rebuilt("home/work/ok/node_modules", MIB);
    sb.rebuilt("home/work/locked/node_modules", 5 * MIB);
    sb.rebuilt("home/work/deep/also-locked/node_modules", 5 * MIB);
    let _a = lock(&sb.work().join("locked"));
    let _b = lock(&sb.work().join("deep/also-locked"));
    let (plan, value, code) = sb.plan(BASE_FREE, &["--free", "1000G"]);
    assert_eq!(code, 8);
    assert_eq!(step_paths(&plan), [ok.to_str().unwrap()]);
    assert_eq!(value["source"]["unreadable_folders"], 2, "{value}");
    let examples: Vec<&str> = value["source"]["unreadable_examples"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap())
        .collect();
    assert_eq!(
        examples,
        [
            sb.work().join("deep/also-locked").to_str().unwrap(),
            sb.work().join("locked").to_str().unwrap()
        ],
        "named, in path order"
    );
    let out = sb.plan_output(Some(BASE_FREE), &["--free", "1000G", "--format", "text"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("WARNING: 2 folder(s) could not be read")
            && text.contains("more space may be there than this plan counts")
            && text.contains(sb.work().join("locked").to_str().unwrap()),
        "{text}"
    );
    // Nothing unreadable: the count is 0 and the text has no warning.
    drop((_a, _b));
    let (_, value, _) = sb.plan(BASE_FREE, &["--free", "1000G"]);
    assert_eq!(value["source"]["unreadable_folders"], 0);
    assert!(value["source"]["unreadable_examples"]
        .as_array()
        .unwrap()
        .is_empty());
    let out = sb.plan_output(Some(BASE_FREE), &["--free", "1000G", "--format", "text"]);
    // (Another warning, about processes disky may not inspect, is not this one.)
    assert!(!String::from_utf8(out.stdout)
        .unwrap()
        .contains("could not be read"));
}

#[test]
fn a_plan_from_a_snapshot_says_the_scan_does_not_record_what_it_could_not_read() {
    let sb = Sandbox::new();
    sb.rebuilt("home/work/ok/node_modules", MIB);
    sb.scan("home/work");
    let db = sb.db();
    let out = sb.plan_output(
        Some(BASE_FREE),
        &[
            "--free",
            "1000G",
            "--snapshot",
            db.to_str().unwrap(),
            "--format",
            "text",
        ],
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("a snapshot does not record the folders the scan could not read"),
        "{text}"
    );
}

// --- nothing in the plan is more than needed ----------------------------------------------

#[test]
fn a_hard_linked_pair_that_reaches_the_goal_alone_leaves_the_bigger_folder_out() {
    let sb = Sandbox::new();
    // p and q are both links of one 4 MiB file; `big` has 2 MiB of its own; `m`
    // is small and shares a file with `big` and with `p`. Each of m, big alone
    // is no use once p and q go.
    let big = sb.rebuilt("home/work/big/node_modules", 2 * MIB);
    let m = sb.rebuilt("home/work/m/node_modules", 1024);
    let p = sb.rebuilt_empty("home/work/p/node_modules");
    let q = sb.rebuilt_empty("home/work/q/node_modules");
    fs::write(p.join("one.bin"), vec![9u8; (4 * MIB) as usize]).unwrap();
    fs::hard_link(p.join("one.bin"), q.join("one.bin")).unwrap();
    fs::write(big.join("link-bm"), vec![5u8; 8192]).unwrap();
    fs::hard_link(big.join("link-bm"), m.join("link-bm")).unwrap();
    fs::write(m.join("link-mp"), vec![6u8; 8192]).unwrap();
    fs::hard_link(m.join("link-mp"), p.join("link-mp")).unwrap();
    let (plan, value, code) = sb.plan(BASE_FREE - MIB, &["--free", "202M"]);
    assert_eq!(code, 0, "{value}");
    let mut steps: Vec<&str> = step_paths(&plan);
    steps.sort();
    assert_eq!(
        steps,
        [p.to_str().unwrap(), q.to_str().unwrap()],
        "p and q reach 3 MiB alone: {value}"
    );
    let mut dropped = left_out_of(&value, "goal_reached");
    dropped.sort();
    assert_eq!(dropped, [big.to_str().unwrap(), m.to_str().unwrap()]);
    // The first of the pair adds little (its own blocks: the file it shares with
    // q counts at q), and no step that adds something carries the note "frees
    // nothing alone".
    assert!(adds_of(&plan)[0] < 64 * 1024, "{:?}", adds_of(&plan));
    let out = sb.plan_output(
        Some(BASE_FREE - MIB),
        &["--free", "202M", "--format", "text"],
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains("frees nothing alone"), "{text}");
}

// --- bad input --------------------------------------------------------------------------

#[test]
fn a_bad_or_absurd_size_is_a_usage_error_and_a_huge_one_is_out_of_reach() {
    let sb = Sandbox::new();
    three_folders(&sb);
    for bad in [
        "30",
        "0G",
        "-5G",
        "abc",
        "1.5X",
        "",
        "99999999999G",
        "99999999999999999999.5G",
        "G",
    ] {
        let out = sb.plan_output(Some(BASE_FREE), &["--free", bad]);
        assert_eq!(out.status.code(), Some(2), "--free {bad:?}: {out:?}");
        assert!(out.stdout.is_empty(), "--free {bad:?}");
    }
    let out = sb.plan_output(Some(BASE_FREE), &[]);
    assert_eq!(out.status.code(), Some(2), "--free is required");
    // Bigger than the volume itself: out of reach, and it says so.
    let out = sb.plan_output(Some(BASE_FREE), &["--free", "8000000G", "--format", "text"]);
    assert_eq!(out.status.code(), Some(8));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("bigger than the whole volume"), "{text}");
    // Fractions and the unit spellings parse as in `guard`.
    let (plan, _, _) = sb.plan(BASE_FREE, &["--free", "200.5MiB"]);
    assert_eq!(plan.goal.unwrap().free_wanted_bytes, 200 * MIB + MIB / 2);
}

#[test]
fn a_missing_root_is_not_found_and_a_missing_snapshot_too() {
    let sb = Sandbox::new();
    let out = sb.plan_output(
        Some(BASE_FREE),
        &["--free", "1G", "--root", "/definitely/not/here"],
    );
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    let out = sb.plan_output(
        Some(BASE_FREE),
        &["--free", "1G", "--snapshot", "/definitely/not/here.db"],
    );
    assert_ne!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
}

// --- the contract ---------------------------------------------------------------------

#[test]
fn schema_lists_the_command_the_goal_and_exit_8() {
    let sb = Sandbox::new();
    let out = sb.command().arg("schema").output().unwrap();
    let schema: Value = serde_json::from_slice(&out.stdout).unwrap();
    let text = schema.to_string();
    assert!(
        text.contains("plan --free"),
        "`disky schema` lists `plan --free`"
    );
    let codes = schema["errors"].as_array().unwrap();
    let eight = codes.iter().find(|e| e["code"] == 8).expect("exit 8");
    assert_eq!(eight["slug"], "out-of-reach");
    assert_eq!(eight["state"], true);
    let out = sb.command().args(["schema", "--plan"]).output().unwrap();
    let plan_schema: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(plan_schema["properties"].get("goal").is_some());
    assert!(plan_schema["properties"].get("left_out").is_some());
}

#[test]
fn a_cleanup_plan_is_still_the_plan_it_was() {
    let sb = Sandbox::new();
    three_folders(&sb);
    sb.scan("home/work");
    let file = sb.outside().join("cleanup-plan.json");
    let out = sb
        .command()
        .args(["cleanup", "--format", "json", "--snapshot"])
        .arg(sb.db())
        .arg("--plan")
        .arg(&file)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let (plan, value) = common::assert_plan_is_sound(&sb.validator, &file);
    assert!(plan.goal.is_none() && plan.left_out.is_none());
    assert!(value.get("goal").is_none() && value.get("left_out").is_none());
    assert_eq!(plan.steps.len(), 3);
    assert!(plan
        .steps
        .iter()
        .all(|s| s.adds_expected_freed_bytes.is_none()));
}

#[test]
fn plan_has_no_apply_and_no_way_to_delete() {
    let sb = Sandbox::new();
    let folders = three_folders(&sb);
    for flag in ["--apply", "--reversible"] {
        let out = sb.plan_output(Some(BASE_FREE), &["--free", "205M", flag]);
        assert_eq!(out.status.code(), Some(2), "{flag}: {out:?}");
    }
    for f in &folders {
        assert!(f.exists());
    }
    // The ndjson form is one plan on one line.
    let out = sb.plan_output(Some(BASE_FREE), &["--free", "205M", "--format", "ndjson"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.lines().count(), 1);
    Plan::parse(text.as_bytes()).unwrap();
}

/// Stdin is not read: a plan run with a closed stdin works the same.
#[test]
fn a_plan_does_not_read_stdin() {
    let sb = Sandbox::new();
    three_folders(&sb);
    let mut child = sb
        .command()
        .args(["plan", "--free", "205M", "--format", "json"])
        .env("DISKY_TEST_FREE_BYTES", BASE_FREE.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin.write_all(b"/home/x/node_modules\0");
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
}
