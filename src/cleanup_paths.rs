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
//! measured on disk, as the bytes that removing it frees (see [`disk_usage`]),
//! and measured again right before it is removed, so the number a hook prints
//! is what was removed.

use crate::cleanup::{
    check_before_delete, CleanupHit, FreshCheck, Listing, NotInspectedCount, Origin, TARGETS,
};
use crate::git_check::GitCheck;
use crate::ignore::Exclusions;
use crate::in_use::{ProcessSnapshot, SnapshotError, Usage};
use crate::keep::{self, Checked, KeepReason, Kept};
use crate::rebuild::{Label, Rebuild, Verdict};
use serde::Serialize;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The whole cache of a tool that fills it again by itself. These folders have
/// no lockfile beside them for [`crate::rebuild`] to find, so the caller names
/// the tool and the folder must still look like that tool's (see
/// [`ToolCache::judge`]). Every other check still applies.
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

    /// Text for people, never run by disky.
    fn command(self) -> &'static str {
        match self {
            ToolCache::Uv => "uv sync",
            ToolCache::Pnpm => "pnpm install",
            ToolCache::Sccache => "cargo build",
            ToolCache::Bun => "bun install",
        }
    }

    /// uv writes this signature in the `CACHEDIR.TAG` of its cache folder.
    const UV_TAG_SIGNATURE: &'static [u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

    /// Is this folder the cache of the tool? uv: its `CACHEDIR.TAG` (a plain
    /// file) carries uv's signature. The others write no file of their own
    /// that is known to be stable, so the only evidence is the name of the
    /// tool in the path; the starter hooks pass the folder the tool itself
    /// reports or documents.
    pub fn judge(self, listed: &str, checked: &Path) -> Verdict {
        let found = match self {
            ToolCache::Uv => {
                Self::has_uv_tag(checked).then(|| "uv's own CACHEDIR.TAG is inside".to_string())
            }
            tool => {
                let name = tool.name();
                checked
                    .components()
                    .any(|c| {
                        c.as_os_str()
                            .to_string_lossy()
                            .to_lowercase()
                            .contains(name)
                    })
                    .then(|| {
                        format!("its path names {name}; no file inside identifies a {name} cache")
                    })
            }
        };
        match found {
            Some(evidence) => Verdict::Rebuilt(Rebuild {
                label: Label::Rebuilt,
                rebuild_command: self.command().to_string(),
                evidence,
            }),
            None => {
                let detail = match self {
                    ToolCache::Uv => format!(
                        "{listed} has no CACHEDIR.TAG written by uv, so it does not look like uv's cache"
                    ),
                    tool => format!(
                        "{listed} does not have {} in its path, so it does not look like that tool's cache",
                        tool.name()
                    ),
                };
                let mut kept = Kept::new(listed, KeepReason::UnknownOrigin, detail);
                kept.label = Some(Label::Unknown);
                Verdict::Keep(kept)
            }
        }
    }

    fn has_uv_tag(folder: &Path) -> bool {
        use std::io::Read;
        let tag = folder.join("CACHEDIR.TAG");
        let is_plain_file = std::fs::symlink_metadata(&tag)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false);
        if !is_plain_file {
            return false;
        }
        let mut head = [0u8; 64];
        let read = std::fs::File::open(&tag)
            .and_then(|mut f| f.read(&mut head))
            .unwrap_or(0);
        head[..read].starts_with(Self::UV_TAG_SIGNATURE)
    }
}

/// What removing a folder frees, measured on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiskUse {
    pub bytes: u64,
    pub files: u64,
}

/// Bytes a removal of `path` frees and the number of files, read from the
/// disk: blocks actually allocated (`st_blocks`, so a sparse file counts what
/// it takes), the folders themselves, links not followed. A file with several
/// hard links frees its blocks only when every link is inside `path`, so it
/// counts once, when its last link is seen. An unreadable folder is an error:
/// the number would be a guess.
pub fn disk_usage(path: &Path) -> io::Result<DiskUse> {
    let mut usage = DiskUse::default();
    // (device, inode) -> (links not seen yet, blocks in bytes)
    let mut shared: HashMap<(u64, u64), (u64, u64)> = HashMap::new();
    let mut stack = vec![path.to_path_buf()];
    usage.bytes += std::fs::symlink_metadata(path)?.blocks() * 512;
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            let bytes = meta.blocks() * 512;
            if meta.is_dir() {
                usage.bytes += bytes;
                stack.push(entry.path());
                continue;
            }
            usage.files += 1;
            if meta.nlink() <= 1 || !meta.is_file() {
                usage.bytes += bytes;
                continue;
            }
            let slot = shared
                .entry((meta.dev(), meta.ino()))
                .or_insert((meta.nlink(), bytes));
            slot.0 -= 1;
            if slot.0 == 0 {
                usage.bytes += slot.1;
            }
        }
    }
    Ok(usage)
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
fn measured(path: &str, usage: io::Result<DiskUse>) -> Result<DiskUse, Kept> {
    usage.map_err(|e| {
        Kept::unresolvable(
            path,
            format!("cannot measure {path} to tell what removing it frees: {e}"),
        )
    })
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
    let mut listing = Listing {
        hits: Vec::new(),
        kept: Vec::new(),
        not_inspected: NotInspectedCount::default(),
    };
    let taken: RefCell<Option<Result<ProcessSnapshot, SnapshotError>>> = RefCell::new(None);
    let usage = |dir: &Path| -> Usage {
        let mut taken = taken.borrow_mut();
        match taken.get_or_insert_with(take_snapshot) {
            Ok(snapshot) => snapshot.check(dir),
            Err(e) => Usage::Unknown(e.reason.clone()),
        }
    };
    let mut seen: Vec<&str> = Vec::new();
    for path in paths {
        let path = path.as_str();
        if seen.contains(&path) {
            continue;
        }
        seen.push(path);
        let mut hit = CleanupHit {
            category: category_of(Path::new(path), origin),
            path: path.to_string(),
            bytes: 0,
            files: 0,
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
                listing.kept.push(kept);
                continue;
            }
        }
        match check_before_delete(&hit, origin, rules, &usage, git) {
            Err(kept) => {
                listing.kept.push(kept);
                continue;
            }
            Ok(rebuilt) => hit.rebuild = rebuilt,
        }
        let checked = hit.real_path.clone().unwrap_or_else(|| hit.path.clone());
        match measured(path, disk_usage(Path::new(&checked))) {
            Ok(u) => {
                hit.bytes = u.bytes;
                hit.files = u.files;
                listing.hits.push(hit);
            }
            Err(kept) => listing.kept.push(kept),
        }
    }
    if let Some(Ok(snapshot)) = taken.borrow().as_ref() {
        listing.not_inspected = NotInspectedCount::of(snapshot);
    }
    listing.hits.sort_by_key(|h| std::cmp::Reverse(h.bytes));
    listing
}

/// A removal that failed, part-way or at the start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoveFailure {
    pub path: String,
    pub error: String,
    /// What was removed before it stopped.
    pub bytes_removed: u64,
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

/// Remove the paths [`list_paths`] returned. Each is checked again just
/// before: the links ([`keep::recheck`]), then `check_before_delete` with a
/// fresh read of the processes for that path. A removal that fails does not
/// stop the others.
pub fn apply_paths(
    hits: &[CleanupHit],
    origin: Origin,
    rules: &Exclusions,
    fresh: &FreshCheck<'_>,
    git: &GitCheck,
) -> PathsApplied {
    let mut applied = PathsApplied::default();
    for h in hits {
        if let Some(kept) = keep::recheck(&h.path, h.link.as_deref(), h.real_path.as_deref()) {
            applied.kept.push(kept);
            continue;
        }
        if let Err(kept) = check_before_delete(h, origin, rules, fresh, git) {
            applied.kept.push(kept);
            continue;
        }
        let checked = h.real_path.as_deref().unwrap_or(&h.path);
        let before = match measured(&h.path, disk_usage(Path::new(checked))) {
            Ok(u) => u,
            Err(kept) => {
                applied.kept.push(kept);
                continue;
            }
        };
        match std::fs::remove_dir_all(&h.path) {
            Ok(()) => {
                let mut done = h.clone();
                done.bytes = before.bytes;
                done.files = before.files;
                applied.removed.push(done);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && !Path::new(checked).exists() => {}
            Err(e) => {
                let left = match disk_usage(Path::new(checked)) {
                    Ok(u) => u.bytes,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
                    Err(_) => before.bytes,
                };
                applied.failed.push(RemoveFailure {
                    path: h.path.clone(),
                    error: e.to_string(),
                    bytes_removed: before.bytes.saturating_sub(left),
                });
            }
        }
    }
    applied
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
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
        assert_eq!(hit.bytes, disk_usage(Path::new(&path)).unwrap().bytes);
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
        let left = disk_usage(Path::new(&path)).unwrap().bytes;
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

    #[test]
    fn disk_usage_counts_a_hard_linked_file_only_when_every_link_is_inside() {
        let w = World::new();
        let inside = w.home().join("inside");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::write(inside.join("a"), vec![1u8; 1 << 20]).unwrap();
        std::fs::hard_link(inside.join("a"), inside.join("b")).unwrap();
        // The same data linked from outside is not freed by removing `shared`.
        let shared = w.home().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("c"), vec![1u8; 1 << 20]).unwrap();
        std::fs::hard_link(shared.join("c"), w.home().join("outside")).unwrap();

        let both = disk_usage(&inside).unwrap();
        let one = disk_usage(&shared).unwrap();
        assert_eq!(both.files, 2);
        assert!(both.bytes >= 1 << 20, "{both:?}");
        assert!(
            one.bytes < 1 << 20,
            "its data stays through the other link: {one:?}"
        );
    }

    #[test]
    fn a_tool_cache_must_look_like_the_tool_s_cache() {
        let w = World::new();
        let uv = w.root.join("cache/uv");
        std::fs::create_dir_all(&uv).unwrap();
        let judge = |tool: ToolCache, path: &Path| tool.judge(&path.display().to_string(), path);
        // No tag, a tag of somebody else, a tag that is a link: not uv's.
        assert!(matches!(judge(ToolCache::Uv, &uv), Verdict::Keep(_)));
        std::fs::write(
            uv.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        assert!(matches!(judge(ToolCache::Uv, &uv), Verdict::Rebuilt(_)));
        std::fs::write(uv.join("CACHEDIR.TAG"), "Signature: 0000\n").unwrap();
        assert!(matches!(judge(ToolCache::Uv, &uv), Verdict::Keep(_)));
        std::fs::remove_file(uv.join("CACHEDIR.TAG")).unwrap();
        std::fs::write(
            w.root.join("tag"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        symlink(w.root.join("tag"), uv.join("CACHEDIR.TAG")).unwrap();
        assert!(matches!(judge(ToolCache::Uv, &uv), Verdict::Keep(_)));

        // The others: the tool's name in the path, nothing else.
        let bun = w.home().join(".bun/install/cache");
        let docs = w.home().join("Documents");
        for dir in [&bun, &docs] {
            std::fs::create_dir_all(dir).unwrap();
        }
        assert!(matches!(judge(ToolCache::Bun, &bun), Verdict::Rebuilt(_)));
        let Verdict::Keep(kept) = judge(ToolCache::Bun, &docs) else {
            panic!("Documents is not a bun cache");
        };
        assert_eq!(kept.reason, KeepReason::UnknownOrigin);
        assert_eq!(kept.label, Some(Label::Unknown));
    }

    #[test]
    fn a_repository_inside_a_tool_cache_is_the_tool_s_own_but_one_above_it_still_counts() {
        let w = World::new();
        // uv writes an empty `.git` file in sdists-v* (and clones git
        // dependencies into git-v0): that is its cache, not somebody's work.
        let cache = w.root.join("cache/uv");
        std::fs::create_dir_all(cache.join("sdists-v11")).unwrap();
        std::fs::write(
            cache.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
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
        std::fs::write(
            inner.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .current_dir(&repo)
                .args(args)
                .env("HOME", w.home())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "-f", "cache/uv/CACHEDIR.TAG"]);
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
