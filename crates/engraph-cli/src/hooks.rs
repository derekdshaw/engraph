use anyhow::Result;
use engraph_core::{
    budget, db,
    models::EventKind,
    telemetry::{self, EventInput},
    tokens,
};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::cli::HookClient;
use crate::redirect::{emit_subgraph_deny, try_subgraph_redirect, try_subgraph_redirect_for_bash};
use crate::rewrite::{RewriteOutcome, is_python_heredoc_edit, try_auto_rewrite};

/// Hard cap for the session-start brief, in bytes. Clients inject this into
/// context at session start; keep it small.
const MAX_BRIEF_BYTES: usize = 2048;

pub(crate) fn run_session_start_hook(conn: &db::PooledConn, client: HookClient) -> Result<()> {
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;

    let parsed: Option<serde_json::Value> = if buf.trim().is_empty() {
        None
    } else {
        // Malformed JSON falls back to "no stdin info" rather than failing the hook.
        serde_json::from_str(&buf).ok()
    };
    let cwd = match parsed.as_ref() {
        Some(v) => v.get("cwd").and_then(|c| c.as_str()).map(|s| s.to_string()),
        None => std::env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned()),
    };
    let session_id = parsed
        .as_ref()
        .and_then(|v| v.get("session_id").and_then(|c| c.as_str()))
        .map(|s| s.to_string());

    // Catch-up capture: end-of-turn ingest only fires on clean hook delivery, so
    // killed or abruptly-closed sessions can be missed. Sweep the project's
    // transcripts here (incremental + idempotent via `ingestion_log`), which
    // recovers anything a missed SessionEnd/Stop dropped on the next start.
    ingest_project_transcripts(
        conn,
        client,
        parsed.as_ref(),
        cwd.as_deref(),
        session_id.as_deref(),
    );

    let mut signal_sections: Vec<String> = Vec::new();
    if let Some(cwd) = cwd.as_deref() {
        // Memory is keyed by the canonical repo identity (the main worktree), so
        // a brief shown in any worktree of a repo surfaces the same signals that
        // `engraph save/remember/bug` stored via `resolve_project`.
        let project = crate::canonical_repo_key(std::path::Path::new(cwd));
        let project = project.as_str();
        let dnr = recent_do_not_repeat(conn, project, 5)?;
        if !dnr.is_empty() {
            signal_sections.push("## do-not-repeat".to_string());
            for r in dnr {
                signal_sections.push(format!("- {r}"));
            }
        }
        let bugs = open_bugs(conn, project, 5)?;
        if !bugs.is_empty() {
            signal_sections.push("## open bugs".to_string());
            for b in bugs {
                signal_sections.push(format!("- {b}"));
            }
        }
        // Ahead of decisions: those alone overflow MAX_BRIEF_BYTES, so anything
        // after them is truncated away. Digests are keyed by the raw cwd.
        let last = engraph_ingest::latest_digest(conn, &[project], session_id.as_deref())?;
        if let Some((d, (prompt, reply))) = last.as_ref().and_then(|d| Some((d, d.last_turn()?))) {
            signal_sections.push(format!(
                "## last session ({} UTC; full digest: `engraph resume`)",
                d.ts
            ));
            signal_sections.push(format!("- asked: {}", first_line_clipped(prompt)));
            if let Some(reply) = reply {
                signal_sections.push(format!("- replied: {}", first_line_clipped(reply)));
            }
        }
        let decisions = recent_decisions(conn, project, 5)?;
        if !decisions.is_empty() {
            signal_sections.push("## decisions".to_string());
            for d in decisions {
                signal_sections.push(format!("- {d}"));
            }
        }
        // Refresh the codegraph in the background (`engraph index
        // --if-changed`), but only for a repo that was indexed by hand at
        // least once: a cold first index can run for minutes and pull
        // toolchains, which is a choice the user makes, not the hook. From
        // the base checkout the child refreshes the base graph; from any
        // other worktree it brings that worktree's overlay up to date, and
        // exits without indexing when the overlay is current
        // (`divergence::overlay_stale`), so a session in an unchanged
        // worktree costs a few git commands (plan 10, step 12).
        if auto_index_enabled()
            && engraph_codegraph::indexed_commits(conn, project)
                .map(|c| !c.is_empty())
                .unwrap_or(false)
        {
            spawn_detached_index(Path::new(cwd));
        }
    }
    if let Some(sid) = session_id.as_deref() {
        let g = budget::get_or_init(conn, sid)?;
        // Surface when usage is non-zero OR limits diverge from defaults.
        let limits_default =
            g.soft == budget::DEFAULT_SOFT_LIMIT && g.hard == budget::DEFAULT_HARD_LIMIT;
        if g.used > 0 || !limits_default {
            signal_sections.push(format!(
                "## budget\nsession={sid} used={used} soft={soft} hard={hard} level={lvl}",
                used = g.used,
                soft = g.soft,
                hard = g.hard,
                lvl = g.escalation_level()
            ));
        }
    }

    // Empty brief on a truly-fresh project: zero injected tokens.
    let body = if signal_sections.is_empty() {
        String::new()
    } else {
        let mut full = String::new();
        if let Some(cwd) = cwd.as_deref() {
            full.push_str(&format!("# engraph brief — {cwd}\n"));
        }
        full.push_str(&signal_sections.join("\n"));
        truncate_to_bytes(&full, MAX_BRIEF_BYTES)
    };

    let start = Instant::now();
    let decision = session_start_output(client, &body);
    println!("{decision}");

    if !body.is_empty() {
        telemetry::record_event(
            conn,
            EventInput {
                session_id: session_id.as_deref(),
                kind: EventKind::Hook,
                feature: "session_brief",
                filter_id: Some("session_start"),
                input_tokens: 0,
                output_tokens: tokens::count(&body) as i64,
                latency_ms: start.elapsed().as_millis() as i64,
            },
        )?;
    }
    Ok(())
}

/// `ENGRAPH_AUTO_INDEX=0|false|no|off` turns the SessionStart refresh off.
fn auto_index_enabled() -> bool {
    !std::env::var("ENGRAPH_AUTO_INDEX").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

/// Where the detached refresh writes its output: `auto-index.log` in the
/// engraph data directory, beside the database. The hook's own stdout is the
/// client protocol, so the child's can't go there, and `/dev/null` would hide
/// indexer failures.
pub(crate) fn auto_index_log_path() -> Option<PathBuf> {
    Some(db::default_db_path().ok()?.parent()?.join("auto-index.log"))
}

/// The log opened for appending, with a dated header for this run written
/// first so consecutive runs can be told apart (the child's own lines carry
/// no timestamp).
fn auto_index_log(cwd: &Path) -> Option<std::fs::File> {
    use std::io::Write;
    let path = auto_index_log_path()?;
    std::fs::create_dir_all(path.parent()?).ok()?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()?;
    let _ = writeln!(
        f,
        "=== {} engraph index --if-changed --auto {} (from session-start hook)",
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        cwd.display()
    );
    Some(f)
}

/// Start `engraph index --if-changed <cwd>` as a detached process — its own
/// process group (session on Windows), stdin closed, output to the log — and
/// return without waiting, so the brief isn't held up and the client sees no
/// inherited pipe keeping the hook "running". Failure to spawn is logged and
/// otherwise ignored: a refresh is best-effort.
fn spawn_detached_index(cwd: &Path) {
    use std::process::{Command, Stdio};
    let Ok(exe) = std::env::current_exe() else {
        tracing::warn!("auto-index: can't locate the engraph binary");
        return;
    };
    let (out, err) = match auto_index_log(cwd) {
        Some(f) => match f.try_clone() {
            Ok(f2) => (Stdio::from(f), Stdio::from(f2)),
            Err(_) => (Stdio::from(f), Stdio::null()),
        },
        None => (Stdio::null(), Stdio::null()),
    };
    let mut cmd = Command::new(exe);
    cmd.args(["index", "--if-changed", "--auto"])
        .arg(cwd)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    detach(&mut cmd);
    match cmd.spawn() {
        // Dropping the handle without waiting is the point: the child is
        // reparented when the hook exits.
        Ok(child) => tracing::info!(pid = child.id(), cwd = %cwd.display(), "auto-index started"),
        Err(e) => tracing::warn!(error = %e, "auto-index: spawn failed"),
    }
}

/// Put `cmd` in its own process group (session on Windows), so a
/// SIGINT/SIGHUP aimed at the hook's group doesn't take the child with it.
fn detach(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
}

fn session_start_output(client: HookClient, body: &str) -> serde_json::Value {
    match client {
        HookClient::Claude => serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "SessionStart",
                "additionalContext": body,
            }
        }),
        HookClient::Codex => serde_json::json!({
            "systemMessage": body,
        }),
    }
}

/// Best-effort catch-up ingest of missed client transcripts for this project.
/// Per-file errors are logged and skipped, and the whole pass is a no-op if the
/// transcript root can't be located — a broken transcript never blocks the brief.
/// `ingest_file` tracks byte offsets in `ingestion_log`, so re-running each
/// session start only reads bytes appended since last time.
fn ingest_project_transcripts(
    conn: &db::PooledConn,
    client: HookClient,
    parsed: Option<&serde_json::Value>,
    cwd: Option<&str>,
    session_id: Option<&str>,
) {
    let Some((dir, scanned, inserted)) = (match client {
        HookClient::Claude => ingest_claude_project_transcripts(conn, parsed, cwd),
        HookClient::Codex => ingest_codex_project_transcripts(conn, cwd),
    }) else {
        return;
    };

    // Cost scales with the project's lifetime session count (one open+seek per
    // transcript every start); surface it so the scan can't grow silently.
    tracing::debug!(scanned, inserted, dir = %dir.display(), client = ?client, "session-start catch-up ingest");
    if inserted > 0 {
        telemetry::record_event(
            conn,
            EventInput {
                session_id,
                kind: EventKind::Hook,
                feature: "session_ingest",
                filter_id: Some("session_start"),
                input_tokens: 0,
                output_tokens: inserted as i64,
                latency_ms: 0,
            },
        )
        .ok();
    }
}

fn ingest_claude_project_transcripts(
    conn: &db::PooledConn,
    parsed: Option<&serde_json::Value>,
    cwd: Option<&str>,
) -> Option<(PathBuf, usize, usize)> {
    let dir = transcript_dir(parsed, cwd)?;
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) => {
            tracing::debug!(?e, dir = %dir.display(), "no transcript dir to ingest");
            return None;
        }
    };
    let mut inserted = 0usize;
    let mut scanned = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        // Top-level session transcripts only; `read_dir` is non-recursive, so
        // per-session `subagents/` sidechains are skipped automatically.
        if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        scanned += 1;
        inserted += ingest_transcript_file(conn, &path);
    }
    Some((dir, scanned, inserted))
}

fn ingest_codex_project_transcripts(
    conn: &db::PooledConn,
    cwd: Option<&str>,
) -> Option<(PathBuf, usize, usize)> {
    let project = crate::canonical_repo_key(Path::new(cwd?));
    let root = codex_sessions_dir()?;
    let mut stack = vec![root.clone()];
    let mut inserted = 0usize;
    let mut scanned = 0usize;

    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(?e, dir = %dir.display(), "no Codex transcript dir to ingest");
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(e) => {
                    tracing::debug!(?e, path = %path.display(), "cannot inspect transcript path");
                    continue;
                }
            };
            if file_type.is_dir() {
                if path.file_name().and_then(|s| s.to_str()) != Some("subagents") {
                    stack.push(path);
                }
                continue;
            }
            if !file_type.is_file() || path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            scanned += 1;
            if codex_transcript_project(&path).as_deref() == Some(project.as_str()) {
                inserted += ingest_transcript_file(conn, &path);
            }
        }
    }
    Some((root, scanned, inserted))
}

fn ingest_transcript_file(conn: &db::PooledConn, path: &Path) -> usize {
    match engraph_ingest::ingest_file(conn, path) {
        Ok(s) => s.messages_inserted,
        Err(e) => {
            tracing::warn!(?e, path = %path.display(), "session-start ingest failed; skipping");
            0
        }
    }
}

fn codex_sessions_dir() -> Option<PathBuf> {
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))?;
    Some(home.join("sessions"))
}

fn codex_transcript_project(path: &Path) -> Option<String> {
    let cwd = engraph_ingest::peek_codex_header(path)?.cwd?;
    Some(crate::canonical_repo_key(Path::new(&cwd)))
}

/// Locate the directory holding this project's transcripts. Prefer the parent
/// of the current session's `transcript_path` (exact, encoding-agnostic); fall
/// back to reconstructing Claude Code's
/// `~/.claude/projects/<cwd-with-slashes-as-dashes>` layout from `cwd`.
fn transcript_dir(parsed: Option<&serde_json::Value>, cwd: Option<&str>) -> Option<PathBuf> {
    if let Some(parent) = parsed
        .and_then(|v| v.get("transcript_path"))
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .and_then(|tp| Path::new(tp).parent())
    {
        return Some(parent.to_path_buf());
    }
    let home = std::env::var("HOME").ok()?;
    let encoded = cwd?.replace('/', "-");
    Some(
        Path::new(&home)
            .join(".claude")
            .join("projects")
            .join(encoded),
    )
}

const TRUNCATE_MARKER: &str = "\n…[truncated]";

/// Max chars of a digest line quoted in the brief's `## last session`.
const LAST_SESSION_LINE_CHARS: usize = 160;

fn first_line_clipped(s: &str) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    if line.chars().count() <= LAST_SESSION_LINE_CHARS {
        return line.to_string();
    }
    let mut out: String = line.chars().take(LAST_SESSION_LINE_CHARS).collect();
    out.push('…');
    out
}

fn truncate_to_bytes(s: &str, max: usize) -> String {
    engraph_core::text::truncate_bytes(s, max, TRUNCATE_MARKER)
}

fn recent_do_not_repeat(conn: &db::PooledConn, project: &str, limit: i64) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT rule FROM do_not_repeat WHERE project = ?1 ORDER BY ts DESC LIMIT ?2")?;
    let out = stmt
        .query_map(rusqlite::params![project, limit], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(out)
}

fn open_bugs(conn: &db::PooledConn, project: &str, limit: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT summary FROM bugs WHERE project = ?1 AND resolved = 0 ORDER BY ts DESC LIMIT ?2",
    )?;
    let out = stmt
        .query_map(rusqlite::params![project, limit], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(out)
}

fn recent_decisions(conn: &db::PooledConn, project: &str, limit: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT content FROM context_items \
         WHERE project = ?1 \
           AND kind IN ('decision','architecture','convention','performance') \
         ORDER BY ts DESC LIMIT ?2",
    )?;
    let out = stmt
        .query_map(rusqlite::params![project, limit], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(out)
}

pub(crate) fn run_pre_bash_hook(conn: &db::PooledConn) -> Result<()> {
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    if buf.trim().is_empty() {
        return Ok(());
    }
    let v: serde_json::Value = match serde_json::from_str::<serde_json::Value>(&buf) {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };
    let command = v
        .pointer("/tool_input/command")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if command.is_empty() {
        return Ok(());
    }

    // Subgraph redirect wins over the compression rewrite: `rg <symbol>` or
    // `grep <symbol>` on an indexed bareword (1-8 matches) gets a deny+suggest
    // pointing at `engraph subgraph <symbol>`. That's an order of magnitude
    // smaller than even the compressed grep output, and gives structured edges.
    let session_id = hook_session_id(&v);
    if let Some(reason) = try_subgraph_redirect_for_bash(&command, conn, hook_cwd(&v).as_deref()) {
        emit_subgraph_deny(conn, session_id.as_deref(), &reason, "grep_redirect");
        return Ok(());
    }

    if is_python_heredoc_edit(&command) {
        record_hook_event(conn, session_id.as_deref(), "python_edit", None);
    }

    match try_auto_rewrite(&command) {
        RewriteOutcome::Rewrite {
            new_command,
            filter_ids,
        } => {
            let decision = serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "allow",
                    "updatedInput": { "command": new_command }
                }
            });
            println!("{decision}");
            for filter_id in filter_ids {
                record_hook_event(conn, session_id.as_deref(), "cmd_rewrite", Some(filter_id));
            }
        }
        RewriteOutcome::Passthrough => {}
    }
    Ok(())
}

/// A zero-token `hook` event: a count, best effort.
fn record_hook_event(
    conn: &db::PooledConn,
    session_id: Option<&str>,
    feature: &'static str,
    filter_id: Option<&'static str>,
) {
    telemetry::record_event(
        conn,
        EventInput {
            session_id,
            kind: EventKind::Hook,
            feature,
            filter_id,
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 0,
        },
    )
    .ok();
}

/// The session's working directory from a PreToolUse payload, else this
/// process's (Claude Code runs hooks from the session's directory).
fn hook_cwd(v: &serde_json::Value) -> Option<PathBuf> {
    v.get("cwd")
        .and_then(|c| c.as_str())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
}

/// The session of a hook: `CLAUDE_SESSION_ID` when set, else the payload's
/// `session_id` (Codex sends only the payload).
fn hook_session_id(v: &serde_json::Value) -> Option<String> {
    std::env::var("CLAUDE_SESSION_ID").ok().or_else(|| {
        v.pointer("/session_id")
            .and_then(|s| s.as_str())
            .map(str::to_string)
    })
}

/// PreToolUse(Grep) hook: redirect bareword Grep on an indexed symbol to
/// `engraph subgraph`. See `try_subgraph_redirect` for the gate.
pub(crate) fn run_pre_grep_hook(conn: &db::PooledConn) -> Result<()> {
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    if buf.trim().is_empty() {
        return Ok(());
    }
    let v: serde_json::Value = match serde_json::from_str::<serde_json::Value>(&buf) {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };
    let pattern = v
        .pointer("/tool_input/pattern")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if let Some(reason) = try_subgraph_redirect(&pattern, conn, hook_cwd(&v).as_deref()) {
        emit_subgraph_deny(
            conn,
            hook_session_id(&v).as_deref(),
            &reason,
            "grep_redirect",
        );
    }
    Ok(())
}

/// PostToolUse(Read) hook: when Claude reads a file that engraph has indexed,
/// append a listing of symbols defined in that file (name, line range,
/// signature) as `additionalContext`. Often answers "what's in this file"
/// without a follow-up subgraph or grep.
pub(crate) fn run_post_read_hook(conn: &db::PooledConn) -> Result<()> {
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    if buf.trim().is_empty() {
        return Ok(());
    }
    let v: serde_json::Value = match serde_json::from_str::<serde_json::Value>(&buf) {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };
    let file_path = v
        .pointer("/tool_input/file_path")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .trim();
    if file_path.is_empty() {
        return Ok(());
    }
    // Claude's Read sends absolute paths; the codegraph stores repo-relative
    // ones under the repo's key. Relative paths match any project as before.
    let (project, indexed_path) = match crate::divergence::indexed_location(Path::new(file_path)) {
        Some((project, rel)) => (Some(project), rel),
        None => (None, file_path.to_string()),
    };
    // The listing comes from the view of the checkout the file is in, so a
    // worktree sees the symbols of its own copy (plan 10, step 13).
    let _view = Path::new(file_path)
        .parent()
        .and_then(|dir| crate::use_worktree_view(conn, dir));
    let entities =
        engraph_codegraph::subgraph::entities_in_file(conn, project.as_deref(), &indexed_path, 30);
    let context = match &entities {
        Ok(e) if !e.is_empty() => Some(truncate_to_bytes(
            &build_read_context(file_path, e),
            MAX_BRIEF_BYTES,
        )),
        _ => None,
    };
    if let Some(context) = &context {
        let decision = serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "additionalContext": context
            }
        });
        println!("{decision}");
    }
    // The tokenizer takes ~70 ms to start in each process; count in a
    // detached child so Claude does not wait for it.
    spawn_record_read(&read_record(&v, file_path, context.as_deref()));
    entities.map(|_| ())
}

/// What `record-read` needs of one read. The hook extracts it so that only
/// the text to count crosses the pipe, not the base64 of an image or PDF.
#[derive(serde::Serialize, serde::Deserialize)]
struct ReadRecord<'a> {
    #[serde(borrow)]
    session_id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    file_path: Cow<'a, str>,
    #[serde(borrow)]
    read_type: Cow<'a, str>,
    /// `startLine+numLines` of a text read, the `pages` of a PDF read.
    range: Option<String>,
    /// The text that Claude received: `file.content` of a text read (only
    /// the lines that `offset`/`limit` selected, without the line-number
    /// prefixes Claude sees), the cell sources of a notebook. Empty for an
    /// image or PDF: base64 the tokenizer cannot measure, so 0 tokens; the
    /// read type keeps them apart in reports.
    #[serde(borrow)]
    texts: Vec<Cow<'a, str>>,
    #[serde(borrow)]
    augment: Option<Cow<'a, str>>,
}

fn read_record<'a>(
    v: &'a serde_json::Value,
    file_path: &'a str,
    augment: Option<&'a str>,
) -> ReadRecord<'a> {
    let read_type = v
        .pointer("/tool_response/type")
        .and_then(|s| s.as_str())
        .unwrap_or("unknown");
    let file = v.pointer("/tool_response/file");
    let field = |name: &str| file.and_then(|f| f.get(name));
    let texts = match read_type {
        "text" => field("content")
            .and_then(|s| s.as_str())
            .map(Cow::Borrowed)
            .into_iter()
            .collect(),
        "notebook" => field("cells")
            .and_then(|c| c.as_array())
            .into_iter()
            .flatten()
            .filter_map(|c| c.get("source").and_then(|s| s.as_str()))
            .map(Cow::Borrowed)
            .collect(),
        _ => Vec::new(),
    };
    let line = |name: &str| field(name).and_then(|n| n.as_u64());
    let range = match (line("startLine"), line("numLines")) {
        (Some(start), Some(n)) => Some(format!("{start}+{n}")),
        _ => v
            .pointer("/tool_input/pages")
            .and_then(|p| p.as_str())
            .map(str::to_string),
    };
    ReadRecord {
        session_id: hook_session_id(v).map(Cow::Owned),
        file_path: Cow::Borrowed(file_path),
        read_type: Cow::Borrowed(read_type),
        range,
        texts,
        augment: augment.map(Cow::Borrowed),
    }
}

fn spawn_record_read(record: &ReadRecord<'_>) {
    spawn_recorder("record-read", record);
}

/// Start `engraph hook <subcommand>` detached, give it `record` on stdin, and
/// return without waiting. stdout/stderr are null so no inherited pipe keeps
/// the hook "running". Failures are logged and ignored: telemetry is
/// best-effort.
fn spawn_recorder(subcommand: &str, record: &impl serde::Serialize) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let Ok(exe) = std::env::current_exe() else {
        tracing::warn!("{subcommand}: can't locate the engraph binary");
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.args(["hook", subcommand])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach(&mut cmd);
    match cmd.spawn() {
        // The child reads all of stdin before it opens the database or
        // starts the tokenizer, so a record larger than the pipe buffer
        // blocks only until the child has started. Dropping `stdin` closes
        // the pipe; the child is reparented when the hook exits.
        Ok(mut child) => {
            if let Some(mut stdin) = child.stdin.take()
                && let Err(e) = serde_json::to_vec(record)
                    .map_err(std::io::Error::from)
                    .and_then(|bytes| stdin.write_all(&bytes))
            {
                tracing::warn!(error = %e, "{subcommand}: write failed");
            }
        }
        Err(e) => tracing::warn!(error = %e, "{subcommand}: spawn failed"),
    }
}

/// What `record-bash` needs of one Bash call: its session and the output
/// text Claude received.
#[derive(serde::Serialize, serde::Deserialize)]
struct BashRecord<'a> {
    #[serde(borrow)]
    session_id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    texts: Vec<Cow<'a, str>>,
}

/// The output of a Bash call from a PostToolUse payload: `stdout` and
/// `stderr` of an object `tool_response`, or the whole of a string one.
/// `None` when the payload has no `tool_response` (nothing to count).
fn bash_output_texts(v: &serde_json::Value) -> Option<Vec<&str>> {
    match v.get("tool_response")? {
        serde_json::Value::String(s) => Some(vec![s.as_str()]),
        serde_json::Value::Object(o) => Some(
            ["stdout", "stderr"]
                .iter()
                .filter_map(|k| o.get(*k).and_then(|s| s.as_str()))
                .collect(),
        ),
        _ => None,
    }
}

/// PostToolUse(Bash) hook: record the size of every Bash call's output,
/// wrapped by `engraph run` or not, as a `hook` / `bash_output` event. Next to
/// the `wrapped_cmd` rows, it shows how much of the Bash output engraph's
/// filters see. Counting waits for the tokenizer, so a detached
/// `record-bash` child does it and the hook returns at once. Emits nothing.
pub(crate) fn run_post_bash_hook() -> Result<()> {
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&buf) else {
        return Ok(());
    };
    let Some(texts) = bash_output_texts(&v) else {
        return Ok(());
    };
    spawn_recorder(
        "record-bash",
        &BashRecord {
            session_id: hook_session_id(&v).map(Cow::Owned),
            texts: texts.into_iter().map(Cow::Borrowed).collect(),
        },
    );
    Ok(())
}

/// `engraph hook record-bash`: the telemetry of one `post-bash`, from the
/// record that `run_post_bash_hook` writes. Opens the database only after
/// stdin is drained, since the hook's write waits for that.
pub(crate) fn run_record_bash() -> Result<()> {
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    let r: BashRecord = serde_json::from_str(&buf)?;
    let start = Instant::now();
    let output_tokens: u32 = r.texts.iter().map(|t| tokens::count(t)).sum();
    let pool = db::open_default_pool()?;
    let conn = pool.get()?;
    telemetry::record_event(
        &conn,
        EventInput {
            session_id: r.session_id.as_deref(),
            kind: EventKind::Hook,
            feature: "bash_output",
            filter_id: None,
            input_tokens: output_tokens as i64,
            output_tokens: 0,
            latency_ms: start.elapsed().as_millis() as i64,
        },
    )?;
    Ok(())
}

/// `engraph hook record-read`: the telemetry of one `post-read`, from the
/// record that `spawn_record_read` writes. Opens the database only after
/// stdin is drained, since the hook's write waits for that. The augment event
/// is written before the read event, so a reader that sees the read sees both.
pub(crate) fn run_record_read() -> Result<()> {
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    let r: ReadRecord = serde_json::from_str(&buf)?;
    let pool = db::open_default_pool()?;
    let conn = pool.get()?;
    let session_id = r.session_id.as_deref();
    if let Some(context) = &r.augment {
        telemetry::record_event(
            &conn,
            EventInput {
                session_id,
                kind: EventKind::Hook,
                feature: "read_augment",
                filter_id: Some("read-augment"),
                input_tokens: 0,
                output_tokens: tokens::count(context) as i64,
                latency_ms: 0,
            },
        )
        .ok();
    }
    let start = Instant::now();
    let read_tokens: u32 = r.texts.iter().map(|t| tokens::count(t)).sum();
    telemetry::record_read(
        &conn,
        session_id,
        &r.read_type,
        &r.file_path,
        r.range.as_deref(),
        read_tokens as i64,
        start.elapsed().as_millis() as i64,
    )
    .ok();
    Ok(())
}

/// SessionEnd hook: Claude Code (SessionEnd) and Codex (Stop) both emit a JSON
/// envelope on stdin carrying `transcript_path` — the JSONL transcript/rollout
/// for the session. Ingest it (format auto-detected) into the store so later
/// sessions' `engraph recall` queries surface this session's messages. Empty
/// stdin or a missing `transcript_path` is a no-op (not every event carries
/// one); ingest is incremental, so a per-turn Codex Stop only picks up new lines.
pub(crate) fn run_session_end_hook(conn: &db::PooledConn) -> Result<()> {
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    if buf.trim().is_empty() {
        return Ok(());
    }
    let v: serde_json::Value = match serde_json::from_str::<serde_json::Value>(&buf) {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };
    let transcript_path = match v.pointer("/transcript_path").and_then(|s| s.as_str()) {
        Some(p) if !p.is_empty() => p,
        _ => return Ok(()),
    };
    let start = std::time::Instant::now();
    let stats = engraph_ingest::ingest_file(conn, std::path::Path::new(transcript_path))?;
    let session_id = hook_session_id(&v);
    telemetry::record_event(
        conn,
        EventInput {
            session_id: session_id.as_deref(),
            kind: EventKind::Hook,
            feature: "session_ingest",
            filter_id: Some("ingest"),
            input_tokens: stats.bytes_read as i64,
            output_tokens: stats.messages_inserted as i64,
            latency_ms: start.elapsed().as_millis() as i64,
        },
    )
    .ok();
    Ok(())
}

fn build_read_context(
    file_path: &str,
    entities: &[engraph_codegraph::subgraph::EntityRow],
) -> String {
    let mut out = format!(
        "This file is indexed in the engraph code graph. To trace how any symbol \
         below connects — its callers, callees, and siblings — run \
         `engraph subgraph <name>` instead of grepping or reading more files; \
         it's the fast path for code context.\n\nIndexed symbols in {file_path}:\n"
    );
    for e in entities {
        let line = e.line_range.as_deref().unwrap_or("?");
        match e.signature.as_deref() {
            Some(sig) if !sig.is_empty() => {
                out.push_str(&format!("- `{}` @ {line} — `{sig}`\n", e.name));
            }
            _ => {
                out.push_str(&format!("- `{}` @ {line}\n", e.name));
            }
        }
    }
    out
}
