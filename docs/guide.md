# disky guide: real output

Longer examples for the [README](../README.md). Every command here was run
with disky 0.13.0 on Linux in a throwaway home folder made for this purpose.
Paths are shown as `/home/me`, the machine name is replaced with `my-laptop`, the
progress spinner of `scan` is left out, and long lines are cut where they end in `…`.
Nothing else was edited. The numbers (sizes, times, free space) are from that run.

## Scan and look

```text
$ disky scan ~/work
Done: 89 entries → /home/me/.local/share/disky/2026-12-24_08-10.db
```

```text
$ disky list
2026-12-24_08-10           1.76 MiB /home/me/.local/share/disky/2026-12-24_08-10.db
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

Snapshots are DuckDB files named by the minute (`YYYY-MM-DD_HH-MM`), in
`~/Library/Application Support/disky/` on macOS and `~/.local/share/disky/` on Linux.
A second scan in the same minute takes the next free minute; a file you name with
`--db` is rebuilt.

`disky growth --over-n 5` and `disky predict` need snapshots taken over days. On three
snapshots taken minutes apart, `growth --over-n 5` says it needs 5, and `predict`
reports no growth.

## Compare two snapshots

```text
$ disky diff @latest~1 @latest
KIND           SIZE A       SIZE B              Δ  PATH
--------------------------------------------------------------------------------
removed      1.91 MiB          0 B      -1.91 MiB  /home/me/work/notes/node_modules/x/data.js
added             0 B     1.91 MiB      +1.91 MiB  /home/me/work/web/export.log
grew         7.63 MiB     8.58 MiB    +976.56 KiB  /home/me/work/svc/target/debug/svc
```

`disky diff A B` takes `@latest`, `@latest~1`, a snapshot ID or a path.

## Clean up folders a tool can rebuild

The long "rebuilt: … puts it back" lines name the files that were found; they are
cut here.

```text
$ disky cleanup --snapshot @latest
CATEGORY               SIZE        FREES      FILES  PATH
--------------------------------------------------------------------------------
target             8.58 MiB     8.59 MiB          2  /home/me/work/svc/target
               rebuilt: `cargo build` puts it back (beside it: Cargo.toml; inside it: .rustc_info.json; `cargo clean` also empti …
node_modules       3.81 MiB     3.82 MiB          2  /home/me/work/web/node_modules
               rebuilt: `npm ci` puts it back (beside it: package.json, package-lock.json; inside it: .package-lock.json; `npm c …
node_modules     976.57 KiB      984 KiB          2  /home/me/work/api/node_modules
               rebuilt: `npm ci` puts it back (beside it: package.json, package-lock.json; inside it: .package-lock.json; `npm c …

KEPT — 3 path(s) left alone, not counted below:
--------------------------------------------------------------------------------
excluded  /home/me/work/precious/node_modules
    /home/me/work/precious/node_modules is inside /home/me/work/precious, which matches the pattern "precious" from /home/me/wor …
git_tracked  /home/me/work/vendored/node_modules
    2 files are tracked by git in /home/me/work/vendored (for example node_modules/.package-lock.json); deleting it would delete …
unknown_origin  /home/me/work/notes/node_modules
    nothing on disk shows that a tool rebuilds it, so it may hold work nothing recreates. Looked for: npm: no package.json besid …
    label:     unknown
```

`--reversible` moves a folder to `~/.Trash` as `<name>-<unix seconds>-<nanoseconds>`:

```text
$ disky cleanup --snapshot @latest --apply --reversible
Moved 1 path(s) to the Trash. Nothing is freed until the Trash is emptied; then about 984 KiB comes back (measured right before each move).
$ ls ~/.Trash
node_modules-1798096248-479305658
```

## Free a given amount of space

The throwaway volume has 10.0 GiB free, so asking for 10255M means about 10 MiB more.

```text
$ disky plan --free 10255M --snapshot @latest --out ~/plan.json
Goal: 10.01 GiB free on the volume of /home/me/work (the free space WANTED, not the amount to free)
Free now: 10 GiB of 23.52 GiB. Needed: 10.5 MiB more.
Candidates from snapshot /home/me/.local/share/disky/2026-12-24_08-11.db, scanned just now (2026-12-24 07:10 UTC). Folders may have changed since; every space number be …
Note: a snapshot does not record the folders the scan could not read, so candidates there are not in it and more space may be there than this plan counts.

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
      /home/me/work/precious/node_modules: /home/me/work/precious/node_modules is inside /home/me/work/precious, which matches the pattern "precious" from /home/me/work …
  git_tracked: 1
      /home/me/work/vendored/node_modules: 2 files are tracked by git in /home/me/work/vendored (for example node_modules/.package-lock.json); deleting it would delete …
  unknown_origin: 1
      /home/me/work/notes/node_modules: nothing on disk shows that a tool rebuilds it, so it may hold work nothing recreates. Looked for: npm: no package.json beside it

An estimate, never a promise: APFS and Time Machine snapshots, open files, compression and Linux reflinks (btrfs, xfs) are not seen, so the free space may end up differ …
Nothing was deleted or moved. A plan is data, not permission: whatever acts on it must check everything again on the disk.
The plan was also written to /home/me/plan.json (JSON; `disky schema --plan` describes it).
```

The plan is also in `plan.json`. A dry run of it:

```text
$ disky apply ~/plan.json
DRY RUN: nothing is removed (add --apply to remove) — plan /home/me/plan.json (afde1ddc613d), made on my-laptop, just now
Goal: 10.01 GiB free wanted on the volume of /home/me/work; free before: 10 GiB (a real run stops as soon as the goal is reached, so it may remove fewer folders)
  would remove /home/me/work/svc/target  expected 8.59 MiB
               back with: cargo build
  would remove /home/me/work/web/node_modules  expected 3.82 MiB
               back with: npm ci
2 step(s): 2 would be removed
Each number is what that folder alone is expected to free: an estimate, never a promise, and folders that share data free more together.
```

A real run:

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
Expected to free 12.41 MiB (measured on each folder just before it went); free space moved by +12.36 MiB, which also changes for other reasons (other programs, space given back late, snapshots).
Receipt: /home/me/.local/share/disky/receipts/apply-20261224T071048059Z-afde1ddc.jsonl
```

A real run stops as soon as the goal is reached. `--format json` prints the receipt as
one document; `disky schema --plan` and `disky schema --receipt` print the JSON Schemas.
If the goal cannot be reached, `plan` still prints the whole plan and exits with code 8.
`--reversible` cannot be used with a plan that has a goal: a folder in the Trash frees no space.
A snapshot does not record the folders its scan could not read, so a plan made from one may
miss candidates there; `plan --free` with no snapshot walks the folder itself and counts the
folders it could not read.

## Check a copy

A copy that lost a folder git tracks:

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

Not compared: modification times, ownership, extended attributes, ACLs, folder permissions, file permission bits other than exec …
[exit 9]
```

After copying the folder back:

```text
$ disky verify ~/work/vendored ~/backup-vendored
COMPLETE AND EQUAL: every entry of the original is in the copy; 33 files (1.93 MiB) were compared byte for byte.
original: /home/me/work/vendored (33 files, 20 folders, 0 links, 0 special, 1.93 MiB)
copy:     /home/me/backup-vendored (33 files, 20 folders, 0 links, 0 special, 1.93 MiB)
git: 4 files tracked in 1 repository; 0 missing or different in the copy

Not compared: modification times, ownership, extended attributes, ACLs, folder permissions, file permission bits other than executable, and paths wr …
```

`verify` also checks git's own pointers in the copy (a `.git` file, `objects/info/alternates`,
`core.worktree`) that lead back into the original. Pointers that other tools write
(virtualenvs, IDE settings) are not looked for. Details: `disky schema --verify`.

## Guard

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

Dry run, then a real run with a limit this 10 GiB volume cannot reach, so every hook runs:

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

`10-rust-targets` found the month-old `target` folder and removed it; the others
had nothing to do. The volume stays below 11 GiB, so the exit code is 7. Hooks run in
name order, get `DISKY_APPLY=1` when they should delete, print the bytes freed as their last
line, and exit 75 to say "skipped, the tool is in use". A hook still running after 120 s is
stopped, and only one `guard run` goes at a time (exit 6 for a second). The starter hooks
look under `~/Developer` and for folders idle for 7 days (Rust) or 14 days (dependencies);
edit the scripts to change that. A project listed in a `.diskyignore` is skipped by the
starter hooks, because they ask `disky cleanup` before deleting.

## Rust library

`examples/plan_and_apply.rs` makes a project in a temporary folder, plans, previews and
removes its `node_modules`:

```rust
let plan = sdk::plan_paths(&PathsOptions::new([&modules]).home(&home))?;
fs::write(base.join("plan.json"), plan.to_json_pretty())?;
let options = ApplyOptions::new(base.join("plan.json"))
    .home(&home)
    .receipt_file(base.join("receipt.jsonl"));
let _ = sdk::apply(&options)?;                          // dry run: the default
let applied = sdk::apply(&options.mode(Mode::Delete))?; // a real run
```

`cargo run --example plan_and_apply` prints the receipt as JSON; its `totals` part, unedited:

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

A plan is data, never permission: `apply` refuses a plan with a step it would not have listed
itself, and checks each folder again (links, `.diskyignore`, git, running processes, evidence
that a tool rebuilds it). `disky::sdk` and the JSON formats are the stable part. From Python,
Go or JavaScript, run the CLI with `--format json` and validate with
`disky schema --plan | --receipt | --verify`.

## Browser keys

`disky` with no command opens the latest snapshot.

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

## Snapshots and retention

```bash
disky forget --keep-last 7 --apply        # keep the newest 7 snapshots (a dry run without --apply)
disky tui --snapshot 2026-05-15_11-56     # open an older snapshot
```

## How it scans

`jwalk` walks the tree on all cores and records `st_size` and `st_blocks * 512` for each
entry; a writer thread inserts them into DuckDB in batches of 50,000. Ctrl-C stops the scan,
keeps what was read and marks the snapshot partial (`disky stats` shows `partial: true`, and
the exit code is 5). There is no benchmark that supports a speed number; the README
says what is known.
