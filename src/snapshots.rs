use anyhow::{anyhow, Result};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use std::fs;
use std::path::{Path, PathBuf};

/// Parse a snapshot ID like `2026-05-15_11-56` into a local datetime.
/// Returns `None` for user-renamed files that don't fit the canonical format.
pub fn parse_id(id: &str) -> Option<DateTime<Local>> {
    let naive = NaiveDateTime::parse_from_str(id, "%Y-%m-%d_%H-%M").ok()?;
    Local.from_local_datetime(&naive).single()
}

pub fn snapshot_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("~/.local/share"))
        .join("disky")
}

pub fn new_snapshot_path() -> Result<String> {
    let dir = snapshot_dir();
    fs::create_dir_all(&dir)?;
    Ok(unused_snapshot_path(&dir, Local::now())
        .to_string_lossy()
        .into_owned())
}

/// `<dir>/<YYYY-MM-DD_HH-MM>.db` for `now`, or for the next minute that has no
/// snapshot yet. An ID has minute resolution and `scan` rebuilds the tables of
/// the file it opens, so reusing the name of a snapshot made a moment ago would
/// destroy it (scan, clean up, scan again to `diff` is a one-minute job). The
/// name stays a canonical ID, so ordering (`@latest`, `@latest~N`), `forget` and
/// `predict` read it as before; the time the scan really ran is in its
/// `scan_meta`.
fn unused_snapshot_path(dir: &Path, now: DateTime<Local>) -> PathBuf {
    let mut at = now;
    loop {
        let candidate = dir.join(format!("{}.db", at.format("%Y-%m-%d_%H-%M")));
        if !candidate.exists() {
            return candidate;
        }
        at += chrono::Duration::minutes(1);
    }
}

pub fn latest_snapshot() -> Option<String> {
    let dir = snapshot_dir();
    let mut entries: Vec<_> = fs::read_dir(&dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().extension().map(|x| x == "db").unwrap_or(false))
        .collect();
    entries.sort_by_key(|e| e.file_name());
    entries
        .last()
        .map(|e| e.path().to_string_lossy().into_owned())
}

pub fn list_snapshots() -> Vec<(String, u64)> {
    let dir = snapshot_dir();
    let mut entries: Vec<_> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().map(|x| x == "db").unwrap_or(false))
        .map(|e| {
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            (e.path().to_string_lossy().into_owned(), size)
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

/// Resolve a snapshot spec (`@latest`, an ID like `2026-05-15_11-56`, or a
/// filesystem path) to an absolute DB path. IDs look up `<data_dir>/<id>.db`.
/// Paths are returned untouched.
pub fn resolve(spec: &str) -> Result<String> {
    if spec == "@latest" {
        return latest_snapshot()
            .ok_or_else(|| anyhow!("no snapshot found; run `disky scan` first (not found)"));
    }
    // Time-relative ref: `@latest~N` → N-th newest (0 = latest).
    if let Some(rest) = spec.strip_prefix("@latest~") {
        let n: usize = rest
            .parse()
            .map_err(|_| anyhow!("invalid snapshot ref '{}' (expected @latest~<N>)", spec))?;
        let snaps = list_snapshots();
        // list_snapshots returns name-sorted ascending; newest at end.
        if snaps.is_empty() {
            return Err(anyhow!(
                "no snapshot found; run `disky scan` first (not found)"
            ));
        }
        let idx = snaps.len().checked_sub(n + 1).ok_or_else(|| {
            anyhow!(
                "@latest~{} out of range — only {} snapshots",
                n,
                snaps.len()
            )
        })?;
        return Ok(snaps[idx].0.clone());
    }
    if spec.contains('/') || Path::new(spec).extension().is_some() {
        return Ok(spec.to_string());
    }
    // Treat as an ID — file stem within the data directory.
    let candidate = snapshot_dir().join(format!("{}.db", spec));
    if candidate.exists() {
        return Ok(candidate.to_string_lossy().into_owned());
    }
    Err(anyhow!(
        "snapshot '{}' not found in {} (not found)",
        spec,
        snapshot_dir().display()
    ))
}

/// File stem used as snapshot ID — `2026-05-15_11-56.db` → `2026-05-15_11-56`.
pub fn id_for(path: &str) -> Option<String> {
    Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_for_extracts_file_stem() {
        assert_eq!(
            id_for("/var/db/2026-05-15_11-56.db"),
            Some("2026-05-15_11-56".to_string())
        );
        assert_eq!(id_for("snap.db"), Some("snap".to_string()));
    }

    #[test]
    fn resolve_returns_explicit_path_unchanged() {
        // Anything containing `/` is treated as a path, not looked up by ID.
        let path = "/tmp/explicit.db";
        assert_eq!(resolve(path).unwrap(), path);
    }

    #[test]
    fn resolve_returns_path_with_extension_unchanged() {
        // A bare filename with `.db` is treated as a path (extension present),
        // not as a snapshot ID lookup.
        assert_eq!(resolve("local.db").unwrap(), "local.db");
    }

    #[test]
    fn parse_id_handles_canonical_format() {
        assert!(parse_id("2026-05-15_11-56").is_some());
        assert!(parse_id("not-a-date").is_none());
        assert!(parse_id("2026-13-99_99-99").is_none());
    }

    #[test]
    fn a_second_scan_in_the_same_minute_gets_the_next_free_minute() {
        let dir = tempfile::tempdir().unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 24, 23, 59, 30).unwrap();
        let name = |p: PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();

        let first = unused_snapshot_path(dir.path(), now);
        assert_eq!(name(first.clone()), "2026-12-24_23-59.db");
        fs::write(&first, b"first").unwrap();

        let second = unused_snapshot_path(dir.path(), now);
        assert_eq!(name(second.clone()), "2026-12-25_00-00.db");
        fs::write(&second, b"second").unwrap();

        let third = unused_snapshot_path(dir.path(), now);
        assert_eq!(name(third), "2026-12-25_00-01.db");
        // Nothing was replaced, and every name is a canonical ID in scan order.
        assert_eq!(fs::read(&first).unwrap(), b"first");
        assert_eq!(fs::read(&second).unwrap(), b"second");
        assert!(parse_id("2026-12-25_00-01").is_some());
    }

    #[test]
    fn resolve_missing_id_returns_not_found_message() {
        let err = resolve("nonexistent-id-xyz").unwrap_err();
        let s = format!("{:#}", err);
        assert!(s.contains("not found"));
    }
}
