//! Integration tests for `engraph hook post-bash` and `record-bash`:
//! - an object `tool_response` (`stdout`/`stderr`) or a string one → one
//!   `hook` / `bash_output` event with the output's tokens, in the payload's
//!   session
//! - no `tool_response`, malformed JSON, empty stdin → no event, no output
//! - `bash_output` events are not savings: gain totals and `--by-filter` skip them

mod common;
use common::{engraph, engraph_stdin};
use tempfile::tempdir;

fn db_dir() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let db = dir.path().join("hook.db");
    let cwd = std::env::current_dir().unwrap();
    engraph(&db, &cwd, &["budget", "status", "--session-id", "warmup"]);
    (dir, db)
}

/// `(session_id, input_tokens, output_tokens)` of the `bash_output` events.
fn bash_events(db: &std::path::Path) -> Vec<(Option<String>, i64, i64)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT session_id, input_tokens, output_tokens FROM events
             WHERE kind = 'hook' AND feature = 'bash_output' ORDER BY seq",
        )
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn run(db: &std::path::Path, args: &[&str], stdin: &str) -> String {
    let cwd = std::env::current_dir().unwrap();
    let out = engraph_stdin(db, &cwd, args, stdin);
    assert!(out.status.success(), "{args:?} failed");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Run the hook and wait for its detached recorder's event, so the test sees
/// it and no child writes after the temp dir is gone.
fn run_hook_and_wait(db: &std::path::Path, payload: &str) -> String {
    let before = bash_events(db).len();
    let out = run(db, &["hook", "post-bash"], payload);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while bash_events(db).len() == before {
        assert!(
            std::time::Instant::now() < deadline,
            "the bash_output event was not recorded"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    out
}

fn payload(session: &str, tool_response: serde_json::Value) -> String {
    serde_json::json!({
        "session_id": session,
        "hook_event_name": "PostToolUse",
        "tool_name": "Bash",
        "tool_input": { "command": "rg foo" },
        "tool_response": tool_response
    })
    .to_string()
}

#[test]
fn object_response_records_stdout_and_stderr_tokens() {
    let (_t, db) = db_dir();
    let stdout = "src/a.rs:1:fn foo() {}\nsrc/b.rs:9:foo();\n";
    let stderr = "rg: missing: No such file or directory\n";
    let out = run_hook_and_wait(
        &db,
        &payload(
            "s1",
            serde_json::json!({
                "stdout": stdout,
                "stderr": stderr,
                "interrupted": false,
                "isImage": false
            }),
        ),
    );
    assert_eq!(out.trim(), "", "post-bash prints nothing, got: {out}");
    let want = engraph_core::tokens::count(stdout) + engraph_core::tokens::count(stderr);
    assert_eq!(bash_events(&db), vec![(Some("s1".into()), want as i64, 0)]);
}

#[test]
fn string_response_records_its_tokens() {
    let (_t, db) = db_dir();
    let text = "Exit code 2\nrg: missing: No such file or directory";
    run_hook_and_wait(&db, &payload("s2", serde_json::json!(text)));
    let want = engraph_core::tokens::count(text) as i64;
    assert_eq!(bash_events(&db), vec![(Some("s2".into()), want, 0)]);
}

#[test]
fn empty_output_is_still_one_call() {
    let (_t, db) = db_dir();
    run_hook_and_wait(
        &db,
        &payload("s1", serde_json::json!({ "stdout": "", "stderr": "" })),
    );
    assert_eq!(bash_events(&db), vec![(Some("s1".into()), 0, 0)]);
}

#[test]
fn payloads_without_a_response_record_nothing() {
    let (_t, db) = db_dir();
    let no_response = serde_json::json!({
        "session_id": "s1",
        "tool_name": "Bash",
        "tool_input": { "command": "rg foo" }
    })
    .to_string();
    for stdin in [
        no_response.as_str(),
        &payload("s1", serde_json::json!(42)),
        "{not json",
        "",
    ] {
        let out = run(&db, &["hook", "post-bash"], stdin);
        assert_eq!(out.trim(), "", "post-bash prints nothing, got: {out}");
    }
    // A recorder would have been spawned by now; give one time to show up.
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(bash_events(&db), vec![]);
}

#[test]
fn record_bash_records_the_texts_it_is_given() {
    let (_t, db) = db_dir();
    let record = serde_json::json!({ "session_id": "s1", "texts": ["hello world", "bye"] });
    let out = run(&db, &["hook", "record-bash"], &record.to_string());
    assert_eq!(out.trim(), "");
    let want = engraph_core::tokens::count("hello world") + engraph_core::tokens::count("bye");
    assert_eq!(bash_events(&db), vec![(Some("s1".into()), want as i64, 0)]);
}

#[test]
fn bash_output_is_not_savings() {
    let (_t, db) = db_dir();
    let cwd = std::env::current_dir().unwrap();
    let gain = |args: &[&str]| -> serde_json::Value {
        let out = engraph(&db, &cwd, args);
        serde_json::from_slice(&out.stdout).expect("gain --json")
    };
    let summary_before = gain(&["gain", "--json"]);
    let by_filter_before = gain(&["gain", "--by-filter", "--json"]);
    run(
        &db,
        &["hook", "record-bash"],
        &serde_json::json!({ "session_id": "s1", "texts": ["a b c d e f g"] }).to_string(),
    );
    assert_eq!(bash_events(&db).len(), 1);
    let summary_after = gain(&["gain", "--json"]);
    let by_filter_after = gain(&["gain", "--by-filter", "--json"]);
    // The per kind/feature rows list it, with no saving.
    let rows = summary_after["by_kind_feature"]
        .as_array()
        .expect("by_kind_feature");
    let row = rows
        .iter()
        .find(|r| r["feature"] == "bash_output")
        .unwrap_or_else(|| panic!("no bash_output row in {summary_after}"));
    assert!(row["saved_tokens"].is_null(), "{row}");
    // Everything that sums savings is unchanged.
    for key in ["summary", "by_source"] {
        assert_eq!(summary_after[key], summary_before[key], "{key}");
    }
    assert_eq!(by_filter_after["by_filter"], by_filter_before["by_filter"]);
}
