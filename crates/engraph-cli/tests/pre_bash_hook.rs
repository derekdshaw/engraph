//! Integration tests for `engraph hook pre-bash` (v2 auto-rewrite):
//! - rewrite-eligible commands → allow + updatedInput
//! - display-sink pipelines (`cmd | head`) → wrap producer, keep the pipe
//! - lists (`cd x && cmd`, `a; b`, one per line) → wrap each wrappable command
//! - groups, subshells, compound commands → passthrough (empty stdout)
//! - unknown commands → passthrough (empty stdout)
//! - already-wrapped → passthrough (recursion guard)
//! - quoted args preserved through the rewrite

use std::io::Write;
use std::process::{Command, Stdio};
use tempfile::tempdir;

mod common;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_engraph")
}

fn run_hook(db_path: &std::path::Path, command: &str) -> String {
    let payload = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": { "command": command }
    })
    .to_string();
    let mut child = Command::new(bin())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("ENGRAPH_DB_PATH", db_path)
        .args(["hook", "pre-bash"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn engraph");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn parse(out: &str) -> Option<serde_json::Value> {
    if out.trim().is_empty() {
        return None;
    }
    Some(serde_json::from_str(out.trim()).expect("hook emitted invalid JSON"))
}

fn db_dir() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let db = dir.path().join("hook.db");
    // Pre-init schema via any other subcommand.
    Command::new(bin())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("ENGRAPH_DB_PATH", &db)
        .args(["budget", "status", "--session-id", "warmup"])
        .output()
        .unwrap();
    (dir, db)
}

#[test]
fn simple_command_is_auto_rewritten() {
    let (_t, db) = db_dir();
    let out = run_hook(&db, "git log -n 5");
    let v = parse(&out).expect("expected JSON for rewrite");
    assert_eq!(
        v.pointer("/hookSpecificOutput/permissionDecision")
            .and_then(|s| s.as_str()),
        Some("allow")
    );
    let updated = v
        .pointer("/hookSpecificOutput/updatedInput/command")
        .and_then(|s| s.as_str())
        .expect("missing updatedInput.command");
    assert_eq!(updated, "engraph run git log -n 5");
}

#[test]
fn quoted_args_are_preserved() {
    let (_t, db) = db_dir();
    // Single-quoted arg with a space inside.
    let out = run_hook(&db, "git log --grep='fix the bug'");
    let v = parse(&out).expect("expected rewrite JSON");
    let updated = v
        .pointer("/hookSpecificOutput/updatedInput/command")
        .and_then(|s| s.as_str())
        .unwrap();
    // shell-words re-quotes the arg; the inner string is preserved.
    // shell-words re-quotes the whole arg since it contains spaces; the
    // resulting single-quoted form preserves the inner string verbatim.
    assert!(
        updated.contains("'--grep=fix the bug'"),
        "quoted arg lost: {updated}"
    );
    assert!(updated.starts_with("engraph run git log "));
}

#[test]
fn shell_expanded_words_are_passthrough() {
    let (_t, db) = db_dir();
    // Re-quoting argv would turn these into literals (`'~/x'`, `'src/*.rs'`,
    // `'$HOME'`), so the wrapped command would search paths that don't exist.
    for cmd in [
        "fd . ~/x",
        "ls -laR ~",
        "fd . ~/x | head -20",
        "rg foo src/*.rs",
        "rg foo src/[ab].rs",
        "ls {src,docs}",
        "rg foo $HOME/x",
        "rg foo \"$HOME/x\"",
        "rg foo \"`pwd`\"",
    ] {
        let out = run_hook(&db, cmd);
        assert_eq!(
            out.trim(),
            "",
            "expected passthrough for {cmd:?}, got: {out}"
        );
    }
}

#[test]
fn quoted_expansion_chars_still_rewrite() {
    let (_t, db) = db_dir();
    for (cmd, want) in [
        ("rg -g '*.rs' foo", "engraph run rg -g '*.rs' foo"),
        ("rg 'a?b' src", "engraph run rg 'a?b' src"),
        ("rg '$HOME' src", "engraph run rg '$HOME' src"),
        ("ls a~b", "engraph run ls 'a~b'"),
    ] {
        let out = run_hook(&db, cmd);
        let v = parse(&out).unwrap_or_else(|| panic!("expected rewrite for {cmd:?}"));
        let updated = v
            .pointer("/hookSpecificOutput/updatedInput/command")
            .and_then(|s| s.as_str())
            .unwrap();
        assert_eq!(updated, want);
    }
}

fn updated_command(out: &str) -> String {
    let v = parse(out).expect("expected rewrite JSON");
    v.pointer("/hookSpecificOutput/updatedInput/command")
        .and_then(|s| s.as_str())
        .expect("missing updatedInput.command")
        .to_string()
}

#[test]
fn cd_and_list_wraps_the_command_after_cd() {
    let (_t, db) = db_dir();
    // `engraph run` exits with the wrapped command's code, so `&&` still
    // branches the same way; the `cd` segment is kept as written.
    let out = run_hook(&db, "cd /tmp && git log -n 5");
    assert_eq!(updated_command(&out), "cd /tmp && engraph run git log -n 5");
}

#[test]
fn pipe_to_display_sink_wraps_producer() {
    let (_t, db) = db_dir();
    // `producer | head` wraps only the producer and keeps the pipe, so engraph
    // still compresses the bulky output while the user's window is preserved.
    let out = run_hook(&db, "git log -n 5 | head");
    let v = parse(&out).expect("expected rewrite JSON");
    assert_eq!(
        v.pointer("/hookSpecificOutput/permissionDecision")
            .and_then(|s| s.as_str()),
        Some("allow")
    );
    let updated = v
        .pointer("/hookSpecificOutput/updatedInput/command")
        .and_then(|s| s.as_str())
        .expect("missing updatedInput.command");
    assert_eq!(updated, "engraph run git log -n 5 | head");
}

#[test]
fn pipe_to_non_sink_is_passthrough() {
    let (_t, db) = db_dir();
    // grep consumes bytes semantically; feeding it engraph's lossy output would
    // silently change the result (comment lines already stripped, etc.), so the
    // whole pipeline runs raw.
    let out = run_hook(&db, "cat src/main.rs | grep TODO");
    assert_eq!(out.trim(), "", "expected passthrough, got: {out}");
}

#[test]
fn pipe_with_non_wrappable_producer_is_passthrough() {
    let (_t, db) = db_dir();
    // `echo` has no filter — nothing to compress, so leave the pipe alone.
    let out = run_hook(&db, "echo hi | head");
    assert_eq!(out.trim(), "", "expected passthrough, got: {out}");
}

#[test]
fn multi_stage_display_sink_pipe_wraps_producer() {
    let (_t, db) = db_dir();
    // Every downstream stage is a display sink, so the whole pipe is preserved
    // verbatim after the wrapped producer.
    let out = run_hook(&db, "cat foo.py | head -100 | tail -20");
    let v = parse(&out).expect("expected rewrite JSON");
    let updated = v
        .pointer("/hookSpecificOutput/updatedInput/command")
        .and_then(|s| s.as_str())
        .expect("missing updatedInput.command");
    assert_eq!(updated, "engraph run cat foo.py | head -100 | tail -20");
}

#[test]
fn logical_or_wraps_both_sides() {
    let (_t, db) = db_dir();
    let out = run_hook(&db, "cat a.py || cat b.py");
    assert_eq!(
        updated_command(&out),
        "engraph run cat a.py || engraph run cat b.py"
    );
}

#[test]
fn compound_feeding_a_consumer_is_passthrough() {
    let (_t, db) = db_dir();
    for cmd in [
        "{ rg a; rg b; } | wc -l",
        "for f in a b; do rg foo; done | wc -l",
        "(cd /tmp && rg foo) | wc -l",
    ] {
        let out = run_hook(&db, cmd);
        assert_eq!(
            out.trim(),
            "",
            "expected passthrough for {cmd:?}, got: {out}"
        );
    }
}

/// Run `command` with `sh -c`, with this test's `engraph` first on `PATH`
/// and `db` as its database: the exit code and stdout.
fn sh(db: &std::path::Path, cwd: &std::path::Path, command: &str) -> (i32, String) {
    let bin_dir = std::path::Path::new(bin()).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new("sh")
        .args(["-c", command])
        .current_dir(cwd)
        .env_clear()
        .env("PATH", path)
        .env("HOME", std::env::var("HOME").unwrap_or_default())
        .env("ENGRAPH_DB_PATH", db)
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn rewritten_lists_branch_like_the_original() {
    let (t, db) = db_dir();
    let work = t.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("present.txt"), "x").unwrap();
    for (cmd, marker) in [
        ("ls present.txt && echo AND_RAN", "AND_RAN"),
        ("ls missing.txt && echo AND_RAN", "AND_RAN"),
        ("ls missing.txt || echo OR_RAN", "OR_RAN"),
        ("ls present.txt || echo OR_RAN", "OR_RAN"),
        ("ls missing.txt; echo SEQ_RAN", "SEQ_RAN"),
    ] {
        let rewritten = updated_command(&run_hook(&db, cmd));
        assert!(rewritten.contains("engraph run ls"), "{rewritten}");
        let (want_code, want_out) = sh(&db, &work, cmd);
        let (got_code, got_out) = sh(&db, &work, &rewritten);
        assert_eq!(got_code, want_code, "exit code of {rewritten:?}");
        assert_eq!(
            got_out.contains(marker),
            want_out.contains(marker),
            "{marker} in {rewritten:?}: {got_out:?} vs {want_out:?}"
        );
    }
}

/// `(feature, filter_id, session_id)` of the `hook` events, in order.
fn hook_events(db: &std::path::Path) -> Vec<(String, Option<String>, Option<String>)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT feature, filter_id, session_id FROM events WHERE kind = 'hook' ORDER BY seq",
        )
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// The hook with a payload that carries `session_id`, as Claude Code sends.
fn run_hook_in_session(db: &std::path::Path, session: &str, command: &str) -> String {
    let payload = serde_json::json!({
        "session_id": session,
        "tool_name": "Bash",
        "tool_input": { "command": command }
    })
    .to_string();
    let cwd = std::env::current_dir().unwrap();
    let out = common::engraph_stdin(db, &cwd, &["hook", "pre-bash"], &payload);
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn each_wrapped_command_records_a_rewrite_in_the_payload_session() {
    let (_t, db) = db_dir();
    run_hook_in_session(&db, "s1", "git status; git log -n 5");
    let s1 = Some("s1".to_string());
    assert_eq!(
        hook_events(&db),
        vec![
            ("cmd_rewrite".into(), Some("git_status".into()), s1.clone()),
            ("cmd_rewrite".into(), Some("git_log".into()), s1),
        ]
    );
}

#[test]
fn passthrough_records_no_rewrite() {
    let (_t, db) = db_dir();
    run_hook_in_session(&db, "s1", "cd /tmp && echo hi");
    assert_eq!(hook_events(&db), vec![]);
}

#[test]
fn python_heredoc_edit_is_counted_and_not_blocked() {
    let (_t, db) = db_dir();
    let cmd = "python3 - <<'EOF'\nfrom pathlib import Path\np = Path('a.rs')\n\
               p.write_text(p.read_text().replace('a', 'b'))\nEOF";
    let out = run_hook_in_session(&db, "s1", cmd);
    assert_eq!(out.trim(), "", "a counted edit still runs untouched: {out}");
    assert_eq!(
        hook_events(&db),
        vec![("python_edit".into(), None, Some("s1".into()))]
    );
}

#[test]
fn heredocs_that_are_not_python_edits_are_not_counted() {
    let (_t, db) = db_dir();
    for cmd in [
        "cat > notes.md <<EOF\npython3: p.read_text() then p.write_text()\nEOF",
        "python3 - <<EOF\nprint(open('a').read())\nEOF",
    ] {
        run_hook_in_session(&db, "s1", cmd);
    }
    assert_eq!(hook_events(&db), vec![]);
}

#[test]
fn redirect_is_passthrough() {
    let (_t, db) = db_dir();
    // A redirect (`>`) disqualifies the rewrite; the command runs raw. This is
    // the `cargo test > out.txt` / `2>&1` shape that used to deny.
    let out = run_hook(&db, "cargo test > out.txt");
    assert_eq!(out.trim(), "", "expected passthrough, got: {out}");
}

#[test]
fn meta_inside_single_quotes_does_not_trigger_deny() {
    let (_t, db) = db_dir();
    // `&&` lives inside a single-quoted arg — must NOT be treated as compound.
    let out = run_hook(&db, "git log --grep='foo && bar'");
    let v = parse(&out).expect("expected rewrite JSON");
    assert_eq!(
        v.pointer("/hookSpecificOutput/permissionDecision")
            .and_then(|s| s.as_str()),
        Some("allow")
    );
}

#[test]
fn unknown_command_is_passthrough() {
    let (_t, db) = db_dir();
    let out = run_hook(&db, "some-totally-unknown-tool arg1 arg2");
    assert_eq!(out.trim(), "", "expected empty stdout, got: {out}");
}

#[test]
fn already_wrapped_is_passthrough() {
    let (_t, db) = db_dir();
    let out = run_hook(&db, "engraph run git log -n 5");
    assert_eq!(out.trim(), "", "recursion guard failed: {out}");
}

#[test]
fn env_prefix_is_preserved_in_rewrite() {
    let (_t, db) = db_dir();
    // `FOO=bar git log` peels the env prefix for classification and re-emits
    // it ahead of `engraph run` so the assignment lands in the child's env.
    let out = run_hook(&db, "GIT_PAGER=cat git log -n 5");
    let v = parse(&out).expect("expected rewrite JSON");
    assert_eq!(
        v.pointer("/hookSpecificOutput/permissionDecision")
            .and_then(|s| s.as_str()),
        Some("allow")
    );
    let updated = v
        .pointer("/hookSpecificOutput/updatedInput/command")
        .and_then(|s| s.as_str())
        .expect("missing updatedInput.command");
    assert_eq!(updated, "GIT_PAGER=cat engraph run git log -n 5");
}

#[test]
fn sudo_prefix_is_passthrough() {
    let (_t, db) = db_dir();
    // sudo would run engraph as root with a different $HOME — passthrough.
    let out = run_hook(&db, "sudo git log -n 5");
    assert_eq!(out.trim(), "", "sudo should pass through: {out}");
}

#[test]
fn env_command_prefix_is_passthrough() {
    let (_t, db) = db_dir();
    // `env FOO=bar cmd` — non-trivial flag parsing; passthrough.
    let out = run_hook(&db, "env FOO=bar git log");
    assert_eq!(out.trim(), "", "env should pass through: {out}");
}

#[test]
fn absolute_path_argv0_is_kept_verbatim() {
    let (_t, db) = db_dir();
    // `/usr/bin/git log` classifies the same as `git log`, and the wrap runs
    // the binary the user named.
    let out = run_hook(&db, "/usr/bin/git log -n 5");
    let v = parse(&out).expect("expected rewrite JSON");
    let updated = v
        .pointer("/hookSpecificOutput/updatedInput/command")
        .and_then(|s| s.as_str())
        .unwrap();
    assert_eq!(updated, "engraph run /usr/bin/git log -n 5");
}

#[test]
fn git_dash_capital_c_is_preserved_in_rewrite() {
    let (_t, db) = db_dir();
    // `git -C <path> status` classifies as `git status`, but the `-C <path>`
    // must survive into the wrapped command — dropping it would silently run
    // against cwd instead of the target repo.
    let out = run_hook(&db, "git -C /tmp/x status");
    let v = parse(&out).expect("expected rewrite JSON");
    let updated = v
        .pointer("/hookSpecificOutput/updatedInput/command")
        .and_then(|s| s.as_str())
        .unwrap();
    assert_eq!(updated, "engraph run git -C /tmp/x status");
}

#[test]
fn git_lowercase_c_with_value_is_preserved_in_rewrite() {
    let (_t, db) = db_dir();
    // Same invariant for `-c <k=v>`: the global option must reach the wrapped
    // command. (`shell_words::quote` may wrap the `k=v` token in quotes; assert
    // the value is present and nothing is dropped rather than its exact quoting.)
    let out = run_hook(&db, "git -c color.ui=always log");
    let v = parse(&out).expect("expected rewrite JSON");
    let updated = v
        .pointer("/hookSpecificOutput/updatedInput/command")
        .and_then(|s| s.as_str())
        .unwrap();
    assert!(
        updated.starts_with("engraph run git -c ") && updated.ends_with(" log"),
        "-c global opt dropped from rewrite: {updated}"
    );
    assert!(
        updated.contains("color.ui=always"),
        "-c value dropped from rewrite: {updated}"
    );
}

#[test]
fn cat_is_rewritten_through_engraph_run() {
    let (_t, db) = db_dir();
    let out = run_hook(&db, "cat src/main.rs");
    let v = parse(&out).expect("expected rewrite JSON");
    let updated = v
        .pointer("/hookSpecificOutput/updatedInput/command")
        .and_then(|s| s.as_str())
        .unwrap();
    assert_eq!(updated, "engraph run cat src/main.rs");
}

#[test]
fn head_with_flags_is_rewritten() {
    let (_t, db) = db_dir();
    let out = run_hook(&db, "head -n 100 foo.py");
    let v = parse(&out).expect("expected rewrite JSON");
    let updated = v
        .pointer("/hookSpecificOutput/updatedInput/command")
        .and_then(|s| s.as_str())
        .unwrap();
    assert_eq!(updated, "engraph run head -n 100 foo.py");
}

#[test]
fn gradlew_wrapper_is_rewritten_verbatim() {
    let (_dir, db) = db_dir();
    let out = run_hook(&db, "./gradlew test");
    let v = parse(&out).expect("expected rewrite for ./gradlew");
    let updated = v["hookSpecificOutput"]["updatedInput"]["command"]
        .as_str()
        .unwrap();
    // `./gradlew` must stay verbatim: its basename is not on PATH.
    assert_eq!(updated, "engraph run ./gradlew test");
}

#[test]
fn launcher_commands_are_rewritten_verbatim() {
    let (_dir, db) = db_dir();
    for cmd in [
        "uv run pytest",
        "python -m pytest",
        "npx tsc --noEmit",
        "npx vitest run",
        "pnpm exec vitest run",
    ] {
        let out = run_hook(&db, cmd);
        let v =
            parse(&out).unwrap_or_else(|| panic!("expected rewrite for `{cmd}`, got passthrough"));
        let updated = v["hookSpecificOutput"]["updatedInput"]["command"]
            .as_str()
            .unwrap();
        assert_eq!(updated, format!("engraph run {cmd}"), "command: {cmd}");
    }
}

#[test]
fn second_arg_subcommands_are_rewritten() {
    // Arms that key on the second argument (`go mod tidy`) need the full argv
    // tail, not just the first word, to classify in the hook.
    let (_dir, db) = db_dir();
    let out = run_hook(&db, "go mod tidy");
    let v = parse(&out).expect("expected rewrite for `go mod tidy`");
    let updated = v["hookSpecificOutput"]["updatedInput"]["command"]
        .as_str()
        .unwrap();
    assert_eq!(updated, "engraph run go mod tidy");
}

#[test]
fn heredoc_command_is_passthrough() {
    let (_t, db) = db_dir();
    // `cat <<'EOF' ... EOF` would be corrupted by any rewrite — passthrough.
    let out = run_hook(&db, "cat <<'EOF'\nhello\nEOF");
    assert_eq!(out.trim(), "", "heredoc should pass through: {out}");
}

// --- Subgraph redirect for rg/grep ----------------------------------------

fn insert_entity(db: &std::path::Path, name: &str) {
    let conn = rusqlite::Connection::open(db).unwrap();
    let id = format!("scheme cargo testpkg 0.1.0 {name}().");
    conn.execute(
        "INSERT INTO entities (id, kind, name, project, file_path, line_range, signature)
         VALUES (?1, 'function', ?2, 'testproj', 'src/lib.rs', '1:10', 'fn ()')",
        rusqlite::params![id, name],
    )
    .unwrap();
}

#[test]
fn rg_on_indexed_symbol_redirects_to_subgraph() {
    let (_t, db) = db_dir();
    insert_entity(&db, "auth_handler");
    let out = run_hook(&db, "rg auth_handler");
    let v = parse(&out).expect("expected deny JSON");
    assert_eq!(
        v.pointer("/hookSpecificOutput/permissionDecision")
            .and_then(|s| s.as_str()),
        Some("deny")
    );
    let reason = v
        .pointer("/hookSpecificOutput/permissionDecisionReason")
        .and_then(|s| s.as_str())
        .unwrap();
    assert!(
        reason.contains("engraph subgraph auth_handler"),
        "missing subgraph hint: {reason}"
    );
}

#[test]
fn grep_on_indexed_symbol_redirects_to_subgraph() {
    let (_t, db) = db_dir();
    insert_entity(&db, "process_event");
    // `-r` flag before the pattern; first non-flag should still be picked.
    let out = run_hook(&db, "grep -r process_event .");
    let v = parse(&out).expect("expected deny JSON");
    assert_eq!(
        v.pointer("/hookSpecificOutput/permissionDecision")
            .and_then(|s| s.as_str()),
        Some("deny")
    );
    let reason = v
        .pointer("/hookSpecificOutput/permissionDecisionReason")
        .and_then(|s| s.as_str())
        .unwrap();
    assert!(reason.contains("engraph subgraph process_event"));
}

#[test]
fn rg_on_unindexed_pattern_still_rewrites_for_compression() {
    let (_t, db) = db_dir();
    // No entity inserted. Falls through to the compression rewrite path.
    let out = run_hook(&db, "rg unindexed_helper");
    let v = parse(&out).expect("expected rewrite JSON");
    assert_eq!(
        v.pointer("/hookSpecificOutput/permissionDecision")
            .and_then(|s| s.as_str()),
        Some("allow")
    );
    let updated = v
        .pointer("/hookSpecificOutput/updatedInput/command")
        .and_then(|s| s.as_str())
        .unwrap();
    assert_eq!(updated, "engraph run rg unindexed_helper");
}

#[test]
fn absolute_path_rg_on_indexed_symbol_redirects() {
    let (_t, db) = db_dir();
    insert_entity(&db, "validate_token");
    // /usr/bin/rg should normalize to rg and trigger the subgraph redirect.
    let out = run_hook(&db, "/usr/bin/rg validate_token");
    let v = parse(&out).expect("expected deny JSON");
    assert_eq!(
        v.pointer("/hookSpecificOutput/permissionDecision")
            .and_then(|s| s.as_str()),
        Some("deny")
    );
    let reason = v
        .pointer("/hookSpecificOutput/permissionDecisionReason")
        .and_then(|s| s.as_str())
        .unwrap();
    assert!(reason.contains("engraph subgraph validate_token"));
}

#[test]
fn rg_on_regex_pattern_still_rewrites_for_compression() {
    let (_t, db) = db_dir();
    insert_entity(&db, "process");
    // Regex metachar → not a single-symbol lookup. Don't redirect; compress.
    // Quoted: unquoted `process.*` is a shell glob and passes through raw.
    let out = run_hook(&db, "rg 'process.*'");
    let v = parse(&out).expect("expected rewrite JSON");
    assert_eq!(
        v.pointer("/hookSpecificOutput/permissionDecision")
            .and_then(|s| s.as_str()),
        Some("allow")
    );
}
