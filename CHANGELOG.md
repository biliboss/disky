# Changelog

All notable changes to disky will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.13.0] — 2026-12-24

> **If you use 0.11.0 or older: upgrade, and until you do, do not run `disky cleanup --apply` or `disky guard run --apply`.** 0.11.0 could delete folders it should have kept (see "Safety fixes"). This release also contains everything of 0.12.0, which was never tagged or published (see the 0.12.0 entry).

disky 0.13.0 makes `cleanup` and the guard careful, and adds the commands that build on that: `plan --free`, `apply` with a receipt, `verify`, and a Rust library, `disky::sdk`.

### Safety fixes: what 0.11.0 could delete and no longer does

Every check below runs when the folders are listed and again on the disk right before each folder is removed or moved (`--apply` and `--apply --reversible`). When a check cannot tell, the folder is kept. The full rules are in AGENTS.md.

- **A folder name was enough.** Any `node_modules`, `target`, `dist`, `build`, `.venv`, `.gradle`, `__pycache__`, `.next` or `.pytest_cache` was a candidate, including a `target` that is a source folder, a `dist` of release files, a `.venv` with a package copied in by hand, a `node_modules` with a patched package. Now a folder is removed only when something on the disk shows that a tool puts it back (label `rebuilt`, with `rebuild_command` and `evidence` in the record). No evidence or doubt: kept as `unknown_origin`. A `.env`, database, key or certificate inside, `.pyc` files whose source is gone, or Gradle's `~/.gradle`: kept as `not_rebuildable`. Inside a git repository, a `build` or `dist` holding files git neither tracks nor ignores is kept too.
- **Files that git tracks.** A `build`, `dist`, `vendor` or `target` can be committed source, and a copy made without such folders lost it. A folder holding a file in the index of the repository that contains it, or holding a repository itself, is kept as `git_tracked`; if git cannot answer, `git_unknown`. Names are matched by the disk, not by text, so a case-only rename on the macOS default volume cannot hide a tracked folder. The scanned repository is untrusted: git runs with its own safe options and its config cannot run a program.
- **Folders a running program uses.** A folder is kept as `in_use` when a process has inside it an open file, its working directory, its executable or a mapped file (`in_use_unknown` when that cannot be read). Processes that refuse inspection are counted in the new `not_inspected` field; a folder used only by such a process looks free (run as root to see everything).
- **Symlinks to another volume.** With `~/archive` linked to an external drive, `disky scan ~/archive/proj` and then `cleanup --apply` removed the real folder on the drive. Now every candidate is checked component by component: a link whose real location is on another device keeps the path (`link_to_other_volume`); a candidate that is itself a link is kept (`path_is_link`); anything unreadable is kept (`unresolvable`); a path that changed after listing is skipped (`changed_since_listing`).
- **Relative paths in a snapshot.** `disky scan .` stored `./proj/node_modules`, and `cleanup --apply` run from another folder removed `other/proj/node_modules`. `scan` now stores an absolute root, and `cleanup` keeps any relative path from an old snapshot as `relative_path`. Snapshots made with a relative folder need one new scan; `diff` of an old one against a new one lists everything as added and removed.
- **`.diskyignore` was never read by `cleanup`.** It is now, from the scan root and every folder up to `$HOME`, plus `$HOME/.diskyignore` and the files between the root and a candidate, and `--exclude PATTERN` for one run. A candidate that matches, is inside a match or contains one is kept (`excluded`). Matching ignores case on every platform and does not normalise Unicode. A file that cannot be read, or a line that is a glob, a negation or a relative path with `/`, stops the run with exit 3 or 2 before anything is listed or deleted.
- **Guard hooks deleted by name and age.** `10-rust-targets` and `20-deps` ran `rm -rf`, `40-uv` ran `uv cache clean`, `50-caches` emptied the Chrome cache. Each hook now only chooses candidates and asks `disky cleanup --paths-stdin0` (same checks, same order); the hooks no longer touch Chrome or GoogleUpdater. A hook file that is an unedited copy of an older starter is refused (`rm '<hook>' && disky guard hooks init`); a hook you edited is yours and still runs.
- **Two scans in the same minute.** A snapshot is named by the minute, and the second scan rebuilt the first one's tables, so "scan, clean up, scan again, `diff`" destroyed the first snapshot. The second scan now takes the next free minute. A file named with `--db` is still rebuilt.
- Read commands open snapshots read-only: a snapshot made by `sudo disky scan /` no longer fails with "Permission denied".

### Changed: defaults and breaking changes

- `cleanup` lists fewer folders than before, because folders without evidence are kept, and `--target` no longer turns one into a candidate. Not rebuilt any more, now `unknown_origin`: a TypeScript `dist`, a CMake or Meson `build`, pnpm and yarn `node_modules`, `.next`, `.pytest_cache`, a project's `.gradle`.
- `cleanup` shows `expected_freed_bytes` next to the claimed `bytes` (`null` when it cannot be measured, never 0). Rows, summary and the headline are ordered by it. **`cleanup --raw` now prints `expected_freed_bytes`**, and so do the guard hooks that read it. `--limit` still cuts candidates by claimed size first and counts candidates only.
- Exit codes 7 (`low-space`), 8 (`out-of-reach`) and 9 (`not-verified`) are new. They are states: the report is on stdout and stderr is empty. Exit 5 is returned when a scan is stopped with Ctrl-C.
- `disky predict` and `growth --over-n` use the live free space of the `$HOME` volume when `--free-bytes` / `--fill-target` is not given (the `--help` already said so).
- Guard hooks: `20-deps` needs `lsof` and stops with an error without it. `40-uv` runs `uv cache prune`. `50-caches` frees only the default sccache and bun caches. Every hook gets `DISKY_BIN`.
- Plan and receipt JSON formats are 1.0 and were never released in an earlier version, so they changed in place while this work was done. A plan now carries `made_on` (`apply` refuses a plan without it).
- The minimum Rust version is 1.88 (was 1.75, the newest dependency built on Linux needs it). The crates.io description no longer says macOS only, "fast" or "Trash-restorable".
- **Rust library, breaking for a program that used 0.11.0 directly** (the CLI and the JSON are unaffected): `cleanup::summarise(hits)` takes the measured `&Expected`; `cleanup::apply(hits, mode)` takes `&Exclusions` and returns `cleanup::Applied`; `render::cleanup` takes one `CleanupReport`; `cleanup::CleanupHit` and `CategorySummary` have new public fields; `exit::ExitCode` has new variants. Stable from now on: `disky::sdk` and the JSON formats. Every other module is the engine and can change in any release.
- `AGENTS.md` and the README were corrected: removed speed claims nothing supported, `getattrlistbulk`, "does not work on Linux", pre-built binaries and a Homebrew formula that do not exist, and a comparison table rebuilt from each project's own documentation and source (README, `docs/guide.md`).

### New

- **`disky plan --free 30G`**: a plan that gets a volume near 30 GiB free, and deletes nothing. `--free` is the space wanted, not the amount to free. Steps are ordered by what each adds after the ones before it (hard links and APFS clones counted), no step is more than needed, and what was left out and why is listed. Candidates come from a look at `$HOME` now (`--root`) or from `--snapshot`; the look writes nothing, so it works on a nearly full disk. `--out FILE` also writes the JSON, never over an existing file. Exit 8 when the goal cannot be reached.
- **`disky apply PLAN`**: carries out a plan from `plan --free` or `cleanup --plan`; dry run unless `--apply`; `--reversible` for plans without a goal. The plan is untrusted data: it is refused whole (exit 2) if any step is something disky would not list itself, if it is older than `--max-age` (7 days), or was made on another host or `$HOME`. Every step goes through the same checks as `cleanup --path --apply` right before its removal. A plan with a goal stops once the free space is reached. One real run at a time per `$HOME` (exit 6).
- **Receipt**: a JSON Lines journal written as `apply` goes (`begin`, `step_started` flushed before each removal, `step_finished`, `end`), so a killed run says which folder it was removing. `--receipt FILE` chooses it; `--format json` prints it as one document. Room for it is reserved first; if it cannot be written, nothing is removed.
- **`disky verify ORIGINAL COPY`**: says whether the copy is complete and equal (names, type, size, content byte for byte, symlink targets, executable bit). Reads only. Files git tracks in the original are listed first. Exit 9 when not equal or not fully checked. Not compared: times, ownership, extended attributes, ACLs, other permission bits, or pointers written by tools other than git.
- **`disky cleanup --plan FILE`** writes the same plan format. **`cleanup --path DIR`** (repeatable) and **`--paths-stdin0`** check, and with `--apply` remove, the folders you name instead of a snapshot's matches; `--tool-cache uv|pnpm|sccache|bun` names a tool's whole cache (disky removes only bun's and sccache's, only at their default folder under `$HOME`); `--raw` prints only the bytes freed.
- **`disky guard`**, `guard run`, `guard threshold`, `guard hooks [init]` (from the unreleased 0.12.0): keep free space above a limit (15 GiB by default). The guard decides when to clean, five starter hooks do the work, only one run at a time, a hook still running after 120 s is stopped. Exit 7 when free space is below the limit. Hooks delete for good, not to the Trash.
- **`disky free [PATH]`**: free space of a volume now, no scan needed.
- **`disky::sdk`**: the one designed Rust API (`plan_free_space`, `plan_paths`, `inspect_paths`, `apply`, `read_receipt`, `verify_copy`, `measure_folders`). The CLI calls it; there is no second way to delete and no option to skip a check. It never prints, exits or reads the command line. `cargo run --example plan_and_apply` runs it in a temporary folder.
- `disky schema --plan | --receipt | --verify` print the JSON Schemas; plain `disky schema` includes them.
- `cargo run --example in_use_probe [PATH…]` reads the process table once, read only, and says who uses each path.

### Known limits

- **A hand-made file inside a `rebuilt` folder of kind `node_modules`, `target` (Cargo, Maven) or Gradle `build` is not looked for and is deleted with the folder.** The evidence for these is that the tool's own clean command (`npm ci`, `cargo clean`, `mvn clean`, `gradle clean`) empties the whole folder. Only git-tracked files, a `.env`, database, key or certificate by name, and a `patches/` folder beside `node_modules` keep it. Virtual environments and `__pycache__` are stricter: every file must be accounted for by the tool's own record.
- Space numbers are estimates: APFS and Time Machine snapshots, open files and compression are not seen, and neither are Linux reflinks (btrfs, xfs, zfs); on macOS before 14 a folder that shares clones with others has `null` as its total.
- A snapshot does not record the folders its scan could not read.
- `--reversible` renames into `~/.Trash`: same volume as the home folder only, and nothing is freed until the Trash is emptied.
- `.diskyignore` has no globs and no Unicode normalisation; `guard` itself does not read exclusions (its starter hooks do, through `cleanup`).
- The macOS-specific parts (APFS clones, `~/.Trash`, libproc) are covered by CI tests; they are not benchmarked or tried by hand on every macOS version.
- Not released before: 0.12.0 has a changelog entry but no tag, no GitHub release and no crates.io upload.

## [0.12.0] — 2026-12-07

> Never tagged, never a GitHub release and never uploaded to crates.io. All of it is in 0.13.0, which also changes some of it: the starter hooks below no longer delete by name and age (`50-caches` no longer touches Chrome, `40-uv` runs `uv cache prune`); see 0.13.0.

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

### Also shipped in 0.11.0 or earlier
These entries sat under "Unreleased" at the 0.11.0 tag and were carried forward until 0.13.0.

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
