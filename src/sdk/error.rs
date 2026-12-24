//! The one error type of [`crate::sdk`].

use crate::exit::{DiskyError, ExitCode};
use std::fmt;

/// What went wrong, in the words the CLI uses for the same failure.
///
/// Carries the title, the detail sentence, whether trying again can help, and
/// the exit code the CLI turns it into.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Problem {
    title: &'static str,
    detail: String,
    retryable: bool,
    instance: String,
    code: ExitCode,
}

impl Problem {
    /// A short fixed title, like `plan refused` or `i/o error`.
    pub fn title(&self) -> &'static str {
        self.title
    }

    /// A sentence for a person. Not for matching on: match on the
    /// [`Error`] variant.
    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// True for a failure that may pass by itself (another run holds the lock,
    /// an I/O error).
    pub fn retryable(&self) -> bool {
        self.retryable
    }

    /// A unique id for this error, to find it in logs.
    pub fn instance(&self) -> &str {
        &self.instance
    }
}

/// Why a function of [`crate::sdk`] failed.
///
/// A state that is not a failure (a goal plan that cannot reach its goal, a
/// copy that is not equal, an apply that skipped steps) is never an `Error`: it
/// is in the result (`plan.goal`, the verify report, [`crate::sdk::Status`]).
///
/// The enum can gain variants in a minor version: keep a `_` arm.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// An option is not usable: a relative root, a size of 0, a home folder
    /// that is not a folder, `Mode::Trash` with a goal plan, a tool cache
    /// disky never removes. CLI exit code 2.
    InvalidInput(Problem),
    /// The plan was refused before anything was touched: not a plan, another
    /// version, a field that is not in the schema, made for another machine or
    /// home, too old, a step that is not a folder cleanup removes. CLI exit
    /// code 2.
    PlanRefused(Problem),
    /// A plan file, a root, or a snapshot is not there. CLI exit code 4.
    NotFound(Problem),
    /// A file, a folder or the volume could not be read or written, or the
    /// receipt could not be created (then nothing was removed). CLI exit code 3.
    Io(Problem),
    /// Another `apply` is running for this home, in this process (another
    /// thread) or in another process. CLI exit code 6. Retry later.
    Locked(Problem),
    /// Anything else. CLI exit code 1.
    Other(Problem),
}

impl Error {
    /// The title, detail and retry hint.
    pub fn problem(&self) -> &Problem {
        match self {
            Error::InvalidInput(p)
            | Error::PlanRefused(p)
            | Error::NotFound(p)
            | Error::Io(p)
            | Error::Locked(p)
            | Error::Other(p) => p,
        }
    }

    /// The exit code the CLI would exit with for this error.
    pub fn exit_code(&self) -> i32 {
        self.problem().code as i32
    }

    pub(crate) fn from_disky(error: DiskyError) -> Error {
        let code = error.code;
        let refused = error.title == crate::apply_plan::REFUSED_TITLE;
        let problem = Problem {
            title: error.title,
            detail: error.detail,
            retryable: error.retryable,
            instance: error.instance,
            code,
        };
        match code {
            ExitCode::Usage if refused => Error::PlanRefused(problem),
            ExitCode::Usage => Error::InvalidInput(problem),
            ExitCode::NotFound => Error::NotFound(problem),
            ExitCode::Io => Error::Io(problem),
            ExitCode::LockHeld => Error::Locked(problem),
            _ => Error::Other(problem),
        }
    }

    pub(crate) fn invalid(detail: impl Into<String>) -> Error {
        Error::from_disky(DiskyError::new(ExitCode::Usage, "usage error", detail))
    }

    pub(crate) fn io(detail: impl Into<String>) -> Error {
        Error::from_disky(DiskyError::io(detail))
    }

    /// The error the CLI prints and exits with. For `main.rs`.
    #[doc(hidden)]
    pub fn into_cli_error(self) -> DiskyError {
        let problem = match self {
            Error::InvalidInput(p)
            | Error::PlanRefused(p)
            | Error::NotFound(p)
            | Error::Io(p)
            | Error::Locked(p)
            | Error::Other(p) => p,
        };
        DiskyError {
            code: problem.code,
            title: problem.title,
            detail: problem.detail,
            retryable: problem.retryable,
            instance: problem.instance,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let p = self.problem();
        write!(f, "{}: {}", p.title, p.detail)
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cli_error_survives_the_round_trip() {
        let original = DiskyError::lock_held("another run");
        let (title, detail, instance) = (
            original.title,
            original.detail.clone(),
            original.instance.clone(),
        );
        let error = Error::from_disky(original);
        assert!(matches!(error, Error::Locked(_)));
        assert_eq!(error.exit_code(), 6);
        let back = error.into_cli_error();
        assert_eq!(
            (back.code, back.title, back.detail, back.retryable),
            (ExitCode::LockHeld, title, detail, true)
        );
        assert_eq!(back.instance, instance);
    }

    #[test]
    fn a_refused_plan_is_told_from_other_usage_errors() {
        let refused = Error::from_disky(DiskyError::new(
            ExitCode::Usage,
            crate::apply_plan::REFUSED_TITLE,
            "x",
        ));
        assert!(matches!(refused, Error::PlanRefused(_)));
        assert!(matches!(Error::invalid("y"), Error::InvalidInput(_)));
    }

    #[test]
    fn the_error_is_send_sync_and_a_std_error() {
        fn is<T: std::error::Error + Send + Sync + 'static>() {}
        is::<Error>();
    }
}
