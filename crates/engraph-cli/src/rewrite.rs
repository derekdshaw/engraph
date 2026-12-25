use engraph_compress::filters;

/// Decision returned by the pre-bash analysis: silently rewrite the command to
/// route through `engraph run` (allow + updatedInput), or leave it untouched.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RewriteOutcome {
    Rewrite {
        new_command: String,
        /// One filter id per wrapped command, in command order: a list such
        /// as `git status && git log` wraps more than one.
        filter_ids: Vec<&'static str>,
    },
    Passthrough,
}

pub(crate) fn try_auto_rewrite(command: &str) -> RewriteOutcome {
    let command = command.trim();
    if command.is_empty() {
        return RewriteOutcome::Passthrough;
    }
    // Recursion guard: never wrap something that already routes through engraph.
    if command.starts_with("engraph ") || command.contains(" engraph run ") {
        return RewriteOutcome::Passthrough;
    }
    // Heredocs (`<<EOF`/`<<-EOF`/`<<'EOF'`): rewriting would corrupt the body.
    // Passthrough so the original command runs untouched.
    if has_heredoc(command) {
        return RewriteOutcome::Passthrough;
    }

    rewrite_list(command)
}

/// Rewrite a command list (`cd x && rg foo`, `a; b`, one command per line)
/// segment by segment: each segment that engraph can wrap is replaced in
/// place, and everything else (the other segments, the operators, the
/// whitespace between them) is kept byte for byte. A single command is a list
/// of one. `engraph run` exits with the wrapped command's code, so `&&` and
/// `||` still branch the same way.
fn rewrite_list(command: &str) -> RewriteOutcome {
    let Some(ranges) = split_list(command) else {
        return RewriteOutcome::Passthrough;
    };
    let mut new_command = String::with_capacity(command.len() + 16);
    let mut copied = 0usize;
    let mut filter_ids = Vec::new();
    for range in ranges {
        let segment = &command[range.clone()];
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        // A compound command (`for … done | wc`) spans several segments, so
        // a segment inside it is not a whole command: wrapping one could
        // change what the compound's consumer reads.
        if starts_with_reserved_word(trimmed) {
            return RewriteOutcome::Passthrough;
        }
        let Some((wrapped, filter_id)) = rewrite_segment(trimmed) else {
            continue;
        };
        let start = range.start + (segment.len() - segment.trim_start().len());
        new_command.push_str(&command[copied..start]);
        new_command.push_str(&wrapped);
        copied = start + trimmed.len();
        filter_ids.push(filter_id);
    }
    if filter_ids.is_empty() {
        return RewriteOutcome::Passthrough;
    }
    new_command.push_str(&command[copied..]);
    RewriteOutcome::Rewrite {
        new_command,
        filter_ids,
    }
}

/// One segment of a list. With shell metacharacters, only a pure pipeline
/// whose downstream stages all just *display* bytes can be rewritten (wrap
/// the producer); see `rewrite_pipeline`. A plain command is wrapped if
/// engraph has a filter for it.
///
/// A segment with a comment is never wrapped: `shell_words` drops the
/// comment, and the separators after it in the list (`git status # skip;
/// rm x`) would then end it and run what it commented out.
fn rewrite_segment(segment: &str) -> Option<(String, &'static str)> {
    if has_unquoted_comment(segment) {
        return None;
    }
    if has_unquoted_shell_meta(segment) {
        return rewrite_pipeline(segment);
    }
    let (prefix, argv, filter_id) = classify_for_wrap(segment)?;
    Some((build_wrapped(&prefix, &argv), filter_id))
}

/// Split a command list on its top-level `&&`, `||`, `;`, and newlines, as
/// byte ranges into `command` (separators excluded). `None` when a segment
/// would not be a whole command on its own, or the shape is not worth the
/// risk: a subshell or group (`(…)`, `{…}`), a background `&`, a command
/// substitution, or unbalanced quotes. A `&` inside a redirect (`2>&1`,
/// `&>f`, `|&`) is not a separator; such a segment is simply not wrapped.
fn split_list(command: &str) -> Option<Vec<std::ops::Range<usize>>> {
    let bytes = command.as_bytes();
    let mut ranges = Vec::new();
    let mut start = 0usize;
    let mut skip_next = false;
    let mut bail = false;
    let balanced = walk(command, |i, b, q| {
        if skip_next {
            skip_next = false;
            return true;
        }
        if q != Quote::None {
            return true;
        }
        let next = bytes.get(i + 1).copied();
        match b {
            b'&' | b'|' if next == Some(b) => {
                ranges.push(start..i);
                start = i + 2;
                skip_next = true;
            }
            b';' | b'\n' => {
                ranges.push(start..i);
                start = i + 1;
            }
            b'&' => {
                let prev = i.checked_sub(1).map(|p| bytes[p]);
                let in_redirect = matches!(prev, Some(b'>' | b'<' | b'|')) || next == Some(b'>');
                if !in_redirect {
                    bail = true;
                    return false;
                }
            }
            b'(' | b')' | b'{' | b'}' | b'`' => {
                bail = true;
                return false;
            }
            b'$' if next == Some(b'(') => {
                bail = true;
                return false;
            }
            _ => {}
        }
        true
    });
    if !balanced || bail {
        return None;
    }
    ranges.push(start..command.len());
    Some(ranges)
}

/// True when `segment` starts with a shell reserved word, i.e. it is a piece
/// of a compound command (`if`, `for`, `while`, `case`, …) rather than a
/// whole command.
fn starts_with_reserved_word(segment: &str) -> bool {
    let first = segment.split_ascii_whitespace().next().unwrap_or("");
    matches!(
        first,
        "if" | "then"
            | "else"
            | "elif"
            | "fi"
            | "for"
            | "select"
            | "while"
            | "until"
            | "do"
            | "done"
            | "case"
            | "esac"
            | "function"
            | "coproc"
    )
}

/// Parse a single command (one pipeline stage, or a whole non-compound command)
/// and, if engraph has a non-generic filter for it, return the pieces needed to
/// wrap it: the env prefix to re-emit, the argv to pass to `engraph run`, and
/// the filter id. `None` when the segment is empty, parses badly, carries an
/// unsafe prefix (sudo/env/whitespace-value), or has no dedicated filter.
///
/// `argv` keeps git's global options (`-C <path>`, `-c k=v`, …) so the wrapped
/// command runs against the right repo; classification strips them on a copy so
/// the subcommand is visible to `filters::pick`.
fn classify_for_wrap(segment: &str) -> Option<(Vec<String>, Vec<String>, &'static str)> {
    if has_shell_expansion(segment) {
        return None;
    }
    let mut argv = match shell_words::split(segment) {
        Ok(v) if !v.is_empty() => v,
        _ => return None,
    };
    let prefix = strip_command_prefix(&mut argv)?;
    if argv.is_empty() {
        return None;
    }
    // The wrapped argv keeps a path-like argv[0] (`/usr/bin/git`, `./gradlew`)
    // verbatim: the user named that binary, and a bare `gradlew` is not on
    // PATH. Only the classification copy is normalized; `filters::pick` does
    // the same for `engraph run`.
    let mut classify = argv.clone();
    normalize_argv0(&mut classify);
    strip_git_global_opts(&mut classify);
    if classify.is_empty() {
        return None;
    }
    let filter_id = filters::pick(classify[0].as_str(), &classify[1..]).id;
    if filter_id == "generic" {
        return None;
    }
    Some((prefix, argv, filter_id))
}

/// Assemble `[env-prefix] engraph run <argv…>`. `shell_words::quote` preserves
/// whitespace/special-char args; the env prefix is emitted verbatim (quoting a
/// `KEY=value` token would turn it into a literal command name — and
/// `strip_command_prefix` already validated the prefix tokens are shape-safe).
fn build_wrapped(prefix: &[String], argv: &[String]) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(prefix.len() + argv.len() + 2);
    parts.extend(prefix.iter().cloned());
    parts.push("engraph".to_string());
    parts.push("run".to_string());
    for a in argv {
        parts.push(shell_words::quote(a).into_owned());
    }
    parts.join(" ")
}

/// Rewrite a command containing shell metacharacters. We only touch a *pure
/// pipeline* (`producer | sink | …` — no `;`, `&&`/`||`, `&`, redirects, or
/// command substitution), and only when the producer has a filter and every
/// downstream stage is a display sink (head/tail/less/cat/more/bat). In that
/// case we wrap just the producer and keep the pipe intact, so engraph still
/// compresses the bulky output while the user's window is preserved.
///
/// Anything else passes through untouched: feeding engraph's lossy,
/// sentinel-decorated output into a byte *consumer* (grep/wc/awk/jq/…) would
/// silently change that consumer's result, which is worse than not compressing.
fn rewrite_pipeline(command: &str) -> Option<(String, &'static str)> {
    let segments = match split_pipeline(command) {
        Some(s) if s.len() >= 2 => s,
        _ => return None,
    };
    let (prefix, argv, filter_id) = classify_for_wrap(segments[0].trim())?;
    if !segments[1..].iter().all(|s| is_display_sink(s)) {
        return None;
    }
    let mut new_command = build_wrapped(&prefix, &argv);
    for seg in &segments[1..] {
        new_command.push_str(" | ");
        new_command.push_str(seg.trim());
    }
    Some((new_command, filter_id))
}

/// A pipeline stage that merely displays or pages bytes — safe to feed
/// engraph's filtered output into. Deliberately tight: anything not listed
/// (grep, wc, awk, jq, sort, …) consumes bytes semantically and must see the
/// raw stream, so it disqualifies the rewrite.
fn is_display_sink(segment: &str) -> bool {
    let argv = match shell_words::split(segment) {
        Ok(v) if !v.is_empty() => v,
        _ => return false,
    };
    let mut cmd = argv[0].clone();
    normalize_argv0(std::slice::from_mut(&mut cmd));
    matches!(
        cmd.as_str(),
        "head" | "tail" | "less" | "cat" | "more" | "bat"
    )
}

/// Split a pure pipeline into its verbatim stage substrings on unquoted single
/// `|`. Returns `None` if the command holds any other shell metacharacter
/// (`;`, `&&`/`&`, `||`, redirects, command substitution) or has unbalanced
/// quotes — shapes we can't rewrite safely, so the caller passes them through.
/// Quote/backslash tracking mirrors `has_unquoted_shell_meta`.
fn split_pipeline(command: &str) -> Option<Vec<String>> {
    let bytes = command.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut bail = false;
    let balanced = walk(command, |i, b, q| {
        if q != Quote::None {
            return true;
        }
        match b {
            // `||` is logical-or, not a pipe.
            b'|' if bytes.get(i + 1) == Some(&b'|') => {
                bail = true;
                false
            }
            b'|' => {
                segments.push(command[start..i].to_string());
                start = i + 1;
                true
            }
            b';' | b'&' | b'<' | b'>' | b'`' => {
                bail = true;
                false
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') => {
                bail = true;
                false
            }
            _ => true,
        }
    });
    if !balanced || bail {
        return None;
    }
    segments.push(command[start..].to_string());
    Some(segments)
}

/// Detects `<<TAG`/`<<-TAG` (heredoc) outside of single/double quotes.
/// Matches the same quote-tracking logic as `has_unquoted_shell_meta`.
pub(crate) fn has_heredoc(s: &str) -> bool {
    heredoc_start(s).is_some()
}

/// Byte index of the first unquoted `<<`, the start of a heredoc.
fn heredoc_start(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut found = None;
    walk(s, |i, b, q| {
        if q == Quote::None && b == b'<' && bytes.get(i + 1) == Some(&b'<') {
            found = Some(i);
            return false;
        }
        true
    });
    found
}

/// True when `command` feeds a Python interpreter a heredoc script that reads
/// a file and writes one back: a hand-rolled edit, where the Edit tool would
/// do. The pre-bash hook counts these (it does not block them), so `engraph
/// gain` shows whether the habit fades. The interpreter must be on the line
/// that opens the heredoc, so `cat > notes.md <<EOF` with Python in its body
/// does not count.
pub(crate) fn is_python_heredoc_edit(command: &str) -> bool {
    let Some(at) = heredoc_start(command) else {
        return false;
    };
    let line_start = command[..at].rfind('\n').map_or(0, |i| i + 1);
    let runs_python = command[line_start..at]
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|'))
        .any(|word| is_python(filters::command_basename(word)));
    let body = &command[at..];
    let reads = body.contains("read_text(") || body.contains("open(");
    let writes = body.contains("write_text(") || body.contains(".write(");
    runs_python && reads && writes
}

/// `python`, `python3`, or a versioned `python3.12`.
fn is_python(word: &str) -> bool {
    word == "python"
        || word.strip_prefix("python3").is_some_and(|v| {
            v.is_empty()
                || v.strip_prefix('.')
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// Peels `sudo`/`env`/`FOO=bar` prefix tokens off argv. Returns the peeled
/// tokens (to be re-emitted ahead of `engraph run`), or `None` if the
/// command shape can't be safely rewritten (sudo, `env`, or an env value
/// containing whitespace that would need fragile re-quoting).
pub(crate) fn strip_command_prefix(argv: &mut Vec<String>) -> Option<Vec<String>> {
    if argv.is_empty() {
        return Some(Vec::new());
    }
    // sudo / env would run engraph in a different environment ($HOME, $USER)
    // and we'd lose the SQLite path. Bail and let the original run.
    if argv[0] == "sudo" || argv[0] == "env" {
        return None;
    }
    let mut prefix = Vec::new();
    while !argv.is_empty() && is_env_assignment(&argv[0]) {
        let tok = &argv[0];
        let eq = tok.find('=').expect("is_env_assignment guarantees '='");
        let value = &tok[eq + 1..];
        // Whitespace in the value means shell_words::split has already merged
        // tokens (`MSG='hello world'` becomes one element `MSG=hello world`).
        // Re-quoting that for the rewritten command is fragile; passthrough.
        if value.chars().any(char::is_whitespace) {
            return None;
        }
        prefix.push(argv.remove(0));
    }
    Some(prefix)
}

/// `/usr/bin/grep` → `grep`. Pure normalization so absolute-path invocations
/// reach the same filter as the bare name. Same rule as `engraph run`
/// (`filters::command_basename`), so the hook and the run classify alike.
pub(crate) fn normalize_argv0(argv: &mut [String]) {
    if let Some(first) = argv.first_mut() {
        let base = filters::command_basename(first);
        if base.len() != first.len() {
            *first = base.to_string();
        }
    }
}

/// Drop git's global options (`-C path`, `-c k=v`, `--git-dir=...`,
/// `--work-tree=...`) so `git -C /tmp status` classifies as `git status`.
/// Stops at the first non-flag token (the subcommand).
fn strip_git_global_opts(argv: &mut Vec<String>) {
    if argv.first().map(String::as_str) != Some("git") {
        return;
    }
    // The global-option set itself lives in engraph-compress so this rewrite
    // path and `filters::pick` agree on where the subcommand starts.
    let n = filters::git_global_opt_len(&argv[1..]);
    argv.drain(1..1 + n);
}

fn is_env_assignment(tok: &str) -> bool {
    // Identifier=anything → env-var prefix. Match shell rule for variable names.
    let mut chars = tok.chars();
    let first = match chars.next() {
        Some(c) => c,
        None => return false,
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    let mut saw_eq = false;
    for c in chars {
        if c == '=' {
            saw_eq = true;
            break;
        }
        if !(c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
    }
    saw_eq
}

/// True when the shell would expand part of `s`: `$`/backtick outside single
/// quotes, or an unquoted glob (`*`, `?`, `[`), brace, or word-leading `~`.
/// `build_wrapped` re-quotes every argv word, which would freeze these into
/// literals, so such commands must run untouched. Over-matching only costs the
/// compression.
fn has_shell_expansion(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut found = false;
    walk(s, |i, b, q| {
        if q == Quote::Single {
            return true;
        }
        if b == b'$' || b == b'`' {
            found = true;
            return false;
        }
        if q == Quote::None {
            let word_start = i == 0 || bytes[i - 1].is_ascii_whitespace();
            if matches!(b, b'*' | b'?' | b'[' | b'{') || (b == b'~' && word_start) {
                found = true;
                return false;
            }
        }
        true
    });
    found
}

/// Scan for shell operators outside of single/double quotes. Tracks backslash
/// escapes and `$(...)` / backtick command substitutions. False positives are
/// fine — they fall back to deny+suggest, which is safe. False negatives are
/// the concern; we err conservative.
pub(crate) fn has_unquoted_shell_meta(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut found = false;
    walk(s, |i, b, q| {
        if q != Quote::None {
            return true;
        }
        match b {
            b'|' | b';' | b'&' | b'<' | b'>' | b'`' => {
                found = true;
                false
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') => {
                found = true;
                false
            }
            _ => true,
        }
    });
    found
}

/// True when `s` holds a shell comment: an unquoted, unescaped `#` that
/// starts a word. A `#` inside a word (`a#b`, `--format=%h#x`) is literal.
fn has_unquoted_comment(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut found = false;
    walk(s, |i, b, q| {
        if q == Quote::None && b == b'#' {
            let word_start = i == 0
                || bytes[i - 1].is_ascii_whitespace()
                || matches!(bytes[i - 1], b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')');
            if word_start {
                found = true;
                return false;
            }
        }
        true
    });
    found
}

/// How a byte sits in `s` while [`walk`] visits it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Quote {
    None,
    Single,
    Double,
}

/// Visit every byte of `s` outside a quote, with backslash escapes skipped,
/// tracking single/double quote state once for every caller. `f` gets the
/// byte index, the byte, and the quote state it is in; returning `false`
/// stops the walk. Returns whether the quotes were balanced at the end.
fn walk(s: &str, mut f: impl FnMut(usize, u8, Quote) -> bool) -> bool {
    let bytes = s.as_bytes();
    let mut quote = Quote::None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && quote != Quote::Single {
            i += 2;
            continue;
        }
        match (quote, b) {
            (Quote::None, b'\'') => quote = Quote::Single,
            (Quote::Single, b'\'') => quote = Quote::None,
            (Quote::None, b'"') => quote = Quote::Double,
            (Quote::Double, b'"') => quote = Quote::None,
            _ => {
                if !f(i, b, quote) {
                    return true;
                }
            }
        }
        i += 1;
    }
    quote == Quote::None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rewritten command and its filter ids, or `None` for passthrough.
    fn rewrite(command: &str) -> Option<(String, Vec<&'static str>)> {
        match try_auto_rewrite(command) {
            RewriteOutcome::Rewrite {
                new_command,
                filter_ids,
            } => Some((new_command, filter_ids)),
            RewriteOutcome::Passthrough => None,
        }
    }

    fn rewritten(command: &str) -> String {
        rewrite(command)
            .unwrap_or_else(|| panic!("expected a rewrite of {command:?}"))
            .0
    }

    #[test]
    fn single_command_is_wrapped_as_before() {
        assert_eq!(
            rewrite("git log -n 5"),
            Some(("engraph run git log -n 5".into(), vec!["git_log"]))
        );
    }

    #[test]
    fn cd_prefix_keeps_cd_and_wraps_the_command() {
        assert_eq!(
            rewritten("cd /tmp && git log -n 5"),
            "cd /tmp && engraph run git log -n 5"
        );
        // The `cd` segment is never re-quoted, so its tilde still expands.
        assert_eq!(
            rewritten("cd ~/x && rg foo"),
            "cd ~/x && engraph run rg foo"
        );
    }

    #[test]
    fn every_wrappable_segment_is_wrapped_with_its_filter_id() {
        assert_eq!(
            rewrite("git log -n 5; git status"),
            Some((
                "engraph run git log -n 5; engraph run git status".into(),
                vec!["git_log", "git_status"]
            ))
        );
        assert_eq!(
            rewritten("cat a.py || cat b.py"),
            "engraph run cat a.py || engraph run cat b.py"
        );
    }

    #[test]
    fn newline_separates_commands() {
        // Before lists were split, this ran `git status git log -n 5`.
        assert_eq!(
            rewritten("git status\ngit log -n 5"),
            "engraph run git status\nengraph run git log -n 5"
        );
    }

    #[test]
    fn operators_and_whitespace_are_kept_byte_for_byte() {
        // `try_auto_rewrite` trims the whole command first; inside it,
        // everything between the wrapped words stays as written.
        assert_eq!(
            rewritten("cd x  &&   rg foo ;  echo done\n\ngit status"),
            "cd x  &&   engraph run rg foo ;  echo done\n\nengraph run git status"
        );
    }

    #[test]
    fn quoted_operators_do_not_split() {
        assert_eq!(
            rewritten("cd x && git log --grep='a && b; c | d'"),
            "cd x && engraph run git log '--grep=a && b; c | d'"
        );
    }

    #[test]
    fn display_pipe_inside_a_list_wraps_its_producer() {
        assert_eq!(
            rewritten("cd x && rg foo | head -20"),
            "cd x && engraph run rg foo | head -20"
        );
    }

    #[test]
    fn unwrappable_segments_stay_and_the_rest_are_wrapped() {
        // A redirect, a consumer pipe, and an expansion keep their segment raw.
        assert_eq!(
            rewritten("rg a > out.txt && rg b"),
            "rg a > out.txt && engraph run rg b"
        );
        assert_eq!(
            rewritten("rg a | cut -d: -f1; rg b"),
            "rg a | cut -d: -f1; engraph run rg b"
        );
        assert_eq!(
            rewritten("rg a $HOME; rg b"),
            "rg a $HOME; engraph run rg b"
        );
    }

    #[test]
    fn line_continuation_stays_one_command() {
        assert_eq!(rewritten("rg foo \\\n  src"), "engraph run rg foo src");
    }

    #[test]
    fn list_with_no_wrappable_segment_is_passthrough() {
        for cmd in [
            "cd x && rg foo > out.txt",
            "cd x && rg foo | cut -d: -f1",
            "cd x && rg foo 2>/dev/null",
            "cd x && rg foo 2>&1",
            "cd x && echo hi",
            "cd x && rg foo $HOME",
        ] {
            assert_eq!(rewrite(cmd), None, "{cmd:?}");
        }
    }

    #[test]
    fn groups_subshells_and_compound_commands_are_passthrough() {
        // In each, a wrapped segment would change what a consumer reads, or
        // the segment is only part of a command.
        for cmd in [
            "{ rg a; rg b; } | wc -l",
            "(cd x && rg foo) | wc -l",
            "for f in a b; do rg foo; done | wc -l",
            "while true; do rg foo; done",
            "if rg -q foo; then git status; fi",
            "case x in a) rg foo;; esac",
            "f() { rg foo; }; f",
        ] {
            assert_eq!(rewrite(cmd), None, "{cmd:?}");
        }
    }

    #[test]
    fn background_substitution_and_bad_quotes_are_passthrough() {
        for cmd in [
            "rg foo & sleep 1",
            "cd x && echo $(rg foo)",
            "cd x && echo `rg foo`",
            "cd x && rg 'foo",
        ] {
            assert_eq!(rewrite(cmd), None, "{cmd:?}");
        }
    }

    #[test]
    fn wrapped_or_heredoc_lists_are_passthrough() {
        assert_eq!(rewrite("cd x && engraph run rg foo"), None);
        assert_eq!(rewrite("cd x && cat > f <<EOF\nrg foo\nEOF"), None);
    }

    #[test]
    fn redirect_ampersand_is_not_a_background_job() {
        // `2>&1` inside one segment leaves that segment raw but does not stop
        // the next one from being wrapped.
        assert_eq!(
            rewritten("cargo test 2>&1 | tail -5; git status"),
            "cargo test 2>&1 | tail -5; engraph run git status"
        );
    }

    #[test]
    fn segment_with_a_comment_is_not_wrapped() {
        // Wrapping would drop the comment and run what it hid.
        assert_eq!(rewrite("git status # skip; rm -rf build"), None);
        assert_eq!(rewrite("git status # skip && rm -rf build"), None);
        assert_eq!(rewrite("git log -n 5 # head | less"), None);
        assert_eq!(rewrite("rg foo src # note"), None);
        // A later segment on the comment's line is still inside the comment,
        // since the comment's segment keeps its `#`.
        let out = rewritten("git status # skip; git log");
        assert!(out.starts_with("git status # skip;"), "{out}");
    }

    #[test]
    fn comment_on_its_own_line_leaves_the_next_line_wrappable() {
        assert_eq!(
            rewritten("# step one\ngit status"),
            "# step one\nengraph run git status"
        );
    }

    #[test]
    fn hash_inside_a_word_or_quotes_is_not_a_comment() {
        // `shell_words::quote` quotes a word with `#`, so it stays literal.
        assert_eq!(rewritten("rg 'a#b'"), "engraph run rg 'a#b'");
        assert_eq!(rewritten("rg a#b"), "engraph run rg 'a#b'");
        assert_eq!(
            rewritten("git log --format=%h#x"),
            "engraph run git log '--format=%h#x'"
        );
        assert_eq!(rewritten("rg \"# todo\""), "engraph run rg '# todo'");
    }

    #[test]
    fn comment_detection() {
        assert!(has_unquoted_comment("# x"));
        assert!(has_unquoted_comment("git status #x"));
        assert!(has_unquoted_comment("a;#x"));
        assert!(!has_unquoted_comment("rg 'a #b'"));
        assert!(!has_unquoted_comment("rg a#b"));
        assert!(!has_unquoted_comment("rg \\#x"));
    }

    #[test]
    fn reserved_word_detection() {
        assert!(starts_with_reserved_word("for f in a b"));
        assert!(starts_with_reserved_word("done | wc -l"));
        assert!(!starts_with_reserved_word("rg done"));
        assert!(!starts_with_reserved_word("format x"));
    }

    const PY_EDIT: &str = "python3 - <<'EOF'\n\
        from pathlib import Path\n\
        p = Path('a.rs')\n\
        s = p.read_text()\n\
        p.write_text(s.replace('a', 'b'))\n\
        EOF";

    #[test]
    fn python_heredoc_that_reads_and_writes_is_an_edit() {
        assert!(is_python_heredoc_edit(PY_EDIT));
        assert!(is_python_heredoc_edit(&format!("cd /repo && {PY_EDIT}")));
        assert!(is_python_heredoc_edit(
            "/usr/bin/python3.12 <<EOF\nf = open('a')\ns = f.read()\nopen('a', 'w').write(s)\nEOF"
        ));
        assert!(is_python_heredoc_edit(
            "python <<EOF\nt = open('a').read()\nopen('a', 'w').write(t)\nEOF"
        ));
    }

    #[test]
    fn heredocs_that_are_not_python_edits_do_not_count() {
        // Python named only inside a file being written.
        assert!(!is_python_heredoc_edit(
            "cat > notes.md <<EOF\npython3 does p.read_text() then p.write_text()\nEOF"
        ));
        // Reads but never writes.
        assert!(!is_python_heredoc_edit(
            "python3 - <<EOF\nprint(open('a').read())\nEOF"
        ));
        // Not a heredoc.
        assert!(!is_python_heredoc_edit(
            "python3 -c \"open('a','w').write(open('b').read())\""
        ));
        assert!(!is_python_heredoc_edit("python3 edit.py"));
        // Not Python.
        assert!(!is_python_heredoc_edit(
            "node <<EOF\nfs.read_text(); x.write_text()\nEOF"
        ));
    }

    #[test]
    fn python_interpreter_names() {
        for w in ["python", "python3", "python3.12"] {
            assert!(is_python(w), "{w}");
        }
        for w in ["python3.", "python3.x", "python2", "pythonista", "ipython"] {
            assert!(!is_python(w), "{w}");
        }
    }
}
