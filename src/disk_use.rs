//! What deleting folders gives back, measured on the disk (not read from a
//! snapshot): one function, [`measure`], used by `disky cleanup` for a snapshot
//! run (dry run and `--apply`) and for `--path`.
//!
//! A snapshot (and `st_size`) says what the files CLAIM. Deleting a folder
//! gives back less when
//! - a file is **sparse**: only the allocated blocks count (`st_blocks`, not
//!   `st_size`; a 5 GB sparse file that takes 4 KB counts 4 KB);
//! - a file has **hard links**: its data stays while any link stays. It counts
//!   once, and only when every link is inside what is removed;
//! - a file is an **APFS clone**: a clone and its source share their data, so
//!   deleting one frees about nothing and deleting all of them frees the data.
//!
//! # Two numbers, and why they do not add up
//!
//! For a folder, [`FolderUse::freed`] is what is freed **if only that folder
//! goes**. [`Measured::freed_together`] is what is freed **if all the folders
//! asked for go**. With hard links or clones across folders the first numbers
//! do not add up to the second: two folders that hold clones of one 1 GB file
//! free about 0 each and 1 GB together. A run that really removes the folders
//! one after the other sees this too: the first one frees ~0 and the second
//! frees the data, because the measurement before each removal reads the disk
//! as it is then (`cleanup --apply`).
//!
//! # Estimate, never a promise
//!
//! Prefer too low to too high; when a number cannot be measured it is
//! `None` (shown `unknown`, `null` in JSON), never 0. What is NOT seen:
//! - **Local APFS / Time Machine snapshots** hold the blocks of files that
//!   existed when they were taken. For one file `ATTR_CMNEXT_PRIVATESIZE`
//!   already leaves those blocks out ("not trapped inside a clone or
//!   snapshot"), but for a group of clones that are all removed together the
//!   data counts as freed whatever holds it.
//! - **A clone changed after cloning** keeps sharing the unchanged part with its
//!   source. If the source and its identical copies go and the changed clone
//!   stays, the data they share with it is counted as freed (too high). With
//!   the changed clone also removed the number is right; with only the changed
//!   clone removed it counts only what is exclusively its own (too low if the
//!   others go too, see the tests).
//! - **Compression** (APFS, HFS+) is read as the blocks the system reports.
//! - **Open files**: a file a process has open keeps its blocks after the
//!   removal. `cleanup` keeps such folders (`in_use`) before this matters.
//! - **Reflinks on Linux** (btrfs, xfs, zfs block cloning, bcachefs) are NOT
//!   detected: the blocks of such a file count as freed. The `FIEMAP` ioctl can
//!   flag shared extents (`FIEMAP_EXTENT_SHARED`) but not tell WHO shares them,
//!   and nothing here can run on those file systems, so it is left out rather
//!   than guessed.
//!
//! # APFS clones (macOS)
//!
//! `getattrlist(2)` with `FSOPT_ATTR_CMN_EXTENDED` (the extended common
//! attributes are asked in the `forkattr` field; xnu `bsd/sys/attr.h`,
//! `bsd/man/man2/getattrlist.2`):
//! - `ATTR_CMNEXT_PRIVATESIZE`: "the number of bytes that are not trapped
//!   inside a clone or snapshot, and which would be freed immediately if the
//!   file were deleted";
//! - `ATTR_CMNEXT_CLONEID`: "uniquely identifies the data stream associated
//!   with the file system object. Useful for finding which files are pure
//!   clones of each other (as they will have the same clone-id)";
//! - `ATTR_CMNEXT_CLONE_REFCNT`: the number of full clones. The man page says
//!   the files that share all blocks with this one; **measured on CI runners
//!   (macOS 15 arm64 and x86_64; the tests also pass on macOS 26 arm64) it
//!   counts the file itself**: a fresh file has 1, a file and one clone have
//!   2 each, a clone of a clone makes 3.
//!
//! What a macOS CI runner showed (8 MiB file `A`; see the tests in
//! `tests/clones.rs`, which run the same cases on every CI run):
//!
//! | case | `private` | clone id | refcnt |
//! |---|---|---|---|
//! | fresh `A` | 8 MiB | own | 1 |
//! | `B = cp -c A` (both) | 0 | same | 2 |
//! | `C = cp -c B` (all three) | 0 | same | 3 |
//! | `B` then changed (1 MiB of 8) | `B`: 1 MiB; `A`, `C`: 0 | `B`: new, refcnt 1; `A`, `C`: old, refcnt 2 | |
//! | a plain `cp` | 8 MiB | own | 1 |
//!
//! So: every file counts its private size when it goes. The files of one clone
//! id are removed together exactly when as many of them are removed as the
//! refcount says; only then is the shared data freed, once. Files that share
//! with another clone id (a changed clone) are seen only through their private
//! size: the shared part is never counted for them. The call does not follow
//! links (`FSOPT_NOFOLLOW`) and runs only for regular files.
//!
//! Other tools: `du` and `ncdu` add up `st_blocks` (clones counted in full);
//! GrandPerspective and DaisyDisk read file sizes. The attributes above are
//! the ones Apple's `getattrlist(2)` documents for this question.

use rayon::prelude::*;
use std::collections::HashMap;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// (device, inode).
type Id = (u64, u64);

/// What one folder measured. See the module docs for `allocated` and `freed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderUse {
    /// Files (not folders) under it, links not followed.
    pub files: u64,
    /// Disk blocks (`st_blocks * 512`) of everything under the folder, the
    /// folders themselves included. A file with several hard links counts only
    /// when every link is inside this folder. Clones count in full.
    pub allocated: u64,
    /// What is freed if only this folder is removed: `allocated`, less the
    /// blocks shared with a clone that stays. `None` when a clone attribute
    /// could not be read: never guessed.
    pub freed: Option<u64>,
}

/// A file that needs the whole set to be judged: hard-linked, or sharing its
/// data with a clone.
#[derive(Debug, Clone, Copy)]
struct Inode {
    links_seen: u64,
    nlink: u64,
    allocated: u64,
    private: u64,
    clone: Option<CloneGroup>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CloneGroup {
    id: u64,
    members: u64,
}

/// What one walk of one folder found.
#[derive(Default)]
struct Acc {
    files: u64,
    plain_allocated: u64,
    plain_freed: u64,
    inodes: HashMap<Id, Inode>,
    /// Other asked folders found inside this one.
    contains: Vec<usize>,
    /// A clone attribute could not be read for some file.
    clone_unknown: bool,
    error: Option<io::Error>,
}

impl Acc {
    fn merge(&mut self, other: Acc) {
        self.files += other.files;
        self.plain_allocated += other.plain_allocated;
        self.plain_freed += other.plain_freed;
        for (id, inode) in other.inodes {
            self.inodes
                .entry(id)
                .and_modify(|seen| seen.links_seen += inode.links_seen)
                .or_insert(inode);
        }
        self.contains.extend(other.contains);
        self.clone_unknown |= other.clone_unknown;
        if self.error.is_none() {
            self.error = other.error;
        }
    }
}

/// The result of [`measure`]: one walk per folder, answers for any subset.
pub struct Measured {
    walks: Vec<Result<Acc, (io::ErrorKind, String)>>,
    /// A folder named twice (two spellings of one real folder) is covered by
    /// the first.
    duplicate_of: Vec<Option<usize>>,
}

/// Measure `folders` on disk, links not followed. The folders are walked in
/// parallel and so are the folders inside them.
///
/// A folder that cannot be read all the way is an error for that folder (its
/// number would be a guess); the others are not affected.
pub fn measure(folders: &[&Path]) -> Measured {
    let mut ids: HashMap<Id, usize> = HashMap::new();
    let mut duplicate_of = vec![None; folders.len()];
    let mut roots: Vec<io::Result<std::fs::Metadata>> = Vec::new();
    for (i, folder) in folders.iter().enumerate() {
        let meta = std::fs::symlink_metadata(folder);
        if let Ok(meta) = &meta {
            if meta.is_dir() {
                match ids.entry((meta.dev(), meta.ino())) {
                    std::collections::hash_map::Entry::Occupied(first) => {
                        duplicate_of[i] = Some(*first.get());
                    }
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(i);
                    }
                }
            }
        }
        roots.push(meta);
    }
    let walks = roots
        .into_par_iter()
        .zip(folders.par_iter())
        .enumerate()
        .map(|(i, (meta, folder))| {
            walk_folder(i, folder, meta, &ids).map_err(|e| (e.kind(), e.to_string()))
        })
        .collect();
    Measured {
        walks,
        duplicate_of,
    }
}

/// [`measure`] for one folder: what is freed if it alone goes.
pub fn measure_folder(folder: &Path) -> io::Result<FolderUse> {
    measure(&[folder]).alone(0)
}

impl Measured {
    pub fn len(&self) -> usize {
        self.walks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.walks.is_empty()
    }

    /// Folder `i` measured on its own: what is freed if only it goes.
    pub fn alone(&self, i: usize) -> io::Result<FolderUse> {
        let acc = self.acc(i)?;
        let (allocated, freed) = tally(&[acc]);
        Ok(FolderUse {
            files: acc.files,
            allocated,
            freed: (!acc.clone_unknown).then_some(freed),
        })
    }

    /// What is freed if every folder in `which` (indexes into the folders given
    /// to [`measure`]) goes: a file with hard links counts when all its links
    /// are inside the set, clones when all of them are. `None` when any of the
    /// folders could not be measured in full.
    pub fn freed_together(&self, which: &[usize]) -> Option<u64> {
        let mut accs = Vec::new();
        for &i in which {
            let acc = self.acc(i).ok()?;
            if acc.clone_unknown {
                return None;
            }
            if !self.covered_by_another(i, which) {
                accs.push(acc);
            }
        }
        Some(tally(&accs).1)
    }

    fn acc(&self, i: usize) -> io::Result<&Acc> {
        match &self.walks[i] {
            Ok(acc) => Ok(acc),
            Err((kind, message)) => Err(io::Error::new(*kind, message.clone())),
        }
    }

    /// Folder `i` is inside another folder of `which` (or is the same one): that
    /// walk already saw its files, and counting them twice would count a hard
    /// link twice.
    fn covered_by_another(&self, i: usize, which: &[usize]) -> bool {
        which.iter().any(|&j| {
            j != i
                && (self.duplicate_of[i] == Some(j)
                    || self.walks[j]
                        .as_ref()
                        .is_ok_and(|walk| walk.contains.contains(&i)))
        })
    }
}

/// `(allocated, freed)` for the walks taken together.
fn tally(walks: &[&Acc]) -> (u64, u64) {
    let mut allocated = 0;
    let mut freed = 0;
    let mut merged: HashMap<Id, (u64, &Inode)> = HashMap::new();
    for walk in walks {
        allocated += walk.plain_allocated;
        freed += walk.plain_freed;
        for (id, inode) in &walk.inodes {
            merged
                .entry(*id)
                .and_modify(|seen| seen.0 += inode.links_seen)
                .or_insert((inode.links_seen, inode));
        }
    }
    // clone id (on a device) -> (files removed, files that share, smallest size)
    let mut groups: HashMap<(u64, u64), (u64, u64, u64)> = HashMap::new();
    for (id, (links_seen, inode)) in merged {
        if links_seen < inode.nlink {
            continue; // a link stays: the data stays
        }
        allocated += inode.allocated;
        freed += inode.private;
        if let Some(clone) = inode.clone {
            let group =
                groups
                    .entry((id.0, clone.id))
                    .or_insert((0, clone.members, inode.allocated));
            group.0 += 1;
            group.2 = group.2.min(inode.allocated);
        }
    }
    for (removed, members, size) in groups.into_values() {
        if removed == members {
            freed += size; // the last of the clones goes: the data goes
        }
    }
    (allocated, freed)
}

struct Walk<'a> {
    me: usize,
    ids: &'a HashMap<Id, usize>,
    acc: Mutex<Acc>,
}

fn walk_folder(
    me: usize,
    folder: &Path,
    meta: io::Result<std::fs::Metadata>,
    ids: &HashMap<Id, usize>,
) -> io::Result<Acc> {
    let meta = meta?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not a folder (a link is not followed)",
                folder.display()
            ),
        ));
    }
    let walk = Walk {
        me,
        ids,
        acc: Mutex::new(Acc::default()),
    };
    {
        let mut acc = walk.acc.lock().expect("no panic holds the lock");
        let blocks = meta.blocks() * 512;
        acc.plain_allocated += blocks;
        acc.plain_freed += blocks;
    }
    rayon::scope(|scope| visit(scope, folder.to_path_buf(), &walk));
    let acc = walk.acc.into_inner().expect("no panic holds the lock");
    match acc.error {
        Some(e) => Err(e),
        None => Ok(acc),
    }
}

fn visit<'scope>(scope: &rayon::Scope<'scope>, dir: PathBuf, walk: &'scope Walk<'scope>) {
    let mut local = Acc::default();
    let mut subfolders = Vec::new();
    match std::fs::read_dir(&dir) {
        Err(e) => local.error = Some(e),
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        local.error.get_or_insert(e);
                        continue;
                    }
                };
                // Does not follow a link: a link is measured as a link.
                let meta = match entry.metadata() {
                    Ok(meta) => meta,
                    // Gone since the listing: it is not there to be freed.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        local.error.get_or_insert(e);
                        continue;
                    }
                };
                let blocks = meta.blocks() * 512;
                if meta.is_dir() {
                    local.plain_allocated += blocks;
                    local.plain_freed += blocks;
                    if let Some(&other) = walk.ids.get(&(meta.dev(), meta.ino())) {
                        if other != walk.me {
                            local.contains.push(other);
                        }
                    }
                    subfolders.push(entry.path());
                } else {
                    local.files += 1;
                    count_file(&mut local, &entry.path(), &meta);
                }
            }
        }
    }
    walk.acc
        .lock()
        .expect("no panic holds the lock")
        .merge(local);
    for sub in subfolders {
        scope.spawn(move |scope| visit(scope, sub, walk));
    }
}

/// One file that is not a folder: plain, or one that needs the whole set.
fn count_file(acc: &mut Acc, path: &Path, meta: &std::fs::Metadata) {
    let allocated = meta.blocks() * 512;
    // Only a regular file with data can share it. A link, a device, an empty
    // or an all-hole file has nothing to share.
    let attributes = if meta.is_file() && allocated > 0 {
        match clone_attributes(path) {
            Ok(attributes) => attributes,
            Err(_) => {
                acc.clone_unknown = true;
                None
            }
        }
    } else {
        None
    };
    // Never more than the blocks the file takes.
    let private = attributes.map_or(allocated, |a| a.private.min(allocated));
    let clone = attributes.filter(|a| a.members > 1).map(|a| CloneGroup {
        id: a.clone_id,
        members: a.members,
    });
    if (meta.nlink() <= 1 || !meta.is_file()) && clone.is_none() {
        acc.plain_allocated += allocated;
        acc.plain_freed += private;
        return;
    }
    acc.inodes
        .entry((meta.dev(), meta.ino()))
        .and_modify(|seen| seen.links_seen += 1)
        .or_insert(Inode {
            links_seen: 1,
            nlink: if meta.is_file() { meta.nlink() } else { 1 },
            allocated,
            private,
            clone,
        });
}

/// What `getattrlist` says about the data of a file on APFS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct CloneAttributes {
    /// Bytes no clone or snapshot holds: freed at once if the file goes.
    private: u64,
    clone_id: u64,
    /// Files with this clone id, itself included.
    members: u64,
}

// Not in the `libc` crate (0.2.186); value from xnu `bsd/sys/attr.h`.
#[cfg(target_os = "macos")]
const ATTR_CMNEXT_CLONE_REFCNT: u32 = 0x0000_1000;

/// `Ok(None)`: this file system does not say (not APFS, or not macOS).
/// `Err`: it should say and the call failed: the number is unknown.
#[cfg(not(target_os = "macos"))]
fn clone_attributes(_path: &Path) -> io::Result<Option<CloneAttributes>> {
    Ok(None)
}

#[cfg(target_os = "macos")]
fn clone_attributes(path: &Path) -> io::Result<Option<CloneAttributes>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path has a NUL byte"))?;
    // PRIVATESIZE, CLONEID and the flags are asked with the refcount, the
    // combination the CI probe ran; ATTR_CMN_RETURNED_ATTRS says which came back.
    let mut wanted = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: libc::ATTR_CMNEXT_PRIVATESIZE
            | libc::ATTR_CMNEXT_CLONEID
            | libc::ATTR_CMNEXT_EXT_FLAGS
            | ATTR_CMNEXT_CLONE_REFCNT,
    };
    #[repr(C, align(8))]
    struct Buffer([u8; 128]);
    let mut buffer = Buffer([0; 128]);
    // SAFETY: `path` is a NUL-terminated string that outlives the call;
    // `wanted` and `buffer` are valid for the sizes given. FSOPT_NOFOLLOW: a
    // link is not followed.
    let status = unsafe {
        libc::getattrlist(
            path.as_ptr(),
            &mut wanted as *mut libc::attrlist as *mut libc::c_void,
            buffer.0.as_mut_ptr() as *mut libc::c_void,
            buffer.0.len(),
            libc::FSOPT_NOFOLLOW | libc::FSOPT_ATTR_CMN_EXTENDED,
        )
    };
    if status != 0 {
        let error = io::Error::last_os_error();
        // A volume that has no such attributes (HFS+, exFAT, a network share)
        // cannot hold clones: its blocks are the answer.
        return match error.raw_os_error() {
            Some(libc::ENOTSUP) | Some(libc::EINVAL) | Some(libc::ENOSYS) => Ok(None),
            _ => Err(error),
        };
    }
    Ok(parse_clone_attributes(&buffer.0))
}

/// The buffer `getattrlist` fills for `ATTR_CMN_RETURNED_ATTRS` in `commonattr`
/// and the four extended attributes in `forkattr`:
///
/// `u32` length; `attribute_set_t` (five `u32`: common, volume, directory, file,
/// fork) of what came back; then, in the order of their bits, `PRIVATESIZE`
/// (`u64`, `0x8`), `CLONEID` (`u64`, `0x100`), `EXT_FLAGS` (`u64`, `0x200`),
/// `CLONE_REFCNT` (`u32`, `0x1000`). `None` unless the private size, the clone
/// id and the refcount all came back (the volume does not track clones).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_clone_attributes(buffer: &[u8]) -> Option<CloneAttributes> {
    const PRIVATESIZE: u32 = 0x0000_0008;
    const CLONEID: u32 = 0x0000_0100;
    const EXT_FLAGS: u32 = 0x0000_0200;
    const CLONE_REFCNT: u32 = 0x0000_1000;
    let word = |at: usize| -> Option<u32> {
        Some(u32::from_ne_bytes(buffer.get(at..at + 4)?.try_into().ok()?))
    };
    let wide = |at: usize| -> Option<u64> {
        Some(u64::from_ne_bytes(buffer.get(at..at + 8)?.try_into().ok()?))
    };
    let length = word(0)? as usize;
    if length > buffer.len() {
        return None;
    }
    let returned_fork = word(4 + 4 * 4)?;
    let mut at = 4 + 5 * 4;
    let mut private = None;
    let mut clone_id = None;
    let mut refcnt = None;
    if returned_fork & PRIVATESIZE != 0 {
        private = Some(wide(at)?);
        at += 8;
    }
    if returned_fork & CLONEID != 0 {
        clone_id = Some(wide(at)?);
        at += 8;
    }
    if returned_fork & EXT_FLAGS != 0 {
        at += 8;
    }
    if returned_fork & CLONE_REFCNT != 0 {
        refcnt = Some(u64::from(word(at)?));
        at += 4;
    }
    if at > length {
        return None;
    }
    Some(CloneAttributes {
        private: private?,
        clone_id: clone_id?,
        members: refcnt?,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn write(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![7u8; bytes]).unwrap();
    }

    const MIB: u64 = 1 << 20;

    #[test]
    fn an_empty_folder_is_measured_as_zero_files() {
        let t = tmp();
        let empty = t.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let used = measure_folder(&empty).unwrap();
        assert_eq!(used.files, 0);
        assert!(used.freed.is_some());
        assert_eq!(measure(&[&empty]).freed_together(&[0]), used.freed);
    }

    #[test]
    fn a_sparse_file_counts_the_blocks_it_takes_not_the_size_it_claims() {
        use std::io::{Seek, SeekFrom, Write};
        let t = tmp();
        let folder = t.path().join("sparse");
        std::fs::create_dir(&folder).unwrap();
        let mut f = std::fs::File::create(folder.join("big")).unwrap();
        f.seek(SeekFrom::Start(5 << 30)).unwrap();
        f.write_all(b"x").unwrap();
        drop(f);
        let claimed = std::fs::metadata(folder.join("big")).unwrap().len();
        assert!(claimed > 5 << 30);
        let used = measure_folder(&folder).unwrap();
        // A file system without holes (some CI volumes) is the only way to
        // fail here, and then the claim would be true.
        assert!(used.freed.unwrap() < MIB, "{used:?}");
        assert!(used.allocated < MIB, "{used:?}");
    }

    #[test]
    fn a_hard_link_inside_one_folder_counts_once() {
        let t = tmp();
        let inside = t.path().join("inside");
        write(&inside.join("a"), MIB as usize);
        std::fs::hard_link(inside.join("a"), inside.join("b")).unwrap();
        let used = measure_folder(&inside).unwrap();
        assert_eq!(used.files, 2);
        assert!(
            used.freed.unwrap() >= MIB && used.freed.unwrap() < 2 * MIB,
            "{used:?}"
        );
        assert_eq!(used.freed, Some(used.allocated));
    }

    #[test]
    fn a_hard_link_to_a_file_outside_frees_nothing_alone() {
        let t = tmp();
        let shared = t.path().join("shared");
        write(&shared.join("c"), MIB as usize);
        std::fs::hard_link(shared.join("c"), t.path().join("outside")).unwrap();
        let used = measure_folder(&shared).unwrap();
        assert!(used.freed.unwrap() < MIB, "its data stays: {used:?}");
        assert!(used.allocated < MIB);
    }

    #[test]
    fn a_hard_link_across_two_candidates_counts_only_when_both_go() {
        let t = tmp();
        let one = t.path().join("one");
        let two = t.path().join("two");
        write(&one.join("a"), MIB as usize);
        std::fs::create_dir_all(&two).unwrap();
        std::fs::hard_link(one.join("a"), two.join("b")).unwrap();
        let measured = measure(&[&one, &two]);
        for i in [0, 1] {
            let alone = measured.alone(i).unwrap();
            assert!(alone.freed.unwrap() < MIB, "alone frees nothing: {alone:?}");
        }
        let all = measured.freed_together(&[0, 1]).unwrap();
        assert!(all >= MIB, "together the data goes: {all}");
        assert!(measured.freed_together(&[0]).unwrap() < MIB);
    }

    #[test]
    fn a_folder_inside_another_is_not_counted_twice() {
        let t = tmp();
        let outer = t.path().join("outer");
        let inner = outer.join("inner");
        write(&inner.join("a"), MIB as usize);
        std::fs::hard_link(inner.join("a"), inner.join("b")).unwrap();
        let measured = measure(&[&outer, &inner]);
        let together = measured.freed_together(&[0, 1]).unwrap();
        assert_eq!(Some(together), measured.alone(0).unwrap().freed);
        // The same folder under two spellings.
        let again = t.path().join("outer/../outer");
        let measured = measure(&[&outer, &again]);
        assert_eq!(
            measured.freed_together(&[0, 1]),
            measured.alone(0).unwrap().freed
        );
    }

    #[test]
    fn a_link_is_measured_as_a_link_and_not_followed() {
        let t = tmp();
        let big = t.path().join("elsewhere");
        write(&big.join("huge"), 4 * MIB as usize);
        let folder = t.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        symlink(&big, folder.join("to-dir")).unwrap();
        symlink(big.join("huge"), folder.join("to-file")).unwrap();
        let used = measure_folder(&folder).unwrap();
        assert_eq!(used.files, 2);
        assert!(used.allocated < MIB, "{used:?}");
        // A candidate that is itself a link is refused, not followed.
        let link = t.path().join("link");
        symlink(&big, &link).unwrap();
        assert!(measure_folder(&link).is_err());
    }

    #[test]
    fn an_unreadable_folder_is_unknown_for_it_alone() {
        if unsafe { libc::geteuid() } == 0 {
            return; // root reads anything
        }
        let t = tmp();
        let locked = t.path().join("locked");
        write(&locked.join("sub/a"), 1000);
        let fine = t.path().join("fine");
        write(&fine.join("a"), 1000);
        std::fs::set_permissions(locked.join("sub"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let measured = measure(&[&locked, &fine]);
        std::fs::set_permissions(locked.join("sub"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        assert!(measured.alone(0).is_err());
        assert!(measured.alone(1).unwrap().freed.is_some());
        assert_eq!(
            measured.freed_together(&[0, 1]),
            None,
            "a hole is not a sum"
        );
        assert!(measured.freed_together(&[1]).is_some());
    }

    #[test]
    fn a_missing_folder_is_an_error_not_zero() {
        let t = tmp();
        assert!(measure_folder(&t.path().join("nope")).is_err());
    }

    /// The buffer of the macOS call, built by hand: the parser is the same on
    /// every system, and the real call is tested on macOS in `tests/clones.rs`.
    fn buffer(fork: u32, values: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 4];
        for word in [0x8000_0000u32, 0, 0, 0, fork] {
            b.extend(word.to_ne_bytes());
        }
        b.extend(values);
        let length = b.len() as u32;
        b[..4].copy_from_slice(&length.to_ne_bytes());
        b
    }

    #[test]
    fn the_clone_attributes_buffer_is_read_in_the_order_of_the_bits() {
        let mut values = Vec::new();
        values.extend(8_388_608u64.to_ne_bytes()); // private size
        values.extend(3_094_740u64.to_ne_bytes()); // clone id
        values.extend(0x43u64.to_ne_bytes()); // flags
        values.extend(2u32.to_ne_bytes()); // refcount
        let b = buffer(0x1308, &values);
        assert_eq!(b.len(), 52, "the length the macOS probe printed");
        assert_eq!(
            parse_clone_attributes(&b),
            Some(CloneAttributes {
                private: 8_388_608,
                clone_id: 3_094_740,
                members: 2
            })
        );
        // Something missing, or a buffer shorter than it says: no answer.
        assert_eq!(parse_clone_attributes(&buffer(0x0008, &values[..8])), None);
        assert_eq!(parse_clone_attributes(&b[..40]), None);
        assert_eq!(parse_clone_attributes(&[]), None);
    }
}
