//! `.diskyignore` loader — gitignore-style ergonomics, additive only.
//!
//! Patterns are **substring matches** against directory basenames, consistent
//! with the built-in skip list. Globs (`*`, `?`, `**`) and negation (`!`) are
//! deliberately deferred for v1.

use crate::exit::{DiskyError, ExitCode};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Built-in skip list — these directory basenames are filtered out of every
/// scan regardless of `.diskyignore` contents.
pub fn default_skip_substrings() -> Vec<String> {
    [
        "node_modules",
        "target",
        "__pycache__",
        ".next",
        "dist",
        "build",
        ".venv",
        "venv",
        ".gradle",
        ".pytest_cache",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Walk from `scan_root` up to the user's HOME (or `/`), reading any
/// `.diskyignore` files. Returns the merged additive pattern list.
///
/// The walk is bounded: it stops at HOME (when set) or at the filesystem root,
/// whichever comes first. Ancestors **above** HOME are not consulted.
pub fn load_diskyignore_chain(scan_root: &Path) -> Vec<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut patterns: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Canonicalize when possible — falls back to the literal path otherwise so
    // tests using non-existent prefixes still work.
    let mut cursor: PathBuf = scan_root
        .canonicalize()
        .unwrap_or_else(|_| scan_root.to_path_buf());

    loop {
        let candidate = cursor.join(".diskyignore");
        if let Ok(contents) = fs::read_to_string(&candidate) {
            for pat in parse(&contents) {
                if seen.insert(pat.clone()) {
                    patterns.push(pat);
                }
            }
        }

        // Stop at HOME boundary.
        if let Some(h) = home.as_ref() {
            if cursor == *h {
                break;
            }
        }

        match cursor.parent() {
            Some(p) if p != cursor => cursor = p.to_path_buf(),
            _ => break,
        }
    }

    patterns
}

/// Parse a `.diskyignore` file body. Lenient — malformed lines are dropped
/// rather than producing errors.
fn parse(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in body.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // v1: substring only. Ignore lines containing glob meta chars to make
        // a future `*`/`?` upgrade non-breaking — for now we drop them so
        // users get the loudest possible "not implemented yet" signal (no
        // accidental literal-`*` matches).
        if line.contains('*') || line.contains('?') {
            continue;
        }
        // Negation deferred — drop `!`-prefixed lines.
        if line.starts_with('!') {
            continue;
        }
        out.push(line.to_string());
    }
    out
}

/// True if `basename` should be skipped given the merged pattern list.
pub fn should_skip(basename: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| basename.contains(p))
}

// --- Exclusions for `disky cleanup` ------------------------------------------
//
// Cleanup reads the same `.diskyignore` files as the loader above (the scan
// root and every folder up to HOME) plus `$HOME/.diskyignore` even when the
// scan root is outside HOME, and the `--exclude` flags of one run. It also
// reads the `.diskyignore` of every folder BETWEEN the scan root and a
// candidate (`Exclusions::applicable`): `work/proj/.diskyignore` holds for the
// candidates under `work/proj` even when the scan started at `work`.
//
// Unlike the lenient loader, this reader fails closed. A file at the scan
// root, above it, or in HOME that cannot be read, or a line that cannot be
// honoured (a glob, a negation, a path that is neither absolute nor `~/…`),
// stops the run. A file in a folder between the root and a candidate is only
// found while checking that candidate, so a broken one keeps the candidates
// under it instead. Silently dropping a line would delete the very folder the
// user asked to keep.
//
// Pattern meaning, unchanged: a plain pattern is a substring of a directory
// basename. Added, because a line holding a `/` could never match a basename
// before: `~/Library/Caches/Foo` or `/abs/path` name one folder (and what is
// inside it); `~` stands for HOME. A trailing `/` is ignored.
//
// Scope: the rules of a file look at the folders BELOW the folder that holds
// the file, never at that folder's own name or the ones above it. This is the
// same for the root, the folders above it and the ones in between. Two cases
// where a rule looks at the whole path instead: `$HOME/.diskyignore` for a
// candidate outside HOME, and a candidate whose spelling is not under the
// file's folder in any known spelling (the over-keeping side). `--exclude`
// flags have no folder: they look at the whole path.
//
// Case: names and paths are compared without case (`Cache` keeps `cache`),
// on every platform: keeping too much is the safe side, and macOS volumes are
// case-insensitive by default. Not done: Unicode normalisation (an `é` typed
// as one character does not match `e` plus a combining accent) because it
// needs a new dependency; write the pattern as a plain ASCII part of the name.
//
// Name rules look at folders only: a name pattern that happens to match a
// FILE inside a candidate does not keep the candidate. A path rule naming a
// file inside a candidate does keep it.

use std::collections::HashMap;

/// Where a pattern came from, for messages: a file path, or this.
pub const FLAG_SOURCE: &str = "--exclude";

#[derive(Debug, Clone)]
enum RuleKind {
    /// Lowercased substring of a directory basename.
    Name(String),
    /// One folder or file, spelled as written and, when it exists, its real
    /// path (and its macOS data-volume twin).
    Path(Vec<PathBuf>),
}

#[derive(Debug, Clone)]
struct Rule {
    text: String,
    source: String,
    kind: RuleKind,
    /// The folder of the file the rule came from (lowercased, each known
    /// spelling): the rule looks below it. Empty: the whole path.
    scope: Vec<PathBuf>,
}

/// How a candidate relates to the excluded folder that matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// The candidate itself is excluded.
    Itself,
    /// The candidate is inside an excluded folder.
    Inside,
    /// An excluded folder is inside the candidate: deleting the candidate
    /// would delete it.
    Contains,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcludeHit {
    pub pattern: String,
    /// The `.diskyignore` file, or [`FLAG_SOURCE`].
    pub source: String,
    /// The excluded folder that matched.
    pub matched: PathBuf,
    pub relation: Relation,
}

/// Every exclusion in force for one cleanup run, before looking at the
/// folders between the scan root and each candidate.
#[derive(Debug, Clone, Default)]
pub struct Exclusions {
    rules: Vec<Rule>,
    scan_root: Option<PathBuf>,
    home: Option<PathBuf>,
    flags: Vec<String>,
    /// Lowercased spellings of the scan root and HOME: the walk up from a
    /// candidate stops there, because their files are already in `rules`.
    stops: Vec<PathBuf>,
}

/// The rules of the `.diskyignore` files found between the scan root and some
/// candidates, by file, so a folder shared by many candidates is read once.
#[derive(Debug, Default)]
pub struct FolderCache {
    read: HashMap<PathBuf, Result<Vec<Rule>, String>>,
}

/// The rules in force for ONE candidate.
#[derive(Debug, Clone)]
pub struct Applicable {
    /// Everything: the run's rules and the ones from folders above the candidate.
    pub all: Exclusions,
    /// Only the rules from folders between the scan root and the candidate.
    pub extra: Exclusions,
}

/// A `.diskyignore` that cannot be used.
struct FileProblem {
    /// The file could not be read (exit 3), as opposed to a line that cannot
    /// be honoured (exit 2).
    unreadable: bool,
    message: String,
}

impl FileProblem {
    fn into_error(self) -> DiskyError {
        if self.unreadable {
            DiskyError::io(format!(
                "{}; cleanup stopped and deleted nothing",
                self.message
            ))
        } else {
            DiskyError::new(ExitCode::Usage, "invalid exclude pattern", self.message)
        }
    }
}

fn invalid_flag(detail: String) -> DiskyError {
    DiskyError::new(
        ExitCode::Usage,
        "invalid exclude pattern",
        format!("{FLAG_SOURCE}: {detail}"),
    )
}

/// The path with every letter lowercased, for comparing without case.
fn fold(path: &Path) -> PathBuf {
    PathBuf::from(path.to_string_lossy().to_lowercase())
}

/// A folder and its other spellings (real path, macOS data-volume twin),
/// lowercased.
fn spellings_of(folder: &Path) -> Vec<PathBuf> {
    let mut all = vec![folder.to_path_buf()];
    all.extend(fs::canonicalize(folder).ok());
    let twins: Vec<PathBuf> = all
        .iter()
        .filter_map(|p| crate::in_use::data_volume_twin(p))
        .collect();
    all.extend(twins);
    let mut folded: Vec<PathBuf> = Vec::new();
    for p in all {
        let f = fold(&p);
        if !folded.contains(&f) {
            folded.push(f);
        }
    }
    folded
}

impl Exclusions {
    /// Files from the scan root up to HOME (and `$HOME/.diskyignore`), then
    /// `flags`. `HOME` comes from the environment.
    pub fn load(scan_root: Option<&Path>, flags: &[String]) -> Result<Self, DiskyError> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::load_from(scan_root, home.as_deref(), flags)
    }

    /// [`Exclusions::load`] with HOME given, so tests need not touch the
    /// process environment.
    pub fn load_from(
        scan_root: Option<&Path>,
        home: Option<&Path>,
        flags: &[String],
    ) -> Result<Self, DiskyError> {
        let mut rules = Vec::new();
        for file in ignore_files(scan_root, home) {
            rules.extend(parse_file(&file, home).map_err(FileProblem::into_error)?);
        }
        for flag in flags {
            let text = flag.trim();
            if text.is_empty() || text.starts_with('#') {
                return Err(invalid_flag(format!("{flag:?} is not a pattern")));
            }
            rules.push(Rule::parse(text, FLAG_SOURCE, home, Vec::new()).map_err(invalid_flag)?);
        }
        let stops = scan_root
            .into_iter()
            .chain(home)
            .flat_map(spellings_of)
            .collect();
        Ok(Exclusions {
            rules,
            scan_root: scan_root.map(Path::to_path_buf),
            home: home.map(Path::to_path_buf),
            flags: flags.to_vec(),
            stops,
        })
    }

    /// Read everything again: a `.diskyignore` may have appeared or changed
    /// since this value was made.
    pub fn reload(&self) -> Result<Self, DiskyError> {
        Self::load_from(self.scan_root.as_deref(), self.home.as_deref(), &self.flags)
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Every rule of the run as `(pattern as written, source)`, in the order
    /// they were read: the `.diskyignore` files, then the `--exclude` flags
    /// (source `--exclude`). Files between the scan root and a candidate are
    /// not here: they are read per candidate.
    pub fn in_force(&self) -> Vec<(String, String)> {
        self.rules
            .iter()
            .map(|r| (r.text.clone(), r.source.clone()))
            .collect()
    }

    /// Does any rule name a folder by a part of its name?
    pub fn has_name_rules(&self) -> bool {
        self.rules
            .iter()
            .any(|r| matches!(r.kind, RuleKind::Name(_)))
    }

    /// The rules in force for a candidate known by `spellings`: the run's
    /// rules plus the `.diskyignore` of every folder above the candidate,
    /// from its own folder up to (not including) the scan root, in each
    /// spelling. `Err` names the file that cannot be used; the caller keeps
    /// the candidate. Reads each file once per `cache`.
    pub fn applicable(
        &self,
        spellings: &[PathBuf],
        cache: &mut FolderCache,
    ) -> Result<Applicable, String> {
        let mut extra = Vec::new();
        if self.scan_root.is_some() || self.home.is_some() {
            let mut folders: Vec<&Path> = Vec::new();
            for spelling in spellings {
                for folder in spelling.ancestors().skip(1) {
                    if folder.parent().is_none() || self.stops.contains(&fold(folder)) {
                        break;
                    }
                    if !folders.contains(&folder) {
                        folders.push(folder);
                    }
                }
            }
            for folder in folders {
                let file = folder.join(".diskyignore");
                let read = cache.read.entry(file.clone()).or_insert_with(|| {
                    parse_file(&file, self.home.as_deref()).map_err(|p| p.message)
                });
                match read {
                    Ok(rules) => extra.extend(rules.iter().cloned()),
                    Err(message) => return Err(message.clone()),
                }
            }
        }
        let only_extra = Exclusions {
            rules: extra,
            ..Exclusions::default()
        };
        let mut all = self.clone();
        all.rules.extend(only_extra.rules.iter().cloned());
        Ok(Applicable {
            all,
            extra: only_extra,
        })
    }

    /// The candidate itself, or a folder above it, is excluded.
    pub fn covering(&self, path: &Path) -> Option<ExcludeHit> {
        let skips: Vec<usize> = self.rules.iter().map(|r| r.skip(path)).collect();
        let folded_path = fold(path);
        let mut prefix = PathBuf::new();
        for (index, component) in path.components().enumerate() {
            prefix.push(component);
            let Component::Normal(name) = component else {
                continue;
            };
            let name = name.to_string_lossy();
            let folded_prefix = fold(&prefix);
            for (rule, skip) in self.rules.iter().zip(&skips) {
                let hit = match &rule.kind {
                    RuleKind::Name(p) => index >= *skip && name.to_lowercase().contains(p),
                    RuleKind::Path(paths) => paths.iter().any(|q| fold(q) == folded_prefix),
                };
                if hit {
                    return Some(rule.hit(
                        &prefix,
                        if fold(&prefix) == folded_path {
                            Relation::Itself
                        } else {
                            Relation::Inside
                        },
                    ));
                }
            }
        }
        None
    }

    /// An excluded folder (or file) named by a path rule lies inside `dir`.
    pub fn path_rule_inside(&self, dir: &Path) -> Option<ExcludeHit> {
        let folded_dir = fold(dir);
        self.rules.iter().find_map(|rule| match &rule.kind {
            RuleKind::Path(paths) => paths
                .iter()
                .find(|q| {
                    let q = fold(q);
                    q.starts_with(&folded_dir) && q != folded_dir
                })
                .map(|q| rule.hit(q, Relation::Contains)),
            RuleKind::Name(_) => None,
        })
    }

    /// `dir`'s own basename matches a name rule (an excluded folder found
    /// while looking *inside* a candidate).
    pub fn name_rule_matches_dir(&self, dir: &Path) -> Option<ExcludeHit> {
        let name = dir.file_name()?.to_string_lossy().to_lowercase();
        let index = dir.components().count() - 1;
        self.rules.iter().find_map(|rule| match &rule.kind {
            RuleKind::Name(p) if index >= rule.skip(dir) && name.contains(p) => {
                Some(rule.hit(dir, Relation::Contains))
            }
            _ => None,
        })
    }

    /// Walk the folders under `dir` on disk (links are not followed) looking
    /// for one a name rule excludes. An unreadable folder is an error: the
    /// caller keeps the path.
    pub fn name_rule_inside_on_disk(&self, dir: &Path) -> std::io::Result<Option<ExcludeHit>> {
        if !self.has_name_rules() {
            return Ok(None);
        }
        let mut stack = vec![dir.to_path_buf()];
        while let Some(current) = stack.pop() {
            for entry in fs::read_dir(&current)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let path = entry.path();
                if let Some(hit) = self.name_rule_matches_dir(&path) {
                    return Ok(Some(hit));
                }
                stack.push(path);
            }
        }
        Ok(None)
    }
}

impl Rule {
    fn parse(
        line: &str,
        source: &str,
        home: Option<&Path>,
        scope: Vec<PathBuf>,
    ) -> Result<Rule, String> {
        if line.starts_with('!') {
            return Err(format!(
                "{line:?}: negation (!) is not supported; remove the line"
            ));
        }
        if line.contains('*') || line.contains('?') {
            return Err(format!(
                "{line:?}: globs (* and ?) are not supported; use a plain part of the folder name or a path"
            ));
        }
        let text = line.trim_end_matches('/');
        if text.is_empty() {
            return Err(format!("{line:?} is empty after removing the trailing /"));
        }
        let expanded = match text {
            "~" => Some(
                home.ok_or("`~` needs HOME, which is not set")?
                    .to_path_buf(),
            ),
            t if t.starts_with("~/") => {
                let home = home.ok_or("`~` needs HOME, which is not set")?;
                Some(home.join(&t[2..]))
            }
            _ => None,
        };
        let path = match expanded {
            Some(p) => Some(p),
            None if text.contains('/') => Some(PathBuf::from(text)),
            None => None,
        };
        let kind = match path {
            None => RuleKind::Name(text.to_lowercase()),
            Some(path) => {
                if !path.is_absolute() {
                    return Err(format!(
                        "{line:?}: a pattern with / must be an absolute path or start with ~/"
                    ));
                }
                if path
                    .components()
                    .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
                {
                    return Err(format!("{line:?}: . and .. are not allowed in a path"));
                }
                let mut paths = vec![path.clone()];
                if let Ok(real) = fs::canonicalize(&path) {
                    if real != path {
                        paths.push(real);
                    }
                }
                // The other spelling of a folder on the macOS data volume.
                for known in paths.clone() {
                    if let Some(twin) = crate::in_use::data_volume_twin(&known) {
                        if !paths.contains(&twin) {
                            paths.push(twin);
                        }
                    }
                }
                RuleKind::Path(paths)
            }
        };
        Ok(Rule {
            text: line.to_string(),
            source: source.to_string(),
            kind,
            scope,
        })
    }

    /// How many leading components of `path` belong to the file's folder and
    /// are not looked at. 0 when the rule looks at the whole path.
    fn skip(&self, path: &Path) -> usize {
        if self.scope.is_empty() {
            return 0;
        }
        let folded = fold(path);
        self.scope
            .iter()
            .find(|folder| folded.starts_with(folder))
            .map_or(0, |folder| folder.components().count())
    }

    fn hit(&self, matched: &Path, relation: Relation) -> ExcludeHit {
        ExcludeHit {
            pattern: self.text.clone(),
            source: self.source.clone(),
            matched: matched.to_path_buf(),
            relation,
        }
    }
}

/// The rules of one `.diskyignore`, scoped to its folder. No file is no rules.
fn parse_file(file: &Path, home: Option<&Path>) -> Result<Vec<Rule>, FileProblem> {
    let source = file.display().to_string();
    let Some(body) = read_ignore_file(file)? else {
        return Ok(Vec::new());
    };
    let scope = file.parent().map(spellings_of).unwrap_or_default();
    let mut rules = Vec::new();
    for (n, raw) in body.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        rules.push(
            Rule::parse(line, &source, home, scope.clone()).map_err(|why| FileProblem {
                unreadable: false,
                message: format!("{source} line {}: {why}", n + 1),
            })?,
        );
    }
    Ok(rules)
}

/// `.diskyignore` files in loader order (scan root first, then up to HOME),
/// then HOME's own when the walk did not pass it.
fn ignore_files(scan_root: Option<&Path>, home: Option<&Path>) -> Vec<PathBuf> {
    let home_real = home.and_then(|h| h.canonicalize().ok());
    let mut files: Vec<PathBuf> = Vec::new();
    if let Some(root) = scan_root {
        let mut cursor = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        loop {
            files.push(cursor.join(".diskyignore"));
            if home == Some(cursor.as_path()) || home_real.as_deref() == Some(cursor.as_path()) {
                break;
            }
            match cursor.parent() {
                Some(p) if p != cursor => cursor = p.to_path_buf(),
                _ => break,
            }
        }
    }
    if let Some(home) = home {
        let own = home.join(".diskyignore");
        let own_real = home_real.map(|h| h.join(".diskyignore"));
        if !files.contains(&own) && own_real.map_or(true, |r| !files.contains(&r)) {
            files.push(own);
        }
    }
    files
}

/// `Ok(None)` when there is no such file. A file that exists but cannot be
/// read (permissions, not UTF-8, a link that leads nowhere) is a problem.
fn read_ignore_file(file: &Path) -> Result<Option<String>, FileProblem> {
    let unreadable = |e: std::io::Error| FileProblem {
        unreadable: true,
        message: format!("cannot read {}: {e}", file.display()),
    };
    match fs::symlink_metadata(file) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => return Ok(None),
        Err(e) => return Err(unreadable(e)),
    }
    fs::read_to_string(file).map(Some).map_err(unreadable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn empty_dir_returns_no_patterns() {
        let dir = tempdir().unwrap();
        // Set HOME to the tempdir so the walk stops immediately.
        std::env::set_var("HOME", dir.path());
        let patterns = load_diskyignore_chain(dir.path());
        assert!(patterns.is_empty());
    }

    #[test]
    fn single_file_parsed() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join(".diskyignore"), "foo\nbar\n").unwrap();
        std::env::set_var("HOME", dir.path());
        let patterns = load_diskyignore_chain(dir.path());
        assert!(patterns.contains(&"foo".to_string()));
        assert!(patterns.contains(&"bar".to_string()));
    }

    #[test]
    fn comments_and_blanks_skipped() {
        let dir = tempdir().unwrap();
        let body = "# header\n\nfoo\n   \n# trailing\nbar\n";
        fs::write(dir.path().join(".diskyignore"), body).unwrap();
        std::env::set_var("HOME", dir.path());
        let patterns = load_diskyignore_chain(dir.path());
        assert_eq!(patterns, vec!["foo".to_string(), "bar".to_string()]);
    }

    #[test]
    fn malformed_lines_dropped_leniently() {
        // Globs / negation are not yet supported; the parser must not panic.
        let dir = tempdir().unwrap();
        let body = "*.log\n!keepme\n? maybe\nok_pattern\n";
        fs::write(dir.path().join(".diskyignore"), body).unwrap();
        std::env::set_var("HOME", dir.path());
        let patterns = load_diskyignore_chain(dir.path());
        assert_eq!(patterns, vec!["ok_pattern".to_string()]);
    }

    #[test]
    fn chain_walks_ancestors() {
        let root = tempdir().unwrap();
        let parent = root.path().join("parent");
        let child = parent.join("child");
        fs::create_dir_all(&child).unwrap();
        fs::write(parent.join(".diskyignore"), "parent_pat\n").unwrap();
        fs::write(child.join(".diskyignore"), "child_pat\n").unwrap();
        std::env::set_var("HOME", root.path());

        let patterns = load_diskyignore_chain(&child);
        assert!(patterns.contains(&"child_pat".to_string()));
        assert!(patterns.contains(&"parent_pat".to_string()));
    }

    #[test]
    fn should_skip_substring_match() {
        let patterns = vec!["foo".to_string()];
        assert!(should_skip("foo", &patterns));
        assert!(should_skip("myfoodir", &patterns));
        assert!(!should_skip("bar", &patterns));
    }

    // --- Exclusions ---------------------------------------------------------

    use crate::exit::ExitCode;

    fn canon(dir: &tempfile::TempDir) -> PathBuf {
        fs::canonicalize(dir.path()).unwrap()
    }

    fn load(root: &Path, home: &Path, flags: &[&str]) -> Result<Exclusions, DiskyError> {
        let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
        Exclusions::load_from(Some(root), Some(home), &flags)
    }

    #[test]
    fn name_rule_covers_the_folder_itself_and_what_is_inside_it() {
        let home = tempdir().unwrap();
        let h = canon(&home);
        let rules = load(&h, &h, &["Browser"]).unwrap();
        let itself = rules.covering(&h.join("p/BrowserCache")).unwrap();
        assert_eq!(itself.relation, Relation::Itself);
        assert_eq!(itself.source, FLAG_SOURCE);
        assert_eq!(itself.pattern, "Browser");
        let inside = rules
            .covering(&h.join("p/BrowserCache/x/node_modules"))
            .unwrap();
        assert_eq!(inside.relation, Relation::Inside);
        assert_eq!(inside.matched, h.join("p/BrowserCache"));
        assert!(rules.covering(&h.join("p/node_modules")).is_none());
    }

    #[test]
    fn name_rule_matches_substrings_of_basenames_only() {
        let home = tempdir().unwrap();
        let h = canon(&home);
        let rules = load(&h, &h, &["keepme"]).unwrap();
        assert!(rules.covering(&h.join("a/xx-keepme-yy/b")).is_some());
        // Not a basename match: the pattern is split over two components.
        assert!(rules.covering(&h.join("keep/me")).is_none());
    }

    #[test]
    fn files_from_scan_root_and_home_are_both_read_with_their_source() {
        let home = tempdir().unwrap();
        let h = canon(&home);
        let root = h.join("work/proj");
        fs::create_dir_all(&root).unwrap();
        fs::write(h.join(".diskyignore"), "# mine\nfrom_home\n").unwrap();
        fs::write(root.join(".diskyignore"), "from_root\n").unwrap();
        let rules = load(&root, &h, &[]).unwrap();
        let a = rules.covering(&root.join("from_home")).unwrap();
        assert_eq!(a.source, h.join(".diskyignore").display().to_string());
        let b = rules.covering(&root.join("from_root")).unwrap();
        assert_eq!(b.source, root.join(".diskyignore").display().to_string());
    }

    #[test]
    fn home_file_is_read_even_when_the_scan_root_is_outside_home() {
        let home = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let (h, o) = (canon(&home), canon(&outside));
        fs::write(h.join(".diskyignore"), "from_home\n").unwrap();
        let rules = load(&o, &h, &[]).unwrap();
        assert!(rules.covering(&o.join("x/from_home")).is_some());
    }

    #[test]
    fn tilde_pattern_names_one_folder_under_home() {
        let home = tempdir().unwrap();
        let h = canon(&home);
        let rules = load(&h, &h, &["~/Library/Caches/Browser"]).unwrap();
        let hit = rules
            .covering(&h.join("Library/Caches/Browser/profile"))
            .unwrap();
        assert_eq!(hit.relation, Relation::Inside);
        assert_eq!(hit.pattern, "~/Library/Caches/Browser");
        // Same name somewhere else is not that folder.
        assert!(rules
            .covering(&h.join("other/Library/Caches/Browser"))
            .is_none());
        // A folder that holds it is "contains".
        let above = rules.path_rule_inside(&h.join("Library")).unwrap();
        assert_eq!(above.relation, Relation::Contains);
        assert_eq!(above.matched, h.join("Library/Caches/Browser"));
        assert!(rules
            .path_rule_inside(&h.join("Library/Caches/Browser"))
            .is_none());
    }

    #[test]
    fn path_rule_also_matches_through_the_real_path_of_a_linked_home() {
        let tmp = tempdir().unwrap();
        let t = canon(&tmp);
        fs::create_dir_all(t.join("real/Caches")).unwrap();
        std::os::unix::fs::symlink(t.join("real"), t.join("home")).unwrap();
        let rules =
            Exclusions::load_from(None, Some(&t.join("home")), &["~/Caches".to_string()]).unwrap();
        assert!(rules.covering(&t.join("home/Caches/x")).is_some());
        assert!(rules.covering(&t.join("real/Caches/x")).is_some());
    }

    #[test]
    fn trailing_slash_is_ignored() {
        let home = tempdir().unwrap();
        let h = canon(&home);
        let rules = load(&h, &h, &["Cache/"]).unwrap();
        assert!(rules.covering(&h.join("Cache")).is_some());
    }

    #[test]
    fn name_rule_finds_a_folder_inside_a_candidate_on_disk() {
        let home = tempdir().unwrap();
        let h = canon(&home);
        fs::create_dir_all(h.join("proj/node_modules/pkg/KeepMe")).unwrap();
        fs::create_dir_all(h.join("proj/other/node_modules")).unwrap();
        let rules = load(&h, &h, &["KeepMe"]).unwrap();
        let hit = rules
            .name_rule_inside_on_disk(&h.join("proj/node_modules"))
            .unwrap()
            .unwrap();
        assert_eq!(hit.relation, Relation::Contains);
        assert_eq!(hit.matched, h.join("proj/node_modules/pkg/KeepMe"));
        assert!(rules
            .name_rule_inside_on_disk(&h.join("proj/other/node_modules"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn walk_does_not_follow_links_and_fails_on_an_unreadable_folder() {
        let home = tempdir().unwrap();
        let h = canon(&home);
        fs::create_dir_all(h.join("outside/KeepMe")).unwrap();
        fs::create_dir_all(h.join("cand")).unwrap();
        std::os::unix::fs::symlink(h.join("outside"), h.join("cand/link")).unwrap();
        let rules = load(&h, &h, &["KeepMe"]).unwrap();
        assert!(rules
            .name_rule_inside_on_disk(&h.join("cand"))
            .unwrap()
            .is_none());
        assert!(rules.name_rule_inside_on_disk(&h.join("missing")).is_err());
    }

    #[test]
    fn unsupported_lines_stop_the_load_with_a_usage_error_naming_file_and_line() {
        for (body, word) in [
            ("ok\n*.log\n", "globs"),
            ("!keep\n", "negation"),
            ("some?thing\n", "globs"),
            ("relative/path\n", "absolute"),
            ("~/a/../b\n", ".."),
        ] {
            let home = tempdir().unwrap();
            let h = canon(&home);
            fs::write(h.join(".diskyignore"), body).unwrap();
            let err = load(&h, &h, &[]).unwrap_err();
            assert_eq!(err.code, ExitCode::Usage, "{body:?}");
            assert!(err.detail.contains(".diskyignore line"), "{}", err.detail);
            assert!(err.detail.contains(word), "{body:?}: {}", err.detail);
        }
    }

    #[test]
    fn bad_flag_is_a_usage_error() {
        let home = tempdir().unwrap();
        let h = canon(&home);
        for flag in ["*", "", "a/b", "!x"] {
            let err = load(&h, &h, &[flag]).unwrap_err();
            assert_eq!(err.code, ExitCode::Usage, "{flag:?}");
            assert!(err.detail.starts_with("--exclude"), "{}", err.detail);
        }
    }

    #[test]
    fn tilde_without_home_is_an_error() {
        let err = Exclusions::load_from(None, None, &["~/x".to_string()]).unwrap_err();
        assert_eq!(err.code, ExitCode::Usage);
    }

    #[test]
    fn a_file_that_exists_but_cannot_be_read_is_an_io_error() {
        let home = tempdir().unwrap();
        let h = canon(&home);
        // Not UTF-8.
        fs::write(h.join(".diskyignore"), [0xff, 0xfe, 0x00]).unwrap();
        let err = load(&h, &h, &[]).unwrap_err();
        assert_eq!(err.code, ExitCode::Io);
        assert!(err.detail.contains(".diskyignore"));
        // A folder where the file should be.
        fs::remove_file(h.join(".diskyignore")).unwrap();
        fs::create_dir(h.join(".diskyignore")).unwrap();
        assert_eq!(load(&h, &h, &[]).unwrap_err().code, ExitCode::Io);
        // A link that leads nowhere.
        fs::remove_dir(h.join(".diskyignore")).unwrap();
        std::os::unix::fs::symlink(h.join("nowhere"), h.join(".diskyignore")).unwrap();
        assert_eq!(load(&h, &h, &[]).unwrap_err().code, ExitCode::Io);
    }

    #[test]
    fn missing_files_and_a_file_as_scan_root_are_fine() {
        let home = tempdir().unwrap();
        let h = canon(&home);
        fs::write(h.join("afile"), b"x").unwrap();
        let rules = Exclusions::load_from(Some(&h.join("afile")), Some(&h), &[]).unwrap();
        assert!(rules.is_empty());
    }

    #[test]
    fn reload_sees_a_file_written_after_the_first_load() {
        let home = tempdir().unwrap();
        let h = canon(&home);
        let rules = load(&h, &h, &[]).unwrap();
        assert!(rules.covering(&h.join("late")).is_none());
        fs::write(h.join(".diskyignore"), "late\n").unwrap();
        assert!(rules.reload().unwrap().covering(&h.join("late")).is_some());
        fs::write(h.join(".diskyignore"), "*\n").unwrap();
        assert!(rules.reload().is_err());
    }

    #[test]
    fn the_lenient_loader_keeps_its_old_meaning() {
        // The strict reader above must not change what the loader does.
        assert_eq!(parse("*.log\n!keepme\nok\n"), vec!["ok".to_string()]);
    }

    // --- folders between the scan root and a candidate ------------------------

    fn applicable(rules: &Exclusions, path: &Path) -> Result<Applicable, String> {
        rules.applicable(&[path.to_path_buf()], &mut FolderCache::default())
    }

    /// `home/work/{proj,other}/node_modules`, scan root `home/work`.
    fn work_tree() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempdir().unwrap();
        let h = canon(&tmp);
        for d in ["work/proj/node_modules", "work/other/node_modules"] {
            fs::create_dir_all(h.join(d)).unwrap();
        }
        let work = h.join("work");
        (tmp, h, work)
    }

    #[test]
    fn a_file_between_the_scan_root_and_the_candidate_holds_for_what_is_below_it() {
        let (_tmp, h, work) = work_tree();
        fs::write(
            work.join("proj/.diskyignore"),
            "node_modules
",
        )
        .unwrap();
        let rules = load(&work, &h, &[]).unwrap();
        assert!(rules.is_empty(), "the run's own rules do not have it");

        let proj = applicable(&rules, &work.join("proj/node_modules")).unwrap();
        let hit = proj
            .all
            .covering(&work.join("proj/node_modules"))
            .expect("kept");
        assert_eq!(hit.relation, Relation::Itself);
        assert_eq!(
            hit.source,
            work.join("proj/.diskyignore").display().to_string()
        );
        assert!(!proj.extra.is_empty());

        // Next to it, nothing applies.
        let other = applicable(&rules, &work.join("other/node_modules")).unwrap();
        assert!(other
            .all
            .covering(&work.join("other/node_modules"))
            .is_none());
        assert!(other.extra.is_empty());
    }

    #[test]
    fn a_file_between_also_holds_through_a_link_to_its_folder() {
        let (_tmp, h, work) = work_tree();
        fs::write(work.join("proj/.diskyignore"), "node_modules\n").unwrap();
        std::os::unix::fs::symlink(work.join("proj"), work.join("alias")).unwrap();
        let rules = load(&work, &h, &[]).unwrap();
        let given = work.join("alias/node_modules");
        let canonical = work.join("proj/node_modules");
        let both = [given.clone(), canonical];
        let a = rules
            .applicable(&both, &mut FolderCache::default())
            .unwrap();
        assert!(a.all.covering(&given).is_some());
    }

    #[test]
    fn a_files_rules_look_below_its_own_folder_never_at_its_name_or_above() {
        let (_tmp, h, work) = work_tree();
        // `work` is the scan root's own folder name; `home`'s tempdir name is
        // above it. Neither may match.
        let own = work.file_name().unwrap().to_string_lossy().to_string();
        fs::write(work.join(".diskyignore"), format!("{own}\n")).unwrap();
        fs::write(work.join("proj/.diskyignore"), "proj\n").unwrap();
        let above = h.file_name().unwrap().to_string_lossy().to_string();
        fs::write(h.join(".diskyignore"), format!("{above}\n")).unwrap();
        let rules = load(&work, &h, &[]).unwrap();
        for candidate in ["proj/node_modules", "other/node_modules"] {
            let path = work.join(candidate);
            let a = applicable(&rules, &path).unwrap();
            assert!(a.all.covering(&path).is_none(), "{candidate}");
        }
        // But a folder below a file's folder that has the name does match.
        fs::create_dir_all(work.join(format!("sub-{own}/node_modules"))).unwrap();
        let below = work.join(format!("sub-{own}/node_modules"));
        assert!(applicable(&rules, &below)
            .unwrap()
            .all
            .covering(&below)
            .is_some());
    }

    #[test]
    fn home_file_looks_at_the_whole_path_of_a_candidate_outside_home() {
        let tmp = tempdir().unwrap();
        let outside = canon(&tmp).join("ext/Projects");
        let home = canon(&tmp).join("home");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(outside.join("a/node_modules")).unwrap();
        fs::write(home.join(".diskyignore"), "Projects\n").unwrap();
        let rules = load(&outside, &home, &[]).unwrap();
        assert!(rules.covering(&outside.join("a/node_modules")).is_some());
    }

    #[test]
    fn a_broken_file_between_names_itself_and_is_read_once_per_cache() {
        let (_tmp, h, work) = work_tree();
        fs::write(work.join("proj/.diskyignore"), "*.log\n").unwrap();
        let rules = load(&work, &h, &[]).unwrap(); // the run itself starts fine
        let path = work.join("proj/node_modules");
        let why = applicable(&rules, &path).unwrap_err();
        assert!(
            why.contains("proj/.diskyignore") && why.contains("line 1"),
            "{why}"
        );

        // Not UTF-8: unreadable.
        fs::write(work.join("proj/.diskyignore"), [0xff, 0xfe]).unwrap();
        let why = applicable(&rules, &path).unwrap_err();
        assert!(why.contains("cannot read"), "{why}");
        assert!(
            !why.contains("stopped"),
            "a candidate is kept, not the run: {why}"
        );

        // Read once: the cache answers after the file is fixed.
        let mut cache = FolderCache::default();
        assert!(rules
            .applicable(std::slice::from_ref(&path), &mut cache)
            .is_err());
        fs::write(work.join("proj/.diskyignore"), "x\n").unwrap();
        assert!(rules
            .applicable(std::slice::from_ref(&path), &mut cache)
            .is_err());
        assert!(rules
            .applicable(&[path], &mut FolderCache::default())
            .is_ok());
    }

    #[test]
    fn a_broken_file_at_the_root_or_in_home_still_stops_the_run() {
        let (_tmp, h, work) = work_tree();
        fs::write(work.join(".diskyignore"), "*.log\n").unwrap();
        assert_eq!(load(&work, &h, &[]).unwrap_err().code, ExitCode::Usage);
        fs::remove_file(work.join(".diskyignore")).unwrap();
        fs::write(h.join(".diskyignore"), [0xff, 0xfe]).unwrap();
        assert_eq!(load(&work, &h, &[]).unwrap_err().code, ExitCode::Io);
    }

    #[test]
    fn folders_are_not_looked_up_without_a_scan_root_or_home() {
        let (_tmp, _h, work) = work_tree();
        fs::write(work.join("proj/.diskyignore"), "node_modules\n").unwrap();
        let none = Exclusions::default();
        let a = applicable(&none, &work.join("proj/node_modules")).unwrap();
        assert!(a.all.is_empty());
    }

    // --- case ---------------------------------------------------------------

    #[test]
    fn names_and_paths_match_without_case() {
        let (_tmp, h, work) = work_tree();
        let upper = load(&work, &h, &["CACHE"]).unwrap();
        assert!(upper.covering(&work.join("proj/BrowserCache")).is_some());
        assert!(upper.covering(&work.join("proj/browsercache")).is_some());
        let lower = load(&work, &h, &["cache"]).unwrap();
        assert!(lower.covering(&work.join("proj/Cache")).is_some());
        // Not ASCII only.
        let accent = load(&work, &h, &["Éclair"]).unwrap();
        assert!(accent.covering(&work.join("proj/éclair-files")).is_some());

        let path = load(&work, &h, &[&work.join("Proj").display().to_string()]).unwrap();
        let hit = path.covering(&work.join("proj/node_modules"));
        assert_eq!(hit.unwrap().relation, Relation::Inside);
        assert!(path.path_rule_inside(&work).is_some());
        assert!(path
            .path_rule_inside(&work.join("PROJ/node_modules"))
            .is_none());
    }

    #[test]
    fn a_folder_inside_a_candidate_matches_without_case_too() {
        let (_tmp, h, work) = work_tree();
        fs::create_dir_all(work.join("proj/node_modules/x/PRECIOUS")).unwrap();
        let rules = load(&work, &h, &["precious"]).unwrap();
        let hit = rules
            .name_rule_inside_on_disk(&work.join("proj/node_modules"))
            .unwrap()
            .unwrap();
        assert_eq!(hit.relation, Relation::Contains);
        assert!(rules
            .name_rule_matches_dir(&work.join("proj/Precious"))
            .is_some());
    }

    #[test]
    fn a_files_folder_is_compared_without_case_for_its_scope() {
        let (_tmp, h, work) = work_tree();
        fs::write(work.join("proj/.diskyignore"), "NODE_MODULES\n").unwrap();
        let rules = load(&work, &h, &[]).unwrap();
        let path = work.join("proj/node_modules");
        let a = applicable(&rules, &path).unwrap();
        assert!(a.all.covering(&path).is_some());
        // The folder's own name is still not looked at, in any case.
        let own = work.join("PROJ");
        assert!(a.all.covering(&own).is_none());
    }
}
