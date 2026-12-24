use anyhow::Result;
use duckdb::Connection;
use humansize::{format_size, BINARY};
use serde::Serialize;
use serde_json::json;

use crate::cleanup::{CleanupHit, Expected, NotInspectedCount};
use crate::cleanup_paths::RemoveFailure;
use crate::keep::Kept;
use crate::query::{DiffRow, DirRow, ExtRow, FileRow, Stats, SCHEMA_VERSION};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
    Ndjson,
}

impl Format {
    pub fn is_machine(self) -> bool {
        matches!(self, Format::Json | Format::Ndjson)
    }
}

/// Auto-pick Json when stdout is piped, else Text. Explicit user choice wins.
pub fn resolve_format(user: Option<Format>) -> Format {
    if let Some(f) = user {
        return f;
    }
    use std::io::IsTerminal;
    if std::io::stdout().is_terminal() {
        Format::Text
    } else {
        Format::Json
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("...{}", &s[s.len().saturating_sub(max - 3)..])
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    #[test]
    fn only_own_refused_processes_earn_a_warning() {
        assert_eq!(
            not_inspected_warning(NotInspectedCount { own: 0, other: 40 }),
            None
        );
        let warning = not_inspected_warning(NotInspectedCount { own: 2, other: 40 }).unwrap();
        assert!(warning.contains("2 of your own"), "{warning}");
        assert!(!warning.contains("40"), "{warning}");
    }

    #[test]
    fn is_machine_classifies_formats() {
        assert!(!Format::Text.is_machine());
        assert!(Format::Json.is_machine());
        assert!(Format::Ndjson.is_machine());
    }

    #[test]
    fn resolve_format_honours_user_choice() {
        // Explicit user choice always wins, even if stdout would auto-pick differently.
        assert_eq!(resolve_format(Some(Format::Text)), Format::Text);
        assert_eq!(resolve_format(Some(Format::Json)), Format::Json);
        assert_eq!(resolve_format(Some(Format::Ndjson)), Format::Ndjson);
    }

    #[test]
    fn truncate_passes_short_strings_through() {
        assert_eq!(truncate("hello", 10), "hello");
    }

    #[test]
    fn truncate_prepends_ellipsis_for_long_strings() {
        let result = truncate("aaaaaaaaaaaaaaaaaaaa", 10);
        assert!(result.starts_with("..."));
        assert_eq!(result.len(), 10);
    }
}

fn emit_records<T: Serialize>(rows: &[T], kind: &str, format: Format) -> Result<()> {
    match format {
        Format::Ndjson => {
            for r in rows {
                println!("{}", serde_json::to_string(r)?);
            }
        }
        Format::Json => {
            let payload = json!({
                "schema_version": SCHEMA_VERSION,
                "kind": kind,
                "records": rows,
            });
            println!("{}", serde_json::to_string(&payload)?);
        }
        Format::Text => unreachable!("emit_records called for Text"),
    }
    Ok(())
}

pub fn top_files(rows: &[FileRow], format: Format) -> Result<()> {
    if format.is_machine() {
        return emit_records(rows, "top", format);
    }
    println!("{:<80} {:>12}", "PATH", "SIZE");
    println!("{}", "-".repeat(94));
    for r in rows {
        println!(
            "{:<80} {:>12}",
            truncate(&r.path, 80),
            format_size(r.size, BINARY)
        );
    }
    Ok(())
}

pub fn by_extension(rows: &[ExtRow], format: Format) -> Result<()> {
    if format.is_machine() {
        return emit_records(rows, "ext", format);
    }
    println!("{:<20} {:>10} {:>14}", "EXT", "FILES", "TOTAL SIZE");
    println!("{}", "-".repeat(46));
    for r in rows {
        println!(
            "{:<20} {:>10} {:>14}",
            r.ext,
            r.files,
            format_size(r.total_size, BINARY)
        );
    }
    Ok(())
}

pub fn top_dirs(rows: &[DirRow], format: Format) -> Result<()> {
    if format.is_machine() {
        return emit_records(rows, "dirs", format);
    }
    println!("{:<80} {:>12}", "DIRECTORY", "SIZE");
    println!("{}", "-".repeat(94));
    for r in rows {
        println!(
            "{:<80} {:>12}",
            truncate(&r.path, 80),
            format_size(r.total_size, BINARY)
        );
    }
    Ok(())
}

pub fn find_files(rows: &[FileRow], pattern: &str, format: Format) -> Result<()> {
    if format.is_machine() {
        return emit_records(rows, "find", format);
    }
    println!("{:<80} {:>12}", "PATH", "SIZE");
    println!("{}", "-".repeat(94));
    if rows.is_empty() {
        println!("No files match '{}'", pattern);
        return Ok(());
    }
    for r in rows {
        println!(
            "{:<80} {:>12}",
            truncate(&r.path, 80),
            format_size(r.size, BINARY)
        );
    }
    Ok(())
}

/// Emit a minimal scalar envelope for agents that only need totals.
/// Always JSON; `--format` is ignored (the caller chooses --summarize for compactness).
pub fn stats_scalar(s: &Stats) -> Result<()> {
    let payload = json!({
        "schema_version": SCHEMA_VERSION,
        "kind": "scalar",
        "records": [{ "bytes": s.total_bytes, "files": s.files }],
    });
    println!("{}", serde_json::to_string(&payload)?);
    Ok(())
}

pub fn stats(s: &Stats, format: Format) -> Result<()> {
    if format.is_machine() {
        let payload = json!({
            "schema_version": SCHEMA_VERSION,
            "kind": "stats",
            "record": s,
        });
        println!("{}", serde_json::to_string(&payload)?);
        return Ok(());
    }
    println!("Files:      {:>12}", s.files);
    println!("Dirs:       {:>12}", s.dirs);
    println!("Total size: {:>12}", format_size(s.total_bytes, BINARY));
    println!("Largest:    {:>12}", format_size(s.largest_bytes, BINARY));
    println!("Avg size:   {:>12}", format_size(s.avg_bytes, BINARY));
    if let Some(root) = &s.scan_root {
        println!("Root:       {}", root);
    }
    if let Some(ts) = &s.scanned_at {
        println!("Scanned:    {}", ts);
    }
    if let Some(d) = s.scan_duration_s {
        println!("Duration:   {}s", d);
    }
    if s.partial {
        println!("Status:        PARTIAL (scan was cancelled)");
    }
    Ok(())
}

pub fn raw_query(
    rows: &[serde_json::Map<String, serde_json::Value>],
    format: Format,
) -> Result<()> {
    match format {
        Format::Ndjson => {
            for r in rows {
                println!("{}", serde_json::to_string(r)?);
            }
        }
        Format::Json => {
            let payload = json!({
                "schema_version": SCHEMA_VERSION,
                "kind": "query",
                "records": rows,
            });
            println!("{}", serde_json::to_string(&payload)?);
        }
        Format::Text => {
            if rows.is_empty() {
                println!("(0 rows)");
                return Ok(());
            }
            let columns: Vec<String> = rows[0].keys().cloned().collect();
            let widths: Vec<usize> = columns
                .iter()
                .map(|c| {
                    let max_cell = rows
                        .iter()
                        .map(|r| {
                            r.get(c)
                                .map(|v| match v {
                                    serde_json::Value::String(s) => s.len(),
                                    other => other.to_string().len(),
                                })
                                .unwrap_or(4)
                        })
                        .max()
                        .unwrap_or(c.len());
                    max_cell.max(c.len()).min(80)
                })
                .collect();

            for (c, w) in columns.iter().zip(widths.iter()) {
                print!("{:<width$} ", c, width = w);
            }
            println!();
            println!(
                "{}",
                "-".repeat(widths.iter().sum::<usize>() + columns.len())
            );

            for r in rows {
                for (c, w) in columns.iter().zip(widths.iter()) {
                    let cell = match r.get(c) {
                        Some(serde_json::Value::String(s)) => s.clone(),
                        Some(v) => v.to_string(),
                        None => String::new(),
                    };
                    let truncated = if cell.len() > *w {
                        format!("{}…", &cell[..w.saturating_sub(1)])
                    } else {
                        cell
                    };
                    print!("{:<width$} ", truncated, width = w);
                }
                println!();
            }
        }
    }
    Ok(())
}

pub fn diff(rows: &[DiffRow], format: Format) -> Result<()> {
    if format.is_machine() {
        return emit_records(rows, "diff", format);
    }
    println!(
        "{:<8} {:>12} {:>12} {:>14}  PATH",
        "KIND", "SIZE A", "SIZE B", "Δ"
    );
    println!("{}", "-".repeat(80));
    for r in rows {
        let delta_str = if r.delta >= 0 {
            format!("+{}", format_size(r.delta as u64, BINARY))
        } else {
            format!("-{}", format_size(r.delta.unsigned_abs(), BINARY))
        };
        println!(
            "{:<8} {:>12} {:>12} {:>14}  {}",
            r.kind,
            format_size(r.size_a, BINARY),
            format_size(r.size_b, BINARY),
            delta_str,
            truncate(&r.path, 60),
        );
    }
    Ok(())
}

/// The one-line warning for the human table when processes of the current user
/// could not be inspected, so a folder used only by them would not have been
/// seen as in use. Other users' processes are not worth a warning (they are
/// expected without root); they are only counted in the JSON.
pub fn not_inspected_warning(n: NotInspectedCount) -> Option<String> {
    (n.own > 0).then(|| {
        format!(
            "WARNING: {} of your own process(es) could not be inspected; a folder used only by them is not shown as in use.",
            n.own
        )
    })
}

/// Everything `disky cleanup` shows.
pub struct CleanupReport<'a> {
    /// The candidates; after `--apply` the ones that were removed (or moved).
    pub hits: &'a [CleanupHit],
    pub kept: &'a [Kept],
    pub not_inspected: NotInspectedCount,
    /// `Some` after `--apply`: the paths removed or moved.
    pub applied: Option<&'a [String]>,
    /// Only `cleanup --path` can fail part-way and say so.
    pub failed: Option<&'a [RemoveFailure]>,
    /// uv and pnpm prune their own cache: the records are a measurement.
    pub measure_only: Option<&'a str>,
    /// `--reversible`: the paths were moved to the Trash, which frees nothing
    /// until it is emptied.
    pub to_trash: bool,
    /// What the candidates are expected to free, as a whole and by category.
    pub expected: &'a Expected,
}

/// `12 GiB`, or `unknown` for a number that could not be measured.
fn size_or_unknown(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "unknown".to_string(), |b| format_size(b, BINARY))
}

pub fn cleanup(report: &CleanupReport<'_>, format: Format) -> Result<()> {
    let CleanupReport {
        hits,
        kept,
        not_inspected,
        applied,
        failed,
        measure_only,
        to_trash,
        expected,
    } = *report;
    let summary = crate::cleanup::summarise(hits, expected);
    let total_bytes: u64 = summary.iter().map(|s| s.bytes).sum();

    if format.is_machine() {
        let mut payload = json!({
            "schema_version": SCHEMA_VERSION,
            "kind": "cleanup",
            "applied": applied.is_some(),
            "removed": applied.unwrap_or(&[]),
            "records": hits,
            "kept": kept,
            "not_inspected": not_inspected,
            "summary": summary,
            "total_bytes": total_bytes,
            // The honest headline: freed if all the listed folders go (null:
            // one could not be measured). Not the sum of the records.
            "expected_freed_bytes": expected.total,
        });
        // Only `cleanup --path` can fail part-way and say so.
        if let Some(failed) = failed {
            payload["failed"] = json!(failed);
        }
        // uv and pnpm prune their own cache: the records are a measurement.
        if let Some(tool) = measure_only {
            payload["measure_only"] = json!(tool);
        }
        if to_trash && applied.is_some() {
            payload["to_trash"] = json!(true);
        }
        if matches!(format, Format::Ndjson) {
            // Candidates first, then kept paths; a kept line is told apart by
            // its `reason` field.
            for h in hits {
                println!("{}", serde_json::to_string(h)?);
            }
            for k in kept {
                println!("{}", serde_json::to_string(k)?);
            }
            for f in failed.unwrap_or(&[]) {
                println!("{}", serde_json::to_string(f)?);
            }
        } else {
            println!("{}", serde_json::to_string(&payload)?);
        }
        return Ok(());
    }
    println!(
        "{:<14} {:>12} {:>12} {:>10}  PATH",
        "CATEGORY", "SIZE", "FREES", "FILES"
    );
    println!("{}", "-".repeat(80));
    for h in hits {
        println!(
            "{:<14} {:>12} {:>12} {:>10}  {}",
            h.category,
            format_size(h.bytes, BINARY),
            size_or_unknown(h.expected_freed_bytes),
            h.files,
            h.path,
        );
        if let (Some(link), Some(real)) = (&h.link, &h.real_path) {
            println!("{:<14} via link {} -> {}", "", link, real);
        }
        if let (Some(rebuild), Some(tool)) = (&h.rebuild, measure_only) {
            println!(
                "{:<14} measured only; {tool} removes this folder itself with `{}`: {}",
                "", rebuild.rebuild_command, rebuild.evidence
            );
        } else if let Some(rebuild) = &h.rebuild {
            println!(
                "{:<14} {}: `{}` puts it back ({})",
                "",
                rebuild.label.as_str(),
                rebuild.rebuild_command,
                rebuild.evidence
            );
        }
    }
    if !kept.is_empty() {
        println!();
        println!(
            "KEPT — {} path(s) left alone, not counted below:",
            kept.len()
        );
        println!("{}", "-".repeat(80));
        for k in kept {
            println!("{}  {}", k.reason.as_str(), k.path);
            println!("    {}", k.detail);
            if let Some(label) = k.label {
                println!("    label:     {}", label.as_str());
            }
            if let Some(link) = &k.link {
                println!("    link:      {link}");
            }
            if let Some(real) = &k.real_path {
                println!("    real path: {real}");
            }
            if let Some(volume) = &k.volume {
                println!("    volume:    {volume}");
            }
        }
    }
    for f in failed.unwrap_or(&[]) {
        println!();
        println!(
            "FAILED  {}: {} ({} removed before it stopped)",
            f.path,
            f.error,
            format_size(f.bytes_removed, BINARY)
        );
    }
    if let Some(warning) = not_inspected_warning(not_inspected) {
        println!();
        println!("{warning}");
    }
    if !summary.is_empty() {
        println!();
        println!(
            "{:<14} {:>12} {:>12} {:>10} {:>8}",
            "CATEGORY", "SIZE", "FREES", "FILES", "PATHS"
        );
        println!("{}", "-".repeat(61));
        for s in &summary {
            println!(
                "{:<14} {:>12} {:>12} {:>10} {:>8}",
                s.category,
                format_size(s.bytes, BINARY),
                size_or_unknown(s.expected_freed_bytes),
                s.files,
                s.paths,
            );
        }
        println!(
            "{:<14} {:>12} {:>12}",
            "TOTAL",
            format_size(total_bytes, BINARY),
            size_or_unknown(expected.total)
        );
        if expected.total.is_none() {
            println!(
                "(the total could not be measured in full, so it is unknown; at least {} is known)",
                format_size(expected.known, BINARY)
            );
        }
        println!();
        println!(
            "SIZE is what the files claim (the sizes in the snapshot; for --path, the disk blocks). FREES is what deleting is expected to give back: a sparse file counts the blocks it takes, a hard link counts when every link goes, an APFS clone only what no other file shares."
        );
        println!(
            "A row is what frees if only that folder goes; TOTAL is what frees if all the folders listed go, so rows can add up to less than the total (two clones of one file free about 0 each, the file together)."
        );
        println!(
            "It is an estimate, not a promise: Time Machine / APFS snapshots, open files, compression and Linux reflinks (btrfs, xfs) are not seen."
        );
    }
    if let (Some(rm), true) = (applied, to_trash) {
        println!();
        println!(
            "Moved {} path(s) to the Trash. Nothing is freed until the Trash is emptied; then about {} comes back (measured right before each move).",
            rm.len(),
            size_or_unknown(expected.total)
        );
    } else if let Some(rm) = applied {
        println!();
        println!(
            "Removed {} path(s); expected freed: {} (measured right before each removal, so it counts what the earlier ones already freed).",
            rm.len(),
            size_or_unknown(expected.total)
        );
    } else if let Some(tool) = measure_only {
        println!();
        println!(
            "(measured only: disky never removes {tool}'s cache and --apply is refused; {tool} removes only what nothing uses, so it frees at most the size above)"
        );
    } else {
        println!();
        println!("(dry-run — re-run with --apply to delete)");
    }
    Ok(())
}

/// Used by the TUI's `e` keybind.
pub fn export_html_report(conn: &Connection, db_path: &str) -> Result<()> {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    let ts = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let out = format!("/tmp/disky-report-{}.html", ts);

    let mut top_lines = vec![];
    let mut stmt = conn
        .prepare("SELECT path, size FROM files WHERE is_dir=false ORDER BY size DESC LIMIT 20")?;
    for row in stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .flatten()
    {
        top_lines.push(format!(
            "<tr><td>{}</td><td>{}</td></tr>",
            row.0,
            format_size(row.1 as u64, BINARY)
        ));
    }

    let html = format!(
        r#"<!DOCTYPE html><html><head><meta charset="UTF-8">
<title>disky report</title>
<style>body{{font-family:monospace;background:#111;color:#eee;padding:2em}}
table{{border-collapse:collapse;width:100%}}td{{padding:4px 8px;border-bottom:1px solid #333}}
tr:hover{{background:#222}}h1{{color:#0ff}}</style></head>
<body><h1>disky — {}</h1>
<h2>Top 20 largest files</h2>
<table>{}</table>
</body></html>"#,
        db_path,
        top_lines.join("")
    );

    fs::write(&out, html)?;
    std::process::Command::new("open").arg(&out).spawn()?;
    eprintln!("Report: {}", out);
    Ok(())
}
