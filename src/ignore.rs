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
// scan root is outside HOME, and the `--exclude` flags of one run. Unlike the
// lenient loader, this reader fails closed: a file that exists but cannot be
// read, or a line that cannot be honoured (a glob, a negation, a path that is
// neither absolute nor `~/…`), stops the run. Silently dropping such a line
// would delete the very folder the user asked to keep.
//
// Pattern meaning, unchanged: a plain pattern is a substring of a directory
// basename. Added, because a line holding a `/` could never match a basename
// before: `~/Library/Caches/Foo` or `/abs/path` name one folder (and what is
// inside it); `~` stands for HOME. A trailing `/` is ignored.

/// Where a pattern came from, for messages: a file path, or this.
pub const FLAG_SOURCE: &str = "--exclude";

#[derive(Debug, Clone)]
enum RuleKind {
    /// Substring of a directory basename.
    Name(String),
    /// One folder, spelled as written and, when it exists, its real path.
    Path(Vec<PathBuf>),
}

#[derive(Debug, Clone)]
struct Rule {
    text: String,
    source: String,
    kind: RuleKind,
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

/// Every exclusion in force for one cleanup run.
#[derive(Debug, Clone, Default)]
pub struct Exclusions {
    rules: Vec<Rule>,
    scan_root: Option<PathBuf>,
    home: Option<PathBuf>,
    flags: Vec<String>,
}

fn invalid(source: &str, detail: String) -> DiskyError {
    DiskyError::new(
        ExitCode::Usage,
        "invalid exclude pattern",
        format!("{source}: {detail}"),
    )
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
            let source = file.display().to_string();
            let Some(body) = read_ignore_file(&file)? else {
                continue;
            };
            for (n, raw) in body.lines().enumerate() {
                let line = raw.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                rules.push(
                    Rule::parse(line, &source, home)
                        .map_err(|why| invalid(&format!("{source} line {}", n + 1), why))?,
                );
            }
        }
        for flag in flags {
            let text = flag.trim();
            if text.is_empty() || text.starts_with('#') {
                return Err(invalid(FLAG_SOURCE, format!("{flag:?} is not a pattern")));
            }
            rules.push(
                Rule::parse(text, FLAG_SOURCE, home).map_err(|why| invalid(FLAG_SOURCE, why))?,
            );
        }
        Ok(Exclusions {
            rules,
            scan_root: scan_root.map(Path::to_path_buf),
            home: home.map(Path::to_path_buf),
            flags: flags.to_vec(),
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

    /// Basename substrings, for a snapshot query.
    pub fn name_patterns(&self) -> Vec<&str> {
        self.rules
            .iter()
            .filter_map(|r| match &r.kind {
                RuleKind::Name(p) => Some(p.as_str()),
                RuleKind::Path(_) => None,
            })
            .collect()
    }

    /// The candidate itself, or a folder above it, is excluded.
    pub fn covering(&self, path: &Path) -> Option<ExcludeHit> {
        let mut prefix = PathBuf::new();
        for component in path.components() {
            prefix.push(component);
            let Component::Normal(name) = component else {
                continue;
            };
            let name = name.to_string_lossy();
            for rule in &self.rules {
                let hit = match &rule.kind {
                    RuleKind::Name(p) => should_skip(&name, std::slice::from_ref(p)),
                    RuleKind::Path(paths) => paths.contains(&prefix),
                };
                if hit {
                    return Some(rule.hit(
                        &prefix,
                        if prefix == path {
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

    /// An excluded folder named by a path rule lies inside `dir`.
    pub fn path_rule_inside(&self, dir: &Path) -> Option<ExcludeHit> {
        self.rules.iter().find_map(|rule| match &rule.kind {
            RuleKind::Path(paths) => paths
                .iter()
                .find(|q| q.starts_with(dir) && *q != dir)
                .map(|q| rule.hit(q, Relation::Contains)),
            RuleKind::Name(_) => None,
        })
    }

    /// `dir`'s own basename matches a name rule (an excluded folder found
    /// while looking *inside* a candidate).
    pub fn name_rule_matches_dir(&self, dir: &Path) -> Option<ExcludeHit> {
        let name = dir.file_name()?.to_string_lossy();
        self.rules.iter().find_map(|rule| match &rule.kind {
            RuleKind::Name(p) if should_skip(&name, std::slice::from_ref(p)) => {
                Some(rule.hit(dir, Relation::Contains))
            }
            _ => None,
        })
    }

    /// Walk the folders under `dir` on disk (links are not followed) looking
    /// for one a name rule excludes. An unreadable folder is an error: the
    /// caller keeps the path.
    pub fn name_rule_inside_on_disk(&self, dir: &Path) -> std::io::Result<Option<ExcludeHit>> {
        if self.name_patterns().is_empty() {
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
    fn parse(line: &str, source: &str, home: Option<&Path>) -> Result<Rule, String> {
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
            None => RuleKind::Name(text.to_string()),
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
        })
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
/// read (permissions, not UTF-8, a link that leads nowhere) is an error.
fn read_ignore_file(file: &Path) -> Result<Option<String>, DiskyError> {
    let io_error = |e: std::io::Error| {
        DiskyError::io(format!(
            "cannot read {}: {e}; cleanup stopped and deleted nothing",
            file.display()
        ))
    };
    match fs::symlink_metadata(file) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => return Ok(None),
        Err(e) => return Err(io_error(e)),
    }
    fs::read_to_string(file).map(Some).map_err(io_error)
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
        let rules = load(&h, &h, &["Cache"]).unwrap();
        let itself = rules.covering(&h.join("p/BrowserCache")).unwrap();
        assert_eq!(itself.relation, Relation::Itself);
        assert_eq!(itself.source, FLAG_SOURCE);
        assert_eq!(itself.pattern, "Cache");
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
}
