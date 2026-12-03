//! `engraph subgraph`: a 2-hop codegraph neighborhood for a symbol.

use anyhow::Result;
use engraph_core::{
    db,
    models::EventKind,
    telemetry::{self, EventInput},
    tokens,
};
use std::time::Instant;

use crate::output;
use crate::{canonical_repo_key, divergence, git_current_toplevel, use_worktree_view};

pub(crate) fn run(
    conn: &db::PooledConn,
    symbol: String,
    max_nodes: usize,
    json: bool,
) -> Result<()> {
    let start = Instant::now();
    // The lookup reads the view of this checkout: its overlay over
    // the base graph.
    if let Ok(cwd) = std::env::current_dir() {
        use_worktree_view(&conn, &cwd);
    }
    // The caller's project goes first in an ambiguous match list.
    let current_project = std::env::current_dir().ok().map(|c| canonical_repo_key(&c));
    let neighborhood =
        engraph_codegraph::subgraph_for_in(&conn, &symbol, max_nodes, current_project.as_deref())?;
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
    Ok(())
}
