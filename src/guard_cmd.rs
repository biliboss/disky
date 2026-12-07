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
    match action {
        None => status(threshold_flag.as_deref(), &config, format),
        Some(GuardAction::Threshold { value, reset }) => {
            if threshold_flag.is_some() {
                return Err(DiskyError::new(
                    ExitCode::Usage,
                    "usage error",
                    "--threshold overrides one run; use `disky guard threshold <SIZE>` to save one",
                )
                .into());
            }
            threshold(value, reset, &config, format)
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

fn envelope(kind: &str, records: Value) -> Value {
    json!({ "schema_version": SCHEMA_VERSION, "kind": kind, "records": records })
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
        println!("{}", envelope("guard", json!([record])));
    } else {
        println!("{}", guard::status_line(space, threshold));
    }
    if low {
        return Err(low_space(space, threshold));
    }
    Ok(())
}

fn threshold(
    value: Option<String>,
    reset: bool,
    config: &Config,
    format: Format,
) -> anyhow::Result<()> {
    let (text, bytes, source) = if reset {
        let path = Config::default_path().ok_or_else(|| DiskyError::io("no config folder"))?;
        guard::reset_threshold(&path)?;
        (None, guard::DEFAULT_THRESHOLD_BYTES, "default")
    } else if let Some(value) = value {
        let path = Config::default_path().ok_or_else(|| DiskyError::io("no config folder"))?;
        let canonical = guard::save_threshold(&path, &value)?;
        let bytes = guard::parse_size(&canonical)?;
        (Some(canonical), bytes, "config")
    } else {
        let (bytes, source) = guard::resolve_threshold(None, config)?;
        (
            config.guard.threshold.clone(),
            bytes,
            if source == guard::ThresholdSource::Config {
                "config"
            } else {
                "default"
            },
        )
    };
    if format.is_machine() {
        let record = json!({
            "threshold_bytes": bytes,
            "threshold": text.clone().unwrap_or_else(|| "15GiB".into()),
            "source": source,
        });
        println!("{}", envelope("guard-threshold", json!([record])));
    } else {
        println!("{} ({})", guard::fmt_size(bytes), source);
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
        let mut v = envelope("guard-run", json!(report.records));
        let o = v.as_object_mut().expect("object");
        o.insert("applied".into(), json!(report.applied));
        o.insert("threshold_bytes".into(), json!(report.threshold_bytes));
        o.insert("total_bytes".into(), json!(report.total_bytes));
        o.insert("free_before_bytes".into(), json!(report.free_before_bytes));
        o.insert("free_after_bytes".into(), json!(report.free_after_bytes));
        o.insert("ok".into(), json!(report.ok));
        println!("{}", v);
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
        println!("{}", envelope("guard-hooks", json!(hooks)));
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
            (_, d) => format!("missing interpreter: {}", d.unwrap_or("")),
        };
        println!("{}  {}", h.name, note);
    }
    Ok(())
}

fn hooks_init(format: Format) -> anyhow::Result<()> {
    let dir = config_dir()?;
    let written = guard::init_hooks(&dir)?;
    if format.is_machine() {
        let records: Vec<Value> = written
            .iter()
            .map(|(hook, created)| json!({ "hook": hook, "created": created }))
            .collect();
        println!("{}", envelope("guard-hooks-init", json!(records)));
        return Ok(());
    }
    for (name, created) in &written {
        println!(
            "{}  {}",
            name,
            if *created {
                "created"
            } else {
                "kept (already there)"
            }
        );
    }
    println!("hooks are in {}", guard::hooks_dir_of(&dir).display());
    Ok(())
}
