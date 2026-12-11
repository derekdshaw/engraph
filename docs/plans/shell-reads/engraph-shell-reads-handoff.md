# Handoff: shell-read blocking and rg bounding in engraph

Context from a claude.ai session (2026-12-10). Supporting files, put next to this one:

- `session-audit-v2.py`: transcript auditor (stdlib Python). Run: `python3 session-audit-v2.py ~/.claude/projects --exclude hfi`
- `block-shell-reads.py`: working prototype of the PreToolUse deny hook. Use it as the spec for the engraph port.

## What the audit found (81 sessions, hfi sessions excluded)

Tool-result tokens (estimated as chars/4, deduplicated by tool_use_id):

- Bash: 2.47M (60%). Read: 732k (18%). WebFetch: 640k (15%).
- Inside Bash: `sed` 540k, `cat` 419k, `rg` 362k, `python3` 153k.
- So shell file reading (`sed -n` + `cat`) at ~960k is more than the Read tool itself.

Findings:

- `python_as_edit`: 528. These are Python heredocs that read a file, replace text and write it back. Mostly on `crates/engraph-codegraph/src/bazel_symbols.rs`.
- `spilled_output_reread`: 6. The agent read whole `tool-results/*.txt` files, which defeats the output cap.
- Parallel subagents fetched `fossil-scm.org/.../sync.wiki` 4-5 times (~56k tokens).

## Working theory (unconfirmed)

1. The agent reads files with `sed -n` / `cat`, so Claude Code does not record a Read.
2. `Edit` then refuses ("file has not been read yet").
3. The agent falls back to Python read/replace/write.

Second theory: if engraph's hooks intercept or rewrite `Read`, the agent may be routing around them through Bash.

## Step 1: verify before building

1. **Is engraph's rg compression in the logged output?** Find `rg` tool_use blocks in a recent engraph session transcript. Check whether the logged command is the original or the engraph-rewritten one. Check whether the matching tool_result is compressed or raw.
2. **Cross-check `engraph gain`** for rg over the same period. If gain reports big rg savings but the transcript results look raw, compression is not applied where we think it is.
3. **Confirm the Edit theory.** In a session with `python_as_edit` hits, look for an Edit error ("not been read") just before the Python edit.
4. **Check engraph's own hooks** (`crates/engraph-cli/src/hooks.rs`). Does anything touch `Read` in a way that pushes the agent to shell reads?

Report the results before step 2. If theory 1 is false, rethink the design.

## Step 2: design for engraph

Treat search and file reads differently:

- **rg: compress and bound.** This fits engraph's existing compression. Add a default match cap with a "+K more matches" footer, so output stays small even when compression misses.
- **cat / sed -n / head / tail on files: deny.** Do not compress them. Cheaper shell reads keep the agent away from Read, which keeps breaking Edit. Return a PreToolUse `deny` decision whose reason points to Read with offset/limit.

Rules from the prototype (`block-shell-reads.py`):

- Allow anything piped into a limiter (`| head`, `| wc`, `| jq`, `| rg`, ...).
- Allow heredoc writes (`cat > f <<EOF`, `cat <<EOF`), `sed -i`, `tail -f`.
- Allow bounded rg (`-l`, `-c`, `-q`, `-m N`, `--files`).
- Strip heredoc bodies before parsing.
- Split chains on `&&`, `||`, `;`, newline. Strip `cd X &&` and `timeout N` prefixes.

Implementation notes:

- Put deny and rewrite in the same hook, so order is explicit. Separate parallel hooks would let a deny override a rewrite unpredictably.
- Reuse engraph's existing Bash command parser. Do not add a second regex set.
- Count denials in `engraph gain`, so we can see whether the agent adapts or keeps hitting the wall.
- Port the prototype's test cases (16 commands, expected allow/block) as unit tests.

## Step 3: measure

Run for about a week, then rerun the audit. Expected:

- `sed` + `cat` share of Bash tokens drops sharply.
- `python_as_edit` drops. If it does not, the Edit theory is wrong.
- Denial count in `engraph gain` falls over time.

## Not in scope (yet)

- Tier 2 LLM review for "should have used a skill". Skill use is low (about 18 calls in 81 sessions), but deterministic fixes come first.
- Session-end hook and weekly proposal loop. Revisit after the measurements above.
