//! `disky guard` command handlers: parse, call `disky::guard`, print.

use crate::cli::{GuardAction, HooksAction};
use disky::config::Config;
use disky::exit::{DiskyError, ExitCode};
use disky::guard::{self, Space};
use disky::query::SCHEMA_VERSION;
use disky::render::Format;
use serde_json::{json, Value};

pub fn run(
    threshold_flag: Option<String>,
    action: Option<GuardAction>,
    format: Format,
) -> anyhow::Result<()> {
    let config = Config::load()?;
    // `--threshold` works on every guard command: a bad unit is exit 2 even
    // where the value is not used (`guard hooks`).
    if let Some(v) = threshold_flag.as_deref() {
        guard::parse_size(v)?;
    }
    match action {
        None => status(threshold_flag.as_deref(), &config, format),
        Some(GuardAction::Threshold { value, reset }) => {
            if threshold_flag.is_some() && (value.is_some() || reset) {
                return Err(DiskyError::new(
                    ExitCode::Usage,
                    "usage error",
                    "--threshold overrides one run and cannot be combined with saving or resetting; drop one of them",
                )
                .into());
            }
            threshold(threshold_flag.as_deref(), value, reset, &config, format)
        }
        Some(GuardAction::Run { apply }) => {
            run_hooks(threshold_flag.as_deref(), apply, &config, format)
        }
        Some(GuardAction::Hooks { action: None }) => hooks(format),
        Some(GuardAction::Hooks {
            action: Some(HooksAction::Init),
        }) => hooks_init(format),
    }
}

/// Print records the way every disky command does: `--format json` is one
/// `{schema_version, kind, records}` envelope (plus `extra` top-level fields),
/// `--format ndjson` is one bare record per line.
fn emit(format: Format, kind: &str, records: Value, extra: &[(&str, Value)]) {
    if format == Format::Ndjson {
        for r in records.as_array().into_iter().flatten() {
            println!("{}", r);
        }
        return;
    }
    let mut v = json!({ "schema_version": SCHEMA_VERSION, "kind": kind, "records": records });
    let o = v.as_object_mut().expect("object");
    for (k, val) in extra {
        o.insert((*k).to_string(), val.clone());
    }
    println!("{}", v);
}

fn config_dir() -> Result<std::path::PathBuf, DiskyError> {
    Config::dir().ok_or_else(|| DiskyError::io("no config folder: set DISKY_CONFIG_PATH or HOME"))
}

fn low_space(space: Space, threshold: u64) -> anyhow::Error {
    DiskyError::low_space(format!(
        "free {} is below the {} threshold",
        guard::fmt_size(space.free),
        guard::fmt_size(threshold)
    ))
    .into()
}

fn status(flag: Option<&str>, config: &Config, format: Format) -> anyhow::Result<()> {
    let (threshold, _) = guard::resolve_threshold(flag, config)?;
    let space = guard::disk_space(&guard::watched_path())?;
    let low = guard::is_low(space, threshold);
    if format.is_machine() {
        let record = json!({
            "free_bytes": space.free,
            "total_bytes": space.total,
            "threshold_bytes": threshold,
            "low": low,
        });
        emit(format, "guard", json!([record]), &[]);
    } else {
        println!("{}", guard::status_line(space, threshold));
    }
    if low {
        return Err(low_space(space, threshold));
    }
    Ok(())
}

fn threshold(
    flag: Option<&str>,
    value: Option<String>,
    reset: bool,
    config: &Config,
    format: Format,
) -> anyhow::Result<()> {
    let (text, bytes, source) = if reset {
        let path = Config::default_path().ok_or_else(|| DiskyError::io("no config folder"))?;
        guard::reset_threshold(&path)?;
        (
            "15GiB".to_string(),
            guard::DEFAULT_THRESHOLD_BYTES,
            guard::ThresholdSource::Default,
        )
    } else if let Some(value) = value {
        let path = Config::default_path().ok_or_else(|| DiskyError::io("no config folder"))?;
        let canonical = guard::save_threshold(&path, &value)?;
        let bytes = guard::parse_size(&canonical)?;
        (canonical, bytes, guard::ThresholdSource::Config)
    } else {
        // Show: the value this run uses (`--threshold`, else saved, else 15 GiB).
        let (bytes, source) = guard::resolve_threshold(flag, config)?;
        let text = match source {
            guard::ThresholdSource::Override => guard::canonical_size(flag.unwrap_or_default())?,
            guard::ThresholdSource::Config => config.guard.threshold.clone().unwrap_or_default(),
            guard::ThresholdSource::Default => "15GiB".to_string(),
        };
        (text, bytes, source)
    };
    if format.is_machine() {
        let record = json!({
            "threshold_bytes": bytes,
            "threshold": text,
            "source": source,
        });
        emit(format, "guard-threshold", json!([record]), &[]);
    } else {
        println!("{} ({})", guard::fmt_size(bytes), source.label());
    }
    Ok(())
}

fn run_hooks(
    flag: Option<&str>,
    apply: bool,
    config: &Config,
    format: Format,
) -> anyhow::Result<()> {
    let (threshold, _) = guard::resolve_threshold(flag, config)?;
    let dir = config_dir()?;
    let hooks = guard::list_hooks(&dir)?;
    let _lock = guard::RunLock::acquire(&dir)?;
    let watched = guard::watched_path();
    let mut probe = || guard::disk_space(&watched);
    let report = guard::run_hooks(&hooks, apply, threshold, guard::HOOK_TIMEOUT, &mut probe)?;

    let after = Space {
        free: report.free_after_bytes,
        total: report.total_bytes,
    };
    if format.is_machine() {
        emit(
            format,
            "guard-run",
            json!(report.records),
            &[
                ("applied", json!(report.applied)),
                ("threshold_bytes", json!(report.threshold_bytes)),
                ("total_bytes", json!(report.total_bytes)),
                ("free_before_bytes", json!(report.free_before_bytes)),
                ("free_after_bytes", json!(report.free_after_bytes)),
                ("ok", json!(report.ok)),
            ],
        );
    } else {
        let before = Space {
            free: report.free_before_bytes,
            total: report.total_bytes,
        };
        println!("{}", guard::status_line(before, threshold));
        if hooks.is_empty() {
            println!(
                "no hooks in {}; run `disky guard hooks init`",
                guard::hooks_dir_of(&dir).display()
            );
        }
        for r in &report.records {
            println!("{}", r.line());
        }
        if apply {
            println!("{}", guard::status_line(after, threshold));
        } else {
            println!(
                "dry-run: nothing deleted; free would reach about {} GiB. `--apply` runs the hooks",
                format_args!("{:.1}", after.free as f64 / (1u64 << 30) as f64)
            );
        }
    }
    if apply && !report.ok {
        return Err(low_space(after, threshold));
    }
    Ok(())
}

fn hooks(format: Format) -> anyhow::Result<()> {
    let dir = config_dir()?;
    let hooks = guard::list_hooks(&dir)?;
    if format.is_machine() {
        emit(format, "guard-hooks", json!(hooks), &[]);
        return Ok(());
    }
    if hooks.is_empty() {
        println!(
            "no hooks in {}; run `disky guard hooks init`",
            guard::hooks_dir_of(&dir).display()
        );
    }
    for h in &hooks {
        let note = match (h.status, h.detail.as_deref()) {
            ("ok", _) => "ok".to_string(),
            ("not-executable", d) => format!("not executable: {}", d.unwrap_or("")),
            ("old-starter", d) => format!("old starter, not run: {}", d.unwrap_or("")),
            (_, d) => format!("missing interpreter: {}", d.unwrap_or("")),
        };
        println!("{}  {}", h.name, note);
    }
    Ok(())
}

fn hooks_init(format: Format) -> anyhow::Result<()> {
    let dir = config_dir()?;
    let written = guard::init_hooks(&dir)?;
    // A file `init` kept may be an old starter: say so, `init` never rewrites it.
    let old: Vec<String> = guard::list_hooks(&dir)?
        .into_iter()
        .filter(|h| h.status == "old-starter")
        .map(|h| h.name)
        .collect();
    if format.is_machine() {
        let records: Vec<Value> = written
            .iter()
            .map(|(hook, created)| {
                let mut record = json!({ "hook": hook, "created": created });
                if old.contains(hook) {
                    record["old_starter"] = json!(true);
                }
                record
            })
            .collect();
        emit(format, "guard-hooks-init", json!(records), &[]);
        return Ok(());
    }
    for (name, created) in &written {
        println!(
            "{}  {}",
            name,
            if *created {
                "created"
            } else if old.contains(name) {
                "kept: an OLD starter that guard will not run; rm it and run `disky guard hooks init` again"
            } else {
                "kept (already there)"
            }
        );
    }
    println!("hooks are in {}", guard::hooks_dir_of(&dir).display());
    Ok(())
}
