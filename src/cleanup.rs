//! Find — and optionally remove — well-known disk-hoggy directories
//! (`node_modules`, `target`, `__pycache__`, …) discovered in a snapshot.

use crate::ignore::{ExcludeHit, Exclusions};
use crate::keep::{self, Below, Checked, Kept};
use anyhow::Result;
use duckdb::Connection;
use serde::Serialize;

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
fn is_protected(path: &str) -> bool {
    ALWAYS_SKIP_SUBSTRINGS.iter().any(|s| path.contains(s))
}

/// Default target set when the caller passes no `--target` flag.
pub fn default_target_names() -> Vec<&'static str> {
    TARGETS.iter().map(|(name, _)| *name).collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct CleanupHit {
    pub category: String,
    pub path: String,
    pub bytes: u64,
    pub files: u64,
    /// Set when the path goes through a symlink that stays on the same
    /// volume: the outermost such link. The delete lands on `real_path`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub real_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CategorySummary {
    pub category: String,
    pub paths: u64,
    pub bytes: u64,
    pub files: u64,
}

/// Aggregate `CleanupHit`s by category. Sorted by total `bytes` desc so the
/// biggest reclamation opportunity is first.
pub fn summarise(hits: &[CleanupHit]) -> Vec<CategorySummary> {
    use std::collections::BTreeMap;
    let mut acc: BTreeMap<String, CategorySummary> = BTreeMap::new();
    for h in hits {
        let entry = acc
            .entry(h.category.clone())
            .or_insert_with(|| CategorySummary {
                category: h.category.clone(),
                paths: 0,
                bytes: 0,
                files: 0,
            });
        entry.paths += 1;
        entry.bytes += h.bytes;
        entry.files += h.files;
    }
    let mut out: Vec<CategorySummary> = acc.into_values().collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.bytes));
    out
}

fn basenames_for(targets: &[String]) -> Vec<(&'static str, &'static str)> {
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
            link: None,
            real_path: None,
        }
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
        let summary = summarise(&hits);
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
        let summary = summarise(&[]);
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

        fn temp_root() -> (tempfile::TempDir, std::path::PathBuf) {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            (tmp, root)
        }

        #[test]
        fn unchanged_path_is_deleted() {
            let (_tmp, root) = temp_root();
            fs::create_dir_all(root.join("proj/node_modules")).unwrap();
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
            fs::create_dir_all(root.join("one/node_modules")).unwrap();
            fs::create_dir_all(root.join("two/node_modules")).unwrap();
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
            fs::create_dir_all(root.join("one/node_modules")).unwrap();
            symlink(root.join("one"), root.join("alias")).unwrap();
            // Listed as a plain path, now behind a link: changed.
            let hit = plain_hit(&root.join("alias/node_modules"));
            let applied = apply(&[hit], ApplyMode::Trash, &Exclusions::default()).unwrap();
            assert!(applied.handled.is_empty());
            assert_eq!(applied.kept[0].reason, KeepReason::ChangedSinceListing);
            assert!(root.join("one/node_modules").exists());
        }

        fn rules(root: &Path, flags: &[&str]) -> Exclusions {
            let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
            Exclusions::load_from(Some(root), Some(root), &flags).unwrap()
        }

        #[test]
        fn ignore_file_added_after_listing_is_honoured_before_the_delete() {
            let (_tmp, root) = temp_root();
            fs::create_dir_all(root.join("proj/node_modules")).unwrap();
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
        fn excluded_folder_created_inside_a_candidate_after_listing_keeps_it() {
            let (_tmp, root) = temp_root();
            fs::create_dir_all(root.join("proj/node_modules")).unwrap();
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
            fs::create_dir_all(root.join("a/node_modules")).unwrap();
            fs::create_dir_all(root.join("b/node_modules")).unwrap();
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
            fs::create_dir_all(root.join("proj/node_modules")).unwrap();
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
    /// Paths skipped by [`keep::check`]. They do not count against `limit`.
    pub kept: Vec<Kept>,
}

/// Matches in the snapshot, biggest first, cut at `limit`. Reads only the
/// snapshot: it does not look at the filesystem, so it says nothing about
/// whether a path is safe to delete. `disky cleanup` uses [`list`].
pub fn scan(conn: &Connection, targets: &[String], limit: usize) -> Result<Vec<CleanupHit>> {
    let mut out = find_all(conn, targets)?;
    out.truncate(limit);
    Ok(out)
}

/// Snapshot matches, biggest first, each run through [`keep::check`]. Kept
/// paths go to `kept`; `limit` counts candidates only, so a kept path never
/// hides a valid one. The walk stops once `limit` candidates are found, so
/// `kept` holds the kept paths bigger than the smallest candidate listed.
pub fn list(
    conn: &Connection,
    targets: &[String],
    limit: usize,
    rules: &Exclusions,
) -> Result<Listing> {
    let mut listing = Listing {
        hits: Vec::new(),
        kept: Vec::new(),
    };
    let excluded_dirs = excluded_dirs_in_snapshot(conn, rules)?;
    for mut hit in find_all(conn, targets)? {
        if listing.hits.len() >= limit {
            break;
        }
        match keep::check(&hit.path) {
            Checked::Clear { via } => {
                if let Some(via) = via {
                    hit.link = Some(via.link);
                    hit.real_path = Some(via.real_path);
                }
                if let Some(kept) = keep::check_excluded(
                    &hit.path,
                    hit.real_path.as_deref(),
                    rules,
                    Below::Listed(&excluded_dirs),
                ) {
                    listing.kept.push(kept);
                    continue;
                }
                listing.hits.push(hit);
            }
            Checked::Keep(kept) => listing.kept.push(kept),
        }
    }
    Ok(listing)
}

/// Folders in the snapshot whose basename matches a name rule, so a candidate
/// that holds one can be kept without walking the disk at listing time.
fn excluded_dirs_in_snapshot(conn: &Connection, rules: &Exclusions) -> Result<Vec<ExcludeHit>> {
    let patterns = rules.name_patterns();
    if patterns.is_empty() {
        return Ok(Vec::new());
    }
    let condition = vec!["strpos(name, ?) > 0"; patterns.len()].join(" OR ");
    let mut stmt = conn.prepare(&format!(
        "SELECT path FROM files WHERE is_dir AND ({condition})"
    ))?;
    let rows = stmt.query_map(duckdb::params_from_iter(patterns.iter()), |row| {
        row.get::<_, String>(0)
    })?;
    let mut out = Vec::new();
    for path in rows {
        if let Some(hit) = rules.name_rule_matches_dir(std::path::Path::new(&path?)) {
            out.push(hit);
        }
    }
    Ok(out)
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
            link: None,
            real_path: None,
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
    /// Listed paths that failed [`keep::recheck`] right before the delete and
    /// were left alone.
    pub kept: Vec<Kept>,
}

/// Remove or trash the listed paths. Each path is checked again immediately
/// before it is touched: the tree may have changed since it was listed, and a
/// `.diskyignore` may have appeared. A path that fails a check is skipped and
/// returned in [`Applied::kept`]. If the ignore files can no longer be read,
/// nothing more is deleted: that path and every later one is kept.
pub fn apply(hits: &[CleanupHit], mode: ApplyMode, rules: &Exclusions) -> Result<Applied> {
    let mut applied = Applied::default();
    for h in hits {
        if let Some(kept) = keep::recheck(&h.path, h.link.as_deref(), h.real_path.as_deref()) {
            applied.kept.push(kept);
            continue;
        }
        let fresh = match rules.reload() {
            Ok(fresh) => fresh,
            Err(e) => {
                applied
                    .kept
                    .push(Kept::unresolvable(&h.path, e.to_string()));
                continue;
            }
        };
        if let Some(kept) =
            keep::check_excluded(&h.path, h.real_path.as_deref(), &fresh, Below::OnDisk)
        {
            applied.kept.push(kept);
            continue;
        }
        match mode {
            ApplyMode::Delete => match std::fs::remove_dir_all(&h.path) {
                Ok(()) => applied.handled.push(h.path.clone()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            },
            ApplyMode::Trash => match move_to_trash(&h.path) {
                Ok(_) => applied.handled.push(h.path.clone()),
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

fn move_to_trash(path: &str) -> Result<std::path::PathBuf> {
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
