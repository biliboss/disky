//! `disky cleanup --path` — the cleanup checks for folders the caller names,
//! with no snapshot. The starter hooks of `disky guard` use it: a hook picks
//! candidates its own way (a project idle for 14 days) and asks disky whether
//! each one may go, so the guard cannot delete what `disky cleanup` would keep.
//!
//! Every path goes through the checks of a snapshot run, in the same order:
//! links ([`keep::check`]), `.diskyignore` and `--exclude`, whether a tool
//! puts the folder back ([`crate::rebuild`], or [`ToolCache`]), git, and the
//! processes (read once for the listing). With `--apply` each path is checked
//! again right before it is removed (`cleanup::check_before_delete`, the same
//! function `disky cleanup --apply` calls). `.diskyignore` is read from each
//! path's folder up to `$HOME`, plus `$HOME/.diskyignore`.
//!
//! A snapshot run sizes a folder from the snapshot. Here the folder is
//! measured on disk (see [`crate::disk_use`]): `bytes` is the blocks it takes,
//! `expected_freed_bytes` what removing it is expected to free (a clone shared
//! with a file that stays frees nothing). It is measured again right before the
//! folder is removed, so the number a hook prints is what was freed.

use crate::cleanup::{
    check_before_delete_measuring, check_rules_and_label, checked_path, git_findings, measure_hits,
    sort_hits_with_positions, unfinished_work_many, ApplyMode, CleanupHit, Expected, FreshCheck,
    Listing, ListingMeasure, NotInspectedCount, Origin, TARGETS,
};
use crate::disk_use::{self, FolderUse};
use crate::git_check::GitCheck;
use crate::ignore::Exclusions;
use crate::in_use::{ProcessSnapshot, SnapshotError, Usage};
use crate::keep::{self, Checked, KeepReason, Kept};
use crate::rebuild::{Label, Rebuild, Verdict};
use serde::Serialize;
use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};

/// The whole cache of a tool that fills it again by itself. These folders have
/// no lockfile beside them for [`crate::rebuild`] to find, so the caller names
/// the tool and [`ToolCache::judge`] decides what that is worth. Every other
/// check still applies.
///
/// Two kinds, because the evidence differs:
/// - **bun and sccache** are removed by disky, so only the tool's exact default
///   cache folder under `$HOME` is accepted (see [`ToolCache::default_folders`]).
///   Nothing else is: not a folder with the tool's name in its path, not a
///   parent of the cache, not `$HOME`.
/// - **uv and pnpm** remove their own cache (`uv cache prune`, `pnpm store
///   prune`: the tool knows what is unused, and uv's documentation says it is
///   "never safe to modify the cache directly"). disky never removes these
///   folders: `--apply` with them is a usage error, and without it disky only
///   runs the checks and measures the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCache {
    Uv,
    Pnpm,
    Sccache,
    Bun,
}

impl ToolCache {
    pub fn name(self) -> &'static str {
        match self {
            ToolCache::Uv => "uv",
            ToolCache::Pnpm => "pnpm",
            ToolCache::Sccache => "sccache",
            ToolCache::Bun => "bun",
        }
    }

    /// uv and pnpm prune their own cache; disky only checks and measures it.
    pub fn removed_by_the_tool(self) -> bool {
        matches!(self, ToolCache::Uv | ToolCache::Pnpm)
    }

    /// Text for people, never run by disky.
    fn command(self) -> &'static str {
        match self {
            ToolCache::Uv => "uv cache prune",
            ToolCache::Pnpm => "pnpm store prune",
            ToolCache::Sccache => "cargo build",
            ToolCache::Bun => "bun install",
        }
    }

    /// The default cache folder of the tool, relative to `$HOME`, as its
    /// documentation gives it (bun: bun.com/docs/pm/global-cache; sccache:
    /// docs/Local.md, "`~/.cache/sccache` on Linux ... `~/Library/Caches/
    /// Mozilla.sccache` on MacOS"). A folder the tool is told to use through
    /// `BUN_INSTALL_CACHE_DIR` or `SCCACHE_DIR` is not one of these.
    fn default_folders(self) -> &'static [&'static str] {
        match self {
            ToolCache::Bun => &[".bun/install/cache"],
            ToolCache::Sccache => &[".cache/sccache", "Library/Caches/Mozilla.sccache"],
            ToolCache::Uv | ToolCache::Pnpm => &[],
        }
    }

    /// Is this the folder the caller says it is? `checked` is the real folder
    /// (the listed path, or where a same-volume link leads). `$HOME` is read
    /// from the environment.
    pub fn judge(self, listed: &str, checked: &Path) -> Verdict {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        self.judge_in(home.as_deref(), listed, checked)
    }

    /// [`ToolCache::judge`] with `$HOME` given.
    pub fn judge_in(self, home: Option<&Path>, listed: &str, checked: &Path) -> Verdict {
        let evidence = if self.removed_by_the_tool() {
            Ok(format!(
                "no evidence: the caller named this folder as {0}'s cache (the folder `{0}` reports). disky does not check that it is, and never removes it: {0} does, with `{1}`",
                self.name(),
                self.command()
            ))
        } else {
            self.exact_default_folder(home, checked)
        };
        match evidence {
            Ok(evidence) => Verdict::Rebuilt(Rebuild {
                label: Label::Rebuilt,
                rebuild_command: self.command().to_string(),
                evidence,
            }),
            Err(why) => {
                let mut kept = Kept::new(
                    listed,
                    KeepReason::UnknownOrigin,
                    format!("{listed} is not {}'s cache folder: {why}", self.name()),
                );
                kept.label = Some(Label::Unknown);
                Verdict::Keep(kept)
            }
        }
    }

    /// `Ok(evidence)` when the real folder IS one of the tool's default cache
    /// folders under the real `$HOME`, the comparison made on canonical paths:
    /// a link at the default place that leads somewhere else is not the cache,
    /// and neither is a parent of it or `$HOME`.
    fn exact_default_folder(self, home: Option<&Path>, checked: &Path) -> Result<String, String> {
        let defaults = self.default_folders();
        let shown = defaults
            .iter()
            .map(|d| format!("$HOME/{d}"))
            .collect::<Vec<_>>()
            .join(" or ");
        let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) else {
            return Err(format!(
                "HOME is not set, so {shown} cannot be told apart from any other folder"
            ));
        };
        let real_home = std::fs::canonicalize(home)
            .map_err(|e| format!("cannot resolve HOME {}: {e}", home.display()))?;
        let real = std::fs::canonicalize(checked)
            .map_err(|e| format!("cannot resolve {}: {e}", checked.display()))?;
        match defaults.iter().find(|d| real == real_home.join(d)) {
            Some(d) => Ok(format!(
                "it is exactly {}'s default cache folder, $HOME/{d} (the tool's documentation); no file inside identifies it",
                self.name()
            )),
            None => Err(format!(
                "disky only accepts the default folder of {}, {shown}, and the real folder is {}",
                self.name(),
                real.display()
            )),
        }
    }
}

/// The category a path is listed under: the cleanup target its name belongs to
/// (`node_modules`, `venv`, …), the tool for a tool cache, else its own name.
fn category_of(path: &Path, origin: Origin) -> String {
    if let Origin::ToolCache(tool) = origin {
        return tool.name().to_string();
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    TARGETS
        .iter()
        .find(|(_, names)| names.contains(&name.as_str()))
        .map(|(category, _)| (*category).to_string())
        .unwrap_or(name)
}

// `Kept` is the whole answer and is returned at most once per path: boxing it
// would only add noise.
#[allow(clippy::result_large_err)]
fn measured(path: &str, usage: io::Result<FolderUse>) -> Result<FolderUse, Kept> {
    usage.map_err(|e| {
        Kept::unresolvable(
            path,
            format!("cannot measure {path} to tell what removing it frees: {e}"),
        )
    })
}

/// One folder of a level: a candidate that passed, or why it was kept, and
/// whether its inside is worth searching (the reason is about the folder itself,
/// not about where it is).
type LevelVerdict = Result<CleanupHit, (Kept, bool)>;

/// Every check of [`check_before_delete`] on all of `level`, in the same order,
/// each check over the folders that passed the one before: the links, then the
/// ignore files and the label (a few `stat` calls each), then git for the
/// whole level at once, then what git neither tracks nor ignores for the
/// `build` and `dist` among them, then the processes. The answers come in the
/// order of `level`.
// `Kept` is the whole answer, returned once per folder: boxing it adds noise.
#[allow(clippy::result_large_err)]
fn check_level(
    level: &[String],
    origin: Origin,
    rules: &Exclusions,
    usage: &dyn Fn(&Path) -> Usage,
    git: &GitCheck,
) -> Vec<LevelVerdict> {
    let mut verdicts: Vec<Option<LevelVerdict>> = (0..level.len()).map(|_| None).collect();
    // Passed so far: (position in `level`, the folder).
    let mut alive: Vec<(usize, CleanupHit)> = Vec::new();
    for (i, path) in level.iter().enumerate() {
        let mut hit = CleanupHit {
            category: category_of(Path::new(path), origin),
            path: path.clone(),
            bytes: 0,
            files: 0,
            expected_freed_bytes: None,
            link: None,
            real_path: None,
            rebuild: None,
        };
        match keep::check(path) {
            Checked::Clear { via } => {
                if let Some(via) = via {
                    hit.link = Some(via.link);
                    hit.real_path = Some(via.real_path);
                }
            }
            Checked::Keep(kept) => {
                verdicts[i] = Some(Err((kept, false)));
                continue;
            }
        }
        match check_rules_and_label(&hit, origin, rules) {
            Ok(rebuilt) => {
                hit.rebuild = rebuilt;
                alive.push((i, hit));
            }
            Err(kept) => {
                let search = !kept.reason.holds_for_everything_inside();
                verdicts[i] = Some(Err((kept, search)));
            }
        }
    }
    let keep_for = |verdicts: &mut Vec<Option<LevelVerdict>>, i: usize, kept: Kept| {
        let search = !kept.reason.holds_for_everything_inside();
        verdicts[i] = Some(Err((kept, search)));
    };
    let findings = git_findings(
        origin,
        git,
        &alive
            .iter()
            .map(|(_, hit)| PathBuf::from(checked_path(hit)))
            .collect::<Vec<_>>(),
    );
    let mut after_git: Vec<(usize, CleanupHit)> = Vec::new();
    for ((i, hit), finding) in alive.into_iter().zip(findings) {
        match keep::from_git(&hit.path, finding) {
            Some(kept) => keep_for(&mut verdicts, i, kept),
            None => after_git.push((i, hit)),
        }
    }
    let unfinished =
        unfinished_work_many(&after_git.iter().map(|(_, h)| h).collect::<Vec<_>>(), git);
    for ((i, hit), kept) in after_git.into_iter().zip(unfinished) {
        match kept {
            Some(kept) => keep_for(&mut verdicts, i, kept),
            None => match keep::from_usage(&hit.path, usage(Path::new(checked_path(&hit)))) {
                Some(kept) => keep_for(&mut verdicts, i, kept),
                None => verdicts[i] = Some(Ok(hit)),
            },
        }
    }
    verdicts
        .into_iter()
        .map(|v| v.expect("every folder got a verdict"))
        .collect()
}

/// Run the checks on every path, nothing removed. A path that passes is a
/// candidate (`hits`, biggest first, with the bytes it frees); one that does
/// not is in `kept` with the reason. The process table is read once, only if a
/// path got that far.
pub fn list_paths(
    paths: &[String],
    origin: Origin,
    rules: &Exclusions,
    take_snapshot: &dyn Fn() -> Result<ProcessSnapshot, SnapshotError>,
    git: &GitCheck,
) -> Listing {
    list_paths_searching(paths, origin, rules, take_snapshot, git, &|_| Vec::new())
}

/// [`list_paths`], and a path that is kept for a reason about the folder itself
/// ([`KeepReason::holds_for_everything_inside`] is false) is searched: what
/// `search_inside` returns for it (candidates strictly inside, which the caller
/// found by name) goes through the same checks, and so on until nothing new
/// comes up. A folder that is kept because of where it is (a link) is not.
pub fn list_paths_searching(
    paths: &[String],
    origin: Origin,
    rules: &Exclusions,
    take_snapshot: &dyn Fn() -> Result<ProcessSnapshot, SnapshotError>,
    git: &GitCheck,
    search_inside: &dyn Fn(&str) -> Vec<String>,
) -> Listing {
    let mut listing = Listing {
        hits: Vec::new(),
        kept: Vec::new(),
        not_inspected: NotInspectedCount::default(),
        expected: Expected::default(),
        measure: None,
    };
    let taken: RefCell<Option<Result<ProcessSnapshot, SnapshotError>>> = RefCell::new(None);
    let usage = |dir: &Path| -> Usage {
        let mut taken = taken.borrow_mut();
        match taken.get_or_insert_with(take_snapshot) {
            Ok(snapshot) => snapshot.check(dir),
            Err(e) => Usage::Unknown(e.reason.clone()),
        }
    };
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut level: Vec<String> = Vec::new();
    for path in paths {
        if seen.insert(path.clone()) {
            level.push(path.clone());
        }
    }
    let mut candidates: Vec<CleanupHit> = Vec::new();
    // Level by level: the paths named, then what searching the kept ones found,
    // then what searching THOSE found. Each level is checked as a whole, so git
    // is asked about a repository's folders in a few calls (as a snapshot
    // listing does) and not once per folder, while every folder still gets the
    // same checks in the same order, and the first that keeps it ends it.
    while !level.is_empty() {
        let verdicts = check_level(&level, origin, rules, &usage, git);
        let mut next: Vec<String> = Vec::new();
        for (path, verdict) in level.iter().zip(verdicts) {
            match verdict {
                Ok(hit) => candidates.push(hit),
                Err((kept, search)) => {
                    if search {
                        for found in search_inside(path) {
                            if seen.insert(found.clone()) {
                                next.push(found);
                            }
                        }
                    }
                    listing.kept.push(kept);
                }
            }
        }
        level = next;
    }
    // Measured once, as one set, after the checks: a folder that was kept is
    // never measured, and a clone or hard link shared by two candidates is
    // seen as shared.
    let measure = measure_hits(&candidates);
    let mut position = Vec::new();
    for (i, mut hit) in candidates.into_iter().enumerate() {
        match measured(&hit.path, measure.alone(i)) {
            Ok(u) => {
                hit.bytes = u.allocated;
                hit.files = u.files;
                hit.expected_freed_bytes = u.freed;
                listing.hits.push(hit);
                position.push(i);
            }
            Err(kept) => listing.kept.push(kept),
        }
    }
    listing.expected = Expected::together(&listing.hits, &measure, &position);
    if let Some(Ok(snapshot)) = taken.borrow().as_ref() {
        listing.not_inspected = NotInspectedCount::of(snapshot);
    }
    let (hits, position) = sort_hits_with_positions(std::mem::take(&mut listing.hits), position);
    listing.hits = hits;
    listing.measure = Some(ListingMeasure {
        measured: std::sync::Arc::new(measure),
        position,
    });
    listing
}

/// A removal that failed, part-way or at the start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoveFailure {
    pub path: String,
    pub error: String,
    /// What was removed before it stopped, in disk blocks (like `bytes`).
    pub bytes_removed: u64,
    /// What that freed, as measured before and after (like
    /// `expected_freed_bytes`); `None` when either could not be measured.
    pub expected_freed_bytes: Option<u64>,
}

/// What [`apply_paths`] did.
#[derive(Debug, Clone, Default)]
pub struct PathsApplied {
    /// Paths removed, with `bytes` and `files` as measured right before the
    /// removal.
    pub removed: Vec<CleanupHit>,
    /// Listed paths that failed a check right before the removal.
    pub kept: Vec<Kept>,
    pub failed: Vec<RemoveFailure>,
}

/// The last word before a folder is removed: asked once, after every check
/// passed and the folder was measured, so it sees the folder as it is now.
#[derive(Debug)]
pub enum Gate {
    /// Remove it.
    Remove,
    /// Leave it alone, for this reason (reported as kept).
    Hold(Kept),
    /// Leave it alone for a reason that is not one of cleanup's (`reason` is a
    /// machine word of the caller, `detail` a sentence).
    Skip {
        reason: &'static str,
        detail: String,
    },
    /// Stop everything: nothing more may be removed (the caller could not
    /// record what it is about to do).
    Abort(String),
    /// A dry run: all the checks ran, the folder stays and is reported as one
    /// that would go.
    Stay,
}

/// What happened to one folder in [`apply_one`].
#[derive(Debug)]
pub enum StepEnd {
    /// Removed (or moved to the Trash: `trashed_to`). `done` carries `bytes`,
    /// `files` and `expected_freed_bytes` as measured right before.
    Removed {
        done: CleanupHit,
        trashed_to: Option<String>,
    },
    /// Dry run ([`Gate::Stay`]): would be removed; measured as `done` above.
    WouldRemove(CleanupHit),
    /// A check kept it, or the gate held it.
    Kept(Kept),
    /// The gate skipped it ([`Gate::Skip`]); nothing was removed.
    Skipped {
        reason: &'static str,
        detail: String,
    },
    /// The removal failed, part-way or at the start.
    Failed(RemoveFailure),
    /// Not there any more when the removal came.
    Gone,
    /// The gate stopped the run ([`Gate::Abort`]); nothing was removed.
    Aborted(String),
}

/// Remove, or move to the Trash, ONE folder that [`list_paths`] (or a plan)
/// named, after every check: the links ([`keep::recheck`]), then
/// `check_before_delete` with a fresh read of the processes for that path, then
/// the measuring, then `gate`. This is the only place a `--path` or plan folder
/// is removed: [`apply_paths`] and `disky apply` both call it.
pub fn apply_one(
    h: &CleanupHit,
    origin: Origin,
    mode: ApplyMode,
    rules: &Exclusions,
    fresh: &FreshCheck<'_>,
    git: &GitCheck,
    gate: &mut dyn FnMut(&CleanupHit, &FolderUse, Option<&Rebuild>) -> Gate,
) -> StepEnd {
    if matches!(origin, Origin::ToolCache(tool) if tool.removed_by_the_tool()) {
        // The command line refuses this first; this keeps the library from
        // ever removing a folder that only the tool may prune.
        return StepEnd::Kept(Kept::new(
            &h.path,
            KeepReason::UnknownOrigin,
            format!(
                "{} removes its own cache; disky never removes this folder",
                category_of(Path::new(&h.path), origin)
            ),
        ));
    }
    if let Some(kept) = keep::recheck(&h.path, h.link.as_deref(), h.real_path.as_deref()) {
        return StepEnd::Kept(kept);
    }
    let checked = h.real_path.as_deref().unwrap_or(&h.path);
    // The measuring (slow on a big folder) goes before the look at the
    // processes, which stays the last check before the removal. It reads the
    // folder as it is now, so it leaves out what this run already removed.
    let (rebuilt, before) =
        match check_before_delete_measuring(h, origin, rules, fresh, git, || {
            disk_use::measure_folder(Path::new(checked))
        }) {
            Ok(passed) => passed,
            Err(kept) => return StepEnd::Kept(kept),
        };
    let before = match measured(&h.path, before) {
        Ok(u) => u,
        Err(kept) => return StepEnd::Kept(kept),
    };
    let mut done = h.clone();
    done.bytes = before.allocated;
    done.files = before.files;
    done.expected_freed_bytes = before.freed;
    match gate(h, &before, rebuilt.as_ref()) {
        Gate::Remove => {}
        Gate::Hold(kept) => return StepEnd::Kept(kept),
        Gate::Skip { reason, detail } => return StepEnd::Skipped { reason, detail },
        Gate::Abort(why) => return StepEnd::Aborted(why),
        Gate::Stay => return StepEnd::WouldRemove(done),
    }
    let (result, trashed_to) = match mode {
        ApplyMode::Delete => (std::fs::remove_dir_all(&h.path), None),
        ApplyMode::Trash => match crate::cleanup::move_to_trash(&h.path) {
            Ok(dest) => (Ok(()), Some(dest.display().to_string())),
            Err(e) => (
                Err(match e.downcast::<io::Error>() {
                    Ok(io) => io,
                    Err(other) => io::Error::other(format!("{other:#}")),
                }),
                None,
            ),
        },
    };
    match result {
        Ok(()) => StepEnd::Removed { done, trashed_to },
        Err(e) if e.kind() == io::ErrorKind::NotFound && !Path::new(checked).exists() => {
            StepEnd::Gone
        }
        Err(e) => {
            let left = match disk_use::measure_folder(Path::new(checked)) {
                Ok(u) => Some(u),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Some(FolderUse {
                    files: 0,
                    allocated: 0,
                    freed: Some(0),
                }),
                Err(_) => None,
            };
            StepEnd::Failed(RemoveFailure {
                path: h.path.clone(),
                error: e.to_string(),
                bytes_removed: before
                    .allocated
                    .saturating_sub(left.map_or(before.allocated, |u| u.allocated)),
                expected_freed_bytes: match (before.freed, left.and_then(|u| u.freed)) {
                    (Some(before), Some(left)) => Some(before.saturating_sub(left)),
                    _ => None,
                },
            })
        }
    }
}

/// Remove the paths [`list_paths`] returned. Each is checked again just
/// before ([`apply_one`]). A removal that fails does not stop the others.
pub fn apply_paths(
    hits: &[CleanupHit],
    origin: Origin,
    rules: &Exclusions,
    fresh: &FreshCheck<'_>,
    git: &GitCheck,
) -> PathsApplied {
    let mut applied = PathsApplied::default();
    for h in hits {
        match apply_one(
            h,
            origin,
            ApplyMode::Delete,
            rules,
            fresh,
            git,
            &mut |_, _, _| Gate::Remove,
        ) {
            StepEnd::Removed { done, .. } => applied.removed.push(done),
            StepEnd::Kept(kept) => applied.kept.push(kept),
            StepEnd::Failed(failure) => applied.failed.push(failure),
            StepEnd::Gone => {}
            StepEnd::WouldRemove(_) | StepEnd::Aborted(_) | StepEnd::Skipped { .. } => {
                unreachable!("the gate of apply_paths only says Remove")
            }
        }
    }
    applied
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::cleanup::check_before_delete;
    use crate::keep::KeepReason;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;

    /// A temp folder with a fake HOME inside it. Nothing here reads the real one.
    struct World {
        _tmp: tempfile::TempDir,
        root: PathBuf,
    }

    impl World {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(tmp.path()).unwrap();
            std::fs::create_dir_all(root.join("home")).unwrap();
            World { _tmp: tmp, root }
        }

        fn home(&self) -> PathBuf {
            self.root.join("home")
        }

        /// An npm project: lockfile beside, npm's own marker inside.
        fn npm_project(&self, name: &str, payload: usize) -> String {
            let project = self.home().join(name);
            std::fs::create_dir_all(project.join("node_modules/x")).unwrap();
            std::fs::write(project.join("package.json"), "{}").unwrap();
            std::fs::write(project.join("package-lock.json"), "{}").unwrap();
            std::fs::write(project.join("node_modules/.package-lock.json"), "{}").unwrap();
            std::fs::write(project.join("node_modules/x/a.js"), vec![1u8; payload]).unwrap();
            project.join("node_modules").display().to_string()
        }

        fn rules(&self, flags: &[&str]) -> Exclusions {
            let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
            Exclusions::load_from(None, Some(&self.home()), &flags).unwrap()
        }
    }

    fn free() -> Result<ProcessSnapshot, SnapshotError> {
        ProcessSnapshot::take(std::time::Duration::from_secs(10))
    }

    fn reasons(listing: &Listing) -> Vec<(String, KeepReason)> {
        listing
            .kept
            .iter()
            .map(|k| (k.path.clone(), k.reason))
            .collect()
    }

    #[test]
    fn a_folder_with_evidence_is_listed_with_the_bytes_removing_it_frees() {
        let w = World::new();
        let path = w.npm_project("p", 100_000);
        let listing = list_paths(
            &[path.clone(), path.clone()],
            Origin::Rules,
            &w.rules(&[]),
            &free,
            &GitCheck::new(),
        );
        assert_eq!(listing.hits.len(), 1, "a path given twice counts once");
        let hit = &listing.hits[0];
        assert_eq!(hit.category, "node_modules");
        assert_eq!(hit.rebuild.as_ref().unwrap().rebuild_command, "npm ci");
        assert_eq!(hit.files, 2);
        assert!(hit.bytes >= 100_000, "{}", hit.bytes);
        assert_eq!(
            hit.bytes,
            disk_use::measure_folder(Path::new(&path))
                .unwrap()
                .allocated
        );
    }

    #[test]
    fn what_a_snapshot_run_keeps_is_kept_here_with_the_same_reason() {
        let w = World::new();
        // No lockfile (a pnpm-style folder), a relative path, a missing path,
        // a link to a folder, an excluded folder.
        let bare = w.home().join("bare/node_modules");
        std::fs::create_dir_all(&bare).unwrap();
        let real = w.npm_project("real", 10);
        let alias = w.home().join("alias");
        symlink(&real, &alias).unwrap();
        let skipped = w.npm_project("skip-me", 10);
        let paths = vec![
            bare.display().to_string(),
            "node_modules".to_string(),
            w.home().join("missing/node_modules").display().to_string(),
            alias.display().to_string(),
            skipped.clone(),
        ];
        let listing = list_paths(
            &paths,
            Origin::Rules,
            &w.rules(&["skip-me"]),
            &free,
            &GitCheck::new(),
        );
        assert!(listing.hits.is_empty(), "{:?}", listing.hits);
        let got = reasons(&listing);
        let reason = |p: &str| got.iter().find(|(path, _)| path == p).map(|(_, r)| *r);
        assert_eq!(
            reason(&bare.display().to_string()),
            Some(KeepReason::UnknownOrigin)
        );
        assert_eq!(reason("node_modules"), Some(KeepReason::RelativePath));
        assert_eq!(
            reason(&w.home().join("missing/node_modules").display().to_string()),
            Some(KeepReason::Unresolvable)
        );
        assert_eq!(
            reason(&alias.display().to_string()),
            Some(KeepReason::PathIsLink)
        );
        assert_eq!(reason(&skipped), Some(KeepReason::Excluded));
    }

    #[test]
    fn a_process_table_that_cannot_be_read_keeps_every_candidate() {
        let w = World::new();
        let path = w.npm_project("p", 10);
        let broken = || {
            Err(SnapshotError {
                reason: "no /proc here".to_string(),
            })
        };
        let listing = list_paths(
            std::slice::from_ref(&path),
            Origin::Rules,
            &w.rules(&[]),
            &broken,
            &GitCheck::new(),
        );
        assert!(listing.hits.is_empty());
        assert_eq!(reasons(&listing), [(path, KeepReason::InUseUnknown)]);
    }

    /// A `git` that counts its own calls, then runs the real one.
    fn counting_git(w: &World) -> (GitCheck, PathBuf) {
        let log = w.root.join("calls.log");
        let wrapper = w.root.join("counting-git");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho call >> {}\nexec git \"$@\"\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        (GitCheck::with_program(&wrapper), log)
    }

    /// The cost that made `plan --free` slow on a pnpm project: a kept folder
    /// with many folders inside to search. Each LEVEL is asked of git as a whole
    /// (a batch of 64 per call), not once per folder. Counted in calls, never in
    /// seconds.
    #[test]
    fn what_a_search_finds_is_asked_of_git_by_level_not_one_call_per_folder() {
        let w = World::new();
        let repo = w.home().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        crate::git_check::test_git::quiet_gitconfig(&w.home());
        let init = crate::git_check::test_git::command()
            .args(["init", "-q"])
            .current_dir(&repo)
            .env("HOME", w.home())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(init.status.success());
        // `build` with no evidence: kept at the label, before git is asked.
        let build = repo.join("build");
        std::fs::create_dir_all(&build).unwrap();
        let mut inside: Vec<String> = Vec::new();
        for n in 0..70 {
            let project = build.join(format!("p{n}"));
            std::fs::create_dir_all(project.join("node_modules/x")).unwrap();
            std::fs::write(project.join("package.json"), "{}").unwrap();
            std::fs::write(project.join("package-lock.json"), "{}").unwrap();
            std::fs::write(project.join("node_modules/.package-lock.json"), "{}").unwrap();
            std::fs::write(project.join("node_modules/x/a.js"), b"1").unwrap();
            inside.push(project.join("node_modules").display().to_string());
        }
        let build_path = build.display().to_string();
        let searched = std::cell::RefCell::new(Vec::new());
        let (git, log) = counting_git(&w);
        let listing = list_paths_searching(
            std::slice::from_ref(&build_path),
            Origin::Rules,
            &w.rules(&[]),
            &free,
            &git,
            &|path| {
                searched.borrow_mut().push(path.to_string());
                if path == build_path {
                    inside.clone()
                } else {
                    Vec::new()
                }
            },
        );
        assert_eq!(listing.hits.len(), 70, "{:?}", reasons(&listing));
        assert_eq!(
            reasons(&listing),
            [(build_path.clone(), KeepReason::UnknownOrigin)]
        );
        assert_eq!(*searched.borrow(), [build_path]);
        let calls = std::fs::read_to_string(&log).unwrap().lines().count();
        // 70 folders, 64 per batch: two calls, where one per folder was 70.
        assert_eq!(calls, 2);
    }

    /// The listing checks a level as a whole; `check_before_delete` checks one
    /// folder. Folder by folder they must give the same answer, for every way a
    /// folder can be kept or pass: tracked files, a repository inside, an
    /// untracked `build`, no evidence, an exclusion, a repository that git
    /// cannot read.
    #[test]
    fn a_level_is_checked_like_each_folder_alone() {
        let w = World::new();
        let run = |dir: &Path, args: &[&str]| {
            crate::git_check::test_git::quiet_gitconfig(&w.home());
            let out = crate::git_check::test_git::command()
                .args(args)
                .current_dir(dir)
                .env("HOME", w.home())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@e.x")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@e.x")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        };
        let repo = w.home().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q"]);
        let mut paths = vec![
            w.npm_project("repo/clear", 10),
            w.npm_project("repo/tracked", 10),
            w.npm_project("repo/inner", 10),
            w.npm_project("repo/skip-me", 10),
            w.npm_project("outside", 10),
        ];
        run(&repo, &["add", "-f", "tracked/node_modules"]);
        run(&repo, &["commit", "-q", "-m", "i"]);
        std::fs::create_dir_all(repo.join("inner/node_modules/.git")).unwrap();
        // A gradle `build`, never told to git.
        let build = repo.join("grad/build");
        std::fs::create_dir_all(build.join("classes")).unwrap();
        std::fs::write(repo.join("grad/build.gradle"), b"plugins {}").unwrap();
        std::fs::write(build.join("classes/Main.class"), b"x").unwrap();
        paths.push(build.display().to_string());
        paths.push(repo.join("no-evidence/node_modules").display().to_string());
        std::fs::create_dir_all(repo.join("no-evidence/node_modules")).unwrap();
        let rules = w.rules(&["skip-me"]);
        for git in [GitCheck::new(), GitCheck::with_program("/nonexistent/git")] {
            let listing = list_paths(&paths, Origin::Rules, &rules, &free, &git);
            let by_level: std::collections::BTreeMap<String, Option<KeepReason>> = paths
                .iter()
                .map(|p| {
                    let kept = listing.kept.iter().find(|k| &k.path == p).map(|k| k.reason);
                    (p.clone(), kept)
                })
                .collect();
            for path in &paths {
                let mut hit = CleanupHit {
                    category: category_of(Path::new(path), Origin::Rules),
                    path: path.clone(),
                    bytes: 0,
                    files: 0,
                    expected_freed_bytes: None,
                    link: None,
                    real_path: None,
                    rebuild: None,
                };
                if let Checked::Clear { via: Some(via) } = keep::check(path) {
                    hit.link = Some(via.link);
                    hit.real_path = Some(via.real_path);
                }
                let alone =
                    check_before_delete(&hit, Origin::Rules, &rules, &|_| Usage::Free, &git)
                        .err()
                        .map(|k| k.reason);
                assert_eq!(by_level[path], alone, "{path}");
            }
            let kept = by_level.values().filter(|r| r.is_some()).count();
            assert!(kept >= 4 && kept < paths.len(), "{by_level:?}");
        }
    }

    #[test]
    fn git_unknown_keeps_a_folder_inside_a_repository() {
        let w = World::new();
        let path = w.npm_project("p", 10);
        std::fs::create_dir_all(w.home().join("p/.git")).unwrap();
        let listing = list_paths(
            std::slice::from_ref(&path),
            Origin::Rules,
            &w.rules(&[]),
            &free,
            &GitCheck::with_program("/nonexistent/git"),
        );
        assert_eq!(reasons(&listing), [(path, KeepReason::GitUnknown)]);
    }

    #[test]
    fn apply_removes_and_reports_the_bytes_measured_just_before() {
        let w = World::new();
        let path = w.npm_project("p", 200_000);
        let git = GitCheck::new();
        let rules = w.rules(&[]);
        let listing = list_paths(
            std::slice::from_ref(&path),
            Origin::Rules,
            &rules,
            &free,
            &git,
        );
        let listed = listing.hits[0].bytes;
        // It grew after it was listed: the number is the one at delete time.
        std::fs::write(Path::new(&path).join("x/b.js"), vec![1u8; 300_000]).unwrap();
        let applied = apply_paths(&listing.hits, Origin::Rules, &rules, &|_| Usage::Free, &git);
        assert!(applied.kept.is_empty() && applied.failed.is_empty());
        assert!(!Path::new(&path).exists());
        assert_eq!(applied.removed.len(), 1);
        assert!(applied.removed[0].bytes >= listed + 300_000);
    }

    #[test]
    fn a_process_that_appears_before_the_delete_keeps_the_folder() {
        let w = World::new();
        let path = w.npm_project("p", 10);
        let git = GitCheck::new();
        let rules = w.rules(&[]);
        let listing = list_paths(
            std::slice::from_ref(&path),
            Origin::Rules,
            &rules,
            &free,
            &git,
        );
        let busy = |_: &Path| {
            Usage::InUse(vec![crate::in_use::Holder {
                pid: 7,
                name: "node".into(),
            }])
        };
        let applied = apply_paths(&listing.hits, Origin::Rules, &rules, &busy, &git);
        assert!(applied.removed.is_empty());
        assert_eq!(applied.kept[0].reason, KeepReason::InUse);
        assert!(Path::new(&path).exists());
    }

    #[test]
    fn a_failed_removal_says_how_much_went_before_it_stopped() {
        if unsafe { libc::geteuid() } == 0 {
            return; // root removes anything
        }
        let w = World::new();
        let path = w.npm_project("p", 50_000);
        // A folder that cannot be emptied, listed after the plain files.
        let locked = Path::new(&path).join("zz-locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("f"), b"x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let git = GitCheck::new();
        let rules = w.rules(&[]);
        let listing = list_paths(
            std::slice::from_ref(&path),
            Origin::Rules,
            &rules,
            &free,
            &git,
        );
        // The folder holds a file, which the label allows: the listing is a candidate.
        assert_eq!(listing.hits.len(), 1, "{:?}", listing.kept);
        let applied = apply_paths(&listing.hits, Origin::Rules, &rules, &|_| Usage::Free, &git);
        // What is left, measured the way the listing measured the whole.
        let left = disk_use::measure_folder(Path::new(&path))
            .unwrap()
            .allocated;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(applied.removed.is_empty());
        assert_eq!(applied.failed.len(), 1);
        assert_eq!(applied.failed[0].path, path);
        assert!(left > 0, "the locked folder is still there");
        // How much went before it stopped depends on the order the system lists
        // the entries in (the locked folder may be first): it is whatever is gone.
        assert_eq!(
            applied.failed[0].bytes_removed,
            listing.hits[0].bytes - left,
            "{:?}",
            applied.failed
        );
    }

    /// `$HOME` ends in `ubuntu` (which contains `bun`), with the kinds of
    /// folder that used to pass because a name was in the path.
    fn home_named(w: &World, name: &str) -> PathBuf {
        let home = w.root.join(name);
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    fn accepted(tool: ToolCache, home: &Path, folder: &Path) -> bool {
        matches!(
            tool.judge_in(Some(home), &folder.display().to_string(), folder),
            Verdict::Rebuilt(_)
        )
    }

    #[test]
    fn bun_and_sccache_accept_only_their_exact_default_folder_under_home() {
        let w = World::new();
        let home = home_named(&w, "ubuntu");
        let bun = home.join(".bun/install/cache");
        let linux_sccache = home.join(".cache/sccache");
        let mac_sccache = home.join("Library/Caches/Mozilla.sccache");
        for dir in [&bun, &linux_sccache, &mac_sccache] {
            std::fs::create_dir_all(dir).unwrap();
        }
        assert!(accepted(ToolCache::Bun, &home, &bun));
        assert!(accepted(ToolCache::Sccache, &home, &linux_sccache));
        assert!(accepted(ToolCache::Sccache, &home, &mac_sccache));
        // The other tool's folder is not this tool's.
        assert!(!accepted(ToolCache::Bun, &home, &linux_sccache));
        assert!(!accepted(ToolCache::Sccache, &home, &bun));

        // Everything else is unknown, the name of the tool in the path or not.
        let docs = home.join("Documents");
        let notes = home.join("Developer/pnpm-notes");
        let project = home.join("Developer/sccache-fork");
        let other_home = w.root.join("home-of-bun");
        for dir in [&docs, &notes, &project, &other_home] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let wrong: Vec<&Path> = vec![
            &docs,
            &notes,
            &project,
            &other_home,
            &home,          // HOME itself
            &w.root,        // a parent of HOME
            Path::new("/"), // the root
        ];
        for tool in [ToolCache::Bun, ToolCache::Sccache] {
            for folder in &wrong {
                assert!(!accepted(tool, &home, folder), "{tool:?} {folder:?}");
            }
        }
        // A parent of the cache.
        for parent in [bun.parent().unwrap(), home.join(".bun").as_path()] {
            assert!(!accepted(ToolCache::Bun, &home, parent), "{parent:?}");
        }
        assert!(!accepted(
            ToolCache::Sccache,
            &home,
            home.join(".cache").as_path()
        ));
        // No HOME: nothing can be told apart.
        assert!(!matches!(
            ToolCache::Bun.judge_in(None, "x", &bun),
            Verdict::Rebuilt(_)
        ));
    }

    #[test]
    fn a_link_at_the_default_place_is_not_the_cache_it_points_to() {
        let w = World::new();
        let home = home_named(&w, "ubuntu");
        let docs = home.join("Documents");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("t.txt"), "mine").unwrap();
        std::fs::create_dir_all(home.join(".bun/install")).unwrap();
        symlink(&docs, home.join(".bun/install/cache")).unwrap();
        // The listed path is the link, and the real folder it leads to.
        for folder in [home.join(".bun/install/cache"), docs.clone()] {
            let shown = folder.display().to_string();
            let Verdict::Keep(kept) = ToolCache::Bun.judge_in(Some(&home), &shown, &folder) else {
                panic!("{folder:?} was accepted");
            };
            assert_eq!(kept.reason, KeepReason::UnknownOrigin);
            assert_eq!(kept.label, Some(Label::Unknown));
        }
    }

    #[test]
    fn uv_and_pnpm_are_measured_never_removed_and_no_evidence_is_claimed() {
        let w = World::new();
        let folder = w.home().join("Documents");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("t.txt"), "mine").unwrap();
        for tool in [ToolCache::Uv, ToolCache::Pnpm] {
            assert!(tool.removed_by_the_tool());
            let Verdict::Rebuilt(r) = tool.judge_in(Some(&w.home()), "x", &folder) else {
                panic!("{tool:?} is only measured");
            };
            assert!(r.evidence.starts_with("no evidence"), "{}", r.evidence);
            assert!(r.evidence.contains("never removes it"), "{}", r.evidence);
            assert!(!r.evidence.contains("CACHEDIR"), "{}", r.evidence);
            assert!(
                r.rebuild_command.ends_with("prune"),
                "{}",
                r.rebuild_command
            );

            // Even if a caller gets a listing, the library removes nothing.
            let rules = w.rules(&[]);
            let git = GitCheck::new();
            let path = folder.display().to_string();
            let listing = list_paths(
                std::slice::from_ref(&path),
                Origin::ToolCache(tool),
                &rules,
                &free,
                &git,
            );
            assert_eq!(listing.hits.len(), 1, "{:?}", listing.kept);
            let applied = apply_paths(
                &listing.hits,
                Origin::ToolCache(tool),
                &rules,
                &|_| Usage::Free,
                &git,
            );
            assert!(applied.removed.is_empty() && applied.failed.is_empty());
            assert_eq!(applied.kept.len(), 1);
            assert!(folder.join("t.txt").exists());
        }
        assert!(!ToolCache::Bun.removed_by_the_tool() && !ToolCache::Sccache.removed_by_the_tool());
    }

    #[test]
    fn a_repository_inside_uv_s_cache_is_uv_s_own_but_one_above_it_still_counts() {
        let w = World::new();
        // uv writes an empty `.git` file in sdists-v* (and clones git
        // dependencies into git-v0): that is its cache, not somebody's work.
        let cache = w.root.join("cache/uv");
        std::fs::create_dir_all(cache.join("sdists-v11")).unwrap();
        std::fs::write(cache.join("sdists-v11/.git"), "").unwrap();
        let path = cache.display().to_string();
        let origin = Origin::ToolCache(ToolCache::Uv);
        let rules = w.rules(&[]);
        let listing = list_paths(
            std::slice::from_ref(&path),
            origin,
            &rules,
            &free,
            &GitCheck::new(),
        );
        assert_eq!(listing.hits.len(), 1, "{:?}", listing.kept);
        assert_eq!(listing.hits[0].category, "uv");
        // The same folder is kept as a candidate of the folder rules, which
        // do look for a repository inside.
        let finding = GitCheck::new().check(&cache, std::time::Duration::from_secs(10));
        assert!(matches!(
            finding,
            crate::git_check::Finding::NestedRepo { .. }
        ));

        // A cache inside somebody's repository, with files git tracks.
        let repo = w.root.join("repo");
        let inner = repo.join("cache/uv");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("tracked.bin"), "x").unwrap();
        let git = |args: &[&str]| {
            crate::git_check::test_git::quiet_gitconfig(&w.home());
            let ok = crate::git_check::test_git::command()
                .current_dir(&repo)
                .args(args)
                .env("HOME", w.home())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "-f", "cache/uv/tracked.bin"]);
        let listing = list_paths(
            &[inner.display().to_string()],
            origin,
            &rules,
            &free,
            &GitCheck::new(),
        );
        assert!(listing.hits.is_empty());
        assert_eq!(listing.kept[0].reason, KeepReason::GitTracked);
    }
}
