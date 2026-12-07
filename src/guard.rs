//! `disky guard` — keep free disk space above a threshold.
//!
//! The guard only decides *when* to clean. The cleaning is done by hooks:
//! executable scripts in `<config dir>/hooks/`, run in name order until the
//! disk is back above the threshold. `disky guard` itself only reads.
//!
//! Hook contract: `DISKY_APPLY=1` in the environment means delete, anything
//! else means measure only. The last stdout line, when it is an integer, is
//! the bytes freed (or that would be freed). Exit 75 means "skipped, the
//! tool is in use". Any other non-zero exit is a failure.

use serde::Serialize;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::exit::{DiskyError, ExitCode};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;

/// Threshold used when neither `--threshold` nor `config.toml` sets one.
pub const DEFAULT_THRESHOLD_BYTES: u64 = 15 * GIB;
/// A hook still running after this long is stopped and reported.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(120);
/// Exit status a hook uses to say "skipped, tool in use" (EX_TEMPFAIL).
pub const HOOK_SKIPPED_EXIT: i32 = 75;

/// Starter hooks written by `disky guard hooks init`, in run order.
pub const STARTER_HOOKS: [(&str, &str); 5] = [
    (
        "10-rust-targets",
        include_str!("guard_hooks/10-rust-targets"),
    ),
    ("20-deps", include_str!("guard_hooks/20-deps")),
    ("30-pnpm", include_str!("guard_hooks/30-pnpm")),
    ("40-uv", include_str!("guard_hooks/40-uv")),
    ("50-caches", include_str!("guard_hooks/50-caches")),
];

// ---------------------------------------------------------------- sizes

/// Parse `15G`, `15GiB`, `512M`, `512MiB`, `12.5G` into bytes. A unit is
/// required and `G`/`M` are binary (GiB/MiB), matching what `df` reports.
pub fn parse_size(input: &str) -> Result<u64, DiskyError> {
    let (num, unit) = split_size(input)?;
    let bytes = if num.contains('.') {
        let n: f64 = num.parse().map_err(|_| bad_size(input, "not a number"))?;
        (n * unit as f64).round() as u64
    } else {
        let n: u64 = num.parse().map_err(|_| bad_size(input, "not a number"))?;
        n.checked_mul(unit)
            .ok_or_else(|| bad_size(input, "too large"))?
    };
    if bytes == 0 {
        return Err(bad_size(input, "must be greater than zero"));
    }
    Ok(bytes)
}

/// Normalised text saved to `config.toml`: `20G` → `20GiB`.
pub fn canonical_size(input: &str) -> Result<String, DiskyError> {
    parse_size(input)?;
    let (num, unit) = split_size(input)?;
    Ok(format!(
        "{}{}",
        num,
        if unit == GIB { "GiB" } else { "MiB" }
    ))
}

fn split_size(input: &str) -> Result<(&str, u64), DiskyError> {
    let s = input.trim();
    let end = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = (&s[..end], s[end..].trim());
    if num.is_empty() {
        return Err(bad_size(input, "expected a number, like 15G"));
    }
    match unit.to_ascii_lowercase().as_str() {
        "g" | "gib" => Ok((num, GIB)),
        "m" | "mib" => Ok((num, MIB)),
        "" => Err(bad_size(input, "missing unit (use G, GiB, M or MiB)")),
        other => Err(bad_size(
            input,
            &format!("unknown unit '{}' (use G, GiB, M or MiB)", other),
        )),
    }
}

fn bad_size(input: &str, why: &str) -> DiskyError {
    DiskyError::new(
        ExitCode::Usage,
        "bad threshold",
        format!("'{}': {}", input, why),
    )
}

/// `3.5 GiB`, `512 MiB`, `0 B`: up to two decimals, trailing zeros dropped.
pub fn fmt_size(bytes: u64) -> String {
    let (value, unit) = if bytes >= GIB {
        (bytes as f64 / GIB as f64, "GiB")
    } else if bytes >= MIB {
        (bytes as f64 / MIB as f64, "MiB")
    } else if bytes >= KIB {
        (bytes as f64 / KIB as f64, "KiB")
    } else {
        return format!("{} B", bytes);
    };
    let text = format!("{:.2}", value);
    format!(
        "{} {}",
        text.trim_end_matches('0').trim_end_matches('.'),
        unit
    )
}

// ---------------------------------------------------------------- space

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    pub free: u64,
    pub total: u64,
}

/// Free and total bytes of the volume that holds `path`, as a normal user
/// sees them (`statvfs`).
#[allow(clippy::unnecessary_cast)] // field widths differ between macOS and Linux
pub fn disk_space(path: &Path) -> Result<Space, DiskyError> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| DiskyError::io(format!("bad path {}", path.display())))?;
    // SAFETY: `s` is a plain C struct that statvfs fills; `c` is NUL-terminated.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(DiskyError::io(format!(
            "statvfs {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    let frsize = s.f_frsize as u64;
    Ok(Space {
        free: s.f_bavail as u64 * frsize,
        total: s.f_blocks as u64 * frsize,
    })
}

/// The volume the guard watches: the one that holds `$HOME`.
pub fn watched_path() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// `free 10.6 / 228 GiB · LOW`
pub fn status_line(space: Space, threshold: u64) -> String {
    format!(
        "free {:.1} / {:.0} GiB · {}",
        space.free as f64 / GIB as f64,
        space.total as f64 / GIB as f64,
        if is_low(space, threshold) {
            "LOW"
        } else {
            "OK"
        }
    )
}

pub fn is_low(space: Space, threshold: u64) -> bool {
    space.free < threshold
}

// ------------------------------------------------------------ threshold

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThresholdSource {
    Default,
    Config,
    Override,
}

impl ThresholdSource {
    pub fn label(self) -> &'static str {
        match self {
            ThresholdSource::Default => "default",
            ThresholdSource::Config => "config",
            ThresholdSource::Override => "this run only",
        }
    }
}

/// `--threshold` wins, then `[guard] threshold` in `config.toml`, then 15 GiB.
pub fn resolve_threshold(
    flag: Option<&str>,
    config: &Config,
) -> Result<(u64, ThresholdSource), DiskyError> {
    if let Some(v) = flag {
        return Ok((parse_size(v)?, ThresholdSource::Override));
    }
    match config.guard.threshold.as_deref() {
        Some(v) => Ok((parse_size(v)?, ThresholdSource::Config)),
        None => Ok((DEFAULT_THRESHOLD_BYTES, ThresholdSource::Default)),
    }
}

/// Save `[guard] threshold` to `config.toml`, keeping every other key and
/// comment. Creates the config folder when it is missing.
pub fn save_threshold(config_path: &Path, value: &str) -> Result<String, DiskyError> {
    let canonical = canonical_size(value)?;
    let mut doc = read_config_doc(config_path)?;
    if !doc.contains_key("guard") {
        // A real `[guard]` section, not an inline `guard = { … }`.
        doc["guard"] = toml_edit::table();
    }
    doc["guard"]["threshold"] = toml_edit::value(canonical.clone());
    write_config_doc(config_path, &doc)?;
    Ok(canonical)
}

/// Remove the saved threshold; back to the 15 GiB default.
pub fn reset_threshold(config_path: &Path) -> Result<(), DiskyError> {
    let dir = config_dir_of(config_path);
    // Nothing saved yet: the default already applies.
    if matches!(fs::symlink_metadata(dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(());
    }
    check_dir(dir, false)?;
    if !config_path.exists() {
        return Ok(());
    }
    let mut doc = read_config_doc(config_path)?;
    if let Some(guard) = doc.get_mut("guard").and_then(|g| g.as_table_mut()) {
        guard.remove("threshold");
        if guard.is_empty() {
            doc.remove("guard");
        }
    }
    write_config_doc(config_path, &doc)
}

fn read_config_doc(path: &Path) -> Result<toml_edit::DocumentMut, DiskyError> {
    check_dir(config_dir_of(path), true)?;
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(DiskyError::io(format!("read {}: {}", path.display(), e))),
    };
    text.parse::<toml_edit::DocumentMut>().map_err(|e| {
        DiskyError::new(
            ExitCode::Usage,
            "bad config",
            format!("parse config {}: {}", path.display(), e),
        )
    })
}

fn write_config_doc(path: &Path, doc: &toml_edit::DocumentMut) -> Result<(), DiskyError> {
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, doc.to_string())
        .and_then(|_| fs::rename(&tmp, path))
        .map_err(|e| DiskyError::io(format!("write {}: {}", path.display(), e)))
}

// -------------------------------------------------------------- folders

/// The folder that holds `config.toml` and `hooks/`.
pub fn config_dir_of(config_path: &Path) -> &Path {
    match config_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

pub fn hooks_dir_of(config_dir: &Path) -> PathBuf {
    config_dir.join("hooks")
}

/// Make sure `dir` is a usable folder. A broken link (an unmounted volume)
/// or a file in the way is exit 3 with a message that names the path; a
/// missing folder is created when `create` is set, else exit 3 too.
pub fn check_dir(dir: &Path, create: bool) -> Result<(), DiskyError> {
    match fs::symlink_metadata(dir) {
        Ok(_) => {
            if fs::metadata(dir).is_err() {
                let target = fs::read_link(dir)
                    .map(|t| t.display().to_string())
                    .unwrap_or_else(|_| "?".into());
                return Err(DiskyError::io(format!(
                    "{} is a broken link to {}; mount that volume or replace the link with a folder",
                    dir.display(),
                    target
                )));
            }
            if !fs::metadata(dir).map(|m| m.is_dir()).unwrap_or(false) {
                return Err(DiskyError::io(format!("{} is not a folder", dir.display())));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if create {
                fs::create_dir_all(dir)
                    .map_err(|e| DiskyError::io(format!("create folder {}: {}", dir.display(), e)))
            } else {
                Err(DiskyError::io(format!(
                    "folder {} is missing",
                    dir.display()
                )))
            }
        }
        Err(e) => Err(DiskyError::io(format!("{}: {}", dir.display(), e))),
    }
}

// ---------------------------------------------------------------- hooks

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum HookProblem {
    NotExecutable,
    MissingInterpreter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hook {
    pub name: String,
    pub path: PathBuf,
    /// `ok`, `not-executable` or `missing-interpreter`.
    pub status: &'static str,
    /// Why it cannot run, when `status` is not `ok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Hook {
    pub fn runnable(&self) -> bool {
        self.status == "ok"
    }
}

/// The hooks in run order (name order). A missing or broken folder is exit 3
/// with a hint to run `disky guard hooks init`.
pub fn list_hooks(config_dir: &Path) -> Result<Vec<Hook>, DiskyError> {
    check_dir(config_dir, false)?;
    let dir = hooks_dir_of(config_dir);
    check_dir(&dir, false).map_err(|e| {
        DiskyError::io(format!(
            "{}; run `disky guard hooks init` to create it",
            e.detail
        ))
    })?;
    let mut hooks = Vec::new();
    let entries =
        fs::read_dir(&dir).map_err(|e| DiskyError::io(format!("read {}: {}", dir.display(), e)))?;
    for entry in entries {
        let entry = entry.map_err(|e| DiskyError::io(format!("read {}: {}", dir.display(), e)))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if name.starts_with('.') || !fs::metadata(&path).map(|m| m.is_file()).unwrap_or(false) {
            continue;
        }
        let (status, detail) = match inspect(&path) {
            None => ("ok", None),
            Some((HookProblem::NotExecutable, d)) => ("not-executable", Some(d)),
            Some((HookProblem::MissingInterpreter, d)) => ("missing-interpreter", Some(d)),
        };
        hooks.push(Hook {
            name,
            path,
            status,
            detail,
        });
    }
    hooks.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(hooks)
}

fn inspect(path: &Path) -> Option<(HookProblem, String)> {
    let mode = fs::metadata(path).ok()?.permissions().mode();
    if mode & 0o111 == 0 {
        return Some((HookProblem::NotExecutable, "chmod +x to enable it".into()));
    }
    let mut head = [0u8; 256];
    let n = File::open(path).and_then(|mut f| f.read(&mut head)).ok()?;
    let head = &head[..n];
    if !head.starts_with(b"#!") {
        return Some((
            HookProblem::MissingInterpreter,
            "no #! line to say which interpreter runs it".into(),
        ));
    }
    let line = String::from_utf8_lossy(head.split(|&b| b == b'\n').next().unwrap_or(&[]))
        .trim_start_matches("#!")
        .trim()
        .to_string();
    let mut words = line.split_whitespace();
    let interp = words.next().unwrap_or("");
    let wanted = if Path::new(interp).file_name().and_then(|n| n.to_str()) == Some("env") {
        words
            .find(|w| !w.starts_with('-') && !w.contains('='))
            .unwrap_or("")
    } else {
        interp
    };
    if wanted.is_empty() || !interpreter_exists(wanted) {
        return Some((
            HookProblem::MissingInterpreter,
            format!("interpreter missing: {}", wanted),
        ));
    }
    None
}

fn interpreter_exists(name: &str) -> bool {
    let is_exec = |p: &Path| {
        fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    };
    if name.contains('/') {
        return is_exec(Path::new(name));
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|d| is_exec(&d.join(name))))
        .unwrap_or(false)
}

/// Write the starter hooks. Existing files are kept: returns `(name, created)`.
pub fn init_hooks(config_dir: &Path) -> Result<Vec<(String, bool)>, DiskyError> {
    check_dir(config_dir, true)?;
    let dir = hooks_dir_of(config_dir);
    check_dir(&dir, true)?;
    let mut out = Vec::new();
    for (name, body) in STARTER_HOOKS {
        let path = dir.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(body.as_bytes())
                    .map_err(|e| DiskyError::io(format!("write {}: {}", path.display(), e)))?;
                out.push((name.to_string(), true));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                out.push((name.to_string(), false));
            }
            Err(e) => {
                return Err(DiskyError::io(format!("write {}: {}", path.display(), e)));
            }
        }
    }
    Ok(out)
}

// ----------------------------------------------------------------- lock

/// Held for the whole of a `guard run`; one at a time per config folder.
#[derive(Debug)]
pub struct RunLock {
    _file: File,
}

impl RunLock {
    pub fn acquire(config_dir: &Path) -> Result<Self, DiskyError> {
        check_dir(config_dir, true)?;
        let path = config_dir.join("guard.lock");
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| DiskyError::io(format!("open {}: {}", path.display(), e)))?;
        // SAFETY: plain flock on a descriptor we own; released when `file` drops.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                DiskyError::lock_held(format!(
                    "another `disky guard run` is in progress ({})",
                    path.display()
                ))
            } else {
                DiskyError::io(format!("lock {}: {}", path.display(), err))
            });
        }
        Ok(RunLock { _file: file })
    }
}

// ------------------------------------------------------------------ run

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum HookStatus {
    /// Applied: bytes freed.
    Freed,
    /// Dry run: bytes it would free (`bytes` is null when the hook cannot say).
    WouldFree,
    Skipped,
    Failed,
    TimedOut,
    /// Free space was already above the threshold; the hook did not run.
    NotNeeded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookOutcome {
    pub hook: String,
    pub status: HookStatus,
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl HookOutcome {
    /// One line for text output.
    pub fn line(&self) -> String {
        let size = |b: Option<u64>| b.map(fmt_size).unwrap_or_else(|| "unknown".into());
        let detail = self
            .detail
            .as_deref()
            .map(|d| format!(" ({})", d))
            .unwrap_or_default();
        match self.status {
            HookStatus::Freed => format!("{}  freed {}", self.hook, size(self.bytes)),
            HookStatus::WouldFree => format!("{}  would free {}", self.hook, size(self.bytes)),
            HookStatus::Skipped => format!("{}  skipped: {}", self.hook, self.reason()),
            HookStatus::Failed => format!("{}  failed: {}", self.hook, self.reason()),
            HookStatus::TimedOut => format!("{}  timed out: {}", self.hook, self.reason()),
            HookStatus::NotNeeded => format!("{}  not needed{}", self.hook, detail),
        }
    }

    fn reason(&self) -> &str {
        self.detail.as_deref().unwrap_or("")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RunReport {
    pub applied: bool,
    pub threshold_bytes: u64,
    pub total_bytes: u64,
    pub free_before_bytes: u64,
    /// Measured after the hooks when applied; projected from the known sizes
    /// on a dry run.
    pub free_after_bytes: u64,
    pub ok: bool,
    pub records: Vec<HookOutcome>,
}

/// Run `hooks` in order. When `apply`, stop as soon as free space is back at
/// or above `threshold`; otherwise measure every hook and delete nothing.
pub fn run_hooks(
    hooks: &[Hook],
    apply: bool,
    threshold: u64,
    timeout: Duration,
    space: &mut dyn FnMut() -> Result<Space, DiskyError>,
) -> Result<RunReport, DiskyError> {
    let start = space()?;
    let mut current = start;
    let mut records = Vec::with_capacity(hooks.len());
    let mut projected: u64 = 0;

    for hook in hooks {
        if apply && !is_low(current, threshold) {
            records.push(HookOutcome {
                hook: hook.name.clone(),
                status: HookStatus::NotNeeded,
                bytes: None,
                detail: Some("enough room already".into()),
            });
            continue;
        }
        if !hook.runnable() {
            records.push(HookOutcome {
                hook: hook.name.clone(),
                status: HookStatus::Skipped,
                bytes: None,
                detail: hook.detail.clone(),
            });
            continue;
        }
        let result = run_hook(hook, apply, timeout);
        // Whatever the hook's exit, it may have deleted before it stopped (a
        // timeout in the middle of `rm -rf`, an error after a prune): read the
        // disk again, so the stop rule and the final report use what is there.
        let mut delta = 0;
        if apply {
            let after = space()?;
            delta = after.free.saturating_sub(current.free);
            current = after;
        }
        // "· freed 6 GiB before it stopped", for a hook that did not finish.
        let partial = |why: String| {
            if delta > 0 {
                let note = format!("freed {} before it stopped", fmt_size(delta));
                if why.is_empty() {
                    note
                } else {
                    format!("{} · {}", why, note)
                }
            } else {
                why
            }
        };
        let outcome = match result {
            HookResult::Done { bytes } if apply => HookOutcome {
                hook: hook.name.clone(),
                status: HookStatus::Freed,
                bytes: Some(bytes.unwrap_or(delta)),
                detail: None,
            },
            HookResult::Done { bytes } => {
                projected = projected.saturating_add(bytes.unwrap_or(0));
                HookOutcome {
                    hook: hook.name.clone(),
                    status: HookStatus::WouldFree,
                    bytes,
                    detail: None,
                }
            }
            HookResult::InUse(why) => HookOutcome {
                hook: hook.name.clone(),
                status: HookStatus::Skipped,
                bytes: None,
                detail: Some(partial(if why.is_empty() {
                    "in use".into()
                } else {
                    format!("in use: {}", why)
                })),
            },
            HookResult::Failed(why) => HookOutcome {
                hook: hook.name.clone(),
                status: HookStatus::Failed,
                bytes: None,
                detail: Some(partial(why)),
            },
            HookResult::TimedOut => HookOutcome {
                hook: hook.name.clone(),
                status: HookStatus::TimedOut,
                bytes: None,
                detail: Some(partial(format!("stopped after {:?}", timeout))),
            },
        };
        records.push(outcome);
    }

    let free_after = if apply {
        current.free
    } else {
        start.free.saturating_add(projected)
    };
    Ok(RunReport {
        applied: apply,
        threshold_bytes: threshold,
        total_bytes: start.total,
        free_before_bytes: start.free,
        free_after_bytes: free_after,
        ok: free_after >= threshold,
        records,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum HookResult {
    Done { bytes: Option<u64> },
    InUse(String),
    Failed(String),
    TimedOut,
}

fn drain<R: Read + Send + 'static>(mut r: R) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = r.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    })
}

fn run_hook(hook: &Hook, apply: bool, timeout: Duration) -> HookResult {
    let mut cmd = Command::new(&hook.path);
    cmd.env("DISKY_APPLY", if apply { "1" } else { "0" })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Own process group, so a timeout stops the hook's children too.
        .process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return HookResult::Failed(format!("cannot start: {}", e)),
    };
    let out = drain(child.stdout.take().expect("piped"));
    let err = drain(child.stderr.take().expect("piped"));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() >= deadline => break None,
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(e) => return HookResult::Failed(format!("wait: {}", e)),
        }
    };
    let Some(status) = status else {
        // SAFETY: signalling the process group we created for this child.
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        let _ = child.kill();
        let _ = child.wait();
        let _ = out.join();
        let _ = err.join();
        return HookResult::TimedOut;
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    let first_err = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("");

    match status.code() {
        Some(0) => HookResult::Done {
            bytes: stdout
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .and_then(|l| l.trim().parse::<u64>().ok()),
        },
        Some(HOOK_SKIPPED_EXIT) => HookResult::InUse(first_err.trim().to_string()),
        Some(code) => HookResult::Failed(if first_err.is_empty() {
            format!("exit {}", code)
        } else {
            format!("exit {}: {}", code, first_err.trim())
        }),
        None => HookResult::Failed("killed by a signal".into()),
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::unix::fs::symlink;

    fn write_hook(dir: &Path, name: &str, body: &str) -> Hook {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{}\n", body)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        Hook {
            name: name.into(),
            path,
            status: "ok",
            detail: None,
        }
    }

    fn space(free: u64) -> Space {
        Space {
            free,
            total: 100 * GIB,
        }
    }

    #[test]
    fn parse_size_units() {
        assert_eq!(parse_size("15G").unwrap(), 15 * GIB);
        assert_eq!(parse_size("15GiB").unwrap(), 15 * GIB);
        assert_eq!(parse_size("15gib").unwrap(), 15 * GIB);
        assert_eq!(parse_size("512M").unwrap(), 512 * MIB);
        assert_eq!(parse_size("512MiB").unwrap(), 512 * MIB);
        assert_eq!(parse_size(" 12.5G ").unwrap(), 12 * GIB + GIB / 2);
    }

    #[test]
    fn parse_size_rejects_bad_input_with_usage_code() {
        for bad in ["15", "15T", "15KB", "G", "", "0G", "-5G", "1.2.3G", "15 xx"] {
            let err = parse_size(bad).unwrap_err();
            assert_eq!(err.code, ExitCode::Usage, "{:?} should be usage", bad);
        }
        assert!(parse_size("99999999999999999999G").is_err());
    }

    #[test]
    fn canonical_size_normalises_the_unit() {
        assert_eq!(canonical_size("20G").unwrap(), "20GiB");
        assert_eq!(canonical_size("512m").unwrap(), "512MiB");
        assert_eq!(canonical_size("12.5GiB").unwrap(), "12.5GiB");
        assert_eq!(
            parse_size(&canonical_size("12.5G").unwrap()).unwrap(),
            parse_size("12.5G").unwrap()
        );
    }

    #[test]
    fn fmt_size_trims_zeros() {
        assert_eq!(fmt_size(15 * GIB), "15 GiB");
        assert_eq!(fmt_size(GIB + GIB / 2), "1.5 GiB");
        assert_eq!(fmt_size(512 * MIB), "512 MiB");
        assert_eq!(fmt_size(0), "0 B");
    }

    #[test]
    fn status_line_and_boundary() {
        let t = 15 * GIB;
        let low = Space {
            free: 10 * GIB + GIB * 6 / 10,
            total: 228 * GIB,
        };
        assert_eq!(status_line(low, t), "free 10.6 / 228 GiB · LOW");
        assert!(is_low(space(t - 1), t));
        assert!(!is_low(space(t), t), "exactly at the threshold is OK");
        assert!(status_line(space(t), t).ends_with("OK"));
    }

    #[test]
    fn disk_space_reads_a_real_volume() {
        let s = disk_space(&std::env::temp_dir()).unwrap();
        assert!(s.total > 0 && s.free <= s.total);
        assert!(disk_space(Path::new("/definitely/not/here")).is_err());
    }

    #[test]
    fn threshold_precedence_flag_config_default() {
        let mut cfg = Config::default();
        assert_eq!(
            resolve_threshold(None, &cfg).unwrap(),
            (15 * GIB, ThresholdSource::Default)
        );
        cfg.guard.threshold = Some("20GiB".into());
        assert_eq!(
            resolve_threshold(None, &cfg).unwrap(),
            (20 * GIB, ThresholdSource::Config)
        );
        assert_eq!(
            resolve_threshold(Some("1G"), &cfg).unwrap(),
            (GIB, ThresholdSource::Override)
        );
        assert_eq!(
            resolve_threshold(Some("1X"), &cfg).unwrap_err().code,
            ExitCode::Usage
        );
    }

    #[test]
    fn save_threshold_keeps_other_keys_and_comments_and_reset_restores() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nested/config.toml");
        // Folder missing: created, and the file reads as a normal section.
        assert_eq!(save_threshold(&path, "20G").unwrap(), "20GiB");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[guard]\nthreshold = \"20GiB\"\n"
        );
        fs::write(
            &path,
            "# keep me\n[defaults]\nformat = \"json\"\n\n[guard]\nthreshold = \"20GiB\"\n",
        )
        .unwrap();
        save_threshold(&path, "512M").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep me"), "{}", text);
        assert!(text.contains("format = \"json\""));
        assert!(text.contains("threshold = \"512MiB\""));
        assert_eq!(
            Config::load_from(&path).unwrap().guard.threshold.as_deref(),
            Some("512MiB")
        );

        reset_threshold(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("guard") && !text.contains("threshold"),
            "{}",
            text
        );
        assert!(text.contains("format = \"json\""));
        // Resetting with nothing saved is a no-op and creates nothing.
        let none = tmp.path().join("other/config.toml");
        reset_threshold(&none).unwrap();
        assert!(!none.exists() && !none.parent().unwrap().exists());
    }

    #[test]
    fn bad_threshold_is_not_saved() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        assert_eq!(
            save_threshold(&path, "20T").unwrap_err().code,
            ExitCode::Usage
        );
        assert!(!path.exists());
    }

    #[test]
    fn broken_link_is_exit_3_naming_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("disky");
        symlink("/Volumes/NOT-MOUNTED/disky", &link).unwrap();
        for create in [false, true] {
            let err = check_dir(&link, create).unwrap_err();
            assert_eq!(err.code, ExitCode::Io);
            assert!(err.detail.contains("broken link"), "{}", err.detail);
            assert!(err.detail.contains("/Volumes/NOT-MOUNTED/disky"));
        }
        assert_eq!(list_hooks(&link).unwrap_err().code, ExitCode::Io);
        assert_eq!(init_hooks(&link).unwrap_err().code, ExitCode::Io);
        assert_eq!(
            save_threshold(&link.join("config.toml"), "20G")
                .unwrap_err()
                .code,
            ExitCode::Io
        );
        assert_eq!(RunLock::acquire(&link).unwrap_err().code, ExitCode::Io);
        // Nothing was created behind the link.
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn missing_folders_are_exit_3_for_reads_and_created_for_init() {
        let tmp = tempfile::tempdir().unwrap();
        let conf = tmp.path().join("conf");
        let err = list_hooks(&conf).unwrap_err();
        assert_eq!(err.code, ExitCode::Io);
        assert!(err.detail.contains("missing"));

        fs::create_dir(&conf).unwrap();
        let err = list_hooks(&conf).unwrap_err();
        assert_eq!(err.code, ExitCode::Io);
        assert!(err.detail.contains("hooks init"), "{}", err.detail);

        let created = init_hooks(&conf).unwrap();
        assert_eq!(created.len(), 5);
        assert!(created.iter().all(|(_, c)| *c));
    }

    #[test]
    fn init_hooks_writes_executable_starters_and_keeps_edits() {
        let tmp = tempfile::tempdir().unwrap();
        init_hooks(tmp.path()).unwrap();
        let hooks = list_hooks(tmp.path()).unwrap();
        let names: Vec<_> = hooks.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "10-rust-targets",
                "20-deps",
                "30-pnpm",
                "40-uv",
                "50-caches"
            ]
        );
        assert!(hooks.iter().all(Hook::runnable), "{:?}", hooks);

        let edited = hooks_dir_of(tmp.path()).join("30-pnpm");
        fs::write(&edited, "#!/bin/sh\necho mine\n").unwrap();
        let again = init_hooks(tmp.path()).unwrap();
        assert_eq!(again.iter().filter(|(_, c)| *c).count(), 0);
        assert_eq!(
            fs::read_to_string(&edited).unwrap(),
            "#!/bin/sh\necho mine\n"
        );
    }

    #[test]
    fn list_hooks_orders_by_name_and_flags_problems() {
        let tmp = tempfile::tempdir().unwrap();
        let hooks = hooks_dir_of(tmp.path());
        fs::create_dir(&hooks).unwrap();
        write_hook(&hooks, "90-last", "true");
        write_hook(&hooks, "10-first", "true");
        write_hook(&hooks, ".hidden", "true");
        fs::create_dir(hooks.join("subdir")).unwrap();
        fs::write(hooks.join("20-plain"), "#!/bin/sh\ntrue\n").unwrap();
        fs::write(
            hooks.join("30-lua"),
            "#!/usr/bin/env definitely-not-installed-lua\n",
        )
        .unwrap();
        fs::set_permissions(hooks.join("30-lua"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(hooks.join("40-noshebang"), "echo hi\n").unwrap();
        fs::set_permissions(
            hooks.join("40-noshebang"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::write(hooks.join("50-abs"), "#!/no/such/interp\n").unwrap();
        fs::set_permissions(hooks.join("50-abs"), fs::Permissions::from_mode(0o755)).unwrap();

        let listed: Vec<_> = list_hooks(tmp.path())
            .unwrap()
            .into_iter()
            .map(|h| (h.name, h.status))
            .collect();
        assert_eq!(
            listed,
            [
                ("10-first".to_string(), "ok"),
                ("20-plain".to_string(), "not-executable"),
                ("30-lua".to_string(), "missing-interpreter"),
                ("40-noshebang".to_string(), "missing-interpreter"),
                ("50-abs".to_string(), "missing-interpreter"),
                ("90-last".to_string(), "ok"),
            ]
        );
    }

    #[test]
    fn apply_stops_as_soon_as_there_is_room() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("ran-second");
        let first = write_hook(tmp.path(), "10-a", "echo 6442450944");
        let second = write_hook(tmp.path(), "20-b", &format!("touch {}", marker.display()));
        // Free grows by 6 GiB after the first hook (10 -> 16, threshold 15).
        let free = Cell::new(10 * GIB);
        let calls = Cell::new(0);
        let mut probe = || {
            calls.set(calls.get() + 1);
            if calls.get() > 1 {
                free.set(16 * GIB);
            }
            Ok(space(free.get()))
        };
        let report = run_hooks(
            &[first, second],
            true,
            15 * GIB,
            Duration::from_secs(10),
            &mut probe,
        )
        .unwrap();
        assert_eq!(report.records[0].status, HookStatus::Freed);
        assert_eq!(report.records[0].bytes, Some(6 * GIB));
        assert_eq!(report.records[1].status, HookStatus::NotNeeded);
        assert!(!marker.exists(), "second hook must not run");
        assert!(report.ok);
        assert_eq!(report.free_after_bytes, 16 * GIB);
    }

    #[test]
    fn apply_rereads_free_space_after_a_hook_that_fails_times_out_or_skips() {
        // A hook can delete a lot and then die (timeout, error, "in use" after
        // a partial pass). The next hook must not run once room is back, and
        // the report must come from the real free space, not a stale value.
        let cases: [(&str, HookStatus); 3] = [
            ("exit 3", HookStatus::Failed),
            ("sleep 30", HookStatus::TimedOut),
            ("exit 75", HookStatus::Skipped),
        ];
        for (body, expected) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let marker = tmp.path().join("ran-second");
            let first = write_hook(tmp.path(), "10-dies", body);
            let second = write_hook(tmp.path(), "20-b", &format!("touch {}", marker.display()));
            // 10 GiB before; after the first hook ran, 16 GiB (threshold 15).
            let calls = Cell::new(0);
            let mut probe = || {
                calls.set(calls.get() + 1);
                Ok(space(if calls.get() == 1 { 10 * GIB } else { 16 * GIB }))
            };
            let report = run_hooks(
                &[first, second],
                true,
                15 * GIB,
                Duration::from_millis(300),
                &mut probe,
            )
            .unwrap();
            assert_eq!(report.records[0].status, expected, "{}", body);
            assert_eq!(report.records[1].status, HookStatus::NotNeeded, "{}", body);
            assert!(!marker.exists(), "{}: second hook must not run", body);
            assert_eq!(report.free_after_bytes, 16 * GIB, "{}", body);
            assert!(report.ok, "{}: threshold reached, so ok (exit 0)", body);
            assert!(
                report.records[0].line().contains("freed 6 GiB"),
                "{}: say what it freed before it stopped: {}",
                body,
                report.records[0].line()
            );
        }
    }

    #[test]
    fn dry_run_measures_every_hook_and_deletes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("victim");
        fs::write(&victim, "x").unwrap();
        let body = format!(
            "[ \"$DISKY_APPLY\" = 1 ] && rm {v}\necho 1073741824",
            v = victim.display()
        );
        let a = write_hook(tmp.path(), "10-a", &body);
        let b = write_hook(tmp.path(), "20-b", "echo 2147483648");
        let c = write_hook(tmp.path(), "30-c", "exit 0"); // cannot say
        let mut probe = || Ok(space(10 * GIB));
        let report = run_hooks(
            &[a, b, c],
            false,
            15 * GIB,
            Duration::from_secs(10),
            &mut probe,
        )
        .unwrap();
        assert!(victim.exists());
        assert!(report
            .records
            .iter()
            .all(|r| r.status == HookStatus::WouldFree));
        assert_eq!(
            report.records.iter().map(|r| r.bytes).collect::<Vec<_>>(),
            [Some(GIB), Some(2 * GIB), None]
        );
        assert_eq!(report.free_before_bytes, 10 * GIB);
        assert_eq!(report.free_after_bytes, 13 * GIB);
        assert!(!report.applied && !report.ok);
    }

    #[test]
    fn hook_without_a_number_falls_back_to_the_free_space_delta() {
        let tmp = tempfile::tempdir().unwrap();
        let h = write_hook(tmp.path(), "10-a", "echo cleaned a lot");
        let calls = Cell::new(0);
        let mut probe = || {
            calls.set(calls.get() + 1);
            Ok(space(if calls.get() == 1 { 10 * GIB } else { 12 * GIB }))
        };
        let report = run_hooks(&[h], true, 50 * GIB, Duration::from_secs(10), &mut probe).unwrap();
        assert_eq!(report.records[0].bytes, Some(2 * GIB));
        assert!(!report.ok);
    }

    #[test]
    fn exit_75_is_skipped_and_failures_do_not_stop_the_run() {
        let tmp = tempfile::tempdir().unwrap();
        let busy = write_hook(
            tmp.path(),
            "10-busy",
            "echo 'cargo holds a lock' >&2\nexit 75",
        );
        let bad = write_hook(tmp.path(), "20-bad", "echo boom >&2\nexit 3");
        let good = write_hook(tmp.path(), "30-good", "echo 1024");
        let mut probe = || Ok(space(GIB));
        let r = run_hooks(
            &[busy, bad, good],
            true,
            15 * GIB,
            Duration::from_secs(10),
            &mut probe,
        )
        .unwrap();
        assert_eq!(r.records[0].status, HookStatus::Skipped);
        assert_eq!(
            r.records[0].line(),
            "10-busy  skipped: in use: cargo holds a lock"
        );
        assert_eq!(r.records[1].status, HookStatus::Failed);
        assert_eq!(r.records[1].detail.as_deref(), Some("exit 3: boom"));
        assert_eq!(r.records[2].status, HookStatus::Freed);
        assert_eq!(r.records[2].bytes, Some(1024));
    }

    #[test]
    fn unrunnable_hooks_are_skipped_with_the_reason() {
        let hook = Hook {
            name: "90-notify.lua".into(),
            path: PathBuf::from("/nonexistent"),
            status: "missing-interpreter",
            detail: Some("interpreter missing: lua".into()),
        };
        let mut probe = || Ok(space(GIB));
        let r = run_hooks(&[hook], true, 15 * GIB, Duration::from_secs(1), &mut probe).unwrap();
        assert_eq!(r.records[0].status, HookStatus::Skipped);
        assert!(r.records[0].line().contains("interpreter missing: lua"));
    }

    #[test]
    fn a_hung_hook_is_stopped_with_its_children_and_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let pidfile = tmp.path().join("child.pid");
        let hung = write_hook(
            tmp.path(),
            "10-hung",
            &format!("sleep 60 &\necho $! > {}\nwait", pidfile.display()),
        );
        let next = write_hook(tmp.path(), "20-next", "echo 7");
        let mut probe = || Ok(space(GIB));
        let started = Instant::now();
        let r = run_hooks(
            &[hung, next],
            true,
            15 * GIB,
            Duration::from_millis(400),
            &mut probe,
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(r.records[0].status, HookStatus::TimedOut);
        assert!(r.records[0].line().contains("stopped after 400ms"));
        assert_eq!(r.records[1].status, HookStatus::Freed, "run continues");
        let pid: i32 = fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        // SAFETY: signal 0 only checks that the process exists.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "the hook's child must be stopped too");
    }

    #[test]
    fn only_one_run_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let first = RunLock::acquire(tmp.path()).unwrap();
        let err = RunLock::acquire(tmp.path()).unwrap_err();
        assert_eq!(err.code, ExitCode::LockHeld);
        drop(first);
        // Released on drop. Other tests in this process fork hooks on their own
        // threads, and a child forked a moment ago still shares the open file
        // (and so the flock) until its `exec` closes it (O_CLOEXEC): allow
        // that window, but not a lock that is never released.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match RunLock::acquire(tmp.path()) {
                Ok(_) => break,
                Err(e) if e.code == ExitCode::LockHeld && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("lock not released after drop: {}", e),
            }
        }
    }
}
