//! Making, reading and writing plans.

use super::{Error, HomeChoice};
use crate::cleanup::{self, CleanupHit, Expected, Listing, NotInspectedCount, Origin};
use crate::cleanup_paths::{self as by_path, ToolCache};
use crate::exit::{classify, DiskyError};
use crate::free_plan::{goal_volume_path, make_plan_for, GoalRun};
use crate::git_check::GitCheck;
use crate::ignore::Exclusions;
use crate::in_use::{self, ProcessSnapshot};
use crate::keep::Kept;
use crate::plan::{Plan, PlanParts, PlanSource, NOT_TEXT_DETAIL};
use crate::{db, scan, snapshots};
use std::path::{Path, PathBuf};

/// Where the candidates of a free-space plan come from.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Candidates {
    /// Look in this folder now (an absolute path), reading folder names only.
    /// Nothing is stored. The volume of the goal is the one holding the folder.
    Walk(PathBuf),
    /// Use a snapshot made by `disky scan`: `@latest`, an id like
    /// `2026-05-15_11-56`, or the path of a snapshot file. Ids and `@latest`
    /// are looked up in the data folder of disky (`$XDG_DATA_HOME/disky`, or
    /// `~/Library/Application Support/disky` on macOS).
    Snapshot(String),
}

/// What to ask of [`plan_free_space`].
///
/// Built with [`FreeSpaceOptions::new`] and the methods below.
#[derive(Debug, Clone)]
#[must_use]
pub struct FreeSpaceOptions {
    free_wanted_bytes: u64,
    candidates: Candidates,
    targets: Vec<String>,
    exclude: Vec<String>,
    home: Option<PathBuf>,
}

impl FreeSpaceOptions {
    /// Plan to have `free_wanted_bytes` free on the volume of `candidates`.
    /// This is the free space WANTED, not the amount to free: 637 MiB free and
    /// 30 GiB wanted means about 29.4 GiB are to be freed.
    pub fn new(free_wanted_bytes: u64, candidates: Candidates) -> Self {
        FreeSpaceOptions {
            free_wanted_bytes,
            candidates,
            targets: Vec::new(),
            exclude: Vec::new(),
            home: None,
        }
    }

    /// The categories to look for (`node_modules`, `target`, ...: see
    /// `disky cleanup --help`); default all of them.
    pub fn targets<I, S>(mut self, targets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.targets = targets.into_iter().map(Into::into).collect();
        self
    }

    /// A pattern to keep, as `disky --exclude` takes it. Can be repeated.
    pub fn exclude(mut self, pattern: impl Into<String>) -> Self {
        self.exclude.push(pattern.into());
        self
    }

    /// The home folder the plan is for (see [`crate::sdk`], "Environment").
    /// Default: `$HOME`.
    pub fn home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home = Some(home.into());
        self
    }
}

/// Make the plan to free space: the steps to take, in order, to get
/// `free_wanted_bytes` free on a volume. Nothing is removed, and nothing is
/// written (use [`write_plan`] for that).
///
/// A goal that cannot be reached is NOT an error: the plan comes back with
/// `goal.reached == false` and `goal.shortfall_bytes`.
pub fn plan_free_space(options: &FreeSpaceOptions) -> Result<Plan, Error> {
    plan_free_space_inner(options).map_err(Error::from_disky)
}

/// Free and total space of the volume holding `volume`.
///
/// In a build with debug assertions only (`cargo build`, `cargo test`; never a
/// release binary), `DISKY_TEST_FREE_BYTES` makes the volume look like it has
/// that much free: it only changes what the plan says is missing, and a plan
/// never acts on it.
fn free_space_of(volume: &Path) -> Result<crate::guard::Space, DiskyError> {
    #[allow(unused_mut)]
    let mut space = crate::guard::disk_space(volume)?;
    #[cfg(debug_assertions)]
    if let Some(text) = std::env::var_os("DISKY_TEST_FREE_BYTES") {
        let free: u64 = text
            .to_str()
            .and_then(|t| t.parse().ok())
            .ok_or_else(|| DiskyError::generic("DISKY_TEST_FREE_BYTES is not a number"))?;
        space.free = free;
        space.total = space.total.max(free);
    }
    Ok(space)
}

fn plan_free_space_inner(options: &FreeSpaceOptions) -> Result<Plan, DiskyError> {
    let home = HomeChoice::new(options.home.as_deref())?;
    let targets: Vec<String> = if options.targets.is_empty() {
        cleanup::default_target_names()
            .into_iter()
            .map(String::from)
            .collect()
    } else {
        options.targets.clone()
    };
    let created_at = chrono::Utc::now();
    let (source, volume, rules, listing, kept_extra) = match &options.candidates {
        Candidates::Snapshot(spec) => {
            let snapshot_path = snapshots::resolve(spec).map_err(classify)?;
            let conn = db::open_read_only(&snapshot_path).map_err(classify)?;
            let meta = db::read_scan_meta(&conn);
            let scan_root = meta
                .as_ref()
                .map(|m| PathBuf::from(&m.root))
                .filter(|root| root.is_absolute())
                .ok_or_else(|| {
                    DiskyError::generic(
                        "the snapshot has no absolute scan root (an old `disky scan .`), so disky cannot tell which volume it is about; scan again or use --root",
                    )
                })?;
            let rules =
                Exclusions::load_from(Some(&scan_root), home.ignore_home(), &options.exclude)?;
            // No limit: a limit would hide candidates the plan must account for.
            let listing = cleanup::list(&conn, &targets, usize::MAX, &rules).map_err(classify)?;
            let snapshot_file = scan::absolute_root(&snapshot_path).map_err(|e| {
                DiskyError::io(format!("cannot resolve the snapshot {snapshot_path}: {e}"))
            })?;
            let scanned_at = meta
                .as_ref()
                .and_then(|m| chrono::DateTime::<chrono::Utc>::from_timestamp(m.started_at, 0))
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
            let source = PlanSource::Snapshot {
                snapshot: snapshot_file,
                scan_root: meta.as_ref().map(|m| m.root.clone()),
                scanned_at,
                scan_complete: meta.as_ref().map(|m| m.completed),
                targets: targets.clone(),
                limit: None,
            };
            (source, scan_root, rules, listing, Vec::new())
        }
        Candidates::Walk(root) => {
            // `.diskyignore` is read from each folder up to the home: without
            // one that cannot be done.
            if !home.is_set() {
                return Err(DiskyError::io(
                    "HOME is not set, so the .diskyignore files cannot be read and there is no default folder to look in; name the home folder",
                ));
            }
            if !root.is_absolute() {
                return Err(DiskyError::new(
                    crate::exit::ExitCode::Usage,
                    "usage error",
                    format!(
                        "the folder to look in must be an absolute path (disky never reads the working directory): {}",
                        root.display()
                    ),
                ));
            }
            let root_arg = root.to_str().ok_or_else(|| {
                DiskyError::io(format!(
                    "{} is not valid text, so a plan cannot name it",
                    root.display()
                ))
            })?;
            let root = PathBuf::from(
                scan::absolute_root(root_arg)
                    .map_err(|e| DiskyError::io(format!("cannot resolve {root_arg}: {e}")))?,
            );
            let rules = Exclusions::load_from(Some(&root), home.ignore_home(), &options.exclude)?;
            let searcher = crate::find_targets::Searcher::new(&targets);
            let mut found = searcher.search(&root)?;
            let mut paths = std::mem::take(&mut found.folders);
            paths.sort();
            let git = GitCheck::new();
            // A candidate that is kept for what it is (a person's `build`
            // folder, a `node_modules` nobody can rebuild) is searched too, so
            // the walk finds what a snapshot of the same tree finds.
            let inside = std::cell::RefCell::new(found);
            let listing = by_path::list_paths_searching(
                &paths,
                Origin::Rules,
                &rules,
                &|| ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT),
                &git,
                &|folder| {
                    let mut more = searcher.search_inside(Path::new(folder));
                    let mut folders = std::mem::take(&mut more.folders);
                    folders.sort();
                    inside.borrow_mut().absorb(more);
                    folders
                },
            );
            let found = inside.into_inner();
            let kept_extra: Vec<Kept> = found
                .not_text
                .iter()
                .map(|p| Kept::unresolvable(p, NOT_TEXT_DETAIL.to_string()))
                .collect();
            let root_text = root
                .to_str()
                .filter(|r| !r.contains('\u{FFFD}'))
                .ok_or_else(|| {
                    DiskyError::io(format!(
                        "{} is not valid text, so a plan cannot name it",
                        root.display()
                    ))
                })?;
            let source = PlanSource::Walk {
                root: root_text.to_string(),
                targets: targets.clone(),
                entries_seen: found.entries_seen,
                unreadable_folders: found.unreadable.count,
                unreadable_examples: found.unreadable.examples,
            };
            (source, root, rules, listing, kept_extra)
        }
    };
    let volume = goal_volume_path(&volume);
    let space = free_space_of(&volume)?;
    make_plan_for(
        GoalRun {
            created_at,
            source,
            exclusions: rules.in_force(),
            wanted: options.free_wanted_bytes,
            volume,
            space,
            listing,
            kept_extra,
        },
        home.made_on(),
    )
}

/// What to ask of [`plan_paths`] and [`inspect_paths`].
#[derive(Debug, Clone)]
#[must_use]
pub struct PathsOptions {
    paths: Vec<PathBuf>,
    tool_cache: Option<ToolCache>,
    exclude: Vec<String>,
    home: Option<PathBuf>,
}

impl PathsOptions {
    /// The folders to judge. A relative path is never resolved (disky never
    /// reads the working directory): it is kept, as `relative_path`. A path
    /// that is not valid text is kept as `unresolvable`.
    pub fn new<I, P>(paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        PathsOptions {
            paths: paths.into_iter().map(Into::into).collect(),
            tool_cache: None,
            exclude: Vec::new(),
            home: None,
        }
    }

    /// Say the folders are the whole cache of this tool. `Bun` and `Sccache`
    /// are removed by disky, and only at the tool's own default folder under
    /// the home. `Uv` and `Pnpm` remove their own cache: disky checks and
    /// measures such a folder ([`inspect_paths`]) and never plans to remove
    /// it ([`plan_paths`] refuses).
    pub fn tool_cache(mut self, tool: ToolCache) -> Self {
        self.tool_cache = Some(tool);
        self
    }

    /// A pattern to keep, as `disky --exclude` takes it. Can be repeated.
    pub fn exclude(mut self, pattern: impl Into<String>) -> Self {
        self.exclude.push(pattern.into());
        self
    }

    /// The home folder the plan is for (see [`crate::sdk`], "Environment").
    /// Default: `$HOME`.
    pub fn home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home = Some(home.into());
        self
    }
}

/// Every check of `disky cleanup --path` on the named folders, nothing
/// removed: what may go, what is kept and why, and what each folder (and all
/// of them) is expected to free. Make a [`Plan`] of it with
/// [`PathsReport::to_plan`].
///
/// This is also how to measure what a delete would free: a candidate's
/// `expected_freed_bytes` is measured on the disk now, and counts what a
/// removal gives back (a hard link or APFS clone shared with a file that stays
/// does not count), not what the files claim.
pub fn inspect_paths(options: &PathsOptions) -> Result<PathsReport, Error> {
    inspect_paths_inner(options).map_err(Error::from_disky)
}

/// [`inspect_paths`], then the plan of what it found.
pub fn plan_paths(options: &PathsOptions) -> Result<Plan, Error> {
    inspect_paths(options)?.to_plan()
}

fn inspect_paths_inner(options: &PathsOptions) -> Result<PathsReport, DiskyError> {
    let home = HomeChoice::new(options.home.as_deref())?;
    // `.diskyignore` is read from each folder up to the home: without one that
    // cannot be done, and not reading them would delete what they protect.
    if !home.is_set() {
        return Err(DiskyError::io(
            "HOME is not set, so the .diskyignore files cannot be read; nothing was deleted",
        ));
    }
    let mut kept: Vec<Kept> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    for path in &options.paths {
        match path.to_str() {
            Some(text) => paths.push(text.to_string()),
            None => kept.push(Kept::unresolvable(
                &path.to_string_lossy(),
                "the path is not valid text, so disky cannot name it safely; left alone"
                    .to_string(),
            )),
        }
    }
    // A trailing slash names the same folder; keep `/` itself as it is.
    for p in &mut paths {
        while p.len() > 1 && p.ends_with('/') {
            p.pop();
        }
    }
    if options.tool_cache.is_some() && !home.is_process_home() {
        return Err(DiskyError::new(
            crate::exit::ExitCode::Usage,
            "usage error",
            "a tool cache is judged at its default place under the process's own $HOME: use it with the home being $HOME, not another named folder",
        ));
    }
    let rules = Exclusions::load_from(None, home.ignore_home(), &options.exclude)?;
    let origin = match options.tool_cache {
        Some(tool) => Origin::ToolCache(tool),
        None => Origin::Rules,
    };
    let git = GitCheck::new();
    let listing = by_path::list_paths(
        &paths,
        origin,
        &rules,
        &|| ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT),
        &git,
    );
    let Listing {
        hits,
        kept: listed_kept,
        not_inspected,
        expected,
        ..
    } = listing;
    kept.extend(listed_kept);
    Ok(PathsReport {
        hits,
        kept,
        expected,
        not_inspected,
        paths,
        tool_cache: options.tool_cache,
        rules,
        origin,
        git,
        made_on: home.made_on(),
    })
}

/// What [`inspect_paths`] found.
#[derive(Debug)]
#[must_use]
#[non_exhaustive]
pub struct PathsReport {
    hits: Vec<CleanupHit>,
    kept: Vec<Kept>,
    expected: Expected,
    not_inspected: NotInspectedCount,
    paths: Vec<String>,
    tool_cache: Option<ToolCache>,
    rules: Exclusions,
    origin: Origin,
    git: GitCheck,
    made_on: crate::plan::MadeOn,
}

impl PathsReport {
    /// The folders that passed every check, biggest first, each with the
    /// bytes it takes (`bytes`, disk blocks), its `files` and
    /// `expected_freed_bytes` (what removing only it gives back; `None` when
    /// that could not be measured, never a guess).
    pub fn candidates(&self) -> &[CleanupHit] {
        &self.hits
    }

    /// The folders a check kept, each with a machine `reason`.
    pub fn kept(&self) -> &[Kept] {
        &self.kept
    }

    /// What removing all the candidates together is expected to give back;
    /// `None` when any could not be measured. Not the sum of the candidates:
    /// shared data counts once.
    pub fn expected_freed_bytes(&self) -> Option<u64> {
        self.expected.total
    }

    /// Processes disky could not look into: a folder one of them uses looks
    /// free.
    pub fn not_inspected(&self) -> NotInspectedCount {
        self.not_inspected
    }

    /// The plan of these candidates. A plan is data, never permission: whoever
    /// applies it ([`crate::sdk::apply`]) has every check run again on the disk.
    ///
    /// Refused for the cache of a tool that removes its own (`Uv`, `Pnpm`):
    /// there is nothing to plan.
    pub fn to_plan(&self) -> Result<Plan, Error> {
        self.to_plan_inner().map_err(Error::from_disky)
    }

    fn to_plan_inner(&self) -> Result<Plan, DiskyError> {
        if let Some(tool) = self.tool_cache.filter(|t| t.removed_by_the_tool()) {
            return Err(DiskyError::new(
                crate::exit::ExitCode::Usage,
                "usage error",
                format!(
                    "the cache of {0} cannot be planned: {0} removes its own cache and disky never does, so there is nothing to plan. Without a plan disky checks and measures the folder",
                    tool.name()
                ),
            ));
        }
        Plan::build_for(
            PlanParts {
                created_at: chrono::Utc::now(),
                source: PlanSource::Paths {
                    paths: self.paths.clone(),
                    tool_cache: self.tool_cache.map(|t| t.name().to_string()),
                },
                exclusions: self.rules.in_force(),
                hits: &self.hits,
                expected_freed_bytes: self.expected.total,
                kept: &self.kept,
                not_inspected: self.not_inspected,
            },
            self.made_on.clone(),
        )
        .map_err(|e| DiskyError::generic(format!("cannot make a plan: {e}")))
    }

    /// What the CLI needs to report and to remove by path. Not part of the
    /// library: it may change in any release.
    #[doc(hidden)]
    pub fn cli_parts(&self) -> CliParts<'_> {
        CliParts {
            expected: &self.expected,
            origin: self.origin,
            rules: &self.rules,
            git: &self.git,
            paths: &self.paths,
        }
    }
}

/// See [`PathsReport::cli_parts`].
#[doc(hidden)]
pub struct CliParts<'a> {
    pub expected: &'a Expected,
    pub origin: Origin,
    pub rules: &'a Exclusions,
    pub git: &'a GitCheck,
    pub paths: &'a [String],
}

/// Read a plan from bytes you do not trust. Everything the schema does not
/// list is refused (see `disky schema --plan`), and so is another major
/// version, a repeated key, a NUL byte, a path that is not absolute and
/// plain, totals that do not add up and a step that is not `rebuilt`.
///
/// A plan that reads fine is still not permission: [`crate::sdk::apply`]
/// checks everything again.
pub fn parse_plan(bytes: &[u8]) -> Result<Plan, Error> {
    Plan::parse(bytes).map_err(|e| {
        Error::from_disky(DiskyError::new(
            crate::exit::ExitCode::Usage,
            crate::apply_plan::REFUSED_TITLE,
            e.to_string(),
        ))
    })
}

/// Read a plan file: a regular file of at most 32 MiB (a pipe or a device is
/// refused, so this cannot hang), then [`parse_plan`].
pub fn read_plan(path: impl AsRef<Path>) -> Result<Plan, Error> {
    crate::apply_plan::read_plan_file(path.as_ref()).map_err(Error::from_disky)
}

/// Write a plan to a file that does not exist yet (a plan never replaces a
/// file or follows a link). When the volume has less free space than the plan
/// takes, nothing is written and the error says how much is needed; a write
/// that fails half way removes what it wrote.
pub fn write_plan(plan: &Plan, path: impl AsRef<Path>) -> Result<(), Error> {
    let path = path.as_ref();
    let text = path
        .to_str()
        .ok_or_else(|| Error::invalid("the plan's file name is not valid text"))?;
    crate::free_plan::write_out(text, plan).map_err(Error::from_disky)
}

/// A size as the CLI reads it: `30G`, `30GiB`, `512M`, `1.5G` (binary units).
/// Zero and overflow are refused.
pub fn parse_size(text: &str) -> Result<u64, Error> {
    crate::guard::parse_size(text).map_err(Error::from_disky)
}
