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
//! What a macOS CI runner showed (8 MiB file `A`; the tests of this module and
//! of `tests/freed_space.rs` run the same cases on every CI run):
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
//! ## Which macOS knows what
//!
//! From the public xnu sources (`bsd/sys/attr.h`, one tag per release):
//!
//! | attribute | in `attr.h` of | not yet in | macOS |
//! |---|---|---|---|
//! | `ATTR_CMNEXT_PRIVATESIZE` | `xnu-3789.70.16` (the oldest checked) | | 10.12 |
//! | `ATTR_CMNEXT_CLONEID` | `xnu-6153.101.6` | `xnu-6153.11.26` | 10.15 |
//! | `ATTR_CMNEXT_CLONE_REFCNT` | `xnu-10002.1.13` | `xnu-8792.41.9`, `xnu-8792.61.2`, `xnu-8792.81.2`, `xnu-8796.101.5`, `xnu-8796.121.2`, `xnu-8796.141.3` (macOS 13) | **14** |
//!
//! (Darwin 22 / macOS 13 is `xnu-8792` and `xnu-8796`, Darwin 23 / macOS 14 is
//! `xnu-10002`; the man page `getattrlist.2` documents the refcount from
//! `xnu-10002.1.13` too, not in `xnu-8796.141.3`.)
//!
//! So on macOS 12 and 13 (the README supports 12+) the refcount does not exist
//! and `ATTR_CMNEXT_VALIDMASK` does not include its bit: an unknown bit makes
//! `getattrlist` answer `EINVAL` to the WHOLE request. A request that fails
//! that way is asked again with less (`Level`: full, without the refcount,
//! private size only), once per device and per [`measure`] call, so 100 000
//! files do not make two calls each. What each level can say:
//!
//! - **Full** (macOS 14+): everything above.
//! - **Without the refcount** (macOS 12, 13), or **private size only**: the
//!   private size is always used when it came back. It is exact for "only this
//!   file goes" (`FolderUse::freed`). Who else shares the rest is not known, so
//!   the shared part of a group of clones is NEVER added, and a set that holds a
//!   file with a private size below its blocks has no total
//!   ([`Measured::freed_together`] is `None`; [`Measured::freed_at_least`] is
//!   the sure part). A folder alone that holds all the copies of a clone (none
//!   outside) is therefore a floor too: the data it would free shows as 0.
//! - **Nothing came back**: on a volume whose file system name (`statfs`
//!   `f_fstypename`) is not `apfs` (HFS+, exFAT, a share) there are no clones
//!   and every block counts. On APFS, or when the name cannot be read, it is
//!   unknown (`None`), never the blocks. The decision is `decide`; it depends
//!   on the volume, never on an error code.
//!
//! Not looked at: whether it is a clone of a file on another device (cannot be:
//! clones live on one volume). Other tools: `du` and `ncdu` add up `st_blocks`,
//! which counts a clone in full.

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
    /// Shares data with files that cannot be counted (no refcount).
    shares_unknown: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CloneGroup {
    id: u64,
    members: u64,
}

/// What one walk of one folder found.
#[derive(Debug, Default)]
struct Acc {
    files: u64,
    plain_allocated: u64,
    plain_freed: u64,
    /// A plain file shares data with files that cannot be counted.
    plain_shares_unknown: bool,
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
        self.plain_shares_unknown |= other.plain_shares_unknown;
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
#[derive(Debug)]
pub struct Measured {
    walks: Vec<Result<Acc, (io::ErrorKind, String)>>,
    /// A folder named twice (two spellings of one real folder) is covered by
    /// the first.
    duplicate_of: Vec<Option<usize>>,
    /// The other way round: folder -> the later folders that are the same one.
    duplicates_of: HashMap<usize, Vec<usize>>,
}

/// Measure `folders` on disk, links not followed. The folders are walked in
/// parallel and so are the folders inside them.
///
/// A folder that cannot be read all the way is an error for that folder (its
/// number would be a guess); the others are not affected.
pub fn measure(folders: &[&Path]) -> Measured {
    measure_at(folders, Level::Full)
}

/// [`measure`] asking the system for no more than `ceiling`: the tests use it
/// to run, against real clones, what a macOS without the refcount would do.
fn measure_at(folders: &[&Path], ceiling: Level) -> Measured {
    let probe = CloneProbe::new(ceiling);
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
            walk_folder(i, folder, meta, &ids, &probe).map_err(|e| (e.kind(), e.to_string()))
        })
        .collect();
    Measured::new(walks, duplicate_of)
}

/// [`measure`] for one folder: what is freed if it alone goes.
pub fn measure_folder(folder: &Path) -> io::Result<FolderUse> {
    measure(&[folder]).alone(0)
}

impl Measured {
    fn new(
        walks: Vec<Result<Acc, (io::ErrorKind, String)>>,
        duplicate_of: Vec<Option<usize>>,
    ) -> Measured {
        let mut duplicates_of: HashMap<usize, Vec<usize>> = HashMap::new();
        for (i, first) in duplicate_of.iter().enumerate() {
            if let Some(first) = first {
                duplicates_of.entry(*first).or_default().push(i);
            }
        }
        Measured {
            walks,
            duplicate_of,
            duplicates_of,
        }
    }

    /// A measurement of no folders.
    pub fn empty() -> Measured {
        Measured::new(Vec::new(), Vec::new())
    }

    pub fn len(&self) -> usize {
        self.walks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.walks.is_empty()
    }

    /// Folder `i` measured on its own: what is freed if only it goes.
    pub fn alone(&self, i: usize) -> io::Result<FolderUse> {
        let acc = self.acc(i)?;
        let counted = tally(&[acc]);
        Ok(FolderUse {
            files: acc.files,
            allocated: counted.allocated,
            freed: (!acc.clone_unknown).then_some(counted.freed),
        })
    }

    /// What is freed if every folder in `which` (indexes into the folders given
    /// to [`measure`]) goes: a file with hard links counts when all its links
    /// are inside the set, clones when all of them are. `None` when any of the
    /// folders could not be measured in full, and when a file shares data with
    /// copies that could not be counted (a macOS before 14 gives no refcount):
    /// then only [`Measured::freed_at_least`] is known.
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
        let counted = tally(&accs);
        (!counted.freed_is_a_floor).then_some(counted.freed)
    }

    /// What is surely freed if every folder in `which` goes: the same count as
    /// [`Measured::freed_together`] over the folders that could be measured in
    /// full, never more than the truth (shared data only counts when every
    /// copy is known to go).
    pub fn freed_at_least(&self, which: &[usize]) -> u64 {
        let accs: Vec<&Acc> = which
            .iter()
            .filter(|&&i| !self.covered_by_another(i, which))
            .filter_map(|&i| self.acc(i).ok())
            .filter(|acc| !acc.clone_unknown)
            .collect();
        tally(&accs).freed
    }

    /// Split `which` into groups of folders that share data: a hard-linked
    /// file seen in two of them, files of one clone id in two of them, or one
    /// folder inside another (or the same folder named twice). What a group
    /// frees together is NOT the sum of what its folders free alone; what two
    /// different groups free IS the sum of the groups, because nothing is
    /// shared between them. A folder that could not be measured is a group of
    /// its own. Groups come in the order of their first folder in `which`, and
    /// so do the folders inside a group.
    pub fn sharing_groups(&self, which: &[usize]) -> Vec<Vec<usize>> {
        fn root(parent: &mut HashMap<usize, usize>, i: usize) -> usize {
            let mut at = i;
            while parent[&at] != at {
                let up = parent[&parent[&at]];
                parent.insert(at, up);
                at = up;
            }
            at
        }
        fn join(parent: &mut HashMap<usize, usize>, a: usize, b: usize) {
            let (a, b) = (root(parent, a), root(parent, b));
            if a != b {
                parent.insert(a.max(b), a.min(b));
            }
        }
        let mut parent: HashMap<usize, usize> = which.iter().map(|&i| (i, i)).collect();
        let mut by_inode: HashMap<Id, usize> = HashMap::new();
        let mut by_clone: HashMap<(u64, u64), usize> = HashMap::new();
        for &i in which {
            if let Some(first) = self.duplicate_of[i] {
                if parent.contains_key(&first) {
                    join(&mut parent, i, first);
                }
            }
            let Ok(acc) = &self.walks[i] else { continue };
            for inside in &acc.contains {
                if parent.contains_key(inside) {
                    join(&mut parent, i, *inside);
                }
            }
            for (id, inode) in &acc.inodes {
                if let Some(&other) = by_inode.get(id) {
                    join(&mut parent, i, other);
                }
                by_inode.insert(*id, i);
                if let Some(clone) = inode.clone {
                    let key = (id.0, clone.id);
                    if let Some(&other) = by_clone.get(&key) {
                        join(&mut parent, i, other);
                    }
                    by_clone.insert(key, i);
                }
            }
        }
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut place: HashMap<usize, usize> = HashMap::new();
        for &i in which {
            let r = root(&mut parent, i);
            let at = *place.entry(r).or_insert_with(|| {
                groups.push(Vec::new());
                groups.len() - 1
            });
            groups[at].push(i);
        }
        groups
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

/// Folders added to a set and taken out of it one at a time, with what the set
/// frees together kept up to date: the same number as
/// [`Measured::freed_at_least`] over the folders in it, but each change costs
/// the files of that one folder instead of a new count of the whole set. A
/// choice that adds and takes out thousands of folders that share files (many
/// virtual environments hard-linked to one cache) needs this: a new count per
/// step is quadratic.
///
/// A folder that could not be measured in full counts nothing, as in
/// [`Measured::freed_at_least`].
pub struct Removal<'a> {
    measured: &'a Measured,
    members: std::collections::HashSet<usize>,
    /// How many members cover a folder (it is inside them, or the same one):
    /// a covered folder adds nothing, its files are counted by the cover.
    covered: HashMap<usize, u32>,
    /// Files with several links or clones, over the folders that count:
    /// links seen so far, and the file.
    inodes: HashMap<Id, (u64, Inode)>,
    groups: HashMap<(u64, u64), CloneTally>,
    freed: u64,
}

/// The files of one clone id that are fully removed.
#[derive(Debug)]
struct CloneTally {
    members: u64,
    removed: u64,
    /// Size of each removed file, counted.
    sizes: std::collections::BTreeMap<u64, u64>,
}

impl CloneTally {
    /// The data is freed once, when the last of the clones goes.
    fn bonus(&self) -> u64 {
        if self.removed > 0 && self.removed == self.members {
            self.sizes.keys().next().copied().unwrap_or(0)
        } else {
            0
        }
    }
}

impl Measured {
    /// An empty set of folders to add to and take out of; see [`Removal`].
    pub fn removal(&self) -> Removal<'_> {
        Removal {
            measured: self,
            members: std::collections::HashSet::new(),
            covered: HashMap::new(),
            inodes: HashMap::new(),
            groups: HashMap::new(),
            freed: 0,
        }
    }
}

impl Removal<'_> {
    /// What the folders in the set free if all of them go.
    pub fn freed(&self) -> u64 {
        self.freed
    }

    /// Put folder `i` (an index into the folders given to [`measure`]) in the set.
    pub fn add(&mut self, i: usize) {
        if !self.members.insert(i) {
            return;
        }
        for j in self.covers(i) {
            let count = self.covered.entry(j).or_default();
            *count += 1;
            if *count == 1 && self.members.contains(&j) {
                self.count_walk(j, false);
            }
        }
        if !self.is_covered(i) {
            self.count_walk(i, true);
        }
    }

    /// Take folder `i` out of the set.
    pub fn remove(&mut self, i: usize) {
        if !self.members.remove(&i) {
            return;
        }
        if !self.is_covered(i) {
            self.count_walk(i, false);
        }
        for j in self.covers(i) {
            let count = self.covered.entry(j).or_default();
            *count -= 1;
            if *count == 0 && self.members.contains(&j) {
                self.count_walk(j, true);
            }
        }
    }

    fn is_covered(&self, i: usize) -> bool {
        self.covered.get(&i).is_some_and(|n| *n > 0)
    }

    /// The other asked folders that folder `i` covers.
    fn covers(&self, i: usize) -> Vec<usize> {
        let mut out: Vec<usize> = self
            .measured
            .duplicates_of
            .get(&i)
            .cloned()
            .unwrap_or_default();
        if let Ok(acc) = &self.measured.walks[i] {
            out.extend(acc.contains.iter().copied().filter(|j| *j != i));
        }
        out
    }

    /// Count (or stop counting) what the walk of folder `i` saw.
    fn count_walk(&mut self, i: usize, add: bool) {
        let Ok(acc) = &self.measured.walks[i] else {
            return;
        };
        if acc.clone_unknown {
            return;
        }
        if add {
            self.freed += acc.plain_freed;
        } else {
            self.freed -= acc.plain_freed;
        }
        for (id, inode) in &acc.inodes {
            let entry = self.inodes.entry(*id).or_insert((0, *inode));
            let was_whole = entry.0 >= inode.nlink;
            if add {
                entry.0 += inode.links_seen;
            } else {
                entry.0 -= inode.links_seen;
            }
            let is_whole = entry.0 >= inode.nlink;
            if was_whole != is_whole {
                self.count_file(*id, *inode, is_whole);
            }
        }
    }

    /// A file whose links are now all inside the set (or no longer are).
    fn count_file(&mut self, id: Id, inode: Inode, whole: bool) {
        if whole {
            self.freed += inode.private;
        } else {
            self.freed -= inode.private;
        }
        let Some(clone) = inode.clone else { return };
        let group = self
            .groups
            .entry((id.0, clone.id))
            .or_insert_with(|| CloneTally {
                members: clone.members,
                removed: 0,
                sizes: Default::default(),
            });
        let before = group.bonus();
        if whole {
            group.removed += 1;
            *group.sizes.entry(inode.allocated).or_default() += 1;
        } else {
            group.removed -= 1;
            if let Some(n) = group.sizes.get_mut(&inode.allocated) {
                *n -= 1;
                if *n == 0 {
                    group.sizes.remove(&inode.allocated);
                }
            }
        }
        self.freed = self.freed - before + group.bonus();
    }
}

/// What the walks taken together add up to.
struct Tally {
    allocated: u64,
    freed: u64,
    /// Some file counted shares data with files nobody could count, so `freed`
    /// is a floor, not the number.
    freed_is_a_floor: bool,
}

fn tally(walks: &[&Acc]) -> Tally {
    let mut allocated = 0;
    let mut freed = 0;
    let mut freed_is_a_floor = false;
    let mut merged: HashMap<Id, (u64, &Inode)> = HashMap::new();
    for walk in walks {
        allocated += walk.plain_allocated;
        freed += walk.plain_freed;
        freed_is_a_floor |= walk.plain_shares_unknown;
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
        freed_is_a_floor |= inode.shares_unknown;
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
    Tally {
        allocated,
        freed,
        freed_is_a_floor,
    }
}

struct Walk<'a> {
    me: usize,
    ids: &'a HashMap<Id, usize>,
    probe: &'a CloneProbe,
    acc: Mutex<Acc>,
}

fn walk_folder(
    me: usize,
    folder: &Path,
    meta: io::Result<std::fs::Metadata>,
    ids: &HashMap<Id, usize>,
    probe: &CloneProbe,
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
        probe,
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
                    count_file(&mut local, &entry.path(), &meta, walk.probe);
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
fn count_file(acc: &mut Acc, path: &Path, meta: &std::fs::Metadata, probe: &CloneProbe) {
    let allocated = meta.blocks() * 512;
    // Only a regular file with data can share it. A link, a device, an empty
    // or an all-hole file has nothing to share.
    let decision = if meta.is_file() && allocated > 0 {
        clone_decision(probe, meta.dev(), path).unwrap_or(Decision::Unknown)
    } else {
        Decision::Plain
    };
    // Never more than the blocks the file takes.
    let (private, clone, shares_unknown) = match decision {
        Decision::Plain => (allocated, None, false),
        Decision::Known { private, group } => (private.min(allocated), group, false),
        Decision::PrivateSize { private } => {
            let private = private.min(allocated);
            (private, None, private < allocated)
        }
        Decision::Unknown => {
            acc.clone_unknown = true;
            (allocated, None, false)
        }
    };
    if (meta.nlink() <= 1 || !meta.is_file()) && clone.is_none() {
        acc.plain_allocated += allocated;
        acc.plain_freed += private;
        acc.plain_shares_unknown |= shares_unknown;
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
            shares_unknown,
        });
}

// ───────────────────────── what the system says about clones ─────────────────

// Not all in the `libc` crate (0.2.186); values from xnu `bsd/sys/attr.h`.
const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
const ATTR_CMNEXT_CLONEID: u32 = 0x0000_0100;
const ATTR_CMNEXT_CLONE_REFCNT: u32 = 0x0000_1000;

/// What one `getattrlist` request asks for. A macOS that does not know an
/// attribute bit answers `EINVAL` to the WHOLE request, so a request that is too
/// ambitious gets nothing, not even the parts the system has. `CLONE_REFCNT`
/// first appears in xnu-10002 (macOS 14); the others are older (see the module
/// docs). Every level asks for less than the one above it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    /// No request works on this volume.
    Nothing = 0,
    /// `PRIVATESIZE`.
    PrivateOnly = 1,
    /// `PRIVATESIZE` and `CLONEID`.
    NoRefcount = 2,
    /// `PRIVATESIZE`, `CLONEID` and `CLONE_REFCNT`.
    Full = 3,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl Level {
    fn from_u8(n: u8) -> Level {
        match n {
            0 => Level::Nothing,
            1 => Level::PrivateOnly,
            2 => Level::NoRefcount,
            _ => Level::Full,
        }
    }

    fn lower(self) -> Level {
        Level::from_u8((self as u8).saturating_sub(1))
    }

    /// The `forkattr` bits of the request.
    fn fork_bits(self) -> u32 {
        match self {
            Level::Nothing => 0,
            Level::PrivateOnly => ATTR_CMNEXT_PRIVATESIZE,
            Level::NoRefcount => ATTR_CMNEXT_PRIVATESIZE | ATTR_CMNEXT_CLONEID,
            Level::Full => ATTR_CMNEXT_PRIVATESIZE | ATTR_CMNEXT_CLONEID | ATTR_CMNEXT_CLONE_REFCNT,
        }
    }
}

/// What came back for one file, whatever the request asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct Reply {
    /// Bytes no clone or snapshot holds: freed at once if the file goes.
    private: Option<u64>,
    clone_id: Option<u64>,
    /// Files with this clone id, itself included.
    refcount: Option<u64>,
}

/// Can the volume of a file hold clones at all?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
enum Volume {
    Apfs,
    /// A file system that has no clones (HFS+, exFAT, a network share, ...).
    NoClones,
    /// `statfs` failed: nobody knows.
    Unknown,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn volume_from_type_name(name: &[u8]) -> Volume {
    if name == b"apfs" {
        Volume::Apfs
    } else {
        Volume::NoClones
    }
}

/// What a file's numbers are, decided from the reply and the volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
enum Decision {
    /// The volume cannot hold clones: every block is the file's own.
    Plain,
    /// The system gave the whole answer. `group` is the clone group (files that
    /// share all their data) when it has more than the file itself.
    Known {
        private: u64,
        group: Option<CloneGroup>,
    },
    /// The private size came back but not who shares the rest (no refcount): it
    /// is exact for "only this file goes", and the shared part can never be
    /// counted.
    PrivateSize { private: u64 },
    /// A volume that can hold clones said nothing: not measurable.
    Unknown,
}

/// The one place that decides what a reply means. Never "all the blocks"
/// because a call failed or an attribute is missing: only for a volume that
/// really cannot hold clones.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn decide(reply: Reply, volume: Volume) -> Decision {
    match reply {
        Reply {
            private: Some(private),
            clone_id: Some(id),
            refcount: Some(members),
        } => Decision::Known {
            private,
            group: (members > 1).then_some(CloneGroup { id, members }),
        },
        Reply {
            private: Some(private),
            ..
        } => Decision::PrivateSize { private },
        Reply { private: None, .. } => match volume {
            Volume::NoClones => Decision::Plain,
            Volume::Apfs | Volume::Unknown => Decision::Unknown,
        },
    }
}

/// Is this the answer of a system that does not know the request (as opposed
/// to a failure of this file)?
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn request_not_understood(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EINVAL) | Some(libc::ENOTSUP) | Some(libc::ENOSYS)
    )
}

/// What works on each device, learnt on the way and kept for one
/// [`measure`] call: 100 000 files ask once, not twice each.
struct CloneProbe {
    ceiling: Level,
    devices: std::sync::RwLock<HashMap<u64, std::sync::Arc<Device>>>,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct Device {
    level: std::sync::atomic::AtomicU8,
    volume: std::sync::OnceLock<Volume>,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl CloneProbe {
    fn new(ceiling: Level) -> CloneProbe {
        CloneProbe {
            ceiling,
            devices: std::sync::RwLock::new(HashMap::new()),
        }
    }

    fn device(&self, dev: u64) -> std::sync::Arc<Device> {
        if let Some(device) = self
            .devices
            .read()
            .expect("no panic holds the lock")
            .get(&dev)
        {
            return device.clone();
        }
        self.devices
            .write()
            .expect("no panic holds the lock")
            .entry(dev)
            .or_insert_with(|| {
                std::sync::Arc::new(Device {
                    level: std::sync::atomic::AtomicU8::new(self.ceiling as u8),
                    volume: std::sync::OnceLock::new(),
                })
            })
            .clone()
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl Device {
    fn level(&self) -> Level {
        Level::from_u8(self.level.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Ask with the best request this device is known to answer. A request the
    /// system does not understand lowers the level for the whole device (never
    /// raises it) and asks again with less; any other error is the file's.
    fn ask(&self, mut request: impl FnMut(Level) -> io::Result<Reply>) -> io::Result<Reply> {
        loop {
            let level = self.level();
            if level == Level::Nothing {
                return Ok(Reply::default());
            }
            match request(level) {
                Err(e) if request_not_understood(&e) => {
                    self.level
                        .fetch_min(level.lower() as u8, std::sync::atomic::Ordering::Relaxed);
                }
                other => return other,
            }
        }
    }
}

/// What the system says about the data of `path` (a regular file with data).
#[cfg(not(target_os = "macos"))]
fn clone_decision(_probe: &CloneProbe, _dev: u64, _path: &Path) -> io::Result<Decision> {
    // No clones are known here: the blocks are the file's own. (Reflinks of
    // btrfs / xfs / zfs are not seen, see the module docs.)
    Ok(Decision::Plain)
}

#[cfg(target_os = "macos")]
fn clone_decision(probe: &CloneProbe, dev: u64, path: &Path) -> io::Result<Decision> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path has a NUL byte"))?;
    let device = probe.device(dev);
    let reply = device.ask(|level| request(&c_path, level))?;
    // Only a reply without the private size needs the volume.
    let volume = if reply.private.is_none() {
        *device.volume.get_or_init(|| volume_of(&c_path))
    } else {
        Volume::Unknown
    };
    Ok(decide(reply, volume))
}

#[cfg(target_os = "macos")]
fn volume_of(path: &std::ffi::CStr) -> Volume {
    // SAFETY: `statfs` is plain data (zero is valid); `path` is NUL-terminated.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(path.as_ptr(), &mut stat) } != 0 {
        return Volume::Unknown;
    }
    let name: Vec<u8> = stat
        .f_fstypename
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    volume_from_type_name(&name)
}

/// One `getattrlist` call: `FSOPT_ATTR_CMN_EXTENDED` makes `forkattr` the
/// extended common attributes (xnu `bsd/sys/attr.h`); `FSOPT_NOFOLLOW` never
/// follows a link.
#[cfg(target_os = "macos")]
fn request(path: &std::ffi::CStr, level: Level) -> io::Result<Reply> {
    let mut wanted = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: level.fork_bits(),
    };
    #[repr(C, align(8))]
    struct Buffer([u8; 128]);
    let mut buffer = Buffer([0; 128]);
    // SAFETY: `path` is a NUL-terminated string that outlives the call;
    // `wanted` and `buffer` are valid for the sizes given.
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
        return Err(io::Error::last_os_error());
    }
    parse_reply(&buffer.0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "getattrlist: unreadable reply"))
}

/// The buffer `getattrlist` fills for `ATTR_CMN_RETURNED_ATTRS` in `commonattr`
/// and the extended attributes in `forkattr`:
///
/// `u32` length; `attribute_set_t` (five `u32`: common, volume, directory, file,
/// fork) of what came back; then, in the order of their bits, `PRIVATESIZE`
/// (`u64`, `0x8`), `CLONEID` (`u64`, `0x100`), `CLONE_REFCNT` (`u32`, `0x1000`),
/// each only when its bit is in the returned set. A part that did not come back
/// is `None`; `None` for the whole when the buffer is not what it says.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_reply(buffer: &[u8]) -> Option<Reply> {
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
    let mut reply = Reply::default();
    if returned_fork & ATTR_CMNEXT_PRIVATESIZE != 0 {
        reply.private = Some(wide(at)?);
        at += 8;
    }
    if returned_fork & ATTR_CMNEXT_CLONEID != 0 {
        reply.clone_id = Some(wide(at)?);
        at += 8;
    }
    if returned_fork & ATTR_CMNEXT_CLONE_REFCNT != 0 {
        reply.refcount = Some(u64::from(word(at)?));
        at += 4;
    }
    if at > length {
        return None;
    }
    Some(reply)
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
    fn folders_that_share_a_hard_link_or_hold_each_other_form_one_group() {
        let t = tmp();
        let one = t.path().join("one");
        let two = t.path().join("two");
        let loner = t.path().join("loner");
        let outer = t.path().join("outer");
        let inner = outer.join("inner");
        write(&one.join("a"), 4096);
        std::fs::create_dir_all(&two).unwrap();
        std::fs::hard_link(one.join("a"), two.join("b")).unwrap();
        write(&loner.join("c"), 4096);
        write(&inner.join("d"), 4096);
        let missing = t.path().join("missing");
        let measured = measure(&[&one, &loner, &two, &outer, &inner, &missing]);
        let all: Vec<usize> = (0..6).collect();
        assert_eq!(
            measured.sharing_groups(&all),
            vec![vec![0, 2], vec![1], vec![3, 4], vec![5]],
            "one+two share a link, outer holds inner, the loner and the missing folder stand alone"
        );
        // Only the folders asked for are grouped.
        assert_eq!(measured.sharing_groups(&[2, 1]), vec![vec![2], vec![1]]);
        assert_eq!(measured.sharing_groups(&[]), Vec::<Vec<usize>>::new());
        // Different groups add up; a group does not.
        let sum_of_groups: u64 = measured
            .sharing_groups(&[0, 1, 2])
            .iter()
            .map(|g| measured.freed_together(g).unwrap())
            .sum();
        assert_eq!(Some(sum_of_groups), measured.freed_together(&[0, 1, 2]));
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
    /// every system, and the real call is tested on macOS below.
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
    fn the_reply_buffer_is_read_in_the_order_of_the_bits() {
        let mut values = Vec::new();
        values.extend(8_388_608u64.to_ne_bytes()); // private size
        values.extend(3_094_740u64.to_ne_bytes()); // clone id
        values.extend(2u32.to_ne_bytes()); // refcount
        let b = buffer(0x1108, &values);
        assert_eq!(
            parse_reply(&b),
            Some(Reply {
                private: Some(8_388_608),
                clone_id: Some(3_094_740),
                refcount: Some(2)
            })
        );
        // A part that did not come back is None; the others are still read.
        assert_eq!(
            parse_reply(&buffer(0x0108, &values[..16])),
            Some(Reply {
                private: Some(8_388_608),
                clone_id: Some(3_094_740),
                refcount: None
            })
        );
        assert_eq!(
            parse_reply(&buffer(0x0008, &values[..8])),
            Some(Reply {
                private: Some(8_388_608),
                clone_id: None,
                refcount: None
            })
        );
        assert_eq!(parse_reply(&buffer(0, &[])), Some(Reply::default()));
        // A buffer shorter than it says, or than its bits say: unreadable.
        assert_eq!(parse_reply(&buffer(0x1108, &values[..8])), None);
        assert_eq!(parse_reply(&b[..40]), None);
        assert_eq!(parse_reply(&[]), None);
    }

    const FULL: Reply = Reply {
        private: Some(0),
        clone_id: Some(7),
        refcount: Some(2),
    };

    #[test]
    fn a_full_answer_gives_the_private_size_and_the_clone_group() {
        for volume in [Volume::Apfs, Volume::NoClones, Volume::Unknown] {
            assert_eq!(
                decide(FULL, volume),
                Decision::Known {
                    private: 0,
                    group: Some(CloneGroup { id: 7, members: 2 })
                }
            );
        }
        // Refcount 1: nobody shares it.
        let alone = Reply {
            private: Some(4096),
            clone_id: Some(8),
            refcount: Some(1),
        };
        assert_eq!(
            decide(alone, Volume::Apfs),
            Decision::Known {
                private: 4096,
                group: None
            }
        );
    }

    #[test]
    fn without_the_refcount_the_private_size_is_still_used() {
        // What a macOS before 14 gives: private size and clone id, no refcount.
        let no_refcount = Reply {
            refcount: None,
            ..FULL
        };
        // Or the private size alone.
        let private_only = Reply {
            clone_id: None,
            refcount: None,
            ..FULL
        };
        for reply in [no_refcount, private_only] {
            for volume in [Volume::Apfs, Volume::NoClones, Volume::Unknown] {
                assert_eq!(
                    decide(reply, volume),
                    Decision::PrivateSize { private: 0 },
                    "{reply:?} on {volume:?} is never all the blocks"
                );
            }
        }
        // Not even a refcount without the rest makes it a group.
        let odd = Reply {
            private: Some(5),
            clone_id: None,
            refcount: Some(3),
        };
        assert_eq!(
            decide(odd, Volume::Apfs),
            Decision::PrivateSize { private: 5 }
        );
    }

    #[test]
    fn no_answer_at_all_is_unknown_on_apfs_and_plain_only_where_clones_do_not_exist() {
        let nothing = Reply::default();
        assert_eq!(decide(nothing, Volume::Apfs), Decision::Unknown);
        assert_eq!(decide(nothing, Volume::Unknown), Decision::Unknown);
        assert_eq!(decide(nothing, Volume::NoClones), Decision::Plain);
        // Without the private size the rest is no answer either.
        let id_only = Reply {
            private: None,
            clone_id: Some(1),
            refcount: Some(2),
        };
        assert_eq!(decide(id_only, Volume::Apfs), Decision::Unknown);
    }

    #[test]
    fn the_volume_is_apfs_by_the_name_the_system_gives_it() {
        assert_eq!(volume_from_type_name(b"apfs"), Volume::Apfs);
        for other in [
            &b"hfs"[..],
            b"exfat",
            b"msdos",
            b"smbfs",
            b"nfs",
            b"",
            b"APFS",
        ] {
            assert_eq!(volume_from_type_name(other), Volume::NoClones);
        }
    }

    fn einval() -> io::Error {
        io::Error::from_raw_os_error(libc::EINVAL)
    }

    #[test]
    fn a_request_the_system_does_not_understand_asks_again_with_less_and_remembers() {
        let probe = CloneProbe::new(Level::Full);
        let device = probe.device(1);
        let mut asked = Vec::new();
        // A system that knows the private size and the clone id, not the refcount.
        let answer = |asked: &mut Vec<Level>, level: Level| {
            asked.push(level);
            if level > Level::NoRefcount {
                Err(einval())
            } else {
                Ok(Reply {
                    private: Some(1),
                    clone_id: Some(2),
                    refcount: None,
                })
            }
        };
        let reply = device.ask(|l| answer(&mut asked, l)).unwrap();
        assert_eq!(reply.private, Some(1));
        assert_eq!(asked, [Level::Full, Level::NoRefcount]);
        // The next file on the device does not try the failed request again.
        asked.clear();
        device.ask(|l| answer(&mut asked, l)).unwrap();
        assert_eq!(asked, [Level::NoRefcount]);
        // Another device learns for itself.
        asked.clear();
        probe.device(2).ask(|l| answer(&mut asked, l)).unwrap();
        assert_eq!(asked, [Level::Full, Level::NoRefcount]);
    }

    #[test]
    fn the_levels_go_down_to_the_private_size_and_then_to_nothing() {
        let probe = CloneProbe::new(Level::Full);
        let device = probe.device(1);
        let mut asked = Vec::new();
        let reply = device
            .ask(|level| {
                asked.push(level);
                if level == Level::PrivateOnly {
                    Ok(Reply {
                        private: Some(9),
                        ..Reply::default()
                    })
                } else {
                    Err(einval())
                }
            })
            .unwrap();
        assert_eq!(reply.private, Some(9));
        assert_eq!(asked, [Level::Full, Level::NoRefcount, Level::PrivateOnly]);

        // Nothing works: an empty reply (the volume decides what it means), and
        // no more calls for this device.
        let device = probe.device(2);
        let mut calls = 0;
        for _ in 0..3 {
            let reply = device
                .ask(|_| {
                    calls += 1;
                    Err(io::Error::from_raw_os_error(libc::ENOTSUP))
                })
                .unwrap();
            assert_eq!(reply, Reply::default());
        }
        assert_eq!(calls, 3, "one try per level, once");
    }

    #[test]
    fn an_error_of_the_file_is_not_a_reason_to_ask_for_less() {
        let probe = CloneProbe::new(Level::Full);
        let device = probe.device(1);
        let mut calls = 0;
        let error = device
            .ask(|_| {
                calls += 1;
                Err(io::Error::from_raw_os_error(libc::EACCES))
            })
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));
        assert_eq!(calls, 1);
        assert_eq!(device.level(), Level::Full);
    }

    #[test]
    fn the_ceiling_is_where_asking_starts() {
        let probe = CloneProbe::new(Level::NoRefcount);
        let mut asked = Vec::new();
        probe
            .device(1)
            .ask(|level| {
                asked.push(level);
                Ok(Reply::default())
            })
            .unwrap();
        assert_eq!(asked, [Level::NoRefcount]);
        assert_eq!(
            Level::Full.fork_bits(),
            ATTR_CMNEXT_PRIVATESIZE | ATTR_CMNEXT_CLONEID | ATTR_CMNEXT_CLONE_REFCNT
        );
        assert_eq!(Level::NoRefcount.fork_bits() & ATTR_CMNEXT_CLONE_REFCNT, 0);
        assert_eq!(Level::PrivateOnly.fork_bits(), ATTR_CMNEXT_PRIVATESIZE);
    }

    /// A walk of one file that shares data with copies nobody could count:
    /// alone it is exact, together the number is only a floor.
    #[test]
    fn data_shared_with_uncounted_copies_makes_the_total_unknown_and_never_the_full_blocks() {
        let measured = Measured::new(
            vec![Ok(Acc {
                files: 1,
                plain_allocated: 1000,
                plain_freed: 10,
                plain_shares_unknown: true,
                ..Acc::default()
            })],
            vec![None],
        );
        let alone = measured.alone(0).unwrap();
        assert_eq!((alone.allocated, alone.freed), (1000, Some(10)));
        assert_eq!(measured.freed_together(&[0]), None);
        assert_eq!(measured.freed_at_least(&[0]), 10, "not the 1000 blocks");
    }

    /// A deterministic stream of numbers for the model tests below.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self, below: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) % below
        }
    }

    /// Folders made of files with several links and clone families, some inside
    /// others or the same twice.
    fn random_measured(rng: &mut Lcg) -> Measured {
        let folders = 3 + rng.next(8) as usize;
        let files = 2 + rng.next(10);
        let pool: Vec<Inode> = (0..files)
            .map(|k| {
                let clone_id = 1 + k % 3;
                let size = 4096 * (1 + rng.next(4));
                Inode {
                    links_seen: 1,
                    nlink: 1 + rng.next(3),
                    allocated: size,
                    private: if rng.next(2) == 0 {
                        size
                    } else {
                        rng.next(2) * 512
                    },
                    clone: (rng.next(2) == 0).then_some(CloneGroup {
                        id: clone_id,
                        members: (0..files).filter(|f| 1 + f % 3 == clone_id).count() as u64,
                    }),
                    shares_unknown: false,
                }
            })
            .collect();
        let mut duplicate_of = vec![None; folders];
        let mut walks = Vec::new();
        #[allow(clippy::needless_range_loop)]
        for i in 0..folders {
            let mut acc = Acc {
                plain_freed: 512 * rng.next(5),
                plain_allocated: 512 * rng.next(5),
                ..Acc::default()
            };
            for (k, inode) in pool.iter().enumerate() {
                if rng.next(3) == 0 {
                    acc.inodes.insert((1, k as u64), *inode);
                }
            }
            for j in 0..folders {
                if j != i && rng.next(8) == 0 {
                    acc.contains.push(j);
                }
            }
            if i > 0 && rng.next(10) == 0 {
                duplicate_of[i] = Some(rng.next(i as u64) as usize);
            }
            acc.clone_unknown = rng.next(12) == 0;
            walks.push(if rng.next(15) == 0 {
                Err((io::ErrorKind::PermissionDenied, "no".to_string()))
            } else {
                Ok(acc)
            });
        }
        Measured::new(walks, duplicate_of)
    }

    #[test]
    fn a_removal_adding_and_taking_out_folders_equals_counting_the_whole_set() {
        for seed in 0..400u64 {
            let mut rng = Lcg(seed + 1);
            let measured = random_measured(&mut rng);
            let mut removal = measured.removal();
            let mut set: Vec<usize> = Vec::new();
            for step in 0..60 {
                let i = rng.next(measured.len() as u64) as usize;
                if set.contains(&i) {
                    removal.remove(i);
                    set.retain(|x| *x != i);
                } else {
                    removal.add(i);
                    set.push(i);
                }
                assert_eq!(
                    removal.freed(),
                    measured.freed_at_least(&set),
                    "seed {seed} step {step} set {set:?}"
                );
            }
        }
    }

    #[test]
    fn on_this_system_a_file_with_nothing_shared_is_exact_at_every_level() {
        let t = tmp();
        let folder = t.path().join("f");
        write(&folder.join("a"), 3 * MIB as usize);
        for level in [Level::Full, Level::NoRefcount, Level::PrivateOnly] {
            let measured = measure_at(&[folder.as_path()], level);
            let freed = measured.freed_together(&[0]).unwrap();
            assert_eq!(Some(freed), measured.alone(0).unwrap().freed, "{level:?}");
            assert!(freed >= 3 * MIB, "{level:?}: {freed}");
        }
    }
}

/// Real APFS clones (`cp -c`) on a macOS runner, at every level of the request:
/// the fallback for a macOS that does not know the refcount is run against the
/// same files as the full request, so it is exercised and not only reasoned.
/// The numbers go to the CI notes (`DISKY_TEST_NOTES`).
#[cfg(all(test, target_os = "macos"))]
mod apfs_clones {
    use super::*;
    use std::io::Write;
    use std::process::Command;

    const SIZE: u64 = 16 << 20;
    const SLACK: u64 = 256 * 1024;

    fn note(line: &str) {
        eprintln!("{line}");
        if let Some(path) = std::env::var_os("DISKY_TEST_NOTES") {
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(file, "- {line}");
            }
        }
    }

    fn noise() -> Vec<u8> {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..SIZE as usize)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    /// Three folders, `original/f`, `one/f` (a clone of it) and `two/f` (a clone
    /// of the clone), made with the system's `cp -c`.
    struct Trio {
        _dir: tempfile::TempDir,
        folders: [PathBuf; 3],
    }

    fn trio() -> Trio {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let folders = ["original", "one", "two"].map(|n| root.join(n));
        for f in &folders {
            std::fs::create_dir(f).unwrap();
        }
        std::fs::write(folders[0].join("f"), noise()).unwrap();
        for (from, to) in [(0, 1), (1, 2)] {
            let done = Command::new("cp")
                .arg("-c")
                .arg(folders[from].join("f"))
                .arg(folders[to].join("f"))
                .status()
                .unwrap();
            assert!(done.success(), "cp -c needs APFS");
        }
        Trio { _dir: dir, folders }
    }

    fn refs(folders: &[PathBuf]) -> Vec<&Path> {
        folders.iter().map(|f| f.as_path()).collect()
    }

    fn near(what: &str, got: u64, want: u64) {
        assert!(
            (want..=want + SLACK).contains(&got),
            "{what}: {got} is not {want} (+{SLACK})"
        );
    }

    #[test]
    fn the_full_request_counts_the_data_once_when_every_copy_goes() {
        let t = trio();
        let m = measure_at(&refs(&t.folders), Level::Full);
        for i in 0..3 {
            near("alone", m.alone(i).unwrap().freed.unwrap(), 0);
        }
        near("two of three", m.freed_together(&[1, 2]).unwrap(), 0);
        near("all three", m.freed_together(&[0, 1, 2]).unwrap(), SIZE);
        note(&format!(
            "RAN: clone request, full (private + clone id + refcount): each copy alone {:?}, two of three {:?}, all three {:?}",
            m.alone(1).unwrap().freed,
            m.freed_together(&[1, 2]),
            m.freed_together(&[0, 1, 2])
        ));
    }

    /// What a macOS before 14 does: private size and clone id, no refcount (and
    /// the private size alone, below it). One copy alone is still exact; the
    /// total with shared data is unknown, never the full blocks.
    #[test]
    fn without_the_refcount_a_clone_is_never_counted_as_its_full_blocks() {
        for level in [Level::NoRefcount, Level::PrivateOnly] {
            let t = trio();
            let m = measure_at(&refs(&t.folders), level);
            for i in 0..3 {
                let alone = m.alone(i).unwrap();
                near("alone", alone.freed.unwrap(), 0);
                assert!(alone.allocated >= SIZE, "SIZE still claims its blocks");
            }
            assert_eq!(m.freed_together(&[1, 2]), None, "{level:?}");
            assert_eq!(m.freed_together(&[0, 1, 2]), None, "{level:?}");
            assert!(m.freed_at_least(&[0, 1, 2]) <= 3 * SLACK, "{level:?}");
            note(&format!(
                "RAN: clone request without the refcount ({level:?}): each copy alone {:?}, two of three {:?} (unknown), all three {:?} (unknown), at least {}",
                m.alone(1).unwrap().freed,
                m.freed_together(&[1, 2]),
                m.freed_together(&[0, 1, 2]),
                m.freed_at_least(&[0, 1, 2])
            ));
        }
    }

    #[test]
    fn without_the_refcount_a_modified_clone_frees_its_own_blocks_and_a_plain_file_all_of_them() {
        use std::io::{Seek, SeekFrom};
        let t = trio();
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(t.folders[1].join("f"))
            .unwrap();
        f.seek(SeekFrom::Start(4 << 20)).unwrap();
        f.write_all(&noise()[..1 << 20]).unwrap();
        f.sync_all().unwrap();
        drop(f);
        let plain = t.folders[0].parent().unwrap().join("plain");
        std::fs::create_dir(&plain).unwrap();
        std::fs::write(plain.join("f"), noise()).unwrap();
        let mut folders = t.folders.to_vec();
        folders.push(plain);
        for level in [Level::Full, Level::NoRefcount, Level::PrivateOnly] {
            let m = measure_at(&refs(&folders), level);
            near(
                "the changed 1 MiB",
                m.alone(1).unwrap().freed.unwrap(),
                1 << 20,
            );
            near("a plain file", m.alone(3).unwrap().freed.unwrap(), SIZE);
            // The private size says it shares nothing: exact, at every level.
            near(
                "a plain file together",
                m.freed_together(&[3]).unwrap(),
                SIZE,
            );
            if level != Level::Full {
                assert_eq!(
                    m.freed_together(&[1]),
                    None,
                    "{level:?}: shares, with whom?"
                );
            }
        }
    }

    /// APFS that answers nothing is not a volume without clones: unknown.
    #[test]
    fn an_apfs_volume_that_answers_nothing_is_unknown_not_all_its_blocks() {
        let t = trio();
        let m = measure_at(&refs(&t.folders), Level::Nothing);
        for i in 0..3 {
            let alone = m.alone(i).unwrap();
            assert!(alone.allocated >= SIZE);
            assert_eq!(alone.freed, None);
        }
        assert_eq!(m.freed_together(&[0, 1, 2]), None);
        assert!(m.freed_at_least(&[0, 1, 2]) < SIZE);
        note("RAN: clone request answering nothing on APFS: unknown (null), not the full blocks");
    }

    /// An HFS+ volume (a small disk image) cannot hold clones: its blocks are
    /// the answer, at the full request and at every level below it. Skipped, with
    /// a note, where `hdiutil` cannot make or mount one.
    #[test]
    fn an_hfs_volume_counts_all_its_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let image = root.join("hfs.dmg");
        let mount = root.join("mnt");
        std::fs::create_dir(&mount).unwrap();
        let made = Command::new("hdiutil")
            .args([
                "create", "-size", "16m", "-fs", "HFS+", "-volname", "DiskyHfs",
            ])
            .arg(&image)
            .output();
        let attached = made.as_ref().is_ok_and(|o| o.status.success())
            && Command::new("hdiutil")
                .args(["attach", "-nobrowse", "-mountpoint"])
                .arg(&mount)
                .arg(&image)
                .output()
                .is_ok_and(|o| o.status.success());
        if !attached {
            note("SKIPPED: an HFS+ disk image could not be made or mounted here (hdiutil)");
            return;
        }
        struct Detach(PathBuf);
        impl Drop for Detach {
            fn drop(&mut self) {
                let _ = Command::new("hdiutil")
                    .args(["detach", "-force"])
                    .arg(&self.0)
                    .output();
            }
        }
        let _detach = Detach(mount.clone());
        let folder = mount.join("f");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("a"), vec![9u8; 4 << 20]).unwrap();
        for level in [Level::Full, Level::NoRefcount, Level::PrivateOnly] {
            let m = measure_at(&[folder.as_path()], level);
            let freed = m.freed_together(&[0]).unwrap();
            near(&format!("{level:?} on HFS+"), freed, 4 << 20);
            assert_eq!(m.alone(0).unwrap().freed, Some(freed));
        }
        note("RAN: HFS+ disk image: a 4 MiB file counts all its blocks at every request level");
    }
}
