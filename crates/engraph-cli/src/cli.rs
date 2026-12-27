use clap::{Parser, Subcommand, ValueEnum};
use engraph_compress::CompressKind;
use engraph_core::budget;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "engraph", version, about = "Token-saving AI tooling")]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) cmd: Cmd,
}

#[derive(Subcommand)]
pub(crate) enum Cmd {
    /// Show a telemetry report of token savings
    Gain {
        /// Output as JSON (alias for `--format json`)
        #[arg(long)]
        json: bool,
        /// Output format
        #[arg(long, value_enum, default_value_t = GainFormat::Text)]
        format: GainFormat,
        /// Break the `wrapped_cmd`/`output_filter` savings down per filter,
        /// ordered by token volume — the per-command view (like `rtk gain`).
        #[arg(long)]
        by_filter: bool,
        /// Break savings down per project (joins sessions.project).
        #[arg(long)]
        by_project: bool,
        /// Break savings down per session id.
        #[arg(long)]
        by_session: bool,
        /// Day-by-day savings breakdown.
        #[arg(long)]
        daily: bool,
        /// Week-by-week (Sun–Sat) savings breakdown.
        #[arg(long)]
        weekly: bool,
        /// Month-by-month savings breakdown.
        #[arg(long)]
        monthly: bool,
        /// Tokens of all file reads, of repeats (a range of a file that the
        /// session read before), and of new ranges (another range of such a
        /// file). Reads are not savings; the totals do not change.
        #[arg(long)]
        reads: bool,
        /// Index runs per type (`auto`, `if_changed`, `workspace`, driver):
        /// runs that produced SCIP, their total and mean time, SCIP bytes,
        /// and no-op runs (nothing to do, skipped, failed). Not savings.
        #[arg(long)]
        index: bool,
        /// Show the summary plus every breakdown at once.
        #[arg(long)]
        all: bool,
        /// ASCII sparkline of saved tokens over the last 30 days.
        #[arg(long)]
        graph: bool,
        /// Show the most recent N savings events (`--history` alone = 10).
        #[arg(long, num_args = 0..=1, default_missing_value = "10")]
        history: Option<usize>,
    },
    /// Manage per-session token budget
    Budget {
        #[command(subcommand)]
        cmd: BudgetCmd,
    },
    /// Run a wrapped command and compress its output before printing
    Run {
        /// The command to execute (e.g. `git`)
        command: String,
        /// Arguments to the command
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Hook handlers for Claude Code lifecycle events
    Hook {
        #[command(subcommand)]
        cmd: HookCmd,
    },
    /// Search prior sessions and context for a phrase
    Recall {
        /// FTS query (words are AND-ed)
        query: String,
        /// Limit on returned hits
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Restrict to a project (matches scopes.name where kind='project')
        #[arg(long)]
        project: Option<String>,
        /// Include entities in results
        #[arg(long)]
        with_entities: bool,
        /// Include bugs in results
        #[arg(long)]
        with_bugs: bool,
        /// Use hybrid (FTS+embeddings+recency) retrieval. Only available
        /// when built with `--features embeddings`.
        #[arg(long)]
        hybrid: bool,
        /// Emit JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Ingest a Claude Code JSONL transcript into the SQLite store
    Ingest {
        /// JSONL file to ingest. Use `-` for stdin (reads session_id from stdin JSON).
        path: PathBuf,
    },
    /// Sweep messages and context_items, compressing any rows above the
    /// token threshold that haven't been compressed yet. Idempotent.
    CompressExisting {
        /// Cap the number of rows examined per table per run.
        #[arg(long, default_value_t = 1000)]
        batch: usize,
    },
    /// Rewrite stored project keys (sessions, context_items, scopes) to the
    /// canonical repo key (the main worktree), merging duplicate scopes.
    BackfillProjectKeys,
    /// Initialize the embedding model on disk (downloads if absent).
    /// Available only when built with `--features embeddings`.
    #[cfg(feature = "embeddings")]
    InitEmbeddings,
    /// Embed messages that don't yet have a vector for the current model.
    /// Available only when built with `--features embeddings`.
    #[cfg(feature = "embeddings")]
    ReindexEmbeddings {
        /// Cap the number of rows embedded per run.
        #[arg(long, default_value_t = 200)]
        batch: usize,
    },
    /// Build / refresh the codegraph for a repo by running a SCIP indexer
    /// (or loading a prebuilt index.scip).
    Index(IndexArgs),
    /// Show a 2-hop markdown neighborhood for a symbol from the codegraph
    Subgraph {
        /// Symbol name or full SCIP moniker
        symbol: String,
        /// Soft cap on outgoing + incoming + sibling rows shown
        #[arg(long, default_value_t = 30)]
        max_nodes: usize,
        /// Emit the structured Neighborhood as JSON instead of markdown
        #[arg(long)]
        json: bool,
    },
    /// One-shot deterministic compression of a file
    Compress {
        /// File to compress (use `-` for stdin)
        path: PathBuf,
        /// Compression kind
        #[arg(long, value_enum, default_value_t = CliKind::Generic)]
        kind: CliKind,
        /// Target compressed/original token ratio
        #[arg(long, default_value_t = 0.5)]
        target_ratio: f32,
        /// Write back to the file in place (otherwise print to stdout)
        #[arg(long)]
        in_place: bool,
    },
    /// Record a do-not-repeat rule for the current project
    Remember {
        /// The rule text (e.g. "never force-push main")
        rule: String,
        /// Project key override (default: the current working directory)
        #[arg(long)]
        project: Option<String>,
    },
    /// Log a bug for the current project (open by default), or close an
    /// existing one with `--resolve <id>`
    Bug {
        /// One-line bug summary (required unless --resolve is given)
        #[arg(required_unless_present = "resolve")]
        summary: Option<String>,
        /// Optional long-form detail (root cause, repro, fix notes)
        #[arg(long)]
        content: Option<String>,
        /// Project key override (default: the current working directory)
        #[arg(long)]
        project: Option<String>,
        /// Mark an existing bug resolved by id instead of creating one
        #[arg(long, value_name = "ID")]
        resolve: Option<String>,
    },
    /// Save a curated decision/note for the current project
    Save {
        /// The decision / note text
        decision: String,
        /// Category of the saved item
        #[arg(long, value_enum, default_value_t = SaveKind::Decision)]
        kind: SaveKind,
        /// Project key override (default: the current working directory)
        #[arg(long)]
        project: Option<String>,
    },
    /// Print the project's most recent session digest: each prompt plus the
    /// final reply of its turn, verbatim
    Resume {
        /// Project key override (default: the current working directory)
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(clap::Args)]
#[command(group(
    clap::ArgGroup::new("discovery")
        .args(["workspace", "recursive"])
        .multiple(true)
))]
pub(crate) struct IndexArgs {
    /// Path to repo root
    #[arg(default_value = ".")]
    pub(crate) repo: PathBuf,
    /// Use a prebuilt SCIP file instead of running a driver
    #[arg(long)]
    pub(crate) scip: Option<PathBuf>,
    /// Load externally-produced SCIP files from a manifest (TSV:
    /// `<repo-relative-root>\t<scip-file>` per line; `#` comments allowed).
    /// engraph rebases each to repo-root, merges, and loads once. Mutually
    /// exclusive with --scip / --lang / --workspace / --bazel-symbols.
    #[arg(long, conflicts_with_all = ["scip", "lang", "workspace", "bazel_symbols"])]
    pub(crate) scip_manifest: Option<PathBuf>,
    /// Force a driver: rust-analyzer, scip-python, scip-go, scip-typescript, scip-java
    #[arg(long)]
    pub(crate) lang: Option<String>,
    /// Project key for the indexed entities (default: the main worktree's
    /// path; a monorepo subdirectory refreshes its part of that project)
    #[arg(long)]
    pub(crate) project: Option<String>,
    /// Index every sub-repo under this directory (Phase 2.2 cross-repo).
    /// Mutually exclusive with --scip and --lang.
    #[arg(long, conflicts_with_all = ["scip", "lang"])]
    pub(crate) workspace: Option<PathBuf>,
    /// Also drive scip-java / scip-go / scip-typescript via Bazel-resolved
    /// sources after the target-level pass (Phase 2.3 #2). Heavy: implies
    /// toolchain downloads and full builds via Bazel. Defaults: ON for
    /// `--workspace` (one-time hit, full coverage), OFF for single-repo
    /// runs. Use `--no-bazel-symbols` to override the workspace default.
    #[arg(long, conflicts_with = "no_bazel_symbols")]
    pub(crate) bazel_symbols: bool,
    /// Disable symbol-level Bazel indexing in `--workspace` mode where it
    /// is on by default. No effect outside `--workspace`.
    #[arg(long, conflicts_with = "bazel_symbols")]
    pub(crate) no_bazel_symbols: bool,
    /// Go build tags for scip-go, comma-separated (`integration,e2e`):
    /// files behind `//go:build` lines that need them get indexed.
    /// `--if-changed` repeats the tags of the recorded run.
    #[arg(long, conflicts_with_all = ["scip", "scip_manifest"], value_parser = parse_go_tags)]
    pub(crate) go_tags: Option<String>,
    /// With --bazel-symbols, let scip-go index `_test.go` files too (the
    /// Bazel Go pass skips them by default; the Go driver always indexes
    /// them). `--if-changed` repeats it.
    #[arg(long, conflicts_with_all = ["scip", "scip_manifest"])]
    pub(crate) go_tests: bool,
    /// Prune orphan entities before indexing and stale SCIP symbols after
    /// loading, limited to the indexers that ran and the indexed
    /// directory. On by default; use --no-gc to disable.
    #[arg(long, conflicts_with = "no_gc")]
    pub(crate) gc: bool,
    /// Disable index GC/stale-symbol pruning (see --gc).
    #[arg(long, conflicts_with = "gc")]
    pub(crate) no_gc: bool,
    /// Recurse into subdirectories to discover every project (not just the
    /// immediate children of --workspace): prunes build/dep dirs
    /// (node_modules, target, vendor, …), stops at Bazel roots, and
    /// skips the members of a workspace above them (Cargo `[workspace]`,
    /// pnpm/yarn workspaces; nested Python and Java projects; never a Go
    /// module). Implies workspace-style
    /// indexing rooted at --workspace (or the positional repo).
    #[arg(long, conflicts_with_all = ["scip", "scip_manifest", "lang"])]
    pub(crate) recursive: bool,
    /// With --recursive: the deepest directory level below the workspace
    /// root that discovery examines (the root is level 0).
    #[arg(long, requires = "recursive", default_value_t = engraph_codegraph::RECURSIVE_MAX_DEPTH)]
    pub(crate) max_depth: usize,
    /// With --workspace or --recursive: keep only the discovered projects
    /// whose path below the workspace root matches a glob (`.` is the
    /// root). `*` stays within one level, `**` crosses levels, and a glob
    /// matches only the path it names. Repeat to add globs.
    #[arg(long, value_name = "GLOB", requires = "discovery")]
    pub(crate) include: Vec<String>,
    /// With --workspace or --recursive: drop the discovered projects whose
    /// path below the workspace root matches a glob. Same glob rules as
    /// --include; when both match a project, --exclude wins with a
    /// warning. Repeat to add globs.
    #[arg(long, value_name = "GLOB", requires = "discovery")]
    pub(crate) exclude: Vec<String>,
    /// Preview what would be indexed (chosen path, drivers, symbol-level
    /// languages, discovered repos) without spawning any indexer, running
    /// Bazel, or writing the codegraph. Composes with all other flags.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Re-index only the parts of this repo's existing index whose files
    /// changed since they were indexed: each `index_state` row (whole repo
    /// or sub-project) is checked with `git diff --quiet <commit> --
    /// <subtree>` and re-run if it differs. A repo with no recorded index
    /// is left alone, so an explicit `engraph index` must come first. The
    /// SessionStart hook runs this in the background.
    #[arg(long, conflicts_with_all = ["scip", "scip_manifest", "lang", "project", "workspace", "recursive"])]
    pub(crate) if_changed: bool,
    /// Index the **base graph** from this checkout and make it the base
    /// checkout: the graph every worktree of the repo reads. Without it,
    /// an index run in a checkout that is not the base writes that
    /// checkout's overlay instead. Use it to move the base to another
    /// checkout, and in a bare-repo layout, where no checkout is the main
    /// worktree.
    #[arg(long, conflicts_with_all = ["overlay", "if_changed"])]
    pub(crate) full: bool,
    /// Index this checkout's **overlay**: the files that differ from the
    /// base commit, and only those. The indexers run over the crates,
    /// packages or modules holding those files, and the rows land under
    /// this checkout, so the graph every other worktree reads is
    /// unchanged. A checkout that matches the base clears its overlay.
    #[arg(long, conflicts_with_all = ["scip", "scip_manifest", "lang", "project", "workspace", "recursive", "if_changed"])]
    pub(crate) overlay: bool,
    /// Mark this `--if-changed` run as started automatically (the
    /// SessionStart hook passes it): its telemetry event is recorded with
    /// filter `auto` instead of `if_changed`.
    #[arg(long, requires = "if_changed")]
    pub(crate) auto: bool,
}

#[derive(Subcommand)]
pub(crate) enum HookCmd {
    /// PreToolUse(Bash) backstop: deny commands with available wrappers,
    /// suggesting `engraph run` as the replacement.
    PreBash,
    /// PreToolUse(Grep) redirect: when Claude greps a bareword that resolves
    /// to 1-8 entities in the codegraph, deny and point at
    /// `engraph subgraph <symbol>` for a 2-hop neighborhood instead.
    PreGrep,
    /// PostToolUse(Read) augment: when Claude reads a file we've indexed,
    /// append a listing of symbols in the file (name, line range, signature)
    /// as additionalContext so a follow-up subgraph call is often unneeded.
    PostRead,
    /// Internal: the telemetry of one `post-read`, in a detached child so the
    /// hook does not wait for the tokenizer. Reads the read's session, path,
    /// type, range, text, and augment, as JSON, from stdin.
    #[command(hide = true)]
    RecordRead,
    /// PostToolUse(Bash) telemetry: record the token size of each Bash call's
    /// output, wrapped or not, so `engraph gain` shows how much Bash output
    /// the filters see. Emits nothing.
    PostBash,
    /// Internal: the telemetry of one `post-bash`, in a detached child so the
    /// hook does not wait for the tokenizer. Reads the call's session and
    /// output text, as JSON, from stdin.
    #[command(hide = true)]
    RecordBash,
    /// SessionStart hook: emit a terse brief of prior context for the current
    /// project in the output shape expected by the target client.
    SessionStart {
        /// Hook client output/protocol shape.
        #[arg(long, value_enum, default_value_t = HookClient::Claude)]
        client: HookClient,
    },
    /// SessionEnd hook: ingest the JSONL transcript that Claude Code emits
    /// at session shutdown. Reads the hook payload from stdin, extracts
    /// `transcript_path`, calls `ingest_file`. Errors are logged and swallowed
    /// so a broken ingest never blocks Claude from exiting cleanly.
    SessionEnd,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum HookClient {
    Claude,
    Codex,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
pub(crate) enum CliKind {
    ProjectNotes,
    SessionMessage,
    ToolOutput,
    Generic,
}

impl From<CliKind> for CompressKind {
    fn from(k: CliKind) -> Self {
        match k {
            CliKind::ProjectNotes => CompressKind::ProjectNotes,
            CliKind::SessionMessage => CompressKind::SessionMessage,
            CliKind::ToolOutput => CompressKind::ToolOutput,
            CliKind::Generic => CompressKind::Generic,
        }
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
pub(crate) enum SaveKind {
    Decision,
    Architecture,
    Convention,
    Performance,
}

impl SaveKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SaveKind::Decision => "decision",
            SaveKind::Architecture => "architecture",
            SaveKind::Convention => "convention",
            SaveKind::Performance => "performance",
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum GainFormat {
    Text,
    Json,
    Csv,
}

#[derive(Subcommand)]
pub(crate) enum BudgetCmd {
    /// Show current budget status for a session
    Status {
        #[arg(long)]
        session_id: String,
    },
    /// Set soft/hard limits for a session
    Set {
        #[arg(long)]
        session_id: String,
        #[arg(long, default_value_t = budget::DEFAULT_SOFT_LIMIT)]
        soft: i64,
        #[arg(long, default_value_t = budget::DEFAULT_HARD_LIMIT)]
        hard: i64,
    },
}

/// A `--go-tags` value: comma-separated tags, as `go build -tags` takes them.
/// scip-go gets them through `GOFLAGS`, which splits at whitespace, so a
/// space would split the value into two flags.
fn parse_go_tags(s: &str) -> Result<String, String> {
    if s.trim().is_empty() {
        return Err("expected at least one tag".into());
    }
    if s.chars().any(char::is_whitespace) {
        return Err("separate the tags with commas, not spaces".into());
    }
    Ok(s.to_string())
}
