# disky

> [!WARNING]
> **Do not use `disky cleanup --apply` for now, on any version, until this warning is removed.**
> It can delete folders with no notice, including:
>
> - a folder on another volume, reached through a symlink in the scanned path
> - a folder a running process is using
> - a folder listed in `.diskyignore`
> - a folder with files tracked in git
>
> `--apply --reversible` picks the same folders and moves them to `~/.Trash` instead of deleting them, so it is not safe either.
> Without `--apply`, `disky cleanup` only lists folders and deletes nothing.
>
> `disky guard run --apply` is not safe yet either, and it deletes for good, with no Trash: its starter hooks clear the Chrome cache (`50-caches`), and for uv they check only uv's own lock, not the programs that run from its cache (`40-uv`). Without `--apply` it only measures and deletes nothing.
>
> `cleanup` cases reproduced on 0.11.0. This warning will be removed in the version that has the fixes.

> **Fast macOS disk analyzer and cleanup CLI in Rust.** Scan 2M files in seconds,
> Trash-restorable cleanup, agent-native JSON. Alternative to `ncdu`, `dust`,
> `du`, GrandPerspective, DaisyDisk — but built for the terminal AND for AI
> agents that shell out.

[![Crates.io](https://img.shields.io/crates/v/disky.svg)](https://crates.io/crates/disky)
[![CI](https://github.com/biliboss/disky/actions/workflows/ci.yml/badge.svg)](https://github.com/biliboss/disky/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![Downloads](https://img.shields.io/github/downloads/biliboss/disky/total.svg)](https://github.com/biliboss/disky/releases)

---

## Why disky?

| | disky | ncdu | dust | du | GrandPerspective |
|---|---|---|---|---|---|
| Scan speed (2M files) | **~3 min** | ~8 min | ~2 min | ~5 min | ~6 min |
| Stores snapshots | ✅ DuckDB | ❌ | ❌ | ❌ | ✅ proprietary |
| Diff between scans | ✅ `disky diff` | ❌ | ❌ | ❌ | ❌ |
| TUI explorer | ✅ ratatui | ✅ | ✅ | ❌ | n/a (GUI) |
| Cleanup wizard | ✅ + Trash | ❌ | ❌ | ❌ | manual |
| APFS sparse-file aware | ✅ `--physical` | ❌ | ❌ | ❌ | ✅ |
| JSON output for agents | ✅ everywhere | ❌ | ❌ | ❌ | ❌ |
| Stable exit codes / RFC 9457 errors | ✅ | ❌ | ❌ | ❌ | ❌ |
| macOS native | ✅ (Apple Silicon) | ✅ | ✅ | ✅ | ✅ |

disky is the only one that treats the *AI agent* as a first-class consumer:
every command emits structured JSON, RFC 9457 problem details on stderr, stable
exit codes, and a `disky schema` descriptor so an LLM can bind without
prompt-engineering.

## Install

### crates.io

```bash
cargo install disky
```

### Pre-built binary

Download from [Releases](https://github.com/biliboss/disky/releases) — `aarch64-apple-darwin` and `x86_64-apple-darwin` tarballs.

### From source

```bash
cargo install --git https://github.com/biliboss/disky
```

### Homebrew (coming soon)

```bash
brew install biliboss/tap/disky
```

## Quick start

```bash
disky scan /                       # scan from root (~3 min for 2M files)
disky                              # open ncdu-style TUI

disky free                         # live free space on the $HOME volume (no scan)
disky free /Volumes/EXT            # …or any other volume
disky top --physical               # largest files (physical bytes — APFS-aware)
disky dirs --physical              # largest directories
disky ext                          # usage by extension
disky find "*.log"                 # find by glob
disky stats --physical             # totals
disky list                         # snapshot IDs + sizes

disky plan --free 30G --out plan.json           # plan to get ~30 GiB FREE (deletes nothing)
disky apply plan.json                           # dry run of that plan: checks everything again, removes nothing
disky apply plan.json --apply                   # carry it out, stop at the goal, write a receipt
disky cleanup --snapshot @latest                # dry-run preview
disky verify ~/project /Volumes/EXT/project     # is the copy complete and equal? (read only; exit 9 if not)
disky cleanup --target node_modules --apply --reversible   # → ~/.Trash
```

### Check a copy: `disky verify`

```bash
disky verify ~/project /Volumes/EXT/project          # text: the answer first
disky verify ~/project /Volumes/EXT/project --format json   # schema: disky schema --verify
```

Copying tools that skip folders by name (`build`, `dist`, `target`) can leave
out files git tracks. `verify` walks both folders and compares every entry:
names, type, size, **content byte by byte**, link targets and the executable
bit. It reads only: nothing in either folder is written, deleted or repaired.
`.gitignore`, `.diskyignore` and folder names have no effect. Files git
tracks in the original are counted and listed first. Anything it cannot read or
that changes while it reads makes the answer "unverified", never "equal".
Exit `0` only when the copy is complete and equal. It does not say what to do
with the original. A copy can be byte-equal and still lean on the original: git's
own pointers in the copy (a `.git` file, `objects/info/alternates`, `commondir`,
`core.worktree`) that lead into the original are reported. Pointers of any other
tool (virtualenvs, IDE settings, config files with absolute paths) are not looked
for. Not compared (and said in every report): modification
times, ownership, extended attributes, ACLs, folder permissions and file
permission bits other than executable, and paths written inside other files.

### Use disky from Rust

The `disky` crate has a small library front, `disky::sdk`, that does what
`disky plan`, `disky apply` and `disky verify` do. The command-line program
calls the same functions: there is one engine and one way to remove a folder,
with every safety check run again on the disk right before each removal.

```rust
use disky::sdk::{self, ApplyOptions, Mode, PathsOptions};

let plan = sdk::plan_paths(&PathsOptions::new(["/home/me/app/node_modules"]))?;
std::fs::write("plan.json", plan.to_json_pretty())?;

let options = ApplyOptions::new("plan.json");
let preview = sdk::apply(&options)?;                       // dry run: the default
let done = sdk::apply(&options.mode(Mode::Delete))?;       // a real run is spelled out
println!("{}", done.receipt().to_json_pretty());
```

A plan is data, never permission: `apply` refuses a plan that was edited,
made for another machine or home, or is old, and checks each folder again
(links, `.diskyignore`, git, running processes, evidence that a tool rebuilds
it). Dry run is the default. The library never prints, never exits, never
installs a signal handler; you give it a stop flag and an optional progress
callback. `cargo run --example plan_and_apply` does all this inside a throwaway
folder. See the [module docs](https://docs.rs/disky/latest/disky/sdk/) for the
list of what it reads from the environment.

`disky::sdk` and the JSON formats (`disky schema --plan`, `--receipt`,
`--verify`) are the stable part. The other modules are the engine; they can
change in any release. From Python, Go, JavaScript or any other language, run
the CLI with `--format json` and validate with those schemas.

### Snapshot diff & growth

```bash
disky scan /                       # before
# … time passes …
disky scan /                       # after
disky diff @latest~1 @latest       # what grew, shrank, was added or removed
disky growth --over-n 5            # OLS fit across 5 most-recent snapshots
disky predict                      # fill-by date; free-byte budget probed live
```

### Agent-native output

Every query command honours `--format`:

| Flag | Behaviour |
|------|-----------|
| `--format text` (default on TTY) | Fixed-width ASCII tables |
| `--format json` (default when piped) | Envelope `{schema_version, kind, records}` |
| `--format ndjson` | One record per line — `jq -c` friendly |

Errors land on stderr as RFC 9457 problem details with stable `type` URIs.
Exit codes: `0` ok · `1` generic · `2` usage · `3` io · `4` not-found ·
`5` partial-scan · `6` lock-held · `7` low-space (`disky guard`: a state,
not an error: stdout has the report, stderr stays empty) · `8` out-of-reach
(`disky plan --free`: the goal cannot be reached; the plan is on stdout, stderr
stays empty) · `9` not-verified (`disky verify`: the copy is not complete and
equal, or could not be fully checked; the report is on stdout, stderr stays
empty).

### Composing commands

Chain disky commands through `disky filter` — predicate DSL, no re-scan:

```bash
disky top --format json | disky filter --where "size > 1GB AND ext = 'log'"
disky growth --format json | disky filter --where "delta_bytes > 100MB"
```

## How it's fast

- **`jwalk` parallel traversal** — all CPU cores
- **`getattrlistbulk`** macOS syscall — batch metadata, not one syscall per file
- **`memchr`** SIMD — zero-alloc extension extraction
- **DuckDB Appender** — 50k-entry batch inserts, columnar storage
- **Release profile** — LTO thin, codegen-units=1, panic=abort

Benchmarks on a 500 GB SSD with 6.8M files: scan ~3 min · top-50 query <100 ms · TUI startup <2 s.

## TUI keybindings

| Key | Action |
|-----|--------|
| `↑↓` / `jk` | Navigate |
| `Enter` / `→` | Expand directory |
| `←` / `h` | Collapse / go up |
| `o` | Open in Finder |
| `c` | Copy path to clipboard |
| `e` | Export HTML report |
| `q` / `Esc` | Quit |

## FAQ

### Why is logical size 100× bigger than physical?

APFS sparse files (e.g. OrbStack `data.img.raw`) report 8 TB logical but 13 GB
physical. Use `--physical` on `top`, `dirs`, `stats`, `ext` to get the *real*
on-disk footprint — that's what `du` measures. The default logical sum is
useful when you want to know what applications *think* the file is.

### How does cleanup avoid destroying my work?

Default is **dry-run** — you see exactly what would be removed before
anything happens. Pass `--apply` to act, and `--reversible` to send files to
`~/.Trash` instead of `rm -rf`. The guided `/disky` Claude Code skill
confirms every target via `AskUserQuestion` before applying.

### Is there an MCP server?

Not anymore. `disky-mcp` was dropped in v0.10.0 — the CLI is the only surface.
Every consumer (Claude Code, Cursor, agents) shells out and reads the JSON
envelope. Less duplication, one contract. Resurrection path is documented in
the v0.10.0 CHANGELOG entry if a non-shelling host actually shows up.

### How does disky compare to `dust`?

`dust` is faster at raw traversal because it doesn't persist anything. disky
trades ~30% scan time for a DuckDB snapshot you can diff, query with SQL, and
re-run cleanup against without re-scanning. If you scan once and forget,
dust wins. If you want to track disk usage over weeks or feed an agent,
disky wins.

### Does it work on Linux?

Not yet — disky leans on `getattrlistbulk` and APFS-specific physical-size
plumbing. PRs welcome for a Linux backend.

## Snapshots

```bash
disky list                                # show all snapshots
disky tui --snapshot 2026-05-15_11-56     # open by ID
disky tui --snapshot /path/to/snap.db     # arbitrary path
disky forget --keep-last 7 --apply        # restic-style retention
```

Snapshots live in `~/Library/Application Support/disky/YYYY-MM-DD_HH-MM.db`.

## Requirements

- macOS 12+ (Apple Silicon or Intel)
- Rust 1.75+ (to build from source)

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Quick loop: `cargo fmt && cargo clippy -- -D warnings && cargo test`.

## License

Dual-licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
