//! `disky apply PLAN` — carry out a plan that `disky plan --free` or
//! `disky cleanup --plan` wrote, and leave a receipt.
//!
//! **A plan is data, never permission.** The file is untrusted text. Nothing in
//! it is believed; it only names folders, and each one goes through the very
//! checks `disky cleanup --path` runs, by the same function
//! ([`crate::cleanup_paths::apply_one`]: links, `.diskyignore` and the plan's
//! exclusions, the label judged now on disk, git, the processes), with no
//! second way to delete. A folder those checks keep stays. `rebuild_command` is
//! text for people: it is shown in the receipt and never run.
//!
//! # What is refused before anything happens (exit 2)
//!
//! [`check_plan`], on the parsed plan, without looking at the disk: a plan that
//! [`Plan::parse`] refuses (unknown version or field, repeated key, NUL byte,
//! relative or odd path, totals that do not add up, a step that is not
//! `rebuilt`, a path twice); one that does not say it was made on THIS host and
//! `$HOME` (the same folder names exist on every machine, and a copied or
//! edited plan must do nothing); one older than `--max-age` (below); a tool
//! cache disky does not remove (`uv`, `pnpm`); and a step that is not a
//! cleanup target: another folder name than the targets of `disky cleanup`, a
//! category that does not match the name or the plan's own `targets`, a place
//! `cleanup` never touches ([`crate::cleanup::ALWAYS_SKIP_SUBSTRINGS`]), `/`,
//! `$HOME` or a folder holding it, the folder the plan was made from, or a step
//! inside another step. One bad step refuses the whole plan: a plan disky wrote
//! never has one, so a plan that has one was not written by disky.
//!
//! # "Changed since the plan" (a step is skipped, the others go on)
//!
//! Each of these is a skip with a machine `reason`, not an error:
//!
//! * `gone`: not there any more. Normal when a plan is applied twice.
//! * a link or its target differs from what the plan says
//!   (`changed_since_listing`, `path_is_link`, `link_to_other_volume`, from
//!   `keep::recheck`: a folder swapped for a link is never followed).
//! * `changed_since_plan`: the folder is judged `rebuilt` now, but by another
//!   command than the plan says. The evidence moved (another lockfile, another
//!   tool), so what was approved is not what is there. A label that is no longer
//!   `rebuilt` is already `unknown_origin` / `not_rebuildable` from the check.
//! * `grown_since_plan`: more than twice as many files plus 100 as the plan
//!   says, or, for a plan whose `bytes_basis` is `measured_on_disk`, more than
//!   twice the bytes plus 64 MiB. A rebuilt folder grows a little; one that
//!   doubled may hold something new. Bytes are compared only when both numbers
//!   are blocks on disk (a snapshot's `st_size` is not comparable), and not the
//!   `expected_freed_bytes`: a folder that shares data with an earlier step
//!   legitimately frees more after it than alone. A folder that SHRANK is fine.
//! * `protected_place`: now, on disk, it is `$HOME` or holds it, is a volume
//!   root (a mount point), or holds the plan or receipt file.
//! * `other_volume` (goal plans): not on the volume of the goal; removing it
//!   would free nothing there.
//!
//! # Plan age
//!
//! A plan older than `--max-age` (default 7 days) is refused. The age is
//! counted from the older of `created_at` and, for a snapshot plan, `scanned_at`
//! (the candidates are as old as the scan). The per-step checks above are the
//! protection; the age is the coarse backstop that makes a person look at a
//! plan again instead of running last month's. A plan dated more than 5 minutes
//! in the future is refused too (a wrong clock, or an edit).
//!
//! # Goal plans
//!
//! The free space of the goal's volume is read before every step. As soon as it
//! is at or above the free space wanted, the steps left are `not_needed`. If the
//! goal is not reached after the last step the report says by how much and the
//! exit code is 8 (`out-of-reach`, the same state `disky plan --free` reports).
//! A dry run cannot do this (nothing is removed, so free space never moves): it
//! checks every step and says which would go; a real run may remove fewer.
//! `--reversible` is refused with a goal: a folder in the Trash frees nothing.
//!
//! # One run at a time
//!
//! A real run takes an exclusive `flock` on the `$HOME` folder (it writes
//! nothing, so it works on a full disk). A second run in the same home exits 6.
//! A run that finds a folder already removed by another program says `gone`,
//! so a repeated or racing run cannot do harm, and the second has nothing left
//! to remove.
//!
//! # The receipt
//!
//! See [`crate::receipt`]. A line saying what is about to be removed is flushed
//! to disk BEFORE each removal, the result after it, and the room for all of
//! them is reserved before the first removal: if the receipt cannot be created
//! there (no space, no permission, the file exists, the folder is one the plan
//! removes) nothing is removed. A line that cannot be written later stops the
//! run: nothing more is removed, exit 3, and stderr says which step.

use crate::cleanup::{is_protected, ApplyMode, CleanupHit, Origin, TARGETS};
use crate::cleanup_paths::{apply_one, Gate, StepEnd, ToolCache};
use crate::disk_use::FolderUse;
use crate::exit::{DiskyError, ExitCode};
use crate::free_plan::{ago, one_line};
use crate::git_check::GitCheck;
use crate::guard::{fmt_size, sha256_hex};
use crate::ignore::Exclusions;
use crate::in_use;
use crate::plan::{BytesBasis, MadeOn, Plan, PlanSource};
use crate::rebuild::Rebuild;
use crate::receipt::{
    cut_detail, default_path, now_text, Begin, End, Event, Journal, Outcome, PlanRef, PlannedStep,
    Receipt, ReceiptGoal, ReceiptStep, Removal, Settle, StepFinished, StepStarted, StopReason,
    FORMAT_VERSION,
};
use chrono::{DateTime, Utc};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The most bytes read from a plan file. A plan of 1 500 folders is about
/// 1 MiB; this leaves room and refuses a file that is not one.
pub const MAX_PLAN_BYTES: u64 = 32 * 1024 * 1024;

/// A plan older than this is refused unless `--max-age` says otherwise.
pub const DEFAULT_MAX_AGE_SECS: i64 = 7 * 86_400;

/// A plan dated further in the future than this is refused.
const FUTURE_SLACK_SECS: i64 = 300;

/// A folder with more than `twice the files + this` is `grown_since_plan`.
const GROWN_FILES_SLACK: u64 = 100;

/// Bytes of slack for the same rule on a plan that measured the disk.
const GROWN_BYTES_SLACK: u64 = 64 * 1024 * 1024;

/// How long to wait, after a removal, for free space to show what it freed:
/// at most this per step ...
const SETTLE_PER_STEP: Duration = Duration::from_secs(2);
/// ... and this for the whole run, so a volume that never shows it (a snapshot
/// holds the data) cannot make a long plan take minutes.
const SETTLE_PER_RUN: Duration = Duration::from_secs(30);
const SETTLE_POLL: Duration = Duration::from_millis(100);

/// What `disky apply` was asked.
pub struct Options<'a> {
    pub plan_file: &'a Path,
    /// False: a dry run (every check, nothing removed, no file written).
    pub apply: bool,
    pub removal: Removal,
    /// `--receipt FILE`; else a new file in the data folder of disky.
    pub receipt: Option<&'a Path>,
    /// A folder (it must exist) for a receipt file that disky names itself
    /// (`apply-<time>-<hash>.jsonl`), instead of the data folder of disky.
    /// Ignored when `receipt` is set.
    pub receipt_dir: Option<&'a Path>,
    /// `--exclude`, added to the plan's own exclusions.
    pub exclude: &'a [String],
    pub max_age_secs: i64,
    /// Set by Ctrl-C: the run stops before the next step. Read before each
    /// step, after the `Starting` callback of the step returned, and once more
    /// right before the receipt says the step started; a step that has not
    /// started is `not_run`.
    pub stop: &'a AtomicBool,
    /// The home folder this run is for (see [`crate::home`]); `None`: `$HOME`.
    pub home: Option<&'a Path>,
    /// Told about every step, just before it and just after it. It sees
    /// copies and returns nothing, so it cannot change a decision. If it
    /// panics the run stops (see [`StopReason::CallbackPanicked`]).
    pub progress: Option<&'a dyn Fn(&Progress<'_>)>,
}

/// Where a step is, for [`Options::progress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The step is about to be judged: sent BEFORE any of its checks, so every
    /// check (links, exclusions, evidence, git, processes, growth) runs after the
    /// callback has returned, on the disk as it is then. It is sent for every
    /// step the run looks at, also those that end up skipped, in a dry run too.
    /// A stop flag set by the callback keeps the step from starting.
    Starting,
    /// The receipt now says how the step ended.
    Finished(Outcome),
}

/// One notification to [`Options::progress`].
#[derive(Debug, Clone, Copy)]
pub struct Progress<'a> {
    pub index: usize,
    pub total: usize,
    pub path: &'a str,
    pub phase: Phase,
    /// `Finished` only: the machine word of a skipped step.
    pub reason: Option<&'a str>,
}

/// The end of a run.
pub struct Run {
    pub receipt: Receipt,
    /// A line could not be written to the receipt file (what failed).
    pub write_error: Option<String>,
    /// The message of the panic of a progress callback that stopped the run.
    pub callback_panic: Option<String>,
}

impl Run {
    /// The exit code of the run, as an error when it is not 0. Printing the
    /// report is the caller's job and comes first.
    pub fn result(&self) -> Result<(), DiskyError> {
        let r = &self.receipt;
        if let Some(why) = &self.write_error {
            return Err(DiskyError::io(format!(
                "the receipt could not be written, so nothing more was removed: {why}. What the receipt file says is true up to its last line; a step it shows as `interrupted` may be removed, partly removed or untouched: look at it"
            )));
        }
        match r.stopped {
            Some(StopReason::FreeSpaceUnreadable) => {
                return Err(DiskyError::io(
                    "the free space of the goal's volume could not be read, so the goal could not be checked and nothing more was removed",
                ));
            }
            Some(StopReason::Interrupted) => {
                return Err(DiskyError::generic(
                    "interrupted: the step being removed was finished, no other started; the receipt says what was done",
                ));
            }
            Some(StopReason::CallbackPanicked) => {
                return Err(DiskyError::generic(
                    "a progress callback panicked, so nothing more was removed; the receipt says what was done",
                ));
            }
            _ => {}
        }
        let o = &r.totals.outcomes;
        if o.failed + o.partial > 0 {
            return Err(DiskyError::io(format!(
                "{} step(s) failed and {} stopped half way (permissions or a file in use): see the receipt; the other steps went on",
                o.failed, o.partial
            )));
        }
        if r.goal_reached == Some(false) {
            return Err(DiskyError::out_of_reach(format!(
                "the goal of {} free was missed by {} bytes (the free space the file system reported at the end)",
                r.goal
                    .as_ref()
                    .map_or_else(String::new, |g| fmt_size(g.free_wanted_bytes)),
                r.shortfall_bytes.unwrap_or(0)
            )));
        }
        Ok(())
    }
}

/// The title of the error for a plan that is refused ([`crate::sdk::Error`]
/// tells it from other usage errors by this).
pub const REFUSED_TITLE: &str = "plan refused";

fn refused(detail: impl Into<String>) -> DiskyError {
    DiskyError::new(ExitCode::Usage, REFUSED_TITLE, detail)
}

// ---------------------------------------------------------------------------
// Reading the plan
// ---------------------------------------------------------------------------

struct LoadedPlan {
    plan: Plan,
    sha256: String,
    size: u64,
    /// Absolute, links resolved.
    path: PathBuf,
}

/// Read the plan file ONCE, bounded, and parse those bytes. A file that is not a
/// regular file (a FIFO would block a read for ever, a device never ends) is
/// refused after `fstat` on the descriptor that was opened, so a swap after
/// the check cannot change what is read; the open itself is non-blocking, so a
/// FIFO cannot hang it.
fn load_plan(path: &Path) -> Result<LoadedPlan, DiskyError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| {
            let detail = format!("cannot open the plan {}: {e}", path.display());
            if e.kind() == std::io::ErrorKind::NotFound {
                DiskyError::new(ExitCode::NotFound, "plan not found", detail)
            } else {
                DiskyError::io(detail)
            }
        })?;
    let meta = file
        .metadata()
        .map_err(|e| DiskyError::io(format!("cannot look at the plan {}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(refused(format!(
            "{} is not a regular file (a pipe, a device or a folder is never read)",
            path.display()
        )));
    }
    if meta.len() > MAX_PLAN_BYTES {
        return Err(refused(format!(
            "{} is {} bytes; a plan is never more than {MAX_PLAN_BYTES}",
            path.display(),
            meta.len()
        )));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_PLAN_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| DiskyError::io(format!("cannot read the plan {}: {e}", path.display())))?;
    if bytes.len() as u64 > MAX_PLAN_BYTES {
        return Err(refused(format!(
            "{} grew while it was read; a plan is never more than {MAX_PLAN_BYTES} bytes",
            path.display()
        )));
    }
    let plan = Plan::parse(&bytes).map_err(|e| refused(format!("{}: {e}", path.display())))?;
    let canonical = fs::canonicalize(path)
        .map_err(|e| DiskyError::io(format!("cannot resolve {}: {e}", path.display())))?;
    if canonical.to_str().is_none() {
        return Err(refused("the plan's own path is not valid text"));
    }
    Ok(LoadedPlan {
        plan,
        sha256: sha256_hex(&bytes),
        size: bytes.len() as u64,
        path: canonical,
    })
}

/// Read and parse a plan file the way [`run`] does, and nothing else.
pub fn read_plan_file(path: &Path) -> Result<Plan, DiskyError> {
    load_plan(path).map(|loaded| loaded.plan)
}

fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Every refusal that needs no look at the disk (see the module docs). Returns
/// the `Origin` the steps are judged with.
pub fn check_plan(
    plan: &Plan,
    here: &MadeOn,
    now: DateTime<Utc>,
    max_age_secs: i64,
    also_protected_homes: &[String],
) -> Result<Origin, String> {
    let Some(made_on) = &plan.made_on else {
        return Err("the plan does not say which machine it was made on (it was made by a disky older than this one): make it again".to_string());
    };
    let Some(home) = here.home.as_deref() else {
        return Err("HOME is not set, so the .diskyignore files cannot be read".to_string());
    };
    if made_on != here {
        return Err(format!(
            "the plan was made on host {:?} with home {:?}; this is host {:?} with home {:?}. A plan only acts on the machine and home it was made for",
            made_on.host, made_on.home, here.host, here.home
        ));
    }
    // Every date the plan carries is checked against the future limit; the age
    // limit counts from the oldest one (the candidates are as old as the scan).
    let created = parse_time(&plan.created_at).ok_or("created_at is not a time")?;
    let mut dates = vec![("created_at", created)];
    if let PlanSource::Snapshot {
        scanned_at: Some(scanned),
        ..
    } = &plan.source
    {
        let scanned = parse_time(scanned).ok_or("scanned_at is not a time")?;
        dates.push(("scanned_at", scanned));
    }
    for (name, date) in &dates {
        let ahead = (*date - now).num_seconds();
        if ahead > FUTURE_SLACK_SECS {
            return Err(format!(
                "{name} is {ahead} seconds in the future (a wrong clock, or an edited plan)"
            ));
        }
    }
    let basis = dates
        .iter()
        .map(|(_, date)| *date)
        .min()
        .expect("created_at is always there");
    let age = (now - basis).num_seconds();
    if age > max_age_secs {
        return Err(format!(
            "the plan is {} old (counted from {}), more than the limit of {} days; make it again, or raise --max-age",
            ago(basis, now).replace(" ago", ""),
            basis.format("%Y-%m-%d %H:%M UTC"),
            max_age_secs / 86_400
        ));
    }
    let origin = match &plan.source {
        PlanSource::Paths {
            tool_cache: Some(name),
            ..
        } => match name.as_str() {
            "bun" => Origin::ToolCache(ToolCache::Bun),
            "sccache" => Origin::ToolCache(ToolCache::Sccache),
            other => {
                return Err(format!(
                    "the plan is for the cache of {other:?}, which disky never removes"
                ))
            }
        },
        _ => Origin::Rules,
    };
    let (planned_targets, root): (Option<&[String]>, Option<&str>) = match &plan.source {
        PlanSource::Snapshot {
            targets, scan_root, ..
        } => (Some(targets), scan_root.as_deref()),
        PlanSource::Walk { targets, root, .. } => (Some(targets), Some(root)),
        PlanSource::Paths { .. } => (None, None),
    };
    let mut spellings: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for step in &plan.steps {
        spellings.insert(&step.hit.path);
        if let Some(real) = &step.hit.real_path {
            spellings.insert(real);
        }
    }
    for (i, step) in plan.steps.iter().enumerate() {
        let hit = &step.hit;
        let at = |why: String| format!("step {i} ({}): {why}", one_line(&hit.path));
        for path in std::iter::once(&hit.path).chain(hit.real_path.as_ref()) {
            if is_protected(path) {
                return Err(at(
                    "this is a place `disky cleanup` never touches (a package registry or plugin folder)"
                        .to_string(),
                ));
            }
            if path == "/"
                || std::iter::once(home)
                    .chain(also_protected_homes.iter().map(String::as_str))
                    .any(|h| path == h || h.starts_with(&format!("{path}/")))
            {
                return Err(at(
                    "this is `/`, $HOME or a folder that holds it".to_string()
                ));
            }
            if root.is_some_and(|r| r == path || r.starts_with(&format!("{path}/"))) {
                return Err(at(
                    "this is, or holds, the folder the plan was made from".to_string()
                ));
            }
            let mut ancestor = Path::new(path).parent();
            while let Some(a) = ancestor {
                if a.to_str().is_some_and(|a| spellings.contains(a)) {
                    return Err(at(format!(
                        "this is inside another step ({}): a step is removed whole",
                        a.display()
                    )));
                }
                ancestor = a.parent();
            }
        }
        let name = Path::new(&hit.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        match origin {
            Origin::Rules => {
                let category = TARGETS
                    .iter()
                    .find(|(_, names)| names.contains(&name))
                    .map(|(category, _)| *category);
                match category {
                    None => {
                        return Err(at(format!(
                            "{name:?} is not the name of a folder `disky cleanup` removes"
                        )))
                    }
                    Some(category) if category != hit.category => {
                        return Err(at(format!(
                            "the category is {:?} but the name {name:?} is {category:?}",
                            hit.category
                        )))
                    }
                    Some(_) => {}
                }
                if let Some(targets) = planned_targets {
                    if !targets.contains(&hit.category) {
                        return Err(at(format!(
                            "the category {:?} is not one the plan says it looked for",
                            hit.category
                        )));
                    }
                }
            }
            Origin::ToolCache(tool) => {
                if hit.category != tool.name() {
                    return Err(at(format!(
                        "the category is {:?} but the plan is for the cache of {}",
                        hit.category,
                        tool.name()
                    )));
                }
            }
        }
    }
    Ok(origin)
}

// ---------------------------------------------------------------------------
// Free space
// ---------------------------------------------------------------------------

/// Reads free space. In a build with debug assertions only (never in a release
/// binary), `DISKY_TEST_FREE_BYTES` makes the volume look like it has that
/// much free, growing by what each removal was expected to free: a test of the
/// goal logic that does not depend on what else the machine is doing.
struct FreeReader {
    #[cfg(debug_assertions)]
    fake: Option<std::cell::Cell<u64>>,
}

impl FreeReader {
    fn new() -> Result<FreeReader, DiskyError> {
        #[cfg(debug_assertions)]
        {
            let fake = match std::env::var_os("DISKY_TEST_FREE_BYTES") {
                Some(text) => Some(std::cell::Cell::new(
                    text.to_str().and_then(|t| t.parse().ok()).ok_or_else(|| {
                        DiskyError::generic("DISKY_TEST_FREE_BYTES is not a number")
                    })?,
                )),
                None => None,
            };
            Ok(FreeReader { fake })
        }
        #[cfg(not(debug_assertions))]
        Ok(FreeReader {})
    }

    /// Free bytes of the volume holding `path`; `None` when it cannot be read.
    fn read(&self, path: &Path) -> Option<u64> {
        #[cfg(debug_assertions)]
        if let Some(fake) = &self.fake {
            return Some(fake.get());
        }
        crate::volume::probe(path).ok().map(|v| v.free_bytes)
    }

    /// Tests only: pretend a removal freed `bytes`.
    fn credit(&self, bytes: u64) {
        #[cfg(debug_assertions)]
        if let Some(fake) = &self.fake {
            fake.set(fake.get().saturating_add(bytes));
        }
        #[cfg(not(debug_assertions))]
        let _ = bytes;
    }
}

/// Limits of [`settle`].
#[derive(Clone, Copy)]
struct SettleLimits {
    per_step: Duration,
    poll: Duration,
}

/// Read free space after a removal, waiting (a bounded while) when it has not
/// grown by what was expected: APFS and others give space back late. Returns
/// the last reading and what was done. `run_left` is the budget of the whole
/// run, reduced by what was waited. A removal with nothing expected, or whose
/// space is unknown, is read once.
fn settle(
    read: &mut dyn FnMut() -> Option<u64>,
    before: Option<u64>,
    expected: Option<u64>,
    limits: SettleLimits,
    run_left: &mut Duration,
    sleep: &dyn Fn(Duration),
) -> (Option<u64>, Settle) {
    let start = Instant::now();
    let mut polls = 0u64;
    loop {
        let after = read();
        polls += 1;
        let reached = matches!(
            (before, expected, after),
            (Some(b), Some(e), Some(a)) if a >= b.saturating_add(e)
        );
        let waited = start.elapsed();
        let worth_waiting =
            matches!((before, expected, after), (Some(_), Some(e), Some(_)) if e > 0);
        if reached || !worth_waiting || waited >= limits.per_step || waited >= *run_left {
            *run_left = run_left.saturating_sub(waited);
            return (
                after,
                Settle {
                    waited_ms: waited.as_millis() as u64,
                    polls,
                    as_expected: reached,
                },
            );
        }
        let room = limits.per_step.min(*run_left).saturating_sub(waited);
        sleep(limits.poll.min(room));
    }
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

/// What every step needs and no step changes.
struct Ctx<'a> {
    plan: &'a Plan,
    origin: Origin,
    mode: ApplyMode,
    apply: bool,
    rules: Exclusions,
    git: GitCheck,
    free: FreeReader,
    goal_volume: Option<PathBuf>,
    goal_dev: Option<u64>,
    home: PathBuf,
    /// Other homes that are never removed or held: the process's own `$HOME`
    /// when the caller named another home.
    also_protected_homes: Vec<PathBuf>,
    /// Files a removed folder must not hold: the plan and the receipt.
    keep_files: Vec<PathBuf>,
    progress: Option<&'a dyn Fn(&Progress<'_>)>,
    stop: &'a AtomicBool,
}

/// What changes while the steps go.
struct State {
    journal: Option<Journal>,
    steps: Vec<ReceiptStep>,
    settle_left: Duration,
    /// The first error writing the receipt file.
    write_error: Option<String>,
    /// The message of the panic of a progress callback, when one stopped the run.
    callback_panic: Option<String>,
}

enum Flow {
    Continue,
    Stop(StopReason),
}

#[derive(Default)]
struct Finish {
    outcome: Option<Outcome>,
    reason: Option<String>,
    detail: Option<String>,
    free_before: Option<u64>,
    free_after: Option<u64>,
    expected: Option<u64>,
    bytes_removed: Option<u64>,
    moved_to: Option<String>,
    settle: Option<Settle>,
}

impl State {
    /// Put the outcome of step `i` in the report and, in a real run, in the
    /// receipt file. A line that cannot be written stops the run.
    fn record(&mut self, i: usize, f: Finish) -> Flow {
        let line = StepFinished {
            index: i as u64,
            at: now_text(),
            outcome: f.outcome.expect("an outcome"),
            reason: f.reason,
            detail: f.detail.map(|d| cut_detail(&d)),
            free_before_bytes: f.free_before,
            free_after_bytes: f.free_after,
            expected_freed_bytes: f.expected,
            bytes_removed: f.bytes_removed,
            moved_to: f.moved_to,
            settle: f.settle,
        };
        self.steps[i].finish(line.clone());
        if let Some(journal) = &mut self.journal {
            if let Err(e) = journal.append(&Event::StepFinished(line)) {
                self.write_failed(i, e);
                return Flow::Stop(StopReason::ReceiptWriteFailed);
            }
        }
        Flow::Continue
    }

    fn skip(&mut self, i: usize, reason: &str, detail: String) -> Flow {
        self.record(
            i,
            Finish {
                outcome: Some(Outcome::Skipped),
                reason: Some(reason.to_string()),
                detail: Some(detail),
                ..Finish::default()
            },
        )
    }

    fn write_failed(&mut self, i: usize, error: std::io::Error) {
        self.write_error
            .get_or_insert_with(|| format!("step {i}: {error}"));
    }
}

/// `dev` of the folder, or `None` when it cannot be read.
fn device_of(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.dev())
}

fn checked_path(hit: &CleanupHit) -> &str {
    hit.real_path.as_deref().unwrap_or(&hit.path)
}

/// Why the folder, as it is on disk now, must not be removed (`protected_place`).
fn live_protected(ctx: &Ctx<'_>, hit: &CleanupHit) -> Option<String> {
    let real = fs::canonicalize(checked_path(hit)).ok()?;
    if real == Path::new("/") {
        return Some("is `/`".to_string());
    }
    for home in std::iter::once(&ctx.home).chain(&ctx.also_protected_homes) {
        if let Ok(home) = fs::canonicalize(home) {
            if real == home || home.starts_with(&real) {
                return Some(format!("is $HOME or holds it ({})", real.display()));
            }
        }
    }
    if let (Some(parent), Some(dev)) = (real.parent(), device_of(&real)) {
        if device_of(parent).is_some_and(|p| p != dev) {
            return Some(format!(
                "is the root of a volume ({}): a mounted volume is not removed",
                real.display()
            ));
        }
    }
    ctx.keep_files
        .iter()
        .find(|f| f.starts_with(&real))
        .map(|f| format!("holds {}, the plan or the receipt of this run", f.display()))
}

/// `Some(detail)` when the folder holds far more than the plan said.
fn grown(basis: BytesBasis, planned: &CleanupHit, now: &FolderUse) -> Option<String> {
    if now.files
        > planned
            .files
            .saturating_mul(2)
            .saturating_add(GROWN_FILES_SLACK)
    {
        return Some(format!(
            "holds {} files now; the plan said {}",
            now.files, planned.files
        ));
    }
    if basis == BytesBasis::MeasuredOnDisk
        && now.allocated
            > planned
                .bytes
                .saturating_mul(2)
                .saturating_add(GROWN_BYTES_SLACK)
    {
        return Some(format!(
            "takes {} on disk now; the plan said {}",
            fmt_size(now.allocated),
            fmt_size(planned.bytes)
        ));
    }
    None
}

/// Tests only (a build with debug assertions): stop the process at a point so a
/// test can kill it there. `DISKY_TEST_APPLY_PAUSE=started:N` pauses after the
/// receipt says step N is about to go, `finished:N` after it says it is done;
/// the file named by `DISKY_TEST_APPLY_PAUSE_MARK` is created when it is there.
#[cfg(debug_assertions)]
fn test_pause(point: &str, index: usize) {
    let wanted = format!("{point}:{index}");
    if std::env::var("DISKY_TEST_APPLY_PAUSE").is_ok_and(|v| v == wanted) {
        if let Some(mark) = std::env::var_os("DISKY_TEST_APPLY_PAUSE_MARK") {
            let _ = fs::write(mark, b"paused");
        }
        loop {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(not(debug_assertions))]
fn test_pause(_point: &str, _index: usize) {}

/// The volume whose free space is read around a step: the goal's, else the one
/// holding the folder.
fn volume_of_step<'a>(ctx: &'a Ctx<'_>, hit: &'a CleanupHit) -> &'a Path {
    match &ctx.goal_volume {
        Some(volume) => volume,
        None => Path::new(&hit.path).parent().unwrap_or(Path::new("/")),
    }
}

/// Tell the progress callback, if there is one. `Err(message)` when it
/// panicked (the panic is caught here: it must not unwind through a removal or
/// leave a receipt without its `end` line).
fn notify(ctx: &Ctx<'_>, progress: &Progress<'_>) -> Result<(), String> {
    let Some(callback) = ctx.progress else {
        return Ok(());
    };
    catch_unwind(AssertUnwindSafe(|| callback(progress))).map_err(|payload| {
        payload
            .downcast_ref::<&str>()
            .map(|m| m.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic that is not text".to_string())
    })
}

/// One step, and then the callback is told how it ended.
fn step(ctx: &Ctx<'_>, st: &mut State, i: usize) -> Flow {
    let flow = step_checked(ctx, st, i);
    if !matches!(flow, Flow::Continue) {
        return flow;
    }
    let done = &st.steps[i];
    let told = notify(
        ctx,
        &Progress {
            index: i,
            total: ctx.plan.steps.len(),
            path: &ctx.plan.steps[i].hit.path,
            phase: Phase::Finished(done.outcome),
            reason: done.reason.as_deref(),
        },
    );
    match told {
        Ok(()) => Flow::Continue,
        Err(message) => {
            st.callback_panic = Some(message);
            Flow::Stop(StopReason::CallbackPanicked)
        }
    }
}

fn step_checked(ctx: &Ctx<'_>, st: &mut State, i: usize) -> Flow {
    let planned = &ctx.plan.steps[i];
    let hit = &planned.hit;
    let planned_command = hit
        .rebuild
        .as_ref()
        .map(|r| r.rebuild_command.clone())
        .unwrap_or_default();
    // The caller is told first, before any check of this step: whatever the
    // callback does or however long it takes, every check runs after it has
    // returned, on the disk as it is then, and no caller code sits between a
    // check and the removal. A callback that panics, or a stop flag set by it
    // (or before), leaves the step untouched and never started: the receipt
    // says `not_run`.
    if let Err(message) = notify(
        ctx,
        &Progress {
            index: i,
            total: ctx.plan.steps.len(),
            path: &hit.path,
            phase: Phase::Starting,
            reason: None,
        },
    ) {
        st.callback_panic = Some(message);
        return Flow::Stop(StopReason::CallbackPanicked);
    }
    if ctx.stop.load(Ordering::Relaxed) {
        return Flow::Stop(StopReason::Interrupted);
    }
    if let Err(e) = fs::symlink_metadata(&hit.path) {
        if e.kind() == std::io::ErrorKind::NotFound {
            return st.skip(
                i,
                "gone",
                "not there any more (removed since the plan was made, or by an earlier run of it)"
                    .to_string(),
            );
        }
    }
    if let Some(why) = live_protected(ctx, hit) {
        return st.skip(i, "protected_place", why);
    }
    if let Some(goal_dev) = ctx.goal_dev {
        if device_of(Path::new(checked_path(hit))).is_some_and(|d| d != goal_dev) {
            return st.skip(
                i,
                "other_volume",
                "is on another volume than the goal's: removing it would free nothing there"
                    .to_string(),
            );
        }
    }
    let volume = volume_of_step(ctx, hit);
    let mut free_before: Option<u64> = None;
    let mut stopped = false;
    let mut gate = |planned_hit: &CleanupHit, usage: &FolderUse, rebuilt: Option<&Rebuild>| {
        match rebuilt {
            Some(now) if now.rebuild_command == planned_command => {}
            other => {
                return Gate::Skip {
                    reason: "changed_since_plan",
                    detail: format!(
                        "the plan says `{planned_command}` rebuilds it; now it is judged {}",
                        match other {
                            Some(now) => format!("rebuilt by `{}`", now.rebuild_command),
                            None => "not rebuilt by any tool".to_string(),
                        }
                    ),
                }
            }
        }
        if let Some(detail) = grown(ctx.plan.bytes_basis, planned_hit, usage) {
            return Gate::Skip {
                reason: "grown_since_plan",
                detail,
            };
        }
        // The checks of a big folder can take a while: look at the stop flag
        // once more before the receipt says the step started. Nothing of the
        // caller's runs between here and the removal.
        if ctx.stop.load(Ordering::Relaxed) {
            stopped = true;
            return Gate::Abort("stopped before the step started".to_string());
        }
        if !ctx.apply {
            return Gate::Stay;
        }
        free_before = ctx.free.read(volume);
        let started = StepStarted {
            index: i as u64,
            at: now_text(),
            free_before_bytes: free_before,
            expected_freed_bytes: usage.freed,
            bytes: usage.allocated,
            files: usage.files,
        };
        if let Some(journal) = &mut st.journal {
            if let Err(e) = journal.append(&Event::StepStarted(started.clone())) {
                return Gate::Abort(format!("step {i}: {e}"));
            }
        }
        st.steps[i].start(&started);
        test_pause("started", i);
        Gate::Remove
    };
    let end = apply_one(
        hit,
        ctx.origin,
        ctx.mode,
        &ctx.rules,
        &|path| in_use::check_now(path, in_use::DEFAULT_TIMEOUT),
        &ctx.git,
        &mut gate,
    );
    let limits = SettleLimits {
        per_step: SETTLE_PER_STEP,
        poll: SETTLE_POLL,
    };
    let trashing = ctx.mode == ApplyMode::Trash;
    let flow = match end {
        StepEnd::Removed { done, trashed_to } => {
            if !trashing {
                ctx.free.credit(done.expected_freed_bytes.unwrap_or(0));
            }
            let (after, settled) = after_removal(
                ctx,
                st,
                volume,
                free_before,
                done.expected_freed_bytes,
                trashing,
                limits,
            );
            st.record(
                i,
                Finish {
                    outcome: Some(if trashing {
                        Outcome::Trashed
                    } else {
                        Outcome::Removed
                    }),
                    free_before,
                    free_after: after,
                    expected: done.expected_freed_bytes,
                    moved_to: trashed_to,
                    settle: settled,
                    ..Finish::default()
                },
            )
        }
        StepEnd::WouldRemove(done) => st.record(
            i,
            Finish {
                outcome: Some(Outcome::WouldRemove),
                expected: done.expected_freed_bytes,
                ..Finish::default()
            },
        ),
        StepEnd::Failed(failure) => {
            ctx.free.credit(failure.expected_freed_bytes.unwrap_or(0));
            let partial = failure.bytes_removed > 0;
            let (after, settled) = after_removal(
                ctx,
                st,
                volume,
                free_before,
                failure.expected_freed_bytes,
                trashing,
                limits,
            );
            st.record(
                i,
                Finish {
                    outcome: Some(if partial {
                        Outcome::Partial
                    } else {
                        Outcome::Failed
                    }),
                    detail: Some(failure.error),
                    free_before,
                    free_after: after,
                    expected: failure.expected_freed_bytes,
                    bytes_removed: partial.then_some(failure.bytes_removed),
                    settle: settled,
                    ..Finish::default()
                },
            )
        }
        StepEnd::Kept(kept) => st.record(
            i,
            Finish {
                outcome: Some(Outcome::Skipped),
                reason: Some(kept.reason.as_str().to_string()),
                detail: Some(kept.detail),
                ..Finish::default()
            },
        ),
        StepEnd::Skipped { reason, detail } => st.skip(i, reason, detail),
        StepEnd::Gone => st.skip(
            i,
            "gone",
            "was removed by someone else while this run was removing it".to_string(),
        ),
        StepEnd::Aborted(_) if stopped => Flow::Stop(StopReason::Interrupted),
        StepEnd::Aborted(why) => {
            st.write_error.get_or_insert(why);
            Flow::Stop(StopReason::ReceiptWriteFailed)
        }
    };
    if matches!(flow, Flow::Continue) && ctx.apply {
        test_pause("finished", i);
    }
    flow
}

/// Free space after a removal, with the bounded wait. A move to the Trash frees
/// nothing and is read once.
fn after_removal(
    ctx: &Ctx<'_>,
    st: &mut State,
    volume: &Path,
    before: Option<u64>,
    expected: Option<u64>,
    trashing: bool,
    limits: SettleLimits,
) -> (Option<u64>, Option<Settle>) {
    let expected = if trashing { Some(0) } else { expected };
    let (after, settled) = settle(
        &mut || ctx.free.read(volume),
        before,
        expected,
        limits,
        &mut st.settle_left,
        &std::thread::sleep,
    );
    (after, Some(settled))
}

/// Take an exclusive `flock` on `$HOME` (nothing is written). A second run in
/// the same home finds it held.
fn lock_home(home: &Path) -> Result<File, DiskyError> {
    use std::os::fd::AsRawFd;
    let folder = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(home)
        .map_err(|e| DiskyError::io(format!("cannot open $HOME {}: {e}", home.display())))?;
    // SAFETY: a valid descriptor.
    if unsafe { libc::flock(folder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        return Err(if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            DiskyError::lock_held(
                "another `disky apply` is running in this home; wait for it to end, then run this again",
            )
        } else {
            DiskyError::io(format!("cannot lock $HOME {}: {error}", home.display()))
        });
    }
    Ok(folder)
}

/// Where the receipt goes, checked: absolute, in a folder that exists, not yet
/// a file, and not inside a folder this plan removes.
fn receipt_target(
    opts: &Options<'_>,
    sha256: &str,
    plan: &Plan,
    now: DateTime<Utc>,
) -> Result<PathBuf, DiskyError> {
    let wanted = match (opts.receipt, opts.receipt_dir) {
        (Some(path), _) => path.to_path_buf(),
        (None, Some(dir)) => dir.join(crate::receipt::default_name(now, sha256)),
        (None, None) => {
            let path = default_path(now, sha256);
            if let Some(folder) = path.parent() {
                fs::create_dir_all(folder).map_err(|e| {
                    DiskyError::io(format!(
                        "cannot make the folder for the receipt {}: {e}; nothing was removed",
                        folder.display()
                    ))
                })?;
            }
            path
        }
    };
    let name = wanted
        .file_name()
        .filter(|n| n.to_str().is_some())
        .ok_or_else(|| refused("--receipt needs a file name that is valid text"))?
        .to_os_string();
    let folder = match wanted.parent() {
        Some(f) if !f.as_os_str().is_empty() => f.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let folder = fs::canonicalize(&folder).map_err(|e| {
        DiskyError::io(format!(
            "the folder of the receipt {} cannot be used: {e}; nothing was removed",
            folder.display()
        ))
    })?;
    let target = folder.join(name);
    if target.to_str().is_none() {
        return Err(refused("the receipt's path is not valid text"));
    }
    if fs::symlink_metadata(&target).is_ok() {
        return Err(DiskyError::new(
            ExitCode::Io,
            "receipt exists",
            format!(
                "{} already exists: a receipt never replaces a file; choose another --receipt. Nothing was removed",
                target.display()
            ),
        ));
    }
    for step in &plan.steps {
        let spellings = [Some(step.hit.path.as_str()), step.hit.real_path.as_deref()];
        for spelling in spellings.into_iter().flatten() {
            let real = fs::canonicalize(spelling).ok();
            if folder.starts_with(spelling) || real.is_some_and(|r| folder.starts_with(r)) {
                return Err(refused(format!(
                    "the receipt {} would be inside {spelling}, which the plan removes; choose --receipt in another folder",
                    target.display()
                )));
            }
        }
    }
    Ok(target)
}

/// Do what the plan says, as far as the checks allow, and report.
pub fn run(opts: &Options<'_>) -> Result<Run, DiskyError> {
    let started = Utc::now();
    // The home: the one the caller named, else `$HOME`. A named home is
    // compared with the plan's `made_on` exactly like `$HOME` is, and the
    // process's own `$HOME` stays protected when it is another folder.
    let (here, also_protected_homes) = match opts.home {
        Some(path) => {
            let text = crate::home::explicit(path)?;
            let also: Vec<String> = crate::home::process_home()
                .filter(|h| *h != text)
                .into_iter()
                .collect();
            (MadeOn::with_home(Some(text)), also)
        }
        None => (MadeOn::here(), Vec::new()),
    };
    let LoadedPlan {
        plan,
        sha256,
        size,
        path: plan_path,
    } = load_plan(opts.plan_file)?;
    let origin = check_plan(
        &plan,
        &here,
        started,
        opts.max_age_secs,
        &also_protected_homes,
    )
    .map_err(refused)?;
    let home = PathBuf::from(here.home.clone().expect("check_plan needs HOME"));
    // Two things read the process's own `$HOME`, not a named one: the Trash is
    // `~/.Trash`, and bun/sccache caches are judged at their default folder
    // under `$HOME`. With a named home that is another folder, a plan for
    // either would act outside the home it was made for: refused.
    if !also_protected_homes.is_empty() {
        if opts.removal == Removal::Trash {
            return Err(DiskyError::new(
                ExitCode::Usage,
                "usage",
                "the Trash is the process's own ~/.Trash: moving to it needs the home to be $HOME, not another named folder",
            ));
        }
        if matches!(origin, Origin::ToolCache(_)) {
            return Err(refused(
                "a tool cache is judged at its default place under the process's own $HOME: a plan for one needs the home to be $HOME, not another named folder".to_string(),
            ));
        }
    }
    if opts.removal == Removal::Trash && plan.goal.is_some() {
        return Err(DiskyError::new(
            ExitCode::Usage,
            "usage",
            "--reversible cannot go with a plan that has a goal: a folder in the Trash frees no space",
        ));
    }
    let _home_lock = if opts.apply {
        Some(lock_home(&home)?)
    } else {
        None
    };
    let mut patterns: Vec<String> = Vec::new();
    for pattern in plan
        .exclusions
        .iter()
        .map(|e| &e.pattern)
        .chain(opts.exclude)
    {
        if !patterns.contains(pattern) {
            patterns.push(pattern.clone());
        }
    }
    let rules = Exclusions::load_from(None, Some(&home), &patterns)?;
    let free = FreeReader::new()?;
    let goal_volume = plan.goal.as_ref().map(|g| PathBuf::from(&g.volume));
    let free_before = goal_volume.as_deref().and_then(|v| free.read(v));
    if opts.apply && goal_volume.is_some() && free_before.is_none() {
        return Err(DiskyError::io(
            "the free space of the goal's volume cannot be read, so the goal cannot be checked; nothing was removed",
        ));
    }
    let mut begin = Begin {
        kind: "receipt".to_string(),
        format_version: FORMAT_VERSION.to_string(),
        disky_version: env!("CARGO_PKG_VERSION").to_string(),
        started_at: now_text(),
        host: here.host.clone(),
        home: here.home.clone(),
        plan: PlanRef {
            path: plan_path.to_string_lossy().into_owned(),
            sha256: sha256.clone(),
            size_bytes: size,
            created_at: plan.created_at.clone(),
            disky_version: plan.disky_version.clone(),
        },
        removal: opts.removal,
        goal: plan.goal.as_ref().map(|g| ReceiptGoal {
            free_wanted_bytes: g.free_wanted_bytes,
            volume: g.volume.clone(),
        }),
        free_before_bytes: free_before,
        receipt_path: String::new(),
        reserved_bytes: 0,
        steps: plan
            .steps
            .iter()
            .enumerate()
            .map(|(i, s)| PlannedStep {
                index: i as u64,
                path: s.hit.path.clone(),
                category: s.hit.category.clone(),
                rebuild_command: s
                    .hit
                    .rebuild
                    .as_ref()
                    .map(|r| r.rebuild_command.clone())
                    .unwrap_or_default(),
                plan_expected_freed_bytes: s.hit.expected_freed_bytes,
            })
            .collect(),
    };
    let mut keep_files = vec![plan_path.clone()];
    let journal = if opts.apply {
        let target = receipt_target(opts, &sha256, &plan, started)?;
        begin.receipt_path = target.to_string_lossy().into_owned();
        let mut journal = Journal::create(&target, &mut begin).map_err(|e| {
            DiskyError::io(format!(
                "cannot create the receipt {}: {e}; nothing was removed",
                target.display()
            ))
        })?;
        #[cfg(debug_assertions)]
        if let Some(n) = std::env::var("DISKY_TEST_RECEIPT_FAIL_AFTER")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            journal.fail_after(n);
        }
        keep_files.push(target);
        Some(journal)
    } else {
        None
    };
    let ctx = Ctx {
        plan: &plan,
        origin,
        mode: match opts.removal {
            Removal::Delete => ApplyMode::Delete,
            Removal::Trash => ApplyMode::Trash,
        },
        apply: opts.apply,
        rules,
        git: GitCheck::new(),
        goal_dev: goal_volume.as_deref().and_then(device_of),
        goal_volume,
        free,
        home,
        also_protected_homes: also_protected_homes.iter().map(PathBuf::from).collect(),
        keep_files,
        progress: opts.progress,
        stop: opts.stop,
    };
    let mut st = State {
        journal,
        steps: begin.blank_steps(),
        settle_left: SETTLE_PER_RUN,
        write_error: None,
        callback_panic: None,
    };
    let mut stopped: Option<StopReason> = None;
    let n = plan.steps.len();
    let mut i = 0;
    while i < n {
        if opts.stop.load(Ordering::Relaxed) {
            stopped = Some(StopReason::Interrupted);
            break;
        }
        if let (true, Some(goal), Some(volume)) = (ctx.apply, &plan.goal, &ctx.goal_volume) {
            match ctx.free.read(volume) {
                None => {
                    stopped = Some(StopReason::FreeSpaceUnreadable);
                    break;
                }
                Some(free_now) if free_now >= goal.free_wanted_bytes => {
                    for j in i..n {
                        let flow = st.record(
                            j,
                            Finish {
                                outcome: Some(Outcome::NotNeeded),
                                ..Finish::default()
                            },
                        );
                        if let Flow::Stop(reason) = flow {
                            stopped = Some(reason);
                            break;
                        }
                    }
                    break;
                }
                Some(_) => {}
            }
        }
        if let Flow::Stop(reason) = step(&ctx, &mut st, i) {
            stopped = Some(reason);
            break;
        }
        i += 1;
    }
    let free_after = match (&ctx.goal_volume, ctx.apply) {
        (Some(volume), true) => ctx.free.read(volume),
        _ => None,
    };
    let end = End {
        at: now_text(),
        stopped,
        free_after_bytes: free_after,
    };
    let mut write_error = st.write_error.take();
    if let Some(journal) = st.journal.take() {
        let mut journal = journal;
        if write_error.is_none() {
            if let Err(e) = journal.append(&Event::End(end.clone())) {
                write_error = Some(format!("the last line: {e}"));
            }
        } else {
            // The disk already failed once; one more try costs nothing.
            let _ = journal.append(&Event::End(end.clone()));
        }
        journal.finish();
    }
    let receipt = Receipt::document(&begin, st.steps, Some(&end), !opts.apply);
    Ok(Run {
        receipt,
        write_error,
        callback_panic: st.callback_panic,
    })
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

/// The report as short text for a person.
pub fn text(receipt: &Receipt, now: DateTime<Utc>) -> String {
    let mut out = String::new();
    let mut line = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };
    let plan_made = parse_time(&receipt.plan.created_at);
    line(format!(
        "{} — plan {} ({}), made on {}{}",
        if receipt.dry_run {
            "DRY RUN: nothing is removed (add --apply to remove)"
        } else {
            "disky apply"
        },
        one_line(&receipt.plan.path),
        &receipt.plan.sha256[..12],
        one_line(&receipt.host),
        plan_made.map_or_else(String::new, |t| format!(", {}", ago(t, now)))
    ));
    if let Some(goal) = &receipt.goal {
        line(format!(
            "Goal: {} free wanted on the volume of {}; free before: {}{}",
            fmt_size(goal.free_wanted_bytes),
            one_line(&goal.volume),
            receipt
                .free_before_bytes
                .map_or_else(|| "unknown".to_string(), fmt_size),
            if receipt.dry_run {
                " (a real run stops as soon as the goal is reached, so it may remove fewer folders)"
            } else {
                ""
            }
        ));
    }
    for s in &receipt.steps {
        let what = match s.outcome {
            Outcome::Removed => "removed",
            Outcome::Trashed => "trashed",
            Outcome::Partial => "PARTIAL",
            Outcome::Failed => "FAILED",
            Outcome::Skipped => "skipped",
            Outcome::NotNeeded => "not needed",
            Outcome::NotRun => "not run",
            Outcome::Interrupted => "INTERRUPTED",
            Outcome::WouldRemove => "would remove",
        };
        let mut tail = String::new();
        match s.outcome {
            Outcome::Skipped => {
                tail = format!(
                    "{}: {}",
                    s.reason.as_deref().unwrap_or("?"),
                    one_line(s.detail.as_deref().unwrap_or(""))
                )
            }
            Outcome::Failed | Outcome::Partial => {
                tail = format!(
                    "{}{}",
                    one_line(s.detail.as_deref().unwrap_or("")),
                    s.bytes_removed.map_or_else(String::new, |b| format!(
                        " (about {} was removed first)",
                        fmt_size(b)
                    ))
                )
            }
            Outcome::Interrupted => {
                tail = "the run died here: the folder may be removed, partly removed or untouched"
                    .to_string()
            }
            Outcome::Removed | Outcome::Trashed | Outcome::WouldRemove => {
                tail = format!(
                    "expected {}{}",
                    s.expected_freed_bytes
                        .map_or_else(|| "unknown".to_string(), fmt_size),
                    match s.measured_delta_bytes {
                        Some(d) => format!(
                            " · free space {}{}",
                            if d >= 0 { "+" } else { "-" },
                            fmt_size(d.unsigned_abs())
                        ),
                        None => String::new(),
                    }
                );
                if let Some(to) = &s.moved_to {
                    tail.push_str(&format!(" · now at {}", one_line(to)));
                }
            }
            Outcome::NotNeeded | Outcome::NotRun => {}
        }
        line(format!("  {what:<12} {}  {tail}", one_line(&s.path)));
        if matches!(
            s.outcome,
            Outcome::Removed
                | Outcome::Trashed
                | Outcome::WouldRemove
                | Outcome::Partial
                | Outcome::Failed
        ) && !s.rebuild_command.is_empty()
        {
            line(format!(
                "               back with: {}",
                one_line(&s.rebuild_command)
            ));
        }
    }
    // A run that was stopped half way through a folder leaves it without the
    // file that showed a tool rebuilds it, so the next run keeps it. Say what
    // to do: disky does not remove what it cannot show is rebuilt.
    let left_over = |s: &&ReceiptStep| {
        s.outcome == Outcome::Skipped
            && matches!(
                s.reason.as_deref(),
                Some("unknown_origin" | "not_rebuildable")
            )
    };
    if receipt.steps.iter().any(|s| left_over(&s)) {
        line(String::new());
        line("Skipped as unknown_origin / not_rebuildable: disky removes a folder only while it can show that a tool rebuilds it. If an earlier run was stopped in the middle of one of these folders (its receipt says `interrupted`, `partial` or `failed`), what is left is not needed by disky: look at it and remove it yourself, or run the rebuild command once and apply again.".to_string());
    }
    let o = &receipt.totals.outcomes;
    let mut counts: Vec<String> = Vec::new();
    for (n, word) in [
        (o.removed, "removed"),
        (o.trashed, "trashed"),
        (o.would_remove, "would be removed"),
        (o.partial, "partial"),
        (o.failed, "failed"),
        (o.skipped, "skipped"),
        (o.not_needed, "not needed"),
        (o.not_run, "not run"),
        (o.interrupted, "interrupted"),
    ] {
        if n > 0 {
            counts.push(format!("{n} {word}"));
        }
    }
    line(format!(
        "{} step(s): {}",
        receipt.totals.steps,
        if counts.is_empty() {
            "none".to_string()
        } else {
            counts.join(", ")
        }
    ));
    if let (Some(before), Some(after)) = (receipt.free_before_bytes, receipt.free_after_bytes) {
        let wanted = receipt.goal.as_ref().map_or(0, |g| g.free_wanted_bytes);
        line(format!(
            "Free space: {} → {} (wanted {}): {}",
            fmt_size(before),
            fmt_size(after),
            fmt_size(wanted),
            if receipt.goal_reached == Some(true) {
                "goal reached".to_string()
            } else {
                format!(
                    "goal MISSED by {}",
                    fmt_size(receipt.shortfall_bytes.unwrap_or(0))
                )
            }
        ));
    }
    if let Some(stopped) = receipt.stopped {
        line(format!("Stopped early: {}", stopped.as_str()));
    }
    if !receipt.dry_run {
        line(format!(
            "Expected to free {} (measured on each folder just before it went); free space moved by {}, which also changes for other reasons (other programs, space given back late, snapshots).",
            receipt
                .totals
                .expected_freed_bytes
                .map_or_else(|| "an unknown amount".to_string(), fmt_size),
            receipt.totals.measured_delta_bytes.map_or_else(
                || "an unknown amount".to_string(),
                |d| format!("{}{}", if d >= 0 { "+" } else { "-" }, fmt_size(d.unsigned_abs()))
            )
        ));
        if let Some(path) = &receipt.receipt_path {
            line(format!("Receipt: {}", one_line(path)));
        }
    } else {
        line("Each number is what that folder alone is expected to free: an estimate, never a promise, and folders that share data free more together.".to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settle_waits_while_free_space_has_not_grown_and_stops_when_it_has() {
        let limits = SettleLimits {
            per_step: Duration::from_millis(500),
            poll: Duration::from_millis(1),
        };
        let mut left = Duration::from_secs(10);
        let mut readings = vec![100u64, 100, 100, 1100].into_iter();
        let (after, s) = settle(
            &mut || readings.next(),
            Some(100),
            Some(1000),
            limits,
            &mut left,
            &|d| std::thread::sleep(d),
        );
        assert_eq!(after, Some(1100));
        assert_eq!(s.polls, 4);
        assert!(s.as_expected);
    }

    #[test]
    fn settle_gives_up_after_its_limit_and_records_that_space_did_not_come_back() {
        let limits = SettleLimits {
            per_step: Duration::from_millis(30),
            poll: Duration::from_millis(5),
        };
        let mut left = Duration::from_secs(10);
        let (after, s) = settle(
            &mut || Some(100),
            Some(100),
            Some(1000),
            limits,
            &mut left,
            &|d| std::thread::sleep(d),
        );
        assert_eq!(after, Some(100));
        assert!(!s.as_expected);
        assert!(s.polls > 1 && s.waited_ms >= 30);
        // The run's budget went down by what was waited.
        assert!(left < Duration::from_secs(10));
    }

    #[test]
    fn settle_does_not_wait_when_nothing_is_expected_or_the_run_budget_is_spent() {
        let limits = SettleLimits {
            per_step: Duration::from_secs(5),
            poll: Duration::from_millis(5),
        };
        let mut left = Duration::from_secs(10);
        let (_, s) = settle(
            &mut || Some(1),
            Some(1),
            Some(0),
            limits,
            &mut left,
            &|_| panic!("slept"),
        );
        assert_eq!(s.polls, 1);
        let (_, s) = settle(&mut || Some(1), None, Some(10), limits, &mut left, &|_| {
            panic!("slept")
        });
        assert!(!s.as_expected && s.polls == 1);
        let mut spent = Duration::ZERO;
        let (_, s) = settle(
            &mut || Some(1),
            Some(1),
            Some(10),
            limits,
            &mut spent,
            &|_| panic!("slept"),
        );
        assert_eq!(s.polls, 1);
    }

    fn hit(files: u64, bytes: u64) -> CleanupHit {
        CleanupHit {
            category: "node_modules".to_string(),
            path: "/h/a/node_modules".to_string(),
            bytes,
            files,
            expected_freed_bytes: Some(bytes),
            link: None,
            real_path: None,
            rebuild: None,
        }
    }

    #[test]
    fn a_folder_that_doubled_has_grown_and_one_that_shrank_has_not() {
        let now = |files, allocated| FolderUse {
            files,
            allocated,
            freed: Some(allocated),
        };
        let planned = hit(1000, 1 << 20);
        assert!(grown(BytesBasis::MeasuredOnDisk, &planned, &now(2101, 1 << 20)).is_some());
        assert!(grown(BytesBasis::MeasuredOnDisk, &planned, &now(2100, 1 << 20)).is_none());
        assert!(grown(BytesBasis::MeasuredOnDisk, &planned, &now(10, 1)).is_none());
        // Bytes: only for a plan that measured the disk.
        let big = now(1000, (1 << 20) * 2 + GROWN_BYTES_SLACK + 1);
        assert!(grown(BytesBasis::MeasuredOnDisk, &planned, &big).is_some());
        assert!(grown(BytesBasis::SnapshotLogical, &planned, &big).is_none());
        // Small folders: the slack keeps a handful of new files from counting.
        assert!(grown(BytesBasis::SnapshotLogical, &hit(0, 0), &now(100, 0)).is_none());
        assert!(grown(BytesBasis::SnapshotLogical, &hit(0, 0), &now(101, 0)).is_some());
    }
}
