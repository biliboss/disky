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
//! 4. **Nothing in the plan is more than needed.** The rule above can take a
//!    folder that a later one made useless (a folder of 12 KiB that was part of
//!    a unit whose big step came after it). So the steps are looked at once
//!    more, in a fixed order: the folder that frees the LEAST alone first (ties
//!    by path), and each is dropped when what the rest frees together, counted
//!    again with the shared files in mind and not by subtracting, still reaches
//!    the goal. A goal that cannot be reached keeps its total: only a step that
//!    adds nothing to it goes. What is dropped is left out (`goal_reached`, or
//!    `adds_nothing` when the goal is out of reach); what stays is a set where
//!    taking any one folder away loses the goal (or, out of reach, space), so
//!    only the last step reaches the goal and every step that adds 0 is needed
//!    by a later one. One pass is enough: removing a folder never frees less, so
//!    a folder that was needed in a bigger set is needed in a smaller one.
//!
//! This is a greedy rule, not an optimal one (it does not look for the cheapest
//! subset). It is what a person can check by reading the plan. It is linear in
//! the files of the folders: a set of thousands of folders that share files
//! (virtual environments hard-linked to one cache) is counted by adding and
//! taking out one folder at a time ([`Removing`]), never by counting the set
//! again.

use crate::cleanup::{checked_path, Listing};
use crate::disk_use::Measured;
use crate::exit::DiskyError;
use crate::guard::{fmt_size, Space};
use crate::keep::{self, Kept};
use crate::plan::{
    names_are_not_text, GoalPlanParts, LeftOutReason, MadeOn, Plan, PlanError, PlanLeftOut,
    PlanSource, NOT_TEXT_DETAIL,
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
    /// A set of folders to add to and take out of one at a time.
    fn removal(&self) -> Box<dyn Removing + '_>;
}

/// A set of folders and what they free together, changed one folder at a time.
pub trait Removing {
    fn add(&mut self, id: usize);
    fn remove(&mut self, id: usize);
    fn freed(&self) -> u64;
}

impl Removing for crate::disk_use::Removal<'_> {
    fn add(&mut self, id: usize) {
        crate::disk_use::Removal::add(self, id)
    }

    fn remove(&mut self, id: usize) {
        crate::disk_use::Removal::remove(self, id)
    }

    fn freed(&self) -> u64 {
        crate::disk_use::Removal::freed(self)
    }
}

impl Sharing for Measured {
    fn units(&self, which: &[usize]) -> Vec<Vec<usize>> {
        self.sharing_groups(which)
    }

    fn freed_together(&self, which: &[usize]) -> u64 {
        let mut removal = Measured::removal(self);
        for &id in which {
            removal.add(id);
        }
        removal.freed()
    }

    fn removal(&self) -> Box<dyn Removing + '_> {
        Box::new(Measured::removal(self))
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
    prune(&mut selection, need, &by_id, sharing);
    selection
}

/// Drop the steps nothing needs (module docs, rule 4).
fn prune(
    selection: &mut Selection,
    need: u64,
    by_id: &HashMap<usize, Candidate<'_>>,
    sharing: &dyn Sharing,
) {
    if selection.steps.is_empty() {
        return;
    }
    let reached = selection.total >= need;
    // What the rest must still free: the goal, or, out of reach, all it frees.
    let target = if reached { need } else { selection.total };
    let mut removal = sharing.removal();
    for step in &selection.steps {
        removal.add(step.id);
    }
    let mut order: Vec<usize> = selection.steps.iter().map(|s| s.id).collect();
    order.sort_by(|a, b| {
        by_id[a]
            .alone
            .cmp(&by_id[b].alone)
            .then_with(|| by_id[a].path.cmp(by_id[b].path))
    });
    let mut dropped: Vec<usize> = Vec::new();
    for id in order {
        removal.remove(id);
        if removal.freed() >= target {
            dropped.push(id);
        } else {
            removal.add(id);
        }
    }
    if dropped.is_empty() {
        return;
    }
    let gone: std::collections::HashSet<usize> = dropped.iter().copied().collect();
    selection.steps.retain(|s| !gone.contains(&s.id));
    let mut removal = sharing.removal();
    let mut before = 0;
    for step in &mut selection.steps {
        removal.add(step.id);
        step.adds = removal.freed() - before;
        before = removal.freed();
    }
    selection.total = before;
    if reached {
        selection.not_needed.extend(dropped);
    } else {
        selection.adds_nothing.extend(dropped);
    }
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
    let mut removal = sharing.removal();
    for (n, id) in ids.iter().enumerate() {
        removal.add(*id);
        let together = removal.freed();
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
    make_plan_for(run, MadeOn::here())
}

/// [`make_plan`] for the machine and home `made_on` says.
pub fn make_plan_for(run: GoalRun, made_on: MadeOn) -> Result<Plan, DiskyError> {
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

    Plan::build_goal_for(
        GoalPlanParts {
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
        },
        made_on,
    )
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
pub(crate) fn one_line(text: &str) -> String {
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

pub(crate) fn ago(from: DateTime<Utc>, now: DateTime<Utc>) -> String {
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
    match &plan.source {
        PlanSource::Walk {
            unreadable_folders,
            unreadable_examples,
            ..
        } if *unreadable_folders > 0 => {
            line(format!(
                "WARNING: {unreadable_folders} folder(s) could not be read (permission denied or an I/O error), so what is inside them was not seen: candidates there are missing, and more space may be there than this plan counts (on macOS, a terminal without Full Disk Access cannot read many folders)."
            ));
            for example in unreadable_examples {
                line(format!("      {}", one_line(example)));
            }
            if *unreadable_folders > unreadable_examples.len() as u64 {
                line(format!(
                    "      and {} more (the first {} are in the JSON plan)",
                    *unreadable_folders - unreadable_examples.len() as u64,
                    unreadable_examples.len()
                ));
            }
        }
        PlanSource::Snapshot { .. } => line(
            "Note: a snapshot does not record the folders the scan could not read, so candidates there are not in it and more space may be there than this plan counts.".to_string(),
        ),
        _ => {}
    }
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
            // Said only when it is true: the folder frees nothing alone, adds
            // nothing here, and a later step adds the data they share (the plan
            // never keeps a step that nothing later needs).
            let needed_later = plan.steps[i + 1..]
                .iter()
                .any(|later| later.adds_expected_freed_bytes.unwrap_or(0) > 0);
            let shares = if adds == 0 && step.hit.expected_freed_bytes == Some(0) && needed_later {
                "  (frees nothing alone: it shares data with the next steps)"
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
            "GOAL OUT OF REACH: free would be about {} after every folder it found that disky may remove, {} short of the {} wanted.",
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

        fn removal(&self) -> Box<dyn Removing + '_> {
            Box::new(ModelRemoval {
                model: self,
                set: BTreeSet::new(),
            })
        }
    }

    /// The slow way: count the whole set again after every change.
    struct ModelRemoval<'a> {
        model: &'a Model,
        set: BTreeSet<usize>,
    }

    impl Removing for ModelRemoval<'_> {
        fn add(&mut self, id: usize) {
            self.set.insert(id);
        }

        fn remove(&mut self, id: usize) {
            self.set.remove(&id);
        }

        fn freed(&self) -> u64 {
            let which: Vec<usize> = self.set.iter().copied().collect();
            self.model.freed_together(&which)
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
            fn removal(&self) -> Box<dyn Removing + '_> {
                struct Sum(BTreeSet<usize>);
                impl Removing for Sum {
                    fn add(&mut self, id: usize) {
                        self.0.insert(id);
                    }
                    fn remove(&mut self, id: usize) {
                        self.0.remove(&id);
                    }
                    fn freed(&self) -> u64 {
                        self.0.iter().filter(|&&i| i == 1).map(|_| 10).sum()
                    }
                }
                Box::new(Sum(BTreeSet::new()))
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

    /// The case that showed the rule took too much: folders `b` (2 MB of its
    /// own), `m` (12 KiB of its own, one file shared with `b` and one with `p`),
    /// and `p` and `q`, both links of one 4 MB file. The first rule took all four
    /// (6 MB) to reach 3 MB; `p` and `q` alone give 4 MB.
    #[test]
    fn a_folder_that_a_later_one_made_useless_is_not_a_step() {
        let model = Model {
            folders: vec![
                vec![(1, 2_000_000), (7, 50)],              // b
                vec![(2, 12_288), (7, 50), (8, 10)],        // m
                vec![(3, 12_288), (8, 10), (4, 4_000_000)], // p
                vec![(4, 4_000_000), (5, 12_288)],          // q
            ],
        };
        let paths = ["/b", "/m", "/p", "/q"];
        let candidates = model.candidates(&paths);
        let selection = select(&candidates, 3_000_000, &model);
        let ids: Vec<usize> = selection.steps.iter().map(|s| s.id).collect();
        assert_eq!(
            ids,
            [2, 3],
            "p and q reach the goal; b and m are not needed"
        );
        assert_eq!(selection.total, 4_000_000 + 12_288 * 2);
        let mut not_needed = selection.not_needed.clone();
        not_needed.sort();
        assert_eq!(not_needed, [0, 1]);
        // Needing more takes b and the rest too.
        let selection = select(&candidates, 6_000_000, &model);
        assert_eq!(selection.steps.len(), 3, "{:?}", picked(&selection));
    }

    /// What no choice may break, on random folders with shared data.
    #[test]
    fn no_step_is_more_than_needed_on_random_folders_with_shared_data() {
        struct Lcg(u64);
        impl Lcg {
            fn next(&mut self, below: u64) -> u64 {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (self.0 >> 33) % below
            }
        }
        let names: Vec<String> = (0..9).map(|i| format!("/f{i}")).collect();
        let (mut reached_cases, mut out_of_reach_cases, mut pruned_cases) = (0, 0, 0);
        for seed in 0..3000u64 {
            let mut rng = Lcg(seed + 7);
            let n = 1 + rng.next(8) as usize;
            let blobs = 1 + rng.next(7) as u32;
            let sizes: Vec<u64> = (0..blobs).map(|_| 1 + rng.next(100)).collect();
            let folders: Vec<Vec<(u32, u64)>> = (0..n)
                .map(|_| {
                    let mut held: Vec<(u32, u64)> = Vec::new();
                    for b in 0..blobs {
                        if rng.next(3) == 0 {
                            held.push((b, sizes[b as usize]));
                        }
                    }
                    held
                })
                .collect();
            let model = Model { folders };
            let paths: Vec<&str> = names.iter().map(String::as_str).collect();
            let candidates = model.candidates(&paths[..n]);
            let everything: Vec<usize> = (0..n).collect();
            let possible = model.freed_together(&everything);
            let need = rng.next(possible + 60);
            let selection = select(&candidates, need, &model);
            let step_ids: Vec<usize> = selection.steps.iter().map(|s| s.id).collect();
            let context = format!("seed {seed} folders {:?} need {need}", model.folders);

            // Everything is somewhere, once.
            let mut all: Vec<usize> = step_ids.clone();
            all.extend(&selection.not_needed);
            all.extend(&selection.adds_nothing);
            all.extend(&selection.unknown_space);
            all.sort();
            assert_eq!(all, everything, "{context}");

            // The numbers add up in the order given.
            let mut running = 0;
            for (k, step) in selection.steps.iter().enumerate() {
                let now = model.freed_together(&step_ids[..=k]);
                assert_eq!(step.adds, now - running, "{context}");
                running = now;
            }
            assert_eq!(selection.total, running, "{context}");

            if need == 0 {
                assert!(selection.steps.is_empty(), "{context}");
                continue;
            }
            if selection.total >= need {
                reached_cases += 1;
                if !selection.not_needed.is_empty() {
                    pruned_cases += 1;
                }
                // Taking away any one step, the goal is lost.
                for (k, _) in step_ids.iter().enumerate() {
                    let mut rest = step_ids.clone();
                    rest.remove(k);
                    assert!(
                        model.freed_together(&rest) < need,
                        "step {k} is not needed: {context} steps {step_ids:?}"
                    );
                }
                // Only the last one reaches it, and it adds something.
                for end in 1..step_ids.len() {
                    assert!(model.freed_together(&step_ids[..end]) < need, "{context}");
                }
                assert!(selection.steps.last().unwrap().adds > 0, "{context}");
            } else {
                out_of_reach_cases += 1;
                // It frees all that can be freed, and no step could go without
                // lowering it.
                assert_eq!(selection.total, possible, "{context}");
                for (k, _) in step_ids.iter().enumerate() {
                    let mut rest = step_ids.clone();
                    rest.remove(k);
                    assert!(
                        model.freed_together(&rest) < selection.total,
                        "step {k} adds nothing: {context} steps {step_ids:?}"
                    );
                }
            }
            // A step that adds 0 is needed by a later one.
            for (k, step) in selection.steps.iter().enumerate() {
                if step.adds == 0 {
                    assert!(
                        selection.steps[k + 1..].iter().any(|later| later.adds > 0),
                        "{context}"
                    );
                }
            }
        }
        // The cases are not all one kind.
        assert!(reached_cases > 500, "{reached_cases}");
        assert!(out_of_reach_cases > 100, "{out_of_reach_cases}");
        assert!(pruned_cases > 50, "{pruned_cases}");
    }

    /// Thousands of folders in one unit (virtual environments hard-linked to one
    /// cache file): choosing must not count the whole unit again for every step.
    #[cfg(unix)]
    #[test]
    fn two_thousand_folders_sharing_one_file_are_chosen_in_a_blink() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let cache = root.join("cache-file");
        std::fs::write(&cache, vec![1u8; 1 << 20]).unwrap();
        let folders: Vec<PathBuf> = (0..2000)
            .map(|i| {
                let folder = root.join(format!("venv{i:04}"));
                std::fs::create_dir(&folder).unwrap();
                std::fs::write(folder.join("own"), vec![2u8; 4096]).unwrap();
                std::fs::hard_link(&cache, folder.join("shared")).unwrap();
                folder
            })
            .collect();
        // The cache file's own name goes: its 2000 links are all in the folders.
        std::fs::remove_file(&cache).unwrap();
        let measured =
            crate::disk_use::measure(&folders.iter().map(PathBuf::as_path).collect::<Vec<_>>());
        let paths: Vec<String> = folders
            .iter()
            .map(|f| f.to_str().unwrap().to_string())
            .collect();
        let candidates: Vec<Candidate<'_>> = (0..folders.len())
            .map(|id| Candidate {
                id,
                alone: measured.alone(id).unwrap().freed,
                path: &paths[id],
            })
            .collect();
        let everything: Vec<usize> = (0..folders.len()).collect();
        let all = measured.freed_at_least(&everything);
        assert!(
            all >= 2000 * 4096 + (1 << 20),
            "{all}: the cache file counts when all go"
        );
        for need in [100_000u64, 4096 * 1000, all - 1, all] {
            let started = std::time::Instant::now();
            let selection = select(&candidates, need, &measured);
            let took = started.elapsed();
            eprintln!(
                "need {need}: {} steps, total {}, {took:?}",
                selection.steps.len(),
                selection.total
            );
            assert!(selection.total >= need, "{need}");
            assert!(
                took < std::time::Duration::from_secs(5),
                "{took:?} for {need}"
            );
            let ids: Vec<usize> = selection.steps.iter().map(|s| s.id).collect();
            if need == all {
                // Only everything frees the shared file: every folder is needed.
                assert_eq!(ids.len(), 2000);
            }
            assert!(measured.freed_at_least(&ids) >= need);
        }
    }

    fn rebuilt_hit(path: &str, alone: u64) -> crate::cleanup::CleanupHit {
        crate::cleanup::CleanupHit {
            category: "node_modules".to_string(),
            path: path.to_string(),
            bytes: 10_000,
            files: 1,
            expected_freed_bytes: Some(alone),
            link: None,
            real_path: None,
            rebuild: Some(crate::rebuild::Rebuild {
                label: crate::rebuild::Label::Rebuilt,
                rebuild_command: "npm ci".to_string(),
                evidence: "package-lock.json beside it".to_string(),
            }),
        }
    }

    /// The note "frees nothing alone: it shares data with the next steps" is
    /// printed for a step that frees nothing alone, adds nothing here, and has
    /// a later step that adds: never for any other.
    #[test]
    fn the_note_about_shared_data_is_printed_only_when_it_is_true() {
        let plan = Plan::build_goal(GoalPlanParts {
            created_at: "2026-12-23T12:00:00Z".parse().unwrap(),
            source: PlanSource::Walk {
                root: "/home/me".to_string(),
                targets: vec!["node_modules".to_string()],
                entries_seen: 3,
                unreadable_folders: 0,
                unreadable_examples: vec![],
            },
            exclusions: vec![],
            hits: &[
                rebuilt_hit("/home/me/first/node_modules", 0),
                rebuilt_hit("/home/me/second/node_modules", 40),
                rebuilt_hit("/home/me/third/node_modules", 10),
            ],
            adds: &[0, 40, 160],
            left_out: vec![],
            kept: &[],
            not_inspected: Default::default(),
            free_wanted_bytes: 300,
            volume: "/home/me".to_string(),
            volume_total_bytes: 1000,
            free_now_bytes: 100,
            left_out_expected_freed_bytes: 0,
        })
        .unwrap();
        let shown = text(&plan, "2026-12-23T12:00:00Z".parse().unwrap(), None);
        let lines: Vec<&str> = shown.lines().collect();
        let noted: Vec<&&str> = lines
            .iter()
            .filter(|l| l.contains("frees nothing alone"))
            .collect();
        assert_eq!(noted.len(), 1, "{shown}");
        let at = lines
            .iter()
            .position(|l| l.contains("frees nothing alone"))
            .unwrap();
        assert!(
            lines[at - 1].contains("first") && lines[at].contains("+0 B"),
            "{shown}"
        );
    }

    fn empty_goal_plan() -> Plan {
        Plan::build_goal(GoalPlanParts {
            created_at: "2026-12-23T12:00:00Z".parse().unwrap(),
            source: PlanSource::Walk {
                root: "/home/me".to_string(),
                targets: vec!["node_modules".to_string()],
                entries_seen: 3,
                unreadable_folders: 0,
                unreadable_examples: vec![],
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
