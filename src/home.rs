//! Which home folder a run is for, when the caller says so.
//!
//! The CLI takes it from `$HOME`. A program using disky as a library
//! ([`crate::sdk`]) may name it instead, so it need not touch its own process
//! environment (which is shared by every thread). Naming it is exactly what
//! running the CLI with `HOME=<folder>` is, no more: the home is never taken
//! from a plan, only compared with the one a plan says it was made for, and
//! the checks that protect the home folder itself (`$HOME` or a folder holding
//! it is never removed) use the one named, and ALSO the process's own `$HOME`
//! when that is another folder.

use crate::exit::{DiskyError, ExitCode};
use std::path::{Component, Path};

/// `$HOME` as the process has it, when set and not empty.
pub fn process_home() -> Option<String> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| h.to_string_lossy().into_owned())
}

/// A home folder a caller names: absolute plain text with no `.` or `..`
/// part and no trailing `/`, an existing folder, and not `/`. Returns it as
/// text, exactly as given (a plan says which home it was made for in the same
/// text, so the two can be compared).
pub fn explicit(path: &Path) -> Result<String, DiskyError> {
    let usage = |why: String| DiskyError::new(ExitCode::Usage, "invalid home", why);
    let text = path
        .to_str()
        .ok_or_else(|| usage(format!("the home {} is not valid text", path.display())))?;
    if !path.is_absolute() {
        return Err(usage(format!("the home {text:?} is not an absolute path")));
    }
    let plain = path
        .components()
        .all(|c| !matches!(c, Component::CurDir | Component::ParentDir))
        && !text.contains('\0');
    if !plain || (text.len() > 1 && text.ends_with('/')) || text.contains("//") {
        return Err(usage(format!(
            "the home {text:?} must be a plain absolute path: no `.` or `..` part, no `//`, no trailing `/`"
        )));
    }
    if text == "/" {
        return Err(usage("`/` cannot be a home folder".to_string()));
    }
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => Ok(text.to_string()),
        Ok(_) => Err(usage(format!("the home {text:?} is not a folder"))),
        Err(e) => Err(usage(format!("the home {text:?} cannot be used: {e}"))),
    }
}
