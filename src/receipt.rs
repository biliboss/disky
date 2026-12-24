//! The receipt of `disky apply --apply`: what a run did to the folders of a
//! plan, written so that it tells the truth even if the run is killed.
//!
//! # The file is a journal
//!
//! A receipt file is **JSON Lines**, appended to and never rewritten:
//!
//! ```text
//! {"event":"begin", ...}          the plan (path and SHA-256), every step to come
//! {"event":"step_started", ...}   written BEFORE a folder is removed
//! {"event":"step_finished", ...}  written after, with what happened
//! {"event":"end", ...}            last line of a run that came to its end
//! ```
//!
//! Why this and not one JSON document rewritten after every step: a rewrite
//! (write a temporary file, rename it over the receipt) needs room for a second
//! copy, and the use case is a disk that is nearly full; it costs the whole
//! document again for every step; and a kill in the middle of it must still
//! leave a whole file behind. An append writes only the new line (the space for
//! all of them is reserved before the first removal), a line is one `write`, and
//! a line that was cut short by a crash is the LAST line only, which the reader
//! ignores. A folder is therefore never removed without a `step_started` line
//! that was flushed to disk first: if the run dies in the middle of a removal,
//! the receipt says so (`interrupted`: the folder may be gone, partly gone or
//! untouched; look at it).
//!
//! [`Receipt::from_journal`] folds such a file into one document ([`Receipt`],
//! what `disky apply --format json` prints). Both shapes are described by
//! `schema/receipt.schema.json` (`disky schema --receipt`).
//!
//! # What the numbers are
//!
//! `free_before_bytes` and `free_after_bytes` are what the file system said
//! (`statvfs`) right before the removal and after it (after waiting a little
//! when the space did not show yet, see `settle`). **They are not a measure of
//! what the removal freed**: other programs write and delete files, the system
//! releases space late (APFS after a big delete), and snapshots (Time Machine,
//! APFS) keep what was removed. `measured_delta_bytes` is just their
//! difference, and `expected_freed_bytes` is what disky measured on the folder
//! (blocks, hard links and clones taken into account) before removing it. A
//! reader that wants a verdict compares the two and says "about", never "exactly".

use crate::plan::{check_fields, check_plain_absolute, reject_nul, Strict};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Version this disky writes: `MAJOR.MINOR`.
pub const FORMAT_VERSION: &str = "1.0";

/// The only major version this disky reads.
pub const FORMAT_MAJOR: u64 = 1;

/// The JSON Schema of a receipt (the journal lines and the folded document),
/// draft 2020-12.
pub const SCHEMA_JSON: &str = include_str!("../schema/receipt.schema.json");

/// The embedded schema, parsed once.
pub fn schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(SCHEMA_JSON).expect("schema/receipt.schema.json is valid JSON")
    })
}

/// Longest `detail` written: a line is never longer than the room reserved for
/// it. Cut at a character boundary.
pub const MAX_DETAIL_BYTES: usize = 1024;

/// Room reserved in the receipt for the two lines of one step. A `detail` is at
/// most [`MAX_DETAIL_BYTES`]; the rest of a line is numbers and short words,
/// except `moved_to`, a path of the Trash (at most a name of 255 bytes under
/// `$HOME/.Trash`, 6 bytes each when every one is escaped).
const STEP_BUDGET: u64 = 16 * 1024;

/// Room for the `end` line and slack.
const END_BUDGET: u64 = 16 * 1024;

/// A time as the receipt writes it: RFC 3339 UTC, milliseconds.
pub fn now_text() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `text` cut to at most [`MAX_DETAIL_BYTES`] bytes at a character boundary.
pub fn cut_detail(text: &str) -> String {
    if text.len() <= MAX_DETAIL_BYTES {
        return text.to_string();
    }
    let mut end = MAX_DETAIL_BYTES - 3;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// How the folders were taken away.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Removal {
    /// Removed for good (`remove_dir_all`): the space comes back.
    Delete,
    /// Moved to `~/.Trash` (`--reversible`): the space comes back only when
    /// the Trash is emptied.
    Trash,
}

impl Removal {
    pub const ALL: [Removal; 2] = [Removal::Delete, Removal::Trash];

    pub fn as_str(self) -> &'static str {
        match self {
            Removal::Delete => "delete",
            Removal::Trash => "trash",
        }
    }
}

/// What happened to one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Removed for good.
    Removed,
    /// Moved to the Trash (`--reversible`).
    Trashed,
    /// The removal failed part-way: some of the folder is gone, some is left.
    Partial,
    /// The removal failed before anything went.
    Failed,
    /// Left alone, with a `reason`: a check kept it, or it changed since the plan.
    Skipped,
    /// Not run: the goal (free space wanted) was already reached.
    NotNeeded,
    /// Never reached: the run stopped before (Ctrl-C, or the receipt could not
    /// be written). Folded from a journal; never in a `step_finished` line.
    NotRun,
    /// The run died while this folder was being removed (`step_started`, no
    /// `step_finished`): it may be gone, partly gone or untouched. Folded from a
    /// journal; never in a `step_finished` line.
    Interrupted,
    /// A dry run: every check passed, the folder would be removed. Only in the
    /// document of a dry run.
    WouldRemove,
}

impl Outcome {
    pub const ALL: [Outcome; 9] = [
        Outcome::Removed,
        Outcome::Trashed,
        Outcome::Partial,
        Outcome::Failed,
        Outcome::Skipped,
        Outcome::NotNeeded,
        Outcome::NotRun,
        Outcome::Interrupted,
        Outcome::WouldRemove,
    ];

    /// The outcomes a `step_finished` line may carry.
    pub const WRITTEN: [Outcome; 6] = [
        Outcome::Removed,
        Outcome::Trashed,
        Outcome::Partial,
        Outcome::Failed,
        Outcome::Skipped,
        Outcome::NotNeeded,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Removed => "removed",
            Outcome::Trashed => "trashed",
            Outcome::Partial => "partial",
            Outcome::Failed => "failed",
            Outcome::Skipped => "skipped",
            Outcome::NotNeeded => "not_needed",
            Outcome::NotRun => "not_run",
            Outcome::Interrupted => "interrupted",
            Outcome::WouldRemove => "would_remove",
        }
    }
}

/// Why a run stopped before its last step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The stop flag was set (Ctrl-C in the CLI): the step being removed was
    /// finished, no other started.
    Interrupted,
    /// A line could not be written to the receipt: nothing more was removed.
    ReceiptWriteFailed,
    /// The free space of the goal's volume could not be read, so the goal
    /// cannot be checked: nothing more was removed.
    FreeSpaceUnreadable,
    /// A progress callback given by a program using disky as a library
    /// panicked (`disky::sdk`): nothing more was removed. The panic happened
    /// either just before a step (which then never started) or just after one
    /// was recorded as finished.
    CallbackPanicked,
}

impl StopReason {
    pub const ALL: [StopReason; 4] = [
        StopReason::Interrupted,
        StopReason::ReceiptWriteFailed,
        StopReason::FreeSpaceUnreadable,
        StopReason::CallbackPanicked,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::Interrupted => "interrupted",
            StopReason::ReceiptWriteFailed => "receipt_write_failed",
            StopReason::FreeSpaceUnreadable => "free_space_unreadable",
            StopReason::CallbackPanicked => "callback_panicked",
        }
    }
}

/// Reasons a step is `skipped` that are not one of [`crate::keep::KeepReason`]:
/// `disky apply` looked at the step before cleanup's checks, or compared it with
/// what the plan said.
pub const APPLY_REASONS: [&str; 5] = [
    // Not there any more. Not an error: the plan may have been applied before.
    "gone",
    // `$HOME`, `/`, a volume root, or a folder that holds the plan or receipt file.
    "protected_place",
    // On another volume than the goal's: removing it would free nothing there.
    "other_volume",
    // Another rebuild command than the plan says.
    "changed_since_plan",
    // Holds many more files (or, for a plan that measured the disk, bytes) than
    // when the plan was made: it may hold new work.
    "grown_since_plan",
];

/// The plan that was applied, as it was read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRef {
    /// Where it was read from, absolute.
    pub path: String,
    /// SHA-256 (64 lowercase hex digits) of the bytes that were parsed: the
    /// file is read once, and these are the bytes the run acted on.
    pub sha256: String,
    pub size_bytes: u64,
    /// The plan's own `created_at`.
    pub created_at: String,
    /// The disky that made the plan.
    pub disky_version: String,
}

/// The goal of a plan made by `disky plan --free`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptGoal {
    /// The free space WANTED on the volume, from the plan.
    pub free_wanted_bytes: u64,
    /// The path whose volume is measured, from the plan.
    pub volume: String,
}

/// A step as the plan lists it, before anything was done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedStep {
    /// Position in the plan, from 0; the order the steps are done in.
    pub index: u64,
    pub path: String,
    pub category: String,
    /// What puts the folder back: text from the plan, shown, never run.
    pub rebuild_command: String,
    /// What the plan expected this folder to free if only it goes.
    pub plan_expected_freed_bytes: Option<u64>,
}

/// First line of a receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Begin {
    /// Always `receipt`.
    pub kind: String,
    /// `MAJOR.MINOR`, see [`FORMAT_VERSION`].
    pub format_version: String,
    pub disky_version: String,
    /// RFC 3339 UTC.
    pub started_at: String,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    pub plan: PlanRef,
    pub removal: Removal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<ReceiptGoal>,
    /// Goal plans: the free space of the goal's volume before the first step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_before_bytes: Option<u64>,
    /// This file, absolute.
    pub receipt_path: String,
    /// Bytes reserved in the file for the lines to come; 0 when the file system
    /// could not reserve (the free space was checked instead).
    pub reserved_bytes: u64,
    pub steps: Vec<PlannedStep>,
}

/// Written before a folder is removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepStarted {
    pub index: u64,
    pub at: String,
    /// Free space of the volume right before the removal.
    pub free_before_bytes: Option<u64>,
    /// What the folder is expected to free, measured just now.
    pub expected_freed_bytes: Option<u64>,
    /// Disk blocks and files of the folder, measured just now.
    pub bytes: u64,
    pub files: u64,
}

/// How long the run waited for the free space to show what a removal freed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settle {
    pub waited_ms: u64,
    pub polls: u64,
    /// Free space grew by at least what was expected. `false` is not an error:
    /// the space can come back late (APFS), be held by a snapshot, or be taken
    /// by another program meanwhile; it is also `false` when either number is
    /// unknown.
    pub as_expected: bool,
}

/// Written after a step: what happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepFinished {
    pub index: u64,
    pub at: String,
    pub outcome: Outcome,
    /// `skipped`: why, a machine word (a [`crate::keep::KeepReason`] or one of
    /// [`APPLY_REASONS`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// A sentence: why it was skipped, or the error of a failed removal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_before_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_after_bytes: Option<u64>,
    /// What the folder was expected to free, measured right before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_freed_bytes: Option<u64>,
    /// `partial`: disk blocks of what was removed before it stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_removed: Option<u64>,
    /// `trashed`: where the folder is now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle: Option<Settle>,
}

/// Last line of a run that came to its end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct End {
    pub at: String,
    /// Set when the run did not do every step it could have.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<StopReason>,
    /// Free space of the volume at the very end (goal plans).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_after_bytes: Option<u64>,
}

/// One line of the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Begin(Begin),
    StepStarted(StepStarted),
    StepFinished(StepFinished),
    End(End),
}

impl Event {
    /// The name of the `$defs` entry in the schema.
    fn def(name: &str) -> Option<&'static str> {
        match name {
            "begin" => Some("Begin"),
            "step_started" => Some("StepStarted"),
            "step_finished" => Some("StepFinished"),
            "end" => Some("End"),
            _ => None,
        }
    }
}

/// A step with everything known about it: the document form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptStep {
    pub index: u64,
    pub path: String,
    pub category: String,
    pub rebuild_command: String,
    pub plan_expected_freed_bytes: Option<u64>,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_before_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_after_bytes: Option<u64>,
    /// `free_after_bytes - free_before_bytes`. Free space moves for other
    /// reasons too: this is not what the removal freed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_delta_bytes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_freed_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_removed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle: Option<Settle>,
}

/// How many steps ended each way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutcomeCounts {
    pub removed: u64,
    pub trashed: u64,
    pub partial: u64,
    pub failed: u64,
    pub skipped: u64,
    pub not_needed: u64,
    pub not_run: u64,
    pub interrupted: u64,
    pub would_remove: u64,
}

impl OutcomeCounts {
    fn add(&mut self, outcome: Outcome) {
        let slot = match outcome {
            Outcome::Removed => &mut self.removed,
            Outcome::Trashed => &mut self.trashed,
            Outcome::Partial => &mut self.partial,
            Outcome::Failed => &mut self.failed,
            Outcome::Skipped => &mut self.skipped,
            Outcome::NotNeeded => &mut self.not_needed,
            Outcome::NotRun => &mut self.not_run,
            Outcome::Interrupted => &mut self.interrupted,
            Outcome::WouldRemove => &mut self.would_remove,
        };
        *slot += 1;
    }
}

/// Sums over the steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptTotals {
    pub steps: u64,
    pub outcomes: OutcomeCounts,
    /// What the steps that went were expected to free: each measured right
    /// before its own removal, after the ones before it, so they add up.
    /// `null` when any of them could not be measured, and in a dry run (each
    /// folder is measured alone there, and folders that share data cannot be
    /// added).
    pub expected_freed_bytes: Option<u64>,
    /// What the file system said: free space at the end minus at the start of
    /// the goal's volume (goal plans), else the sum of the steps' deltas. NOT
    /// what the removals freed: other programs and the system change free
    /// space too.
    pub measured_delta_bytes: Option<i64>,
}

/// A receipt folded into one document: what `disky apply --format json`
/// prints, and what [`Receipt::from_journal`] makes of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// Always `receipt`.
    pub kind: String,
    pub format_version: String,
    pub disky_version: String,
    /// True for the report of a dry run: nothing was removed, no file written.
    pub dry_run: bool,
    /// The journal came to its `end` line (always true for a dry run).
    pub complete: bool,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    pub plan: PlanRef,
    /// The receipt file; absent for a dry run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_path: Option<String>,
    pub removal: Removal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<ReceiptGoal>,
    /// Goal plans: free space of the goal's volume before the first step and
    /// at the end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_before_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_after_bytes: Option<u64>,
    /// Goal plans: free space at the end is at or above what was wanted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_reached: Option<bool>,
    /// Goal plans that missed: by how much.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortfall_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<StopReason>,
    pub totals: ReceiptTotals,
    pub steps: Vec<ReceiptStep>,
}

/// Why a receipt could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptError {
    pub at: String,
    pub why: String,
}

impl fmt::Display for ReceiptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not a readable receipt: {}: {}", self.at, self.why)
    }
}

impl std::error::Error for ReceiptError {}

fn bad(at: impl Into<String>, why: impl Into<String>) -> ReceiptError {
    ReceiptError {
        at: at.into(),
        why: why.into(),
    }
}

fn check_time(at: &str, text: &str) -> Result<(), ReceiptError> {
    DateTime::parse_from_rfc3339(text)
        .map(|_| ())
        .map_err(|e| bad(at, format!("{text:?} is not an RFC 3339 time: {e}")))
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn delta(before: Option<u64>, after: Option<u64>) -> Option<i64> {
    Some(i64::try_from(after?).ok()? - i64::try_from(before?).ok()?)
}

impl Begin {
    /// The step lines of the document, all `not_run` for now.
    pub(crate) fn blank_steps(&self) -> Vec<ReceiptStep> {
        self.steps
            .iter()
            .map(|s| ReceiptStep {
                index: s.index,
                path: s.path.clone(),
                category: s.category.clone(),
                rebuild_command: s.rebuild_command.clone(),
                plan_expected_freed_bytes: s.plan_expected_freed_bytes,
                outcome: Outcome::NotRun,
                reason: None,
                detail: None,
                started_at: None,
                ended_at: None,
                free_before_bytes: None,
                free_after_bytes: None,
                measured_delta_bytes: None,
                expected_freed_bytes: None,
                bytes_removed: None,
                moved_to: None,
                settle: None,
            })
            .collect()
    }

    fn validate(&self) -> Result<(), ReceiptError> {
        if self.kind != "receipt" {
            return Err(bad(
                "/begin/kind",
                format!("is {:?}, not `receipt`", self.kind),
            ));
        }
        let major = self
            .format_version
            .split_once('.')
            .and_then(|(major, minor)| {
                (!minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| major.parse::<u64>().ok())
                    .flatten()
            })
            .ok_or_else(|| bad("/begin/format_version", "is not MAJOR.MINOR"))?;
        if major != FORMAT_MAJOR {
            return Err(bad(
                "/begin/format_version",
                format!(
                    "{:?} is not supported (this disky reads {FORMAT_MAJOR}.x)",
                    self.format_version
                ),
            ));
        }
        check_time("/begin/started_at", &self.started_at)?;
        check_time("/begin/plan/created_at", &self.plan.created_at)?;
        if !is_sha256(&self.plan.sha256) {
            return Err(bad("/begin/plan/sha256", "is not 64 lowercase hex digits"));
        }
        check_plain_absolute("/begin/plan/path", &self.plan.path)
            .map_err(|e| bad("/begin/plan/path", e.to_string()))?;
        check_plain_absolute("/begin/receipt_path", &self.receipt_path)
            .map_err(|e| bad("/begin/receipt_path", e.to_string()))?;
        if let Some(goal) = &self.goal {
            check_plain_absolute("/begin/goal/volume", &goal.volume)
                .map_err(|e| bad("/begin/goal/volume", e.to_string()))?;
        } else if self.free_before_bytes.is_some() {
            return Err(bad(
                "/begin/free_before_bytes",
                "is only there for a plan with a goal",
            ));
        }
        for (i, step) in self.steps.iter().enumerate() {
            if step.index != i as u64 {
                return Err(bad(
                    format!("/begin/steps/{i}/index"),
                    format!("is {}, the steps must be numbered 0, 1, 2 ...", step.index),
                ));
            }
            check_plain_absolute(&format!("/begin/steps/{i}/path"), &step.path)
                .map_err(|e| bad(format!("/begin/steps/{i}/path"), e.to_string()))?;
        }
        Ok(())
    }
}

impl StepFinished {
    fn validate(&self, removal: Removal, has_started: bool) -> Result<(), ReceiptError> {
        let at = format!("/step_finished/{}", self.index);
        check_time(&format!("{at}/at"), &self.at)?;
        if !Outcome::WRITTEN.contains(&self.outcome) {
            return Err(bad(
                format!("{at}/outcome"),
                format!(
                    "{} is not written in a step_finished line",
                    self.outcome.as_str()
                ),
            ));
        }
        let moved = match (self.outcome, removal) {
            (Outcome::Removed, Removal::Trash) => {
                Some("removed, but the run moves folders to the Trash")
            }
            (Outcome::Trashed, Removal::Delete) => Some("trashed, but the run removes for good"),
            _ => None,
        };
        if let Some(why) = moved {
            return Err(bad(format!("{at}/outcome"), why));
        }
        if (self.outcome == Outcome::Skipped) != self.reason.is_some() {
            return Err(bad(
                format!("{at}/reason"),
                "is there exactly when the outcome is `skipped`",
            ));
        }
        let touched = matches!(
            self.outcome,
            Outcome::Removed | Outcome::Trashed | Outcome::Partial | Outcome::Failed
        );
        if touched && !has_started {
            return Err(bad(
                at,
                "a folder was removed with no step_started line before it",
            ));
        }
        if self.moved_to.is_some() != (self.outcome == Outcome::Trashed) {
            return Err(bad(
                format!("{at}/moved_to"),
                "is there exactly when the outcome is `trashed`",
            ));
        }
        if self.bytes_removed.is_some() != (self.outcome == Outcome::Partial) {
            return Err(bad(
                format!("{at}/bytes_removed"),
                "is there exactly when the outcome is `partial`",
            ));
        }
        if matches!(self.outcome, Outcome::Partial | Outcome::Failed) && self.detail.is_none() {
            return Err(bad(
                format!("{at}/detail"),
                "a failed removal says what the error was",
            ));
        }
        for (field, text) in [("detail", &self.detail), ("reason", &self.reason)] {
            if text.as_ref().is_some_and(|t| t.len() > MAX_DETAIL_BYTES) {
                return Err(bad(
                    format!("{at}/{field}"),
                    format!("is longer than {MAX_DETAIL_BYTES} bytes"),
                ));
            }
        }
        Ok(())
    }
}

impl ReceiptStep {
    /// What the `step_started` line says. Until a `step_finished` line comes,
    /// the folder is `interrupted`.
    pub(crate) fn start(&mut self, e: &StepStarted) {
        self.outcome = Outcome::Interrupted;
        self.started_at = Some(e.at.clone());
        self.free_before_bytes = e.free_before_bytes;
        self.expected_freed_bytes = e.expected_freed_bytes;
    }

    /// What the `step_finished` line says.
    pub(crate) fn finish(&mut self, e: StepFinished) {
        self.outcome = e.outcome;
        self.reason = e.reason;
        self.detail = e.detail;
        self.ended_at = Some(e.at);
        self.free_before_bytes = e.free_before_bytes.or(self.free_before_bytes);
        self.free_after_bytes = e.free_after_bytes;
        self.expected_freed_bytes = e.expected_freed_bytes.or(self.expected_freed_bytes);
        self.bytes_removed = e.bytes_removed;
        self.moved_to = e.moved_to;
        self.settle = e.settle;
        self.measured_delta_bytes = delta(self.free_before_bytes, self.free_after_bytes);
    }
}

impl Receipt {
    /// Fold a journal (the bytes of a receipt file) into one document.
    ///
    /// Strict, like the plan reader: a line that is not JSON, has a repeated
    /// key, a NUL byte, a field the schema does not list (except `x_…`), an
    /// event out of order or for a step that does not exist, is refused. The
    /// one thing tolerated is a LAST line that was cut short (a crash in the
    /// middle of a write): it is ignored and the receipt is `complete: false`.
    /// A step that was started and never finished is `interrupted`; one that
    /// never started in a run that did not end is `not_run`.
    pub fn from_journal(bytes: &[u8]) -> Result<Receipt, ReceiptError> {
        let text =
            std::str::from_utf8(bytes).map_err(|_| bad("", "the file is not valid UTF-8"))?;
        let mut lines: Vec<&str> = text.split('\n').collect();
        // `split` leaves an empty piece after a final newline; anything else
        // after the last newline is a line that was cut short.
        let tail = lines.pop().unwrap_or("");
        let mut events: Vec<Event> = Vec::new();
        for (n, line) in lines.iter().enumerate() {
            events.push(parse_line(line, n + 1)?);
        }
        if !tail.is_empty() {
            // A last line that does not parse was cut short by a crash: the
            // receipt is what came before it.
            if let Ok(event) = parse_line(tail, lines.len() + 1) {
                events.push(event);
            }
        }
        Receipt::fold(events)
    }

    fn fold(events: Vec<Event>) -> Result<Receipt, ReceiptError> {
        let mut iter = events.into_iter();
        let Some(Event::Begin(begin)) = iter.next() else {
            return Err(bad("/1", "the first line must be the `begin` event"));
        };
        begin.validate()?;
        let n = begin.steps.len();
        let mut steps = begin.blank_steps();
        let mut started = vec![false; n];
        let mut finished = vec![false; n];
        let mut end: Option<End> = None;
        for (k, event) in iter.enumerate() {
            let at = format!("/{}", k + 2);
            if end.is_some() {
                return Err(bad(at, "a line after the `end` line"));
            }
            match event {
                Event::Begin(_) => return Err(bad(at, "a second `begin` line")),
                Event::StepStarted(e) => {
                    let i = usize::try_from(e.index)
                        .ok()
                        .filter(|i| *i < n)
                        .ok_or_else(|| bad(format!("{at}/index"), "is not a step of the plan"))?;
                    if started[i] || finished[i] {
                        return Err(bad(
                            at,
                            format!("step {i} started twice, or after it finished"),
                        ));
                    }
                    check_time(&format!("{at}/at"), &e.at)?;
                    started[i] = true;
                    steps[i].start(&e);
                }
                Event::StepFinished(e) => {
                    let i = usize::try_from(e.index)
                        .ok()
                        .filter(|i| *i < n)
                        .ok_or_else(|| bad(format!("{at}/index"), "is not a step of the plan"))?;
                    if finished[i] {
                        return Err(bad(at, format!("step {i} finished twice")));
                    }
                    e.validate(begin.removal, started[i])
                        .map_err(|r| bad(format!("{at}{}", r.at), r.why))?;
                    finished[i] = true;
                    steps[i].finish(e);
                }
                Event::End(e) => {
                    check_time(&format!("{at}/at"), &e.at)?;
                    end = Some(e);
                }
            }
        }
        Ok(Receipt::document(&begin, steps, end.as_ref(), false))
    }

    /// The document of a run: the steps as they ended, the totals, the goal
    /// arithmetic. `end` is `None` for a journal that never reached its end.
    pub(crate) fn document(
        begin: &Begin,
        steps: Vec<ReceiptStep>,
        end: Option<&End>,
        dry_run: bool,
    ) -> Receipt {
        let mut outcomes = OutcomeCounts::default();
        for s in &steps {
            outcomes.add(s.outcome);
        }
        let went = |s: &&ReceiptStep| {
            matches!(
                s.outcome,
                Outcome::Removed | Outcome::Trashed | Outcome::Partial
            )
        };
        // A dry run measures every folder alone, on the disk as it is: those
        // cannot be added (folders that share data free more together), so
        // there is no total.
        let expected_freed_bytes = (!dry_run)
            .then(|| {
                steps.iter().filter(went).try_fold(0u64, |sum, s| {
                    s.expected_freed_bytes.map(|b| sum.saturating_add(b))
                })
            })
            .flatten();
        let free_after_bytes = end.and_then(|e| e.free_after_bytes).or_else(|| {
            // A run that died: the last reading it took.
            steps
                .iter()
                .rev()
                .find_map(|s| s.free_after_bytes)
                .or(begin.free_before_bytes)
        });
        // A dry run reads no free space after anything: there is no "after".
        let free_after_bytes = begin
            .goal
            .as_ref()
            .and(free_after_bytes)
            .filter(|_| !dry_run);
        let measured_delta_bytes = if dry_run {
            None
        } else if begin.goal.is_some() {
            delta(begin.free_before_bytes, free_after_bytes)
        } else {
            let known: Vec<i64> = steps
                .iter()
                .filter_map(|s| s.measured_delta_bytes)
                .collect();
            (!known.is_empty()).then(|| known.iter().sum())
        };
        let (goal_reached, shortfall_bytes) = match (&begin.goal, free_after_bytes) {
            (Some(goal), Some(after)) => (
                Some(after >= goal.free_wanted_bytes),
                Some(goal.free_wanted_bytes.saturating_sub(after)).filter(|s| *s > 0),
            ),
            _ => (None, None),
        };
        Receipt {
            kind: "receipt".to_string(),
            format_version: FORMAT_VERSION.to_string(),
            disky_version: begin.disky_version.clone(),
            dry_run,
            complete: dry_run || end.is_some(),
            started_at: begin.started_at.clone(),
            ended_at: end.map(|e| e.at.clone()),
            host: begin.host.clone(),
            home: begin.home.clone(),
            plan: begin.plan.clone(),
            receipt_path: (!dry_run).then(|| begin.receipt_path.clone()),
            removal: begin.removal,
            goal: begin.goal.clone(),
            free_before_bytes: begin.free_before_bytes,
            free_after_bytes,
            goal_reached,
            shortfall_bytes,
            stopped: end.and_then(|e| e.stopped),
            totals: ReceiptTotals {
                steps: steps.len() as u64,
                outcomes,
                expected_freed_bytes,
                measured_delta_bytes,
            },
            steps,
        }
    }

    /// The document as JSON text: indented, one trailing newline.
    pub fn to_json_pretty(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).expect("a receipt always serialises");
        text.push('\n');
        text
    }
}

/// One line of a journal, read strictly.
fn parse_line(line: &str, number: usize) -> Result<Event, ReceiptError> {
    let at = format!("/{number}");
    let Strict(value) =
        serde_json::from_str::<Strict>(line).map_err(|e| bad(&at, e.to_string()))?;
    reject_nul(&value, &at).map_err(|e| bad(&at, e.to_string()))?;
    let name = value
        .get("event")
        .and_then(Value::as_str)
        .ok_or_else(|| bad(&at, "has no `event`"))?;
    let def = Event::def(name).ok_or_else(|| bad(&at, format!("unknown event {name:?}")))?;
    let reference = serde_json::json!({ "$ref": format!("#/$defs/{def}") });
    check_fields(&value, &reference, schema(), &at).map_err(|e| bad(&at, e.to_string()))?;
    let mut event: Event = serde_json::from_value(value).map_err(|e| bad(&at, e.to_string()))?;
    // `x_` fields were checked and are dropped by the typed read.
    if let Event::Begin(b) = &mut event {
        b.kind = b.kind.clone();
    }
    Ok(event)
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// The open receipt file: every line is appended and flushed to disk.
pub struct Journal {
    file: File,
    written: u64,
    /// Tests only (see `disky apply`): fail the append after this many lines.
    fail_after: Option<u64>,
    lines: u64,
}

impl Journal {
    /// Create the file (it must not exist: a receipt never replaces a file or
    /// follows a link), reserve room for every line of the run, and write the
    /// `begin` line. When the room cannot be had, or the line cannot be
    /// written, the file is removed again and the error says why: nothing is
    /// left behind. `begin.reserved_bytes` is set here.
    pub fn create(path: &Path, begin: &mut Begin) -> io::Result<Journal> {
        begin.reserved_bytes = 0;
        let probe = serde_json::to_string(&Event::Begin(begin.clone()))
            .map_err(io::Error::other)?
            .len() as u64;
        let reserve = probe
            .saturating_add(32)
            .saturating_add((begin.steps.len() as u64).saturating_mul(STEP_BUDGET))
            .saturating_add(END_BUDGET);
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        let mut journal = Journal {
            file,
            written: 0,
            fail_after: None,
            lines: 0,
        };
        let made = (|| {
            let reserved = reserve_room(&journal.file, reserve)?;
            if !reserved {
                // This file system cannot reserve: prove there is room instead.
                let folder = path.parent().unwrap_or(Path::new("."));
                if let Ok(volume) = crate::volume::probe(folder) {
                    if volume.free_bytes < reserve.saturating_mul(2) {
                        return Err(io::Error::from_raw_os_error(libc::ENOSPC));
                    }
                }
            }
            begin.reserved_bytes = if reserved { reserve } else { 0 };
            journal.append(&Event::Begin(begin.clone()))
        })();
        match made {
            Ok(()) => Ok(journal),
            Err(e) => {
                drop(journal);
                let _ = std::fs::remove_file(path);
                Err(e)
            }
        }
    }

    /// Make the next append after `lines` lines fail (tests only).
    pub fn fail_after(&mut self, lines: u64) {
        self.fail_after = Some(lines);
    }

    /// Append one line and flush it to the disk. One `write` call, so a kill
    /// leaves at most the last line cut short.
    pub fn append(&mut self, event: &Event) -> io::Result<()> {
        if self.fail_after.is_some_and(|n| self.lines >= n) {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        let mut line = serde_json::to_string(event).map_err(io::Error::other)?;
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        self.file.sync_data()?;
        self.written += line.len() as u64;
        self.lines += 1;
        Ok(())
    }

    /// Give back the room that was reserved and not used. Best effort.
    pub fn finish(self) {
        let _ = self.file.set_len(self.written);
    }
}

/// Reserve `len` bytes for the file without changing its length: appends then
/// find the room already taken. `Ok(false)`: this file system or system cannot
/// reserve (not an error). A full disk is an error (`ENOSPC`).
#[cfg(target_os = "linux")]
fn reserve_room(file: &File, len: u64) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let len = libc::off_t::try_from(len).map_err(|_| io::Error::from_raw_os_error(libc::EFBIG))?;
    // SAFETY: a valid descriptor and plain integers.
    let result = unsafe { libc::fallocate(file.as_raw_fd(), libc::FALLOC_FL_KEEP_SIZE, 0, len) };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EOPNOTSUPP) | Some(libc::ENOSYS) | Some(libc::EINVAL) => Ok(false),
        _ => Err(error),
    }
}

#[cfg(target_os = "macos")]
fn reserve_room(file: &File, len: u64) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let len = libc::off_t::try_from(len).map_err(|_| io::Error::from_raw_os_error(libc::EFBIG))?;
    let mut store = libc::fstore_t {
        fst_flags: libc::F_ALLOCATEALL,
        fst_posmode: libc::F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: len,
        fst_bytesalloc: 0,
    };
    // SAFETY: a valid descriptor and a valid `fstore_t` that lives through the call.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &mut store) };
    if result != -1 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOTSUP) | Some(libc::EINVAL) => Ok(false),
        _ => Err(error),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn reserve_room(_file: &File, _len: u64) -> io::Result<bool> {
    Ok(false)
}

/// Where a receipt goes when `--receipt` is not given: the data folder of disky
/// (next to the snapshots), `receipts/apply-<time, to the millisecond>-<first 8 of the plan hash>.jsonl`.
pub fn default_path(now: DateTime<Utc>, plan_sha256: &str) -> PathBuf {
    crate::snapshots::snapshot_dir()
        .join("receipts")
        .join(default_name(now, plan_sha256))
}

/// The file name of a receipt that is not named by the caller:
/// `apply-<time, to the millisecond>-<first 8 of the plan hash>.jsonl`.
pub fn default_name(now: DateTime<Utc>, plan_sha256: &str) -> String {
    format!(
        "apply-{}-{}.jsonl",
        now.format("%Y%m%dT%H%M%S%3fZ"),
        &plan_sha256[..8.min(plan_sha256.len())]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn begin(steps: usize, goal: bool) -> Begin {
        Begin {
            kind: "receipt".to_string(),
            format_version: FORMAT_VERSION.to_string(),
            disky_version: "0.13.0".to_string(),
            started_at: "2026-12-24T10:00:00.000Z".to_string(),
            host: "box".to_string(),
            home: Some("/home/me".to_string()),
            plan: PlanRef {
                path: "/home/me/plan.json".to_string(),
                sha256: "a".repeat(64),
                size_bytes: 1234,
                created_at: "2026-12-24T09:00:00Z".to_string(),
                disky_version: "0.13.0".to_string(),
            },
            removal: Removal::Delete,
            goal: goal.then(|| ReceiptGoal {
                free_wanted_bytes: 1000,
                volume: "/home/me".to_string(),
            }),
            free_before_bytes: goal.then_some(100),
            receipt_path: "/home/me/r.jsonl".to_string(),
            reserved_bytes: 0,
            steps: (0..steps as u64)
                .map(|i| PlannedStep {
                    index: i,
                    path: format!("/home/me/p{i}/node_modules"),
                    category: "node_modules".to_string(),
                    rebuild_command: "npm ci".to_string(),
                    plan_expected_freed_bytes: Some(500),
                })
                .collect(),
        }
    }

    fn started(index: u64, before: u64) -> Event {
        Event::StepStarted(StepStarted {
            index,
            at: "2026-12-24T10:00:01.000Z".to_string(),
            free_before_bytes: Some(before),
            expected_freed_bytes: Some(500),
            bytes: 600,
            files: 7,
        })
    }

    fn finished(index: u64, outcome: Outcome, before: u64, after: u64) -> Event {
        Event::StepFinished(StepFinished {
            index,
            at: "2026-12-24T10:00:02.000Z".to_string(),
            outcome,
            reason: None,
            detail: None,
            free_before_bytes: Some(before),
            free_after_bytes: Some(after),
            expected_freed_bytes: Some(500),
            bytes_removed: None,
            moved_to: None,
            settle: Some(Settle {
                waited_ms: 0,
                polls: 1,
                as_expected: true,
            }),
        })
    }

    fn end(stopped: Option<StopReason>, free_after: Option<u64>) -> Event {
        Event::End(End {
            at: "2026-12-24T10:00:09.000Z".to_string(),
            stopped,
            free_after_bytes: free_after,
        })
    }

    fn journal(events: &[Event]) -> String {
        events
            .iter()
            .map(|e| format!("{}\n", serde_json::to_string(e).unwrap()))
            .collect()
    }

    #[test]
    fn a_whole_journal_folds_to_one_document_with_the_numbers_of_its_steps() {
        let text = journal(&[
            Event::Begin(begin(3, true)),
            started(0, 100),
            finished(0, Outcome::Removed, 100, 610),
            started(1, 610),
            finished(1, Outcome::Removed, 610, 1100),
            {
                let mut e = finished(2, Outcome::NotNeeded, 0, 0);
                if let Event::StepFinished(f) = &mut e {
                    f.free_before_bytes = None;
                    f.free_after_bytes = None;
                    f.expected_freed_bytes = None;
                    f.settle = None;
                }
                e
            },
            end(None, Some(1100)),
        ]);
        let receipt = Receipt::from_journal(text.as_bytes()).unwrap();
        assert!(receipt.complete && !receipt.dry_run);
        assert_eq!(receipt.totals.outcomes.removed, 2);
        assert_eq!(receipt.totals.outcomes.not_needed, 1);
        assert_eq!(receipt.totals.expected_freed_bytes, Some(1000));
        assert_eq!(receipt.free_before_bytes, Some(100));
        assert_eq!(receipt.free_after_bytes, Some(1100));
        assert_eq!(receipt.totals.measured_delta_bytes, Some(1000));
        assert_eq!(receipt.goal_reached, Some(true));
        assert_eq!(receipt.shortfall_bytes, None);
        assert_eq!(receipt.steps[0].measured_delta_bytes, Some(510));
        assert_eq!(receipt.steps[2].outcome, Outcome::NotNeeded);
        let value = serde_json::to_value(&receipt).unwrap();
        assert_eq!(value["steps"][1]["free_after_bytes"], 1100);
    }

    #[test]
    fn a_journal_that_stops_after_step_started_says_the_folder_may_be_gone() {
        let text = journal(&[
            Event::Begin(begin(3, false)),
            started(0, 100),
            finished(0, Outcome::Removed, 100, 610),
            started(1, 610),
        ]);
        let receipt = Receipt::from_journal(text.as_bytes()).unwrap();
        assert!(!receipt.complete);
        let outcomes: Vec<Outcome> = receipt.steps.iter().map(|s| s.outcome).collect();
        assert_eq!(
            outcomes,
            [Outcome::Removed, Outcome::Interrupted, Outcome::NotRun]
        );
        // What the run knew about the folder it was removing is kept.
        assert_eq!(receipt.steps[1].free_before_bytes, Some(610));
        assert_eq!(receipt.steps[1].expected_freed_bytes, Some(500));
        assert_eq!(receipt.totals.outcomes.interrupted, 1);
        assert_eq!(receipt.totals.outcomes.not_run, 1);
    }

    #[test]
    fn a_last_line_cut_short_by_a_crash_is_ignored_and_no_other_bad_line_is() {
        let mut text = journal(&[Event::Begin(begin(2, false)), started(0, 100)]);
        let whole = serde_json::to_string(&finished(0, Outcome::Removed, 100, 610)).unwrap();
        let cut = &whole[..whole.len() / 2];
        let torn = format!("{text}{cut}");
        let receipt = Receipt::from_journal(torn.as_bytes()).unwrap();
        assert_eq!(receipt.steps[0].outcome, Outcome::Interrupted);
        // The same bytes in the MIDDLE of the file are a corrupt receipt.
        text.push_str(cut);
        text.push('\n');
        text.push_str(&serde_json::to_string(&started(1, 5)).unwrap());
        text.push('\n');
        assert!(Receipt::from_journal(text.as_bytes()).is_err());
    }

    #[test]
    fn the_reader_refuses_what_a_writer_never_writes() {
        let ok = |events: &[Event]| Receipt::from_journal(journal(events).as_bytes());
        let b = || Event::Begin(begin(2, false));
        // Not starting with `begin`, a second `begin`, lines after `end`.
        assert!(ok(&[started(0, 1)]).is_err());
        assert!(ok(&[b(), b()]).is_err());
        assert!(ok(&[b(), end(None, None), started(0, 1)]).is_err());
        // A step that is not in the plan, started or finished twice.
        assert!(ok(&[b(), started(2, 1)]).is_err());
        assert!(ok(&[b(), started(0, 1), started(0, 1)]).is_err());
        assert!(ok(&[
            b(),
            started(0, 1),
            finished(0, Outcome::Removed, 1, 2),
            finished(0, Outcome::Removed, 1, 2)
        ])
        .is_err());
        // A folder removed with no `step_started` before it.
        assert!(ok(&[b(), finished(0, Outcome::Removed, 1, 2)]).is_err());
        // Outcomes only the reader makes, a `skipped` with no reason, a
        // `trashed` in a run that deletes.
        for outcome in [Outcome::NotRun, Outcome::Interrupted, Outcome::WouldRemove] {
            assert!(ok(&[b(), started(0, 1), finished(0, outcome, 1, 2)]).is_err());
        }
        assert!(ok(&[b(), finished(0, Outcome::Skipped, 1, 2)]).is_err());
        assert!(ok(&[b(), started(0, 1), finished(0, Outcome::Trashed, 1, 2)]).is_err());
        // Steps not numbered from 0, a bad hash, a wrong kind or version.
        let mut broken = begin(2, false);
        broken.steps[1].index = 5;
        assert!(ok(&[Event::Begin(broken)]).is_err());
        let mut broken = begin(1, false);
        broken.plan.sha256 = "ABC".to_string();
        assert!(ok(&[Event::Begin(broken)]).is_err());
        let mut broken = begin(1, false);
        broken.format_version = "2.0".to_string();
        assert!(ok(&[Event::Begin(broken)]).is_err());
        let mut broken = begin(1, false);
        broken.kind = "plan".to_string();
        assert!(ok(&[Event::Begin(broken)]).is_err());
    }

    #[test]
    fn unknown_fields_repeated_keys_and_nul_bytes_are_refused_but_x_fields_pass() {
        let line = serde_json::to_value(started(0, 1)).unwrap();
        let begin_line = serde_json::to_string(&Event::Begin(begin(1, false))).unwrap();
        let with = |extra: (&str, Value)| {
            let mut value = line.clone();
            value[extra.0] = extra.1;
            format!("{begin_line}\n{value}\n")
        };
        assert!(Receipt::from_journal(with(("x_note", json!("hi"))).as_bytes()).is_ok());
        assert!(Receipt::from_journal(with(("note", json!("hi"))).as_bytes()).is_err());
        let repeated = format!(
            "{begin_line}\n{{\"event\":\"step_started\",\"index\":0,\"index\":0,\"at\":\"2026-12-24T10:00:01.000Z\",\"free_before_bytes\":null,\"expected_freed_bytes\":null,\"bytes\":0,\"files\":0}}\n"
        );
        assert!(Receipt::from_journal(repeated.as_bytes()).is_err());
        let nul = begin_line.replace("npm ci", "npm\\u0000ci");
        assert!(Receipt::from_journal(format!("{nul}\n").as_bytes()).is_err());
    }

    #[test]
    fn a_dry_run_document_has_no_file_and_counts_what_would_go() {
        let b = begin(2, false);
        let mut steps = b.blank_steps();
        steps[0].outcome = Outcome::WouldRemove;
        steps[0].expected_freed_bytes = Some(500);
        steps[1].outcome = Outcome::Skipped;
        steps[1].reason = Some("gone".to_string());
        let doc = Receipt::document(&b, steps, None, true);
        assert!(doc.dry_run && doc.complete);
        assert_eq!(doc.receipt_path, None);
        assert_eq!(doc.totals.outcomes.would_remove, 1);
        assert_eq!(doc.totals.outcomes.skipped, 1);
        // Each folder was measured alone: no total in a dry run.
        assert_eq!(doc.totals.expected_freed_bytes, None);
        assert_eq!(doc.free_after_bytes, None);
    }

    #[test]
    fn a_goal_that_is_missed_says_by_how_much() {
        let text = journal(&[
            Event::Begin(begin(1, true)),
            started(0, 100),
            finished(0, Outcome::Removed, 100, 400),
            end(None, Some(400)),
        ]);
        let receipt = Receipt::from_journal(text.as_bytes()).unwrap();
        assert_eq!(receipt.goal_reached, Some(false));
        assert_eq!(receipt.shortfall_bytes, Some(600));
    }

    #[test]
    fn details_are_cut_at_a_character_boundary() {
        let long = "é".repeat(2000);
        let cut = cut_detail(&long);
        assert!(cut.len() <= MAX_DETAIL_BYTES);
        assert!(cut.ends_with("..."));
        assert_eq!(cut_detail("short"), "short");
    }

    #[test]
    fn the_journal_reserves_room_appends_lines_and_gives_back_what_it_did_not_use() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("r.jsonl");
        let mut b = begin(2, false);
        let mut journal = Journal::create(&file, &mut b).unwrap();
        journal.append(&started(0, 1)).unwrap();
        journal
            .append(&finished(0, Outcome::Removed, 1, 2))
            .unwrap();
        journal.finish();
        let bytes = std::fs::read(&file).unwrap();
        assert!(bytes.ends_with(b"\n"));
        assert_eq!(bytes.iter().filter(|b| **b == b'\n').count(), 3);
        let receipt = Receipt::from_journal(&bytes).unwrap();
        assert_eq!(receipt.steps[0].outcome, Outcome::Removed);
        // The `begin` line says how much was reserved.
        let first = std::str::from_utf8(&bytes).unwrap().lines().next().unwrap();
        let value: Value = serde_json::from_str(first).unwrap();
        assert_eq!(value["reserved_bytes"], b.reserved_bytes);
        // It never replaces a file, nor follows a link.
        assert!(Journal::create(&file, &mut b).is_err());
        let link = tmp.path().join("link.jsonl");
        std::os::unix::fs::symlink(tmp.path().join("target.jsonl"), &link).unwrap();
        assert!(Journal::create(&link, &mut b).is_err());
        assert!(!tmp.path().join("target.jsonl").exists());
    }

    #[test]
    fn a_failed_append_is_an_error_and_a_failed_create_leaves_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("r.jsonl");
        let mut b = begin(1, false);
        let mut journal = Journal::create(&file, &mut b).unwrap();
        journal.fail_after(1);
        assert!(journal.append(&started(0, 1)).is_err());
        // The folder of the file is missing: an error, and nothing was made.
        let missing = tmp.path().join("no/such/folder/r.jsonl");
        assert!(Journal::create(&missing, &mut b).is_err());
    }

    #[test]
    fn the_default_place_is_next_to_the_snapshots_and_names_the_plan() {
        let now: DateTime<Utc> = "2026-12-24T10:00:00Z".parse().unwrap();
        let path = default_path(now, &"ab".repeat(32));
        assert!(path.ends_with("receipts/apply-20261224T100000000Z-abababab.jsonl"));
    }

    // --- the schema and the types say the same -------------------------------

    fn resolve<'a>(node: &'a Value, root: &'a Value) -> &'a Value {
        match node.get("$ref").and_then(Value::as_str) {
            Some(reference) => root.pointer(reference.trim_start_matches('#')).unwrap(),
            None => node,
        }
    }

    /// Every object of `value` (a maximal example: every optional field set) has
    /// exactly the keys its schema lists.
    fn same_keys(value: &Value, node: &Value, root: &Value, at: &str) {
        let node = resolve(node, root);
        match value {
            Value::Object(map) => {
                let listed: std::collections::BTreeSet<&String> = node["properties"]
                    .as_object()
                    .unwrap_or_else(|| panic!("{at}: the schema lists no properties"))
                    .keys()
                    .collect();
                let found: std::collections::BTreeSet<&String> = map.keys().collect();
                assert_eq!(
                    listed, found,
                    "{at}: schema properties and type fields differ"
                );
                for (key, item) in map {
                    same_keys(item, &node["properties"][key], root, &format!("{at}/{key}"));
                }
            }
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    same_keys(item, &node["items"], root, &format!("{at}/{i}"));
                }
            }
            _ => {}
        }
    }

    fn maximal_finished() -> StepFinished {
        StepFinished {
            index: 0,
            at: "2026-12-24T10:00:02.000Z".to_string(),
            outcome: Outcome::Partial,
            reason: Some("gone".to_string()),
            detail: Some("x".to_string()),
            free_before_bytes: Some(1),
            free_after_bytes: Some(2),
            expected_freed_bytes: Some(3),
            bytes_removed: Some(4),
            moved_to: Some("/home/me/.Trash/x".to_string()),
            settle: Some(Settle {
                waited_ms: 1,
                polls: 2,
                as_expected: false,
            }),
        }
    }

    #[test]
    fn every_line_and_the_document_have_exactly_the_fields_of_the_schema() {
        let root = schema();
        let line = |event: Event, def: &str| {
            let value = serde_json::to_value(&event).unwrap();
            same_keys(
                &value,
                &json!({ "$ref": format!("#/$defs/{def}") }),
                root,
                def,
            );
        };
        line(Event::Begin(begin(2, true)), "Begin");
        line(started(0, 1), "StepStarted");
        line(Event::StepFinished(maximal_finished()), "StepFinished");
        line(end(Some(StopReason::Interrupted), Some(1)), "End");
        // The document: every optional field of the step and of the receipt set.
        let b = begin(1, true);
        let mut steps = b.blank_steps();
        steps[0].start(&StepStarted {
            index: 0,
            at: "2026-12-24T10:00:01.000Z".to_string(),
            free_before_bytes: Some(1),
            expected_freed_bytes: Some(3),
            bytes: 4,
            files: 5,
        });
        steps[0].finish(maximal_finished());
        let e = End {
            at: "2026-12-24T10:00:09.000Z".to_string(),
            stopped: Some(StopReason::ReceiptWriteFailed),
            free_after_bytes: Some(1100),
        };
        let mut doc = Receipt::document(&b, steps, Some(&e), false);
        doc.shortfall_bytes = Some(5);
        let value = serde_json::to_value(&doc).unwrap();
        same_keys(&value, root, root, "");
    }

    #[test]
    fn schema_enums_are_exactly_the_enums_of_the_types() {
        let root = schema();
        let names = |def: &str| -> Vec<String> {
            root["$defs"][def]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap().to_string())
                .collect()
        };
        let strings = |items: Vec<&str>| items.into_iter().map(String::from).collect::<Vec<_>>();
        assert_eq!(
            names("Removal"),
            strings(Removal::ALL.iter().map(|r| r.as_str()).collect())
        );
        assert_eq!(
            names("Outcome"),
            strings(Outcome::ALL.iter().map(|o| o.as_str()).collect())
        );
        assert_eq!(
            names("StopReason"),
            strings(StopReason::ALL.iter().map(|r| r.as_str()).collect())
        );
        let mut reasons: Vec<&str> = crate::keep::KeepReason::ALL
            .iter()
            .map(|r| r.as_str())
            .collect();
        reasons.extend(APPLY_REASONS);
        assert_eq!(names("Reason"), strings(reasons));
        // What a `step_finished` line may carry.
        let written: Vec<String> = root["$defs"]["StepFinished"]["properties"]["outcome"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            written,
            strings(Outcome::WRITTEN.iter().map(|o| o.as_str()).collect())
        );
        // The counts have one slot per outcome.
        let counts: Vec<&str> = root["$defs"]["OutcomeCounts"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut every: Vec<&str> = Outcome::ALL.iter().map(|o| o.as_str()).collect();
        every.sort_unstable();
        assert_eq!(counts, every);
        assert_eq!(root["properties"]["kind"]["const"], "receipt");
        assert_eq!(
            root["$defs"]["FormatVersion"]["pattern"].as_str().unwrap(),
            format!("^{FORMAT_MAJOR}\\.[0-9]+$")
        );
        assert!(FORMAT_VERSION.starts_with(&format!("{FORMAT_MAJOR}.")));
        // `x_` fields are allowed exactly where the reader allows them, and
        // nowhere is another unknown field.
        fn walk(node: &Value, at: &str) {
            if let Some(object) = node.as_object() {
                if object.get("properties").is_some() {
                    assert_eq!(
                        object.get("additionalProperties"),
                        Some(&json!(false)),
                        "{at}"
                    );
                    assert!(
                        object
                            .get("patternProperties")
                            .is_some_and(|p| p.get("^x_").is_some()),
                        "{at}"
                    );
                }
                for (k, v) in object {
                    walk(v, &format!("{at}/{k}"));
                }
            } else if let Some(items) = node.as_array() {
                for (i, v) in items.iter().enumerate() {
                    walk(v, &format!("{at}/{i}"));
                }
            }
        }
        walk(root, "");
    }
}
