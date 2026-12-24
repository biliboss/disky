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
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// What [`find`] found.
#[derive(Debug, Default)]
pub struct Found {
    /// Candidate folders, as text, in no fixed order.
    pub folders: Vec<String>,
    /// Candidate folders whose path is not valid text, lossily written (U+FFFD
    /// for the bad bytes): they name nothing, and the caller keeps them.
    pub not_text: Vec<String>,
    /// Files and folders seen.
    pub entries_seen: u64,
}

/// Folders named like a cleanup target of `targets` (category names, as for
/// `--target`) under `root`, `root` itself excluded.
pub fn find(root: &Path, targets: &[String]) -> Result<Found, DiskyError> {
    let meta = std::fs::metadata(root).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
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
    let names: Arc<HashSet<OsString>> = Arc::new(
        basenames_for(targets)
            .into_iter()
            .map(|(_, base)| OsString::from(base))
            .collect(),
    );
    let seen = Arc::new(AtomicU64::new(0));
    let (prune_names, prune_seen) = (Arc::clone(&names), Arc::clone(&seen));
    let walk = WalkDir::new(root)
        .skip_hidden(false)
        .follow_links(false)
        .parallelism(Parallelism::RayonNewPool(num_cpus::get()))
        .process_read_dir(move |_, dir, _, children| {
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
    for entry in walk.into_iter().flatten() {
        if entry.depth() == 0 || !entry.file_type().is_dir() || !names.contains(entry.file_name()) {
            continue;
        }
        let path = entry.path();
        match path.to_str() {
            Some(text) if !is_protected(text) => found.folders.push(text.to_string()),
            Some(_) => {}
            None => found.not_text.push(path.to_string_lossy().into_owned()),
        }
    }
    found.entries_seen = seen.load(Ordering::Relaxed);
    Ok(found)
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
}
