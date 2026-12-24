//! # `disky::sdk` — disky as a library
//!
//! The front door for another Rust program that wants what `disky plan`,
//! `disky apply` and `disky verify` do. The CLI is a thin caller of these same
//! functions: there is no second engine, and no second way to remove a folder.
//!
//! ```
//! use disky::sdk::{self, ApplyOptions, Mode, PathsOptions};
//! use std::fs;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // A throwaway home with one npm project in it. Nothing outside `root` is
//! // touched: this example names its folders, it never reads `$HOME`.
//! let tmp = tempfile::tempdir()?;
//! let root = fs::canonicalize(tmp.path())?;
//! let home = root.join("home");
//! let modules = home.join("app/node_modules");
//! fs::create_dir_all(&modules)?;
//! fs::write(home.join("app/package.json"), "{}")?;
//! fs::write(home.join("app/package-lock.json"), "{}")?;
//! fs::write(modules.join(".package-lock.json"), "{}")?;
//! fs::write(modules.join("big.bin"), vec![0u8; 1 << 20])?;
//!
//! // 1. Make a plan for the folder. A plan is data: nothing was removed.
//! let plan = sdk::plan_paths(&PathsOptions::new([&modules]).home(&home))?;
//! assert_eq!(plan.steps.len(), 1);
//! let plan_file = root.join("plan.json");
//! fs::write(&plan_file, plan.to_json_pretty())?;
//!
//! // 2. Apply it. The default is a DRY RUN: every check, nothing removed.
//! let options = ApplyOptions::new(&plan_file)
//!     .home(&home)
//!     .receipt_file(root.join("receipt.jsonl"));
//! let preview = sdk::apply(&options)?;
//! assert!(modules.exists());
//! assert!(preview.receipt().dry_run);
//!
//! // 3. A real run is spelled out. Every check runs again, on the disk.
//! let done = sdk::apply(&options.mode(Mode::Delete))?;
//! assert!(done.is_completed());
//! assert!(!modules.exists());
//! assert!(home.join("app/package.json").exists());
//! # Ok(())
//! # }
//! ```
//!
//! # What is here
//!
//! | To ... | call |
//! |---|---|
//! | plan to get a volume to N bytes free | [`plan_free_space`] |
//! | plan to remove folders you name | [`plan_paths`] (or [`inspect_paths`] first) |
//! | read, check, write a plan | [`read_plan`], [`parse_plan`], [`write_plan`] |
//! | see what a plan would do | [`apply`] (the default [`Mode::DryRun`]) |
//! | carry a plan out, with a receipt | [`apply`] with [`Mode::Delete`] or [`Mode::Trash`] |
//! | read a receipt | [`read_receipt`], [`parse_receipt`] |
//! | check a copy against its original | [`verify_copy`] |
//! | measure what a delete would free | [`inspect_paths`] (with every check), [`measure_folders`] (size only) |
//!
//! Options are built with a constructor and chained methods. Results are plain
//! data you can read, serialise (`serde`) and keep: [`Plan`], [`Receipt`] and
//! [`VerifyReport`] are exactly the documents of the JSON formats.
//!
//! # Safety, in code
//!
//! * **A plan is data, never permission.** [`apply`] reads the plan once, from
//!   a regular file, strictly, and refuses the whole of it before touching
//!   anything if it is not what disky writes, was made for another host or
//!   home, is older than the limit (7 days), or names a folder that `disky
//!   cleanup` would not remove (another name, a place it never touches,
//!   `$HOME` or a folder holding it, a step inside a step).
//! * **Every step is checked again on the disk, right before its removal**, by
//!   `cleanup_paths::apply_one`, the one function that removes a folder (also
//!   behind `disky cleanup --path --apply` and the hooks of `disky guard`):
//!   links, exclusions (`.diskyignore`, the plan's, yours), the evidence that a
//!   tool rebuilds the folder, git (tracked files, a repository inside), the
//!   processes that use it, and "grown since the plan". No option skips a
//!   check; no type lets you say a folder was already checked. A folder a
//!   check keeps stays, and the receipt says why.
//! * **Dry run is the default**: [`ApplyOptions::new`] is a dry run, which
//!   writes nothing, not even a receipt. Removing is [`Mode::Delete`] or
//!   [`Mode::Trash`], written by the caller. Planning ([`plan_free_space`],
//!   [`plan_paths`]) never removes and never writes: the plan comes back as a
//!   value.
//! * **One real run per home**, across threads and processes (an exclusive
//!   `flock` on the home folder: a second [`apply`] gets [`Error::Locked`]).
//! * **The receipt tells the truth**, also when something goes wrong: a line
//!   is flushed to disk before each removal, so a run that dies (a panic in
//!   your code, a kill) leaves a step `interrupted`, never one that looks
//!   removed or untouched. See [`ApplyOptions::on_progress`] and
//!   [`ApplyOptions::stop_flag`].
//! * **No code of yours runs between a check and a removal.** The progress
//!   callback is told a step is starting BEFORE its checks begin
//!   ([`ProgressPhase::Starting`]) and after the receipt says how it ended
//!   ([`ProgressPhase::Finished`]); what it changes on the disk is judged by
//!   checks that run after it returns, and a stop flag it sets keeps the step
//!   from starting.
//!
//! # What the library never does
//!
//! It never prints, never reads `argv`, never calls `process::exit`, never
//! installs a signal handler and never reads the working directory (a relative
//! path is not resolved: it is kept as `relative_path`, or an error). Stopping
//! is a flag you set ([`ApplyOptions::stop_flag`]); progress is a callback you
//! give ([`ApplyOptions::on_progress`]) that cannot change a decision. Bad
//! input is an [`Error`] or a refused plan, not a panic. If the progress
//! callback panics, the panic is caught: see [`Status::CallbackPanicked`].
//!
//! # Environment
//!
//! This is everything the functions here read from outside their arguments:
//!
//! | what | used for | how to set it explicitly |
//! |---|---|---|
//! | `$HOME` | the home: the plan's `made_on.home`, the `.diskyignore` files up to it, `$HOME/.diskyignore`, the folder that is never removed and is locked during a real run, the default places of bun and sccache caches, `~/.Trash` for [`Mode::Trash`] | `.home(folder)` on every options type |
//! | host name | the plan's `made_on.host` (`gethostname`) | not settable: a plan is for one machine |
//! | `$XDG_DATA_HOME`, else `~/.local/share` (macOS: `~/Library/Application Support`) | the data folder of disky: snapshots by id or `@latest`, and the default folder of receipts | `Candidates::Snapshot(path)` takes a path; `.receipt_dir(folder)` or `.receipt_file(file)` |
//! | `$PATH` | finds `git` (run with every `GIT_*` variable removed, and never `status`) | no |
//! | files `.diskyignore` | exclusions, from the folder a plan is about up to the home | add patterns with `.exclude(..)` (they can only keep more) |
//! | the clock | `created_at`, plan age | no |
//!
//! In a build with debug assertions (`cargo build`, `cargo test`, a dependency
//! built in the dev profile) a few `DISKY_TEST_*` variables are also read: they
//! pretend free space, pause, or fail a receipt write, for the tests of disky.
//! A release build ignores them.
//!
//! **A named home is not a way around the checks.** `.home(folder)` is exactly
//! `HOME=folder disky ...`, no more:
//!
//! * the home is never taken from a plan; the plan's `made_on.home` must be
//!   the same text as the home the call uses (or the plan is refused), so a
//!   plan from another home, another host or a hand-edited one does nothing
//!   unless the caller names that very home;
//! * it must be an absolute, plain path to an existing folder that is not `/`;
//! * everything that protects the home uses the one you named: it is never
//!   removed or held by a step, and it is the lock. When the process's own
//!   `$HOME` is another folder, that one stays protected too;
//! * the other protected places do not depend on the home: `/`, a volume
//!   root, the folder holding the plan or the receipt, the places `disky
//!   cleanup` never touches, the folder a plan was made from;
//! * [`Mode::Trash`] and the tool caches of bun and sccache (judged at their
//!   default folder under `$HOME`) need the home to be the process's own
//!   `$HOME`: with another named home they are refused, since they would act
//!   outside it.
//!
//! What the home does change is where the reading of `.diskyignore` files stops
//! and what `~` means in a pattern: the home you name. The `.diskyignore` of the
//! process's own `$HOME` is not a special file then, but it is still read like
//! any other when it sits in a folder above a folder to be removed (a folder
//! below the process's `$HOME` is kept by it); for a folder elsewhere it is not.
//!
//! # Stability
//!
//! **Stable (semver):** the functions, options, result types and errors of this
//! module, and the JSON formats ([`PLAN_SCHEMA_JSON`], [`RECEIPT_SCHEMA_JSON`],
//! [`VERIFY_SCHEMA_JSON`]; `disky schema --plan | --receipt | --verify`). A
//! minor version may add optional JSON fields (`x_*`-style readers ignore
//! them), enum values and variants of the `#[non_exhaustive]` types here; a
//! breaking change is a new major version of the format and of the crate.
//!
//! **Not stable:** every other module of the crate (`disky::cleanup`,
//! `disky::keep`, `disky::plan`, ...). They are the engine behind this front,
//! are `#[doc(hidden)]` where they are new, and can change in any release.
//! The data types re-exported in [`data`] are part of the JSON contract; do
//! not construct them yourself, since their Rust fields follow the formats.
//!
//! # Other languages
//!
//! There is no C API and none is planned. From Python, Go, JavaScript and the
//! rest, run the CLI and read its JSON: `disky plan --free 30G --format json`,
//! `disky apply plan.json --apply --format json`, `disky verify A B --format
//! json`; validate with the schemas above. Exit codes: 0 done, 2 refused, 3
//! failed, 6 another run, 8 goal out of reach, 9 copy not verified.

mod apply;
mod error;
mod plan;
mod verify;

pub use apply::{
    apply, parse_receipt, read_receipt, Applied, ApplyOptions, Mode, ProgressEvent, ProgressPhase,
    Status, MAX_RECEIPT_BYTES,
};
pub use error::{Error, Problem};
pub use plan::{
    inspect_paths, parse_plan, parse_size, plan_free_space, plan_paths, read_plan, write_plan,
    Candidates, FreeSpaceOptions, PathsOptions, PathsReport,
};
pub use verify::{measure_folders, verify_copy, FolderMeasurement, Measurement, VerifyOptions};

pub use crate::cleanup_paths::ToolCache;
pub use crate::plan::Plan;
pub use crate::receipt::Receipt;
pub use crate::verify::Report as VerifyReport;

/// The JSON Schema (draft 2020-12) of a plan file.
pub const PLAN_SCHEMA_JSON: &str = crate::plan::SCHEMA_JSON;
/// The JSON Schema of a receipt (the document, and each line of the file).
pub const RECEIPT_SCHEMA_JSON: &str = crate::receipt::SCHEMA_JSON;
/// The JSON Schema of a verify report.
pub const VERIFY_SCHEMA_JSON: &str = crate::verify::SCHEMA_JSON;

/// The types inside [`Plan`], [`Receipt`] and [`VerifyReport`], so they can be
/// named. They are the JSON formats in Rust: read them, do not build them.
pub mod data {
    pub use crate::cleanup::{CleanupHit, NotInspectedCount};
    pub use crate::keep::{KeepReason, Kept};
    pub use crate::plan::{
        BytesBasis, LeftOutReason, MadeOn, PlanExclusion, PlanGoal, PlanKept, PlanLeftOut,
        PlanSource, PlanStep, PlanTotals,
    };
    pub use crate::receipt::{Outcome, OutcomeCounts, ReceiptStep, ReceiptTotals, StopReason};
    pub use crate::verify::Verdict;
}

use crate::exit::DiskyError;
use crate::plan::MadeOn;
use std::path::{Path, PathBuf};

/// The home a call is for: the one the caller named, else `$HOME`.
pub(crate) struct HomeChoice {
    /// What `.diskyignore` is read up to.
    ignore_home: Option<PathBuf>,
    made_on: MadeOn,
    set: bool,
    /// The home is the process's own `$HOME` (named or not).
    process_home: bool,
}

impl HomeChoice {
    pub(crate) fn new(named: Option<&Path>) -> Result<HomeChoice, DiskyError> {
        match named {
            Some(path) => {
                let text = crate::home::explicit(path)?;
                Ok(HomeChoice {
                    ignore_home: Some(PathBuf::from(&text)),
                    process_home: crate::home::process_home().as_deref() == Some(text.as_str()),
                    made_on: MadeOn::with_home(Some(text)),
                    set: true,
                })
            }
            None => Ok(HomeChoice {
                ignore_home: std::env::var_os("HOME").map(PathBuf::from),
                made_on: MadeOn::here(),
                set: crate::home::process_home().is_some(),
                process_home: true,
            }),
        }
    }

    pub(crate) fn ignore_home(&self) -> Option<&Path> {
        self.ignore_home.as_deref()
    }

    pub(crate) fn made_on(&self) -> MadeOn {
        self.made_on.clone()
    }

    pub(crate) fn is_process_home(&self) -> bool {
        self.process_home
    }

    pub(crate) fn is_set(&self) -> bool {
        self.set
    }
}
