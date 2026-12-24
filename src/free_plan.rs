//! `disky plan --free SIZE`: "get this volume near SIZE free". An ordered
//! [`Plan`] that deletes nothing and has no way to.
//!
//! `SIZE` is the free space WANTED on the volume, not the amount to free: a
//! volume with 637 MiB free and `--free 30G` needs about 29.4 GiB more.
//!
//! This module only chooses and describes. Finding candidates is
//! [`crate::cleanup::list`] (a snapshot) or [`crate::find_targets`] +
//! [`crate::cleanup_paths::list_paths`] (a look at the disk now); the checks, the
//! labels and the measuring ([`crate::disk_use::measure`]) are theirs, and the
//! document is [`Plan`]. A plan is data, never permission (see `plan`).
//!
//! # Which volume
//!
//! The one that holds the folder searched or the snapshot's scan root. Only a
//! candidate on that volume can help; one on another volume (a mount inside the
//! folder, the device of its real path differs) is never a step and is listed in
//! `left_out` as `other_volume`.
//!
//! # How steps are chosen
//!
//! Space a step gives is what it adds AFTER the steps before it (marginal), so
//! the steps add up to the total. Folders that share data (a hard link or a
//! clone family across candidates, or one folder inside another) cannot be
//! judged alone: two folders holding clones of one file free about 0 and 0
//! alone and the whole file together. So the candidates are split into
//! **units** ([`Measured::sharing_groups`]): a folder that shares nothing is a
//! unit of one; folders that share data are one unit. Nothing is shared
//! between units, so a unit gives the same space whenever it is taken, and the
//! units add up. The rule, all on that one fixed number per unit:
//!
//! 1. A unit that gives nothing is left out (`adds_nothing`); a folder whose
//!    space could not be measured is left out (`unknown_space`): an unknown
//!    number never counts towards the goal.
//! 2. While the goal is not reached, with R the space still missing: if some
//!    unit gives at least R, take the one that gives the LEAST of those (the
//!    tightest fit: the least removed to get there); otherwise take the unit
//!    that gives the MOST. So the plan is few and big steps first, and the last
//!    one is no bigger than it has to be.
//! 3. A unit of several folders is taken in the order of what each frees
//!    alone, biggest first; it stops at the first folder after which the goal
//!    is reached, and folders after the last one that adds anything are left
//!    out. A folder of a unit that adds 0 by itself but is needed for the
//!    next ones (the first of two clones) is a step with `adds` 0.
//!
//! This is a greedy rule, not an optimal one (it does not look for the cheapest
//! subset). It is what a person can check by reading the plan.

use crate::cleanup::{checked_path, Listing};
use crate::disk_use::Measured;
use crate::exit::DiskyError;
use crate::guard::{fmt_size, Space};
use crate::keep::{self, Kept};
use crate::plan::{
    names_are_not_text, GoalPlanParts, LeftOutReason, Plan, PlanError, PlanLeftOut, PlanSource,
    NOT_TEXT_DETAIL,
};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// What the choice needs to know about shared data. [`Measured`] knows it
/// from the disk; tests give a model.
pub trait Sharing {
    /// `which` split into units that share data (see the module docs).
    fn units(&self, which: &[usize]) -> Vec<Vec<usize>>;
    /// What is freed if all of `which` go; the sure part when the whole cannot
    /// be known.
    fn freed_together(&self, which: &[usize]) -> u64;
}

impl Sharing for Measured {
    fn units(&self, which: &[usize]) -> Vec<Vec<usize>> {
        self.sharing_groups(which)
    }

    fn freed_together(&self, which: &[usize]) -> u64 {
        Measured::freed_together(self, which).unwrap_or_else(|| self.freed_at_least(which))
    }
}

/// One folder to choose from.
#[derive(Debug, Clone, Copy)]
pub struct Candidate<'a> {
    /// Its index in the measurement.
    pub id: usize,
    /// What it frees if only it goes; `None` when it could not be measured.
    pub alone: Option<u64>,
    pub path: &'a str,
}

/// A step: the folder and what it adds after the steps before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chosen {
    pub id: usize,
    pub adds: u64,
}

/// The outcome of [`select`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// In the order to do them.
    pub steps: Vec<Chosen>,
    /// Not needed: the goal is reached without them, and they would add space.
    pub not_needed: Vec<usize>,
    pub adds_nothing: Vec<usize>,
    pub unknown_space: Vec<usize>,
    /// What the steps add up to.
    pub total: u64,
}

/// A group of folders that share data, or one folder alone.
struct Unit<'a> {
    /// Biggest alone first, then by path.
    members: Vec<Candidate<'a>>,
    /// What all its folders free together.
    value: u64,
}

/// Choose steps until `need` bytes are expected to come back; see the module
/// docs for the rule. `need == 0` chooses nothing.
pub fn select(candidates: &[Candidate<'_>], need: u64, sharing: &dyn Sharing) -> Selection {
    let mut selection = Selection::default();
    let mut known: Vec<Candidate<'_>> = Vec::new();
    for c in candidates {
        match c.alone {
            Some(_) => known.push(*c),
            None => selection.unknown_space.push(c.id),
        }
    }
    let ids: Vec<usize> = known.iter().map(|c| c.id).collect();
    let by_id: HashMap<usize, Candidate<'_>> = known.iter().map(|c| (c.id, *c)).collect();
    let mut pending: Vec<Unit<'_>> = Vec::new();
    for group in sharing.units(&ids) {
        let value = sharing.freed_together(&group);
        let mut members: Vec<Candidate<'_>> = group.iter().map(|id| by_id[id]).collect();
        members.sort_by(|a, b| b.alone.cmp(&a.alone).then_with(|| a.path.cmp(b.path)));
        if value == 0 {
            selection.adds_nothing.extend(members.iter().map(|m| m.id));
        } else {
            pending.push(Unit { members, value });
        }
    }
    while selection.total < need && !pending.is_empty() {
        let missing = need - selection.total;
        let first_path = |u: &Unit<'_>| u.members[0].path.to_string();
        let tightest = pending
            .iter()
            .enumerate()
            .filter(|(_, u)| u.value >= missing)
            .min_by(|(_, a), (_, b)| {
                a.value
                    .cmp(&b.value)
                    .then_with(|| first_path(a).cmp(&first_path(b)))
            });
        let pick = match tightest {
            Some((i, _)) => i,
            None => {
                pending
                    .iter()
                    .enumerate()
                    .max_by(|(_, a), (_, b)| {
                        a.value
                            .cmp(&b.value)
                            .then_with(|| first_path(b).cmp(&first_path(a)))
                    })
                    .expect("pending is not empty")
                    .0
            }
        };
        let unit = pending.remove(pick);
        take_unit(&unit, need, sharing, &mut selection);
    }
    for unit in pending {
        selection
            .not_needed
            .extend(unit.members.iter().map(|m| m.id));
    }
    selection
}

/// Add the folders of `unit` as steps, in order, stopping when the goal is
/// reached or when nothing more is added.
fn take_unit(unit: &Unit<'_>, need: u64, sharing: &dyn Sharing, selection: &mut Selection) {
    if let [only] = unit.members.as_slice() {
        selection.steps.push(Chosen {
            id: only.id,
            adds: unit.value,
        });
        selection.total += unit.value;
        return;
    }
    let ids: Vec<usize> = unit.members.iter().map(|m| m.id).collect();
    let mut before = 0u64;
    let mut kept: Vec<(usize, u64)> = Vec::new();
    let mut last_that_adds = None;
    for (n, id) in ids.iter().enumerate() {
        let together = sharing.freed_together(&ids[..=n]);
        let adds = together.saturating_sub(before);
        kept.push((*id, adds));
        if adds > 0 {
            last_that_adds = Some(n);
        }
        before = together;
        if selection.total + together >= need {
            break;
        }
    }
    // What is after the last folder that adds something adds nothing.
    let keep = last_that_adds.map_or(0, |n| n + 1);
    kept.truncate(keep);
    let given: u64 = kept.iter().map(|(_, adds)| adds).sum();
    selection.total += given;
    selection.steps.extend(kept.iter().map(|(id, adds)| Chosen {
        id: *id,
        adds: *adds,
    }));
    // The rest of the unit: would it add anything on top?
    let rest: Vec<usize> = ids[keep..].to_vec();
    if rest.is_empty() {
        return;
    }
    if unit.value > given {
        selection.not_needed.extend(rest);
    } else {
        selection.adds_nothing.extend(rest);
    }
}

// ----------------------------------------------------------------- the plan

/// The goal volume path: where the files are. On macOS the sealed system
/// volume at `/` is not where users' files live (they are on
/// `/System/Volumes/Data`, firmlinked into `/`): a root of `/` means that one.
/// Free space is the same number for both (one APFS container), the device is
/// what differs, and the device decides what is "on the volume".
pub fn goal_volume_path(root: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let data = Path::new("/System/Volumes/Data");
        if root == Path::new("/") && data.is_dir() {
            return data.to_path_buf();
        }
    }
    root.to_path_buf()
}

/// Everything a goal plan is made of.
pub struct GoalRun {
    pub created_at: DateTime<Utc>,
    pub source: PlanSource,
    pub exclusions: Vec<(String, String)>,
    /// The free space wanted.
    pub wanted: u64,
    /// A path on the volume of the goal.
    pub volume: PathBuf,
    /// Free and total space of that volume, read now.
    pub space: Space,
    /// The candidates, from the same listing a cleanup run uses.
    pub listing: Listing,
    /// Paths kept before listing (names that are not text found by the walk).
    pub kept_extra: Vec<Kept>,
}

/// Choose the steps and make the plan.
pub fn make_plan(run: GoalRun) -> Result<Plan, DiskyError> {
    let GoalRun {
        created_at,
        source,
        exclusions,
        wanted,
        volume,
        space,
        listing,
        kept_extra,
    } = run;
    let volume_device = keep::os_device(&volume)
        .map_err(|e| DiskyError::io(format!("cannot read {}: {e}", volume.display())))?;
    let volume_text = volume
        .to_str()
        .filter(|v| !v.contains('\u{FFFD}'))
        .ok_or_else(|| {
            DiskyError::io(format!(
                "{} is not valid text, so a plan cannot name it",
                volume.display()
            ))
        })?
        .to_string();

    let mut kept: Vec<Kept> = kept_extra;
    kept.extend(listing.kept);
    let mut left_out: Vec<PlanLeftOut> = Vec::new();
    let mut eligible: Vec<(usize, &crate::cleanup::CleanupHit)> = Vec::new();
    let positions = listing.measure.as_ref().map(|m| m.position.as_slice());
    for (k, hit) in listing.hits.iter().enumerate() {
        if names_are_not_text(hit) {
            kept.push(Kept::unresolvable(&hit.path, NOT_TEXT_DETAIL.to_string()));
            continue;
        }
        let id = positions.expect("hits come with their measurement")[k];
        match keep::os_device(Path::new(checked_path(hit))) {
            Ok(device) if device == volume_device => eligible.push((id, hit)),
            Ok(_) => left_out.push(left_out_entry(
                hit,
                LeftOutReason::OtherVolume,
                format!(
                    "it is on another volume than {volume_text}: removing it frees nothing there"
                ),
            )),
            Err(e) => kept.push(Kept::unresolvable(
                &hit.path,
                format!("cannot tell which volume {} is on: {e}", checked_path(hit)),
            )),
        }
    }

    let need = wanted.saturating_sub(space.free);
    let candidates: Vec<Candidate<'_>> = eligible
        .iter()
        .map(|(id, hit)| Candidate {
            id: *id,
            alone: hit.expected_freed_bytes,
            path: &hit.path,
        })
        .collect();
    let empty = Measured::empty();
    let measured: &Measured = listing
        .measure
        .as_ref()
        .map_or(&empty, |m| m.measured.as_ref());
    let selection = select(&candidates, need, measured);

    let hit_of: HashMap<usize, &crate::cleanup::CleanupHit> = eligible.iter().copied().collect();
    let steps: Vec<crate::cleanup::CleanupHit> = selection
        .steps
        .iter()
        .map(|s| hit_of[&s.id].clone())
        .collect();
    let adds: Vec<u64> = selection.steps.iter().map(|s| s.adds).collect();
    let not_needed_why = if need == 0 {
        "not needed: the volume already has the free space wanted".to_string()
    } else {
        "not needed: the goal is reached without it".to_string()
    };
    for id in &selection.not_needed {
        left_out.push(left_out_entry(
            hit_of[id],
            LeftOutReason::GoalReached,
            format!(
                "{not_needed_why}; alone it is expected to free {}",
                fmt_size(hit_of[id].expected_freed_bytes.unwrap_or(0))
            ),
        ));
    }
    for id in &selection.adds_nothing {
        left_out.push(left_out_entry(
            hit_of[id],
            LeftOutReason::AddsNothing,
            "removing it adds nothing after the steps: it frees nothing alone, or what it shares stays with folders that stay".to_string(),
        ));
    }
    for id in &selection.unknown_space {
        left_out.push(left_out_entry(
            hit_of[id],
            LeftOutReason::UnknownSpace,
            "disky could not measure what removing it frees, so it does not count towards the goal and is not a step (it may free more than the plan says)".to_string(),
        ));
    }
    let left_out_expected_freed_bytes = if selection.not_needed.is_empty() {
        0
    } else {
        let mut with: Vec<usize> = selection.steps.iter().map(|s| s.id).collect();
        with.extend(&selection.not_needed);
        let steps_only: Vec<usize> = selection.steps.iter().map(|s| s.id).collect();
        Sharing::freed_together(measured, &with)
            .saturating_sub(Sharing::freed_together(measured, &steps_only))
    };

    Plan::build_goal(GoalPlanParts {
        created_at,
        source,
        exclusions,
        hits: &steps,
        adds: &adds,
        left_out,
        kept: &kept,
        not_inspected: listing.not_inspected,
        free_wanted_bytes: wanted,
        volume: volume_text,
        volume_total_bytes: space.total,
        free_now_bytes: space.free,
        left_out_expected_freed_bytes,
    })
    .map_err(|e: PlanError| DiskyError::generic(format!("cannot make a plan: {e}")))
}

fn left_out_entry(
    hit: &crate::cleanup::CleanupHit,
    reason: LeftOutReason,
    detail: String,
) -> PlanLeftOut {
    PlanLeftOut {
        hit: hit.clone(),
        reason,
        detail,
    }
}

// ------------------------------------------------------------------ writing

/// Write the plan to `file`, which must not exist (a plan never replaces a
/// file or follows a link: same rule as `cleanup --plan`).
///
/// This is the only thing `disky plan` writes, so it is the only thing a
/// nearly full disk can stop. When the volume of `file` has less free space
/// than the plan takes, nothing is written and the error says how much it
/// needs; a write that fails half way removes what it wrote. Never a half
/// plan.
pub fn write_out(file: &str, plan: &Plan) -> Result<(), DiskyError> {
    write_out_with(file, plan, &|folder| {
        crate::volume::probe(folder).ok().map(|v| v.free_bytes)
    })
}

/// [`write_out`] with the free-space reading supplied, so a test can say the
/// volume is full.
pub fn write_out_with(
    file: &str,
    plan: &Plan,
    free_in: &dyn Fn(&Path) -> Option<u64>,
) -> Result<(), DiskyError> {
    let path = Path::new(file);
    if std::fs::symlink_metadata(path).is_ok() {
        let mut error = DiskyError::io(format!(
            "cannot write the plan to {file}: it exists; a plan never replaces a file, choose one that does not exist"
        ));
        // The same command never succeeds against a file that is there.
        error.retryable = false;
        return Err(error);
    }
    let needed = plan.to_json_pretty().len() as u64;
    let folder = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if let Some(free) = free_in(folder) {
        if free < needed {
            return Err(DiskyError::io(format!(
                "cannot write the plan to {file}: it needs {needed} bytes and the volume has {free} free; nothing was written. Choose a file on another volume, or free {} more bytes",
                needed - free
            )));
        }
    }
    plan.write_new(path).map_err(|e| {
        let space = if e.raw_os_error() == Some(libc::ENOSPC) {
            format!(
                "; the plan needs {needed} bytes free on that volume, and nothing was left behind"
            )
        } else {
            String::new()
        };
        DiskyError::io(format!("cannot write the plan to {file}: {e}{space}"))
    })
}

// --------------------------------------------------------------------- text

/// One line, safe to print: control characters (a newline in a folder name)
/// shown as escapes.
fn one_line(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

fn ago(from: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - from).num_seconds();
    match secs {
        s if s < 90 => "just now".to_string(),
        s if s < 90 * 60 => format!("{} minutes ago", s / 60),
        s if s < 36 * 3600 => format!("{} hours ago", s / 3600),
        s => format!("{} days ago", s / 86400),
    }
}

/// The plan as short text for a person. `written` is the file it was also
/// written to, if any.
pub fn text(plan: &Plan, now: DateTime<Utc>, written: Option<&str>) -> String {
    let goal = plan.goal.as_ref().expect("a goal plan");
    let left_out = plan.left_out.as_deref().unwrap_or(&[]);
    let mut out = String::new();
    let mut line = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };
    line(format!(
        "Goal: {} free on the volume of {} (the free space WANTED, not the amount to free)",
        fmt_size(goal.free_wanted_bytes),
        one_line(&goal.volume)
    ));
    line(format!(
        "Free now: {} of {}. Needed: {}.",
        fmt_size(goal.free_now_bytes),
        fmt_size(goal.volume_total_bytes),
        if goal.needed_bytes == 0 {
            "nothing, the volume is already at or above the goal".to_string()
        } else {
            format!("{} more", fmt_size(goal.needed_bytes))
        }
    ));
    line(match &plan.source {
        PlanSource::Walk {
            root, entries_seen, ..
        } => format!(
            "Looked in {} just now ({} entries); nothing was stored, so every number is as of now.",
            one_line(root),
            entries_seen
        ),
        PlanSource::Snapshot {
            snapshot,
            scanned_at,
            scan_complete,
            ..
        } => {
            let age = scanned_at
                .as_deref()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| {
                    format!(
                        "scanned {} ({})",
                        ago(t.with_timezone(&Utc), now),
                        t.format("%Y-%m-%d %H:%M UTC")
                    )
                })
                .unwrap_or_else(|| "scan time unknown".to_string());
            format!(
                "Candidates from snapshot {}, {age}{}. Folders may have changed since; every space number below was measured now.",
                one_line(snapshot),
                if *scan_complete == Some(false) { ", a PARTIAL scan" } else { "" }
            )
        }
        PlanSource::Paths { .. } => "Candidates named by the caller.".to_string(),
    });
    line(String::new());

    if goal.needed_bytes == 0 {
        line("Nothing to do: free space is already at or above the goal.".to_string());
    } else if plan.steps.is_empty() {
        line("No folder disky may remove would free any space here.".to_string());
    } else {
        line("Steps, in this order (+ is what a step adds after the steps before it):".to_string());
        for (i, step) in plan.steps.iter().enumerate() {
            let adds = step.adds_expected_freed_bytes.unwrap_or(0);
            let running = step.running_expected_freed_bytes.unwrap_or(0);
            let rebuild = step
                .hit
                .rebuild
                .as_ref()
                .map_or(String::new(), |r| format!("rebuild: {}", r.rebuild_command));
            let shares = if adds == 0 {
                "  (shares data with the next steps: frees nothing alone)"
            } else {
                ""
            };
            line(format!(
                "{:>3}. {}\n       +{}  total {}  {}{}",
                i + 1,
                one_line(&step.hit.path),
                fmt_size(adds),
                fmt_size(running),
                rebuild,
                shares
            ));
        }
    }
    line(String::new());
    if goal.reached {
        if goal.needed_bytes > 0 {
            line(format!(
                "Expected free after these steps: {} ({} wanted): GOAL REACHED.",
                fmt_size(goal.expected_free_after_bytes),
                fmt_size(goal.free_wanted_bytes)
            ));
        }
    } else {
        line(format!(
            "GOAL OUT OF REACH: free would be about {} after every folder disky may remove, {} short of the {} wanted.",
            fmt_size(goal.expected_free_after_bytes),
            fmt_size(goal.shortfall_bytes),
            fmt_size(goal.free_wanted_bytes)
        ));
        if goal.free_wanted_bytes > goal.volume_total_bytes {
            line("The goal is bigger than the whole volume.".to_string());
        }
    }

    let mut by_reason: BTreeMap<usize, Vec<&PlanLeftOut>> = BTreeMap::new();
    for entry in left_out {
        let rank = LeftOutReason::ALL
            .iter()
            .position(|r| *r == entry.reason)
            .unwrap_or(0);
        by_reason.entry(rank).or_default().push(entry);
    }
    if !by_reason.is_empty() {
        line(String::new());
        line("Left out (they passed every check, but are not steps):".to_string());
        for (rank, entries) in &by_reason {
            let reason = LeftOutReason::ALL[*rank];
            let n = entries.len();
            let what = match reason {
                LeftOutReason::GoalReached => format!(
                    "{n} folder(s) not needed, the goal is reached without them; they would free about {} more",
                    fmt_size(goal.left_out_expected_freed_bytes)
                ),
                LeftOutReason::AddsNothing => {
                    format!("{n} folder(s) that add nothing after the steps")
                }
                LeftOutReason::UnknownSpace => format!(
                    "{n} folder(s) whose space could not be measured: not counted, not steps (they may free more than the plan says)"
                ),
                LeftOutReason::OtherVolume => format!(
                    "{n} folder(s) on another volume: removing them frees nothing on {}",
                    one_line(&goal.volume)
                ),
            };
            line(format!("  {}: {what}", reason.as_str()));
            if matches!(
                reason,
                LeftOutReason::UnknownSpace | LeftOutReason::OtherVolume
            ) {
                for entry in entries.iter().take(3) {
                    line(format!("      {}", one_line(&entry.hit.path)));
                }
                if n > 3 {
                    line(format!("      and {} more (all in the JSON plan)", n - 3));
                }
            }
        }
    }

    if !plan.kept.is_empty() {
        let mut kept_by: BTreeMap<&str, Vec<&crate::plan::PlanKept>> = BTreeMap::new();
        for entry in &plan.kept {
            kept_by
                .entry(entry.kept.reason.as_str())
                .or_default()
                .push(entry);
        }
        line(String::new());
        line(format!(
            "Kept ({} left alone because a check refused them):",
            plan.kept.len()
        ));
        for (reason, entries) in &kept_by {
            line(format!("  {reason}: {}", entries.len()));
            for entry in entries.iter().take(3) {
                line(format!(
                    "      {}: {}",
                    one_line(&entry.kept.path),
                    one_line(&entry.kept.detail)
                ));
            }
            if entries.len() > 3 {
                line(format!(
                    "      and {} more (all in the JSON plan)",
                    entries.len() - 3
                ));
            }
        }
    }
    if let Some(warning) = crate::render::not_inspected_warning(plan.not_inspected) {
        line(String::new());
        line(warning);
    }
    line(String::new());
    line("An estimate, never a promise: APFS and Time Machine snapshots, open files, compression and Linux reflinks (btrfs, xfs) are not seen, so the free space may end up different.".to_string());
    line("Nothing was deleted or moved. A plan is data, not permission: whatever acts on it must check everything again on the disk.".to_string());
    if let Some(file) = written {
        line(format!(
            "The plan was also written to {} (JSON; `disky schema --plan` describes it).",
            one_line(file)
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Folders hold blobs; a blob is freed when every folder holding it goes.
    /// A holder with id 99 is outside the candidates and never goes.
    struct Model {
        /// `folders[i]`: `(blob, size)` it holds.
        folders: Vec<Vec<(u32, u64)>>,
    }

    impl Model {
        fn holders(&self, blob: u32) -> BTreeSet<usize> {
            (0..self.folders.len())
                .filter(|&i| self.folders[i].iter().any(|(b, _)| *b == blob))
                .collect()
        }

        fn candidates<'a>(&self, paths: &'a [&'a str]) -> Vec<Candidate<'a>> {
            (0..self.folders.len())
                .map(|id| Candidate {
                    id,
                    alone: Some(self.freed_together(&[id])),
                    path: paths[id],
                })
                .collect()
        }
    }

    impl Sharing for Model {
        fn units(&self, which: &[usize]) -> Vec<Vec<usize>> {
            let mut groups: Vec<Vec<usize>> = Vec::new();
            for &i in which {
                let blobs: BTreeSet<u32> = self.folders[i].iter().map(|(b, _)| *b).collect();
                let (touching, rest): (Vec<_>, Vec<_>) = groups.into_iter().partition(|g| {
                    g.iter()
                        .any(|&j| self.folders[j].iter().any(|(b, _)| blobs.contains(b)))
                });
                let mut merged = vec![i];
                for g in touching {
                    merged.extend(g);
                }
                merged.sort_by_key(|x| which.iter().position(|w| w == x));
                groups = rest;
                groups.push(merged);
            }
            groups.sort_by_key(|g| which.iter().position(|w| *w == g[0]));
            groups
        }

        fn freed_together(&self, which: &[usize]) -> u64 {
            let set: BTreeSet<usize> = which.iter().copied().collect();
            let mut blobs: BTreeSet<(u32, u64)> = BTreeSet::new();
            for &i in which {
                blobs.extend(self.folders[i].iter().copied());
            }
            blobs
                .into_iter()
                .filter(|(b, _)| self.holders(*b).is_subset(&set))
                .map(|(_, size)| size)
                .sum()
        }
    }

    const PATHS: [&str; 6] = ["/a", "/b", "/c", "/d", "/e", "/f"];

    fn private(sizes: &[u64]) -> Model {
        Model {
            folders: sizes
                .iter()
                .enumerate()
                .map(|(i, size)| vec![(i as u32, *size)])
                .collect(),
        }
    }

    fn picked(selection: &Selection) -> Vec<(usize, u64)> {
        selection.steps.iter().map(|s| (s.id, s.adds)).collect()
    }

    #[test]
    fn it_takes_the_tightest_fit_when_one_folder_is_enough() {
        let model = private(&[50, 30, 20, 10]);
        let selection = select(&model.candidates(&PATHS), 25, &model);
        assert_eq!(
            picked(&selection),
            [(1, 30)],
            "30 is the smallest that is enough"
        );
        assert_eq!(selection.total, 30);
        assert_eq!(selection.not_needed, [0, 2, 3]);
        // Exactly the amount: that folder, not a bigger one.
        let selection = select(&model.candidates(&PATHS), 20, &model);
        assert_eq!(picked(&selection), [(2, 20)]);
    }

    #[test]
    fn it_takes_the_biggest_first_when_no_folder_is_enough() {
        let model = private(&[50, 30, 20, 10]);
        let selection = select(&model.candidates(&PATHS), 60, &model);
        assert_eq!(
            picked(&selection),
            [(0, 50), (3, 10)],
            "biggest, then the tightest fit for the 10 missing"
        );
        assert_eq!(selection.total, 60);
        let selection = select(&model.candidates(&PATHS), 95, &model);
        assert_eq!(picked(&selection), [(0, 50), (1, 30), (2, 20)]);
        assert_eq!(selection.not_needed, [3]);
    }

    #[test]
    fn an_unreachable_goal_takes_everything_that_adds_and_says_what_it_could() {
        let model = private(&[50, 30, 0, 10]);
        let selection = select(&model.candidates(&PATHS), 1000, &model);
        assert_eq!(selection.total, 90);
        assert_eq!(selection.steps.len(), 3);
        assert_eq!(selection.adds_nothing, [2]);
        assert!(selection.not_needed.is_empty());
    }

    #[test]
    fn a_goal_already_met_chooses_nothing() {
        let model = private(&[50, 30]);
        let selection = select(&model.candidates(&PATHS), 0, &model);
        assert!(selection.steps.is_empty());
        assert_eq!(selection.not_needed, [0, 1]);
    }

    #[test]
    fn unknown_space_never_counts_and_is_listed_apart() {
        let model = private(&[50, 30]);
        let mut candidates = model.candidates(&PATHS);
        candidates[0].alone = None;
        let selection = select(&candidates, 40, &model);
        // 50 could not be measured, so only the 30 can count.
        assert_eq!(selection.unknown_space, [0]);
        assert_eq!(picked(&selection), [(1, 30)]);
        assert_eq!(selection.total, 30);
    }

    #[test]
    fn two_folders_holding_a_clone_free_nothing_alone_and_everything_together() {
        // a and b share a 100 blob; c is private 40.
        let model = Model {
            folders: vec![vec![(1, 100)], vec![(1, 100)], vec![(2, 40)]],
        };
        let candidates = model.candidates(&PATHS);
        assert_eq!(candidates[0].alone, Some(0));
        assert_eq!(candidates[1].alone, Some(0));
        // A naive pick by "alone" numbers would take c (40) and stop at 40.
        let selection = select(&candidates, 90, &model);
        assert_eq!(
            picked(&selection),
            [(0, 0), (1, 100)],
            "the first adds 0, the second the whole file"
        );
        assert_eq!(selection.total, 100);
        assert_eq!(selection.not_needed, [2]);
        // Needing little still picks the 40 (the tightest fit).
        let selection = select(&candidates, 30, &model);
        assert_eq!(picked(&selection), [(2, 40)]);
    }

    #[test]
    fn a_group_stops_at_the_folder_that_reaches_the_goal() {
        // a: private 30 + shared 100; b: shared 100; need 20.
        let model = Model {
            folders: vec![vec![(0, 30), (1, 100)], vec![(1, 100)]],
        };
        let selection = select(&model.candidates(&PATHS), 20, &model);
        assert_eq!(picked(&selection), [(0, 30)]);
        assert_eq!(
            selection.not_needed,
            [1],
            "b would add the shared 100 but is not needed"
        );
        // The same group when more is needed takes both.
        let selection = select(&model.candidates(&PATHS), 120, &model);
        assert_eq!(picked(&selection), [(0, 30), (1, 100)]);
    }

    #[test]
    fn a_folder_that_shares_with_one_that_stays_adds_nothing() {
        // The only copy of the blob outside the candidates is never freed.
        let model = Model {
            folders: vec![vec![(1, 100)], vec![(2, 10)]],
        };
        let mut candidates = model.candidates(&PATHS);
        // Pretend folder 0's blob is also held by something that stays.
        struct Outside<'a>(&'a Model);
        impl Sharing for Outside<'_> {
            fn units(&self, which: &[usize]) -> Vec<Vec<usize>> {
                self.0.units(which)
            }
            fn freed_together(&self, which: &[usize]) -> u64 {
                which.iter().filter(|&&i| i == 1).map(|_| 10).sum()
            }
        }
        candidates[0].alone = Some(0);
        let selection = select(&candidates, 50, &Outside(&model));
        assert_eq!(picked(&selection), [(1, 10)]);
        assert_eq!(selection.adds_nothing, [0]);
    }

    #[test]
    fn the_same_input_gives_the_same_steps_whatever_the_order() {
        let model = private(&[30, 30, 30]);
        let a = select(&model.candidates(&PATHS), 50, &model);
        let mut reversed = model.candidates(&PATHS);
        reversed.reverse();
        let b = select(&reversed, 50, &model);
        assert_eq!(picked(&a), picked(&b));
        assert_eq!(picked(&a).len(), 2);
    }

    fn empty_goal_plan() -> Plan {
        Plan::build_goal(GoalPlanParts {
            created_at: "2026-12-23T12:00:00Z".parse().unwrap(),
            source: PlanSource::Walk {
                root: "/home/me".to_string(),
                targets: vec!["node_modules".to_string()],
                entries_seen: 3,
            },
            exclusions: vec![],
            hits: &[],
            adds: &[],
            left_out: vec![],
            kept: &[],
            not_inspected: Default::default(),
            free_wanted_bytes: 100,
            volume: "/home/me".to_string(),
            volume_total_bytes: 1000,
            free_now_bytes: 900,
            left_out_expected_freed_bytes: 0,
        })
        .unwrap()
    }

    #[test]
    fn a_full_volume_writes_nothing_and_the_error_says_how_much_is_needed() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("plan.json");
        let plan = empty_goal_plan();
        let size = plan.to_json_pretty().len() as u64;
        let err = write_out_with(file.to_str().unwrap(), &plan, &|_| Some(size - 1)).unwrap_err();
        assert_eq!(err.code, crate::exit::ExitCode::Io);
        assert!(
            err.detail.contains(&format!("needs {size} bytes")) && err.detail.contains("1 more"),
            "{}",
            err.detail
        );
        assert!(!file.exists(), "no half plan");
        // Exactly enough is enough; it is then there and whole.
        write_out_with(file.to_str().unwrap(), &plan, &|_| Some(size)).unwrap();
        assert_eq!(Plan::parse(&std::fs::read(&file).unwrap()).unwrap(), plan);
        // Never over a file.
        let err = write_out_with(file.to_str().unwrap(), &plan, &|_| Some(size)).unwrap_err();
        assert!(err.detail.contains("never replaces"), "{}", err.detail);
        assert!(!err.retryable);
    }
}
