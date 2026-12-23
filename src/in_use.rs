//! Is anything running inside this directory?
//!
//! `rm -rf` on a folder that a live process is working in does not fail: it
//! pulls the floor from under the program. Cleanup candidates such as
//! `node_modules`, a uv cache or a Rust `target/` are exactly the folders
//! programs keep running from, so before a delete the caller asks this module
//! which of the candidate directories are in use, and by whom.
//!
//! A directory is **in use** when some process has, anywhere inside it (or on
//! the directory itself):
//!
//! * an open file (`fd`),
//! * its working directory,
//! * its executable, or
//! * a mapped file (a shared library, an `mmap`ed data file).
//!
//! The last two matter: a program started from `~/.cache/uv/archive-v0/…` has
//! no file open in there at all, and its working directory is somewhere else,
//! yet deleting the folder breaks it the next time it loads a library.
//!
//! # Use
//!
//! ```no_run
//! use disky::in_use::{self, Usage, DEFAULT_TIMEOUT};
//! use std::path::PathBuf;
//!
//! let candidates = vec![PathBuf::from("/tmp/a/node_modules")];
//! // One look at the process table, many paths checked against it.
//! for (dir, usage) in candidates.iter().zip(in_use::check_paths(&candidates, DEFAULT_TIMEOUT)) {
//!     match usage {
//!         Usage::Free => { /* just before deleting, confirm with the fresh check: */
//!             if in_use::check_now(dir, DEFAULT_TIMEOUT) != Usage::Free { continue; }
//!         }
//!         Usage::InUse(holders) => println!("{} is in use by {:?}", dir.display(), holders),
//!         Usage::Unknown(why) => println!("{} kept: {}", dir.display(), why),
//!     }
//! }
//! ```
//!
//! The caller keeps both [`Usage::InUse`] and [`Usage::Unknown`] paths; only
//! [`Usage::Free`] means "nothing found".
//!
//! # Two kinds of check
//!
//! * [`ProcessSnapshot::take`] reads every process once. Checking hundreds of
//!   candidates against it ([`ProcessSnapshot::check`],
//!   [`ProcessSnapshot::check_many`], or [`check_paths`] for both steps) costs
//!   one sorted-map lookup each. A snapshot is a photograph: a program started
//!   after it is not in it, see [`ProcessSnapshot::age`].
//! * [`check_now`] re-reads the processes for a single path and keeps nothing.
//!   Use it right before the delete. It narrows the window between "checked"
//!   and "deleted" but cannot close it: a program can still start in between.
//!
//! # Never `Free` when the answer is not known
//!
//! If the process table cannot be read at all, if the time limit runs out, or
//! if a process fails to be read in a way that is not "it has just exited" or
//! "you are not allowed to look" (out of file descriptors, an I/O error), no
//! snapshot is produced ([`SnapshotError`]) and every path is
//! [`Usage::Unknown`] with the reason. The same goes for a path that cannot be
//! resolved to a real directory.
//!
//! # Processes that cannot be inspected
//!
//! Without root, the processes of other users (and some of your own: sandboxed
//! or set-uid programs) refuse to show their files. That is normal on every
//! machine, and if it made every path `Unknown` the check would be useless. So
//! these processes are **not** an error: they are listed separately in
//! [`ProcessSnapshot::not_inspected`] with their pid, name, owner uid and
//! whether the owner is you ([`NotInspected::own`]). The trade-off is
//! explicit: a directory used only by a process that was not inspected comes
//! back `Free`. The caller that wants to be stricter looks at that list (the
//! refused processes of *other* users are the expected, unfixable ones; one of
//! *your own* is worth a warning), or runs as root. Processes that exited while
//! being read, and kernel threads, hold nothing and are not counted.
//!
//! What counts as what, on both systems: `EPERM`/`EACCES` means refused (the
//! list above); `ESRCH`/`ENOENT`/`EBADF` means the process or descriptor went
//! away while being read (skipped, it holds nothing); any other error is a
//! [`SnapshotError`] and every path becomes `Unknown`.
//!
//! # How paths are compared
//!
//! Both sides are real paths. The candidate goes through
//! [`std::fs::canonicalize`] (so `/tmp/x` becomes `/private/tmp/x` on macOS and
//! symlinks are followed); the kernel reports real paths for what processes
//! hold. The comparison is by path component: `/a/bc` is not inside `/a/b`. On
//! Linux a file that was unlinked while open is reported with a ` (deleted)`
//! suffix; both the raw and the stripped path are recorded, so a program
//! holding a deleted file from inside the directory still counts, and so does
//! a directory that really is named `… (deleted)`. On macOS the data volume is
//! reachable both as `/Users/me/x` and as `/System/Volumes/Data/Users/me/x`
//! (a firmlink; `canonicalize` keeps whichever spelling it was given, and the
//! kernel may report either); paths under that prefix are matched under both
//! spellings, the candidate's second spelling only when it names the very same
//! directory (same device and inode).
//!
//! # Limits
//!
//! * A process in another mount namespace (a container, `unshare -m`, a
//!   `chroot`) reports paths as *it* sees them, which need not be the host's
//!   paths: a program in a container holding `/data/x` is not matched with the
//!   host's bind-mounted `/srv/x`, and the reverse can match by accident
//!   (conservatively).
//! * A hard link is the same file under another name. A program mapped from
//!   `~/.cache/pnpm/…` or uv's cache through a hard link in `node_modules` is
//!   reported under the name the kernel remembers for it, which may be the
//!   other one; only names, not inodes, are compared.
//!
//! # Where the data comes from
//!
//! * **Linux:** `/proc/<pid>/{exe,cwd,fd/*,maps}` read directly. No
//!   dependency, no child process.
//! * **macOS:** `libproc` (`proc_listpids`, `proc_pidinfo` with
//!   `PROC_PIDVNODEPATHINFO` for the working directory, `PROC_PIDLISTFDS` plus
//!   `proc_pidfdinfo` for open files, `PROC_PIDREGIONPATHINFO` to walk the
//!   mapped regions, `proc_pidpath` for the executable), called through the
//!   `libc` crate disky already depends on. The alternative was running
//!   `lsof -n -F`. libproc won because it is a direct system call instead of
//!   a text protocol on a child process: there is nothing to parse, no
//!   timeout to guess at, no non-zero exit that may or may not mean the output
//!   is still good, and no dependence on `lsof` being installed or on its
//!   output flags. It needs no extra crate: `libc` has the functions and the
//!   path-bearing struct, and the two small structs it lacks are declared here
//!   with their sizes checked by a test that only compiles on macOS. The walk
//!   over the mapped regions ends normally with `EINVAL` ("no region at or
//!   after this address"); a macOS-only test asserts that on a real system.
//!
//! Threads of a process are not read individually: a thread with its own
//! working directory or private file table (rare, `unshare`) is not seen.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Time allowed for reading the process table when the caller has no opinion.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// A process that holds something in a checked directory.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Holder {
    pub pid: u32,
    /// Short process name (`comm` on Linux, `proc_name` on macOS). Linux cuts
    /// it at 15 characters.
    pub name: String,
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (pid {})", self.name, self.pid)
    }
}

/// The answer for one directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Usage {
    /// No inspected process has anything inside the directory.
    Free,
    /// These processes do, ordered by pid.
    InUse(Vec<Holder>),
    /// Could not be determined; the text says why. Treat like `InUse`.
    Unknown(String),
}

impl Usage {
    pub fn is_free(&self) -> bool {
        matches!(self, Usage::Free)
    }
}

/// Why no snapshot of the processes could be taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotError {
    pub reason: String,
}

impl SnapshotError {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for SnapshotError {}

/// A process that refused to be inspected (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotInspected {
    pub holder: Holder,
    /// Owner of the process, when it could be read.
    pub uid: Option<u32>,
    /// The owner is the user running this code. `false` also when the owner is
    /// not known.
    pub own: bool,
}

/// One look at what every process holds, ready to be asked about many paths.
#[derive(Debug)]
pub struct ProcessSnapshot {
    /// Processes that were read (including those listed in `not_inspected`).
    pub processes_seen: usize,
    /// Processes that refused to be read (permission). Directories used only
    /// by these come back `Free`; see the module docs. Other users' processes
    /// and your own are told apart by [`NotInspected::own`].
    pub not_inspected: Vec<NotInspected>,
    taken_at: Instant,
    processes: Vec<Holder>,
    /// Real path held by a process -> indexes into `processes`. `PathBuf`
    /// orders by component, so everything inside a directory sits right after
    /// it in this map.
    held: BTreeMap<PathBuf, Vec<usize>>,
}

impl ProcessSnapshot {
    /// Reads every process once, giving up after `timeout`.
    pub fn take(timeout: Duration) -> Result<Self, SnapshotError> {
        let started = Instant::now();
        let deadline = started + timeout;
        let mut snapshot = Self {
            processes_seen: 0,
            not_inspected: Vec::new(),
            taken_at: started,
            processes: Vec::new(),
            held: BTreeMap::new(),
        };
        let report = sys::scan(deadline, &mut |found| {
            let index = snapshot.processes.len();
            snapshot.processes.push(found.holder);
            for path in found.paths {
                snapshot.held.entry(path).or_default().push(index);
            }
        })?;
        snapshot.processes_seen = report.processes_seen;
        snapshot.not_inspected = report.not_inspected;
        snapshot.taken_at = Instant::now();
        Ok(snapshot)
    }

    /// How long ago the photograph was taken.
    pub fn age(&self) -> Duration {
        self.taken_at.elapsed()
    }

    /// Who is inside `dir` according to this snapshot.
    pub fn check(&self, dir: &Path) -> Usage {
        let spellings = match resolve(dir) {
            Ok(spellings) => spellings,
            Err(unknown) => return unknown,
        };
        let mut indexes = BTreeSet::new();
        for real in spellings {
            for (path, holders) in self.held.range(real.clone()..) {
                if !path.starts_with(&real) {
                    break;
                }
                indexes.extend(holders.iter().copied());
            }
        }
        usage_from(indexes.into_iter().map(|i| self.processes[i].clone()))
    }

    /// [`check`](Self::check) for many paths; the answers come in the same order.
    pub fn check_many<P: AsRef<Path>>(&self, dirs: &[P]) -> Vec<Usage> {
        dirs.iter().map(|dir| self.check(dir.as_ref())).collect()
    }
}

/// One snapshot, many paths. If the snapshot cannot be taken, every answer is
/// `Unknown` with the reason.
pub fn check_paths<P: AsRef<Path>>(dirs: &[P], timeout: Duration) -> Vec<Usage> {
    match ProcessSnapshot::take(timeout) {
        Ok(snapshot) => snapshot.check_many(dirs),
        Err(error) => dirs
            .iter()
            .map(|_| Usage::Unknown(error.reason.clone()))
            .collect(),
    }
}

/// Fresh check of one path: reads the processes now and keeps nothing. For the
/// moment just before a delete.
pub fn check_now(dir: &Path, timeout: Duration) -> Usage {
    let spellings = match resolve(dir) {
        Ok(spellings) => spellings,
        Err(unknown) => return unknown,
    };
    let mut holders: BTreeSet<Holder> = BTreeSet::new();
    let scanned = sys::scan(Instant::now() + timeout, &mut |found| {
        if found
            .paths
            .iter()
            .any(|path| spellings.iter().any(|real| path.starts_with(real)))
        {
            holders.insert(found.holder);
        }
    });
    match scanned {
        Ok(_) => usage_from(holders),
        Err(error) => Usage::Unknown(error.reason),
    }
}

/// The real path of `dir` plus, on macOS, its other firmlink spelling.
fn resolve(dir: &Path) -> Result<Vec<PathBuf>, Usage> {
    let real = std::fs::canonicalize(dir)
        .map_err(|e| Usage::Unknown(format!("cannot resolve {}: {e}", dir.display())))?;
    #[cfg(target_os = "macos")]
    if let Some(other) = data_volume_twin(&real) {
        return Ok(vec![real, other]);
    }
    Ok(vec![real])
}

/// `/System/Volumes/Data/Users/x` -> `/Users/x`: the other spelling of `real`,
/// if it exists and is the same directory. Not every path under the data
/// volume prefix is firmlinked (`/System/Volumes/Data/foo` is not `/foo`
/// unless `/foo` is that very directory), hence the device and inode check.
/// The other direction needs no code here: every path a process holds under
/// the prefix is also stored without it (see `PathSet`).
#[cfg(target_os = "macos")]
pub(crate) fn data_volume_twin(real: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let twin = without_data_volume(real)?;
    let a = std::fs::metadata(real).ok()?;
    let b = std::fs::metadata(&twin).ok()?;
    (a.dev() == b.dev() && a.ino() == b.ino()).then_some(twin)
}

/// Nothing to add off macOS: no path has a second spelling like that.
#[cfg(not(target_os = "macos"))]
pub(crate) fn data_volume_twin(_real: &Path) -> Option<PathBuf> {
    None
}

#[cfg(target_os = "macos")]
const DATA_VOLUME: &str = "/System/Volumes/Data";

/// `/System/Volumes/Data/Users/x` -> `/Users/x`.
#[cfg(target_os = "macos")]
fn without_data_volume(path: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(DATA_VOLUME).ok()?;
    (!rest.as_os_str().is_empty()).then(|| Path::new("/").join(rest))
}

fn usage_from(holders: impl IntoIterator<Item = Holder>) -> Usage {
    let mut holders: Vec<Holder> = holders.into_iter().collect();
    holders.sort();
    if holders.is_empty() {
        Usage::Free
    } else {
        Usage::InUse(holders)
    }
}

/// What one process holds, as reported by the platform reader.
struct Found {
    holder: Holder,
    paths: Vec<PathBuf>,
}

#[derive(Default)]
struct ScanReport {
    processes_seen: usize,
    not_inspected: Vec<NotInspected>,
}

/// What a platform reader found out about one process.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Inspected {
    name: String,
    paths: Vec<PathBuf>,
    /// Some part of the process refused to be read.
    refused: bool,
}

/// Books one inspected process into the report and hands its paths on.
/// `owner` is only asked for when the process refused.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn record(
    report: &mut ScanReport,
    sink: &mut dyn FnMut(Found),
    pid: u32,
    inspected: Inspected,
    owner: impl FnOnce() -> Option<u32>,
) {
    report.processes_seen += 1;
    let holder = Holder {
        pid,
        name: inspected.name,
    };
    if inspected.refused {
        let uid = owner();
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() } as u32;
        report.not_inspected.push(NotInspected {
            holder: holder.clone(),
            uid,
            own: uid == Some(me),
        });
    }
    if !inspected.paths.is_empty() {
        sink(Found {
            holder,
            paths: inspected.paths,
        });
    }
}

/// How a failed read is told apart, the same on every platform.
#[cfg(any(target_os = "linux", target_os = "macos"))]
enum Failure {
    /// `EPERM` / `EACCES`: not ours to look at.
    Refused,
    /// `ESRCH` / `ENOENT` / `EBADF`: went away while being read.
    Gone,
}

/// Anything that is neither of those is a [`SnapshotError`].
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn classify(errno: Option<i32>, what: impl FnOnce() -> String) -> Result<Failure, SnapshotError> {
    match errno {
        Some(libc::EPERM) | Some(libc::EACCES) => Ok(Failure::Refused),
        Some(libc::ESRCH) | Some(libc::ENOENT) | Some(libc::EBADF) => Ok(Failure::Gone),
        other => Err(SnapshotError::new(format!(
            "{} (errno {})",
            what(),
            other.map_or_else(|| "unknown".to_string(), |n| n.to_string())
        ))),
    }
}

fn check_deadline(deadline: Instant) -> Result<(), SnapshotError> {
    if Instant::now() >= deadline {
        Err(SnapshotError::new(
            "timed out while reading the process table",
        ))
    } else {
        Ok(())
    }
}

/// Paths held by one process, deduplicated, absolute only. Linux ` (deleted)`
/// paths, and macOS data-volume paths, are stored twice (raw and stripped), see
/// the module docs.
#[derive(Default)]
struct PathSet(HashSet<PathBuf>);

impl PathSet {
    fn add(&mut self, path: PathBuf) {
        if !path.is_absolute() {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            const DELETED: &[u8] = b" (deleted)";
            let bytes = path.as_os_str().as_bytes();
            if let Some(stripped) = bytes.strip_suffix(DELETED) {
                if !stripped.is_empty() {
                    self.0
                        .insert(PathBuf::from(std::ffi::OsStr::from_bytes(stripped)));
                }
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(twin) = without_data_volume(&path) {
            self.0.insert(twin);
        }
        self.0.insert(path);
    }

    fn into_vec(self) -> Vec<PathBuf> {
        self.0.into_iter().collect()
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use super::*;
    use std::ffi::OsStr;
    use std::fs;
    use std::io;
    use std::os::unix::ffi::OsStrExt;

    pub(super) fn scan(
        deadline: Instant,
        sink: &mut dyn FnMut(Found),
    ) -> Result<ScanReport, SnapshotError> {
        scan_root(Path::new("/proc"), deadline, sink)
    }

    enum Access<T> {
        Got(T),
        /// The process is not ours to look at.
        Denied,
        /// The process (or the thing read) has just gone away.
        Gone,
    }

    fn access<T>(result: io::Result<T>, what: &Path) -> Result<Access<T>, SnapshotError> {
        match result {
            Ok(value) => Ok(Access::Got(value)),
            Err(e) => match classify(e.raw_os_error(), || {
                format!("cannot read {}: {e}", what.display())
            })? {
                Failure::Refused => Ok(Access::Denied),
                Failure::Gone => Ok(Access::Gone),
            },
        }
    }

    /// Owner of a process: the owner of its `/proc/<pid>` folder.
    fn owner_uid(dir: &Path) -> Option<u32> {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(dir).ok().map(|m| m.uid())
    }

    pub(super) fn scan_root(
        root: &Path,
        deadline: Instant,
        sink: &mut dyn FnMut(Found),
    ) -> Result<ScanReport, SnapshotError> {
        check_deadline(deadline)?;
        let listing = fs::read_dir(root)
            .map_err(|e| SnapshotError::new(format!("cannot list {}: {e}", root.display())))?;
        let mut report = ScanReport::default();
        for entry in listing {
            let entry = entry
                .map_err(|e| SnapshotError::new(format!("cannot list {}: {e}", root.display())))?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            check_deadline(deadline)?;
            let dir = entry.path();
            let Some(inspected) = inspect(&dir, deadline)? else {
                continue;
            };
            record(&mut report, sink, pid, inspected, || owner_uid(&dir));
        }
        Ok(report)
    }

    /// `None`: nothing to inspect (kernel thread, zombie, already gone).
    fn inspect(dir: &Path, deadline: Instant) -> Result<Option<Inspected>, SnapshotError> {
        let mut paths = PathSet::default();
        let mut denied = false;

        let exe = dir.join("exe");
        match access(fs::read_link(&exe), &exe)? {
            Access::Got(path) => paths.add(path),
            // Kernel threads and zombies have no executable and hold nothing.
            Access::Gone => return Ok(None),
            Access::Denied => denied = true,
        }

        let comm = dir.join("comm");
        let name = match access(fs::read(&comm), &comm)? {
            Access::Got(bytes) => String::from_utf8_lossy(&bytes).trim_end().to_string(),
            Access::Gone => return Ok(None),
            Access::Denied => "?".to_string(),
        };

        let cwd = dir.join("cwd");
        match access(fs::read_link(&cwd), &cwd)? {
            Access::Got(path) => paths.add(path),
            Access::Gone => {}
            Access::Denied => denied = true,
        }

        let fd_dir = dir.join("fd");
        match access(fs::read_dir(&fd_dir), &fd_dir)? {
            Access::Got(entries) => {
                for (n, entry) in entries.enumerate() {
                    if n % 256 == 255 {
                        check_deadline(deadline)?;
                    }
                    let entry = match access(entry, &fd_dir)? {
                        Access::Got(entry) => entry,
                        Access::Gone => continue,
                        Access::Denied => {
                            denied = true;
                            continue;
                        }
                    };
                    let link = entry.path();
                    match access(fs::read_link(&link), &link)? {
                        Access::Got(path) => paths.add(path),
                        Access::Gone => {}
                        Access::Denied => denied = true,
                    }
                }
            }
            Access::Gone => {}
            Access::Denied => denied = true,
        }

        let maps = dir.join("maps");
        match access(fs::read(&maps), &maps)? {
            Access::Got(bytes) => add_mapped_files(&bytes, &mut paths),
            Access::Gone => {}
            Access::Denied => denied = true,
        }

        Ok(Some(Inspected {
            name,
            paths: paths.into_vec(),
            refused: denied,
        }))
    }

    /// `maps` lines: `address perms offset dev inode   path`. The path starts
    /// after five blank-separated fields, may itself contain blanks, and has a
    /// newline written as `\012`. Anonymous regions have no path; special ones
    /// (`[heap]`, `[stack]`) do not start with `/`.
    fn add_mapped_files(maps: &[u8], paths: &mut PathSet) {
        for line in maps.split(|b| *b == b'\n') {
            let mut rest = line;
            for _ in 0..5 {
                rest = skip_while(rest, |b| b == b' ' || b == b'\t');
                rest = skip_while(rest, |b| b != b' ' && b != b'\t');
            }
            rest = skip_while(rest, |b| b == b' ' || b == b'\t');
            if rest.first() != Some(&b'/') {
                continue;
            }
            paths.add(PathBuf::from(OsStr::from_bytes(rest)));
            let decoded = unescape_newline(rest);
            if decoded != rest {
                paths.add(PathBuf::from(OsStr::from_bytes(&decoded)));
            }
        }
    }

    fn skip_while(bytes: &[u8], keep_skipping: impl Fn(u8) -> bool) -> &[u8] {
        let skipped = bytes.iter().take_while(|b| keep_skipping(**b)).count();
        &bytes[skipped..]
    }

    fn unescape_newline(bytes: &[u8]) -> Vec<u8> {
        const ESCAPED: &[u8] = b"\\012";
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i..].starts_with(ESCAPED) {
                out.push(b'\n');
                i += ESCAPED.len();
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn maps_lines_yield_only_file_paths_with_blanks_kept() {
            let maps = b"\
55d0c0000000-55d0c0021000 r--p 00000000 08:01 1310725   /usr/bin/with space/tool\n\
7f00-7f10 r-xp 00000000 08:01 22  /opt/lib/libx.so (deleted)\n\
7f20-7f30 rw-p 00000000 00:00 0\n\
7ffc-7fff rw-p 00000000 00:00 0   [stack]\n\
7f40-7f50 r--s 00000000 08:01 7   /tmp/a\\012b\n";
            let mut paths = PathSet::default();
            add_mapped_files(maps, &mut paths);
            let got: BTreeSet<PathBuf> = paths.0.into_iter().collect();
            let want: BTreeSet<PathBuf> = [
                "/usr/bin/with space/tool",
                "/opt/lib/libx.so (deleted)",
                "/opt/lib/libx.so",
                "/tmp/a\\012b",
                "/tmp/a\nb",
            ]
            .iter()
            .map(PathBuf::from)
            .collect();
            assert_eq!(got, want);
        }

        #[test]
        fn deleted_path_is_kept_raw_and_stripped() {
            let mut paths = PathSet::default();
            paths.add(PathBuf::from("/a/b/file (deleted)"));
            paths.add(PathBuf::from("relative/x"));
            paths.add(PathBuf::from("socket:[123]"));
            let got: BTreeSet<PathBuf> = paths.0.into_iter().collect();
            let want: BTreeSet<PathBuf> = ["/a/b/file (deleted)", "/a/b/file"]
                .iter()
                .map(PathBuf::from)
                .collect();
            assert_eq!(got, want);
        }
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use super::*;
    use std::ffi::OsStr;
    use std::mem::{size_of, zeroed};
    use std::os::raw::{c_int, c_void};
    use std::os::unix::ffi::OsStrExt;

    const PROC_ALL_PIDS: u32 = 1;
    /// `proc_pidfdinfo` flavor: path of a vnode-backed file descriptor.
    const PROC_PIDFDVNODEPATHINFO: c_int = 2;
    /// `proc_pidinfo` flavor: the mapped region at or after an address, with
    /// the file backing it.
    const PROC_PIDREGIONPATHINFO: c_int = 8;
    const MAXPATHLEN: usize = 1024;

    /// `struct proc_regioninfo` from `<sys/proc_info.h>` (not in `libc`).
    #[repr(C)]
    struct RegionInfo {
        protection: u32,
        max_protection: u32,
        inheritance: u32,
        flags: u32,
        offset: u64,
        behavior: u32,
        user_wired_count: u32,
        user_tag: u32,
        pages_resident: u32,
        pages_shared_now_private: u32,
        pages_swapped_out: u32,
        pages_dirtied: u32,
        ref_count: u32,
        shadow_depth: u32,
        share_mode: u32,
        private_pages_resident: u32,
        shared_pages_resident: u32,
        obj_id: u32,
        depth: u32,
        address: u64,
        size: u64,
    }

    /// `struct proc_regionwithpathinfo`.
    #[repr(C)]
    struct RegionWithPathInfo {
        region: RegionInfo,
        vnode: libc::vnode_info_path,
    }

    /// `struct proc_fileinfo`.
    #[repr(C)]
    struct FileInfo {
        open_flags: u32,
        status: u32,
        offset: i64,
        kind: i32,
        guard_flags: u32,
    }

    /// `struct vnode_fdinfowithpath`.
    #[repr(C)]
    struct FdWithPathInfo {
        file: FileInfo,
        vnode: libc::vnode_info_path,
    }

    /// Reads the NUL-terminated path of a `vnode_info_path`. Takes the address
    /// of the `vip_path` field so it does not depend on how `libc` spells the
    /// array type; the C field is `char[MAXPATHLEN]`.
    ///
    /// # Safety
    /// `vip_path` must point at `MAXPATHLEN` readable bytes.
    unsafe fn vnode_path(vip_path: *const u8) -> Option<PathBuf> {
        let bytes = std::slice::from_raw_parts(vip_path, MAXPATHLEN);
        let len = bytes.iter().position(|b| *b == 0).unwrap_or(MAXPATHLEN);
        if len == 0 {
            None
        } else {
            Some(PathBuf::from(OsStr::from_bytes(&bytes[..len])))
        }
    }

    fn last_errno() -> Option<i32> {
        std::io::Error::last_os_error().raw_os_error()
    }

    /// libproc returns 0 for "nothing" without always setting `errno`; clearing
    /// it first makes `errno == 0` after a zero return mean exactly that.
    fn clear_errno() {
        // SAFETY: __error() returns the calling thread's errno slot.
        unsafe { *libc::__error() = 0 };
    }

    /// `PROC_PIDREGIONPATHINFO` past the last region fails with `EINVAL`
    /// (xnu `proc_pidregionpathinfo`: "no region at or after this address").
    /// This is the one errno that ends the walk normally; the test at the
    /// bottom asserts it on a real macOS.
    const END_OF_REGIONS: i32 = libc::EINVAL;

    enum Step {
        Filled,
        Refused,
        Gone,
    }

    /// Reads the outcome of a libproc call that should fill `expected` bytes:
    /// `EPERM`/`EACCES` refused, `ESRCH`/`ENOENT`/`EBADF` gone, anything else
    /// (including a short reply) an error naming the call, the pid and errno.
    fn step(got: c_int, expected: c_int, pid: i32, call: &str) -> Result<Step, SnapshotError> {
        if got == expected {
            return Ok(Step::Filled);
        }
        let errno = last_errno();
        let what = || format!("{call} for pid {pid} returned {got}, expected {expected}");
        if got > 0 {
            return Err(SnapshotError::new(what()));
        }
        Ok(match classify(errno, what)? {
            Failure::Refused => Step::Refused,
            Failure::Gone => Step::Gone,
        })
    }

    pub(super) fn scan(
        deadline: Instant,
        sink: &mut dyn FnMut(Found),
    ) -> Result<ScanReport, SnapshotError> {
        check_deadline(deadline)?;
        let mut report = ScanReport::default();
        for pid in list_pids()? {
            check_deadline(deadline)?;
            let Some(inspected) = inspect(pid, deadline)? else {
                continue;
            };
            record(&mut report, sink, pid as u32, inspected, || owner_uid(pid));
        }
        Ok(report)
    }

    fn list_pids() -> Result<Vec<i32>, SnapshotError> {
        // SAFETY: a null buffer asks only for the size needed.
        let needed = unsafe { libc::proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return Err(SnapshotError::new(format!(
                "proc_listpids failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut capacity = needed as usize / size_of::<i32>() + 128;
        loop {
            let mut pids = vec![0i32; capacity];
            // SAFETY: the buffer holds `capacity` i32 and the size passed is
            // its size in bytes.
            let written = unsafe {
                libc::proc_listpids(
                    PROC_ALL_PIDS,
                    0,
                    pids.as_mut_ptr() as *mut c_void,
                    (capacity * size_of::<i32>()) as c_int,
                )
            };
            if written <= 0 {
                return Err(SnapshotError::new(format!(
                    "proc_listpids failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let count = written as usize / size_of::<i32>();
            if count < capacity {
                pids.truncate(count);
                pids.retain(|pid| *pid > 0);
                return Ok(pids);
            }
            capacity *= 2;
        }
    }

    fn process_name(pid: i32) -> String {
        let mut buf = [0u8; 256];
        // SAFETY: buffer and size match.
        let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
        if n > 0 {
            String::from_utf8_lossy(&buf[..n as usize]).into_owned()
        } else {
            "?".to_string()
        }
    }

    /// Owner of a process (`proc_bsdinfo`), asked only for refused processes.
    fn owner_uid(pid: i32) -> Option<u32> {
        // SAFETY: zeroed plain-old-data struct, written by the call.
        let mut info: libc::proc_bsdinfo = unsafe { zeroed() };
        let size = size_of::<libc::proc_bsdinfo>() as c_int;
        // SAFETY: buffer and size match.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                &mut info as *mut _ as *mut c_void,
                size,
            )
        };
        (got == size).then_some(info.pbi_uid)
    }

    /// `None`: the process is gone.
    fn inspect(pid: i32, deadline: Instant) -> Result<Option<Inspected>, SnapshotError> {
        let mut paths = PathSet::default();
        let mut refused = false;
        let name = process_name(pid);

        let mut buf = vec![0u8; 4 * MAXPATHLEN];
        clear_errno();
        // SAFETY: buffer and size match.
        let n =
            unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
        if n > 0 {
            paths.add(PathBuf::from(OsStr::from_bytes(&buf[..n as usize])));
        } else {
            match classify(last_errno(), || {
                format!("proc_pidpath for pid {pid} returned {n}")
            })? {
                Failure::Refused => refused = true,
                Failure::Gone => {}
            }
        }

        // SAFETY: zeroed plain-old-data struct, written by the call.
        let mut cwd: libc::proc_vnodepathinfo = unsafe { zeroed() };
        let size = size_of::<libc::proc_vnodepathinfo>() as c_int;
        clear_errno();
        // SAFETY: buffer and size match.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                &mut cwd as *mut _ as *mut c_void,
                size,
            )
        };
        match step(got, size, pid, "proc_pidinfo(PROC_PIDVNODEPATHINFO)")? {
            Step::Filled => {
                // SAFETY: the field is a MAXPATHLEN byte array inside `cwd`.
                let path =
                    unsafe { vnode_path(std::ptr::addr_of!(cwd.pvi_cdir.vip_path) as *const u8) };
                if let Some(path) = path {
                    paths.add(path);
                }
            }
            Step::Refused => refused = true,
            Step::Gone => return Ok(None),
        }

        refused |= add_open_files(pid, &mut paths)?;
        refused |= add_mapped_files(pid, &mut paths, deadline)?;
        Ok(Some(Inspected {
            name,
            paths: paths.into_vec(),
            refused,
        }))
    }

    /// Returns true when the descriptor list was refused.
    fn add_open_files(pid: i32, paths: &mut PathSet) -> Result<bool, SnapshotError> {
        clear_errno();
        // SAFETY: a null buffer asks only for the size needed.
        let needed =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if needed < 0 || (needed == 0 && last_errno() != Some(0)) {
            return match classify(last_errno(), || {
                format!("proc_pidinfo(PROC_PIDLISTFDS) for pid {pid} returned {needed}")
            })? {
                Failure::Refused => Ok(true),
                Failure::Gone => Ok(false),
            };
        }
        if needed == 0 {
            return Ok(false); // no descriptors
        }
        let slot = size_of::<libc::proc_fdinfo>();
        // Descriptors can be opened between the two calls: leave room.
        let capacity = needed as usize / slot + 32;
        // SAFETY: zeroed plain-old-data structs, written by the call.
        let mut fds: Vec<libc::proc_fdinfo> = (0..capacity).map(|_| unsafe { zeroed() }).collect();
        clear_errno();
        // SAFETY: buffer and size match.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr() as *mut c_void,
                (capacity * slot) as c_int,
            )
        };
        if written <= 0 {
            return match classify(last_errno(), || {
                format!("proc_pidinfo(PROC_PIDLISTFDS) for pid {pid} returned {written}")
            })? {
                Failure::Refused => Ok(true),
                Failure::Gone => Ok(false),
            };
        }
        fds.truncate(written as usize / slot);
        let mut refused = false;
        for fd in fds
            .iter()
            .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
        {
            // SAFETY: zeroed plain-old-data struct, written by the call.
            let mut info: FdWithPathInfo = unsafe { zeroed() };
            let size = size_of::<FdWithPathInfo>() as c_int;
            clear_errno();
            // SAFETY: buffer and size match.
            let got = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    fd.proc_fd,
                    PROC_PIDFDVNODEPATHINFO,
                    &mut info as *mut _ as *mut c_void,
                    size,
                )
            };
            match step(got, size, pid, "proc_pidfdinfo(PROC_PIDFDVNODEPATHINFO)")? {
                Step::Filled => {
                    // SAFETY: the field is a MAXPATHLEN byte array inside `info`.
                    let path =
                        unsafe { vnode_path(std::ptr::addr_of!(info.vnode.vip_path) as *const u8) };
                    if let Some(path) = path {
                        paths.add(path);
                    }
                }
                Step::Refused => refused = true,
                // A descriptor closed since the listing.
                Step::Gone => {}
            }
        }
        Ok(refused)
    }

    /// Walks the address space region by region and keeps the files behind
    /// them (executable image, shared libraries, mapped data). Returns true
    /// when a lookup was refused.
    fn add_mapped_files(
        pid: i32,
        paths: &mut PathSet,
        deadline: Instant,
    ) -> Result<bool, SnapshotError> {
        let size = size_of::<RegionWithPathInfo>() as c_int;
        let mut address: u64 = 0;
        let mut regions = 0u32;
        loop {
            regions += 1;
            if regions == 256 {
                regions = 0;
                check_deadline(deadline)?;
            }
            // SAFETY: zeroed plain-old-data struct, written by the call.
            let mut info: RegionWithPathInfo = unsafe { zeroed() };
            clear_errno();
            // SAFETY: buffer and size match.
            let got = unsafe {
                libc::proc_pidinfo(
                    pid,
                    PROC_PIDREGIONPATHINFO,
                    address,
                    &mut info as *mut _ as *mut c_void,
                    size,
                )
            };
            if got != size && got <= 0 && matches!(last_errno(), Some(END_OF_REGIONS) | Some(0)) {
                return Ok(false);
            }
            match step(got, size, pid, "proc_pidinfo(PROC_PIDREGIONPATHINFO)")? {
                Step::Filled => {}
                Step::Refused => return Ok(true),
                Step::Gone => return Ok(false),
            }
            // SAFETY: the field is a MAXPATHLEN byte array inside `info`.
            let path = unsafe { vnode_path(std::ptr::addr_of!(info.vnode.vip_path) as *const u8) };
            if let Some(path) = path {
                paths.add(path);
            }
            let next = info.region.address.saturating_add(info.region.size);
            if next <= address {
                return Ok(false);
            }
            address = next;
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The structs are declared by hand from `<sys/proc_info.h>`; a wrong
        /// size would make every call fail or read garbage.
        #[test]
        fn hand_declared_structs_have_the_kernel_sizes() {
            assert_eq!(size_of::<libc::vnode_info_path>(), 152 + 1024);
            assert_eq!(size_of::<RegionInfo>(), 96);
            assert_eq!(size_of::<RegionWithPathInfo>(), 96 + 1176);
            assert_eq!(size_of::<FileInfo>(), 24);
            assert_eq!(size_of::<FdWithPathInfo>(), 24 + 1176);
        }

        /// What the kernel answers when the region walk runs off the end.
        #[test]
        fn region_walk_ends_with_einval() {
            let size = size_of::<RegionWithPathInfo>() as c_int;
            // SAFETY: zeroed plain-old-data struct, written by the call.
            let mut info: RegionWithPathInfo = unsafe { zeroed() };
            clear_errno();
            // SAFETY: buffer and size match.
            let got = unsafe {
                libc::proc_pidinfo(
                    std::process::id() as i32,
                    PROC_PIDREGIONPATHINFO,
                    u64::MAX,
                    &mut info as *mut _ as *mut c_void,
                    size,
                )
            };
            assert!(got <= 0, "got {got}");
            assert_eq!(last_errno(), Some(END_OF_REGIONS));
        }

        #[test]
        fn data_volume_prefix_has_a_twin_only_when_it_is_the_same_directory() {
            assert_eq!(
                without_data_volume(Path::new("/System/Volumes/Data/Users/me")),
                Some(PathBuf::from("/Users/me"))
            );
            assert_eq!(without_data_volume(Path::new("/Users/me")), None);
            assert_eq!(without_data_volume(Path::new(DATA_VOLUME)), None);
            // /System/Volumes/Data/private/tmp is /private/tmp (firmlinked).
            assert_eq!(
                data_volume_twin(Path::new("/System/Volumes/Data/private/tmp")),
                Some(PathBuf::from("/private/tmp"))
            );
            // /System/Volumes/Data/System is not /System: different directory.
            assert_eq!(
                data_volume_twin(Path::new("/System/Volumes/Data/System")),
                None
            );
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod sys {
    use super::*;

    pub(super) fn scan(
        _deadline: Instant,
        _sink: &mut dyn FnMut(Found),
    ) -> Result<ScanReport, SnapshotError> {
        Err(SnapshotError::new(
            "in-use check is only implemented for Linux and macOS",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::thread::sleep;

    const WAIT: Duration = Duration::from_secs(15);
    const FRESH: Duration = Duration::from_secs(30);

    /// A child process that is always killed and reaped, even when the test
    /// panics.
    struct Running(Child);

    impl Running {
        fn pid(&self) -> u32 {
            self.0.id()
        }

        /// Ends the child and waits until it is gone.
        fn end(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.end();
        }
    }

    /// `spawn`, trying again while the file is "text busy": another test thread
    /// that forked while this one still had the freshly copied file open for
    /// writing holds a write handle until its own exec, and the kernel refuses to
    /// run the file meanwhile.
    fn spawn_retrying(command: &mut Command) -> std::io::Result<std::process::Child> {
        let mut tries = 0;
        loop {
            match command.spawn() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 100 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                other => return other,
            }
        }
    }

    fn quiet(mut command: Command) -> Command {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn sleep_in(dir: &Path) -> Running {
        let mut command = quiet(Command::new("sleep"));
        command.arg("120").current_dir(dir);
        Running(command.spawn().expect("spawn sleep"))
    }

    /// `sleep` with `file` held open on descriptor 3 (the shell execs into it,
    /// so the pid is the one we spawned).
    fn sleep_with_open(file: &Path) -> Running {
        let mut command = quiet(Command::new("sh"));
        command.args(["-c", r#"exec sleep 120 3< "$0""#]).arg(file);
        Running(command.spawn().expect("spawn sh"))
    }

    /// Runs a copy of an executable from inside `dir`. First a copy of
    /// /bin/sleep; if that does not run (macOS may refuse a copied system
    /// binary because of its signature) a copy of this very test binary,
    /// which the linker signed itself, re-run as a sleeping helper.
    fn executable_copy_in(dir: &Path) -> Running {
        let copy = dir.join("sleep-copy");
        if std::fs::copy("/bin/sleep", &copy).is_ok() {
            let mut command = quiet(Command::new(&copy));
            command.arg("120");
            if let Ok(child) = spawn_retrying(&mut command) {
                let mut running = Running(child);
                sleep(Duration::from_millis(300));
                if matches!(running.0.try_wait(), Ok(None)) {
                    return running;
                }
            }
        }
        test_binary_copy_in(dir)
    }

    fn test_binary_copy_in(dir: &Path) -> Running {
        let copy = dir.join("test-binary-copy");
        std::fs::copy(std::env::current_exe().unwrap(), &copy).expect("copy test binary");
        let mut command = quiet(Command::new(&copy));
        command
            .args(["--exact", "in_use::tests::sleeping_helper", "--nocapture"])
            .env("DISKY_IN_USE_HELPER", "1");
        Running(spawn_retrying(&mut command).expect("spawn copied test binary"))
    }

    /// Not a test: the body the copied test binary runs. Without the variable
    /// it does nothing.
    #[test]
    fn sleeping_helper() {
        if std::env::var_os("DISKY_IN_USE_HELPER").is_some() {
            sleep(Duration::from_secs(120));
        }
    }

    /// Polls the fresh check until `want` holds for `dir`, or fails.
    fn wait_for(dir: &Path, want: impl Fn(&Usage) -> bool) -> Usage {
        let started = Instant::now();
        loop {
            let usage = check_now(dir, FRESH);
            if want(&usage) {
                return usage;
            }
            assert!(
                started.elapsed() < WAIT,
                "{} never reached the expected state, last answer {usage:?}",
                dir.display()
            );
            sleep(Duration::from_millis(25));
        }
    }

    fn in_use_by(pid: u32) -> impl Fn(&Usage) -> bool {
        move |usage| matches!(usage, Usage::InUse(holders) if holders.iter().any(|h| h.pid == pid))
    }

    fn assert_held_then_free(dir: &Path, child: &mut Running) {
        let pid = child.pid();
        wait_for(dir, in_use_by(pid));
        let snapshot = ProcessSnapshot::take(FRESH).expect("snapshot");
        assert!(
            in_use_by(pid)(&snapshot.check(dir)),
            "snapshot disagrees with the fresh check"
        );
        child.end();
        assert_eq!(check_now(dir, FRESH), Usage::Free, "after the child ended");
        let snapshot = ProcessSnapshot::take(FRESH).expect("snapshot");
        assert_eq!(snapshot.check(dir), Usage::Free);
    }

    #[test]
    fn working_directory_inside_is_in_use() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        // cwd in a subfolder: the folder above it is in use.
        let mut child = sleep_in(&dir.join("sub"));
        assert_held_then_free(&dir, &mut child);
    }

    #[test]
    fn open_file_inside_is_in_use() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("held.txt");
        std::fs::write(&file, "x").unwrap();
        let mut child = sleep_with_open(&file);
        assert_held_then_free(&dir, &mut child);
    }

    #[test]
    fn executable_inside_is_in_use() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = executable_copy_in(&dir);
        assert_held_then_free(&dir, &mut child);
    }

    /// The fallback used when a copied system binary will not run.
    #[test]
    fn copied_test_binary_inside_is_in_use() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = test_binary_copy_in(&dir);
        assert_held_then_free(&dir, &mut child);
    }

    #[test]
    fn mapped_file_inside_is_in_use_without_an_open_descriptor() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("data.bin");
        std::fs::write(&file, vec![7u8; 16384]).unwrap();

        let handle = std::fs::File::open(&file).unwrap();
        use std::os::unix::io::AsRawFd;
        // SAFETY: maps a regular file read-only; unmapped below.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                16384,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                handle.as_raw_fd(),
                0,
            )
        };
        assert_ne!(address, libc::MAP_FAILED, "mmap failed");
        drop(handle); // nothing but the mapping holds the file now

        let me = std::process::id();
        wait_for(&dir, in_use_by(me));
        // SAFETY: undoes the mapping above.
        assert_eq!(unsafe { libc::munmap(address, 16384) }, 0);
        assert_eq!(check_now(&dir, FRESH), Usage::Free);
    }

    #[test]
    fn neighbour_with_a_similar_prefix_stays_free() {
        let tmp = tempfile::tempdir().unwrap();
        let b = tmp.path().join("b");
        let bc = tmp.path().join("bc");
        let b_other = tmp.path().join("b-other");
        for d in [&b, &bc, &b_other] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mut child = sleep_in(&bc);
        let pid = child.pid();
        wait_for(&bc, in_use_by(pid));
        let answers = check_paths(
            &[b.as_path(), bc.as_path(), b_other.as_path(), tmp.path()],
            FRESH,
        );
        assert_eq!(answers[0], Usage::Free, "/x/b is not /x/bc");
        assert!(in_use_by(pid)(&answers[1]));
        assert_eq!(answers[2], Usage::Free);
        assert!(in_use_by(pid)(&answers[3]), "the parent holds the child");
        child.end();
    }

    /// `/tmp` is a symlink to `/private/tmp` on macOS; both spellings must
    /// find the process.
    #[test]
    fn symlinked_spelling_of_the_path_is_found() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let mut child = sleep_in(tmp.path());
        let pid = child.pid();
        wait_for(tmp.path(), in_use_by(pid));
        let real = std::fs::canonicalize(tmp.path()).unwrap();
        assert!(in_use_by(pid)(&check_now(&real, FRESH)));
        let snapshot = ProcessSnapshot::take(FRESH).unwrap();
        assert!(in_use_by(pid)(&snapshot.check(tmp.path())));
        assert!(in_use_by(pid)(&snapshot.check(&real)));
        child.end();
    }

    #[test]
    fn snapshot_is_a_photograph_and_fresh_check_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let snapshot = ProcessSnapshot::take(FRESH).unwrap();
        let mut child = sleep_in(tmp.path());
        let pid = child.pid();
        wait_for(tmp.path(), in_use_by(pid));
        assert_eq!(snapshot.check(tmp.path()), Usage::Free);
        assert!(snapshot.age() > Duration::ZERO);
        child.end();
    }

    #[test]
    fn many_paths_share_one_snapshot_and_keep_their_order() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs: Vec<PathBuf> = (0..200)
            .map(|n| {
                let d = tmp.path().join(format!("d{n}"));
                std::fs::create_dir(&d).unwrap();
                d
            })
            .collect();
        let mut child = sleep_in(&dirs[137]);
        let pid = child.pid();
        wait_for(&dirs[137], in_use_by(pid));
        let snapshot = ProcessSnapshot::take(FRESH).unwrap();
        let answers = snapshot.check_many(&dirs);
        assert_eq!(answers.len(), 200);
        for (n, usage) in answers.iter().enumerate() {
            if n == 137 {
                assert!(in_use_by(pid)(usage));
            } else {
                assert_eq!(*usage, Usage::Free, "d{n}");
            }
        }
        child.end();
    }

    #[test]
    fn unresolvable_path_is_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("not-there");
        assert!(matches!(check_now(&missing, FRESH), Usage::Unknown(_)));
        let snapshot = ProcessSnapshot::take(FRESH).unwrap();
        assert!(matches!(snapshot.check(&missing), Usage::Unknown(_)));
    }

    #[test]
    fn a_probe_that_cannot_finish_is_unknown_for_every_path() {
        let tmp = tempfile::tempdir().unwrap();
        // No time at all: the read gives up before looking at anything.
        let error = ProcessSnapshot::take(Duration::ZERO).unwrap_err();
        assert!(error.reason.contains("timed out"), "{error}");
        let answers = check_paths(&[tmp.path(), tmp.path()], Duration::ZERO);
        assert_eq!(answers.len(), 2);
        for usage in answers {
            assert!(matches!(usage, Usage::Unknown(ref why) if why.contains("timed out")));
        }
        assert!(matches!(
            check_now(tmp.path(), Duration::ZERO),
            Usage::Unknown(_)
        ));
    }

    #[test]
    fn snapshot_sees_processes_and_reports_the_ones_it_could_not_read_apart() {
        let snapshot = ProcessSnapshot::take(FRESH).unwrap();
        assert!(snapshot.processes_seen > 0);
        assert!(snapshot.not_inspected.len() <= snapshot.processes_seen);
        // Whatever could not be read does not turn a free directory unknown.
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(snapshot.check(tmp.path()), Usage::Free);
    }

    #[test]
    fn snapshot_time_on_this_machine() {
        let started = Instant::now();
        let snapshot = ProcessSnapshot::take(FRESH).unwrap();
        let elapsed = started.elapsed();
        eprintln!(
            "snapshot of {} processes ({} not inspected) took {:?}",
            snapshot.processes_seen,
            snapshot.not_inspected.len(),
            elapsed
        );
        assert!(elapsed < DEFAULT_TIMEOUT);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn refused_processes_of_other_users_are_told_apart_from_own() {
        let me = unsafe { libc::geteuid() } as u32;
        let mut report = ScanReport::default();
        let mut sink = |_: Found| {};
        for (pid, owner) in [(1, Some(me)), (2, Some(me + 1)), (3, None)] {
            let inspected = Inspected {
                name: "p".into(),
                paths: vec![],
                refused: true,
            };
            record(&mut report, &mut sink, pid, inspected, || owner);
        }
        // A process that did not refuse is not asked for its owner.
        let fine = Inspected {
            name: "q".into(),
            paths: vec![],
            refused: false,
        };
        record(&mut report, &mut sink, 4, fine, || {
            panic!("owner asked for a process that refused nothing")
        });
        let own: Vec<(u32, Option<u32>, bool)> = report
            .not_inspected
            .iter()
            .map(|n| (n.holder.pid, n.uid, n.own))
            .collect();
        assert_eq!(
            own,
            vec![
                (1, Some(me), true),
                (2, Some(me + 1), false),
                (3, None, false)
            ]
        );
        assert_eq!(report.processes_seen, 4);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn errors_are_classified_the_same_way_everywhere() {
        let kind = |errno| classify(Some(errno), || "x".to_string());
        assert!(matches!(kind(libc::EPERM), Ok(Failure::Refused)));
        assert!(matches!(kind(libc::EACCES), Ok(Failure::Refused)));
        assert!(matches!(kind(libc::ESRCH), Ok(Failure::Gone)));
        assert!(matches!(kind(libc::ENOENT), Ok(Failure::Gone)));
        assert!(matches!(kind(libc::EBADF), Ok(Failure::Gone)));
        for other in [libc::EIO, libc::EMFILE, libc::EINVAL, libc::ENOMEM] {
            let error = kind(other).err().expect("must be an error");
            assert!(error.reason.contains(&format!("errno {other}")), "{error}");
        }
        assert!(classify(None, || "x".to_string()).is_err());
    }

    /// `/System/Volumes/Data/Users/...` is the same directory as `/Users/...`;
    /// a process in it must be found whichever way the candidate is spelled.
    #[cfg(target_os = "macos")]
    #[test]
    fn data_volume_spelling_of_the_path_is_found() {
        let home = std::env::var("HOME").expect("HOME");
        assert!(
            home.starts_with("/Users/"),
            "this test needs a home under /Users, got {home}"
        );
        let tmp = tempfile::tempdir_in(&home).unwrap();
        let mut child = sleep_in(tmp.path());
        let pid = child.pid();
        wait_for(tmp.path(), in_use_by(pid));
        let data = PathBuf::from(format!("/System/Volumes/Data{}", tmp.path().display()));
        assert!(data.is_dir(), "{} should exist", data.display());
        assert!(in_use_by(pid)(&check_now(&data, FRESH)));
        let snapshot = ProcessSnapshot::take(FRESH).unwrap();
        assert!(in_use_by(pid)(&snapshot.check(&data)));
        assert!(in_use_by(pid)(&snapshot.check(tmp.path())));
        child.end();
        assert_eq!(check_now(&data, FRESH), Usage::Free);
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;
        use std::os::unix::fs::symlink;

        /// A stand-in for /proc with one process.
        fn fake_proc(root: &Path, pid: u32) -> PathBuf {
            let p = root.join(pid.to_string());
            std::fs::create_dir_all(p.join("fd")).unwrap();
            std::fs::write(p.join("comm"), "fake\n").unwrap();
            symlink("/usr/bin/fake", p.join("exe")).unwrap();
            symlink("/", p.join("cwd")).unwrap();
            std::fs::write(p.join("maps"), "").unwrap();
            p
        }

        fn scan_fake(root: &Path) -> Result<(ScanReport, Vec<Found>), SnapshotError> {
            let mut found = Vec::new();
            let report = sys::scan_root(root, Instant::now() + FRESH, &mut |f| found.push(f))?;
            Ok((report, found))
        }

        #[test]
        fn fake_process_paths_are_collected() {
            let tmp = tempfile::tempdir().unwrap();
            let p = fake_proc(tmp.path(), 4242);
            symlink("/work/dir/held (deleted)", p.join("fd/3")).unwrap();
            symlink("socket:[99]", p.join("fd/4")).unwrap();
            std::fs::write(
                p.join("maps"),
                "7f00-7f10 r-xp 00000000 08:01 22   /work/lib/libz.so\n",
            )
            .unwrap();
            let (report, found) = scan_fake(tmp.path()).unwrap();
            assert_eq!(report.processes_seen, 1);
            assert!(report.not_inspected.is_empty());
            assert_eq!(found.len(), 1);
            assert_eq!(
                found[0].holder,
                Holder {
                    pid: 4242,
                    name: "fake".into()
                }
            );
            let got: BTreeSet<_> = found[0].paths.iter().cloned().collect();
            for want in [
                "/usr/bin/fake",
                "/",
                "/work/dir/held (deleted)",
                "/work/dir/held",
                "/work/lib/libz.so",
            ] {
                assert!(got.contains(Path::new(want)), "missing {want}: {got:?}");
            }
            assert!(!got.contains(Path::new("socket:[99]")));
        }

        #[test]
        fn missing_process_table_is_an_error_not_free() {
            let tmp = tempfile::tempdir().unwrap();
            let error = scan_fake(&tmp.path().join("no-proc")).err().unwrap();
            assert!(error.reason.contains("cannot list"), "{error}");
        }

        #[test]
        fn unexpected_read_error_makes_the_snapshot_fail() {
            let tmp = tempfile::tempdir().unwrap();
            let p = fake_proc(tmp.path(), 7);
            // fd is a plain file: reading it as a directory fails with ENOTDIR.
            std::fs::remove_dir(p.join("fd")).unwrap();
            std::fs::write(p.join("fd"), "").unwrap();
            let error = scan_fake(tmp.path()).err().unwrap();
            assert!(error.reason.contains("fd"), "{error}");
        }

        #[test]
        fn refused_process_is_flagged_not_fatal() {
            use std::os::unix::fs::PermissionsExt;
            let tmp = tempfile::tempdir().unwrap();
            let refused = fake_proc(tmp.path(), 1);
            fake_proc(tmp.path(), 2);
            std::fs::set_permissions(refused.join("fd"), std::fs::Permissions::from_mode(0o000))
                .unwrap();
            if std::fs::read_dir(refused.join("fd")).is_ok() {
                // Running as root: permissions do not stop us, so nothing is refused.
                eprintln!("root: chmod 000 does not refuse, nothing to assert");
                return;
            }
            let (report, found) = scan_fake(tmp.path()).unwrap();
            assert_eq!(report.processes_seen, 2);
            assert_eq!(
                report.not_inspected,
                vec![NotInspected {
                    holder: Holder {
                        pid: 1,
                        name: "fake".into()
                    },
                    // The fake folders belong to the user running the test.
                    uid: Some(unsafe { libc::geteuid() } as u32),
                    own: true,
                }]
            );
            assert_eq!(found.len(), 2, "both still contribute what they showed");
            std::fs::set_permissions(refused.join("fd"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }

        #[test]
        fn kernel_thread_without_exe_is_skipped_silently() {
            let tmp = tempfile::tempdir().unwrap();
            let p = fake_proc(tmp.path(), 2);
            std::fs::remove_file(p.join("exe")).unwrap();
            let (report, found) = scan_fake(tmp.path()).unwrap();
            assert_eq!(report.processes_seen, 0);
            assert!(report.not_inspected.is_empty());
            assert!(found.is_empty());
        }

        #[test]
        fn file_deleted_while_open_still_counts() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("deps");
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("gone.txt");
            std::fs::write(&file, "x").unwrap();
            let mut child = sleep_with_open(&file);
            let pid = child.pid();
            wait_for(&dir, in_use_by(pid));
            std::fs::remove_file(&file).unwrap();
            // The link now reads ".../gone.txt (deleted)".
            assert!(in_use_by(pid)(&check_now(&dir, FRESH)));
            child.end();
            assert_eq!(check_now(&dir, FRESH), Usage::Free);
        }
    }
}
