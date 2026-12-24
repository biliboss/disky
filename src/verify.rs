//! `disky verify ORIGINAL COPY`: may this copy be trusted before the original
//! goes?
//!
//! The case it exists for: a project was copied to another disk by a tool that
//! skipped folders by NAME (`build`, `dist`, `target`, ...), and the copy had
//! silently lost files that git tracks. So the answer here is never based on
//! names, ignore files or what a folder "usually" holds: both trees are walked
//! and every entry is compared.
//!
//! # What is compared
//!
//! For every entry of the original, the entry of the same name in the copy:
//!
//! * it must exist (`missing_in_copy`; a folder that is missing is reported
//!   once, with the number of files and bytes it holds);
//! * it must be the same type (`type_differs`: file, folder, link, fifo,
//!   socket, device);
//! * a file must have the same size (`size_differs`) and the same content,
//!   **byte for byte** (`content_differs`): read as a stream with constant
//!   memory, stopping at the first difference. Equal size and modification
//!   time are not proof and are not used as such;
//! * a file must have the same executable bit (`executable_bit_differs`:
//!   executable by anyone or by no one);
//! * a link must have the same target text (`link_target_differs`);
//! * a device must have the same device numbers.
//!
//! The copy may hold more than the original: that is `extra_in_copy`, shown
//! as information, and it does not fail the answer.
//!
//! **Not compared** (said in the text and in the JSON, `not_compared`):
//! modification times, ownership, extended attributes, ACLs, folder
//! permissions, and the permission bits of files other than "executable".
//!
//! # Never silent, never forgiving
//!
//! * `.diskyignore`, `.gitignore` and folder names have no effect.
//! * Anything that cannot be read, on either side, is `unreadable_original` /
//!   `unreadable_copy`. A file that changed while it was being read (its size,
//!   modification or change time moved, it was replaced, or fewer bytes came
//!   than its size said) is `changed_while_reading`. Neither is a "difference":
//!   the answer is then `unverified`, never `equal`.
//! * Special files (fifo, socket, device) are never opened (a fifo would hang
//!   the run): their type (and device numbers) are compared, and they are
//!   listed as `special_file`.
//! * Links inside the trees are never followed: their target text is
//!   compared. A link in the copy that points back into the original
//!   (absolute, or resolving there, also through a bind mount: decided by
//!   device and inode) is `copy_link_into_original`: it dies with the original.
//! * An entry of the copy that is the very same file as one of the original
//!   (same device and inode: a hard link, a bind mount) is
//!   `same_file_as_original`: it is not an independent copy. The two roots
//!   themselves must be different folders and neither may be inside the other
//!   (also through links, letter case and bind mounts, as far as device and
//!   inode show it); that is a usage error (exit 2).
//! * Names. A name is matched by its bytes first. A name of the original that
//!   is not in the copy's listing is then asked of the copy's volume itself
//!   (one `lstat`): when the volume answers, it equates two spellings (letter
//!   case, or Unicode NFC/NFD on macOS) and the entry is found by device and
//!   inode, reported as `name_differs` and still compared. When the volume
//!   answers but the entry it names is already another name's partner (the
//!   original holds `Foo` and `foo`, the copy volume keeps one of them), it is
//!   `name_collision_in_copy`: the copy cannot hold both. No Unicode crate is
//!   needed: the disk decides, as in `git_check`. Names that are not UTF-8
//!   are never lost: the JSON path is lossy text plus `path_hex` (the bytes)
//!   and `path_lossy: true`, the text output shows `\xNN`.
//!
//! # Git
//!
//! Files tracked by git in the original are the files whose loss hurts most,
//! so they are counted and shown apart and first. Every repository that holds
//! the original's files is asked: the one the root is inside of (the root
//! may be a subfolder of a repository, or the repository itself) and every
//! folder of the original with a `.git` (a folder, or a file: submodules and
//! linked worktrees). The question is `ls-files -z --stage`, asked exactly as
//! `git_check` does (no repository config can run a program, no `GIT_*`
//! variable, no index refresh, no standard input; see its Security section);
//! the index is only read. An entry is matched to the walked files by the
//! disk (device and inode, folders followed without trusting links), not by
//! its text, so a rename of letter case or Unicode form does not hide it.
//!
//! * a tracked file that is missing or different in the copy is listed
//!   first, `tracked: true`;
//! * an index entry whose file is already absent from the original is NOT a
//!   loss of the copy: it is `git.tracked_absent_in_original`;
//! * a submodule entry is a folder; its files are the submodule's own index;
//! * git missing, refused, broken or timed out while a `.git` exists:
//!   `git.status` is `unknown` and the answer cannot be `equal`.
//!
//! An untracked file is as much compared as a tracked one; the git section
//! only says which losses are the ones git would have kept safe.
//!
//! # Git's own pointers in the copy
//!
//! A copy can be equal byte for byte and still lean on the original: a linked
//! worktree's `.git` file says `gitdir: <the original>/...`. Git's own pointer
//! files in the COPY are read by hand (never by running git with the
//! repository's config) and resolved by device and inode like links:
//!
//! * a `.git` FILE (`gitdir: <path>`: worktree, submodule,
//!   `--separate-git-dir`), `objects/info/alternates` (objects would be LOST),
//!   `commondir`, and `core.worktree` in a git directory's `config`, when they
//!   lead into the original: `git_pointer_into_original`, a difference;
//! * `worktrees/*/gitdir` (where a linked worktree is checked out) leading into
//!   the original is information, `git_pointer_outside_copy`: the copy's own
//!   data survives it (git lists that worktree as prunable);
//! * a pointer that leads outside both folders is information too (that data
//!   stays where it is; for `alternates` the text says the copy borrows from it);
//! * a relative pointer that stays inside the copy says nothing;
//! * a pointer file that cannot be read, is not a regular file (never a link,
//!   a fifo or a device), is over 1 MiB, or is not what git writes:
//!   `git_pointer_unchecked`, and the answer is `unverified`.
//!
//! Only these files are looked at, and `config` only for `core.worktree`
//! (includes are not followed). **A pointer written by any other tool (a
//! virtualenv, an IDE or tool setting, a config file with an absolute path) is
//! NOT looked for**; every report says so (`not_compared`).
//!
//! # The answer
//!
//! `verdict`: `equal` (complete, nothing different, nothing unchecked, exit
//! 0), `different` (something missing or different in the copy) or
//! `unverified` (nothing different found, but something could not be
//! checked). Exit 9 (`not-verified`) for the last two: a state, the report is
//! on stdout and stderr is empty. This is no statement about what to do with
//! the original; it says whether the copy is complete and equal at the
//! moment of the run, and nothing else.
//!
//! # Limits
//!
//! * The answer is for the moment of the walk: a file written to the original
//!   later is not seen, and one written during the walk may be seen as
//!   `changed_while_reading` or not at all (a folder already listed).
//! * Reading a file may update its access time (Linux tries `O_NOATIME`,
//!   which only the owner may use). Nothing is ever written otherwise.
//! * The git question is asked of the index only: a file tracked by git in
//!   the original is found through it, an untracked file only by the walk.
//!   A repository whose git directory is outside the original (a linked
//!   worktree, a submodule with its git directory elsewhere) is queried, but
//!   the git directory itself is not part of the comparison.
//! * A volume that equates names in a way neither listing nor `lstat` shows
//!   cannot be seen. A copy that keeps no more than a name's data (a file
//!   system that rewrites content) is not different from the original in any
//!   check here.
//! * A tracked file found through two hard-linked names marks both names as
//!   tracked.

use crate::exit::{DiskyError, ExitCode};
use crate::git_check::{GitCheck, IndexEntry};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// The JSON Schema of a verify report (`disky schema --verify`).
pub const SCHEMA_JSON: &str = include_str!("../schema/verify.schema.json");

/// `MAJOR.MINOR` of the report. A minor version only adds fields whose names
/// start with `x_`.
pub const FORMAT_VERSION: &str = "1.0";

/// Time allowed for one `git ls-files` (it reads the index, and each entry is
/// then looked up on the disk while git is still writing).
const GIT_TIMEOUT: Duration = Duration::from_secs(120);

/// One read buffer per side and thread.
const BUFFER_BYTES: usize = 128 * 1024;

/// File pairs handed to one task.
const FILES_PER_TASK: usize = 32;

/// How many lines of one group the text shows (the JSON has them all).
const TEXT_LIMIT: usize = 20;

/// The embedded JSON Schema of the report, parsed once.
pub fn schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(SCHEMA_JSON).expect("schema/verify.schema.json is valid JSON")
    })
}

/// Device and inode: what the disk says an entry is.
type Id = (u64, u64);

// --- the report -------------------------------------------------------------

/// The answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Complete and equal: nothing missing, nothing different, nothing that
    /// could not be checked. The only one with exit 0.
    Equal,
    /// Something of the original is missing or different in the copy (or the
    /// copy is not independent of the original).
    Different,
    /// Nothing different was found, but something could not be checked.
    Unverified,
}

/// How a finding counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// The copy lacks or changes something: the answer is `different`.
    Different,
    /// Could not be checked: the answer is not `equal`.
    Unverified,
    /// Information that does not fail.
    Info,
}

impl Class {
    const ALL: [Class; 3] = [Class::Different, Class::Unverified, Class::Info];

    #[cfg(test)]
    fn as_str(self) -> &'static str {
        match self {
            Class::Different => "different",
            Class::Unverified => "unverified",
            Class::Info => "info",
        }
    }
}

/// What a finding is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    MissingInCopy,
    TypeDiffers,
    SizeDiffers,
    ContentDiffers,
    LinkTargetDiffers,
    ExecutableBitDiffers,
    NameDiffers,
    NameCollisionInCopy,
    CopyLinkIntoOriginal,
    SameFileAsOriginal,
    UnreadableOriginal,
    UnreadableCopy,
    ChangedWhileReading,
    DirectoryLoop,
    GitPointerIntoOriginal,
    GitPointerUnchecked,
    ExtraInCopy,
    SpecialFile,
    GitPointerOutsideCopy,
}

impl Kind {
    /// Every kind, in the order of the schema's enum.
    pub const ALL: [Kind; 19] = [
        Kind::MissingInCopy,
        Kind::TypeDiffers,
        Kind::SizeDiffers,
        Kind::ContentDiffers,
        Kind::LinkTargetDiffers,
        Kind::ExecutableBitDiffers,
        Kind::NameDiffers,
        Kind::NameCollisionInCopy,
        Kind::CopyLinkIntoOriginal,
        Kind::SameFileAsOriginal,
        Kind::UnreadableOriginal,
        Kind::UnreadableCopy,
        Kind::ChangedWhileReading,
        Kind::DirectoryLoop,
        Kind::GitPointerIntoOriginal,
        Kind::GitPointerUnchecked,
        Kind::ExtraInCopy,
        Kind::SpecialFile,
        Kind::GitPointerOutsideCopy,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::MissingInCopy => "missing_in_copy",
            Kind::TypeDiffers => "type_differs",
            Kind::SizeDiffers => "size_differs",
            Kind::ContentDiffers => "content_differs",
            Kind::LinkTargetDiffers => "link_target_differs",
            Kind::ExecutableBitDiffers => "executable_bit_differs",
            Kind::NameDiffers => "name_differs",
            Kind::NameCollisionInCopy => "name_collision_in_copy",
            Kind::CopyLinkIntoOriginal => "copy_link_into_original",
            Kind::SameFileAsOriginal => "same_file_as_original",
            Kind::UnreadableOriginal => "unreadable_original",
            Kind::UnreadableCopy => "unreadable_copy",
            Kind::ChangedWhileReading => "changed_while_reading",
            Kind::DirectoryLoop => "directory_loop",
            Kind::GitPointerIntoOriginal => "git_pointer_into_original",
            Kind::GitPointerUnchecked => "git_pointer_unchecked",
            Kind::ExtraInCopy => "extra_in_copy",
            Kind::SpecialFile => "special_file",
            Kind::GitPointerOutsideCopy => "git_pointer_outside_copy",
        }
    }

    pub fn class(self) -> Class {
        match self {
            Kind::MissingInCopy
            | Kind::TypeDiffers
            | Kind::SizeDiffers
            | Kind::ContentDiffers
            | Kind::LinkTargetDiffers
            | Kind::ExecutableBitDiffers
            | Kind::NameDiffers
            | Kind::NameCollisionInCopy
            | Kind::CopyLinkIntoOriginal
            | Kind::SameFileAsOriginal
            | Kind::GitPointerIntoOriginal => Class::Different,
            Kind::UnreadableOriginal
            | Kind::UnreadableCopy
            | Kind::ChangedWhileReading
            | Kind::DirectoryLoop
            | Kind::GitPointerUnchecked => Class::Unverified,
            Kind::ExtraInCopy | Kind::SpecialFile | Kind::GitPointerOutsideCopy => Class::Info,
        }
    }

    /// A few words for the text output.
    fn label(self) -> &'static str {
        match self {
            Kind::MissingInCopy => "missing in copy",
            Kind::TypeDiffers => "type differs",
            Kind::SizeDiffers => "size differs",
            Kind::ContentDiffers => "content differs",
            Kind::LinkTargetDiffers => "link target differs",
            Kind::ExecutableBitDiffers => "executable bit differs",
            Kind::NameDiffers => "name differs",
            Kind::NameCollisionInCopy => "name collision in copy",
            Kind::CopyLinkIntoOriginal => "copy link into original",
            Kind::SameFileAsOriginal => "same file as original",
            Kind::UnreadableOriginal => "unreadable in original",
            Kind::UnreadableCopy => "unreadable in copy",
            Kind::ChangedWhileReading => "changed while reading",
            Kind::DirectoryLoop => "folder loop",
            Kind::GitPointerIntoOriginal => "git pointer into original",
            Kind::GitPointerUnchecked => "git pointer unchecked",
            Kind::ExtraInCopy => "extra in copy",
            Kind::SpecialFile => "special file",
            Kind::GitPointerOutsideCopy => "git pointer outside copy",
        }
    }
}

/// The type of an entry (links are never followed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryType {
    File,
    Directory,
    Symlink,
    Fifo,
    Socket,
    CharDevice,
    BlockDevice,
    Unknown,
}

impl EntryType {
    fn name(self) -> &'static str {
        match self {
            EntryType::File => "file",
            EntryType::Directory => "folder",
            EntryType::Symlink => "link",
            EntryType::Fifo => "fifo",
            EntryType::Socket => "socket",
            EntryType::CharDevice => "character device",
            EntryType::BlockDevice => "block device",
            EntryType::Unknown => "unknown type",
        }
    }

    fn is_special(self) -> bool {
        !matches!(
            self,
            EntryType::File | EntryType::Directory | EntryType::Symlink
        )
    }
}

/// What a folder reported as one entry holds (so a missing `build` is one
/// line, with its weight, instead of 40 000).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Inside {
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    pub special: u64,
    pub bytes: u64,
}

/// One thing found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// Relative to the root of the original (of the copy for
    /// `extra_in_copy`), `/`-separated; `.` is the root itself. Lossy text
    /// when the name is not UTF-8 (`path_lossy`, and the bytes in `path_hex`).
    pub path: String,
    pub path_lossy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_hex: Option<String>,
    pub kind: Kind,
    pub class: Class,
    /// The type of the entry in the original (in the copy for `extra_in_copy`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<EntryType>,
    /// The file is tracked by git in the original (index entry, file on disk).
    pub tracked: bool,
    pub detail: String,
    /// For a folder: what is inside it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inside: Option<Inside>,
}

/// A path with its bytes kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NamedPath {
    pub path: String,
    pub path_lossy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_hex: Option<String>,
}

/// One side of the comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Root {
    /// As given on the command line.
    pub given: String,
    /// The real folder walked (links of the root resolved).
    pub path: String,
}

/// What was seen on one side.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SideTotals {
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    pub special: u64,
    /// Sum of the sizes of the files.
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Totals {
    pub original: SideTotals,
    pub copy: SideTotals,
    /// Pairs of regular files found equal: size, and content read to the end
    /// (an empty file has none to read).
    pub files_equal_by_content: u64,
    /// Bytes read from the original for them.
    pub bytes_compared: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Summary {
    /// Findings of class `different`.
    pub different: u64,
    /// Findings of class `unverified`.
    pub unverified: u64,
    /// Findings of class `info`.
    pub info: u64,
    pub by_kind: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GitStatus {
    /// No repository holds the original's files: nothing is tracked.
    None,
    /// Every repository answered.
    Ok,
    /// Git is missing or failed while a `.git` exists. Not a success.
    Unknown,
}

/// One repository that holds files of the original.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Repository {
    /// The folder with the `.git`: relative to the root of the original,
    /// `.` for the root itself, absolute when it is ABOVE the root.
    pub path: String,
    pub path_lossy: bool,
    pub above_original: bool,
    /// Tracked files of the original found on the disk (submodule entries not
    /// counted: they are folders).
    pub tracked_files: u64,
    pub submodules: u64,
    /// Index entries whose file is not in the original.
    pub absent_in_original: u64,
    /// Entries whose place on the disk could not be read.
    pub unresolved: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitReport {
    pub status: GitStatus,
    pub repositories: Vec<Repository>,
    /// Tracked files of the original, on disk, over all repositories.
    pub tracked_files: u64,
    /// Of them: distinct files with a finding of class `different`.
    pub tracked_different: u64,
    /// Of them: distinct files with a finding of class `unverified` (and none
    /// of class `different`).
    pub tracked_unverified: u64,
    /// Tracked by git but already absent from the original: the copy did not
    /// lose them.
    pub tracked_absent_in_original: Vec<NamedPath>,
    /// Why `status` is `unknown` (one line per cause).
    pub problems: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// What `disky verify` says. `--format json` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub kind: &'static str,
    pub format_version: &'static str,
    pub disky_version: &'static str,
    pub verdict: Verdict,
    /// `verdict == equal`.
    pub complete: bool,
    pub original: Root,
    pub copy: Root,
    /// What was compared.
    pub compared: Vec<&'static str>,
    /// What was NOT compared.
    pub not_compared: Vec<&'static str>,
    pub summary: Summary,
    pub git: GitReport,
    pub totals: Totals,
    /// Everything found: tracked files first, then `different`, `unverified`,
    /// `info`; by kind and path inside each. Never capped.
    pub findings: Vec<Finding>,
}

const COMPARED: [&str; 6] = [
    "names",
    "entry_type",
    "size",
    "content_byte_for_byte",
    "symlink_target",
    "executable_bit",
];

const NOT_COMPARED: [&str; 7] = [
    "mtime",
    "ownership",
    "xattrs",
    "acls",
    "directory_permissions",
    "file_permissions_other_than_executable",
    "paths_written_in_files_other_than_git_pointers",
];

impl Report {
    pub fn to_json_pretty(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).expect("a report always serialises");
        text.push('\n');
        text
    }

    /// The error to return when the report is not `equal` (exit 9, a state).
    pub fn result(&self) -> Result<(), DiskyError> {
        match self.verdict {
            Verdict::Equal => Ok(()),
            _ => Err(DiskyError::not_verified(self.answer())),
        }
    }

    /// The first line of the text.
    pub fn answer(&self) -> String {
        let different = self.summary.different;
        let unverified = self.summary.unverified;
        let unknown_git = self.git.status == GitStatus::Unknown;
        match self.verdict {
            Verdict::Equal => format!(
                "COMPLETE AND EQUAL: every entry of the original is in the copy; {} files ({}) were compared byte for byte.",
                self.totals.files_equal_by_content,
                bytes_text(self.totals.bytes_compared)
            ),
            Verdict::Different => {
                let mut line = format!(
                    "NOT EQUAL: the copy is missing or changes {} {} of the original",
                    different,
                    plural(different, "entry", "entries")
                );
                if self.git.tracked_different > 0 {
                    line.push_str(&format!(
                        ", {} of them tracked by git",
                        self.git.tracked_different
                    ));
                }
                line.push('.');
                if unverified > 0 || unknown_git {
                    line.push_str(&format!(
                        " {} more could not be checked.",
                        unverified + u64::from(unknown_git)
                    ));
                }
                line
            }
            Verdict::Unverified => {
                let n = unverified + u64::from(unknown_git);
                format!(
                    "NOT VERIFIED: nothing different was found, but {} {} could not be checked, so the copy is not shown to be complete.",
                    n,
                    plural(n, "thing", "things")
                )
            }
        }
    }

    /// The human report: the answer, then the losses git tracks, then the rest.
    pub fn text(&self) -> String {
        let mut out = String::new();
        out.push_str(&self.answer());
        out.push('\n');
        out.push_str(&format!(
            "original: {} ({})\ncopy:     {} ({})\n",
            esc_text(&self.original.path),
            side_text(&self.totals.original),
            esc_text(&self.copy.path),
            side_text(&self.totals.copy)
        ));
        out.push_str(&self.git_line());
        out.push('\n');

        let tracked: Vec<&Finding> = self
            .findings
            .iter()
            .filter(|f| f.tracked && f.class != Class::Info)
            .collect();
        if !tracked.is_empty() {
            section(
                &mut out,
                &format!(
                    "Tracked by git and lost or unchecked in the copy ({}):",
                    tracked.len()
                ),
                &tracked,
            );
        }
        for (class, title) in [
            (Class::Different, "Missing or different in the copy"),
            (Class::Unverified, "Could not be checked"),
            (Class::Info, "Information (does not fail)"),
        ] {
            let rest: Vec<&Finding> = self
                .findings
                .iter()
                .filter(|f| f.class == class && !(f.tracked && class != Class::Info))
                .collect();
            if !rest.is_empty() {
                section(&mut out, &format!("{title} ({}):", rest.len()), &rest);
            }
        }
        if !self.git.tracked_absent_in_original.is_empty() {
            let n = self.git.tracked_absent_in_original.len();
            out.push_str(&format!(
                "\nTracked by git but already absent from the original ({n}; the copy did not lose them):\n"
            ));
            for p in self.git.tracked_absent_in_original.iter().take(TEXT_LIMIT) {
                out.push_str(&format!("  {}\n", shown(&p.path, &p.path_hex)));
            }
            more(&mut out, n);
        }
        if !self.git.problems.is_empty() {
            out.push_str("\nGit could not answer:\n");
            for p in &self.git.problems {
                out.push_str(&format!("  {}\n", esc_text(p)));
            }
        }
        out.push_str(
            "\nNot compared: modification times, ownership, extended attributes, ACLs, folder permissions, file permission bits other than executable, and paths written inside files other than git's own pointers (virtualenvs, IDE and tool settings).\n",
        );
        out
    }

    fn git_line(&self) -> String {
        let g = &self.git;
        match g.status {
            GitStatus::None => match &g.note {
                Some(note) => format!("git: no repository holds the original's files ({note})"),
                None => "git: no repository holds the original's files".to_string(),
            },
            GitStatus::Unknown => format!(
                "git: UNKNOWN, git could not answer; {} tracked files found so far",
                g.tracked_files
            ),
            GitStatus::Ok => format!(
                "git: {} files tracked in {} {}; {} missing or different in the copy{}",
                g.tracked_files,
                g.repositories.len(),
                plural(g.repositories.len() as u64, "repository", "repositories"),
                g.tracked_different,
                if g.tracked_unverified > 0 {
                    format!(", {} could not be checked", g.tracked_unverified)
                } else {
                    String::new()
                }
            ),
        }
    }
}

fn plural(n: u64, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 {
        one
    } else {
        many
    }
}

fn bytes_text(bytes: u64) -> String {
    humansize::format_size(bytes, humansize::BINARY)
}

fn side_text(t: &SideTotals) -> String {
    format!(
        "{} files, {} folders, {} links, {} special, {}",
        t.files,
        t.directories,
        t.symlinks,
        t.special,
        bytes_text(t.bytes)
    )
}

fn section(out: &mut String, title: &str, findings: &[&Finding]) {
    out.push_str(&format!("\n{title}\n"));
    for f in findings.iter().take(TEXT_LIMIT) {
        let mut line = format!("  {:<24} {}", f.kind.label(), shown(&f.path, &f.path_hex));
        if let Some(inside) = &f.inside {
            line.push_str(&format!(
                "/ ({} files, {})",
                inside.files,
                bytes_text(inside.bytes)
            ));
        }
        if !f.detail.is_empty() {
            line.push_str(&format!(": {}", esc_text(&f.detail)));
        }
        out.push_str(&line);
        out.push('\n');
    }
    more(out, findings.len());
}

fn more(out: &mut String, total: usize) {
    if total > TEXT_LIMIT {
        out.push_str(&format!(
            "  ... and {} more ({total} in all; the JSON has every one)\n",
            total - TEXT_LIMIT
        ));
    }
}

/// Text that is safe to print on a terminal: control characters are written
/// out (a name may hold a newline or an escape sequence).
fn esc_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// A name for people: valid UTF-8 as it is, every other byte as `\xNN`, and
/// control characters written out.
fn display_bytes(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(ok) => {
                out.push_str(&esc_text(ok));
                return out;
            }
            Err(e) => {
                let (good, bad) = rest.split_at(e.valid_up_to());
                out.push_str(&esc_text(std::str::from_utf8(good).expect("valid prefix")));
                let skip = e.error_len().unwrap_or(bad.len());
                for b in &bad[..skip] {
                    out.push_str(&format!("\\x{b:02x}"));
                }
                rest = &bad[skip..];
            }
        }
    }
}

fn display_os(name: &OsStr) -> String {
    display_bytes(name.as_bytes())
}

/// A path of the report for people: its exact bytes when it is lossy.
fn shown(path: &str, hex: &Option<String>) -> String {
    match hex {
        None => esc_text(path),
        Some(hex) => {
            let bytes: Vec<u8> = (0..hex.len() / 2)
                .filter_map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok())
                .collect();
            display_bytes(&bytes)
        }
    }
}

fn named_path(bytes: &[u8]) -> NamedPath {
    if bytes.is_empty() {
        return NamedPath {
            path: ".".to_string(),
            path_lossy: false,
            path_hex: None,
        };
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => NamedPath {
            path: text.to_string(),
            path_lossy: false,
            path_hex: None,
        },
        Err(_) => NamedPath {
            path: String::from_utf8_lossy(bytes).into_owned(),
            path_lossy: true,
            path_hex: Some(bytes.iter().map(|b| format!("{b:02x}")).collect()),
        },
    }
}

// --- what the disk says about an entry --------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Meta {
    kind: EntryType,
    id: Id,
    size: u64,
    mode: u32,
    nlink: u64,
    rdev: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Meta {
    fn of(md: &fs::Metadata) -> Meta {
        let ft = md.file_type();
        let kind = if ft.is_file() {
            EntryType::File
        } else if ft.is_dir() {
            EntryType::Directory
        } else if ft.is_symlink() {
            EntryType::Symlink
        } else if ft.is_fifo() {
            EntryType::Fifo
        } else if ft.is_socket() {
            EntryType::Socket
        } else if ft.is_char_device() {
            EntryType::CharDevice
        } else if ft.is_block_device() {
            EntryType::BlockDevice
        } else {
            EntryType::Unknown
        };
        Meta {
            kind,
            id: (md.dev(), md.ino()),
            size: md.size(),
            mode: md.mode(),
            nlink: md.nlink(),
            rdev: md.rdev(),
            mtime: (md.mtime(), md.mtime_nsec()),
            ctime: (md.ctime(), md.ctime_nsec()),
        }
    }

    fn executable(&self) -> bool {
        self.mode & 0o111 != 0
    }

    /// Same size, modification time and change time.
    fn same_state(&self, other: &Meta) -> bool {
        self.size == other.size && self.mtime == other.mtime && self.ctime == other.ctime
    }
}

struct Entry {
    name: OsString,
    meta: Result<Meta, String>,
}

/// The entries of a folder, by name. `Err` when the folder cannot be read (or
/// its listing broke half way: then it is not trusted at all).
fn list_dir(dir: &Path) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let meta = entry
            .metadata()
            .map(|m| Meta::of(&m))
            .map_err(|e| e.to_string());
        entries.push(Entry {
            name: entry.file_name(),
            meta,
        });
    }
    entries.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    Ok(entries)
}

fn join(root: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    }
}

fn child(rel: &Path, name: &OsStr) -> PathBuf {
    if rel.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        rel.join(name)
    }
}

// --- matching names -----------------------------------------------------------

/// What the copy's volume says about a name that is not in its listing.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Probe {
    Absent,
    Present(Id),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NameMatch {
    /// The same bytes (index into the copy's listing).
    Exact(usize),
    /// Another spelling the volume equates with it (letter case, NFC/NFD).
    Folded(usize),
    /// The volume equates it with an entry that is already another name's.
    Collision,
    Absent,
    Unknown(String),
}

/// Pairs the names of the original with the copy's listing (`copy`: name and
/// the entry's id when it could be read). Exact bytes first; each other name is
/// asked of the volume (`probe`) and the answer is found in the listing by id.
fn match_names(
    original: &[&OsStr],
    copy: &[(&OsStr, Option<Id>)],
    probe: &mut dyn FnMut(&OsStr) -> Probe,
) -> Vec<NameMatch> {
    let by_name: HashMap<&OsStr, usize> = copy.iter().enumerate().map(|(i, c)| (c.0, i)).collect();
    let mut claimed = vec![false; copy.len()];
    let mut result: Vec<Option<NameMatch>> = vec![None; original.len()];
    for (i, name) in original.iter().enumerate() {
        if let Some(&j) = by_name.get(name) {
            claimed[j] = true;
            result[i] = Some(NameMatch::Exact(j));
        }
    }
    let mut by_id: Option<HashMap<Id, Vec<usize>>> = None;
    for (i, name) in original.iter().enumerate() {
        if result[i].is_some() {
            continue;
        }
        let answer = match probe(name) {
            Probe::Absent => NameMatch::Absent,
            Probe::Error(e) => NameMatch::Unknown(e),
            Probe::Present(id) => {
                let index = by_id.get_or_insert_with(|| {
                    let mut map: HashMap<Id, Vec<usize>> = HashMap::new();
                    for (j, c) in copy.iter().enumerate() {
                        if let Some(id) = c.1 {
                            map.entry(id).or_default().push(j);
                        }
                    }
                    map
                });
                let free = index
                    .get(&id)
                    .and_then(|js| js.iter().copied().find(|&j| !claimed[j]));
                match free {
                    Some(j) => {
                        claimed[j] = true;
                        NameMatch::Folded(j)
                    }
                    None if copy.iter().any(|c| c.1.is_none()) => NameMatch::Unknown(
                        "the copy's volume knows the name, but an entry of that folder could not be read to say which"
                            .to_string(),
                    ),
                    None => NameMatch::Collision,
                }
            }
        };
        result[i] = Some(answer);
    }
    result
        .into_iter()
        .map(|m| m.expect("every name decided"))
        .collect()
}

fn probe_volume(path: &Path) -> Probe {
    match fs::symlink_metadata(path) {
        Ok(md) => Probe::Present((md.dev(), md.ino())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Probe::Absent,
        Err(e) => Probe::Error(e.to_string()),
    }
}

// --- the walk -----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Original,
    Copy,
}

#[derive(Default)]
struct Counter {
    files: AtomicU64,
    directories: AtomicU64,
    symlinks: AtomicU64,
    special: AtomicU64,
    bytes: AtomicU64,
}

impl Counter {
    fn add(&self, m: &Meta) {
        let (counter, bytes) = match m.kind {
            EntryType::File => (&self.files, m.size),
            EntryType::Directory => (&self.directories, 0),
            EntryType::Symlink => (&self.symlinks, 0),
            _ => (&self.special, 0),
        };
        counter.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    fn get(&self) -> Inside {
        Inside {
            files: self.files.load(Ordering::Relaxed),
            directories: self.directories.load(Ordering::Relaxed),
            symlinks: self.symlinks.load(Ordering::Relaxed),
            special: self.special.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
        }
    }
}

/// A finding while the run is going (the report's `Finding` is made at the end).
struct Raw {
    rel: PathBuf,
    kind: Kind,
    entry: Option<EntryType>,
    detail: String,
    /// The entry of the original this is about, when there is one: how it is
    /// found to be tracked by git.
    orig_id: Option<Id>,
    inside: Option<Arc<Counter>>,
}

impl Raw {
    fn new(rel: &Path, kind: Kind, detail: impl Into<String>) -> Raw {
        Raw {
            rel: rel.to_path_buf(),
            kind,
            entry: None,
            detail: detail.into(),
            orig_id: None,
            inside: None,
        }
    }

    fn entry(mut self, meta: &Meta) -> Raw {
        self.entry = Some(meta.kind);
        self
    }

    fn orig(mut self, meta: &Meta) -> Raw {
        self.orig_id = Some(meta.id);
        self
    }
}

#[derive(Clone, Copy)]
enum LostReason {
    Missing,
    TypeDiffers,
    Collision,
    CopyUnreadable,
}

/// A folder of the original that the copy does not hold (or could not be read
/// in): its tracked files are looked for one by one after git has answered.
struct LostRoot {
    rel: PathBuf,
    id: Id,
    reason: LostReason,
}

#[derive(Default)]
struct Local {
    findings: Vec<Raw>,
    lost: Vec<LostRoot>,
    repos: Vec<PathBuf>,
    original_links: Vec<Id>,
    copy_links: Vec<(Id, PathBuf)>,
    original_dirs: Vec<Id>,
    copy_dirs: Vec<(Id, PathBuf)>,
}

#[derive(Default)]
struct State {
    findings: Vec<Raw>,
    lost: Vec<LostRoot>,
    repos: Vec<PathBuf>,
    original_links: HashSet<Id>,
    copy_links: Vec<(Id, PathBuf)>,
    original_dirs: HashSet<Id>,
    copy_dirs: Vec<(Id, PathBuf)>,
}

struct Ctx {
    original: PathBuf,
    copy: PathBuf,
    original_id: Id,
    copy_id: Id,
    totals_original: Counter,
    totals_copy: Counter,
    equal_files: AtomicU64,
    equal_bytes: AtomicU64,
    state: Mutex<State>,
}

impl Ctx {
    fn flush(&self, local: Local) {
        let mut s = self.state.lock().expect("no panic while the state is held");
        s.findings.extend(local.findings);
        s.lost.extend(local.lost);
        s.repos.extend(local.repos);
        s.original_links.extend(local.original_links);
        s.copy_links.extend(local.copy_links);
        s.original_dirs.extend(local.original_dirs);
        s.copy_dirs.extend(local.copy_dirs);
    }

    fn counter(&self, side: Side) -> &Counter {
        match side {
            Side::Original => &self.totals_original,
            Side::Copy => &self.totals_copy,
        }
    }

    /// Counts an entry and remembers what the cross checks need.
    fn note(&self, side: Side, rel: &Path, abs: &Path, m: &Meta, local: &mut Local) {
        self.counter(side).add(m);
        match (side, m.kind) {
            (Side::Original, EntryType::Directory) => local.original_dirs.push(m.id),
            (Side::Copy, EntryType::Directory) => local.copy_dirs.push((m.id, rel.to_path_buf())),
            (Side::Original, _) if m.nlink > 1 => local.original_links.push(m.id),
            (Side::Copy, _) if m.nlink > 1 => local.copy_links.push((m.id, rel.to_path_buf())),
            _ => {}
        }
        if side == Side::Copy && m.kind == EntryType::Symlink {
            if let Some(detail) = self.link_into_original(abs) {
                local
                    .findings
                    .push(Raw::new(rel, Kind::CopyLinkIntoOriginal, detail).entry(m));
            }
        }
    }

    /// Does this link of the copy lead into the original? Decided by where it
    /// really goes (device and inode of the folders on the way, so a bind
    /// mount or another spelling of the path cannot hide it); a link whose
    /// target does not exist is judged by its text.
    fn link_into_original(&self, link: &Path) -> Option<String> {
        let target = fs::read_link(link).ok()?;
        let resolved = fs::canonicalize(link).ok().or_else(|| {
            let joined = if target.is_absolute() {
                target.clone()
            } else {
                link.parent()?.join(&target)
            };
            Some(lexical(&joined))
        })?;
        if is_inside(&resolved, &self.original, self.original_id) {
            return Some(format!(
                "the link ({}) leads into the original ({}): it will not survive the original",
                display_os(target.as_os_str()),
                display_os(resolved.as_os_str())
            ));
        }
        None
    }
}

/// Is `resolved` the folder `root` or something below it? Decided by device
/// and inode of every ancestor, so another spelling or a bind mount cannot
/// hide it.
fn is_inside(resolved: &Path, root: &Path, root_id: Id) -> bool {
    resolved.ancestors().any(|ancestor| {
        ancestor == root
            || fs::symlink_metadata(ancestor)
                .map(|md| (md.dev(), md.ino()) == root_id)
                .unwrap_or(false)
    })
}

// --- git's own pointers in the copy ------------------------------------------------

/// Largest file read as a pointer (a `.git` file, `alternates`, `commondir`,
/// a worktree's `gitdir`, a repository's `config`).
const POINTER_FILE_LIMIT: u64 = 1 << 20;

/// Which file of a repository holds a pointer, and so what it means when it
/// leads into the original.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pointer {
    /// `.git` FILE: `gitdir: <path>` (linked worktree, submodule,
    /// `--separate-git-dir`).
    GitFile,
    /// `<gitdir>/objects/info/alternates`: object folders borrowed from.
    Alternates,
    /// `<gitdir>/commondir`: where a worktree's refs and objects live.
    CommonDir,
    /// `core.worktree` in `<gitdir>/config`.
    CoreWorktree,
    /// `<gitdir>/worktrees/*/gitdir`: where a linked worktree is checked out.
    WorktreeCheckout,
}

impl Pointer {
    fn name(self) -> &'static str {
        match self {
            Pointer::GitFile => "the .git file",
            Pointer::Alternates => "objects/info/alternates",
            Pointer::CommonDir => "commondir",
            Pointer::CoreWorktree => "core.worktree in config",
            Pointer::WorktreeCheckout => "the worktree's gitdir file",
        }
    }

    /// What it costs the copy when the pointer leads into the original.
    fn consequence(self) -> &'static str {
        match self {
            Pointer::GitFile => "git in this working tree stops working when the original is gone",
            Pointer::Alternates => {
                "this repository borrows objects from the original: they are LOST when the original is gone"
            }
            Pointer::CommonDir => {
                "this git directory takes its refs and objects from the original: it stops working when the original is gone"
            }
            Pointer::CoreWorktree => {
                "this repository's working tree is set to a folder of the original"
            }
            Pointer::WorktreeCheckout => {
                "the checkout of a linked worktree is in the original; the copy's own data does not depend on it (git would list that worktree as prunable)"
            }
        }
    }
}

/// The file at `path` when it exists: `Ok(None)` when there is none. It is
/// never a link, a fifo or a device, and at most [`POINTER_FILE_LIMIT`]
/// bytes (opened without blocking and checked on the descriptor).
fn read_pointer_file(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let md = file.metadata().map_err(|e| e.to_string())?;
    if !md.is_file() {
        return Err("it is not a regular file".to_string());
    }
    if md.len() > POINTER_FILE_LIMIT {
        return Err(format!("it is larger than {POINTER_FILE_LIMIT} bytes"));
    }
    let mut bytes = Vec::new();
    file.take(POINTER_FILE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > POINTER_FILE_LIMIT {
        return Err(format!("it is larger than {POINTER_FILE_LIMIT} bytes"));
    }
    Ok(Some(bytes))
}

/// The paths a pointer file names, as written. `Err` when the file is not
/// what git writes (it is then not guessed at).
fn parse_pointer(kind: Pointer, bytes: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    if bytes.contains(&0) {
        return Err("it holds a NUL byte".to_string());
    }
    let trim_end = |b: &[u8]| -> Vec<u8> {
        let mut end = b.len();
        while end > 0 && b[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        b[..end].to_vec()
    };
    let one = |value: Vec<u8>| -> Result<Vec<Vec<u8>>, String> {
        if value.is_empty() {
            Err("it names no path".to_string())
        } else {
            Ok(vec![value])
        }
    };
    match kind {
        Pointer::GitFile => {
            let first = bytes.split(|b| *b == b'\n').next().unwrap_or(&[]);
            let Some(rest) = first.strip_prefix(b"gitdir:") else {
                return Err("it does not start with \"gitdir:\"".to_string());
            };
            let start = rest.iter().position(|b| *b != b' ').unwrap_or(rest.len());
            one(trim_end(&rest[start..]))
        }
        Pointer::CommonDir | Pointer::WorktreeCheckout => one(trim_end(bytes)),
        Pointer::Alternates => {
            let mut paths = Vec::new();
            for line in bytes.split(|b| *b == b'\n') {
                let line = trim_end(line);
                if line.is_empty() || line[0] == b'#' {
                    continue;
                }
                if line[0] == b'"' {
                    return Err("a quoted path is not read".to_string());
                }
                paths.push(line);
            }
            Ok(paths)
        }
        Pointer::CoreWorktree => parse_core_worktree(bytes),
    }
}

/// `bytes` without ASCII white space at both ends.
fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |i| i + 1);
    &bytes[start..end]
}

/// `worktree` keys of the `[core]` section of a git config. Includes are not
/// followed; a value with quotes, escapes or a comment is not read.
fn parse_core_worktree(bytes: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let mut found = Vec::new();
    let mut in_core = false;
    for raw in bytes.split(|b| *b == b'\n') {
        let line = trim_ascii(raw);
        if line.is_empty() || line[0] == b'#' || line[0] == b';' {
            continue;
        }
        if line[0] == b'[' {
            let Some(close) = line.iter().position(|b| *b == b']') else {
                return Err("a section header is not closed".to_string());
            };
            let header = trim_ascii(&line[1..close]);
            let rest = trim_ascii(&line[close + 1..]);
            if !rest.is_empty() {
                return Err("a section header has something after it on its line".to_string());
            }
            in_core = header.eq_ignore_ascii_case(b"core");
            continue;
        }
        if !in_core {
            continue;
        }
        let name_end = line
            .iter()
            .position(|b| *b == b'=' || b.is_ascii_whitespace())
            .unwrap_or(line.len());
        if !line[..name_end].eq_ignore_ascii_case(b"worktree") {
            continue;
        }
        let after = trim_ascii(&line[name_end..]);
        let Some(value) = after.strip_prefix(b"=") else {
            return Err("worktree has no value".to_string());
        };
        let value = trim_ascii(value);
        if value.is_empty() {
            return Err("worktree has no value".to_string());
        }
        if value
            .iter()
            .any(|b| matches!(b, b'"' | b'\\' | b'#' | b';'))
        {
            return Err("the worktree value has quotes, escapes or a comment".to_string());
        }
        found.push(value.to_vec());
    }
    Ok(found)
}

impl Ctx {
    /// The pointers git keeps in the folder `dir` of the COPY (listed as
    /// `entries`): a `.git` file, and, when it is a git directory, its
    /// alternates, `commondir`, worktree records and `core.worktree`. Read
    /// here by hand, never by running git with the repository's config.
    fn git_pointers(&self, dir: &Path, rel: &Path, entries: &[Entry], local: &mut Local) {
        let has = |name: &str, kind: EntryType| {
            entries.iter().any(|e| {
                e.name.as_bytes() == name.as_bytes() && matches!(&e.meta, Ok(m) if m.kind == kind)
            })
        };
        if has(".git", EntryType::File) {
            self.check_pointer(
                Pointer::GitFile,
                dir,
                dir,
                &child(rel, OsStr::new(".git")),
                local,
            );
        }
        let is_git_dir = has("HEAD", EntryType::File)
            && (has("objects", EntryType::Directory) || has("commondir", EntryType::File));
        if !is_git_dir {
            return;
        }
        if has("objects", EntryType::Directory) {
            let file = dir.join("objects/info/alternates");
            let shown = rel.join("objects/info/alternates");
            self.check_pointer(
                Pointer::Alternates,
                &file,
                &dir.join("objects"),
                &shown,
                local,
            );
        }
        for (name, kind) in [
            ("commondir", Pointer::CommonDir),
            ("gitdir", Pointer::WorktreeCheckout),
            ("config", Pointer::CoreWorktree),
        ] {
            if has(name, EntryType::File) {
                self.check_pointer(
                    kind,
                    &dir.join(name),
                    dir,
                    &child(rel, OsStr::new(name)),
                    local,
                );
            }
        }
    }

    /// Reads one pointer. `file_or_dir` is the file, or for [`Pointer::GitFile`]
    /// the folder holding `.git`. Relative paths are resolved from `base`.
    fn check_pointer(
        &self,
        kind: Pointer,
        file_or_dir: &Path,
        base: &Path,
        rel: &Path,
        local: &mut Local,
    ) {
        let file = if kind == Pointer::GitFile {
            file_or_dir.join(".git")
        } else {
            file_or_dir.to_path_buf()
        };
        let unchecked = |why: String| {
            Raw::new(
                rel,
                Kind::GitPointerUnchecked,
                format!("{} could not be checked: {why}", kind.name()),
            )
        };
        let bytes = match read_pointer_file(&file) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return,
            Err(why) => {
                local.findings.push(unchecked(why));
                return;
            }
        };
        let paths = match parse_pointer(kind, &bytes) {
            Ok(paths) => paths,
            Err(why) => {
                local.findings.push(unchecked(why));
                return;
            }
        };
        for written in paths {
            let written = Path::new(OsStr::from_bytes(&written));
            let joined = if written.is_absolute() {
                written.to_path_buf()
            } else {
                base.join(written)
            };
            let resolved = fs::canonicalize(&joined).unwrap_or_else(|_| lexical(&joined));
            let shown = display_os(resolved.as_os_str());
            let into_original = is_inside(&resolved, &self.original, self.original_id);
            if into_original && kind != Pointer::WorktreeCheckout {
                local.findings.push(Raw::new(
                    rel,
                    Kind::GitPointerIntoOriginal,
                    format!(
                        "{} points into the original ({shown}): {}",
                        kind.name(),
                        kind.consequence()
                    ),
                ));
            } else if into_original {
                local.findings.push(Raw::new(
                    rel,
                    Kind::GitPointerOutsideCopy,
                    format!(
                        "{} points into the original ({shown}): {}",
                        kind.name(),
                        kind.consequence()
                    ),
                ));
            } else if !is_inside(&resolved, &self.copy, self.copy_id) {
                let needs = match kind {
                    Pointer::Alternates => ", and the copy borrows objects from it",
                    _ => "",
                };
                local.findings.push(Raw::new(
                    rel,
                    Kind::GitPointerOutsideCopy,
                    format!(
                        "{} points outside both folders ({shown}){needs}: that place is not part of this check and stays where it is",
                        kind.name()
                    ),
                ));
            }
        }
    }
}

/// Removes `.` and `..` from a path by its text.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The folders from the root to here: a folder that is its own ancestor (a
/// bind mount loop) is not entered again.
struct Chain {
    id: Id,
    parent: Option<Arc<Chain>>,
}

fn extend(chain: &Option<Arc<Chain>>, id: Id) -> Option<Arc<Chain>> {
    Some(Arc::new(Chain {
        id,
        parent: chain.clone(),
    }))
}

fn in_chain(chain: &Option<Arc<Chain>>, id: Id) -> bool {
    let mut link = chain.as_deref();
    while let Some(c) = link {
        if c.id == id {
            return true;
        }
        link = c.parent.as_deref();
    }
    false
}

struct DirJob {
    rel: PathBuf,
    original_chain: Option<Arc<Chain>>,
    copy_chain: Option<Arc<Chain>>,
}

enum Purpose {
    /// Count what is inside (a folder reported as one finding, or totals).
    Count(Arc<Counter>),
    /// Look in the original for tracked files.
    FindTracked {
        reason: LostReason,
        tracked: Arc<HashSet<Id>>,
    },
}

struct SideJob {
    side: Side,
    rel: PathBuf,
    chain: Option<Arc<Chain>>,
    purpose: Purpose,
}

struct FilePair {
    rel: PathBuf,
    original: PathBuf,
    copy: PathBuf,
    original_meta: Meta,
    copy_meta: Meta,
}

fn unreadable(side: Side, rel: &Path, why: &str) -> Raw {
    let kind = match side {
        Side::Original => Kind::UnreadableOriginal,
        Side::Copy => Kind::UnreadableCopy,
    };
    Raw::new(rel, kind, why)
}

/// One folder of both trees: pairs the entries and compares them; folders go
/// to new tasks, file contents to tasks of up to [`FILES_PER_TASK`] pairs.
fn process_dir<'s>(scope: &rayon::Scope<'s>, ctx: &'s Ctx, job: DirJob) {
    let original_dir = join(&ctx.original, &job.rel);
    let copy_dir = join(&ctx.copy, &job.rel);
    let mut local = Local::default();
    match (list_dir(&original_dir), list_dir(&copy_dir)) {
        (Err(o), Err(c)) => {
            local
                .findings
                .push(unreadable(Side::Original, &job.rel, &o));
            local.findings.push(unreadable(Side::Copy, &job.rel, &c));
        }
        (Err(o), Ok(_)) => local
            .findings
            .push(unreadable(Side::Original, &job.rel, &o)),
        (Ok(_), Err(c)) => {
            // The original's side is walked to say what could not be compared.
            let counter = Arc::new(Counter::default());
            let mut raw = unreadable(Side::Copy, &job.rel, &c);
            raw.inside = Some(counter.clone());
            local.findings.push(raw);
            if let Some(chain) = &job.original_chain {
                local.lost.push(LostRoot {
                    rel: job.rel.clone(),
                    id: chain.id,
                    reason: LostReason::CopyUnreadable,
                });
            }
            let side_job = SideJob {
                side: Side::Original,
                rel: job.rel.clone(),
                chain: job.original_chain.clone(),
                purpose: Purpose::Count(counter),
            };
            scope.spawn(move |s| side_walk(s, ctx, side_job));
        }
        (Ok(original), Ok(copy)) => pair_dir(
            scope,
            ctx,
            &job,
            &original_dir,
            &copy_dir,
            original,
            copy,
            &mut local,
        ),
    }
    ctx.flush(local);
}

#[allow(clippy::too_many_arguments)]
fn pair_dir<'s>(
    scope: &rayon::Scope<'s>,
    ctx: &'s Ctx,
    job: &DirJob,
    original_dir: &Path,
    copy_dir: &Path,
    original: Vec<Entry>,
    copy: Vec<Entry>,
    local: &mut Local,
) {
    if original.iter().any(|e| e.name.as_bytes() == b".git") {
        local.repos.push(original_dir.to_path_buf());
    }
    ctx.git_pointers(copy_dir, &job.rel, &copy, local);
    let original_names: Vec<&OsStr> = original.iter().map(|e| e.name.as_os_str()).collect();
    let copy_names: Vec<(&OsStr, Option<Id>)> = copy
        .iter()
        .map(|e| (e.name.as_os_str(), e.meta.as_ref().ok().map(|m| m.id)))
        .collect();
    let matches = match_names(&original_names, &copy_names, &mut |name| {
        probe_volume(&copy_dir.join(name))
    });
    let mut claimed = vec![false; copy.len()];
    for m in &matches {
        if let NameMatch::Exact(j) | NameMatch::Folded(j) = m {
            claimed[*j] = true;
        }
    }

    let mut pairs: Vec<FilePair> = Vec::new();
    for (i, oe) in original.iter().enumerate() {
        let rel = child(&job.rel, &oe.name);
        let original_abs = original_dir.join(&oe.name);
        let om = match &oe.meta {
            Ok(m) => *m,
            Err(e) => {
                local.findings.push(unreadable(Side::Original, &rel, e));
                continue;
            }
        };
        match &matches[i] {
            NameMatch::Absent => lose(
                scope,
                ctx,
                local,
                job,
                &rel,
                &original_abs,
                &om,
                Kind::MissingInCopy,
                LostReason::Missing,
                format!("the original has this {}; the copy does not", om.kind.name()),
            ),
            NameMatch::Collision => lose(
                scope,
                ctx,
                local,
                job,
                &rel,
                &original_abs,
                &om,
                Kind::NameCollisionInCopy,
                LostReason::Collision,
                format!(
                    "the copy's volume keeps one entry for this name and another name of the original ({}): the copy cannot hold both",
                    display_os(&oe.name)
                ),
            ),
            NameMatch::Unknown(why) => {
                ctx.note(Side::Original, &rel, &original_abs, &om, local);
                local.findings.push(
                    Raw::new(&rel, Kind::UnreadableCopy, why.clone())
                        .entry(&om)
                        .orig(&om),
                );
            }
            NameMatch::Exact(j) | NameMatch::Folded(j) => {
                let ce = &copy[*j];
                let copy_abs = copy_dir.join(&ce.name);
                let cm = match &ce.meta {
                    Ok(m) => *m,
                    Err(e) => {
                        ctx.note(Side::Original, &rel, &original_abs, &om, local);
                        local
                            .findings
                            .push(unreadable(Side::Copy, &rel, e).entry(&om).orig(&om));
                        continue;
                    }
                };
                if let NameMatch::Folded(_) = &matches[i] {
                    local.findings.push(
                        Raw::new(
                            &rel,
                            Kind::NameDiffers,
                            format!(
                                "the original calls it {}, the copy {}: the copy's volume treats them as one name, another would not",
                                display_os(&oe.name),
                                display_os(&ce.name)
                            ),
                        )
                        .entry(&om)
                        .orig(&om),
                    );
                }
                compare_pair(
                    scope,
                    ctx,
                    local,
                    job,
                    &rel,
                    (&original_abs, &om),
                    (&copy_abs, &cm),
                    &mut pairs,
                );
            }
        }
    }

    for (j, ce) in copy.iter().enumerate() {
        if claimed[j] {
            continue;
        }
        let rel = child(&job.rel, &ce.name);
        let copy_abs = copy_dir.join(&ce.name);
        match &ce.meta {
            Err(e) => local.findings.push(unreadable(Side::Copy, &rel, e)),
            Ok(cm) => extra(scope, ctx, local, job, &rel, &copy_abs, cm),
        }
    }

    while !pairs.is_empty() {
        let at = pairs.len().saturating_sub(FILES_PER_TASK);
        let chunk = pairs.split_off(at);
        scope.spawn(move |_| compare_chunk(ctx, chunk));
    }
}

/// The original's entry is not (or not usably) in the copy.
#[allow(clippy::too_many_arguments)]
fn lose<'s>(
    scope: &rayon::Scope<'s>,
    ctx: &'s Ctx,
    local: &mut Local,
    job: &DirJob,
    rel: &Path,
    abs: &Path,
    om: &Meta,
    kind: Kind,
    reason: LostReason,
    detail: String,
) {
    ctx.note(Side::Original, rel, abs, om, local);
    let mut raw = Raw::new(rel, kind, detail).entry(om).orig(om);
    if om.kind == EntryType::Directory {
        let counter = Arc::new(Counter::default());
        raw.inside = Some(counter.clone());
        local.lost.push(LostRoot {
            rel: rel.to_path_buf(),
            id: om.id,
            reason,
        });
        let side_job = SideJob {
            side: Side::Original,
            rel: rel.to_path_buf(),
            chain: extend(&job.original_chain, om.id),
            purpose: Purpose::Count(counter),
        };
        scope.spawn(move |s| side_walk(s, ctx, side_job));
    } else if om.kind.is_special() {
        raw.detail = format!("{} ({} is never opened)", raw.detail, om.kind.name());
    }
    local.findings.push(raw);
}

/// An entry the copy has and the original does not.
fn extra<'s>(
    scope: &rayon::Scope<'s>,
    ctx: &'s Ctx,
    local: &mut Local,
    job: &DirJob,
    rel: &Path,
    abs: &Path,
    cm: &Meta,
) {
    ctx.note(Side::Copy, rel, abs, cm, local);
    let mut raw = Raw::new(
        rel,
        Kind::ExtraInCopy,
        format!(
            "the copy has this {}; the original does not",
            cm.kind.name()
        ),
    )
    .entry(cm);
    if cm.kind == EntryType::Directory {
        let counter = Arc::new(Counter::default());
        raw.inside = Some(counter.clone());
        let side_job = SideJob {
            side: Side::Copy,
            rel: rel.to_path_buf(),
            chain: extend(&job.copy_chain, cm.id),
            purpose: Purpose::Count(counter),
        };
        scope.spawn(move |s| side_walk(s, ctx, side_job));
    }
    local.findings.push(raw);
}

#[allow(clippy::too_many_arguments)]
fn compare_pair<'s>(
    scope: &rayon::Scope<'s>,
    ctx: &'s Ctx,
    local: &mut Local,
    job: &DirJob,
    rel: &Path,
    (original_abs, om): (&Path, &Meta),
    (copy_abs, cm): (&Path, &Meta),
    pairs: &mut Vec<FilePair>,
) {
    if om.id == cm.id {
        ctx.totals_original.add(om);
        ctx.totals_copy.add(cm);
        local.findings.push(
            Raw::new(
                rel,
                Kind::SameFileAsOriginal,
                "the copy's entry is the original's own (same device and inode: a hard link or a bind mount): it is not an independent copy",
            )
            .entry(om)
            .orig(om),
        );
        return;
    }
    ctx.note(Side::Original, rel, original_abs, om, local);
    ctx.note(Side::Copy, rel, copy_abs, cm, local);

    if om.kind != cm.kind {
        local.findings.push({
            let mut raw = Raw::new(
                rel,
                Kind::TypeDiffers,
                format!(
                    "the original has a {}, the copy a {}",
                    om.kind.name(),
                    cm.kind.name()
                ),
            )
            .entry(om)
            .orig(om);
            if om.kind == EntryType::Directory {
                let counter = Arc::new(Counter::default());
                raw.inside = Some(counter.clone());
                local.lost.push(LostRoot {
                    rel: rel.to_path_buf(),
                    id: om.id,
                    reason: LostReason::TypeDiffers,
                });
                let side_job = SideJob {
                    side: Side::Original,
                    rel: rel.to_path_buf(),
                    chain: extend(&job.original_chain, om.id),
                    purpose: Purpose::Count(counter),
                };
                scope.spawn(move |s| side_walk(s, ctx, side_job));
            }
            raw
        });
        if cm.kind == EntryType::Directory {
            // What the copy holds there still counts in its totals.
            let side_job = SideJob {
                side: Side::Copy,
                rel: rel.to_path_buf(),
                chain: extend(&job.copy_chain, cm.id),
                purpose: Purpose::Count(Arc::new(Counter::default())),
            };
            scope.spawn(move |s| side_walk(s, ctx, side_job));
        }
        return;
    }

    match om.kind {
        EntryType::Directory => {
            if in_chain(&job.original_chain, om.id) || in_chain(&job.copy_chain, cm.id) {
                local.findings.push(
                    Raw::new(
                        rel,
                        Kind::DirectoryLoop,
                        "this folder is inside itself (a mount loop); it was not entered again",
                    )
                    .entry(om)
                    .orig(om),
                );
                return;
            }
            let next = DirJob {
                rel: rel.to_path_buf(),
                original_chain: extend(&job.original_chain, om.id),
                copy_chain: extend(&job.copy_chain, cm.id),
            };
            scope.spawn(move |s| process_dir(s, ctx, next));
        }
        EntryType::File => {
            if om.executable() != cm.executable() {
                local.findings.push(
                    Raw::new(
                        rel,
                        Kind::ExecutableBitDiffers,
                        format!(
                            "the original is {}executable, the copy is {}",
                            if om.executable() { "" } else { "not " },
                            if cm.executable() {
                                "executable"
                            } else {
                                "not executable"
                            }
                        ),
                    )
                    .entry(om)
                    .orig(om),
                );
            }
            if om.size != cm.size {
                local.findings.push(
                    Raw::new(
                        rel,
                        Kind::SizeDiffers,
                        format!("the original has {} bytes, the copy {}", om.size, cm.size),
                    )
                    .entry(om)
                    .orig(om),
                );
            } else if om.size > 0 {
                pairs.push(FilePair {
                    rel: rel.to_path_buf(),
                    original: original_abs.to_path_buf(),
                    copy: copy_abs.to_path_buf(),
                    original_meta: *om,
                    copy_meta: *cm,
                });
            } else {
                ctx.equal_files.fetch_add(1, Ordering::Relaxed);
            }
        }
        EntryType::Symlink => match (fs::read_link(original_abs), fs::read_link(copy_abs)) {
            (Ok(a), Ok(b)) => {
                if a.as_os_str().as_bytes() != b.as_os_str().as_bytes() {
                    local.findings.push(
                        Raw::new(
                            rel,
                            Kind::LinkTargetDiffers,
                            format!(
                                "the original's link goes to {}, the copy's to {}",
                                display_os(a.as_os_str()),
                                display_os(b.as_os_str())
                            ),
                        )
                        .entry(om)
                        .orig(om),
                    );
                }
            }
            (Err(e), _) => local.findings.push(
                unreadable(Side::Original, rel, &e.to_string())
                    .entry(om)
                    .orig(om),
            ),
            (_, Err(e)) => local.findings.push(
                unreadable(Side::Copy, rel, &e.to_string())
                    .entry(om)
                    .orig(om),
            ),
        },
        special => {
            let same_device = !matches!(special, EntryType::CharDevice | EntryType::BlockDevice)
                || om.rdev == cm.rdev;
            if same_device {
                local.findings.push(
                    Raw::new(
                        rel,
                        Kind::SpecialFile,
                        format!(
                            "a {} in both; it is never opened, only its type{} is compared",
                            special.name(),
                            if matches!(special, EntryType::CharDevice | EntryType::BlockDevice) {
                                " and device numbers"
                            } else {
                                ""
                            }
                        ),
                    )
                    .entry(om)
                    .orig(om),
                );
            } else {
                local.findings.push(
                    Raw::new(
                        rel,
                        Kind::ContentDiffers,
                        format!(
                            "the device numbers differ (original {}, copy {})",
                            om.rdev, cm.rdev
                        ),
                    )
                    .entry(om)
                    .orig(om),
                );
            }
            if special == EntryType::Unknown {
                local.findings.push(
                    Raw::new(
                        rel,
                        Kind::UnreadableOriginal,
                        "an entry of a type disky does not know cannot be compared",
                    )
                    .entry(om)
                    .orig(om),
                );
            }
        }
    }
}

/// Walks a folder of one side without a counterpart. For [`Purpose::Count`]:
/// counts what is inside, registers it for the cross checks and reports what
/// cannot be read; for [`Purpose::FindTracked`]: reports the tracked files.
fn side_walk<'s>(scope: &rayon::Scope<'s>, ctx: &'s Ctx, job: SideJob) {
    let root = match job.side {
        Side::Original => &ctx.original,
        Side::Copy => &ctx.copy,
    };
    let dir = join(root, &job.rel);
    let mut local = Local::default();
    let counting = matches!(job.purpose, Purpose::Count(_));
    match list_dir(&dir) {
        Err(e) => {
            if counting {
                local.findings.push(unreadable(job.side, &job.rel, &e));
            }
        }
        Ok(entries) => {
            if counting
                && job.side == Side::Original
                && entries.iter().any(|e| e.name.as_bytes() == b".git")
            {
                local.repos.push(dir.clone());
            }
            if counting && job.side == Side::Copy {
                ctx.git_pointers(&dir, &job.rel, &entries, &mut local);
            }
            for entry in &entries {
                let rel = child(&job.rel, &entry.name);
                let abs = dir.join(&entry.name);
                let m = match &entry.meta {
                    Ok(m) => *m,
                    Err(e) => {
                        if counting {
                            local.findings.push(unreadable(job.side, &rel, e));
                        }
                        continue;
                    }
                };
                match &job.purpose {
                    Purpose::Count(counter) => {
                        counter.add(&m);
                        ctx.note(job.side, &rel, &abs, &m, &mut local);
                    }
                    Purpose::FindTracked { reason, tracked } => {
                        if m.kind != EntryType::Directory && tracked.contains(&m.id) {
                            let (kind, detail) = match reason {
                                LostReason::Missing => (
                                    Kind::MissingInCopy,
                                    "tracked by git; in a folder the copy does not have",
                                ),
                                LostReason::TypeDiffers => (
                                    Kind::MissingInCopy,
                                    "tracked by git; in a folder that is not a folder in the copy",
                                ),
                                LostReason::Collision => (
                                    Kind::NameCollisionInCopy,
                                    "tracked by git; in a folder the copy could not keep apart from another",
                                ),
                                LostReason::CopyUnreadable => (
                                    Kind::UnreadableCopy,
                                    "tracked by git; in a folder that could not be read in the copy",
                                ),
                            };
                            local
                                .findings
                                .push(Raw::new(&rel, kind, detail).entry(&m).orig(&m));
                        }
                    }
                }
                if m.kind == EntryType::Directory {
                    if in_chain(&job.chain, m.id) {
                        if counting {
                            local.findings.push(Raw::new(
                                &rel,
                                Kind::DirectoryLoop,
                                "this folder is inside itself (a mount loop); it was not entered again",
                            ));
                        }
                        continue;
                    }
                    let next = SideJob {
                        side: job.side,
                        rel,
                        chain: extend(&job.chain, m.id),
                        purpose: match &job.purpose {
                            Purpose::Count(c) => Purpose::Count(c.clone()),
                            Purpose::FindTracked { reason, tracked } => Purpose::FindTracked {
                                reason: *reason,
                                tracked: tracked.clone(),
                            },
                        },
                    };
                    scope.spawn(move |s| side_walk(s, ctx, next));
                }
            }
        }
    }
    ctx.flush(local);
}

// --- reading content ---------------------------------------------------------

enum Outcome {
    Equal,
    /// The first byte that differs.
    Differs(u64),
    Unreadable(Side, String),
    Changed(String),
}

thread_local! {
    static BUFFERS: std::cell::RefCell<(Vec<u8>, Vec<u8>)> =
        std::cell::RefCell::new((vec![0; BUFFER_BYTES], vec![0; BUFFER_BYTES]));
}

fn open_regular(path: &Path, listed: &Meta, side: Side) -> Result<(fs::File, Meta), Outcome> {
    // O_NONBLOCK: even if a fifo took the place of the file since it was
    // listed, opening it cannot hang; O_NOFOLLOW: nor does a link get followed.
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let open = |extra: i32| {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags | extra)
            .open(path)
    };
    #[cfg(target_os = "linux")]
    let opened = match open(libc::O_NOATIME) {
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => open(0),
        other => other,
    };
    #[cfg(not(target_os = "linux"))]
    let opened = open(0);
    let file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(Outcome::Changed(format!(
                "{} changed after it was listed ({e})",
                side_name(side)
            )))
        }
        Err(e) => return Err(Outcome::Unreadable(side, e.to_string())),
    };
    let meta = match file.metadata() {
        Ok(md) => Meta::of(&md),
        Err(e) => return Err(Outcome::Unreadable(side, e.to_string())),
    };
    if meta.kind != EntryType::File || meta.id != listed.id || !meta.same_state(listed) {
        return Err(Outcome::Changed(format!(
            "{} changed after it was listed",
            side_name(side)
        )));
    }
    Ok((file, meta))
}

fn side_name(side: Side) -> &'static str {
    match side {
        Side::Original => "the original's file",
        Side::Copy => "the copy's file",
    }
}

fn read_full(file: &mut fs::File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Debug builds only (like the other test hooks): the tests change a file
/// while it is being read. The run creates the file named by
/// `DISKY_TEST_VERIFY_PAUSE` once a file has been read to its end, and waits
/// (30 s at most) until that name plus `.go` exists.
#[cfg(debug_assertions)]
fn test_pause() {
    use std::sync::atomic::AtomicBool;
    static PAUSED: AtomicBool = AtomicBool::new(false);
    let Some(mark) = std::env::var_os("DISKY_TEST_VERIFY_PAUSE") else {
        return;
    };
    if PAUSED.swap(true, Ordering::SeqCst) {
        return;
    }
    let mut go = mark.clone();
    go.push(".go");
    let _ = fs::write(&mark, "paused");
    for _ in 0..3000 {
        if Path::new(&go).exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn compare_contents(pair: &FilePair) -> Outcome {
    let (mut original, original_before) =
        match open_regular(&pair.original, &pair.original_meta, Side::Original) {
            Ok(opened) => opened,
            Err(outcome) => return outcome,
        };
    let (mut copy, copy_before) = match open_regular(&pair.copy, &pair.copy_meta, Side::Copy) {
        Ok(opened) => opened,
        Err(outcome) => return outcome,
    };
    let mut offset = 0u64;
    let mut difference = None;
    let failed = BUFFERS.with(|buffers| {
        let (a, b) = &mut *buffers.borrow_mut();
        loop {
            let n = match read_full(&mut original, a) {
                Ok(n) => n,
                Err(e) => return Some(Outcome::Unreadable(Side::Original, e.to_string())),
            };
            let m = match read_full(&mut copy, b) {
                Ok(m) => m,
                Err(e) => return Some(Outcome::Unreadable(Side::Copy, e.to_string())),
            };
            if n != m {
                difference = Some(offset + n.min(m) as u64);
                return None;
            }
            if a[..n] != b[..m] {
                let at = a[..n]
                    .iter()
                    .zip(&b[..m])
                    .position(|(x, y)| x != y)
                    .unwrap_or(0);
                difference = Some(offset + at as u64);
                return None;
            }
            if n == 0 {
                return None;
            }
            offset += n as u64;
        }
    });
    if let Some(outcome) = failed {
        return outcome;
    }
    #[cfg(debug_assertions)]
    test_pause();
    // Whatever was found, a file that moved under the read proves nothing.
    for (file, before, side) in [
        (&original, &original_before, Side::Original),
        (&copy, &copy_before, Side::Copy),
    ] {
        match file.metadata() {
            Ok(md) if Meta::of(&md).same_state(before) => {}
            Ok(_) => {
                return Outcome::Changed(format!(
                    "{} changed while it was being read",
                    side_name(side)
                ))
            }
            Err(e) => return Outcome::Unreadable(side, e.to_string()),
        }
    }
    match difference {
        Some(at) => Outcome::Differs(at),
        None if offset != pair.original_meta.size => Outcome::Changed(format!(
            "{} bytes were read from the original, its size said {}",
            offset, pair.original_meta.size
        )),
        None => Outcome::Equal,
    }
}

fn compare_chunk(ctx: &Ctx, chunk: Vec<FilePair>) {
    let mut local = Local::default();
    for pair in chunk {
        let finding = match compare_contents(&pair) {
            Outcome::Equal => {
                ctx.equal_files.fetch_add(1, Ordering::Relaxed);
                ctx.equal_bytes
                    .fetch_add(pair.original_meta.size, Ordering::Relaxed);
                continue;
            }
            Outcome::Differs(at) => Raw::new(
                &pair.rel,
                Kind::ContentDiffers,
                format!("same size, different content: the first byte that differs is number {at} (counting from 0)"),
            ),
            Outcome::Unreadable(side, why) => unreadable(side, &pair.rel, &why),
            Outcome::Changed(why) => Raw::new(&pair.rel, Kind::ChangedWhileReading, why),
        };
        local
            .findings
            .push(finding.entry(&pair.original_meta).orig(&pair.original_meta));
    }
    ctx.flush(local);
}

// --- git -----------------------------------------------------------------------

/// A repository that holds files of the original.
struct RepoRef {
    dir: PathBuf,
    /// The original is inside it (`dir` is above the root).
    above: bool,
}

#[derive(Clone)]
enum DirState {
    Real { under_root: bool },
    Missing,
    NotADirectory,
    Error(String),
}

/// Decides, for an index entry, what is on the disk: by following its folders
/// one by one without trusting links, and comparing with the root by device and
/// inode.
struct Resolver<'a> {
    repo: &'a Path,
    root_id: Id,
    /// Where the walk starts: true when the repository is the root or inside it.
    start_under_root: bool,
    /// For a repository above the root: the root relative to it, as bytes.
    root_prefix: Option<&'a [u8]>,
    dirs: HashMap<Vec<u8>, DirState>,
}

enum Resolved {
    Under(Id),
    Absent,
    NotUnder,
    Error(String),
}

impl Resolver<'_> {
    fn dir_state(&mut self, rel_dir: &[u8]) -> DirState {
        if rel_dir.is_empty() {
            return DirState::Real {
                under_root: self.start_under_root,
            };
        }
        if let Some(state) = self.dirs.get(rel_dir) {
            return state.clone();
        }
        let parent = rel_dir
            .iter()
            .rposition(|b| *b == b'/')
            .map_or(&rel_dir[..0], |at| &rel_dir[..at]);
        let state = match self.dir_state(parent) {
            DirState::Real { under_root } => {
                match fs::symlink_metadata(self.repo.join(OsStr::from_bytes(rel_dir))) {
                    Ok(md) if md.is_dir() => DirState::Real {
                        under_root: under_root || (md.dev(), md.ino()) == self.root_id,
                    },
                    Ok(_) => DirState::NotADirectory,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => DirState::Missing,
                    Err(e) => DirState::Error(e.to_string()),
                }
            }
            broken => broken,
        };
        self.dirs.insert(rel_dir.to_vec(), state.clone());
        state
    }

    /// Is this entry of the index (by its text) below the root?
    fn textually_under_root(&self, path: &[u8]) -> bool {
        match self.root_prefix {
            None => true,
            Some(prefix) => {
                path.len() > prefix.len()
                    && path[..prefix.len()].eq_ignore_ascii_case(prefix)
                    && path[prefix.len()] == b'/'
            }
        }
    }

    fn resolve(&mut self, path: &[u8]) -> Resolved {
        let parent = path
            .iter()
            .rposition(|b| *b == b'/')
            .map_or(&path[..0], |at| &path[..at]);
        match self.dir_state(parent) {
            DirState::Real { under_root } => {
                match fs::symlink_metadata(self.repo.join(OsStr::from_bytes(path))) {
                    Ok(md) if under_root => Resolved::Under((md.dev(), md.ino())),
                    Ok(_) => Resolved::NotUnder,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        if under_root || self.textually_under_root(path) {
                            Resolved::Absent
                        } else {
                            Resolved::NotUnder
                        }
                    }
                    Err(e) => {
                        if under_root || self.textually_under_root(path) {
                            Resolved::Error(e.to_string())
                        } else {
                            Resolved::NotUnder
                        }
                    }
                }
            }
            DirState::Missing | DirState::NotADirectory => {
                if self.textually_under_root(path) {
                    Resolved::Absent
                } else {
                    Resolved::NotUnder
                }
            }
            DirState::Error(e) => {
                if self.textually_under_root(path) {
                    Resolved::Error(e)
                } else {
                    Resolved::NotUnder
                }
            }
        }
    }
}

#[derive(Default)]
struct RepoOutcome {
    tracked: u64,
    submodules: u64,
    ids: Vec<Id>,
    /// Repository-relative bytes.
    absent: Vec<Vec<u8>>,
    unresolved: u64,
    first_unresolved: Option<String>,
    error: Option<String>,
}

fn query_repo(ctx: &Ctx, git: &GitCheck, repo: &RepoRef) -> RepoOutcome {
    let root_prefix: Option<Vec<u8>> = if repo.above {
        ctx.original
            .strip_prefix(&repo.dir)
            .ok()
            .map(|rel| rel.as_os_str().as_bytes().to_vec())
    } else {
        None
    };
    let mut resolver = Resolver {
        repo: &repo.dir,
        root_id: ctx.original_id,
        start_under_root: !repo.above,
        root_prefix: root_prefix.as_deref(),
        dirs: HashMap::new(),
    };
    let mut out = RepoOutcome::default();
    let mut last_conflict: Vec<u8> = Vec::new();
    let ran = git.index_entries(
        &repo.dir,
        root_prefix.as_deref(),
        GIT_TIMEOUT,
        &mut |e: IndexEntry<'_>| {
            if e.mode == 0o160000 {
                out.submodules += 1;
                return;
            }
            if e.stage != 0 {
                if last_conflict == e.path {
                    return;
                }
                last_conflict = e.path.to_vec();
            }
            match resolver.resolve(e.path) {
                Resolved::Under(id) => {
                    out.tracked += 1;
                    out.ids.push(id);
                }
                Resolved::Absent => out.absent.push(e.path.to_vec()),
                Resolved::NotUnder => {}
                Resolved::Error(why) => {
                    out.unresolved += 1;
                    out.first_unresolved
                        .get_or_insert_with(|| format!("{}: {why}", display_bytes(e.path)));
                }
            }
        },
    );
    if let Err(why) = ran {
        out.error = Some(why);
    }
    out
}

/// The repository the root is in (or is), if any. `Err`: it could not be told.
fn repository_above(root: &Path) -> Result<Option<PathBuf>, String> {
    for ancestor in root.ancestors() {
        if ancestor
            .file_name()
            .is_some_and(|n| n.as_bytes().eq_ignore_ascii_case(b".git"))
        {
            return Ok(None);
        }
        match fs::symlink_metadata(ancestor.join(".git")) {
            Ok(_) => return Ok(Some(ancestor.to_path_buf())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "cannot look for a repository at {}: {e}",
                    ancestor.display()
                ))
            }
        }
    }
    Ok(None)
}

struct GitPhase {
    report: GitReport,
    tracked_ids: HashSet<Id>,
}

fn git_phase(
    pool: &rayon::ThreadPool,
    ctx: &Ctx,
    git: &GitCheck,
    discovered: Vec<PathBuf>,
) -> GitPhase {
    use rayon::prelude::*;
    let mut problems = Vec::new();
    let mut note = None;
    let mut repos: Vec<RepoRef> = Vec::new();
    match repository_above(&ctx.original) {
        Ok(Some(dir)) => repos.push(RepoRef {
            above: dir != ctx.original,
            dir,
        }),
        Ok(None) => {
            if ctx.original.ancestors().any(|a| {
                a.file_name()
                    .is_some_and(|n| n.as_bytes().eq_ignore_ascii_case(b".git"))
            }) {
                note = Some("the original is inside a git directory".to_string());
            }
        }
        Err(why) => problems.push(why),
    }
    let mut discovered = discovered;
    discovered.sort();
    discovered.dedup();
    for dir in discovered {
        if !repos.iter().any(|r| r.dir == dir) {
            repos.push(RepoRef { dir, above: false });
        }
    }
    repos.sort_by(|a, b| a.dir.cmp(&b.dir));

    let outcomes: Vec<RepoOutcome> =
        pool.install(|| repos.par_iter().map(|r| query_repo(ctx, git, r)).collect());

    let mut report = GitReport {
        status: GitStatus::None,
        repositories: Vec::new(),
        tracked_files: 0,
        tracked_different: 0,
        tracked_unverified: 0,
        tracked_absent_in_original: Vec::new(),
        problems,
        note,
    };
    let mut tracked_ids = HashSet::new();
    for (repo, outcome) in repos.iter().zip(outcomes) {
        let shown = if repo.above {
            named_path(repo.dir.as_os_str().as_bytes())
        } else {
            let rel = repo.dir.strip_prefix(&ctx.original).unwrap_or(&repo.dir);
            named_path(rel.as_os_str().as_bytes())
        };
        if let Some(why) = &outcome.error {
            report.problems.push(format!(
                "{}: {why}",
                display_bytes(repo.dir.as_os_str().as_bytes())
            ));
        }
        if let Some(example) = &outcome.first_unresolved {
            report.problems.push(format!(
                "{}: {} index entries could not be placed on the disk, e.g. {example}",
                display_bytes(repo.dir.as_os_str().as_bytes()),
                outcome.unresolved
            ));
        }
        report.tracked_files += outcome.tracked;
        for path in &outcome.absent {
            let abs = repo.dir.join(OsStr::from_bytes(path));
            let shown_path = match abs.strip_prefix(&ctx.original) {
                Ok(rel) => named_path(rel.as_os_str().as_bytes()),
                Err(_) => named_path(abs.as_os_str().as_bytes()),
            };
            report.tracked_absent_in_original.push(shown_path);
        }
        report.repositories.push(Repository {
            path: shown.path,
            path_lossy: shown.path_lossy,
            above_original: repo.above,
            tracked_files: outcome.tracked,
            submodules: outcome.submodules,
            absent_in_original: outcome.absent.len() as u64,
            unresolved: outcome.unresolved,
            error: outcome.error,
        });
        tracked_ids.extend(outcome.ids);
    }
    report.status = if !report.problems.is_empty() {
        GitStatus::Unknown
    } else if report.repositories.is_empty() {
        GitStatus::None
    } else {
        GitStatus::Ok
    };
    GitPhase {
        report,
        tracked_ids,
    }
}

// --- running -------------------------------------------------------------------

/// What to verify.
pub struct Options<'a> {
    pub original: &'a Path,
    pub copy: &'a Path,
    /// Threads reading and comparing; 0 = the number of CPUs, at most 8.
    pub threads: usize,
    /// The git to ask (`GitCheck::new()` finds `git` on `PATH`).
    pub git: GitCheck,
}

fn usage(detail: impl Into<String>) -> DiskyError {
    DiskyError::new(ExitCode::Usage, "invalid arguments", detail)
}

/// The two roots, real: both folders, not the same, neither inside the other.
fn check_roots(original: &Path, copy: &Path) -> Result<(PathBuf, PathBuf, Id), DiskyError> {
    let real = |path: &Path, which: &str| -> Result<(PathBuf, fs::Metadata), DiskyError> {
        let canonical = fs::canonicalize(path).map_err(|e| {
            let detail = format!("cannot open {which} {}: {e}", path.display());
            if e.kind() == io::ErrorKind::NotFound {
                DiskyError::new(ExitCode::NotFound, "folder not found", detail)
            } else {
                DiskyError::io(detail)
            }
        })?;
        let md = fs::metadata(&canonical)
            .map_err(|e| DiskyError::io(format!("cannot read {which} {}: {e}", path.display())))?;
        if !md.is_dir() {
            return Err(usage(format!("{which} {} is not a folder", path.display())));
        }
        Ok((canonical, md))
    };
    let (original_real, original_md) = real(original, "the original")?;
    let (copy_real, copy_md) = real(copy, "the copy")?;
    let original_id = (original_md.dev(), original_md.ino());
    let copy_id = (copy_md.dev(), copy_md.ino());
    if original_id == copy_id {
        return Err(usage(format!(
            "the original ({}) and the copy ({}) are the same folder",
            original.display(),
            copy.display()
        )));
    }
    let inside = |inner: &Path, outer: &Path, outer_id: Id| -> Result<bool, DiskyError> {
        for ancestor in inner.ancestors().skip(1) {
            if ancestor == outer {
                return Ok(true);
            }
            let md = fs::metadata(ancestor)
                .map_err(|e| DiskyError::io(format!("cannot read {}: {e}", ancestor.display())))?;
            if (md.dev(), md.ino()) == outer_id {
                return Ok(true);
            }
        }
        Ok(false)
    };
    if inside(&copy_real, &original_real, original_id)? {
        return Err(usage(format!(
            "the copy ({}) is inside the original ({}): that is not a second copy",
            copy_real.display(),
            original_real.display()
        )));
    }
    if inside(&original_real, &copy_real, copy_id)? {
        return Err(usage(format!(
            "the original ({}) is inside the copy ({}): that is not a second copy",
            original_real.display(),
            copy_real.display()
        )));
    }
    Ok((original_real, copy_real, original_id))
}

fn side_totals(c: &Counter) -> SideTotals {
    let i = c.get();
    SideTotals {
        files: i.files,
        directories: i.directories,
        symlinks: i.symlinks,
        special: i.special,
        bytes: i.bytes,
    }
}

/// Compares the two folders. `Err` only for what stops the run before it
/// starts (a root that does not exist or is not a folder, the same folder, one
/// inside the other); everything met during the walk is in the report.
pub fn run(options: &Options<'_>) -> Result<Report, DiskyError> {
    let (original, copy, original_id) = check_roots(options.original, options.copy)?;
    let threads = if options.threads == 0 {
        num_cpus::get().clamp(2, 8)
    } else {
        options.threads
    };
    // One pool for the whole run (never one per folder).
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(8 << 20)
        .thread_name(|i| format!("disky-verify-{i}"))
        .build()
        .map_err(|e| DiskyError::generic(format!("cannot start the threads: {e}")))?;

    let root_meta = |path: &Path| fs::metadata(path).map(|md| (md.dev(), md.ino()));
    let copy_id = root_meta(&copy)
        .map_err(|e| DiskyError::io(format!("cannot read {}: {e}", copy.display())))?;
    let ctx = Ctx {
        original: original.clone(),
        copy: copy.clone(),
        original_id,
        copy_id,
        totals_original: Counter::default(),
        totals_copy: Counter::default(),
        equal_files: AtomicU64::new(0),
        equal_bytes: AtomicU64::new(0),
        state: Mutex::new(State::default()),
    };
    {
        let mut s = ctx.state.lock().expect("state");
        s.original_dirs.insert(original_id);
        s.copy_dirs.push((copy_id, PathBuf::new()));
    }
    let root_job = DirJob {
        rel: PathBuf::new(),
        original_chain: extend(&None, original_id),
        copy_chain: extend(&None, copy_id),
    };
    pool.scope(|scope| {
        let ctx = &ctx;
        scope.spawn(move |s| process_dir(s, ctx, root_job));
    });

    let discovered = std::mem::take(&mut ctx.state.lock().expect("state").repos);
    let git = git_phase(&pool, &ctx, &options.git, discovered);
    let tracked_ids = Arc::new(git.tracked_ids);

    // Tracked files inside folders the copy lacks: one finding each.
    if !tracked_ids.is_empty() {
        let lost = std::mem::take(&mut ctx.state.lock().expect("state").lost);
        pool.scope(|scope| {
            let ctx = &ctx;
            for root in lost {
                let job = SideJob {
                    side: Side::Original,
                    rel: root.rel,
                    chain: extend(&None, root.id),
                    purpose: Purpose::FindTracked {
                        reason: root.reason,
                        tracked: tracked_ids.clone(),
                    },
                };
                scope.spawn(move |s| side_walk(s, ctx, job));
            }
        });
    }

    let mut state = std::mem::take(&mut *ctx.state.lock().expect("state"));

    // Entries of the copy that are entries of the original (hard links, bind
    // mounts) where the two were not found side by side.
    for (id, rel) in &state.copy_dirs {
        if state.original_dirs.contains(id) {
            state.findings.push(Raw::new(
                rel,
                Kind::SameFileAsOriginal,
                "this folder of the copy is a folder of the original (same device and inode: a bind mount): it is not an independent copy",
            ));
        }
    }
    for (id, rel) in &state.copy_links {
        if state.original_links.contains(id) {
            state.findings.push(Raw::new(
                rel,
                Kind::SameFileAsOriginal,
                "this entry of the copy is a hard link to an entry of the original (same device and inode): it is not an independent copy",
            ));
        }
    }

    let mut findings: Vec<(Finding, Option<Id>)> = state
        .findings
        .into_iter()
        .map(|raw| {
            let path = named_path(raw.rel.as_os_str().as_bytes());
            let tracked = raw
                .orig_id
                .is_some_and(|id| raw.kind.class() != Class::Info && tracked_ids.contains(&id));
            (
                Finding {
                    path: path.path,
                    path_lossy: path.path_lossy,
                    path_hex: path.path_hex,
                    kind: raw.kind,
                    class: raw.kind.class(),
                    entry: raw.entry,
                    tracked,
                    detail: raw.detail,
                    inside: raw.inside.map(|c| c.get()),
                },
                raw.orig_id,
            )
        })
        .collect();
    findings.sort_by(|(a, _), (b, _)| {
        let rank = |f: &Finding| Class::ALL.iter().position(|c| *c == f.class);
        (
            !a.tracked,
            rank(a),
            a.kind,
            a.path_hex.as_deref().unwrap_or(&a.path),
        )
            .cmp(&(
                !b.tracked,
                rank(b),
                b.kind,
                b.path_hex.as_deref().unwrap_or(&b.path),
            ))
    });

    let mut git_report = git.report;
    let mut different_ids: HashSet<Id> = HashSet::new();
    let mut unverified_ids: HashSet<Id> = HashSet::new();
    let mut summary = Summary::default();
    for (finding, id) in &findings {
        match finding.class {
            Class::Different => summary.different += 1,
            Class::Unverified => summary.unverified += 1,
            Class::Info => summary.info += 1,
        }
        *summary
            .by_kind
            .entry(finding.kind.as_str().to_string())
            .or_default() += 1;
        if let (true, Some(id)) = (finding.tracked, id) {
            match finding.class {
                Class::Different => {
                    different_ids.insert(*id);
                }
                Class::Unverified => {
                    unverified_ids.insert(*id);
                }
                Class::Info => {}
            }
        }
    }
    git_report.tracked_different = different_ids.len() as u64;
    git_report.tracked_unverified = unverified_ids.difference(&different_ids).count() as u64;

    let verdict = if summary.different > 0 {
        Verdict::Different
    } else if summary.unverified > 0 || git_report.status == GitStatus::Unknown {
        Verdict::Unverified
    } else {
        Verdict::Equal
    };
    let shown_root = |given: &Path, real: &Path| Root {
        given: given.display().to_string(),
        path: real.display().to_string(),
    };
    Ok(Report {
        kind: "verify",
        format_version: FORMAT_VERSION,
        disky_version: env!("CARGO_PKG_VERSION"),
        verdict,
        complete: verdict == Verdict::Equal,
        original: shown_root(options.original, &original),
        copy: shown_root(options.copy, &copy),
        compared: COMPARED.to_vec(),
        not_compared: NOT_COMPARED.to_vec(),
        summary,
        git: git_report,
        totals: Totals {
            original: side_totals(&ctx.totals_original),
            copy: side_totals(&ctx.totals_copy),
            files_equal_by_content: ctx.equal_files.load(Ordering::Relaxed),
            bytes_compared: ctx.equal_bytes.load(Ordering::Relaxed),
        },
        findings: findings.into_iter().map(|(f, _)| f).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(name: &str) -> OsString {
        OsString::from(name)
    }

    /// A volume that ignores letter case: `probe` finds the lower-case spelling.
    fn fold_probe<'a>(copy: &'a [(&'a str, Id)]) -> impl FnMut(&OsStr) -> Probe + 'a {
        move |name| {
            let wanted = name.to_string_lossy().to_lowercase();
            copy.iter()
                .find(|(n, _)| n.to_lowercase() == wanted)
                .map_or(Probe::Absent, |(_, id)| Probe::Present(*id))
        }
    }

    fn run_match(original: &[&str], copy: &[(&str, Id)]) -> Vec<NameMatch> {
        let original: Vec<OsString> = original.iter().map(|n| os(n)).collect();
        let original_refs: Vec<&OsStr> = original.iter().map(|n| n.as_os_str()).collect();
        let copy_names: Vec<OsString> = copy.iter().map(|(n, _)| os(n)).collect();
        let copy_refs: Vec<(&OsStr, Option<Id>)> = copy_names
            .iter()
            .zip(copy)
            .map(|(n, (_, id))| (n.as_os_str(), Some(*id)))
            .collect();
        match_names(&original_refs, &copy_refs, &mut fold_probe(copy))
    }

    #[test]
    fn exact_names_pair_without_asking_the_volume() {
        let original = [os("a"), os("b")];
        let refs: Vec<&OsStr> = original.iter().map(|n| n.as_os_str()).collect();
        let copy = [
            (OsStr::new("b"), Some((1, 2))),
            (OsStr::new("a"), Some((1, 1))),
        ];
        let got = match_names(&refs, &copy, &mut |_| {
            panic!("the volume must not be asked")
        });
        assert_eq!(got, vec![NameMatch::Exact(1), NameMatch::Exact(0)]);
    }

    #[test]
    fn a_name_the_volume_equates_is_found_by_id_and_a_missing_one_is_absent() {
        let got = run_match(&["Readme", "gone"], &[("README", (1, 10))]);
        assert_eq!(got, vec![NameMatch::Folded(0), NameMatch::Absent]);
    }

    #[test]
    fn two_names_of_the_original_that_one_entry_answers_for_are_a_collision() {
        // The original holds Foo and foo; the copy volume kept one entry.
        let got = run_match(&["Foo", "foo"], &[("Foo", (1, 10))]);
        assert_eq!(got, vec![NameMatch::Exact(0), NameMatch::Collision]);
        // Whichever spelling survived in the copy.
        let got = run_match(&["Foo", "foo"], &[("foo", (1, 10))]);
        assert_eq!(got, vec![NameMatch::Collision, NameMatch::Exact(0)]);
        // Neither spelling survived: one is found, the other collides.
        let got = run_match(&["Foo", "foo"], &[("FOO", (1, 10))]);
        assert_eq!(got, vec![NameMatch::Folded(0), NameMatch::Collision]);
    }

    #[test]
    fn a_volume_that_answers_wrongly_or_not_at_all_is_unknown_never_a_pass() {
        let original = [os("x")];
        let refs: Vec<&OsStr> = original.iter().map(|n| n.as_os_str()).collect();
        let copy = [(OsStr::new("y"), None)];
        let got = match_names(&refs, &copy, &mut |_| Probe::Present((9, 9)));
        assert!(matches!(&got[0], NameMatch::Unknown(_)), "{got:?}");
        let got = match_names(&refs, &copy, &mut |_| Probe::Error("denied".into()));
        assert_eq!(got, vec![NameMatch::Unknown("denied".into())]);
    }

    #[test]
    fn names_are_shown_with_every_byte_and_control_characters_written_out() {
        assert_eq!(display_bytes(b"a\xffb"), "a\\xffb");
        assert_eq!(display_bytes(b"line\nbreak"), "line\\nbreak");
        assert_eq!(display_bytes("é".as_bytes()), "é");
        assert_eq!(display_bytes(b"\xc3"), "\\xc3");
        let p = named_path(b"d/\xff.txt");
        assert!(p.path_lossy);
        assert_eq!(p.path_hex.as_deref(), Some("642fff2e747874"));
        assert_eq!(named_path(b"").path, ".");
        assert!(!named_path("ü".as_bytes()).path_lossy);
    }

    #[test]
    fn lexical_cleaning_removes_dots_and_parents() {
        assert_eq!(lexical(Path::new("/a/b/../c/./d")), PathBuf::from("/a/c/d"));
    }

    #[test]
    fn every_kind_has_a_class_a_name_and_a_label_and_the_list_is_complete() {
        let names: HashSet<&str> = Kind::ALL.iter().map(|k| k.as_str()).collect();
        assert_eq!(names.len(), Kind::ALL.len());
        for kind in Kind::ALL {
            assert!(!kind.label().is_empty());
            let json = serde_json::to_value(kind).unwrap();
            assert_eq!(json, kind.as_str());
        }
        // The compiler checks `class` and `as_str` are exhaustive; this checks
        // the ALL list has no omission by counting the enum's variants.
        assert_eq!(Kind::ALL.len(), 19);
    }

    #[test]
    fn the_schema_lists_the_kinds_classes_and_verdicts() {
        let defs = &schema()["$defs"];
        let listed = |value: &Value| -> Vec<String> {
            value["enum"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        let kinds: Vec<String> = Kind::ALL.iter().map(|k| k.as_str().to_string()).collect();
        assert_eq!(listed(&defs["Finding"]["properties"]["kind"]), kinds);
        let classes: Vec<String> = Class::ALL.iter().map(|c| c.as_str().to_string()).collect();
        assert_eq!(listed(&defs["Finding"]["properties"]["class"]), classes);
        assert_eq!(
            listed(&schema()["properties"]["verdict"]),
            ["equal", "different", "unverified"]
        );
    }

    #[test]
    fn pointer_files_are_parsed_as_git_writes_them_and_never_guessed() {
        let one = |kind, text: &[u8]| parse_pointer(kind, text);
        assert_eq!(
            one(Pointer::GitFile, b"gitdir: /a/b/.git/worktrees/w\n").unwrap(),
            vec![b"/a/b/.git/worktrees/w".to_vec()]
        );
        assert_eq!(
            one(Pointer::GitFile, b"gitdir:../x\r\n").unwrap(),
            vec![b"../x".to_vec()]
        );
        assert!(one(Pointer::GitFile, b"").is_err());
        assert!(one(Pointer::GitFile, b"gitdir: \n").is_err());
        assert!(one(Pointer::GitFile, b"ref: refs/heads/x\n").is_err());
        assert!(one(Pointer::GitFile, b"gitdir: /a\0b\n").is_err());
        assert_eq!(
            one(Pointer::CommonDir, b"../..\n").unwrap(),
            vec![b"../..".to_vec()]
        );
        assert!(one(Pointer::CommonDir, b"\n").is_err());
        assert_eq!(
            one(
                Pointer::Alternates,
                b"# note\n\n/x/objects\n../../y/objects\n"
            )
            .unwrap(),
            vec![b"/x/objects".to_vec(), b"../../y/objects".to_vec()]
        );
        assert!(one(Pointer::Alternates, b"\"/quoted\"\n").is_err());
        assert!(one(Pointer::Alternates, b"").unwrap().is_empty());
    }

    #[test]
    fn core_worktree_is_read_only_when_it_is_plain() {
        let read = |text: &str| parse_core_worktree(text.as_bytes());
        assert_eq!(
            read("[core]\n\tbare = false\n\tworktree = ../../../vendor/lib\n").unwrap(),
            vec![b"../../../vendor/lib".to_vec()]
        );
        assert_eq!(
            read("[CORE]\n WorkTree=/abs/x\n[remote \"o\"]\n\tworktree = /not/core\n").unwrap(),
            vec![b"/abs/x".to_vec()]
        );
        assert!(read("[user]\n\tname = x\n").unwrap().is_empty());
        assert!(read("[core]\n\tworktree = \"/a b\"\n").is_err());
        assert!(read("[core]\n\tworktree = /a # c\n").is_err());
        assert!(read("[core]\n\tworktree\n").is_err());
        assert!(read("[core\n").is_err());
        assert!(read("[core] worktree = /a\n").is_err());
    }

    #[test]
    fn a_pointer_file_is_read_bounded_and_never_a_link_or_a_fifo() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("p");
        assert_eq!(read_pointer_file(&file).unwrap(), None);
        fs::write(&file, b"x").unwrap();
        assert_eq!(read_pointer_file(&file).unwrap(), Some(b"x".to_vec()));
        let link = tmp.path().join("l");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(read_pointer_file(&link).is_err());
        fs::write(&file, vec![b'a'; POINTER_FILE_LIMIT as usize + 1]).unwrap();
        assert!(read_pointer_file(&file).is_err());
        assert!(read_pointer_file(tmp.path()).is_err());
    }

    #[test]
    fn an_empty_pair_of_folders_is_equal_and_the_same_folder_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::create_dir_all(b.join("sub")).unwrap();
        fn options<'a>(o: &'a Path, c: &'a Path) -> Options<'a> {
            Options {
                original: o,
                copy: c,
                threads: 2,
                git: GitCheck::new(),
            }
        }
        let report = run(&options(&a, &b)).unwrap();
        assert_eq!(report.verdict, Verdict::Equal, "{:#?}", report.findings);
        assert!(report.complete);
        let same = run(&options(&a, &a.join("sub/.."))).err().unwrap();
        assert_eq!(same.code, ExitCode::Usage);
        let inside = run(&options(&a, &a.join("sub"))).err().unwrap();
        assert_eq!(inside.code, ExitCode::Usage);
        let missing = run(&options(&a, &tmp.path().join("nope"))).err().unwrap();
        assert_eq!(missing.code, ExitCode::NotFound);
    }
}
