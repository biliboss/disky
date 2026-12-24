# disky

Disk usage analyzer and careful cleanup CLI in Rust for macOS and Linux (see README for how it compares with ncdu, dust, dua, gdu, czkawka, Mole).

## Stack

| Crate | Purpose |
|-------|---------|
| `jwalk 0.8` | Parallel traversal — use `Parallelism::RayonNewPool(cpus)`, NOT `.num_threads()` (wrong API) |
| `duckdb 1.1` (bundled) | Storage — Appender API for batch inserts, 50k/batch |
| `ratatui 0.29` + `crossterm 0.28` | TUI — ncdu-style tree, requires real TTY |
| `flume 0.11` | Bounded channel walker→writer, cap 256 |
| `memchr 2` | `memrchr(b'.', ...)` for ext extraction (2-3x faster than `Path::extension`) |

## Distribution

Five indexable surfaces — `disky schema` + JSON envelopes are the agent contract:

| Surface | URL | Notes |
|---|---|---|
| Repo | `github.com/biliboss/disky` | 18 topics, SEO description, social-preview pending |
| crates.io | `crates.io/crates/disky` | `cargo install disky` (primary install path) |
| docs.rs | `docs.rs/disky` | auto-built on crate publish |
| Releases | `github.com/biliboss/disky/releases` | `aarch64-apple-darwin` + `x86_64-apple-darwin` tarballs per tag |
| GitHub Pages | `biliboss.github.io/disky` | source: `main` `/docs`, `.nojekyll` bypass + `docs/index.html` (brut palette) |

Install order in README is the order to recommend: `cargo install disky` → binary download → `cargo install --git`. Homebrew tap is "coming soon" (earn-back: someone actually asks).

## Snapshot diff

`disky diff <a> <b> [--limit N]` compares two snapshots and reports the
files that grew, shrank, were added, or were removed — ordered by absolute
delta. Both arguments accept `@latest`, an ID, or a path. JSON `records`
hold `DiffRow { path, kind: added|removed|grew|shrank, size_a, size_b, delta }`.

Useful for "what changed since the last cleanup": scan before, scan after,
`disky diff old_id new_id`.

## Cleanup

`disky cleanup` greps the snapshot for known disk-hoggy directories
(`node_modules`, `target`, `__pycache__`, `.next`, `dist`, `build`,
`.venv`/`venv`, `.gradle`, `.pytest_cache`). Default is dry-run.

```
disky cleanup --snapshot @latest                              # preview
disky cleanup --target node_modules,target --apply            # rm -rf
disky cleanup --target node_modules,target --apply --reversible  # → ~/.Trash
```

JSON output: `{kind:"cleanup", applied:bool, removed:[paths], records:[CleanupHit], kept:[Kept], not_inspected:{own,other}, summary:[CategorySummary], total_bytes:N, expected_freed_bytes:N|null}`.

**Space that comes back** (`src/disk_use.rs`, `expected_freed_bytes`): `bytes`
is what the files CLAIM (snapshot run: `st_size` recorded by the scan; `--path`:
blocks measured now). A claim is not what a delete frees, so every record, every
`summary` row and the envelope carry `expected_freed_bytes` (`null` = could not
be measured: never 0, never the claimed size). One function measures it,
`disk_use::measure`, on the candidates only, at listing (after every check, so
a kept path costs nothing; `scan` is untouched) and again right before each
delete, links never followed. Sparse files count `st_blocks`; a hard link counts
once and only when every link is inside the set; an APFS clone counts what no
other file shares (`getattrlist` + `FSOPT_ATTR_CMN_EXTENDED`: PRIVATESIZE,
CLONEID, CLONE_REFCNT; the refcount counts the file itself: fresh 1, one clone
2 each, clone of a clone 3; a changed clone gets a new clone id, refcount 1, and
its changed blocks as private size), and the shared data once when as many of a
clone id are removed as its refcount. **Per record = freed if only that folder
goes; envelope and summary row = freed if all the listed (or all of the
category) go**, so records may add up to less than the total. With `--apply` the
number of each record is measured right before that removal (the in-use check
stays after it, last), after what the run already removed; the envelope is
those added up. Estimate, never a promise: APFS / Time Machine snapshots, open
files, compression are not seen; **Linux reflinks (btrfs, xfs, zfs) are not
detected** (`FIEMAP_EXTENT_SHARED` says an extent is shared, not by whom, and
nothing here can test it); a clone changed after cloning that stays while its
unchanged siblings go makes the shared part count as freed (too high: nothing in
the attributes tells). **macOS before 14** has no `CLONE_REFCNT` (first in
xnu-10002; the README supports 12+): the request is asked again without it
(`disk_use::Level`: full, no refcount, private size only; learnt once per
device per run). The private size is always used when it came back, so a row
is still exact for "only this folder goes" (a folder holding every copy of a
clone shows a floor), the shared part of a clone group is never added, and a
set with such a file has NO total (`null`; `--raw` and the text note print the
sure part). Full blocks are counted only when the volume's file system name
(`statfs`) is not `apfs`; on APFS with no answer it is `null`, never the
blocks. Sorting and the text headline use it (unknown last);
`--raw` prints it (when null, what could be measured), which is what the guard
hooks report as freed. Measuring cost: 100 000 small files in one folder, 0.34 s
for the whole `--path` listing on Linux (dev build, warm cache); on macOS the
extra `getattrlist` per file roughly doubles `lstat`, see the CI notes.
Tests: unit tests in `src/disk_use.rs`, `tests/freed_space.rs` (everywhere:
sparse, hard links, plan, text; macOS only, real `cp -c` clones: one copy a
candidate, all copies, original outside or deleted, modified, clone of a clone,
and the free space of the volume before and after; a skip is a SKIPPED line in
the CI notes), the macOS unit tests of `src/disk_use.rs` (every request level
against real `cp -c` clones, an HFS+ disk image, APFS answering nothing) and a
guard hook test.

**Kept paths** (`src/keep.rs`): every candidate goes through `keep::check`
when listed and `keep::recheck` right before each delete/move. A symlink on
the way (the path itself or any folder above it) whose real location is on
another device than the folder holding the link keeps the path
(`link_to_other_volume`); a candidate that is itself a link is kept
(`path_is_link`: deleting it frees nothing); anything unreadable is kept too
(`unresolvable`); macOS `/tmp`, `/var`, `/etc` pass;
a path that changed after listing is skipped (`changed_since_listing`);
a relative path in a snapshot (made by an old `disky scan .`) is kept as
`relative_path`, never resolved against the working directory. `disky scan`
now stores its root absolute (`scan::absolute_root`: lexical, links not
resolved, `..` resolved on the real folder).
Kept entries carry `reason`, `detail`, and when known `link`, `real_path`,
`volume`; they are not in `records`, `summary` or `total_bytes`, and `--limit`
counts candidates only. A folder scanned directly on an external volume, with
no link, is still cleaned. New reasons to keep a path go in `keep::check`
(about the path) or `keep::from_usage` (about who uses it).

**In use** (`src/in_use.rs`, `src/cleanup.rs`): after the link checks, a
candidate is kept as `in_use` when a process has, inside it, an open file, its
working directory, its executable or a mapped file; the detail names up to 3
processes with pid, then "and N more". `in_use_unknown` when that cannot be
determined (process table unreadable or timed out, path unresolvable): kept,
never free. `cleanup::list` reads the process table ONCE
(`ProcessSnapshot::take`), lazily, only when a candidate passed the link
checks; `cleanup::apply` runs `in_use::check_now` on each path right before it
is deleted or moved, in both `--apply` modes (about 130 ms per path on Linux;
on macOS expect more). The path checked is the real path when the candidate
goes through a same-volume link. Processes that refuse inspection (permission)
do not make paths unknown: they are counted in `not_inspected` (`own` = the
current user's, which earns one warning line in the table; `other` = other
users', only counted). A directory used only by such a process looks free;
run as root to see everything. Linux reads `/proc`; macOS calls libproc via
`libc` (no `lsof`). `cargo run --example in_use_probe [PATH…]` takes one
read-only snapshot on a real machine and prints time, processes seen, refused
counts or the error; it never deletes. Unit tests inject failures through
`cleanup::list_with` / `cleanup::apply_with`.

**Labels** (`src/rebuild.rs`, rules in `src/rebuild_rules.toml`, embedded with
`include_str!`, parsed with `toml`, validated in tests): a folder NAME is no
longer enough. Every candidate is judged by what is on disk and gets a label:
`rebuilt` (evidence that a tool rebuilds it; the record has `label`,
`rebuild_command`, `evidence`; the only label deleted/moved), `unknown` (no
evidence or doubt: kept as `unknown_origin`, the detail lists what was looked
for), `gone_for_ever` (a `.env`, database, key or certificate inside, `.pyc`
without source, `~/.gradle`: kept as `not_rebuildable`). Kept entries carry
`label`. `rebuild::judge` runs after links and exclusions, before git and the
process table (a few `stat` calls), in the listing (hand-made files from the
snapshot, one query via `UserDataIndex`) and again in `cleanup::apply_with`
on disk at `checked_path` before each delete/move. Fail closed: unreadable,
odd, empty marker files, links as evidence, nested `node_modules`, a lockfile
of another manager, `patches/`, an unpinned requirement, a venv package nobody
listed: all `unknown`. Rules are text for people; no command in them is run,
and rules are never read from scanned folders. To teach disky a tool, add a
`[[rebuilt]]` block; `cargo test rebuild` builds a project from every block and
checks that dropping any one condition makes it unknown. The per-category
reasoning (node_modules, target, venv, pycache, build, user data) is in the
module docs. **The rule for every `[[rebuilt]]` block:** evidence that a tool
made a folder is not enough, because tools leave their output beside hand-made
files. A folder may be `rebuilt` only if (a) the tool's own ordinary command
already empties the WHOLE folder (`emptied_by` + `emptied_source`, both
required and validated: `npm ci`, `cargo clean`, `mvn clean`, `gradle clean`),
or (b) EVERY file in it is accounted for by the tool's own list (`check`:
`venv_accounted` walks the whole venv against the `RECORD` files, with sizes; files accepted only by name get a content check too: `activate*`/`*.bat`/`_virtualenv.*` must not be changed more than 60 s after the oldest `activate`, `pip*` by RECORD or pip's launcher shape, `python*` a link to `python*` or a binary, `pyvenv.cfg` known keys; a copy that resets all times is not detected, a test pins it;
`pycache_sources`). Otherwise it is `unknown`. So there is no rule for `tsc`
`dist`, CMake or Meson `build`, pnpm, yarn, `.next`, `.pytest_cache` or a
project `.gradle`. For kind (a), a hand-made file in the folder is not
detected (only secret/database names keep it); the human and JSON evidence
say "`<cmd>` also empties the whole folder... is not looked for" and a test
says it is deleted by design. Real tools are exercised in `tests/real_tools.rs`
(python `venv`, npm, pnpm, cargo; each skips when its tool is missing). For `build`/`dist`
(`generic_names`), inside a git repository, files git neither tracks nor
ignores (`GitCheck::check_unignored`, `ls-files --others --exclude-standard`,
same hardened command, own hostile-repo test) keep the folder as
`unknown_origin`: possible uncommitted work, also after `mv Build build`.
Ignored by git is never evidence. Guard and its hooks (`20-deps`,
`10-rust-targets`, ...) still decide by name and age: they do not use labels.

**Git tracked** (`src/git_check.rs`, `src/cleanup.rs`): after the link checks
and the exclusions, before the in-use check (git is far cheaper than the
process table), a
candidate is kept as `git_tracked` when at least one file under it is in the
index of the repository that CONTAINS it (nearest folder above with a `.git`,
folder or file; a submodule or linked worktree is its own repository) and is
still on disk. Staged-but-never-committed counts; an index entry whose file is
gone from the disk does not. A repository INSIDE the candidate (`.git` folder
or file anywhere in the tree, or a bare repository) is also `git_tracked`
(detail names it): blunt on purpose, because telling "everything pushed"
needs `git status`, which runs clean filters from the repo's own config.
Measured on one server: 1 of 597 candidate folders had a repo inside (80 held
tracked files). `git_unknown` when git cannot tell (git missing while a `.git`
exists above, broken or refused repository, timeout 30 s, path inside a `.git`
directory or bare repository, unreadable folder): kept, never free. No `.git`
above and none inside: git is not even run. The detail carries count, one
example and the repo. Git is run (no crate: `git2` needs a C build, `gix` is
huge) as `git --no-pager --no-optional-locks -c core.fsmonitor=false -c
core.hooksPath=/dev/null -c protocol.allow=never ls-files -z --cached --
:(literal,icase)<path>…` in the repo folder, stdin null, own process group
killed on timeout, all `GIT_*` variables removed. **Names are matched by the
disk, not by text:** a git pathspec is case SENSITIVE even with
`core.ignorecase=true` (index `Build/a.js`, disk `build` → plain
`-- build` prints nothing → the folder looked free and was deleted; after a
case-only rename, or with any parent folder whose case differs, on the macOS
default volume). So the pathspec is `:(literal,icase)` (`literal` keeps `*`,
`[`, `?`, leading `:` plain; the global `--literal-pathspecs` would turn all
magic off, so it is NOT used), and each returned entry is assigned to an asked
folder by following its folders on the disk and comparing device + inode
(`Ownership`), so a case-sensitive disk with a tracked `Build` and an
untracked `build` keeps both answers. `icase` folds ASCII only and Unicode has
NFC/NFD: when any asked folder has a non-ASCII relative path the whole index
of that repo is read (no pathspec) and decided the same way by the disk
(about +30 ms per call on a 60 000-file repo). Residual: an ASCII folder
name that the volume equates with a non-ASCII index spelling (Kelvin sign for
`k`) is not found. **Security: the
scanned repo is untrusted.** Plain `git ls-files` runs `core.fsmonitor` from
`.git/config` (verified on git 2.53; `git status` also runs `filter.*.clean`),
so never add `status`/`diff` here. Tests prove it with a hostile config and
mutation-check the guard. `cleanup::list` asks git once per repository for a
batch of up to 64 candidates (`Lookahead`); `cleanup::apply` asks again per
path right before the delete. Cost on Linux (dev build): 50 candidates in one
60 000-file repo: dry run 0.19 s, `--apply` +1 s over the in-use cost (about
20 ms/path); 50 repos: dry run 0.31 s. Tests inject failures through
`cleanup::list_with_git` / `cleanup::apply_with_git` and
`GitCheck::with_program`.

**Exclusions** (`excluded`, `src/ignore.rs` `Exclusions` + `keep::check_excluded`):
`cleanup` reads the `.diskyignore` files of the scan root and every folder up
to `$HOME`, plus `$HOME/.diskyignore` even when the scan root is outside HOME,
and the repeatable `--exclude <pattern>` flag (one run, same syntax). It also
reads the file of every folder BETWEEN the scan root and a candidate
(`Exclusions::applicable`, from the candidate's folder up, as listed and by
real path; cached per folder in a listing, read afresh before each delete). A
candidate that matches, is **inside** a match, or **contains** a match is kept
(deleting the parent would delete the excluded child). Every name of the
candidate is checked: as listed, the reported real path, the canonical path
ALWAYS, and the macOS data-volume twin (`in_use::data_volume_twin`, shared).
Listing finds folders inside a candidate from the snapshot (all folders, the
rule decides, so listing and disk agree); before each delete cleanup reads the
ignore files again and walks the candidate's real folders on disk. A kept entry
has `pattern` and `source` (the file, or `--exclude`) and a `detail` sentence.
Fail closed: an ignore file at the scan root, above it or in HOME that exists
but cannot be read (exit 3), or a line that is a glob, a negation or a relative
path with `/` (exit 2), stops the run before anything is listed or deleted. A
broken file between the root and a candidate is only found with that
candidate: it keeps the candidates under it (`unresolvable`, detail names the
file) and the run goes on. **Scope:** a file's rules look below the folder that
holds it (not at its name or above), for every file; `$HOME/.diskyignore` looks
at the whole path outside HOME; `--exclude` looks at the whole path; a
candidate not under the folder in any known spelling gets the whole path.
**Case:** names and paths match without case on every platform (safe side). No
Unicode normalisation (needs a dependency): document, don't add. **Name rules
look at folders only**; a path rule may name a file and then keeps the folder
holding it. A `.diskyignore` inside a candidate is not read. `guard` has no
exclusion flag of its own, but its starter hooks call `cleanup --paths-stdin0`, which reads
`.diskyignore` (seen in a throwaway home with the `10-rust-targets` hook: a project listed in
`~/Developer/.diskyignore` went from "would free 984 KiB" to "would free 0 B").

**Performance (v0.11.0):** Single grouped range-join with a TEMP table
of target dirs. DuckDB plans zone-maps + IEJoin in one pass.
**79 s → < 1 s on a 1.77 M-row snapshot.** Integration test
`cleanup_is_fast_on_large_snapshot` in `tests/lib_integration.rs`.
Prior algos (per-target loop, LEFT JOIN with LIKE) preserved in
`src/cleanup.rs` history comment.

## Plan (`disky cleanup --plan FILE`)

One plan format for people, agents and code: what disky found it may remove,
what it left alone and why, how the numbers were measured. Code is
`src/plan.rs`; the contract is `schema/plan.schema.json` (JSON Schema draft
2020-12, embedded with `include_str!`), printed by `disky schema --plan`, and
also under `plan_schema` in plain `disky schema`.

```
disky cleanup --snapshot @latest --plan plan.json     # also prints the usual report
disky cleanup --path ~/work/app/node_modules --plan plan.json
disky schema --plan > plan.schema.json                # for any validator
```

- **Surface:** a flag of the dry run, not a new command and not a new output
  kind. `cleanup --format json` stays byte-for-byte what it was (the plan goes
  to the file, nothing is added to the envelope); `--plan` conflicts with
  `--apply` and `--reversible`; the file must not exist (a plan never replaces
  a file or follows a link, exit 3 otherwise; nothing is printed then);
  `--tool-cache uv|pnpm` with `--plan` is exit 2 (disky never removes those
  caches, so there is nothing to plan). `disky plan --free 30G`
  builds on it (`plan::Plan::build_goal`).
- **Goal plans:** `disky plan --free` (next section) writes the same document
  with a `goal`, `left_out` and per-step `adds_expected_freed_bytes` /
  `running_expected_freed_bytes`; `cleanup --plan` files have none of them.
- **Shape:** `kind:"plan"`, `format_version` (`MAJOR.MINOR`), `created_at`
  (RFC 3339 UTC), `disky_version`, `made_on` (`{host, home}`: `disky apply` refuses
  a plan for another machine or HOME), `source` (`snapshot`: db path, scan root,
  `scanned_at`, targets, limit; or `paths`: what was named, `tool_cache`),
  `bytes_basis`, `exclusions` (`{pattern, source}` in force), `steps`,
  `kept`, `not_inspected` `{own, other}`, `totals` `{steps, files, bytes,
  expected_freed_bytes}`.
  A step is a `CleanupHit` (`category, path, bytes, files, expected_freed_bytes,
  link?, real_path?,
  label, rebuild_command, evidence`) plus `why`; a kept entry is a `Kept`
  (`path, reason, detail, link?, real_path?, volume?, pattern?, source?,
  label?`) plus `path_lossy`. Same types, same names, same machine reasons as
  the cleanup JSON (`Deserialize` was added to them; their JSON did not
  change). Steps come in the order of cleanup (most expected to be freed first,
  unknown last, then claimed bytes, then path); `kept` by path.
- **What `bytes` means:** `bytes_basis` says it once. Snapshot run:
  `snapshot_logical` = the sizes recorded in the snapshot (`files.size`,
  `st_size`; `--physical` does not exist for cleanup), nothing measured now.
  `--path`: `measured_on_disk` = allocated blocks measured when the plan was
  made. Neither is "space that comes back": that is `expected_freed_bytes`, per
  step (if only that step goes) and in `totals` (if all go; not the sum, `null`
  when any is unknown, and `null` when a candidate whose name is not text was
  left out of `steps`, because the number was measured with it),
  measured on the disk when the plan was made. A snapshot plan describes the
  disk at `scanned_at` but its `expected_freed_bytes` describes the disk at
  `created_at`. The reader checks that the key exists (a missing one would
  read as "could not be measured"), that a number total needs a number in every
  step and is not below the biggest step, and (for `measured_on_disk`) that a
  step does not free more than its blocks; it does not recompute the total.
- **A plan is data, never permission.** Whatever applies one (a script, an
  agent, `disky apply`, next section) holds untrusted text and must run every
  check again, on the disk, right before it touches anything (links, exclusions,
  `rebuild::judge`, git, the process table: `cleanup::check_before_delete`).
  `disky apply` is the one thing in this crate that acts on a plan, and it has no
  delete path of its own.
- **Reading:** `Plan::parse(bytes)` refuses another major version (checked
  first, so a future shape gives "unsupported version"), any field the schema
  does not list except `x_*` (a minor version may only add `x_` fields: they
  never change what a step means and are dropped on parse; anything that does
  is a new major), a key repeated in an object, a NUL byte anywhere, a path
  that is not absolute and plain (no empty, `.`, `..` part, no trailing `/`;
  relative only in a `kept` entry with reason `relative_path`), totals that do
  not match the steps, a step not labelled `rebuilt` or without evidence, a
  step path twice, a `bytes_basis` that does not fit the source. Plans written
  by disky round-trip byte for byte. Fields the schema calls provenance
  (`source.paths`, `source.scan_root`, exclusion `source`) are text, never
  acted on.
- **Names that are not text:** a snapshot stores a name that is not valid
  UTF-8 with U+FFFD in place of the bad bytes (`scan` uses
  `to_string_lossy`), `--paths-stdin0` reports such a name lossily, and
  `Path::display()` does the same for links. Such a "path" names nothing, so a
  plan never writes it as a real one: a kept entry with U+FFFD in `path`,
  `link`, `real_path` or `volume` has `path_lossy: true`, whatever its reason
  (the schema and the reader both check the flag matches), and a candidate
  with U+FFFD in any of its paths is left out of `steps` and listed in `kept` as `unresolvable`. Cost: a real folder
  whose name contains U+FFFD itself is never a step.
- **Tests:** unit tests in `src/plan.rs` (parser refusals, round trip, the
  schema's properties and enums equal the types' fields and enums);
  `tests/plan.rs` runs the binary in throwaway folders with a link, an
  excluded folder (file and flag), tracked files, unknown origin, an in-use
  folder, names with spaces, quotes and a newline, a name that is not text, an
  empty plan, and validates every plan against the schema file with `boon`
  (dev-dependency: a small pure-Rust validator, so the schema is judged by
  code that is not ours). Adding a field means adding it to the type, to the
  schema and to a test case; one of the tests fails if any of them is missing.

## Plan with a goal (`disky plan --free SIZE`)

"Get this volume near SIZE free." An ordered plan that deletes nothing; there
is no `--apply` and no way to delete in this command. Code is
`src/free_plan.rs` (choosing, text, `--out`) on top of `src/plan.rs` (the
document), `src/find_targets.rs` (the look at the disk) and the same listing,
checks and `disk_use::measure` as `cleanup`.

```
disky plan --free 30G                   # look in $HOME now, nothing stored
disky plan --free 30G --root ~/work     # another folder (its volume is the goal's)
disky plan --free 30G --snapshot @latest   # candidates from a snapshot
disky plan --free 30G --out plan.json   # also write the JSON (never overwrites)
disky plan --free 30G --format json     # the plan itself on stdout
```

- **`--free` is the free space WANTED**, not the amount to free: 637 MiB free
  and `--free 30G` means about 29.4 GiB are needed. The help, the text and the
  plan (`goal`: `free_wanted_bytes`, `free_now_bytes`, `needed_bytes`,
  `expected_free_after_bytes`, `reached`, `shortfall_bytes`) all say so. Parsed
  by `guard::parse_size` (units G, GiB, M, MiB, binary; no second parser; a
  value that overflows is exit 2), free space read by `volume::probe`. Already
  at or above the goal: empty plan, exit 0. A goal bigger than the whole volume
  is out of reach and the text says so.
- **Exit codes:** 0 = goal reached (or already met); **8 `out-of-reach`** =
  the plan is still printed in full, with `goal.reached: false` and the
  shortfall; stderr empty (a state like 7).
- **The volume** is the one holding the folder searched (`--root`, default
  `$HOME`) or the snapshot's scan root (on macOS `/` means
  `/System/Volumes/Data`, where the files are). A candidate whose real path is
  on another device (a volume mounted inside the folder; the walk enters it
  like `disky scan`) is **never a step**: it is in `left_out` with reason
  `other_volume`, its space not counted.
- **Where candidates come from.** No flag: `find_targets::Searcher` walks the
  folder now, reading folder names only (no `stat` per file, no database) and
  keeping paths whose name is a cleanup target; it does not enter a candidate
  that may be removed whole, `.git`, or what `cleanup` never touches
  (`ALWAYS_SKIP_SUBSTRINGS`), and does not follow links. The paths go through
  `cleanup_paths::list_paths_searching`, the same checks as `cleanup --path`.
  **A candidate that is kept is searched inside**, so the walk finds what a
  snapshot of the same tree finds: a person's `~/build`, `~/dist` or `~/target`
  holding projects, a `node_modules` nobody can rebuild holding a nested one. The
  rule is not a list of names: whatever the checks keep for a reason about the
  folder itself (everything but `link_to_other_volume`, `path_is_link`,
  `changed_since_listing`, `relative_path`:
  `KeepReason::holds_for_everything_inside`) has its inside searched, and what is
  found there goes through the same checks, to any depth. A folder that passes
  (a step, or left out) is not entered: it is removed whole, and walking a big
  `node_modules` or `target` is the cost to avoid. **The one difference from a
  snapshot:** the snapshot also lists what is inside such a folder (`kept` as
  `unknown_origin` for npm's nested `node_modules`, a `build` inside cargo's
  `target`), the walk does not; `tests/plan_free.rs` compares steps, `left_out`
  and `kept` of both on one tree full of traps and filters exactly that.
  **Cost of the search (by level, one pool).** The listing works level by
  level (`cleanup_paths::list_paths_searching`, `check_level`): the paths named
  are one level, what searching the kept ones found is the next, and so on. Each
  level runs the checks of `check_before_delete` in the same order, each over the
  folders that passed the one before, so git is asked about a whole level in
  batches of 64 per repository (`cleanup::git_findings`,
  `unfinished_work_many`), as a snapshot listing asks, not once per folder; a
  test holds a level to the answers of `check_before_delete` folder by folder.
  A `Searcher` makes ONE thread pool for all its walks (a pool per walk started
  a thread per CPU each time: 18 000 threads for one pnpm project), and a search
  inside a kept folder reads up to 2 000 entries on the calling thread before it
  uses the pool, since most hold a handful. A pnpm project with 1 500 nested
  `node_modules` (Linux, dev build): 1.4 s → 0.14 s; 20 of them: 18–27 s →
  2.8–3.1 s (the same plan from a snapshot: 2.2 s). What is left is the checks,
  not git or the walk: about 40 `readlink` and 20 `stat` per candidate
  (`keep::check` canonicalises each path), the same for a snapshot. Tests count
  git calls (`cleanup_paths`: 70 folders found inside one kept folder are two
  calls), never seconds. The text shows 3 examples per reason and "and N more
  (all in the JSON plan)", so 1 500 kept folders are about 17 lines.
  **Folders it could not read** (permission denied, an I/O error: on macOS
  without Full Disk Access it is common) are counted: the `walk` source has
  `unreadable_folders` and up to 5 `unreadable_examples` (path order), and the
  text says that candidates there are missing and more space may be there than
  the plan counts. A folder that vanished while walking is no error and no
  count. A snapshot does not record what its scan could not read (`scan` skips
  it silently, and was not changed), so a plan from a snapshot says so in one
  line of text, not in the JSON. `--snapshot REF`: `cleanup::list` with **no
  limit** (the `source.limit` field is absent). A snapshot's numbers are never
  trusted: every `expected_freed_bytes` is measured when the plan is made
  (`disk_use::measure`), so a folder that grew counts what it holds now and a
  folder that is gone is reported as kept. The text says how old the snapshot is
  (`scanned_at`). `.diskyignore` files and `--exclude` work as in `cleanup`.
- **Choosing (`free_plan::select`).** Let R be the space still missing. What a
  step gives is what it adds AFTER the steps before it ("marginal"), so the
  steps add up to the total. Folders that share data (a hard link or an APFS
  clone family between candidates, one folder inside another; see
  `Measured::sharing_groups`) cannot be judged alone (two folders holding
  clones of one file free about 0 and 0 alone, the whole file together), so they
  form one **unit**; units share nothing, so what they give adds up. The rule:
  1. a unit that frees nothing is left out (`adds_nothing`); a folder whose
     space could not be measured is left out (`unknown_space`): an unknown
     number never counts towards the goal;
  2. while the goal is not reached: if some unit gives at least R, take the one
     that gives the LEAST of those (tightest fit); else take the unit that gives
     the MOST;
  3. inside a unit, folders go in the order of what each frees alone, biggest
     first, stopping at the first after which the goal is reached; a folder that
     adds 0 itself but is needed (the first of two clones) is a step with
     `adds_expected_freed_bytes: 0`; a trailing folder that adds nothing is left
     out.
  4. **Nothing is more than needed.** Then the steps are looked at once more in
     a fixed order, the folder that frees the LEAST alone first (ties by path),
     and each is dropped when the rest, counted again with
     `disk_use::Removal` (adding and taking out one folder at a time, shared
     files in mind; never by subtracting), still reaches the goal. A goal that
     cannot be reached keeps its total: only a step that adds nothing to it goes.
     What is dropped is `left_out`: `goal_reached`, or `adds_nothing` out of
     reach. What stays is a set where removing any one folder loses the goal (or,
     out of reach, space): only the last step reaches the goal, and a step that
     adds 0 is needed by a later one, which is the only time the text says
     "frees nothing alone: it shares data with the next steps". One pass is
     enough because removing a folder never frees less. Without it, a unit
     {b: 2 MB, m: 12 KiB sharing with b and p, p+q: links of one 4 MB file} for a
     goal of 3 MB took all four folders (6 MB); p and q alone give 4 MB.
  So: few and big steps first, the last no bigger than needed, none that a later
  one made useless. It is greedy, not optimal (it does not search for the
  cheapest subset), on purpose: a person can check it by reading the plan. Cost:
  linear in the files of the folders (a unit of 2 000 folders hard-linked to one
  cache file is chosen in about 10 ms in a debug build; `plan --free` over such
  a tree end to end: 0.7 s). The "alone" number of a step
  (`expected_freed_bytes`) is still there; `adds_expected_freed_bytes` and
  `running_expected_freed_bytes` are the new ones.
- **What is left out is visible.** `left_out` (count and space in the text;
  full entries in the JSON) holds what passed every check and is not a step:
  `goal_reached` (not needed; `goal.left_out_expected_freed_bytes` is what they
  would add if they also went, measured as one set), `adds_nothing`,
  `unknown_space`, `other_volume`. `kept` stays what a check refused (links,
  exclusions, git, in use, unknown origin, ...), grouped by reason in the text.
  Neither is in `totals`.
- **A nearly full disk.** `disky plan` writes **nothing** unless `--out`: the
  look at the folder is read only (verified with `strace`: no file opened for
  writing), a snapshot is opened read only, git runs with `--no-optional-locks`,
  and the process table is read. It needs no temporary file. Making a snapshot
  (`disky scan`) does: a DuckDB file of about 200 bytes per file and folder
  (measured: 186 000 entries, 36 MiB; the smallest file is 1.8 MiB), hundreds of
  MB for a home folder: that is why no snapshot is made for you. `--out` is the
  one write: if the volume of the file has less free space than the plan needs,
  nothing is written and the error names the bytes needed (exit 3); a write that
  fails half way removes what it wrote. Choose a file on another volume. The
  tests run a plan as a process that may not write more than 1 KiB to a file
  (`ulimit -f`, the nearest thing to a full disk an ordinary user can make: a
  tmpfs/loop mount needs root, `unshare -Urm` is refused here) and check that
  the plan still comes out, that `--out` leaves no file, and that the tree is
  unchanged. A real ENOSPC is not tested.
- **The plan format** (`src/plan.rs`, `schema/plan.schema.json`, 1.0, first
  released in 0.13.0): optional `goal` and `left_out` (both or neither), per-step
  `adds_expected_freed_bytes` and `running_expected_freed_bytes` (both present
  exactly when there is a goal), a `walk` source `{root, targets,
  entries_seen, unreadable_folders, unreadable_examples}`, `source.limit` optional. The reader checks: the running sums,
  that `totals.expected_freed_bytes` is the last running sum, the goal
  arithmetic (needed, after, shortfall, reached), that the plan stops at the
  goal (only the last step may reach it; a goal already met has no steps), that
  the last step adds something, that no step has unknown space, the left-out
  reasons against their numbers. `cleanup --plan` output is byte-for-byte what
  it was. The drift tests include a maximal goal plan.
- **Still a plan is data, never permission**, and **an estimate, never a
  promise** (APFS/Time Machine snapshots, open files, compression, Linux
  reflinks are not seen); the text ends with both lines. `disky plan`
  itself never deletes; `disky apply` (the section after this one) carries a plan out.
- **Test hook:** `DISKY_TEST_FREE_BYTES` (a number) makes `disky plan` believe
  the volume has that much free space; only the tests use it, it changes what
  the plan says is missing and nothing else. It is read only in a build with
  debug assertions (`cargo build`, `cargo test`), never in a release binary
  (`cargo install`, the tarballs): there it does nothing.
- **Tests:** unit tests in `src/free_plan.rs` (the choice, against a model with
  shared data; a property test on 3 000 random models: reached means taking any
  one step away loses the goal, out of reach means every step adds to the total,
  only the last step reaches the goal; 2 000 folders in one unit),
  `src/find_targets.rs` (unreadable, vanished, a searched folder named like a
  target), `src/plan.rs`, `src/disk_use.rs` (`sharing_groups`; `Removal` equals
  counting the set again, 400 random sets with links, clones, folders inside
  folders); `tests/plan_free.rs` runs the binary in throwaway folders:
  goal reached exactly (+/- 1 byte), fewer steps than candidates, out of reach,
  already reached, no candidates, hard-linked pair (chosen as a unit, first adds
  about 0), a big file that stays through a link elsewhere, (macOS) cloned pair
  and a mounted image as another volume, excluded/tracked/in-use/unknown origin
  never steps, odd names, stale snapshot, a snapshot with 130 candidates (no
  limit), bad and huge `--free`, `--out`, no `--apply`; every run compares a full
  listing of the tree before and after, and every plan is checked with `boon`
  and `Plan::parse`; the walk and a snapshot of one tree full of traps give the
  same steps, `left_out` and `kept` (but for what is inside a candidate); an
  unreadable folder is counted; a unit where two folders alone reach the goal.

## Apply a plan (`disky apply PLAN`)

Carries out a plan from `disky plan --free` or `disky cleanup --plan` and writes
a receipt. Code: `src/apply_plan.rs` (the checks and the loop), `src/receipt.rs`
(the receipt), `cleanup_paths::apply_one` (the ONE function that removes a
folder, also used by `cleanup --path --apply` and the guard hooks); contract:
`schema/receipt.schema.json`, printed by `disky schema --receipt`.

```
disky apply plan.json                         # dry run: every check, nothing removed, no file written
disky apply plan.json --apply                 # remove; receipt in <data dir>/receipts/
disky apply plan.json --apply --receipt /mnt/other/r.jsonl --reversible   # Trash (no goal plans)
```

- **Dry run by default, never interactive.** `--reversible` and `--receipt`
  need `--apply`; `--reversible` with a goal plan is exit 2 (the Trash frees no
  space). `--max-age` (default 7d) and `--exclude` (repeatable, keeps more).
- **A plan is data, never permission.** It is read once from a regular file
  (opened `O_NONBLOCK` and `fstat`ed on the descriptor, so a FIFO cannot hang it;
  at most 32 MiB), parsed with `Plan::parse`, and hashed (SHA-256 of the parsed
  bytes goes in the receipt). `check_plan` refuses the whole plan (exit 2, nothing
  touched) when any step is not a folder `cleanup` could list: name not in
  `cleanup::TARGETS` or not matching its `category` or the plan's targets, a place
  `cleanup` never touches, `/`, `$HOME` or a folder holding it, the folder the
  plan was made from, a step inside a step, a tool cache disky does not remove;
  also unknown fields, wrong version, a plan older than `--max-age` (from the
  older of `created_at` and the snapshot's `scanned_at`) or more than 5 min in
  the future (EVERY date is checked against the future: `created_at` and a snapshot's
  `scanned_at`; a `scanned_at` that is not a time is refused, never replaced by
  `created_at`; the age limit counts from the oldest). One bad step refuses all:
  disky never writes one.
  **A folder left half removed** (run killed mid-removal; the receipt says
  `interrupted`) is judged like any other: with its evidence file still there it is
  removed on the next run, without it it is `unknown_origin` and kept, and the text
  says to look at it and remove it by hand (disky never guesses).
- **Another machine does nothing.** Plans now carry `made_on` `{host, home}`
  (`plan::MadeOn`, schema updated; same folder names exist on every machine);
  a plan without it, or for another host or `$HOME`, is refused. Format stays 1.0.
- **Every step is re-checked on the disk right before its own removal**, by the
  same code as `cleanup --path --apply` (`cleanup::check_before_delete_measuring`:
  links, exclusions, `rebuild::judge`, git, process table) plus a last gate
  (`apply_one`'s `Gate`) for what only a plan knows: `gone` (not an error),
  `protected_place` (judged live: `$HOME`, a volume root, a folder holding the plan or
  receipt), `other_volume` (goal plans), `changed_since_plan` (the folder is `rebuilt`
  but by another command than the plan says), `grown_since_plan` (more than 2x files +
  100; for `measured_on_disk` also more than 2x bytes + 64 MiB). The plan's
  `expected_freed_bytes` is NOT compared (shared data legitimately changes it).
  A skipped, failed or `partial` step never stops the others; permissions are never
  forced. `rebuild_command` is text: shown, never run.
- **Goal plans:** free space of the goal's volume is read before each step; once it
  is at or above `goal.free_wanted_bytes` the rest are `not_needed`. Missed goal:
  exit 8 (a state, stderr empty) with `shortfall_bytes`. An unreadable free space
  stops the run (`free_space_unreadable`, exit 3): the goal cannot be checked.
  A dry run cannot stop at the goal (free space never moves): it lists every step
  that would go and says a real run may remove fewer.
- **Receipt = append-only JSON Lines journal**, not a rewritten document (a
  rewrite needs room for a second copy on a nearly full disk). Lines: `begin`
  (plan path + sha256, host, every step), `step_started` (flushed with
  `sync_data` BEFORE the removal: free before, expected, files), `step_finished`
  (outcome, free after, `measured_delta_bytes`, `settle`), `end`. `Receipt::from_journal`
  folds it (a torn last line is ignored; started but not finished = `interrupted`;
  never started in an unfinished run = `not_run`) into the one document that
  `--format json` prints. Outcomes: `removed trashed partial failed skipped not_needed
  not_run interrupted would_remove`. The file is created with `create_new` (never
  replaced, no link followed), never inside a step folder (canonical paths), and its
  room is reserved BEFORE the first removal (`fallocate`/`F_PREALLOCATE`; else free
  space must be >= 2x the reservation; `STEP_BUDGET` 16 KiB per step). If it cannot
  be created, nothing is removed (exit 3). A later write failure stops the run
  (`receipt_write_failed`, exit 3, stderr names the step and says nothing more was
  removed). Default path `snapshots::snapshot_dir()/receipts/apply-<time>-<sha8>.jsonl`.
- **Numbers.** `expected_freed_bytes` is measured right before each removal after the
  ones before it, so the steps add up (`disk_use`). After each removal the run waits for
  free space to grow by that much, at most 2 s per step and 30 s per run
  (`settle`, recorded). `measured_delta_bytes` is `free_after - free_before`: it moves
  for other reasons too (other programs, APFS releasing late, snapshots), so it is never
  a verdict; the text says so. In a dry run the totals of expected/after are null
  (each folder is measured alone and shared data cannot be added).
- **Concurrency.** A real run holds an exclusive non-blocking `flock` on `$HOME` (exit
  6 for a second one; a dry run does not lock). A repeated or racing run finds
  `gone` and does nothing. Ctrl-C finishes the step being removed, writes `end` with
  `stopped: interrupted`, prints the receipt. Through the library the same stop is
  `ApplyOptions::stop_flag`; a panicking progress callback ends the run with
  `stopped: callback_panicked` (nothing more removed, receipt closed).
- **Exit codes:** 0 done; 2 plan refused / usage; 3 a step failed or was partial, the
  receipt could not be written, free space unreadable; 4 plan not found; 6 another
  run; 8 goal missed. Text output is short: one line per step and the receipt path.
- **Test hooks (debug builds only, `cfg(debug_assertions)`):** `DISKY_TEST_FREE_BYTES`
  (as in `plan`; each removal then "frees" what was expected),
  `DISKY_TEST_APPLY_PAUSE=started:N|finished:N` with `DISKY_TEST_APPLY_PAUSE_MARK`
  (a file created when the run is paused there, for SIGKILL tests),
  `DISKY_TEST_RECEIPT_FAIL_AFTER=N` (the (N+1)th receipt line fails).
- **Tests:** `tests/apply.rs` (binary, throwaway folders, full tree listings before and
  after: dry run, only the steps go, every change between plan and apply, hostile plans,
  FIFO/huge/other kinds of file, goal reached early and missed, hard links, (macOS)
  clones, read-only folder, receipt exists/unwritable/inside a step/no room, killed
  between steps and mid-removal, two runs at once, schema; every receipt is validated
  against the schema with `boon` and folded again by `Receipt::from_journal`);
  unit tests and drift tests in `src/receipt.rs` and `src/apply_plan.rs`.

## Verify a copy (`disky verify ORIGINAL COPY`)

Answers "may I trust this copy?". It exists because a copy made by a tool that
skipped folders by NAME (`build`, `dist`, `target`) silently lost files git
tracks. Code is `src/verify.rs` (library: `verify::run(&Options) -> Report`, the
CLI is thin; the module docs are the full contract), schema
`schema/verify.schema.json` (`disky schema --verify`, also `verify_schema` in
plain `disky schema`), tests `tests/verify.rs`.

```
disky verify ~/project /Volumes/EXT/project
disky verify A B --format json | jq .verdict     # equal | different | unverified
```

- **Read only.** Nothing is written, deleted or repaired in either tree. Git
  runs through `GitCheck::index_entries` (`ls-files -z --stage`, same hardened
  command as the rest of `git_check`; never `status`).
- **Compared:** names, type, size, content byte for byte (stream, 128 KiB
  buffers, stops at the first difference; size and mtime are never proof),
  symlink target (text), the executable bit. **Not compared** (in text and in the
  JSON `not_compared`): mtime, ownership, xattrs, ACLs, folder permissions, file
  permission bits other than executable. There is no fast no-content mode and no
  `--exclude` (a deliberate omission: both would let a copy look complete).
  Ignore files and folder names never matter. Extras in the copy are `info`.
- **Verdict and exit code:** `equal` (exit 0, only when complete) · `different`
  · `unverified` (something could not be checked: unreadable entry, a file that
  changed while read, git unable to answer while a `.git` exists, a name matched
  ambiguously) → **exit 9 `not-verified`**, a state like 7 and 8: report on
  stdout, stderr empty. A difference outranks an unverified entry. Usage errors
  (same folder, one inside the other also through links/case/bind mounts, a root
  that is not a folder) exit 2; a missing root exits 4.
- **Never follows links, never opens special files** (fifo, socket, device: type
  compared, listed as `special_file`). Opens use `O_NOFOLLOW|O_NONBLOCK`; the
  metadata is read again after a file was read, and a move of size, mtime or ctime
  is `changed_while_reading`. A copy link pointing back into the original, and a
  copy entry with the same dev+inode as the original's (hard link, bind mount),
  are `different`.
- **Names:** matched by bytes, then (only for a name missing from the copy's
  listing) one `lstat` on the copy's volume: a volume that folds case or
  normalises Unicode finds it → `name_differs`, still compared;
  two original names for one copy entry → `name_collision_in_copy`. Non-UTF-8 names
  keep `path_hex` and `path_lossy: true`.
- **Git:** tracked files of the original are `tracked: true`, counted in `git`
  and listed first in text and JSON. Repositories asked: the one above the root
  and every `.git` (folder or file) inside, so nested clones, submodules and
  linked worktrees count. Index entries are matched to disk entries by dev+inode.
  An index entry whose file is already gone from the original is
  `git.tracked_absent_in_original`, not a loss of the copy.
- **Git's own pointers in the COPY** (read by hand, never by running git with the
  repo's config; resolved by dev+inode): a `.git` file (`gitdir:`),
  `objects/info/alternates` (objects would be LOST), `commondir` and
  `core.worktree` leading into the original are `git_pointer_into_original`
  (`different`). A worktree record `worktrees/*/gitdir` leading into the original
  is information (`git_pointer_outside_copy`): the copy's data survives, git only
  lists the worktree as prunable. A pointer outside both trees is information
  too; a relative one inside the copy says nothing. A pointer file that cannot be
  read (link, fifo, over 1 MiB, odd format, quoted/commented `core.worktree`) is
  `git_pointer_unchecked` → `unverified`. **A pointer written by any other tool
  (venv, IDE or tool settings, config files with absolute paths) is NOT looked
  for**; `not_compared` says so.
- **Output:** text starts with the one-line answer, then the tracked losses,
  then the rest; each group shows 20 lines and the true count; JSON is never
  capped. The text never advises what to do with the original.
- **Cost:** one rayon pool (`--threads`, default CPUs clamped 2..8), 32 file
  pairs per task; memory is constant per file.
- **Limits:** the answer is for the moment of the walk; reading may update
  atime (Linux tries `O_NOATIME`); names a volume equates in ways neither
  listing nor `lstat` shows are not seen; the git directory itself is not
  compared.
- **Debug-only test hook:** `DISKY_TEST_VERIFY_PAUSE=<file>` creates `<file>` after a
  file was read to its end and waits (up to 30 s) for `<file>.go`; the test
  that changes a file at exactly that moment uses it. Release builds ignore it.

## Library front (`disky::sdk`)

`src/sdk/` is the one designed Rust API of the crate: plan for a free-space goal
(`plan_free_space`), plan/inspect given folders (`plan_paths`, `inspect_paths`),
read/parse/write a plan, `apply` (dry run by default) with a receipt,
`read_receipt`, `verify_copy`, `measure_folders`. **`main.rs` calls it** for
`plan --free`, `cleanup --path`/`--plan`, `apply` and `verify`: no second engine,
and no second way to delete: every removal is still `cleanup_paths::apply_one`
behind `apply_plan::run`, with the same live checks. A library caller cannot skip
a check or hand in an "already checked" value (there is no such type or flag);
`Mode::DryRun` is the default and `Mode::Delete` / `Mode::Trash` are spelled out.
This is NOT a new surface for agents: from other languages, use the CLI's JSON
(`disky schema --plan | --receipt | --verify`). The CLI stays canonical.

- **Contract:** one error enum `sdk::Error` (`InvalidInput`, `PlanRefused`,
  `NotFound`, `Io`, `Locked`, `Other`; each a `Problem` with title, detail,
  `retryable`; `exit_code()` is the CLI's exit code; `into_cli_error` is
  `#[doc(hidden)]` for `main.rs`). No `anyhow`, `duckdb`, `clap`, terminal or
  `DiskyError` type in a public, non-hidden signature of `src/sdk/`
  (`tests/sdk.rs` scans the source, with a mutation check of the scanner).
  `#[non_exhaustive]` on options/results/enums that grow; `#[must_use]` on
  results. Options are `Send + Sync`-friendly (`Arc` callbacks), results own their data.
- **The library never** prints, reads argv, calls `process::exit`, installs a
  signal handler, reads the working directory, or panics on bad input. Stopping is
  a flag (`Arc<AtomicBool>`), progress a callback that gets a copy and returns
  nothing. `apply_plan::notify` wraps it in `catch_unwind`. **No caller code sits
  between a check and a removal:** `Starting` is sent at the top of
  `step_checked`, BEFORE any check of the step (also for steps that end up
  skipped, and in a dry run), so all checks run after the callback returned, on
  the disk as it is then (a `.diskyignore` or new files written by the callback
  are judged: `excluded`, `grown_since_plan`). A panic at `Starting`, or the stop
  flag set there, leaves the step untouched and unstarted (`not_run`); the stop
  flag is read again right before `step_started` is written (`Gate::Abort`, which
  `stopped` turns into `interrupted`, not a write failure). `Finished` comes after
  the removal is in the receipt. A panic ends the run with `stopped:
  callback_panicked` and `Status::CallbackPanicked { message }`.
- **Environment read** (documented in the module docs): `$HOME`; host name
  (`made_on.host`); `$XDG_DATA_HOME` / platform data dir for snapshots by id and
  the default receipt folder; `$PATH` for `git`; `.diskyignore` files; the clock;
  debug-build-only `DISKY_TEST_*`. `.home(folder)` and `.receipt_dir(folder)` /
  `.receipt_file(file)` set them explicitly.
- **A named home is not a bypass.** `.home(p)` goes through `home::explicit` (absolute,
  plain, existing folder, not `/`) and becomes the `MadeOn` the plan is compared with
  (`MadeOn::with_home`); it is never read from the plan, so a plan for another home or
  host is refused exactly as with `HOME=`. It is the protected home, the lock and the
  `.diskyignore` limit, and the process's own `$HOME` stays protected too
  (`also_protected_homes`: `check_plan` and `live_protected`). Not named-home
  capable: the Trash (`~/.Trash`) and bun/sccache default folders (judged at the
  process's `$HOME`): both refused when the named home is another folder.
- **One real run per home across threads:** `lock_home` opens its own descriptor and
  `flock`s it; `flock` belongs to the open file description, so a second `apply` in the
  same process (another thread) gets `Error::Locked` (test `two_threads_applying_at_once...`).
- **Stability:** stable = `disky::sdk` + the JSON formats (plan, receipt, verify
  schemas). Everything else in the crate is the engine: the modules published in 0.11.0
  stay `pub`, newer ones are `#[doc(hidden)]`; no promise either way.
- **Git in tests:** `git commit` starts `git maintenance run --auto` detached, which writes
  `.git/objects/maintenance.lock` while a test compares the tree before/after a run (the
  cause of one red CI run). Every test git call goes through `tests/common::git_command()`
  (or `git_check::test_git::command()` in unit tests): `-c gc.auto=0 -c maintenance.auto=false
  -c gc.autoDetach=false -c maintenance.autoDetach=false`, plus the same in the test HOME's
  `.gitconfig`. Never skip `.git` in a comparison.
- **Tests:** `tests/sdk.rs` (library vs CLI JSON parity on a tree with every kind of
  keep, tampered plans, named home, stop flag, panicking callback, two threads, default
  dry run, signatures). The example `examples/plan_and_apply.rs` is compiled into that
  test (`#[path]`) and also run by CI (`cargo run --example plan_and_apply`).

## Guard (0.13.0; first written for the unreleased 0.12.0)

`disky guard` keeps free space above a threshold. The guard only decides
*when* to clean; the cleaning is done by **hooks**, plain executable scripts.

```
disky guard                        # free 10.6 / 228 GiB · LOW   (exit 0 ok, exit 7 low; read-only)
disky guard threshold [20G|--reset]   # show / save to config.toml [guard] threshold / back to 15 GiB
disky guard run [--apply]          # dry-run lists each hook and what it would free; --apply runs them
disky guard hooks [init]           # list in run order, flag missing interpreters and old starters / write the 5 starters
```

`--threshold <SIZE>` works on every guard command for that run only (units
`G`, `GiB`, `M`, `MiB`; `G`/`M` are binary; a bad unit is exit 2, even on
`guard hooks`, where the value is not used). `guard threshold --threshold X`
shows the value this run uses (`20 GiB (this run only)`); combined with a value
to save or with `--reset` it is a usage error. Precedence: `--threshold` →
`[guard] threshold` in `config.toml` → 15 GiB.

- **Folder:** `config.toml` and `hooks/` live in the folder of
  `Config::default_path()` (`$DISKY_CONFIG_PATH`'s folder, else the platform
  config dir). A missing folder or a broken link (an unmounted volume) is
  **exit 3** naming the path. Reads never create it; `guard hooks init` and
  `guard threshold <SIZE>` do.
- **Hook contract:** run in name order, by shebang. `DISKY_APPLY=1` means
  delete, `0` means measure only. The last stdout line, if an integer, is the
  bytes freed (or that would be). **Exit 75 = skipped, tool in use** (stderr's
  first line is the reason shown). Any other non-zero exit = failed; the run
  continues. A hook is killed with its process group after 120 s.
- **Stop rule:** with `--apply`, free space is re-read after **every hook that
  ran**, whatever its exit (a hook can delete and then fail or time out), and the
  run stops as soon as it is at or above the threshold. The report and the exit
  code come from that last reading. A hook that did not finish says what it freed
  first (`failed: exit 3 · freed 6 GiB before it stopped`). Still low after every
  hook → exit 7.
- **One run at a time:** `guard.lock` (`flock`) in the config folder; a second
  run exits 6 (`lock-held`).
- **Same checks as `cleanup` (v0.13):** a starter hook never deletes by itself.
  It only CHOOSES candidates (the idle-days rule stays in shell) and hands them
  to `"$DISKY_BIN" cleanup --paths-stdin0 [--apply] --raw` (`--path` for one
  folder). That is the same code as a snapshot run: links to other volumes,
  `.diskyignore` (read from the path up to `$HOME`), files git tracks or a
  repository inside, evidence that a tool rebuilds the folder, a process using
  it; each checked in the same order, and again right before each delete. A
  folder cleanup keeps is not deleted by a hook; the test
  `guard_apply_deletes_nothing_that_cleanup_keeps` asks cleanup first and
  checks that every folder it keeps is still there after `guard run --apply`.
  Never copy a check into shell: add it to `keep::check`, `cleanup::check_before_delete`
  or `keep::from_usage`, and the hooks get it.
- **`DISKY_BIN`:** the guard sets it on every hook run to `current_exe()` (a
  value already in the environment is replaced, never trusted), so a hook calls
  the disky that runs the guard, not whatever `PATH` finds. A starter hook with
  `DISKY_BIN` unset, not executable, or failing deletes nothing, exits 1 with a
  message, and the guard reports it as `failed`.
- **The surface:** `disky cleanup --path <P>` (repeatable) or `--paths-stdin0`
  (NUL-separated stdin) instead of a snapshot; dry run by default, `--apply`
  deletes (`--reversible`, `--target`, `--snapshot`, `--limit` do not combine).
  Same JSON envelope (`records`, `kept`, `not_inspected`, `summary`,
  `total_bytes`, `expected_freed_bytes`) plus `failed` ([{path, error,
  bytes_removed, expected_freed_bytes}]). `--raw` prints only the
  `expected_freed_bytes` (freed, or that would be; not the claimed size) for shell: kept folders go to stderr
  as `kept <reason> <path>: <detail>`. `--tool-cache uv|pnpm|sccache|bun` says
  the folder is that tool's whole cache (no lockfile to look for), and it
  decides what disky may do: **bun and sccache** are removed by disky, so ONLY
  the tool's exact default folder under `$HOME` is accepted, compared as real
  paths (bun `~/.bun/install/cache`; sccache `~/.cache/sccache` on Linux,
  `~/Library/Caches/Mozilla.sccache` on macOS, from its docs/Local.md). A name
  in the path is never evidence (`/home/ubuntu` contains `bun`), nor is a
  parent of the cache, `$HOME`, `/`, or a link at the default place that leads
  elsewhere: all `unknown_origin`. A cache moved with `BUN_INSTALL_CACHE_DIR` or
  `SCCACHE_DIR` is not accepted. The normal git check applies to them, repository
  inside included. **uv and pnpm** prune their own cache: disky NEVER removes
  these folders. `--tool-cache uv|pnpm` with `--apply` is a usage error (exit 2,
  nothing deleted); without it disky runs the checks (links, `.diskyignore`,
  git above, processes) and measures the folder, the JSON carries
  `measure_only`, and the evidence says "no evidence: the caller named this
  folder": disky does not check that it is the tool's cache (a repository inside
  is the tool's own: uv keeps an empty `.git` file in `sdists-v*`). The hooks
  run the tool's own `prune` after that. `CACHEDIR.TAG`'s signature is the
  generic Cache Directory Tagging one (cargo and many tools write it), not uv's,
  and is not used here. Code: `src/cleanup_paths.rs`,
  `cleanup::check_before_delete`.
- **Bytes are measured, not guessed:** what a hook reports is `cleanup --raw`,
  the `expected_freed_bytes` disky measured on disk (blocks, a hard link counted
  once and only when every link goes, an APFS clone only what nobody else
  shares) right before the removal, for all the candidates of the call as one
  set (two projects whose targets share a hard link: the file counts once), or for a tool that removes by itself (pnpm, uv) the
  size before minus the size after. `uv cache prune` and `pnpm store prune` have
  no dry run: in a dry run those hooks only check and print nothing, and the
  guard shows the size as unknown.
- **In use:** the process check is disky's (`in_use`: a file open, working
  directory, executable or mapped file inside the folder; unknown = skip). A hook
  that finds only `in_use` kept folders exits 75 with the first reason (`in_use
  /path: 2 processes: …`). `20-deps` also spares a project when any process has
  it, or a folder inside it, as its working directory (`lsof -d cwd`: a daemon
  holds no dependency file open, and `lsof` is needed), when any file outside the
  dependency folders changed in the last 14 days (an in-place edit touches only
  that file, so every depth is checked) or git touched its index, and judges a
  workspace by its repository root too. `30-pnpm` also looks for a pnpm command
  line in the process list (`pgrep -f`; pnpm is a node script, so the process is
  `node` and the command line ends in `pnpm`, `pnpm.cjs` or `pnpm.mjs`); that is
  a guess, because an install opens store files only now and then; the in-use
  answer for the store folder is what decides, and `pgrep` only adds a skip.
  `40-uv` runs `uv cache prune` (the entries nothing uses; uv's documentation:
  "`uv cache prune` removes all _unused_ cache entries … safe to run
  periodically", "it's _never_ safe to modify the cache directly") instead of
  `uv cache clean` ("removes _all_ cache entries"), and only after disky found no
  process with anything open or as working directory inside the cache.
  `50-caches` frees only sccache and bun; a browser cache (Chrome,
  GoogleUpdater) is never touched: no check can tell that a browser is idle.
- **Old starters:** hook files are never rewritten by disky. `guard` knows the
  SHA-256 of every starter shipped before this one (`OLD_STARTERS` in
  `src/guard.rs`, from git history; the files are in `tests/fixtures/old-starters/`,
  and a test checks each hash against its file). An unedited copy is shown as
  `old-starter` in `guard hooks`, listed as `refused` by `guard run` and NOT
  run, in a dry run or with `--apply`; the message says
  `rm '<path>' && disky guard hooks init`. A hook with any edit is the person's
  own and still runs, with whatever it does: disky does not read it.
- Hooks delete for good (not Trash): moving a cache to the Trash frees no space.
- Starter hooks are `src/guard_hooks/*` (embedded with `include_str!`);
  `hooks init` never overwrites a file you edited. When the starters change in
  a way that matters, add the hash of the previous version to `OLD_STARTERS`
  (and its file to `tests/fixtures/old-starters/`); the test
  `the_current_starters_are_not_old_ones` guards against the opposite mistake.
- JSON kinds: `guard`, `guard-threshold`, `guard-run`, `guard-hooks`,
  `guard-hooks-init`. See `disky schema`. `--format ndjson` prints one bare
  record per line, like every other command (for `guard run`, one line per
  hook; the totals are in `--format json`).
- **Tests never touch this machine:** every guard test sets `DISKY_CONFIG_PATH`
  to a temp folder and runs only hooks it wrote itself; `tests/guard_starters.rs`
  runs the starter hooks against a fake `$HOME` in a temp folder, with every
  tool cache and config variable inside it, and refuses to start when `HOME` is
  not a folder that test made (`assert_throwaway`; two tests prove the refusal).
  `30-pnpm` looks at the whole process list, so those tests put a `pgrep` on
  `PATH` that only sees processes of their own folder.

## `.diskyignore` loader (v0.11.0)

Module `src/ignore.rs` (170 LOC, std-only) provides:

- `default_skip_substrings()` — built-in baseline (node_modules, target, …).
- `load_diskyignore_chain(scan_root)` — walks ancestor dirs up to `$HOME`
  (or `/`), parses gitignore-subset format (one substring per line,
  `#` comments, blank lines skipped, no globs in v1).
- `should_skip(basename, patterns)` — substring match.

`cleanup` is the first caller: it uses the strict reader described under Cleanup → Exclusions, not this lenient loader. The scan skip-list is still unwired. The lenient loader above ships standalone in v0.11.0. Wiring into the live `src/scan.rs`
skip-list is a v0.11.1 deliverable (~10-line edit). 5 unit tests cover
empty dir, single file, comments, ancestor chain, malformed lines.

## N-snapshot growth — OLS (v0.11.0)

```
disky growth --over-n N [--fill-target <bytes>]   # default N=5, min 3
```

Fits an ordinary-least-squares line through `(snapshot_ts, size)` for
each directory present in the latest snapshot across the N most-recent
snapshots. Envelope `kind="growth_n"`:

```
{path, slope_bytes_per_day, r2, projected_fill_date, latest_bytes,
 n_snapshots, sample_paths_ts[[ts,bytes]…]}
```

Sorted by `slope_bytes_per_day DESC`. Pure f64, no stats crate. Math in
`src/query.rs::linfit_slope_r2`. The 2-snapshot `disky growth` path is
untouched — `--over-n` is additive.

## Pattern classifier (v0.11.0)

Module `src/pattern.rs` (325 LOC, std-only) classifies a directory's
size-over-time series into:

| Pattern | Meaning |
|---|---|
| `log_shaped` | Big initial growth that levels off (caches warming) |
| `burst` | Sudden late jump (download dump, import) |
| `stable` | Roughly flat across the series |
| `declining` | Trending down (cleanup landed, log rotation) |
| `unknown` | Mixed / unclear / < 3 samples |

Decision tree thresholds in `src/pattern.rs`:
- `SPIKE_RATIO = 4.0` (max-stride / median-stride for log_shaped/burst)
- `STABLE_RATIO = 3.0` (raised from sub-agent default 1.5 post-merge)
- `DECLINING_SLOPE_FRAC = -0.01`, `DECLINING_R2_MIN = 0.5`

10 unit tests cover each branch + edges. CLI flag `disky churn
--classify` wiring is a v0.11.1 deliverable; the module is callable
in-process today.

## Schema introspection

`disky schema` prints a JSON document describing commands, record shapes,
error codes, and snapshot-ref forms. Pair it with `--format json` on any
command to let an agent bind without prompt-engineering.

## Snapshot references

All query subcommands accept `--snapshot <ref>` where `<ref>` is:

| Form | Example | Resolves to |
|------|---------|-------------|
| `@latest` (default) | `@latest` | newest `*.db` in the data dir |
| Snapshot ID | `2026-05-15_11-56` | `<data dir>/<id>.db` |
| Filesystem path | `/tmp/scan.db` | itself, untouched |

`disky list` prints the ID, size, and full path.

## Raw SQL

`disky query "<sql>" --snapshot @latest --format json` (or `--format ndjson`)
runs an arbitrary SQL statement against the snapshot. The `files` table has
columns `path, name, ext, size, mtime, is_dir, depth`. Large integers (DuckDB
`HugeInt`) are emitted as strings to preserve precision; everything else maps
to native JSON types. Default row cap: 1000 (`--limit`).

## MCP server — REMOVED in v0.10.0

`disky-mcp` was deleted in v0.10.0. **CLI is the surface.** Any agent that
can shell out invokes `disky <cmd> --format json` directly. Hosts that
cannot shell (Claude Desktop, Cursor, Zed) are unsupported until earn-back
(see Three surfaces section). The `disky-mcp` bin can be resurrected from
git history (last commit before removal: `git log --all --diff-filter=D --
src/bin/disky-mcp.rs`).

## Cancellable scan

`disky scan` installs a SIGINT handler. On Ctrl-C it drains the in-flight
batch, marks the snapshot partial in `scan_meta`, and exits with status
`5` (`partial-scan`). The DB is still queryable; `disky stats` returns
`partial: true`.

## Bundled scan (cut round-trips)

`disky scan` can attach query results to its output so one CLI / MCP call
does what used to take four:

```
disky scan / --emit-top 50 --emit-dirs 20 --emit-ext 30 --format json
```

Returns a `scan_bundle` envelope with `stats`, `top`, `dirs`, `ext`.

## Scan progress (NDJSON on stderr)

When stderr is piped, `disky scan` emits NDJSON events instead of the spinner:

```
{"schema_version":1,"event":"start"}
{"schema_version":1,"event":"progress","scanned":120000,"bytes":48294821}
{"schema_version":1,"event":"done","scanned":342118,"bytes":81293048203,"db":"…"}
```

Throttled to 500ms between `progress` events.

## Agent-native output

Query commands (`top`, `dirs`, `ext`, `find`, `stats`, `list`) honour `--format`:

| Flag | Behaviour |
|------|-----------|
| `--format text` (default on a TTY) | Fixed-width ASCII tables |
| `--format json` (default when stdout is piped) | Single JSON envelope `{schema_version, kind, records}`. Bytes as `u64`, paths absolute, `mtime` as RFC 3339 UTC |
| `--format ndjson` | One JSON record per line — stream-friendly for `jq -c` |

## Design Feel — visual identity

disky's UX has a goal: **magic-feeling, safe, useful**. The CLI is honest. The HTML reports + the Claude Code skill should *delight*. Three pillars carry it:

1. **Contrast.** Paper (`#F5F1E8`) vs ink (`#14110F`). Rust (`#B23A1F`) for the single most important thing on a page. Olive (`#5C6831`) for wins / deltas. No grey-on-grey. No off-white-on-off-white. Numbers in Fraunces (variable serif, opsz 144) so they feel weighty next to Manrope body.
2. **Space.** Generous gutters (`gap-14` between sections). Section numbers as 3-rem Fraunces at left, blood-rust color — leaves an oversized indent without filler text. Tables breathe — 10–12 px padding, never cramped. Empty space carries the user's attention without instruction.
3. **Minimalism.** No cards inside cards. Every chart earns its place — Mermaid only when structure matters; tables otherwise. Status pills use a 7-color palette tied to meaning (done/partial/deferred/risk + 3 neutrals). No box shadows. No gradients. Editorial brutalism, not SaaS marketing.

Plus a fourth pillar quietly: **motion**. Hover lifts on cards (`hover:bg-paper-100`). Sparklines/charts animate-in on first paint. A spinner only appears when work crosses 200 ms. Otherwise the UI feels *instant* — that's the magic.

**Palette (use these tokens, not freelance hex):**

```
paper    #F5F1E8   page background, soft cream
ink      #14110F   primary text, near-black with warmth
rust     #B23A1F   accent — section markers, critical CTAs
olive    #5C6831   success / wins / positive Δ
dim      #6B655E   secondary text
line     #D9D2C2   table dividers, card borders
card     #FBF8F0   raised surfaces
done     #3F6B2A   pill green
partial  #B8841C   pill yellow
risk     #B23A1F   pill red (= rust)
deferred #8C857B   pill grey
```

**Type stack:**
```
display    'Fraunces' (variable serif, opsz 9..144, weight 300..900)
body       'Manrope'
mono/code  'JetBrains Mono'
```

**Tailwind config snippet (copy into any HTML target):**
```js
colors: { paper:'#F5F1E8', ink:'#14110F', rust:'#B23A1F', olive:'#5C6831',
          dim:'#6B655E', line:'#D9D2C2', card:'#FBF8F0',
          done:'#3F6B2A', partial:'#B8841C', deferred:'#8C857B', risk:'#B23A1F' }
fontFamily: { display:['Fraunces','serif'], sans:['Manrope','sans-serif'],
              mono:['JetBrains Mono','monospace'] }
```

Any HTML rendered by the `/disky` skill or release-report tooling MUST use these tokens. Any one-off hex outside this set is a bug.

## Surface scope (decision, v0.10.0 · 2026-05-27)

**CLI is the only surface.** Web server and MCP server were dropped in v0.10.0. Rationale: only real consumer is Claude Code, which shells out — every other surface duplicated the CLI and doubled maintenance. Validated by 4-round grill (2026-05-27, recoverable from session `dc2884dc`).

**One surface, one job:**

| Surface | When it wins |
|---------|--------------|
| CLI (`disky <cmd> --format json`) | Every agent that can shell out. Default and only. |
| `/disky` Claude Code skill | UX layer ON TOP of CLI: AskUserQuestion-driven cleanup wizard + HTML report. Does NOT replace CLI — wraps it. |

**Earn-back criteria** (when MCP / web get re-added):

1. A user on Claude Desktop / Cursor / Zed actually asks for disky and can't shell out → re-implement `disky-mcp` (1 active day from git history).
2. Browser-driven cleanup UX is requested by someone running disky outside an agent → add `disky web` (FastHTML local server, 1-2 active days).

Until either trigger, **CLI is canonical**. JSON envelopes + RFC 9457 errors + `disky schema` are the agent contract.

## Claude Code skill — `/disky` (v2 wizard)

Ships at `claude-skill/disky/`. Symlink to `~/.claude-pessoal/skills/disky/`
(and `~/.claude-mukutu/` if you want it in both profiles). Invoking
`/disky` runs a 4-stage **AskUserQuestion-driven cleanup wizard** — no
web server, no FastHTML, no MCP. Just CLI + the wizard.

Flow:

1. **Triage** — one AskUser classifies intent: free space / what grew / diagnose slowness.
2. **Scan + propose** — runs `disky scan`, `disky stats --physical`, `disky top --physical`, `disky cleanup --dry-run`. Builds a propose-3 table ranked by recovery bytes per category.
3. **Confirm each target** — one AskUser per proposed target with the exact command in the option description. Defaults to `--reversible` (Trash).
4. **Apply** — runs only confirmed targets. Reports JSON envelope back to chat. Accumulates `total_bytes` across the wizard.

**Always use `--physical`** for stats/top/dirs/ext queries. Logical
`size` includes sparse files (OrbStack `data.img.raw` reports 8 TB
logical, ~13 GB physical) and will look like the disk is 87% full when
it isn't. Use `df -h` as ground truth for device free space.

Optional final step: `uv run claude-skill/disky/render.py <db>` generates
an HTML report with the disky brut palette — click-to-copy code blocks
for any commands surfaced (no server, no POST). Reports go in
`docs/reports/` per the convention in `docs/README.md`.

Anti-patterns the skill rejects:

- `cleanup --apply` without explicit AskUser confirmation.
- Proposing targets that didn't surface in `cleanup --dry-run`.
- Inventing GB numbers ("liberará ~5 GB") when the envelope says exactly N bytes.
- Using `disky web` or `disky-mcp` (both removed in v0.10.0).

## Composability — `disky filter --json-input`

Chain disky commands together without re-scanning. Any command emitting a
records envelope can pipe into `disky filter` to apply a predicate.

```
disky top --format json | disky filter --where "size > 1GB"
disky old --older-than 30d --format json | disky filter --where "ext = 'log'"
disky growth --format json | disky filter --where "delta_bytes > 100MB"
```

**Predicate DSL** (intentionally small):

| Element | Examples |
|---------|----------|
| Fields | `size`, `ext`, `name`, `path` |
| Ops | `=`, `!=`, `>`, `<`, `>=`, `<=`, `LIKE` |
| Literals | `1024`, `1KB`, `1MB`, `1GB`, `1TB`, `1KiB`, `'log'`, `"my string"` |
| Chain | `AND` (case-insensitive) |

`LIKE` accepts `%` (any chars) and `_` (single char), SQL-style.

**Accepted input kinds:** `top`, `find`, `dirs`, `ext`, `empty`, `old`, `filter`, `growth`. Mismatch → exit 1 with a clear error message.

**Envelope output** `{kind: "filter", input_kind: "top", records: [...]}` — preserves the originating kind so downstream chains can dispatch.

## Physical vs logical size (APFS sparse files)

`files.size` is `st_size` — the logical/declared size of a file.
`files.physical_size` is `st_blocks * 512` — actual bytes on disk.

On macOS/APFS these can differ by orders of magnitude:

| File | Logical (`size`) | Physical (`physical_size`) |
|------|------------------|----------------------------|
| OrbStack `data.img.raw` | 8.8 TB | 13.1 GB |
| OrbStack `swap.img` | 1 GB | 4 KB |
| Regular files | identical | identical |

Use `physical_size` when answering "how much disk would I free if I delete this?" — that's what `du` measures. Use `size` when answering "how big does this file appear to applications?".

Raw SQL access today:
```sql
SELECT path, size, physical_size FROM files
WHERE is_dir = false ORDER BY physical_size DESC LIMIT 10
```

`disky top --physical` / `dirs --physical` / `stats --physical` / `ext --physical` flags shipped in v0.9.0. **Always pass `--physical` in agent flows** — the default logical sum is dominated by sparse files (OrbStack inflates it 100×) and misleads cleanup decisions.

## Snapshot retention (`disky forget`)

restic-style retention policy. Default dry-run; pass `--apply` to delete.
At least one `--keep-*` flag is required (otherwise exit code 2).

```
disky forget --keep-last 7 --keep-daily 30 --keep-weekly 12 --keep-monthly 12 --keep-yearly 5
disky forget --keep-last 5 --apply
```

Buckets keep the **newest** snapshot per bucket key:

| Flag | Bucket |
|------|--------|
| `--keep-last N` | N newest snapshots |
| `--keep-daily N` | newest per local date, up to N distinct dates |
| `--keep-weekly N` | newest per ISO week |
| `--keep-monthly N` | newest per calendar month |
| `--keep-yearly N` | newest per calendar year |

JSON envelope:
```
{"kind":"forget","applied":false,
 "kept":[{"id":"...","path":"...","bytes":N,"reasons":["last","daily"]}],
 "removed":[{"id":"...","path":"...","bytes":N}],
 "skipped_unparseable":["my-manual-snapshot"],
 "total_removed_bytes":N}
```

User-renamed snapshots (IDs that don't match `YYYY-MM-DD_HH-MM`) land in
`skipped_unparseable` and are **never** removed.

## Config file

`~/.config/disky/config.toml` (or `$DISKY_CONFIG_PATH`) supplies per-flag defaults so agents don't repeat `--format json --snapshot @latest` every call. Layer order: built-in defaults → file → env (`DISKY_FORMAT`, `DISKY_SNAPSHOT`) → CLI flag (CLI always wins).

```toml
[defaults]
format = "json"
snapshot = "@latest"

[scan]
threads = 0          # 0 = num_cpus
strategy = "parallel"  # parallel | sequential | adaptive
respect_gitignore = false
cross_device = false

[output]
color = "auto"       # auto | always | never (NO_COLOR env wins)
```

Malformed config fails fast with exit code 2 (usage) — typos are surfaced rather than silently ignored.

### Scalar stats (cheapest readout)

`disky stats` carries two extra flags for agents that only need totals:

| Flag | Output |
|------|--------|
| `--summarize` | `{schema_version:1, kind:"scalar", records:[{bytes, files}]}` — omits scan root, mtime, partial flag, largest file |
| `--raw` | Bare `bytes` integer on stdout, nothing else. Overrides `--format`. Implies `--summarize` semantics |

Use `--raw` for shell pipelines (`disky stats --raw | numfmt`) and `--summarize` when you still want a JSON envelope but want to skip the heavier fields the default `stats` record carries.

Errors in machine mode are emitted to **stderr** as RFC 9457 problem details:
`{schema_version, type, title, status, detail, retryable}`. The `type` URI
(`https://disky.dev/errors/<slug>`) is the stable dispatch key — agents should
match on `type`, not the localized `detail` string.

**Exception: exit 7 (`low-space`), exit 8 (`out-of-reach`) and exit 9
(`not-verified`) are states, not errors.** `disky guard` prints its normal output on stdout (the `guard` record
says `low: true`) and leaves stderr empty; `disky plan --free` prints the plan
on stdout (`goal.reached` is `false`, `goal.shortfall_bytes` says by how much)
and leaves stderr empty. There is no problem-details payload to match on.
Dispatch on the exit code (or the `low` / `goal.reached` field), not on `type`.
The two entries in `disky schema` carry `"state": true`. For `plan`, exit 0
means the goal is reached or was already met; a script tells the two apart by
`goal.needed_bytes == 0`.

### Exit code taxonomy

| Code | Slug | Meaning |
|------|------|---------|
| 0 | `ok` | Success |
| 1 | `generic` | Unclassified error |
| 2 | `usage` | Bad CLI usage (emitted by clap) |
| 3 | `io` | I/O or permission error |
| 4 | `not-found` | Snapshot / path not found |
| 5 | `partial-scan` | `disky scan` stopped with Ctrl-C: the snapshot is kept, marked partial (`src/main.rs`) |
| 6 | `lock-held` | Snapshot DB locked by another process, or another `guard run` in progress |
| 7 | `low-space` | `disky guard`: free space is below the threshold. A state, not an error: nothing on stderr |
| 8 | `out-of-reach` | `disky plan --free`: the goal cannot be reached with what disky may remove. A state, not an error: the plan is on stdout, nothing on stderr |
| 9 | `not-verified` | `disky verify`: the copy is not complete and equal, or could not be fully checked. A state, not an error: the report is on stdout, nothing on stderr |

## Snapshots

Auto-saved to `~/Library/Application Support/disky/YYYY-MM-DD_HH-MM.db` via `dirs::data_local_dir()`.

The ID is the minute of the scan. A second scan with no `--db` in a minute that already has a snapshot takes the next free minute (`snapshots::unused_snapshot_path`), so it never replaces the first: `scan` rebuilds the tables of the file it opens, and an old version of this code did exactly that. The true time is in the snapshot's `scan_meta`. A `--db <file>` you name is yours: it is rebuilt.

## CI

`cargo fmt --check` + `cargo clippy -- -D warnings` + `cargo build --release` on `macos-latest` AND `ubuntu-latest`.
Run `cargo fmt` before committing — rustfmt has opinions on inline if-else.
CI has no `sccache` (local builds still use it): its GitHub Actions cache backend went down on 2026-12-07, sccache
could not start, and every job died before compiling. `Swatinem/rust-cache` caches `target/` instead.

**Build footprint (v0.10.1+):** apply the `sccache` + `$CARGO_HOME`
global cache recipe in `CONTRIBUTING.md#build-footprint` before any
multi-project Rust work — kills the per-project 1-2 GB `target/` tax
by sharing compiled artifacts across every repo that touches
`duckdb-sys`, `ratatui`, etc.

## Clippy gotchas

- `sort_by(|a,b| b.x.cmp(&a.x))` → use `sort_by_key(|b| Reverse(b.x))`
- `or_else(|| f())` → use `or_else(f)` when closure is redundant
- Unused struct fields must be prefixed `_field` or removed

## Release

Matrix: `aarch64-apple-darwin` + `x86_64-apple-darwin`. Tag `vX.Y.Z` triggers workflow.
CHANGELOG.md uses Keep a Changelog format — awk extracts entry per tag.

## Dev-side cleanup (build artifacts)

| What | Command | Size |
|------|---------|------|
| Build artifacts | `cargo clean` | ~1GB |
| Scan snapshots | `rm ~/Library/Application\ Support/disky/*.db` | varies |
| Ad-hoc scan files | `rm auto` (gitignored, won't be committed) | ~300MB |

`.gitignore` covers: `/target`, `*.db`, `auto`, `dist/`, `.claude/`

Test with release binary, not debug: `cargo build --release` → `./target/release/disky`.

## Deploy (devopless)

No containers, no registry, no CI gating for releases — artifacts ship direct.

| Scenario | Command |
|----------|---------|
| Normal release | `git tag vX.Y.Z && git push origin vX.Y.Z` → GH Actions builds + uploads `.tar.gz` |
| Hotfix (can't wait for CI) | `cargo build --release --target aarch64-apple-darwin` → `gh release upload vX.Y.Z target/.../disky` |
| Rollback | `gh release download vX.Y.Z -p '*.tar.gz'` → extract + replace binary |
| Share offline | `cargo build --release` → `scp target/release/disky user@host:~/bin/` |

**Before any release tag:** `cargo clippy -- -D warnings && cargo fmt --check` must pass locally — CI will fail otherwise and the release job depends on the build job.

**Versioning:** bump `version` in `Cargo.toml` + add CHANGELOG entry before tagging.

## Release gotchas

- **>3 tags pushed simultaneously → GitHub suppresses webhook events.** Per GH
  docs, pushing more than three tags in one `git push` fires zero workflow
  events. Discovered 2026-05-31 pushing `v0.7.0..v0.11.0` in one shot — Release
  workflow didn't fire on any of them. Push tags one at a time, OR fall back to
  `gh release create vX.Y.Z --notes-file -` with CHANGELOG extracted via the
  same awk pattern `release.yml` uses (`awk "/^## \[${V}\]/{flag=1; next} /^## \[/{flag=0} flag"`).
- **crates.io publish requires verified email** + `cargo login <token>`. Token
  expires in 7 days by default. Email verification is a one-time setup at
  `crates.io/settings/profile`.
- **`cargo publish` blocks on dirty working tree.** `.DS_Store` is the usual
  culprit on macOS — already gitignored. If you see it, just `rm .DS_Store`.
- **GH Pages on `/docs` source needs `.nojekyll`** to skip Jekyll's scss
  pipeline (the default `jekyll-theme-primer` crashes on this layout). The
  bypass file lives at `docs/.nojekyll`; `docs/index.html` is the actual
  landing page.

## SEO follow-ups (pending)

Operational state of distribution-side work — what's done lives in CHANGELOG; below is what's still owed:

- **Social preview image** — Settings → Options → Social preview. 1280×640 PNG, TUI screenshot (not a logo, 2-3× CTR per Octoverse 2024).
- **Awesome-list PRs** — `rust-unofficial/awesome-rust` (Filesystem), `jaywcjlove/awesome-mac` (Dev Tools), `sindresorhus/awesome-macos-command-line`. Each merged PR = permanent DR-80+ backlink.
- **Launch sequencing** (single day, in order): Lobste.rs morning → Show HN late morning ET → /r/rust Saturday release thread → X/Mastodon with og:image + asciinema.
- **Homebrew tap** — `brew tap biliboss/tap` + formula auto-generated from GH Release tarballs. Earn-back trigger: user explicitly asks OR weekly tarball downloads cross ~50.
- **docs.rs build** — verify after first crates.io sync that `docs.rs/disky` renders cleanly (DuckDB bundled feature can blow up sandbox builds).
