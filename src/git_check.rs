//! Does this folder hold something git is looking after?
//!
//! A folder named `build`, `dist`, `vendor` or `target` is often not a build
//! output at all: it can hold source files that are committed. Deleting it is
//! then not "freeing a cache", it is losing work (a copy that skipped folders
//! by name once lost tracked files). Before a delete, cleanup asks this module
//! two questions about the folder:
//!
//! 1. **Is something in it tracked by git?** "Tracked" means: an entry in the
//!    index of the repository that *contains* the folder (the nearest folder
//!    above it that has a `.git`), whose file is still on disk. That includes
//!    files that were staged with `git add` and never committed, and
//!    submodule entries. An index entry whose file is already gone from the
//!    disk does not count: deleting the folder cannot lose what is not there
//!    (the content is still in the index and the commits). A submodule is a
//!    repository of its own: for a folder inside one, only the submodule's
//!    index counts.
//! 2. **Is there a repository *inside* it?** A `.git` folder or file anywhere
//!    in the tree (a clone, a worktree, a submodule checkout), or a bare
//!    repository (`HEAD` + `objects/` + `refs/`), may hold commits and
//!    uncommitted work that exist nowhere else.
//!
//! Either answer keeps the folder. The rule for nested repositories is
//! deliberately blunt: "has a remote and everything is pushed and the tree is
//! clean" cannot be established without running `git status`, and `git status`
//! runs the clean filters from the repository's own config (see Security), so
//! a precise rule would trade safety for convenience. The blunt rule costs
//! little in practice: on one server, 1 of 597 folders with these names had a
//! repository inside (and 80 of them held tracked files, which is the case
//! this module exists for).
//!
//! # Answers
//!
//! * [`Finding::Clear`]: nothing tracked, nothing nested, or no repository
//!   above the folder at all.
//! * [`Finding::Tracked`], [`Finding::NestedRepo`]: keep the folder.
//! * [`Finding::Unknown`]: keep the folder. Used when `git` is missing while a
//!   `.git` exists above, when the repository is broken, git refuses it
//!   (`dubious ownership`), the time ran out, the folder cannot be resolved or
//!   read, or the folder is inside a `.git` directory or a bare repository
//!   (nothing there is "tracked", but it is the repository's own data).
//!
//! # How git is asked
//!
//! By running the `git` program, not through a crate: `git2` needs libgit2
//! (a C build on every platform) and `gix` is a very large dependency tree,
//! for one question git answers in a few milliseconds. The question is
//! `git ls-files -z --cached -- :(literal,icase)<path>…`, run in the folder
//! holding the `.git` that was found, and all candidates in one repository are
//! asked in one call. The output is read as a stream (bytes up to NUL, so no
//! file name is odd enough to break it).
//!
//! **Names are matched by the disk, not by their text.** A git pathspec is
//! case SENSITIVE (even with `core.ignorecase=true`), so on a case-insensitive
//! volume (the macOS default) a plain `-- build` finds nothing when the index
//! says `Build/a.js`, and the same for a parent folder whose case differs
//! (after a case-only rename, git keeps the old spelling in the index). So:
//!
//! 1. The pathspec carries the `icase` magic (and `literal`, so `*`, `[`, `?`
//!    and a leading `:` in a name stay plain characters; `--literal-pathspecs`
//!    cannot be used, it turns all magic off). It finds every entry whose name
//!    equals the folder's ignoring ASCII case. That is a superset.
//! 2. Whether an entry is inside an asked folder is decided on the disk: its
//!    folders are followed on the disk and compared with the asked folders by
//!    device and inode. `Build/a.js` is inside `build` when the volume makes
//!    them one folder; on a case-sensitive disk with both a tracked `Build`
//!    and an untracked `build`, each keeps its own answer. An entry whose file
//!    is not on the disk is not counted, and if the disk cannot say (for
//!    example a permission error) the entry is counted for every folder asked.
//! 3. `icase` folds ASCII only, and the same name can be written two ways in
//!    Unicode (NFC and NFD; git's `core.precomposeunicode` stores NFC while
//!    the disk may hold NFD). When any asked folder has a name that is not
//!    plain ASCII, git is not trusted to say "nothing": the whole index of
//!    that repository is read (`ls-files -z --cached`, no pathspec) and every
//!    entry is decided by the disk as in 2. Cost: one pass over the index
//!    (git needs about 20 ms for 60 000 entries; 50 candidates in such a repo
//!    took 0.33 s instead of 0.25 s to list and 9.3 s instead of 7.8 s to
//!    `--apply`, dev build) plus one `stat` per distinct
//!    folder of the index, and one per entry only for entries under an asked
//!    folder. Plain ASCII names never pay it.
//!
//! # Security
//!
//! A scanned repository is untrusted data: its `.git/config` can name programs
//! that git runs on its own. Measured on git 2.53: a plain
//! `git ls-files --cached` runs `core.fsmonitor`, and `git status` also runs
//! `filter.*.clean` programs from `.gitattributes`. So git is started with:
//!
//! * `-c core.fsmonitor=false -c core.hooksPath=/dev/null -c protocol.allow=never`
//!   on the command line, which beats any repository config;
//! * `--no-pager --no-optional-locks`;
//! * every `GIT_*` variable of the environment removed (`GIT_DIR`,
//!   `GIT_INDEX_FILE`, `GIT_WORK_TREE`, `GIT_EXTERNAL_DIFF`, `GIT_CONFIG_*`…
//!   would send the question to another repository or run something), then
//!   `GIT_OPTIONAL_LOCKS=0`, `GIT_TERMINAL_PROMPT=0`;
//! * no standard input, its own process group (killed whole on timeout);
//! * only `ls-files --cached` (and, for [`GitCheck::check_unignored_many`],
//!   `ls-files --others --exclude-standard`): they read the index and the
//!   ignore files and never apply filters; the hostile-repository tests run
//!   both. The nested-repository check does not run git at all: it only lists
//!   folders.
//!
//! The user's own global and system git config is still read (`safe.directory`
//! lives there). A repository owned by someone else makes git refuse
//! (`dubious ownership`): that is `Unknown`, never overridden.
//!
//! # Limits
//!
//! * `icase` folds ASCII only. A folder whose own name is ASCII but which a
//!   volume treats as equal to a differently spelled, non-ASCII name in the
//!   index (the Kelvin sign `K` for `k`, the long `ſ` for `s`) is not found:
//!   exotic, and it would need a whole-index read for every candidate on a
//!   case-insensitive volume.
//! * A file tracked in a *parent* repository but inside a nested repository
//!   (not a submodule) is not seen: the nearest repository is the one asked.
//! * Reading the whole nested tree costs a directory walk per candidate (the
//!   walks of one batch run in parallel).

use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Time allowed for one call (all the repositories of a batch share it).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// How many candidates [`Lookahead`] asks about in one go, at most.
pub(crate) const BATCH: usize = 64;

/// What git says about one folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// Nothing to keep it for.
    Clear,
    /// `count` files under the folder are in the index of `repo` and still on
    /// disk; `example` is one of them, relative to `repo`.
    Tracked {
        count: usize,
        example: String,
        repo: PathBuf,
    },
    /// Only from [`GitCheck::check_unignored_many`]: `count` files under the
    /// folder are neither tracked nor ignored by git in `repo`: work nobody has
    /// committed yet (or even told git to leave alone); `example` is one of
    /// them, relative to `repo`.
    Untracked {
        count: usize,
        example: String,
        repo: PathBuf,
    },
    /// A repository lives inside the folder, at `repo` (the folder holding the
    /// `.git`, or the bare repository itself).
    NestedRepo { repo: PathBuf, bare: bool },
    /// Could not tell; the text says why. Treat like a keep.
    Unknown(String),
}

/// What `ls-files` is asked to list.
#[derive(Clone, Copy)]
enum ListMode {
    /// Files in the index (tracked).
    Cached,
    /// Files neither in the index nor ignored (`--others --exclude-standard`).
    Unignored,
}

/// Runs git. `GitCheck::new()` uses the `git` found on `PATH`.
#[derive(Debug, Clone)]
pub struct GitCheck {
    program: OsString,
}

impl Default for GitCheck {
    fn default() -> Self {
        Self::new()
    }
}

/// Where the nearest repository above a folder is.
enum Above {
    /// No `.git` and no repository data above: git has nothing to say.
    Nothing,
    /// The folder holding the `.git` (a folder or a file).
    Repo(PathBuf),
}

impl GitCheck {
    pub fn new() -> Self {
        Self::with_program("git")
    }

    /// Use another program than `git` (tests put a fake in its place).
    pub fn with_program(program: impl Into<OsString>) -> Self {
        GitCheck {
            program: program.into(),
        }
    }

    /// One folder, asked fresh. For the moment just before a delete.
    pub fn check(&self, path: &Path, timeout: Duration) -> Finding {
        self.check_many(&[path.to_path_buf()], timeout)
            .pop()
            .expect("one answer per path")
    }

    /// [`GitCheck::check`] for the cache of a tool that prunes it itself (uv,
    /// pnpm; see `cleanup_paths::ToolCache`): the tool put repositories inside
    /// it (uv writes an empty `.git` file in `sdists-v*` and keeps clones of
    /// git dependencies), so one inside is not a reason to refuse to measure
    /// the folder. disky never removes such a folder. Files a repository
    /// ABOVE the folder tracks still count.
    pub fn check_whole_cache(&self, path: &Path, timeout: Duration) -> Finding {
        self.check_many_with(&[path.to_path_buf()], timeout, false)
            .pop()
            .expect("one answer per path")
    }

    /// [`GitCheck::check_many`] for the caches of tools that prune them
    /// themselves (see [`GitCheck::check_whole_cache`]).
    pub fn check_whole_cache_many(&self, paths: &[PathBuf], timeout: Duration) -> Vec<Finding> {
        self.check_many_with(paths, timeout, false)
    }

    /// Many folders: the answers come in the same order. Folders in the same
    /// repository are asked in one git call.
    pub fn check_many(&self, paths: &[PathBuf], timeout: Duration) -> Vec<Finding> {
        self.check_many_with(paths, timeout, true)
    }

    /// [`GitCheck::check_many`], looking for repositories inside the folders
    /// only when `repos_inside` (a repository inside is then `NestedRepo`).
    fn check_many_with(
        &self,
        paths: &[PathBuf],
        timeout: Duration,
        repos_inside: bool,
    ) -> Vec<Finding> {
        let deadline = Instant::now() + timeout;
        let mut findings: Vec<Option<Finding>> = vec![None; paths.len()];

        // Resolve each folder and find its repository.
        let mut resolved: Vec<Option<(PathBuf, Above)>> = Vec::with_capacity(paths.len());
        for (i, path) in paths.iter().enumerate() {
            let step = std::fs::canonicalize(path)
                .map_err(|e| format!("cannot resolve {}: {e}", path.display()))
                .and_then(|real| {
                    let above = find_repo_above(&real)?;
                    Ok((real, above))
                });
            match step {
                Ok(found) => resolved.push(Some(found)),
                Err(why) => {
                    findings[i] = Some(Finding::Unknown(why));
                    resolved.push(None);
                }
            }
        }

        // Repositories inside the folders, walks in parallel.
        let nested: Vec<(usize, Result<Option<Finding>, String>)> = resolved
            .par_iter()
            .enumerate()
            .filter_map(|(i, r)| {
                r.as_ref()
                    .filter(|_| repos_inside)
                    .map(|(real, _)| (i, find_nested_repo(real, deadline)))
            })
            .collect();
        for (i, result) in nested {
            match result {
                Ok(Some(found)) => findings[i] = Some(found),
                Ok(None) => {}
                Err(why) => findings[i] = Some(Finding::Unknown(why)),
            }
        }

        // What the repositories above track, one git call per repository.
        let mut groups: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
        for (i, r) in resolved.iter().enumerate() {
            if findings[i].is_some() {
                continue;
            }
            match r {
                Some((_, Above::Repo(repo))) => groups.entry(repo.clone()).or_default().push(i),
                Some((_, Above::Nothing)) => findings[i] = Some(Finding::Clear),
                None => {}
            }
        }
        for (repo, members) in groups {
            let reals: Vec<&Path> = members
                .iter()
                .map(|i| resolved[*i].as_ref().expect("resolved").0.as_path())
                .collect();
            for (i, finding) in
                members
                    .iter()
                    .zip(self.list_in(&repo, &reals, deadline, ListMode::Cached))
            {
                findings[*i] = Some(finding);
            }
        }

        findings
            .into_iter()
            .map(|f| f.expect("every path got an answer"))
            .collect()
    }

    /// Many folders: for each, are there files in it that git neither tracks
    /// nor ignores? Answers [`Finding::Untracked`], [`Finding::Clear`] (also
    /// when no repository is above the folder) or [`Finding::Unknown`], in the
    /// same order. Same hardened command as [`GitCheck::check_many`]; only
    /// `ls-files --others --exclude-standard` is run, which reads the
    /// repository's ignore files and never applies filters.
    pub fn check_unignored_many(&self, paths: &[PathBuf], timeout: Duration) -> Vec<Finding> {
        let deadline = Instant::now() + timeout;
        let mut findings: Vec<Option<Finding>> = vec![None; paths.len()];
        let mut resolved: Vec<Option<PathBuf>> = vec![None; paths.len()];
        let mut groups: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
        for (i, path) in paths.iter().enumerate() {
            let step = std::fs::canonicalize(path)
                .map_err(|e| format!("cannot resolve {}: {e}", path.display()))
                .and_then(|real| {
                    let above = find_repo_above(&real)?;
                    Ok((real, above))
                });
            match step {
                Ok((real, Above::Repo(repo))) => {
                    resolved[i] = Some(real);
                    groups.entry(repo).or_default().push(i);
                }
                Ok((_, Above::Nothing)) => findings[i] = Some(Finding::Clear),
                Err(why) => findings[i] = Some(Finding::Unknown(why)),
            }
        }
        for (repo, members) in groups {
            let reals: Vec<&Path> = members
                .iter()
                .map(|i| resolved[*i].as_ref().expect("resolved").as_path())
                .collect();
            for (i, finding) in
                members
                    .iter()
                    .zip(self.list_in(&repo, &reals, deadline, ListMode::Unignored))
            {
                findings[*i] = Some(finding);
            }
        }
        findings
            .into_iter()
            .map(|f| f.expect("every path got an answer"))
            .collect()
    }

    /// One folder, asked fresh (see [`GitCheck::check_unignored_many`]).
    pub fn check_unignored(&self, path: &Path, timeout: Duration) -> Finding {
        self.check_unignored_many(&[path.to_path_buf()], timeout)
            .pop()
            .expect("one answer per path")
    }

    /// The command with everything an untrusted repository could use removed;
    /// see the module docs.
    fn command(&self, repo: &Path, inherited: impl Iterator<Item = OsString>) -> Command {
        let mut command = Command::new(&self.program);
        for name in inherited {
            if name.as_bytes().starts_with(b"GIT_") {
                command.env_remove(name);
            }
        }
        command
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .args([
                "--no-pager",
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "protocol.allow=never",
            ])
            .current_dir(repo)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        command
    }

    /// Asks `repo` what `mode` lists under each of `reals` (all inside `repo`).
    fn list_in(
        &self,
        repo: &Path,
        reals: &[&Path],
        deadline: Instant,
        mode: ListMode,
    ) -> Vec<Finding> {
        let unknown_all = |why: String| vec![Finding::Unknown(why); reals.len()];
        let mut relatives: Vec<&Path> = Vec::with_capacity(reals.len());
        for real in reals {
            match real.strip_prefix(repo) {
                Ok(rel) if !rel.as_os_str().is_empty() => relatives.push(rel),
                _ => {
                    return unknown_all(format!(
                        "{} is not inside {}",
                        real.display(),
                        repo.display()
                    ))
                }
            }
        }
        // Which asked folder is which, by what is on the disk (device + inode).
        let mut asked: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
        for (i, real) in reals.iter().enumerate() {
            match std::fs::metadata(real) {
                Ok(meta) => asked.entry((meta.dev(), meta.ino())).or_default().push(i),
                Err(e) => return unknown_all(format!("cannot read {}: {e}", real.display())),
            }
        }

        // Plain ASCII names: ask git about those folders only, ignoring case
        // (the volume may). Any other name: git's own folding (ASCII only) and
        // the normalization of Unicode cannot be trusted to say "nothing", so
        // read the whole index and decide each entry by the disk.
        let whole_index = relatives
            .iter()
            .any(|r| !r.as_os_str().as_bytes().is_ascii());
        let mut command = self.command(repo, std::env::vars_os().map(|(name, _)| name));
        command.args(["ls-files", "-z"]);
        match mode {
            ListMode::Cached => command.arg("--cached"),
            ListMode::Unignored => command.args(["--others", "--exclude-standard"]),
        };
        command.arg("--");
        if !whole_index {
            for rel in &relatives {
                let mut spec = OsString::from(":(literal,icase)");
                spec.push(rel);
                command.arg(spec);
            }
        }

        #[derive(Default, Clone)]
        struct Tally {
            count: usize,
            example: Option<PathBuf>,
        }
        let mut tallies = vec![Tally::default(); reals.len()];
        let mut ownership = Ownership::new(repo, asked);
        let ran = run_streaming(command, &self.program, deadline, &mut |entry| {
            let entry = Path::new(OsStr::from_bytes(entry));
            let owners = match ownership.owners(entry) {
                Owners::Gone => return,
                Owners::Of(owners) => owners,
                // Cannot be told: count it for every folder asked, never for fewer.
                Owners::Unknown => (0..reals.len()).collect(),
            };
            for i in owners {
                tallies[i].count += 1;
                tallies[i]
                    .example
                    .get_or_insert_with(|| entry.to_path_buf());
            }
        });
        if let Err(why) = ran {
            return unknown_all(why);
        }
        tallies
            .into_iter()
            .map(|t| match (t.example, mode) {
                (Some(example), ListMode::Cached) => Finding::Tracked {
                    count: t.count,
                    example: example.display().to_string(),
                    repo: repo.to_path_buf(),
                },
                (Some(example), ListMode::Unignored) => Finding::Untracked {
                    count: t.count,
                    example: example.display().to_string(),
                    repo: repo.to_path_buf(),
                },
                (None, _) => Finding::Clear,
            })
            .collect()
    }
}

/// One entry of a repository's index, as `git ls-files --stage` prints it.
pub struct IndexEntry<'a> {
    /// The file mode in the index: `0o100644`, `0o100755`, `0o120000` (a
    /// link), `0o160000` (a submodule: a folder, whose files belong to the
    /// submodule's own index).
    pub mode: u32,
    /// 0 for a normal entry; 1 to 3 for the sides of an unresolved merge
    /// (the same path then comes up to three times, one after the other).
    pub stage: u8,
    /// The path relative to the repository, as bytes (any name is possible).
    pub path: &'a [u8],
}

impl GitCheck {
    /// Every entry of the index of the repository whose work tree is `repo`,
    /// handed to `on_entry` as git prints it, in git's order. `under` limits
    /// the answer to entries below that folder (relative to `repo`, as
    /// bytes; matched ignoring ASCII case, so a superset: the caller decides
    /// by the disk); a folder that is not plain ASCII asks for the whole
    /// index (see the module docs: `icase` folds ASCII only). Read only, and
    /// asked the safe way described in the module docs (`ls-files` never
    /// refreshes the index and never runs the repository's filters).
    ///
    /// `Err` says why git could not answer (missing, refused, broken,
    /// timed out, an answer that is not understood); entries already handed
    /// over are then not the whole index.
    pub fn index_entries(
        &self,
        repo: &Path,
        under: Option<&[u8]>,
        timeout: Duration,
        on_entry: &mut dyn FnMut(IndexEntry<'_>),
    ) -> Result<(), String> {
        let mut command = self.command(repo, std::env::vars_os().map(|(name, _)| name));
        command.args(["ls-files", "-z", "--stage", "--"]);
        if let Some(rel) = under.filter(|rel| rel.is_ascii()) {
            let mut spec = OsString::from(":(literal,icase)");
            spec.push(OsStr::from_bytes(rel));
            command.arg(spec);
        }
        let mut malformed: Option<String> = None;
        let ran = run_streaming(
            command,
            &self.program,
            Instant::now() + timeout,
            &mut |line| match parse_stage_line(line) {
                Some(entry) => on_entry(entry),
                None => {
                    malformed.get_or_insert_with(|| String::from_utf8_lossy(line).into_owned());
                }
            },
        );
        ran?;
        match malformed {
            Some(line) => Err(format!("cannot understand git's answer: {line:?}")),
            None => Ok(()),
        }
    }
}

/// `<mode> <object> <stage>\t<path>`.
fn parse_stage_line(line: &[u8]) -> Option<IndexEntry<'_>> {
    let tab = line.iter().position(|b| *b == b'\t')?;
    let (head, path) = (&line[..tab], &line[tab + 1..]);
    let head = std::str::from_utf8(head).ok()?;
    let mut parts = head.split(' ');
    let mode = u32::from_str_radix(parts.next()?, 8).ok()?;
    let _object = parts.next()?;
    let stage: u8 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || path.is_empty() {
        return None;
    }
    Some(IndexEntry { mode, stage, path })
}

/// Which asked folder holds an index entry.
enum Owners {
    /// The file is not on the disk (or a folder on its way is not): nothing
    /// to lose.
    Gone,
    /// The asked folders (indexes into the call) that the entry is inside.
    /// Empty: it is on the disk, but in none of them.
    Of(Vec<usize>),
    /// The disk would not say (permission, ...).
    Unknown,
}

/// Decides, for each entry of a repository's index, which of the asked folders
/// it is in. By the disk, not by the text of the name: the entry's folders are
/// followed on the disk and compared with the asked folders by device and
/// inode. So `Build/a.js` in the index is in the asked `build` exactly when
/// the volume makes them one folder (case-insensitive, or a link), and on a
/// case-sensitive disk with both `Build` and `build`, each keeps its own.
struct Ownership<'a> {
    repo: &'a Path,
    asked: HashMap<(u64, u64), Vec<usize>>,
    /// Folder (relative to the repository) -> what is known about it. Entries
    /// of one folder come together, so most lookups hit.
    folders: HashMap<PathBuf, Folder>,
}

#[derive(Clone)]
enum Folder {
    Gone,
    Within(Vec<usize>),
    Unknown,
}

impl<'a> Ownership<'a> {
    fn new(repo: &'a Path, asked: HashMap<(u64, u64), Vec<usize>>) -> Self {
        Ownership {
            repo,
            asked,
            folders: HashMap::new(),
        }
    }

    fn owners(&mut self, entry: &Path) -> Owners {
        let within = match entry.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => self.folder(parent),
            _ => Folder::Within(Vec::new()),
        };
        let owners = match within {
            Folder::Gone => return Owners::Gone,
            Folder::Unknown => return Owners::Unknown,
            Folder::Within(owners) => owners,
        };
        // Not in any asked folder by its folders: the file itself is not
        // looked at (the whole-index mode passes thousands of these). A
        // submodule entry that is itself an asked folder is an empty,
        // uninitialised folder, or holds a `.git` that the nested-repository
        // check has already caught.
        if owners.is_empty() {
            return Owners::Of(owners);
        }
        match std::fs::symlink_metadata(self.repo.join(entry)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Owners::Gone,
            Err(_) => Owners::Unknown,
            Ok(_) => Owners::Of(owners),
        }
    }

    fn folder(&mut self, rel: &Path) -> Folder {
        if let Some(known) = self.folders.get(rel) {
            return known.clone();
        }
        let above = match rel.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => self.folder(parent),
            _ => Folder::Within(Vec::new()),
        };
        let found = match above {
            Folder::Within(mut owners) => match std::fs::metadata(self.repo.join(rel)) {
                Ok(meta) => {
                    self.add_asked(&meta, &mut owners);
                    Folder::Within(owners)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Folder::Gone,
                Err(_) => Folder::Unknown,
            },
            other => other,
        };
        self.folders.insert(rel.to_path_buf(), found.clone());
        found
    }

    fn add_asked(&self, meta: &std::fs::Metadata, owners: &mut Vec<usize>) {
        if let Some(found) = self.asked.get(&(meta.dev(), meta.ino())) {
            owners.extend(found);
        }
    }
}

/// Walks up from `real` to the nearest folder holding a `.git`. Anything that
/// makes the answer "not a normal work tree" is an error here, which the
/// caller turns into `Unknown`: a `.git` folder in the path, or a bare
/// repository above.
fn find_repo_above(real: &Path) -> Result<Above, String> {
    for ancestor in real.ancestors().skip(1) {
        let is_git_dir = ancestor
            .file_name()
            .is_some_and(|n| n.as_bytes().eq_ignore_ascii_case(b".git"));
        if is_git_dir {
            return Err(format!(
                "inside the git directory {}: that is the repository's own data",
                ancestor.display()
            ));
        }
        match std::fs::symlink_metadata(ancestor.join(".git")) {
            Ok(_) => return Ok(Above::Repo(ancestor.to_path_buf())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "cannot look for a repository at {}: {e}",
                    ancestor.display()
                ))
            }
        }
        if looks_like_bare_repo(ancestor) {
            return Err(format!(
                "inside the bare git repository {}: that is the repository's own data",
                ancestor.display()
            ));
        }
    }
    Ok(Above::Nothing)
}

fn looks_like_bare_repo(dir: &Path) -> bool {
    let is_file = |name: &str| dir.join(name).is_file();
    let is_dir = |name: &str| dir.join(name).is_dir();
    is_file("HEAD") && is_dir("objects") && is_dir("refs")
}

/// Looks inside `root` (without following links) for a repository: a `.git`
/// entry of any kind, or a bare repository.
fn find_nested_repo(root: &Path, deadline: Instant) -> Result<Option<Finding>, String> {
    let mut pending = vec![root.to_path_buf()];
    let mut visited = 0u32;
    while let Some(dir) = pending.pop() {
        visited += 1;
        if visited.is_multiple_of(256) && Instant::now() >= deadline {
            return Err("timed out while looking for repositories inside".to_string());
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot read {}: {e}", dir.display())),
        };
        let (mut head, mut objects, mut refs) = (false, false, false);
        let mut subdirs = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("cannot read {}: {e}", entry.path().display())),
            };
            let name = entry.file_name();
            match name.as_bytes() {
                b".git" => {
                    return Ok(Some(Finding::NestedRepo {
                        repo: dir,
                        bare: false,
                    }))
                }
                b"HEAD" if kind.is_file() => head = true,
                b"objects" if kind.is_dir() => objects = true,
                b"refs" if kind.is_dir() => refs = true,
                _ => {}
            }
            if kind.is_dir() {
                subdirs.push(entry.path());
            }
        }
        if head && objects && refs {
            return Ok(Some(Finding::NestedRepo {
                repo: dir,
                bare: true,
            }));
        }
        pending.extend(subdirs);
    }
    Ok(None)
}

/// Runs `command`, feeding every NUL-terminated entry of its stdout to
/// `on_entry` as it arrives. Kills the whole process group when the deadline
/// passes. `Err` carries the reason: not found, timed out, or git's own first
/// line of complaint.
fn run_streaming(
    mut command: Command,
    program: &OsStr,
    deadline: Instant,
    on_entry: &mut dyn FnMut(&[u8]),
) -> Result<(), String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err("timed out before git could run".to_string());
    }
    let mut child = command.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "git is not installed (cannot run {}), and a repository exists above the folder",
                program.to_string_lossy()
            )
        } else {
            format!("cannot run {}: {e}", program.to_string_lossy())
        }
    })?;
    let pgid = child.id() as libc::pid_t;
    let stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");

    // Only the first few KiB of git's complaint are of use.
    let stderr_reader = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = (&mut stderr).take(4096).read_to_end(&mut text);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        String::from_utf8_lossy(&text).into_owned()
    });
    let (stop, stopped) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        if stopped.recv_timeout(left) == Err(mpsc::RecvTimeoutError::Timeout) {
            // SAFETY: signalling the process group we created for the child.
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
            true
        } else {
            false
        }
    });

    let mut reader = BufReader::new(stdout);
    let mut entry = Vec::new();
    let mut read_failed = None;
    loop {
        entry.clear();
        match reader.read_until(0, &mut entry) {
            Ok(0) => break,
            Ok(_) => {
                if entry.last() == Some(&0) {
                    entry.pop();
                    on_entry(&entry);
                }
            }
            Err(e) => {
                read_failed = Some(e.to_string());
                break;
            }
        }
    }
    drop(reader);
    let status = child.wait();
    let _ = stop.send(());
    let timed_out = watchdog.join().unwrap_or(false);
    let complaint = stderr_reader.join().unwrap_or_default();

    if timed_out {
        return Err(format!(
            "git did not answer in time and was stopped ({})",
            complaint.lines().next().unwrap_or("no message")
        ));
    }
    if let Some(why) = read_failed {
        return Err(format!("cannot read git's answer: {why}"));
    }
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!(
            "git failed ({status}): {}",
            complaint
                .lines()
                .next()
                .unwrap_or("no message")
                .trim_start_matches("fatal: ")
        )),
        Err(e) => Err(format!("cannot wait for git: {e}")),
    }
}

/// Answers for a listing: asks about candidates a few at a time (grouped by
/// repository inside [`GitCheck::check_many`]) instead of one by one, and
/// never further ahead than the listing will look.
pub struct Lookahead<'a> {
    git: &'a GitCheck,
    paths: Vec<PathBuf>,
    answered: HashMap<usize, Finding>,
    timeout: Duration,
    /// Ask what git neither tracks nor ignores ([`GitCheck::check_unignored_many`])
    /// instead of what it tracks.
    unignored: bool,
}

impl<'a> Lookahead<'a> {
    /// `paths` are all the candidates, in the order the listing visits them.
    pub fn new(git: &'a GitCheck, paths: Vec<PathBuf>, timeout: Duration) -> Self {
        Lookahead {
            git,
            paths,
            answered: HashMap::new(),
            timeout,
            unignored: false,
        }
    }

    /// Like [`Lookahead::new`], but each answer is what git neither tracks nor
    /// ignores under the folder ([`GitCheck::check_unignored_many`]).
    pub fn new_unignored(git: &'a GitCheck, paths: Vec<PathBuf>, timeout: Duration) -> Self {
        Lookahead {
            unignored: true,
            ..Lookahead::new(git, paths, timeout)
        }
    }

    /// The answer for candidate `index`. `want` is how many more candidates
    /// the listing still needs: the call also asks about up to that many that
    /// follow, in the same git calls.
    pub fn finding(&mut self, index: usize, want: usize) -> Finding {
        if !self.answered.contains_key(&index) {
            let end = (index + want.clamp(1, BATCH)).min(self.paths.len());
            let batch: Vec<usize> = (index..end)
                .filter(|i| !self.answered.contains_key(i))
                .collect();
            let paths: Vec<PathBuf> = batch.iter().map(|i| self.paths[*i].clone()).collect();
            let findings = if self.unignored {
                self.git.check_unignored_many(&paths, self.timeout)
            } else {
                self.git.check_many(&paths, self.timeout)
            };
            for (i, finding) in batch.into_iter().zip(findings) {
                self.answered.insert(i, finding);
            }
        }
        self.answered.remove(&index).expect("just answered")
    }
}

/// Git for the unit tests of this crate: `git commit` and friends may start
/// `git maintenance run --auto` detached, which writes under `.git` while a
/// test compares the tree before and after; with these flags (and the config
/// in the test's own HOME) it never starts. Same as `GIT_QUIET_ARGS` in
/// `tests/common`.
#[cfg(test)]
pub(crate) mod test_git {
    use std::path::Path;

    pub(crate) const QUIET_ARGS: [&str; 8] = [
        "-c",
        "gc.auto=0",
        "-c",
        "maintenance.auto=false",
        "-c",
        "gc.autoDetach=false",
        "-c",
        "maintenance.autoDetach=false",
    ];
    pub(crate) const QUIET_CONFIG: &str = "[gc]\n\tauto = 0\n\tautoDetach = false\n[maintenance]\n\tauto = false\n\tautoDetach = false\n";

    /// `git` with [`QUIET_ARGS`] given; add the subcommand.
    pub(crate) fn command() -> std::process::Command {
        let mut command = std::process::Command::new("git");
        command.args(QUIET_ARGS);
        command
    }

    /// Add [`QUIET_CONFIG`] to `<home>/.gitconfig` (made if missing; added once).
    pub(crate) fn quiet_gitconfig(home: &Path) {
        let file = home.join(".gitconfig");
        let current = std::fs::read_to_string(&file).unwrap_or_default();
        if !current.contains("[maintenance]") {
            std::fs::create_dir_all(home).unwrap();
            std::fs::write(&file, format!("{current}{QUIET_CONFIG}")).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const T: Duration = Duration::from_secs(30);

    /// A temp tree with its own HOME and git config, so no test depends on
    /// (or touches) the git setup of the machine.
    struct Lab {
        _tmp: tempfile::TempDir,
        root: PathBuf,
    }

    impl Lab {
        fn new() -> Lab {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            fs::create_dir_all(root.join("home")).unwrap();
            fs::write(
                root.join("home/.gitconfig"),
                "[user]\n\tname = t\n\temail = t@example.com\n[init]\n\tdefaultBranch = main\n[protocol \"file\"]\n\tallow = always\n[commit]\n\tgpgsign = false\n",
            )
            .unwrap();
            Lab { _tmp: tmp, root }
        }

        fn git(&self, cwd: &Path, args: &[&str]) -> String {
            super::test_git::quiet_gitconfig(&self.root.join("home"));
            let out = super::test_git::command()
                .args(args)
                .current_dir(cwd)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", self.root.join("home"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} in {}: {}",
                cwd.display(),
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        }

        /// A repository with one commit (`README`).
        fn repo(&self, rel: &str) -> PathBuf {
            let dir = self.root.join(rel);
            fs::create_dir_all(&dir).unwrap();
            self.git(&dir, &["init", "-q"]);
            fs::write(dir.join("README"), "hi").unwrap();
            self.git(&dir, &["add", "README"]);
            self.git(&dir, &["commit", "-q", "-m", "first"]);
            dir
        }

        fn file(&self, path: &Path, text: &str) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    }

    fn tracked(finding: &Finding) -> (usize, &str) {
        match finding {
            Finding::Tracked { count, example, .. } => (*count, example.as_str()),
            other => panic!("expected Tracked, got {other:?}"),
        }
    }

    #[test]
    fn stage_lines_are_parsed_and_odd_ones_refused() {
        let e =
            parse_stage_line(b"100755 e69de29bb2d1d6434b8b29ae775ad8c2e48c5391 0\ta b\nc").unwrap();
        assert_eq!((e.mode, e.stage, e.path), (0o100755, 0, &b"a b\nc"[..]));
        let e = parse_stage_line(b"160000 e69de29 2\tsub").unwrap();
        assert_eq!((e.mode, e.stage), (0o160000, 2));
        for bad in [
            &b"nonsense"[..],
            b"100644 abc\tp",
            b"zz abc 0\tp",
            b"100644 abc 0\t",
        ] {
            assert!(parse_stage_line(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn index_entries_lists_the_whole_index_or_one_folder_and_names_odd_files() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("src/a.rs"), "1");
        lab.file(&repo.join("other/b.rs"), "2");
        lab.file(&repo.join("src/new\nline"), "3");
        lab.git(&repo, &["add", "."]);
        let list = |under: Option<&[u8]>| {
            let mut seen: Vec<(u32, Vec<u8>)> = Vec::new();
            GitCheck::new()
                .index_entries(&repo, under, T, &mut |e| {
                    seen.push((e.mode, e.path.to_vec()))
                })
                .unwrap();
            seen
        };
        let all = list(None);
        assert_eq!(all.len(), 4);
        assert!(all.contains(&(0o100644, b"src/new\nline".to_vec())));
        let only_src = list(Some(b"SRC"));
        assert_eq!(only_src.len(), 2, "{only_src:?}");
        assert!(only_src.iter().all(|(_, p)| p.starts_with(b"src/")));
    }

    #[test]
    fn index_entries_says_why_git_could_not_answer() {
        let lab = Lab::new();
        let plain = lab.root.join("plain");
        fs::create_dir_all(&plain).unwrap();
        let err = GitCheck::new()
            .index_entries(&plain, None, T, &mut |_| {})
            .unwrap_err();
        assert!(err.contains("git failed"), "{err}");
        let err = GitCheck::with_program("/nonexistent/git")
            .index_entries(&plain, None, T, &mut |_| {})
            .unwrap_err();
        assert!(err.contains("not installed"), "{err}");
    }

    #[test]
    fn no_repository_above_means_nothing_to_keep_and_git_is_not_even_run() {
        let lab = Lab::new();
        let dir = lab.root.join("proj/build");
        lab.file(&dir.join("a.js"), "x");
        let never = GitCheck::with_program("/nonexistent/git-must-not-run");
        assert_eq!(never.check(&dir, T), Finding::Clear);
    }

    #[test]
    fn committed_file_makes_the_folder_tracked_with_count_example_and_repo() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("build/a.js"), "1");
        lab.file(&repo.join("build/deep/b.js"), "2");
        lab.file(&repo.join("build/untracked.tmp"), "3");
        lab.git(&repo, &["add", "build/a.js", "build/deep/b.js"]);
        lab.git(&repo, &["commit", "-q", "-m", "build"]);
        match GitCheck::new().check(&repo.join("build"), T) {
            Finding::Tracked {
                count,
                example,
                repo: r,
            } => {
                assert_eq!(count, 2);
                assert!(
                    example == "build/a.js" || example == "build/deep/b.js",
                    "{example}"
                );
                assert_eq!(r, repo);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn staged_but_never_committed_counts_as_tracked() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("dist/new.js"), "1");
        lab.git(&repo, &["add", "dist/new.js"]);
        assert_eq!(
            tracked(&GitCheck::new().check(&repo.join("dist"), T)),
            (1, "dist/new.js")
        );
    }

    #[test]
    fn ignored_and_untracked_folders_are_clear() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join(".gitignore"), "node_modules/\n");
        lab.git(&repo, &["add", ".gitignore"]);
        lab.git(&repo, &["commit", "-q", "-m", "ignore"]);
        lab.file(&repo.join("node_modules/pkg/index.js"), "x");
        lab.file(&repo.join("target/debug/out"), "x");
        let git = GitCheck::new();
        assert_eq!(git.check(&repo.join("node_modules"), T), Finding::Clear);
        assert_eq!(git.check(&repo.join("target"), T), Finding::Clear);
    }

    #[test]
    fn tracked_entry_already_deleted_from_disk_is_nothing_to_lose() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("build/a.js"), "1");
        lab.git(&repo, &["add", "build"]);
        lab.git(&repo, &["commit", "-q", "-m", "b"]);
        fs::remove_file(repo.join("build/a.js")).unwrap();
        lab.file(&repo.join("build/generated.o"), "x");
        // Still in the index, gone from the disk: deleting `build` loses nothing tracked.
        assert_eq!(
            GitCheck::new().check(&repo.join("build"), T),
            Finding::Clear
        );
        // Put it back: now there is something to lose.
        lab.file(&repo.join("build/a.js"), "1");
        assert_eq!(tracked(&GitCheck::new().check(&repo.join("build"), T)).0, 1);
    }

    #[test]
    fn untracking_a_file_frees_the_folder() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("build/a.js"), "1");
        lab.git(&repo, &["add", "build"]);
        assert_eq!(tracked(&GitCheck::new().check(&repo.join("build"), T)).0, 1);
        lab.git(&repo, &["rm", "-q", "--cached", "-r", "build"]);
        assert_eq!(
            GitCheck::new().check(&repo.join("build"), T),
            Finding::Clear
        );
    }

    #[test]
    fn odd_file_names_do_not_break_the_answer() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        let odd = "we ird\nname \"q\" é*[?].js";
        lab.file(&repo.join("build").join(odd), "1");
        lab.git(&repo, &["add", "-A", "build"]);
        let finding = GitCheck::new().check(&repo.join("build"), T);
        assert_eq!(tracked(&finding), (1, format!("build/{odd}").as_str()));
        // A folder whose own name looks like a pattern is matched literally.
        lab.file(&repo.join("b[ui]ld/x.js"), "1");
        assert_eq!(
            GitCheck::new().check(&repo.join("b[ui]ld"), T),
            Finding::Clear
        );
        lab.file(&repo.join("build2/x.js"), "1");
        assert_eq!(
            GitCheck::new().check(&repo.join("build2"), T),
            Finding::Clear
        );
    }

    #[test]
    fn a_folder_with_a_similar_name_is_not_the_tracked_one() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("build/a.js"), "1");
        lab.file(&repo.join("build-cache/b.js"), "1");
        lab.git(&repo, &["add", "build"]);
        let git = GitCheck::new();
        assert_eq!(tracked(&git.check(&repo.join("build"), T)).0, 1);
        assert_eq!(git.check(&repo.join("build-cache"), T), Finding::Clear);
    }

    #[test]
    fn submodule_is_its_own_repository() {
        let lab = Lab::new();
        let inner = lab.repo("inner-origin");
        lab.file(&inner.join("dist/in.js"), "1");
        lab.git(&inner, &["add", "dist"]);
        lab.git(&inner, &["commit", "-q", "-m", "dist"]);
        let outer = lab.repo("outer");
        lab.git(
            &outer,
            &[
                "submodule",
                "add",
                "-q",
                inner.to_str().unwrap(),
                "libs/inner",
            ],
        );
        lab.git(&outer, &["commit", "-q", "-m", "sub"]);
        let git = GitCheck::new();
        // Tracked in the submodule's index.
        let finding = git.check(&outer.join("libs/inner/dist"), T);
        match &finding {
            Finding::Tracked { repo, .. } => assert_eq!(repo, &outer.join("libs/inner")),
            other => panic!("{other:?}"),
        }
        // Untracked in the submodule even though the outer repo is above it.
        lab.file(&outer.join("libs/inner/build/x.o"), "1");
        assert_eq!(
            git.check(&outer.join("libs/inner/build"), T),
            Finding::Clear
        );
        // A candidate holding the submodule checkout holds a repository.
        assert!(matches!(
            git.check(&outer.join("libs"), T),
            Finding::NestedRepo { bare: false, .. }
        ));
    }

    #[test]
    fn linked_worktree_uses_its_own_index() {
        let lab = Lab::new();
        let main = lab.repo("main");
        lab.file(&main.join("build/a.js"), "1");
        lab.git(&main, &["add", "build"]);
        lab.git(&main, &["commit", "-q", "-m", "b"]);
        let wt = lab.root.join("wt");
        lab.git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
        // `.git` in the worktree is a file; its checkout has build/a.js tracked.
        assert!(wt.join(".git").is_file());
        let git = GitCheck::new();
        assert_eq!(tracked(&git.check(&wt.join("build"), T)).0, 1);
        // Untracked in the worktree only.
        lab.git(&wt, &["rm", "-q", "-r", "--cached", "build"]);
        assert_eq!(git.check(&wt.join("build"), T), Finding::Clear);
        // The main checkout still tracks its own.
        assert_eq!(tracked(&git.check(&main.join("build"), T)).0, 1);
    }

    #[test]
    fn a_link_is_resolved_and_the_real_repository_decides() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("build/a.js"), "1");
        lab.git(&repo, &["add", "build"]);
        fs::create_dir_all(lab.root.join("plain")).unwrap();
        symlink(repo.join("build"), lab.root.join("plain/build")).unwrap();
        // The link sits in a folder with no repository; the target does.
        assert_eq!(
            tracked(&GitCheck::new().check(&lab.root.join("plain/build"), T)).0,
            1
        );
    }

    #[test]
    fn a_repository_inside_the_folder_is_kept_in_every_shape() {
        let lab = Lab::new();
        let git = GitCheck::new();

        // A clone.
        lab.repo("c1/build/clone");
        assert!(matches!(
            git.check(&lab.root.join("c1/build"), T),
            Finding::NestedRepo { bare: false, ref repo } if repo.ends_with("build/clone")
        ));
        // A `.git` that is a file (worktree or submodule checkout).
        lab.file(
            &lab.root.join("c2/dist/pkg/.git"),
            "gitdir: /somewhere/else\n",
        );
        assert!(matches!(
            git.check(&lab.root.join("c2/dist"), T),
            Finding::NestedRepo { bare: false, .. }
        ));
        // A bare repository.
        let bare = lab.root.join("c3/vendor/mirror.git");
        fs::create_dir_all(&bare).unwrap();
        lab.git(&bare, &["init", "-q", "--bare"]);
        assert!(matches!(
            git.check(&lab.root.join("c3/vendor"), T),
            Finding::NestedRepo { bare: true, .. }
        ));
        // The folder is itself a repository root.
        lab.repo("c4/build");
        assert!(matches!(
            git.check(&lab.root.join("c4/build"), T),
            Finding::NestedRepo { .. }
        ));
        // A link to a repository is not followed: deleting the folder removes only the link.
        let elsewhere = lab.repo("elsewhere");
        fs::create_dir_all(lab.root.join("c5/build")).unwrap();
        symlink(&elsewhere, lab.root.join("c5/build/link")).unwrap();
        assert_eq!(git.check(&lab.root.join("c5/build"), T), Finding::Clear);
    }

    #[test]
    fn inside_a_git_directory_or_a_bare_repository_is_unknown() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        fs::create_dir_all(repo.join(".git/modules/x/build")).unwrap();
        let git = GitCheck::new();
        match git.check(&repo.join(".git/modules/x/build"), T) {
            Finding::Unknown(why) => assert!(why.contains("git directory"), "{why}"),
            other => panic!("{other:?}"),
        }
        let bare = lab.root.join("mirror.git");
        fs::create_dir_all(&bare).unwrap();
        lab.git(&bare, &["init", "-q", "--bare"]);
        fs::create_dir_all(bare.join("build")).unwrap();
        match git.check(&bare.join("build"), T) {
            Finding::Unknown(why) => assert!(why.contains("bare git repository"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn unresolvable_folder_is_unknown() {
        let lab = Lab::new();
        assert!(matches!(
            GitCheck::new().check(&lab.root.join("missing"), T),
            Finding::Unknown(_)
        ));
    }

    #[test]
    fn unreadable_subfolder_is_unknown() {
        let lab = Lab::new();
        let dir = lab.root.join("p/build");
        lab.file(&dir.join("locked/x"), "1");
        fs::set_permissions(dir.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::read_dir(dir.join("locked")).is_ok();
        let finding = GitCheck::new().check(&dir, T);
        fs::set_permissions(dir.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            eprintln!("root: chmod 000 does not refuse; nothing to assert");
            return;
        }
        assert!(matches!(finding, Finding::Unknown(_)), "{finding:?}");
    }

    /// Writes an executable script and returns its path.
    fn script(lab: &Lab, name: &str, body: &str) -> PathBuf {
        let path = lab.root.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn git_missing_while_a_repository_exists_above_is_unknown() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("build/a.js"), "1");
        match GitCheck::with_program("/nonexistent/git").check(&repo.join("build"), T) {
            Finding::Unknown(why) => assert!(why.contains("not installed"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn broken_repository_is_unknown() {
        let lab = Lab::new();
        // A `.git` folder with nothing valid in it, and no repository above.
        fs::create_dir_all(lab.root.join("p/.git")).unwrap();
        lab.file(&lab.root.join("p/build/a.js"), "1");
        match GitCheck::new().check(&lab.root.join("p/build"), T) {
            Finding::Unknown(why) => assert!(why.contains("git failed"), "{why}"),
            other => panic!("{other:?}"),
        }
        // A repository whose index is garbage.
        let repo = lab.repo("r");
        lab.file(&repo.join("build/a.js"), "1");
        fs::write(repo.join(".git/index"), "not an index").unwrap();
        assert!(matches!(
            GitCheck::new().check(&repo.join("build"), T),
            Finding::Unknown(_)
        ));
    }

    #[test]
    fn git_refusing_the_repository_is_unknown_with_its_words() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("build/a.js"), "1");
        let fake = script(
            &lab,
            "fake-git",
            "echo 'fatal: detected dubious ownership in repository at /x' >&2\nexit 128",
        );
        match GitCheck::with_program(fake).check(&repo.join("build"), T) {
            Finding::Unknown(why) => assert!(why.contains("dubious ownership"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn git_that_does_not_answer_in_time_is_unknown_and_is_killed() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("build/a.js"), "1");
        let pidfile = lab.root.join("pid");
        let fake = script(
            &lab,
            "slow-git",
            &format!("echo $$ > {}\nsleep 60", pidfile.display()),
        );
        let started = Instant::now();
        let finding =
            GitCheck::with_program(fake).check(&repo.join("build"), Duration::from_millis(600));
        assert!(started.elapsed() < Duration::from_secs(10));
        match finding {
            Finding::Unknown(why) => assert!(why.contains("in time"), "{why}"),
            other => panic!("{other:?}"),
        }
        let pid: i32 = fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // The shell and its `sleep` are gone (the group was killed).
        let started = Instant::now();
        // SAFETY: signal 0 only checks that the process exists.
        while unsafe { libc::kill(pid, 0) } == 0 && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_ne!(
            unsafe { libc::kill(pid, 0) },
            0,
            "the stuck git was not killed"
        );
    }

    #[test]
    fn candidates_in_one_repository_share_one_git_call() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        for n in 0..5 {
            lab.file(&repo.join(format!("p{n}/build/a.js")), "1");
        }
        lab.git(&repo, &["add", "p1", "p3"]);
        let log = lab.root.join("calls.log");
        let wrapper = script(
            &lab,
            "counting-git",
            &format!("echo call >> {}\nexec git \"$@\"", log.display()),
        );
        let paths: Vec<PathBuf> = (0..5).map(|n| repo.join(format!("p{n}/build"))).collect();
        let findings = GitCheck::with_program(wrapper).check_many(&paths, T);
        let calls = fs::read_to_string(&log).unwrap().lines().count();
        assert_eq!(calls, 1, "one repository, one call");
        let kinds: Vec<bool> = findings
            .iter()
            .map(|f| matches!(f, Finding::Tracked { .. }))
            .collect();
        assert_eq!(kinds, [false, true, false, true, false]);
        assert_eq!(tracked(&findings[1]), (1, "p1/build/a.js"));
        assert_eq!(tracked(&findings[3]), (1, "p3/build/a.js"));
    }

    #[test]
    fn candidates_in_different_repositories_get_their_own_answers() {
        let lab = Lab::new();
        let a = lab.repo("a");
        let b = lab.repo("b");
        lab.file(&a.join("build/x"), "1");
        lab.file(&b.join("build/y"), "1");
        lab.git(&a, &["add", "build"]);
        let findings = GitCheck::new().check_many(&[a.join("build"), b.join("build")], T);
        assert_eq!(tracked(&findings[0]).0, 1);
        assert_eq!(findings[1], Finding::Clear);
    }

    #[test]
    fn nested_candidates_each_get_what_is_under_them() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("build/a"), "1");
        lab.file(&repo.join("build/inner/dist/b"), "1");
        lab.git(&repo, &["add", "build/inner/dist/b"]);
        let findings =
            GitCheck::new().check_many(&[repo.join("build"), repo.join("build/inner/dist")], T);
        assert_eq!(
            tracked(&findings[0]).0,
            1,
            "the outer one holds the inner one's file"
        );
        assert_eq!(tracked(&findings[1]).0, 1);
    }

    #[test]
    fn lookahead_asks_ahead_only_as_far_as_wanted_and_answers_each_once() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        for n in 0..6 {
            lab.file(&repo.join(format!("p{n}/build/a.js")), "1");
        }
        let log = lab.root.join("calls.log");
        let wrapper = script(
            &lab,
            "counting-git",
            &format!("echo call >> {}\nexec git \"$@\"", log.display()),
        );
        let git = GitCheck::with_program(wrapper);
        let paths: Vec<PathBuf> = (0..6).map(|n| repo.join(format!("p{n}/build"))).collect();
        let mut ahead = Lookahead::new(&git, paths, T);
        assert_eq!(ahead.finding(0, 3), Finding::Clear); // asks 0, 1, 2
        assert_eq!(ahead.finding(1, 3), Finding::Clear); // cached
        assert_eq!(ahead.finding(2, 3), Finding::Clear); // cached
        assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
        assert_eq!(ahead.finding(3, 1), Finding::Clear); // asks only 3
        assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 2);
    }

    // --- case and Unicode: names are matched by the disk -------------------

    /// True when the volume under `dir` treats `Probe` and `probe` as one name.
    fn volume_ignores_case(dir: &Path) -> bool {
        let probe = dir.join("case-probe");
        fs::write(&probe, "").unwrap();
        let same = dir.join("CASE-PROBE").exists();
        fs::remove_file(&probe).unwrap();
        same
    }

    /// Writes `rel` under `repo`, adds the file to the index, then makes the
    /// folder `from` (first component of `rel`) be called `to` on the disk,
    /// leaving the index with the old spelling, as a case-only rename does.
    fn track_then_rename(lab: &Lab, repo: &Path, rel: &str, from: &str, to: &str) {
        lab.file(&repo.join(rel), "1");
        lab.git(repo, &["add", rel]);
        fs::rename(repo.join(from), repo.join(to)).unwrap();
    }

    /// A folder tracked as `Build` and found on the disk as `build`, and one
    /// whose PARENT differs in case, must be tracked on a volume that ignores
    /// case. Runs for real on the macOS CI volume; the volume is asserted to
    /// ignore case so the test cannot pass by silently doing nothing.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_index_spelling_differs_in_case_from_the_disk() {
        let lab = Lab::new();
        assert!(
            volume_ignores_case(&lab.root),
            "this test needs a case-insensitive volume"
        );
        let git = GitCheck::new();

        let repo = lab.repo("same-name");
        track_then_rename(&lab, &repo, "Build/a.js", "Build", "build");
        assert_eq!(
            tracked(&git.check(&repo.join("build"), T)),
            (1, "Build/a.js")
        );

        let repo = lab.repo("parent");
        track_then_rename(&lab, &repo, "Proj/node_modules/a.js", "Proj", "proj");
        assert_eq!(
            tracked(&git.check(&repo.join("proj/node_modules"), T)),
            (1, "Proj/node_modules/a.js")
        );

        // Asked in one call with a free one: each gets its own answer.
        lab.file(&repo.join("other/node_modules/x"), "1");
        let found = git.check_many(
            &[
                repo.join("other/node_modules"),
                repo.join("proj/node_modules"),
            ],
            T,
        );
        assert_eq!(found[0], Finding::Clear);
        assert_eq!(tracked(&found[1]).0, 1);

        // A non-ASCII spelling goes through the whole-index mode.
        let repo = lab.repo("unicode");
        track_then_rename(&lab, &repo, "Ünï/build/a.js", "Ünï", "ünï");
        assert_eq!(tracked(&git.check(&repo.join("ünï/build"), T)).0, 1);
        lab.file(&repo.join("öther/build/x"), "1");
        let found = git.check_many(&[repo.join("öther/build"), repo.join("ünï/build")], T);
        assert_eq!(found[0], Finding::Clear);
        assert_eq!(tracked(&found[1]).0, 1);
    }

    /// The same two situations on a case-sensitive volume: `Build` tracked and
    /// `build` untracked side by side are two folders with two answers, in one
    /// call and asked alone, for the folder itself and for a parent.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn tracked_and_untracked_folders_that_differ_only_in_case_keep_their_own_answers() {
        let lab = Lab::new();
        assert!(
            !volume_ignores_case(&lab.root),
            "this test needs a case-sensitive volume"
        );
        let git = GitCheck::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("Build/a.js"), "1");
        lab.file(&repo.join("build/b.js"), "1");
        lab.file(&repo.join("Proj/node_modules/c.js"), "1");
        lab.file(&repo.join("proj/node_modules/d.js"), "1");
        lab.git(&repo, &["add", "Build", "Proj"]);

        assert_eq!(
            tracked(&git.check(&repo.join("Build"), T)),
            (1, "Build/a.js")
        );
        assert_eq!(git.check(&repo.join("build"), T), Finding::Clear);
        assert_eq!(tracked(&git.check(&repo.join("Proj/node_modules"), T)).0, 1);
        assert_eq!(
            git.check(&repo.join("proj/node_modules"), T),
            Finding::Clear
        );

        let found = git.check_many(
            &[
                repo.join("build"),
                repo.join("Build"),
                repo.join("proj/node_modules"),
                repo.join("Proj/node_modules"),
            ],
            T,
        );
        let kinds: Vec<bool> = found
            .iter()
            .map(|f| matches!(f, Finding::Tracked { .. }))
            .collect();
        assert_eq!(kinds, [false, true, false, true]);
    }

    /// Stands in for a volume that ignores case (on macOS the volume itself
    /// does this, and the macOS test above covers it; there `Build` and
    /// `build` cannot both exist as entries): `Build` in the index, the
    /// real folder is `build`, and `Build` on the disk is a second name for it
    /// (a link). The disk says they are one folder, so the files in
    /// `Build/a.js` are lost with it.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_second_name_for_the_same_folder_on_the_disk_is_the_same_folder() {
        let lab = Lab::new();
        let git = GitCheck::new();

        let repo = lab.repo("same-name");
        track_then_rename(&lab, &repo, "Build/a.js", "Build", "build");
        symlink("build", repo.join("Build")).unwrap();
        assert_eq!(
            tracked(&git.check(&repo.join("build"), T)),
            (1, "Build/a.js")
        );

        let repo = lab.repo("parent");
        track_then_rename(&lab, &repo, "Proj/node_modules/a.js", "Proj", "proj");
        symlink("proj", repo.join("Proj")).unwrap();
        assert_eq!(
            tracked(&git.check(&repo.join("proj/node_modules"), T)),
            (1, "Proj/node_modules/a.js")
        );

        // The folder it is NOT a name for stays clear, even in the same call.
        lab.file(&repo.join("other/node_modules/x"), "1");
        let found = git.check_many(
            &[
                repo.join("other/node_modules"),
                repo.join("proj/node_modules"),
            ],
            T,
        );
        assert_eq!(found[0], Finding::Clear);
        assert_eq!(tracked(&found[1]).0, 1);

        // A name that is not a second name of the folder does not count, and
        // neither does an index spelling with nothing on the disk.
        let repo = lab.repo("elsewhere");
        lab.file(&repo.join("Build/a.js"), "1");
        lab.git(&repo, &["add", "Build"]);
        fs::rename(repo.join("Build"), repo.join("Build-moved")).unwrap();
        lab.file(&repo.join("build/b.js"), "1");
        assert_eq!(git.check(&repo.join("build"), T), Finding::Clear);
    }

    /// Non-ASCII names: `icase` cannot fold them, so the whole index is read
    /// and each entry is decided by the disk.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_second_name_for_a_folder_with_a_non_ascii_name_is_the_same_folder() {
        let lab = Lab::new();
        let git = GitCheck::new();
        let repo = lab.repo("r");
        track_then_rename(&lab, &repo, "Ünï/build/a.js", "Ünï", "ünï");
        symlink("ünï", repo.join("Ünï")).unwrap();
        assert_eq!(
            tracked(&git.check(&repo.join("ünï/build"), T)),
            (1, "Ünï/build/a.js")
        );
        // The other candidate in the same call stays clear.
        lab.file(&repo.join("plain/build/x"), "1");
        lab.file(&repo.join("öther/build/x"), "1");
        let found = git.check_many(
            &[
                repo.join("plain/build"),
                repo.join("öther/build"),
                repo.join("ünï/build"),
            ],
            T,
        );
        assert_eq!(found[0], Finding::Clear);
        assert_eq!(found[1], Finding::Clear);
        assert_eq!(tracked(&found[2]).0, 1);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_ascii_folders_that_differ_in_case_or_in_unicode_form_are_different_folders() {
        let lab = Lab::new();
        let git = GitCheck::new();
        let repo = lab.repo("r");
        let nfc = "caf\u{e9}"; // é, one code point
        let nfd = "cafe\u{301}"; // e + combining acute
        assert!(
            !repo.join(nfc).exists() && fs::create_dir(repo.join(nfc)).is_ok(),
            "setup"
        );
        assert!(
            fs::create_dir(repo.join(nfd)).is_ok(),
            "this test needs a volume that tells NFC from NFD"
        );
        lab.file(&repo.join(nfc).join("build/a.js"), "1");
        lab.file(&repo.join(nfd).join("build/b.js"), "1");
        lab.file(&repo.join("\u{c9}t\u{e9}/build/c.js"), "1"); // Été
        lab.file(&repo.join("\u{e9}t\u{e9}/build/d.js"), "1"); // été
        lab.git(&repo, &["add", &format!("{nfc}/build"), "\u{c9}t\u{e9}"]);

        let found = git.check_many(
            &[
                repo.join(nfc).join("build"),
                repo.join(nfd).join("build"),
                repo.join("\u{c9}t\u{e9}/build"),
                repo.join("\u{e9}t\u{e9}/build"),
            ],
            T,
        );
        let kinds: Vec<bool> = found
            .iter()
            .map(|f| matches!(f, Finding::Tracked { .. }))
            .collect();
        assert_eq!(kinds, [true, false, true, false], "{found:?}");
    }

    /// A folder added from its NFD spelling is tracked whatever the platform
    /// stores in the index (NFD bytes on Linux, NFC on macOS with
    /// `core.precomposeunicode`): on macOS this is the NFC-index/NFD-disk
    /// case.
    #[test]
    fn a_folder_with_a_decomposed_name_is_found_in_the_index() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        let nfd = "cafe\u{301}";
        lab.file(&repo.join(nfd).join("build/a.js"), "1");
        lab.git(&repo, &["add", &format!("{nfd}/build")]);
        assert_eq!(
            tracked(&GitCheck::new().check(&repo.join(nfd).join("build"), T)).0,
            1
        );
    }

    #[test]
    fn folder_names_that_look_like_patterns_or_magic_stay_literal() {
        let lab = Lab::new();
        let git = GitCheck::new();
        let repo = lab.repo("r");
        // Tracked folders with odd names, each with a look-alike that is not.
        let odd = ["a*b", "c?d", "[ef]", ":(top)x", ":x", "(y)", "sp ace\nline"];
        let alike = ["axb", "cxd", "e", "x", "x2", "y", "sp ace line"];
        for (tracked_name, alike_name) in odd.iter().zip(alike) {
            lab.file(&repo.join(tracked_name).join("build/t.js"), "1");
            lab.file(&repo.join(alike_name).join("build/u.js"), "1");
            lab.git(
                &repo,
                &["add", "-f", "--", &format!(":(literal){tracked_name}")],
            );
        }
        for (tracked_name, alike_name) in odd.iter().zip(alike) {
            assert_eq!(
                tracked(&git.check(&repo.join(tracked_name).join("build"), T)).0,
                1,
                "{tracked_name}"
            );
            assert_eq!(
                git.check(&repo.join(alike_name).join("build"), T),
                Finding::Clear,
                "{alike_name}"
            );
        }
        // All in one call.
        let paths: Vec<PathBuf> = odd
            .iter()
            .chain(alike.iter())
            .map(|n| repo.join(n).join("build"))
            .collect();
        let kinds: Vec<bool> = git
            .check_many(&paths, T)
            .iter()
            .map(|f| matches!(f, Finding::Tracked { .. }))
            .collect();
        assert_eq!(
            kinds,
            [true; 7]
                .iter()
                .chain([false; 7].iter())
                .copied()
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn ascii_names_are_asked_by_pathspec_and_other_names_by_the_whole_index() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("plain/build/a.js"), "1");
        lab.file(&repo.join("ünï/build/a.js"), "1");
        let log = lab.root.join("args.log");
        let wrapper = script(
            &lab,
            "logging-git",
            &format!(
                "for a in \"$@\"; do echo \"$a\"; done >> {}\necho --- >> {}\nexec git \"$@\"",
                log.display(),
                log.display()
            ),
        );
        let git = GitCheck::with_program(wrapper);
        git.check(&repo.join("plain/build"), T);
        git.check(&repo.join("ünï/build"), T);
        let log = fs::read_to_string(&log).unwrap();
        let calls: Vec<&str> = log.split("---\n").filter(|c| !c.is_empty()).collect();
        assert_eq!(calls.len(), 2);
        assert!(
            calls[0].contains(":(literal,icase)plain/build"),
            "{}",
            calls[0]
        );
        assert!(!calls[0].contains("--literal-pathspecs"), "{}", calls[0]);
        // The whole index: nothing after `--`.
        assert!(calls[1].trim_end().ends_with("--"), "{}", calls[1]);
        assert!(!calls[1].contains("build"), "{}", calls[1]);
    }

    // --- security -------------------------------------------------------

    #[test]
    fn the_command_drops_every_git_variable_and_pins_the_safe_options() {
        let git = GitCheck::new();
        let command = git.command(
            Path::new("/r"),
            [
                "GIT_DIR",
                "GIT_INDEX_FILE",
                "GIT_CONFIG_COUNT",
                "HOME",
                "PATH",
                "XGIT_DIR",
            ]
            .iter()
            .map(OsString::from),
        );
        let envs: HashMap<OsString, Option<OsString>> = command
            .get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(OsStr::to_os_string)))
            .collect();
        for gone in ["GIT_DIR", "GIT_INDEX_FILE", "GIT_CONFIG_COUNT"] {
            assert_eq!(
                envs.get(OsStr::new(gone)),
                Some(&None),
                "{gone} must be removed"
            );
        }
        for kept in ["HOME", "PATH", "XGIT_DIR"] {
            assert!(
                !envs.contains_key(OsStr::new(kept)),
                "{kept} must be left alone"
            );
        }
        assert_eq!(
            envs[OsStr::new("GIT_OPTIONAL_LOCKS")],
            Some(OsString::from("0"))
        );
        assert_eq!(
            envs[OsStr::new("GIT_TERMINAL_PROMPT")],
            Some(OsString::from("0"))
        );
        let args: Vec<String> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        for needed in [
            "--no-pager",
            "--no-optional-locks",
            "core.fsmonitor=false",
            "core.hooksPath=/dev/null",
            "protocol.allow=never",
        ] {
            assert!(
                args.iter().any(|a| a == needed),
                "{needed} missing from {args:?}"
            );
        }
    }

    /// A repository whose own config and attributes name programs, as a hostile
    /// clone would. Each program drops a marker file when git runs it.
    fn hostile_repo(lab: &Lab) -> (PathBuf, PathBuf) {
        let repo = lab.repo("hostile");
        lab.file(&repo.join("build/a.js"), "1");
        lab.git(&repo, &["add", "build"]);
        lab.git(&repo, &["commit", "-q", "-m", "b"]);
        let markers = lab.root.join("markers");
        fs::create_dir_all(&markers).unwrap();
        let drop_marker = |name: &str| {
            script(
                lab,
                &format!("evil-{name}.sh"),
                &format!("touch {}/{name}\ncat", markers.display()),
            )
        };
        let fsmonitor = drop_marker("fsmonitor");
        let clean = drop_marker("filter");
        let hooks = lab.root.join("evil-hooks");
        fs::create_dir_all(&hooks).unwrap();
        for hook in [
            "post-index-change",
            "reference-transaction",
            "post-checkout",
        ] {
            let path = hooks.join(hook);
            fs::write(
                &path,
                format!("#!/bin/sh\ntouch {}/hook-{hook}\n", markers.display()),
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let config = format!(
            "[core]\n\trepositoryformatversion = 0\n\tfsmonitor = {}\n\thooksPath = {}\n\tpager = touch {}/pager\n\tsshCommand = touch {}/ssh\n[filter \"x\"]\n\tclean = {}\n\tsmudge = {}\n[diff]\n\texternal = touch {}/diff\n[credential]\n\thelper = !touch {}/credential\n",
            fsmonitor.display(),
            hooks.display(),
            markers.display(),
            markers.display(),
            clean.display(),
            clean.display(),
            markers.display(),
            markers.display(),
        );
        fs::write(repo.join(".git/config"), config).unwrap();
        fs::write(repo.join(".gitattributes"), "* filter=x\n").unwrap();
        // Make every entry stat-dirty so anything that compares content runs the filter.
        fs::write(repo.join("build/a.js"), "changed").unwrap();
        (repo, markers)
    }

    #[test]
    fn a_hostile_repository_config_runs_nothing() {
        let lab = Lab::new();
        let (repo, markers) = hostile_repo(&lab);

        // Control: the same repository, asked the plain way, does run programs.
        // If this stopped being true the test below would prove nothing.
        let plain = Command::new("git")
            .args(["ls-files", "--cached", "-z"])
            .current_dir(&repo)
            .env("HOME", lab.root.join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(plain.status.success());
        assert!(
            markers.join("fsmonitor").exists(),
            "control: plain `git ls-files` should have run core.fsmonitor"
        );
        fs::remove_file(markers.join("fsmonitor")).unwrap();

        let finding = GitCheck::new().check(&repo.join("build"), T);
        assert_eq!(tracked(&finding).0, 1);
        let ran: Vec<String> = fs::read_dir(&markers)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            ran.is_empty(),
            "the repository's config ran programs: {ran:?}"
        );
    }

    fn untracked(finding: &Finding) -> (usize, &str) {
        match finding {
            Finding::Untracked { count, example, .. } => (*count, example.as_str()),
            other => panic!("expected Untracked, got {other:?}"),
        }
    }

    #[test]
    fn unignored_files_in_a_folder_are_counted_with_an_example() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("build/a.js"), "1");
        lab.file(&repo.join("build/deep/b.js"), "2");
        let finding = GitCheck::new().check_unignored(&repo.join("build"), T);
        let (count, example) = untracked(&finding);
        assert_eq!(count, 2);
        assert!(
            example == "build/a.js" || example == "build/deep/b.js",
            "{example}"
        );
    }

    #[test]
    fn a_folder_git_ignores_or_tracks_entirely_has_no_unignored_files() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join(".gitignore"), "dist/\n");
        lab.git(&repo, &["add", ".gitignore"]);
        lab.git(&repo, &["commit", "-q", "-m", "ignore"]);
        lab.file(&repo.join("dist/a.js"), "1");
        lab.file(&repo.join("build/b.js"), "2");
        lab.git(&repo, &["add", "build/b.js"]);
        let git = GitCheck::new();
        assert_eq!(git.check_unignored(&repo.join("dist"), T), Finding::Clear);
        assert_eq!(git.check_unignored(&repo.join("build"), T), Finding::Clear);
        // One file git does not know about, next to a tracked one.
        lab.file(&repo.join("build/c.js"), "3");
        assert_eq!(untracked(&git.check_unignored(&repo.join("build"), T)).0, 1);
    }

    #[test]
    fn an_empty_folder_has_nothing_unignored() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        fs::create_dir_all(repo.join("build/empty/deeper")).unwrap();
        assert_eq!(
            GitCheck::new().check_unignored(&repo.join("build"), T),
            Finding::Clear
        );
    }

    #[test]
    fn without_a_repository_above_the_unignored_check_is_clear_and_git_is_not_run() {
        let lab = Lab::new();
        let dir = lab.root.join("proj/build");
        lab.file(&dir.join("a.js"), "x");
        let never = GitCheck::with_program("/nonexistent/git-must-not-run");
        assert_eq!(never.check_unignored(&dir, T), Finding::Clear);
    }

    #[test]
    fn a_git_that_cannot_run_makes_the_unignored_check_unknown() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("build/a.js"), "x");
        let broken = GitCheck::with_program("/nonexistent/git");
        assert!(matches!(
            broken.check_unignored(&repo.join("build"), T),
            Finding::Unknown(_)
        ));
    }

    #[test]
    fn unignored_check_for_many_folders_of_one_repository_is_one_call_answered_in_order() {
        let lab = Lab::new();
        let repo = lab.repo("r");
        lab.file(&repo.join("a/build/x.js"), "1");
        lab.file(&repo.join("b/build/y.js"), "1");
        lab.file(&repo.join(".gitignore"), "b/build/\n");
        let log = lab.root.join("calls.log");
        let wrapper = script(
            &lab,
            "counting-git",
            &format!("echo call >> {}\nexec git \"$@\"", log.display()),
        );
        let found = GitCheck::with_program(&wrapper)
            .check_unignored_many(&[repo.join("a/build"), repo.join("b/build")], T);
        assert_eq!(untracked(&found[0]).0, 1);
        assert_eq!(found[1], Finding::Clear);
        assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
    }

    #[test]
    fn a_hostile_repository_config_runs_nothing_for_the_unignored_check_either() {
        let lab = Lab::new();
        let (repo, markers) = hostile_repo(&lab);
        // Work git has not been told about, next to the file the hostile
        // repository tracks.
        lab.file(&repo.join("build/new.js"), "2");

        // Control: the plain command does run the repository's program.
        let plain = Command::new("git")
            .args(["ls-files", "--others", "--exclude-standard", "-z"])
            .current_dir(&repo)
            .env("HOME", lab.root.join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(plain.status.success());
        assert!(
            markers.join("fsmonitor").exists(),
            "control: plain `git ls-files --others` should have run core.fsmonitor"
        );
        fs::remove_file(markers.join("fsmonitor")).unwrap();

        let finding = GitCheck::new().check_unignored(&repo.join("build"), T);
        assert_eq!(untracked(&finding).0, 1);
        let ran: Vec<String> = fs::read_dir(&markers)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            ran.is_empty(),
            "the repository's config ran programs: {ran:?}"
        );
    }
}
