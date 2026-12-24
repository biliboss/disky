//! Carrying out a plan, and reading a receipt.

use super::Error;
use crate::apply_plan::{self, Phase, Progress};
use crate::exit::DiskyError;
use crate::receipt::{Outcome, Receipt, Removal, StopReason};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

/// What [`apply`] may do.
///
/// `DryRun` is the default and the only mode that cannot change anything on
/// disk. A real run is always written out by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Mode {
    /// Every check, nothing removed, no file written (not even a receipt, and
    /// no lock taken). The result says what a real run would remove.
    #[default]
    DryRun,
    /// Remove the folders for good (`remove_dir_all`): the space comes back.
    Delete,
    /// Move the folders to `~/.Trash`: nothing is lost, and the space comes
    /// back only when the Trash is emptied. Refused for a goal plan (the Trash
    /// frees nothing), and only for the process's own home (the Trash is
    /// `~/.Trash`).
    Trash,
}

/// Where a step is, for [`ApplyOptions::on_progress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProgressPhase {
    /// The step is about to be judged. Sent BEFORE any check of the step, so
    /// whatever the callback does or however long it takes (asking a person,
    /// writing to a log over the network), every check runs after it returns, on
    /// the disk as it is then: no code of yours sits between a check and a
    /// removal. Sent for every step the run looks at, also those that end up
    /// skipped, and in a dry run just the same. If you set the stop flag here,
    /// the step is not started (`not_run`).
    Starting,
    /// The receipt now says how the step ended.
    Finished(Outcome),
}

/// One notification to the progress callback.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProgressEvent {
    /// The step, counting from 0, of `total`.
    pub index: usize,
    pub total: usize,
    /// The folder of the step, as the plan names it.
    pub path: String,
    pub phase: ProgressPhase,
    /// `Finished` of a skipped step: the machine word (`in_use`, `gone`, ...).
    pub reason: Option<String>,
}

type ProgressFn = dyn Fn(&ProgressEvent) + Send + Sync;

/// What to ask of [`apply`].
#[derive(Clone)]
#[must_use]
pub struct ApplyOptions {
    plan_file: PathBuf,
    mode: Mode,
    receipt_file: Option<PathBuf>,
    receipt_dir: Option<PathBuf>,
    exclude: Vec<String>,
    max_age: Duration,
    home: Option<PathBuf>,
    stop: Option<Arc<AtomicBool>>,
    progress: Option<Arc<ProgressFn>>,
}

impl std::fmt::Debug for ApplyOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApplyOptions")
            .field("plan_file", &self.plan_file)
            .field("mode", &self.mode)
            .field("receipt_file", &self.receipt_file)
            .field("receipt_dir", &self.receipt_dir)
            .field("exclude", &self.exclude)
            .field("max_age", &self.max_age)
            .field("home", &self.home)
            .field("stop", &self.stop.is_some())
            .field("progress", &self.progress.is_some())
            .finish()
    }
}

impl ApplyOptions {
    /// A DRY RUN of the plan in this file. Call [`ApplyOptions::mode`] to
    /// remove anything.
    pub fn new(plan_file: impl Into<PathBuf>) -> Self {
        ApplyOptions {
            plan_file: plan_file.into(),
            mode: Mode::DryRun,
            receipt_file: None,
            receipt_dir: None,
            exclude: Vec::new(),
            max_age: Duration::from_secs(apply_plan::DEFAULT_MAX_AGE_SECS as u64),
            home: None,
            stop: None,
            progress: None,
        }
    }

    /// Dry run (the default), delete or trash.
    pub fn mode(mut self, mode: Mode) -> Self {
        self.mode = mode;
        self
    }

    /// The receipt file of a real run. It must not exist (a receipt never
    /// replaces a file or follows a link), its folder must, and it may not be
    /// inside a folder the plan removes. If it cannot be created, nothing is
    /// removed.
    pub fn receipt_file(mut self, file: impl Into<PathBuf>) -> Self {
        self.receipt_file = Some(file.into());
        self
    }

    /// An existing folder for a receipt disky names itself
    /// (`apply-<time>-<hash>.jsonl`). Ignored when `receipt_file` is set.
    /// Default: `receipts/` in the data folder of disky
    /// (`$XDG_DATA_HOME/disky`, `~/Library/Application Support/disky` on macOS),
    /// which is made if missing.
    pub fn receipt_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.receipt_dir = Some(dir.into());
        self
    }

    /// A pattern to keep, added to the plan's own exclusions. Can be repeated.
    /// It can only keep more.
    pub fn exclude(mut self, pattern: impl Into<String>) -> Self {
        self.exclude.push(pattern.into());
        self
    }

    /// The oldest plan to accept (counted from the older of `created_at` and a
    /// snapshot's `scanned_at`). Default 7 days.
    pub fn max_age(mut self, age: Duration) -> Self {
        self.max_age = age;
        self
    }

    /// The home folder this run is for (see [`crate::sdk`], "Environment"):
    /// compared with the home the plan says it was made for, read for
    /// `.diskyignore`, locked, and never removed. Default: `$HOME`.
    pub fn home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home = Some(home.into());
        self
    }

    /// A flag you set (from a signal handler, another thread, the progress
    /// callback) to stop the run: a step already removing is finished, no other
    /// starts, the receipt says `stopped: interrupted`. It is read before each
    /// step, after the step's `Starting` callback, and again right before the
    /// receipt says the step started, so a step that was only being checked is
    /// `not_run`. disky installs no signal handler itself.
    pub fn stop_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.stop = Some(flag);
        self
    }

    /// Be told before ([`ProgressPhase::Starting`], before the step's checks)
    /// and after ([`ProgressPhase::Finished`], once the receipt says how it
    /// ended) every step the run looks at. The callback runs on the calling
    /// thread, sees a copy and returns nothing, so it cannot change a decision:
    /// what it changes on the disk is judged by the checks that run after it. If
    /// it panics the panic is caught, nothing more is removed (a step that was
    /// to start does not), the receipt is closed truthfully and the result says
    /// [`Status::CallbackPanicked`].
    pub fn on_progress<F>(mut self, callback: F) -> Self
    where
        F: Fn(&ProgressEvent) + Send + Sync + 'static,
    {
        self.progress = Some(Arc::new(callback));
        self
    }
}

/// How an [`apply`] ended, from the point of view of the caller. What happened
/// to each folder is in the receipt.
///
/// New values can be added in a minor version: keep a `_` arm.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
    /// Every step was looked at and none failed. Steps may still have been
    /// skipped (`outcome: skipped`, with a reason): that is a check doing its
    /// job.
    Completed,
    /// A goal plan: the free space wanted was not reached.
    GoalMissed { shortfall_bytes: u64 },
    /// Some removals failed or stopped half way; the others went on.
    StepsFailed { failed: u64, partial: u64 },
    /// The stop flag was set: nothing more was started.
    Interrupted,
    /// A goal plan: the free space could not be read, so the goal could not
    /// be checked. Nothing more was removed.
    FreeSpaceUnreadable,
    /// A line could not be written to the receipt. Nothing more was removed.
    ReceiptWriteFailed { detail: String },
    /// The progress callback panicked. Nothing more was removed.
    CallbackPanicked { message: String },
}

/// The result of [`apply`]: always read the receipt.
#[derive(Debug)]
#[must_use]
pub struct Applied {
    receipt: Receipt,
    status: Status,
    exit_error: Option<DiskyError>,
}

impl Applied {
    /// What happened, folder by folder. Same document as `disky apply
    /// --format json`; for a real run it is also the receipt file (read it
    /// again with [`read_receipt`]).
    pub fn receipt(&self) -> &Receipt {
        &self.receipt
    }

    pub fn into_receipt(self) -> Receipt {
        self.receipt
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    /// `status() == Completed`.
    pub fn is_completed(&self) -> bool {
        self.status == Status::Completed
    }

    /// The receipt file of a real run; `None` for a dry run.
    pub fn receipt_path(&self) -> Option<&Path> {
        self.receipt.receipt_path.as_deref().map(Path::new)
    }

    /// The error the CLI exits with for this result. For `main.rs`.
    #[doc(hidden)]
    pub fn into_cli_error(self) -> Option<DiskyError> {
        self.exit_error
    }
}

fn status_of(run: &apply_plan::Run) -> Status {
    let r = &run.receipt;
    if let Some(detail) = &run.write_error {
        return Status::ReceiptWriteFailed {
            detail: detail.clone(),
        };
    }
    match r.stopped {
        Some(StopReason::FreeSpaceUnreadable) => return Status::FreeSpaceUnreadable,
        Some(StopReason::Interrupted) => return Status::Interrupted,
        Some(StopReason::CallbackPanicked) => {
            return Status::CallbackPanicked {
                message: run.callback_panic.clone().unwrap_or_default(),
            }
        }
        _ => {}
    }
    let o = &r.totals.outcomes;
    if o.failed + o.partial > 0 {
        return Status::StepsFailed {
            failed: o.failed,
            partial: o.partial,
        };
    }
    if r.goal_reached == Some(false) {
        return Status::GoalMissed {
            shortfall_bytes: r.shortfall_bytes.unwrap_or(0),
        };
    }
    Status::Completed
}

/// Carry out a plan, or (the default [`Mode::DryRun`]) say what carrying it
/// out would do.
///
/// A plan is data, never permission. The file is read once, bounded, and
/// refused as a whole before anything is touched if it is not exactly what
/// disky writes, was made for another machine or home, is too old, or names a
/// folder `disky cleanup` would not remove. Then each step goes through the
/// checks of `disky cleanup --path --apply` again, on the disk, right before
/// its own removal (links, exclusions, the evidence that a tool rebuilds the
/// folder, git, processes using it, "grown since the plan"): a folder a check
/// keeps stays and the receipt says why. There is no option to skip a check
/// and no way to say a folder was already checked.
///
/// A real run holds an exclusive lock on the home folder for its whole length,
/// so a second real run for the same home — in this process (another thread)
/// or in another — fails at once with [`Error::Locked`]. It writes a receipt
/// line to disk before each removal.
///
/// Steps that failed, a goal that was missed or a run that was stopped are
/// not errors: look at [`Applied::status`] and the receipt.
pub fn apply(options: &ApplyOptions) -> Result<Applied, Error> {
    let fallback_stop = AtomicBool::new(false);
    let stop: &AtomicBool = options.stop.as_deref().unwrap_or(&fallback_stop);
    let progress = options.progress.as_ref().map(|callback| {
        let callback = Arc::clone(callback);
        move |p: &Progress<'_>| {
            callback(&ProgressEvent {
                index: p.index,
                total: p.total,
                path: p.path.to_string(),
                phase: match p.phase {
                    Phase::Starting => ProgressPhase::Starting,
                    Phase::Finished(outcome) => ProgressPhase::Finished(outcome),
                },
                reason: p.reason.map(str::to_string),
            })
        }
    });
    let max_age_secs = i64::try_from(options.max_age.as_secs()).unwrap_or(i64::MAX);
    let home_dir = options.home.as_deref();
    let run = apply_plan::run(&apply_plan::Options {
        plan_file: &options.plan_file,
        apply: options.mode != Mode::DryRun,
        removal: match options.mode {
            Mode::Trash => Removal::Trash,
            _ => Removal::Delete,
        },
        receipt: options.receipt_file.as_deref(),
        receipt_dir: options.receipt_dir.as_deref(),
        exclude: &options.exclude,
        max_age_secs,
        stop,
        home: home_dir,
        progress: progress.as_ref().map(|f| f as &dyn Fn(&Progress<'_>)),
    })
    .map_err(Error::from_disky)?;
    let status = status_of(&run);
    let exit_error = run.result().err();
    Ok(Applied {
        receipt: run.receipt,
        status,
        exit_error,
    })
}

/// The most a receipt file may hold when it is read back.
pub const MAX_RECEIPT_BYTES: u64 = 256 * 1024 * 1024;

/// Fold the bytes of a receipt file (JSON lines) into one document. Strict,
/// like the plan reader; a last line cut short by a crash is ignored and the
/// receipt says `complete: false`.
pub fn parse_receipt(bytes: &[u8]) -> Result<Receipt, Error> {
    Receipt::from_journal(bytes).map_err(|e| {
        Error::from_disky(DiskyError::new(
            crate::exit::ExitCode::Generic,
            "receipt not readable",
            e.to_string(),
        ))
    })
}

/// Read a receipt file (a regular file of at most [`MAX_RECEIPT_BYTES`]) with
/// [`parse_receipt`].
pub fn read_receipt(path: impl AsRef<Path>) -> Result<Receipt, Error> {
    let path = path.as_ref();
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| {
            let detail = format!("cannot open the receipt {}: {e}", path.display());
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::from_disky(DiskyError::new(
                    crate::exit::ExitCode::NotFound,
                    "receipt not found",
                    detail,
                ))
            } else {
                Error::io(detail)
            }
        })?;
    let meta = file.metadata().map_err(|e| {
        Error::io(format!(
            "cannot look at the receipt {}: {e}",
            path.display()
        ))
    })?;
    if !meta.is_file() || meta.len() > MAX_RECEIPT_BYTES {
        return Err(Error::invalid(format!(
            "{} is not a regular file of at most {MAX_RECEIPT_BYTES} bytes",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_RECEIPT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io(format!("cannot read the receipt {}: {e}", path.display())))?;
    if bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(Error::invalid(format!(
            "{} grew while it was read",
            path.display()
        )));
    }
    parse_receipt(&bytes)
}
