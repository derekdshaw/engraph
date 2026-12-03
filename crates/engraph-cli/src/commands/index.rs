//! `engraph index`: the dispatch arm and the index-only helpers.

use anyhow::Result;
use engraph_codegraph::IndexLock;
use engraph_core::{
    db,
    models::EventKind,
    telemetry::{self, EventInput},
};
use std::path::PathBuf;
use std::time::Instant;

use crate::cli::IndexArgs;
use crate::output::{self, print_repo_plan, print_symbol_langs, print_workspace_plan, scope_label};
use crate::{canonical_repo_key, checkout_path, divergence, git_current_toplevel};

pub(crate) fn run(conn: &db::PooledConn, args: IndexArgs) -> Result<()> {
    let IndexArgs {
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
    } = args;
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
        let worktree = checkout_path(&repo).unwrap_or_else(|| repo.to_string_lossy().into_owned());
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
                && let Some((_, commit)) = engraph_codegraph::indexed_commits(&conn, &project_key)?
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
    Ok(())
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
