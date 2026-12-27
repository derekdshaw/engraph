use anyhow::Result;
use clap::Parser;
use engraph_compress::{
    CompressInput, compress,
    filters::{self, FilterCtx},
};
use engraph_core::{
    budget, db,
    models::EventKind,
    telemetry::{self, EventInput},
    tokens,
};
use engraph_retrieve::{Query, ScopeFilter, Target};
use std::process::Stdio;
use std::time::Instant;

mod cli;
mod commands;
mod divergence;
mod hooks;
mod output;
mod redirect;
mod rewrite;
use cli::{BudgetCmd, Cli, Cmd, GainFormat, HookCmd};
use hooks::{
    run_post_bash_hook, run_post_read_hook, run_pre_bash_hook, run_pre_grep_hook, run_record_bash,
    run_record_read, run_session_end_hook, run_session_start_hook,
};
use output::print_hits;

// `main` is async because the OTLP/gRPC metrics exporter (the `otel` feature)
// needs a tokio runtime, and `run_wrapped_command` awaits tokio::process. With
// `otel` on we use a single worker thread so the worker keeps driving the gRPC
// export while the main task blocks on the meter provider's shutdown — a
// current-thread runtime would deadlock there. Without `otel`, the lean default
// build runs current-thread (no worker threads on the hook hot path).
#[cfg_attr(
    feature = "otel",
    tokio::main(flavor = "multi_thread", worker_threads = 1)
)]
#[cfg_attr(not(feature = "otel"), tokio::main(flavor = "current_thread"))]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("ENGRAPH_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        // Colour only on a terminal: stderr redirected to a file (the
        // SessionStart hook's detached refresh logs to `auto-index.log`) or
        // a pipe gets plain text, not escape codes.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();

    // Best-effort metrics export; None (no-op) unless built with `--features otel`
    // and `ENGRAPH_OTEL` is set. Held for the whole of `main`: dropped on normal
    // return (flush + shutdown), and shut down explicitly before the process::exit
    // below (which skips Drop).
    let otel_guard = engraph_core::otel::init_from_env();

    let cli = Cli::parse();
    // Before the database opens: the post-read and post-bash hooks' writes to
    // a recorder child's stdin wait until the child reads it, and post-bash
    // itself never touches the database.
    if let Cmd::Hook { cmd } = &cli.cmd {
        match cmd {
            HookCmd::RecordRead => {
                if let Err(e) = run_record_read() {
                    tracing::warn!(?e, "record-read failed; read not recorded");
                }
                return Ok(());
            }
            HookCmd::PostBash => {
                if let Err(e) = run_post_bash_hook() {
                    tracing::warn!(?e, "post-bash hook failed; output not recorded");
                }
                return Ok(());
            }
            HookCmd::RecordBash => {
                if let Err(e) = run_record_bash() {
                    tracing::warn!(?e, "record-bash failed; output not recorded");
                }
                return Ok(());
            }
            _ => {}
        }
    }
    let pool = db::open_default_pool()?;
    let conn = pool.get()?;

    match cli.cmd {
        Cmd::Gain {
            json,
            format,
            by_filter,
            by_project,
            by_session,
            daily,
            weekly,
            monthly,
            reads,
            index,
            all,
            graph,
            history,
        } => {
            let fmt = if json { GainFormat::Json } else { format };
            commands::gain::run(
                &conn,
                fmt,
                commands::gain::GainOpts {
                    by_filter: by_filter || all,
                    by_project: by_project || all,
                    by_session,
                    daily: daily || all,
                    weekly: weekly || all,
                    monthly: monthly || all,
                    reads: reads || all,
                    index: index || all,
                    graph,
                    history,
                },
            )?;
        }
        Cmd::Run { command, args } => {
            let start = Instant::now();
            let output = run_wrapped_command(&command, &args)
                .await
                .map_err(|e| anyhow::anyhow!("exec {command} failed: {e}"))?;
            let raw_stdout = String::from_utf8_lossy(&output.stdout);
            let raw_stderr = String::from_utf8_lossy(&output.stderr);
            let exit_code = exit_code_of(output.status);

            // Strip ANSI escapes once, for every filter: some tools color
            // their output even into a pipe (vitest), and most filters key on
            // line prefixes that a leading color code defeats. Input tokens
            // count the raw bytes — the escapes are what Claude would have
            // received.
            let picked = filters::pick(&command, &args);
            let stdout = filters::util::strip_ansi(&raw_stdout);
            let stderr = filters::util::strip_ansi(&raw_stderr);
            // An event stream (a test, build, lint, or log run) collapses
            // repeated log lines; content (a file read, a diff, a search)
            // is data and passes untouched.
            let (stdout, stderr) = match picked.kind {
                filters::OutputKind::Event => (collapse_cow(stdout), collapse_cow(stderr)),
                filters::OutputKind::Content => (stdout, stderr),
            };
            // The filter reads the launched command's args (`npx tsc
            // --noEmit` gives `tsc` `["--noEmit"]`), the argv `pick` routed on.
            let (_, filter_args) = filters::launched_command(&command, &args);
            let result = (picked.run)(&FilterCtx {
                args: filter_args,
                stdout: &stdout,
                stderr: &stderr,
                exit_code,
            });

            let input_tokens =
                tokens::count(&raw_stdout) as i64 + tokens::count(&raw_stderr) as i64;
            let output_tokens = tokens::count(&result.text) as i64;
            let elapsed = start.elapsed().as_millis() as i64;
            let session_id = std::env::var("CLAUDE_SESSION_ID").ok();
            telemetry::record_event(
                &conn,
                EventInput {
                    session_id: session_id.as_deref(),
                    kind: EventKind::WrappedCmd,
                    feature: "output_filter",
                    filter_id: Some(picked.id),
                    input_tokens,
                    output_tokens,
                    latency_ms: elapsed,
                },
            )?;
            // Charge the budget the post-filter cost — what actually lands in
            // Claude's context. Pre-filter input is recorded for telemetry but
            // never gets sent. No session id (CLI run outside a Claude session)
            // means budget enforcement is opted out for that invocation.
            if let Some(sid) = session_id.as_deref() {
                budget::add_used(&conn, sid, output_tokens)?;
            }

            output::write_stdout(&result.text)?;
            // process::exit skips Drop, so flush/shutdown the meter provider here.
            if let Some(g) = otel_guard {
                g.shutdown();
            }
            std::process::exit(exit_code);
        }
        Cmd::Hook { cmd } => match cmd {
            HookCmd::PreBash => {
                if let Err(e) = run_pre_bash_hook(&conn) {
                    tracing::warn!(?e, "pre-bash hook failed; allowing through");
                }
            }
            HookCmd::PreGrep => {
                if let Err(e) = run_pre_grep_hook(&conn) {
                    tracing::warn!(?e, "pre-grep hook failed; allowing through");
                }
            }
            HookCmd::PostRead => {
                if let Err(e) = run_post_read_hook(&conn) {
                    tracing::warn!(?e, "post-read hook failed; emitting empty");
                }
            }
            HookCmd::RecordRead | HookCmd::PostBash | HookCmd::RecordBash => {
                unreachable!("handled before the database opens")
            }
            HookCmd::SessionStart { client } => {
                if let Err(e) = run_session_start_hook(&conn, client) {
                    tracing::warn!(?e, "session-start hook failed; emitting empty");
                }
            }
            HookCmd::SessionEnd => {
                if let Err(e) = run_session_end_hook(&conn) {
                    tracing::warn!(?e, "session-end hook failed; skipping ingest");
                }
            }
        },
        Cmd::Recall {
            query,
            limit,
            project,
            with_entities,
            with_bugs,
            hybrid,
            json,
        } => {
            let scope = match project {
                Some(p) => ScopeFilter::Project(p),
                None => ScopeFilter::All,
            };
            let mut kinds = vec![Target::Messages, Target::ContextItems];
            if with_entities {
                kinds.push(Target::Entities);
            }
            if with_bugs {
                kinds.push(Target::Bugs);
            }
            let start = Instant::now();
            let q = Query {
                text: &query,
                scope,
                kinds: &kinds,
                limit,
                strategy: Default::default(),
            };
            let hits = if hybrid {
                #[cfg(feature = "embeddings")]
                {
                    let provider = engraph_core::embedding::default_provider()?;
                    engraph_retrieve::hybrid::search_hybrid(&conn, &q, provider.as_ref())?
                }
                #[cfg(not(feature = "embeddings"))]
                {
                    anyhow::bail!(
                        "hybrid retrieval requires the `embeddings` feature; rebuild with `--features embeddings`"
                    );
                }
            } else {
                engraph_retrieve::search(&conn, &q)?
            };
            telemetry::record_event(
                &conn,
                EventInput {
                    session_id: std::env::var("CLAUDE_SESSION_ID").ok().as_deref(),
                    kind: EventKind::Retrieve,
                    feature: "recall",
                    filter_id: Some("fts"),
                    input_tokens: 0,
                    output_tokens: hits.iter().map(|h| tokens::count(&h.preview) as i64).sum(),
                    latency_ms: start.elapsed().as_millis() as i64,
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&hits)?);
            } else {
                print_hits(&hits);
            }
        }
        Cmd::Index(args) => commands::index::run(&conn, args)?,
        Cmd::Subgraph {
            symbol,
            max_nodes,
            json,
        } => commands::subgraph::run(&conn, symbol, max_nodes, json)?,
        Cmd::Ingest { path } => {
            let stats = engraph_ingest::ingest_file(&conn, &path)?;
            println!(
                "ingested {} messages ({} bytes read, {}ms)",
                stats.messages_inserted, stats.bytes_read, stats.elapsed_ms
            );
        }
        Cmd::CompressExisting { batch } => {
            let stats = engraph_ingest::compress_existing(&conn, batch)?;
            println!(
                "scanned {} rows, compressed {} ({} -> {} bytes, {}ms)",
                stats.rows_scanned,
                stats.rows_compressed,
                stats.bytes_before,
                stats.bytes_after,
                stats.elapsed_ms
            );
        }
        Cmd::BackfillProjectKeys => commands::backfill::run(&conn)?,
        #[cfg(feature = "embeddings")]
        Cmd::InitEmbeddings => {
            let provider = engraph_core::embedding::default_provider()?;
            println!(
                "initialized embedding model: {} (dim {}) in {}",
                provider.model_id(),
                provider.dim(),
                engraph_core::embedding::default_embed_cache_dir().display()
            );
        }
        #[cfg(feature = "embeddings")]
        Cmd::ReindexEmbeddings { batch } => {
            let provider = engraph_core::embedding::default_provider()?;
            let n = engraph_retrieve::hybrid::reindex_messages(&conn, provider.as_ref(), batch)?;
            println!("embedded {n} messages (model {})", provider.model_id());
        }
        Cmd::Compress {
            path,
            kind,
            target_ratio,
            in_place,
        } => {
            let text = if path.as_os_str() == "-" {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            } else {
                std::fs::read_to_string(&path)?
            };
            let start = Instant::now();
            let result = compress(CompressInput {
                text: &text,
                kind: kind.into(),
                target_ratio,
                brevity: false,
            });
            let elapsed = start.elapsed().as_millis() as i64;
            telemetry::record_event(
                &conn,
                EventInput {
                    session_id: None,
                    kind: EventKind::Compress,
                    feature: "compress",
                    filter_id: Some(result.algorithm_id),
                    input_tokens: result.original_tokens as i64,
                    output_tokens: result.compressed_tokens as i64,
                    latency_ms: elapsed,
                },
            )?;
            if in_place && path.as_os_str() != "-" {
                std::fs::write(&path, &result.text)?;
                eprintln!(
                    "compressed {} → {} tokens (ratio {:.2}) in {}ms",
                    result.original_tokens,
                    result.compressed_tokens,
                    result.ratio(),
                    elapsed
                );
            } else {
                output::write_stdout(&result.text)?;
            }
        }
        Cmd::Budget { cmd } => match cmd {
            BudgetCmd::Status { session_id } => {
                let g = budget::get_or_init(&conn, &session_id)?;
                let pct = if g.soft > 0 {
                    (g.used as f64 / g.soft as f64) * 100.0
                } else {
                    0.0
                };
                println!(
                    "session={session_id} used={used} soft={soft} hard={hard} pct_of_soft={pct:.1}% level={lvl}",
                    used = g.used,
                    soft = g.soft,
                    hard = g.hard,
                    lvl = g.escalation_level()
                );
            }
            BudgetCmd::Set {
                session_id,
                soft,
                hard,
            } => {
                budget::set_limits(&conn, &session_id, soft, hard)?;
                println!("set session={session_id} soft={soft} hard={hard}");
            }
        },
        Cmd::Remember { rule, project } => {
            let project = resolve_project(project)?;
            let id = engraph_core::memory::add_do_not_repeat(&conn, &project, &rule)?;
            println!("remembered rule {id} for {project}");
        }
        Cmd::Bug {
            summary,
            content,
            project,
            resolve,
        } => {
            if let Some(id) = resolve {
                if engraph_core::memory::resolve_bug(&conn, &id)? == 0 {
                    anyhow::bail!("no bug with id {id}");
                }
                println!("resolved bug {id}");
            } else {
                let summary = summary.expect("clap requires summary unless --resolve");
                let project = resolve_project(project)?;
                let id =
                    engraph_core::memory::log_bug(&conn, &project, &summary, content.as_deref())?;
                println!("logged bug {id} for {project}");
            }
        }
        Cmd::Save {
            decision,
            kind,
            project,
        } => {
            let project = resolve_project(project)?;
            let session_id = std::env::var("CLAUDE_SESSION_ID").ok();
            let id = engraph_core::memory::save_context(
                &conn,
                &project,
                kind.as_str(),
                &decision,
                session_id.as_deref(),
            )?;
            // Recall parity: scope the item to the project so
            // `engraph recall --project <p>` finds it, mirroring how ingest
            // scopes messages.
            let scope_id = engraph_retrieve::scope::ensure_project_scope(&conn, &project)?;
            engraph_retrieve::scope::add_member(&conn, &scope_id, "context_item", &id)?;
            println!("saved {} {id} for {project}", kind.as_str());
        }
        Cmd::Resume { project } => {
            let project = resolve_project(project)?;
            let current = std::env::var("CLAUDE_SESSION_ID").ok();
            match engraph_ingest::latest_digest(&conn, &[&project], current.as_deref())? {
                Some(d) => println!(
                    "# session {} (updated {} UTC)\n\n{}",
                    d.session_id, d.ts, d.content
                ),
                None => println!("no session digest for {project}"),
            }
        }
    }
    Ok(())
}

/// Project key for a memory write: explicit `--project` wins; otherwise the
/// canonicalized current working directory. The SessionStart brief keys rows on
/// the session's `cwd` string, so canonicalizing here maximizes the chance a
/// row written mid-session is matched by the next session's brief.
fn resolve_project(over: Option<String>) -> Result<String> {
    if let Some(p) = over {
        return Ok(p);
    }
    let cwd = std::env::current_dir()?;
    Ok(canonical_repo_key(&cwd))
}

/// The canonical path of the checkout containing `repo`, which is how an
/// overlay and `project_base` name a checkout.
fn checkout_path(repo: &std::path::Path) -> Option<String> {
    git_current_toplevel(repo)
        .and_then(|t| t.canonicalize().ok())
        .map(|t| t.to_string_lossy().into_owned())
}

/// Point this connection's lookups at the view of the checkout `cwd` is in:
/// the base graph with that checkout's overlay over it (plan 10, step 13).
/// Best effort — without it the lookups read the base graph, as before.
pub(crate) fn use_worktree_view<'a>(
    conn: &'a db::PooledConn,
    cwd: &std::path::Path,
) -> Option<engraph_codegraph::WorktreeView<'a>> {
    let worktree = checkout_path(cwd)?;
    let project = canonical_repo_key(cwd);
    match engraph_codegraph::install_worktree_view(conn, &project, &worktree) {
        Ok(view) => Some(view),
        Err(e) => {
            tracing::warn!(error = %e, "worktree view: reading the base graph instead");
            None
        }
    }
}

/// The current worktree's root. Lives in `engraph-core` because the codegraph
/// drivers need the same git identity (`driver::python_project_name`).
pub(crate) use engraph_core::utils::current_toplevel as git_current_toplevel;

/// Stable identity for the repo containing `start`, used as the `project` scope
/// key. For a git repo this is the **main worktree** path — shared across every
/// linked worktree — so all worktrees of a repo map to one logical index instead
/// of each worktree's distinct path spawning a duplicate. Falls back to the
/// canonicalized path when `start` isn't in a git repo (or git is unavailable),
/// which also collapses symlinked checkouts to one key.
pub(crate) use engraph_core::utils::canonical_repo_key;

/// Keep the original Cow when nothing collapsed (it may still borrow the
/// raw output); take the new text only when the collapse produced one.
fn collapse_cow(text: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    match filters::util::collapse_repeated_lines(&text) {
        std::borrow::Cow::Borrowed(_) => text,
        std::borrow::Cow::Owned(o) => std::borrow::Cow::Owned(o),
    }
}

/// The shell-style exit code of a finished child: its own code, or `128 +
/// signal` when a signal killed it (`code()` is `None` there).
fn exit_code_of(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

/// Spawn a wrapped command through `tokio::process` and return its combined
/// output. Inherits stdin so interactive commands work (`git log -p` pager,
/// `cargo test -- --interactive`, anything reading from a TTY). Reads stdout
/// and stderr concurrently so neither can deadlock by filling its pipe buffer
/// while we wait on the other. Terminal SIGINT/SIGTERM still reach the child
/// directly via the shared process group; the parent ignores them so it stays
/// alive long enough to drain the child's last output and record telemetry.
async fn run_wrapped_command(command: &str, args: &[String]) -> Result<std::process::Output> {
    // Best-effort: install no-op handlers so the parent doesn't die on Ctrl-C
    // before the child finishes draining. On platforms where signal registration
    // fails (or isn't supported), proceed without it — terminal signals still
    // reach the child either way.
    #[cfg(unix)]
    let _signal_swallower = {
        use tokio::signal::unix::{SignalKind, signal};
        (
            signal(SignalKind::interrupt()).ok(),
            signal(SignalKind::terminate()).ok(),
        )
    };

    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // We buffer the child's stderr to filter it, which hides git's HTTPS
    // credential prompt — a wrapped `git push`/`pull`/`fetch` that needs one
    // would block on input no one can see. The wrapper only ever runs for
    // agent-initiated commands (the hook never rewrites a human's own shell), so
    // no one is there to answer anyway: disable the prompt so git fails fast with
    // a captured error instead of hanging. (SSH passphrase prompts use /dev/tty
    // directly and are unaffected.)
    // Matching the subcommand anywhere is robust to global options
    // (`git -C /repo push`); a false hit on a ref literally named `push` only
    // sets an env var that's a no-op for non-network git commands.
    if filters::command_basename(command) == "git"
        && args
            .iter()
            .any(|a| matches!(a.as_str(), "push" | "pull" | "fetch"))
    {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
    }

    let child = cmd.spawn()?;

    // wait_with_output drains stdout and stderr concurrently while it waits on
    // the child — no pipe-buffer deadlock under large output.
    Ok(child.wait_with_output().await?)
}
