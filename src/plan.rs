//! The plan format: one description of "what disky found it may remove" for
//! people, agents and code. `disky cleanup --plan FILE` writes one; the JSON
//! Schema is `schema/plan.schema.json` (embedded here, printed by `disky
//! schema --plan`).
//!
//! A plan lists **steps** (folders that passed every check when the plan was
//! made, each with the evidence a tool rebuilds it and why it is in the plan),
//! the **kept** paths with disky's machine reasons, the exclusions in force,
//! how many processes could not be inspected, and the totals. The step is the
//! existing [`CleanupHit`] plus `why`, the kept entry is the existing [`Kept`]
//! plus `path_lossy`: the same names as `disky cleanup --format json`.
//!
//! Steps of `disky cleanup --plan` come biggest first, then by path; `kept` is
//! ordered by path: the same findings always give the same text.
//!
//! # A plan with a goal (`disky plan --free`)
//!
//! The same document, with a `goal` and the steps **in the order to do them**.
//! `goal.free_wanted_bytes` is the free space WANTED on the volume (not the
//! amount to free); the plan lists steps until the space they are expected to
//! give, added to the free space now, reaches it, and stops there. Each step
//! says what it adds AFTER the steps before it (`adds_expected_freed_bytes`,
//! "marginal") and the running sum (`running_expected_freed_bytes`), so the
//! steps add up to `totals.expected_freed_bytes` even when folders share hard
//! links or APFS clones (two folders holding clones of one file: the first
//! adds about 0, the second the whole file). Candidates that passed every check
//! and are not steps are in `left_out` with a reason (`goal_reached`,
//! `adds_nothing`, `unknown_space`, `other_volume`): not `kept`, which is
//! only for what a check refused. A goal that cannot be reached has
//! `goal.reached == false` and `goal.shortfall_bytes`. The reader checks the
//! running sums, the goal arithmetic, that the plan stops at the goal (no step
//! after the one that reaches it) and that the last step adds something.
//!
//! # A plan is data, never permission
//!
//! Anything that reads a plan back (a person's script, an agent, `disky
//! apply`) holds untrusted text: the file may be old, edited, or made
//! by someone else. The disk may have changed since `created_at`, and a path
//! in a plan may now be a link to somewhere else, tracked by git, or used by a
//! process. **A reader that acts on a plan must run every check again, on the
//! disk, right before it touches anything** (`keep::check`, the exclusions,
//! `rebuild::judge`, git, the process table: what `disky cleanup` runs). Nothing
//! in a plan is a reason to skip one. `disky apply` (see [`crate::apply_plan`])
//! is the one thing in this crate that acts on a plan, and it does so through
//! the same functions `disky cleanup --path` uses, after a few more
//! refusals of its own (a plan for another machine, a step that is not a
//! cleanup target, a plan that is too old).
//!
//! [`Plan::parse`] is the reader. It refuses, with a [`PlanError`] that names
//! the place in the document:
//! - a `format_version` whose major number is not [`FORMAT_MAJOR`];
//! - any field the schema does not list, except names starting with `x_`.
//!   A minor version may only add `x_` fields (information: they never change
//!   what a step means and are dropped when parsing); anything that changes
//!   meaning is a new major version, which an old reader refuses;
//! - the same key twice in one object (two readers could disagree on which one
//!   counts);
//! - a NUL byte anywhere in the document;
//! - a path that is not absolute and in plain form: no empty, `.` or `..`
//!   part, no trailing `/`. (`kept` entries with reason `relative_path` are
//!   the one place a relative path is written: it says what was left alone,
//!   and it is never acted on);
//! - totals that do not match the steps, a step that is not labelled
//!   `rebuilt` or has no evidence, a repeated step path, a `bytes_basis` that
//!   does not fit the source.
//!
//! # What `bytes` means
//!
//! `bytes_basis` says it, once for the whole plan. For a snapshot run it is
//! `snapshot_logical`: the sizes recorded in the snapshot when it was scanned
//! (`st_size`, what an application sees; sparse files count their declared
//! size). For `--path` it is `measured_on_disk`: allocated blocks measured when
//! the plan was made. Neither says how much space comes back (APFS clones and
//! snapshots are not looked at).
//!
//! # Paths that are not valid text
//!
//! JSON text is UTF-8. A snapshot stores a name that is not valid UTF-8 with
//! U+FFFD in place of the bad bytes (`scan` uses a lossy conversion), disky's
//! messages do the same for links and `--paths-stdin0` input, and such a
//! "path" names nothing. So a plan never trusts a name with U+FFFD: a kept
//! entry that has U+FFFD in `path`, `link`, `real_path` or `volume` carries
//! `path_lossy: true`, whatever its `reason` (the schema and the parser both
//! check the flag matches), and a candidate
//! with U+FFFD in any of its paths is left out of `steps` and listed in `kept`
//! as `unresolvable`. The cost: a real folder whose name contains U+FFFD
//! itself is never a step.

use crate::cleanup::{CleanupHit, NotInspectedCount};
use crate::find_targets::MAX_UNREADABLE_EXAMPLES;
use crate::keep::{KeepReason, Kept};
use crate::rebuild::Label;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fmt;
use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;

/// Version this disky writes: `MAJOR.MINOR`.
pub const FORMAT_VERSION: &str = "1.0";

/// The only major version this disky reads.
pub const FORMAT_MAJOR: u64 = 1;

/// The JSON Schema of a plan, draft 2020-12.
pub const SCHEMA_JSON: &str = include_str!("../schema/plan.schema.json");

/// Tools whose cache folders can be in a plan. uv and pnpm are not: they remove
/// their own cache, so disky has nothing to plan for them.
const PLANNABLE_TOOL_CACHES: [&str; 2] = ["sccache", "bun"];

/// The embedded schema, parsed once.
pub fn schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(SCHEMA_JSON).expect("schema/plan.schema.json is valid JSON")
    })
}

/// What every `bytes` in a plan means (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BytesBasis {
    /// Sizes recorded in the snapshot when it was scanned (`st_size`).
    SnapshotLogical,
    /// Disk blocks measured when the plan was made.
    MeasuredOnDisk,
}

impl BytesBasis {
    pub const ALL: [BytesBasis; 2] = [BytesBasis::SnapshotLogical, BytesBasis::MeasuredOnDisk];

    pub fn as_str(self) -> &'static str {
        match self {
            BytesBasis::SnapshotLogical => "snapshot_logical",
            BytesBasis::MeasuredOnDisk => "measured_on_disk",
        }
    }
}

/// Where the candidates came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanSource {
    /// `disky cleanup --snapshot`.
    Snapshot {
        /// The snapshot database, as an absolute path.
        snapshot: String,
        /// The folder that was scanned, as the snapshot stores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scan_root: Option<String>,
        /// When the scan started, RFC 3339 UTC.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scanned_at: Option<String>,
        /// False when the scan was cancelled.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scan_complete: Option<bool>,
        targets: Vec<String>,
        /// The most candidates the run would list; absent when there is no
        /// limit (`disky plan --free` looks at every candidate).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    /// `disky plan --free` with no snapshot: the folders found by looking in
    /// `root` when the plan was made. Nothing was stored.
    Walk {
        /// The folder that was searched, an absolute path.
        root: String,
        /// The cleanup target categories that were looked for.
        targets: Vec<String>,
        /// Files and folders seen while searching.
        entries_seen: u64,
        /// Folders the search could not read (permission denied, an I/O
        /// error). What is inside them was not seen: a candidate there is
        /// missing from the plan, and the space it would give is not counted.
        unreadable_folders: u64,
        /// Up to [`MAX_UNREADABLE_EXAMPLES`] of them, in path order, as text
        /// (U+FFFD for a name that is not valid text). Provenance only.
        unreadable_examples: Vec<String>,
    },
    /// `disky cleanup --path` / `--paths-stdin0`.
    Paths {
        /// What the caller named, as text.
        paths: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_cache: Option<String>,
    },
}

impl PlanSource {
    /// The only basis the source can honestly claim.
    pub fn bytes_basis(&self) -> BytesBasis {
        match self {
            PlanSource::Snapshot { .. } => BytesBasis::SnapshotLogical,
            PlanSource::Walk { .. } | PlanSource::Paths { .. } => BytesBasis::MeasuredOnDisk,
        }
    }
}

/// The machine and the home folder a plan was made for. `disky apply` does
/// nothing with a plan that does not say it is for this machine and this HOME
/// (the same folder names exist on many machines), so a plan copied from
/// another computer, or edited to claim another one, removes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MadeOn {
    /// The host name (`gethostname`) of the machine that made the plan.
    pub host: String,
    /// `$HOME` as it was when the plan was made; absent when it was not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
}

impl MadeOn {
    /// This machine and this `$HOME`.
    pub fn here() -> MadeOn {
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(|h| h.to_string_lossy().into_owned());
        MadeOn::with_home(home)
    }

    /// This machine and the given home folder (`None`: no home). Reads no
    /// environment variable: a program using disky as a library says which
    /// home it means ([`crate::sdk`]).
    pub fn with_home(home: Option<String>) -> MadeOn {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is valid for `buf.len()` bytes; the last byte is
        // never written, so the result is always NUL terminated.
        let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } == 0;
        let end = buf.iter().position(|b| *b == 0).unwrap_or(0);
        let host = if ok {
            String::from_utf8_lossy(&buf[..end]).into_owned()
        } else {
            String::new()
        };
        MadeOn { host, home }
    }
}

/// An exclusion rule in force for the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanExclusion {
    /// The pattern as written.
    pub pattern: String,
    /// The `.diskyignore` file, or `--exclude`.
    pub source: String,
}

/// One folder disky found it may remove: a [`CleanupHit`] and why it is here.
/// Not permission to remove it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    #[serde(flatten)]
    pub hit: CleanupHit,
    /// Why the folder is in the plan.
    pub why: String,
    /// Goal plans only: what removing this folder adds AFTER the steps before
    /// it (its `expected_freed_bytes` is what it frees alone). Can be more than
    /// `expected_freed_bytes` (the second of two clones) or less (a folder
    /// inside an earlier step), and 0 for a step that shares data with the
    /// steps after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adds_expected_freed_bytes: Option<u64>,
    /// Goal plans only: what steps 1 to this one add up to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_expected_freed_bytes: Option<u64>,
}

/// Why a candidate that passed every check is not a step of a goal plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftOutReason {
    /// The goal was reached by the steps before it.
    GoalReached,
    /// Removing it adds nothing after the steps (it shares everything with
    /// folders that stay, or frees nothing).
    AddsNothing,
    /// What removing it frees could not be measured, so it cannot count
    /// towards the goal.
    UnknownSpace,
    /// It is on another volume than the one with the goal: removing it frees
    /// nothing there.
    OtherVolume,
}

impl LeftOutReason {
    pub const ALL: [LeftOutReason; 4] = [
        LeftOutReason::GoalReached,
        LeftOutReason::AddsNothing,
        LeftOutReason::UnknownSpace,
        LeftOutReason::OtherVolume,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LeftOutReason::GoalReached => "goal_reached",
            LeftOutReason::AddsNothing => "adds_nothing",
            LeftOutReason::UnknownSpace => "unknown_space",
            LeftOutReason::OtherVolume => "other_volume",
        }
    }
}

/// A folder that passed every check but is not a step: a [`CleanupHit`], why
/// not, and a sentence for people. Not `kept` (a check refused those).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanLeftOut {
    #[serde(flatten)]
    pub hit: CleanupHit,
    pub reason: LeftOutReason,
    pub detail: String,
}

/// The goal of a plan made by `disky plan --free`, and how the plan stands
/// against it. Every number is derived by [`Plan::build_goal`] and checked by
/// [`Plan::validate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanGoal {
    /// The free space WANTED on the volume (not the amount to free).
    pub free_wanted_bytes: u64,
    /// A path on the volume the goal is about: the folder searched or scanned.
    pub volume: String,
    pub volume_total_bytes: u64,
    /// Free space on the volume when the plan was made.
    pub free_now_bytes: u64,
    /// What is missing: `free_wanted_bytes - free_now_bytes`, 0 when already met.
    pub needed_bytes: u64,
    /// `free_now_bytes` plus what all the steps are expected to free.
    pub expected_free_after_bytes: u64,
    /// `expected_free_after_bytes >= free_wanted_bytes`.
    pub reached: bool,
    /// By how much the plan falls short; 0 when `reached`.
    pub shortfall_bytes: u64,
    /// What the `goal_reached` folders in `left_out` would add if they ALSO
    /// went, after the steps, measured as one set (not the sum of theirs).
    pub left_out_expected_freed_bytes: u64,
}

/// A path disky left alone: a [`Kept`] plus the lossy-name flag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanKept {
    #[serde(flatten)]
    pub kept: Kept,
    /// True exactly when `path`, `link`, `real_path` or `volume` has U+FFFD in
    /// it (see the module docs): such a path is not a real name, never act on it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub path_lossy: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Sums over `steps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanTotals {
    pub steps: u64,
    pub files: u64,
    pub bytes: u64,
    /// What is expected to be freed if ALL the steps are removed, measured on
    /// the disk when the plan was made. Not the sum of the steps' own
    /// `expected_freed_bytes` (a clone or hard link shared by two steps is
    /// counted once, when the last of them goes), but never less than the
    /// biggest one. `null` when it could not be measured.
    pub expected_freed_bytes: Option<u64>,
}

/// A plan. See the module docs; the contract is `schema/plan.schema.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// Always `plan`.
    pub kind: String,
    /// `MAJOR.MINOR`, see [`FORMAT_VERSION`].
    pub format_version: String,
    /// RFC 3339 UTC.
    pub created_at: String,
    pub disky_version: String,
    /// The machine and `$HOME` the plan was made for. Always written by disky;
    /// `disky apply` refuses a plan without it, or with another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made_on: Option<MadeOn>,
    pub source: PlanSource,
    pub bytes_basis: BytesBasis,
    /// Set by `disky plan --free`; absent for `disky cleanup --plan`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<PlanGoal>,
    pub exclusions: Vec<PlanExclusion>,
    pub steps: Vec<PlanStep>,
    /// Present exactly when `goal` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_out: Option<Vec<PlanLeftOut>>,
    pub kept: Vec<PlanKept>,
    pub not_inspected: NotInspectedCount,
    pub totals: PlanTotals,
}

/// What [`Plan::build`] needs from a cleanup run.
pub struct PlanParts<'a> {
    pub created_at: DateTime<Utc>,
    pub source: PlanSource,
    /// `(pattern, source)` of every exclusion rule, see
    /// [`crate::ignore::Exclusions::in_force`].
    pub exclusions: Vec<(String, String)>,
    /// The candidates that passed every check, as listed.
    pub hits: &'a [CleanupHit],
    /// What `hits` are expected to free together
    /// ([`crate::cleanup::Expected::total`]).
    pub expected_freed_bytes: Option<u64>,
    pub kept: &'a [Kept],
    pub not_inspected: NotInspectedCount,
}

/// What [`Plan::build_goal`] needs from a `disky plan --free` run.
pub struct GoalPlanParts<'a> {
    pub created_at: DateTime<Utc>,
    pub source: PlanSource,
    pub exclusions: Vec<(String, String)>,
    /// The steps, in the order to do them. None may have a name that is not
    /// text (see [`names_are_not_text`]).
    pub hits: &'a [CleanupHit],
    /// `adds[k]`: what `hits[k]` adds after `hits[..k]`.
    pub adds: &'a [u64],
    /// Candidates that passed every check and are not steps.
    pub left_out: Vec<PlanLeftOut>,
    pub kept: &'a [Kept],
    pub not_inspected: NotInspectedCount,
    pub free_wanted_bytes: u64,
    pub volume: String,
    pub volume_total_bytes: u64,
    pub free_now_bytes: u64,
    /// See [`PlanGoal::left_out_expected_freed_bytes`].
    pub left_out_expected_freed_bytes: u64,
}

/// Why a plan was refused, with the place in the document (`/steps/2/path`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    /// Not JSON, not UTF-8, or the wrong shape for a field.
    Malformed(String),
    /// Valid JSON that is not a plan (`kind`).
    NotAPlan(String),
    /// A `format_version` this reader does not know.
    UnsupportedVersion(String),
    /// A field the schema does not list.
    UnknownField(String),
    /// The same key twice in one object.
    DuplicateField(String),
    /// A NUL byte in a string or a key.
    NulByte(String),
    /// A path that is not absolute.
    RelativePath { at: String, path: String },
    /// Anything else: `why` says what is wrong at `at`.
    Invalid { at: String, why: String },
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanError::Malformed(m) => write!(f, "not a readable plan: {m}"),
            PlanError::NotAPlan(m) => write!(f, "not a plan: {m}"),
            PlanError::UnsupportedVersion(v) => write!(
                f,
                "plan format version {v:?} is not supported (this disky reads {FORMAT_MAJOR}.x)"
            ),
            PlanError::UnknownField(at) => write!(
                f,
                "unknown field {at}: a plan may only add fields starting with x_"
            ),
            PlanError::DuplicateField(m) => write!(f, "repeated key in the plan: {m}"),
            PlanError::NulByte(at) => write!(f, "NUL byte in the plan at {at}"),
            PlanError::RelativePath { at, path } => {
                write!(f, "{at}: {path:?} is not an absolute path")
            }
            PlanError::Invalid { at, why } => write!(f, "{at}: {why}"),
        }
    }
}

impl std::error::Error for PlanError {}

fn invalid(at: impl Into<String>, why: impl Into<String>) -> PlanError {
    PlanError::Invalid {
        at: at.into(),
        why: why.into(),
    }
}

const REPLACEMENT: char = '\u{FFFD}';

fn has_replacement(s: &str) -> bool {
    s.contains(REPLACEMENT)
}

/// A path of this candidate has U+FFFD in it (see the module docs): it may
/// not be a real name, so it is never a step.
pub fn names_are_not_text(hit: &CleanupHit) -> bool {
    [Some(&hit.path), hit.link.as_ref(), hit.real_path.as_ref()]
        .into_iter()
        .flatten()
        .any(|p| has_replacement(p))
}

/// The detail of a candidate left out of `steps` because of its name.
pub const NOT_TEXT_DETAIL: &str = "a path of this folder has a character (U+FFFD) that may stand for bytes that are not valid text, so disky cannot name it safely in a plan; left out of the plan";

/// `path` is absolute and in plain form: starts with `/`, no empty, `.` or
/// `..` part, no trailing `/` (the root itself is fine), no NUL.
pub fn check_plain_absolute(at: &str, path: &str) -> Result<(), PlanError> {
    if path.contains('\0') {
        return Err(PlanError::NulByte(at.to_string()));
    }
    if !path.starts_with('/') {
        return Err(PlanError::RelativePath {
            at: at.to_string(),
            path: path.to_string(),
        });
    }
    if path == "/" {
        return Ok(());
    }
    for part in path[1..].split('/') {
        if part.is_empty() {
            return Err(invalid(
                at,
                format!("{path:?} has an empty part (`//` or a trailing `/`)"),
            ));
        }
        if part == "." || part == ".." {
            return Err(invalid(
                at,
                format!("{path:?} has a `{part}` part: write the plain path"),
            ));
        }
    }
    Ok(())
}

impl Plan {
    /// Make the plan of one cleanup run. Candidates with a name that may not
    /// be real text go to `kept` (see the module docs). The result passes
    /// [`Plan::validate`]; if it cannot (an odd path such as `/a/../b` given
    /// by the caller) the error says which and nothing is made.
    pub fn build(parts: PlanParts<'_>) -> Result<Plan, PlanError> {
        Plan::build_for(parts, MadeOn::here())
    }

    /// [`Plan::build`] for the machine and home `made_on` says (the library
    /// front, [`crate::sdk`], never reads `$HOME` behind the caller's back).
    pub fn build_for(parts: PlanParts<'_>, made_on: MadeOn) -> Result<Plan, PlanError> {
        let mut steps = Vec::new();
        let mut kept: Vec<PlanKept> = parts.kept.iter().cloned().map(plan_kept).collect();
        let mut left_out = Vec::new();
        for hit in parts.hits {
            if names_are_not_text(hit) {
                left_out.push(plan_kept(Kept::unresolvable(
                    &hit.path,
                    NOT_TEXT_DETAIL.to_string(),
                )));
            } else {
                steps.push(PlanStep {
                    why: why(&parts.source, hit),
                    hit: hit.clone(),
                    adds_expected_freed_bytes: None,
                    running_expected_freed_bytes: None,
                });
            }
        }
        let left_out_any = !left_out.is_empty();
        kept.extend(left_out);
        // The listing breaks ties between equal sizes in no fixed order; a plan
        // is the same text every time for the same findings.
        steps.sort_by(|a, b| crate::cleanup::hit_order(&a.hit, &b.hit));
        kept.sort_by(|a, b| {
            (&a.kept.path, a.kept.reason.as_str()).cmp(&(&b.kept.path, b.kept.reason.as_str()))
        });
        // The total was measured for all the candidates; a plan without the
        // ones left out for their name cannot say what the rest frees together.
        let expected_freed_bytes = if left_out_any {
            None
        } else {
            parts.expected_freed_bytes
        };
        let totals = totals_of(&steps, expected_freed_bytes)?;
        let plan = Plan {
            kind: "plan".to_string(),
            format_version: FORMAT_VERSION.to_string(),
            created_at: parts.created_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            disky_version: env!("CARGO_PKG_VERSION").to_string(),
            made_on: Some(made_on),
            bytes_basis: parts.source.bytes_basis(),
            source: parts.source,
            goal: None,
            exclusions: parts
                .exclusions
                .into_iter()
                .map(|(pattern, source)| PlanExclusion { pattern, source })
                .collect(),
            steps,
            left_out: None,
            kept,
            not_inspected: parts.not_inspected,
            totals,
        };
        plan.validate()?;
        Ok(plan)
    }

    /// Make the plan of a `disky plan --free` run: the steps stay in the order
    /// given (the order to do them), each with what it adds and the running
    /// sum; the goal numbers are derived here from the three the caller read.
    /// The result passes [`Plan::validate`]; if it cannot (a step with a name
    /// that is not text, a goal that goes on after it is reached) the error
    /// says which and nothing is made.
    pub fn build_goal(parts: GoalPlanParts<'_>) -> Result<Plan, PlanError> {
        Plan::build_goal_for(parts, MadeOn::here())
    }

    /// [`Plan::build_goal`] for the machine and home `made_on` says.
    pub fn build_goal_for(parts: GoalPlanParts<'_>, made_on: MadeOn) -> Result<Plan, PlanError> {
        if parts.hits.len() != parts.adds.len() {
            return Err(invalid("/steps", "every step needs what it adds"));
        }
        let mut steps = Vec::new();
        let mut running = 0u64;
        for (hit, adds) in parts.hits.iter().zip(parts.adds) {
            running = running
                .checked_add(*adds)
                .ok_or_else(|| invalid("/steps", "the running sum overflows"))?;
            steps.push(PlanStep {
                why: goal_why(&parts.source, hit, *adds),
                hit: hit.clone(),
                adds_expected_freed_bytes: Some(*adds),
                running_expected_freed_bytes: Some(running),
            });
        }
        let mut left_out = parts.left_out;
        left_out.sort_by(|a, b| {
            let rank = |r: LeftOutReason| LeftOutReason::ALL.iter().position(|x| *x == r);
            rank(a.reason)
                .cmp(&rank(b.reason))
                .then_with(|| crate::cleanup::hit_order(&a.hit, &b.hit))
        });
        let mut kept: Vec<PlanKept> = parts.kept.iter().cloned().map(plan_kept).collect();
        kept.sort_by(|a, b| {
            (&a.kept.path, a.kept.reason.as_str()).cmp(&(&b.kept.path, b.kept.reason.as_str()))
        });
        let needed = parts.free_wanted_bytes.saturating_sub(parts.free_now_bytes);
        let after = parts.free_now_bytes.saturating_add(running);
        let totals = totals_of(&steps, Some(running))?;
        let plan = Plan {
            kind: "plan".to_string(),
            format_version: FORMAT_VERSION.to_string(),
            created_at: parts.created_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            disky_version: env!("CARGO_PKG_VERSION").to_string(),
            made_on: Some(made_on),
            bytes_basis: parts.source.bytes_basis(),
            source: parts.source,
            goal: Some(PlanGoal {
                free_wanted_bytes: parts.free_wanted_bytes,
                volume: parts.volume,
                volume_total_bytes: parts.volume_total_bytes,
                free_now_bytes: parts.free_now_bytes,
                needed_bytes: needed,
                expected_free_after_bytes: after,
                reached: after >= parts.free_wanted_bytes,
                shortfall_bytes: parts.free_wanted_bytes.saturating_sub(after),
                left_out_expected_freed_bytes: parts.left_out_expected_freed_bytes,
            }),
            exclusions: parts
                .exclusions
                .into_iter()
                .map(|(pattern, source)| PlanExclusion { pattern, source })
                .collect(),
            steps,
            left_out: Some(left_out),
            kept,
            not_inspected: parts.not_inspected,
            totals,
        };
        plan.validate()?;
        Ok(plan)
    }

    /// Read a plan from untrusted bytes. See the module docs for what is
    /// refused. Fields starting with `x_` are accepted and dropped. The caller
    /// bounds how much it reads.
    pub fn parse(bytes: &[u8]) -> Result<Plan, PlanError> {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| PlanError::Malformed("the file is not valid UTF-8".to_string()))?;
        let Strict(value) = serde_json::from_str::<Strict>(text).map_err(|e| {
            let message = e.to_string();
            if message.starts_with("duplicate field") {
                PlanError::DuplicateField(message)
            } else {
                PlanError::Malformed(message)
            }
        })?;
        check_version_and_kind(&value)?;
        check_fields(&value, schema(), schema(), "")?;
        check_expected_freed_present(&value)?;
        let plan: Plan =
            serde_json::from_value(value).map_err(|e| PlanError::Malformed(e.to_string()))?;
        plan.validate()?;
        Ok(plan)
    }

    /// The plan as JSON text for a file: indented, one trailing newline. What
    /// [`Plan::parse`] reads back to an equal plan.
    pub fn to_json_pretty(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).expect("a plan always serialises");
        text.push('\n');
        text
    }

    /// Write the plan to `path`, which must not exist yet: a plan never
    /// replaces a file (or a link) that is already there. A failed write
    /// leaves nothing behind.
    pub fn write_new(&self, path: &Path) -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        let written = file
            .write_all(self.to_json_pretty().as_bytes())
            .and_then(|()| file.sync_all());
        if let Err(e) = written {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(e);
        }
        Ok(())
    }

    /// Everything about the plan that does not need the disk: the rules of the
    /// module docs. [`Plan::parse`] and [`Plan::build`] both end here.
    pub fn validate(&self) -> Result<(), PlanError> {
        let as_json = serde_json::to_value(self).map_err(|e| invalid("", e.to_string()))?;
        reject_nul(&as_json, "")?;
        if self.kind != "plan" {
            return Err(PlanError::NotAPlan(format!("kind is {:?}", self.kind)));
        }
        if version_major(&self.format_version)? != FORMAT_MAJOR {
            return Err(PlanError::UnsupportedVersion(self.format_version.clone()));
        }
        check_time("/created_at", &self.created_at)?;
        if self.disky_version.is_empty() {
            return Err(invalid("/disky_version", "is empty"));
        }
        if let Some(made_on) = &self.made_on {
            if made_on.host.is_empty() {
                return Err(invalid("/made_on/host", "is empty"));
            }
            if let Some(home) = &made_on.home {
                check_plain_absolute("/made_on/home", home)?;
            }
        }
        self.check_source()?;
        if self.bytes_basis != self.source.bytes_basis() {
            return Err(invalid(
                "/bytes_basis",
                format!(
                    "{} does not fit a {} source",
                    self.bytes_basis.as_str(),
                    match self.source {
                        PlanSource::Snapshot { .. } => "snapshot",
                        PlanSource::Walk { .. } => "walk",
                        PlanSource::Paths { .. } => "paths",
                    }
                ),
            ));
        }
        self.check_steps()?;
        self.check_expected_freed()?;
        self.check_goal()?;
        self.check_kept()?;
        let expected = totals_of(&self.steps, self.totals.expected_freed_bytes)?;
        if self.totals != expected {
            return Err(invalid(
                "/totals",
                format!(
                    "{:?} do not match the steps, which add up to {expected:?}",
                    self.totals
                ),
            ));
        }
        Ok(())
    }

    fn check_source(&self) -> Result<(), PlanError> {
        match &self.source {
            PlanSource::Snapshot {
                snapshot,
                scanned_at,
                ..
            } => {
                check_plain_absolute("/source/snapshot", snapshot)?;
                if has_replacement(snapshot) {
                    return Err(invalid(
                        "/source/snapshot",
                        "has U+FFFD in it: it may not be a real name",
                    ));
                }
                if let Some(at) = scanned_at {
                    check_time("/source/scanned_at", at)?;
                }
            }
            PlanSource::Walk {
                root,
                unreadable_folders,
                unreadable_examples,
                ..
            } => {
                check_plain_absolute("/source/root", root)?;
                if has_replacement(root) {
                    return Err(invalid(
                        "/source/root",
                        "has U+FFFD in it: it may not be a real name",
                    ));
                }
                if unreadable_examples.len() > MAX_UNREADABLE_EXAMPLES
                    || unreadable_examples.len() as u64 > *unreadable_folders
                {
                    return Err(invalid(
                        "/source/unreadable_examples",
                        format!(
                            "{} examples for {unreadable_folders} unreadable folders (at most {MAX_UNREADABLE_EXAMPLES}, and never more than the count)",
                            unreadable_examples.len()
                        ),
                    ));
                }
            }
            PlanSource::Paths { tool_cache, .. } => {
                if let Some(tool) = tool_cache {
                    if !PLANNABLE_TOOL_CACHES.contains(&tool.as_str()) {
                        return Err(invalid(
                            "/source/tool_cache",
                            format!("{tool:?} is not a tool cache disky plans for"),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// The relations of `expected_freed_bytes` that need no disk: a step cannot
    /// free more than the blocks it takes (when `bytes` are blocks), and a total
    /// that is a number needs a number from every step and is at least the
    /// biggest of them (removing more never frees less). It is not the sum:
    /// shared clones and hard links are counted once.
    fn check_expected_freed(&self) -> Result<(), PlanError> {
        if self.bytes_basis == BytesBasis::MeasuredOnDisk {
            for (i, step) in self.steps.iter().enumerate() {
                if let Some(freed) = step.hit.expected_freed_bytes {
                    if freed > step.hit.bytes {
                        return Err(invalid(
                            format!("/steps/{i}/expected_freed_bytes"),
                            format!(
                                "{freed} is more than the {} bytes of blocks the folder takes",
                                step.hit.bytes
                            ),
                        ));
                    }
                }
            }
        }
        let Some(total) = self.totals.expected_freed_bytes else {
            return Ok(());
        };
        let mut biggest = 0;
        for (i, step) in self.steps.iter().enumerate() {
            match step.hit.expected_freed_bytes {
                Some(freed) => biggest = biggest.max(freed),
                None => {
                    return Err(invalid(
                        "/totals/expected_freed_bytes",
                        format!("is a number but step {i} has none: the total of a part that is unknown is unknown"),
                    ))
                }
            }
        }
        if total < biggest {
            return Err(invalid(
                "/totals/expected_freed_bytes",
                format!("{total} is less than the {biggest} that one step alone frees"),
            ));
        }
        Ok(())
    }

    /// What a step and a left-out folder have in common: plain absolute paths
    /// (a link and its real path together), names that are real text, and the
    /// label and evidence that a tool rebuilds the folder.
    fn check_hit(at: &str, hit: &CleanupHit) -> Result<(), PlanError> {
        check_plain_absolute(&format!("{at}/path"), &hit.path)?;
        match (&hit.link, &hit.real_path) {
            (Some(link), Some(real)) => {
                check_plain_absolute(&format!("{at}/link"), link)?;
                check_plain_absolute(&format!("{at}/real_path"), real)?;
            }
            (None, None) => {}
            _ => return Err(invalid(at, "`link` and `real_path` go together")),
        }
        if names_are_not_text(hit) {
            return Err(invalid(
                at,
                "a step cannot have U+FFFD in a path: it may not be a real name",
            ));
        }
        let Some(rebuild) = &hit.rebuild else {
            return Err(invalid(at, "has no label, rebuild_command and evidence"));
        };
        if rebuild.label != Label::Rebuilt {
            return Err(invalid(
                format!("{at}/label"),
                "only a folder labelled `rebuilt` can be a step",
            ));
        }
        for (field, text) in [
            ("category", &hit.category),
            ("rebuild_command", &rebuild.rebuild_command),
            ("evidence", &rebuild.evidence),
        ] {
            if text.is_empty() {
                return Err(invalid(format!("{at}/{field}"), "is empty"));
            }
        }
        Ok(())
    }

    fn check_steps(&self) -> Result<(), PlanError> {
        let mut seen = HashSet::new();
        for (i, step) in self.steps.iter().enumerate() {
            let at = format!("/steps/{i}");
            Self::check_hit(&at, &step.hit)?;
            if step.why.is_empty() {
                return Err(invalid(format!("{at}/why"), "is empty"));
            }
            if !seen.insert(step.hit.path.as_str()) {
                return Err(invalid(
                    format!("{at}/path"),
                    format!("{:?} is in the plan twice", step.hit.path),
                ));
            }
        }
        Ok(())
    }

    /// The relations of a plan with a goal (see the module docs); a plan with
    /// none must have nothing of it.
    fn check_goal(&self) -> Result<(), PlanError> {
        let Some(goal) = &self.goal else {
            if self.left_out.is_some() {
                return Err(invalid("/left_out", "is there but the plan has no goal"));
            }
            for (i, step) in self.steps.iter().enumerate() {
                if step.adds_expected_freed_bytes.is_some()
                    || step.running_expected_freed_bytes.is_some()
                {
                    return Err(invalid(
                        format!("/steps/{i}"),
                        "has adds/running numbers but the plan has no goal",
                    ));
                }
            }
            return Ok(());
        };
        let Some(left_out) = &self.left_out else {
            return Err(invalid(
                "/left_out",
                "is missing: a plan with a goal has it",
            ));
        };
        let mut running = 0u64;
        for (i, step) in self.steps.iter().enumerate() {
            let at = format!("/steps/{i}");
            let (Some(adds), Some(stated)) = (
                step.adds_expected_freed_bytes,
                step.running_expected_freed_bytes,
            ) else {
                return Err(invalid(
                    at,
                    "needs adds_expected_freed_bytes and running_expected_freed_bytes: the plan has a goal",
                ));
            };
            running = running
                .checked_add(adds)
                .ok_or_else(|| invalid(format!("{at}/adds_expected_freed_bytes"), "overflows"))?;
            if stated != running {
                return Err(invalid(
                    format!("{at}/running_expected_freed_bytes"),
                    format!("is {stated} but the steps up to here add up to {running}"),
                ));
            }
            if step.hit.expected_freed_bytes.is_none() {
                return Err(invalid(
                    format!("{at}/expected_freed_bytes"),
                    "is null: a folder whose space is unknown cannot count towards a goal, so it is never a step",
                ));
            }
        }
        if self.totals.expected_freed_bytes != Some(running) {
            return Err(invalid(
                "/totals/expected_freed_bytes",
                format!(
                    "is {:?} but the steps add up to {running}",
                    self.totals.expected_freed_bytes
                ),
            ));
        }
        check_plain_absolute("/goal/volume", &goal.volume)?;
        if has_replacement(&goal.volume) {
            return Err(invalid(
                "/goal/volume",
                "has U+FFFD in it: it may not be a real name",
            ));
        }
        if goal.free_wanted_bytes == 0 {
            return Err(invalid("/goal/free_wanted_bytes", "must be more than 0"));
        }
        if goal.free_now_bytes > goal.volume_total_bytes {
            return Err(invalid(
                "/goal/free_now_bytes",
                "is more than the whole volume",
            ));
        }
        let expect = |field: &str, stated: u64, right: u64| {
            if stated == right {
                Ok(())
            } else {
                Err(invalid(
                    format!("/goal/{field}"),
                    format!("is {stated} but the other numbers make it {right}"),
                ))
            }
        };
        expect(
            "needed_bytes",
            goal.needed_bytes,
            goal.free_wanted_bytes.saturating_sub(goal.free_now_bytes),
        )?;
        let after = goal.free_now_bytes.saturating_add(running);
        expect(
            "expected_free_after_bytes",
            goal.expected_free_after_bytes,
            after,
        )?;
        expect(
            "shortfall_bytes",
            goal.shortfall_bytes,
            goal.free_wanted_bytes.saturating_sub(after),
        )?;
        if goal.reached != (after >= goal.free_wanted_bytes) {
            return Err(invalid(
                "/goal/reached",
                "does not say whether free space after the steps reaches the goal",
            ));
        }
        if goal.needed_bytes == 0 && !self.steps.is_empty() {
            return Err(invalid(
                "/steps",
                "the goal is already met: the plan must have no steps",
            ));
        }
        // The plan stops at the goal: only the last step may be the one that
        // reaches it.
        if let Some((_, before_last)) = self.steps.split_last() {
            for (i, step) in before_last.iter().enumerate() {
                let reached_here = goal
                    .free_now_bytes
                    .saturating_add(step.running_expected_freed_bytes.unwrap_or(0))
                    >= goal.free_wanted_bytes;
                if reached_here {
                    return Err(invalid(
                        format!("/steps/{}", i + 1),
                        "the goal was already reached by the step before: a plan stops at the goal",
                    ));
                }
            }
        }
        if let Some(last) = self.steps.last() {
            if last.adds_expected_freed_bytes == Some(0) {
                return Err(invalid(
                    format!("/steps/{}", self.steps.len() - 1),
                    "the last step adds nothing: a step that adds nothing is not in the plan",
                ));
            }
        }
        let mut seen: HashSet<&str> = self.steps.iter().map(|s| s.hit.path.as_str()).collect();
        let mut goal_reached_entries = 0usize;
        for (i, entry) in left_out.iter().enumerate() {
            let at = format!("/left_out/{i}");
            Self::check_hit(&at, &entry.hit)?;
            if entry.detail.is_empty() {
                return Err(invalid(format!("{at}/detail"), "is empty"));
            }
            if !seen.insert(entry.hit.path.as_str()) {
                return Err(invalid(
                    format!("{at}/path"),
                    format!("{:?} is in the plan twice", entry.hit.path),
                ));
            }
            match entry.reason {
                LeftOutReason::GoalReached => {
                    goal_reached_entries += 1;
                    if !goal.reached {
                        return Err(invalid(
                            format!("{at}/reason"),
                            "goal_reached, but the plan does not reach the goal",
                        ));
                    }
                    if entry.hit.expected_freed_bytes.is_none() {
                        return Err(invalid(
                            format!("{at}/expected_freed_bytes"),
                            "is null: a folder with unknown space is `unknown_space`, not `goal_reached`",
                        ));
                    }
                }
                LeftOutReason::AddsNothing => {
                    if entry.hit.expected_freed_bytes.is_none() {
                        return Err(invalid(
                            format!("{at}/expected_freed_bytes"),
                            "is null: a folder with unknown space is `unknown_space`, not `adds_nothing`",
                        ));
                    }
                }
                LeftOutReason::UnknownSpace => {
                    if entry.hit.expected_freed_bytes.is_some() {
                        return Err(invalid(
                            format!("{at}/expected_freed_bytes"),
                            "is a number, but the reason is `unknown_space`",
                        ));
                    }
                }
                LeftOutReason::OtherVolume => {}
            }
        }
        if goal_reached_entries == 0 && goal.left_out_expected_freed_bytes != 0 {
            return Err(invalid(
                "/goal/left_out_expected_freed_bytes",
                "is more than 0 but nothing was left out for `goal_reached`",
            ));
        }
        Ok(())
    }

    fn check_kept(&self) -> Result<(), PlanError> {
        for (i, entry) in self.kept.iter().enumerate() {
            let at = format!("/kept/{i}");
            let kept = &entry.kept;
            if kept.reason != KeepReason::RelativePath {
                check_plain_absolute(&format!("{at}/path"), &kept.path)?;
            }
            for (field, value) in [
                ("link", &kept.link),
                ("real_path", &kept.real_path),
                ("volume", &kept.volume),
            ] {
                if let Some(value) = value {
                    check_plain_absolute(&format!("{at}/{field}"), value)?;
                }
            }
            if kept.label == Some(Label::Rebuilt) {
                return Err(invalid(
                    format!("{at}/label"),
                    "a kept path is never labelled `rebuilt`",
                ));
            }
            let lossy = has_replacement(&kept.path)
                || [&kept.link, &kept.real_path, &kept.volume]
                    .into_iter()
                    .flatten()
                    .any(|p| has_replacement(p));
            if entry.path_lossy != lossy {
                return Err(invalid(
                    format!("{at}/path_lossy"),
                    "must be true exactly when path, link, real_path or volume has U+FFFD in it",
                ));
            }
        }
        Ok(())
    }
}

fn plan_kept(kept: Kept) -> PlanKept {
    let path_lossy = has_replacement(&kept.path)
        || [&kept.link, &kept.real_path, &kept.volume]
            .into_iter()
            .flatten()
            .any(|p| has_replacement(p));
    PlanKept { kept, path_lossy }
}

fn totals_of(
    steps: &[PlanStep],
    expected_freed_bytes: Option<u64>,
) -> Result<PlanTotals, PlanError> {
    let mut totals = PlanTotals {
        steps: steps.len() as u64,
        files: 0,
        bytes: 0,
        expected_freed_bytes,
    };
    for step in steps {
        totals.files = totals
            .files
            .checked_add(step.hit.files)
            .ok_or_else(|| invalid("/totals/files", "overflows"))?;
        totals.bytes = totals
            .bytes
            .checked_add(step.hit.bytes)
            .ok_or_else(|| invalid("/totals/bytes", "overflows"))?;
    }
    Ok(totals)
}

/// Why a candidate is in the plan, from where it came from.
fn why(source: &PlanSource, hit: &CleanupHit) -> String {
    match source {
        PlanSource::Snapshot { .. } => format!(
            "matches the cleanup target `{}` in the snapshot; a tool rebuilds it (see evidence); no check kept it when the plan was made",
            hit.category
        ),
        PlanSource::Walk { root, .. } => format!(
            "found by looking in {root} when the plan was made, a cleanup target `{}`; a tool rebuilds it (see evidence); no check kept it when the plan was made",
            hit.category
        ),
        PlanSource::Paths {
            tool_cache: Some(tool),
            ..
        } => format!(
            "named by the caller as the whole cache of {tool}; a tool rebuilds it (see evidence); no check kept it when the plan was made"
        ),
        PlanSource::Paths { .. } => "named by the caller (--path or --paths-stdin0); a tool rebuilds it (see evidence); no check kept it when the plan was made".to_string(),
    }
}

/// Why a candidate is a step of a plan with a goal: what makes it a candidate,
/// and what it adds towards the goal.
fn goal_why(source: &PlanSource, hit: &CleanupHit, adds: u64) -> String {
    let base = why(source, hit);
    let alone = hit.expected_freed_bytes.unwrap_or(0);
    let share = match adds.cmp(&alone) {
        std::cmp::Ordering::Greater => {
            "; it shares data (hard links or clones) with a step before it, so with that step gone it frees more than it does alone"
        }
        std::cmp::Ordering::Less => {
            "; part of what it holds is shared with a step before it or a folder that stays, so it adds less than it frees alone"
        }
        std::cmp::Ordering::Equal => "",
    };
    format!("{base}; picked for the free-space goal: after the steps before it, it adds {adds} bytes{share}")
}

/// `expected_freed_bytes` is required (a number or `null`): serde reads a
/// missing one as `null`, which would say "could not be measured" for a plan
/// that never said so.
fn check_expected_freed_present(value: &Value) -> Result<(), PlanError> {
    let missing = |at: String| {
        invalid(
            at,
            "is missing (a number, or null when it could not be measured)",
        )
    };
    if let Some(steps) = value.get("steps").and_then(Value::as_array) {
        for (i, step) in steps.iter().enumerate() {
            if step.get("expected_freed_bytes").is_none() {
                return Err(missing(format!("/steps/{i}/expected_freed_bytes")));
            }
        }
    }
    if let Some(left_out) = value.get("left_out").and_then(Value::as_array) {
        for (i, entry) in left_out.iter().enumerate() {
            if entry.get("expected_freed_bytes").is_none() {
                return Err(missing(format!("/left_out/{i}/expected_freed_bytes")));
            }
        }
    }
    if value
        .get("totals")
        .is_some_and(|t| t.get("expected_freed_bytes").is_none())
    {
        return Err(missing("/totals/expected_freed_bytes".to_string()));
    }
    Ok(())
}

fn check_time(at: &str, text: &str) -> Result<(), PlanError> {
    DateTime::parse_from_rfc3339(text)
        .map(|_| ())
        .map_err(|e| invalid(at, format!("{text:?} is not an RFC 3339 time: {e}")))
}

/// `MAJOR.MINOR`, digits only; the major number.
fn version_major(version: &str) -> Result<u64, PlanError> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match version.split_once('.') {
        // No leading zero in the major: "01.0" must not read as 1.0.
        Some((major, minor))
            if digits(major) && digits(minor) && (major == "0" || !major.starts_with('0')) =>
        {
            major
                .parse()
                .map_err(|_| PlanError::UnsupportedVersion(version.to_string()))
        }
        _ => Err(invalid(
            "/format_version",
            format!("{version:?} is not MAJOR.MINOR"),
        )),
    }
}

/// Version first: a plan of another major version may have another shape, and
/// "version not supported" is the useful answer, not "unknown field".
fn check_version_and_kind(value: &Value) -> Result<(), PlanError> {
    let Some(object) = value.as_object() else {
        return Err(PlanError::NotAPlan("the document is not an object".into()));
    };
    let Some(version) = object.get("format_version").and_then(Value::as_str) else {
        return Err(invalid("/format_version", "is missing or not text"));
    };
    if version_major(version)? != FORMAT_MAJOR {
        return Err(PlanError::UnsupportedVersion(version.to_string()));
    }
    match object.get("kind").and_then(Value::as_str) {
        Some("plan") => Ok(()),
        other => Err(PlanError::NotAPlan(format!("kind is {other:?}"))),
    }
}

pub(crate) fn reject_nul(value: &Value, at: &str) -> Result<(), PlanError> {
    match value {
        Value::String(s) if s.contains('\0') => Err(PlanError::NulByte(at.to_string())),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .try_for_each(|(i, v)| reject_nul(v, &format!("{at}/{i}"))),
        Value::Object(map) => map.iter().try_for_each(|(k, v)| {
            let here = format!("{at}/{k}");
            if k.contains('\0') {
                Err(PlanError::NulByte(here))
            } else {
                reject_nul(v, &here)
            }
        }),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Strict reading: the schema decides which fields exist
// ---------------------------------------------------------------------------

/// A JSON value read so that a repeated key in an object is an error
/// (`serde_json::Value` keeps the last one silently, and another reader of the
/// same file might keep the first).
pub(crate) struct Strict(pub(crate) Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrictVisitor;

        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = Value;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
                Ok(Value::Bool(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
                Ok(Value::from(v))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
                Ok(Value::from(v))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
                serde_json::Number::from_f64(v)
                    .map(Value::Number)
                    .ok_or_else(|| E::custom("a number that is not finite"))
            }
            fn visit_str<E>(self, v: &str) -> Result<Value, E> {
                Ok(Value::String(v.to_string()))
            }
            fn visit_string<E>(self, v: String) -> Result<Value, E> {
                Ok(Value::String(v))
            }
            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
                let mut items = Vec::new();
                while let Some(Strict(item)) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Value::Array(items))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
                let mut object = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if object.contains_key(&key) {
                        return Err(de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    let Strict(value) = map.next_value()?;
                    object.insert(key, value);
                }
                Ok(Value::Object(object))
            }
        }

        deserializer.deserialize_any(StrictVisitor).map(Strict)
    }
}

/// Follow `$ref` (`#/$defs/Name`) in the embedded schema.
fn resolve<'a>(schema: &'a Value, root: &'a Value) -> &'a Value {
    match schema.get("$ref").and_then(Value::as_str) {
        Some(reference) => root
            .pointer(reference.trim_start_matches('#'))
            .unwrap_or(schema),
        None => schema,
    }
}

/// The `oneOf` branch whose `const` properties (`kind`) the object matches.
fn pick_branch<'a>(
    schema: &'a Value,
    map: &serde_json::Map<String, Value>,
    root: &'a Value,
    at: &str,
) -> Result<&'a Value, PlanError> {
    let Some(branches) = schema.get("oneOf").and_then(Value::as_array) else {
        return Ok(schema);
    };
    branches
        .iter()
        .map(|b| resolve(b, root))
        .find(|branch| {
            branch
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|props| {
                    props.iter().any(|(name, prop)| {
                        prop.get("const").is_some_and(|c| map.get(name) == Some(c))
                    })
                })
        })
        .ok_or_else(|| invalid(at, "is not one of the shapes the schema allows"))
}

/// Refuse every object key the schema does not list, except `x_…` where the
/// schema allows them. Only keys are checked here; the types are serde's job
/// and the rest is [`Plan::validate`].
pub(crate) fn check_fields(
    value: &Value,
    schema: &Value,
    root: &Value,
    at: &str,
) -> Result<(), PlanError> {
    let schema = resolve(schema, root);
    match value {
        Value::Object(map) => {
            let schema = pick_branch(schema, map, root, at)?;
            let properties = schema.get("properties").and_then(Value::as_object);
            let allows_x = schema
                .get("patternProperties")
                .is_some_and(|p| p.get("^x_").is_some());
            for (key, item) in map {
                let here = format!("{at}/{key}");
                match properties.and_then(|p| p.get(key)) {
                    Some(sub) => check_fields(item, sub, root, &here)?,
                    None if allows_x && key.starts_with("x_") => {}
                    None => return Err(PlanError::UnknownField(here)),
                }
            }
        }
        Value::Array(items) => {
            if let Some(sub) = schema.get("items") {
                for (i, item) in items.iter().enumerate() {
                    check_fields(item, sub, root, &format!("{at}/{i}"))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rebuild::Rebuild;
    use serde_json::json;

    fn hit(path: &str, bytes: u64, files: u64) -> CleanupHit {
        CleanupHit {
            category: "node_modules".to_string(),
            path: path.to_string(),
            bytes,
            files,
            expected_freed_bytes: Some(0),
            link: None,
            real_path: None,
            rebuild: Some(Rebuild {
                label: Label::Rebuilt,
                rebuild_command: "npm ci".to_string(),
                evidence: "package-lock.json beside it".to_string(),
            }),
        }
    }

    fn snapshot_source() -> PlanSource {
        PlanSource::Snapshot {
            snapshot: "/data/snap.db".to_string(),
            scan_root: Some("/home/me".to_string()),
            scanned_at: Some("2026-12-01T10:00:00Z".to_string()),
            scan_complete: Some(true),
            targets: vec!["node_modules".to_string()],
            limit: Some(100),
        }
    }

    fn built(hits: &[CleanupHit], kept: &[Kept]) -> Plan {
        Plan::build(PlanParts {
            created_at: "2026-12-23T12:00:00Z".parse().unwrap(),
            source: snapshot_source(),
            exclusions: vec![("keepme".to_string(), "--exclude".to_string())],
            hits,
            expected_freed_bytes: Some(0),
            kept,
            not_inspected: NotInspectedCount { own: 1, other: 2 },
        })
        .unwrap()
    }

    fn sample() -> Plan {
        built(
            &[hit("/home/me/a/node_modules", 4096, 3), {
                let mut h = hit("/home/me/alias/node_modules", 100, 1);
                h.link = Some("/home/me/alias".to_string());
                h.real_path = Some("/home/me/b/node_modules".to_string());
                h
            }],
            &[Kept::new(
                "/home/me/c/node_modules",
                KeepReason::InUse,
                "in use by node (pid 9)".to_string(),
            )],
        )
    }

    fn json_of(plan: &Plan) -> Value {
        serde_json::to_value(plan).unwrap()
    }

    fn parse_value(v: &Value) -> Result<Plan, PlanError> {
        Plan::parse(v.to_string().as_bytes())
    }

    #[test]
    fn a_built_plan_says_which_machine_it_is_for_and_the_reader_checks_the_field() {
        let plan = sample();
        assert_eq!(plan.made_on, Some(MadeOn::here()));
        let value = json_of(&plan);
        assert!(!value["made_on"]["host"].as_str().unwrap().is_empty());
        let mut broken = value.clone();
        broken["made_on"]["host"] = json!("");
        assert!(matches!(
            parse_value(&broken),
            Err(PlanError::Invalid { .. })
        ));
        let mut broken = value.clone();
        broken["made_on"]["home"] = json!("home/me");
        assert!(matches!(
            parse_value(&broken),
            Err(PlanError::RelativePath { .. })
        ));
        let mut broken = value.clone();
        broken["made_on"]["machine_id"] = json!("x");
        assert!(matches!(
            parse_value(&broken),
            Err(PlanError::UnknownField(_))
        ));
        // A plan without it (an older one, or one with the field cut out) is
        // readable: it is `disky apply` that refuses it.
        let mut without = value;
        without.as_object_mut().unwrap().remove("made_on");
        assert_eq!(parse_value(&without).unwrap().made_on, None);
    }

    #[test]
    fn a_built_plan_round_trips_through_text() {
        let plan = sample();
        let text = plan.to_json_pretty();
        let back = Plan::parse(text.as_bytes()).unwrap();
        assert_eq!(back, plan);
        assert_eq!(back.to_json_pretty(), text);
        assert_eq!(plan.totals.bytes, 4196);
        assert_eq!(plan.totals.steps, 2);
        assert_eq!(plan.bytes_basis, BytesBasis::SnapshotLogical);
    }

    #[test]
    fn an_empty_plan_is_valid_and_round_trips() {
        let plan = built(&[], &[]);
        assert!(plan.steps.is_empty());
        assert_eq!(
            plan.totals,
            PlanTotals {
                steps: 0,
                files: 0,
                bytes: 0,
                expected_freed_bytes: Some(0)
            }
        );
        assert_eq!(Plan::parse(plan.to_json_pretty().as_bytes()).unwrap(), plan);
    }

    #[test]
    fn a_paths_plan_measures_on_disk() {
        let plan = Plan::build(PlanParts {
            created_at: "2026-12-23T12:00:00Z".parse().unwrap(),
            source: PlanSource::Paths {
                paths: vec!["/p/node_modules".to_string()],
                tool_cache: None,
            },
            exclusions: vec![],
            hits: &[hit("/p/node_modules", 1, 1)],
            expected_freed_bytes: Some(0),
            kept: &[],
            not_inspected: NotInspectedCount::default(),
        })
        .unwrap();
        assert_eq!(plan.bytes_basis, BytesBasis::MeasuredOnDisk);
        assert_eq!(Plan::parse(plan.to_json_pretty().as_bytes()).unwrap(), plan);
    }

    #[test]
    fn another_major_version_is_refused_before_anything_else() {
        let mut v = json_of(&sample());
        v["format_version"] = json!("2.0");
        // The shape of a future plan is none of this reader's business.
        v["steps"] = json!("something else");
        assert_eq!(
            parse_value(&v).unwrap_err(),
            PlanError::UnsupportedVersion("2.0".to_string())
        );
        for bad in ["1", "one.zero", "1.", ".1", "1.0.0", "01x.0", ""] {
            let mut v = json_of(&sample());
            v["format_version"] = json!(bad);
            assert!(
                matches!(parse_value(&v), Err(PlanError::Invalid { .. })),
                "{bad:?}"
            );
        }
        let mut v = json_of(&sample());
        v["format_version"] = json!(1);
        assert!(parse_value(&v).is_err());
    }

    #[test]
    fn a_higher_minor_version_is_read() {
        let mut v = json_of(&sample());
        v["format_version"] = json!("1.7");
        assert_eq!(parse_value(&v).unwrap().format_version, "1.7");
    }

    #[test]
    fn unknown_fields_are_refused_everywhere() {
        let cases: [(&str, &str); 9] = [
            ("", "apply"),
            ("/source", "write_to"),
            ("/steps/0", "skip_checks"),
            ("/kept/0", "ignore"),
            ("/exclusions/0", "scope"),
            ("/totals", "freed"),
            ("/not_inspected", "root"),
            ("/steps/1", "run"),
            ("/steps/0", "Label"),
        ];
        for (at, name) in cases {
            let mut v = json_of(&sample());
            v.pointer_mut(if at.is_empty() { "" } else { at })
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert(name.to_string(), json!(true));
            match parse_value(&v) {
                Err(PlanError::UnknownField(found)) => {
                    assert_eq!(found, format!("{at}/{name}"))
                }
                other => panic!("{at}/{name}: {other:?}"),
            }
        }
    }

    #[test]
    fn x_fields_are_information_and_are_dropped() {
        let plan = sample();
        let mut v = json_of(&plan);
        v["x_note"] = json!("made by a script");
        v["steps"][0]["x_rank"] = json!(1);
        v["source"]["x_machine"] = json!("laptop");
        v["kept"][0]["x_ticket"] = json!({"any": ["thing"]});
        assert_eq!(parse_value(&v).unwrap(), plan);
    }

    #[test]
    fn a_field_that_looks_like_x_but_is_not_is_refused() {
        for name in ["x", "X_note", "xnote", "_x_note"] {
            let mut v = json_of(&sample());
            v[name] = json!(1);
            assert!(
                matches!(parse_value(&v), Err(PlanError::UnknownField(_))),
                "{name}"
            );
        }
    }

    #[test]
    fn a_repeated_key_is_refused() {
        let text = r#"{"kind":"plan","kind":"plan"}"#;
        assert!(matches!(
            Plan::parse(text.as_bytes()),
            Err(PlanError::DuplicateField(_))
        ));
        // Inside a step, where the second value would win in a plain Value.
        let plan = sample();
        let text = plan.to_json_pretty().replacen(
            "\"path\": \"/home/me/a/node_modules\"",
            "\"path\": \"/home/me/a/node_modules\", \"path\": \"/etc\"",
            1,
        );
        assert!(matches!(
            Plan::parse(text.as_bytes()),
            Err(PlanError::DuplicateField(_))
        ));
    }

    #[test]
    fn relative_paths_are_refused() {
        for (at, value) in [
            ("/steps/0/path", "node_modules"),
            ("/steps/0/path", "./node_modules"),
            ("/steps/1/link", "alias"),
            ("/steps/1/real_path", "b/node_modules"),
            ("/kept/0/path", "c/node_modules"),
        ] {
            let mut v = json_of(&sample());
            *v.pointer_mut(at).unwrap_or_else(|| panic!("{at}")) = json!(value);
            match parse_value(&v) {
                Err(PlanError::RelativePath { at: found, path }) => {
                    assert_eq!(found, at);
                    assert_eq!(path, value);
                }
                other => panic!("{at} = {value}: {other:?}"),
            }
        }
        let mut v = json_of(&sample());
        v["source"]["snapshot"] = json!("snap.db");
        assert!(matches!(
            parse_value(&v),
            Err(PlanError::RelativePath { .. })
        ));
    }

    #[test]
    fn a_relative_path_is_fine_only_as_a_kept_relative_path() {
        let plan = built(
            &[],
            &[Kept::new(
                "./proj/node_modules",
                KeepReason::RelativePath,
                "old snapshot".to_string(),
            )],
        );
        assert_eq!(Plan::parse(plan.to_json_pretty().as_bytes()).unwrap(), plan);
        let mut v = json_of(&plan);
        v["kept"][0]["reason"] = json!("excluded");
        assert!(matches!(
            parse_value(&v),
            Err(PlanError::RelativePath { .. })
        ));
    }

    #[test]
    fn paths_that_are_not_in_plain_form_are_refused() {
        for odd in ["/a/../b", "/a/./b", "/a//b", "/a/b/", "//a", "/a/..", "/.."] {
            assert!(
                check_plain_absolute("/x", odd).is_err(),
                "{odd} should be refused"
            );
        }
        for fine in [
            "/",
            "/a",
            "/a b/\"q\"/..x/.y/z.",
            "/a\nb",
            "/é/ü",
            "/...",
            "/.a",
        ] {
            assert!(check_plain_absolute("/x", fine).is_ok(), "{fine}");
        }
    }

    #[test]
    fn a_nul_byte_is_refused_in_a_path_a_key_and_any_text() {
        let text = sample().to_json_pretty();
        for (needle, with_nul) in [
            ("/home/me/a/node_modules", "/home/me/a\\u0000/node_modules"),
            ("in use by node (pid 9)", "in use by\\u0000 node"),
            ("package-lock.json beside it", "x\\u0000"),
            ("\"keepme\"", "\"keep\\u0000me\""),
        ] {
            assert!(text.contains(needle), "{needle}");
            let bad = text.replacen(needle, with_nul, 1);
            assert!(
                matches!(Plan::parse(bad.as_bytes()), Err(PlanError::NulByte(_))),
                "{needle}: {:?}",
                Plan::parse(bad.as_bytes())
            );
        }
        let bad = text.replacen("\"why\"", "\"w\\u0000hy\"", 1);
        assert!(Plan::parse(bad.as_bytes()).is_err());
    }

    #[test]
    fn totals_must_match_the_steps() {
        let mut v = json_of(&sample());
        v["totals"]["bytes"] = json!(1);
        assert!(matches!(
            parse_value(&v),
            Err(PlanError::Invalid { at, .. }) if at == "/totals"
        ));
        let mut v = json_of(&sample());
        v["steps"].as_array_mut().unwrap().pop();
        assert!(parse_value(&v).is_err());
    }

    #[test]
    fn a_step_needs_the_rebuilt_label_and_its_evidence() {
        let mut v = json_of(&sample());
        v["steps"][0]["label"] = json!("unknown");
        assert!(parse_value(&v).is_err());
        let mut v = json_of(&sample());
        v["steps"][0].as_object_mut().unwrap().remove("evidence");
        assert!(parse_value(&v).is_err());
        let mut v = json_of(&sample());
        v["steps"][0]["evidence"] = json!("");
        assert!(parse_value(&v).is_err());
        let mut v = json_of(&sample());
        v["steps"][0].as_object_mut().unwrap().remove("why");
        assert!(parse_value(&v).is_err());
    }

    #[test]
    fn a_link_comes_with_its_real_path() {
        let mut v = json_of(&sample());
        v["steps"][1].as_object_mut().unwrap().remove("real_path");
        assert!(parse_value(&v).is_err());
        let mut v = json_of(&sample());
        v["steps"][0]["real_path"] = json!("/x");
        assert!(parse_value(&v).is_err());
    }

    #[test]
    fn the_same_step_twice_is_refused() {
        let mut v = json_of(&sample());
        let first = v["steps"][0].clone();
        v["steps"].as_array_mut().unwrap().push(first);
        v["totals"]["steps"] = json!(3);
        v["totals"]["bytes"] = json!(4096 + 100 + 4096);
        v["totals"]["files"] = json!(3 + 1 + 3);
        assert!(matches!(
            parse_value(&v),
            Err(PlanError::Invalid { at, .. }) if at == "/steps/2/path"
        ));
    }

    #[test]
    fn the_basis_must_fit_the_source() {
        let mut v = json_of(&sample());
        v["bytes_basis"] = json!("measured_on_disk");
        assert!(matches!(
            parse_value(&v),
            Err(PlanError::Invalid { at, .. }) if at == "/bytes_basis"
        ));
        let mut v = json_of(&sample());
        v["bytes_basis"] = json!("space_that_comes_back");
        assert!(matches!(parse_value(&v), Err(PlanError::Malformed(_))));
    }

    #[test]
    fn the_kind_and_the_shape_are_checked() {
        let mut v = json_of(&sample());
        v["kind"] = json!("cleanup");
        assert!(matches!(parse_value(&v), Err(PlanError::NotAPlan(_))));
        assert!(matches!(Plan::parse(b"[]"), Err(PlanError::NotAPlan(_))));
        assert!(matches!(Plan::parse(b""), Err(PlanError::Malformed(_))));
        assert!(matches!(Plan::parse(b"{"), Err(PlanError::Malformed(_))));
        assert!(matches!(
            Plan::parse(&[0xff, 0xfe]),
            Err(PlanError::Malformed(_))
        ));
        let mut v = json_of(&sample());
        v["source"]["kind"] = json!("elsewhere");
        assert!(parse_value(&v).is_err());
        let mut v = json_of(&sample());
        v["steps"][0]["bytes"] = json!(-1);
        assert!(parse_value(&v).is_err());
        v["steps"][0]["bytes"] = json!(1.5);
        assert!(parse_value(&v).is_err());
    }

    #[test]
    fn a_tool_cache_that_disky_does_not_remove_is_refused() {
        let mut plan = Plan::build(PlanParts {
            created_at: "2026-12-23T12:00:00Z".parse().unwrap(),
            source: PlanSource::Paths {
                paths: vec![],
                tool_cache: Some("bun".to_string()),
            },
            exclusions: vec![],
            hits: &[],
            expected_freed_bytes: Some(0),
            kept: &[],
            not_inspected: NotInspectedCount::default(),
        })
        .unwrap();
        assert!(plan.validate().is_ok());
        for tool in ["uv", "pnpm", "npm"] {
            plan.source = PlanSource::Paths {
                paths: vec![],
                tool_cache: Some(tool.to_string()),
            };
            assert!(plan.validate().is_err(), "{tool}");
        }
    }

    #[test]
    fn a_name_with_a_replacement_character_is_never_a_step() {
        let lossy = "/home/me/bad\u{FFFD}/node_modules";
        let mut through_link = hit("/home/me/alias/node_modules", 5, 1);
        through_link.link = Some("/home/me/alias".to_string());
        through_link.real_path = Some("/data/bad\u{FFFD}/node_modules".to_string());
        let plan = built(
            &[
                hit(lossy, 10, 1),
                through_link,
                hit("/home/me/ok/node_modules", 7, 2),
            ],
            &[],
        );
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.totals.bytes, 7);
        assert_eq!(plan.kept.len(), 2);
        assert!(plan
            .kept
            .iter()
            .all(|k| k.kept.reason == KeepReason::Unresolvable));
        // The one whose own path is lossy says so; the one with a clean path
        // and a lossy real path says it in `detail` and names only its path.
        let lossy_entry = plan
            .kept
            .iter()
            .find(|k| k.kept.path == lossy)
            .expect("kept");
        let clean_entry = plan
            .kept
            .iter()
            .find(|k| k.kept.path == "/home/me/alias/node_modules")
            .expect("kept");
        assert!(lossy_entry.path_lossy);
        assert!(!clean_entry.path_lossy);
        assert_eq!(Plan::parse(plan.to_json_pretty().as_bytes()).unwrap(), plan);

        let mut v = json_of(&plan);
        v["steps"][0]["path"] = json!(lossy);
        assert!(parse_value(&v).is_err(), "a step may not have U+FFFD");
    }

    #[test]
    fn the_lossy_flag_is_set_for_each_path_field_and_checked_on_reading() {
        for field in ["path", "link", "real_path", "volume"] {
            let mut kept = Kept::new(
                "/a/b",
                KeepReason::LinkToOtherVolume,
                "elsewhere".to_string(),
            );
            kept.link = Some("/a".to_string());
            kept.real_path = Some("/v/b".to_string());
            kept.volume = Some("/v".to_string());
            let bad = "/x\u{FFFD}y".to_string();
            match field {
                "path" => kept.path = bad,
                "link" => kept.link = Some(bad),
                "real_path" => kept.real_path = Some(bad),
                _ => kept.volume = Some(bad),
            }
            let plan = built(&[], &[kept]);
            assert!(plan.kept[0].path_lossy, "{field}");
            let mut v = json_of(&plan);
            assert_eq!(v["kept"][0]["path_lossy"], json!(true));
            // Take the flag away: the reader notices.
            v["kept"][0].as_object_mut().unwrap().remove("path_lossy");
            assert!(parse_value(&v).is_err(), "{field}");
        }
        // A flag on a clean path is refused too.
        let mut v = json_of(&sample());
        v["kept"][0]["path_lossy"] = json!(true);
        assert!(parse_value(&v).is_err());
    }

    #[test]
    fn building_a_plan_from_an_odd_path_fails_and_says_which() {
        let err = Plan::build(PlanParts {
            created_at: "2026-12-23T12:00:00Z".parse().unwrap(),
            source: snapshot_source(),
            exclusions: vec![],
            hits: &[hit("/a/../b/node_modules", 1, 1)],
            expected_freed_bytes: Some(0),
            kept: &[],
            not_inspected: NotInspectedCount::default(),
        })
        .unwrap_err();
        assert!(err.to_string().contains("/steps/0/path"), "{err}");
    }

    #[test]
    fn write_new_never_replaces_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("plan.json");
        let plan = sample();
        plan.write_new(&file).unwrap();
        assert_eq!(Plan::parse(&std::fs::read(&file).unwrap()).unwrap(), plan);
        let err = plan.write_new(&file).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(Plan::parse(&std::fs::read(&file).unwrap()).unwrap(), plan);
        #[cfg(unix)]
        {
            // A link (even a dangling one) is not followed to create a file.
            let link = tmp.path().join("link.json");
            std::os::unix::fs::symlink(tmp.path().join("target.json"), &link).unwrap();
            assert!(plan.write_new(&link).is_err());
            assert!(!tmp.path().join("target.json").exists());
        }
    }

    // --- the schema and the types say the same thing ----------------------

    /// Every object in `value` has exactly the keys its schema lists as
    /// `properties` (the value is a maximal example: every optional field set).
    fn same_keys(value: &Value, schema: &Value, root: &Value, at: &str, may_lack: &[&str]) {
        let schema = resolve(schema, root);
        match value {
            Value::Object(map) => {
                let schema = pick_branch(schema, map, root, at).unwrap();
                let listed: std::collections::BTreeSet<&String> = schema
                    .get("properties")
                    .and_then(Value::as_object)
                    .unwrap_or_else(|| panic!("{at}: the schema lists no properties"))
                    .keys()
                    .collect();
                let mut found: std::collections::BTreeSet<&String> = map.keys().collect();
                // Fields only a plan with a goal has, when the value is not one.
                found.extend(
                    listed.iter().filter(|k| {
                        may_lack.contains(&k.as_str()) && !map.contains_key(k.as_str())
                    }),
                );
                assert_eq!(
                    listed, found,
                    "{at}: schema properties and type fields differ"
                );
                for (key, item) in map {
                    same_keys(
                        item,
                        &schema["properties"][key],
                        root,
                        &format!("{at}/{key}"),
                        may_lack,
                    );
                }
            }
            Value::Array(items) => {
                let sub = schema
                    .get("items")
                    .unwrap_or_else(|| panic!("{at}: the schema has no items"));
                for (i, item) in items.iter().enumerate() {
                    same_keys(item, sub, root, &format!("{at}/{i}"), may_lack);
                }
            }
            _ => {}
        }
    }

    fn maximal_kept() -> Kept {
        let mut kept = Kept::new(
            "/home/me/bad\u{FFFD}/node_modules",
            KeepReason::Excluded,
            "excluded".to_string(),
        );
        kept.link = Some("/home/me/l".to_string());
        kept.real_path = Some("/home/me/r".to_string());
        kept.volume = Some("/home".to_string());
        kept.pattern = Some("keepme".to_string());
        kept.source = Some("--exclude".to_string());
        kept.label = Some(Label::Unknown);
        kept
    }

    fn maximal(source: PlanSource) -> Plan {
        let mut linked = hit("/home/me/alias/node_modules", 100, 1);
        linked.link = Some("/home/me/alias".to_string());
        linked.real_path = Some("/home/me/b/node_modules".to_string());
        let kept = maximal_kept();
        Plan::build(PlanParts {
            created_at: "2026-12-23T12:00:00Z".parse().unwrap(),
            source,
            exclusions: vec![("keepme".to_string(), "--exclude".to_string())],
            hits: &[linked],
            expected_freed_bytes: Some(0),
            kept: &[kept],
            not_inspected: NotInspectedCount { own: 1, other: 1 },
        })
        .unwrap()
    }

    fn walk_source() -> PlanSource {
        PlanSource::Walk {
            root: "/home/me".to_string(),
            targets: vec!["node_modules".to_string()],
            entries_seen: 1234,
            unreadable_folders: 7,
            unreadable_examples: vec!["/home/me/locked".to_string()],
        }
    }

    fn left_out(path: &str, reason: LeftOutReason, alone: Option<u64>) -> PlanLeftOut {
        let mut h = hit(path, 10, 1);
        h.expected_freed_bytes = alone;
        // Every field set, as the schema test wants.
        h.link = Some("/home/me/link".to_string());
        h.real_path = Some(path.to_string());
        PlanLeftOut {
            hit: h,
            reason,
            detail: "because".to_string(),
        }
    }

    /// Two steps (adds 100 and 50, running 100 and 150), 100 free of 1000,
    /// 230 wanted: the second step reaches it (100 + 150 = 250).
    fn goal_plan_with(source: PlanSource) -> Plan {
        let mut a = hit("/home/me/a/node_modules", 500, 3);
        a.expected_freed_bytes = Some(100);
        a.link = Some("/home/me/a-link".to_string());
        a.real_path = Some("/home/me/a/node_modules".to_string());
        let mut b = hit("/home/me/alias/node_modules", 60, 1);
        b.expected_freed_bytes = Some(50);
        b.link = Some("/home/me/alias".to_string());
        b.real_path = Some("/home/me/b/node_modules".to_string());
        Plan::build_goal(GoalPlanParts {
            created_at: "2026-12-23T12:00:00Z".parse().unwrap(),
            source,
            exclusions: vec![("keepme".to_string(), "--exclude".to_string())],
            hits: &[a, b],
            adds: &[100, 50],
            left_out: vec![
                left_out(
                    "/home/me/c/node_modules",
                    LeftOutReason::GoalReached,
                    Some(30),
                ),
                left_out(
                    "/home/me/d/node_modules",
                    LeftOutReason::AddsNothing,
                    Some(0),
                ),
                left_out("/home/me/e/node_modules", LeftOutReason::UnknownSpace, None),
                {
                    let mut other =
                        left_out("/mnt/x/node_modules", LeftOutReason::OtherVolume, Some(9));
                    other.hit.link = Some("/home/me/mnt".to_string());
                    other.hit.real_path = Some("/mnt/x/node_modules".to_string());
                    other
                },
            ],
            kept: &[maximal_kept()],
            not_inspected: NotInspectedCount { own: 0, other: 1 },
            free_wanted_bytes: 230,
            volume: "/home/me".to_string(),
            volume_total_bytes: 1000,
            free_now_bytes: 100,
            left_out_expected_freed_bytes: 30,
        })
        .unwrap()
    }

    fn goal_plan() -> Plan {
        goal_plan_with(walk_source())
    }

    #[test]
    fn schema_properties_are_exactly_the_fields_of_the_types() {
        let schema = schema();
        let paths = PlanSource::Paths {
            paths: vec!["/p".to_string()],
            tool_cache: Some("bun".to_string()),
        };
        for source in [snapshot_source(), paths] {
            let value = json_of(&maximal(source));
            let goal_only = [
                "goal",
                "left_out",
                "adds_expected_freed_bytes",
                "running_expected_freed_bytes",
            ];
            same_keys(&value, schema, schema, "", &goal_only);
        }
        // A plan with a goal has more fields, and the snapshot source has a
        // `limit` only when there was one.
        for source in [walk_source(), snapshot_source()] {
            let value = json_of(&goal_plan_with(source));
            same_keys(&value, schema, schema, "", &[]);
        }
    }

    #[test]
    fn a_goal_plan_has_the_numbers_of_its_steps() {
        let plan = goal_plan();
        let goal = plan.goal.as_ref().unwrap();
        assert_eq!(goal.needed_bytes, 130);
        assert_eq!(goal.expected_free_after_bytes, 250);
        assert!(goal.reached);
        assert_eq!(goal.shortfall_bytes, 0);
        assert_eq!(plan.totals.expected_freed_bytes, Some(150));
        let running: Vec<_> = plan
            .steps
            .iter()
            .map(|s| s.running_expected_freed_bytes)
            .collect();
        assert_eq!(running, [Some(100), Some(150)]);
        assert_eq!(plan.left_out.as_ref().unwrap().len(), 4);
        let again = Plan::parse(plan.to_json_pretty().as_bytes()).unwrap();
        assert_eq!(again, plan);
    }

    #[test]
    fn a_goal_plan_that_falls_short_says_by_how_much() {
        let mut a = hit("/a/node_modules", 500, 1);
        a.expected_freed_bytes = Some(40);
        let plan = Plan::build_goal(GoalPlanParts {
            created_at: "2026-12-23T12:00:00Z".parse().unwrap(),
            source: walk_source(),
            exclusions: vec![],
            hits: &[a],
            adds: &[40],
            left_out: vec![],
            kept: &[],
            not_inspected: NotInspectedCount::default(),
            free_wanted_bytes: 500,
            volume: "/a".to_string(),
            volume_total_bytes: 1000,
            free_now_bytes: 100,
            left_out_expected_freed_bytes: 0,
        })
        .unwrap();
        let goal = plan.goal.unwrap();
        assert!(!goal.reached);
        assert_eq!(goal.shortfall_bytes, 360);
        assert_eq!(goal.expected_free_after_bytes, 140);
    }

    #[test]
    fn a_goal_that_is_already_met_has_no_steps_and_a_step_would_be_refused() {
        let plan = Plan::build_goal(GoalPlanParts {
            created_at: "2026-12-23T12:00:00Z".parse().unwrap(),
            source: walk_source(),
            exclusions: vec![],
            hits: &[],
            adds: &[],
            left_out: vec![left_out(
                "/a/node_modules",
                LeftOutReason::GoalReached,
                Some(5),
            )],
            kept: &[],
            not_inspected: NotInspectedCount::default(),
            free_wanted_bytes: 50,
            volume: "/a".to_string(),
            volume_total_bytes: 1000,
            free_now_bytes: 100,
            left_out_expected_freed_bytes: 5,
        })
        .unwrap();
        let goal = plan.goal.as_ref().unwrap();
        assert!(goal.reached);
        assert_eq!(goal.needed_bytes, 0);
        let mut a = hit("/a/node_modules", 5, 1);
        a.expected_freed_bytes = Some(5);
        let err = Plan::build_goal(GoalPlanParts {
            created_at: "2026-12-23T12:00:00Z".parse().unwrap(),
            source: walk_source(),
            exclusions: vec![],
            hits: &[a],
            adds: &[5],
            left_out: vec![],
            kept: &[],
            not_inspected: NotInspectedCount::default(),
            free_wanted_bytes: 50,
            volume: "/a".to_string(),
            volume_total_bytes: 1000,
            free_now_bytes: 100,
            left_out_expected_freed_bytes: 0,
        })
        .unwrap_err();
        assert!(err.to_string().contains("already met"), "{err}");
    }

    #[test]
    fn the_reader_refuses_a_goal_plan_whose_numbers_do_not_fit() {
        let good = json_of(&goal_plan());
        assert!(parse_value(&good).is_ok());
        type Change = Box<dyn Fn(&mut Value)>;
        let cases: Vec<(&str, Change, &str)> = vec![
            (
                "running sum",
                Box::new(|v| v["steps"][1]["running_expected_freed_bytes"] = json!(151)),
                "/steps/1/running_expected_freed_bytes",
            ),
            (
                "total",
                Box::new(|v| v["totals"]["expected_freed_bytes"] = json!(149)),
                "/totals/expected_freed_bytes",
            ),
            (
                "needed",
                Box::new(|v| v["goal"]["needed_bytes"] = json!(129)),
                "/goal/needed_bytes",
            ),
            (
                "after",
                Box::new(|v| v["goal"]["expected_free_after_bytes"] = json!(251)),
                "/goal/expected_free_after_bytes",
            ),
            (
                "shortfall",
                Box::new(|v| v["goal"]["shortfall_bytes"] = json!(1)),
                "/goal/shortfall_bytes",
            ),
            (
                "reached",
                Box::new(|v| v["goal"]["reached"] = json!(false)),
                "/goal/reached",
            ),
            (
                "wanted is zero",
                Box::new(|v| v["goal"]["free_wanted_bytes"] = json!(0)),
                "/goal/free_wanted_bytes",
            ),
            (
                "free is more than the volume",
                Box::new(|v| v["goal"]["free_now_bytes"] = json!(1001)),
                "/goal/free_now_bytes",
            ),
            (
                "no left_out",
                Box::new(|v| {
                    v.as_object_mut().unwrap().remove("left_out");
                }),
                "/left_out",
            ),
            (
                "no adds",
                Box::new(|v| {
                    v["steps"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("adds_expected_freed_bytes");
                }),
                "/steps/0",
            ),
            (
                "unknown step",
                Box::new(|v| {
                    v["steps"][0]["expected_freed_bytes"] = Value::Null;
                    v["totals"]["expected_freed_bytes"] = Value::Null;
                }),
                "/steps/0/expected_freed_bytes",
            ),
            (
                "unknown space with a number",
                Box::new(|v| v["left_out"][2]["expected_freed_bytes"] = json!(3)),
                "/left_out/2/expected_freed_bytes",
            ),
            (
                "left out twice",
                Box::new(|v| v["left_out"][1]["path"] = json!("/home/me/a/node_modules")),
                "/left_out/1/path",
            ),
            (
                "goal_reached with unknown space",
                Box::new(|v| v["left_out"][0]["expected_freed_bytes"] = Value::Null),
                "/left_out/0/expected_freed_bytes",
            ),
            (
                "left-out amount without a left-out folder",
                Box::new(|v| {
                    let left = v["left_out"].as_array_mut().unwrap();
                    left.remove(0);
                }),
                "/goal/left_out_expected_freed_bytes",
            ),
        ];
        for (name, change, at) in cases {
            let mut v = good.clone();
            change(&mut v);
            let err = parse_value(&v).expect_err(name);
            assert!(err.to_string().contains(at), "{name}: {err}");
        }
    }

    #[test]
    fn a_goal_plan_must_stop_at_the_goal_and_end_with_a_step_that_adds() {
        // Step 1 alone already reaches the goal (100 + 100 >= 150).
        let mut v = json_of(&goal_plan());
        v["goal"]["free_wanted_bytes"] = json!(150);
        v["goal"]["needed_bytes"] = json!(50);
        let err = parse_value(&v).unwrap_err();
        assert!(err.to_string().contains("stops at the goal"), "{err}");
        // A last step that adds nothing.
        let mut v = json_of(&goal_plan());
        v["steps"][1]["adds_expected_freed_bytes"] = json!(0);
        v["steps"][1]["running_expected_freed_bytes"] = json!(100);
        v["totals"]["expected_freed_bytes"] = json!(100);
        v["goal"]["expected_free_after_bytes"] = json!(200);
        v["goal"]["free_wanted_bytes"] = json!(220);
        v["goal"]["needed_bytes"] = json!(120);
        v["goal"]["shortfall_bytes"] = json!(20);
        v["goal"]["reached"] = json!(false);
        let err = parse_value(&v).unwrap_err();
        assert!(err.to_string().contains("adds nothing"), "{err}");
    }

    #[test]
    fn a_plan_without_a_goal_has_nothing_of_one() {
        let mut v = json_of(&sample());
        v["left_out"] = json!([]);
        assert!(parse_value(&v).is_err());
        let mut v = json_of(&sample());
        v["steps"][0]["adds_expected_freed_bytes"] = json!(1);
        assert!(parse_value(&v).is_err());
        // `cleanup --plan` output has no new fields at all.
        let v = json_of(&sample());
        assert!(v.get("goal").is_none() && v.get("left_out").is_none());
        assert!(v["steps"][0].get("adds_expected_freed_bytes").is_none());
    }

    #[test]
    fn left_out_reasons_are_the_schema_enum() {
        let schema = schema();
        let names: Vec<&str> = schema["$defs"]["LeftOut"]["properties"]["reason"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect();
        let types: Vec<&str> = LeftOutReason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(names, types);
        for reason in LeftOutReason::ALL {
            assert_eq!(
                serde_json::to_value(reason).unwrap(),
                json!(reason.as_str())
            );
        }
    }

    #[test]
    fn schema_enums_are_exactly_the_enums_of_the_types() {
        let schema = schema();
        let names = |v: &Value| -> Vec<String> {
            v["enum"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap().to_string())
                .collect()
        };
        let reasons: Vec<String> = KeepReason::ALL
            .iter()
            .map(|r| r.as_str().to_string())
            .collect();
        assert_eq!(
            names(&schema["$defs"]["Kept"]["properties"]["reason"]),
            reasons
        );
        let basis: Vec<String> = BytesBasis::ALL
            .iter()
            .map(|b| b.as_str().to_string())
            .collect();
        assert_eq!(names(&schema["properties"]["bytes_basis"]), basis);
        assert_eq!(
            names(&schema["$defs"]["Kept"]["properties"]["label"]),
            ["unknown", "gone_for_ever"]
        );
        assert_eq!(
            schema["$defs"]["Step"]["properties"]["label"]["const"],
            "rebuilt"
        );
        assert_eq!(
            names(&schema["$defs"]["Source"]["oneOf"][1]["properties"]["tool_cache"]),
            PLANNABLE_TOOL_CACHES
        );
        assert_eq!(schema["properties"]["kind"]["const"], "plan");
        let pattern = schema["properties"]["format_version"]["pattern"]
            .as_str()
            .unwrap();
        assert_eq!(pattern, format!("^{FORMAT_MAJOR}\\.[0-9]+$"));
        assert!(FORMAT_VERSION.starts_with(&format!("{FORMAT_MAJOR}.")));
    }

    #[test]
    fn every_schema_object_lists_its_required_fields_among_its_properties() {
        fn walk(node: &Value, at: &str) {
            if let Some(object) = node.as_object() {
                if let (Some(required), Some(properties)) = (
                    object.get("required").and_then(Value::as_array),
                    object.get("properties").and_then(Value::as_object),
                ) {
                    for name in required {
                        assert!(
                            properties.contains_key(name.as_str().unwrap()),
                            "{at}: required {name} is not a property"
                        );
                    }
                }
                if object.get("properties").is_some() {
                    assert_eq!(
                        object.get("additionalProperties"),
                        Some(&json!(false)),
                        "{at}: unknown fields must be refused"
                    );
                    assert!(
                        object
                            .get("patternProperties")
                            .is_some_and(|p| p.get("^x_").is_some()),
                        "{at}: x_ fields must be allowed"
                    );
                }
                for (key, child) in object {
                    // `allOf`/`if`/`then`/`else` only narrow what an object
                    // already lists.
                    if !matches!(key.as_str(), "allOf" | "if" | "then" | "else") {
                        walk(child, &format!("{at}/{key}"));
                    }
                }
            } else if let Some(items) = node.as_array() {
                for (i, child) in items.iter().enumerate() {
                    walk(child, &format!("{at}/{i}"));
                }
            }
        }
        walk(schema(), "");
    }
}
