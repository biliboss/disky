//! Look for cleanup candidates in a folder right now, storing nothing.
//!
//! `disky plan --free` needs candidates and, on a nearly full disk, cannot
//! count on writing a snapshot first (`disky scan` writes a DuckDB file about as
//! big as the number of files: hundreds of MB for a home folder). This walk
//! reads folder names only (no `stat` per file, no database) and keeps just the
//! paths of folders whose name is a cleanup target (`node_modules`, `target`, …).
//! The paths then go through the same checks and the same measuring as
//! `disky cleanup --path` ([`crate::cleanup_paths::list_paths`]): this is how
//! candidates are found, not a second way to judge them.
//!
//! Not entered, because nothing in them can be a candidate worth the time:
//! a folder that IS a candidate (what is inside it is part of it), `.git`, and
//! the places `cleanup` never touches ([`crate::cleanup::ALWAYS_SKIP_SUBSTRINGS`]:
//! `~/.cargo/registry`, `Library/Caches`, `site-packages`, …), which are not
//! candidates either. Links are not followed. Other volumes under the folder
//! are entered, like `disky scan` does: a candidate there is reported as
//! `other_volume` by the plan.

use crate::cleanup::{basenames_for, is_protected};
use crate::exit::DiskyError;
use jwalk::{Parallelism, WalkDir};
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// How many unreadable folders are named in [`Unreadable::examples`].
pub const MAX_UNREADABLE_EXAMPLES: usize = 5;

/// A search inside a kept folder reads this many entries on the calling thread
/// before it moves to the thread pool (see [`Searcher::search_inside`]).
const SERIAL_WALK_ENTRIES: u64 = 2_000;

/// Folders the walk could not read (permission denied, an I/O error): what is
/// inside them was not seen, so a candidate there is missing from the plan and
/// the space it would give is not counted. A folder that vanished while the
/// walk ran is not here: it is not there to be freed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Unreadable {
    pub count: u64,
    /// Up to [`MAX_UNREADABLE_EXAMPLES`] of them, the first in path order, as
    /// text (U+FFFD for a name that is not valid text).
    pub examples: Vec<String>,
}

impl Unreadable {
    fn note(&mut self, path: String) {
        self.count += 1;
        if let Err(at) = self.examples.binary_search(&path) {
            self.examples.insert(at, path);
            self.examples.truncate(MAX_UNREADABLE_EXAMPLES);
        }
    }

    fn absorb(&mut self, other: Unreadable) {
        self.count += other.count;
        for path in other.examples {
            if let Err(at) = self.examples.binary_search(&path) {
                self.examples.insert(at, path);
            }
        }
        self.examples.truncate(MAX_UNREADABLE_EXAMPLES);
    }
}

/// What a search found.
#[derive(Debug, Default)]
pub struct Found {
    /// Candidate folders, as text, in no fixed order.
    pub folders: Vec<String>,
    /// Candidate folders whose path is not valid text, lossily written (U+FFFD
    /// for the bad bytes): they name nothing, and the caller keeps them.
    pub not_text: Vec<String>,
    /// Files and folders seen.
    pub entries_seen: u64,
    /// Folders that could not be read.
    pub unreadable: Unreadable,
}

impl Found {
    /// Add what another search found (its candidates are the caller's to queue).
    pub fn absorb(&mut self, other: Found) {
        self.folders.extend(other.folders);
        self.not_text.extend(other.not_text);
        self.entries_seen += other.entries_seen;
        self.unreadable.absorb(other.unreadable);
    }
}

/// Looks for folders named like a cleanup target.
///
/// Every walk of one `Searcher` runs on ONE thread pool, made on the first walk.
/// A pool per walk costs a thread per CPU each time, which is nothing for one
/// walk and the whole bill for a person's `node_modules/.pnpm` with thousands of
/// kept folders to search inside (1 500 folders: 18 000 threads started, over a
/// second of system time).
pub struct Searcher {
    names: Arc<HashSet<OsString>>,
    pool: OnceLock<Arc<rayon::ThreadPool>>,
}

/// Folders named like a cleanup target of `targets` (category names, as for
/// `--target`) under `root`, `root` itself excluded.
pub fn find(root: &Path, targets: &[String]) -> Result<Found, DiskyError> {
    Searcher::new(targets).search(root)
}

impl Searcher {
    pub fn new(targets: &[String]) -> Searcher {
        Searcher {
            names: Arc::new(
                basenames_for(targets)
                    .into_iter()
                    .map(|(_, base)| OsString::from(base))
                    .collect(),
            ),
            pool: OnceLock::new(),
        }
    }

    fn pool(&self) -> Arc<rayon::ThreadPool> {
        Arc::clone(self.pool.get_or_init(|| {
            Arc::new(
                rayon::ThreadPoolBuilder::new()
                    .num_threads(num_cpus::get())
                    .thread_name(|n| format!("disky-walk-{n}"))
                    .build()
                    .expect("a thread pool can be made"),
            )
        }))
    }

    /// The first look: `root` must be a readable folder.
    pub fn search(&self, root: &Path) -> Result<Found, DiskyError> {
        let meta = std::fs::metadata(root).map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                DiskyError::not_found(format!("{} does not exist", root.display()))
            } else {
                DiskyError::io(format!("cannot read {}: {e}", root.display()))
            }
        })?;
        if !meta.is_dir() {
            return Err(DiskyError::io(format!(
                "{} is not a folder",
                root.display()
            )));
        }
        Ok(self
            .walk(root, None)
            .expect("a walk without a limit finishes"))
    }

    /// Candidates strictly inside `folder`, a candidate that was kept: what
    /// cannot be a step because of what it is (a person's `build` folder, a
    /// `node_modules` nobody can rebuild) may still hold folders that can, and
    /// the walk does not enter a candidate. Never an error: a folder that is
    /// gone is skipped, one that cannot be read is counted in
    /// [`Found::unreadable`].
    ///
    /// Most of them hold little (a pnpm project has one `.pnpm/<name>/node_modules`
    /// per package, thousands of them, each with one folder inside), and a walk on
    /// the pool costs more than reading a handful of entries. So the walk starts
    /// on this thread and, past [`SERIAL_WALK_ENTRIES`] entries, starts again on
    /// the pool: what it finds is the same either way.
    pub fn search_inside(&self, folder: &Path) -> Found {
        self.walk(folder, Some(SERIAL_WALK_ENTRIES))
            .unwrap_or_else(|| {
                self.walk(folder, None)
                    .expect("a walk without a limit finishes")
            })
    }

    /// `serial_limit`: walk on this thread and give up (`None`) after that many
    /// entries; without it, walk on the pool.
    fn walk(&self, root: &Path, serial_limit: Option<u64>) -> Option<Found> {
        let seen = Arc::new(AtomicU64::new(0));
        let (prune_names, prune_seen) = (Arc::clone(&self.names), Arc::clone(&seen));
        let walk = WalkDir::new(root)
            .skip_hidden(false)
            .follow_links(false)
            .parallelism(match serial_limit {
                Some(_) => Parallelism::Serial,
                None => Parallelism::RayonExistingPool {
                    pool: self.pool(),
                    // One walk at a time, so a free thread is always there.
                    busy_timeout: None,
                },
            })
            .process_read_dir(move |depth, dir, _, children| {
                // The root is handed over as the only child of a virtual parent
                // (no depth): it is the folder asked about, never a candidate,
                // and it is entered whatever its name (a person's `build`).
                if depth.is_none() {
                    return;
                }
                for child in children.iter_mut().flatten() {
                    prune_seen.fetch_add(1, Ordering::Relaxed);
                    if !child.file_type().is_dir() {
                        continue;
                    }
                    let name = child.file_name();
                    let enters = !(prune_names.contains(name)
                        || name == ".git"
                        || is_protected(&format!("{}/", dir.join(name).display())));
                    if !enters {
                        child.read_children_path = None;
                    }
                }
            });
        let mut found = Found::default();
        let mut unreadable = |e: &jwalk::Error, path: &Path| {
            let vanished = e
                .io_error()
                .is_some_and(|io| io.kind() == ErrorKind::NotFound);
            if !vanished && !e.is_busy() {
                found.unreadable.note(path.to_string_lossy().into_owned());
            }
        };
        let mut folders: Vec<String> = Vec::new();
        let mut not_text: Vec<String> = Vec::new();
        for entry in walk {
            if serial_limit.is_some_and(|limit| seen.load(Ordering::Relaxed) > limit) {
                return None;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    let path = e.path().unwrap_or(root).to_path_buf();
                    unreadable(&e, &path);
                    continue;
                }
            };
            if let Some(e) = &entry.read_children_error {
                unreadable(e, &entry.path());
            }
            if entry.depth() == 0
                || !entry.file_type().is_dir()
                || !self.names.contains(entry.file_name())
            {
                continue;
            }
            let path = entry.path();
            match path.to_str() {
                Some(text) if !is_protected(text) => folders.push(text.to_string()),
                Some(_) => {}
                None => not_text.push(path.to_string_lossy().into_owned()),
            }
        }
        found.folders = folders;
        found.not_text = not_text;
        found.entries_seen = seen.load(Ordering::Relaxed);
        Some(found)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    fn names(found: &Found, root: &Path) -> Vec<String> {
        let mut out: Vec<String> = found
            .folders
            .iter()
            .map(|f| {
                f.strip_prefix(&format!("{}/", root.display()))
                    .unwrap()
                    .to_string()
            })
            .collect();
        out.sort();
        out
    }

    fn targets(of: &[&str]) -> Vec<String> {
        of.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn finds_target_folders_and_does_not_go_inside_them_or_into_git() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in [
            "a/node_modules/dep/node_modules",
            "a/src",
            "b/target/debug/build",
            "c/.git/hooks/target",
            "d/.venv",
            "e/not_a_target",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("f_node_modules"), b"a file is not a folder").unwrap();
        let all = targets(&["node_modules", "target", "build", "venv"]);
        let found = find(&root, &all).unwrap();
        assert_eq!(
            names(&found, &root),
            ["a/node_modules", "b/target", "d/.venv"],
            "nothing inside a candidate or in .git, no file"
        );
        assert!(found.entries_seen >= 10, "{}", found.entries_seen);
        assert!(found.not_text.is_empty());
        // Only what was asked for.
        let only = find(&root, &targets(&["target"])).unwrap();
        assert_eq!(names(&only, &root), ["b/target"]);
        assert!(find(&root, &[]).unwrap().folders.is_empty());
    }

    #[test]
    fn a_link_is_not_followed_and_is_not_a_candidate() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("real/node_modules")).unwrap();
        fs::create_dir_all(root.join("scan")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("scan/alias")).unwrap();
        std::os::unix::fs::symlink(
            root.join("real/node_modules"),
            root.join("scan/node_modules"),
        )
        .unwrap();
        let found = find(&root.join("scan"), &targets(&["node_modules"])).unwrap();
        assert!(found.folders.is_empty(), "{:?}", found.folders);
    }

    #[test]
    fn the_places_cleanup_never_touches_are_not_entered() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in [
            ".cargo/registry/src/x/target",
            "Library/Caches/app/build",
            "venv/lib/python3.12/site-packages/pkg/build",
            "ok/target",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let found = find(&root, &targets(&["target", "build", "venv"])).unwrap();
        assert_eq!(names(&found, &root), ["ok/target", "venv"]);
    }

    // macOS file systems refuse a name that is not valid UTF-8.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_is_not_text_is_reported_lossily_not_as_a_folder() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let odd = root.join(std::ffi::OsStr::from_bytes(b"p\xff"));
        fs::create_dir_all(odd.join("node_modules")).unwrap();
        let found = find(&root, &targets(&["node_modules"])).unwrap();
        assert!(found.folders.is_empty());
        assert_eq!(found.not_text.len(), 1);
        assert!(found.not_text[0].contains('\u{FFFD}'));
    }

    #[test]
    fn a_root_that_is_missing_or_a_file_is_an_error_naming_it() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing");
        let err = find(&missing, &targets(&["target"])).unwrap_err();
        assert_eq!(err.code, crate::exit::ExitCode::NotFound);
        assert!(err.detail.contains("missing"));
        let file = tmp.path().join("f");
        fs::write(&file, b"x").unwrap();
        assert!(find(&file, &targets(&["target"])).is_err());
    }

    /// A folder the walk cannot read is counted and named, and the rest of the
    /// tree is still searched.
    #[test]
    fn an_unreadable_folder_is_counted_and_named_and_the_rest_is_searched() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in ["a/locked/inside", "b/node_modules", "c/locked2"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for locked in ["a/locked", "c/locked2"] {
            fs::set_permissions(root.join(locked), fs::Permissions::from_mode(0o000)).unwrap();
        }
        let found = find(&root, &targets(&["node_modules"]));
        for locked in ["a/locked", "c/locked2"] {
            fs::set_permissions(root.join(locked), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let found = found.unwrap();
        assert_eq!(names(&found, &root), ["b/node_modules"]);
        if unsafe { libc::geteuid() } == 0 {
            return; // root reads everything: nothing to count
        }
        assert_eq!(found.unreadable.count, 2);
        assert_eq!(
            found.unreadable.examples,
            [
                root.join("a/locked").display().to_string(),
                root.join("c/locked2").display().to_string()
            ]
        );
    }

    /// Only the first few unreadable folders are named, in path order, and all
    /// are counted.
    #[test]
    fn the_examples_are_the_first_in_path_order_and_the_count_is_all() {
        let mut unreadable = Unreadable::default();
        for n in (0..9).rev() {
            unreadable.note(format!("/x/{n}"));
        }
        assert_eq!(unreadable.count, 9);
        assert_eq!(
            unreadable.examples,
            ["/x/0", "/x/1", "/x/2", "/x/3", "/x/4"]
        );
        let mut other = Unreadable::default();
        other.note("/a".to_string());
        unreadable.absorb(other);
        assert_eq!(unreadable.count, 10);
        assert_eq!(unreadable.examples.len(), MAX_UNREADABLE_EXAMPLES);
        assert_eq!(unreadable.examples[0], "/a");
    }

    /// A folder that is gone, or never was, is no error and no count: it is not
    /// there to be freed.
    #[test]
    fn a_folder_that_vanished_is_not_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let found =
            Searcher::new(&targets(&["node_modules"])).search_inside(&tmp.path().join("gone"));
        assert!(found.folders.is_empty());
        assert_eq!(found.unreadable, Unreadable::default());
    }

    /// The folder asked about is searched whatever it is called: a person's
    /// `build` holding a project.
    #[test]
    fn the_folder_searched_is_entered_even_when_named_like_a_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("build/app/node_modules/pk/node_modules")).unwrap();
        let all = targets(&["node_modules", "build"]);
        let searcher = Searcher::new(&all);
        let inside = searcher.search_inside(&root.join("build"));
        assert_eq!(
            names(&inside, &root.join("build")),
            ["app/node_modules"],
            "not the one inside it"
        );
        let top = find(&root.join("build"), &all).unwrap();
        assert_eq!(names(&top, &root.join("build")), ["app/node_modules"]);
    }

    /// A small kept folder is read on the calling thread, a big one on the pool
    /// (after [`SERIAL_WALK_ENTRIES`] entries): either way the same folders are
    /// found, the ones that sit past the limit included.
    #[test]
    fn a_big_folder_searched_finds_what_a_small_one_does() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let big = root.join("big");
        fs::create_dir_all(big.join("first/node_modules")).unwrap();
        fs::create_dir_all(big.join("zlast/deep/node_modules")).unwrap();
        for n in 0..(SERIAL_WALK_ENTRIES + 500) {
            fs::create_dir_all(big.join(format!("filler/d{n}"))).unwrap();
        }
        let small = root.join("small");
        fs::create_dir_all(small.join("first/node_modules")).unwrap();
        fs::create_dir_all(small.join("zlast/deep/node_modules")).unwrap();
        let all = targets(&["node_modules"]);
        let searcher = Searcher::new(&all);
        let mut in_big = names(&searcher.search_inside(&big), &big);
        let mut in_small = names(&searcher.search_inside(&small), &small);
        in_big.sort();
        in_small.sort();
        assert_eq!(in_big, ["first/node_modules", "zlast/deep/node_modules"]);
        assert_eq!(in_big, in_small);
        assert!(searcher.search_inside(&big).entries_seen > SERIAL_WALK_ENTRIES);
    }
}
