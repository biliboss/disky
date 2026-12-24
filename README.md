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

> **A disk usage analyzer and a careful cleanup tool for the terminal, written in Rust.**
> It scans a folder into a snapshot you can query and compare, finds folders that a
> tool can rebuild (`node_modules`, `target`, …), checks each one before it removes
> anything, and prints JSON for scripts and AI agents. Runs on macOS and Linux.

[![Crates.io](https://img.shields.io/crates/v/disky.svg)](https://crates.io/crates/disky)
[![CI](https://github.com/biliboss/disky/actions/workflows/ci.yml/badge.svg)](https://github.com/biliboss/disky/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#contributing-and-license)

**Which version is this?** This page describes the code on `main` (0.12.0, not
released). The newest version on crates.io is 0.11.0, which lacks the
safety checks described below.

## Install

```bash
cargo install disky                                     # crates.io: 0.11.0 (see the warning above)
cargo install --git https://github.com/biliboss/disky   # the code on main
```

- There are no pre-built binaries for current versions (only the very old v0.1.0 has any),
  and no Homebrew formula.
- Needs Rust 1.88 or newer. DuckDB is compiled from source, so the first build is slow.
  Building from a clone on Linux also needs `clang` and the `mold` linker (`.cargo/config.toml` asks for them).
- CI runs on macOS and Linux. Windows is not supported.

## Quick start

```bash
disky scan ~/work                 # scan into a snapshot (DuckDB file, one per minute)
disky list                        # snapshots; they live in the platform data folder
disky top --physical              # biggest files, by blocks used on disk
disky dirs --physical             # biggest folders
disky ext                         # space by file extension
disky find "*.log"                # find by glob
disky free                        # free space of the volume holding $HOME, no scan
disky query "select count(*) from files" --format json   # any SQL on a snapshot
disky                             # terminal browser
```

`--physical` counts the blocks a file really takes. A sparse file (a virtual-machine
disk image) can claim 8 TB and use 13 GB, so use it when the question is "what can I get back".

Scan twice, then compare what changed. A second scan in the same minute never
replaces the first snapshot. The output in this README is real, from a throwaway home
folder: paths are shown as `/home/me` and the machine name as `my-laptop`.

```text
$ disky diff @latest~1 @latest
KIND           SIZE A       SIZE B              Δ  PATH
--------------------------------------------------------------------------------
removed      1.91 MiB          0 B      -1.91 MiB  /home/me/work/notes/node_modules/x/data.js
added             0 B     1.91 MiB      +1.91 MiB  /home/me/work/web/export.log
grew         7.63 MiB     8.58 MiB    +976.56 KiB  /home/me/work/svc/target/debug/svc
```

`disky growth --over-n 5` fits a line through the last 5 snapshots and
`disky predict` estimates when the disk fills; both need snapshots taken over days.
More real output: [docs/guide.md](docs/guide.md).

## Clean up folders a tool can rebuild, safely

```bash
disky cleanup                       # list only; deletes nothing
disky cleanup --apply               # delete what is listed
disky cleanup --apply --reversible  # move to ~/.Trash instead
disky cleanup --path ~/work/app/node_modules   # check one folder now, no snapshot needed
```

A folder named `node_modules` or `target` is not enough. `cleanup` reads what is
on the disk and removes a folder only if something shows that a tool puts it back.
Everything else is kept, and the output says why. Every check runs again on the
disk right before each folder is removed.

| Kept because | Reason in the JSON |
|---|---|
| Git tracks a file inside it, or a repository lives inside it | `git_tracked` (`git_unknown` if git cannot answer) |
| A running process has a file open there, runs from there, or maps a file from there | `in_use` (`in_use_unknown` if that cannot be read) |
| It matches a `.diskyignore` line or `--exclude` | `excluded` |
| It, or a symlink on the way to it, leads to another volume; or it is itself a symlink | `link_to_other_volume`, `path_is_link` |
| Nothing shows that a tool rebuilds it | `unknown_origin` |
| It holds a `.env`, a database, a key or certificate, or a `.pyc` with no source | `not_rebuildable` |
| It changed between the listing and the delete | `changed_since_listing` |

**What "rebuilt" means, and what it does not protect.** The rules are a short
list in [`src/rebuild_rules.toml`](src/rebuild_rules.toml): npm (`node_modules`
beside `package.json` and a lockfile), Cargo and Maven (`target`), Gradle
(`build`), Python virtual environments (uv, poetry, pdm, pipenv, pip) and
`__pycache__`. `dist`, `.next`, `.pytest_cache`, pnpm and yarn folders and CMake
builds have no rule, so they are always kept as `unknown_origin`.

For `node_modules`, `target` and Gradle `build`, the evidence is that the tool's
own clean command (`npm ci`, `cargo clean`, `mvn clean`, `gradle clean`) empties
the whole folder. disky does not look for hand-made files in them: **a file you
put or edited by hand inside such a folder (a patched package, a note, a build
output you kept) is deleted with it.** Only these keep the folder: git-tracked
files, a `.env`, database, key or certificate (by file name), and a `patches/` folder
beside a `node_modules`. Virtual environments and `__pycache__` are stricter: every file
must be accounted for by the tool's own record, or the folder is kept.

`.diskyignore` has one line per entry: a folder name (any folder whose name
contains it is left alone), an absolute path or `~/…`; no globs. disky reads these
files from the scan root up to `$HOME`, plus `$HOME/.diskyignore`.

`--reversible` renames a folder into `~/.Trash`. It is a rename, so it only works on
the volume that holds your home folder, and nothing is freed until you empty the
Trash. On Linux that folder is one no file manager reads. Whether Finder's "Put Back"
works on it has not been tested; moving it back by hand works.

## Get a given amount of space free: `plan --free`, then `apply`

`disky plan --free 30G` lists what to remove to get 30 GiB free, and removes
nothing. The number is the free space you *want*, not the amount to free. A plan
is data, not permission: `disky apply plan.json` checks everything again on the
disk, and refuses a plan with a step it would not have listed itself, one older than
7 days, or one made on another machine or home folder.

```bash
disky plan --free 30G --out plan.json   # goal plan; exit 8 if the goal is out of reach
disky apply plan.json                   # dry run: every check, nothing removed
disky apply plan.json --apply           # remove, stop at the goal, write a receipt
```

```text
$ disky apply ~/plan.json --apply
disky apply — plan /home/me/plan.json (afde1ddc613d), made on my-laptop, just now
Goal: 10.01 GiB free wanted on the volume of /home/me/work; free before: 10 GiB
  removed      /home/me/work/svc/target  expected 8.59 MiB · free space +8.59 MiB
               back with: cargo build
  removed      /home/me/work/web/node_modules  expected 3.82 MiB · free space +3.82 MiB
               back with: npm ci
2 step(s): 2 removed
Free space: 10 GiB → 10.02 GiB (wanted 10.01 GiB): goal reached
Expected to free 12.41 MiB (measured on each folder just before it went); free space moved by +12.36 MiB, which also changes for …
Receipt: /home/me/.local/share/disky/receipts/apply-20261224T071048059Z-afde1ddc.jsonl
```

The receipt is a JSON Lines file with one line per step. The space it reports is
measured on the disk (hard links count once; APFS clones count only what nothing
else shares) but stays an estimate: APFS and Time Machine snapshots, open files and
compression are not seen, and neither are Linux reflinks (btrfs, xfs, zfs).
Full plan and dry-run output: [docs/guide.md](docs/guide.md#free-a-given-amount-of-space).

## Check a copy before you delete the original: `verify`

Copy tools that skip folders by name (`build`, `dist`, `target`) can leave out
files that git tracks. `disky verify ORIGINAL COPY` compares both folders entry
by entry, including every file's content, and only reads. Exit 0 means complete and
equal, 9 means not (or not fully checked).

```text
$ disky verify ~/work/vendored ~/backup-vendored
NOT EQUAL: the copy is missing or changes 3 entries of the original, 2 of them tracked by git.
original: /home/me/work/vendored (33 files, 20 folders, 0 links, 0 special, 1.93 MiB)
copy:     /home/me/backup-vendored (31 files, 18 folders, 0 links, 0 special, 1003.70 KiB)
git: 4 files tracked in 1 repository; 2 missing or different in the copy

Missing or different in the copy (1):
  missing in copy          node_modules/ (2 files, 976.57 KiB): the original has this folder; the copy does not
```

Not compared: modification times, ownership, extended attributes, ACLs, permission
bits other than "executable", and paths that other tools write inside files.

## Keep free space above a limit: `guard`

```bash
disky guard                    # free space against the limit (default 15 GiB); exit 7 when low
disky guard threshold 20G      # save a new limit
disky guard hooks init         # write five starter hooks (plain scripts you can edit)
disky guard run                # dry run: what each hook would free
disky guard run --apply        # run the hooks until free space is above the limit
```

The guard decides *when* to clean; the hooks do the work. A starter hook only picks
candidates (old Rust `target` folders, idle `node_modules` and virtualenvs, the
default sccache and bun caches) and hands them to `disky cleanup`, so they pass
the checks above; the pnpm and uv hooks call those tools' own `prune`. Hooks
delete for good, not to the Trash. A hook you edited is yours and runs as written.

## Use disky from Rust

`disky::sdk` does what `plan`, `apply` and `verify` do, and the command line calls
the same functions: one way to remove a folder, every check before each removal.
A dry run is the default; a real run is spelled out. The library never prints,
exits or reads the command line.

```rust
let plan = sdk::plan_paths(&PathsOptions::new([&modules]).home(&home))?;
let options = ApplyOptions::new("plan.json").home(&home);
let _ = sdk::apply(&options)?;                          // dry run: the default
let applied = sdk::apply(&options.mode(Mode::Delete))?; // a real run
```

`cargo run --example plan_and_apply` runs the whole thing in a temporary folder.
`disky::sdk` and the JSON formats (`disky schema --plan | --receipt | --verify`)
are the stable part; every other module can change in any release.
Docs: [docs.rs/disky](https://docs.rs/disky/latest/disky/sdk/).

## Compared with other tools

Checked on **2026-12-24** against the newest release of each: ncdu 2.9.2, dust 1.2.8,
dua 3.2.0, gdu 6.0.0, czkawka 12.0.2 (command line) and Mole 1.78.0, and against disky
0.12.0 (this code, unreleased). **Read in each project's documentation and source at
that version, not run.** "None found" means not in the README or the source files searched.

| | disky | [ncdu][ncdu] | [dust][dust] | [dua][dua] | [gdu][gdu] | [czkawka][czkawka] | [Mole][mole] |
|---|---|---|---|---|---|---|---|
| Runs on | macOS, Linux | POSIX systems | Linux, macOS, Windows | Linux, macOS, Windows | Linux, macOS, Windows | Linux, macOS, Windows, more | macOS (other branches: Linux, Windows) |
| Browse sizes in the terminal | yes | yes | prints a tree | yes (`dua i`) | yes (also a web page) | no: finds duplicates, empty files, … | yes (`mo analyze`) |
| Save a scan and compare two | yes: `scan`, `diff`, SQL | save and reload (JSON); no compare | no | yes: `dua diff` of saved scans | save and reload (JSON, database); no compare | no | no |
| JSON output | every command | the scan (`-o`) | the tree (`-j`) | none found | the scan (`-o`) | result files | `mo analyze --json` |
| Deletes from inside the tool | `cleanup`, `apply`, `guard` | yes | no | yes | yes | yes | yes |
| Moves to Trash | `--reversible` (`~/.Trash`; see limits) | via `--delete-command 'gio trash --'` | n/a | yes | yes (`D`) | yes (`--move-to-trash`) | `analyze`: yes; `clean`, `purge`: permanent |
| Finds folders a tool can rebuild | yes: `cleanup`, `plan`; removes them only with evidence on the disk | no | no | yes: `dua clean` offers `node_modules`, Python caches and others | yes, web page only: colours them as safe or "review first", with a user exclude list; never deletes by itself | no | yes: `mo purge`, `mo clean` |
| Checks before it deletes | git-tracked files, running processes, links to other volumes, ignore files, evidence that a tool rebuilds it | asks to confirm; read-only mode | n/a | multi-step marking before it deletes; `dua clean` only offers folders with no tracked files, skips any holding `.git` and excluded paths | asks to confirm; `--no-delete` | `--dry-run`, exclude lists | protected paths and symlink checks, whitelist, confirmation, `--dry-run`; skips caches of running apps and open files (incomplete downloads); `purge`: protects Git-tracked files, nested repos, deploy keys, recent activity |
| Counts shared space when estimating what a delete frees | hard links, APFS clones (not Linux reflinks) | hard links | hard links; APFS clones with `--shared-blocks` | APFS clones with `--deduplicate-apfs-clones` | hard links; reflinks and APFS clones with `--exclusive-size` | n/a | none found |

Sources: [ncdu man page][ncdu-man] and [README][ncdu] · [dust][dust] · [dua][dua]
and [options][dua-opts] · [gdu][gdu] · [czkawka][czkawka] and [CLI options][czkawka-cli] ·
[Mole][mole], [its security design][mole-design] and [audit][mole-audit].

Where the others are better:

- **Speed.** Nobody has measured disky against them on a large tree. The one
  measurement in this repository ([`metrics/competitors-latest.json`](metrics/competitors-latest.json),
  from `scripts/bench-competitors.sh`: 10,000 files, 5 runs, 2026-05-22) has disky
  slowest of five: 47.9 ms against 22.1 (dust), 19.2 (gdu), 14.7 (dua) and 10.9 (`du`).
  disky also writes a database in that run and the others only print. Nothing here
  supports a claim about millions of files.
- **Platforms and install.** dust, dua and gdu run on Windows and ship binaries and
  packages; disky is built from source.
- **Interactive use.** ncdu, dua and gdu are mature for browsing and deleting by hand.
  gdu's web page also covers downloaded models, toolchains and app caches, which disky never lists.
  Mole cleans system caches, uninstalls apps and monitors the system, which disky does not, and
  logs all its cleanups (`mo history`); in disky only `apply` writes a receipt.
- **Duplicates.** czkawka finds duplicate and empty files; disky does not.
- **Age.** disky's cleanup checks are new: 0.11.0 deleted folders it should have kept.

What disky offers that none of them document: a plan that stops at a free-space goal
(`plan --free`), a `query` command for SQL on a saved scan, and a byte-for-byte
check of a copy (`verify`).

## Output for scripts and agents

`--format text|json|ndjson` on every query command (JSON by default when piped:
`{schema_version, kind, records}`). Errors go to stderr as
[RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) problem details with a stable
`type`; `disky schema` describes every command, record and error.

| Exit | Meaning |
|---|---|
| 0 / 1 | ok / other error |
| 2 / 3 / 4 | usage error or plan refused / I/O or permission error / not found |
| 5 | `scan` stopped with Ctrl-C; the snapshot is kept and marked partial |
| 6 | another run holds the lock |
| 7 | `guard`: free space is below the limit |
| 8 | `plan --free`: the goal cannot be reached |
| 9 | `verify`: the copy is not complete and equal, or could not be fully checked |

7, 8 and 9 are states, not errors: the report is on stdout and stderr is empty.
Commands chain through `disky filter`, for example
`disky top --format json | disky filter --where "size > 1GB AND ext = 'log'"`.
The MCP server was removed in 0.10.0; the command line is the only interface. A
guided `/disky` skill for Claude Code is in [`claude-skill/disky`](claude-skill/disky/SKILL.md).

## Known limits

- Space numbers are estimates. APFS and Time Machine snapshots, open files and
  compression are not seen, and neither are Linux reflinks.
- "In use" sees only processes you may inspect; another user's process looks free
  unless you run as root (the output counts them as `not_inspected`).
- Run by hand on Linux; the macOS parts (APFS clones, `~/.Trash`, libproc, the
  `o` key of the browser) are covered by CI tests but have not been tried by hand.
- `.diskyignore` matching ignores case and does not normalise Unicode.

## Contributing and license

See [CONTRIBUTING.md](CONTRIBUTING.md). Quick loop:
`cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test`. Tests run
the binary in throwaway home folders and must never touch your real `$HOME`.

Dual-licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

[ncdu]: https://code.blicky.net/yorhel/ncdu/src/tag/v2.9.2/README.md
[ncdu-man]: https://dev.yorhel.nl/ncdu/man
[dust]: https://github.com/bootandy/dust/blob/v1.2.8/README.md
[dua]: https://github.com/Byron/dua-cli/blob/v3.2.0/README.md
[dua-opts]: https://github.com/Byron/dua-cli/blob/v3.2.0/src/options.rs
[gdu]: https://github.com/dundee/gdu/blob/v6.0.0/README.md
[czkawka]: https://github.com/qarmin/czkawka/blob/12.0.2/README.md
[czkawka-cli]: https://github.com/qarmin/czkawka/blob/12.0.2/czkawka_cli/src/commands.rs
[mole]: https://github.com/tw93/Mole/blob/V1.78.0/README.md
[mole-design]: https://github.com/tw93/Mole/blob/V1.78.0/docs/SECURITY_DESIGN.md
[mole-audit]: https://github.com/tw93/Mole/blob/V1.78.0/SECURITY_AUDIT.md
