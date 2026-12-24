use clap::{Parser, Subcommand, ValueEnum};

use disky::render::Format;

#[derive(Parser)]
#[command(name = "disky", about = "Fast macOS disk analyzer", version)]
pub struct Cli {
    /// Output format. Auto = JSON when stdout is piped, text on a TTY.
    #[arg(long, value_enum, global = true)]
    pub format: Option<FormatArg>,

    /// Use physical disk usage (st_blocks * 512) instead of logical size
    /// (st_size). Critical for APFS sparse files — OrbStack disk images
    /// report 8.8 TB logical on a 256 GB SSD; physical shows ~13 GB.
    /// Applies to top, dirs, ext, stats. Falls back to logical when
    /// physical isn't captured (older snapshots, non-Unix scans).
    #[arg(long, global = true)]
    pub physical: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum FormatArg {
    Text,
    Json,
    Ndjson,
}

impl From<FormatArg> for Format {
    fn from(f: FormatArg) -> Self {
        match f {
            FormatArg::Text => Format::Text,
            FormatArg::Json => Format::Json,
            FormatArg::Ndjson => Format::Ndjson,
        }
    }
}

/// Tools whose whole cache `disky cleanup --tool-cache` accepts.
#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum ToolCacheArg {
    Uv,
    Pnpm,
    Sccache,
    Bun,
}

impl From<ToolCacheArg> for disky::cleanup_paths::ToolCache {
    fn from(t: ToolCacheArg) -> Self {
        match t {
            ToolCacheArg::Uv => Self::Uv,
            ToolCacheArg::Pnpm => Self::Pnpm,
            ToolCacheArg::Sccache => Self::Sccache,
            ToolCacheArg::Bun => Self::Bun,
        }
    }
}

/// Snapshot reference accepted by every query subcommand: `@latest`, a
/// snapshot ID (`2026-05-15_11-56`), or a filesystem path.
const SNAPSHOT_HELP: &str = "Snapshot to query: @latest, an ID, or a path";

#[derive(Subcommand)]
pub enum Command {
    /// Scan a directory and store results
    Scan {
        /// Path to scan
        #[arg(default_value = "/")]
        path: String,

        /// Output DuckDB file path (default: auto-named in data dir)
        #[arg(short, long)]
        db: Option<String>,

        /// Also emit the top N largest files in the result (cuts a round-trip
        /// for agents — avoids needing a separate `disky top` call).
        #[arg(long, value_name = "N")]
        emit_top: Option<usize>,

        /// Also emit the top N directories by aggregated size.
        #[arg(long, value_name = "N")]
        emit_dirs: Option<usize>,

        /// Also emit the top N extensions by total size.
        #[arg(long, value_name = "N")]
        emit_ext: Option<usize>,

        /// Also emit overall stats (root, totals, duration). Implied by any
        /// other `--emit-*` flag.
        #[arg(long, default_value_t = false)]
        emit_stats: bool,
    },

    /// Show largest files
    Top {
        #[arg(short, long, default_value = "@latest", help = SNAPSHOT_HELP)]
        snapshot: String,
        #[arg(short, long, default_value_t = 50)]
        limit: usize,
        /// Minimum size in bytes
        #[arg(short, long, default_value_t = 0)]
        min_size: u64,
    },

    /// Show disk usage by extension
    Ext {
        #[arg(short, long, default_value = "@latest", help = SNAPSHOT_HELP)]
        snapshot: String,
        #[arg(short, long, default_value_t = 30)]
        limit: usize,
    },

    /// Show top directories by size
    Dirs {
        #[arg(short, long, default_value = "@latest", help = SNAPSHOT_HELP)]
        snapshot: String,
        #[arg(short, long, default_value_t = 30)]
        limit: usize,
    },

    /// Find files matching pattern
    Find {
        /// Glob pattern (e.g. "*.log")
        pattern: String,
        #[arg(short, long, default_value = "@latest", help = SNAPSHOT_HELP)]
        snapshot: String,
        #[arg(short, long, default_value_t = 50)]
        limit: usize,
    },

    /// Show overall disk stats
    Stats {
        #[arg(short, long, default_value = "@latest", help = SNAPSHOT_HELP)]
        snapshot: String,
        /// Emit minimal scalar envelope `{kind:"scalar", records:[{bytes,files}]}`.
        /// Cuts tokens for agents that only need totals.
        #[arg(long)]
        summarize: bool,
        /// Print only the bare total-bytes integer to stdout (overrides --format).
        /// Implies --summarize.
        #[arg(long)]
        raw: bool,
    },

    /// Run an arbitrary SQL query against a snapshot
    Query {
        /// SQL — references the `files` table (`path, name, ext, size, mtime, is_dir, depth`)
        sql: String,
        #[arg(short, long, default_value = "@latest", help = SNAPSHOT_HELP)]
        snapshot: String,
        /// Cap on returned rows
        #[arg(short, long, default_value_t = 1000)]
        limit: usize,
    },

    /// Find well-known disk-hoggy directories (node_modules, target, …).
    /// Defaults to dry-run; pass `--apply` to delete.
    Cleanup {
        /// Comma-separated target categories (default: all known)
        #[arg(short, long, value_delimiter = ',')]
        target: Vec<String>,
        #[arg(short, long, default_value = "@latest", help = SNAPSHOT_HELP)]
        snapshot: String,
        #[arg(short, long, default_value_t = 100)]
        limit: usize,
        /// Actually delete the listed paths (default: dry-run)
        #[arg(long, default_value_t = false)]
        apply: bool,
        /// With `--apply`, move paths to ~/.Trash instead of permanently
        /// deleting them so they can be restored.
        #[arg(long, default_value_t = false)]
        reversible: bool,
        /// Leave alone a folder whose name contains PATTERN, or a folder
        /// given as an absolute path or `~/…`, for this run only. Anything
        /// that is, is inside, or holds a matching folder is kept. Same
        /// syntax as a `.diskyignore` line. Repeat the flag for more.
        #[arg(long, value_name = "PATTERN")]
        exclude: Vec<String>,
        /// Check (and with `--apply` remove) this folder instead of a
        /// snapshot's matches. Repeat for more. Same checks, same order, same
        /// JSON as a snapshot run; `.diskyignore` is read from each folder up
        /// to $HOME. Used by the `disky guard` starter hooks.
        #[arg(
            long = "path",
            value_name = "PATH",
            conflicts_with_all = ["target", "snapshot", "limit", "reversible"]
        )]
        path: Vec<String>,
        /// With `--path` style input: read the folders from stdin, separated
        /// by NUL bytes (`find -print0`, `printf '%s\0'`).
        #[arg(
            long,
            conflicts_with_all = ["target", "snapshot", "limit", "reversible"]
        )]
        paths_stdin0: bool,
        /// The folders are the whole cache of this tool. `bun` and `sccache`:
        /// only the tool's documented default folder under $HOME is accepted
        /// (bun: ~/.bun/install/cache; sccache: ~/.cache/sccache or
        /// ~/Library/Caches/Mozilla.sccache), compared as real paths. `uv` and
        /// `pnpm` prune their own cache: with them disky only checks and
        /// measures, and `--apply` is a usage error. Every other check
        /// applies. Needs `--path` or `--paths-stdin0`.
        #[arg(long, value_enum, value_name = "TOOL")]
        tool_cache: Option<ToolCacheArg>,
        /// Print only the bytes freed (or that would be) as an integer; each
        /// kept folder goes to stderr as `kept <reason> <path>: <detail>`.
        /// For shell scripts. Needs `--path` or `--paths-stdin0`.
        #[arg(long)]
        raw: bool,
        /// Also write a plan to FILE: a JSON document with the folders that
        /// passed every check (`steps`), the paths left alone and why
        /// (`kept`), the exclusions in force and the totals. The file must
        /// not exist yet. A plan is data, not permission: nothing runs it, and
        /// whatever reads it must check everything again. Dry run only. See
        /// `disky schema --plan`.
        #[arg(long, value_name = "FILE", conflicts_with_all = ["apply", "reversible"])]
        plan: Option<String>,
    },

    /// Plan how to get a volume to a free-space goal: `disky plan --free 30G`
    /// means "I want about 30 GiB FREE on this volume" (the free space wanted,
    /// NOT the amount to free). Prints the folders to remove, in order, with
    /// the space each adds, stopping at the goal, what was left alone and why,
    /// and by how much the goal is missed if it cannot be reached. Deletes
    /// nothing and has no `--apply`. Exit 0: goal reached (or already met);
    /// exit 8: out of reach (the plan is still printed).
    Plan {
        /// Free space WANTED on the volume, like `30G` or `512MiB` (units G,
        /// GiB, M, MiB; G and M are binary). Not the amount to free: with 5 GiB
        /// free and `--free 30G` the plan looks for about 25 GiB.
        #[arg(long, value_name = "SIZE")]
        free: String,
        /// Folder to look in for candidates, right now, storing nothing (the
        /// volume that holds it is the volume of the goal). Default: $HOME.
        /// Writes nothing, so it works on a nearly full disk.
        #[arg(long, value_name = "DIR", conflicts_with = "snapshot")]
        root: Option<String>,
        /// Take the candidates from a snapshot instead (@latest, an ID or a
        /// path); its scan root is the volume of the goal. The plan says how
        /// old it is. Every space number is still measured now.
        #[arg(short, long, value_name = "REF", help = SNAPSHOT_HELP)]
        snapshot: Option<String>,
        /// Comma-separated target categories (default: all known)
        #[arg(short, long, value_delimiter = ',')]
        target: Vec<String>,
        /// Leave alone a folder whose name contains PATTERN, or a folder
        /// given as an absolute path or `~/…`, for this run only. Same syntax
        /// as a `.diskyignore` line. Repeat the flag for more.
        #[arg(long, value_name = "PATTERN")]
        exclude: Vec<String>,
        /// Also write the plan to FILE as JSON. The file must not exist yet
        /// (a plan never replaces a file or follows a link). On a full disk,
        /// choose a file on another volume. See `disky schema --plan`.
        #[arg(long, value_name = "FILE")]
        out: Option<String>,
    },

    /// Carry out a plan written by `disky plan --free` or `disky cleanup
    /// --plan`, and write a receipt. With no `--apply` it is a dry run: every
    /// check runs and it prints what would go, removing nothing. A plan is
    /// data, never permission: each folder goes through the same checks as
    /// `disky cleanup` (links, `.diskyignore`, what a tool rebuilds, git,
    /// processes) right before it is removed, and a folder that changed since
    /// the plan is skipped with a reason. Never asks anything. Exit 0: done;
    /// 8: a goal plan missed its goal (the report says by how much); 3: a step
    /// failed or the receipt could not be written; 2: the plan was refused.
    /// See `disky schema --receipt`.
    Apply {
        /// The plan file (JSON, read once, at most 32 MiB).
        plan: String,
        /// Remove the folders (default: dry run).
        #[arg(long, default_value_t = false)]
        apply: bool,
        /// With `--apply`, move folders to ~/.Trash instead of removing them
        /// for good (as `cleanup --reversible`). Not with a goal plan: the
        /// Trash frees no space.
        #[arg(long, default_value_t = false, requires = "apply")]
        reversible: bool,
        /// Write the receipt to FILE (never replaces a file, never inside a
        /// folder the plan removes). Default: a new file in
        /// `receipts/` next to the snapshots. On a nearly full disk, choose a
        /// file on another volume.
        #[arg(long, value_name = "FILE", requires = "apply")]
        receipt: Option<String>,
        /// Also leave alone a folder matching PATTERN, for this run only (as
        /// `cleanup --exclude`), on top of the plan's own exclusions.
        #[arg(long, value_name = "PATTERN")]
        exclude: Vec<String>,
        /// Refuse a plan older than this (like `7d`, `48h`; counted from the
        /// older of the plan and, for a snapshot, its scan).
        #[arg(long, value_name = "AGE", default_value = "7d")]
        max_age: String,
    },

    /// Check a copy against its original, entry by entry and byte by byte,
    /// before trusting it: `disky verify ORIGINAL COPY`. Reports what is
    /// missing or different in the copy (git-tracked files first), what could
    /// not be read, and what the copy has extra. Read only: it never writes,
    /// repairs or deletes anything in either folder. Names, `.gitignore` and
    /// `.diskyignore` have no effect. Exit 0 only when the copy is complete
    /// and equal; exit 9 when it is not shown to be (the report is still
    /// printed). It does not say what to do with the original. See
    /// `disky schema --verify`.
    Verify {
        /// The folder that was copied.
        original: String,
        /// The copy to check.
        copy: String,
        /// Threads reading and comparing files (default: the CPUs, at most 8).
        #[arg(long, value_name = "N", default_value_t = 0)]
        threads: usize,
    },

    /// Keep free disk space above a threshold. With no subcommand, show the
    /// state: `free 10.6 / 228 GiB · LOW`. Exit 0 at or above the threshold,
    /// exit 7 below it. Read-only: it never deletes.
    Guard {
        /// Threshold for this run only, like `20G` or `512MiB` (units G,
        /// GiB, M, MiB). Default: the saved threshold, else 15 GiB.
        #[arg(long, global = true, value_name = "SIZE")]
        threshold: Option<String>,
        #[command(subcommand)]
        action: Option<GuardAction>,
    },

    /// Diff two snapshots — added / removed / grew / shrank files
    Diff {
        /// Snapshot A (the "before"). Accepts @latest, ID, or path.
        a: String,
        /// Snapshot B (the "after"). Accepts @latest, ID, or path.
        b: String,
        #[arg(short, long, default_value_t = 100)]
        limit: usize,
    },

    /// Emit a JSON descriptor of every command, record shape, and error type
    Schema {
        /// Print only the JSON Schema of a plan (`disky cleanup --plan`), for
        /// a validator.
        #[arg(long)]
        plan: bool,
        /// Print only the JSON Schema of a receipt (`disky apply`), for a
        /// validator.
        #[arg(long, conflicts_with = "plan")]
        receipt: bool,
        /// Print only the JSON Schema of the report of `disky verify`, for a
        /// validator.
        #[arg(long, conflicts_with_all = ["plan", "receipt"])]
        verify: bool,
    },

    /// Open interactive TUI (default when no subcommand given)
    Tui {
        /// Snapshot to load (default: @latest)
        #[arg(short, long)]
        snapshot: Option<String>,
    },

    /// List available snapshots
    List,

    /// Filter records from a prior disky JSON envelope (stdin) by a
    /// simple predicate. Composes with any command that emits records.
    ///
    /// Example: `disky top --format json | disky filter --where "size > 1GB"`
    ///
    /// Supported fields: size (u64), ext (str), name (str), path (str).
    /// Supported ops: =, !=, >, <, >=, <=, LIKE.
    /// Literals: integers (with optional KB/MB/GB/TB suffix) or quoted
    /// strings. Chain with AND. Mutually exclusive with `--snapshot`.
    Filter {
        /// Predicate string. Example: `size > 1GB AND ext = 'log'`.
        #[arg(long = "where")]
        where_: Option<String>,
        /// Cap records returned (after filtering).
        #[arg(short, long, default_value_t = 1000)]
        limit: usize,
    },

    /// Per-directory growth between two snapshots. Default compares
    /// `@latest` against `@latest~1` so agents see "what grew since the
    /// previous scan". Rate is bytes/day computed from snapshot timestamps.
    /// Pass `--over <DURATION>` to auto-pick the oldest snapshot within
    /// the window (e.g. `--over 7d`).
    Growth {
        /// Earlier snapshot. Accepts @latest, @latest~N, ID, or path.
        #[arg(long, default_value = "@latest~1")]
        since: String,
        /// Later snapshot (default @latest).
        #[arg(long, default_value = "@latest")]
        until: String,
        /// Auto-pick oldest snapshot whose age >= this duration. Overrides
        /// --since. Format: `7d`, `2w`, `6mo`, `1y` (see duration.rs).
        #[arg(long, value_name = "DURATION")]
        over: Option<String>,
        /// N-snapshot OLS fit. When set (>= 3), runs ordinary-least-squares
        /// against the N most-recent snapshots instead of a 2-snapshot diff.
        /// Emits `kind="growth_n"` envelope with slope/R²/projected fill date.
        #[arg(long, value_name = "N")]
        over_n: Option<usize>,
        /// Free-byte budget the projection extrapolates against. Only used
        /// with `--over-n`. Default: live free bytes on the volume that holds
        /// `$HOME` (omitted from the projection if `statvfs` fails).
        #[arg(long, value_name = "BYTES")]
        fill_target: Option<u64>,
        #[arg(short, long, default_value_t = 50)]
        limit: usize,
    },

    /// Predict when the disk fills based on linear regression over all
    /// snapshots in the data dir. Defaults the fill target to the live free
    /// space on the `$HOME` volume — pass `--free-bytes <N>` to override.
    Predict {
        /// Bytes currently free on the volume. Default: probed live via
        /// `statvfs` on the `$HOME` volume (see `disky free`).
        #[arg(long, value_name = "BYTES")]
        free_bytes: Option<u64>,
    },

    /// Live free space on a volume — no snapshot needed, no scan needed.
    /// Reports total / free / used bytes and used percent for the volume
    /// holding PATH. This is the number to gate a cleanup loop on; `stats`
    /// reports what a past scan measured, which is a different question.
    Free {
        /// Path whose volume to probe. Default: `$HOME`.
        path: Option<std::path::PathBuf>,
    },

    /// Per-directory churn — files modified within the last N hours/days.
    /// Identifies log generators and hot working directories.
    Churn {
        /// Time window (e.g. `24h`, `7d`, `30d`).
        #[arg(long, default_value = "24h")]
        over: String,
        #[arg(short, long, default_value = "@latest", help = SNAPSHOT_HELP)]
        snapshot: String,
        #[arg(short, long, default_value_t = 50)]
        limit: usize,
    },

    /// List empty files in a snapshot (size = 0). Useful for finding
    /// placeholders, leftover lockfiles, and interrupted-write detritus.
    Empty {
        #[arg(short, long, default_value = "@latest", help = SNAPSHOT_HELP)]
        snapshot: String,
        #[arg(short, long, default_value_t = 100)]
        limit: usize,
    },

    /// List files older than the given duration (e.g. `365d`, `6mo`, `2y`).
    /// Excludes files whose mtime is unknown.
    Old {
        /// Cutoff age — `30d`, `2w`, `6mo`, `1y`.
        #[arg(long, value_name = "DURATION")]
        older_than: String,
        #[arg(short, long, default_value = "@latest", help = SNAPSHOT_HELP)]
        snapshot: String,
        #[arg(short, long, default_value_t = 100)]
        limit: usize,
    },

    /// Apply restic-style retention policy to snapshots. Default is dry-run;
    /// pass `--apply` to delete. Refuses to run with no `--keep-*` flag.
    Forget {
        #[arg(long, value_name = "N")]
        keep_last: Option<usize>,
        #[arg(long, value_name = "N")]
        keep_daily: Option<usize>,
        #[arg(long, value_name = "N")]
        keep_weekly: Option<usize>,
        #[arg(long, value_name = "N")]
        keep_monthly: Option<usize>,
        #[arg(long, value_name = "N")]
        keep_yearly: Option<usize>,
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
}

#[derive(Subcommand)]
pub enum GuardAction {
    /// Show the threshold, or save a new one to config.toml.
    Threshold {
        /// New threshold, like `20G`. Omit to show the current one.
        value: Option<String>,
        /// Forget the saved threshold and go back to 15 GiB.
        #[arg(long, conflicts_with = "value")]
        reset: bool,
    },

    /// Free space by running the scripts in hooks/ in name order, until free
    /// space is back at the threshold. Dry-run by default: lists each hook
    /// and what it would free (exit 0). `--apply` runs them.
    Run {
        /// Run the hooks for real (default: dry-run)
        #[arg(long, default_value_t = false)]
        apply: bool,
    },

    /// List the hooks in run order; flags any whose interpreter is missing.
    Hooks {
        #[command(subcommand)]
        action: Option<HooksAction>,
    },
}

#[derive(Subcommand)]
pub enum HooksAction {
    /// Write the starter hooks (plain shell scripts you can edit). Existing
    /// files are kept.
    Init,
}
