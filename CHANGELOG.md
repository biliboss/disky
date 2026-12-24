# Changelog

All notable changes to disky will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.10.0] — 2026-05-27

### Removed (BREAKING)
- `disky-mcp` binary deleted. 925 LOC, single-file `src/bin/disky-mcp.rs`. CLI
  is now the only surface. Rationale: only real consumer (Claude Code) shells
  out, and every MCP tool just wrapped the matching CLI subcommand with the
  same JSON envelope — pure duplication for zero new users. Validated by
  4-round grill on 2026-05-27. Hosts that cannot shell out (Claude Desktop /
  Cursor / Zed) are unsupported until earn-back: see AGENTS.md "Single
  surface" section. Resurrection: `git log --all --diff-filter=D -- src/bin/disky-mcp.rs`.
- `[[bin]] disky-mcp` removed from `Cargo.toml`. `cargo install --path .`
  now installs only the `disky` binary.
- Removed punch-list items pre-empted by this decision: MCP `resources/list`,
  MCP `resources/read`, MCP `prompts/list`, MCP progress notifications on
  scan/cleanup, `disky web` FastHTML server, `disky install-mcp` subcommand,
  `tests/mcp_protocol.rs` integration suite. None of them shipped — the plan
  was scoped out before implementation.

### Changed
- `Cargo.toml` version bumped 0.6.0 → 0.10.0 (was previously out of sync with
  git tags; v0.9.0 was the last tagged release).
- `AGENTS.md` "MCP scope" + "Three surfaces" sections rewritten to "Single
  surface — CLI only". Earn-back criteria preserved.

### Notes
- Local profile installs (`disky-mcp` symlinks in `~/.claude-pessoal/` and
  `~/.claude-mukutu/`) should be removed manually:
  ```
  # Edit `~/.claude-pessoal/.claude.json` + `~/.claude-mukutu/.claude.json`,
  # delete the `mcpServers.disky` entry.
  ```

## [0.10.1] — 2026-05-27

### Added
- `CONTRIBUTING.md` "Build footprint" section — receita rust-vs-giants:
  `$CARGO_HOME` global default + `sccache` wired via `~/.cargo/config.toml`.
  Cuts the 1-2 GB `target/` per-project tax by sharing compiled artifacts
  across all Rust repos. Verification commands + cache-size tuning
  included. Followup from v0.10.0 grill (2026-05-27).
- `claude-skill/disky/SKILL.md` v2 — rewrites the `/disky` skill as a
  guided 4-stage wizard (triage → propose → confirm → apply), all driven
  by `AskUserQuestion`. Replaces the prior one-shot HTML report. Defaults
  every destructive op to `--reversible` (Trash). HTML report becomes
  optional decoration at the end.

### Changed
- `metrics/baseline.json` reseeded against commit `6a33586` (post-v0.10.0).
  Captures the single-bin tree (43 MB release binary, 4999 LOC src, 561
  LOC tests, 79 fast-tier tests). Caveat: nextest_fast_tier 60s and
  build_release_inc 13s are above advisory budgets — pre-existing drift
  that the prior baseline (commit `1e441d3`) was masking. Tightening is
  a follow-up phase.
- `scripts/collect-metrics.sh` no longer measures `target/release/disky-mcp`
  (binary removed in v0.10.0). `binary_size_bytes` envelope is now
  `{"disky": N}` only.

### Fixed
- `CONTRIBUTING.md` performance/metrics rule no longer references the
  removed `disky-mcp` binary; rule §5 now mentions only the single
  `disky` bin.

## [0.11.0] — 2026-05-27

Delivered by **4 parallel sub-agents** coordinated via worktree isolation
+ SLA monitor. Total cycle wall-clock: <20 min. Each phase has a
dedicated `feat(...): ... (P<N>)` commit; see those for design details.

### Added
- **P4 · Cleanup perf** (`7c5c34d`) — grouped query w/ TEMP table for
  target dirs. `disky cleanup` now runs **79s → <1s** on a 1M-row
  synthetic snapshot. Integration test `cleanup_is_fast_on_large_snapshot`.
- **P6 · N-snapshot growth** (`003cafe`) — `disky growth --over-n N`
  flag (default 5). New envelope `kind="growth_n"` with per-directory
  OLS slope, R², projected fill date, sample timestamps. Schema bumped.
- **P7 · Pattern classifier** (`7764eb8`) — `src/pattern.rs` module
  classifies size-over-time series into LogShaped / Burst / Stable /
  Declining / Unknown. Pure heuristic, no stats crate. 10 unit tests.
  `disky churn --classify` flag wiring deferred to v0.11.1.
- **P5 · `.diskyignore` loader** (`5f43879`) — `src/ignore.rs` module
  with `load_diskyignore_chain(scan_root)`, gitignore-subset format
  (substring patterns, no globs in v1), default skip list helper.
  5 unit tests. Scan-path wiring deferred to v0.11.1.

### Coordination notes
- Sub-agents P5 + P7 had their worktrees branched off `origin/main`
  (47 commits stale at the time) — their `src/scan.rs`, `src/main.rs`,
  `AGENTS.md`, `CHANGELOG.md` rewrites were unsynchronizable. Modules
  ship standalone; scan-path / CLI wiring deferred to v0.11.1.
- P5 sub-agent added a Cargo.toml dependency despite the "no new deps"
  contract — **rejected** during merge. Module is std-only.
- SLA breach: P5 slipped 0.01m past its 10m budget. Accepted (noise).
- Full coordination pattern memoized in
  `~/.claude-pessoal/projects/-Users-billiboss-src-disky/memory/feedback_release_coordination.md`.

### Changed
- `Cargo.toml` version bumped 0.10.1 → 0.11.0.

## [0.12.0] — 2026-12-07

> Disk almost full? Run `disky guard run --apply` and you are back above 15 GiB free in one go. It cleans only what your tools rebuild on their own, and it leaves anything in use alone.

### Added
- `disky guard` tells you where you stand: `free 10.6 / 228 GiB · LOW`. Exit 0 above the threshold, exit 7 below it, so scripts and agents can check before a big build. `--format json` prints `kind: "guard"`. It only reads; it never deletes.
- `disky guard run` frees space until you are above the threshold again. It runs the scripts in `hooks/` in name order and stops as soon as there is enough room. Dry-run by default: it lists each hook and what it would free. `--apply` runs them, with one line per hook: GiB freed, or `skipped: in use`.
- Starter hooks, ready on the first run with `disky guard hooks init`, as plain shell scripts you can edit:
  - `10-rust-targets`: `target/` of Rust repos not built in 7 days.
  - `20-deps`: `node_modules` and `.venv` of projects idle for 14 days.
  - `30-pnpm`: `pnpm store prune`.
  - `40-uv`: `uv cache clean`.
  - `50-caches`: Chrome, GoogleUpdater, sccache and bun download caches.
- A hook skips while its tool holds its lock (cargo's build lock, uv's cache lock), so a running build keeps its files.
- You set the line, and it stays. `disky guard threshold` shows it: one threshold for the disk, 15 GiB out of the box. `disky guard threshold 20G` saves a new one to `config.toml`, and `disky guard threshold --reset` goes back to 15 GiB. `--threshold 20G` on any guard command overrides it for that run only. Units `G`, `GiB`, `M`, `MiB`; a bad unit exits 2.
- `disky guard hooks` lists the hooks in run order and flags any whose interpreter is missing.
- Only one `guard run` at a time, and a hook still running after 120 s is stopped and reported.

### Notes
- Hooks delete for good, unlike `disky cleanup --reversible`: moving a cache to the Trash frees no space. Hooks only touch files their tool rebuilds.
- New exit code `7` (`low-space`) in the taxonomy and in `disky schema`. `config.toml` and `hooks/` live in the same folder, the one `Config::default_path()` resolves (`$DISKY_CONFIG_PATH`'s folder, else the platform config dir). A missing folder, or a link to a volume that is not mounted, exits 3 and names the path; only `hooks init` and `guard threshold <SIZE>` create it.
- Exit `7` is a state, not an error: `disky guard` prints its output on stdout and leaves stderr empty. `--format ndjson` prints one record per line, like every other command.
- A hook gets `DISKY_APPLY=1` when it should delete and `0` when it should only measure; it prints the bytes freed (or that would be) on its last line, and exits 75 to say "skipped, tool in use". See AGENTS.md "Guard".

## [Unreleased]

### Added (library front: `disky::sdk`)
- **`disky::sdk`**, a small designed API for another Rust program: plan to free
  space (`plan_free_space`), plan or inspect folders (`plan_paths`,
  `inspect_paths`), read, parse and write a plan, `apply` it (a dry run unless
  you write `Mode::Delete` or `Mode::Trash`) with a receipt, read a receipt,
  `verify_copy`, and `measure_folders`. Typed options and results, one error enum
  (`sdk::Error`), no `anyhow`, `duckdb`, `clap` or terminal type in its
  signatures. The CLI's `plan --free`, `cleanup --path`, `apply` and `verify`
  now call these functions; their output and exit codes did not change.
- No second way to delete: every removal still goes through
  `cleanup_paths::apply_one` and the same live checks. There is no option to skip a
  check and no "already checked" value.
- The library never prints, reads argv, exits, installs a signal handler or reads
  the working directory. Stop a run with `ApplyOptions::stop_flag`; follow it with
  `ApplyOptions::on_progress` (told BEFORE a step's checks, so no code of the caller sits
  between a check and a removal; a stop flag set there keeps the step from starting). A panicking callback is caught: nothing more is
  removed and the receipt says `stopped: callback_panicked` (new value of the
  receipt's `StopReason`; the receipt schema lists it).
- `.home(folder)` and `.receipt_dir(folder)` name the home and the receipt folder
  explicitly. The home is compared with the plan's `made_on` like `$HOME` is and
  the process's own `$HOME` stays protected; the Trash and the bun/sccache
  default folders (both tied to the process's `$HOME`) are refused with another
  home. The module docs list everything the library reads from the environment.
- `examples/plan_and_apply.rs`: plan and apply inside a throwaway folder; run by
  the tests and in CI.

### Changed (library, since 0.11.0)
- Stable: `disky::sdk` and the JSON formats. Not stable: every other module of
  the crate. The ones new since 0.11.0 are `#[doc(hidden)]`; the sixteen of 0.11.0
  stay public and documented as the engine.
- **Breaking for a program that used the 0.11.0 library directly** (the CLI and JSON
  are unaffected; all of this came with 0.12.0 and the unreleased work before this
  change; there was no `disky-mcp` any more to keep in step):
  `cleanup::summarise(hits)` takes the measured `&Expected` too;
  `cleanup::apply(hits, mode)` takes the `&Exclusions` and returns `cleanup::Applied`
  (not `Vec<String>`); `render::cleanup(hits, applied, format)` takes one
  `CleanupReport`; `cleanup::CleanupHit` has new public fields (`expected_freed_bytes`,
  `link`, `real_path`, `rebuild`), so a struct literal or an exhaustive pattern no
  longer compiles; `exit::ExitCode` has new variants (7, 8, 9), so an exhaustive
  `match` needs an arm. `cleanup::scan` still works.

### Added (check a copy: `disky verify`)
- **`disky verify ORIGINAL COPY`** says whether COPY is complete and equal to
  ORIGINAL. It exists for the copy made by a tool that skipped folders by name
  (`build`, `dist`, `target`) and silently lost files git tracks. It reads only:
  nothing in either folder is written, deleted or repaired, and git is asked
  the way `git_check` asks it (no repository config runs a program, the index
  is not refreshed).
- Every entry is compared: names, type, size, content **byte for byte** (streamed,
  constant memory, stops at the first difference), symlink target and the
  executable bit. Ignore files and folder names have no effect. Extra files in
  the copy are information only. Mtime, ownership, xattrs, ACLs, folder
  permissions and other permission bits are not compared; every report says so.
- Fail closed: an unreadable entry on either side, a file that changes while it
  is read, git that cannot answer while a `.git` exists, or a name the volume
  equates with another: never "equal". Links are never followed; a link in the
  copy that points back into the original, and a copy entry that is the same
  file as the original's (hard link, bind mount), are differences. Special
  files are never opened. Same folder, or one inside the other (also through
  links), is a usage error.
- Files tracked by git in the original are counted and listed first: nested
  repositories, submodules, linked worktrees, and a root that is a subfolder of
  a repository are handled; a tracked file already absent from the original is
  reported apart.
- **Exit 9 `not-verified`**: a state like 7 and 8 (report on stdout, stderr
  empty). Exit 0 only for a complete, equal copy. `--format json` has its own
  `kind`, `format_version` and schema: `disky schema --verify`
  (`schema/verify.schema.json`). Library API in `disky::verify`.
- **Git's own pointers in the copy** are read by hand (never by running git with
  the repository's config): a `.git` file, `objects/info/alternates`,
  `commondir` and `core.worktree` that lead into the original are a difference
  (`git_pointer_into_original`; with alternates the objects would be lost with
  the original); a worktree record whose `gitdir` leads into the original, and
  any pointer outside both folders, are information (`git_pointer_outside_copy`);
  one that cannot be read or understood makes the answer `unverified`. Pointers
  of any other tool (virtualenvs, IDE and tool settings, absolute paths in config
  files) are **not** looked for, and every report says so.
- `GitCheck::index_entries` (git index listing, `ls-files -z --stage`) added to
  `git_check`.

### Added (carry out a plan: `disky apply`)
- **`disky apply PLAN`** carries out a plan written by `disky plan --free` or
  `disky cleanup --plan`, and writes a receipt. Without `--apply` it is a dry
  run: every check runs, nothing is removed, no file is written. With `--apply`
  it removes the folders, in the plan's order, or moves them to `~/.Trash` with
  `--reversible` (not for a plan with a goal: the Trash frees no space). It never
  asks anything.
- **The plan is untrusted data, never permission.** The plan is read once (a
  regular file, at most 32 MiB; a named pipe cannot hang it) and refused whole,
  exit 2 and nothing touched, when any step is something disky would not list
  itself: a name that is not a cleanup target, a protected place, `$HOME`, `/`, a
  folder holding the plan or the folder it was made from, a step inside another
  step, a relative path or `..`, an unknown field, a plan made on another host
  or for another `$HOME` (plans now say so in `made_on`; a plan without it is
  refused), a plan older than `--max-age` (default 7 days) or dated in the future.
  Then every step goes through the same checks as `cleanup --path --apply`
  (links, `.diskyignore` and `--exclude`, labels, git, running processes) right
  before its own removal, through the same code, and is skipped with a reason
  when one fails or when the folder changed since the plan (gone, another rebuild
  command, many more files). A skipped, failed or half-removed step does not stop
  the others. `rebuild_command` is shown and never run.
- **A plan with a goal** reads the free space before each step and stops once the
  goal is reached (the rest are `not_needed`). A goal that is missed is said with
  the numbers and exits 8, a state: the receipt is on stdout and stderr is empty.
- **The receipt** is a JSON Lines file written as the run goes (`begin`,
  `step_started` flushed to disk before each removal, `step_finished`, `end`), so
  a run killed at any moment leaves a file that says which folder was being
  removed. It has the plan's path and SHA-256, times, versions, free space before
  and after each step and in total, what was expected against what was measured,
  how long the run waited for the space to show, every outcome and each rebuild
  command. `--format json` prints it as one document. The file is never replaced,
  is not allowed inside a folder the plan removes, and its room is reserved
  before the first removal: if it cannot be written, nothing is removed (exit 3);
  if a line cannot be written later the run stops and stderr says where.
  `--receipt FILE` chooses it; default `receipts/` next to the snapshots.
- **One run at a time** per `$HOME` (a second exits 6); a repeated run finds the
  folders gone and does nothing.
- `disky schema --receipt` prints the JSON Schema of the receipt
  (`schema/receipt.schema.json`); plain `disky schema` has it under
  `receipt_schema` and describes the command.
- `cleanup --path --apply` removes each folder through one function with a last
  gate before the removal; the output of cleanup did not change.

### Added (a plan to reach a free-space goal)
- **`disky plan --free 30G`**: "I want about 30 GiB free on this volume". An
  ordered plan that deletes nothing and has no `--apply`. `--free` is the free
  space WANTED, not the amount to free (637 MiB free and `--free 30G` means
  about 29.4 GiB are needed). The plan lists the folders to remove in the order
  to do them, what each adds after the steps before it and the running total,
  how to rebuild each, stops at the step that reaches the goal, says what it
  left out and why, and, when the goal cannot be reached, by how much it falls
  short. Already at the goal: an empty plan, exit 0.
- Where the candidates come from: with no flag, a look at `$HOME` right now
  (`--root DIR` for another folder); it reads folder names only and **writes
  nothing, so it works on a nearly full disk**. `--snapshot REF` uses a snapshot
  instead (read only; the plan says how old it is, and every space number is
  still measured now, so a stale snapshot cannot invent space). Candidates go
  through the same checks as `cleanup` (links, `.diskyignore`/`--exclude`,
  labels, git, processes). There is no `--limit`: nothing is hidden.
- How steps are chosen: by what a step adds AFTER the earlier ones, so hard
  links and APFS clones count right (two folders holding clones of one file add
  about 0 and the whole file, not 0 and 0). Folders that share data are taken as
  one unit; of the units, the tightest single one that reaches the goal, else
  the biggest first. Space that could not be measured never counts.
- **Exit 8 `out-of-reach`**: the goal cannot be reached. A state like exit 7:
  the plan is on stdout, stderr is empty. Exit 0 means reached (or already met).
- Plan format 1.0 (still unreleased, changed in place): optional `goal`
  (`free_wanted_bytes`, `free_now_bytes`, `needed_bytes`,
  `expected_free_after_bytes`, `reached`, `shortfall_bytes`, ...), `left_out`
  (candidates that passed every check and are not steps, with a reason:
  `goal_reached`, `adds_nothing`, `unknown_space`, `other_volume`; not the same
  as `kept`, which is what a check refused), per-step
  `adds_expected_freed_bytes` and `running_expected_freed_bytes`, and a `walk`
  source. The reader checks the running sums, the goal arithmetic and that the
  plan stops at the goal. `cleanup --plan` files are unchanged. The snapshot
  source's `limit` is absent when there was none.
- `--out FILE` also writes the plan (same rules as `cleanup --plan`: never
  replaces a file). It is the only thing `plan` writes; if the volume has less
  free space than the plan needs, nothing is written and the error says how
  many bytes it needs.
- `parse_size` (`disky guard`) refuses a fractional size that overflows
  (`99999999999999999999.5G`) instead of saturating.
- **The look at the disk finds what a snapshot finds.** A candidate that is kept
  (a person's own `~/build`, `~/dist`, `~/target`; a `node_modules` nothing
  rebuilds) is searched inside, to any depth, so a rebuildable project in it is
  a step, not silently missing ("out of reach" for a goal that was reachable).
  What passes the checks is still not entered. The one difference: a snapshot
  also lists what is inside such a folder as kept; the look does not.
- **Searching inside kept folders is cheap.** The look checks a level of
  candidates at a time (git is asked per repository in batches of 64, not once
  per folder), makes one thread pool for all its walks, and reads small kept
  folders on one thread. A pnpm project with 1 500 nested folders: 1.4 s → 0.14 s;
  20 of them: about 25 s → 3 s. The checks and their order are the same; a test
  compares a level with each folder alone, another counts git calls.
- **Folders the look could not read are said.** The `walk` source has
  `unreadable_folders` and `unreadable_examples` (up to 5), and the text warns
  that candidates there are missing and more space may be there than the plan
  counts. A folder that vanished while looking is no error. A plan from a
  snapshot says in the text that a scan does not record what it could not read.
- **No step is more than needed.** After choosing, each step is dropped if the
  rest, counted again with the shared files in mind, still reaches the goal
  (out of reach: if it adds nothing to the total). Fixed order: the folder that
  frees least alone first. A plan that took four folders for 6 MB where two gave
  4 MB for a 3 MB goal takes the two. The note "frees nothing alone: it shares
  data with the next steps" is printed only for a step that does. The choice is
  linear in the files of the folders (2 000 hard-linked folders: about 10 ms).
- `DISKY_TEST_FREE_BYTES` is read only in builds with debug assertions: a
  release binary ignores it.

### Added
- **`disky cleanup --plan FILE` writes a plan.** One format for people, agents
  and code: the folders disky found it may remove (`steps`: path, real path,
  link, bytes, files, label, rebuild command, evidence, and why), the paths it
  left alone with the same machine reasons as `cleanup` (`kept`), the
  exclusions in force, `not_inspected`, totals, when and by which disky it was
  made, and where it came from (a snapshot, or the folders you named). The
  usual report is printed as before and `cleanup --format json` does not
  change; the file must not exist yet. It conflicts with `--apply` and
  `--reversible`, and `--tool-cache uv|pnpm` has nothing to plan. **A plan is
  data, never permission:** whatever reads one back (`disky apply` does, see
  above) must check everything again on the disk. `bytes_basis` says what the sizes
  are: `snapshot_logical` (what the snapshot recorded) or `measured_on_disk`
  (blocks measured when the plan was made); the space that comes back is
  `expected_freed_bytes` (see below).
- `disky schema --plan` prints the JSON Schema of a plan
  (`schema/plan.schema.json`); plain `disky schema` has it under
  `plan_schema`. Its old output is unchanged otherwise.
- `disky::plan::Plan::parse` reads a plan as untrusted: it refuses another
  major version, unknown fields (except `x_` ones), repeated keys, NUL bytes,
  relative or non-plain paths, and totals that do not match.
- A path that is not valid text is never written as a real one: a candidate
  whose path has U+FFFD in it is left out of `steps` (listed as
  `unresolvable`) and a kept entry with U+FFFD in `path`, `link`,
  `real_path` or `volume` says `path_lossy: true`, whatever its reason.
- Dev-dependency `boon` (pure-Rust JSON Schema validator) so the tests judge
  the schema with code that is not ours.

### Added (space that comes back)
- **`disky cleanup` shows the space a delete is expected to give back next to
  what the files claim.** Until now it added up the claimed sizes, and a claim
  can be far from what a delete frees: an APFS clone (Chrome's `code_sign_clone`,
  16 GB) frees about nothing, a 5 GB sparse file that takes 4 KB counted as 5 GB
  on Linux, a file hard-linked from outside frees nothing. New field
  `expected_freed_bytes` on every record, every `summary` row and at the top of
  the envelope (`null` when it could not be measured, never 0 and never the
  claimed size); `bytes` and `total_bytes` keep their meaning. The text table
  has a SIZE and a FREES column. It is measured on the disk when listing, only
  for the candidates (`scan` is not slower), links not followed: sparse files
  count the blocks they take, hard links count once and only when every link is
  inside what is removed, APFS clones (macOS, `getattrlist` with
  `ATTR_CMNEXT_PRIVATESIZE`, `ATTR_CMNEXT_CLONEID`, `ATTR_CMNEXT_CLONE_REFCNT`)
  count what no other file shares, and the shared data once, when the last copy
  goes. Reflinks on btrfs/xfs/zfs are NOT detected (a shared extent flag exists
  but cannot say who shares it): their blocks count as freed.
- **A row is what frees if only that folder goes; the total is what frees if all
  the listed folders go.** With clones or hard links shared between folders the
  rows do not add up to the total (two folders with clones of one 1 GB file:
  about 0 each, 1 GB together). With `--apply` each number is measured right
  before that removal, after the ones before it, so the first of the two frees
  about 0 and the second the file; the run's total is those added up. It is an
  estimate, never a promise: local APFS / Time Machine snapshots, open files,
  compression and reflinks are not seen. Rows, summary and the headline total
  are ordered by it, biggest first (unknown last).
- In a plan, steps and `totals` carry `expected_freed_bytes` too (the format is
  not released yet, so 1.0 changed in place); `Plan::parse` checks what it can:
  the key is present, the total is not below the biggest step, a step measured
  in blocks does not free more than its blocks. The total is not recomputed
  from the steps (it is not their sum).
- **macOS before 14 does not fail open.** `ATTR_CMNEXT_CLONE_REFCNT` first
  exists in xnu-10002 (macOS 14); on macOS 12 and 13 `getattrlist` answers
  `EINVAL` to a request that has it. disky then asks again without it, then
  for the private size alone (once per device per run). The private size is
  always used when it comes back: each row stays exact for "only this folder
  goes", the shared part of a clone group is never added, and a set holding
  data that is shared with copies that cannot be counted has `null` as its
  total (`--raw` prints what is sure). All the blocks are counted only on a
  volume whose file system is not APFS (`statfs`); an APFS volume that says
  nothing is `null`.
- `disk_use::measure`: the one function that measures folders for cleanup (it
  replaces `cleanup_paths::disk_usage`).

### Changed (space that comes back)
- **`cleanup --raw` prints `expected_freed_bytes`, the honest number**, not the
  claimed size, and so do the starter hooks of `disky guard` that read it: what
  a hook reports as freed is what the volume should gain. When a folder could
  not be measured it counts only what could be (the hooks never report more
  than the truth) and a line on stderr says so. Before, `--path` mode counted
  the folder's blocks and a file hard-linked between two candidates counted in
  neither.
- `cleanup` lists in the order of what frees most, not what claims most. The
  `--limit` still cuts the candidates by claimed size first.
- Library: `CleanupHit` and `CategorySummary` have `expected_freed_bytes`,
  `RemoveFailure` too; `render::cleanup` takes a `CleanupReport`.

### Changed (guard)
- **The starter hooks of `disky guard run --apply` no longer delete anything
  that `disky cleanup` would keep.** Before, `10-rust-targets` and `20-deps`
  removed folders with `rm -rf` by name and age, `40-uv` ran `uv cache clean`
  looking only at uv's lock, and `50-caches` emptied the Chrome cache. Now each
  hook only chooses what to look at and asks `disky` itself, with the same
  checks as `cleanup`, in the same order, and again right before each delete: a
  link to another volume, a `.diskyignore` line (read from the folder up to
  `$HOME`), files git tracks, a repository inside, no sign that a tool rebuilds
  the folder, a process using it. A folder cleanup keeps, a hook keeps.
- `disky guard` gives every hook `DISKY_BIN`, the path of the disky that runs
  it. The starter hooks call that one, not whatever is on `PATH`. If it is
  missing or fails, the hook deletes nothing and the guard reports it as failed.
- `10-rust-targets` and `20-deps` keep their idle-days rule (7 and 14 days) and
  hand the list to disky. `20-deps` also spares a project when a process is
  running inside it, as before. It now needs `lsof` and stops with an error
  without it, instead of deleting without looking.
- `40-uv` runs `uv cache prune` (removes only what nothing uses; uv's
  documentation calls it "safe to run periodically") instead of `uv cache
  clean`, and skips the whole cache, saying why, when any process has a file
  open, a mapped file or its working directory anywhere inside it, or when
  disky cannot tell. disky itself never removes uv's or pnpm's cache: it checks
  and measures, then the tool's own `prune` runs.
- `30-pnpm` also asks disky about the store folder before `pnpm store prune`,
  and skips when a process uses it. Its `pgrep` check is kept as an extra
  guess, now matching `pnpm.cjs` and `pnpm.mjs` too.
- `50-caches` frees only the sccache and bun download caches, and only at each
  tool's default folder under `$HOME` (`~/.bun/install/cache`,
  `~/.cache/sccache`, `~/Library/Caches/Mozilla.sccache`); a cache moved with
  `BUN_INSTALL_CACHE_DIR` or `SCCACHE_DIR` is left alone. **It no longer
  touches Chrome or GoogleUpdater**: nothing can tell that a browser is not
  using its cache.
- What a hook reports is what really went: disky's measurement of the disk
  blocks removed, or for `pnpm`/`uv` the size of the folder before minus after.
  In a dry run those two print nothing (neither tool can say what it would
  remove) and the guard shows the size as unknown.
- `disky guard run` does not run a hook file that is an unedited copy of an
  older starter (they delete without the checks above), in a dry run or with
  `--apply`. It lists it as `refused` and says how to replace it:
  `rm '<hook>' && disky guard hooks init`. `disky guard hooks` shows it as
  `old-starter`. disky never rewrites a hook file. A hook you edited is yours
  and still runs, whatever it does.

### Added
- `disky cleanup --path <folder>` (repeat it) or `--paths-stdin0` (folders
  separated by NUL bytes on stdin) checks, and with `--apply` removes, the
  folders you name instead of a snapshot's matches. Same checks, same JSON as
  a snapshot run, plus a `failed` list for removals that did not finish.
  `--tool-cache uv|pnpm|sccache|bun` says a folder is that tool's whole cache:
  bun and sccache are accepted only at their exact default folder under
  `$HOME` (real paths; a name in the path is not evidence), and uv and pnpm,
  which prune their own cache, are only checked and measured: `--apply` with
  them is a usage error and disky never removes them. `--raw` prints only the
  bytes freed, for scripts. A failed removal exits 3.
  The guard's starter hooks use it.

### Changed (behaviour)
- **`disky cleanup` now deletes a folder only when something on disk shows that
  a tool rebuilds it.** Before, the folder NAME was enough: any `node_modules`,
  `target`, `dist`, `build`, `.venv`, `.gradle`, `__pycache__`, `.next` or
  `.pytest_cache` was a candidate. A folder with that name that holds
  something nobody can recreate (a `target` that is a source folder, a `dist`
  of release files, a `.venv` where a package was copied in by hand, a
  `node_modules` with a patched package) was offered for deletion like any
  other. **Folders without evidence are now kept**, so a dry run on a machine
  can list fewer candidates than before, and `--target` no longer turns a
  folder without evidence into a candidate.
- Every candidate gets a label. `rebuilt`: evidence found, and the record says
  the command that puts it back (`rebuild_command`, for example `npm ci`,
  `cargo build`, `gradle build`) and what was found (`evidence`, for example
  "package-lock.json beside it and npm's .package-lock.json inside"). Only
  these are deleted or moved. `unknown`: no evidence, or doubt (an unreadable
  folder, an odd layout): kept as `unknown_origin`, and the detail says what was
  looked for. `gone_for_ever`: evidence that it holds something no tool rebuilds
  (a `.env`, a database, a key or a certificate inside, bytecode whose `.py`
  is gone, Gradle's own `~/.gradle`): kept as `not_rebuildable`. Kept entries
  carry the label too; they are not in `records`, `summary` or `total_bytes`, and
  `--limit` counts candidates only, as before.
- When a folder may be `rebuilt`: evidence that a tool made it is not enough,
  because tools leave their output next to hand-made files (a `logo.psd` in
  `dist`, a `deploy.sh` in a virtual environment's `bin`). A folder is
  `rebuilt` only if (a) the tool's own ordinary command already empties the
  whole folder (`npm ci`, `cargo clean`, `mvn clean`, `gradle clean`), or (b)
  every file in it is accounted for by the tool's own list. Otherwise it is
  `unknown` and kept. The rules say which (`emptied_by` and `emptied_source`,
  or `check`), and a rule with neither does not load.
- What counts as evidence now. Kind (a): `node_modules` with `package.json`
  and `package-lock.json` (or `npm-shrinkwrap.json`) beside it and npm's
  `.package-lock.json` inside (`npm ci`); `target` with `Cargo.toml` beside and
  Cargo's marker inside (`cargo clean`), or a Maven `pom.xml` beside and
  `maven-status/` or `maven-archiver/` inside (`mvn clean`); a Gradle `build`
  with `build.gradle(.kts)` beside and `classes/`, `intermediates/` or
  `kotlin/` inside (`gradle clean`). For these the evidence says that the
  command also empties the folder and that a hand-made file in it is not looked
  for: **such a file is not detected and is deleted with the folder** (only a
  file named like a secret or a database keeps it). Kind (b): a virtual
  environment (`pyvenv.cfg`, a lock or a fully pinned requirements file
  beside, every installed package listed there) in which EVERY file is
  accounted for: at the top only what `venv`/`virtualenv`/`uv` create, under
  `lib` only `pythonX.Y/site-packages`, and every file in `bin`, `include`,
  `share` and `site-packages` is in a package's `RECORD` with the size it says
  (a different size means edited by hand), is bytecode of such a file, or is
  made by the environment tool itself; editable installs are accepted only
  through their `RECORD`; `__pycache__` needs a `.py` for each `.pyc`.
  Files accepted by name are also checked for what they must be: an
  `activate*`, `Activate.ps1`, `activate_this.py` or `*.bat` file (and
  `_virtualenv.py`) changed more than 60 s after the oldest `activate` script
  was edited (people append `export API_KEY=...` there) and keeps the venv,
  with the file named; `pip*` scripts are accounted for by pip's own `RECORD`
  (so a reinstalled pip is fine) or must be pip's small launcher; `python*` must
  be a link to a `python*`/`pypy*` or a real binary, `lib64` a link to `lib`;
  `pyvenv.cfg`, `.gitignore`, `CACHEDIR.TAG` and `.lock` must hold only what the
  tools write. A copy that resets every time (`cp -r`) hides an edit made
  before the copy; that is not detected.
- **No longer rebuilt, now kept as `unknown_origin`:** a TypeScript `dist`, a
  CMake or Meson `build`, a pnpm or yarn `node_modules` (their install does not
  empty the folder), `.next`, `.pytest_cache`, a project's `.gradle`, and
  Gradle or Maven folders marked only by `libs/`, `tmp/`, `generated/`,
  `classes/` (Maven) or `generated-sources/`. Real tools are tried in
  `tests/real_tools.rs`. The rules are one file inside the program
  (`src/rebuild_rules.toml`), never read from scanned folders, and the
  commands in it are text: disky never runs them.
- A `.env`, database, key or certificate file inside a candidate keeps it. For a
  `node_modules` or `.venv` that file is only looked for in what the snapshot
  holds when listing, and on disk right before each delete, so a dry run can
  list a folder that `--apply` then keeps.
- Inside a git repository, a `build` or `dist` that git neither tracks nor
  ignores is kept as `unknown_origin` even with evidence: it looks like work
  nobody has committed yet (also after a plain `mv Build build`). Git
  ignoring a folder is never evidence by itself. Git is run with the same
  safe options as the tracked-files check, so nothing from the repository's
  config runs.
- Checked when listing and again, on disk, right before each delete or move
  (both `--apply` modes), at the real path the other checks use, so evidence
  that disappears in between keeps the folder. The check costs a few `stat`
  calls and runs before git and the process table. `disky schema` documents the
  labels, the new keep reasons (`unknown_origin`, `not_rebuildable`), the new
  fields and the rules. The human output prints the label, command and
  evidence under each folder.

### Changed (README and package metadata)
- README rewritten (about 300 lines; the long real output is in `docs/guide.md`). Removed claims nothing supported: scan speeds ("2M files in
  seconds", "~3 min", "6.8M files"), `getattrlistbulk`, "does not work on Linux",
  pre-built binaries and a Homebrew formula (neither exists for current versions),
  and "TUI startup <2 s". The comparison table now covers ncdu, dust, dua, gdu,
  czkawka and Mole, each cell linked to the project's own docs.
- crates.io description no longer says "macOS" only, "fast" or "Trash-restorable".
- `rust-version` is 1.88 (was 1.75): the newest dependency built on Linux needs 1.88.
- The project page (`docs/index.html`) repeats the same corrections.

### Fixed
- `disky scan` with no `--db` no longer replaces the snapshot of the same
  minute. A snapshot ID is the minute of the scan and `scan` rebuilds the tables
  of the file it opens, so scan, clean up, scan again within one minute (the
  "scan before, scan after, `disky diff`" job) destroyed the first snapshot.
  The second scan now takes the next free minute: IDs stay canonical and in scan
  order; the true time is in the snapshot. A `--db` you name is still rebuilt.
- `disky cleanup` no longer deletes or moves a folder that holds files git
  tracks. A folder called `build`, `dist`, `vendor` or `target` can be source
  that is committed, and a copy that skipped such folders by name lost tracked
  files. Now a candidate is kept as `git_tracked` when at least one file under
  it is in the index of the repository that contains it and is still on disk.
  Files that were staged and never committed count; an index entry whose file
  is already gone from the disk does not (there is nothing left to lose). The
  detail says how many tracked files, gives one example and names the
  repository. For a submodule or a linked worktree, its own index is the one
  that counts. A repository *inside* the candidate (a clone, a `.git` file, a
  bare repository) also keeps it as `git_tracked`, because its commits and
  changes may exist nowhere else; the detail names that repository. A folder
  that git ignores, or that lies outside any repository, is cleaned as before.
  If git cannot tell (git is not installed while a `.git` exists above, the
  repository is broken or refused as "dubious ownership", git did not answer
  in 30 s, the folder is inside a `.git` directory or a bare repository) the
  folder is kept as `git_unknown`; it is never treated as free. This holds for
  the dry run and for both `--apply` modes: git is asked when listing (once per
  repository for all the candidates in it) and again, fresh, right before each
  delete or move. A candidate that goes through a same-volume link is checked
  at its real path. The checks run in this order: links, exclusions,
  git, then the process table, because git is much cheaper; `--limit` still counts
  candidates only. The folder name is matched by the disk, not by text: git's
  pathspec is case sensitive, so on a case-insensitive volume (the macOS
  default) a folder tracked as `Build/a.js` but called `build` on the disk
  (after a case-only rename, or with a parent folder whose case differs) would
  look free. Git is asked ignoring case, and each entry is assigned to a
  candidate by the folder it really is on the disk (device and inode); a
  case-sensitive disk with a tracked `Build` and an untracked `build` keeps
  both answers. When a candidate's path is not plain ASCII (Unicode forms NFC
  and NFD differ) the whole index of that repository is read and decided the
  same way. Git is run with its own safety options and without the
  `GIT_*` variables of the environment, so a hostile repository's `.git/config`
  (for example `core.fsmonitor`) cannot run a program during the check.
- **Security:** `disky cleanup --apply` could delete a folder that was never
  scanned. `disky scan .` stored paths such as `./proj/node_modules`, and a
  later `disky cleanup --apply` run from ANOTHER folder removed
  `other/proj/node_modules` instead. Now `disky scan` turns its folder into an
  absolute path before it walks and stores that, so a snapshot means the same
  thing wherever you use it. Links in the folder you give are not resolved
  (the cleanup link checks need the path as you typed it); `.` is dropped, and
  `..` is resolved the way the operating system does, on the real folder, so
  no `..` is ever stored. And `cleanup` never deletes or moves a relative path
  that an old snapshot still holds: it keeps it as `relative_path`, with a
  detail that says to scan again. Snapshots made by older versions with a
  relative folder need one new scan. `disky diff` of an old relative snapshot
  against a new one lists everything as added and removed, because the paths
  no longer match.
- `disky cleanup` no longer deletes or moves a folder that a running program
  is using. A `node_modules` with a process working inside it, or a cache
  folder (such as uv's `archive-v0`) with a program running from an
  executable in it and nothing else open, used to be removed under the
  program. Now a folder is kept as `in_use` when some process has, inside it,
  an open file, its working directory, its executable or a mapped file (a
  shared library). The detail names up to three processes with their pid and
  says how many more. If that cannot be determined (the process table could
  not be read in time, the path cannot be resolved) the folder is kept as
  `in_use_unknown`; it is never treated as free. The process table is read
  once for all candidates when listing, and again for each path right before
  it is deleted or moved, in both `--apply` modes. A candidate that goes
  through a same-volume link is checked at its real path. The link checks run
  first, then this one; `--limit` still counts candidates only.
- `disky cleanup` no longer deletes or moves a folder that a symlink leads to
  on another volume. With `~/archive` a link to an external drive,
  `disky scan ~/archive/proj` followed by `disky cleanup --apply` used to
  remove the real folder on the drive and say nothing. Now every candidate is
  checked component by component (the path itself and every folder above it):
  a symlink whose real location is on another device than the folder holding
  the link keeps the path. This holds for the dry run, `--apply` and
  `--apply --reversible`. A folder on an external volume that you scan
  directly, with no link on the way, is still cleaned.
- A candidate that cannot be read or resolved (missing, dangling link, link
  loop, permission denied) is kept, not deleted.
- A candidate that is itself a symlink on the same volume is kept
  (`path_is_link`): deleting it only removes the link, so the reported bytes
  would not be freed. A link in a folder above the candidate is still fine.
- macOS: `/tmp`, `/var` and `/etc` are links into `/private` on another
  volume; those three exact links (and only when they resolve to
  `/private/<same name>`) are let through, so paths under `/var/folders/…` are
  still cleaned.
- The check runs again right before each delete or move. A path that changed
  since it was listed (a folder swapped for a link, a link pointed somewhere
  else) is skipped and reported.
- `--limit` counts candidates only: a kept path never hides a valid one.
- Read commands (`top`, `dirs`, `ext`, `stats`, `query`, `find`, `cleanup`,
  `predict`, `tui`, …) open snapshots read-only. A snapshot the current user
  cannot write, such as one created by `sudo disky scan /`, no longer fails
  with "Permission denied".
- `disky cleanup` stages its target list with INSERT instead of an Appender, so
  it still works on a read-only snapshot.
- TUI name truncation keeps a name that fits its column exactly.

### Added
- `disky cleanup` now respects `.diskyignore` (it never called the loader
  before, so a folder you listed there could still be deleted). Patterns are
  read from the scan root and every folder up to `$HOME`, plus
  `$HOME/.diskyignore` even for a scan outside HOME. A pattern is a part of a
  folder name, as before; a line with a `/` (`~/Library/Caches/Foo`, or an
  absolute path) names one folder, with `~` meaning HOME. A candidate that
  matches, is inside a match, or holds a match is kept, because deleting the
  parent would delete the excluded child. Dry run, `--apply` and
  `--apply --reversible` all honour it, at listing and again right before each
  delete (the ignore files are read again then, so one added in between holds).
- `disky cleanup` also reads the `.diskyignore` of every folder BETWEEN the
  scan root and a candidate. With `work/proj/.diskyignore` saying
  `node_modules`, a scan of `work` keeps the `node_modules` under `work/proj`
  and still lists the ones elsewhere. The file is read from the candidate's own
  folder up (the path as listed and its real path), when listing and again
  right before each delete. If such a file cannot be read, or has a line that
  cannot be honoured, the candidates under it are kept (with a detail naming
  the file) and the run goes on; a broken file at the scan root or in HOME
  still stops the run. A file's rules look at the folders BELOW the folder that
  holds it, never at that folder's own name or the ones above it. That is the
  same for the scan root and the folders above it up to HOME. Two exceptions:
  `$HOME/.diskyignore` looks at the whole path of a scan outside HOME, and
  `--exclude` has no folder, so it looks at the whole path. A `.diskyignore`
  inside a candidate is not read (it goes with the candidate).
- Patterns match without case, on every platform: `Cache` keeps `cache`, and
  `~/Work/Proj` keeps `~/work/proj`. A macOS volume is case-insensitive by
  default, and keeping too much is the safe side. Not done: Unicode
  normalisation (an `é` typed as one character does not match `e` plus a
  combining accent), because it needs a new dependency; use a plain ASCII part
  of the name.
- Every candidate is compared with its canonical path (links resolved), always,
  not only when a link was reported, and on macOS with its other name on the
  data volume (`/System/Volumes/Data/Users/x` is `/Users/x`). So an
  `--exclude` written with the real folder holds for a path reached through
  `/tmp`, `/var` or a link.
- Name patterns look at folders only: a name that happens to match a FILE
  inside a candidate does not keep it. A path pattern may name a file
  (`~/work/proj/node_modules/pkg/secrets.env`) and then keeps the folder that
  holds it.
- `disky cleanup --exclude <pattern>` (repeatable) adds patterns for one run.
- New kept reason `excluded`, with `pattern` and `source` (the file, or
  `--exclude`) fields and a `detail` sentence saying which pattern matched.
- An ignore file that exists but cannot be read, or a line that cannot be
  honoured (a glob `*`/`?`, a `!` negation, a relative path with `/`), stops
  `cleanup` with an error before anything is listed or deleted: exit 3 for an
  unreadable file, exit 2 for an unsupported line. The old loader dropped such
  lines silently, which here would have deleted what you meant to keep.
- `disky cleanup` JSON has a new field `not_inspected: {own, other}`: how many
  processes refused to be inspected (permission) when the process table was
  read. A folder used only by such a process is not seen as in use. When `own`
  (the current user's processes) is not zero the table prints one warning line;
  `other` (other users', normal without root) is only counted. Both are 0 when
  no candidate needed the process table. The field is additive. `disky
  schema` describes it and the two new reasons.
- `src/in_use.rs` (`disky::in_use`): the check behind the above, usable on its
  own. Linux reads `/proc`; macOS calls libproc through `libc`.
- `cargo run --example in_use_probe [PATH…]`: reads the process table once,
  read-only, and prints the time it took, how many processes were seen, how
  many refused (own and others), or the error; with paths it also says who
  uses each. It never deletes anything.
- `disky cleanup` reports what it left alone in a separate `kept` list (JSON
  envelope, `--format ndjson` lines after the candidates, and a KEPT section in
  the table). Each entry has a machine-readable `reason`
  (`link_to_other_volume`, `path_is_link`, `unresolvable`,
  `changed_since_listing`, and the process-based `in_use` and
  `in_use_unknown`), a
  `detail` sentence, and, when they apply, the `link`, the `real_path` and the
  `volume` (mount point). Kept paths are not in `records`, `summary` or
  `total_bytes`. Fields were only added; none were removed or renamed.
- A candidate that goes through a symlink staying on the same volume is still
  cleaned; its record now carries `link` and `real_path` so the real target is
  visible. `disky schema` describes the new fields and lists `kept_reasons`.
- `disky free [PATH]` — live `statvfs` probe of the volume holding `PATH`
  (default `$HOME`). Emits `{path, total_bytes, free_bytes, used_bytes,
  used_pct}` under `kind="volume"`. No snapshot and no scan required, so a
  cleanup loop can gate on "keep 30 GB free" without a 3-minute traversal.
  `stats` answers what a past scan measured; this answers what the filesystem
  says now. `free_bytes` uses `f_bavail` (unprivileged-writable), not the
  root-only figure.
- New `volume` module: `volume::probe(path)` and `volume::free_bytes(path)`.
  The latter returns `None` on probe failure — never `0`, which would read as
  a full disk.

### Changed
- `disky guard` reads free space through `volume::probe`, the same `statvfs`
  reading as `disky free`.
- `disky predict` defaults `--free-bytes` to the live `$HOME`-volume free
  space. Previously omitting the flag produced `fill_at: null` with reason
  "provide --free-bytes", which made the command useless by default and
  forced callers into `df -k / | awk '{print $4*1024}'`.
- `disky growth --over-n` defaults `--fill-target` the same way. Its `--help`
  already claimed this default; the code never implemented it.

- `disky cleanup` (CLI + MCP) now adds `summary: [CategorySummary]` and
  `total_bytes` to the JSON envelope, aggregating hits across paths per
  category. Text mode prints a second table beneath the per-path list
  showing TOTAL / FILES / PATHS per category and the grand total. Lets
  an agent answer "how many GB can I reclaim across all node_modules?"
  in one call.
- New `cleanup::summarise` helper + `CategorySummary` record; schema
  descriptor includes it.
- Integration test covers per-category aggregation across two projects
  with overlapping basenames.
- TUI header now shows a red `PARTIAL` badge when the loaded snapshot's
  last scan was cancelled. Surfaces F12 state to humans, matching the
  `partial: true` flag exposed to agents in `disky stats --format json`.
- `disky diff <a> <b>` (+ `disky_diff` MCP tool): compares two snapshots
  and reports added / removed / grew / shrank files ordered by absolute
  delta. Uses DuckDB `ATTACH` for a single-statement FULL OUTER JOIN.
  New `query::diff` + `render::diff` + `DiffRow` record. Lets agents
  answer "what changed since the last scan?" without bespoke SQL.
- `disky scan --emit-top N --emit-dirs N --emit-ext N --emit-stats` bundles
  the query results into a `scan_bundle` envelope so agents skip the usual
  scan→stats→top→dirs round-trip. MCP `disky_scan` accepts the same
  `emit_top`/`emit_dirs`/`emit_ext` integers and now always returns a
  `scan_bundle` (with `complete` from the cancellable scan outcome).
- `disky cleanup --apply --reversible` (and `disky_cleanup` MCP arg
  `reversible: true`) moves paths to `~/.Trash/<name>-<unix-ts>` instead
  of `rm -rf`-ing them, so a misfire can be undone from Finder. Default
  `--apply` without `--reversible` keeps the permanent-delete behaviour.
  Implements the `--reversible` pattern called out in plan §3.
- `cleanup::ApplyMode { Delete, Trash }` enum in the lib.
- Integration test covers the trash path (synthesises a `node_modules`,
  asserts source gone, then sweeps the matching trash entry).
- `Stats` now carries scan provenance: `scan_root`, `scanned_at` (RFC 3339),
  `scan_duration_s`. `disky stats` text mode prints them under the totals;
  JSON mode adds them as optional fields. Lets agents tell whether a query
  is hitting a fresh snapshot or a week-old one.
- `scan_meta.ended_at` (BIGINT) stored on every scan; `ScanMeta::duration_secs`
  computes the elapsed time.
- Integration test suite (`tests/agentic.rs`): 6 tests covering JSON
  envelope, partial flag + provenance fields, RFC 9457 not-found stderr,
  schema descriptor, raw SQL, cleanup dry-run.
- CI now runs `cargo test --release`.
- README documents agentic surface (JSON/NDJSON, MCP, exit codes).

## [0.6.0] - 2026-05-17

### Added
- Cancellable scan: `Ctrl-C` during `disky scan` now drains the in-flight
  batch, marks the snapshot partial, and exits with status `5`
  (`partial-scan`). The DB on disk is still queryable.
- `scan_meta` table per snapshot — `root, started_at, completed, entries,
  bytes`. `disky stats` surfaces `partial: true` (text + JSON) when the
  last scan was cancelled.
- `scan::ScanOutcome { complete, entries, bytes }` returned from
  `scan::run` and `scan::run_cancellable`.
- `exit::classify` preserves a `DiskyError` if the underlying error
  already is one (lets call sites raise specific codes without going
  through string heuristics).

### Changed
- `ctrlc` dependency added for cross-platform SIGINT handling.

## [0.5.0] - 2026-05-17

### Added
- `disky cleanup` — find well-known disk hoggers (`node_modules`, `target`,
  `__pycache__`, `.next`, `dist`, `build`, `.venv`/`venv`, `.gradle`,
  `.pytest_cache`) in the snapshot, render category/size/files/path. Defaults
  to dry-run; `--apply` actually removes the listed paths. `--target` filters
  to specific categories.
- `disky schema` — emit a JSON descriptor of every command, record shape,
  error code, and snapshot-ref form. Hand-written, no `schemars` dep.
- MCP tools `disky_cleanup` and `disky_schema` mirror the CLI.

## [0.4.0] - 2026-05-17

### Added
- `disky query "<sql>"` — run arbitrary SQL against a snapshot, rendered as
  text table, JSON envelope, or NDJSON. Heterogeneous columns map to native
  JSON types; `HugeInt` is stringified to preserve precision. `--limit`
  caps rows (default 1000).
- Snapshot ID handles: every CLI subcommand and MCP tool now accepts
  `--snapshot @latest | <id> | <path>` via `snapshots::resolve`. IDs are the
  file stem (e.g. `2026-05-15_11-56`) and resolve against the data dir.
- `disky_query` MCP tool mirroring the CLI surface.
- `disky list` (text + JSON) now prints the snapshot ID alongside the path.

### Changed
- CLI subcommands replace `--db <path>` with `--snapshot <ref>`. The legacy
  `disky.db` literal default is gone; queries default to `@latest`.
- `disky scan --db <path>` keeps the old flag for explicit destinations,
  defaults to an auto-named file in the data dir.
- Bad snapshot IDs now exit with status `4 not-found` (verified end-to-end).

## [0.3.0] - 2026-05-17

### Added
- `disky-mcp` binary: minimal stdio MCP server (JSON-RPC 2.0) exposing the
  query layer as typed tools (`disky_scan`, `disky_top`, `disky_dirs`,
  `disky_ext`, `disky_find`, `disky_stats`, `disky_list_snapshots`). No
  external SDK dep — handcrafted protocol covers `initialize`, `tools/list`,
  `tools/call`. Tool errors carry the RFC 9457 payload as `isError` content.
- `[lib]` target — `db`, `exit`, `query`, `render`, `scan`, `snapshots`
  modules now public via the `disky` crate so both binaries reuse the core.
- NDJSON scan progress on stderr when stderr is not a TTY: `start`,
  `progress` (throttled 500ms), `done` events. Spinner keeps working
  interactively.

### Changed
- `Cargo.toml` declares `[lib]` + two `[[bin]]` targets (`disky`, `disky-mcp`).
- `main.rs`, `cli.rs`, `tui/mod.rs` switched from `crate::` to `disky::`
  imports so the binary consumes the library.

## [0.2.0] - 2026-05-17

### Added
- Agent-native output: `--format json|ndjson` on every query command, auto-engaged
  when stdout is not a TTY. JSON envelope includes `schema_version` + `kind`.
- Typed query layer (`src/query.rs`) — pure functions returning
  `Vec<FileRow>`/`Vec<ExtRow>`/`Vec<DirRow>`/`Stats`, decoupled from rendering.
- Renderer split (`src/render.rs`) — text + JSON skins share one struct.
- Stable exit-code taxonomy (0/1/2/3/4/5/6) wired through `src/exit.rs` and
  documented in AGENTS.md.
- RFC 9457 problem-details JSON errors on stderr in machine output modes,
  with stable `type` URIs (`https://disky.dev/errors/<slug>`).
- `mtime` now surfaced in JSON as RFC 3339 UTC, sizes as raw `u64` bytes.

### Changed
- `disky list --format json` emits `{path, bytes}` records (snapshot index).

### Removed
- `src/display.rs` — superseded by `query` + `render` split.

## [0.1.0] - 2026-05-15

### Added
- Full filesystem scan via `jwalk` with parallel traversal (`getattrlistbulk` path on macOS)
- DuckDB embedded storage — persistent snapshots in `~/Library/Application Support/disky/`
- Interactive TUI (`ratatui`) — ncdu-style directory tree, size bars, keybindings
- CLI subcommands: `scan`, `tui`, `top`, `dirs`, `ext`, `find`, `stats`, `list`
- `memchr`-based extension extraction (zero alloc)
- Batch Appender API for DuckDB (50k entries/batch)
- HTML cleanup report export (`e` key in TUI or auto-generated)
- Snapshot management — auto-named `YYYY-MM-DD_HH-MM.db`
- macOS Finder integration (`o` key opens selected path)
- Clipboard copy (`c` key copies path)
