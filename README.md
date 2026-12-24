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
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

**Which version is this?** This page describes the code on `main`, which is
version 0.12.0 and has not been released. The newest version on crates.io is
0.11.0. Everything under [What is new since 0.11.0](#what-is-new-since-0110) is
missing from it.

---

## Install

```bash
cargo install disky                                  # newest version on crates.io (0.11.0, see the warning above)
cargo install --git https://github.com/biliboss/disky   # the code on main
```

- There are no pre-built binaries for current versions. The only release with
  attached files is v0.1.0, which is very old; do not use it.
- There is no Homebrew formula (the `biliboss/homebrew-tap` repository does not exist).
- Building needs Rust 1.88 or newer: the newest requirement among the
  dependencies built on Linux is 1.88 (I could not check the macOS-only ones), and no
  older compiler is tested. DuckDB is compiled from source, so the first build takes a while.
- Tested in CI on macOS (`macos-latest`) and Linux (`ubuntu-latest`). Windows is not supported.

## Quick start

Every command below was run in a throwaway home folder. Paths in the output are
shown as `/home/me`; the progress spinner of `scan` is left out and long lines
are cut where they end in `…`. Nothing else was edited.

```text
$ disky scan ~/work
Done: 89 entries → /home/me/.local/share/disky/2026-12-24_08-10.db
```

```text
$ disky list
2026-12-24_08-10           1.76 MiB /home/me/.local/share/disky/2026-12-24_08-10.db
```

Snapshots are DuckDB files, named by the minute (`YYYY-MM-DD_HH-MM`). They are
in `~/Library/Application Support/disky/` on macOS and `~/.local/share/disky/`
on Linux. A second scan in the same minute gets the next free minute and never
replaces the first one.

```bash
disky                              # open the terminal browser (see "Browser keys")
disky top --physical               # biggest files
disky dirs --physical              # biggest folders
disky ext                          # space by file extension
disky find "*.log"                 # find by glob
disky stats --physical             # totals
disky free                         # free space of the volume holding $HOME, no scan needed
disky query "select count(*) from files" --format json   # any SQL on the snapshot
```

```text
$ disky top --physical --limit 4
PATH                                                                                     SIZE
----------------------------------------------------------------------------------------------
/home/me/work/svc/target/debug/svc                                               7.63 MiB
/home/me/work/web/node_modules/left-pad/index.js                                 3.82 MiB
/home/me/work/precious/node_modules/p/a.js                                       2.86 MiB
/home/me/work/notes/node_modules/x/data.js                                       1.91 MiB
```

`--physical` counts the blocks a file takes on disk instead of the size it
claims. They differ a lot for sparse files (a virtual-machine disk image can claim
8 TB and use 13 GB), so use `--physical` when the question is "what can I get back".

### What changed since the last scan?

Scan twice, then compare:

```text
$ disky diff @latest~1 @latest
KIND           SIZE A       SIZE B              Δ  PATH
--------------------------------------------------------------------------------
removed      1.91 MiB          0 B      -1.91 MiB  /home/me/work/notes/node_modules/x/data.js
added             0 B     1.91 MiB      +1.91 MiB  /home/me/work/web/export.log
grew         7.63 MiB     8.58 MiB    +976.56 KiB  /home/me/work/svc/target/debug/svc
```

`disky diff A B` takes `@latest`, `@latest~1`, a snapshot ID or a path.
`disky growth --over-n 5` fits a line through the last 5 snapshots, and
`disky predict` estimates when the disk fills. Both need snapshots taken over
days or weeks; I only had three taken minutes apart, where `growth --over-n 5`
says it needs 5 snapshots and `predict` reports no growth.

## What is new since 0.11.0

Short version: `cleanup` now checks every folder before it touches it, there are
commands to plan and carry out "free me N GB" and to check a copy, a guard keeps
free space above a limit, and there is a Rust library. The full list is in the
[changelog](CHANGELOG.md).

### Clean up folders that a tool can rebuild, safely

```bash
disky cleanup --snapshot @latest                      # list only; deletes nothing
disky cleanup --snapshot @latest --apply              # delete what is listed
disky cleanup --snapshot @latest --apply --reversible # move to ~/.Trash instead
disky cleanup --path ~/work/app/node_modules          # look at one folder now, no snapshot
```

`cleanup` looks for folders with names such as `node_modules` and `target`. A
name is not enough: for each one it reads what is on disk, and removes it only
if something shows that a tool puts it back. Everything else is *kept*, and the
output says why:

```text
$ disky cleanup --snapshot @latest
CATEGORY               SIZE        FREES      FILES  PATH
--------------------------------------------------------------------------------
target             8.58 MiB     8.59 MiB          2  /home/me/work/svc/target
               rebuilt: `cargo build` puts it back (beside it: Cargo.toml; inside it: .rustc_info.json; `car …
node_modules       3.81 MiB     3.82 MiB          2  /home/me/work/web/node_modules
               rebuilt: `npm ci` puts it back (beside it: package.json, package-lock.json; inside it: .packa …
node_modules     976.57 KiB      984 KiB          2  /home/me/work/api/node_modules
               rebuilt: `npm ci` puts it back (beside it: package.json, package-lock.json; inside it: .packa …

KEPT — 3 path(s) left alone, not counted below:
--------------------------------------------------------------------------------
excluded  /home/me/work/precious/node_modules
    /home/me/work/precious/node_modules is inside /home/me/work/precious, which matches the pattern "preciou …
git_tracked  /home/me/work/vendored/node_modules
    2 files are tracked by git in /home/me/work/vendored (for example node_modules/.package-lock.json); dele …
unknown_origin  /home/me/work/notes/node_modules
    nothing on disk shows that a tool rebuilds it, so it may hold work nothing recreates. Looked for: npm: n …
    label:     unknown
```

(The long "rebuilt: … puts it back" lines were shortened; they name the files
that were found. Run it yourself to see them.)

What gets kept, and the name of the reason in the JSON:

| Kept because | Reason |
|---|---|
| Git tracks a file inside it, or a repository lives inside it | `git_tracked` (`git_unknown` if git cannot answer) |
| A running process has a file open there, runs from there, or maps a file from there | `in_use` (`in_use_unknown` if it cannot be read) |
| It matches a line of a `.diskyignore` file, or `--exclude` | `excluded` |
| It, or a symlink on the way to it, points to another volume, or it is itself a symlink | `link_to_other_volume`, `path_is_link` |
| Nothing shows that a tool rebuilds it | `unknown_origin` |
| It holds something no tool recreates (a `.env`, a database, a key, a `.pyc` with no source) | `not_rebuildable` |
| It changed between the listing and the delete | `changed_since_listing` |

The same checks run again on the disk right before each folder is removed.
A `.diskyignore` line is a folder name (any folder whose name contains it is
left alone) or an absolute path, with no globs; `--exclude` takes the same. disky
reads these files from the scan root up to `$HOME` (and from each folder
between the root and a candidate), plus `$HOME/.diskyignore`.

What counts as "a tool rebuilds it" is a short list in
[`src/rebuild_rules.toml`](src/rebuild_rules.toml): npm (`node_modules` with a
lockfile), Cargo and Maven (`target`), Gradle (`build`), Python virtual
environments made by uv, poetry, pdm, pipenv or pip, and `__pycache__`. A
folder is only "rebuilt" if the tool's own clean command would empty all of it.
So `dist`, `.next`, `.pytest_cache`, pnpm and yarn folders, and CMake `build`
folders are always kept as `unknown_origin`: disky cannot tell them from hand-made work.

`--reversible` renames the folder into `~/.Trash` as `<name>-<unix seconds>-<nanoseconds>`:

```text
$ disky cleanup --snapshot @latest --apply --reversible
Moved 1 path(s) to the Trash. Nothing is freed until the Trash is emptied; then about 984 KiB comes back (measured right before each move).
$ ls ~/.Trash
node_modules-1798096248-479305658
```

Nothing is freed until you empty the Trash. It is a rename, so it only works on
the volume that holds your home folder. On Linux, `~/.Trash` is just a folder
that no file manager reads. I could not test on macOS whether Finder's "Put Back"
works on a renamed folder; moving the folder back by hand works.

### Free a given amount of space: `plan --free`, then `apply`

`disky plan --free 30G` answers "what should I remove to get 30 GiB free?"
without removing anything. Note that the number is the free space you *want*,
not the amount to free. The throwaway volume below has 10.0 GiB free, so asking
for 10255M means about 10 MiB more:

```text
$ disky plan --free 10255M --snapshot @latest --out ~/plan.json
Goal: 10.01 GiB free on the volume of /home/me/work (the free space WANTED, not the amount to free)
Free now: 10 GiB of 23.52 GiB. Needed: 10.5 MiB more.
Candidates from snapshot /home/me/.local/share/disky/2026-12-24_08-11.db, scanned just now (2026-12-24 07:10 UTC). Folders may have changed since; e …
Note: a snapshot does not record the folders the scan could not read, so candidates there are not in it and more space may be there than this plan c …

Steps, in this order (+ is what a step adds after the steps before it):
  1. /home/me/work/svc/target
       +8.59 MiB  total 8.59 MiB  rebuild: cargo build
  2. /home/me/work/web/node_modules
       +3.82 MiB  total 12.41 MiB  rebuild: npm ci

Expected free after these steps: 10.02 GiB (10.01 GiB wanted): GOAL REACHED.

Left out (they passed every check, but are not steps):
  goal_reached: 1 folder(s) not needed, the goal is reached without them; they would free about 984 KiB more

Kept (3 left alone because a check refused them):
  excluded: 1
      /home/me/work/precious/node_modules: /home/me/work/precious/node_modules is inside /home/me/work/precious, which matches the pattern "precious …
  git_tracked: 1
      /home/me/work/vendored/node_modules: 2 files are tracked by git in /home/me/work/vendored (for example node_modules/.package-lock.json); delet …
  unknown_origin: 1
      /home/me/work/notes/node_modules: nothing on disk shows that a tool rebuilds it, so it may hold work nothing recreates. Looked for: npm: no pa …

An estimate, never a promise: APFS and Time Machine snapshots, open files, compression and Linux reflinks (btrfs, xfs) are not seen, so the free spa …
Nothing was deleted or moved. A plan is data, not permission: whatever acts on it must check everything again on the disk.
The plan was also written to /home/me/plan.json (JSON; `disky schema --plan` describes it).
```

The plan was also written to `plan.json`. It is data, not permission: `apply`
checks everything again on the disk, and refuses a plan that was edited, is
older than 7 days (`--max-age`), or was made on another machine or home folder.

```text
$ disky apply ~/plan.json
DRY RUN: nothing is removed (add --apply to remove) — plan /home/me/plan.json (afde1ddc613d), made on vmi3750114, just now
Goal: 10.01 GiB free wanted on the volume of /home/me/work; free before: 10 GiB (a real run stops as soon as the goal is reached, so it may remove fewer folders)
  would remove /home/me/work/svc/target  expected 8.59 MiB
               back with: cargo build
  would remove /home/me/work/web/node_modules  expected 3.82 MiB
               back with: npm ci
2 step(s): 2 would be removed
Each number is what that folder alone is expected to free: an estimate, never a promise, and folders that share data free more together.
```

```text
$ disky apply ~/plan.json --apply
disky apply — plan /home/me/plan.json (afde1ddc613d), made on vmi3750114, just now
Goal: 10.01 GiB free wanted on the volume of /home/me/work; free before: 10 GiB
  removed      /home/me/work/svc/target  expected 8.59 MiB · free space +8.59 MiB
               back with: cargo build
  removed      /home/me/work/web/node_modules  expected 3.82 MiB · free space +3.82 MiB
               back with: npm ci
2 step(s): 2 removed
Free space: 10 GiB → 10.02 GiB (wanted 10.01 GiB): goal reached
Expected to free 12.41 MiB (measured on each folder just before it went); free space moved by +12.36 MiB, which also changes for other reasons (other programs, space given back late, snapshots).
Receipt: /home/me/.local/share/disky/receipts/apply-20261224T071048059Z-afde1ddc.jsonl
```

A real run stops as soon as the goal is reached, writes a receipt (a JSON Lines
journal, one line per step) and prints where it is. `--format json` prints the
receipt as one document. `disky schema --plan` and `disky schema --receipt` print the JSON
Schemas of both files. If the goal cannot be reached, `plan` still prints the
whole plan and exits with code 8.

Limits:

- Space numbers are measured on the disk right before each removal (hard
  links count once, and only when every link goes; APFS clones count only what
  nothing else shares), but they are an estimate. APFS and Time Machine
  snapshots, open files and compression are not seen, and neither are
  Linux reflinks (btrfs, xfs, zfs).
- `--reversible` cannot be used with a plan that has a goal: a folder in the Trash frees no space.
- A snapshot does not record the folders the scan could not read, so a plan made
  from one may miss candidates there. `disky plan --free 30G` with no snapshot walks
  the folder itself and counts the folders it could not read.

### Check a copy before you delete the original: `verify`

Copying tools that skip folders by name (`build`, `dist`, `target`) can leave out
files that git tracks. `verify` compares two folders entry by entry, including
the content of every file, and only reads:

```text
$ disky verify ~/work/vendored ~/backup-vendored
NOT EQUAL: the copy is missing or changes 3 entries of the original, 2 of them tracked by git.
original: /home/me/work/vendored (33 files, 20 folders, 0 links, 0 special, 1.93 MiB)
copy:     /home/me/backup-vendored (31 files, 18 folders, 0 links, 0 special, 1003.70 KiB)
git: 4 files tracked in 1 repository; 2 missing or different in the copy

Tracked by git and lost or unchecked in the copy (2):
  missing in copy          node_modules/.package-lock.json: tracked by git; in a folder the copy does not have
  missing in copy          node_modules/dep/a.js: tracked by git; in a folder the copy does not have

Missing or different in the copy (1):
  missing in copy          node_modules/ (2 files, 976.57 KiB): the original has this folder; the copy does not

Not compared: modification times, ownership, extended attributes, ACLs, folder permissions, file permission bits other …
[exit 9]
```

After copying the missing folder back:

```text
$ disky verify ~/work/vendored ~/backup-vendored
COMPLETE AND EQUAL: every entry of the original is in the copy; 33 files (1.93 MiB) were compared byte for byte.
original: /home/me/work/vendored (33 files, 20 folders, 0 links, 0 special, 1.93 MiB)
copy:     /home/me/backup-vendored (33 files, 20 folders, 0 links, 0 special, 1.93 MiB)
git: 4 files tracked in 1 repository; 0 missing or different in the copy

Not compared: modification times, ownership, extended attributes, ACLs, folder permissions, file permission bits other than executable, an …
```

Exit code 0 means complete and equal; 9 means not (or not fully checked). It
does not compare modification times, ownership, extended attributes, ACLs or
permission bits other than "executable", and it does not look for paths that
other tools write inside files (virtualenvs, IDE settings). Git's own pointers
into the original (a `.git` file, `objects/info/alternates`, `core.worktree`)
are checked. Details: `disky schema --verify`.

### Keep free space above a limit: `guard`

```bash
disky guard                    # free space against the limit; exit 7 when low
disky guard threshold 20G      # save the limit (default 15 GiB)
disky guard hooks init         # write five starter hooks
disky guard run                # dry run: what each hook would free
disky guard run --apply        # run the hooks until free space is back above the limit
```

```text
$ disky guard
free 10.0 / 24 GiB · LOW
[exit 7]
$ disky guard threshold 5G
5 GiB (config)
$ disky guard
free 10.0 / 24 GiB · OK
$ disky guard hooks init
10-rust-targets  created
20-deps  created
30-pnpm  created
40-uv  created
50-caches  created
hooks are in /home/me/.config/disky/hooks
```

The guard only decides *when* to clean. The work is done by hooks, plain
executable scripts in the `hooks/` folder next to `config.toml`, run in name
order. The starter hooks look for old Rust `target` folders and idle
`node_modules` and virtualenvs (not touched for 7 days, or 14 days for dependencies; under
`~/Developer` by default, edit the script to add folders), prune the pnpm and uv caches with those tools' own commands,
and remove the default sccache and bun caches. A starter hook does not delete
by itself: it picks candidates and hands them to `disky cleanup --paths-stdin0`,
so they pass the same checks as above (a folder listed in a `.diskyignore` was
kept in my test). A hook you edited is yours and runs as written.

```text
$ disky guard run
free 10.0 / 24 GiB · OK
10-rust-targets  would free 2.87 MiB
20-deps  would free 0 B
30-pnpm  would free 0 B
40-uv  would free 0 B
50-caches  would free 0 B
dry-run: nothing deleted; free would reach about 10.0 GiB. `--apply` runs the hooks
```

```text
$ disky guard run --apply --threshold 11G
free 10.0 / 24 GiB · LOW
10-rust-targets  freed 2.87 MiB
20-deps  freed 0 B
30-pnpm  freed 0 B
40-uv  freed 0 B
50-caches  freed 0 B
free 10.0 / 24 GiB · LOW
[exit 7]
```

(`--threshold 11G` makes this 10 GiB volume count as low, so the hooks run.
`10-rust-targets` found the month-old `target` folder and removed it; the others had
nothing to do. The volume stays below 11 GiB, so the exit code is 7.) Hooks delete
for good, not to the Trash. A hook can exit 75 to say "skipped, the tool is in use".
Only one `guard run` can go at a time (exit 6 for a second one).

### Use disky from Rust

The `disky` crate has a library front, `disky::sdk`, that does what `plan`,
`apply` and `verify` do. The command-line program calls the same functions, so
there is one way to remove a folder and every check still runs before each removal.
A dry run is the default; a real run has to be spelled out. The library never
prints, never exits and never reads the command line.

```rust
// excerpt: the file makes `base`, `home` and `modules` first
let plan = sdk::plan_paths(&PathsOptions::new([&modules]).home(&home))?;
fs::write(base.join("plan.json"), plan.to_json_pretty())?;
let options = ApplyOptions::new(base.join("plan.json"))
    .home(&home)
    .receipt_file(base.join("receipt.jsonl"));
let _ = sdk::apply(&options)?;                        // dry run: the default
let applied = sdk::apply(&options.mode(Mode::Delete))?; // a real run
```

This is from [`examples/plan_and_apply.rs`](examples/plan_and_apply.rs), which makes
a project in a temporary folder, plans, previews, and removes its `node_modules`.
`cargo run --example plan_and_apply` prints the receipt as JSON; this is its
`totals` part, unedited:

```text
  "totals": {
    "steps": 1,
    "outcomes": {
      "removed": 1,
      "trashed": 0,
      "partial": 0,
      "failed": 0,
      "skipped": 0,
      "not_needed": 0,
      "not_run": 0,
      "interrupted": 0,
      "would_remove": 0
    },
    "expected_freed_bytes": 1056768,
    "measured_delta_bytes": 1056768
  },
```

`disky::sdk` and the JSON formats are the stable part. Every other module is the
engine and can change in any release. From Python, Go or JavaScript, run the
CLI with `--format json` and validate with `disky schema --plan | --receipt | --verify`.
API docs: [docs.rs/disky](https://docs.rs/disky/latest/disky/sdk/).

### Known limits

- `cleanup`, `plan` and `apply` only remove folders with a known name and evidence that a tool rebuilds them (the guard's `50-caches` hook also removes the default sccache and bun caches).
- "In use" sees processes you are allowed to inspect. A folder used only by another
  user's process looks free unless you run as root; the output counts those
  processes (`not_inspected`).
- Hard links and APFS clones are counted; Linux reflinks and APFS/Time Machine
  snapshots are not. Space freed is an estimate.
- The trash is `~/.Trash` only (see above). I tested on Linux; APFS clones, the macOS
  trash, `getattrlist` and the macOS process checks run in CI on macOS (the
  tests skip when a clone cannot be made) but I did not run them by hand.
- `.diskyignore` names and paths match without regard to case, and Unicode
  normalisation is not applied.
- Hooks you write yourself are not read or checked by disky.

## Compared with other tools

Checked on **2026-12-24** against the newest release of each: ncdu 2.9.2,
dust 1.2.8, dua 3.2.0, gdu 6.0.0, czkawka 12.0.2 (command line) and Mole 1.78.0,
and against disky 0.12.0 (this code, unreleased). **Read in each project's own
documentation and source, not run.** "Not documented" means I did not find it
in the files linked below; it may exist.

| | disky | [ncdu][ncdu] | [dust][dust] | [dua][dua] | [gdu][gdu] | [czkawka][czkawka] | [Mole][mole] |
|---|---|---|---|---|---|---|---|
| Runs on | macOS, Linux | POSIX systems | Linux, macOS, Windows | Linux, macOS, Windows | Linux, macOS, Windows | Linux, macOS, Windows, more | macOS (Linux and Windows on other branches) |
| Browse sizes in the terminal | yes | yes | prints a tree | yes (`dua i`) | yes (also a web page) | no: finds duplicates, empty files, etc. | yes (`mo analyze`) |
| Save a scan and compare two | yes: `scan`, `diff`, SQL | save and reload (JSON), no compare | no | yes: `dua diff` of two saved scans | save and reload (JSON, database), no compare | no | no |
| JSON output | every command | the scan, `-o` | the tree, `-j` | not documented | the scan, `-o` | result files | `mo analyze --json` |
| Deletes from inside the tool | `cleanup`, `apply`, `guard` | yes | no | yes | yes | yes | yes |
| Can move to Trash | `--reversible` (macOS style `~/.Trash`; see limits) | through `--delete-command 'gio trash --'` | n/a | yes | yes (`D`) | yes (`--move-to-trash`) | `analyze`: yes; `purge`, `clean`: permanent |
| Checks before it deletes | git-tracked files, running processes, links to other volumes, ignore files, evidence that a tool rebuilds it | asks to confirm | n/a | `dua clean`: skips candidates with tracked files in a git repo | not documented | `--dry-run` | `purge`: protects Git-tracked files, nested repos, deploy keys; recent activity is unselected |
| Counts shared space when estimating what a delete frees | hard links, APFS clones (not Linux reflinks) | hard links (shared column) | hard links; APFS clones with `--shared-blocks` | APFS clones with `--deduplicate-apfs-clones` | reflinks and APFS clones with `--exclusive-size` | n/a | not documented |

Sources: [ncdu man page][ncdu-man] and [README][ncdu] ·
[dust README][dust] · [dua README][dua] and [options][dua-opts] ·
[gdu README][gdu] · [czkawka README][czkawka] and [CLI options][czkawka-cli] ·
[Mole README][mole].

Where the others are better:

- **Speed.** Nobody has measured disky against them on a large tree. The one
  measurement in this repository ([`metrics/competitors-latest.json`](metrics/competitors-latest.json),
  written by `scripts/bench-competitors.sh`, 10,000 files, 5 runs, 2026-05-22) has
  disky slowest of five: 47.9 ms, against 22.1 ms for dust, 19.2 ms for gdu, 14.7 ms
  for dua and 10.9 ms for `du`. disky also writes a database in that run and the
  others only print. I did not run it again, and nothing here supports a claim
  about millions of files. If you scan once and look, any of the others is
  likely to be quicker.
- **Platforms and install.** dust, dua and gdu run on Windows and ship binaries and
  packages; disky is built from source.
- **Interactive deleting.** ncdu, dua and gdu are mature for browsing and removing by hand. Mole
  cleans system caches, uninstalls apps and watches the system, which disky does not.
- **Duplicates.** czkawka finds duplicate and empty files; disky does not.
- **Age.** disky's cleanup checks are recent (0.11.0 deleted folders it should not have;
  see the warning). The others have had longer in use.

What disky has that the rest do not list: snapshots you can query with SQL, plans
that stop at a free-space goal, a receipt for every removal, a copy checker, and
a library. Whether that matters depends on whether you clean up often or want
a tool to do it.

## Output for scripts and agents

Every query command takes `--format`:

| Flag | Behaviour |
|------|-----------|
| `--format text` (default on a terminal) | Fixed-width tables |
| `--format json` (default when piped) | `{schema_version, kind, records}` |
| `--format ndjson` | One record per line, for `jq -c` |

Errors go to stderr as [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) problem
details with a stable `type`. `disky schema` prints every command, record and
error. Exit codes:

| Code | Meaning |
|---|---|
| 0 | ok |
| 1 | other error |
| 2 | usage error, or a plan refused |
| 3 | I/O or permission error |
| 4 | snapshot or path not found |
| 5 | `scan` stopped with Ctrl-C; the snapshot is kept and marked partial |
| 6 | another run holds the lock |
| 7 | `guard`: free space is below the limit |
| 8 | `plan --free`: the goal cannot be reached |
| 9 | `verify`: the copy is not complete and equal, or could not be fully checked |

Codes 7, 8 and 9 are states, not errors: the report is on stdout and stderr is empty.

Commands chain without a new scan through `disky filter`:

```bash
disky top --format json | disky filter --where "size > 1GB AND ext = 'log'"
disky growth --format json | disky filter --where "delta_bytes > 100MB"
```

There used to be an MCP server (`disky-mcp`); it was removed in 0.10.0. The
command line is the only surface. A guided `/disky` skill for Claude Code is in
[`claude-skill/disky`](claude-skill/disky/SKILL.md).

## How it scans

`jwalk` walks the tree on all cores and records `st_size` and `st_blocks * 512`
for each entry; a writer thread inserts them into DuckDB in batches of 50,000.
Ctrl-C stops the scan, keeps what was read and marks the snapshot partial
(`disky stats` shows `partial: true`, and the exit code is 5). There is no
benchmark here that supports a speed number; see the comparison below.

## Browser keys

`disky` with no command opens the latest snapshot in a terminal browser.

| Key | Action |
|-----|--------|
| `↑↓` / `jk` | Move |
| `Enter` / `→` / `l` | Open folder |
| `←` / `h` | Go up |
| `o` | Open in Finder (runs `open`: macOS only) |
| `c` | Copy path to the clipboard |
| `e` | Write an HTML report to `/tmp/disky-report-<time>.html` |
| `r` | Rescan |
| `q` / `Esc` | Quit |

## More

```bash
disky forget --keep-last 7 --apply        # keep the newest 7 snapshots (a dry run without --apply)
disky tui --snapshot 2026-05-15_11-56     # open an older snapshot
```

Contributing: [CONTRIBUTING.md](CONTRIBUTING.md). The quick loop is
`cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test`.
Tests run the binary in throwaway home folders; they must never use your real `$HOME`.

## License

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
