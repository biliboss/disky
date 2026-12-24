//! Reasons `disky cleanup` keeps a path it would otherwise delete or move.
//!
//! Checks about *where a delete would land* live in [`check`]; the check about
//! *who is using the folder* is [`from_usage`], which turns the answer of
//! [`crate::in_use`] into a reason. Cleanup runs both when it lists candidates
//! (links first, then in use) and again right before each delete or move (see
//! [`crate::cleanup::apply`]), because the tree and the running processes can
//! change in between. A path that fails a check is *kept*: it is reported in a
//! separate list with a machine-readable [`KeepReason`] and is never counted
//! in the byte totals.
//!
//! Adding a reason means adding a [`KeepReason`] variant and one more test in
//! [`check_with`] (or for [`from_usage`]); the listing, the apply step, the
//! JSON and the table pick it up from there.

use crate::git_check::Finding;
use crate::ignore::{ExcludeHit, Exclusions, FolderCache, Relation};
use crate::in_use::Usage;
use crate::rebuild::Label;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Component, Path, PathBuf};

/// Why a path was kept. Serialised as `snake_case`; agents dispatch on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepReason {
    /// A symlink on the way to the path leads to a different volume than the
    /// folder holding the link. Deleting would reach into that other volume.
    LinkToOtherVolume,
    /// The path itself is a symlink that stays on the same volume. Deleting
    /// or moving it would only remove the link, so nothing would be freed and
    /// the reported bytes would be wrong. (A link in a folder *above* the
    /// path is fine: the delete lands on the real folder.)
    PathIsLink,
    /// The path, or a link on the way to it, could not be read or resolved
    /// (missing, dangling link, permission denied, link loop). Kept because
    /// nothing can be said about where a delete would land.
    Unresolvable,
    /// Between listing and delete the path started going through a different
    /// link, or the same link now leads somewhere else.
    ChangedSinceListing,
    /// The snapshot holds a relative path (an old scan of `.` or `proj`), which
    /// names a different folder depending on where cleanup runs. Never touched:
    /// scan again.
    RelativePath,
    /// The user asked to leave it alone: the path, a folder above it, or a
    /// folder inside it matches a `.diskyignore` pattern or an `--exclude`
    /// flag. (Deleting a folder that holds an excluded one would delete that
    /// one too.)
    Excluded,
    /// A running process has a file open, its working directory, its
    /// executable or a mapped file inside the path. Deleting it would break
    /// that process. The detail names up to three of them.
    InUse,
    /// Whether a process uses the path could not be determined (the process
    /// table could not be read in time, or the path could not be resolved).
    /// Kept: only a positive "nothing found" lets a delete go on.
    InUseUnknown,
    /// Nothing on disk shows that a tool rebuilds the folder (label `unknown`):
    /// no lockfile, no marker, or doubt. See [`crate::rebuild`].
    UnknownOrigin,
    /// The folder holds something no tool rebuilds (label `gone_for_ever`): a
    /// `.pyc` whose source is gone, a Gradle user home, a `.env` or database
    /// inside. See [`crate::rebuild`].
    NotRebuildable,
    /// Files under the path are tracked by git (in the index of the repository
    /// that contains it, and still on disk), or a git repository lives inside
    /// it. Deleting it would lose work that may exist nowhere else.
    GitTracked,
    /// Whether git tracks anything under the path could not be determined
    /// (git missing, broken repository, refused, timed out, ...).
    GitUnknown,
}

impl KeepReason {
    /// Every reason, in the order `disky schema` lists them.
    pub const ALL: [KeepReason; 12] = [
        KeepReason::LinkToOtherVolume,
        KeepReason::PathIsLink,
        KeepReason::Unresolvable,
        KeepReason::ChangedSinceListing,
        KeepReason::RelativePath,
        KeepReason::Excluded,
        KeepReason::InUse,
        KeepReason::InUseUnknown,
        KeepReason::UnknownOrigin,
        KeepReason::NotRebuildable,
        KeepReason::GitTracked,
        KeepReason::GitUnknown,
    ];

    /// The reason is about WHERE the path is, so it holds for everything inside
    /// it too: nothing in a kept folder of this kind can be a candidate. Any
    /// other reason is about the folder itself (what it is, who uses it, what
    /// git tracks in it), and a folder inside it can still pass every check.
    pub fn holds_for_everything_inside(self) -> bool {
        matches!(
            self,
            KeepReason::LinkToOtherVolume
                | KeepReason::PathIsLink
                | KeepReason::ChangedSinceListing
                | KeepReason::RelativePath
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            KeepReason::LinkToOtherVolume => "link_to_other_volume",
            KeepReason::PathIsLink => "path_is_link",
            KeepReason::Unresolvable => "unresolvable",
            KeepReason::ChangedSinceListing => "changed_since_listing",
            KeepReason::RelativePath => "relative_path",
            KeepReason::Excluded => "excluded",
            KeepReason::InUse => "in_use",
            KeepReason::InUseUnknown => "in_use_unknown",
            KeepReason::UnknownOrigin => "unknown_origin",
            KeepReason::NotRebuildable => "not_rebuildable",
            KeepReason::GitTracked => "git_tracked",
            KeepReason::GitUnknown => "git_unknown",
        }
    }
}

/// A path cleanup left alone, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    pub path: String,
    pub reason: KeepReason,
    /// One sentence for a human.
    pub detail: String,
    /// The symlink on the way to `path`, when the reason involves one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Where `path` really is, when it could be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub real_path: Option<String>,
    /// Mount point of the volume holding `real_path` (the best guess: the
    /// topmost folder on the same device), or `real_path` itself if unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// For `excluded`: the pattern as written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// For `excluded`: the `.diskyignore` file, or `--exclude`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// For `unknown_origin` (`unknown`) and `not_rebuildable` (`gone_for_ever`):
    /// what cleanup knows about how the folder came to be.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<Label>,
}

impl Kept {
    /// A path left alone because nothing reliable can be said about it.
    pub fn unresolvable(path: &str, detail: String) -> Self {
        Kept::new(path, KeepReason::Unresolvable, detail)
    }

    pub(crate) fn new(path: &str, reason: KeepReason, detail: String) -> Self {
        Kept {
            path: path.to_string(),
            reason,
            detail,
            link: None,
            real_path: None,
            volume: None,
            pattern: None,
            source: None,
            label: None,
        }
    }
}

/// A symlink on the way to a candidate that stays on the same volume.
/// Allowed, but reported so nobody is surprised where the delete lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Via {
    /// The outermost symlink on the way to the path.
    pub link: String,
    /// Where the whole path really is.
    pub real_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checked {
    /// Safe to delete or move. `via` is set when a same-volume link is involved.
    Clear {
        via: Option<Via>,
    },
    Keep(Kept),
}

/// Device number of the filesystem holding a path (`st_dev`, following links).
pub type DeviceOf<'a> = dyn Fn(&Path) -> io::Result<u64> + 'a;

#[cfg(unix)]
pub fn os_device(path: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map(|m| m.dev())
}

/// Run every check on one candidate against the real filesystem.
pub fn check(path: &str) -> Checked {
    check_with(path, &os_device)
}

/// [`check`] with the device lookup supplied, so tests can pretend a folder
/// is another volume.
pub fn check_with(path: &str, device_of: &DeviceOf<'_>) -> Checked {
    if !Path::new(path).is_absolute() {
        return Checked::Keep(Kept::new(
            path,
            KeepReason::RelativePath,
            format!(
                "{path} is a relative path from an old snapshot; cleanup cannot tell which folder it names (it depends on where disky runs). Scan again to get absolute paths"
            ),
        ));
    }
    match check_links(path, device_of) {
        Ok(via) => Checked::Clear { via },
        Err(kept) => Checked::Keep(kept),
    }
}

/// How many processes the `in_use` detail names before saying "and N more".
const NAMED_HOLDERS: usize = 3;

/// The reason to keep `path` given what [`crate::in_use`] found, or `None`
/// when nothing uses it. `Unknown` is kept too: it is never read as free.
pub fn from_usage(path: &str, usage: Usage) -> Option<Kept> {
    match usage {
        Usage::Free => None,
        Usage::InUse(holders) => {
            let named: Vec<String> = holders
                .iter()
                .take(NAMED_HOLDERS)
                .map(|h| h.to_string())
                .collect();
            let more = holders.len().saturating_sub(NAMED_HOLDERS);
            let who = if more > 0 {
                format!("{} and {more} more", named.join(", "))
            } else {
                named.join(", ")
            };
            Some(Kept::new(
                path,
                KeepReason::InUse,
                format!("in use by {who}; deleting it would break them"),
            ))
        }
        Usage::Unknown(why) => Some(Kept::new(
            path,
            KeepReason::InUseUnknown,
            format!("could not tell whether a process is using it: {why}"),
        )),
    }
}

/// The reason to keep `path` given what [`crate::git_check`] found, or `None`
/// when git has nothing to say about it. `Unknown` is kept too.
pub fn from_git(path: &str, finding: Finding) -> Option<Kept> {
    match finding {
        Finding::Clear => None,
        Finding::Tracked {
            count,
            example,
            repo,
        } => Some(Kept::new(
            path,
            KeepReason::GitTracked,
            format!(
                "{count} {} tracked by git in {} (for example {example}); deleting it would delete {}",
                if count == 1 { "file is" } else { "files are" },
                repo.display(),
                if count == 1 { "it" } else { "them" },
            ),
        )),
        Finding::Untracked {
            count,
            example,
            repo,
        } => {
            let mut kept = Kept::new(
                path,
                KeepReason::UnknownOrigin,
                format!(
                    "{count} {} in it that git in {} neither tracks nor ignores (for example {example}): that looks like work nobody has committed yet, not a build output; being ignored by git would not make it rebuildable either",
                    if count == 1 { "file is" } else { "files are" },
                    repo.display(),
                ),
            );
            kept.label = Some(crate::rebuild::Label::Unknown);
            Some(kept)
        }
        Finding::NestedRepo { repo, bare } => Some(Kept::new(
            path,
            KeepReason::GitTracked,
            format!(
                "contains a {}git repository at {}; its commits and changes may exist nowhere else",
                if bare { "bare " } else { "" },
                repo.display()
            ),
        )),
        Finding::Unknown(why) => Some(Kept::new(
            path,
            KeepReason::GitUnknown,
            format!("could not tell whether git tracks anything in it: {why}"),
        )),
    }
}

/// Walk every component of `path` (the path itself and each folder above it).
/// A symlink whose real location is on another device than the folder holding
/// the link keeps the path. A path with no links is never kept for this
/// reason, even when it sits on an external volume: the user scanned it
/// directly. Anything unreadable keeps the path too (fail closed).
// `Kept` is the whole answer and is returned at most once per path: boxing it
// would only add noise.
#[allow(clippy::result_large_err)]
fn check_links(path: &str, device_of: &DeviceOf<'_>) -> Result<Option<Via>, Kept> {
    let unresolvable = |detail: String| Kept::new(path, KeepReason::Unresolvable, detail);

    // `check_with` has already kept every relative path.
    let mut walked = PathBuf::new();
    let mut outermost_link: Option<PathBuf> = None;

    for component in Path::new(path).components() {
        match component {
            Component::CurDir => continue,
            Component::ParentDir => {
                // The OS resolves `..` on the real folder, not on the link.
                // Every link before this point has been checked already.
                let real = std::fs::canonicalize(&walked).map_err(|e| {
                    unresolvable(format!("cannot resolve {}: {e}", walked.display()))
                })?;
                walked = real.parent().map(Path::to_path_buf).unwrap_or(real);
                continue;
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                walked.push(component);
            }
        }

        let meta = std::fs::symlink_metadata(&walked)
            .map_err(|e| unresolvable(format!("cannot read {}: {e}", walked.display())))?;
        if !meta.file_type().is_symlink() {
            continue;
        }

        let link_real = std::fs::canonicalize(&walked).map_err(|e| {
            let mut kept =
                unresolvable(format!("link {} cannot be resolved: {e}", walked.display()));
            kept.link = Some(walked.display().to_string());
            kept
        })?;
        // macOS keeps /tmp, /var and /etc as links into /private on another
        // volume (the sealed system volume against the Data volume). They are
        // plumbing every temp folder goes through, not something the user
        // linked: let them pass without a report.
        if is_macos_system_link(&walked, &link_real) {
            continue;
        }
        let holder = walked.parent().unwrap_or(&walked);
        let (holder_dev, real_dev) = match (device_of(holder), device_of(&link_real)) {
            (Ok(h), Ok(r)) => (h, r),
            (Err(e), _) | (_, Err(e)) => {
                let mut kept = unresolvable(format!(
                    "cannot read the volume of link {}: {e}",
                    walked.display()
                ));
                kept.link = Some(walked.display().to_string());
                kept.real_path = Some(link_real.display().to_string());
                return Err(kept);
            }
        };
        if holder_dev != real_dev {
            let real_path = std::fs::canonicalize(path)
                .unwrap_or_else(|_| link_real.clone())
                .display()
                .to_string();
            let volume = volume_root(&link_real, device_of).display().to_string();
            let mut kept = Kept::new(
                path,
                KeepReason::LinkToOtherVolume,
                format!(
                    "{} is a link to another volume ({volume}); deleting would remove files there",
                    walked.display()
                ),
            );
            kept.link = Some(walked.display().to_string());
            kept.real_path = Some(real_path);
            kept.volume = Some(volume);
            return Err(kept);
        }
        outermost_link.get_or_insert_with(|| walked.clone());
    }

    // The path itself is a same-volume link (an other-volume or unreadable one
    // returned above): deleting it would only unlink it.
    let path_is_link = std::fs::symlink_metadata(&walked)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if path_is_link {
        let real_path = std::fs::canonicalize(&walked).ok();
        let mut kept = Kept::new(
            path,
            KeepReason::PathIsLink,
            format!(
                "{path} is itself a link; deleting it would only remove the link and free nothing"
            ),
        );
        kept.link = Some(walked.display().to_string());
        kept.real_path = real_path.map(|p| p.display().to_string());
        return Err(kept);
    }

    match outermost_link {
        None => Ok(None),
        Some(link) => {
            let real_path = std::fs::canonicalize(path)
                .map_err(|e| unresolvable(format!("cannot resolve {path}: {e}")))?;
            Ok(Some(Via {
                link: link.display().to_string(),
                real_path: real_path.display().to_string(),
            }))
        }
    }
}

/// `/tmp`, `/var` and `/etc` on macOS, which resolve to `/private/<same name>`.
/// Exactly these three, and only when they resolve there.
fn is_macos_system_link(link: &Path, real: &Path) -> bool {
    matches!(link.to_str(), Some("/tmp" | "/var" | "/etc"))
        && link
            .file_name()
            .map(|name| Path::new("/private").join(name))
            == Some(real.to_path_buf())
}

/// The topmost folder on the same device as `real`: its mount point, or close
/// enough to tell the user which volume it is.
fn volume_root(real: &Path, device_of: &DeviceOf<'_>) -> PathBuf {
    let Ok(dev) = device_of(real) else {
        return real.to_path_buf();
    };
    let mut top = real;
    while let Some(parent) = top.parent() {
        match device_of(parent) {
            Ok(d) if d == dev => top = parent,
            _ => break,
        }
    }
    top.to_path_buf()
}

/// What a candidate looked like when it was listed, to compare with what it
/// looks like right before the delete.
pub fn recheck(path: &str, listed_link: Option<&str>, listed_real: Option<&str>) -> Option<Kept> {
    recheck_with(path, listed_link, listed_real, &os_device)
}

pub fn recheck_with(
    path: &str,
    listed_link: Option<&str>,
    listed_real: Option<&str>,
    device_of: &DeviceOf<'_>,
) -> Option<Kept> {
    match check_with(path, device_of) {
        Checked::Keep(kept) => Some(kept),
        Checked::Clear { via } => {
            let now_link = via.as_ref().map(|v| v.link.as_str());
            let now_real = via.as_ref().map(|v| v.real_path.as_str());
            if now_link == listed_link && now_real == listed_real {
                return None;
            }
            let mut kept = Kept::new(
                path,
                KeepReason::ChangedSinceListing,
                match now_link {
                    Some(link) => format!(
                        "was listed {}, now goes through link {link}",
                        match listed_link {
                            Some(l) => format!("through link {l}"),
                            None => "with no link".to_string(),
                        }
                    ),
                    None => format!(
                        "was listed through link {}, now has no link",
                        listed_link.unwrap_or("?")
                    ),
                },
            );
            kept.link = via.as_ref().map(|v| v.link.clone());
            kept.real_path = via.map(|v| v.real_path);
            Some(kept)
        }
    }
}

/// Every name a candidate goes by, so a rule written with any of them holds:
/// the path as listed, the real path reported for a same-volume link, and the
/// canonical path (links resolved) ALWAYS, not only when a link was reported:
/// macOS `/tmp` is `/private/tmp` and `/var` is `/private/var`, and
/// `/System/Volumes/Data/Users/x` is another name of `/Users/x`
/// (see `in_use::data_volume_twin`). A path that cannot be resolved keeps only
/// the names it was given; the link and in-use checks around this one keep
/// unresolvable paths.
fn spellings(path: &str, real_path: Option<&str>, canonical: Option<&Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![PathBuf::from(path)];
    out.extend(real_path.map(PathBuf::from));
    out.extend(canonical.map(Path::to_path_buf));
    let twins: Vec<PathBuf> = out
        .iter()
        .filter_map(|p| crate::in_use::data_volume_twin(p))
        .collect();
    out.extend(twins);
    let mut seen: Vec<PathBuf> = Vec::new();
    out.retain(|p| {
        let new = !seen.contains(p);
        seen.push(p.clone());
        new
    });
    out
}

/// Looks for an excluded folder inside `candidate` in the snapshot, with the
/// rules from the folders between the scan root and the candidate (the ones
/// the precomputed list of [`Below::Listed`] does not know). `Err` keeps the
/// candidate.
pub type ExtraQuery<'a> = dyn Fn(&Exclusions, &Path) -> Result<Option<ExcludeHit>, String> + 'a;

/// Where to look for an excluded folder *inside* a candidate.
pub enum Below<'a> {
    /// At listing: the snapshot's folders that a rule of the run already
    /// matched, and a query for the rules only this candidate has.
    Listed(&'a [ExcludeHit], &'a ExtraQuery<'a>),
    /// Before a delete: walk the folders on disk, as they are now.
    OnDisk,
}

/// Is the candidate, a folder above it, or a folder inside it excluded?
/// `real_path` is where the path really is when it goes through a same-volume
/// link; every name of the candidate is checked (see [`spellings`]). Folders
/// inside the candidate count because deleting the candidate deletes them.
/// Reads the `.diskyignore` of the folders above the candidate afresh.
pub fn check_excluded(
    path: &str,
    real_path: Option<&str>,
    rules: &Exclusions,
    below: Below<'_>,
) -> Option<Kept> {
    check_excluded_cached(path, real_path, rules, &mut FolderCache::default(), below)
}

/// [`check_excluded`] reading each folder's `.diskyignore` once per `cache`:
/// the listing shares one between all its candidates.
pub fn check_excluded_cached(
    path: &str,
    real_path: Option<&str>,
    rules: &Exclusions,
    cache: &mut FolderCache,
    below: Below<'_>,
) -> Option<Kept> {
    let canonical = std::fs::canonicalize(path).ok();
    let spellings = spellings(path, real_path, canonical.as_deref());
    let applicable = match rules.applicable(&spellings, cache) {
        Ok(applicable) => applicable,
        Err(why) => {
            return Some(Kept::unresolvable(
                path,
                format!("kept because an ignore file that applies to it cannot be used: {why}"),
            ))
        }
    };
    let rules = &applicable.all;
    if rules.is_empty() {
        return None;
    }

    for p in &spellings {
        if let Some(hit) = rules.covering(p).or_else(|| rules.path_rule_inside(p)) {
            return Some(excluded(path, p, hit));
        }
    }
    let inside = match below {
        Below::Listed(dirs, extra_query) => {
            let listed = dirs
                .iter()
                .find(|d| d.matched.starts_with(path) && d.matched != Path::new(path))
                .cloned();
            if listed.is_some() || applicable.extra.is_empty() {
                listed
            } else {
                match extra_query(&applicable.extra, Path::new(path)) {
                    Ok(hit) => hit,
                    Err(why) => {
                        return Some(Kept::unresolvable(
                            path,
                            format!("cannot look inside {path} for excluded folders: {why}"),
                        ))
                    }
                }
            }
        }
        // The real folder, so a rule's folder is found whatever the spelling.
        Below::OnDisk => {
            let walked = canonical.as_deref().unwrap_or(Path::new(path));
            match rules.name_rule_inside_on_disk(walked) {
                Ok(hit) => hit,
                Err(e) => {
                    return Some(Kept::unresolvable(
                        path,
                        format!("cannot look inside {path} for excluded folders: {e}"),
                    ))
                }
            }
        }
    };
    inside.map(|hit| excluded(path, Path::new(path), hit))
}

fn excluded(path: &str, spelled: &Path, hit: ExcludeHit) -> Kept {
    let matched = hit.matched.display();
    let rule = format!("the pattern {:?} from {}", hit.pattern, hit.source);
    let via = if spelled == Path::new(path) {
        String::new()
    } else {
        format!(" (real path {})", spelled.display())
    };
    let detail = match hit.relation {
        Relation::Itself => format!("{path}{via} matches {rule}"),
        Relation::Inside => format!("{path}{via} is inside {matched}, which matches {rule}"),
        Relation::Contains => format!(
            "{path}{via} contains {matched}, which matches {rule}; deleting it would delete the excluded folder"
        ),
    };
    let mut kept = Kept::new(path, KeepReason::Excluded, detail);
    kept.pattern = Some(hit.pattern);
    kept.source = Some(hit.source);
    kept
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A temp tree with two sibling folders: `home/` (the "main" volume) and
    /// `vol2/` (a pretend second volume). Device numbers are faked: anything
    /// under `vol2` is device 2, everything else device 1.
    struct Tree {
        _tmp: tempfile::TempDir,
        root: PathBuf,
    }

    impl Tree {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(tmp.path()).unwrap();
            std::fs::create_dir_all(root.join("home")).unwrap();
            std::fs::create_dir_all(root.join("vol2/archive/proj/node_modules")).unwrap();
            Tree { _tmp: tmp, root }
        }

        fn p(&self, rel: &str) -> PathBuf {
            self.root.join(rel)
        }

        fn s(&self, rel: &str) -> String {
            self.p(rel).display().to_string()
        }

        fn device_of(&self) -> impl Fn(&Path) -> io::Result<u64> + '_ {
            move |p: &Path| {
                std::fs::metadata(p)?;
                Ok(if p.starts_with(self.p("vol2")) { 2 } else { 1 })
            }
        }
    }

    #[test]
    fn link_at_the_path_itself_to_another_volume_is_kept() {
        let t = Tree::new();
        symlink(
            t.p("vol2/archive/proj/node_modules"),
            t.p("home/node_modules"),
        )
        .unwrap();
        let dev = t.device_of();
        let path = t.s("home/node_modules");
        let Checked::Keep(kept) = check_with(&path, &dev) else {
            panic!("expected keep");
        };
        assert_eq!(kept.reason, KeepReason::LinkToOtherVolume);
        assert_eq!(kept.link.as_deref(), Some(path.as_str()));
        assert_eq!(kept.real_path, Some(t.s("vol2/archive/proj/node_modules")));
        assert_eq!(kept.volume, Some(t.s("vol2")));
    }

    #[test]
    fn link_in_a_folder_above_to_another_volume_is_kept() {
        let t = Tree::new();
        symlink(t.p("vol2/archive"), t.p("home/archive")).unwrap();
        let dev = t.device_of();
        let Checked::Keep(kept) = check_with(&t.s("home/archive/proj/node_modules"), &dev) else {
            panic!("expected keep");
        };
        assert_eq!(kept.reason, KeepReason::LinkToOtherVolume);
        assert_eq!(kept.link, Some(t.s("home/archive")));
        assert_eq!(kept.real_path, Some(t.s("vol2/archive/proj/node_modules")));
    }

    #[test]
    fn same_volume_link_is_clear_and_reports_the_real_path() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/real/proj/node_modules")).unwrap();
        symlink(t.p("home/real"), t.p("home/alias")).unwrap();
        let dev = t.device_of();
        let Checked::Clear { via: Some(via) } =
            check_with(&t.s("home/alias/proj/node_modules"), &dev)
        else {
            panic!("expected clear with a link");
        };
        assert_eq!(via.link, t.s("home/alias"));
        assert_eq!(via.real_path, t.s("home/real/proj/node_modules"));
    }

    #[test]
    fn same_volume_link_at_the_path_itself_is_kept_as_path_is_link() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/real")).unwrap();
        symlink(t.p("home/real"), t.p("home/node_modules")).unwrap();
        let dev = t.device_of();
        let path = t.s("home/node_modules");
        let Checked::Keep(kept) = check_with(&path, &dev) else {
            panic!("expected keep");
        };
        assert_eq!(kept.reason, KeepReason::PathIsLink);
        assert_eq!(kept.link.as_deref(), Some(path.as_str()));
        assert_eq!(kept.real_path, Some(t.s("home/real")));
    }

    #[test]
    fn link_above_and_link_at_the_path_itself_on_the_same_volume_is_kept_as_path_is_link() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/real/inner")).unwrap();
        symlink(t.p("home/real"), t.p("home/alias")).unwrap();
        symlink(t.p("home/real/inner"), t.p("home/real/node_modules")).unwrap();
        let dev = t.device_of();
        let Checked::Keep(kept) = check_with(&t.s("home/alias/node_modules"), &dev) else {
            panic!("expected keep");
        };
        assert_eq!(kept.reason, KeepReason::PathIsLink);
    }

    #[test]
    fn only_tmp_var_and_etc_resolving_into_private_are_system_links() {
        for name in ["tmp", "var", "etc"] {
            let link = PathBuf::from(format!("/{name}"));
            let real = PathBuf::from(format!("/private/{name}"));
            assert!(is_macos_system_link(&link, &real), "{name}");
            // A different target, or another name, is judged like any link.
            assert!(!is_macos_system_link(&link, Path::new("/Volumes/X/tmp")));
            assert!(!is_macos_system_link(
                &link,
                &PathBuf::from("/private/other")
            ));
        }
        assert!(!is_macos_system_link(
            Path::new("/home/me/tmp"),
            Path::new("/private/tmp")
        ));
        assert!(!is_macos_system_link(
            Path::new("/usr"),
            Path::new("/private/usr")
        ));
    }

    #[test]
    fn dangling_link_is_kept_as_unresolvable() {
        let t = Tree::new();
        symlink(t.p("home/nowhere"), t.p("home/node_modules")).unwrap();
        let dev = t.device_of();
        let Checked::Keep(kept) = check_with(&t.s("home/node_modules"), &dev) else {
            panic!("expected keep");
        };
        assert_eq!(kept.reason, KeepReason::Unresolvable);
        assert_eq!(kept.link, Some(t.s("home/node_modules")));
    }

    #[test]
    fn missing_path_is_kept_as_unresolvable() {
        let t = Tree::new();
        let dev = t.device_of();
        let Checked::Keep(kept) = check_with(&t.s("home/gone/node_modules"), &dev) else {
            panic!("expected keep");
        };
        assert_eq!(kept.reason, KeepReason::Unresolvable);
    }

    #[test]
    fn device_lookup_failure_is_kept_as_unresolvable() {
        let t = Tree::new();
        symlink(t.p("home"), t.p("alias")).unwrap();
        let broken = |_: &Path| -> io::Result<u64> { Err(io::Error::other("no device")) };
        let Checked::Keep(kept) = check_with(&t.s("alias"), &broken) else {
            panic!("expected keep");
        };
        assert_eq!(kept.reason, KeepReason::Unresolvable);
    }

    #[test]
    fn direct_path_on_another_volume_without_a_link_is_clear() {
        let t = Tree::new();
        let dev = t.device_of();
        assert_eq!(
            check_with(&t.s("vol2/archive/proj/node_modules"), &dev),
            Checked::Clear { via: None }
        );
    }

    #[test]
    fn link_inside_a_same_volume_link_is_judged_against_its_own_folder() {
        // home/a -> home/b (same volume), home/b/c -> vol2 (other volume).
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/b")).unwrap();
        symlink(t.p("home/b"), t.p("home/a")).unwrap();
        symlink(t.p("vol2/archive"), t.p("home/b/c")).unwrap();
        let dev = t.device_of();
        let Checked::Keep(kept) = check_with(&t.s("home/a/c/proj/node_modules"), &dev) else {
            panic!("expected keep");
        };
        assert_eq!(kept.reason, KeepReason::LinkToOtherVolume);
        assert_eq!(kept.link, Some(t.s("home/a/c")));
    }

    #[test]
    fn parent_dir_components_are_resolved_on_the_real_folder() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/x/node_modules")).unwrap();
        let dev = t.device_of();
        let path = format!("{}/home/x/../x/node_modules", t.root.display());
        assert_eq!(check_with(&path, &dev), Checked::Clear { via: None });
    }

    #[test]
    fn recheck_passes_when_nothing_changed() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/real/node_modules")).unwrap();
        symlink(t.p("home/real"), t.p("home/alias")).unwrap();
        let dev = t.device_of();
        let path = t.s("home/alias/node_modules");
        let link = t.s("home/alias");
        let real = t.s("home/real/node_modules");
        assert_eq!(recheck_with(&path, Some(&link), Some(&real), &dev), None);
        let plain = t.s("home/real/node_modules");
        assert_eq!(recheck_with(&plain, None, None, &dev), None);
    }

    #[test]
    fn recheck_reports_a_plain_folder_swapped_for_a_link_to_another_volume() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/proj/node_modules")).unwrap();
        let dev = t.device_of();
        let path = t.s("home/proj/node_modules");
        assert_eq!(recheck_with(&path, None, None, &dev), None);

        std::fs::remove_dir_all(t.p("home/proj/node_modules")).unwrap();
        symlink(t.p("vol2/archive/proj/node_modules"), &path).unwrap();
        let kept = recheck_with(&path, None, None, &dev).expect("kept after the swap");
        assert_eq!(kept.reason, KeepReason::LinkToOtherVolume);
    }

    #[test]
    fn recheck_reports_a_same_volume_link_that_now_points_elsewhere() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/one/node_modules")).unwrap();
        std::fs::create_dir_all(t.p("home/two/node_modules")).unwrap();
        symlink(t.p("home/one"), t.p("home/alias")).unwrap();
        let dev = t.device_of();
        let path = t.s("home/alias/node_modules");
        let link = t.s("home/alias");
        let listed_real = t.s("home/one/node_modules");
        assert_eq!(
            recheck_with(&path, Some(&link), Some(&listed_real), &dev),
            None
        );

        std::fs::remove_file(t.p("home/alias")).unwrap();
        symlink(t.p("home/two"), t.p("home/alias")).unwrap();
        let kept = recheck_with(&path, Some(&link), Some(&listed_real), &dev)
            .expect("kept after the retarget");
        assert_eq!(kept.reason, KeepReason::ChangedSinceListing);
        assert_eq!(kept.real_path, Some(t.s("home/two/node_modules")));
    }

    #[test]
    fn recheck_reports_a_link_that_appeared_on_the_same_volume() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/real/node_modules")).unwrap();
        symlink(t.p("home/real"), t.p("home/alias")).unwrap();
        let dev = t.device_of();
        let kept = recheck_with(&t.s("home/alias/node_modules"), None, None, &dev)
            .expect("a link that was not there at listing time");
        assert_eq!(kept.reason, KeepReason::ChangedSinceListing);
    }

    #[test]
    fn reasons_have_stable_machine_names() {
        let names: Vec<&str> = KeepReason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(
            names,
            [
                "link_to_other_volume",
                "path_is_link",
                "unresolvable",
                "changed_since_listing",
                "relative_path",
                "excluded",
                "in_use",
                "in_use_unknown",
                "unknown_origin",
                "not_rebuildable",
                "git_tracked",
                "git_unknown"
            ]
        );
        for r in KeepReason::ALL {
            assert_eq!(serde_json::to_value(r).unwrap(), r.as_str());
        }
    }

    #[test]
    fn relative_path_is_kept_whatever_exists_at_that_name_from_here() {
        let t = Tree::new();
        let dev = t.device_of();
        for rel in [
            "./proj/node_modules",
            "proj/node_modules",
            "../proj/node_modules",
            ".",
        ] {
            let Checked::Keep(kept) = check_with(rel, &dev) else {
                panic!("{rel}: expected keep");
            };
            assert_eq!(kept.reason, KeepReason::RelativePath, "{rel}");
            assert!(kept.detail.contains("Scan again"), "{}", kept.detail);
            assert_eq!(kept.path, rel);
        }
    }

    #[test]
    fn recheck_keeps_a_relative_path_too() {
        let t = Tree::new();
        let dev = t.device_of();
        let kept = recheck_with("./proj/node_modules", None, None, &dev).unwrap();
        assert_eq!(kept.reason, KeepReason::RelativePath);
    }

    // --- excluded -----------------------------------------------------------

    fn rules(t: &Tree, flags: &[&str]) -> Exclusions {
        let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
        Exclusions::load_from(Some(&t.p("home")), Some(&t.p("home")), &flags).unwrap()
    }

    #[test]
    fn candidate_that_matches_a_pattern_is_kept_with_pattern_and_source() {
        let t = Tree::new();
        let r = rules(&t, &["node_mod"]);
        let path = t.s("home/proj/node_modules");
        let kept = check_excluded(&path, None, &r, Below::OnDisk).unwrap();
        assert_eq!(kept.reason, KeepReason::Excluded);
        assert_eq!(kept.pattern.as_deref(), Some("node_mod"));
        assert_eq!(kept.source.as_deref(), Some("--exclude"));
        assert!(kept.detail.contains("node_mod") && kept.detail.contains("--exclude"));
    }

    #[test]
    fn candidate_inside_an_excluded_folder_is_kept() {
        let t = Tree::new();
        let r = rules(&t, &["Keep"]);
        let path = t.s("home/KeepStuff/proj/node_modules");
        let kept = check_excluded(&path, None, &r, Below::OnDisk).unwrap();
        assert!(kept.detail.contains("is inside"), "{}", kept.detail);
    }

    #[test]
    fn candidate_that_holds_an_excluded_folder_is_kept_on_disk_and_from_the_listing() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/proj/node_modules/pkg/Precious")).unwrap();
        let r = rules(&t, &["Precious"]);
        let path = t.s("home/proj/node_modules");
        let kept = check_excluded(&path, None, &r, Below::OnDisk).unwrap();
        assert_eq!(kept.reason, KeepReason::Excluded);
        assert!(
            kept.detail.contains("deleting it would delete"),
            "{}",
            kept.detail
        );

        let no_query = |_: &Exclusions, _: &Path| Ok(None);
        let listed = vec![r
            .name_rule_matches_dir(&t.p("home/proj/node_modules/pkg/Precious"))
            .unwrap()];
        assert!(check_excluded(&path, None, &r, Below::Listed(&listed, &no_query)).is_some());
        // A listed excluded folder elsewhere does not matter.
        let elsewhere = vec![r
            .name_rule_matches_dir(&t.p("home/other/Precious"))
            .unwrap()];
        assert!(check_excluded(&path, None, &r, Below::Listed(&elsewhere, &no_query)).is_none());
    }

    #[test]
    fn excluded_folder_under_a_candidate_is_found_through_a_same_volume_link() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/real/proj/node_modules/Precious")).unwrap();
        symlink(t.p("home/real"), t.p("home/alias")).unwrap();
        let r = rules(&t, &["Precious"]);
        let given = t.s("home/alias/proj/node_modules");
        let kept = check_excluded(&given, None, &r, Below::OnDisk).unwrap();
        assert_eq!(kept.reason, KeepReason::Excluded);
    }

    #[test]
    fn a_pattern_that_matches_only_the_real_path_keeps_the_candidate() {
        // `~/archive` is how the user reaches the folder; the rule names the
        // folder where it really is.
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/real/Vault/proj/node_modules")).unwrap();
        symlink(t.p("home/real/Vault"), t.p("home/alias")).unwrap();
        let r = rules(&t, &["Vault"]);
        let given = t.s("home/alias/proj/node_modules");
        let real = t.s("home/real/Vault/proj/node_modules");
        let kept = check_excluded(&given, Some(&real), &r, Below::OnDisk).unwrap();
        assert!(kept.detail.contains("real path"), "{}", kept.detail);
    }

    #[test]
    fn the_canonical_path_is_always_compared_even_when_no_link_was_reported() {
        // Same layout, but the caller reports no real path (macOS `/tmp` and
        // `/var` pass the link check without a `via`).
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/real/Vault/proj/node_modules")).unwrap();
        symlink(t.p("home/real/Vault"), t.p("home/alias")).unwrap();
        let by_name = rules(&t, &["Vault"]);
        let given = t.s("home/alias/proj/node_modules");
        let kept = check_excluded(&given, None, &by_name, Below::OnDisk).unwrap();
        assert_eq!(kept.reason, KeepReason::Excluded);
        assert!(kept.detail.contains("real path"), "{}", kept.detail);
        // A path rule written with the real folder holds too.
        let by_path = rules(&t, &[&t.s("home/real/Vault")]);
        assert!(check_excluded(&given, None, &by_path, Below::OnDisk).is_some());
        // And one written with the link spelling holds for the real path.
        let by_link = rules(&t, &[&t.s("home/alias")]);
        let real = t.s("home/real/Vault/proj/node_modules");
        assert!(check_excluded(&real, None, &by_link, Below::OnDisk).is_some());
    }

    #[test]
    fn a_file_between_the_scan_root_and_the_candidate_keeps_it_and_names_the_file() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/work/proj/node_modules")).unwrap();
        std::fs::create_dir_all(t.p("home/work/other/node_modules")).unwrap();
        std::fs::write(t.p("home/work/proj/.diskyignore"), "node_modules\n").unwrap();
        let r = Exclusions::load_from(Some(&t.p("home/work")), Some(&t.p("home")), &[]).unwrap();
        let kept =
            check_excluded(&t.s("home/work/proj/node_modules"), None, &r, Below::OnDisk).unwrap();
        assert_eq!(kept.reason, KeepReason::Excluded);
        assert_eq!(kept.pattern.as_deref(), Some("node_modules"));
        assert!(kept
            .source
            .as_deref()
            .unwrap()
            .ends_with("proj/.diskyignore"));
        let other = t.s("home/work/other/node_modules");
        assert!(check_excluded(&other, None, &r, Below::OnDisk).is_none());
    }

    #[test]
    fn a_broken_file_between_keeps_the_candidates_under_it_only() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/work/proj/node_modules")).unwrap();
        std::fs::create_dir_all(t.p("home/work/other/node_modules")).unwrap();
        std::fs::write(t.p("home/work/proj/.diskyignore"), "*.log\n").unwrap();
        let r = Exclusions::load_from(Some(&t.p("home/work")), Some(&t.p("home")), &[]).unwrap();
        let kept =
            check_excluded(&t.s("home/work/proj/node_modules"), None, &r, Below::OnDisk).unwrap();
        assert_eq!(kept.reason, KeepReason::Unresolvable);
        assert!(kept.detail.contains("proj/.diskyignore"), "{}", kept.detail);
        let other = t.s("home/work/other/node_modules");
        assert!(check_excluded(&other, None, &r, Below::OnDisk).is_none());
    }

    #[test]
    fn a_rule_from_a_file_between_finds_an_excluded_folder_inside_in_the_listing() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/work/proj/node_modules/pkg/Precious")).unwrap();
        std::fs::write(t.p("home/work/proj/.diskyignore"), "Precious\n").unwrap();
        let r = Exclusions::load_from(Some(&t.p("home/work")), Some(&t.p("home")), &[]).unwrap();
        let path = t.s("home/work/proj/node_modules");
        let found = t.p("home/work/proj/node_modules/pkg/Precious");
        // The query answers with the folder the rule matches.
        let query = |extra: &Exclusions, under: &Path| {
            assert!(under.ends_with("proj/node_modules"));
            Ok(extra.name_rule_matches_dir(&found))
        };
        let kept = check_excluded(&path, None, &r, Below::Listed(&[], &query)).unwrap();
        assert_eq!(kept.reason, KeepReason::Excluded);
        assert!(
            kept.detail.contains("deleting it would delete"),
            "{}",
            kept.detail
        );
        // A query that fails keeps the candidate.
        let failing = |_: &Exclusions, _: &Path| Err("snapshot unreadable".to_string());
        let kept = check_excluded(&path, None, &r, Below::Listed(&[], &failing)).unwrap();
        assert_eq!(kept.reason, KeepReason::Unresolvable);
    }

    /// `/System/Volumes/Data/Users/x` is another name of `/Users/x` on macOS.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_rule_spelled_on_the_data_volume_holds_for_the_usual_spelling() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/proj/node_modules")).unwrap();
        let home = std::fs::canonicalize(t.p("home")).unwrap();
        let rule = format!("/System/Volumes/Data{}", home.display());
        let r = rules(&t, &[&rule]);
        let kept = check_excluded(&t.s("home/proj/node_modules"), None, &r, Below::OnDisk);
        assert!(kept.is_some(), "{kept:?}");
    }

    #[test]
    fn a_path_rule_naming_a_file_inside_the_candidate_keeps_it_but_a_name_rule_does_not() {
        let t = Tree::new();
        std::fs::create_dir_all(t.p("home/proj/node_modules/pkg")).unwrap();
        std::fs::write(t.p("home/proj/node_modules/pkg/secrets.env"), "k=v").unwrap();
        let path = t.s("home/proj/node_modules");
        let file = t.s("home/proj/node_modules/pkg/secrets.env");
        let by_path = rules(&t, &[&file]);
        let kept = check_excluded(&path, None, &by_path, Below::OnDisk).unwrap();
        assert_eq!(kept.reason, KeepReason::Excluded);
        assert!(kept.detail.contains("secrets.env"), "{}", kept.detail);
        // Name rules look at folders only: a file called `secrets.env` is not
        // a folder the pattern names.
        let by_name = rules(&t, &["secrets.env"]);
        assert!(check_excluded(&path, None, &by_name, Below::OnDisk).is_none());
    }

    #[test]
    fn no_rules_means_nothing_is_excluded() {
        let t = Tree::new();
        let none = Exclusions::default();
        assert!(check_excluded(&t.s("home/x"), None, &none, Below::OnDisk).is_none());
    }

    #[test]
    fn unreadable_candidate_is_kept_as_unresolvable_when_looking_inside() {
        let t = Tree::new();
        let r = rules(&t, &["Precious"]);
        let kept = check_excluded(&t.s("home/missing"), None, &r, Below::OnDisk).unwrap();
        assert_eq!(kept.reason, KeepReason::Unresolvable);
    }

    mod usage {
        use super::*;
        use crate::in_use::Holder;

        fn holder(pid: u32, name: &str) -> Holder {
            Holder {
                pid,
                name: name.into(),
            }
        }

        #[test]
        fn free_keeps_nothing() {
            assert_eq!(from_usage("/p", Usage::Free), None);
        }

        #[test]
        fn in_use_names_up_to_three_processes_with_pid() {
            let kept = from_usage(
                "/p",
                Usage::InUse(vec![holder(7, "node"), holder(9, "sleep")]),
            )
            .unwrap();
            assert_eq!(kept.reason, KeepReason::InUse);
            assert_eq!(kept.path, "/p");
            assert!(
                kept.detail.contains("node (pid 7), sleep (pid 9)"),
                "{}",
                kept.detail
            );
            assert!(!kept.detail.contains("more"), "{}", kept.detail);
        }

        #[test]
        fn in_use_counts_the_processes_it_does_not_name() {
            let holders = (1..=5).map(|n| holder(n, "p")).collect();
            let kept = from_usage("/p", Usage::InUse(holders)).unwrap();
            assert!(
                kept.detail
                    .contains("p (pid 1), p (pid 2), p (pid 3) and 2 more"),
                "{}",
                kept.detail
            );
            assert!(!kept.detail.contains("pid 4"), "{}", kept.detail);
        }

        #[test]
        fn unknown_is_kept_with_its_reason() {
            let kept = from_usage("/p", Usage::Unknown("timed out".into())).unwrap();
            assert_eq!(kept.reason, KeepReason::InUseUnknown);
            assert!(kept.detail.contains("timed out"), "{}", kept.detail);
        }
    }

    mod git {
        use super::*;
        use std::path::PathBuf;

        #[test]
        fn clear_keeps_nothing() {
            assert_eq!(from_git("/p", Finding::Clear), None);
        }

        #[test]
        fn tracked_detail_has_the_count_an_example_and_the_repository() {
            let kept = from_git(
                "/r/build",
                Finding::Tracked {
                    count: 3,
                    example: "build/a.js".into(),
                    repo: PathBuf::from("/r"),
                },
            )
            .unwrap();
            assert_eq!(kept.reason, KeepReason::GitTracked);
            assert!(
                kept.detail.contains("3 files are tracked by git in /r"),
                "{}",
                kept.detail
            );
            assert!(kept.detail.contains("build/a.js"), "{}", kept.detail);
            let one = from_git(
                "/r/build",
                Finding::Tracked {
                    count: 1,
                    example: "build/a.js".into(),
                    repo: PathBuf::from("/r"),
                },
            )
            .unwrap();
            assert!(one.detail.contains("1 file is tracked"), "{}", one.detail);
        }

        #[test]
        fn nested_repository_is_git_tracked_with_a_clear_detail() {
            let kept = from_git(
                "/p/build",
                Finding::NestedRepo {
                    repo: PathBuf::from("/p/build/clone"),
                    bare: false,
                },
            )
            .unwrap();
            assert_eq!(kept.reason, KeepReason::GitTracked);
            assert!(
                kept.detail.contains("git repository at /p/build/clone"),
                "{}",
                kept.detail
            );
            assert!(kept.detail.contains("nowhere else"), "{}", kept.detail);
            let bare = from_git(
                "/p/build",
                Finding::NestedRepo {
                    repo: PathBuf::from("/p/build/m.git"),
                    bare: true,
                },
            )
            .unwrap();
            assert!(
                bare.detail.contains("bare git repository"),
                "{}",
                bare.detail
            );
        }

        #[test]
        fn unknown_is_git_unknown_with_its_reason() {
            let kept = from_git("/p", Finding::Unknown("git is not installed".into())).unwrap();
            assert_eq!(kept.reason, KeepReason::GitUnknown);
            assert!(
                kept.detail.contains("git is not installed"),
                "{}",
                kept.detail
            );
        }
    }
}
