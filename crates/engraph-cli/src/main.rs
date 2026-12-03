use anyhow::Result;
use clap::Parser;
use engraph_codegraph::IndexLock;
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
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Instant;

mod cli;
mod divergence;
mod hooks;
mod output;
mod redirect;
mod rewrite;
use cli::{BudgetCmd, Cli, Cmd, GainFormat, HookCmd};
use hooks::{
    run_post_read_hook, run_pre_bash_hook, run_pre_grep_hook, run_record_read,
    run_session_end_hook, run_session_start_hook,
};
use output::{
    csv_line, print_filter_gain_table, print_gain_summary, print_gain_table, print_graph,
    print_history, print_hits, print_index_table, print_reads, print_repo_plan, print_scope_table,
    print_source_table, print_symbol_langs, print_time_table, print_workspace_plan, scope_label,
};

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
    // Before the database opens: the post-read hook's write to this child's
    // stdin waits until the child reads it.
    if let Cmd::Hook {
        cmd: HookCmd::RecordRead,
    } = cli.cmd
    {
        if let Err(e) = run_record_read() {
            tracing::warn!(?e, "record-read failed; read not recorded");
        }
        return Ok(());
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
            run_gain(
                &conn,
                fmt,
                GainOpts {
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
            HookCmd::RecordRead => unreachable!("handled before the database opens"),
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
        Cmd::Index {
            repo,
            scip,
            scip_manifest,
            lang,
            project,
            workspace,
            bazel_symbols,
            no_bazel_symbols,
            go_tags,
            go_tests,
            gc,
            no_gc,
            recursive,
            max_depth,
            include,
            exclude,
            dry_run,
            if_changed,
            auto,
            overlay,
            full,
        } => {
            let start = Instant::now();
            let session_id = std::env::var("CLAUDE_SESSION_ID").ok();
            // Effective bazel-symbols policy: explicit flags win; otherwise
            // default ON in --workspace mode and OFF for single-repo runs.
            // Workspace runs are infrequent and the symbol pass is the only
            // way to get function-level data inside a Bazel monorepo, so
            // paying the one-time cost matches the typical intent.
            let effective_bazel_symbols = if bazel_symbols {
                true
            } else if no_bazel_symbols {
                false
            } else {
                workspace.is_some() || recursive
            };
            // Index GC/stale-symbol cleanup: on by default, --no-gc opts out.
            // (clap makes --gc / --no-gc mutually exclusive, so this is just
            // `!no_gc` with an explicit --gc also forcing it on.)
            let effective_gc = gc || !no_gc;
            let go = engraph_codegraph::GoOptions {
                tags: go_tags.as_deref(),
                tests: go_tests,
            };
            // `--recursive` indexes a tree of projects rooted at --workspace, or
            // the positional repo if --workspace wasn't given.
            let discovery = if recursive {
                engraph_codegraph::Discovery::Recursive { max_depth }
            } else {
                engraph_codegraph::Discovery::Children
            };
            let filter = engraph_codegraph::DiscoveryFilter::new(&include, &exclude)?;
            let recursive_root: Option<PathBuf> = if recursive {
                Some(workspace.clone().unwrap_or_else(|| repo.clone()))
            } else {
                workspace.clone()
            };
            if overlay {
                // The overlay of this checkout: only the files that differ
                // from the base commit, under this checkout's key, so no
                // other worktree's view changes.
                let project = canonical_repo_key(&repo);
                let worktree =
                    checkout_path(&repo).unwrap_or_else(|| repo.to_string_lossy().into_owned());
                run_overlay_index(
                    &conn,
                    &repo,
                    &project,
                    &worktree,
                    go,
                    dry_run,
                    session_id.as_deref(),
                    start,
                )?;
            } else if if_changed {
                // Refresh only the recorded parts of this repo's index whose
                // files moved on since their index commit. Nothing recorded
                // means the repo was never indexed by hand; leave it alone.
                let (project_key, _) = divergence::index_scope(&repo);
                let Some(top) = git_current_toplevel(&repo) else {
                    anyhow::bail!("--if-changed needs a git checkout: {}", repo.display());
                };
                let recorded = engraph_codegraph::indexed_commits(&conn, &project_key)?;
                let modes = engraph_codegraph::index_modes(&conn, &project_key)?;
                // The base graph follows the base checkout. In any other
                // worktree the refresh brings that worktree's overlay up to
                // date instead, so a session in one worktree never replaces
                // the graph the others read (plan 10, step 7).
                // The overlays of worktrees git no longer lists go here: this
                // run is what the SessionStart hook starts, in every checkout
                // (plan 10, step 15).
                if !dry_run {
                    for gone in divergence::prune_overlays(&conn, &project_key, &repo) {
                        println!("removed the overlay of {gone}: no such worktree");
                    }
                }
                let overlay_here = !recorded.is_empty()
                    && index_route(&conn, &repo, &project_key, false)? == IndexRoute::Overlay;
                if overlay_here {
                    let worktree =
                        checkout_path(&repo).unwrap_or_else(|| repo.to_string_lossy().into_owned());
                    // "If changed": a current overlay is left alone, which is
                    // what lets the SessionStart hook start this run in every
                    // worktree without indexing anything that did not move.
                    if !dry_run && !divergence::overlay_stale(&conn, &project_key, &repo) {
                        println!("overlay up to date: {worktree}");
                    } else {
                        run_overlay_index(
                            &conn,
                            &repo,
                            &project_key,
                            &worktree,
                            go,
                            dry_run,
                            session_id.as_deref(),
                            start,
                        )?;
                    }
                }
                // A dry run takes no lock; a real one holds it across every
                // subtree. A best-effort refresh yields to whatever run is
                // active instead of failing.
                let lock: std::result::Result<Option<IndexLock>, String> =
                    if recorded.is_empty() || overlay_here || dry_run {
                        Ok(None)
                    } else {
                        take_index_lock(&project_key)?.map(Some)
                    };
                // One telemetry row per run (like `--workspace`), with the
                // SCIP volume it produced: filter `auto` when the SessionStart
                // hook started it, `if_changed` when run by hand. Recorded
                // whatever the outcome, so the hook's firing rate and cost
                // are visible even when there was nothing to do.
                let mut scip_bytes_total = 0usize;
                let mut all_failed = false;
                match lock {
                    _ if recorded.is_empty() => {
                        println!("no index recorded for {project_key}; run `engraph index` first");
                    }
                    _ if overlay_here => {}
                    Err(held) => println!("skipped: {held}"),
                    Ok(_lock) => {
                        let changed = divergence::outermost_subtrees(divergence::changed_subtrees(
                            &conn,
                            &project_key,
                            &repo,
                        ));
                        if changed.is_empty() {
                            println!(
                                "index up to date: {project_key} ({} subtree(s) unchanged)",
                                recorded.len()
                            );
                        }
                        let (mut attempted, mut failed) = (0usize, 0usize);
                        for subtree in &changed {
                            let shown = scope_label(&project_key, subtree);
                            // Repeat how this subtree was indexed. Prebuilt
                            // SCIP can only be rebuilt by whatever produced it.
                            let mode = modes.get(subtree).cloned().unwrap_or_default();
                            let flag = match mode.source {
                                engraph_codegraph::IndexSource::Drivers => None,
                                engraph_codegraph::IndexSource::Scip => Some("--scip"),
                                engraph_codegraph::IndexSource::Manifest => Some("--scip-manifest"),
                            };
                            if let Some(flag) = flag {
                                println!(
                                    "  skip {shown} :: indexed from prebuilt SCIP ({flag}); \
                                     re-run that index to refresh it"
                                );
                                continue;
                            }
                            // Re-indexing a parent replaces what is under it,
                            // and records over the sub-projects' rows, so a
                            // prebuilt sub-project would be rebuilt by local
                            // indexers and lose its mode.
                            let prebuilt_below = modes.iter().find(|(t, m)| {
                                m.source != engraph_codegraph::IndexSource::Drivers
                                    && t.as_str() != subtree
                                    && (subtree.is_empty()
                                        || t.strip_prefix(subtree.as_str())
                                            .is_some_and(|r| r.starts_with('/')))
                            });
                            if let Some((below, _)) = prebuilt_below {
                                println!(
                                    "  skip {shown} :: covers {}, indexed from prebuilt SCIP; \
                                     a re-index here would replace it",
                                    scope_label(&project_key, below)
                                );
                                continue;
                            }
                            // Explicit --bazel-symbols / --no-bazel-symbols on
                            // this run win over what was recorded.
                            let bazel = if bazel_symbols {
                                true
                            } else if no_bazel_symbols {
                                false
                            } else {
                                mode.bazel_symbols
                            };
                            // Likewise an explicit --go-tags or --go-tests.
                            let go = engraph_codegraph::GoOptions {
                                tags: go.tags.or(mode.go_tags.as_deref()),
                                tests: go.tests || mode.go_tests,
                            };
                            if dry_run {
                                let mut how = Vec::new();
                                if let Some(l) = &mode.lang {
                                    how.push(format!("--lang {l}"));
                                }
                                if bazel {
                                    how.push("--bazel-symbols".to_string());
                                }
                                if let Some(t) = go.tags {
                                    how.push(format!("--go-tags {t}"));
                                }
                                if go.tests {
                                    how.push("--go-tests".to_string());
                                }
                                let how = if how.is_empty() {
                                    String::new()
                                } else {
                                    format!(" ({})", how.join(" "))
                                };
                                println!("dry-run: would re-index {shown}{how}");
                                continue;
                            }
                            let sub_repo = if subtree.is_empty() {
                                top.clone()
                            } else {
                                top.join(subtree)
                            };
                            attempted += 1;
                            let outcome = index_single(
                                &conn,
                                &sub_repo,
                                None,
                                mode.lang.as_deref(),
                                &project_key,
                                subtree,
                                bazel,
                                go,
                                effective_gc,
                            );
                            match outcome {
                                Ok(stats) => scip_bytes_total += stats.scip_bytes,
                                Err(e) => {
                                    failed += 1;
                                    println!("  err {shown} :: {e:#}");
                                }
                            }
                        }
                        all_failed = failed > 0 && failed == attempted;
                    }
                }
                if !dry_run {
                    telemetry::record_event(
                        &conn,
                        EventInput {
                            session_id: session_id.as_deref(),
                            kind: EventKind::Index,
                            feature: "codegraph_index",
                            filter_id: Some(if auto { "auto" } else { "if_changed" }),
                            input_tokens: scip_bytes_total as i64,
                            output_tokens: 0,
                            latency_ms: start.elapsed().as_millis() as i64,
                        },
                    )?;
                }
                if all_failed {
                    anyhow::bail!("every changed subtree failed to re-index");
                }
            } else if dry_run {
                if let Some(root) = &recursive_root {
                    let plans = engraph_codegraph::plan_workspace(
                        root,
                        effective_bazel_symbols,
                        discovery,
                        &filter,
                    )?;
                    print_workspace_plan(root, &plans);
                } else if let Some(m) = &scip_manifest {
                    let text = std::fs::read_to_string(m)?;
                    let entries: Vec<&str> = text
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty() && !l.starts_with('#'))
                        .collect();
                    println!(
                        "dry-run: scip-manifest {} ({} entries)",
                        m.display(),
                        entries.len()
                    );
                    for e in &entries {
                        println!("  {e}");
                    }
                } else {
                    let plan = engraph_codegraph::plan_repo(
                        &repo,
                        scip.as_deref(),
                        lang.as_deref(),
                        effective_bazel_symbols,
                    );
                    print_repo_plan(&repo, &plan);
                }
            } else if let Some(root) = recursive_root {
                let stats = engraph_codegraph::index_workspace(
                    &conn,
                    &root,
                    effective_bazel_symbols,
                    go,
                    discovery,
                    &filter,
                    effective_gc,
                    &|p| divergence::index_scope(p),
                )?;
                let total_bytes: usize = stats
                    .repos
                    .iter()
                    .filter_map(|r| r.outcome.as_ref().ok())
                    .map(|s| s.scip_bytes)
                    .sum();
                for r in &stats.repos {
                    let shown = scope_label(&r.project, &r.subtree);
                    match &r.outcome {
                        Ok(s) => {
                            divergence::record_index_commit(
                                &conn,
                                &r.project,
                                &r.subtree,
                                &r.repo,
                                &engraph_codegraph::IndexMode {
                                    bazel_symbols: effective_bazel_symbols,
                                    go_tags: go_tags.clone(),
                                    go_tests,
                                    ..Default::default()
                                },
                            )?;
                            println!(
                                "  ok  {} ({} entities, {} relations, driver={})",
                                shown, s.entities_inserted, s.relations_inserted, s.driver_name
                            );
                            print_symbol_langs(&s.symbol_langs, "      ");
                        }
                        Err(e) => println!("  err {shown} :: {e:#}"),
                    }
                }
                let pruned = stats.pruned_total();
                let pruned_note = if pruned > 0 {
                    format!(", {pruned} pruned")
                } else {
                    String::new()
                };
                println!(
                    "workspace {}: {} repo(s) ok, {} failed; {} entities, {} relations total ({} SCIP bytes, {}ms){}",
                    root.display(),
                    stats.ok_count(),
                    stats.err_count(),
                    stats.entities_total(),
                    stats.relations_total(),
                    total_bytes,
                    start.elapsed().as_millis(),
                    pruned_note
                );
                telemetry::record_event(
                    &conn,
                    EventInput {
                        session_id: session_id.as_deref(),
                        kind: EventKind::Index,
                        feature: "codegraph_index",
                        filter_id: Some("workspace"),
                        input_tokens: total_bytes as i64,
                        output_tokens: 0,
                        latency_ms: start.elapsed().as_millis() as i64,
                    },
                )?;
                if stats.err_count() > 0 && stats.ok_count() == 0 {
                    anyhow::bail!("every repo in the workspace failed to index");
                }
            } else if let Some(m) = &scip_manifest {
                // Key by the repo's canonical identity (main worktree) so
                // indexing from any git worktree updates one shared project; a
                // monorepo sub-project refreshes its subtree of it.
                let (project_key, subtree) = match project {
                    Some(p) => (p, String::new()),
                    None => divergence::index_scope(&repo),
                };
                // A manifest describes the whole project, not a difference
                // from it, so it always writes the base graph.
                warn_if_base_moves(
                    &repo,
                    engraph_codegraph::base_checkout(&conn, &project_key)?.as_deref(),
                );
                let scope = engraph_codegraph::IndexScope {
                    project: &project_key,
                    subtree: &subtree,
                };
                let _lock = engraph_codegraph::acquire_index_lock_wait(&project_key)?;
                let stats = engraph_codegraph::index_scip_manifest(&conn, m, scope, effective_gc)?;
                divergence::record_index_commit(
                    &conn,
                    &project_key,
                    &subtree,
                    &repo,
                    &engraph_codegraph::IndexMode {
                        source: engraph_codegraph::IndexSource::Manifest,
                        ..Default::default()
                    },
                )?;
                telemetry::record_event(
                    &conn,
                    EventInput {
                        session_id: session_id.as_deref(),
                        kind: EventKind::Index,
                        feature: "codegraph_index",
                        filter_id: Some(stats.driver_name),
                        input_tokens: stats.scip_bytes as i64,
                        output_tokens: 0,
                        latency_ms: start.elapsed().as_millis() as i64,
                    },
                )?;
                let pruned_note = if stats.entities_pruned > 0 {
                    format!(", {} pruned", stats.entities_pruned)
                } else {
                    String::new()
                };
                println!(
                    "indexed {} ({} entities, {} relations, {} SCIP bytes, {}ms, driver={}){}",
                    scope_label(&project_key, &subtree),
                    stats.entities_inserted,
                    stats.relations_inserted,
                    stats.scip_bytes,
                    stats.elapsed_ms,
                    stats.driver_name,
                    pruned_note
                );
            } else {
                // Key by the repo's canonical identity (main worktree) so
                // indexing from any git worktree updates one shared project; a
                // monorepo sub-project refreshes its subtree of it.
                let (project_key, subtree) = match project {
                    Some(p) => (p, String::new()),
                    None => divergence::index_scope(&repo),
                };
                // Only the base checkout writes the base graph; any other
                // worktree writes its own overlay (plan 10, step 7).
                if index_route(&conn, &repo, &project_key, full)? == IndexRoute::Overlay {
                    let worktree =
                        checkout_path(&repo).unwrap_or_else(|| repo.to_string_lossy().into_owned());
                    println!(
                        "{worktree} is not the base checkout of {project_key}: indexing its \
                         overlay (use --full to move the base here)"
                    );
                    run_overlay_index(
                        &conn,
                        &repo,
                        &project_key,
                        &worktree,
                        go,
                        dry_run,
                        session_id.as_deref(),
                        start,
                    )?;
                } else {
                    warn_if_base_moves(
                        &repo,
                        engraph_codegraph::base_checkout(&conn, &project_key)?.as_deref(),
                    );
                    let _lock = engraph_codegraph::acquire_index_lock_wait(&project_key)?;
                    let stats = index_single(
                        &conn,
                        &repo,
                        scip.as_deref(),
                        lang.as_deref(),
                        &project_key,
                        &subtree,
                        effective_bazel_symbols,
                        go,
                        effective_gc,
                    )?;
                    // A full run of the whole project makes this checkout the
                    // base checkout, and records the commit it read.
                    if subtree.is_empty()
                        && let Some(worktree) = checkout_path(&repo)
                        && let Some((_, commit)) =
                            engraph_codegraph::indexed_commits(&conn, &project_key)?
                                .into_iter()
                                .find(|(sub, _)| sub.is_empty())
                    {
                        engraph_codegraph::record_base(&conn, &project_key, &worktree, &commit)?;
                    }
                    telemetry::record_event(
                        &conn,
                        EventInput {
                            session_id: session_id.as_deref(),
                            kind: EventKind::Index,
                            feature: "codegraph_index",
                            filter_id: Some(stats.driver_name),
                            input_tokens: stats.scip_bytes as i64,
                            output_tokens: 0,
                            latency_ms: start.elapsed().as_millis() as i64,
                        },
                    )?;
                }
            }
            if let Some(note) =
                output::stale_normalization_note(&engraph_codegraph::stale_normalization(&conn)?)
            {
                eprintln!("{note}");
            }
        }
        Cmd::Subgraph {
            symbol,
            max_nodes,
            json,
        } => {
            let start = Instant::now();
            // The lookup reads the view of this checkout: its overlay over
            // the base graph.
            if let Ok(cwd) = std::env::current_dir() {
                use_worktree_view(&conn, &cwd);
            }
            // The caller's project goes first in an ambiguous match list.
            let current_project = std::env::current_dir().ok().map(|c| canonical_repo_key(&c));
            let neighborhood = engraph_codegraph::subgraph_for_in(
                &conn,
                &symbol,
                max_nodes,
                current_project.as_deref(),
            )?;
            // Resolve source against the current worktree first, so a symbol
            // indexed from another checkout still reads from where you're working.
            let cur_root = std::env::current_dir()
                .ok()
                .and_then(|c| git_current_toplevel(&c));
            let mut body = if json {
                serde_json::to_string_pretty(&neighborhood)?
            } else {
                let note = std::env::current_dir()
                    .ok()
                    .and_then(|c| divergence::graph_behind_note(&conn, &c));
                note.unwrap_or_default()
                    + &engraph_codegraph::format_markdown(
                        &neighborhood,
                        engraph_codegraph::subgraph::DEFAULT_BYTE_CAP,
                    )
            };
            telemetry::record_event(
                &conn,
                EventInput {
                    session_id: std::env::var("CLAUDE_SESSION_ID").ok().as_deref(),
                    kind: EventKind::Retrieve,
                    feature: "subgraph",
                    filter_id: Some("subgraph"),
                    // Baseline = the source the subgraph stands in for (the
                    // symbol's definition file). saved = baseline - body.
                    input_tokens: engraph_codegraph::subgraph::avoided_read_tokens(
                        &neighborhood,
                        cur_root.as_deref(),
                    ) as i64,
                    output_tokens: tokens::count(&body) as i64,
                    latency_ms: start.elapsed().as_millis() as i64,
                },
            )?;
            if !body.ends_with('\n') {
                body.push('\n');
            }
            output::write_stdout(&body)?;
        }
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
            // Digests are keyed by the session's raw cwd, which differs from the
            // canonical key inside a linked worktree, so look under both.
            let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
            let project = resolve_project(project)?;
            let current = std::env::var("CLAUDE_SESSION_ID").ok();
            match engraph_ingest::latest_digest(&conn, &[&project, &cwd], current.as_deref())? {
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

/// Which breakdown sections `engraph gain` should emit. `--all` is expanded into
/// the relevant flags by the caller; the default (every field false / None) is a
/// summary plus the per-`(kind, feature)` table.
struct GainOpts {
    by_filter: bool,
    by_project: bool,
    by_session: bool,
    daily: bool,
    weekly: bool,
    monthly: bool,
    reads: bool,
    index: bool,
    graph: bool,
    history: Option<usize>,
}

impl GainOpts {
    /// No breakdown requested → render the default `(kind, feature)` table.
    fn is_default(&self) -> bool {
        !self.by_filter
            && !self.by_project
            && !self.by_session
            && !self.daily
            && !self.weekly
            && !self.monthly
            && !self.reads
            && !self.index
            && !self.graph
            && self.history.is_none()
    }
}

const GRAPH_DAYS: i64 = 30;

fn run_gain(conn: &db::PooledConn, fmt: GainFormat, opts: GainOpts) -> Result<()> {
    use engraph_core::telemetry::{Scope, TimeBucket};

    let summary = telemetry::gain_summary(conn)?;
    // Always computed: the headline answer to "where do the savings come from".
    let by_source = telemetry::gain_by_source(conn)?;
    let kind_feature = opts
        .is_default()
        .then(|| telemetry::gain_report(conn))
        .transpose()?;
    let by_filter = opts
        .by_filter
        .then(|| telemetry::gain_report_by_filter(conn))
        .transpose()?;
    let by_project = opts
        .by_project
        .then(|| telemetry::gain_by_scope(conn, Scope::Project))
        .transpose()?;
    let by_session = opts
        .by_session
        .then(|| telemetry::gain_by_scope(conn, Scope::Session))
        .transpose()?;
    let daily = opts
        .daily
        .then(|| telemetry::gain_by_time(conn, TimeBucket::Daily))
        .transpose()?;
    let weekly = opts
        .weekly
        .then(|| telemetry::gain_by_time(conn, TimeBucket::Weekly))
        .transpose()?;
    let monthly = opts
        .monthly
        .then(|| telemetry::gain_by_time(conn, TimeBucket::Monthly))
        .transpose()?;
    let reads = opts
        .reads
        .then(|| telemetry::gain_reads(conn))
        .transpose()?;
    let index = opts
        .index
        .then(|| telemetry::gain_index(conn))
        .transpose()?;
    let history = opts
        .history
        .map(|n| telemetry::gain_history(conn, n.max(1)))
        .transpose()?;
    let graph = opts
        .graph
        .then(|| telemetry::gain_daily_series(conn, GRAPH_DAYS))
        .transpose()?;

    match fmt {
        GainFormat::Json => {
            let mut obj = serde_json::Map::new();
            obj.insert("summary".into(), serde_json::to_value(&summary)?);
            obj.insert("by_source".into(), serde_json::to_value(&by_source)?);
            if let Some(r) = &kind_feature {
                obj.insert("by_kind_feature".into(), serde_json::to_value(r)?);
            }
            if let Some(r) = &by_filter {
                obj.insert("by_filter".into(), serde_json::to_value(r)?);
            }
            if let Some(r) = &by_project {
                obj.insert("by_project".into(), serde_json::to_value(r)?);
            }
            if let Some(r) = &by_session {
                obj.insert("by_session".into(), serde_json::to_value(r)?);
            }
            if let Some(r) = &daily {
                obj.insert("daily".into(), serde_json::to_value(r)?);
            }
            if let Some(r) = &weekly {
                obj.insert("weekly".into(), serde_json::to_value(r)?);
            }
            if let Some(r) = &monthly {
                obj.insert("monthly".into(), serde_json::to_value(r)?);
            }
            if let Some(r) = &reads {
                obj.insert("reads".into(), serde_json::to_value(r)?);
            }
            if let Some(r) = &index {
                obj.insert("index".into(), serde_json::to_value(r)?);
            }
            if let Some(r) = &history {
                obj.insert("history".into(), serde_json::to_value(r)?);
            }
            if let Some(r) = &graph {
                obj.insert("graph".into(), serde_json::to_value(r)?);
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::Value::Object(obj))?
            );
        }
        GainFormat::Csv => {
            println!(
                "{}",
                csv_line(&[
                    "section",
                    "key",
                    "count",
                    "input_tk",
                    "output_tk",
                    "saved_tk",
                    "save%"
                ])
            );
            let p = |v: f64| format!("{v:.1}");
            let n = |v: i64| v.to_string();
            println!(
                "{}",
                csv_line(&[
                    "summary",
                    "",
                    &n(summary.commands),
                    &n(summary.input_tokens),
                    &n(summary.output_tokens),
                    &n(summary.saved_tokens),
                    &p(summary.save_pct),
                ])
            );
            for r in &by_source {
                println!(
                    "{}",
                    csv_line(&[
                        "by_source",
                        &r.source,
                        &n(r.count),
                        &n(r.input_tokens),
                        &n(r.output_tokens),
                        &n(r.saved_tokens),
                        &p(r.save_pct),
                    ])
                );
            }
            if let Some(rows) = &by_filter {
                for r in rows {
                    let pct = if r.input_tokens > 0 {
                        r.saved_tokens as f64 / r.input_tokens as f64 * 100.0
                    } else {
                        0.0
                    };
                    println!(
                        "{}",
                        csv_line(&[
                            "by_filter",
                            &r.filter_id,
                            &n(r.count),
                            &n(r.input_tokens),
                            &n(r.output_tokens),
                            &n(r.saved_tokens),
                            &p(pct),
                        ])
                    );
                }
            }
            for (section, rows) in [("by_project", &by_project), ("by_session", &by_session)] {
                if let Some(rows) = rows {
                    for r in rows {
                        println!(
                            "{}",
                            csv_line(&[
                                section,
                                &r.scope,
                                &n(r.count),
                                &n(r.input_tokens),
                                &n(r.output_tokens),
                                &n(r.saved_tokens),
                                &p(r.save_pct),
                            ])
                        );
                    }
                }
            }
            for (section, rows) in [
                ("daily", &daily),
                ("weekly", &weekly),
                ("monthly", &monthly),
            ] {
                if let Some(rows) = rows {
                    for r in rows {
                        println!(
                            "{}",
                            csv_line(&[
                                section,
                                &r.bucket,
                                &n(r.count),
                                &n(r.input_tokens),
                                &n(r.output_tokens),
                                &n(r.saved_tokens),
                                &p(r.save_pct),
                            ])
                        );
                    }
                }
            }
            // Reads are not savings: only count and tokens (in `input_tk`).
            if let Some(r) = &reads {
                for (key, count, tokens) in [
                    ("all", r.reads, r.read_tokens),
                    ("repeat", r.repeat_reads, r.repeat_tokens),
                    ("new_range", r.new_range_reads, r.new_range_tokens),
                ] {
                    println!(
                        "{}",
                        csv_line(&["reads", key, &n(count), &n(tokens), "", "", ""])
                    );
                }
            }
            // Index runs are not savings: runs and SCIP bytes (in `input_tk`).
            // The CSV has no time column; time is in text and JSON.
            for r in index.iter().flatten() {
                println!(
                    "{}",
                    csv_line(&[
                        "index",
                        &r.filter_id,
                        &n(r.runs),
                        &n(r.scip_bytes),
                        "",
                        "",
                        ""
                    ])
                );
            }
        }
        GainFormat::Text => {
            print_gain_summary(&summary);
            print_source_table(&by_source);
            if let Some(rows) = &kind_feature {
                print_gain_table(rows);
            }
            if let Some(rows) = &by_filter {
                println!("\nby filter");
                print_filter_gain_table(rows);
            }
            if let Some(rows) = &by_project {
                print_scope_table(rows, "project");
            }
            if let Some(rows) = &by_session {
                print_scope_table(rows, "session");
            }
            if let Some(rows) = &daily {
                print_time_table(rows, TimeBucket::Daily.label());
            }
            if let Some(rows) = &weekly {
                print_time_table(rows, TimeBucket::Weekly.label());
            }
            if let Some(rows) = &monthly {
                print_time_table(rows, TimeBucket::Monthly.label());
            }
            if let Some(r) = &reads {
                print_reads(r);
            }
            if let Some(rows) = &index {
                print_index_table(rows);
            }
            if let Some(rows) = &graph {
                print_graph(rows, GRAPH_DAYS);
            }
            if let Some(rows) = &history {
                print_history(rows);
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

/// Take the index lock for `project_key` without waiting, or explain who holds
/// it. For the `--if-changed` refresh, which yields to an active run; explicit
/// runs wait instead (`acquire_index_lock_wait`). The caller keeps the guard
/// alive for the whole run; the OS releases the lock when it is dropped or the
/// process ends. The outer `Result` is I/O trouble; the inner `Err` is the
/// held-lock message.
fn take_index_lock(project_key: &str) -> Result<std::result::Result<IndexLock, String>> {
    use engraph_codegraph::{Acquire, acquire_index_lock, held_message};
    Ok(match acquire_index_lock(project_key)? {
        Acquire::Acquired(lock) => Ok(lock),
        Acquire::Held { path, info } => Err(held_message(project_key, &path, &info)),
    })
}

/// `engraph index --full` from a checkout that is not the base moves the base
/// graph there: every other worktree then reads this branch's code as its
/// base, and computes its overlay against it. Allowed — the user asked for it
/// — but said out loud.
fn warn_if_base_moves(repo: &std::path::Path, base: Option<&str>) {
    let Some(base) = base else { return };
    let here = checkout_path(repo);
    if here.as_deref() != Some(base) {
        eprintln!(
            "warning: the base graph moves from {base} to {}; every worktree of the repo will \
             read this checkout's code as its base",
            repo.display()
        );
    }
}

/// The canonical path of the checkout containing `repo`, which is how an
/// overlay and `project_base` name a checkout.
fn checkout_path(repo: &std::path::Path) -> Option<String> {
    git_current_toplevel(repo)
        .and_then(|t| t.canonicalize().ok())
        .map(|t| t.to_string_lossy().into_owned())
}

/// Index the overlay of `worktree`: the files that differ from the base, and
/// only those. Shared by `--overlay` and by a plain index run in a checkout
/// that is not the base checkout.
#[allow(clippy::too_many_arguments)]
fn run_overlay_index(
    conn: &db::PooledConn,
    repo: &std::path::Path,
    project: &str,
    worktree: &str,
    go: engraph_codegraph::GoOptions,
    dry_run: bool,
    session_id: Option<&str>,
    start: Instant,
) -> Result<()> {
    let differing = divergence::overlay_files(conn, project, repo);
    let files = divergence::driver_indexed_only(conn, project, differing.clone());
    if files.len() != differing.len() {
        // Prebuilt-SCIP subtrees: engraph cannot produce rows that join their
        // base rows, so their files stay out of the overlay.
        println!(
            "  skip {} file(s) under a subtree indexed from prebuilt SCIP",
            differing.len() - files.len()
        );
    }
    if dry_run {
        println!(
            "dry-run: overlay of {worktree}: {} file(s) differ from the base",
            files.len()
        );
        for f in files.iter().take(20) {
            println!("  {}{}", f.path, if f.deleted { " (deleted)" } else { "" });
        }
        return Ok(());
    }
    // The state the overlay is computed from, captured before the indexer
    // runs: an edit made while it runs then leaves the overlay stale, and the
    // next check runs it again, instead of reading as covered when it is not.
    let tree = divergence::working_tree_id(repo);
    let digest = divergence::base_digest(conn, project);
    if files.is_empty() && !differing.is_empty() {
        // Every differing file is under a prebuilt-SCIP subtree: nothing
        // engraph can index, and nothing to store — but the decision was made
        // from this state, so record it and let the staleness check go quiet.
        println!("overlay {worktree}: nothing engraph can index; left as it was");
        engraph_codegraph::record_overlay_state(conn, worktree, project, tree.as_deref(), &digest)?;
        return Ok(());
    }
    let _lock = engraph_codegraph::acquire_index_lock_wait(project)?;
    let stats = engraph_codegraph::index_overlay(conn, repo, project, worktree, &files, go)?;
    engraph_codegraph::record_overlay_state(conn, worktree, project, tree.as_deref(), &digest)?;
    println!(
        "overlay {worktree}: {} file(s), {} document(s) indexed, {} entities, {} relations ({}ms)",
        stats.files,
        stats.documents_loaded,
        stats.entities_inserted,
        stats.relations_inserted,
        start.elapsed().as_millis()
    );
    telemetry::record_event(
        conn,
        EventInput {
            session_id,
            kind: EventKind::Index,
            feature: "codegraph_index",
            filter_id: Some("overlay"),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: start.elapsed().as_millis() as i64,
        },
    )?;
    Ok(())
}

/// Point this connection's lookups at the view of the checkout `cwd` is in:
/// the base graph with that checkout's overlay over it (plan 10, step 13).
/// Best effort — without it the lookups read the base graph, as before.
pub(crate) fn use_worktree_view(conn: &db::PooledConn, cwd: &std::path::Path) {
    let Some(worktree) = checkout_path(cwd) else {
        return;
    };
    let project = canonical_repo_key(cwd);
    if let Err(e) = engraph_codegraph::install_worktree_view(conn, &project, &worktree) {
        tracing::warn!(error = %e, "worktree view: reading the base graph instead");
    }
}

/// What an index run in this checkout writes (plan 10, part 2, step 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexRoute {
    /// The base graph that every worktree of the repo reads.
    Base,
    /// The overlay of this checkout alone.
    Overlay,
}

/// Where an index run in `repo` files its rows.
///
/// `--full` always writes the base, and so does the first index run of a
/// project: an overlay is a difference from a base, so something must write
/// one first — which is also how a bare-repo layout, where no checkout is the
/// main worktree, gets a base at all. After that only the base checkout
/// (`index::base_checkout`) writes the base; every other worktree writes its
/// overlay, so a session in one worktree cannot replace the graph the others
/// read.
fn index_route(
    conn: &db::PooledConn,
    repo: &std::path::Path,
    project: &str,
    full: bool,
) -> Result<IndexRoute> {
    if full {
        return Ok(IndexRoute::Base);
    }
    if engraph_codegraph::indexed_commits(conn, project)?.is_empty() {
        return Ok(IndexRoute::Base);
    }
    Ok(if divergence::is_base_checkout(conn, project, repo) {
        IndexRoute::Base
    } else {
        IndexRoute::Overlay
    })
}

/// Index one repo — or one sub-project of a monorepo, when `subtree` is
/// non-empty — into `project_key`, record the commit it was indexed at and
/// how, and print the summary line. Shared by a plain `engraph index <repo>` and each
/// subtree of an `--if-changed` refresh; the caller records telemetry, since a
/// refresh reports one row for the whole run rather than one per subtree.
#[allow(clippy::too_many_arguments)]
fn index_single(
    conn: &db::PooledConn,
    repo: &std::path::Path,
    scip: Option<&std::path::Path>,
    lang: Option<&str>,
    project_key: &str,
    subtree: &str,
    bazel_symbols: bool,
    go: engraph_codegraph::GoOptions,
    gc: bool,
) -> Result<engraph_codegraph::IndexStats> {
    let scope = engraph_codegraph::IndexScope {
        project: project_key,
        subtree,
    };
    let stats =
        engraph_codegraph::index_repo_in(conn, repo, scip, lang, scope, bazel_symbols, go, gc)?;
    let mode = engraph_codegraph::IndexMode {
        source: if scip.is_some() {
            engraph_codegraph::IndexSource::Scip
        } else {
            engraph_codegraph::IndexSource::Drivers
        },
        lang: lang.map(str::to_string),
        bazel_symbols,
        go_tags: go.tags.map(str::to_string),
        go_tests: go.tests,
    };
    divergence::record_index_commit(conn, project_key, subtree, repo, &mode)?;
    let pruned_note = if stats.entities_pruned > 0 {
        format!(", {} pruned", stats.entities_pruned)
    } else {
        String::new()
    };
    println!(
        "indexed {} ({} entities, {} relations, {} SCIP bytes, {}ms, driver={}){}",
        scope_label(project_key, subtree),
        stats.entities_inserted,
        stats.relations_inserted,
        stats.scip_bytes,
        stats.elapsed_ms,
        stats.driver_name,
        pruned_note
    );
    print_symbol_langs(&stats.symbol_langs, "  ");
    Ok(stats)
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
pub(crate) fn canonical_repo_key(start: &std::path::Path) -> String {
    if let Some(root) = engraph_core::utils::main_worktree(start) {
        return root;
    }
    start
        .canonicalize()
        .unwrap_or_else(|_| start.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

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
