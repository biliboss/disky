//! Verifying a copy, and measuring folders.

use super::Error;
use crate::disk_use;
use crate::git_check::GitCheck;
use crate::verify::{self, Report};
use std::path::{Path, PathBuf};

/// What to ask of [`verify_copy`].
#[derive(Debug, Clone)]
#[must_use]
pub struct VerifyOptions {
    original: PathBuf,
    copy: PathBuf,
    threads: usize,
}

impl VerifyOptions {
    /// Is `copy` a faithful copy of `original`? Two folders, not the same one,
    /// neither inside the other.
    pub fn new(original: impl Into<PathBuf>, copy: impl Into<PathBuf>) -> Self {
        VerifyOptions {
            original: original.into(),
            copy: copy.into(),
            threads: 0,
        }
    }

    /// Threads reading and comparing; 0 (the default) is the number of CPUs,
    /// at least 2 and at most 8.
    pub fn threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }
}

/// Compare a copy with its original, byte for byte, read only: nothing is
/// written, deleted or repaired in either folder. Files git tracks in the
/// original are reported first. Runs the `git` found on `PATH` (never
/// `status`: the repository is untrusted).
///
/// Not being equal is NOT an error: read `Report::verdict` (`equal`,
/// `different` or `unverified`). An error is a folder that is missing or not a
/// folder, or the same folder twice.
pub fn verify_copy(options: &VerifyOptions) -> Result<Report, Error> {
    verify::run(&verify::Options {
        original: &options.original,
        copy: &options.copy,
        threads: options.threads,
        git: GitCheck::new(),
    })
    .map_err(Error::from_disky)
}

/// One folder of a [`Measurement`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FolderMeasurement {
    pub path: PathBuf,
    /// Files (not folders) under it, links not followed.
    pub files: u64,
    /// Disk blocks of everything under it (`st_blocks * 512`).
    pub allocated_bytes: u64,
    /// What is freed if only this folder is removed: its blocks, less data a
    /// file that stays shares with it (a hard link, an APFS clone). `None`
    /// when that could not be measured: never a guess.
    pub expected_freed_bytes: Option<u64>,
    /// Why the folder could not be measured (not there, not a folder,
    /// unreadable).
    pub error: Option<String>,
}

/// What [`measure_folders`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
#[non_exhaustive]
pub struct Measurement {
    /// In the order they were asked.
    pub folders: Vec<FolderMeasurement>,
    /// What removing all the folders that could be measured, together, is
    /// expected to free: shared data counts once, when the last link or clone
    /// goes. `None` when any could not be measured.
    pub expected_freed_bytes_together: Option<u64>,
}

/// Measure on disk what removing these folders would free, without any of the
/// checks of cleanup: this answers "how big is it", not "may I remove it" (for
/// that, [`crate::sdk::inspect_paths`]). Read only; links are never followed.
/// A folder named twice counts once.
pub fn measure_folders<P: AsRef<Path>>(folders: &[P]) -> Measurement {
    let paths: Vec<&Path> = folders.iter().map(AsRef::as_ref).collect();
    let measured = disk_use::measure(&paths);
    let mut out = Vec::with_capacity(paths.len());
    let mut all_known = true;
    let mut measurable = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        match measured.alone(i) {
            Ok(u) => {
                measurable.push(i);
                if u.freed.is_none() {
                    all_known = false;
                }
                out.push(FolderMeasurement {
                    path: path.to_path_buf(),
                    files: u.files,
                    allocated_bytes: u.allocated,
                    expected_freed_bytes: u.freed,
                    error: None,
                });
            }
            Err(e) => {
                all_known = false;
                out.push(FolderMeasurement {
                    path: path.to_path_buf(),
                    files: 0,
                    allocated_bytes: 0,
                    expected_freed_bytes: None,
                    error: Some(e.to_string()),
                });
            }
        }
    }
    let together = if all_known {
        measured.freed_together(&measurable)
    } else {
        None
    };
    Measurement {
        folders: out,
        expected_freed_bytes_together: together,
    }
}
