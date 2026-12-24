mod cli;
mod guard_cmd;
mod tui;

use clap::Parser;
use cli::{Cli, Command};
use disky::config::Config;
use disky::exit::{classify, DiskyError, ExitCode};
use disky::policy::{apply_policy, Policy, SnapshotMeta};
use disky::query::SCHEMA_VERSION;
use disky::render::{resolve_format, Format};
use disky::{cleanup, db, query, render, scan, schema, snapshots};
use serde_json::json;
use std::process::ExitCode as ProcExit;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn main() -> ProcExit {
    let cli = Cli::parse();
    // Layered config: file → env → CLI. Malformed file fails fast so the
    // user sees the parse error rather than silently falling back.
    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {:#}", e);
            return ProcExit::from(ExitCode::Usage as u8);
        }
    };
    // CLI flag wins; config supplies the default when CLI is silent.
    let cli_format = cli.format.map(Into::into).or_else(|| {
        config
            .format()
            .and_then(|s| match s.to_ascii_lowercase().as_str() {
                "text" => Some(Format::Text),
                "json" => Some(Format::Json),
                "ndjson" => Some(Format::Ndjson),
                _ => None,
            })
    });
    let format = resolve_format(cli_format);

    match dispatch(cli, format) {
        Ok(()) => ProcExit::from(ExitCode::Ok as u8),
        Err(err) => {
            let derr = classify(err);
            // `disky guard` already printed the state on stdout; exit 7 alone
            // carries "low", so no problem-details payload on stderr.
            // `disky plan --free` printed the plan on stdout; exit 8 alone
            // carries "out of reach" (the plan says by how much).
            // `disky verify` printed its report; exit 9 alone says "not verified".
            if !matches!(
                derr.code,
                ExitCode::LowSpace | ExitCode::OutOfReach | ExitCode::NotVerified
            ) {
                emit_error(&derr, format);
            }
            ProcExit::from(derr.code as u8)
        }
    }
}

fn emit_error(err: &DiskyError, format: Format) {
    if format.is_machine() {
        let payload = json!({
            "schema_version": SCHEMA_VERSION,
            "type": format!("https://disky.dev/errors/{}", err.code.slug()),
            "title": err.title,
            "status": err.code as i32,
            "detail": err.detail,
            "retryable": err.retryable,
            "instance": err.instance,
        });
        eprintln!("{}", payload);
    } else {
        eprintln!("error: {}", err);
    }
}

struct CleanupPathsArgs {
    paths: Vec<String>,
    stdin0: bool,
    tool_cache: Option<disky::cleanup_paths::ToolCache>,
    apply: bool,
    raw: bool,
    exclude: Vec<String>,
    plan: Option<String>,
    format: Format,
}

/// `disky cleanup --plan FILE`: make the plan of this dry run and write it to
/// a file that does not exist yet. Nothing is printed here; a plan that cannot
/// be made or written is an error before the normal report is shown.
fn write_plan(file: &str, parts: disky::plan::PlanParts<'_>) -> anyhow::Result<disky::plan::Plan> {
    let plan = disky::plan::Plan::build(parts)
        .map_err(|e| DiskyError::generic(format!("cannot make a plan: {e}")))?;
    plan.write_new(std::path::Path::new(file)).map_err(|e| {
        let hint = if e.kind() == std::io::ErrorKind::AlreadyExists {
            "; a plan never replaces a file, choose one that does not exist"
        } else {
            ""
        };
        let mut error = DiskyError::io(format!("cannot write the plan to {file}: {e}{hint}"));
        // The same command never succeeds against a file that is there.
        error.retryable = e.kind() != std::io::ErrorKind::AlreadyExists;
        error
    })?;
    Ok(plan)
}

struct PlanFreeArgs {
    free: String,
    root: Option<String>,
    snapshot: Option<String>,
    target: Vec<String>,
    exclude: Vec<String>,
    out: Option<String>,
    format: Format,
}

/// Free and total space of the volume holding `volume`.
///
/// In a build with debug assertions only (`cargo build`, `cargo test`; never a
/// release binary, so `cargo install disky` and the tarballs ignore it), the
/// tests set `DISKY_TEST_FREE_BYTES` to pretend the volume has that much free:
/// it only changes what the plan says is missing, and a plan never acts on it.
fn free_space_of(volume: &std::path::Path) -> Result<disky::guard::Space, DiskyError> {
    #[allow(unused_mut)]
    let mut space = disky::guard::disk_space(volume)?;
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

/// `disky plan --free SIZE` (see `disky::free_plan`): nothing is deleted.
fn plan_free(args: PlanFreeArgs) -> anyhow::Result<()> {
    use disky::cleanup::Origin;
    use disky::free_plan::{goal_volume_path, make_plan, GoalRun};
    use disky::git_check::GitCheck;
    use disky::in_use::{self, ProcessSnapshot};
    use disky::keep::Kept;
    use disky::plan::{PlanSource, NOT_TEXT_DETAIL};

    let wanted = disky::guard::parse_size(&args.free)?;
    let targets: Vec<String> = if args.target.is_empty() {
        cleanup::default_target_names()
            .into_iter()
            .map(String::from)
            .collect()
    } else {
        args.target
    };
    let created_at = chrono::Utc::now();
    let (source, volume, rules, listing, kept_extra) = match &args.snapshot {
        Some(spec) => {
            let snapshot_path = snapshots::resolve(spec)?;
            let conn = db::open_read_only(&snapshot_path)?;
            let meta = db::read_scan_meta(&conn);
            let scan_root = meta
                .as_ref()
                .map(|m| std::path::PathBuf::from(&m.root))
                .filter(|root| root.is_absolute())
                .ok_or_else(|| {
                    DiskyError::generic(
                        "the snapshot has no absolute scan root (an old `disky scan .`), so disky cannot tell which volume it is about; scan again or use --root",
                    )
                })?;
            let rules = disky::ignore::Exclusions::load(Some(&scan_root), &args.exclude)?;
            // No limit: a limit would hide candidates the plan must account for.
            let listing = cleanup::list(&conn, &targets, usize::MAX, &rules)?;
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
        None => {
            // `.diskyignore` is read from each folder up to $HOME: without
            // HOME that cannot be done.
            let home = match std::env::var_os("HOME") {
                Some(h) if !h.is_empty() => std::path::PathBuf::from(h),
                _ => {
                    return Err(DiskyError::io(
                        "HOME is not set, so the .diskyignore files cannot be read and there is no default folder to look in; pass --root",
                    )
                    .into())
                }
            };
            let root = match &args.root {
                Some(r) => std::path::PathBuf::from(r),
                None => home,
            };
            let root_arg = root.to_str().ok_or_else(|| {
                DiskyError::io(format!(
                    "{} is not valid text, so a plan cannot name it",
                    root.display()
                ))
            })?;
            let root = std::path::PathBuf::from(
                scan::absolute_root(root_arg)
                    .map_err(|e| DiskyError::io(format!("cannot resolve {root_arg}: {e}")))?,
            );
            let rules = disky::ignore::Exclusions::load(Some(&root), &args.exclude)?;
            let searcher = disky::find_targets::Searcher::new(&targets);
            let mut found = searcher.search(&root)?;
            let mut paths = std::mem::take(&mut found.folders);
            paths.sort();
            let git = GitCheck::new();
            // A candidate that is kept for what it is (a person's `build`
            // folder, a `node_modules` nobody can rebuild) is searched too, so
            // the walk finds what a snapshot of the same tree finds.
            let inside = std::cell::RefCell::new(found);
            let listing = disky::cleanup_paths::list_paths_searching(
                &paths,
                Origin::Rules,
                &rules,
                &|| ProcessSnapshot::take(in_use::DEFAULT_TIMEOUT),
                &git,
                &|folder| {
                    let mut more = searcher.search_inside(std::path::Path::new(folder));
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
    let plan = make_plan(GoalRun {
        created_at,
        source,
        exclusions: rules.in_force(),
        wanted,
        volume,
        space,
        listing,
        kept_extra,
    })?;
    let json = plan.to_json_pretty();
    if let Some(file) = &args.out {
        disky::free_plan::write_out(file, &plan)?;
    }
    match args.format {
        Format::Json => print!("{json}"),
        Format::Ndjson => println!(
            "{}",
            serde_json::to_string(&plan).expect("a plan always serialises")
        ),
        Format::Text => print!(
            "{}",
            disky::free_plan::text(&plan, chrono::Utc::now(), args.out.as_deref())
        ),
    }
    let goal = plan.goal.as_ref().expect("a goal plan");
    if goal.reached {
        Ok(())
    } else {
        Err(DiskyError::out_of_reach(format!(
            "the goal of {} bytes free is out of reach by {} bytes (the plan is on stdout)",
            goal.free_wanted_bytes, goal.shortfall_bytes
        ))
        .into())
    }
}

/// The line the text report ends with after a plan was written.
fn plan_written_note(file: &str, plan: &disky::plan::Plan) {
    println!();
    println!(
        "Plan written to {file}: {} step(s), {} bytes ({}), expected to free {} if all go, {} path(s) kept. A plan is data, not permission: whatever reads it must check everything again.",
        plan.totals.steps,
        plan.totals.bytes,
        plan.bytes_basis.as_str(),
        plan.totals.expected_freed_bytes.map_or_else(
            || "an unknown amount".to_string(),
            |b| humansize::format_size(b, humansize::BINARY)
        ),
        plan.kept.len()
    );
}

/// `disky cleanup --path / --paths-stdin0`: the cleanup checks for folders the
/// caller names (see `disky::cleanup_paths`).
fn cleanup_paths(args: CleanupPathsArgs) -> anyhow::Result<()> {
    use disky::cleanup::Origin;
    use disky::cleanup_paths as by_path;
    use disky::git_check::GitCheck;
    use disky::in_use::{self, ProcessSnapshot};
    use disky::keep::Kept;
    use std::io::Read;

    // `.diskyignore` is read from each folder up to $HOME: without HOME that
    // cannot be done, and not reading them would delete what they protect.
    if !matches!(std::env::var_os("HOME"), Some(h) if !h.is_empty()) {
        return Err(DiskyError::io(
            "HOME is not set, so the .diskyignore files cannot be read; nothing was deleted",
        )
        .into());
    }
    if let (Some(tool), true) = (args.tool_cache, args.apply) {
        if tool.removed_by_the_tool() {
            return Err(DiskyError::new(
                ExitCode::Usage,
                "usage error",
                format!(
                    "--tool-cache {0} cannot be used with --apply: {0} removes its own cache and disky never does. Without --apply disky checks and measures the folder; then run {0}'s own command ({1})",
                    tool.name(),
                    if tool == disky::cleanup_paths::ToolCache::Uv { "`uv cache prune`" } else { "`pnpm store prune`" }
                ),
            )
            .into());
        }
    }
    if let (Some(tool), Some(_)) = (args.tool_cache, &args.plan) {
        if tool.removed_by_the_tool() {
            return Err(DiskyError::new(
                ExitCode::Usage,
                "usage error",
                format!(
                    "--tool-cache {0} cannot be used with --plan: {0} removes its own cache and disky never does, so there is nothing to plan. Without --plan disky checks and measures the folder",
                    tool.name()
                ),
            )
            .into());
        }
    }
    let mut paths = args.paths;
    let mut kept: Vec<Kept> = Vec::new();
    if args.stdin0 {
        let mut input = Vec::new();
        std::io::stdin()
            .read_to_end(&mut input)
            .map_err(|e| DiskyError::io(format!("read stdin: {e}")))?;
        for raw in input.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            match std::str::from_utf8(raw) {
                Ok(text) => paths.push(text.to_string()),
                Err(_) => kept.push(Kept::unresolvable(
                    &String::from_utf8_lossy(raw),
                    "the path is not valid text, so disky cannot name it safely; left alone"
                        .to_string(),
                )),
            }
        }
    }
    // A trailing slash names the same folder; keep `/` itself as it is.
    for p in &mut paths {
        while p.len() > 1 && p.ends_with('/') {
            p.pop();
        }
    }
    let rules = disky::ignore::Exclusions::load(None, &args.exclude)?;
    let origin = match args.tool_cache {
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
    let mut hits = listing.hits;
    kept.extend(listing.kept);
    let plan = match &args.plan {
        Some(file) => Some(write_plan(
            file,
            disky::plan::PlanParts {
                created_at: chrono::Utc::now(),
                source: disky::plan::PlanSource::Paths {
                    paths: paths.clone(),
                    tool_cache: args.tool_cache.map(|t| t.name().to_string()),
                },
                exclusions: rules.in_force(),
                hits: &hits,
                expected_freed_bytes: listing.expected.total,
                kept: &kept,
                not_inspected: listing.not_inspected,
            },
        )?),
        None => None,
    };
    let mut expected = listing.expected.clone();
    let mut failed = Vec::new();
    let removed = if args.apply {
        let applied = by_path::apply_paths(
            &hits,
            origin,
            &rules,
            &|path| in_use::check_now(path, in_use::DEFAULT_TIMEOUT),
            &git,
        );
        failed = applied.failed;
        kept.extend(applied.kept);
        hits = applied.removed;
        // What each removal freed was measured right before it, after the
        // ones before it: the run's total is those added up.
        expected = disky::cleanup::Expected::added_up(&hits);
        Some(hits.iter().map(|h| h.path.clone()).collect::<Vec<_>>())
    } else {
        None
    };
    if args.raw {
        // The honest number, not what the files claim: the hooks of `disky
        // guard` report it as the space freed. A removal that stopped half way
        // adds what it freed before it stopped.
        let total = expected.raw()
            + failed
                .iter()
                .filter_map(|f| f.expected_freed_bytes)
                .sum::<u64>();
        println!("{total}");
        if expected.total.is_none() {
            eprintln!("unmeasured: the total could not be measured in full; the number above counts only what is sure");
        }
        let one_line = |text: &str| text.replace(['\n', '\r'], " ");
        for k in &kept {
            eprintln!(
                "kept {} {}: {}",
                k.reason.as_str(),
                one_line(&k.path),
                one_line(&k.detail)
            );
        }
        for f in &failed {
            eprintln!("failed {}: {}", one_line(&f.path), one_line(&f.error));
        }
    } else {
        render::cleanup(
            &render::CleanupReport {
                hits: &hits,
                kept: &kept,
                not_inspected: listing.not_inspected,
                applied: removed.as_deref(),
                failed: Some(&failed),
                measure_only: args
                    .tool_cache
                    .filter(|t| t.removed_by_the_tool())
                    .map(|t| t.name()),
                to_trash: false,
                expected: &expected,
            },
            args.format,
        )?;
        if let (Some(file), Some(plan), false) = (&args.plan, &plan, args.format.is_machine()) {
            plan_written_note(file, plan);
        }
    }
    if let Some(first) = failed.first() {
        return Err(DiskyError::io(format!(
            "{} folder(s) could not be removed, the first: {}: {}",
            failed.len(),
            first.path,
            first.error
        ))
        .into());
    }
    Ok(())
}

fn open_snapshot(spec: &str) -> anyhow::Result<duckdb::Connection> {
    let path = snapshots::resolve(spec)?;
    db::open_read_only(&path)
}

fn dispatch(cli: Cli, format: Format) -> anyhow::Result<()> {
    let physical = cli.physical;
    match cli.command.unwrap_or(Command::Tui { snapshot: None }) {
        Command::Scan {
            path,
            db,
            emit_top,
            emit_dirs,
            emit_ext,
            emit_stats,
        } => {
            let db_path = match db {
                Some(p) => p,
                None => snapshots::new_snapshot_path()?,
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_handler = Arc::clone(&cancel);
            let _ = ctrlc::set_handler(move || {
                cancel_handler.store(true, Ordering::Relaxed);
            });
            let outcome = scan::run_cancellable(&path, &db_path, cancel)?;

            let want_bundle =
                emit_top.is_some() || emit_dirs.is_some() || emit_ext.is_some() || emit_stats;
            if want_bundle {
                let conn = db::open_read_only(&db_path)?;
                let mut bundle = serde_json::Map::new();
                bundle.insert("schema_version".into(), json!(disky::query::SCHEMA_VERSION));
                bundle.insert("kind".into(), json!("scan_bundle"));
                bundle.insert("snapshot".into(), json!(db_path));
                bundle.insert("complete".into(), json!(outcome.complete));
                bundle.insert("stats".into(), json!(query::stats(&conn)?));
                if let Some(n) = emit_top {
                    bundle.insert("top".into(), json!(query::top_files(&conn, n, 0)?));
                }
                if let Some(n) = emit_dirs {
                    bundle.insert("dirs".into(), json!(query::top_dirs(&conn, n)?));
                }
                if let Some(n) = emit_ext {
                    bundle.insert("ext".into(), json!(query::by_extension(&conn, n)?));
                }
                println!("{}", serde_json::to_string(&bundle)?);
            }

            if !outcome.complete {
                return Err(disky::exit::DiskyError::new(
                    ExitCode::PartialScan,
                    "scan cancelled",
                    format!(
                        "interrupted at {} entries ({} bytes); snapshot left partial at {}",
                        outcome.entries, outcome.bytes, db_path
                    ),
                )
                .into());
            }
        }
        Command::Top {
            snapshot,
            limit,
            min_size,
        } => {
            let conn = open_snapshot(&snapshot)?;
            let rows = if physical {
                query::top_files_physical(&conn, limit, min_size)?
            } else {
                query::top_files(&conn, limit, min_size)?
            };
            render::top_files(&rows, format)?;
        }
        Command::Ext { snapshot, limit } => {
            let conn = open_snapshot(&snapshot)?;
            let rows = if physical {
                query::by_extension_physical(&conn, limit)?
            } else {
                query::by_extension(&conn, limit)?
            };
            render::by_extension(&rows, format)?;
        }
        Command::Dirs { snapshot, limit } => {
            let conn = open_snapshot(&snapshot)?;
            let rows = if physical {
                query::top_dirs_physical(&conn, limit)?
            } else {
                query::top_dirs(&conn, limit)?
            };
            render::top_dirs(&rows, format)?;
        }
        Command::Find {
            snapshot,
            pattern,
            limit,
        } => {
            let conn = open_snapshot(&snapshot)?;
            let rows = query::find_files(&conn, &pattern, limit)?;
            render::find_files(&rows, &pattern, format)?;
        }
        Command::Stats {
            snapshot,
            summarize,
            raw,
        } => {
            let conn = open_snapshot(&snapshot)?;
            let s = if physical {
                query::stats_physical(&conn)?
            } else {
                query::stats(&conn)?
            };
            if raw {
                println!("{}", s.total_bytes);
            } else if summarize {
                render::stats_scalar(&s)?;
            } else {
                render::stats(&s, format)?;
            }
        }
        Command::Query {
            sql,
            snapshot,
            limit,
        } => {
            let conn = open_snapshot(&snapshot)?;
            let rows = query::raw_query(&conn, &sql, limit)?;
            render::raw_query(&rows, format)?;
        }
        Command::Cleanup {
            target,
            snapshot,
            limit,
            apply,
            reversible,
            exclude,
            path,
            paths_stdin0,
            tool_cache,
            raw,
            plan,
        } => {
            if !path.is_empty() || paths_stdin0 {
                return cleanup_paths(CleanupPathsArgs {
                    paths: path,
                    stdin0: paths_stdin0,
                    tool_cache: tool_cache.map(Into::into),
                    apply,
                    raw,
                    exclude,
                    plan,
                    format,
                });
            }
            if tool_cache.is_some() || raw {
                return Err(DiskyError::new(
                    ExitCode::Usage,
                    "usage error",
                    "--tool-cache and --raw need --path or --paths-stdin0",
                )
                .into());
            }
            let snapshot_path = snapshots::resolve(&snapshot)?;
            let conn = db::open_read_only(&snapshot_path)?;
            // Read the ignore files first: if one cannot be read, nothing is
            // listed and nothing is deleted.
            // A relative root (an old snapshot) means nothing from here: the
            // candidates are all kept as `relative_path`, so read only HOME's file.
            let scan_meta = db::read_scan_meta(&conn);
            let scan_root = scan_meta
                .as_ref()
                .map(|m| std::path::PathBuf::from(&m.root))
                .filter(|root| root.is_absolute());
            let rules = disky::ignore::Exclusions::load(scan_root.as_deref(), &exclude)?;
            let targets: Vec<String> = if target.is_empty() {
                cleanup::default_target_names()
                    .into_iter()
                    .map(String::from)
                    .collect()
            } else {
                target
            };
            let listing = cleanup::list(&conn, &targets, limit, &rules)?;
            let mut hits = listing.hits;
            let mut kept = listing.kept;
            let not_inspected = listing.not_inspected;
            let plan_made = match &plan {
                Some(file) => {
                    let snapshot_file = scan::absolute_root(&snapshot_path).map_err(|e| {
                        DiskyError::io(format!("cannot resolve the snapshot {snapshot_path}: {e}"))
                    })?;
                    let scanned_at = scan_meta
                        .as_ref()
                        .and_then(|m| {
                            chrono::DateTime::<chrono::Utc>::from_timestamp(m.started_at, 0)
                        })
                        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
                    Some(write_plan(
                        file,
                        disky::plan::PlanParts {
                            created_at: chrono::Utc::now(),
                            source: disky::plan::PlanSource::Snapshot {
                                snapshot: snapshot_file,
                                scan_root: scan_meta.as_ref().map(|m| m.root.clone()),
                                scanned_at,
                                scan_complete: scan_meta.as_ref().map(|m| m.completed),
                                targets: targets.clone(),
                                limit: Some(limit),
                            },
                            exclusions: rules.in_force(),
                            hits: &hits,
                            expected_freed_bytes: listing.expected.total,
                            kept: &kept,
                            not_inspected,
                        },
                    )?)
                }
                None => None,
            };
            let mut expected = listing.expected;
            let removed = if apply {
                let mode = if reversible {
                    cleanup::ApplyMode::Trash
                } else {
                    cleanup::ApplyMode::Delete
                };
                let applied = cleanup::apply(&hits, mode, &rules)?;
                // A path skipped at delete time is reported as kept, not as a
                // candidate: it must not count in the totals.
                hits.retain(|h| !applied.kept.iter().any(|k| k.path == h.path));
                // What each removal frees was measured right before it, after
                // the ones before it. A candidate that was not removed frees 0.
                for h in &mut hits {
                    h.expected_freed_bytes = applied.freed.get(&h.path).copied().unwrap_or(Some(0));
                }
                expected = cleanup::Expected::added_up(&hits);
                kept.extend(applied.kept);
                Some(applied.handled)
            } else {
                None
            };
            render::cleanup(
                &render::CleanupReport {
                    hits: &hits,
                    kept: &kept,
                    not_inspected,
                    applied: removed.as_deref(),
                    failed: None,
                    measure_only: None,
                    to_trash: apply && reversible,
                    expected: &expected,
                },
                format,
            )?;
            if let (Some(file), Some(plan_made), false) = (&plan, &plan_made, format.is_machine()) {
                plan_written_note(file, plan_made);
            }
        }
        Command::Plan {
            free,
            root,
            snapshot,
            target,
            exclude,
            out,
        } => {
            return plan_free(PlanFreeArgs {
                free,
                root,
                snapshot,
                target,
                exclude,
                out,
                format,
            });
        }
        Command::Apply {
            plan,
            apply,
            reversible,
            receipt,
            exclude,
            max_age,
        } => {
            let max_age_secs = disky::duration::parse_seconds(&max_age)
                .ok()
                .filter(|s| *s >= 0)
                .ok_or_else(|| {
                    DiskyError::new(
                        ExitCode::Usage,
                        "invalid --max-age",
                        format!("{max_age:?} is not a duration like 7d or 48h"),
                    )
                })?;
            // Ctrl-C: the step being removed is finished, no other starts.
            let stop = Arc::new(AtomicBool::new(false));
            let stop_handler = Arc::clone(&stop);
            let _ = ctrlc::set_handler(move || stop_handler.store(true, Ordering::Relaxed));
            let plan_file = std::path::PathBuf::from(&plan);
            let receipt_file = receipt.map(std::path::PathBuf::from);
            let run = disky::apply_plan::run(&disky::apply_plan::Options {
                plan_file: &plan_file,
                apply,
                removal: if reversible {
                    disky::receipt::Removal::Trash
                } else {
                    disky::receipt::Removal::Delete
                },
                receipt: receipt_file.as_deref(),
                receipt_dir: None,
                exclude: &exclude,
                max_age_secs,
                stop: &stop,
                home: None,
                progress: None,
            })?;
            match format {
                Format::Json => print!("{}", run.receipt.to_json_pretty()),
                Format::Ndjson => println!(
                    "{}",
                    serde_json::to_string(&run.receipt).expect("a receipt always serialises")
                ),
                Format::Text => print!(
                    "{}",
                    disky::apply_plan::text(&run.receipt, chrono::Utc::now())
                ),
            }
            return run.result().map_err(Into::into);
        }
        Command::Verify {
            original,
            copy,
            threads,
        } => {
            let report = disky::verify::run(&disky::verify::Options {
                original: std::path::Path::new(&original),
                copy: std::path::Path::new(&copy),
                threads,
                git: disky::git_check::GitCheck::new(),
            })?;
            match format {
                Format::Json => print!("{}", report.to_json_pretty()),
                Format::Ndjson => println!(
                    "{}",
                    serde_json::to_string(&report).expect("a report always serialises")
                ),
                Format::Text => print!("{}", report.text()),
            }
            return report.result().map_err(Into::into);
        }
        Command::Diff { a, b, limit } => {
            let path_a = snapshots::resolve(&a)?;
            let path_b = snapshots::resolve(&b)?;
            let rows = query::diff(&path_a, &path_b, limit)?;
            render::diff(&rows, format)?;
        }
        Command::Schema {
            plan,
            receipt,
            verify,
        } => {
            let document = if plan {
                disky::plan::schema().clone()
            } else if receipt {
                disky::receipt::schema().clone()
            } else if verify {
                disky::verify::schema().clone()
            } else {
                schema::document()
            };
            println!("{}", serde_json::to_string_pretty(&document)?);
        }
        Command::Tui { snapshot } => {
            tui::run(snapshot)?;
        }
        Command::Filter { where_, limit } => {
            // Read prior envelope from stdin, filter, re-emit with kind="filter".
            let env = disky::envelope::parse_json(std::io::stdin().lock())?;
            disky::envelope::require_kind(
                &env,
                &[
                    "top", "find", "dirs", "ext", "empty", "old", "filter", "growth",
                ],
            )?;
            let pred = disky::filter::Predicate::parse(where_.as_deref().unwrap_or(""))?;
            let kept: Vec<serde_json::Value> = env
                .records
                .into_iter()
                .filter(|r| pred.matches(r))
                .take(limit)
                .collect();
            if format.is_machine() {
                let payload = json!({
                    "schema_version": SCHEMA_VERSION,
                    "kind": "filter",
                    "input_kind": env.kind,
                    "records": kept,
                });
                println!("{}", payload);
            } else {
                for r in &kept {
                    println!("{}", r);
                }
            }
        }
        Command::Growth {
            since,
            until,
            over,
            over_n,
            fill_target,
            limit,
        } => {
            // --over-n branch: N-snapshot OLS fit. Mutually exclusive with the
            // 2-snapshot --since/--until/--over path. Routes early.
            if let Some(n) = over_n {
                if n < 3 {
                    return Err(DiskyError::new(
                        ExitCode::Usage,
                        "invalid --over-n",
                        format!("need N >= 3, got {n}"),
                    )
                    .into());
                }
                let all = snapshots::list_snapshots();
                let parsed: Vec<(String, i64)> = all
                    .iter()
                    .filter_map(|(p, _)| {
                        let id = snapshots::id_for(p)?;
                        let dt = snapshots::parse_id(&id)?;
                        Some((p.clone(), dt.timestamp()))
                    })
                    .collect();
                if parsed.len() < n {
                    return Err(DiskyError::new(
                        ExitCode::NotFound,
                        "insufficient snapshots",
                        format!(
                            "--over-n {n} requires {n} parseable snapshots; found {}",
                            parsed.len()
                        ),
                    )
                    .into());
                }
                // list_snapshots() returns oldest..newest; take the last N.
                let pick: Vec<(String, i64)> = parsed[parsed.len() - n..].to_vec();
                // Same default as `predict`: probe the volume when unset.
                let fill_target = fill_target.or_else(|| disky::volume::free_bytes(None));
                let rows = query::growth_over_n(&pick, limit, fill_target)?;
                if format.is_machine() {
                    let payload = json!({
                        "schema_version": SCHEMA_VERSION,
                        "kind": "growth_n",
                        "n_snapshots": n,
                        "fill_target": fill_target,
                        "records": rows,
                    });
                    println!("{}", payload);
                } else if rows.is_empty() {
                    println!("No N-snapshot growth detected.");
                } else {
                    println!(
                        "{:<70} {:>14} {:>6} {:>14} {:>24}",
                        "PATH", "B/DAY", "R²", "LATEST B", "FILL BY"
                    );
                    println!("{}", "-".repeat(132));
                    for r in &rows {
                        let path = if r.path.len() > 70 {
                            format!("...{}", &r.path[r.path.len() - 67..])
                        } else {
                            r.path.clone()
                        };
                        println!(
                            "{:<70} {:>14} {:>6.2} {:>14} {:>24}",
                            path,
                            r.slope_bytes_per_day,
                            r.r2,
                            r.latest_bytes,
                            r.projected_fill_date.as_deref().unwrap_or("—")
                        );
                    }
                }
                return Ok(());
            }
            // --over wins over --since. Pick oldest snapshot whose age >= window.
            let resolved_since = if let Some(ref dur) = over {
                let secs = disky::duration::parse_seconds(dur).map_err(|e| {
                    DiskyError::new(ExitCode::Usage, "invalid --over", e.to_string())
                })?;
                let cutoff = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0)
                    - secs;
                let snaps = snapshots::list_snapshots();
                let oldest = snaps
                    .iter()
                    .filter_map(|(p, _)| {
                        let id = snapshots::id_for(p)?;
                        let dt = snapshots::parse_id(&id)?;
                        Some((p.clone(), dt.timestamp()))
                    })
                    .filter(|(_, ts)| *ts <= cutoff)
                    .max_by_key(|(_, ts)| *ts);
                match oldest {
                    Some((p, _)) => p,
                    None => {
                        return Err(DiskyError::new(
                            ExitCode::NotFound,
                            "no snapshot in window",
                            format!(
                                "no snapshot older than {} found (need scan history covering the window)",
                                dur
                            ),
                        )
                        .into())
                    }
                }
            } else {
                snapshots::resolve(&since)?
            };
            let path_b = snapshots::resolve(&until)?;
            let rows = query::growth(&resolved_since, &path_b, limit)?;
            let since_label = over.as_deref().unwrap_or(since.as_str());
            let since = since_label.to_string();
            if format.is_machine() {
                let payload = serde_json::json!({
                    "schema_version": SCHEMA_VERSION,
                    "kind": "growth",
                    "since": since,
                    "until": until,
                    "records": rows,
                });
                println!("{}", payload);
            } else if rows.is_empty() {
                println!("No growth detected between {} and {}.", since, until);
            } else {
                println!(
                    "{:<70} {:>14} {:>14} {:>10}",
                    "PATH", "Δ BYTES", "RATE B/DAY", "KIND"
                );
                println!("{}", "-".repeat(112));
                for r in &rows {
                    println!(
                        "{:<70} {:>14} {:>14.0} {:>10}",
                        if r.path.len() > 70 {
                            format!("...{}", &r.path[r.path.len() - 67..])
                        } else {
                            r.path.clone()
                        },
                        r.delta_bytes,
                        r.rate_bytes_per_day,
                        r.kind
                    );
                }
            }
        }
        Command::Predict { free_bytes } => {
            // Without a budget the fit has nothing to extrapolate against, so
            // fall back to the live volume rather than emitting a null date.
            let budget = free_bytes.or_else(|| disky::volume::free_bytes(None));
            let rec = disky::predict::predict(physical, budget)?;
            if format.is_machine() {
                let payload = json!({
                    "schema_version": SCHEMA_VERSION,
                    "kind": "predict",
                    "record": rec,
                });
                println!("{}", payload);
            } else {
                println!("samples:          {}", rec.samples);
                println!(
                    "current bytes:    {} ({:.2} GB)",
                    rec.current_bytes,
                    rec.current_bytes as f64 / 1024.0_f64.powi(3)
                );
                println!(
                    "growth rate:      {:.2} MB/day",
                    rec.growth_rate_bytes_per_day / 1024.0 / 1024.0
                );
                println!("confidence (r²): {:.3}", rec.confidence_r2);
                match (&rec.fill_at, rec.days_until_fill) {
                    (Some(t), Some(d)) => println!("fill-by:          {} ({:.1} days)", t, d),
                    _ => println!(
                        "fill-by:          (none — {})",
                        rec.reason.as_deref().unwrap_or("unknown")
                    ),
                }
            }
        }
        Command::Free { path } => {
            let target = path
                .or_else(dirs::home_dir)
                .ok_or_else(|| DiskyError::new(ExitCode::Io, "no path", "home dir unavailable"))?;
            let v = disky::volume::probe(&target)
                .map_err(|e| DiskyError::new(ExitCode::Io, "statvfs failed", e.to_string()))?;
            if format.is_machine() {
                let payload = json!({
                    "schema_version": SCHEMA_VERSION,
                    "kind": "volume",
                    "records": [&v],
                });
                println!("{}", payload);
            } else {
                let gb = |b: u64| b as f64 / 1024.0_f64.powi(3);
                println!("Path:  {}", v.path);
                println!("Total: {:>10.1} GB", gb(v.total_bytes));
                println!("Used:  {:>10.1} GB  ({:.0}%)", gb(v.used_bytes), v.used_pct);
                println!("Free:  {:>10.1} GB", gb(v.free_bytes));
            }
        }
        Command::Churn {
            over,
            snapshot,
            limit,
        } => {
            let secs = disky::duration::parse_seconds(&over)
                .map_err(|e| DiskyError::new(ExitCode::Usage, "invalid --over", e.to_string()))?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let cutoff = now - secs;
            let conn = open_snapshot(&snapshot)?;
            let rows = query::churn(&conn, cutoff, limit)?;
            if format.is_machine() {
                let payload = json!({
                    "schema_version": SCHEMA_VERSION,
                    "kind": "churn",
                    "over": over,
                    "cutoff_unix": cutoff,
                    "records": rows,
                });
                println!("{}", payload);
            } else if rows.is_empty() {
                println!("No churn detected within {}.", over);
            } else {
                println!(
                    "{:<60} {:>8} {:>14} {:>10} {:>8}",
                    "PATH", "FILES", "BYTES", "OF TOTAL", "SCORE"
                );
                println!("{}", "-".repeat(108));
                for r in &rows {
                    let truncated = if r.path.len() > 60 {
                        format!("...{}", &r.path[r.path.len() - 57..])
                    } else {
                        r.path.clone()
                    };
                    println!(
                        "{:<60} {:>8} {:>14} {:>9.1}% {:>8.3}",
                        truncated,
                        r.recent_files,
                        r.recent_bytes,
                        r.churn_score * 100.0,
                        r.churn_score
                    );
                }
            }
        }
        Command::Empty { snapshot, limit } => {
            let conn = open_snapshot(&snapshot)?;
            let rows = query::empty_files(&conn, limit)?;
            // Reuse FileRow renderer; `empty` envelope kind for agents.
            if format.is_machine() {
                let payload = serde_json::json!({
                    "schema_version": SCHEMA_VERSION,
                    "kind": "empty",
                    "records": rows,
                });
                println!("{}", payload);
            } else if rows.is_empty() {
                println!("No empty files found.");
            } else {
                for r in &rows {
                    println!("{}", r.path);
                }
            }
        }
        Command::Old {
            older_than,
            snapshot,
            limit,
        } => {
            let secs = disky::duration::parse_seconds(&older_than).map_err(|e| {
                DiskyError::new(ExitCode::Usage, "invalid --older-than", e.to_string())
            })?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let cutoff = now - secs;
            let conn = open_snapshot(&snapshot)?;
            let rows = query::old_files(&conn, cutoff, limit)?;
            if format.is_machine() {
                let payload = serde_json::json!({
                    "schema_version": SCHEMA_VERSION,
                    "kind": "old",
                    "cutoff_unix": cutoff,
                    "older_than": older_than,
                    "records": rows,
                });
                println!("{}", payload);
            } else if rows.is_empty() {
                println!("No files older than {}.", older_than);
            } else {
                for r in &rows {
                    println!(
                        "{:<70} {}",
                        r.path,
                        r.mtime.as_deref().unwrap_or("(no mtime)")
                    );
                }
            }
        }
        Command::Guard { threshold, action } => guard_cmd::run(threshold, action, format)?,
        Command::Forget {
            keep_last,
            keep_daily,
            keep_weekly,
            keep_monthly,
            keep_yearly,
            apply,
        } => {
            let p = Policy {
                keep_last,
                keep_daily,
                keep_weekly,
                keep_monthly,
                keep_yearly,
            };
            if p.is_empty() {
                return Err(DiskyError::new(
                    ExitCode::Usage,
                    "no retention policy",
                    "pass at least one --keep-last / --keep-daily / --keep-weekly / --keep-monthly / --keep-yearly",
                )
                .into());
            }
            let snaps: Vec<SnapshotMeta> = snapshots::list_snapshots()
                .into_iter()
                .filter_map(|(path, bytes)| {
                    let id = snapshots::id_for(&path)?;
                    let created = snapshots::parse_id(&id).map(|d| d.to_rfc3339());
                    Some(SnapshotMeta {
                        id,
                        path,
                        bytes,
                        created,
                    })
                })
                .collect();
            let plan = apply_policy(&snaps, &p);
            if apply {
                for s in &plan.removed {
                    std::fs::remove_file(&s.path).map_err(|e| {
                        DiskyError::io(format!("failed to remove {}: {}", s.path, e))
                    })?;
                }
            }
            let payload = json!({
                "schema_version": SCHEMA_VERSION,
                "kind": "forget",
                "applied": apply,
                "kept": plan.kept,
                "removed": plan.removed,
                "skipped_unparseable": plan.skipped_unparseable,
                "total_removed_bytes": plan.total_removed_bytes,
            });
            if format.is_machine() {
                println!("{}", payload);
            } else {
                println!(
                    "{} dry-run · kept {} · would-remove {} · {} bytes",
                    if apply { "applied" } else { "DRY-RUN" },
                    plan.kept.len(),
                    plan.removed.len(),
                    plan.total_removed_bytes
                );
            }
        }
        Command::List => {
            let snaps = snapshots::list_snapshots();
            if format.is_machine() {
                let records: Vec<_> = snaps
                    .iter()
                    .map(|(path, size)| {
                        json!({
                            "path": path,
                            "id": snapshots::id_for(path),
                            "bytes": size,
                        })
                    })
                    .collect();
                let payload = json!({
                    "schema_version": SCHEMA_VERSION,
                    "kind": "snapshots",
                    "records": records,
                });
                println!("{}", payload);
            } else if snaps.is_empty() {
                println!("No snapshots found. Run `disky scan` first.");
            } else {
                for (path, size) in snaps {
                    let id = snapshots::id_for(&path).unwrap_or_default();
                    println!(
                        "{:24} {:>10} {}",
                        id,
                        humansize::format_size(size, humansize::BINARY),
                        path,
                    );
                }
            }
        }
    }

    Ok(())
}
