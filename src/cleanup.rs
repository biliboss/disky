//! Find — and optionally remove — well-known disk-hoggy directories
//! (`node_modules`, `target`, `__pycache__`, …) discovered in a snapshot.

use crate::cleanup_paths::ToolCache;
use crate::disk_use::{self, Measured};
use crate::git_check::{self, Finding, GitCheck, Lookahead};
use crate::ignore::{ExcludeHit, Exclusions, FolderCache};
use crate::in_use::{self, ProcessSnapshot, SnapshotError, Usage};
use crate::keep::{self, Below, Checked, Kept};
use crate::rebuild::{self, Rebuild, UserData, Verdict};
use anyhow::Result;
use duckdb::Connection;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Built-in target categories. Each maps to one or more directory basenames.
pub const TARGETS: &[(&str, &[&str])] = &[
    ("node_modules", &["node_modules"]),
    ("target", &["target"]),
    ("pycache", &["__pycache__"]),
    ("next", &[".next"]),
    ("dist", &["dist"]),
    ("build", &["build"]),
    ("venv", &[".venv", "venv"]),
    ("gradle", &[".gradle"]),
    ("pytest", &[".pytest_cache"]),
];

/// Hardcoded safety: paths matching ANY of these substrings are NEVER
/// returned by cleanup, regardless of how their basename matched.
///
/// Why: `cleanup --target target` once matched
/// `~/.cargo/registry/src/index.crates.io-*/cc-1.2.62/src/target/` —
/// the `cc` Rust crate's source module dir, NOT a cargo build output.
/// Running that with `--apply` broke the host's build. This list is
/// the floor; `.diskyignore` will extend it once we ship that feature.
pub const ALWAYS_SKIP_SUBSTRINGS: &[&str] = &[
    // Rust / Cargo
    "/.cargo/registry/",
    "/.cargo/git/",
    "/.rustup/",
    // Node / npm / pnpm
    "/.npm/",
    "/.pnpm-store/",
    "/.yarn/cache/",
    // Python / pip
    "/site-packages/",
    "/.cache/pip/",
    "/.cache/uv/",
    // OS caches
    "/Library/Caches/",
    "/Library/Group Containers/",
    "/Library/Application Support/",
    // Plugin / extension sources
    "/.vscode/extensions/",
    "/.windsurf/extensions/",
    "/.antigravity/",
];

#[inline]
pub(crate) fn is_protected(path: &str) -> bool {
    ALWAYS_SKIP_SUBSTRINGS.iter().any(|s| path.contains(s))
}

/// Default target set when the caller passes no `--target` flag.
pub fn default_target_names() -> Vec<&'static str> {
    TARGETS.iter().map(|(name, _)| *name).collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupHit {
    pub category: String,
    pub path: String,
    /// What the folder claims: the sizes in the snapshot (`st_size`), or for
    /// `--path` the blocks measured on disk. Not what deleting it frees.
    pub bytes: u64,
    pub files: u64,
    /// The space deleting this folder is expected to give back **if only this
    /// folder goes** (see [`crate::disk_use`]): sparse files count the blocks
    /// they take, a hard link counts when every link goes, an APFS clone counts
    /// only what no other file shares. An estimate, never a promise; `None`
    /// (`null`) when it could not be measured. With `--apply` it is measured
    /// right before the removal, so it already leaves out what this run
    /// removed before.
    pub expected_freed_bytes: Option<u64>,
    /// Set when the path goes through a symlink that stays on the same
    /// volume: the outermost such link. The delete lands on `real_path`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub real_path: Option<String>,
    /// How the folder comes back (`label`, `rebuild_command`, `evidence`),
    /// flat in the record. Set by [`list`]; [`scan`] only reads the snapshot
    /// and leaves it empty. See [`crate::rebuild`].
    #[serde(flatten)]
    pub rebuild: Option<Rebuild>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CategorySummary {
    pub category: String,
    pub paths: u64,
    pub bytes: u64,
    pub files: u64,
    /// Expected to be freed if every folder of this category goes (not the sum
    /// of the rows: clones and hard links shared between folders are counted
    /// once). `None` when any of them could not be measured.
    pub expected_freed_bytes: Option<u64>,
}

/// What a run is expected to give back, as a whole and by category. Folder by
/// folder numbers (`CleanupHit::expected_freed_bytes`) do not add up to these
/// when folders share data: **per folder = freed if only that one goes; total =
/// freed if all the listed ones go.**
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub total: Option<u64>,
    /// What is known when `total` is not: the same number for the folders that
    /// could be measured. Never more than the truth (freeing more folders never
    /// frees less). Equals `total` when that is known.
    pub known: u64,
    pub by_category: BTreeMap<String, Option<u64>>,
}

impl Default for Expected {
    /// Nothing listed, nothing to free.
    fn default() -> Self {
        Expected {
            total: Some(0),
            known: 0,
            by_category: BTreeMap::new(),
        }
    }
}

impl Expected {
    /// The numbers of `hits` added up. This is what a run that removed them one
    /// after the other freed, when each number was measured right before its
    /// removal. `None` where any term is unknown: a sum with a hole is no number.
    pub fn added_up(hits: &[CleanupHit]) -> Expected {
        fn sum<'a>(mut of: impl Iterator<Item = &'a CleanupHit>) -> Option<u64> {
            of.try_fold(0u64, |sum, h| {
                h.expected_freed_bytes.map(|b| sum.saturating_add(b))
            })
        }
        let mut by_category = BTreeMap::new();
        for h in hits {
            by_category
                .entry(h.category.clone())
                .or_insert_with(|| sum(hits.iter().filter(|o| o.category == h.category)));
        }
        Expected {
            total: sum(hits.iter()),
            known: hits
                .iter()
                .filter_map(|h| h.expected_freed_bytes)
                .fold(0u64, u64::saturating_add),
            by_category,
        }
    }

    /// The numbers of `hits` as one set, from one [`measure_hits`]: what is
    /// freed if all of them go, and if all of one category go. `position[k]`
    /// is where `hits[k]` is in `measured`.
    pub fn together(hits: &[CleanupHit], measured: &Measured, position: &[usize]) -> Expected {
        let all: Vec<usize> = position.to_vec();
        let mut by_category = BTreeMap::new();
        for h in hits {
            by_category.entry(h.category.clone()).or_insert_with(|| {
                let of_it: Vec<usize> = hits
                    .iter()
                    .zip(position)
                    .filter(|(o, _)| o.category == h.category)
                    .map(|(_, at)| *at)
                    .collect();
                measured.freed_together(&of_it)
            });
        }
        let total = measured.freed_together(&all);
        let known = total.unwrap_or_else(|| measured.freed_at_least(&all));
        Expected {
            total,
            known,
            by_category,
        }
    }

    /// What `--raw` prints, for the hooks of `disky guard`: the total, or what
    /// is known of it. Never the claimed size.
    pub fn raw(&self) -> u64 {
        self.total.unwrap_or(self.known)
    }
}

/// Measure the folders of `hits` on disk, links not followed, at the path the
/// delete would land on. One call for the whole set (see [`crate::disk_use`]).
pub fn measure_hits(hits: &[CleanupHit]) -> Measured {
    let paths: Vec<&Path> = hits.iter().map(|h| Path::new(checked_path(h))).collect();
    disk_use::measure(&paths)
}

/// Biggest first by what is expected to be freed; a folder whose number is
/// unknown after those that have one (by what it claims), ties by path.
pub fn sort_hits(hits: &mut [CleanupHit]) {
    hits.sort_by(hit_order);
}

/// The order of [`sort_hits`], for a caller that holds hits inside something
/// else (the steps of a plan).
pub fn hit_order(a: &CleanupHit, b: &CleanupHit) -> std::cmp::Ordering {
    use std::cmp::Reverse;
    let key = |h: &CleanupHit| {
        (
            h.expected_freed_bytes.is_none(),
            Reverse(h.expected_freed_bytes.unwrap_or(0)),
            Reverse(h.bytes),
        )
    };
    key(a).cmp(&key(b)).then_with(|| a.path.cmp(&b.path))
}

/// Aggregate `CleanupHit`s by category. The biggest opportunity first, by what
/// is expected to be freed (a category with an unknown number after the known
/// ones, by claimed size).
pub fn summarise(hits: &[CleanupHit], expected: &Expected) -> Vec<CategorySummary> {
    let mut acc: BTreeMap<String, CategorySummary> = BTreeMap::new();
    for h in hits {
        let entry = acc
            .entry(h.category.clone())
            .or_insert_with(|| CategorySummary {
                category: h.category.clone(),
                paths: 0,
                bytes: 0,
                files: 0,
                expected_freed_bytes: expected.by_category.get(&h.category).copied().flatten(),
            });
        entry.paths += 1;
        entry.bytes += h.bytes;
        entry.files += h.files;
    }
    let mut out: Vec<CategorySummary> = acc.into_values().collect();
    out.sort_by_key(|s| {
        (
            s.expected_freed_bytes.is_none(),
            std::cmp::Reverse(s.expected_freed_bytes.unwrap_or(0)),
            std::cmp::Reverse(s.bytes),
        )
    });
    out
}

pub(crate) fn basenames_for(targets: &[String]) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    for t in targets {
        if let Some((name, basenames)) = TARGETS.iter().find(|(n, _)| n == t) {
            for b in *basenames {
                out.push((*name, *b));
            }
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    fn hit(category: &str, bytes: u64, files: u64) -> CleanupHit {
        CleanupHit {
            category: category.to_string(),
            path: format!("/tmp/{}-{}", category, bytes),
            bytes,
            files,
            expected_freed_bytes: None,
            link: None,
            real_path: None,
            rebuild: None,
        }
    }

    fn hit_at(category: &str, path: &std::path::Path, claimed: u64) -> CleanupHit {
        let mut h = hit(category, claimed, 1);
        h.path = path.to_string_lossy().into_owned();
        h
    }

    #[test]
    fn a_folder_that_cannot_be_measured_is_unknown_never_zero_and_never_the_claimed_size() {
        let tmp = tempfile::tempdir().unwrap();
        let there = tmp.path().join("there");
        std::fs::create_dir(&there).unwrap();
        std::fs::write(there.join("f"), vec![1u8; 100_000]).unwrap();
        let hits = vec![
            hit_at("node_modules", &there, 1),
            hit_at("node_modules", &tmp.path().join("gone"), 9_000_000_000),
        ];
        let measured = measure_hits(&hits);
        let mut hits = hits;
        for (i, h) in hits.iter_mut().enumerate() {
            h.expected_freed_bytes = measured.alone(i).ok().and_then(|u| u.freed);
        }
        assert!(hits[0].expected_freed_bytes.unwrap() >= 100_000);
        assert_eq!(hits[1].expected_freed_bytes, None);

        let expected = Expected::together(&hits, &measured, &[0, 1]);
        assert_eq!(expected.total, None, "a sum with a hole is no number");
        assert_eq!(expected.known, hits[0].expected_freed_bytes.unwrap());
        assert_eq!(expected.raw(), expected.known, "not the 9 GB it claims");
        assert_eq!(expected.by_category["node_modules"], None);
        assert_eq!(Expected::added_up(&hits).total, None);
        assert_eq!(
            summarise(&hits, &expected)[0].expected_freed_bytes,
            None,
            "the category is unknown too"
        );
        // Unknown goes last, whatever it claims.
        sort_hits(&mut hits);
        assert!(hits[0].expected_freed_bytes.is_some() && hits[1].expected_freed_bytes.is_none());
    }

    #[test]
    fn rows_are_sorted_by_what_they_free_not_by_what_they_claim() {
        let mut hits = vec![hit("a", 5_000, 1), hit("b", 10, 1), hit("c", 7_000, 1)];
        hits[0].expected_freed_bytes = Some(0);
        hits[1].expected_freed_bytes = Some(9_999);
        hits[2].expected_freed_bytes = None;
        sort_hits(&mut hits);
        let order: Vec<&str> = hits.iter().map(|h| h.category.as_str()).collect();
        assert_eq!(order, ["b", "a", "c"]);
    }

    #[test]
    fn default_target_names_covers_all_categories() {
        let names = default_target_names();
        assert_eq!(names.len(), TARGETS.len());
        assert!(names.contains(&"node_modules"));
        assert!(names.contains(&"target"));
    }

    #[test]
    fn summarise_aggregates_and_sorts_by_bytes_desc() {
        let hits = vec![
            hit("node_modules", 1024, 5),
            hit("node_modules", 2048, 10),
            hit("target", 8192, 3),
        ];
        let summary = summarise(&hits, &Expected::default());
        assert_eq!(summary.len(), 2);
        assert_eq!(summary[0].category, "target");
        assert_eq!(summary[0].bytes, 8192);
        assert_eq!(summary[1].category, "node_modules");
        assert_eq!(summary[1].bytes, 3072);
        assert_eq!(summary[1].paths, 2);
        assert_eq!(summary[1].files, 15);
    }

    #[test]
    fn summarise_empty_input_returns_empty() {
        let summary = summarise(&[], &Expected::default());
        assert!(summary.is_empty());
    }

    #[test]
    fn basenames_for_skips_unknown_targets() {
        let targets = vec!["node_modules".to_string(), "totally-fake".to_string()];
        let pairs = basenames_for(&targets);
        assert!(pairs.iter().all(|(n, _)| *n == "node_modules"));
        assert_eq!(pairs.len(), 1);
    }

    #[test]
    fn basenames_for_expands_multi_basename_categories() {
        let targets = vec!["venv".to_string()];
        let pairs = basenames_for(&targets);
        let names: Vec<_> = pairs.iter().map(|(_, b)| *b).collect();
        assert!(names.contains(&".venv"));
        assert!(names.contains(&"venv"));
    }

    #[test]
    fn is_protected_catches_cargo_registry() {
        // The bug that started the ignore list: cc-1.2.62/src/target inside
        // ~/.cargo/registry was matched as a `target` cleanup candidate.
        assert!(is_protected(
            "/Users/me/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.62/src/target"
        ));
        assert!(is_protected("/Users/me/.cargo/git/checkouts/foo"));
        assert!(is_protected(
            "/Users/me/.rustup/toolchains/stable-aarch64-apple-darwin/lib"
        ));
    }

    #[test]
    fn is_protected_catches_python_site_packages() {
        // venv installs live under site-packages/<pkg>/. We don't want to
        // accidentally clean a `build` subdir of an installed package.
        assert!(is_protected(
            "/Users/me/venv/lib/python3.13/site-packages/foo/build"
        ));
    }

    #[test]
    fn is_protected_catches_os_caches() {
        assert!(is_protected("/Users/me/Library/Caches/Slack/build"));
        assert!(is_protected(
            "/Users/me/Library/Application Support/disky/build"
        ));
        assert!(is_protected(
            "/Users/me/Library/Group Containers/HUAQ24HBR6.dev.orbstack/data"
        ));
    }

    /// Apply-time check: what is on disk right before the delete decides, not
    /// what was true when the path was listed.
    #[cfg(unix)]
    mod apply_checks {
        use super::*;
        use crate::keep::KeepReason;
        use std::fs;
        use std::os::unix::fs::{symlink, MetadataExt};
        use std::path::Path;

        fn plain_hit(path: &Path) -> CleanupHit {
            CleanupHit {
                path: path.display().to_string(),
                ..hit("node_modules", 4096, 1)
            }
        }

        /// A `node_modules` with the evidence that npm put it there:
        /// `package.json` and `package-lock.json` beside it, npm's own
        /// `.package-lock.json` inside. Without them cleanup keeps the folder
        /// (see `rebuild`); these tests are about the other checks.
        fn make_nm(nm: &Path) {
            fs::create_dir_all(nm).unwrap();
            let project = nm.parent().unwrap();
            fs::write(project.join("package.json"), b"{}").unwrap();
            fs::write(project.join("package-lock.json"), b"{}").unwrap();
            fs::write(nm.join(".package-lock.json"), b"{}").unwrap();
        }

        fn temp_root() -> (tempfile::TempDir, std::path::PathBuf) {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            (tmp, root)
        }

        #[test]
        fn unchanged_path_is_deleted() {
            let (_tmp, root) = temp_root();
            make_nm(&root.join("proj/node_modules"));
            fs::write(root.join("proj/node_modules/a.js"), b"x").unwrap();
            let hits = [plain_hit(&root.join("proj/node_modules"))];
            let applied = apply(&hits, ApplyMode::Delete, &Exclusions::default()).unwrap();
            assert_eq!(applied.handled.len(), 1);
            assert!(applied.kept.is_empty());
            assert!(!root.join("proj/node_modules").exists());
        }

        #[test]
        fn same_volume_link_retargeted_after_listing_is_skipped_and_reported() {
            let (_tmp, root) = temp_root();
            make_nm(&root.join("one/node_modules"));
            make_nm(&root.join("two/node_modules"));
            fs::write(root.join("one/node_modules/a.js"), b"x").unwrap();
            fs::write(root.join("two/node_modules/b.js"), b"y").unwrap();
            symlink(root.join("one"), root.join("alias")).unwrap();

            let listed =
                match crate::keep::check(&root.join("alias/node_modules").display().to_string()) {
                    Checked::Clear { via: Some(via) } => via,
                    other => panic!("expected a same-volume link, got {other:?}"),
                };
            let hit = CleanupHit {
                link: Some(listed.link),
                real_path: Some(listed.real_path),
                ..plain_hit(&root.join("alias/node_modules"))
            };

            // The swap between listing and delete.
            fs::remove_file(root.join("alias")).unwrap();
            symlink(root.join("two"), root.join("alias")).unwrap();

            let applied = apply(&[hit], ApplyMode::Delete, &Exclusions::default()).unwrap();
            assert!(applied.handled.is_empty());
            assert_eq!(applied.kept.len(), 1);
            assert_eq!(applied.kept[0].reason, KeepReason::ChangedSinceListing);
            assert!(root.join("one/node_modules/a.js").exists());
            assert!(root.join("two/node_modules/b.js").exists());
        }

        #[test]
        fn trash_mode_also_skips_a_swapped_path_without_touching_the_trash() {
            let (_tmp, root) = temp_root();
            make_nm(&root.join("one/node_modules"));
            symlink(root.join("one"), root.join("alias")).unwrap();
            // Listed as a plain path, now behind a link: changed.
            let hit = plain_hit(&root.join("alias/node_modules"));
            let applied = apply(&[hit], ApplyMode::Trash, &Exclusions::default()).unwrap();
            assert!(applied.handled.is_empty());
            assert_eq!(applied.kept[0].reason, KeepReason::ChangedSinceListing);
            assert!(root.join("one/node_modules").exists());
        }

        /// A child process that is always killed and reaped.
        struct Child(std::process::Child);

        impl Child {
            fn sleeping_in(dir: &Path) -> Child {
                let child = std::process::Command::new("sleep")
                    .arg("120")
                    .current_dir(dir)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap();
                Child(child)
            }
            fn end(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        impl Drop for Child {
            fn drop(&mut self) {
                self.end();
            }
        }

        /// An in-memory snapshot with one `node_modules` per entry, `(path,
        /// bytes)`: the folder row and one file inside it.
        fn snapshot_of(folders: &[(&Path, i64)]) -> Connection {
            let conn = Connection::open_in_memory().unwrap();
            crate::db::create_schema(&conn).unwrap();
            for (folder, bytes) in folders {
                let folder = folder.display().to_string();
                conn.execute(
                    "INSERT INTO files (path, name, size, is_dir, depth) VALUES (?, 'node_modules', 0, true, 1)",
                    duckdb::params![folder],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO files (path, name, size, is_dir, depth) VALUES (?, 'a.js', ?, false, 2)",
                    duckdb::params![format!("{folder}/a.js"), bytes],
                )
                .unwrap();
            }
            conn
        }

        fn targets() -> Vec<String> {
            vec!["node_modules".to_string()]
        }

        fn never_free(_: &Path) -> Usage {
            panic!("the fresh in-use check must not run here");
        }

        #[test]
        fn process_started_between_listing_and_delete_is_kept_and_nothing_is_touched() {
            for mode in [ApplyMode::Delete, ApplyMode::Trash] {
                let (_tmp, root) = temp_root();
                let nm = root.join("proj/node_modules");
                make_nm(&nm);
                fs::write(nm.join("a.js"), b"x").unwrap();
                // Listed while nothing ran there...
                let hit = plain_hit(&nm);
                // ...then a program starts with its working directory inside.
                let mut child = Child::sleeping_in(&nm);

                let applied =
                    apply(std::slice::from_ref(&hit), mode, &Exclusions::default()).unwrap();
                assert!(applied.handled.is_empty(), "{mode:?}");
                assert_eq!(applied.kept.len(), 1, "{mode:?}");
                assert_eq!(applied.kept[0].reason, KeepReason::InUse, "{mode:?}");
                assert!(
                    applied.kept[0]
                        .detail
                        .contains(&format!("sleep (pid {})", child.0.id())),
                    "{}",
                    applied.kept[0].detail
                );
                assert!(nm.join("a.js").exists(), "{mode:?}");

                // Only the permanent mode is run on to the end: a move would
                // put a folder in the real Trash.
                if mode == ApplyMode::Delete {
                    child.end();
                    let applied = apply(&[hit], mode, &Exclusions::default()).unwrap();
                    assert_eq!(applied.handled.len(), 1);
                    assert!(!nm.exists());
                }
            }
        }

        #[test]
        fn a_failed_fresh_check_keeps_the_path_in_both_modes() {
            for mode in [ApplyMode::Delete, ApplyMode::Trash] {
                let (_tmp, root) = temp_root();
                let nm = root.join("proj/node_modules");
                make_nm(&nm);
                fs::write(nm.join("a.js"), b"x").unwrap();
                let hit = plain_hit(&nm);
                let applied = apply_with(&[hit], mode, &Exclusions::default(), &|_| {
                    Usage::Unknown("injected failure".to_string())
                })
                .unwrap();
                assert!(applied.handled.is_empty(), "{mode:?}");
                assert_eq!(applied.kept[0].reason, KeepReason::InUseUnknown, "{mode:?}");
                assert!(applied.kept[0].detail.contains("injected failure"));
                assert!(nm.join("a.js").exists(), "{mode:?}");
            }
        }

        #[test]
        fn a_free_answer_lets_the_delete_go_on_and_is_asked_once_per_path() {
            let (_tmp, root) = temp_root();
            let mut hits = Vec::new();
            for n in 0..3 {
                let nm = root.join(format!("p{n}/node_modules"));
                make_nm(&nm);
                hits.push(plain_hit(&nm));
            }
            let asked = std::cell::RefCell::new(Vec::new());
            let applied = apply_with(&hits, ApplyMode::Delete, &Exclusions::default(), &|p| {
                asked.borrow_mut().push(p.to_path_buf());
                Usage::Free
            })
            .unwrap();
            assert_eq!(applied.handled.len(), 3);
            assert_eq!(asked.borrow().len(), 3);
        }

        #[test]
        fn link_checks_run_before_the_in_use_check() {
            let (_tmp, root) = temp_root();
            make_nm(&root.join("one/node_modules"));
            symlink(root.join("one"), root.join("alias")).unwrap();
            // Listed as a plain path, now behind a link: kept for that reason
            // without ever asking who uses it.
            let hit = plain_hit(&root.join("alias/node_modules"));
            let applied = apply_with(
                &[hit],
                ApplyMode::Delete,
                &Exclusions::default(),
                &never_free,
            )
            .unwrap();
            assert_eq!(applied.kept[0].reason, KeepReason::ChangedSinceListing);
        }

        #[test]
        fn a_candidate_behind_a_same_volume_link_is_checked_at_its_real_path() {
            let (_tmp, root) = temp_root();
            make_nm(&root.join("one/node_modules"));
            symlink(root.join("one"), root.join("alias")).unwrap();
            let via =
                match crate::keep::check(&root.join("alias/node_modules").display().to_string()) {
                    Checked::Clear { via: Some(via) } => via,
                    other => panic!("expected a same-volume link, got {other:?}"),
                };
            let hit = CleanupHit {
                link: Some(via.link),
                real_path: Some(via.real_path.clone()),
                ..plain_hit(&root.join("alias/node_modules"))
            };
            let asked = std::cell::RefCell::new(Vec::new());
            let applied = apply_with(&[hit], ApplyMode::Delete, &Exclusions::default(), &|p| {
                asked.borrow_mut().push(p.display().to_string());
                Usage::Free
            })
            .unwrap();
            assert_eq!(applied.handled.len(), 1);
            assert_eq!(*asked.borrow(), vec![via.real_path]);
        }

        #[test]
        fn listing_keeps_every_candidate_when_the_process_table_cannot_be_read() {
            let (_tmp, root) = temp_root();
            let a = root.join("a/node_modules");
            let b = root.join("b/node_modules");
            make_nm(&a);
            make_nm(&b);
            let conn = snapshot_of(&[(&a, 10), (&b, 20)]);
            let listing = list_with(&conn, &targets(), 10, &Exclusions::default(), &|| {
                Err(SnapshotError {
                    reason: "injected failure".to_string(),
                })
            })
            .unwrap();
            assert!(listing.hits.is_empty());
            assert_eq!(listing.kept.len(), 2);
            for kept in &listing.kept {
                assert_eq!(kept.reason, KeepReason::InUseUnknown);
                assert!(kept.detail.contains("injected failure"));
            }
        }

        #[test]
        fn listing_reads_the_process_table_once_for_all_candidates() {
            let (_tmp, root) = temp_root();
            let mut folders = Vec::new();
            for n in 0..5 {
                let nm = root.join(format!("p{n}/node_modules"));
                make_nm(&nm);
                folders.push(nm);
            }
            let conn = snapshot_of(&folders.iter().map(|f| (f.as_path(), 1)).collect::<Vec<_>>());
            let reads = std::cell::Cell::new(0);
            let listing = list_with(&conn, &targets(), 10, &Exclusions::default(), &|| {
                reads.set(reads.get() + 1);
                ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT)
            })
            .unwrap();
            assert_eq!(listing.hits.len(), 5);
            assert_eq!(reads.get(), 1);
        }

        #[test]
        fn listing_does_not_read_the_process_table_without_a_candidate() {
            let (_tmp, root) = temp_root();
            // No match at all.
            let empty = snapshot_of(&[]);
            let listing = list_with(&empty, &targets(), 10, &Exclusions::default(), &|| {
                panic!("no candidate, no process table")
            })
            .unwrap();
            assert!(listing.hits.is_empty() && listing.kept.is_empty());
            // A match that the link checks reject (the folder is gone).
            let gone = root.join("gone/node_modules");
            let conn = snapshot_of(&[(&gone, 5)]);
            let listing = list_with(&conn, &targets(), 10, &Exclusions::default(), &|| {
                panic!("the only path was already kept")
            })
            .unwrap();
            assert_eq!(listing.kept[0].reason, KeepReason::Unresolvable);
            assert_eq!(listing.not_inspected, NotInspectedCount::default());
        }

        #[test]
        fn an_in_use_path_does_not_use_up_the_limit() {
            let (_tmp, root) = temp_root();
            let big = root.join("big/node_modules");
            let small = root.join("small/node_modules");
            make_nm(&big);
            make_nm(&small);
            let conn = snapshot_of(&[(&big, 1000), (&small, 1)]);
            let _child = Child::sleeping_in(&big);
            let listing = list_with(&conn, &targets(), 1, &Exclusions::default(), &|| {
                ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT)
            })
            .unwrap();
            assert_eq!(listing.hits.len(), 1);
            assert_eq!(listing.hits[0].path, small.display().to_string());
            assert_eq!(listing.kept.len(), 1);
            assert_eq!(listing.kept[0].reason, KeepReason::InUse);
            assert_eq!(listing.kept[0].path, big.display().to_string());
        }

        fn list_now(conn: &Connection, limit: usize) -> Listing {
            list_with(conn, &targets(), limit, &Exclusions::default(), &|| {
                ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT)
            })
            .unwrap()
        }

        #[test]
        fn a_listed_candidate_carries_its_label_command_and_evidence() {
            let (_tmp, root) = temp_root();
            let nm = root.join("proj/node_modules");
            make_nm(&nm);
            let listing = list_now(&snapshot_of(&[(&nm, 10)]), 10);
            let rebuilt = listing.hits[0].rebuild.as_ref().expect("labelled");
            assert_eq!(rebuilt.label, crate::rebuild::Label::Rebuilt);
            assert_eq!(rebuilt.rebuild_command, "npm ci");
            assert!(rebuilt.evidence.contains("package-lock.json"));
            let json = serde_json::to_value(&listing.hits[0]).unwrap();
            assert_eq!(json["label"], "rebuilt");
            assert_eq!(json["rebuild_command"], "npm ci");
            assert!(json["evidence"].as_str().unwrap().contains("package.json"));
            // The fields that were there stay, flat.
            assert_eq!(json["category"], "node_modules");
            assert!(json["bytes"].is_u64());
        }

        #[test]
        fn a_folder_without_evidence_is_kept_and_does_not_use_up_the_limit() {
            let (_tmp, root) = temp_root();
            let bare = root.join("bare/node_modules");
            let real = root.join("real/node_modules");
            fs::create_dir_all(&bare).unwrap();
            make_nm(&real);
            let conn = snapshot_of(&[(&bare, 1000), (&real, 1)]);
            let listing = list_now(&conn, 1);
            assert_eq!(listing.hits.len(), 1);
            assert_eq!(listing.hits[0].path, real.display().to_string());
            assert_eq!(listing.kept.len(), 1);
            assert_eq!(listing.kept[0].reason, KeepReason::UnknownOrigin);
            assert_eq!(listing.kept[0].path, bare.display().to_string());
        }

        #[test]
        fn evidence_gone_between_listing_and_delete_keeps_the_path_in_both_modes() {
            for mode in [ApplyMode::Delete, ApplyMode::Trash] {
                for evidence in [
                    "proj/package-lock.json",
                    "proj/node_modules/.package-lock.json",
                ] {
                    let (_tmp, root) = temp_root();
                    let nm = root.join("proj/node_modules");
                    make_nm(&nm);
                    fs::write(nm.join("a.js"), b"x").unwrap();
                    let listing = list_now(&snapshot_of(&[(&nm, 10)]), 10);
                    assert_eq!(listing.hits.len(), 1);

                    fs::remove_file(root.join(evidence)).unwrap();

                    let applied = apply(&listing.hits, mode, &Exclusions::default()).unwrap();
                    assert!(applied.handled.is_empty(), "{mode:?} {evidence}");
                    assert_eq!(applied.kept.len(), 1, "{mode:?} {evidence}");
                    assert_eq!(applied.kept[0].reason, KeepReason::UnknownOrigin);
                    assert!(nm.join("a.js").exists(), "{mode:?} {evidence}");
                }
            }
        }

        #[test]
        fn a_hand_made_file_added_after_listing_keeps_the_path_in_both_modes() {
            for mode in [ApplyMode::Delete, ApplyMode::Trash] {
                let (_tmp, root) = temp_root();
                let nm = root.join("proj/node_modules");
                make_nm(&nm);
                let listing = list_now(&snapshot_of(&[(&nm, 10)]), 10);
                assert_eq!(listing.hits.len(), 1);

                // After the scan, somebody drops a database in.
                fs::write(nm.join("notes.sqlite"), b"mine").unwrap();

                let applied = apply(&listing.hits, mode, &Exclusions::default()).unwrap();
                assert!(applied.handled.is_empty(), "{mode:?}");
                assert_eq!(applied.kept[0].reason, KeepReason::NotRebuildable);
                assert!(applied.kept[0].detail.contains("notes.sqlite"));
                assert!(nm.join("notes.sqlite").exists(), "{mode:?}");
            }
        }

        #[test]
        fn the_evidence_is_checked_again_at_the_real_path_behind_a_link() {
            let (_tmp, root) = temp_root();
            make_nm(&root.join("one/node_modules"));
            symlink(root.join("one"), root.join("alias")).unwrap();
            let alias_nm = root.join("alias/node_modules");
            let conn = snapshot_of(&[(&alias_nm, 10)]);
            let listing = list_now(&conn, 10);
            assert_eq!(listing.hits.len(), 1, "{:?}", listing.kept);
            assert!(listing.hits[0].real_path.is_some());

            fs::remove_file(root.join("one/package-lock.json")).unwrap();
            let applied = apply(&listing.hits, ApplyMode::Delete, &Exclusions::default()).unwrap();
            assert_eq!(applied.kept[0].reason, KeepReason::UnknownOrigin);
            assert!(root.join("one/node_modules").exists());
        }

        #[test]
        fn the_evidence_check_runs_before_the_process_table_is_read_or_asked() {
            let (_tmp, root) = temp_root();
            let bare = root.join("bare/node_modules");
            fs::create_dir_all(&bare).unwrap();
            let conn = snapshot_of(&[(&bare, 10)]);
            // A listing that must not read the process table.
            let listing = list_with(&conn, &targets(), 10, &Exclusions::default(), &|| {
                panic!("the process table must not be read for a folder with no evidence")
            })
            .unwrap();
            assert_eq!(listing.kept[0].reason, KeepReason::UnknownOrigin);
            // A delete that must not ask who uses the path.
            let applied = apply_with(
                &[plain_hit(&bare)],
                ApplyMode::Delete,
                &Exclusions::default(),
                &never_free,
            )
            .unwrap();
            assert_eq!(applied.kept[0].reason, KeepReason::UnknownOrigin);
            assert!(bare.exists());
        }

        fn rules(root: &Path, flags: &[&str]) -> Exclusions {
            let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
            Exclusions::load_from(Some(root), Some(root), &flags).unwrap()
        }

        #[test]
        fn ignore_file_added_after_listing_is_honoured_before_the_delete() {
            let (_tmp, root) = temp_root();
            make_nm(&root.join("proj/node_modules"));
            let before = rules(&root, &[]);
            assert!(before.is_empty());
            let hits = [plain_hit(&root.join("proj/node_modules"))];

            fs::write(root.join(".diskyignore"), "proj\n").unwrap();
            for mode in [ApplyMode::Delete, ApplyMode::Trash] {
                let applied = apply(&hits, mode, &before).unwrap();
                assert!(applied.handled.is_empty(), "{mode:?}");
                assert_eq!(applied.kept[0].reason, KeepReason::Excluded, "{mode:?}");
                assert!(root.join("proj/node_modules").exists(), "{mode:?}");
            }
        }

        #[test]
        fn listing_and_the_check_on_disk_agree_on_case() {
            let (_tmp, root) = temp_root();
            let a = root.join("proj/node_modules");
            fs::create_dir_all(a.join("pkg/PRECIOUS")).unwrap();
            let conn = snapshot_of(&[(&a, 10)]);
            conn.execute(
                "INSERT INTO files (path, name, size, is_dir, depth) VALUES (?, 'PRECIOUS', 0, true, 3)",
                duckdb::params![a.join("pkg/PRECIOUS").display().to_string()],
            )
            .unwrap();
            let r = rules(&root, &["Precious"]);
            // The snapshot query keeps it ...
            let listing = list_with(&conn, &targets(), 10, &r, &|| {
                ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT)
            })
            .unwrap();
            assert!(listing.hits.is_empty(), "{:?}", listing.hits);
            assert_eq!(listing.kept[0].reason, KeepReason::Excluded);
            // ... and so does the walk on disk, right before a delete.
            let applied = apply(&[plain_hit(&a)], ApplyMode::Delete, &r).unwrap();
            assert!(applied.handled.is_empty());
            assert_eq!(applied.kept[0].reason, KeepReason::Excluded);
            assert!(a.join("pkg/PRECIOUS").exists());
        }

        #[test]
        fn listing_reads_a_file_between_the_root_and_the_candidate_once_and_looks_inside() {
            let (_tmp, root) = temp_root();
            let a = root.join("proj/node_modules");
            let b = root.join("proj/inner/node_modules");
            let c = root.join("other/node_modules");
            for d in [&a, &b, &c] {
                make_nm(d);
            }
            // One candidate holds a folder that only `proj/.diskyignore` names.
            fs::create_dir_all(a.join("pkg/Precious")).unwrap();
            fs::write(root.join("proj/.diskyignore"), "Precious\n").unwrap();
            let conn = snapshot_of(&[(&a, 10), (&b, 20), (&c, 30)]);
            conn.execute(
                "INSERT INTO files (path, name, size, is_dir, depth) VALUES (?, 'Precious', 0, true, 3)",
                duckdb::params![a.join("pkg/Precious").display().to_string()],
            )
            .unwrap();
            let listing = list_with(&conn, &targets(), 10, &rules(&root, &[]), &|| {
                ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT)
            })
            .unwrap();
            let mut listed: Vec<_> = listing.hits.iter().map(|h| h.path.clone()).collect();
            listed.sort();
            let mut expected = vec![c.display().to_string(), b.display().to_string()];
            expected.sort();
            assert_eq!(listed, expected, "kept: {:?}", listing.kept);
            assert_eq!(listing.kept.len(), 1);
            assert_eq!(listing.kept[0].reason, KeepReason::Excluded);
            assert_eq!(listing.kept[0].path, a.display().to_string());
        }

        #[test]
        fn file_between_the_root_and_the_candidate_added_after_listing_is_honoured() {
            let (_tmp, root) = temp_root();
            make_nm(&root.join("proj/node_modules"));
            make_nm(&root.join("other/node_modules"));
            let r = rules(&root, &[]);
            let hits = [
                plain_hit(&root.join("proj/node_modules")),
                plain_hit(&root.join("other/node_modules")),
            ];
            fs::write(root.join("proj/.diskyignore"), "node_modules\n").unwrap();
            let applied = apply(&hits, ApplyMode::Delete, &r).unwrap();
            assert_eq!(applied.kept.len(), 1, "{:?}", applied.kept);
            assert_eq!(applied.kept[0].reason, KeepReason::Excluded);
            assert!(root.join("proj/node_modules").exists());
            assert!(!root.join("other/node_modules").exists());
        }

        #[test]
        fn file_between_that_is_broken_at_delete_time_keeps_only_the_candidates_under_it() {
            let (_tmp, root) = temp_root();
            make_nm(&root.join("proj/node_modules"));
            make_nm(&root.join("other/node_modules"));
            let r = rules(&root, &[]);
            let hits = [
                plain_hit(&root.join("proj/node_modules")),
                plain_hit(&root.join("other/node_modules")),
            ];
            fs::write(root.join("proj/.diskyignore"), "*.log\n").unwrap();
            let applied = apply(&hits, ApplyMode::Delete, &r).unwrap();
            assert_eq!(applied.kept.len(), 1, "{:?}", applied.kept);
            assert_eq!(applied.kept[0].reason, KeepReason::Unresolvable);
            assert!(root.join("proj/node_modules").exists());
            assert!(!root.join("other/node_modules").exists(), "the run goes on");
        }

        #[test]
        fn excluded_folder_created_inside_a_candidate_after_listing_keeps_it() {
            let (_tmp, root) = temp_root();
            make_nm(&root.join("proj/node_modules"));
            let r = rules(&root, &["Precious"]);
            let hits = [plain_hit(&root.join("proj/node_modules"))];
            fs::create_dir_all(root.join("proj/node_modules/x/Precious")).unwrap();
            let applied = apply(&hits, ApplyMode::Delete, &r).unwrap();
            assert!(applied.handled.is_empty());
            assert_eq!(applied.kept[0].reason, KeepReason::Excluded);
            assert!(root.join("proj/node_modules/x/Precious").exists());
        }

        #[test]
        fn ignore_file_that_becomes_unreadable_stops_every_later_delete() {
            let (_tmp, root) = temp_root();
            make_nm(&root.join("a/node_modules"));
            make_nm(&root.join("b/node_modules"));
            let r = rules(&root, &[]);
            fs::write(root.join(".diskyignore"), "*\n").unwrap();
            let hits = [
                plain_hit(&root.join("a/node_modules")),
                plain_hit(&root.join("b/node_modules")),
            ];
            let applied = apply(&hits, ApplyMode::Delete, &r).unwrap();
            assert!(applied.handled.is_empty());
            assert_eq!(applied.kept.len(), 2);
            assert!(root.join("a/node_modules").exists() && root.join("b/node_modules").exists());
        }

        /// Runs real git in `cwd` with a HOME and config of its own.
        fn git(home: &Path, cwd: &Path, args: &[&str]) {
            fs::create_dir_all(home).unwrap();
            fs::write(
                home.join(".gitconfig"),
                format!(
                    "[user]\n\tname = t\n\temail = t@example.com\n[init]\n\tdefaultBranch = main\n{}",
                    crate::git_check::test_git::QUIET_CONFIG
                ),
            )
            .unwrap();
            let out = crate::git_check::test_git::command()
                .args(args)
                .current_dir(cwd)
                .env("HOME", home)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        fn free(_: &Path) -> Usage {
            Usage::Free
        }

        #[test]
        fn file_added_to_git_between_listing_and_delete_is_kept_in_both_modes() {
            for mode in [ApplyMode::Delete, ApplyMode::Trash] {
                let (_tmp, root) = temp_root();
                let home = root.join("home");
                let repo = root.join("repo");
                let nm = repo.join("node_modules");
                make_nm(&nm);
                git(&home, &repo, &["init", "-q"]);
                fs::write(nm.join("a.js"), b"x").unwrap();
                // Listed while nothing in it was tracked...
                let hit = plain_hit(&nm);
                // ...then the user adds a file to git.
                git(&home, &repo, &["add", "node_modules/a.js"]);

                let applied =
                    apply_with(&[hit], mode, &Exclusions::default(), &|_| Usage::Free).unwrap();
                assert!(applied.handled.is_empty(), "{mode:?}");
                assert_eq!(applied.kept.len(), 1, "{mode:?}");
                assert_eq!(applied.kept[0].reason, KeepReason::GitTracked, "{mode:?}");
                assert!(
                    applied.kept[0].detail.contains("node_modules/a.js"),
                    "{}",
                    applied.kept[0].detail
                );
                assert!(nm.join("a.js").exists(), "{mode:?}");
            }
        }

        #[test]
        fn git_is_asked_before_the_process_table_and_unknown_is_kept() {
            let (_tmp, root) = temp_root();
            let repo = root.join("repo");
            let nm = repo.join("node_modules");
            make_nm(&nm);
            git(&root.join("home"), &repo, &["init", "-q"]);
            fs::write(nm.join("a.js"), b"x").unwrap();
            let broken = GitCheck::with_program("/nonexistent/git");
            for mode in [ApplyMode::Delete, ApplyMode::Trash] {
                // The cheaper check answers first: the process table is not read.
                let applied = apply_with_git(
                    &[plain_hit(&nm)],
                    mode,
                    &Exclusions::default(),
                    &never_free,
                    &broken,
                )
                .unwrap();
                assert_eq!(applied.kept[0].reason, KeepReason::GitUnknown, "{mode:?}");
                assert!(applied.kept[0].detail.contains("not installed"));
                assert!(nm.join("a.js").exists(), "{mode:?}");
            }
        }

        #[test]
        fn candidate_behind_a_same_volume_link_is_checked_at_its_real_repository() {
            let (_tmp, root) = temp_root();
            let repo = root.join("repo");
            make_nm(&repo.join("proj/node_modules"));
            git(&root.join("home"), &repo, &["init", "-q"]);
            fs::write(repo.join("proj/node_modules/a.js"), b"x").unwrap();
            git(&root.join("home"), &repo, &["add", "proj"]);
            // The link sits outside any repository; the target is inside one.
            fs::create_dir_all(root.join("plain")).unwrap();
            symlink(repo.join("proj"), root.join("plain/proj")).unwrap();
            let via = match crate::keep::check(
                &root.join("plain/proj/node_modules").display().to_string(),
            ) {
                Checked::Clear { via: Some(via) } => via,
                other => panic!("expected a same-volume link, got {other:?}"),
            };
            let hit = CleanupHit {
                link: Some(via.link),
                real_path: Some(via.real_path),
                ..plain_hit(&root.join("plain/proj/node_modules"))
            };
            let applied =
                apply_with(&[hit], ApplyMode::Delete, &Exclusions::default(), &free).unwrap();
            assert_eq!(applied.kept[0].reason, KeepReason::GitTracked);
            assert!(repo.join("proj/node_modules/a.js").exists());
        }

        #[test]
        fn listing_keeps_tracked_candidates_and_does_not_let_them_use_up_the_limit() {
            let (_tmp, root) = temp_root();
            let repo = root.join("repo");
            let big = repo.join("big/node_modules");
            let small = repo.join("small/node_modules");
            make_nm(&big);
            make_nm(&small);
            git(&root.join("home"), &repo, &["init", "-q"]);
            fs::write(big.join("t.js"), b"x").unwrap();
            fs::write(small.join("u.js"), b"x").unwrap();
            git(&root.join("home"), &repo, &["add", "big"]);
            let conn = snapshot_of(&[(&big, 1000), (&small, 1)]);
            let listing = list_with(&conn, &targets(), 1, &Exclusions::default(), &|| {
                ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT)
            })
            .unwrap();
            assert_eq!(listing.hits.len(), 1);
            assert_eq!(listing.hits[0].path, small.display().to_string());
            assert_eq!(listing.kept.len(), 1);
            assert_eq!(listing.kept[0].reason, KeepReason::GitTracked);
            assert_eq!(listing.kept[0].path, big.display().to_string());
        }

        #[test]
        fn listing_with_a_broken_git_keeps_candidates_in_repositories_only() {
            let (_tmp, root) = temp_root();
            let repo = root.join("repo");
            let inside = repo.join("a/node_modules");
            let outside = root.join("plain/node_modules");
            make_nm(&inside);
            make_nm(&outside);
            git(&root.join("home"), &repo, &["init", "-q"]);
            let conn = snapshot_of(&[(&inside, 20), (&outside, 10)]);
            let broken = GitCheck::with_program("/nonexistent/git");
            let listing = list_with_git(
                &conn,
                &targets(),
                10,
                &Exclusions::default(),
                &|| ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT),
                &broken,
            )
            .unwrap();
            // No repository above: git is not needed, so the answer is still free.
            assert_eq!(listing.hits.len(), 1);
            assert_eq!(listing.hits[0].path, outside.display().to_string());
            assert_eq!(listing.kept.len(), 1);
            assert_eq!(listing.kept[0].reason, KeepReason::GitUnknown);
        }

        #[test]
        fn git_is_asked_once_per_repository_for_the_whole_listing() {
            let (_tmp, root) = temp_root();
            let repo = root.join("repo");
            git(&root.join("home"), &root, &["init", "-q", "repo"]);
            let mut folders = Vec::new();
            for n in 0..5 {
                let nm = repo.join(format!("p{n}/node_modules"));
                make_nm(&nm);
                folders.push(nm);
            }
            let log = root.join("calls.log");
            let wrapper = root.join("counting-git");
            fs::write(
                &wrapper,
                format!(
                    "#!/bin/sh\necho call >> {}\nexec git \"$@\"\n",
                    log.display()
                ),
            )
            .unwrap();
            fs::set_permissions(
                &wrapper,
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            )
            .unwrap();
            let conn = snapshot_of(&folders.iter().map(|f| (f.as_path(), 1)).collect::<Vec<_>>());
            let listing = list_with_git(
                &conn,
                &targets(),
                10,
                &Exclusions::default(),
                &|| ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT),
                &GitCheck::with_program(&wrapper),
            )
            .unwrap();
            assert_eq!(listing.hits.len(), 5);
            assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
        }

        /// A Gradle `build` with the evidence gradle made it: `build.gradle`
        /// beside it, `classes/` inside.
        fn make_build(build: &Path) {
            fs::create_dir_all(build.join("classes")).unwrap();
            let project = build.parent().unwrap();
            fs::write(project.join("build.gradle"), b"plugins {}").unwrap();
            fs::write(build.join("classes/Main.class"), b"x").unwrap();
        }

        fn list_in_repo(conn: &Connection) -> Listing {
            list_with(conn, &targets(), 10, &Exclusions::default(), &|| {
                ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT)
            })
            .unwrap()
        }

        #[test]
        fn an_untracked_build_that_git_does_not_ignore_is_kept_as_unknown_despite_the_evidence() {
            let (_tmp, root) = temp_root();
            let repo = root.join("repo");
            make_build(&repo.join("build"));
            git(&root.join("home"), &repo, &["init", "-q"]);
            let conn = snapshot_of(&[(&repo.join("build"), 10)]);
            let listing = list_in_repo(&conn);
            assert!(listing.hits.is_empty(), "{:?}", listing.hits);
            assert_eq!(listing.kept.len(), 1);
            assert_eq!(listing.kept[0].reason, KeepReason::UnknownOrigin);
            assert_eq!(listing.kept[0].label, Some(rebuild::Label::Unknown));
            assert!(
                listing.kept[0]
                    .detail
                    .contains("neither tracks nor ignores"),
                "{}",
                listing.kept[0].detail
            );
        }

        #[test]
        fn a_build_git_ignores_is_rebuilt_only_because_of_its_evidence() {
            let (_tmp, root) = temp_root();
            let repo = root.join("repo");
            make_build(&repo.join("build"));
            fs::write(repo.join(".gitignore"), "build/\n").unwrap();
            git(&root.join("home"), &repo, &["init", "-q"]);
            let conn = snapshot_of(&[(&repo.join("build"), 10)]);
            let listing = list_in_repo(&conn);
            assert_eq!(listing.hits.len(), 1, "{:?}", listing.kept);
            assert_eq!(
                listing.hits[0].rebuild.as_ref().unwrap().rebuild_command,
                "gradle build"
            );

            // Ignored but without the evidence: still unknown.
            fs::remove_dir_all(repo.join("build/classes")).unwrap();
            let listing = list_in_repo(&conn);
            assert!(listing.hits.is_empty());
            assert_eq!(listing.kept[0].reason, KeepReason::UnknownOrigin);
        }

        #[test]
        fn a_new_untracked_file_in_build_after_listing_keeps_it_in_both_modes() {
            for mode in [ApplyMode::Delete, ApplyMode::Trash] {
                let (_tmp, root) = temp_root();
                let repo = root.join("repo");
                make_build(&repo.join("build"));
                fs::write(repo.join(".gitignore"), "build/\n").unwrap();
                git(&root.join("home"), &repo, &["init", "-q"]);
                let conn = snapshot_of(&[(&repo.join("build"), 10)]);
                let listing = list_in_repo(&conn);
                assert_eq!(listing.hits.len(), 1, "{mode:?}");
                // The ignore line goes away after listing: the folder is now work git sees.
                fs::write(repo.join(".gitignore"), "").unwrap();
                let applied =
                    apply_with(&listing.hits, mode, &Exclusions::default(), &free).unwrap();
                assert!(applied.handled.is_empty(), "{mode:?}");
                assert_eq!(
                    applied.kept[0].reason,
                    KeepReason::UnknownOrigin,
                    "{mode:?}"
                );
                assert!(repo.join("build/classes/Main.class").exists(), "{mode:?}");
            }
        }

        #[test]
        fn a_build_whose_files_are_all_tracked_or_outside_a_repository_is_not_kept_for_git() {
            let (_tmp, root) = temp_root();
            // No repository above.
            make_build(&root.join("plain/build"));
            let conn = snapshot_of(&[(&root.join("plain/build"), 10)]);
            assert_eq!(list_in_repo(&conn).hits.len(), 1);
            // A node_modules next to unignored work is not asked (its evidence is
            // a file only npm writes).
            let repo = root.join("repo");
            make_nm(&repo.join("node_modules"));
            git(&root.join("home"), &repo, &["init", "-q"]);
            let conn = snapshot_of(&[(&repo.join("node_modules"), 10)]);
            assert_eq!(list_in_repo(&conn).hits.len(), 1);
        }

        #[test]
        fn git_that_cannot_answer_keeps_a_generic_folder_in_a_repository() {
            let (_tmp, root) = temp_root();
            let repo = root.join("repo");
            make_build(&repo.join("build"));
            git(&root.join("home"), &repo, &["init", "-q"]);
            let broken = GitCheck::with_program("/nonexistent/git");
            let conn = snapshot_of(&[(&repo.join("build"), 10)]);
            let listing = list_with_git(
                &conn,
                &targets(),
                10,
                &Exclusions::default(),
                &|| ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT),
                &broken,
            )
            .unwrap();
            assert!(listing.hits.is_empty());
            assert_eq!(listing.kept[0].reason, KeepReason::GitUnknown);
        }

        /// A plain folder swapped for a link to another volume between listing
        /// and delete (Linux: /dev/shm is a second device).
        #[cfg(target_os = "linux")]
        #[test]
        fn plain_folder_swapped_for_a_link_to_another_volume_is_skipped() {
            let (_tmp, root) = temp_root();
            let shm = Path::new("/dev/shm");
            let Some(vol2) = shm
                .is_dir()
                .then(|| tempfile::tempdir_in(shm).ok())
                .flatten()
            else {
                eprintln!("SKIP: /dev/shm is not available");
                return;
            };
            if fs::metadata(vol2.path()).unwrap().dev() == fs::metadata(&root).unwrap().dev() {
                eprintln!("SKIP: /dev/shm and the temp dir are on the same device");
                return;
            }
            fs::write(vol2.path().join("precious.txt"), b"keep me").unwrap();
            make_nm(&root.join("proj/node_modules"));
            let hit = plain_hit(&root.join("proj/node_modules"));

            fs::remove_dir_all(root.join("proj/node_modules")).unwrap();
            symlink(vol2.path(), root.join("proj/node_modules")).unwrap();

            for mode in [ApplyMode::Delete, ApplyMode::Trash] {
                let applied =
                    apply(std::slice::from_ref(&hit), mode, &Exclusions::default()).unwrap();
                assert!(applied.handled.is_empty(), "{mode:?}");
                assert_eq!(
                    applied.kept[0].reason,
                    KeepReason::LinkToOtherVolume,
                    "{mode:?}"
                );
                assert!(vol2.path().join("precious.txt").exists(), "{mode:?}");
            }
        }
    }

    #[test]
    fn is_protected_passes_real_dev_dirs() {
        // These are the common-case targets we DO want to clean.
        assert!(!is_protected("/Users/me/src/myapp/target"));
        assert!(!is_protected("/Users/me/src/myapp/node_modules"));
        assert!(!is_protected("/Users/me/src/myapp/.venv"));
        assert!(!is_protected("/Users/me/src/myapp/build"));
        assert!(!is_protected("/Users/me/src/myapp/dist"));
    }
}

/// Candidates and kept paths for one cleanup listing.
#[derive(Debug, Clone)]
pub struct Listing {
    /// Paths cleanup would delete or move, biggest first, at most `limit`.
    pub hits: Vec<CleanupHit>,
    /// Paths skipped by [`keep::check`] or because a process uses them. They
    /// do not count against `limit`.
    pub kept: Vec<Kept>,
    /// Processes that refused to be inspected when the listing looked at the
    /// process table. All zero when no candidate needed that look.
    pub not_inspected: NotInspectedCount,
    /// What the listed folders are expected to free, together and by category,
    /// measured on disk when listing (see [`Expected`]).
    pub expected: Expected,
    /// The measurement behind `expected`, kept so a caller can ask what any
    /// subset of the candidates frees together (see [`ListingMeasure`]).
    /// `None` when nothing was measured.
    pub measure: Option<ListingMeasure>,
}

/// The one [`Measured`] of a listing and where each listed folder is in it.
#[derive(Debug, Clone)]
pub struct ListingMeasure {
    pub measured: std::sync::Arc<Measured>,
    /// `position[k]` is the index of `hits[k]` in `measured`.
    pub position: Vec<usize>,
}

/// Put `hits` in the order of [`sort_hits`], and `position` with them.
pub(crate) fn sort_hits_with_positions(
    hits: Vec<CleanupHit>,
    position: Vec<usize>,
) -> (Vec<CleanupHit>, Vec<usize>) {
    let mut paired: Vec<(CleanupHit, usize)> = hits.into_iter().zip(position).collect();
    paired.sort_by(|a, b| hit_order(&a.0, &b.0));
    paired.into_iter().unzip()
}

/// How many processes could not be inspected for the in-use check (see
/// [`crate::in_use`]). A folder used only by such a process is not seen as in
/// use, so the caller says so when `own` is not zero: those are processes of
/// the user running cleanup. The other users' ones are expected without root
/// and are only counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotInspectedCount {
    pub own: usize,
    pub other: usize,
}

impl NotInspectedCount {
    pub(crate) fn of(snapshot: &ProcessSnapshot) -> Self {
        let own = snapshot.not_inspected.iter().filter(|n| n.own).count();
        NotInspectedCount {
            own,
            other: snapshot.not_inspected.len() - own,
        }
    }
}

/// Where the listing gets its one look at the process table.
pub type SnapshotSource<'a> = dyn Fn() -> Result<ProcessSnapshot, SnapshotError> + 'a;

/// A fresh answer, for one path, to "does a process use this right now?".
pub type FreshCheck<'a> = dyn Fn(&Path) -> Usage + 'a;

/// Matches in the snapshot, biggest first, cut at `limit`. Reads only the
/// snapshot: it does not look at the filesystem, so it says nothing about
/// whether a path is safe to delete. `disky cleanup` uses [`list`].
pub fn scan(conn: &Connection, targets: &[String], limit: usize) -> Result<Vec<CleanupHit>> {
    let mut out = find_all(conn, targets)?;
    out.truncate(limit);
    Ok(out)
}

/// Snapshot matches, biggest first, each run through [`keep::check`] (links),
/// the exclusions (`.diskyignore`, `--exclude`), then the git check ([`crate::git_check`]: tracked files, a repository
/// inside), then the in-use check. The git check goes before the process
/// table because it is far cheaper (a few ms against a full process read)
/// and its answer does not change from one minute to the next; every check
/// must pass, so the order never changes what is deleted, only which reason
/// is reported first. Kept paths go to `kept`; `limit` counts
/// candidates only, so a kept path never hides a valid one. The walk stops once
/// `limit` candidates are found, so `kept` holds the kept paths bigger than
/// the smallest candidate listed.
///
/// The process table is read once for all candidates, and only when a
/// candidate got past the link checks.
pub fn list(
    conn: &Connection,
    targets: &[String],
    limit: usize,
    rules: &Exclusions,
) -> Result<Listing> {
    list_with(conn, targets, limit, rules, &|| {
        ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT)
    })
}

/// [`list`] with the process snapshot supplied, so tests can make it fail.
/// When it fails, every candidate is kept as `in_use_unknown`.
pub fn list_with(
    conn: &Connection,
    targets: &[String],
    limit: usize,
    rules: &Exclusions,
    take_snapshot: &SnapshotSource<'_>,
) -> Result<Listing> {
    list_with_git(conn, targets, limit, rules, take_snapshot, &GitCheck::new())
}

/// [`list_with`] with the git program supplied, so tests can break it.
pub fn list_with_git(
    conn: &Connection,
    targets: &[String],
    limit: usize,
    rules: &Exclusions,
    take_snapshot: &SnapshotSource<'_>,
    git: &GitCheck,
) -> Result<Listing> {
    let mut listing = Listing {
        hits: Vec::new(),
        kept: Vec::new(),
        not_inspected: NotInspectedCount::default(),
        expected: Expected::default(),
        measure: None,
    };
    let mut snapshot: Option<Result<ProcessSnapshot, SnapshotError>> = None;
    let excluded_dirs = excluded_dirs_in_snapshot(conn, rules)?;
    let mut folder_files = FolderCache::default();
    // The snapshot's hand-made files, read once, and only if a candidate gets
    // this far.
    let mut hand_made: Option<rebuild::UserDataIndex> = None;
    let all = find_all(conn, targets)?;
    let mut git_answers = Lookahead::new(
        git,
        all.iter().map(|h| h.path.clone().into()).collect(),
        git_check::DEFAULT_TIMEOUT,
    );
    // `build` and `dist` are also asked what git neither tracks nor ignores
    // (see `rebuild`), in batches like the tracked-files question; the other
    // names are not asked, so their paths are not in this list.
    let generic: Vec<usize> = (0..all.len())
        .filter(|i| rebuild::is_generic_name(Path::new(&all[*i].path)))
        .collect();
    let mut unignored_answers = Lookahead::new_unignored(
        git,
        generic
            .iter()
            .map(|i| all[*i].path.clone().into())
            .collect(),
        git_check::DEFAULT_TIMEOUT,
    );
    for (index, mut hit) in all.into_iter().enumerate() {
        if listing.hits.len() >= limit {
            break;
        }
        match keep::check(&hit.path) {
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
        let under =
            |extra: &Exclusions, candidate: &Path| excluded_dir_under(conn, extra, candidate);
        if let Some(kept) = keep::check_excluded_cached(
            &hit.path,
            hit.real_path.as_deref(),
            rules,
            &mut folder_files,
            Below::Listed(&excluded_dirs, &under),
        ) {
            listing.kept.push(kept);
            continue;
        }
        // Is there evidence a tool rebuilds it? A few `stat` calls: before git
        // and the process table, which cost a process each.
        if hand_made.is_none() {
            hand_made = Some(rebuild::UserDataIndex::load(conn)?);
        }
        let index_of_hand_made = hand_made.as_ref().expect("loaded just above");
        match rebuild::judge(
            &hit.path,
            Path::new(checked_path(&hit)),
            UserData::Snapshot(index_of_hand_made),
        ) {
            Verdict::Rebuilt(rebuilt) => hit.rebuild = Some(rebuilt),
            Verdict::Keep(kept) => {
                listing.kept.push(kept);
                continue;
            }
        }
        let finding = git_answers.finding(index, limit - listing.hits.len());
        if let Some(kept) = keep::from_git(&hit.path, finding) {
            listing.kept.push(kept);
            continue;
        }
        if let Ok(slot) = generic.binary_search(&index) {
            let finding = unignored_answers.finding(slot, limit - listing.hits.len());
            if let Some(kept) = keep::from_git(&hit.path, finding) {
                listing.kept.push(kept);
                continue;
            }
        }
        let taken = snapshot.get_or_insert_with(|| {
            let taken = take_snapshot();
            if let Ok(s) = &taken {
                listing.not_inspected = NotInspectedCount::of(s);
            }
            taken
        });
        let usage = match taken {
            Ok(s) => s.check(Path::new(checked_path(&hit))),
            Err(e) => Usage::Unknown(e.reason.clone()),
        };
        match keep::from_usage(&hit.path, usage) {
            Some(kept) => listing.kept.push(kept),
            None => listing.hits.push(hit),
        }
    }
    // The snapshot says what the files claim. What deleting the folders gives
    // back is read from the disk now, for the candidates only (never for what
    // was kept, and never during the scan), all as one set.
    let measured = measure_hits(&listing.hits);
    for (i, hit) in listing.hits.iter_mut().enumerate() {
        hit.expected_freed_bytes = measured.alone(i).ok().and_then(|u| u.freed);
    }
    let positions: Vec<usize> = (0..listing.hits.len()).collect();
    listing.expected = Expected::together(&listing.hits, &measured, &positions);
    let (hits, position) = sort_hits_with_positions(std::mem::take(&mut listing.hits), positions);
    listing.hits = hits;
    listing.measure = Some(ListingMeasure {
        measured: std::sync::Arc::new(measured),
        position,
    });
    Ok(listing)
}

/// The path the in-use check looks at: where the candidate really is, when it
/// goes through a same-volume link.
pub(crate) fn checked_path(hit: &CleanupHit) -> &str {
    hit.real_path.as_deref().unwrap_or(&hit.path)
}

/// Folders in the snapshot whose basename matches a name rule of the run, so
/// a candidate that holds one can be kept without walking the disk at listing
/// time. Every folder is read and the rule itself decides (case-insensitive,
/// scoped), so the listing and the check on disk cannot disagree.
fn excluded_dirs_in_snapshot(conn: &Connection, rules: &Exclusions) -> Result<Vec<ExcludeHit>> {
    if !rules.has_name_rules() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare("SELECT path FROM files WHERE is_dir")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for path in rows {
        if let Some(hit) = rules.name_rule_matches_dir(Path::new(&path?)) {
            out.push(hit);
        }
    }
    Ok(out)
}

/// The same for the rules of ONE candidate that the run does not have: the
/// `.diskyignore` of folders between the scan root and the candidate. Looks
/// only at the folders under the candidate.
fn excluded_dir_under(
    conn: &Connection,
    extra: &Exclusions,
    candidate: &Path,
) -> Result<Option<ExcludeHit>, String> {
    if !extra.has_name_rules() {
        return Ok(None);
    }
    let prefix = format!("{}/", candidate.display());
    let mut stmt = conn
        .prepare("SELECT path FROM files WHERE is_dir AND starts_with(path, ?)")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([prefix], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    for path in rows {
        let path = path.map_err(|e| e.to_string())?;
        if let Some(hit) = extra.name_rule_matches_dir(Path::new(&path)) {
            return Ok(Some(hit));
        }
    }
    Ok(None)
}

fn find_all(conn: &Connection, targets: &[String]) -> Result<Vec<CleanupHit>> {
    let pairs = basenames_for(targets);
    if pairs.is_empty() {
        return Ok(vec![]);
    }

    let basenames: Vec<String> = pairs.iter().map(|(_, b)| (*b).to_string()).collect();
    let placeholders: Vec<String> = (0..basenames.len()).map(|_| "?".to_string()).collect();

    // History (kept for context):
    //   v1: `LEFT JOIN files f ON f.path LIKE (t.path || '/%')` — 79 s on a
    //       1.77 M-row snapshot. DuckDB planned a nested-loop join with
    //       per-row LIKE evaluation.
    //   v2: materialise target dirs in Rust, then issue ONE aggregation
    //       query per target with a path-range predicate. Better than v1
    //       but still O(N_targets × N_files / zone_maps): on real macOS
    //       homes with thousands of `target` / `node_modules` dirs the
    //       per-query overhead (DuckDB statement dispatch, FFI round-trip)
    //       dominates and the whole call lands at 79–250 s.
    //   v3 (this): one grouped query. Stash target dirs in a temporary
    //       table (DuckDB then computes its zone maps) and let the planner
    //       fuse them with `files` via a single range-join + GROUP BY.
    //       Brings 79 s → < 1 s on a 1 M-row synthetic snapshot.
    //
    // We materialise target dirs into a TEMP table (instead of an inline
    // VALUES list) for two reasons: (a) the protected-path filter is
    // applied in Rust, which is simpler than encoding 14 `NOT path LIKE`
    // predicates in SQL; (b) DuckDB can build zone maps on the temp table,
    // which the IEJoin planner exploits.
    let target_sql = format!(
        "SELECT path, name FROM files WHERE is_dir AND name IN ({})",
        placeholders.join(",")
    );
    let target_params: Vec<duckdb::types::Value> = basenames
        .iter()
        .map(|b| duckdb::types::Value::Text(b.clone()))
        .collect();
    let target_refs: Vec<&dyn duckdb::ToSql> = target_params
        .iter()
        .map(|v| v as &dyn duckdb::ToSql)
        .collect();
    let mut stmt = conn.prepare(&target_sql)?;
    let target_rows = stmt.query_map(target_refs.as_slice(), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    // Drop protected paths (cargo registry, node module sources, OS caches,
    // etc.). See ALWAYS_SKIP_SUBSTRINGS for the full list + rationale.
    let target_dirs: Vec<(String, String)> = target_rows
        .flatten()
        .filter(|(p, _)| !is_protected(p))
        .collect();
    drop(stmt);

    if target_dirs.is_empty() {
        return Ok(vec![]);
    }

    // Stage 2: materialise (path, lo, hi, name) into a temp table.
    // We pre-compute the [lo, hi) range bounds so the join predicate is
    // pure scalar (no string concatenation per-row).
    conn.execute_batch(
        "DROP TABLE IF EXISTS _cleanup_targets;
         CREATE TEMP TABLE _cleanup_targets (
             path TEXT NOT NULL,
             lo   TEXT NOT NULL,
             hi   TEXT NOT NULL,
             name TEXT NOT NULL
         );",
    )?;
    // Multi-row INSERT, not an Appender: DuckDB refuses Appender writes on a
    // read-only database even for a TEMP table, and snapshots open read-only.
    for chunk in target_dirs.chunks(200) {
        let placeholders = vec!["(?, ?, ?, ?)"; chunk.len()].join(", ");
        let mut values: Vec<String> = Vec::with_capacity(chunk.len() * 4);
        for (path, name) in chunk {
            values.push(path.clone());
            values.push(format!("{}/", path));
            values.push(format!("{}0", path));
            values.push(name.clone());
        }
        conn.execute(
            &format!("INSERT INTO _cleanup_targets VALUES {placeholders}"),
            duckdb::params_from_iter(values.iter()),
        )?;
    }

    // Stage 3: one grouped range-join. DuckDB plans this as an IEJoin
    // (inequality join), which is roughly linear in N_files + N_targets.
    let mut grouped = conn.prepare(
        "SELECT t.path,
                t.name,
                COALESCE(SUM(f.size), 0) AS bytes,
                COUNT(f.path)             AS files
         FROM _cleanup_targets t
         LEFT JOIN files f
           ON f.is_dir = false
          AND f.path >= t.lo
          AND f.path <  t.hi
         GROUP BY t.path, t.name",
    )?;
    let basename_to_category: std::collections::HashMap<&'static str, &'static str> =
        pairs.iter().map(|(cat, base)| (*base, *cat)).collect();

    let rows = grouped.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;

    let mut out: Vec<CleanupHit> = Vec::with_capacity(target_dirs.len());
    for row in rows.flatten() {
        let (path, name, bytes, files) = row;
        let category = basename_to_category
            .get(name.as_str())
            .copied()
            .unwrap_or("unknown")
            .to_string();
        out.push(CleanupHit {
            category,
            path,
            bytes: bytes as u64,
            files: files as u64,
            expected_freed_bytes: None,
            link: None,
            real_path: None,
            rebuild: None,
        });
    }
    drop(grouped);
    let _ = conn.execute_batch("DROP TABLE IF EXISTS _cleanup_targets;");

    out.sort_by_key(|h| std::cmp::Reverse(h.bytes));
    Ok(out)
}

/// How destructive `apply` should be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyMode {
    /// Permanently `remove_dir_all` each path.
    Delete,
    /// Move each path to `~/.Trash/<name>-<unix-secs>` so the user can undo.
    Trash,
}

/// What `apply` did.
#[derive(Debug, Clone, Default)]
pub struct Applied {
    /// Paths actually deleted or moved.
    pub handled: Vec<String>,
    /// Listed paths that failed [`keep::recheck`] or the fresh in-use check
    /// right before the delete and were left alone.
    pub kept: Vec<Kept>,
    /// For each handled path, what it was expected to free, measured right
    /// before it was removed or moved (so it leaves out what this run had
    /// already removed). `None`: could not be measured.
    pub freed: std::collections::HashMap<String, Option<u64>>,
}

/// Remove or trash the listed paths. Each path is checked again immediately
/// before it is touched: the tree may have changed since it was listed, a
/// process may have started in it, or a file been added to git. First the
/// links ([`keep::recheck`]), then `.diskyignore` and `--exclude`, then git
/// ([`GitCheck::check`], fresh), then a fresh read of the process table for
/// that one path ([`in_use::check_now`]). A path that fails any check is
/// skipped and returned in [`Applied::kept`]. Both modes do all the checks;
/// the process read costs a full pass over the process table, which is the
/// price of an answer that is current.
///
/// The ignore files are read afresh (one may have appeared since listing) and
/// the candidate's folders are walked on disk. If the ignore files can no
/// longer be read, that path and every later one is kept.
pub fn apply(hits: &[CleanupHit], mode: ApplyMode, rules: &Exclusions) -> Result<Applied> {
    apply_with(hits, mode, rules, &|path| {
        in_use::check_now(path, in_use::DEFAULT_TIMEOUT)
    })
}

/// [`apply`] with the fresh in-use check supplied, so tests can make a process
/// appear between listing and delete, or make the check fail.
pub fn apply_with(
    hits: &[CleanupHit],
    mode: ApplyMode,
    rules: &Exclusions,
    fresh: &FreshCheck<'_>,
) -> Result<Applied> {
    apply_with_git(hits, mode, rules, fresh, &GitCheck::new())
}

/// [`apply_with`] with the git program supplied, so tests can break it.
pub fn apply_with_git(
    hits: &[CleanupHit],
    mode: ApplyMode,
    rules: &Exclusions,
    fresh: &FreshCheck<'_>,
    git: &GitCheck,
) -> Result<Applied> {
    let mut applied = Applied::default();
    for h in hits {
        if let Some(kept) = keep::recheck(&h.path, h.link.as_deref(), h.real_path.as_deref()) {
            applied.kept.push(kept);
            continue;
        }
        // The slow measuring goes before the in-use check, which stays the last
        // thing before the removal.
        let freed = match check_before_delete_measuring(h, Origin::Rules, rules, fresh, git, || {
            disk_use::measure_folder(Path::new(checked_path(h)))
                .ok()
                .and_then(|u| u.freed)
        }) {
            Ok((_, freed)) => freed,
            Err(kept) => {
                applied.kept.push(kept);
                continue;
            }
        };
        match mode {
            ApplyMode::Delete => match std::fs::remove_dir_all(&h.path) {
                Ok(()) => {
                    applied.handled.push(h.path.clone());
                    applied.freed.insert(h.path.clone(), freed);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            },
            ApplyMode::Trash => match move_to_trash(&h.path) {
                Ok(_) => {
                    applied.handled.push(h.path.clone());
                    applied.freed.insert(h.path.clone(), freed);
                }
                Err(_) => {
                    if !std::path::Path::new(&h.path).exists() {
                        continue;
                    }
                    eprintln!("cleanup: skip {} (move-to-trash failed)", h.path);
                    continue;
                }
            },
        }
    }
    Ok(applied)
}

/// Which "does a tool put it back?" check a candidate gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The folder-by-folder rules of [`crate::rebuild`] (lockfile, marker).
    Rules,
    /// A whole cache of one tool, named by the caller (see
    /// [`crate::cleanup_paths::ToolCache`]).
    ToolCache(ToolCache),
}

/// Every check that runs on a candidate right before it is deleted or moved,
/// after the links ([`keep::recheck`]): `.diskyignore` and `--exclude` (read
/// afresh, folders inside the candidate walked on disk), the label
/// ([`Origin`]), git, then a fresh look at the processes. The first that keeps
/// the path ends the run for it. `Ok` carries how the folder comes back.
///
/// `disky cleanup` runs this before each delete, and `disky cleanup --path`
/// (hooks of `disky guard`) runs it both when it lists and before each delete,
/// so the two commands cannot disagree about what may go.
///
/// This is the form for ONE folder. A listing of many runs the same checks level
/// by level (`cleanup_paths::list_paths_searching`), and a test holds the two to
/// the same answers, folder by folder.
// `Kept` is the whole answer and is returned at most once per path: boxing it
// would only add noise.
#[allow(clippy::result_large_err)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn check_before_delete(
    h: &CleanupHit,
    origin: Origin,
    rules: &Exclusions,
    fresh: &FreshCheck<'_>,
    git: &GitCheck,
) -> Result<Option<Rebuild>, Kept> {
    check_before_delete_measuring(h, origin, rules, fresh, git, || ()).map(|(rebuilt, ())| rebuilt)
}

/// [`check_before_delete`] that also runs `measure` once the folder has passed
/// every check but the last: measuring a big folder is slow, so it goes
/// BEFORE the look at the processes, which must stay right before the removal.
/// A folder a check keeps is never measured. `measure` runs on the folder as it
/// is now, so it sees what the run already removed.
#[allow(clippy::result_large_err)]
pub(crate) fn check_before_delete_measuring<T>(
    h: &CleanupHit,
    origin: Origin,
    rules: &Exclusions,
    fresh: &FreshCheck<'_>,
    git: &GitCheck,
    measure: impl FnOnce() -> T,
) -> Result<(Option<Rebuild>, T), Kept> {
    let rebuilt = check_rules_and_label(h, origin, rules)?;
    let finding = git_findings(origin, git, &[PathBuf::from(checked_path(h))])
        .pop()
        .expect("one answer per path");
    if let Some(kept) = keep::from_git(&h.path, finding) {
        return Err(kept);
    }
    if let Some(kept) = unfinished_work_many(&[h], git).pop().flatten() {
        return Err(kept);
    }
    let measured = measure();
    if let Some(kept) = keep::from_usage(&h.path, fresh(Path::new(checked_path(h)))) {
        return Err(kept);
    }
    Ok((rebuilt, measured))
}

/// The first two checks of [`check_before_delete`]: `.diskyignore` and
/// `--exclude` (read afresh, folders inside the candidate walked on disk), then
/// the label. A listing that checks many folders at once runs the rest by
/// level ([`git_findings`], [`unfinished_work_many`]), in this same order.
#[allow(clippy::result_large_err)]
pub(crate) fn check_rules_and_label(
    h: &CleanupHit,
    origin: Origin,
    rules: &Exclusions,
) -> Result<Option<Rebuild>, Kept> {
    let fresh_rules = rules
        .reload()
        .map_err(|e| Kept::unresolvable(&h.path, e.to_string()))?;
    if let Some(kept) =
        keep::check_excluded(&h.path, h.real_path.as_deref(), &fresh_rules, Below::OnDisk)
    {
        return Err(kept);
    }
    // Evidence can vanish and a hand-made file can appear after listing:
    // judge again, on disk, at the real path.
    let checked = Path::new(checked_path(h));
    let verdict = match origin {
        Origin::Rules => rebuild::judge(&h.path, checked, UserData::Disk),
        Origin::ToolCache(tool) => tool.judge(&h.path, checked),
    };
    match verdict {
        Verdict::Rebuilt(rebuilt) => Ok(Some(rebuilt)),
        Verdict::Keep(kept) => Err(kept),
    }
}

/// What git says about each of `checked` (the real paths), in the same order,
/// asked in as few git calls as [`GitCheck::check_many`] can: folders in one
/// repository share a call, up to [`git_check::BATCH`] folders at a time (as a
/// snapshot listing asks). One path asked alone gets the same answer as asked
/// among others.
pub(crate) fn git_findings(origin: Origin, git: &GitCheck, checked: &[PathBuf]) -> Vec<Finding> {
    let mut findings = Vec::with_capacity(checked.len());
    for chunk in checked.chunks(git_check::BATCH) {
        findings.extend(match origin {
            Origin::Rules => git.check_many(chunk, git_check::DEFAULT_TIMEOUT),
            // uv and pnpm prune their own cache and put a repository of their own
            // inside it; disky only measures those folders (see `ToolCache`).
            Origin::ToolCache(tool) if tool.removed_by_the_tool() => {
                git.check_whole_cache_many(chunk, git_check::DEFAULT_TIMEOUT)
            }
            Origin::ToolCache(_) => git.check_many(chunk, git_check::DEFAULT_TIMEOUT),
        });
    }
    findings
}

/// For `build` and `dist` (see [`rebuild::is_generic_name`]): kept when git, in
/// the repository above, neither tracks nor ignores files in the folder. Several
/// folders, answers in the same order; the `build` and `dist` among them are
/// asked together, up to [`git_check::BATCH`] at a time.
pub(crate) fn unfinished_work_many(hits: &[&CleanupHit], git: &GitCheck) -> Vec<Option<Kept>> {
    let generic: Vec<usize> = (0..hits.len())
        .filter(|i| rebuild::is_generic_name(Path::new(checked_path(hits[*i]))))
        .collect();
    let mut out: Vec<Option<Kept>> = vec![None; hits.len()];
    for chunk in generic.chunks(git_check::BATCH) {
        let paths: Vec<PathBuf> = chunk
            .iter()
            .map(|i| PathBuf::from(checked_path(hits[*i])))
            .collect();
        let findings = git.check_unignored_many(&paths, git_check::DEFAULT_TIMEOUT);
        for (i, finding) in chunk.iter().zip(findings) {
            out[*i] = keep::from_git(&hits[*i].path, finding);
        }
    }
    out
}

pub(crate) fn move_to_trash(path: &str) -> Result<std::path::PathBuf> {
    let trash = dirs::home_dir()
        .ok_or_else(|| anyhow::anyhow!("home dir unavailable"))?
        .join(".Trash");
    std::fs::create_dir_all(&trash)?;
    let src = std::path::Path::new(path);
    let name = src
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "disky-trashed".into());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let stamp = format!("{}-{}", now.as_secs(), now.subsec_nanos());
    let mut dest = trash.join(format!("{}-{}", name, stamp));
    let mut n = 0u32;
    while dest.exists() {
        n += 1;
        dest = trash.join(format!("{}-{}-{}", name, stamp, n));
    }
    std::fs::rename(src, &dest)?;
    Ok(dest)
}
