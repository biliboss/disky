//! `disky cleanup` shows the space a delete is expected to give back
//! (`expected_freed_bytes`) next to what the files claim (`bytes`).
//!
//! The tests that run everywhere: a sparse file, hard links inside one folder,
//! across two candidates and to a file outside, the guard's `--raw` number, the
//! plan. The tests with REAL APFS clones (`cp -c`) run on macOS only; elsewhere
//! they print a SKIPPED line, which the CI shows in the job summary. On macOS
//! they print what they measured (RAN lines), so a run says what the numbers
//! were and not only that they passed.
//!
//! Everything happens inside a throwaway folder: HOME, caches and config too.

mod common;

use disky::plan::Plan;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn disky_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_disky"))
}

const MIB: u64 = 1 << 20;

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

    fn work(&self) -> PathBuf {
        self.root.join("home/work")
    }

    fn disky(&self) -> Command {
        let mut command = Command::new(disky_bin());
        command
            .env("HOME", self.root.join("home"))
            .env("XDG_CACHE_HOME", self.root.join("xdg"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("UV_CACHE_DIR", self.root.join("uv"))
            .env("DISKY_CONFIG_PATH", self.root.join("config/config.toml"))
            .env_remove("DISKY_FORMAT")
            .env_remove("DISKY_SNAPSHOT");
        command
    }

    /// `<work>/<project>/node_modules`, with the files npm leaves (so that
    /// disky labels it `rebuilt`) and nothing else; the caller adds files.
    fn candidate(&self, project: &str) -> PathBuf {
        self.candidate_under(&self.work(), project)
    }

    fn candidate_under(&self, base: &Path, project: &str) -> PathBuf {
        let project_dir = base.join(project);
        let folder = project_dir.join("node_modules");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(".package-lock.json"), "{}").unwrap();
        fs::write(project_dir.join("package.json"), "{}").unwrap();
        fs::write(project_dir.join("package-lock.json"), "{}").unwrap();
        folder
    }

    fn scan(&self) -> PathBuf {
        let db = self.root.join("snap.db");
        let out = self
            .disky()
            .arg("scan")
            .arg(self.work())
            .arg("--db")
            .arg(&db)
            .output()
            .unwrap();
        assert!(out.status.success(), "scan: {out:?}");
        db
    }

    /// `cleanup --path P… --format json` plus `extra`.
    fn cleanup_paths(&self, folders: &[&Path], extra: &[&str]) -> Output {
        let mut command = self.disky();
        command.args(["cleanup", "--format", "json"]);
        for f in folders {
            command.arg("--path").arg(f);
        }
        command.args(extra).output().unwrap()
    }

    fn json(&self, folders: &[&Path], extra: &[&str]) -> Value {
        let out = self.cleanup_paths(folders, extra);
        assert!(out.status.success(), "cleanup {extra:?}: {out:?}");
        serde_json::from_slice(&out.stdout).expect("cleanup prints JSON")
    }
}

/// Bytes that no file system compresses or dedups.
fn noise(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn expected_of(report: &Value, path: &Path) -> Option<u64> {
    record(report, path)["expected_freed_bytes"].as_u64()
}

fn record<'a>(report: &'a Value, path: &Path) -> &'a Value {
    report["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["path"] == path.to_str().unwrap())
        .unwrap_or_else(|| panic!("no record for {}: {report}", path.display()))
}

fn total_of(report: &Value) -> u64 {
    report["expected_freed_bytes"]
        .as_u64()
        .unwrap_or_else(|| panic!("the total is unknown: {report}"))
}

fn assert_between(what: &str, got: u64, low: u64, high: u64) {
    assert!(
        (low..=high).contains(&got),
        "{what}: {got} is not between {low} and {high}"
    );
}

// ───────────────────────── everywhere: sparse and hard links ─────────────────

#[test]
fn a_sparse_file_claims_its_size_and_frees_the_blocks_it_takes() {
    let sb = Sandbox::new();
    let folder = sb.candidate("app");
    let hole = fs::File::create(folder.join("hole.bin")).unwrap();
    hole.set_len(5 << 30).unwrap();
    drop(hole);
    fs::write(folder.join("real.bin"), noise(2 << 20)).unwrap();

    let db = sb.scan();
    let out = sb
        .disky()
        .args(["cleanup", "--format", "json", "--snapshot"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let hit = record(&report, &folder);
    assert!(
        hit["bytes"].as_u64().unwrap() >= 5 << 30,
        "`bytes` keeps meaning what the snapshot says: {hit}"
    );
    let freed = hit["expected_freed_bytes"].as_u64().unwrap();
    assert_between("sparse folder frees its blocks", freed, 2 * MIB, 3 * MIB);
    assert_eq!(total_of(&report), freed);
    assert_eq!(report["summary"][0]["expected_freed_bytes"], freed);
    common::ran("a 5 GiB sparse file is claimed in full and counted by its blocks");
}

#[test]
fn a_hard_link_to_a_file_outside_frees_nothing_for_that_file() {
    let sb = Sandbox::new();
    let folder = sb.candidate("app");
    let outside = sb.work().join("outside.bin");
    fs::write(&outside, noise(4 << 20)).unwrap();
    fs::hard_link(&outside, folder.join("linked.bin")).unwrap();
    fs::write(folder.join("own.bin"), noise(MIB as usize)).unwrap();

    let report = sb.json(&[&folder], &[]);
    let freed = expected_of(&report, &folder).unwrap();
    assert_between("only its own file frees", freed, MIB, MIB + 64 * 1024);
    // Measured at listing, the folder holds the linked file in no way: it is
    // `bytes` too (blocks, a file linked from outside not counted).
    assert_eq!(record(&report, &folder)["bytes"].as_u64().unwrap(), freed);
}

#[test]
fn hard_links_between_two_candidates_free_the_file_once_and_only_together() {
    let sb = Sandbox::new();
    let one = sb.candidate("one");
    let two = sb.candidate("two");
    fs::write(one.join("shared.bin"), noise(4 << 20)).unwrap();
    fs::hard_link(one.join("shared.bin"), two.join("shared.bin")).unwrap();

    // Dry run: a folder alone frees nothing of it, together they free it once.
    let report = sb.json(&[&one, &two], &[]);
    for folder in [&one, &two] {
        assert_between("alone", expected_of(&report, folder).unwrap(), 0, 64 * 1024);
    }
    assert_between("together", total_of(&report), 4 * MIB, 4 * MIB + 128 * 1024);
    assert_eq!(
        report["summary"][0]["expected_freed_bytes"],
        total_of(&report)
    );

    // What `--raw` prints is the guard hooks' freed bytes: the honest total.
    let raw = sb.cleanup_paths(&[&one, &two], &["--raw"]);
    let printed: u64 = String::from_utf8_lossy(&raw.stdout).trim().parse().unwrap();
    assert_eq!(printed, total_of(&report));

    // --apply: measured right before each removal, so the first folder frees
    // about nothing and the second the file; the run adds up to the total.
    let applied = sb.json(&[&one, &two], &["--apply"]);
    assert_eq!(applied["applied"], true);
    let mut each: Vec<u64> = [&one, &two]
        .iter()
        .map(|f| expected_of(&applied, f).unwrap())
        .collect();
    each.sort_unstable();
    assert!(each[0] <= 64 * 1024, "{each:?}");
    assert!(each[1] >= 4 * MIB, "{each:?}");
    assert_eq!(total_of(&applied), each[0] + each[1]);
    assert_between(
        "the run frees the file once",
        total_of(&applied),
        4 * MIB,
        4 * MIB + 128 * 1024,
    );
    assert!(!one.exists() && !two.exists());
}

#[test]
fn hard_links_in_one_folder_count_once() {
    let sb = Sandbox::new();
    let folder = sb.candidate("app");
    fs::write(folder.join("a.bin"), noise(2 << 20)).unwrap();
    fs::hard_link(folder.join("a.bin"), folder.join("b.bin")).unwrap();
    let report = sb.json(&[&folder], &[]);
    assert_between(
        "one file, two names",
        expected_of(&report, &folder).unwrap(),
        2 * MIB,
        2 * MIB + 64 * 1024,
    );
}

#[test]
fn an_empty_candidate_frees_what_its_folders_take_and_text_shows_both_numbers() {
    let sb = Sandbox::new();
    let folder = sb.candidate("app");
    let report = sb.json(&[&folder], &[]);
    let freed = expected_of(&report, &folder).unwrap();
    assert!(freed <= 64 * 1024, "{freed}");

    let out = sb
        .disky()
        .args(["cleanup", "--format", "text", "--path"])
        .arg(&folder)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    for part in [
        "SIZE",
        "FREES",
        "if only that folder goes",
        "if all the folders listed go",
        "estimate, not a promise",
    ] {
        assert!(text.contains(part), "{part:?} missing from:\n{text}");
    }
}

#[test]
fn the_plan_carries_the_numbers_and_its_total_is_not_the_sum() {
    let sb = Sandbox::new();
    let one = sb.candidate("one");
    let two = sb.candidate("two");
    fs::write(one.join("shared.bin"), noise(3 << 20)).unwrap();
    fs::hard_link(one.join("shared.bin"), two.join("shared.bin")).unwrap();
    fs::write(two.join("own.bin"), noise(MIB as usize)).unwrap();
    let plan_file = sb.root.join("plan.json");
    sb.json(&[&one, &two], &["--plan", plan_file.to_str().unwrap()]);

    let text = fs::read(&plan_file).unwrap();
    let plan = Plan::parse(&text).unwrap();
    assert_eq!(plan.steps.len(), 2);
    // Biggest first by what it frees: `two` (its own MiB), then `one`.
    assert_eq!(plan.steps[0].hit.path, two.to_str().unwrap());
    let freed: Vec<u64> = plan
        .steps
        .iter()
        .map(|s| s.hit.expected_freed_bytes.unwrap())
        .collect();
    assert_between("two alone", freed[0], MIB, MIB + 64 * 1024);
    assert_between("one alone", freed[1], 0, 64 * 1024);
    let total = plan.totals.expected_freed_bytes.unwrap();
    assert_between("both", total, 4 * MIB, 4 * MIB + 128 * 1024);
    assert!(total > freed[0] + freed[1], "the total is not the sum");

    // The reader checks the relations it can: a total below one step is refused.
    let mut broken: Value = serde_json::from_slice(&text).unwrap();
    broken["totals"]["expected_freed_bytes"] = Value::from(0);
    let err = Plan::parse(broken.to_string().as_bytes()).unwrap_err();
    assert!(err.to_string().contains("expected_freed_bytes"), "{err}");
    let mut missing: Value = serde_json::from_slice(&text).unwrap();
    missing["steps"][0]
        .as_object_mut()
        .unwrap()
        .remove("expected_freed_bytes");
    assert!(Plan::parse(missing.to_string().as_bytes()).is_err());
}

#[test]
fn the_time_to_measure_a_hundred_thousand_small_files_is_reported() {
    // Not an assertion on speed (runners differ): the line is in the CI notes.
    // 20 folders x 5000 files, in a throwaway folder.
    let sb = Sandbox::new();
    let folder = sb.candidate("big");
    for d in 0..20 {
        let sub = folder.join(format!("pkg{d}"));
        fs::create_dir_all(&sub).unwrap();
        for f in 0..5000 {
            fs::write(sub.join(format!("f{f}.js")), b"x").unwrap();
        }
    }
    let started = std::time::Instant::now();
    let report = sb.json(&[&folder], &[]);
    let took = started.elapsed();
    assert_eq!(record(&report, &folder)["files"], 100_000 + 1);
    common::ran(&format!(
        "cleanup --path of one folder with 100001 small files, listing and measuring: {:.2} s",
        took.as_secs_f64()
    ));
}

// ───────────────────────────── macOS: real APFS clones ───────────────────────

/// `cp -c`: a clone made by the system, the way Chrome and `cp -c` make them.
/// `false` (and a note) when this machine cannot, which in CI is a failure.
fn clone_file(from: &Path, to: &Path) -> bool {
    let done = Command::new("cp")
        .arg("-c")
        .arg(from)
        .arg(to)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !done {
        common::tool_missing("cp -c", &["cp -c"], "cannot clone here (APFS needed)");
    }
    done
}

fn on_macos(test: &str) -> bool {
    if cfg!(target_os = "macos") {
        true
    } else {
        common::skip(&format!("{test}: APFS clones exist on macOS only"));
        false
    }
}

const CLONE: u64 = 16 * MIB;
/// Folders, lockfiles and the like take a few blocks.
const SLACK: u64 = 128 * 1024;

fn note_numbers(case: &str, report: &Value, folders: &[(&str, &Path)]) {
    let mut line = format!("clone case `{case}`:");
    for (name, folder) in folders {
        line += &format!(
            " {name} bytes={} frees={:?};",
            record(report, folder)["bytes"],
            expected_of(report, folder)
        );
    }
    line += &format!(" total frees={}", report["expected_freed_bytes"]);
    common::ran(&line);
}

/// One clone is a candidate, the original is not: deleting it frees ~0 although
/// it claims (and has) 16 MiB of blocks.
#[test]
fn one_clone_as_candidate_with_the_original_outside_frees_about_nothing() {
    if !on_macos("one clone as candidate") {
        return;
    }
    let sb = Sandbox::new();
    let original = sb.work().join("original.bin");
    fs::write(&original, noise(CLONE as usize)).unwrap();
    let copy = sb.candidate("app");
    if !clone_file(&original, &copy.join("big.bin")) {
        return;
    }
    let report = sb.json(&[&copy], &[]);
    note_numbers("clone, original outside", &report, &[("clone", &copy)]);
    assert!(record(&report, &copy)["bytes"].as_u64().unwrap() >= CLONE);
    assert_between(
        "clone alone",
        expected_of(&report, &copy).unwrap(),
        0,
        SLACK,
    );
    assert_between("total", total_of(&report), 0, SLACK);
}

/// Two clones of one file are the candidates, the original stays: still ~0.
/// With the original also a candidate (or gone) the data is freed, once.
#[test]
fn clones_free_the_data_only_when_every_copy_goes() {
    if !on_macos("clones together") {
        return;
    }
    let sb = Sandbox::new();
    let original = sb.candidate("original");
    fs::write(original.join("big.bin"), noise(CLONE as usize)).unwrap();
    let one = sb.candidate("one");
    let two = sb.candidate("two");
    if !clone_file(&original.join("big.bin"), &one.join("big.bin")) {
        return;
    }
    clone_file(&original.join("big.bin"), &two.join("big.bin"));

    // The original is not a candidate: three copies, two go.
    let report = sb.json(&[&one, &two], &[]);
    note_numbers(
        "two clones, original stays",
        &report,
        &[("one", &one), ("two", &two)],
    );
    for f in [&one, &two] {
        assert_between("alone", expected_of(&report, f).unwrap(), 0, SLACK);
    }
    assert_between("two of three copies", total_of(&report), 0, SLACK);

    // All three go: each alone still ~0, together the data once.
    let report = sb.json(&[&original, &one, &two], &[]);
    note_numbers(
        "all three copies",
        &report,
        &[("original", &original), ("one", &one), ("two", &two)],
    );
    for f in [&original, &one, &two] {
        assert_between("alone", expected_of(&report, f).unwrap(), 0, SLACK);
    }
    assert_between("all copies", total_of(&report), CLONE, CLONE + 3 * SLACK);
    assert_eq!(
        report["summary"][0]["expected_freed_bytes"],
        report["expected_freed_bytes"]
    );

    // The original is gone: the two clones are all the copies there are.
    fs::remove_dir_all(&original).unwrap();
    let report = sb.json(&[&one, &two], &[]);
    note_numbers(
        "two clones, original deleted",
        &report,
        &[("one", &one), ("two", &two)],
    );
    for f in [&one, &two] {
        assert_between("alone", expected_of(&report, f).unwrap(), 0, SLACK);
    }
    assert_between(
        "the last two copies",
        total_of(&report),
        CLONE,
        CLONE + 2 * SLACK,
    );
}

/// A clone changed after cloning: its own blocks (1 MiB of 16) are what a
/// delete of it gives back; the rest it still shares with the original.
#[test]
fn a_modified_clone_frees_only_the_blocks_that_are_its_own() {
    if !on_macos("modified clone") {
        return;
    }
    let sb = Sandbox::new();
    let original = sb.work().join("original.bin");
    fs::write(&original, noise(CLONE as usize)).unwrap();
    let copy = sb.candidate("app");
    let file = copy.join("big.bin");
    if !clone_file(&original, &file) {
        return;
    }
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = fs::OpenOptions::new().write(true).open(&file).unwrap();
        f.seek(SeekFrom::Start(4 * MIB)).unwrap();
        f.write_all(&noise(MIB as usize)).unwrap();
        f.sync_all().unwrap();
    }
    let report = sb.json(&[&copy], &[]);
    note_numbers(
        "modified clone, original outside",
        &report,
        &[("clone", &copy)],
    );
    assert_between(
        "the 1 MiB it changed",
        expected_of(&report, &copy).unwrap(),
        MIB,
        MIB + SLACK,
    );
    assert!(record(&report, &copy)["bytes"].as_u64().unwrap() >= CLONE);
}

/// A clone of a clone: three files, one data stream. Two of them going frees
/// nothing; all three free it once.
#[test]
fn a_clone_of_a_clone_is_one_more_copy_of_the_same_data() {
    if !on_macos("clone of a clone") {
        return;
    }
    let sb = Sandbox::new();
    let original = sb.candidate("original");
    fs::write(original.join("big.bin"), noise(CLONE as usize)).unwrap();
    let first = sb.candidate("first");
    let second = sb.candidate("second");
    if !clone_file(&original.join("big.bin"), &first.join("big.bin")) {
        return;
    }
    clone_file(&first.join("big.bin"), &second.join("big.bin"));

    let report = sb.json(&[&first, &second], &[]);
    note_numbers(
        "clone and clone of the clone, original stays",
        &report,
        &[("first", &first), ("second", &second)],
    );
    assert_between("two of three", total_of(&report), 0, SLACK);

    let report = sb.json(&[&second], &[]);
    assert_between("the clone of the clone alone", total_of(&report), 0, SLACK);

    let report = sb.json(&[&original, &first, &second], &[]);
    note_numbers(
        "all three",
        &report,
        &[
            ("original", &original),
            ("first", &first),
            ("second", &second),
        ],
    );
    assert_between("all three", total_of(&report), CLONE, CLONE + 3 * SLACK);
}

/// A disk image formatted as APFS and mounted in the sandbox: a volume of its
/// own, so that nothing else the tests do (they run in parallel and write and
/// delete hundreds of MB) moves its free space. Detached when dropped.
struct ApfsImage {
    mount: PathBuf,
}

impl ApfsImage {
    fn attach(sb: &Sandbox) -> Option<ApfsImage> {
        let image = sb.root.join("apfs.dmg");
        let mount = sb.root.join("mnt");
        fs::create_dir(&mount).unwrap();
        let hdiutil = |args: &[&str], last: &Path| {
            Command::new("hdiutil")
                .args(args)
                .arg(last)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        let made = hdiutil(
            &[
                "create",
                "-size",
                "900m",
                "-fs",
                "APFS",
                "-volname",
                "DiskyApfs",
            ],
            &image,
        );
        let attached = made
            && Command::new("hdiutil")
                .args(["attach", "-nobrowse", "-mountpoint"])
                .arg(&mount)
                .arg(&image)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
        if !attached {
            common::tool_missing(
                "hdiutil",
                &["hdiutil"],
                "could not make and mount an APFS image",
            );
            return None;
        }
        Some(ApfsImage { mount })
    }
}

impl Drop for ApfsImage {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force"])
            .arg(&self.mount)
            .output();
    }
}

/// The estimate against the disk: 256 MiB file and a clone, one candidate each,
/// on a volume of their own (an APFS disk image). Deleting the first frees about
/// nothing, the second the whole file, and the free space of the volume moves
/// the same way.
#[test]
fn the_estimate_matches_the_free_space_the_volume_really_gains() {
    if !on_macos("free space") {
        return;
    }
    const BIG: u64 = 256 * MIB;
    const TOLERANCE: u64 = 16 * MIB;
    let sb = Sandbox::new();
    let Some(image) = ApfsImage::attach(&sb) else {
        return;
    };
    let one = sb.candidate_under(&image.mount, "one");
    let two = sb.candidate_under(&image.mount, "two");
    fs::write(one.join("big.bin"), noise(BIG as usize)).unwrap();
    if !clone_file(&one.join("big.bin"), &two.join("big.bin")) {
        return;
    }
    let free = || disky::volume::free_bytes(Some(&image.mount)).expect("statvfs");
    let settle = |before: u64, at_least: u64| {
        // APFS reports a freed block seconds after the delete (a shared runner
        // showed 0 for 1 s and then the whole file): wait at least 3 s, then
        // until the gain is `at_least` and stops changing (two equal readings).
        let mut last = None;
        for poll in 0..60 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let gained = free().saturating_sub(before);
            if poll >= 6 && gained >= at_least && last == Some(gained) {
                return gained;
            }
            last = Some(gained);
        }
        last.unwrap_or(0)
    };

    let before = free();
    let report = sb.json(&[&one], &["--apply"]);
    let gained = settle(before, 0);
    common::ran(&format!(
        "free space of an APFS image, first of two clones removed: run said {:?}, volume gained {gained}",
        expected_of(&report, &one)
    ));
    assert_between("run says", total_of(&report), 0, SLACK);
    assert!(gained < TOLERANCE, "the volume gained {gained} for a clone");

    let before = free();
    let report = sb.json(&[&two], &["--apply"]);
    let gained = settle(before, BIG - TOLERANCE);
    common::ran(&format!(
        "free space of an APFS image, last clone removed: run said {:?}, volume gained {gained}",
        expected_of(&report, &two)
    ));
    assert_between("run says", total_of(&report), BIG, BIG + SLACK);
    assert_between("volume gained", gained, BIG - TOLERANCE, BIG + TOLERANCE);
}
