//! Static JSON-Schema-ish descriptor for disky's machine-facing surface.
//! Emitted via `disky schema` so agents can bind to commands and output
//! shapes without prompt-engineering.

use serde_json::{json, Value};

use crate::cleanup::TARGETS;
use crate::keep::KeepReason;
use crate::query::SCHEMA_VERSION;
use crate::rebuild;

pub fn document() -> Value {
    json!({
        "schema_version": SCHEMA_VERSION,
        "tool": "disky",
        "version": env!("CARGO_PKG_VERSION"),
        "commands": commands(),
        "records": records(),
        "plan_schema": crate::plan::schema(),
        "receipt_schema": crate::receipt::schema(),
        "verify_schema": crate::verify::schema(),
        "errors": errors(),
        "snapshot_refs": {
            "description": "Accepted by every query command and MCP tool",
            "forms": ["@latest", "<id like 2026-05-15_11-56>", "<filesystem path>"],
        }
    })
}

fn commands() -> Value {
    json!([
        {
            "name": "scan", "args": {
                "path": "string (default '/')",
                "db": "string? (default auto-named in data dir)",
                "emit_top": "int?",
                "emit_dirs": "int?",
                "emit_ext": "int?",
                "emit_stats": "bool"
            },
            "stderr": "NDJSON {start,progress,done} when stderr piped, else spinner",
            "output": "scan_bundle when any emit_* flag is set"
        },
        { "name": "top",    "args": snapshot_with(&["limit:int=50", "min_size:int=0"]), "output": "FileRow[]" },
        { "name": "dirs",   "args": snapshot_with(&["limit:int=30"]),                   "output": "DirRow[]" },
        { "name": "ext",    "args": snapshot_with(&["limit:int=30"]),                   "output": "ExtRow[]" },
        { "name": "find",   "args": snapshot_with(&["pattern:string", "limit:int=50"]), "output": "FileRow[]" },
        { "name": "stats",  "args": snapshot_with(&["summarize:bool", "raw:bool"]),     "output": "Stats | Scalar (with --summarize) | raw u64 (with --raw)" },
        { "name": "query",  "args": snapshot_with(&["sql:string", "limit:int=1000"]),    "output": "Object[]" },
        { "name": "list",   "args": {},                                                  "output": "Snapshot[]" },
        { "name": "free",   "args": { "path": "path? — default $HOME" },                 "output": "VolumeRecord[] under kind='volume'. Record: {path, total_bytes:u64, free_bytes:u64, used_bytes:u64, used_pct:f64}. Live statvfs — no snapshot required." },
        {
            "name": "diff",
            "args": { "a": "@latest|<id>|<path>", "b": "@latest|<id>|<path>", "limit": "int=100" },
            "output": "DiffRow[]"
        },
        {
            "name": "filter",
            "args": {
                "where": "predicate string (e.g. \"size > 1GB AND ext = 'log'\")",
                "limit": "int=1000"
            },
            "input": "JSON envelope on stdin — kinds: top, find, dirs, ext, empty, old, filter, growth",
            "output": "kind='filter' envelope: {schema_version, kind, input_kind, records}"
        },
        {
            "name": "growth",
            "args": { "since": "@latest|@latest~N|<id>|<path> (default @latest~1)", "until": "@latest|<id>|<path> (default @latest)", "over": "duration? (e.g. 7d) — overrides --since", "over_n": "int? — N>=3 enables OLS fit over N most-recent snapshots (kind='growth_n')", "fill_target": "u64? — free-byte budget for projected_fill_date (only with --over-n)", "limit": "int=50" },
            "output": "Two shapes. Default (no --over-n): GrowthRow[] under kind='growth'. Records: {path, kind: grew|shrank|added|removed, size_a:u64, size_b:u64, delta_bytes:i64, rate_bytes_per_day:f64, days_between:f64}. With --over-n N: GrowthNRow[] under kind='growth_n' with envelope fields {schema_version, kind, n_snapshots, fill_target, records}. Records: {path, slope_bytes_per_day:i64, r2:f64, latest_bytes:u64, n_snapshots, sample_paths_ts:[(unix_secs:i64, bytes:u64)], projected_fill_date?:rfc3339}"
        },
        {
            "name": "churn",
            "args": { "over": "duration (default 24h)", "snapshot": "@latest|<id>|<path>", "limit": "int=50" },
            "output": "ChurnRow[] under kind='churn'. Records: {path, recent_files:u64, recent_bytes:u64, total_files:u64, total_bytes:u64, churn_score:f64 (0..1)}"
        },
        { "name": "empty", "args": snapshot_with(&["limit:int=100"]), "output": "FileRow[] under kind='empty'" },
        { "name": "old", "args": snapshot_with(&["older_than:duration", "limit:int=100"]), "output": "FileRow[] under kind='old' (older_than: 30d|2w|6mo|1y syntax)" },
        {
            "name": "forget",
            "args": {
                "keep_last": "int?",
                "keep_daily": "int?",
                "keep_weekly": "int?",
                "keep_monthly": "int?",
                "keep_yearly": "int?",
                "apply": "bool (default false — dry-run)"
            },
            "output": "forget envelope: {kind:'forget', applied:bool, kept:[KeptSnapshot], removed:[SnapshotMeta], skipped_unparseable:[string], total_removed_bytes:u64}"
        },
        {
            "name": "cleanup",
            "args": {
                "target": "string[] (comma-separated)",
                "snapshot": "@latest|<id>|<path>",
                "apply": "bool (default false — dry-run unless set)",
                "reversible": "bool (default false — with apply, trash instead of rm)",
                "exclude": "string[] (repeatable --exclude PATTERN, this run only): a part of a folder name, or an absolute path or ~/path; same syntax as a .diskyignore line. A candidate that matches, is inside a match, or holds a match is kept (reason 'excluded').",
                "path": "string[] (repeatable --path PATH): check (and with --apply remove) these folders instead of a snapshot's matches. Conflicts with --target, --snapshot, --limit and --reversible. Used by the `disky guard` starter hooks.",
                "paths_stdin0": "bool (--paths-stdin0): read the folders from stdin, separated by NUL bytes (find -print0). Same rules as --path.",
                "tool_cache": "uv|pnpm|sccache|bun (--tool-cache TOOL): with --path / --paths-stdin0, the folders are the whole cache of that tool. bun and sccache: only the tool's exact default folder under $HOME is accepted (bun ~/.bun/install/cache; sccache ~/.cache/sccache or ~/Library/Caches/Mozilla.sccache), compared as real paths; anything else is kept as unknown_origin, a name in the path is never evidence. uv and pnpm prune their own cache: --apply with them is a usage error (exit 2) and disky never removes them; without --apply it checks and measures the folder (JSON has measure_only) and does not verify that the folder is the tool's cache. A repository inside a uv or pnpm cache is the tool's own; every other check applies.",
                "raw": "bool (--raw): with --path / --paths-stdin0, print only the bytes freed (or that would be) as an integer on stdout; each kept folder goes to stderr as `kept <reason> <path>: <detail>`, each failed one as `failed <path>: <error>`.",
                "plan": "path? (--plan FILE): also write the plan of this dry run to FILE, which must not exist (a plan never replaces a file). Conflicts with --apply and --reversible. The output on stdout is unchanged. Works with a snapshot and with --path / --paths-stdin0; with --tool-cache uv|pnpm it is a usage error (disky never removes those caches, so there is nothing to plan). The JSON Schema is `plan_schema` in this document, or `disky schema --plan` alone. A plan is DATA, never permission: `disky apply PLAN` carries one out, and it and whatever else reads a plan back must treat it as untrusted (Plan::parse in the library refuses an unknown major version, unknown fields other than x_*, repeated keys, NUL bytes, relative or non-plain paths, totals that do not match) and run every check again on the disk right before touching anything. `bytes` in a plan says its own basis in `bytes_basis`: `snapshot_logical` (sizes recorded in the snapshot, st_size) for a snapshot run, `measured_on_disk` (allocated blocks, measured when the plan was made) for --path; neither says how much space comes back: that is `expected_freed_bytes`, on every step (freed if only that step goes) and in `totals` (freed if all the steps go; not the sum of the steps, null when unknown), measured on the disk when the plan was made, an estimate and never a promise (see the cleanup output). A name with U+FFFD (what a name that is not valid text becomes) is never a step and is flagged `path_lossy` in `kept`."
            },
            "output": "cleanup envelope: {kind:'cleanup', applied:bool, removed:[string], records:[CleanupHit], kept:[Kept], not_inspected:NotInspectedCount, summary:[CategorySummary], total_bytes:u64, expected_freed_bytes:u64|null, to_trash?:true}. `bytes` (and `total_bytes`) is what the files CLAIM: for a snapshot run the sizes recorded in the snapshot (`st_size`), for --path the disk blocks measured now; it is NOT the space a delete gives back. `expected_freed_bytes` is: on every record, on every `summary` row and at the top of the envelope. It is measured on the disk when listing, for the candidates only (never during `scan`), links not followed: a sparse file counts the blocks it takes, a hard link counts once and only when every link is inside what is removed, an APFS clone (macOS) counts only what no other file shares and the data itself once, when the last clone goes (`getattrlist` ATTR_CMNEXT_PRIVATESIZE / CLONEID / CLONE_REFCNT). **A record's number is what frees if only that folder goes; the top-level `expected_freed_bytes` is what frees if all the listed folders go; a `summary` row is what frees if all the folders of that category go.** With clones or hard links shared between folders the records do not add up to the total (two folders with clones of one 1 GB file: about 0 each, 1 GB together). It is an estimate, never a promise: local APFS / Time Machine snapshots, open files, compression and Linux reflinks (btrfs, xfs) are not seen, and a changed clone keeps sharing its unchanged part with its source. `null` means it could not be measured (never 0 for that; the top-level number is null when any record is, and also on macOS before 14 when a folder holds data shared with clones that cannot be counted there: no clone refcount before macOS 14, so the rows are exact but the total is unknown). Records are sorted by it, biggest first (unknown ones last, by `bytes`), and so are `summary` rows; `--limit` still counts candidates in order of the claimed size, then the listed ones are sorted. With --apply the number of each record is measured right before that removal, after the ones before it, and the top-level number is those added up: what the run freed (with --reversible the folders go to the Trash, `to_trash` is true and nothing is freed until the Trash is emptied). `kept` lists paths cleanup left alone (never deleted, never moved, not counted in `summary` or `total_bytes`); dispatch on `Kept.reason`. `--limit` counts `records` only. Every candidate is named by its folder name AND judged by what is on disk: only a folder labelled `rebuilt` is ever deleted or moved. Each `records` entry carries `label` ('rebuilt'), `rebuild_command` (the command that puts it back, text for people, never run) and `evidence` (what was found: lockfile, marker file). A candidate without evidence is not a record: it is in `kept` with reason `unknown_origin` and `label:'unknown'` (the detail says what was looked for; `--target` does not change this), and one that holds something no tool rebuilds is kept as `not_rebuildable` with `label:'gone_for_ever'`. `build` and `dist` inside a git repository are also kept as `unknown_origin` when git neither tracks nor ignores files in them (work not yet committed); git ignoring a folder is never evidence by itself. The rules (`rebuild_rules`) are embedded in the program, never read from scanned folders. The label is judged when listed and again, on disk at the real path, right before each delete or move (both `--apply` modes). Each path is checked when listed and again right before it is deleted or moved. The checks run in this order: links first (`link_to_other_volume`, `path_is_link`, `unresolvable`, `changed_since_listing`), then git (`git_tracked`: at least one file under the path is in the index of the git repository that contains it and still on disk, staged-but-uncommitted included, or a git repository (`.git` folder or file, bare repository) lives inside the path, since its commits may exist nowhere else; the detail says how many tracked files, one example and which repository, or which nested repository. The folder name is matched by the disk, not by letter case, so a folder tracked as `Build/a.js` but called `build` on a case-insensitive volume is still `git_tracked`. `git_unknown`: git could not tell, e.g. a `.git` exists above but git is not installed, the repository is broken or refused (dubious ownership), git timed out, or the path is inside a `.git` folder or a bare repository), then whether a process uses the path (`in_use`: a process has a file open, its working directory, its executable or a mapped file inside it; `in_use_unknown`: that could not be determined, e.g. the process table could not be read in time). Listing asks git once per repository for the candidates it looks at, and reads the process table once for all candidates; each delete or move (both `--apply` modes) asks git and reads the process table again for that path. `in_use`, `in_use_unknown`, `git_tracked` and `git_unknown` are all kept, never deleted. `not_inspected` counts processes that refused to be inspected (permission): `own` are the current user's (a folder used only by such a process is not seen as in use; the human output warns once), `other` are other users' (expected without root; only counted). Both are 0 when no candidate needed the process table. Run as root to inspect everything. --format ndjson prints the `records` lines, then the `kept` lines (told apart by their `reason` field). With --path / --paths-stdin0 the folders given are the candidates (no snapshot is read): the same checks run in the same order, and `.diskyignore` is read from each folder up to HOME (HOME must be set); relative paths are kept as `relative_path`, a path that does not exist as `unresolvable`. `records[].bytes` is the disk blocks the folder takes (a file linked from outside the folder not counted), measured when listing and again right before the removal; `records[].expected_freed_bytes` is what that frees. `--raw` prints the honest number: the top-level `expected_freed_bytes` (when it is null, what could be measured), never the claimed size; the guard hooks report it as freed. A removal that fails does not stop the others: the envelope gets a `failed` array [{path, error, bytes_removed, expected_freed_bytes}] (`bytes_removed` is the blocks that went before it stopped, `expected_freed_bytes` what that freed or null), `--raw` adds the latter to what it prints, and the exit code is 3. Folders named in `.diskyignore` files (the scan root and every folder up to HOME, plus $HOME/.diskyignore, plus the ones between the scan root and each candidate) and by --exclude are kept, never deleted. A file's rules look below its own folder; names and paths match without case; name patterns look at folders only, a path pattern may name a file. A relative path in an old snapshot is kept as `relative_path`: scan again. An ignore file at the scan root, above it or in HOME that cannot be read, or a line that is a glob, a negation or a relative path, stops cleanup with an error (exit 3 / 2) before anything is deleted; one between the scan root and a candidate keeps the candidates under it (`unresolvable`) and the run goes on.",
            "kept_reasons": KeepReason::ALL.iter().map(|r| r.as_str()).collect::<Vec<_>>(),
            "labels": rebuild::labels_json(),
            "rebuild_rules": rebuild::rules_json(),
            "targets": TARGETS.iter().map(|(n, b)| json!({"name": n, "basenames": b})).collect::<Vec<_>>()
        },
        {
            "name": "plan",
            "args": {
                "free": "size (--free SIZE, required; units G, GiB, M, MiB, binary): the free space WANTED on the volume, NOT the amount to free. With 637 MiB free and `--free 30G` the plan looks for about 29.4 GiB. Already at or above it: an empty plan, exit 0.",
                "root": "path? (--root DIR): look in DIR for candidates right now, writing nothing (default $HOME). The volume that holds DIR is the volume of the goal. Conflicts with --snapshot.",
                "snapshot": "@latest|<id>|<path>? (--snapshot REF): take the candidates from a snapshot instead; its scan root is the volume of the goal and the plan says how old it is. Read only. There is no limit: every candidate is accounted for. Every space number is measured now, not read from the snapshot.",
                "target": "string[] (comma-separated, default all)",
                "exclude": "string[] (repeatable --exclude PATTERN, this run only), same as cleanup; .diskyignore files are read as in cleanup",
                "out": "path? (--out FILE): also write the plan (JSON) to FILE, which must not exist (never replaces a file or follows a link). The only thing `plan` writes: on a full disk choose a file on another volume; when the volume has less free space than the plan needs, nothing is written and the error says how many bytes it needs (exit 3)."
            },
            "output": "The plan itself (kind='plan', see `plan_schema`) with --format json; one line with ndjson; short text otherwise. `plan` never deletes (it has no --apply): a plan is data, not permission; `disky apply PLAN` runs one, checking every folder again. Candidates are the folders `cleanup` would list, through the same checks (links, exclusions, labels, git, processes); the volume is the one holding the folder searched or the snapshot's scan root, and a candidate on another volume is never a step: it is in `left_out` with reason `other_volume`. Steps are chosen by what each adds after the steps before it (hard links and APFS clones handled): the tightest single folder that reaches the goal, else the biggest first. `steps` are in the order to do them, each with `adds_expected_freed_bytes` and `running_expected_freed_bytes`; the plan stops at the goal. `left_out` holds what passed every check but is not a step (`goal_reached`, `adds_nothing`, `unknown_space`, `other_volume`); `kept` holds what a check refused. A folder whose space could not be measured never counts. `goal` says free_now, wanted, needed, expected_free_after, reached, shortfall. Exit 0: goal reached or already met. Exit 8: out of reach (the plan is still printed; stderr empty). An estimate, never a promise."
        },
        {
            "name": "apply",
            "args": {
                "plan": "path (positional): a plan from `disky plan --free` or `disky cleanup --plan`. Read once (at most 32 MiB, a regular file only), parsed strictly, untrusted. Refused whole with exit 2, before anything is touched, when any step is not something disky would list itself: a name that is not a cleanup target, a protected place, `$HOME`, `/`, a folder holding the plan, the folder the plan was made from, nested steps, a relative path or `..`, an unknown field, a plan made on another host or for another $HOME (or by a disky that does not record it), a plan older than --max-age or dated in the future.",
                "apply": "bool (--apply): remove the folders. Without it the command is a DRY RUN: every check runs, nothing is removed, no receipt is written, exit 0. Never asks anything.",
                "reversible": "bool (--reversible, needs --apply): move to ~/.Trash like `cleanup --reversible`; the receipt says `removal: trash`. A usage error with a goal plan (the Trash frees no space).",
                "receipt": "path? (--receipt FILE, needs --apply): where to write the receipt. Must not exist (never replaced, no link followed), its folder must exist, and it may not be inside a folder the plan removes. Default: `receipts/apply-<time>-<plan sha8>.jsonl` next to the snapshots. If the receipt cannot be written or its room cannot be reserved, nothing is removed (exit 3).",
                "exclude": "string[] (repeatable --exclude PATTERN): keep more, as in cleanup; the plan's own `exclusions` are applied too and can only add to what is kept.",
                "max_age": "duration (--max-age, default 7d): refuse a plan older than this. A snapshot plan is as old as its scan."
            },
            "output": "The receipt (kind='receipt', see `receipt_schema` or `disky schema --receipt`) with --format json; one line with ndjson; a short text otherwise. Every step goes through the SAME live checks as `cleanup` right before its removal (links, exclusions, labels, git, processes, protected places, grown a lot, another rebuild command than the plan says) and is skipped with a `reason` when one fails; a skipped, failed or partial step never stops the others. `rebuild_command` is shown, never run. A goal plan reads free space before each step and stops when the goal is reached (the rest: `not_needed`). The receipt is a JSON Lines file written as it goes: `step_started` is flushed BEFORE each removal, so a run killed at any point leaves a file that says which folder was being removed. Free space before/after each step is what the file system said, never a verdict. One run at a time per $HOME (a second exits 6). Exit 0: done; 2: plan refused or usage; 3: a step failed or was partial, or the receipt could not be written (the run stops, stderr says where); 4: plan not found; 6: another run in progress; 8: a goal plan missed its goal (a state: the receipt is on stdout, stderr empty)."
        },
        {
            "name": "verify",
            "args": {
                "original": "path (positional): the folder that was copied.",
                "copy": "path (positional): the copy to check. Neither folder may be the other or inside the other (also through links, letter case and bind mounts, as far as device and inode show it): exit 2.",
                "threads": "int? (--threads N): threads reading and comparing files; default the CPUs, at most 8. One pool for the whole run."
            },
            "output": "The report (kind='verify', see `verify_schema` or `disky schema --verify`) with --format json; one line with ndjson; text otherwise (the answer in one line, then the git-tracked losses, then the rest; each list capped with the true count, the JSON never capped). Read only: nothing is written, repaired or deleted in either folder, and git is asked the way `cleanup` asks it (no repository config can run a program, the index is never refreshed). Every entry of the original is compared with the copy's: present, same type, same size, same content byte for byte (streamed, constant memory, stopping at the first difference; equal size and mtime are not proof), same executable bit, same link target. Names, .gitignore and .diskyignore have no effect. Extra entries in the copy are information and do not fail. Files tracked by git in the original are counted and listed first (`git`); a file tracked but already absent from the original is listed apart (the copy did not lose it). Never silent: anything unreadable on either side, a file that changed while being read, or git failing while a .git exists makes `verdict` `unverified`, never `equal`. Links are not followed (targets are compared); a link in the copy that leads back into the original, and an entry of the copy that is the original's own (hard link, bind mount), are `different`. Fifos, sockets and devices are never opened. Names the copy's volume equates (letter case, Unicode NFC/NFD) are found by the volume itself (`name_differs`); two original names the copy cannot keep apart are `name_collision_in_copy`. mtime, ownership, xattrs, ACLs and folder permissions are not compared (`not_compared`). Exit 0: complete and equal. Exit 9 (not-verified, a state: stderr empty): `different` or `unverified`. Exit 2: bad arguments, the same folder, or one inside the other; 3: i/o; 4: a folder not found. It says nothing about what to do with the original."
        },
        {
            "name": "guard",
            "args": { "threshold": "size? (e.g. 20G, 512MiB) — overrides the saved threshold for this run only; accepted by every guard command" },
            "output": "kind='guard' record {free_bytes:u64, total_bytes:u64, threshold_bytes:u64, low:bool}. Read-only. Exit 0 at or above the threshold, exit 7 (low-space, a state: stderr stays empty) below it. All guard commands: --format ndjson prints one bare record per line."
        },
        {
            "name": "guard threshold",
            "args": { "value": "size? (G, GiB, M, MiB) — saves it to config.toml [guard] threshold", "reset": "bool — back to the 15 GiB default" },
            "output": "kind='guard-threshold' record {threshold_bytes:u64, threshold:string, source:default|config|override}. With no value it shows the one this run uses (--threshold gives source=override). Bad unit exits 2; saving or resetting together with --threshold exits 2."
        },
        {
            "name": "guard run",
            "args": { "apply": "bool (default false — dry-run: each hook measures, nothing is deleted)" },
            "output": "kind='guard-run' envelope {applied, threshold_bytes, total_bytes, free_before_bytes, free_after_bytes, ok, records}. Records: {hook, status: freed|would-free|skipped|refused|failed|timed-out|not-needed, bytes:u64?, detail?}. `refused`: the hook file is an unedited copy of an older starter (it deleted by name and age, without the checks of `disky cleanup`) and is not run, in a dry run or with --apply; the detail says how to replace it. An edited hook is the person's own and runs. Every hook gets `DISKY_BIN`, the path of the disky that runs the guard; the starter hooks call it as `disky cleanup --path/--paths-stdin0`. Hooks run in name order and stop once free >= threshold (apply only). Exit 7 when an applied run still ends below the threshold, 6 when another run holds the lock, 3 when the config folder is missing or a broken link."
        },
        {
            "name": "guard hooks",
            "args": { "init": "subcommand — write the 5 starter hooks, never overwriting yours" },
            "output": "kind='guard-hooks' records {name, path, status: ok|not-executable|missing-interpreter|old-starter, detail?} in run order; kind='guard-hooks-init' records {hook, created:bool, old_starter?:true} for init (`old_starter` on a kept file that is an unedited older starter; init never rewrites a hook)."
        }
    ])
}

fn snapshot_with(extras: &[&str]) -> Value {
    let mut m = serde_json::Map::new();
    m.insert(
        "snapshot".into(),
        Value::String("@latest|<id>|<path>".into()),
    );
    for e in extras {
        if let Some((k, v)) = e.split_once(':') {
            m.insert(k.into(), Value::String(v.into()));
        }
    }
    Value::Object(m)
}

fn records() -> Value {
    json!({
        "FileRow":    { "path": "string", "size": "u64", "ext": "string?", "mtime": "string? (RFC3339 UTC)" },
        "files_table": { "columns": "path, name, ext, size, physical_size, mtime, is_dir, depth", "note": "physical_size = st_blocks*512 on Unix; differs wildly from size for APFS sparse files (e.g. OrbStack data.img: 8.8TB logical vs 13GB physical)" },
        "DirRow":     { "path": "string", "total_size": "u64" },
        "ExtRow":     { "ext": "string", "files": "u64", "total_size": "u64" },
        "Stats":      {
            "files": "u64", "dirs": "u64", "total_bytes": "u64",
            "largest_bytes": "u64", "avg_bytes": "u64",
            "partial": "bool",
            "scan_root": "string?", "scan_duration_s": "i64?", "scanned_at": "string? (RFC3339 UTC)"
        },
        "Scalar":     { "bytes": "u64", "files": "u64" },
        "Snapshot":   { "path": "string", "id": "string?", "bytes": "u64" },
        "CleanupHit":      { "category": "string", "path": "string", "bytes": "u64 (what the files claim; see the cleanup output)", "files": "u64", "expected_freed_bytes": "u64|null (freed if only this folder goes; null: could not be measured)", "label": "string (always 'rebuilt': only those are listed as records)", "rebuild_command": "string (what puts it back; text for people, never run by disky)", "evidence": "string (what was found on disk)", "link": "string? (outermost symlink on the way to path, same volume only)", "real_path": "string? (where path really is; present with link)" },
        "Receipt": { "note": "see `receipt_schema` (JSON Schema, draft 2020-12) in this document or `disky schema --receipt`. The FILE is JSON Lines (begin, step_started, step_finished, end); `--format json` prints and a reader folds it into one document: kind='receipt', format_version, disky_version, dry_run, complete, started_at, ended_at?, host, home?, plan {path, sha256, size_bytes, created_at, disky_version}, receipt_path?, removal (delete|trash), goal?, free_before_bytes?, free_after_bytes?, goal_reached?, shortfall_bytes?, stopped?, totals {steps, outcomes, expected_freed_bytes, measured_delta_bytes}, steps (outcome removed|trashed|partial|failed|skipped|not_needed|not_run|interrupted|would_remove, reason?, detail?, free_before_bytes, free_after_bytes, measured_delta_bytes, expected_freed_bytes, settle, rebuild_command)." },
        "Verify": { "note": "see `verify_schema` (JSON Schema, draft 2020-12) in this document or `disky schema --verify`. Top level: kind='verify', format_version, disky_version, verdict (equal|different|unverified), complete, original, copy, compared, not_compared, summary, git {status, repositories, tracked_files, tracked_different, tracked_unverified, tracked_absent_in_original, problems}, totals, findings (Finding {path, path_lossy, path_hex?, kind, class, entry?, tracked, detail, inside?})." },
        "Plan": { "note": "see `plan_schema` (JSON Schema, draft 2020-12) in this document or `disky schema --plan`. Top level: kind='plan', format_version (MAJOR.MINOR), created_at, disky_version, source (a walk source also says unreadable_folders and unreadable_examples: folders it could not read), bytes_basis, goal? and left_out? (both or neither: only `disky plan --free` writes them), exclusions, steps (CleanupHit + why; with a goal also adds_expected_freed_bytes and running_expected_freed_bytes), kept (Kept + path_lossy), not_inspected, totals {steps, files, bytes, expected_freed_bytes}." },
        "NotInspectedCount": { "own": "u64 (processes of the current user that refused inspection)", "other": "u64 (other users' processes that refused; also counts ones whose owner is unknown)" },
        "Kept":            { "path": "string", "reason": "link_to_other_volume|path_is_link|unresolvable|changed_since_listing|relative_path|excluded|in_use|in_use_unknown|git_tracked|git_unknown|unknown_origin|not_rebuildable", "detail": "string (for in_use: names up to 3 processes with pid, then 'and N more'; for unknown_origin: what was looked for)", "label": "string? (unknown_origin: 'unknown'; not_rebuildable: 'gone_for_ever')", "link": "string? (the symlink on the way to path)", "real_path": "string? (where path really is)", "volume": "string? (mount point of the volume holding real_path)", "pattern": "string? (excluded: the pattern as written)", "source": "string? (excluded: the .diskyignore file, or --exclude)" },
        "CategorySummary": { "category": "string", "paths": "u64", "bytes": "u64", "files": "u64", "expected_freed_bytes": "u64|null (freed if all the folders of the category go)" },
        "DiffRow":    { "path": "string", "kind": "added|removed|grew|shrank", "size_a": "u64", "size_b": "u64", "delta": "i64" },
        "GrowthRow":  { "path": "string", "kind": "grew|shrank|added|removed", "size_a": "u64", "size_b": "u64", "delta_bytes": "i64", "rate_bytes_per_day": "f64", "days_between": "f64" },
        "ChurnRow":   { "path": "string", "recent_files": "u64", "recent_bytes": "u64", "total_files": "u64", "total_bytes": "u64", "churn_score": "f64 (0..1)" },
        "envelope":   { "schema_version": "u32", "kind": "string", "records": "T[]" },
        "error":      { "schema_version": "u32", "type": "string (URI)", "title": "string", "status": "i32", "detail": "string", "retryable": "bool", "instance": "string (per-error UUID, RFC 9457 instance)" }
    })
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    #[test]
    fn document_top_level_keys_are_stable() {
        let doc = document();
        assert_eq!(doc["tool"], "disky");
        assert_eq!(doc["schema_version"], SCHEMA_VERSION);
        assert!(doc["commands"].is_array());
        assert!(doc["records"].is_object());
        assert!(doc["errors"].is_array());
        assert!(doc["snapshot_refs"]["forms"].is_array());
    }

    #[test]
    fn every_exit_code_has_schema_entry() {
        let doc = document();
        let codes: std::collections::HashSet<i64> = doc["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["code"].as_i64().unwrap())
            .collect();
        // ExitCode 0..=9 inclusive
        for c in 0..=9 {
            assert!(codes.contains(&c), "missing error code {} in schema", c);
        }
    }

    #[test]
    fn cleanup_lists_every_keep_reason() {
        let doc = document();
        let cleanup = doc["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "cleanup")
            .unwrap();
        assert_eq!(
            cleanup["kept_reasons"].as_array().unwrap().len(),
            KeepReason::ALL.len()
        );
    }

    #[test]
    fn record_shapes_include_core_types() {
        let doc = document();
        let records = &doc["records"];
        for name in [
            "FileRow",
            "ExtRow",
            "DirRow",
            "Stats",
            "CleanupHit",
            "Kept",
            "NotInspectedCount",
            "DiffRow",
        ] {
            assert!(records[name].is_object(), "missing record {}", name);
        }
    }
}

fn errors() -> Value {
    json!([
        { "code": 0, "slug": "ok",           "type": "https://disky.dev/errors/ok",           "retryable": false },
        { "code": 1, "slug": "generic",      "type": "https://disky.dev/errors/generic",      "retryable": false },
        { "code": 2, "slug": "usage",        "type": "https://disky.dev/errors/usage",        "retryable": false },
        { "code": 3, "slug": "io",           "type": "https://disky.dev/errors/io",           "retryable": true  },
        { "code": 4, "slug": "not-found",    "type": "https://disky.dev/errors/not-found",    "retryable": false },
        { "code": 5, "slug": "partial-scan", "type": "https://disky.dev/errors/partial-scan", "retryable": false },
        { "code": 6, "slug": "lock-held",    "type": "https://disky.dev/errors/lock-held",    "retryable": true  },
        { "code": 7, "slug": "low-space",    "type": "https://disky.dev/errors/low-space",    "retryable": false, "state": true, "note": "a state, not an error: `disky guard` prints its output on stdout and leaves stderr empty (no problem-details payload); dispatch on the exit code or the guard record's `low` field" },
        { "code": 8, "slug": "out-of-reach", "type": "https://disky.dev/errors/out-of-reach", "retryable": false, "state": true, "note": "a state, not an error: `disky plan --free` prints the plan on stdout (goal.reached is false, goal.shortfall_bytes says by how much) and leaves stderr empty; `disky apply` of a goal plan prints its receipt (goal_reached is false, shortfall_bytes says by how much) and leaves stderr empty. Exit 0 means the goal is reached by the plan or already met; 8 means it is not reachable with what disky may remove." },
        { "code": 9, "slug": "not-verified", "type": "https://disky.dev/errors/not-verified", "retryable": false, "state": true, "note": "a state, not an error: `disky verify ORIGINAL COPY` prints its report on stdout (`verdict` is `different` or `unverified`) and leaves stderr empty. Exit 0 means the copy is complete and byte for byte equal; 9 means it was not shown to be: something is missing or different in the copy, or something could not be checked. Dispatch on the exit code or on `verdict`." }
    ])
}
