//! Does a tool put this folder back? `disky cleanup` used to pick folders by
//! name alone, and a folder named `build` or `dist` can hold work nothing
//! rebuilds. Every candidate now gets a **label**, and only `rebuilt` ones are
//! deleted or moved.
//!
//! | label | meaning | what cleanup does |
//! |---|---|---|
//! | `rebuilt` | evidence on disk that a tool rebuilds it; the result names the command and the evidence | candidate |
//! | `unknown` | no such evidence, or doubt, or an unreadable or odd layout | kept as `unknown_origin` |
//! | `gone_for_ever` | evidence that it holds something no tool rebuilds | kept as `not_rebuildable` |
//!
//! `gone_for_ever` is given only on a positive finding, never as a fallback:
//! a `.pyc` whose `.py` is gone, a Gradle user home (settings and init scripts
//! written by hand), or a file people make by hand inside the folder (`.env`,
//! `*.sqlite`, keys; the list is in the data file). A folder with no finding
//! and no evidence is `unknown`.
//!
//! The rules are in ONE data file, `src/rebuild_rules.toml`, embedded with
//! `include_str!`. To add a tool, add a block there; no logic changes. The
//! command in it is text for people: nothing in this module starts a process.
//! Rules are never read from the scanned folders (the evidence is: lockfiles,
//! markers). A rules file that fails its own validation makes every candidate
//! `unknown`.
//!
//! # When it runs
//!
//! [`judge`] is called when cleanup lists candidates (right after the links
//! and `.diskyignore` checks, before the process table is read: it costs a
//! handful of `stat` calls) and again right before each delete or move, on
//! the same real path the other checks use, because a lockfile can be deleted
//! and a `.env` can appear in between. Evidence is read from the disk both
//! times, never from the snapshot, so a stale snapshot cannot vouch for a
//! folder. The one exception is the search for hand-made files inside the
//! folder: walking every candidate's whole tree for a dry run would be slow
//! (thousands of `node_modules`), so the listing asks the snapshot
//! ([`UserDataIndex`], one query for all candidates) and the check before the
//! delete walks the folder on disk, which costs about what the delete costs.
//! The dry run can therefore say `rebuilt` for a folder where a `.env` was
//! added after the scan; `--apply` keeps it.
//!
//! # Inside a git repository: untracked and not ignored
//!
//! Evidence on disk says a tool *can* rebuild a folder; it does not say the
//! folder is only that. `build` and `dist` are the names projects also use for
//! sources, docs and release files, and a plain `mv Build build` on a
//! case-sensitive disk turns a tracked folder into an untracked one that holds
//! the same work. So, for the names in `generic_names` of the rules file
//! (`build`, `dist`), cleanup also asks git whether the folder holds files git
//! neither tracks nor ignores (`git ls-files --others --exclude-standard`,
//! through the hardened command of [`crate::git_check`]: nothing from the
//! repository's config runs). Any such file keeps the folder as `unknown`
//! (`unknown_origin`), in the listing and again right before each delete. A
//! folder with no repository above it is not asked. Git that cannot answer
//! keeps the folder too (`git_unknown`).
//!
//! The reverse is not evidence: a folder git *ignores* is only "somebody does
//! not want it in the repository", which is as true of a scratch folder as of
//! a build output. A folder is never `rebuilt` because git ignores it.
//!
//! Other names (`node_modules`, `target`, `.venv`, `__pycache__`, `.next`,
//! `.pytest_cache`, `.gradle`) are not asked: their rules need a file only the
//! tool writes (a manager's marker inside, Cargo's `CACHEDIR.TAG`), so a folder
//! somebody made by hand does not pass, and an untracked `node_modules` is the
//! normal state of a project without a `.gitignore`.
//!
//! # The reasoning, per category
//!
//! Evidence is always "a project file says what to rebuild with, and the
//! tool's own marker says it built this folder". A name alone is never enough.
//! Files used as evidence must be plain files (a link could point anywhere),
//! and files beside the folder must not be empty.
//!
//! * **`node_modules`** needs `package.json` and a lockfile beside it, and the
//!   package manager's own file inside (`.package-lock.json` for npm,
//!   `.modules.yaml` for pnpm, `.yarn-integrity` for yarn classic,
//!   `.yarn-state.yml` for yarn berry). *Without a lockfile* the versions an
//!   install picks can differ from what is on disk (ranges move, a version can
//!   be yanked or a private registry gone), so what is deleted could not be
//!   put back: unknown. *A lockfile of another manager* (`package-lock.json`
//!   beside a pnpm install) does not describe the folder: unknown. Older npm
//!   (before 7) writes no marker: unknown. *A `patches/` folder beside*
//!   (patch-package, `pnpm patch`, `yarn patch`) means hand-made changes that
//!   an install only restores if the project wired them in, which is not
//!   checked: unknown. *A `node_modules` inside another `node_modules`* (or
//!   a `dist` of an installed package) belongs to that package: unknown, see
//!   `skip_inside`. *A workspace member's `node_modules`* has no lockfile
//!   beside it (it sits at the root): unknown. Not detected: a package file
//!   edited by hand inside `node_modules` (every manager overwrites it on
//!   install; only hashing every file against the registry would tell), and
//!   `npm link` links (deleting the folder removes the link, never what it
//!   points to). Hand-made files named like user data are looked for two
//!   levels deep (`node_modules/pkg/x`); deeper, fixtures named like keys are
//!   normal.
//! * **`target`**: Cargo's `target` has `.rustc_info.json` or `CACHEDIR.TAG`
//!   inside and `Cargo.toml` beside; Maven's has `pom.xml` beside and
//!   `maven-status/`, `classes/`, ... inside. Both tools wipe it on `clean`.
//!   Cargo does not need a lockfile: a target holds compiled output, not
//!   downloads. A **cargo target elsewhere** (`CARGO_TARGET_DIR`, shared by
//!   many projects) has no `Cargo.toml` beside it, so no command can be named:
//!   unknown. A `src/target` module folder has neither marker: unknown (this
//!   once broke a host, see `cleanup::ALWAYS_SKIP_SUBSTRINGS`).
//! * **`.venv` / `venv`**: `pyvenv.cfg` inside, and one of `uv.lock`,
//!   `poetry.lock`, `pdm.lock`, `Pipfile.lock` or a fully pinned requirements
//!   file beside. `pyproject.toml` alone is not enough (ranges), and neither is
//!   an unpinned requirements file. Packages installed by hand are in no file,
//!   so the check reads every `*.dist-info` in `site-packages` and requires
//!   each one to be named in the files beside (the project itself, `pip`,
//!   `setuptools` and `wheel` are allowed): a package nobody listed makes the
//!   folder unknown, and the detail names it. Then every other file or folder
//!   in `site-packages` must be named by some installed package's own file list
//!   (`RECORD`, or `top_level.txt`): a package copied in by hand, which `pip`
//!   never saw, makes the folder unknown. A `.dist-info` with neither file does
//!   too, because what it installed cannot be told from what was put there.
//! * **`__pycache__`**: every file must be a `.pyc` whose `<module>.py` is
//!   beside the folder. A `.pyc` whose source is gone cannot be recreated (it
//!   is the only compiled copy of deleted code): `gone_for_ever`. An empty
//!   folder, a subfolder or any other file: unknown.
//! * **`.next`**: `package.json` beside, and Next's own files inside
//!   (`BUILD_ID`, `build-manifest.json`, `server/`, `cache/`).
//! * **`.pytest_cache`**: `CACHEDIR.TAG` and `v/`, which pytest writes.
//! * **`.gradle`**: a project's cache has a Gradle build file beside it and
//!   `buildOutputCleanup/` (or similar) inside. Gradle's user home
//!   (`~/.gradle`) holds `gradle.properties` (settings, often credentials),
//!   `init.d/` and init scripts, all hand-made: `gradle-user-home` marks it
//!   `gone_for_ever` so it is never deleted as a whole, and caches, wrapper
//!   or daemon folders inside keep it out of the project rule.
//! * **`build` / `dist`**: generic names, so only a tool's marker counts:
//!   Gradle (`build.gradle*` beside, `classes/`, `libs/`, ... inside), CMake
//!   (`CMakeLists.txt` beside, `CMakeCache.txt` inside), Meson, TypeScript
//!   (`tsconfig.json` beside, `tsconfig.tsbuildinfo` inside). A `build` or
//!   `dist` with only a `package.json` beside is a guess that some script
//!   writes there: unknown. Python `dist/` (wheels you may have published) is
//!   unknown too.
//! * **User data inside** (any category with evidence): a file named like
//!   `.env`, `*.sqlite`, `*.db`, `*.pem`, `*.key`, an SSH key... makes the
//!   folder `gone_for_ever`, because no build tool writes it. Templates such as
//!   `.env.example` do not count. This errs on the side of keeping: a test
//!   fixture named `x.key` in a `target` also keeps it.
//!
//! What this does not know: git. A `dist/` committed to a repository is
//! judged on disk evidence only.

use crate::keep::{KeepReason, Kept};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The rules, as shipped.
const RULES_TOML: &str = include_str!("rebuild_rules.toml");

/// What cleanup knows about how a folder came to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Label {
    Rebuilt,
    Unknown,
    GoneForEver,
}

impl Label {
    pub fn as_str(self) -> &'static str {
        match self {
            Label::Rebuilt => "rebuilt",
            Label::Unknown => "unknown",
            Label::GoneForEver => "gone_for_ever",
        }
    }
}

/// The answer for a candidate that may be deleted: how it comes back.
/// Serialised flat into the cleanup record (`label`, `rebuild_command`,
/// `evidence`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Rebuild {
    /// Always [`Label::Rebuilt`].
    pub label: Label,
    /// Text for a person, from the rules file. Never run by disky.
    pub rebuild_command: String,
    /// What was found on disk, in a sentence.
    pub evidence: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// May be deleted or moved.
    Rebuilt(Rebuild),
    /// Must stay; `label` is set on it.
    Keep(Kept),
}

/// Where the search for hand-made files inside a folder looks.
pub enum UserData<'a> {
    /// The snapshot's file names (listing: fast for thousands of candidates).
    Snapshot(&'a UserDataIndex),
    /// The folder on disk (right before a delete).
    Disk,
}

// ---------------------------------------------------------------------------
// The rules file
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleSet {
    pub version: u32,
    pub skip_inside: Vec<String>,
    /// Names so common that a folder with one is as likely to hold somebody's
    /// uncommitted work as a build output (see the module docs, "Inside a git
    /// repository").
    #[serde(default)]
    pub generic_names: Vec<String>,
    pub user_data: UserDataRules,
    #[serde(default)]
    pub gone_for_ever: Vec<Holds>,
    #[serde(default)]
    pub rebuilt: Vec<Rule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserDataRules {
    pub names: Vec<String>,
    pub extensions: Vec<String>,
    pub prefixes: Vec<String>,
    #[serde(default)]
    pub except_names: Vec<String>,
    #[serde(default)]
    pub except_suffixes: Vec<String>,
}

/// A folder that holds something no tool rebuilds.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Holds {
    pub id: String,
    pub names: Vec<String>,
    pub inside_one_of: Vec<String>,
    pub why: String,
}

/// Evidence that a tool rebuilds a folder.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub tool: String,
    pub names: Vec<String>,
    pub command: String,
    #[serde(default)]
    pub beside_all: Vec<String>,
    #[serde(default)]
    pub beside_one_of: Vec<String>,
    #[serde(default)]
    pub beside_none_of: Vec<String>,
    #[serde(default)]
    pub inside_all: Vec<String>,
    #[serde(default)]
    pub inside_one_of: Vec<String>,
    #[serde(default)]
    pub inside_none_of: Vec<String>,
    #[serde(default)]
    pub check: Option<Check>,
    #[serde(default)]
    pub user_data_depth: Option<usize>,
}

/// Named checks that need code. A rule picks one by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    PycacheSources,
    PythonPackagesListed,
}

impl RuleSet {
    /// Parse and validate a rules file. A rule with no condition at all would
    /// be the old "delete by name" behaviour, so it is an error.
    pub fn parse(text: &str) -> Result<RuleSet, String> {
        let set: RuleSet = toml::from_str(text).map_err(|e| e.to_string())?;
        set.validate()?;
        Ok(set)
    }

    fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!("unsupported rules version {}", self.version));
        }
        let mut ids = HashSet::new();
        for rule in &self.rebuilt {
            if !ids.insert(rule.id.as_str()) {
                return Err(format!("duplicate rule id {}", rule.id));
            }
            if rule.id.is_empty() || rule.tool.is_empty() || rule.command.trim().is_empty() {
                return Err(format!(
                    "rule {:?}: id, tool and command must not be empty",
                    rule.id
                ));
            }
            if rule.names.is_empty() || rule.names.iter().any(|n| !plain_name(n)) {
                return Err(format!(
                    "rule {}: names must be plain folder names",
                    rule.id
                ));
            }
            let has_condition = !(rule.beside_all.is_empty()
                && rule.beside_one_of.is_empty()
                && rule.inside_all.is_empty()
                && rule.inside_one_of.is_empty())
                || rule.check.is_some();
            if !has_condition {
                return Err(format!(
                    "rule {} asks for no evidence: a folder cannot be called rebuilt by its name alone",
                    rule.id
                ));
            }
            for entry in rule
                .beside_all
                .iter()
                .chain(&rule.beside_one_of)
                .chain(&rule.beside_none_of)
                .chain(&rule.inside_all)
                .chain(&rule.inside_one_of)
                .chain(&rule.inside_none_of)
            {
                if !relative_entry(entry) {
                    return Err(format!("rule {}: bad entry {entry:?}", rule.id));
                }
            }
            if rule.check == Some(Check::PythonPackagesListed) && rule.beside_one_of.is_empty() {
                return Err(format!(
                    "rule {}: python_packages_listed needs beside_one_of (the files to read)",
                    rule.id
                ));
            }
            if rule.user_data_depth == Some(0) {
                return Err(format!(
                    "rule {}: user_data_depth must be at least 1",
                    rule.id
                ));
            }
        }
        for holds in &self.gone_for_ever {
            if !ids.insert(holds.id.as_str()) {
                return Err(format!("duplicate rule id {}", holds.id));
            }
            if holds.names.is_empty()
                || holds.names.iter().any(|n| !plain_name(n))
                || holds.inside_one_of.is_empty()
                || holds.inside_one_of.iter().any(|e| !relative_entry(e))
                || holds.why.trim().is_empty()
            {
                return Err(format!("gone_for_ever rule {} is incomplete", holds.id));
            }
        }
        if self.user_data.names.is_empty() && self.user_data.extensions.is_empty() {
            return Err("user_data lists nothing".to_string());
        }
        Ok(())
    }
}

fn plain_name(n: &str) -> bool {
    !n.is_empty() && !n.contains('/') && n != "." && n != ".."
}

/// `name`, `dir/name` or `dir/` — never absolute, never with `..`.
fn relative_entry(e: &str) -> bool {
    let trimmed = e.trim_end_matches('/');
    !trimmed.is_empty()
        && !e.starts_with('/')
        && !trimmed
            .split('/')
            .any(|part| part.is_empty() || part == "..")
}

/// The embedded rules. `Err` only if the shipped file is broken, which a test
/// rules out; if it ever happens every candidate is kept.
pub fn rules() -> Result<&'static RuleSet, &'static str> {
    static RULES: OnceLock<Result<RuleSet, String>> = OnceLock::new();
    RULES
        .get_or_init(|| RuleSet::parse(RULES_TOML))
        .as_ref()
        .map_err(String::as_str)
}

impl UserDataRules {
    /// Is this a file name people make by hand? Compared without case.
    pub fn matches(&self, name: &str) -> bool {
        let lower = name.to_lowercase();
        if self.except_names.iter().any(|n| lower == n.to_lowercase())
            || self
                .except_suffixes
                .iter()
                .any(|s| lower.ends_with(&s.to_lowercase()))
        {
            return false;
        }
        self.names.iter().any(|n| lower == n.to_lowercase())
            || self.extensions.iter().any(|e| {
                let dot_ext = format!(".{}", e.to_lowercase());
                lower.len() > dot_ext.len() && lower.ends_with(&dot_ext)
            })
            || self
                .prefixes
                .iter()
                .any(|p| lower.starts_with(&p.to_lowercase()) && lower.len() > p.len())
    }
}

// ---------------------------------------------------------------------------
// Hand-made files, from the snapshot
// ---------------------------------------------------------------------------

/// Paths of the snapshot's files that are named like user data, sorted, so one
/// query serves every candidate of a listing.
#[derive(Debug, Default)]
pub struct UserDataIndex {
    paths: Vec<String>,
}

impl UserDataIndex {
    pub fn load(conn: &duckdb::Connection) -> anyhow::Result<Self> {
        let rules = match rules() {
            Ok(r) => &r.user_data,
            Err(_) => return Ok(Self::default()),
        };
        // A coarse filter in SQL (a superset: `_` is a wildcard in LIKE), then
        // the exact matcher in Rust.
        let mut likes: Vec<String> = Vec::new();
        for n in &rules.names {
            likes.push(n.to_lowercase());
        }
        for e in &rules.extensions {
            likes.push(format!("%.{}", e.to_lowercase()));
        }
        for p in &rules.prefixes {
            likes.push(format!("{}%", p.to_lowercase()));
        }
        let clause = vec!["lower(name) LIKE ?"; likes.len()].join(" OR ");
        let mut stmt = conn.prepare(&format!(
            "SELECT path, name FROM files WHERE NOT is_dir AND ({clause})"
        ))?;
        let rows = stmt.query_map(duckdb::params_from_iter(likes.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut paths = Vec::new();
        for row in rows {
            let (path, name) = row?;
            if rules.matches(&name) {
                paths.push(path);
            }
        }
        paths.sort();
        Ok(UserDataIndex { paths })
    }

    #[cfg(test)]
    fn of(paths: &[&str]) -> Self {
        let mut paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
        paths.sort();
        UserDataIndex { paths }
    }

    /// A hand-made file below `candidate`, at most `depth` levels down.
    fn find_under(&self, candidate: &str, depth: Option<usize>) -> Option<&str> {
        let prefix = format!("{candidate}/");
        let start = self.paths.partition_point(|p| p.as_str() < prefix.as_str());
        self.paths[start..]
            .iter()
            .take_while(|p| p.starts_with(&prefix))
            .find(|p| {
                let levels = p[prefix.len()..].split('/').count();
                depth.map_or(true, |d| levels <= d)
            })
            .map(String::as_str)
    }
}

// ---------------------------------------------------------------------------
// Judging one candidate
// ---------------------------------------------------------------------------

/// The labels, as `disky schema` prints them.
pub fn labels_json() -> serde_json::Value {
    serde_json::json!([
        {"label": "rebuilt", "deleted": true, "meaning": "evidence on disk that a tool rebuilds the folder; the record names the command (`rebuild_command`) and what was found (`evidence`). The only label cleanup deletes or moves."},
        {"label": "unknown", "deleted": false, "meaning": "no evidence, or doubt (unreadable, odd layout, files git neither tracks nor ignores in build/dist, rules not loaded). Kept as `unknown_origin`; the detail says what was looked for."},
        {"label": "gone_for_ever", "deleted": false, "meaning": "evidence the folder holds something no tool rebuilds (hand-made .env, database, key or certificate inside, bytecode whose source is gone, Gradle's user home). Kept as `not_rebuildable`."}
    ])
}

/// The rules of the embedded data file: which tool, which names, the command
/// shown to people, and what must be found. Empty when the rules do not load.
pub fn rules_json() -> serde_json::Value {
    let Ok(rules) = rules() else {
        return serde_json::json!([]);
    };
    rules
        .rebuilt
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.id,
                "tool": r.tool,
                "names": r.names,
                "command": r.command,
                "beside_all": r.beside_all,
                "beside_one_of": r.beside_one_of,
                "beside_none_of": r.beside_none_of,
                "inside_all": r.inside_all,
                "inside_one_of": r.inside_one_of,
                "inside_none_of": r.inside_none_of,
                "check": r.check.map(|c| format!("{c:?}")),
            })
        })
        .collect()
}

/// Whether the folder has a name (`build`, `dist`) for which "git neither
/// tracks nor ignores files in it" must keep it: see the module docs.
pub fn is_generic_name(checked: &Path) -> bool {
    match (rules(), checked.file_name().and_then(|n| n.to_str())) {
        (Ok(rules), Some(name)) => rules.generic_names.iter().any(|g| g == name),
        // No rules, or a name that is not text: judge() keeps it anyway.
        _ => true,
    }
}

/// Label one candidate. `listed` is the path as the snapshot has it (what
/// reports name); `checked` is where the folder really is (the path the link
/// and in-use checks use). Reads the disk; see the module docs.
pub fn judge(listed: &str, checked: &Path, user_data: UserData<'_>) -> Verdict {
    match rules() {
        Ok(rules) => judge_with(rules, listed, checked, user_data),
        Err(why) => keep(
            listed,
            Label::Unknown,
            format!("the rules that say what is rebuildable could not be loaded ({why}); nothing is deleted without them"),
        ),
    }
}

pub fn judge_with(
    rules: &RuleSet,
    listed: &str,
    checked: &Path,
    user_data: UserData<'_>,
) -> Verdict {
    let unknown = |detail: String| keep(listed, Label::Unknown, detail);
    let gone = |detail: String| keep(listed, Label::GoneForEver, detail);

    let Some(name) = checked.file_name().and_then(|n| n.to_str()) else {
        return unknown(format!(
            "cannot tell what {listed} is: its name is not text"
        ));
    };
    let Some(parent) = checked.parent() else {
        return unknown(format!("{listed} has no folder above it to look in"));
    };

    // 1. Inside a folder another tool owns: its contents are not ours to judge.
    for ancestor in checked.ancestors().skip(1) {
        let Some(ancestor_name) = ancestor.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if rules.skip_inside.iter().any(|s| s == ancestor_name) {
            return unknown(format!(
                "it is inside {}, which belongs to the tool that fills it; a folder named {name} there is part of what is installed or stored, not something a build puts back",
                ancestor.display()
            ));
        }
    }

    // 2. Positive evidence that it holds something no tool rebuilds.
    for holds in rules
        .gone_for_ever
        .iter()
        .filter(|h| h.names.iter().any(|n| n == name))
    {
        for entry in &holds.inside_one_of {
            match present(checked, entry, Strictness::Evidence) {
                Ok(true) => return gone(format!("{}; found {entry} inside", holds.why)),
                Ok(false) => {}
                Err(doubt) => return unknown(doubt.0),
            }
        }
    }

    // 3. The rules for this name, cheapest conditions first.
    let mut looked_for: Vec<(String, Vec<String>)> = Vec::new();
    let mut matched: Option<(&Rule, String)> = None;
    for rule in rules
        .rebuilt
        .iter()
        .filter(|r| r.names.iter().any(|n| n == name))
    {
        match eval_rule(rule, parent, checked) {
            Ok(Eval::Match(evidence)) => {
                matched = Some((rule, evidence));
                break;
            }
            Ok(Eval::Gone(detail)) => return gone(detail),
            Ok(Eval::No(why)) => match looked_for.iter_mut().find(|(w, _)| *w == why) {
                Some((_, tools)) => tools.push(rule.tool.clone()),
                None => looked_for.push((why, vec![rule.tool.clone()])),
            },
            Err(doubt) => return unknown(doubt.0),
        }
    }

    let Some((rule, evidence)) = matched else {
        // Nothing vouches for it. A listing can still report a hand-made file
        // the snapshot knows about, which is the sharper answer.
        if let UserData::Snapshot(index) = &user_data {
            if let Some(found) = index.find_under(listed, None) {
                return gone(user_data_detail(listed, Path::new(found)));
            }
        }
        let looked = if looked_for.is_empty() {
            format!("no rule covers folders named {name}")
        } else {
            looked_for
                .iter()
                .map(|(why, tools)| format!("{}: {why}", tools.join(", ")))
                .collect::<Vec<_>>()
                .join("; ")
        };
        return unknown(format!(
            "nothing on disk shows that a tool rebuilds it, so it may hold work nothing recreates. Looked for: {looked}"
        ));
    };

    // 4. Evidence found. Nothing hand-made may be inside.
    let found = match user_data {
        UserData::Snapshot(index) => Ok(index
            .find_under(listed, rule.user_data_depth)
            .map(PathBuf::from)),
        UserData::Disk => find_user_data_on_disk(&rules.user_data, checked, rule.user_data_depth),
    };
    match found {
        Ok(Some(path)) => return gone(user_data_detail(listed, &path)),
        Ok(None) => {}
        Err(doubt) => return unknown(doubt.0),
    }

    Verdict::Rebuilt(Rebuild {
        label: Label::Rebuilt,
        rebuild_command: rule.command.clone(),
        evidence,
    })
}

fn user_data_detail(listed: &str, found: &Path) -> String {
    let shown = found
        .strip_prefix(listed)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| found.display().to_string());
    format!(
        "it holds {shown}, a file people make by hand (a secret, a key or a database); no build tool writes it, so deleting the folder loses it for good"
    )
}

fn keep(listed: &str, label: Label, detail: String) -> Verdict {
    let reason = match label {
        Label::GoneForEver => KeepReason::NotRebuildable,
        _ => KeepReason::UnknownOrigin,
    };
    let mut kept = Kept::new(listed, reason, detail);
    kept.label = Some(label);
    Verdict::Keep(kept)
}

// ---------------------------------------------------------------------------
// Looking at the disk
// ---------------------------------------------------------------------------

/// Something could not be read: doubt, so the folder stays.
#[derive(Debug)]
struct Doubt(String);

enum Eval {
    /// Rule holds; the evidence sentence.
    Match(String),
    /// Rule does not hold; why, as "no X beside it".
    No(String),
    /// The folder holds something no tool rebuilds.
    Gone(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Strictness {
    /// A plain file or a real folder, as asked (links and empty files do not count).
    Evidence,
    /// Anything at that name, a link included: used for "must not be there".
    Anything,
}

/// Is `entry` (`name`, `a/name`, or `a/` for a folder) in `dir`?
fn present(dir: &Path, entry: &str, how: Strictness) -> Result<bool, Doubt> {
    let want_dir = entry.ends_with('/');
    let path = dir.join(entry.trim_end_matches('/'));
    match fs::symlink_metadata(&path) {
        Ok(meta) => Ok(match how {
            Strictness::Anything => true,
            Strictness::Evidence if want_dir => meta.is_dir(),
            Strictness::Evidence => meta.is_file(),
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Doubt(format!("cannot look at {}: {e}", path.display()))),
    }
}

/// A file beside the folder that counts as evidence: a plain, non-empty file.
fn beside_evidence(dir: &Path, entry: &str) -> Result<bool, Doubt> {
    if !present(dir, entry, Strictness::Evidence)? {
        return Ok(false);
    }
    if entry.ends_with('/') {
        return Ok(true);
    }
    let path = dir.join(entry);
    fs::symlink_metadata(&path)
        .map(|m| m.len() > 0)
        .map_err(|e| Doubt(format!("cannot look at {}: {e}", path.display())))
}

fn eval_rule(rule: &Rule, parent: &Path, candidate: &Path) -> Result<Eval, Doubt> {
    let mut beside_found: Vec<&str> = Vec::new();
    let mut inside_found: Vec<&str> = Vec::new();

    for entry in &rule.beside_all {
        if !beside_evidence(parent, entry)? {
            return Ok(Eval::No(format!("no {entry} beside it")));
        }
        beside_found.push(entry);
    }
    if !rule.beside_one_of.is_empty() {
        let before = beside_found.len();
        for entry in &rule.beside_one_of {
            if beside_evidence(parent, entry)? {
                beside_found.push(entry);
            }
        }
        if beside_found.len() == before {
            return Ok(Eval::No(format!(
                "no {} beside it",
                any_of(&rule.beside_one_of)
            )));
        }
    }
    for entry in &rule.beside_none_of {
        if present(parent, entry, Strictness::Anything)? {
            return Ok(Eval::No(format!(
                "{entry} is beside it: hand-made changes an install does not put back"
            )));
        }
    }
    for entry in &rule.inside_all {
        if !present(candidate, entry, Strictness::Evidence)? {
            return Ok(Eval::No(format!("no {entry} inside it")));
        }
        inside_found.push(entry);
    }
    if !rule.inside_one_of.is_empty() {
        let before = inside_found.len();
        for entry in &rule.inside_one_of {
            if present(candidate, entry, Strictness::Evidence)? {
                inside_found.push(entry);
            }
        }
        if inside_found.len() == before {
            return Ok(Eval::No(format!(
                "no {} inside it",
                any_of(&rule.inside_one_of)
            )));
        }
    }
    for entry in &rule.inside_none_of {
        if present(candidate, entry, Strictness::Anything)? {
            return Ok(Eval::No(format!(
                "{entry} is inside it: that is not a project cache but a home for settings or downloads"
            )));
        }
    }

    let mut evidence = Vec::new();
    if !beside_found.is_empty() {
        evidence.push(format!("beside it: {}", beside_found.join(", ")));
    }
    if !inside_found.is_empty() {
        evidence.push(format!("inside it: {}", inside_found.join(", ")));
    }
    match rule.check {
        None => {}
        Some(Check::PycacheSources) => match check_pycache(parent, candidate)? {
            Checked::Pass(note) => evidence.push(note),
            Checked::Fail(why) => return Ok(Eval::No(why)),
            Checked::Gone(detail) => return Ok(Eval::Gone(detail)),
        },
        Some(Check::PythonPackagesListed) => {
            let lists: Vec<&str> = rule
                .beside_one_of
                .iter()
                .map(String::as_str)
                .filter(|e| beside_found.contains(e))
                .collect();
            match check_python_packages(parent, candidate, &lists)? {
                Checked::Pass(note) => evidence.push(note),
                Checked::Fail(why) => return Ok(Eval::No(why)),
                Checked::Gone(detail) => return Ok(Eval::Gone(detail)),
            }
        }
    }
    Ok(Eval::Match(evidence.join("; ")))
}

fn any_of(entries: &[String]) -> String {
    if entries.len() == 1 {
        entries[0].clone()
    } else {
        format!(
            "{} or {}",
            entries[..entries.len() - 1].join(", "),
            entries[entries.len() - 1]
        )
    }
}

enum Checked {
    Pass(String),
    Fail(String),
    Gone(String),
}

/// `__pycache__`: every file a `.pyc` with its `.py` beside the folder.
fn check_pycache(parent: &Path, candidate: &Path) -> Result<Checked, Doubt> {
    let entries = fs::read_dir(candidate)
        .map_err(|e| Doubt(format!("cannot read {}: {e}", candidate.display())))?;
    let mut pycs = 0usize;
    let mut orphan: Option<String> = None;
    let mut odd: Option<String> = None;
    for entry in entries {
        let entry =
            entry.map_err(|e| Doubt(format!("cannot read {}: {e}", candidate.display())))?;
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let file_type = entry
            .file_type()
            .map_err(|e| Doubt(format!("cannot look at {}: {e}", entry.path().display())))?;
        let module = file_name
            .strip_suffix(".pyc")
            .and_then(|stem| stem.split('.').next())
            .filter(|m| !m.is_empty());
        let Some(module) = module.filter(|_| file_type.is_file()) else {
            odd.get_or_insert(format!("{file_name} is not a .pyc file"));
            continue;
        };
        pycs += 1;
        let source = parent.join(format!("{module}.py"));
        match fs::symlink_metadata(&source) {
            Ok(m) if m.is_file() => {}
            Ok(_) => {
                odd.get_or_insert(format!("{module}.py beside it is not a plain file"));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                orphan.get_or_insert(file_name.clone());
            }
            Err(e) => return Err(Doubt(format!("cannot look at {}: {e}", source.display()))),
        }
    }
    if let Some(pyc) = orphan {
        return Ok(Checked::Gone(format!(
            "{pyc} has no matching .py beside the folder: it is the only compiled copy of source that is gone, and Python cannot recreate it"
        )));
    }
    if let Some(odd) = odd {
        return Ok(Checked::Fail(odd));
    }
    if pycs == 0 {
        return Ok(Checked::Fail("it holds no .pyc file".to_string()));
    }
    Ok(Checked::Pass(format!(
        "inside it: {pycs} .pyc file(s), each with its .py beside the folder"
    )))
}

/// Python names compare without case and with `-`, `_` and `.` alike.
fn normalise_python_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_dash = false;
    for c in name.trim().chars() {
        if matches!(c, '-' | '_' | '.') {
            if !last_dash {
                out.push('-');
            }
            last_dash = true;
        } else {
            out.extend(c.to_lowercase());
            last_dash = false;
        }
    }
    out
}

/// Packages installed by `venv` itself, whatever the files say.
const SEEDED_PACKAGES: [&str; 4] = ["pip", "setuptools", "wheel", "pkg-resources"];

/// Every package installed in the venv is named in the files beside it.
fn check_python_packages(
    parent: &Path,
    candidate: &Path,
    lists: &[&str],
) -> Result<Checked, Doubt> {
    let mut listed: BTreeSet<String> = SEEDED_PACKAGES.iter().map(|s| s.to_string()).collect();
    for own in own_project_names(parent)? {
        listed.insert(own);
    }
    for file in lists {
        let path = parent.join(file);
        let text = fs::read_to_string(&path)
            .map_err(|e| Doubt(format!("cannot read {}: {e}", path.display())))?;
        match packages_in_list(file, &text) {
            Ok(names) => listed.extend(names),
            Err(ListProblem::Unpinned(why)) => {
                return Ok(Checked::Fail(format!(
                "{file} does not pin every package ({why}): an install could pick other versions"
            )))
            }
            Err(ListProblem::Unreadable(why)) => {
                return Err(Doubt(format!("cannot use {}: {why}", path.display())))
            }
        }
    }

    let lib = candidate.join("lib");
    let pythons = match fs::read_dir(&lib) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Checked::Fail(
                "it has no lib folder, so what is installed cannot be listed".to_string(),
            ))
        }
        Err(e) => return Err(Doubt(format!("cannot read {}: {e}", lib.display()))),
    };
    let mut installed: BTreeSet<String> = BTreeSet::new();
    let mut site_packages_seen = false;
    for python in pythons {
        let python = python.map_err(|e| Doubt(format!("cannot read {}: {e}", lib.display())))?;
        let site = python.path().join("site-packages");
        let entries = match fs::read_dir(&site) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(Doubt(format!("cannot read {}: {e}", site.display()))),
        };
        site_packages_seen = true;
        let mut top_level: Vec<String> = Vec::new();
        let mut claimed: BTreeSet<String> = BTreeSet::new();
        for entry in entries {
            let entry = entry.map_err(|e| Doubt(format!("cannot read {}: {e}", site.display())))?;
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let stem = file_name
                .strip_suffix(".dist-info")
                .or_else(|| file_name.strip_suffix(".egg-info"));
            if let Some(stem) = stem {
                installed.insert(normalise_python_name(
                    stem.split('-').next().unwrap_or(stem),
                ));
                claimed.insert(file_name.clone());
                match names_an_installed_package_owns(&entry.path()) {
                    Ok(Some(owned)) => claimed.extend(owned),
                    Ok(None) => {
                        return Ok(Checked::Fail(format!(
                            "{file_name} has no RECORD or top_level.txt, so what it installed cannot be told from files put there by hand"
                        )))
                    }
                    Err(why) => return Err(Doubt(why)),
                }
            } else {
                top_level.push(file_name);
            }
        }
        // Something in site-packages that no installed package's own file
        // list names was put there by hand (copied in, `pip` never saw it).
        let stray: Vec<&String> = top_level
            .iter()
            .filter(|n| !claimed.contains(*n) && !VENV_OWN_FILES.contains(&n.as_str()))
            .collect();
        if !stray.is_empty() {
            let shown: Vec<&str> = stray.iter().take(5).map(|s| s.as_str()).collect();
            return Ok(Checked::Fail(format!(
                "{}{} in {} but no installed package lists it (copied in by hand?)",
                shown.join(", "),
                if stray.len() > shown.len() {
                    format!(" and {} more", stray.len() - shown.len())
                } else {
                    String::new()
                },
                site.display()
            )));
        }
    }
    if !site_packages_seen {
        return Ok(Checked::Fail(
            "it has no site-packages folder, so what is installed cannot be listed".to_string(),
        ));
    }
    let extra: Vec<&String> = installed.iter().filter(|n| !listed.contains(*n)).collect();
    if !extra.is_empty() {
        let shown: Vec<&str> = extra.iter().take(5).map(|s| s.as_str()).collect();
        let more = extra.len().saturating_sub(shown.len());
        return Ok(Checked::Fail(format!(
            "{}{} installed in it but named in {} (installed by hand?)",
            shown.join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            },
            lists.join(", ")
        )));
    }
    Ok(Checked::Pass(format!(
        "inside it: pyvenv.cfg, and each of the {} installed package(s) is named in {}",
        installed.len(),
        lists.join(", ")
    )))
}

/// Files a virtual environment makes for itself in `site-packages`, listed in
/// no package's `RECORD`.
const VENV_OWN_FILES: [&str; 4] = [
    "__pycache__",
    "_virtualenv.py",
    "_virtualenv.pth",
    "distutils-precedence.pth",
];

/// The top-level names (files and folders of `site-packages`) one installed
/// package says it owns: the first part of each path in its `RECORD`, and the
/// lines of `top_level.txt`. `None` when it has neither.
fn names_an_installed_package_owns(info: &Path) -> Result<Option<Vec<String>>, String> {
    let mut owned: Vec<String> = Vec::new();
    let mut found = false;
    for (file, is_record) in [("RECORD", true), ("top_level.txt", false)] {
        let path = info.join(file);
        let text = match fs::read(&path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        found = true;
        for line in text.lines() {
            // RECORD is CSV: `path,hash,size`; a path with a comma is quoted.
            let entry = if is_record {
                match line.strip_prefix('"') {
                    Some(quoted) => quoted.split("\",").next().unwrap_or(quoted),
                    None => line.split(',').next().unwrap_or(line),
                }
            } else {
                line.trim()
            };
            let first = entry.split('/').next().unwrap_or(entry);
            if first.is_empty() || first == ".." {
                continue;
            }
            owned.push(first.to_string());
            // A `top_level.txt` name is a module: its file may be `name.py`.
            if !is_record {
                owned.push(format!("{first}.py"));
            }
        }
    }
    Ok(found.then_some(owned))
}

/// The project's own name from `pyproject.toml` (an editable install puts it
/// in `site-packages` but no lock lists it).
fn own_project_names(parent: &Path) -> Result<Vec<String>, Doubt> {
    let path = parent.join("pyproject.toml");
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Doubt(format!("cannot read {}: {e}", path.display()))),
    };
    let value: toml::Value = toml::from_str(&text)
        .map_err(|e| Doubt(format!("cannot parse {}: {e}", path.display())))?;
    let mut names = Vec::new();
    for keys in [&["project", "name"][..], &["tool", "poetry", "name"][..]] {
        let mut node = Some(&value);
        for key in keys {
            node = node.and_then(|n| n.get(*key));
        }
        if let Some(name) = node.and_then(|n| n.as_str()) {
            names.push(normalise_python_name(name));
        }
    }
    Ok(names)
}

enum ListProblem {
    Unpinned(String),
    Unreadable(String),
}

/// Package names a lock or requirements file names. Requirements must pin
/// every line.
fn packages_in_list(file: &str, text: &str) -> Result<Vec<String>, ListProblem> {
    if file == "Pipfile.lock" {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|e| ListProblem::Unreadable(e.to_string()))?;
        let mut out = Vec::new();
        for section in ["default", "develop"] {
            if let Some(map) = value.get(section).and_then(|s| s.as_object()) {
                out.extend(map.keys().map(|k| normalise_python_name(k)));
            }
        }
        return Ok(out);
    }
    if file.ends_with(".lock") {
        let value: toml::Value =
            toml::from_str(text).map_err(|e| ListProblem::Unreadable(e.to_string()))?;
        let packages = value
            .get("package")
            .and_then(|p| p.as_array())
            .ok_or_else(|| ListProblem::Unreadable("no [[package]] entries".to_string()))?;
        return Ok(packages
            .iter()
            .filter_map(|p| p.get("name").and_then(|n| n.as_str()))
            .map(normalise_python_name)
            .collect());
    }
    requirement_names(text)
}

/// Option lines a pinned requirements file may carry. Anything else starting
/// with `-` (`-r`, `-c`, `-e` of another folder) hides packages: doubt.
const HARMLESS_OPTIONS: [&str; 8] = [
    "--index-url",
    "-i",
    "--extra-index-url",
    "--trusted-host",
    "--require-hashes",
    "--only-binary",
    "--prefer-binary",
    "--no-binary",
];

fn requirement_names(text: &str) -> Result<Vec<String>, ListProblem> {
    // Join `\` continuations, drop comments.
    let mut logical: Vec<String> = Vec::new();
    let mut carry = String::new();
    for raw in text.lines() {
        let line = raw.split(" #").next().unwrap_or(raw);
        let line = if line.trim_start().starts_with('#') {
            ""
        } else {
            line
        };
        if let Some(stripped) = line.trim_end().strip_suffix('\\') {
            carry.push_str(stripped);
            carry.push(' ');
            continue;
        }
        carry.push_str(line);
        logical.push(std::mem::take(&mut carry));
    }
    if !carry.trim().is_empty() {
        logical.push(carry);
    }

    let mut names = Vec::new();
    for line in logical {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "-e ." || line == "-e ./" {
            continue;
        }
        if line.starts_with('-') {
            let option = line.split(['=', ' ']).next().unwrap_or(line);
            if HARMLESS_OPTIONS.contains(&option) {
                continue;
            }
            return Err(ListProblem::Unpinned(format!("`{line}`")));
        }
        // `name[extras]==1.2 ; marker --hash=...`
        let spec = line.split(';').next().unwrap_or(line);
        let spec = spec.split(" --").next().unwrap_or(spec).trim();
        let name_end = spec
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
            .unwrap_or(spec.len());
        let (name, rest) = spec.split_at(name_end);
        let rest = rest.trim_start();
        let rest = match rest.strip_prefix('[') {
            Some(after) => after
                .split_once(']')
                .map(|(_, r)| r.trim_start())
                .unwrap_or(""),
            None => rest,
        };
        if name.is_empty() || !(rest.starts_with("==") || rest.starts_with("===")) {
            return Err(ListProblem::Unpinned(format!("`{line}`")));
        }
        names.push(normalise_python_name(name));
    }
    Ok(names)
}

/// The first hand-made file inside `candidate`, at most `depth` levels down.
/// Links are not followed; an unreadable folder is doubt.
fn find_user_data_on_disk(
    rules: &UserDataRules,
    candidate: &Path,
    depth: Option<usize>,
) -> Result<Option<PathBuf>, Doubt> {
    let mut stack: Vec<(PathBuf, usize)> = vec![(candidate.to_path_buf(), 1)];
    while let Some((dir, level)) = stack.pop() {
        let entries =
            fs::read_dir(&dir).map_err(|e| Doubt(format!("cannot read {}: {e}", dir.display())))?;
        for entry in entries {
            let entry = entry.map_err(|e| Doubt(format!("cannot read {}: {e}", dir.display())))?;
            let file_type = entry
                .file_type()
                .map_err(|e| Doubt(format!("cannot look at {}: {e}", entry.path().display())))?;
            if file_type.is_dir() {
                if depth.map_or(true, |d| level < d) {
                    stack.push((entry.path(), level + 1));
                }
            } else if rules.matches(&entry.file_name().to_string_lossy()) {
                return Ok(Some(entry.path()));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway tree with plain helpers to lay out a project.
    struct Tree {
        _tmp: tempfile::TempDir,
        root: PathBuf,
    }

    impl Tree {
        fn new() -> Tree {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            Tree { _tmp: tmp, root }
        }
        fn path(&self, rel: &str) -> PathBuf {
            self.root.join(rel)
        }
        fn file(&self, rel: &str, content: &str) -> &Tree {
            let p = self.path(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
            self
        }
        fn dir(&self, rel: &str) -> &Tree {
            fs::create_dir_all(self.path(rel)).unwrap();
            self
        }
        fn judge(&self, rel: &str) -> Verdict {
            let p = self.path(rel);
            judge(&p.display().to_string(), &p, UserData::Disk)
        }
        /// A package-manager project with a lock and the manager's marker.
        fn npm_project(&self, rel: &str) -> &Tree {
            self.file(&format!("{rel}/package.json"), "{}")
                .file(&format!("{rel}/package-lock.json"), "{}")
                .file(&format!("{rel}/node_modules/.package-lock.json"), "{}")
        }
    }

    fn rebuilt(v: Verdict) -> Rebuild {
        match v {
            Verdict::Rebuilt(r) => r,
            Verdict::Keep(k) => panic!("expected rebuilt, kept as {:?}: {}", k.reason, k.detail),
        }
    }

    fn kept(v: Verdict) -> Kept {
        match v {
            Verdict::Keep(k) => k,
            Verdict::Rebuilt(r) => panic!("expected kept, got rebuilt by {}", r.rebuild_command),
        }
    }

    fn assert_unknown(v: Verdict, needle: &str) {
        let k = kept(v);
        assert_eq!(k.reason, KeepReason::UnknownOrigin, "{}", k.detail);
        assert_eq!(k.label, Some(Label::Unknown));
        assert!(
            k.detail.contains(needle),
            "{needle:?} not in {:?}",
            k.detail
        );
    }

    fn assert_gone(v: Verdict, needle: &str) {
        let k = kept(v);
        assert_eq!(k.reason, KeepReason::NotRebuildable, "{}", k.detail);
        assert_eq!(k.label, Some(Label::GoneForEver));
        assert!(
            k.detail.contains(needle),
            "{needle:?} not in {:?}",
            k.detail
        );
    }

    // --- the rules file ----------------------------------------------------

    #[test]
    fn shipped_rules_load_and_pass_validation() {
        let rules = rules().expect("the embedded rules file must be valid");
        assert!(rules.rebuilt.len() >= 10);
        assert!(!rules.skip_inside.is_empty());
    }

    #[test]
    fn a_rule_that_asks_for_no_evidence_is_rejected() {
        let text = r#"
            version = 1
            skip_inside = []
            [user_data]
            names = [".env"]
            extensions = []
            prefixes = []
            [[rebuilt]]
            id = "by-name"
            tool = "x"
            names = ["build"]
            command = "make"
        "#;
        let err = RuleSet::parse(text).unwrap_err();
        assert!(err.contains("name alone"), "{err}");
    }

    #[test]
    fn a_rule_that_only_forbids_things_is_rejected() {
        let text = r#"
            version = 1
            skip_inside = []
            [user_data]
            names = [".env"]
            extensions = []
            prefixes = []
            [[rebuilt]]
            id = "negative"
            tool = "x"
            names = ["build"]
            command = "make"
            beside_none_of = ["README"]
        "#;
        assert!(RuleSet::parse(text).is_err());
    }

    #[test]
    fn typos_duplicate_ids_and_escaping_entries_are_rejected() {
        let head = r#"
            version = 1
            skip_inside = []
            [user_data]
            names = [".env"]
            extensions = []
            prefixes = []
        "#;
        let rule = |extra: &str| {
            format!(
                "{head}[[rebuilt]]\nid = \"a\"\ntool = \"x\"\nnames = [\"build\"]\ncommand = \"make\"\nbeside_all = [\"Makefile\"]\n{extra}"
            )
        };
        assert!(RuleSet::parse(&rule("")).is_ok());
        assert!(
            RuleSet::parse(&rule("beside_alll = [\"x\"]")).is_err(),
            "typo"
        );
        assert!(RuleSet::parse(&rule("inside_all = [\"../x\"]")).is_err());
        assert!(RuleSet::parse(&rule("inside_all = [\"/etc/passwd\"]")).is_err());
        assert!(RuleSet::parse(&rule("check = \"made_up\"")).is_err());
        assert!(RuleSet::parse(&rule("user_data_depth = 0")).is_err());
        let twice = format!(
            "{}\n[[rebuilt]]\nid = \"a\"\ntool = \"y\"\nnames = [\"dist\"]\ncommand = \"make\"\nbeside_all = [\"Makefile\"]\n",
            rule("")
        );
        assert!(RuleSet::parse(&twice).unwrap_err().contains("duplicate"));
        let slashed = rule("").replace("names = [\"build\"]", "names = [\"a/build\"]");
        assert!(RuleSet::parse(&slashed).is_err());
    }

    #[test]
    fn a_new_rule_in_the_data_needs_no_code() {
        // A made-up tool, taught by data alone.
        let text = r#"
            version = 1
            skip_inside = []
            [user_data]
            names = [".env"]
            extensions = []
            prefixes = []
            [[rebuilt]]
            id = "zig"
            tool = "zig"
            names = ["zig-out"]
            command = "zig build"
            beside_all = ["build.zig"]
            inside_one_of = ["bin/"]
        "#;
        let set = RuleSet::parse(text).unwrap();
        let t = Tree::new();
        t.file("p/build.zig", "x").dir("p/zig-out/bin");
        let p = t.path("p/zig-out");
        let v = judge_with(&set, &p.display().to_string(), &p, UserData::Disk);
        assert_eq!(rebuilt(v).rebuild_command, "zig build");
        t.dir("q/zig-out/bin");
        let q = t.path("q/zig-out");
        assert_unknown(
            judge_with(&set, &q.display().to_string(), &q, UserData::Disk),
            "no build.zig beside it",
        );
    }

    #[test]
    fn this_module_never_starts_a_process() {
        // The command in the rules is text for people.
        let source = include_str!("rebuild.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for needle in ["std::process", "Command::new", "process::Command"] {
            assert!(!production.contains(needle), "found {needle}");
        }
    }

    // --- every rule, from its own data ---------------------------------------

    fn lock_content(file: &str) -> &'static str {
        match file {
            "uv.lock" | "poetry.lock" | "pdm.lock" => {
                "version = 1\n[[package]]\nname = \"requests\"\nversion = \"2.0\"\n"
            }
            "Pipfile.lock" => r#"{"default": {"requests": {}}, "develop": {}}"#,
            f if f.starts_with("requirements") || f.ends_with("requirements.txt") => {
                "requests==2.0\n"
            }
            "pyproject.toml" => "[project]\nname = \"proj\"\n",
            _ => "x",
        }
    }

    /// Lay out a project that satisfies `rule`, leaving out what `skip` names.
    fn fixture(rule: &Rule, t: &Tree, skip: &str) -> PathBuf {
        let name = &rule.names[0];
        let base = format!("p-{}", rule.id);
        let write = |dir: &str, entry: &str| {
            if skip == entry {
                return;
            }
            let rel = format!("{dir}/{}", entry.trim_end_matches('/'));
            if entry.ends_with('/') {
                t.dir(&rel);
            } else {
                t.file(&rel, lock_content(entry));
            }
        };
        let inside = format!("{base}/{name}");
        t.dir(&inside);
        for e in &rule.beside_all {
            write(&base, e);
        }
        if let Some(first) = rule.beside_one_of.first() {
            if skip != "<beside_one_of>" {
                write(&base, first);
            }
        }
        for e in &rule.inside_all {
            write(&inside, e);
        }
        if let Some(first) = rule.inside_one_of.first() {
            if skip != "<inside_one_of>" {
                write(&inside, first);
            }
        }
        match rule.check {
            Some(Check::PycacheSources) => {
                if skip != "<source>" {
                    t.file(&format!("{base}/mod.py"), "x");
                }
                t.file(&format!("{inside}/mod.cpython-311.pyc"), "x");
            }
            Some(Check::PythonPackagesListed) => {
                let site = format!("{inside}/lib/python3.11/site-packages");
                installed_package(t, &site, "requests-2.0");
                installed_package(t, &site, "pip-24.0");
                if skip == "<hand-installed>" {
                    installed_package(t, &site, "numpy-1.0");
                }
            }
            None => {}
        }
        t.path(&inside)
    }

    /// What `pip` leaves: `<name>-<version>.dist-info` with a `RECORD` that
    /// names the package's own folder and the `RECORD` itself.
    fn installed_package(t: &Tree, site: &str, name_version: &str) {
        let module = name_version.split('-').next().unwrap();
        t.file(&format!("{site}/{module}/__init__.py"), "x");
        t.file(
            &format!("{site}/{name_version}.dist-info/RECORD"),
            &format!("{module}/__init__.py,sha256=x,1\n{name_version}.dist-info/RECORD,,\n"),
        );
    }

    fn judge_path(p: &Path) -> Verdict {
        judge(&p.display().to_string(), p, UserData::Disk)
    }

    #[test]
    fn every_rule_accepts_a_project_built_from_its_own_data() {
        for rule in &rules().unwrap().rebuilt {
            let t = Tree::new();
            let p = fixture(rule, &t, "");
            let got = rebuilt(judge_path(&p));
            assert_eq!(got.label, Label::Rebuilt, "{}", rule.id);
            assert_eq!(got.rebuild_command, rule.command, "{}", rule.id);
            assert!(!got.evidence.is_empty(), "{}", rule.id);
        }
    }

    #[test]
    fn every_rule_fails_closed_when_any_one_thing_it_asks_for_is_missing() {
        for rule in &rules().unwrap().rebuilt {
            let mut drops: Vec<String> = Vec::new();
            drops.extend(rule.beside_all.iter().cloned());
            drops.extend(rule.inside_all.iter().cloned());
            if !rule.beside_one_of.is_empty() {
                drops.push("<beside_one_of>".into());
            }
            if !rule.inside_one_of.is_empty() {
                drops.push("<inside_one_of>".into());
            }
            match rule.check {
                Some(Check::PycacheSources) => drops.push("<source>".into()),
                Some(Check::PythonPackagesListed) => drops.push("<hand-installed>".into()),
                None => {}
            }
            assert!(!drops.is_empty(), "{} asks for nothing", rule.id);
            for skip in drops {
                let t = Tree::new();
                let p = fixture(rule, &t, &skip);
                let v = judge_path(&p);
                assert!(
                    matches!(v, Verdict::Keep(_)),
                    "rule {} still rebuilt without {skip}",
                    rule.id
                );
            }
        }
    }

    #[test]
    fn every_rule_is_defeated_by_what_it_forbids() {
        for rule in &rules().unwrap().rebuilt {
            for (forbidden, beside) in rule
                .beside_none_of
                .iter()
                .map(|e| (e, true))
                .chain(rule.inside_none_of.iter().map(|e| (e, false)))
            {
                let t = Tree::new();
                let p = fixture(rule, &t, "");
                let at = if beside {
                    p.parent().unwrap().to_path_buf()
                } else {
                    p.clone()
                };
                let rel = forbidden.trim_end_matches('/');
                if forbidden.ends_with('/') {
                    fs::create_dir_all(at.join(rel)).unwrap();
                } else {
                    fs::write(at.join(rel), "x").unwrap();
                }
                assert!(
                    matches!(judge_path(&p), Verdict::Keep(_)),
                    "rule {} ignores {forbidden}",
                    rule.id
                );
            }
        }
    }

    #[test]
    fn a_link_is_never_evidence_and_neither_is_an_empty_file_beside() {
        for rule in rules()
            .unwrap()
            .rebuilt
            .iter()
            .filter(|r| r.id == "node_modules-npm")
        {
            // A lockfile that is a link.
            let t = Tree::new();
            let p = fixture(rule, &t, "");
            let lock = t.path("p-node_modules-npm/package-lock.json");
            fs::remove_file(&lock).unwrap();
            t.file("elsewhere/lock.json", "{}");
            std::os::unix::fs::symlink(t.path("elsewhere/lock.json"), &lock).unwrap();
            assert_unknown(
                judge_path(&p),
                "no package-lock.json or npm-shrinkwrap.json beside it",
            );
            // An empty one.
            fs::remove_file(&lock).unwrap();
            fs::write(&lock, "").unwrap();
            assert_unknown(
                judge_path(&p),
                "no package-lock.json or npm-shrinkwrap.json beside it",
            );
            // The marker inside being a folder instead of a file.
            fs::write(&lock, "{}").unwrap();
            fs::remove_file(p.join(".package-lock.json")).unwrap();
            fs::create_dir(p.join(".package-lock.json")).unwrap();
            assert_unknown(judge_path(&p), "inside it");
        }
    }

    // --- node_modules --------------------------------------------------------

    #[test]
    fn npm_node_modules_names_the_command_and_the_evidence() {
        let t = Tree::new();
        t.npm_project("app");
        let r = rebuilt(t.judge("app/node_modules"));
        assert_eq!(r.rebuild_command, "npm ci");
        assert!(r.evidence.contains("package-lock.json"), "{}", r.evidence);
        assert!(r.evidence.contains(".package-lock.json"), "{}", r.evidence);
    }

    #[test]
    fn pnpm_and_yarn_projects_name_their_own_commands() {
        let cases = [
            (
                "pnpm-lock.yaml",
                ".modules.yaml",
                "pnpm install --frozen-lockfile",
            ),
            (
                "yarn.lock",
                ".yarn-integrity",
                "yarn install --frozen-lockfile",
            ),
            ("yarn.lock", ".yarn-state.yml", "yarn install --immutable"),
        ];
        for (lock, marker, command) in cases {
            let t = Tree::new();
            t.file("app/package.json", "{}")
                .file(&format!("app/{lock}"), "x")
                .file(&format!("app/node_modules/{marker}"), "x");
            assert_eq!(
                rebuilt(t.judge("app/node_modules")).rebuild_command,
                command
            );
        }
    }

    #[test]
    fn node_modules_without_a_lockfile_is_unknown_because_versions_could_change() {
        let t = Tree::new();
        t.file("app/package.json", "{}")
            .file("app/node_modules/.package-lock.json", "{}");
        assert_unknown(
            t.judge("app/node_modules"),
            "no package-lock.json or npm-shrinkwrap.json beside it",
        );
        // Every manager is named in what was looked for.
        let detail = kept(t.judge("app/node_modules")).detail;
        for tool in ["npm", "pnpm", "yarn"] {
            assert!(detail.contains(tool), "{detail}");
        }
    }

    #[test]
    fn a_bare_node_modules_is_unknown() {
        let t = Tree::new();
        t.dir("app/node_modules/left-pad");
        assert_unknown(t.judge("app/node_modules"), "no package.json beside it");
    }

    #[test]
    fn a_lockfile_of_another_manager_does_not_vouch_for_the_folder() {
        let t = Tree::new();
        // pnpm made it; only an npm lockfile is beside.
        t.file("a/package.json", "{}")
            .file("a/package-lock.json", "{}")
            .file("a/node_modules/.modules.yaml", "x");
        assert_unknown(t.judge("a/node_modules"), "no .package-lock.json inside it");
        // npm made it; only a pnpm lockfile is beside.
        t.file("b/package.json", "{}")
            .file("b/pnpm-lock.yaml", "x")
            .file("b/node_modules/.package-lock.json", "{}");
        assert_unknown(t.judge("b/node_modules"), "no .modules.yaml inside it");
    }

    #[test]
    fn node_modules_of_an_old_npm_with_no_marker_is_unknown() {
        let t = Tree::new();
        t.file("app/package.json", "{}")
            .file("app/package-lock.json", "{}")
            .dir("app/node_modules/x");
        assert_unknown(
            t.judge("app/node_modules"),
            "no .package-lock.json inside it",
        );
    }

    #[test]
    fn patched_dependencies_keep_node_modules_whichever_tool_patched_them() {
        for patches in ["patches", ".yarn/patches"] {
            let t = Tree::new();
            t.npm_project("app").dir(&format!("app/{patches}"));
            assert_unknown(t.judge("app/node_modules"), "hand-made changes");
        }
    }

    #[test]
    fn a_node_modules_inside_another_one_is_unknown_even_with_a_lockfile_beside_it() {
        let t = Tree::new();
        t.npm_project("app")
            .file("app/node_modules/pkg/package.json", "{}")
            .file("app/node_modules/pkg/package-lock.json", "{}")
            .file("app/node_modules/pkg/node_modules/.package-lock.json", "{}");
        // The evidence is all there...
        assert!(matches!(t.judge("app/node_modules"), Verdict::Rebuilt(_)));
        // ...but it belongs to the package that is installed.
        assert_unknown(
            t.judge("app/node_modules/pkg/node_modules"),
            "belongs to the tool that fills it",
        );
    }

    #[test]
    fn a_dist_or_build_of_an_installed_package_is_unknown() {
        let t = Tree::new();
        t.npm_project("app")
            .file("app/node_modules/lib/package.json", "{}")
            .file("app/node_modules/lib/tsconfig.json", "{}")
            .file("app/node_modules/lib/dist/tsconfig.tsbuildinfo", "{}");
        assert_unknown(t.judge("app/node_modules/lib/dist"), "inside");
    }

    #[test]
    fn a_workspace_member_node_modules_has_no_lockfile_beside_it_and_is_unknown() {
        let t = Tree::new();
        t.npm_project("repo")
            .file("repo/packages/a/package.json", "{}")
            .file("repo/packages/a/node_modules/.package-lock.json", "{}");
        assert_unknown(
            t.judge("repo/packages/a/node_modules"),
            "no package-lock.json",
        );
    }

    // --- target --------------------------------------------------------------

    #[test]
    fn cargo_target_needs_cargo_toml_and_cargos_own_marker() {
        for marker in [".rustc_info.json", "CACHEDIR.TAG"] {
            let t = Tree::new();
            t.file("c/Cargo.toml", "[package]")
                .file(&format!("c/target/{marker}"), "x");
            let r = rebuilt(t.judge("c/target"));
            assert_eq!(r.rebuild_command, "cargo build");
            assert!(r.evidence.contains("Cargo.toml") && r.evidence.contains(marker));
        }
    }

    #[test]
    fn a_target_folder_that_is_not_cargos_stays_unknown() {
        let t = Tree::new();
        // Cargo.toml beside, but nothing says cargo built it (a hand-made folder).
        t.file("a/Cargo.toml", "[package]")
            .file("a/target/notes.txt", "mine");
        assert_unknown(
            t.judge("a/target"),
            "no .rustc_info.json or CACHEDIR.TAG inside it",
        );
        // A shared CARGO_TARGET_DIR: marker, but no Cargo.toml beside, so no
        // command can be named.
        t.file("shared/target/.rustc_info.json", "x");
        assert_unknown(t.judge("shared/target"), "no Cargo.toml beside it");
        // A `src/target` module folder of a crate, like the one that once broke a host.
        t.file("crate/Cargo.toml", "[package]")
            .file("crate/src/target/mod.rs", "pub fn f() {}");
        assert_unknown(t.judge("crate/src/target"), "no Cargo.toml beside it");
    }

    #[test]
    fn maven_target_needs_pom_xml_and_a_maven_folder_inside() {
        let t = Tree::new();
        t.file("m/pom.xml", "<project/>")
            .dir("m/target/maven-status");
        assert_eq!(rebuilt(t.judge("m/target")).rebuild_command, "mvn package");
        t.file("n/pom.xml", "<project/>")
            .file("n/target/readme.txt", "x");
        assert_unknown(t.judge("n/target"), "no maven-status/");
    }

    // --- virtual environments ------------------------------------------------

    fn venv(t: &Tree, rel: &str, packages: &[&str]) {
        t.file(&format!("{rel}/pyvenv.cfg"), "home = /usr/bin\n");
        t.dir(&format!("{rel}/lib/python3.12/site-packages"));
        for p in packages {
            installed_package(t, &format!("{rel}/lib/python3.12/site-packages"), p);
        }
    }

    fn locked_project(t: &Tree) {
        t.file("p/pyproject.toml", "[project]\nname = \"proj\"\n")
            .file(
                "p/uv.lock",
                "version = 1\n[[package]]\nname = \"requests\"\n",
            );
    }

    #[test]
    fn a_package_copied_into_site_packages_by_hand_makes_the_venv_unknown() {
        let t = Tree::new();
        locked_project(&t);
        venv(&t, "p/.venv", &["requests-2.0"]);
        assert!(matches!(t.judge("p/.venv"), Verdict::Rebuilt(_)));
        // A folder and a lone module nobody installed.
        t.file(
            "p/.venv/lib/python3.12/site-packages/mything/__init__.py",
            "x",
        );
        assert_unknown(t.judge("p/.venv"), "mything");
        assert_unknown(t.judge("p/.venv"), "copied in by hand");
        fs::remove_dir_all(t.path("p/.venv/lib/python3.12/site-packages/mything")).unwrap();
        t.file("p/.venv/lib/python3.12/site-packages/helper.py", "x");
        assert_unknown(t.judge("p/.venv"), "helper.py");
    }

    #[test]
    fn what_a_venv_makes_for_itself_and_pycache_are_not_stray() {
        let t = Tree::new();
        locked_project(&t);
        venv(&t, "p/.venv", &["requests-2.0"]);
        let site = "p/.venv/lib/python3.12/site-packages";
        t.file(&format!("{site}/_virtualenv.py"), "x")
            .file(&format!("{site}/_virtualenv.pth"), "x")
            .file(&format!("{site}/distutils-precedence.pth"), "x")
            .file(&format!("{site}/__pycache__/a.pyc"), "x");
        assert!(matches!(t.judge("p/.venv"), Verdict::Rebuilt(_)));
    }

    #[test]
    fn a_dist_info_with_no_file_list_makes_the_venv_unknown() {
        let t = Tree::new();
        locked_project(&t);
        venv(&t, "p/.venv", &["requests-2.0"]);
        fs::remove_file(
            t.path("p/.venv/lib/python3.12/site-packages/requests-2.0.dist-info/RECORD"),
        )
        .unwrap();
        assert_unknown(t.judge("p/.venv"), "no RECORD or top_level.txt");
        // A top_level.txt names what it owns instead.
        t.file(
            "p/.venv/lib/python3.12/site-packages/requests-2.0.dist-info/top_level.txt",
            "requests\n",
        );
        assert!(matches!(t.judge("p/.venv"), Verdict::Rebuilt(_)));
    }

    #[test]
    fn a_venv_whose_every_package_is_in_the_lock_is_rebuilt() {
        let t = Tree::new();
        t.file("p/pyproject.toml", "[project]\nname = \"proj\"\n")
            .file(
                "p/uv.lock",
                "version = 1\n[[package]]\nname = \"Typing_Extensions\"\n[[package]]\nname = \"proj\"\n",
            );
        venv(
            &t,
            "p/.venv",
            &["typing_extensions-4.0", "pip-24.0", "proj-0.1"],
        );
        let r = rebuilt(t.judge("p/.venv"));
        assert_eq!(r.rebuild_command, "uv sync --frozen");
        assert!(r.evidence.contains("uv.lock"), "{}", r.evidence);
    }

    #[test]
    fn a_package_installed_by_hand_makes_the_venv_unknown_and_is_named() {
        let t = Tree::new();
        t.file("p/pyproject.toml", "[project]\nname = \"proj\"\n")
            .file(
                "p/uv.lock",
                "version = 1\n[[package]]\nname = \"requests\"\n",
            );
        venv(&t, "p/.venv", &["requests-2.0", "jupyterlab-4.0"]);
        assert_unknown(t.judge("p/.venv"), "jupyterlab");
        assert_unknown(t.judge("p/.venv"), "installed by hand");
    }

    #[test]
    fn pyproject_alone_or_no_pyvenv_cfg_leaves_a_venv_unknown() {
        let t = Tree::new();
        t.file("a/pyproject.toml", "[project]\nname = \"a\"\n");
        venv(&t, "a/.venv", &[]);
        assert_unknown(t.judge("a/.venv"), "no uv.lock beside it");
        // A lock, but the folder is not a virtual environment.
        t.file("b/pyproject.toml", "[project]\nname = \"b\"\n")
            .file("b/uv.lock", "version = 1\n[[package]]\nname = \"x\"\n")
            .dir("b/.venv/lib");
        assert_unknown(t.judge("b/.venv"), "no pyvenv.cfg inside it");
    }

    #[test]
    fn requirements_must_pin_every_package() {
        let t = Tree::new();
        t.file("ok/requirements.txt", "# pinned\nflask==3.0.0 ; python_version > '3.8'\nclick[extra]==8.1 \\\n    --hash=sha256:abc\n--index-url https://pypi.org/simple\n-e .\n");
        venv(&t, "ok/.venv", &["flask-3.0.0", "click-8.1"]);
        let r = rebuilt(t.judge("ok/.venv"));
        assert_eq!(r.rebuild_command, "pip install -r requirements.txt");

        for (name, text) in [
            ("range", "flask>=3\n"),
            ("bare", "flask\n"),
            ("include", "-r base.txt\nflask==3\n"),
            ("url", "https://example.com/pkg.whl\n"),
            ("path", "-e ../other\n"),
        ] {
            t.file(&format!("{name}/requirements.txt"), text);
            venv(&t, &format!("{name}/.venv"), &["flask-3"]);
            assert_unknown(
                t.judge(&format!("{name}/.venv")),
                "does not pin every package",
            );
        }
    }

    #[test]
    fn pipenv_and_poetry_locks_are_read_too() {
        let t = Tree::new();
        t.file("pe/Pipfile", "x").file(
            "pe/Pipfile.lock",
            r#"{"default": {"Django": {}}, "develop": {"pytest": {}}}"#,
        );
        venv(&t, "pe/.venv", &["django-5.0", "pytest-8.0"]);
        assert_eq!(rebuilt(t.judge("pe/.venv")).rebuild_command, "pipenv sync");

        t.file("po/pyproject.toml", "[tool.poetry]\nname = \"my_app\"\n")
            .file("po/poetry.lock", "[[package]]\nname = \"attrs\"\n");
        venv(&t, "po/.venv", &["attrs-23", "my_app-0.1"]);
        assert_eq!(
            rebuilt(t.judge("po/.venv")).rebuild_command,
            "poetry install"
        );
    }

    #[test]
    fn a_broken_lock_is_doubt_and_keeps_the_venv() {
        let t = Tree::new();
        t.file("p/pyproject.toml", "[project]\nname = \"p\"\n")
            .file("p/uv.lock", "this is = not [ toml");
        venv(&t, "p/.venv", &[]);
        assert_unknown(t.judge("p/.venv"), "cannot use");
    }

    // --- __pycache__ ---------------------------------------------------------

    #[test]
    fn pycache_is_rebuilt_while_every_pyc_has_its_source() {
        let t = Tree::new();
        t.file("pkg/a.py", "x")
            .file("pkg/__init__.py", "")
            .file("pkg/__pycache__/a.cpython-311.pyc", "x")
            .file("pkg/__pycache__/a.cpython-311.opt-1.pyc", "x")
            .file("pkg/__pycache__/__init__.cpython-311.pyc", "x");
        let r = rebuilt(t.judge("pkg/__pycache__"));
        assert_eq!(r.rebuild_command, "python -m compileall .");
        assert!(r.evidence.contains("3 .pyc"), "{}", r.evidence);
    }

    #[test]
    fn a_pyc_whose_source_is_gone_is_gone_for_ever() {
        let t = Tree::new();
        t.file("pkg/a.py", "x")
            .file("pkg/__pycache__/a.cpython-311.pyc", "x")
            .file("pkg/__pycache__/deleted_work.cpython-311.pyc", "x");
        assert_gone(t.judge("pkg/__pycache__"), "deleted_work.cpython-311.pyc");
    }

    #[test]
    fn an_odd_or_empty_pycache_is_unknown() {
        let t = Tree::new();
        t.file("a/m.py", "x")
            .file("a/__pycache__/m.cpython-311.pyc", "x")
            .file("a/__pycache__/notes.txt", "mine");
        assert_unknown(t.judge("a/__pycache__"), "notes.txt is not a .pyc file");
        t.dir("b/__pycache__");
        assert_unknown(t.judge("b/__pycache__"), "no .pyc");
        t.file("c/m.py", "x")
            .file("c/__pycache__/m.cpython-311.pyc", "x")
            .dir("c/__pycache__/sub");
        assert_unknown(t.judge("c/__pycache__"), "not a .pyc file");
        // A source that is a link is not a source.
        t.file("d/real.py", "x")
            .file("d/__pycache__/m.cpython-311.pyc", "x");
        std::os::unix::fs::symlink(t.path("d/real.py"), t.path("d/m.py")).unwrap();
        assert_unknown(t.judge("d/__pycache__"), "not a plain file");
    }

    // --- .gradle, .next, .pytest_cache ---------------------------------------

    #[test]
    fn a_project_gradle_cache_is_rebuilt_but_gradles_user_home_is_never_deleted() {
        let t = Tree::new();
        t.file("proj/build.gradle", "x")
            .dir("proj/.gradle/buildOutputCleanup");
        assert_eq!(
            rebuilt(t.judge("proj/.gradle")).rebuild_command,
            "gradle build"
        );

        // ~/.gradle: settings, credentials and init scripts written by hand.
        t.file("home/.gradle/gradle.properties", "signing.password=secret")
            .dir("home/.gradle/caches");
        assert_gone(t.judge("home/.gradle"), "gradle.properties");
        t.file("home2/.gradle/init.d/x.gradle", "x")
            .dir("home2/.gradle/wrapper");
        assert_gone(t.judge("home2/.gradle"), "init.d/");
        // A user home with only caches and a build file beside it by chance.
        t.file("home3/build.gradle", "x")
            .dir("home3/.gradle/caches")
            .dir("home3/.gradle/buildOutputCleanup");
        assert_unknown(t.judge("home3/.gradle"), "caches/ is inside it");
        // No build file beside: unknown.
        t.dir("lone/.gradle/buildOutputCleanup");
        assert_unknown(t.judge("lone/.gradle"), "no build.gradle");
    }

    #[test]
    fn next_and_pytest_caches_are_rebuilt_only_with_their_tools_marker() {
        let t = Tree::new();
        t.file("web/package.json", "{}")
            .file("web/.next/BUILD_ID", "x");
        assert_eq!(rebuilt(t.judge("web/.next")).rebuild_command, "next build");
        t.file("web2/.next/BUILD_ID", "x");
        assert_unknown(t.judge("web2/.next"), "no package.json beside it");
        t.file("web3/package.json", "{}")
            .file("web3/.next/notes.md", "mine");
        assert_unknown(t.judge("web3/.next"), "BUILD_ID");

        t.file(
            "t/.pytest_cache/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .dir("t/.pytest_cache/v/cache");
        assert_eq!(
            rebuilt(t.judge("t/.pytest_cache")).rebuild_command,
            "pytest"
        );
        t.file("u/.pytest_cache/todo.txt", "mine");
        assert_unknown(t.judge("u/.pytest_cache"), "no CACHEDIR.TAG inside it");
    }

    // --- build and dist: generic names --------------------------------------

    #[test]
    fn build_folders_need_their_tools_marker() {
        let t = Tree::new();
        t.file("g/build.gradle", "x").dir("g/build/classes");
        assert_eq!(rebuilt(t.judge("g/build")).rebuild_command, "gradle build");
        t.file("c/CMakeLists.txt", "x")
            .file("c/build/CMakeCache.txt", "x");
        assert!(rebuilt(t.judge("c/build"))
            .rebuild_command
            .contains("cmake"));
        t.file("m/meson.build", "x").dir("m/build/meson-private");
        assert!(rebuilt(t.judge("m/build"))
            .rebuild_command
            .contains("meson"));
        t.file("ts/package.json", "{}")
            .file("ts/tsconfig.json", "{}")
            .file("ts/dist/tsconfig.tsbuildinfo", "{}");
        assert_eq!(rebuilt(t.judge("ts/dist")).rebuild_command, "tsc --build");
    }

    #[test]
    fn a_build_or_dist_that_is_only_a_guess_is_unknown() {
        let t = Tree::new();
        // package.json beside: some script may write dist/, may not.
        t.file("js/package.json", "{}")
            .file("js/dist/bundle.js", "x");
        assert_unknown(t.judge("js/dist"), "no tsconfig.json beside it");
        t.file("js/build/out.js", "x");
        assert_unknown(t.judge("js/build"), "Looked for");
        // Python release files.
        t.file("py/pyproject.toml", "[project]\nname='x'\n")
            .file("py/dist/x-1.0-py3-none-any.whl", "x");
        assert_unknown(t.judge("py/dist"), "Looked for");
        // A gradle build file beside, but nothing in build/ shows gradle wrote it.
        t.file("g/build.gradle", "x")
            .file("g/build/my-release-notes.txt", "mine");
        assert_unknown(t.judge("g/build"), "no classes/");
        // Nothing at all.
        t.dir("bare/build");
        assert_unknown(t.judge("bare/build"), "no CMakeLists.txt beside it");
    }

    #[test]
    fn an_unknown_folder_says_what_was_looked_for_once_per_missing_thing() {
        let t = Tree::new();
        t.dir("p/node_modules");
        let detail = kept(t.judge("p/node_modules")).detail;
        // The four managers share one reason: it is told once, with all names.
        assert_eq!(
            detail.matches("no package.json beside it").count(),
            1,
            "{detail}"
        );
        assert!(
            detail.contains("npm, pnpm, yarn, yarn (berry): no package.json beside it"),
            "{detail}"
        );
    }

    // --- user data inside -----------------------------------------------------

    fn gradle_build(t: &Tree, rel: &str) {
        t.file(&format!("{rel}/build.gradle"), "x")
            .dir(&format!("{rel}/build/classes"));
    }

    #[test]
    fn files_people_make_by_hand_make_the_folder_gone_for_ever() {
        for name in [
            ".env",
            ".ENV",
            ".env.local",
            ".envrc",
            "data.sqlite",
            "data.sqlite3",
            "app.db",
            "cert.pem",
            "tls.KEY",
            "store.p12",
            "id_rsa",
            "id_ed25519",
            "vault.kdbx",
            "credentials.json",
        ] {
            let t = Tree::new();
            gradle_build(&t, "g");
            t.file(&format!("g/build/exports/{name}"), "secret");
            assert_gone(t.judge("g/build"), name);
        }
    }

    #[test]
    fn templates_and_system_noise_do_not_count_as_user_data() {
        let t = Tree::new();
        gradle_build(&t, "g");
        for name in [
            ".env.example",
            ".env.sample",
            ".env.template",
            "Thumbs.db",
            "env",
            "my.dbx",
            ".db",
        ] {
            t.file(&format!("g/build/{name}"), "x");
        }
        assert!(matches!(t.judge("g/build"), Verdict::Rebuilt(_)));
    }

    #[test]
    fn package_folders_only_look_two_levels_down_for_user_data() {
        let t = Tree::new();
        t.npm_project("app")
            // A test fixture of an installed package: normal, not user data.
            .file("app/node_modules/pkg/test/fixtures/server.key", "x");
        assert!(matches!(t.judge("app/node_modules"), Verdict::Rebuilt(_)));
        // But a hand-made file at the top or one folder down is.
        t.file("app/node_modules/.env", "SECRET=1");
        assert_gone(t.judge("app/node_modules"), ".env");
        fs::remove_file(t.path("app/node_modules/.env")).unwrap();
        t.file("app/node_modules/pkg/app.sqlite", "x");
        assert_gone(t.judge("app/node_modules"), "pkg/app.sqlite");
    }

    #[test]
    fn a_venv_holding_a_hand_made_file_next_to_site_packages_is_gone_for_ever() {
        let t = Tree::new();
        t.file("p/pyproject.toml", "[project]\nname = \"proj\"\n")
            .file(
                "p/uv.lock",
                "version = 1\n[[package]]\nname = \"requests\"\n",
            );
        venv(&t, "p/.venv", &["requests-2.0"]);
        assert!(matches!(t.judge("p/.venv"), Verdict::Rebuilt(_)));
        t.file("p/.venv/lib/python3.12/prod.db", "x");
        assert_gone(t.judge("p/.venv"), "prod.db");
    }

    #[test]
    fn the_listing_asks_the_snapshot_and_finds_what_is_not_on_disk() {
        let t = Tree::new();
        gradle_build(&t, "g");
        let listed = t.path("g/build").display().to_string();
        let index = UserDataIndex::of(&[&format!("{listed}/exports/prod.sqlite")]);
        let v = judge(&listed, &t.path("g/build"), UserData::Snapshot(&index));
        assert_gone(v, "exports/prod.sqlite");
        // The same folder with an empty index is rebuilt.
        let empty = UserDataIndex::default();
        assert!(matches!(
            judge(&listed, &t.path("g/build"), UserData::Snapshot(&empty)),
            Verdict::Rebuilt(_)
        ));
    }

    #[test]
    fn the_listing_reports_user_data_in_a_folder_that_has_no_evidence_too() {
        let t = Tree::new();
        t.dir("p/dist");
        let listed = t.path("p/dist").display().to_string();
        let index = UserDataIndex::of(&[&format!("{listed}/.env")]);
        assert_gone(
            judge(&listed, &t.path("p/dist"), UserData::Snapshot(&index)),
            ".env",
        );
    }

    #[test]
    fn index_lookup_respects_folder_boundaries_and_depth() {
        let index = UserDataIndex::of(&[
            "/a/build2/x.db",
            "/a/build/deep/er/y.db",
            "/a/build.old/z.db",
            "/b/build/.env",
        ]);
        assert_eq!(
            index.find_under("/a/build", None),
            Some("/a/build/deep/er/y.db")
        );
        assert_eq!(index.find_under("/a/build", Some(2)), None);
        assert_eq!(
            index.find_under("/a/build", Some(3)),
            Some("/a/build/deep/er/y.db")
        );
        assert_eq!(
            index.find_under("/a/build2", Some(1)),
            Some("/a/build2/x.db")
        );
        assert_eq!(index.find_under("/a/buil", None), None);
        assert_eq!(index.find_under("/c/build", None), None);
        assert_eq!(index.find_under("/b/build", Some(1)), Some("/b/build/.env"));
    }

    #[test]
    fn index_loads_from_a_snapshot_and_keeps_only_user_data_names() {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        crate::db::create_schema(&conn).unwrap();
        for (path, name, is_dir) in [
            ("/p/build", "build", true),
            ("/p/build/.env", ".env", false),
            ("/p/build/.env.example", ".env.example", false),
            ("/p/build/a.SQLite", "a.SQLite", false),
            ("/p/build/b.txt", "b.txt", false),
            ("/p/build/.env", ".env", true),
            ("/p/build/thumbs.db", "thumbs.db", false),
        ] {
            conn.execute(
                "INSERT INTO files (path, name, size, is_dir, depth) VALUES (?, ?, 1, ?, 2)",
                duckdb::params![path, name, is_dir],
            )
            .unwrap();
        }
        let index = UserDataIndex::load(&conn).unwrap();
        assert_eq!(index.paths, vec!["/p/build/.env", "/p/build/a.SQLite"]);
    }

    // --- doubt -----------------------------------------------------------------

    #[test]
    fn evidence_that_cannot_be_read_keeps_the_folder() {
        use std::os::unix::fs::PermissionsExt;
        // root reads everything, so there is nothing to test.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let t = Tree::new();
        t.npm_project("app");
        let project = t.path("app");
        fs::set_permissions(&project, fs::Permissions::from_mode(0o000)).unwrap();
        let v = t.judge("app/node_modules");
        fs::set_permissions(&project, fs::Permissions::from_mode(0o755)).unwrap();
        assert_unknown(v, "cannot look at");
    }

    #[test]
    fn a_folder_with_an_unreadable_part_is_doubt_when_looking_for_user_data() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let t = Tree::new();
        gradle_build(&t, "g");
        t.dir("g/build/locked");
        let locked = t.path("g/build/locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let v = t.judge("g/build");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert_unknown(v, "cannot read");
    }

    #[test]
    fn a_path_with_no_rule_for_its_name_is_unknown() {
        let t = Tree::new();
        t.dir("p/whatever");
        assert_unknown(
            t.judge("p/whatever"),
            "no rule covers folders named whatever",
        );
    }

    #[test]
    fn the_embedded_rules_never_contain_a_name_only_block() {
        // Every shipped rule needs some evidence; validate() enforces it and
        // this documents the promise for the file everyone edits.
        for rule in &rules().unwrap().rebuilt {
            assert!(
                !(rule.beside_all.is_empty()
                    && rule.beside_one_of.is_empty()
                    && rule.inside_all.is_empty()
                    && rule.inside_one_of.is_empty()
                    && rule.check.is_none()),
                "{}",
                rule.id
            );
        }
    }
}
