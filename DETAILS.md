# Engraph — Architecture & Algorithms

This document is the technical companion to `README.md`. Where the README
says *what* you can do, this file says *how* each piece is built and *why*
the design landed where it did. Read alongside the source.

File paths use `crate/path:line` form so you can jump straight to the code.

---

## 1. Guiding principles

These are the constraints every feature is measured against. They explain
why the codebase is shaped the way it is.

- **Local-first.** Storage is one SQLite file. No daemon, no cloud
  dependency, no per-machine schema bootstrap. The full session memory and
  telemetry are inspectable with `sqlite3` from any shell.
- **Deterministic where possible.** The compressor, the per-command
  filters, and the retrieval scoring are all deterministic given the
  same input. This is what lets us write fixed-point ("idempotent") and
  byte-exact golden snapshot tests.
- **Idempotency over integrity.** Compressing already-compressed text is a
  no-op (sentinel fast-path), not an error. The system is built to be
  called twice; double-application never corrupts state.
- **No bypass paths.** When a wrapped command exists, the PreToolUse hook
  rewrites Claude's raw command to route through `engraph run`. Claude
  can't accidentally "forget" to use the wrapper — the hook substitutes
  silently. The escape hatch (`engraph run` already in the command, env
  prefix, compound shell) is detected explicitly and falls back cleanly.
- **Telemetry pays for itself.** Every compression, retrieval, and wrapped
  command writes a row to `events` with input/output tokens. `engraph
  gain` reports the running savings; nothing is asked to be trusted on
  faith.
- **Cross-platform Rust.** Unix-only APIs (file inode, POSIX signals) are
  `#[cfg(unix)]` gated. Everything else is portable; CI runs on Linux,
  macOS, and Windows.

---

## 2. Architecture

### 2.1 Crate layout

```
crates/
├── engraph-core/          schema, db pool, telemetry, budget, tokens, embedding trait
├── engraph-compress/      compressor + per-command filters (git, cargo, npm, …)
├── engraph-retrieve/      FTS+scoping+KG, hybrid (feature-gated)
├── engraph-ingest/        JSONL → SQLite, rotation guard, compress-existing sweep, session digests
├── engraph-codegraph/     SCIP ingest → entities/relations, subgraph formatter, Bazel
└── engraph-cli/           the `engraph` binary (subcommands + hooks)
```

The dependency graph is strictly downward: `engraph-cli` consumes everything.
`engraph-retrieve` consumes only `engraph-core`. `engraph-ingest` consumes
`engraph-core`, `engraph-compress`, and `engraph-retrieve`. `engraph-codegraph`
consumes `engraph-core`. There are no cycles. `engraph-core` has no
dependencies on the other engraph crates — it's where shared types
(database pool, telemetry, error type, token counter, embedding trait) live.

### 2.2 Runtime data flow

```
                ┌─────────────────────────────┐
                │  Claude Code session         │
                └─────┬───────────────────────┘
                      │ stdin JSON
   SessionStart hook ─┤                     ┌──── stdout JSON
                      ▼                     │     (additionalContext)
              ┌─────────────────┐           │
              │ engraph hook    ├───────────┘
              │   session-start │
              └─────────────────┘
                      │
                      │ reads context_items, bugs, do_not_repeat,
                      │ session_budget; emits ≤ 2KB markdown brief
                      ▼
                ┌─────────────────────────────┐
                │ ~/.local/share/engraph/     │
                │   engraph.db (SQLite WAL)   │
                └─────┬─────────────┬─────────┘
                      ▲             ▲
                      │             │
   PreToolUse(Bash) ──┤             │── compress sweep, recall, telemetry
                      │             │
                      ▼             │
              ┌─────────────────┐   │
              │ engraph hook    │   │
              │   pre-bash      │   │
              └─────┬───────────┘   │
                    │ stdout JSON   │
                    │ (allow/deny/  │
                    │  updatedInput)│
                    ▼               │
              ┌─────────────────┐   │
              │ Claude Code     │   │
              │ runs wrapped:   │   │
              │ `engraph run …` │───┘
              └─────────────────┘
                    │
                    │ child process output → per-command filter → compressed text
                    ▼
                stdout to Claude
```

The arrows make explicit the two transactional surfaces:

1. **PreToolUse(Bash)**: Claude proposes a command; engraph rewrites it
   (or denies with a suggestion). Output going back into Claude's
   transcript is compressed.
2. **SessionStart**: Claude opens a session; engraph injects a brief.

Everything else (ingest, compress-existing sweep, recall) is initiated
manually or via additional hooks the user wires up.

### 2.3 Storage: SQLite WAL, schema versioning

One database, opened by `db::open_pool` (`engraph-core::db`).

- **WAL mode** set once per DB; multiple readers + one writer without
  blocking. `synchronous = NORMAL` is the WAL-appropriate durability /
  speed tradeoff.
- **Per-connection pragmas** in `db::Pragmas::on_acquire`:
  `synchronous = NORMAL`, `foreign_keys = ON`, `mmap_size = 268_435_456`
  (256 MB memory-mapped region — helps FTS5 scans and codegraph subgraph
  queries that page-fault on cold cache), `cache_size = -64000` (64 MB
  page cache; the negative form is "size in KiB" per the SQLite docs).
- **r2d2 connection pool** (`max_size = 4`). Per-call `busy_timeout = 5s`
  absorbs incidental contention.
- **Schema migrations** are a `&[&str]` array; each entry is one SQL batch
  applied inside its own transaction and recorded in `migrations`
  (`engraph-core::schema`). `SCHEMA_VERSION` is a compile-time
  constant; `check_drift` refuses to run if the on-disk schema is *newer*
  than the binary expects.
- The path defaults to `dirs::data_local_dir()/engraph/engraph.db`,
  overridable with `ENGRAPH_DB_PATH`.

#### Why one file, not many

Two reasons. First, FTS5 + a knowledge graph + telemetry + session memory
all want the same connection so they can be queried as one transaction.
Second, distribution is brutal: shipping one SQLite file makes the
backup-and-restore story trivial.

#### Schema highlights

| Table | Role |
|---|---|
| `messages`, `sessions` | The JSONL ingest output. Messages have `content_compressed` + `content_hash` so a compressed message stays auditable. |
| `messages_fts`, `context_items_fts` | FTS5 external-content indexes. `INSERT`/`DELETE` triggers keep them aligned; `UPDATE` triggers were intentionally dropped in v5 so `compress-existing` doesn't overwrite the index with compressed text (see §6.4). |
| `embeddings` | `(target_kind, target_id, model_id)` PK so vectors under different model versions coexist; cosine search ignores wrong-model rows. |
| `events`, `session_budget` | The telemetry + budget surface. |
| `entities`, `relations` | Knowledge-graph tables with `provenance ∈ {extracted, inferred, ambiguous, generated}`; `relations.line` is the line of the call or reference an edge comes from (v14). The codegraph populates these from SCIP per-language indexers; `entities` carries `file_path`, `line_range`, `signature` (v6), `qualified_name` (v12), and `scheme`, the indexer that wrote the symbol (v13). |
| `scopes`, `scope_members` | Mempalace-style hierarchical scoping (project / topic / time-window / custom). Used by recall to restrict results to a `cwd` or named scope. |
| `ingestion_log` | One row per JSONL path with `(last_offset, last_inode, last_size, last_mtime)` so we can detect rotation/truncation (§6.1). |

---

## 3. The compression pipeline

Entry: `compress(CompressInput)` → `CompressResult`
(`engraph-compress`).

Six steps, in strict order. Each step is independently testable.

### 3.1 Step 1 — sentinel fast-path

```
text.starts_with("<<engraph:v1:compressed>>") ? return as-is
```

This is the idempotency guarantee (`sentinel.rs`). Compressing a
compressed string is the literal-bytes identity. The cost: a 25-byte
string compare. The benefit: callers never need to track whether a row
has been compressed before, and accidental double-compression in a sweep
is a no-op rather than a destructive re-paraphrase.

We do *not* validate integrity in the fast-path: anything that happens
to start with the sentinel round-trips. Integrity belongs in
`content_hash` adjacent to the stored text (see schema), where the caller
can verify against the original-bytes SHA-256 if they care.

### 3.2 Step 2 — whitespace normalization

`normalize_whitespace` (`lib.rs`): collapse runs of spaces/tabs to one
space per line, trim trailing whitespace, drop trailing empty lines.
Paragraph breaks (single `\n\n`) are preserved.

This is a determinism gate. Without it, two inputs that differ only in
trailing whitespace would produce different sentinel'd output, breaking
re-ingest idempotency on transcripts written by editors with different
newline conventions.

### 3.3 Step 3 — per-kind preprocessing

`preprocess::apply` (`preprocess.rs`) dispatches on `CompressKind`:

| Kind | Preprocessing |
|---|---|
| `ToolOutput` | strip ANSI escapes → drop progress lines (carriage-return-overwrite + `^[\s#=>\-_.\d%/|]*$`) → dedupe consecutive identical lines (`a\na\na\n` → `a\n[engraph: + 2 more identical lines]\n`) |
| `SessionMessage` | strip `{"type":"tool_use"/...}` envelope lines → truncate long base64/hex blobs to `head…[NB]…tail` |
| `ProjectNotes` | strip HTML comments → collapse blank-line runs |
| `Generic` | no-op |

Each is an additive filter chain over `&str`. Per-kind separation means
the ranking step (next) operates on already-denoised content; the same
ranking math behaves well across very different content classes.

#### Why dedupe consecutive instead of global

Two reasons. First, "global dedupe" loses structural meaning: a tool-output
log that repeats `OK` 50 times across different stages is meaningfully
different from one that repeats `OK` 50 times in a row. Second, consecutive
dedupe is O(n) without auxiliary state. The `[engraph: + N more identical
lines]` annotation (N = run length − 1) preserves count for diagnosability.

### 3.4 Step 4 — extractive sentence ranking

`rank::extract` (`rank.rs`).

The math:

```
for each non-stopword term t in document:
    freq[t] = count of t across whole doc

for each sentence s:
    ws = non-stopword tokens in s
    if ws is empty: drop sentence entirely
    score(s) = sum_{t in ws}(freq[t]) / sqrt(|ws|)

sort sentences by score desc, original-index asc for ties
greedy-fill in score order: once ≥1 sentence is kept, skip any sentence that
  would push cumulative over target_tokens; stop when cumulative ≥ target_tokens
emit kept sentences in original document order
```

Why this exact shape:

- **Sum of term frequencies, not TF-IDF.** TF-IDF needs a corpus; we
  have one document at compression time. Plain TF gives a robust
  document-internal salience signal: if a term keeps reappearing, it's
  probably what the document is about.
- **Divide by `sqrt(|ws|)`.** Plain sum-of-frequencies massively favors
  long sentences (more terms, more frequency mass). `/ sqrt(|ws|)` is
  the BM25-flavored length normalization that prevents that, without
  overcorrecting into a length-anti-preference like `/|ws|` would.
- **Drop stopword-only sentences instead of zero-scoring them.** A
  zero-scoring sentence ties against any other low-score sentence in
  the original-index tiebreaker, and could be picked when it carries
  zero information. Dropping them is the simpler, correcter behavior.
- **Tie-break on original index ascending.** Determinism plus: when two
  sentences score identically, the earlier one wins. Combined with the
  "emit in original document order" final step, this preserves
  narrative flow.
- **Greedy fill with token check.** `target_tokens` is a soft floor —
  the algorithm stops once cumulative ≥ target. An over-budget sentence is
  *skipped* (not stop-the-fill) once anything is already kept, so later
  smaller high-score sentences can still be packed in. A minimum of 32
  tokens (`lib.rs`) keeps very short inputs from being compressed below
  intelligibility.

### 3.5 Step 5 — caveman brevity (opt-in)

`brevity::strip_fillers` (`brevity.rs`). Removes articles (`a`, `an`,
`the`) and a fixed list of filler words (`just`, `really`, `very`,
`actually`, `basically`, `literally`, `simply`, `quite`, `rather`,
`somewhat`, `perhaps`, `maybe`).

Words are deleted in place and every other byte is copied verbatim. A word
goes only when it stands alone in prose (after whitespace or at the start,
followed by a space, outside backticks), so identifiers such as `foo(a, b)`
and `a.b`, flags such as `--from-stdin`, and code spans survive.

Opt-in per call, never per-kind default. Articles carry meaning in prose
("the foo" vs "a foo" is sometimes the whole point); we only apply this
to inputs where verbatim grammar isn't preserved anyway, like noisy tool
output.

### 3.6 Step 6 — sentinel stamp

`sentinel::stamp` (`sentinel.rs`) prepends `<<engraph:v1:compressed>>\n`.
No trailer: an in-band hash trailer would be indistinguishable from
arbitrary content, breaking the "anything starting with sentinel
round-trips" contract. Provenance (`original_hash`, `original_tokens`,
`compressed_tokens`, `algorithm_id`) lives in `CompressResult` and is
persisted alongside the row by the caller.

### 3.7 Idempotency: the fixed-point property

Compose the six steps and you get a function `f` such that `f(f(x)) =
f(x)` for all `x`. The sentinel fast-path makes this trivially true on
the second invocation; the normalization steps before it are what make
the first invocation produce a stable output that the fast-path will
recognize. The unit test `idempotent_on_second_pass`
(`engraph-compress`) pins this.

This is why `compress-existing` is safe to run repeatedly: every row
either passes the sentinel check (no-op) or gets compressed once and
sentinel'd, after which it joins the no-op group.

---

## 4. Per-command output filters

`engraph run <cmd> [args...]` spawns the wrapped command, picks a filter
based on `(cmd, first arg)`, runs it on the captured `(stdout, stderr,
exit_code)`, prints the filtered text, and exits with the child's exit
code (`engraph-cli` `Cmd::Run` branch).

### 4.1 Dispatch

`filters::pick(cmd, args)` (`engraph-compress::filters`) is a
single big `match` returning a `Filter { id, kind, run }` descriptor,
where `kind: OutputKind` (`Event` or `Content`) is declared on every arm,
beside the command it classifies — a new filter cannot be added without
the decision, and the fallback is content, so an unknown command can
never be collapsed. Before the
match, `command_basename` reduces a path-like `cmd` (`/usr/bin/git`,
`./gradlew`) to its basename, and `strip_launcher` peels a launcher
prefix (`uv run`, `python -m`, `python3 -m`, `npx`, `pnpm exec`) so the
launched command routes: `pick("uv", ["run", "pytest"])` selects the
`pytest` filter. The unknown fallback is `(generic::filter, "generic")`.

Before `pick`'s choice runs, `engraph run` strips ANSI escapes from stdout
and stderr once (`util::strip_ansi`) — CSI (colors, cursor moves) and OSC
(terminal hyperlinks, as on cargo's `Finished` line with color forced) —
so every filter sees plain text.
Inside the strip, `collapse_overwrites` first removes the text a terminal
would have overwritten — a segment that a cursor movement (`ESC[…A`–`H`),
a whole-line erase (`ESC[1K`, `ESC[2K`), or a `\r` with more text after it
follows; a segment ended by `\n` is a line and stays (`ESC[K` erases to
the right of real text). It runs while the sequences are still present —
they are the evidence of the overwrite — and the regex then removes what
remains. A rich console (`gradle --console=rich`) and forced-color
progress bars thus leave no joined fragments. The `\r` rule that
`drop_progress_lines` carried for the `compress()` path now lives here
for both paths.
Libraries color their output into a pipe: with `DEBUG=1` in the
environment, 1,508 of 1,670 lines of `hono-typescript`'s `vitest run`
carried escapes (the debug lines of its request interceptors, which
`@open-draft/logger` writes only when `DEBUG` is set), 27 KB of a 157 KB
run. Most filters key on
line prefixes (`✓`, `PASS`, `ok\t`, `warning:`), which a leading color code
defeats, so the strip is central rather than per filter; the `bazel`, `git`
and `search` filters also strip for themselves, which is now redundant but
harmless. Input tokens still count the raw bytes: the escapes are what
Claude would have received.

After the strip, and only when the picked filter's kind is `Event`,
`util::collapse_repeated_lines` collapses repeated log lines: a line that
starts with a timestamp (`10:23:21:255`, `2026-11-14T10:23:21.255Z`,
`[10:23:21]`, …) is keyed by the text after it and collapses at 2
occurrences anywhere in the output: the first line of a key stays, the
later ones go, and `[engraph: + N more lines like the one above]` follows
the first. A line with no timestamp collapses only in a run of 3 or more
identical lines next to each other (the threshold keeps a coincidental
repeat of real output). One that recurs a block apart stays: it belongs
to a different diagnostic — the `|` gutter of every rustc warning, the
`left:`/`right:` of every failed `assert_eq!` — and folding it across the
whole output removed those lines from all but the first diagnostic (and
cut `cargo build`'s warning count). That gives up the coverage case below:
its 7 frames repeat a block apart, so they stay. A blank line never
collapses. Kept lines are unchanged, so no filter's prefix
test changes; the text is returned borrowed when nothing collapses. For
`Content` filters (file reads, diffs, searches, listings) the collapse
never runs: every line is data — `engraph run cat app.log` returns the
file. The cases that found it: hono's tests with `DEBUG=1` wrote 1,508
interceptor debug lines, and a coverage failure repeated the same 7 stack
frames 145 times.

Each `FilterFn` has signature
`fn(&FilterCtx) -> FilterOutput` where `FilterCtx` carries the four
fields the filter needs (`args`, `stdout`, `stderr`, `exit_code`).
`cmd` is omitted intentionally — `pick()` has already routed on it
before handing off a `FilterFn`, so the callee already knows which
command it was chosen for. This keeps filters trivially testable: no DB,
no IO, no global state.

The filter ID returned by the picker and the `filter_id` stamped on the
`FilterOutput` must agree — a regression test pins every cargo and git
arm to enforce this (`crates/engraph-compress/tests/filter_ratios.rs::picker_and_filter_output_agree_on_filter_id`).
The mismatch we paid for once was `cargo check` (picker said
`cargo_check`, but the underlying `cargo::build` stamped `cargo_build`);
the v2.1 fix introduced a thin `cargo::check` wrapper.

`engraph run` prints only `FilterOutput::text`, so a filter that shapes
stdout alone must still surface a failure's stderr. Filters that don't fold
stderr in themselves wrap their text in `util::with_stderr_on_failure`, which
appends it (capped at 50 lines) only when `exit_code != 0`; success output is
unchanged. `tests/stderr_on_failure.rs` runs every `pick` arm with a failing
stderr and fails if any filter drops it — add new arms there.

### 4.2 Filter taxonomy

Each filter has the same broad shape:

```
combined = stdout + stderr        (filters that care about both)
out = String::with_capacity(...)
for line in combined.lines():
    if line matches "noise pattern": skip
    else: out.push_str(line); out.push('\n')
out.push_str("[engraph: <counts>, exit <code>]\n")
```

Specific noise patterns by family:

| Family | Drop | Keep | Summarize |
|---|---|---|---|
| cargo (build/check/clippy/doc/bench/audit/tree) | `^\s*(Compiling\|Checking\|Downloading\|Updating\|Fresh\|Finished\|...)\b` | warnings, errors | counts |
| cargo test (libtest) | `^test \S+ \.\.\. (ok\|ignored)\b` | `---- foo stdout ----` headers, failure panics, `test result:` summary | passed/failed/ignored counts |
| cargo test (nextest) | `^PASS \[\s*\d+\.\d+s\]` | `^FAIL \[\s*\d+\.\d+s\]` lines, summary | counts |
| git log | full commit blocks | one line per commit: `<7-char hash> <subject>` | total commit count; `--oneline` passes through |
| git diff | non-stat hunks summarized as `+X -Y :: first changed line` | `diff --git`, `--- ` / `+++ ` headers, `@@` hunks | hunk-level adds/removes |
| tree / fd / ls | depth-truncated; long flat lists capped | first N entries; depth limit | `truncated N more entries` |
| rg / grep | flat match lists capped | first N matches | `truncated N more matches` |
| docker / kubectl | annotations / spec blobs | events, container/pod summaries | row caps |
| npm / pnpm / yarn (install, test) | per-package "added N" progress | totals, vulnerability count | summary |
| pytest / pip / uv / go test / go mod tidy | pass-progress lines | failed test output, summary | counts |
| lint (ruff / mypy / eslint / tsc) | info / progress lines | diagnostics (errors, warnings) | `[engraph: <name> N errors, M warnings, exit C]` |
| make / mvn / gradle (incl. `./gradlew`) | recipe echo, dir-change, download / progress lines | errors, build / test results | dropped-line count + exit |
| gh (pr / issue / repo, `list`\|`view`) | extra comment bodies (keeps first 3) | rows / item body | `[engraph: hid N comments]` |
| cat / bat / less (whole-file read) | line comments by extension; runs of blank lines | first 400 lines + last 100 lines if file > 500 lines | `[engraph: omitted N middle lines]` |
| head / tail (user-windowed read) | line comments by extension; runs of blank lines | every line the user asked for | none — no re-windowing on top of the user's `-n` |

### 4.3 Why per-command not generic

A single generic compressor running over `git log` would extract whatever
TF-IDF said was salient and lose the structure ("which commits exist in
what order"). Per-command filters know that `git log` is N commit
blocks and can collapse each to its subject without losing the count.
The ratio gains are dramatic: `git_log_under_quarter`
(`crates/engraph-compress/tests/filter_ratios.rs`) demonstrates < 0.3 on 50 commits.

The unknown-command fallback (`generic::filter`) routes through
`compress(CompressKind::ToolOutput)`, so users still get *some* savings
even on tools we haven't written a filter for.

### 4.4 Golden snapshot pinning

`crates/engraph-compress/tests/golden_fixtures.rs` (`golden_fixtures_byte_exact`)
walks `crates/engraph-compress/tests/fixtures/<name>.in.txt` →
`<name>.expected.txt` pairs and asserts byte-exact match after running
the right filter. Three pinned today (`git_log_basic`,
`cargo_check_basic`, `cargo_test_nextest`). Output-format drift in a
filter shows up as a diff in the golden assertion, not as a subtle
behavior change. A negative test ensures missing fixtures panic rather
than silently passing.

### 4.5 The read bucket — file-content filters

`crates/engraph-compress/src/filters/read.rs` covers `cat`, `bat`, and
`less` (whole-file reads) and `head` / `tail` (user-windowed reads).
The two functions share three building blocks:

- **Language-aware comment strip.** `comment_markers_for(ext)` maps
  the file extension (extracted from the last non-flag, non-numeric
  arg) to a slice of line-comment prefixes — `#` for Python, `//` for
  Rust / Go / JS / TS / JSX / TSX. Lines whose `trim_start()` starts
  with a marker are dropped. Block comments (`/* */`, multi-line
  docstrings) are intentionally NOT handled — a regex-only stripper
  can't safely cross newlines, and the savings on file-scoped reads
  don't justify a full lexer per language. Conservative wins.
- **Blank-line collapse.** Within a single pass over the surviving
  lines, runs of blank lines fold to one.
- **Head + elided + tail windowing (cat/bat/less only).** If the
  filtered text exceeds `CAT_HEAD_LINES + CAT_TAIL_LINES` (400 + 100
  by default), keep the first 400 and last 100, emit
  `[engraph: omitted N middle lines]` in between. `head` and `tail`
  skip this step: the user already chose a window via `-n`, and
  re-windowing on top of that is more confusing than helpful.

**Empty-filter fallback.** If language stripping accidentally empties
a non-empty input (all-comments file, comment-only header, etc.),
`fallback_if_emptied` returns the raw text prefixed by
`[engraph: filter emptied input; raw follows]`. Claude never sees a
blank file by mistake — a class of failure rtk reported and engraph
adopts as a hard guarantee from day one.

**Unknown extensions** pass through unstripped. That keeps `.csv`,
`.json`, `.md`, and anything with `#` or `//` as legitimate data
characters from getting silently corrupted.

---

## 5. Tool-use hooks: PreToolUse and PostToolUse

Three Claude Code lifecycle events get engraph handlers, in
`engraph-cli` (hook entrypoints in `hooks.rs`, the bash-rewrite parser in
`rewrite.rs`, the symbol-redirect logic in `redirect.rs`):
`PreToolUse(Bash)` rewrites bash commands (and, as a separate gate, can deny
a symbol grep); `PreToolUse(Grep)` redirects symbol lookups to the codegraph;
`PostToolUse(Read)` appends an indexed-symbol map to file reads. All
three read their tool-input JSON from stdin, decide an outcome, emit the
appropriate JSON on stdout, and exit 0.

### 5.1 PreToolUse(Bash) decision tree

`run_pre_bash_hook` (`hooks.rs`) runs two independent gates on the raw
command string. The subgraph-redirect gate comes first and is *not* part of
the rewrite enum:

```
command = tool_input.command;  empty? → Passthrough (no JSON)

# Gate 1 — subgraph redirect (redirect.rs), before any rewrite
try_subgraph_redirect_for_bash(command, conn):
    has_heredoc OR has_unquoted_shell_meta? → skip
    shell_words::split → argv; strip_command_prefix; normalize_argv0
    argv[0] in {rg, grep} AND first non-flag arg resolves to 1-8 indexed entities
        → emit_subgraph_deny: permissionDecision "deny" pointing at
          `engraph subgraph <pattern>`, then return

# Gate 2 — try_auto_rewrite(command) (rewrite.rs) → Rewrite | Passthrough
command starts with "engraph " or contains " engraph run "? → Passthrough (recursion guard)
has_heredoc(command)? → Passthrough (rewriting would corrupt the body)
has_unquoted_shell_meta(command)? → rewrite_pipeline(command):
    split into pipeline stages; bail (Passthrough) on ; && || & redirects $()
    classify_for_wrap(stage[0]) has a non-generic filter
        AND every downstream stage is a display sink (head/tail/less/cat/more/bat)?
            → Rewrite: wrap the producer, keep the pipe intact
    else → Passthrough
otherwise (plain command):
    classify_for_wrap(command):
        strip_command_prefix(argv): sudo/env → None; peel `FOO=bar` (whitespace value → None)
        normalize_argv0 (classification copy only): /usr/bin/grep → grep;
            the wrapped argv keeps the path the user typed
        strip_git_global_opts(argv): drop -C/-c/--git-dir=/--work-tree= when argv[0] == "git"
        pick(argv[0], argv[1..]) == "generic"? → None
    None? → Passthrough
    Some(prefix, argv, filter_id) → Rewrite: `<prefix...> engraph run <argv...>`
            with shell-words-quoted args (prefix tokens emitted verbatim —
            shell_words::quote would mis-quote `KEY=value` as a command name)
```

`try_auto_rewrite` returns a two-variant `RewriteOutcome` enum (`rewrite.rs`):

- **Rewrite**: `permissionDecision: "allow"` + `updatedInput.command =
  "engraph run …"`. Claude Code substitutes the new command before
  executing. The rewrite is invisible to Claude's reasoning loop — Claude
  sees the wrapped command run, with the compressed output, in the
  transcript.
- **Passthrough**: no JSON, exit 0. Claude Code treats this as "no
  decision," runs the original command unchanged. This is the fate of every
  compound command the pipeline path doesn't handle (`&&`, `;`, byte-consuming
  pipes, redirects, command substitution).

The only `deny` the bash hook ever emits is the Gate-1 subgraph redirect
(`emit_subgraph_deny`, `redirect.rs`) — there is no "deny+suggest the
subcommand" path; unwrappable commands simply pass through.

### 5.2 Why PreToolUse to rewrite, PostToolUse only to augment

Claude Code's PostToolUse hooks **cannot replace** the tool's output —
they can only append to it (via `hookSpecificOutput.additionalContext`).
To get the compressed output into Claude's transcript, the command
itself must be rewritten before execution. The PreToolUse
`updatedInput.command` is the only path for that. The same property
in reverse is why PostToolUse is the right surface for the
codegraph **augment** in §5.6 — appending an indexed-symbol map after
a Read doesn't need to (and couldn't) displace the Read's actual
content.

### 5.3 Quote-aware shell-meta detection

`has_unquoted_shell_meta` (`rewrite.rs`) tracks single quotes, double
quotes, backslash escapes, and `$(...)` substitutions while scanning for
meta characters. False positives are tolerated (the fallback is the safe
Passthrough, or the pipeline path which only wraps display-sink pipes);
false negatives would be catastrophic (rewriting a compound pipeline that
the wrapper doesn't actually handle), so the detection errs conservative.

`has_heredoc` reuses the same quote-tracking loop to spot
`<<TAG` outside quotes. Heredoc detection short-circuits the rest of
the decision tree to Passthrough: any rewrite that re-shelled the
command would terminate the heredoc body at the wrong place or pull
the body lines into argv.

`has_shell_expansion` uses the same loop to find words the shell would
expand: `$` or a backtick outside single quotes, or an unquoted `*`, `?`,
`[`, `{`, or word-leading `~`. `build_wrapped` re-quotes every argv word, so
wrapping `fd . ~/x` or `rg foo src/*.rs` would hand the tool the literal
`'~/x'` / `'src/*.rs'`. Any segment with an expansion passes through instead.

`is_env_assignment` is a tight identifier-equals-anything
check matching POSIX variable-name rules. Its only caller is the
prefix-peeling logic in `strip_command_prefix`.

### 5.4 Parser-shape normalizers

The rewrite pass would misroute several common command shapes without
explicit normalization. Each is a single helper called from
`classify_for_wrap` (which both `try_auto_rewrite` and `rewrite_pipeline`
invoke, per command or per pipeline stage):

- `strip_command_prefix` peels `sudo` / `env` (by bailing
  out — different privilege boundary or non-trivial flag parsing)
  and leading `FOO=bar` env assignments (peeled and re-emitted ahead
  of `engraph run` so the child inherits them). Values containing
  whitespace bail to Passthrough — re-quoting `MSG='hello world'` for
  the rewrite is fragile, and Passthrough at least runs the original
  command correctly.
- `normalize_argv0` maps absolute and `./`-prefixed argv[0]
  values through `Path::file_name` so `/usr/bin/grep` and
  `./gradlew` classify the same as the bare names. Does nothing to
  non-path argv[0]. It runs on the classification copy only: the
  wrapped argv keeps the path, so the binary the user named is the
  one that runs (and a bare `gradlew` is not on PATH anyway).
  `filters::pick` applies the same basename rule (`command_basename`),
  so `engraph run /usr/bin/git log` selects `git_log`.
- `strip_git_global_opts` walks argv when argv[0] == "git"
  and drops the global options `-C path`, `-c key=value`,
  `--git-dir=…`, `--work-tree=…`. Without this, `git -C /tmp status`
  classifies as `generic` (because `pick("git", ["-C", ...])` falls
  through), losing all of the git-specific filter savings. The
  option-length count is delegated to `filters::git_global_opt_len`
  (engraph-compress), shared with `pick` so both agree on where the
  subcommand starts.

### 5.5 Subgraph redirect on `rg` / `grep`

`try_subgraph_redirect_for_bash` (`redirect.rs`) runs as a separate gate
in `run_pre_bash_hook`, before `try_auto_rewrite` is called at all. It
does its own normalization (`shell_words::split` → `strip_command_prefix`
→ `normalize_argv0`): argv[0] must be `rg` or `grep` (so `/usr/bin/rg` is
in scope thanks to `normalize_argv0`), and the first non-flag arg is the
candidate pattern. Heredocs and unquoted shell-meta commands skip the gate.

Shared with the native `PreToolUse(Grep)` path:

- `extract_symbol` pulls the symbol from the shapes a code search
  takes: a bareword (`parse`), a call (`parse(`), a path
  (`Foo::new`, `Foo#new`, `Foo.new`, also before a paren), or
  def/visibility keywords plus a name (`pub fn parse` → `parse`). A
  path keeps its whole qualified form (`Foo.new`) *and* its last
  segment (`new`). Identifiers must start with a letter or `_`; the
  symbol's own name must be ≥ 3 characters. Multi-word free text,
  regexes, and short tokens (`if`, `id`) skip the redirect; the `.` of
  a path shape is a separator, not the regex bypass.
- `try_subgraph_redirect` first compares a path with
  `entities.qualified_name` (§12.1 v12; `::`/`#` normalized to `.`, so
  `Config::new`, `Config#new`, and `Config.new` are one key), then each
  shorter suffix of at least two segments (`qualified_candidates`), since
  qualified names drop the module: `config::Config::new` finds
  `Config.new`. Only when nothing has any of those qualified names does
  the last segment go through the
  plain `WHERE name = ?1 OR id = ?1` lookup, and only for a `::` or `#`
  path: a `.`-only path with no qualified match is text (`Cargo.lock`,
  `self.config`) and keeps grepping. Both are `LIMIT 9`: only
  1–8 rows trigger the deny; 0 is a non-indexed name, 9+ is too
  ambiguous to be a useful neighborhood. The deny reason suggests the
  path as typed, so `engraph subgraph Config::new` resolves the same
  single symbol even when bare `new` has dozens.
- **The view of the checkout** (`view.rs`, plan 10 step 13): before
  matching, the redirect installs this checkout's view, so what it finds
  is the base graph with that checkout's overlay over it. The per-file
  branch-divergence check that preceded it is gone (step 14): a file the
  branch changed no longer turns the redirect off, because the overlay
  carries that file once the worktree's index run lands. `engraph
  subgraph` reads the same view and prints one note above the markdown
  (not in `--json`) when the graph is behind this checkout —
  `divergence::graph_behind_note`, which asks whether the base is stale
  in the base checkout and whether the overlay is stale anywhere else.

The gate matters: a permissive heuristic would deny on common
identifiers like `new` / `run` / `parse` (any of which has dozens of
entities in any real codebase) and Claude would burn turns hitting
deny → subgraph → ambiguous → retry. The 1–8 cap correlates the
redirect with cases where subgraph actually has a useful neighborhood
to show.

### 5.6 PostToolUse(Read) codegraph augment

`run_post_read_hook` is the answer to "what about file
reads?" PreToolUse on Read could only rewrite `tool_input.file_path`
(the path, not the content), and PostToolUse can't replace the tool
result — so neither hook can *compress* Claude Code's native Read
output. PostToolUse **can** append, and that's enough leverage.

Flow:

1. Parse `tool_input.file_path` from the stdin JSON. Empty path →
   Passthrough. Claude's Read sends absolute paths, while the codegraph
   stores repo-relative ones under the repo's key, so
   `divergence::indexed_location` maps an absolute path to
   `(canonical_repo_key, path relative to the git toplevel)`. A linked
   worktree maps to its repo's key. A git submodule maps to its own
   checkout, not to the gitdir (`<parent>/.git/modules/<name>`) that `git
   worktree list` reports for it, and not to the parent repo; the
   SessionStart refresh and `--if-changed` therefore treat the submodule's
   checkout as a main worktree. A relative path, or one outside git,
   is matched as given against any project.
2. `engraph_codegraph::subgraph::entities_in_file(conn, project, path, 30)`
   — `WHERE file_path = ?1 AND (?2 IS NULL OR project = ?2) ORDER BY
   <start line> LIMIT ?3`. `line_range` is text (`"101:120"`), so the
   order uses `CAST(line_range AS INTEGER)`, rows without a line last.
   The list leaves out variables, parameters, and type parameters that
   no relation goes from (`LISTED_IN_FILE`): local symbols, and the
   global parameters (`…m().(self)`) and type parameters (`…f().[T]`)
   that scip-python and scip-typescript write — in click's `_compat.py`,
   96 of 185 entities. A local function and a rust-analyzer impl block
   (`impl Batch`) stay, but not a local named only by its number
   (scip-typescript gives locals no display name, so `local 8` is `8`).
   Empty result → Passthrough (file isn't
   indexed).
3. `build_read_context` renders each entity as
   `` - `name` @ line_range — `signature` `` (signatureless entities
   skip the em-dash + backticks block to avoid `— \`\``).
4. `truncate_to_bytes(out, MAX_BRIEF_BYTES)` caps the addition at
   the same 2KB ceiling the SessionStart brief uses, so a single
   read of a large file can't blow the per-tool-result budget.
5. Emit `hookSpecificOutput.additionalContext` with
   `hookEventName: "PostToolUse"`. Claude Code appends it to the
   Read's tool-result block.

Telemetry charges the augment its output token count so
`engraph gain` shows the cost, not just the savings (counted in the
`record-read` child, below).

Each Read with a `file_path` also records one `read` event
(`telemetry::record_read`), also for files that are not indexed. `tool_response` carries what the read returned (Claude
Code 2.1.3xx): `{type: "text", file: {filePath, content, numLines,
startLine, totalLines}}`, where `content` holds only the lines that
`offset`/`limit` selected; `{type: "notebook", file: {cells: [{source, …}]}}`;
and `{type: "image" | "pdf", file: {base64, …}}`. `input_tokens` is the token
count of `content` (text) or the sum over the cell sources (notebook), and
0 for images and PDFs, which the tokenizer cannot measure. `filter_id` is
the `type`, so reports can keep these apart. The count leaves out the
`N\t` line-number prefixes that Claude sees, so it is a little low. The
path is stored only as `path_hash` (hex SHA-256 of `tool_input.file_path`),
which is enough to find reads of a file that the session read before.
`read_range` is the part of the file that the read returned:
`<startLine>+<numLines>` for text, `tool_input.pages` for a PDF, and NULL
when the read reports neither (a notebook, an image, a whole PDF). A failed
read gives no PostToolUse event and is not recorded.

The `cl100k_base` tokenizer takes ~70 ms to start (release build), in
each process. So the hook does not count: after it prints the augment, it
starts `engraph hook record-read` (hidden) detached, with stdout/stderr
null, and writes to its stdin only what the child needs: the session id
(`CLAUDE_SESSION_ID`, else the payload's `session_id`), the path, the type,
the range, the text to count, and the augment. The base64 of an image or a
PDF stays behind. The child reads all of stdin before it opens the
database, because the hook's write waits until the child reads it; the hook
then exits (~10 ms). The child counts and writes the `read_augment` event,
then the `read` event, both with the same session id. Its `latency_ms` is
the child's count time, not time that Claude waited.

Tests in `crates/engraph-cli/tests/pre_bash_hook.rs`,
`pre_grep_hook.rs`, and `post_read_hook.rs` pin each hook's branches
(rewrite, deny, passthrough, augment) plus tricky cases like
`git log --grep='foo && bar'` (meta inside single quotes — must not
deny), heredoc shapes, env-prefix re-emission, absolute-path argv[0]
classification, and entities without signatures rendering cleanly.

---

## 6. JSONL ingest pipeline

`engraph_ingest::ingest_file(conn, path)` is the entry point
(`engraph-ingest`). It walks the Claude Code transcript
file at `path` and inserts new messages into the DB, tracking offsets so
re-ingest is incremental.

### 6.1 Rotation / truncation / partial-line detection

Three failure modes for naïve "last offset" tracking:

1. **Rotation**: log rotated; new inode at same path.
2. **Truncation**: writer opened with `O_TRUNC`; same inode, smaller size.
3. **Partial trailing line**: a writer flushed mid-line; our `read_line`
   returns the partial bytes without a newline terminator.

The fix uses the fingerprint `(last_offset, last_inode, last_size)` stored
in `ingestion_log`:

```
prev_inode mismatches OR
file_size < prev_size (shrunk) OR
file_size < last_offset (truncated)
    → re-ingest from offset 0
otherwise → resume from last_offset

inside the read loop:
    line = reader.read_line()
    if line is empty (EOF): break
    if line doesn't end with '\n': partial — break WITHOUT advancing offset
    else: advance offset, process line
```

The partial-line fix is critical (regression test
`ingest_holds_offset_when_trailing_line_is_partial`,
`engraph-ingest`). Without it, a writer flushing mid-line
would commit our offset past the unparsed bytes, permanently skipping
that line on the next ingest.

### 6.2 Sidechain filtering

Claude Code's sub-agent feature emits transcript events with
`isSidechain: true`. `RawEvent` deserializes this into an `is_sidechain`
field (`ingest.rs`); the ingest loop checks it and skips those events —
they would otherwise pollute the main session memory with sub-agent chatter.

### 6.3 Per-file transactional commit

The previous auto-commit path issued ~3 statements per message
(`upsert_session`, `INSERT` into `messages`, scope membership). On a
5k-message transcript that's ~15k fsyncs in WAL mode. The current
implementation wraps the whole file's writes in a single SQL transaction
via a `TxGuard` RAII helper (`engraph-ingest`).

```rust
struct TxGuard<'a> {
    conn: &'a PooledConn,
    finished: bool,
}
impl Drop for TxGuard<'_> {
    fn drop(&mut self) {
        if !self.finished { let _ = self.conn.execute_batch("ROLLBACK"); }
    }
}
```

The guard exists because raw `BEGIN`/`COMMIT` via a pooled connection
would, on any `?` error in the loop, return the connection to the pool
with an open transaction. The RAII rollback closes that hole. We don't
use `rusqlite::Transaction` directly because that would require either
changing every downstream function signature from `&PooledConn` to
`&Connection`, or sprinkling `&*tx` at every call site — both noisier
than the small guard.

Expected throughput improvement is 5–10× on real transcripts (3
statements per message → 1 fsync for the whole file).

### 6.4 Compress-existing sweep + FTS retention

`compress_existing(conn, batch)` (`engraph-ingest`) walks
`messages` and `context_items`, compresses any row whose
`content_compressed = 0` and whose token count exceeds the threshold,
and writes the compressed text back. Session digests and `compact_summary`
messages are never touched, since they are already dense and kept
verbatim. Idempotent: the sentinel fast-path
makes a re-run a no-op even if `content_compressed` wasn't updated;
rows are also marked `content_compressed = 1` to skip re-tokenization
on the next sweep.

#### The FTS retention problem

Original schema: `messages_au` AFTER UPDATE trigger fires on every
content change, deletes the old FTS row, inserts the new one. After a
sweep, FTS would index the *compressed* text. Recall against the user's
original phrasing would degrade silently.

v5 migration drops `messages_au` and `context_items_au`. The INSERT
trigger still indexes new rows; the DELETE trigger still removes them.
UPDATE no longer touches FTS. Since SQLite's rowid is immutable across
UPDATEs when the primary key (TEXT) is unchanged, the FTS row remains
anchored to the same message after compression.

Tested by `compress_existing_keeps_fts_pointed_at_original` which seeds
a distinctive phrase, runs the sweep, and asserts FTS recall still
hits the original phrase against the compressed message.

### 6.5 Session digest

After each `ingest_file` pass, every session that gained a row gets its
digest rebuilt (`digest.rs`): one `session_digest` context item holding each
real user prompt plus the final visible assistant reply of that turn, as
`U: …` / `A: …` pairs. Selection is structural — no model, no prose rewriting
— so the text is verbatim and the build is deterministic. On real sessions it
runs 17–33% of the raw message tokens; caveman brevity manages ~94%.

- **Prompts**: leading harness tag blocks (`<local-command-caveat>`,
  `<command-name>`, `<task-notification>`, Codex `<environment_context>`, …)
  and `[Request interrupted by user…` lines are stripped; a row with nothing
  left, a skill body, or a sentinel-compressed row is not a turn. Claude Code
  `isMeta` lines (expanded slash-command prompts, permission notices) are
  ingested with role `meta` and never count. A slash command renders as typed
  (`/name args`) and is dropped when no reply follows (local commands).
- **Replies**: text before the first `[thinking] ` block; thinking never counts.
- **Compaction**: Claude Code's `isCompactSummary` line is ingested with role
  `compact_summary`. The digest starts with the last such summary verbatim
  (`[compacted]` header) and only renders turns after it.

The row id is `digest-<session_id>`, rebuilt by explicit DELETE + INSERT inside
the ingest transaction so the FTS insert/delete triggers stay in sync. Digests
are excluded from `recall`'s context-item search, since they only repeat
message text.

---

## 7. Retrieval

`engraph_retrieve::search(conn, &Query)` returns `Vec<Hit>` sorted by
score (`engraph-retrieve`).

### 7.1 Targets

A `Query` can request any combination of:

- `Target::Messages` (FTS5 over `messages_fts`, BM25-ranked)
- `Target::ContextItems` (FTS5 over `context_items_fts`)
- `Target::Bugs` (substring LIKE on summary/content)
- `Target::Entities` (substring LIKE on name)

Messages/ContextItems are full-text-indexed; Bugs/Entities use a simpler
substring filter because their content is typically short and structured.

### 7.2 FTS5 query sanitization

`sanitize_fts(s)` (`engraph-retrieve`) strips FTS5
meta-characters (`"`, `*`, `(`, `)`, `:`), then quotes each remaining
word and joins with whitespace (implicit AND). The empty case yields
`"\"\""`, a valid no-match query — avoids a syntax error when sanitizing
strips everything.

This means user-supplied text like `auth: token?` is rendered as
`"auth" "token?"`, AND-ed, with FTS5 quote semantics for each word.

### 7.3 Scoping

`ScopeFilter::All` runs unfiltered. `ScopeFilter::Project(name)`
resolves to the `scopes` IDs where
`kind = 'project' AND name = ? AND archived = 0`; the `scope_members` join
is then applied per-target during search. `ScopeFilter::Scope(id)` is a
single scope. Resolution happens once per query (`scope::resolve`,
`engraph-retrieve::scope`).

The SQL is built dynamically because the placeholder count varies with
the number of scope IDs (`?{i}` per ID, then the FTS query, then the
limit). The `limit` is bound as `Value::Integer`, not `Value::Text`, so
SQLite doesn't type-coerce.

### 7.4 BM25 ranking

FTS5's `bm25(messages_fts)` returns a *negative-is-better* number
(SQLite convention so an `ORDER BY rank` ascending matches relevance
descending). `Hit::score` flips the sign so all consumers can sort
descending uniformly.

`Hit::preview` for message and context-item hits is FTS5's
`snippet(…, 32)`: a ~32-token window around the match, still capped at 240
chars. A head-of-row cut missed matches deep in long messages. Rows rewritten
by the `compress-existing` sweep snippet from their compressed text, which
may no longer contain the matched term, so FTS5 falls back to the row head.

### 7.5 The hybrid path (Reciprocal Rank Fusion)

Behind the `embeddings` Cargo feature, `Strategy::Hybrid` fuses three
sources via RRF (`engraph-retrieve::hybrid`):

```
                ┌────────────────────────────┐
                │  FTS5 candidate pool        │
                │  (limit * CANDIDATE_MULT)   │   ┌── ranks by BM25
                └─────┬──────────────────────┘   │
                      │                          │
                      ▼                          ▼
              ┌─────────────────┐
              │ embed query     │
              │ (one call)      │
              └────┬────────────┘
                   │
                   ▼ batch-fetch stored vectors for all candidates
                   │  in one `(target_kind, target_id) IN (VALUES …)` query
              ┌─────────────────┐
              │ rank by cosine  │── ranks by semantic similarity
              └────┬────────────┘
                   │
                   ▼ sort candidates by ts desc
              ┌─────────────────┐
              │ rank by ts      │── ranks by recency
              └────┬────────────┘
                   │
                   ▼
              ┌─────────────────────────────────────────────────────┐
              │  rrf(d) = w_lex/(k+lex_rank(d))                      │
              │        + w_sem/(k+sem_rank(d))                       │
              │        + w_rec/(k+rec_rank(d))                       │
              │  missing source → 0 contribution                     │
              └─────────────────────────────────────────────────────┘
```

#### Why not weighted-sum of scores

The natural-looking `α·BM25 + β·cosine` is scale-broken. BM25 is
unbounded positive (typically 0–20+); cosine sits in `[-1, 1]`. The
larger-scale source dominates regardless of weights, no matter what `α`
and `β` you pick. Min-max normalization fixes the scales but is sensitive
to outliers and varies per query.

#### Why ranks, not scores

Ranks are unitless. Combining ranks is composable: a new source slots in
as one more term in the sum without reweighting anyone else. Adding the
recency source (v2.1) literally added one line to the RRF accumulator.

#### Constants

| Constant | Value | Rationale |
|---|---|---|
| `K_RRF` | `60.0` | Standard value from the original RRF paper (Cormack/Clarke/Büttcher SIGIR 2009). Larger `k` flattens the top-of-list weighting. |
| `W_LEXICAL` | `1.0` | Equal-weight with semantic — the two are co-equal content signals. |
| `W_SEMANTIC` | `1.0` | See above. |
| `W_RECENCY` | `0.5` | Half-weight — freshness is a tiebreaker, not a primary criterion. |
| `CANDIDATE_MULT` | `4` | The FTS stage pulls `q.limit * 4` candidates so the reranker has headroom. |

Max achievable score: `(1 + 1 + 0.5) / (60 + 1) ≈ 0.041`. The bound is
checked in the hybrid test suite.

#### Recency wiring

RFC3339 ISO strings sort chronologically as lexicographic strings (this
is the standard's point). Candidates without a `ts` are absent from
the recency list — a contribution of zero rather than a synthesized
worst-rank. This matters: an unsorted "no ts" message shouldn't be
penalized by a content-orthogonal signal it never had.

Tested in `hybrid_recency_tiebreaks_toward_newer`: two messages with
identical content but different `ts` — the newer ranks first, by a
margin that's exactly `W_RECENCY/(K+1) - W_RECENCY/(K+2)` ≈ 0.000132.
Without recency wired (`W_RECENCY = 0`), the alphabetical `target_id`
tiebreak would put the older message first. The test discriminates the
wire-up by setting `target_id` to alphabetically disagree with `ts`.

### 7.6 Embedding provider trait

`EmbeddingProvider` (`engraph-core::embedding`):

```rust
pub trait EmbeddingProvider: Send + Sync {
    fn embed(&self, text: &str) -> Result<Vec<f32>>;
    fn model_id(&self) -> &str;
    fn dim(&self) -> usize;
}
```

Three methods. `embed` produces the vector. `model_id` is stored in the
`embeddings` table alongside each row; queries filter by it so a model
upgrade can detect stale rows ("vectors under `bge-small-en-v1.5`" vs
"vectors under `next-model-v2`"). `dim` exists for schema validation
hooks.

Default implementation (`fastembed_provider::FastEmbedProvider`,
`engraph-core::embedding`) wraps `fastembed-rs` with the
`bge-small-en-v1.5` model (~130MB on disk, 384 dims). The `Mutex` around
the underlying `TextEmbedding` matches fastembed's `&mut self`
requirement on `embed`; for our workload (compress-existing sweep +
ad-hoc recall) the lock contention is negligible.

The model files live in `default_embed_cache_dir()`: `ENGRAPH_EMBED_CACHE`,
else the platform cache dir + `engraph/fastembed` (`~/.cache/engraph/fastembed`
on Linux). It is passed explicitly because fastembed's own default is the
relative `./.fastembed_cache`, which put a full model copy into whichever
project tree a command ran in. One cache serves every project: the model is
identical, and the per-project data (vectors) is in the `embeddings` table.

A cloud provider — call it `OpenAIEmbeddingProvider` — would slot in by
implementing the same trait. No call site changes needed.

---

## 8. SessionStart brief hook

`run_session_start_hook` (`hooks.rs`). Reads SessionStart JSON from stdin, runs
a catch-up ingest (below), produces a markdown brief, and emits it in the client
shape selected by `--client`: Claude uses `hookSpecificOutput.additionalContext`;
Codex uses `systemMessage`.

### 8.0 Catch-up ingest

Before building the brief, the hook calls `ingest_project_transcripts`
(`hooks.rs`). `SessionEnd`/Codex `Stop` ingest only fires on clean hook delivery,
so a killed or abruptly-closed session can be missed. SessionStart recovers it:
Claude sweeps the parent of the payload's `transcript_path`, else the
reconstructed `~/.claude/projects/<cwd-with-slashes-as-dashes>` layout, and
ingests every top-level `.jsonl`; Codex recursively sweeps
`$CODEX_HOME/sessions` (default `~/.codex/sessions`), skips `subagents`
directories, and only ingests rollouts whose `session_meta.payload.cwd`
canonicalizes to the current project. Both paths are incremental and idempotent
via `ingestion_log`, per-file errors are logged and skipped, and a
`session_ingest` telemetry event is recorded when anything was inserted.

### 8.0.1 Background index refresh

After the brief's sections are gathered, the hook checks
`engraph_codegraph::indexed_commits(project)`. If the project has at least one
`index_state` row — i.e. someone ran `engraph index` on it before — it spawns
`engraph index --if-changed --auto <cwd>` (`spawn_detached_index`, `hooks.rs`)
from any checkout, base or worktree, and does not wait: stdin is null,
stdout/stderr append to `auto-index.log` in the data directory beside the
database — the hook writes a dated header line (`=== <UTC> engraph index
--if-changed --auto <cwd> …`) before handing the file over, since the child's
own lines carry no timestamp — and the child gets its own process group (Unix)
/ a detached process with its own group (Windows), so the client sees no
inherited pipe and a signal aimed at the hook doesn't take the refresh down.
`ENGRAPH_AUTO_INDEX=0` (or `false`/`no`/`off`) disables it.

The "indexed before" gate is deliberate: a cold index can run for minutes and
download toolchains, which is a commitment the user makes once with an explicit
`engraph index`; from then on, every session start pays only for what changed.

In a checkout that is not the base checkout, the child brings that worktree's
**overlay** up to date instead of touching the base (§8.0.1a), and only when
the overlay no longer describes the checkout (`divergence::overlay_stale`):
the base graph was indexed again (the digest of `index_state`'s
`(subtree, commit)` rows moved), the tracked working tree changed (the tree
hash of the `git stash create`/HEAD pair differs — the tree, because a stash
commit's id embeds its timestamp), or an untracked file was written after the
overlay (`overlay_state.indexed_at`, same mtime rule as the base refresh). A
current overlay prints `overlay up to date` and indexes nothing, so a session
start in an unchanged worktree costs a few git commands. An untracked file
*removed* after the overlay is not seen — the same blind spot the base
refresh's untracked check has — and heals with the next change. What each
overlay was computed from is recorded in `overlay_state` (§12.1 v21) after
every overlay run, captured *before* the indexer starts, so an edit made
while it runs leaves the overlay stale rather than falsely covered. In a
bare-repo layout no checkout is the main worktree; the first full index run
(or `--full`) makes its checkout the base, and the others get overlays like
any worktree.

`--if-changed` itself (`Cmd::Index`, `main.rs`) resolves the project key with
`index_scope`, lists the subtrees `divergence::changed_subtrees` reports — one
`git diff --quiet <commit> -- <subtree>` per `index_state` row, at the current
checkout's toplevel; an unresolvable commit counts as changed, and so does an
untracked file under the subtree with an mtime later than the row's
`indexed_at` (the diff is blind to untracked files; the check runs only when
the diff is clean). Only an untracked file the subtree's indexers can read
counts: `engraph_codegraph::source_extensions` takes the drivers a refresh
would run there — the recorded `--lang` pin, else every driver whose
`detect` matches the subtree directory, the precedence `index_repo_in`
uses — and joins their `Driver::extensions` lists (each the full set the
indexer reads in any configuration, so a new `.js` in a TypeScript project
counts even when `allowJs` is off). A note or a log does not start a
refresh. A subtree that no list describes (a Bazel workspace, no matching
driver) counts every untracked file — drops subtrees
nested under another changed one (`outermost_subtrees`), and re-indexes each
at `<toplevel>/<subtree>` with `index_single`, which re-records that subtree's
commit. It repeats how the subtree was indexed (`index_state.source`, `lang`,
`bazel_symbols`, §12.1 v11, `go_tags`, v15, and `go_tests`, v16): a `--lang`
pin, the symbol-level Bazel pass, the Go build tags, and `--go-tests` are used
again (an explicit `--bazel-symbols` / `--no-bazel-symbols`, `--go-tags`, or
`--go-tests` on the refresh wins), and a subtree indexed from prebuilt SCIP (`--scip`,
`--scip-manifest`) is skipped with a note, since only its producer can rebuild
it. So is a changed subtree that covers such a prebuilt sub-project: re-indexing
the parent would rebuild the sub-project with local indexers and record over
its row. In a linked worktree it prints `skipped: …` and records nothing. A repo
with no rows prints a hint and exits 0. It composes with `--dry-run` (lists the
subtrees it would re-index and with which flags) and `--gc`/`--no-gc`, and
conflicts with everything that pins a source (`--scip`, `--scip-manifest`,
`--lang`, `--project`, `--workspace`, `--recursive`).

Telemetry follows the `--workspace` precedent — one `index` row per run, not
one per subtree — with `input_tokens` = the SCIP bytes the run produced and
`filter_id` = `auto` when the hook started it (it passes `--auto`, which
requires `--if-changed`) or `if_changed` by hand. The row is written whatever
the outcome — nothing to do, lock held, every subtree failed — and before the
run's own error exit, so the hook's firing rate and cost are always visible.
A dry run records nothing. Plain `engraph index <repo>` keeps its one row per
run keyed by driver name.

### 8.0.1a Where an index run writes: base or overlay

`main::index_route` decides, per run, whether rows go to the base graph every
worktree reads or to this checkout's overlay:

- `--full` → **base**, and the checkout becomes the base checkout
  (`record_base`). Moving the base to another checkout prints a warning, since
  every other worktree will then compute its overlay against this branch.
- The project's **first** index run → base. An overlay is a difference from a
  base, so something has to write one; this is also how a bare-repo layout,
  where no checkout is the main worktree, gets a base at all.
- Otherwise: the base checkout (`index::base_checkout`) → base; **any other
  worktree → its overlay**, for a plain `engraph index` and for
  `--if-changed` alike. A session in one worktree can no longer replace the
  graph the others read, which is what the old `in_linked_worktree` gate was
  protecting against by refusing to run.
- A `--scip-manifest` load always writes the base: a manifest describes the
  whole project, not a difference from it.

Files under a subtree indexed from **prebuilt SCIP** are kept out of overlays
(`divergence::driver_indexed_only`). Their base rows come from whatever
produced that file, and engraph's own drivers need not reproduce those ids, so
overlay rows for them would not join the base rows — the same reason
`--if-changed` refuses to refresh such a subtree.

### 8.0.1b Overlay index runs (`engraph index --overlay`)

An overlay run indexes what a checkout changed, not the repo. It asks
`divergence::overlay_files` which files differ from the base commit (§8.0.1),
runs the indexers over the units holding them, and loads **only those
documents** into `overlay_*` under the checkout's path
(`index::index_overlay` → `scip_loader::load_overlay`). Every unchanged file
keeps its base rows, which the worktree's view reads. A checkout that matches
the base clears its overlay (`clear_overlay`); deletions alone still write the
`overlay_files` listing, since that is what hides the base rows.

**One loader, two destinations.** `scip_loader::RowSink` is `Base` or
`Overlay { worktree }`, and `load_document` — definition anchors with their
specificity tiebreaks, CALLS/REFERENCES resolution, `enclosing_range`
locations — stays a single implementation that both use, so the two can't
drift. The overlay sink differs in one rule: it writes a stub row only for a
symbol the base does not have, so an overlay never copies the external symbols
an unchanged dependency names. Overlay edges to base symbols are the normal
case (34 of 47 in the Go fixture), which is why `overlay_relations` has no
foreign key (§12.1 v20).

**Narrowing.** `Driver::narrow` returns the runs covering the changed files:
one per crate (rust-analyzer), package (scip-typescript), or Maven/Gradle
module (scip-java); scip-go instead runs once in the module root with a
`./<dir>/...` pattern per changed directory, since a package below it has no
`go.mod`; scip-python does not narrow. Narrowing is id-safe — a narrowed run
emits a subset of the full run's ids, verified per indexer (plan 10,
"Findings") — which is what lets overlay rows join base rows. Above
`index::MAX_NARROW_RUNS` (3) units the run falls back to one pass over the
checkout: each narrowed run restarts the indexer, and the resulting rows are
identical either way, so the threshold trades time only. A run started below
the repo writes paths relative to its own directory and is rebased to
repo-relative before loading.

### 8.0.1c The view of a checkout

Every lookup reads the **view** of the checkout it runs in: the base graph
with that checkout's overlay over it. `view::install_worktree_view` installs
it as two temp views **named `entities` and `relations`**, which shadow the
base tables for that connection — SQLite resolves an unqualified name in the
temp schema first — so the neighborhood queries, `MATCH_WHERE_SQL`, the grep
redirect and the post-read listing all read the view **without a single query
changing**. The base tables stay reachable as `main.entities` /
`main.relations`, which is what the view definitions and every writer use, and
a write through a view is refused by SQLite, which keeps a loader off a
connection that has one installed. Temp views die with the connection, and a
lookup is one process, so nothing leaks between runs.

A row of the view is every overlay row of this worktree, plus every base row
the worktree has not replaced: not a symbol the overlay defines, and not in a
file the overlay covers — which is how a changed file's old symbols and a
deleted file's rows disappear. A base edge goes when the file of its *source*
is one the overlay covers; an edge to a symbol the view no longer has drops
out by itself, since the neighborhood queries join the other end against
`entities`. Rows of other projects are never hidden, so a monorepo sibling and
a cross-repo reference read as before.

The three read paths install it: `engraph subgraph` (`main.rs`), the grep
redirect (`redirect.rs`, from the pre-grep/pre-bash hooks) and the
PostToolUse(Read) listing (`hooks.rs`, keyed on the directory of the file that
was read). Installing is best-effort: on failure the lookup reads the base
graph, as before plan 10.

### 8.0.2 One index run per project

Every index run — explicit, `--if-changed`, manifest, or each project of a
`--workspace` run — first takes an OS file lock (`File::try_lock` /
`File::lock`) on `<data dir>/locks/index-<sha256(project)[..16]>.lock`
(`engraph-codegraph::lock`; the data dir is the database's, so
`ENGRAPH_DB_PATH` moves the locks with it). The holder writes `project=`,
`pid=`, `started=` lines into it for a run that finds it held. A workspace
run takes the lock of every project it covers before indexing anything, in
sorted key order, and holds them until it is done: another run can't slip in
between two sub-projects of a monorepo, and two workspace runs that share
projects can't each hold a lock the other is waiting for.

A run that finds the lock held: an explicit run (single repo, manifest,
workspace) logs the holder's start time and the lock path and waits for it,
since the user asked for that index; `--if-changed` prints `skipped: …` and
exits 0, since it is the best-effort background refresh. A dry run never takes
the lock.

The OS releases the lock when the holding process ends, however it ends —
finished, failed, killed, crashed — so a dead run never blocks the next one
and no stale-file timeout is needed. The file itself is never deleted:
deleting it while another run waits on it would let a third run create and
lock a new file at the same path while the waiter goes on to lock the old,
unlinked one, and both would think they hold the lock. On Windows the lock
also blocks reads, so a waiting run can't show the holder's start time.

### 8.1 What goes in

For the resolved `cwd`:

- `## do-not-repeat` — top 5 rules from `do_not_repeat WHERE project = ?`.
- `## open bugs` — top 5 unresolved rows from `bugs`.
- `## last session` — from the most recently rebuilt `session_digest` (§6.5)
  of another session, under either the canonical key or the raw `cwd`: its
  timestamp, then the first line (≤160 chars) of the final prompt and reply.
  It sits before decisions because those alone overflow the cap. The full
  digest is printed on demand by `engraph resume`.
- `## decisions` — top 5 `context_items` rows for the project whose `kind` is
  `decision`/`architecture`/`convention`/`performance`.

These three tables are written by the capture commands `engraph remember`,
`engraph bug` (+ `--resolve`), and `engraph save`, which Claude calls during a
session (wired via `~/.claude/engraph.md`).

For the resolved `session_id`:

- `## budget` — if usage > 0 or limits diverge from defaults.

Empty briefs are emitted as the empty string. A truly fresh project
costs zero injected tokens. The cap is `MAX_BRIEF_BYTES = 2048`;
overflow is truncated with a `…[truncated]` marker preserving UTF-8
boundaries (`truncate_to_bytes`, `hooks.rs`).

### 8.2 Why this exact set

The brief is the per-session opening cost. Every byte injected costs
context Claude could spend on the actual task, so the bar is high:
each section must surface information Claude would otherwise have to
hunt for. Do-not-repeat rules are obvious wins (the user explicitly
told us to avoid these); open bugs come second (the user expects
continuity across sessions). Decisions/notes round out the set: the
producer (`engraph save`) and the `## decisions` reader now ship
together, so the section is live. (It was briefly removed during the
v2.1 polish when no writer existed; the writer commands closed that gap.)

---

## 9. Budget enforcement (F11)

`engraph-core::budget`. Per-session token budget with escalation
levels.

### 9.1 Schema

```
session_budget(session_id PK, soft_limit, hard_limit, used_tokens, escalation_level, updated_at)
```

`get_or_init` creates a row with defaults
(`DEFAULT_SOFT_LIMIT = 100_000`, `DEFAULT_HARD_LIMIT = 150_000`) on first
read. `add_used` increments `used_tokens` and recomputes the escalation
level atomically inside the UPDATE statement.

### 9.2 Escalation levels

```
used ≥ hard            → level 3
used ≥ soft            → level 2
used ≥ soft / 2        → level 1
otherwise              → level 0
```

The intent: filters and retrieval can read the level and apply stricter
caps when the budget is tight (e.g., shorter `tree` depth, fewer recall
candidates). The level is *advisory* — nothing in the runtime hard-stops
on it today. Adaptive compression based on the level is a deferred
roadmap item.

### 9.3 Atomicity

The level computation lives inside the SQL `UPDATE` so concurrent
`add_used` calls don't race. Tested by
`add_used_is_atomic_under_threads` which fires 16 threads × 25
increments and verifies the final sum is exactly 400.

### 9.4 When charges happen

`Cmd::Run` (`engraph-cli`) calls `budget::add_used` with
the post-filter `output_tokens` if `CLAUDE_SESSION_ID` is set in the
environment. The post-filter count is what actually lands in Claude's
context; the pre-filter input is recorded for telemetry but never gets
sent. No session id means the budget path is skipped — the CLI still
works for standalone invocations.

---

## 10. Telemetry

`events` table (one row per significant operation), `engraph gain`
report.

### 10.1 Event shape

```
events(seq INT PK, id UUIDv7, session_id, kind, feature, filter_id,
       input_tokens, output_tokens, latency_ms, ts, path_hash, read_range)
kind ∈ {compress, retrieve, hook, wrapped_cmd, index}
```

UUIDv7 IDs are time-ordered for natural chronological indexing without
needing a separate `created_at` column.

`record_event` (`engraph-core::telemetry`) is the insert point for all
events but `read`; `record_read` writes `read` events with their
`path_hash` and `read_range` (§5.6), which are NULL in all other rows. Both
go through one private `insert_event`. Every feature that compresses, retrieves, hooks, or runs a
wrapped command writes a row.

### 10.2 Savings semantics

`saved_tokens = input - output` is meaningful where `input` is the
pre-compression / avoided-read baseline and `output` is what was produced:
`compress` and `wrapped_cmd` (compression), plus the `subgraph` feature — the
codegraph neighborhood stands in for reading the symbol's definition file, so
`input` is that file's token count (`subgraph::avoided_read_tokens`, a
conservative floor; `0` when the file can't be read) and `output` is the
subgraph body, clamped at `0`. Other `retrieve` rows (`recall`) and the
`hook` / `index` rows have no savings semantic (input is zero or not
comparable), so `GainRow::saved_tokens = None`, rendered as `-` in the table.

This is the contract `engraph gain` is built around. The `TOTAL_SAVED`
row at the bottom sums only the rows that contributed a numeric
`saved_tokens`.

### 10.3 File reads (`--reads`)

`engraph gain --reads` (also in `--all`, `--json` as `reads`, CSV as three
`reads` rows with the tokens in `input_tk`) reports the `read` events of
§5.6: the count and tokens of all reads, of the repeats, and of the new
ranges. A repeat is a read of a range of a file (`path_hash`, `read_range`)
that the same session read before. A new range is a read of a file that
the session read before, at a range that it did not read before, such as
the next page of a long file. `telemetry::gain_reads` numbers the reads of
each session and file, and of each session, file, and range, with
`ROW_NUMBER()`. A read of the same range after the file changed counts as
a repeat if the line count did not change. A read without a session id is
neither. The query filters on `path_hash IS NOT NULL` alone (only `read`
events have one), so SQLite scans the partial index `idx_events_reads`.
The text table gives each row's tokens as a share of all read tokens.
Reads are not in `SAVINGS_WHERE`, so the savings totals do not change.

### 10.4 Index runs (`--index`)

`engraph gain --index` (also in `--all`, `--json` as `index`) gives one
row for each `filter_id` of the `index` events (§14.5): `auto` (the
SessionStart refresh), `if_changed` (`--if-changed` by hand), `workspace`,
or the driver name. Each row has the runs that produced SCIP
(`input_tokens > 0`), their total and mean `latency_ms`, the SCIP bytes
(the sum of `input_tokens`), and the no-op runs, from
`telemetry::gain_index`. `auto` and `if_changed` record a run with 0 bytes
when they find nothing to do, are skipped, or fail. These no-op runs show
how often the refresh fires, and are kept out of the runs and the time, so
that the mean time is not a mean of change checks. The CSV rows
(`index,<filter_id>,…`) give the runs and the SCIP bytes in `input_tk`, but
not the time or the no-op runs: the CSV has no column for them. Index runs are not in `SAVINGS_WHERE`, so the savings totals
do not change.

---

## 11. Cross-platform

### 11.1 Unix-only code paths

Exactly two production code paths (a third `#[cfg(unix)]` gates a
symlink-handling test in `bazel_symbols.rs`).

- **File inode** (`engraph-ingest`): used in the rotation
  fingerprint. On non-Unix the function returns `None`, and the rotation
  detection relies entirely on `(size, mtime)` — slightly weaker but
  functional.
- **Signal handling** (`engraph-cli`): `tokio::signal::unix`
  installs no-op handlers for SIGINT/SIGTERM during `engraph run` so
  the parent doesn't die before draining the child's output. The block
  is `#[cfg(unix)]`; on Windows the terminal Ctrl-C still reaches the
  child via its own console handling.

Everything else — SQLite, FTS5, tokio process spawning, `bundled`
rusqlite, regex — is portable.

### 11.2 Tokio runtime in the CLI

`Cmd::Run` is the only async surface. The CLI builds a single-threaded
tokio runtime *inside* the synchronous main loop (`run_wrapped_command`,
`engraph-cli`). This keeps the rest of the CLI sync and
avoids paying tokio's startup cost for subcommands that don't need it
(`gain`, `recall`, `compress`, `ingest`, `budget`, …).

Tokio's job inside that runtime:

- `tokio::process::Command` spawns the child with inherited stdin (so
  pagers, interactive commands work).
- `child.wait_with_output()` drains stdout and stderr concurrently, so
  neither can deadlock by filling its 64KB pipe buffer while we wait on
  the other.
- The `tokio::signal::unix` handlers keep the parent alive while the
  child processes terminal signals on its own.

Tested by `wrapped_run_inherits_stdin` (positive: round-trips a phrase
through `engraph run cat`) and
`wrapped_run_drains_large_concurrent_output_without_deadlock` (negative:
200KB on each of stdout/stderr from a shell command, well past the pipe
buffer).

---

## 12. Schema migrations & drift detection

`engraph-core::schema`.

`MIGRATIONS: &[&str]` — each entry is one SQL batch. On open,
`run_migrations` applies any whose index ≥ current version, inside a
transaction, and records `INSERT INTO migrations (version)`.

`check_drift(expected)` runs after migrations. If the on-disk schema
version is *higher* than the binary's `SCHEMA_VERSION`, it returns
`Error::SchemaDrift` — running an older binary against a newer DB
risks corrupting tables the binary doesn't know about, so we refuse.
A lower version after a migration run is impossible by construction
but logs a warning if it ever happens.

### 12.1 Migration history

| v | What |
|---|---|
| 1 | Foundation: `sessions`, `messages`, `events`, `session_budget`. |
| 2 | Retrieval + ingest: `scopes`/`scope_members`/`context_items`/`bugs`/`do_not_repeat`/`ingestion_log`/`entities`/`relations`, plus FTS5 virtual tables + their INSERT/DELETE/UPDATE triggers. |
| 3 | `embeddings` table (always present; feature-gated only at query time). |
| 4 | `ingestion_log` rotation fingerprint columns (`last_inode`, `last_size`). |
| 5 | Drop `messages_au` / `context_items_au` triggers so `compress-existing` doesn't overwrite the FTS index (§6.4). |
| 6 | Codegraph: add `file_path`, `line_range`, `signature` columns to `entities` plus `idx_entities_file_path`. `relations.kind` is validated in Rust (`RelationKind` enum) rather than via DB CHECK; SQLite can't `ALTER ADD CHECK` and rebuilding the FK-referenced table risked dropping rows. |
| 7 | Widen the `events.kind` CHECK constraint to admit `'index'` (codegraph-build telemetry). |
| 8 | Add `context_items.project` column + `idx_context_items_project` so saved decisions scope to a project and surface in the SessionStart brief. |
| 9 | `index_state` table: the commit each codegraph project was last indexed at (`engraph index` records `git stash create`, a commit of the working tree it indexed, else HEAD; it clears the row outside git), so lookups can detect files a worktree's branch has changed since (§5.5). |
| 10 | `index_state` keyed by `(project, subtree)`: a monorepo sub-project index (§14) records its own commit; a run replaces the commits of subtrees nested under it. Table rebuilt (SQLite can't change a primary key); v9 rows become subtree `''`. Known gap: the commit is per subtree, not per indexer, so after a Rust-only root run a sub-project's TypeScript symbols (indexed by an earlier sub-project run) are checked against the root's newer commit, and a TypeScript change between the two runs goes unflagged. |
| 11 | `index_state` records how each subtree was indexed: `source` (`drivers` run by engraph, or prebuilt `scip` / `manifest`), the `--lang` pin, and `bazel_symbols`, so `index --if-changed` repeats the same run (§8.0.1). Older rows default to a plain driver run. |
| 12 | `entities.qualified_name` + `idx_entities_qualified_name`: the SCIP descriptors after the namespace joined with `.` (`Config.full_path_base`, `Config`), so `subgraph` and the grep redirect can match a qualified lookup (§5.5, §14.4). NULL until the project is indexed again; Bazel targets never have one. Names change in the same load, so v12 also clears the commit of every driver run (`source = 'drivers'`): git can't resolve `''`, which counts as changed, so the next SessionStart refresh re-indexes the project. Until then `subgraph` notes that the graph is behind the checkout (§5.5). Prebuilt SCIP subtrees keep their commit, since the refresh skips them. |

| 13 | SCIP local symbols per project and document (§14.3). `entities.scheme`: the SCIP scheme of the indexer that wrote a symbol (the first word of a global id; for a local, the scheme of its document; NULL for Bazel targets), filled for existing global symbols. The old `local <n>` rows, one row for the locals of all documents and projects, are deleted with their edges. Like v12, v13 clears the commit of every driver run, so the next refresh writes the local edges again. |
| 14 | `relations.line`: the line of the occurrence (call or reference) an edge comes from, NULL for relationship edges, Bazel dependencies, and sources defined in more than one document (a Go package) (§14.4). Clears the commit of every driver run, as v12 does, so the next refresh writes the lines. |
| 15 | `index_state.go_tags`: the `--go-tags` of the run, so `index --if-changed` gives scip-go the same build tags (§8.0.1). NULL for older rows, which had none; no commit is cleared. |
| 16 | `index_state.go_tests`: whether the run had `--go-tests`, so `index --if-changed` lets the Bazel Go pass index `_test.go` files again (§8.0.1). Older rows default to 0; no commit is cleared. |
| 17 | `events.path_hash` + `events.read_range` + partial index `idx_events_reads (session_id, path_hash, read_range)`: the SHA-256 of the file path of a `read` event and the part of the file it returned (§5.6), so a report can find reads of a file, or of a range of it, that the session read before. NULL for all other events. |
| 18 | `index_state.normalization`: the version of the symbol-id normalization rules (`scip_loader::NORMALIZATION_VERSION`) the run's ids were written with. `engraph index` lists the projects whose rows carry another version (NULL, from before the rules, counts as 0) and recommends a full `engraph index <repo>` of each: their ids and newly indexed ids do not connect until then (plan 05, part 2, steps 11 to 13). |
| 19 | `project_base (project, base_worktree, base_commit, indexed_at)`: the checkout whose index run wrote the project's base rows — the base checkout — and the commit it read (plan 10, part 2, step 4). Every other worktree of the repo diffs its files against that commit and stores only the difference, so indexing a worktree never re-indexes the repo and engraph keeps no checkout of its own. One row per project, written by a full index run; no row means the main worktree is the base checkout (`index::base_checkout` falls back to the project key when that key is a working tree root), which is how a repo indexed before plan 10 carries on. A bare repo's key is no checkout, so one of its worktrees must claim the base with a full run. |
| 20 | `overlay_files`, `overlay_entities`, `overlay_relations`: the overlay of each checkout (plan 10, part 3) — the rows for the files whose content differs from the base commit, keyed by `worktree` (the checkout path, as `git worktree list` names it). `overlay_files` lists the files the overlay covers, deleted ones included: a base row whose file is listed is hidden from that worktree, so a deleted file has a row there and none in `overlay_entities`. The row tables key on `(worktree, id)` because one symbol id exists in the base and in every worktree that changed it, which `entities.id TEXT PRIMARY KEY` cannot hold. `overlay_relations` deliberately has no foreign key to `entities` (the base `relations` does, and `foreign_keys` is ON): an overlay edge can end at a symbol only that worktree has. Columns match what the lookups read; `valid_from` and `source_message_id`, which the codegraph never writes, are left out. |
| 21 | `overlay_state (worktree, project, checkout_tree, base_digest, indexed_at)`: what each overlay was computed from (plan 10, part 3, step 11) — the tree hash of the checkout's `git stash create`/HEAD commit (the tree, since a stash commit's id embeds its timestamp) and a digest of the `index_state` rows the overlay diffed against. `divergence::overlay_stale` compares both with the state now (§8.0.1); one row per worktree, replaced on each overlay run, removed with the overlay's rows. |
| 22 | One active scope per `(kind, name)`: two hooks that ran at the same time could both insert a project scope, which showed scoped recall hits more than one time. Merges the duplicates onto the oldest id, repoints `scope_members` and child scopes, and adds the partial unique index `idx_scopes_kind_name_active` (archived scopes may share a name with an active one). |

(`SCHEMA_VERSION = 22`; the `MIGRATIONS` array has 22 entries.)

---

## 13. Test coverage map

Coverage is organized per-crate. Each crate's unit tests live alongside
the modules they exercise; cross-cutting behavior lives under
`<crate>/tests/`.

| Crate | What its tests pin down |
|---|---|
| `engraph-core` | UP-only schema migrations are idempotent and refuse a binary older than the on-disk schema; the connection-acquire pragmas apply correctly; the budget gate's escalation thresholds and atomicity under concurrent writers; cosine math and length-mismatch handling for the embedding trait. |
| `engraph-compress` | The compress pipeline is idempotent (a second pass is a no-op), stamps the sentinel header, and reduces ratio below 1 on realistic input. The ranker is deterministic. Per-filter tests pin token-reduction ratios for every command in the dispatcher and check picker↔FilterOutput id agreement. A separate golden-fixture pass guards byte-exact output drift for high-signal filters (git log, cargo check, cargo-nextest). The read-bucket tests cover per-language comment stripping, no head/tail re-windowing, and the empty-filter fallback. |
| `engraph-retrieve` | FTS query sanitization, scope filtering applied in WHERE not in Rust. Behind the `embeddings` feature: RRF re-ranking actually changes order vs FTS-only, recency tiebreaks toward newer items, missing embeddings produce zero contribution rather than worst-rank, and embedding upserts are idempotent. |
| `engraph-ingest` | M2-style partial-trailing-line handling on every JSONL chunk; rotation/truncation detection that replays the new file from offset zero; sidechain events are dropped; the per-file transaction commits or rolls back atomically; the compress-existing sweep keeps FTS pointed at the original hash so recall doesn't lose pre-compression matches; an ingest → recall round-trip (`tests/ingest_retrieve_roundtrip.rs`) covers scoped queries and entity search. |
| `engraph-codegraph` | The SCIP loader's two-pass classifier emits CALLS edges, is idempotent under re-load, and scopes its DELETE to the current project (cross-repo loads don't trample each other). Names come from the id's last SCIP descriptor (`Config`, not `Config#`), a re-load replaces a stored name (also one a reference's placeholder guessed before the definition loaded, and one an older engraph left on a placeholder a relation protects from the prune — `a_reference_corrects_the_name_of_an_older_placeholder`, which must not rename a defined symbol or take its project), and `qualified_name` is written for symbols and placeholders. The `local 0` of two documents, or of two projects with one file path, are two entities with their own edges; a re-index removes the locals of a deleted file but keeps those of another indexer; `scheme` is written for globals and locals. Without a kind (scip-python), a method anchors a `CALLS` edge by its descriptor suffix, and a parameter is neither an anchor nor a target (`kindless_method_anchors_a_call_by_its_descriptor_suffix`). The subgraph renderer and the post-read list leave out locals that no relation goes from; the renderer covers the four-section markdown shape, disambiguation on ambiguous names (qualified names, ordered: caller's project, non-test files, types before members), lookups by `Config::x` / `Config#x` / `Config.x`, byte-cap truncation, and the cross-repo `repo:<name>` annotation. Driver detection is unit-pinned per build system. Driver end-to-end tests under `tests/drivers_live.rs` soft-skip when the indexer or build tool is absent. Bazel coverage splits into target-level (JSON-proto parsing, location parser, idempotent re-index, target/dep round-trip) and symbol-level (SCIP byte-stream merge that preserves `documents` + `external_symbols`, lang-status display, and a triple-gated live Java integration test). |
| `engraph-cli` | The Claude Code hooks are integration-tested against the binary. Pre-bash covers every parser shape (sudo, env prefix, absolute path, `git -C`, heredoc, unquoted shell metachars). Pre-grep exercises the subgraph-redirect gate (1–8 match, regex shape, short patterns, ambiguous resolution, qualified path shapes matched by `qualified_name` first), and `index_divergence.rs` covers the indexed commit plus the branch-divergence passthrough and subgraph note. Post-read pins the `additionalContext` shape, the no-signature passthrough, and the unindexed-file no-op. Session-start tests the brief content + byte cap. `engraph run` is tested for budget charging, stdin inheritance, and concurrent pipe drain without deadlock under large output. |

Live-binary tests in `engraph-codegraph/tests/drivers_live.rs`,
`bazel_live.rs`, and `bazel_symbols_live.rs` soft-skip when the external
toolchain is missing, so `cargo test --workspace` stays green on a clean
machine. The symbol-level Java test is additionally gated on
`ENGRAPH_LIVE_BAZEL_SYMBOLS=1` because a cold-cache Bazel + scip-java run
costs 2–5 minutes and is not part of every `cargo test`.

---

## 14. Codegraph

`engraph index <repo>` runs an external SCIP indexer for the detected
language, decodes the resulting `index.scip` protobuf, and writes
symbols and references into the existing `entities`/`relations`
tables. `engraph subgraph <symbol>` then returns a 2-hop markdown
neighborhood that typically compresses 100× against the file-Read +
grep loop Claude would otherwise run.

**Project key and partial refreshes.** Entities are stored under the
repo's main-worktree path (`index_scope`, `divergence.rs`), so every
linked worktree updates one shared index, with file paths relative to
the repo root. `engraph index services/svc-a` in a monorepo indexes
into that same project with `services/svc-a` as its *subtree*
(`IndexScope`): the indexer's paths are rebased under it, and the load
replaces only what the run could have produced. Documents outside the
subtree are dropped (`rebase_subtree_documents`, `bazel_symbols.rs`): a
path that is no file under the subtree directory but is one at the repo
root belongs to another subtree. scip-java in a Gradle sub-project lists
the sibling modules it compiled, relative to the Gradle root, and its
`project_root` names the sub-project, so only the files on disk tell the
two apart. The pre-load orphan GC,
the relations delete, and the stale-symbol prune (`IN_SCOPE`,
`scip_loader.rs`) are limited to
- symbols from the SCIP schemes in this load (the first word of a
  symbol id names its indexer: `rust-analyzer cargo svc-a 0.1.0 …`), so
  a Rust-only run keeps TypeScript symbols another run indexed, whichever
  level each language's manifest lives at; and
- files under the subtree (whole project for a root run).

Scheme-less legacy/placeholder rows stay in scope. The relations delete
also covers every source symbol the load defines, wherever it's filed,
so a root `[workspace]` index and a member index of the same code
converge instead of duplicating edges. `--workspace` children inside one
repo index the same way. So indexing sub-projects one at a time is how
to index part of a monorepo. Tradeoffs: an empty or failed index prunes
nothing, but a language removed from the repo keeps its symbols until
it is deleted by hand. The Bazel path ignores the subtree and refreshes
the whole project. `--project` overrides the key (whole-project scope).

### 14.0 SCIP: what it is, and why not tree-sitter

**Origin.** SCIP ("SCIP Code Intelligence Protocol", pronounced "skip")
is a language-agnostic format for code-navigation data: go to
definition, find references, find implementations. Sourcegraph designed
it in 2022 as the successor to LSIF, the JSON graph format from the LSP
ecosystem; the motivation is in Sourcegraph's announcement post and the
design doc linked from the `scip` crate's README. The schema is a single
Protobuf file. The spec, the Rust bindings engraph uses (`scip` crate,
Apache-2.0), and some indexers now live under the `scip-code` GitHub
organization (`repository = "https://github.com/scip-code/scip"` in the
crate's `Cargo.toml`). Others, such as scip-java and scip-typescript,
are still under `sourcegraph/`, and rust-analyzer emits SCIP itself.

**What an index contains.** A language's indexer runs that language's
own compiler front end or type checker over the whole project and writes
one `Index` message:

- `Document` per source file: its `relative_path`, a list of
  `Occurrence`s (a source range, the symbol at that range, and role bits
  such as `Definition`, `Import`, `ReadAccess`), and the
  `SymbolInformation` for symbols it defines (kind, signature
  documentation, and `relationships` such as "implements").
- `external_symbols`: `SymbolInformation` for symbols defined outside the
  indexed project.

Each symbol is a string that works like a URI:
`<scheme> ' ' <manager> ' ' <package-name> ' ' <version> ' ' <descriptor>+`,
for example `rust-analyzer cargo engraph-core 0.1.0 schema/run_migrations().`.
Symbols local to one file use `local <id>` instead. Because the package
and version are part of the name, the same symbol gets the same string in
every repo that references it. That is what makes cross-repo stitching
(§14.7) work with no extra matching. engraph stores the string as
`entities.id` and builds `relations` from the occurrences (§14.3).

**Why SCIP rather than tree-sitter.** tree-sitter is a fast, incremental,
error-tolerant parser. It produces a syntax tree for one file at a time,
with no type information. That is enough to list the definitions in a
file with exact line ranges, but not to say what a reference *means*:

| Question | tree-sitter | SCIP indexer |
|---|---|---|
| Definitions, line ranges, and signatures in a file | Yes, exact | Yes, exact |
| Which of several `parse` functions this call refers to | No: matched by name | Yes, resolved by the type checker |
| Method calls through a trait, interface, or receiver type | No | Yes |
| Calls into another file, crate, or repo | Guessed from imports and names | Yes, via the global symbol string |
| Implements / extends edges | Only where written in the syntax | Yes, from `relationships` |
| Needs a buildable project and installed toolchain | No | Yes |
| Speed | Milliseconds per file, incremental | Seconds to minutes; most indexers analyze the whole project each run |

The codegraph exists to replace the read-and-grep loop with answers that
are right, especially "who calls this" (`Called by`), which by-name
matching gets wrong for common names (the reason the grep redirect
skips ambiguous names, §5.5). So engraph takes on SCIP's costs: an
indexer per language (`scripts/install-scip-indexers.sh`), a project that
must resolve its dependencies, and index runs measured in seconds to
minutes, not milliseconds. tree-sitter remains a candidate for a fast
first pass over a few changed files, filling in definitions until a
SCIP run finishes; it would not replace SCIP's call edges.

### 14.1 Crate boundary

`crates/engraph-codegraph/` is its own workspace member. Eight modules:

| Module | Role |
|---|---|
| `driver.rs` | `trait Driver { name, detect, command }` + five impls (`RustAnalyzer`, `ScipPython`, `ScipGo`, `ScipTypescript`, `ScipJava`) + `registry()` |
| `relation_kind.rs` | `enum RelationKind { Defines, References, Calls, Implements, Extends, Imports }` — the in-Rust validator that replaces a DB-level CHECK on `relations.kind` |
| `scip_loader.rs` | SCIP protobuf bytes → entity/relation rows, two-pass (§14.3) |
| `index.rs` | `index_repo()` / `index_workspace()` orchestrator: run every matching driver, merge SCIP, load; workspace + recursive discovery (§14.2, §14.7) |
| `subgraph.rs` | `subgraph_for()` + `format_markdown()` (§14.4) |
| `bazel.rs` | target-level Bazel indexing via `bazel query` (§14.8) |
| `bazel_symbols.rs` | symbol-level Bazel indexing via per-language SCIP indexers (§14.9) |
| `gc.rs` | `collect_orphans`: pre-index pruning of orphan entities left by older DBs, target-level Bazel rows, or placeholders |

The crate depends on `scip = "0.7"` and `protobuf = "3.7"` (rust-protobuf;
scip ships pre-generated message code so no `protoc` is needed at build
time). The bump from scip 0.5 → 0.7 raised the workspace MSRV from 1.75
to 1.95; it is now 1.100, the toolchain CI builds and lints with. The 4.x line of `protobuf` on crates.io is prerelease-only
(`4.x.y-release` suffix; cargo's plain-version constraints exclude
prereleases by default) and the upstream API is a partial rewrite — we
stay on the 3.x stable line.

### 14.2 Driver registry

Each driver is a small adapter: file-probe `detect()` + argv-builder
`command()`. Engraph shells out to the language-specific indexer rather
than re-implementing type resolution per language — there is no single
crate that does cross-file `who-calls` across Rust/Python/Go/TS/Java.

| Driver | `detect()` trigger | `command()` |
|---|---|---|
| `RustAnalyzer` | `Cargo.toml` | `rust-analyzer scip <repo> --output <out>` (chdir into repo) |
| `ScipPython` | `pyproject.toml` or `setup.py` | `scip-python index --cwd <repo> --output <out> --project-name <name> --project-version 0.0.0`, where `<name>` is `[project].name` of `pyproject.toml`, else `[tool.poetry].name`, else the basename of the repo's main worktree (`python_project_name`; plan 05 rule R1 with plan 10 part 1 step 4, so the ids do not depend on the checkout directory or on which worktree indexed it); `NODE_OPTIONS` carries the Node heap ceiling (`set_node_heap`, §14.9) |
| `ScipGo` | `go.mod` or `go.work` | `scip-go --module-root <repo> --module-version 0.0.0 --output <out>` (chdir into repo); with a `go.work`, also one `./<dir>/...` package pattern per `use` directory, since scip-go's default `./...` covers only the root module; `GOWORK=off` when the nearest `go.work` above the repo does not list it (`outside_its_go_work`), since Go then builds nothing there; with `--go-tags <a,b>`, `GOFLAGS="$GOFLAGS -tags=a,b"` (`apply_go_tags`; scip-go has no tags flag, but its package loader reads `GOFLAGS`, and the last `-tags` wins) |
| `ScipTypescript` | `package.json` + `tsconfig.json` | `scip-typescript index --output <out>` (chdir into repo); in a pnpm or yarn workspace (`TsWorkspace`), also `--pnpm-workspaces` / `--yarn-workspaces <repo>`; `NODE_OPTIONS` carries the Node heap ceiling (`set_node_heap`, §14.9) |
| `ScipJava` | `pom.xml` / `build.gradle*` / `build.sbt` / `build.sc` | `scip-java index --output <out>` (chdir into repo) |

`<out>` is `index.scip` inside a per-repo scratch directory `index.rs`
picks — never the repo itself, so indexing leaves no artifact in the
working tree. The default base is `~/.local/share/engraph/scip/` (next to
the DB); `ENGRAPH_SCIP_OUTPUT_DIR` overrides the base. Either way a
`<sha256(canonical-repo-path)[..16]>` subdir is appended so concurrent
indexes of different repos don't clobber each other. The file is read back
into memory immediately after the indexer exits and never reused — it is
pure scratch, kept only as a re-index cache.

**One Go build configuration.** scip-go indexes the packages as Go would
build them on the machine that runs it: one `GOOS`, one `GOARCH`, one set of
build tags. A file that the build leaves out is not in the code graph, and
neither are its symbols or the calls into them: `//go:build` lines that the
configuration does not satisfy, `_<goos>.go` / `_<goarch>.go` suffixes of
other platforms, and (in the Bazel Go pass without `--go-tests`) `_test.go`
files. `engraph index --go-tags <a,b>` adds the files behind those tags, and
`GOOS` / `GOARCH` in the environment of the run select another platform,
but one run still covers one configuration. Indexing the same module under
two configurations is not merged: with the default GC, the later run's
prune removes the symbols that only the earlier configuration saw. The
same limit applies to every indexer (rust-analyzer, scip-typescript,
scip-java index one `cfg` / `tsconfig` / build), but Go repos meet it most,
because many services keep per-platform files. A missing symbol in a
`_windows.go` file on Linux is this limit, not a loader bug.

scip-java's `index` subcommand auto-detects `{Maven, Gradle, sbt, mill}`
when invoked standalone (the path covered by `drivers_live.rs`).
It does not detect Bazel. On a Bazel workspace the symbol-level pass
(§14.9) does not run scip-java itself: it delegates to the command named
by `ENGRAPH_BAZEL_SCIP_JAVA_CMD`, and a ready-made SemanticDB-aspect
driver ships as `docs/examples/scip-java-bazel-index.sh`.

`scripts/install-scip-indexers.sh` is the companion installer: idempotent,
per-toolchain prerequisite checks, surfaces WSL-specific failure modes
(Windows npm prefix on `/mnt/c` is invisible to Linux PATH, etc.).

**Multi-driver per repo.** When `index_repo` is invoked without `--scip`
or `--lang`, it runs **every** driver whose `detect()` matches the repo
root and merges their SCIP outputs via `bazel_symbols::merge_scip_bytes`
(repurposed from §14.9) before a single `scip_loader::load`. This
matters for polyrepos where the same root advertises multiple manifests:
`pyproject.toml` + `tsconfig.json` (Jupyter extensions, Streamlit-style
apps), `pyproject.toml` + `pom.xml` (Python services with Java workers),
`go.mod` + `package.json` + `tsconfig.json` (a Go binary that vendors a
small TS dashboard). Without multi-driver each repo only contributed the
first-matched language's symbols; subsequent driver-detected manifests
went silent. The merge is per-language SCIP byte concatenation — the
Index protobuf's `documents` and `external_symbols` are both `Vec<...>`
so `Vec::extend` is the whole merge — and one `scip_loader::load` writes
the combined entity/relation set under a single project key. Per-driver
failures are warnings (the indexer binary might be missing, or the
language's project structure might be malformed) and the load proceeds
with whatever did succeed; if **every** driver fails we bail. `--lang
<name>` still pins to one driver as before, and `--scip <path>` skips
driver dispatch entirely. `--scip-manifest <path>` ingests a set of
externally-produced SCIP files (TSV `<repo-relative-root>` + `<scip-file>`
lines): each is rebased to repo-root via `rebase_documents`, all are merged
via `merge_scip_bytes`, and the result loads once — for external orchestrators
that produce SCIP per language/module themselves.

### 14.3 SCIP loader — two-pass

SCIP's `SymbolRole` is a bit-flag enum: `Definition | Import |
WriteAccess | ReadAccess | Generated | Test | ForwardDefinition`. There
is no "Call" bit — `CALLS` vs `REFERENCES` must be disambiguated using
the *target* symbol's `SymbolInformation.kind`, which can live in any
document of the Index.

**Pass 1** walks every `Document.symbols[*]` (and `Index.external_symbols`)
and builds `HashMap<String, Kind>`. **Pass 2** walks
`Document.occurrences[*]` and decides:

- `Definition` role set → upsert an entity row with `file_path =
  Document.relative_path`, `line_range = "{start+1}:{end+1}"` (SCIP
  ranges are 0-based; engraph stores 1-based for editor compatibility),
  `signature` from `SymbolInformation.signature_documentation.text`.
  `name` is `SymbolInformation.display_name` when the indexer sets it;
  rust-analyzer and scip-python (and some TypeScript and Java symbols)
  don't, so it falls back to the id parsed with the `scip` crate's
  `parse_symbol`: the name of the last descriptor without its suffix
  character (`…/Config#` → `Config`, `…/Config#full_path_base().` →
  `full_path_base`, `…/assert_eq_printed!` → `assert_eq_printed`). Ids
  the grammar rejects get the old textual trim. The same parse yields
  `qualified_name`: the descriptors after the namespace, joined with `.`
  (`Config.full_path_base`; `load` for a free function). rust-analyzer's
  impl blocks are a type descriptor named `impl` plus type parameters
  (self type, then trait): members take the self type without its
  generics (`impl#[Batch]new().` → `Batch.new`,
  `impl#[UppercaseVisitor][Visitor]finish().` → `UppercaseVisitor.finish`),
  and the block itself is named `impl Batch` / `impl Visitor for
  UppercaseVisitor` with no qualified name, so it never answers a lookup
  of the type's name. Local symbols have no qualified name.
- `Import` role set → `IMPORTS` edge.
- Each edge from an occurrence records `line`, the 1-based start line of
  the occurrence (schema v14): the call or the reference, in the
  document of the anchor. `subgraph` shows these lines for **Called
  by**. Edges from `relationships` (`IMPLEMENTS`, `EXTENDS`) have none,
  and nor do edges from an anchor defined in more than one document (a
  Go package): its entity has one `file_path`, and a line from another
  file would point at the wrong code.
- Non-definition, target kind ∈ {Function, Method, Constructor,
  StaticMethod, AbstractMethod, Macro} → `CALLS`.
- Non-definition, target kind ∈ {Class, Struct, Interface, Trait, Enum,
  TypeAlias, Type, Protocol} → `REFERENCES`.
- Target kind not set (scip-python sets no kind at all; cross-crate targets often have no `SymbolInformation`) → the
  suffix of the id's last descriptor decides (see *Suffix-fallback kind
  detection*, §14.7): a method gives `CALLS`, a type `REFERENCES`.
- Any other target (Variable, Parameter, Field, …, or a term, parameter,
  type-parameter, meta, or macro suffix, or a local) → edge is
  **skipped entirely**. Recording these would flood the subgraph with
  un-navigable noise (e.g. `Called by conn in budget.rs`).
- `SymbolInformation.relationships[].is_implementation` → `IMPLEMENTS`.
- `SymbolInformation.relationships[].is_reference` (and not also
  is_implementation) → `EXTENDS`.
- `Generated` role on the definition → `provenance = 'generated'`;
  otherwise `'extracted'`.

**Anchor heuristic.** Occurrences don't carry their enclosing function
directly. The loader anchors each non-definition occurrence to the
nearest preceding definition *whose kind is anchorable* (function,
method, class, struct, etc.) — never to a local variable, parameter, or
field. This is what makes `engraph subgraph run_migrations` produce real
callers (`open_pool` etc.) instead of nearby variable names. When the
indexer sets no kind, the suffix of the definition's last descriptor
(`parse_symbol`) gives it: a method (`…().`) is anchorable like a
function, a type (`…#`) like a class, a namespace (`…/`) like a module;
parameters, terms, and locals are not. scip-python sets no kind on any
symbol, so without this fallback no definition in its indexes was an
anchor, and Python graphs had only `IMPLEMENTS` edges. (scip-typescript
0.4.0 sets no kind either; 0.6.0 sets one on every symbol, locals
included.)

**Anchor ranges.** Indexers write `enclosing_range` on definitions:
the lines of the whole definition, decorators included (rust-analyzer
on every definition, scip-java on most, scip-python on functions and
classes, scip-typescript on functions, classes, and the module). An
anchor with a range starts at the start of the range, and an occurrence
after its end does not go to it, but to the next anchor that still
contains it. Without this, the nearest definition above an occurrence
took it: a decorator went to the function above, module-level Python
code to the last function of the file, the caller of a nested function
(`KD` in `build_digest_header`) to the nested function, and a
TypeScript `describe` callback to the last helper defined above it. An
anchor without a range keeps the old rule. scip-typescript gives a
module the kind `File`, which is anchorable like a module, so
module-level TypeScript code goes to its file. A Python module
(`__init__:`, a meta descriptor) is not an anchor, so module-level
Python code has no relation. Edges checked against the Python AST:
`click-python` 6,380 of 7,913 correct → 8,157 of 8,157,
`requests-python` 1,539 of 1,657 → 1,535 of 1,535. Anchors that tie on
start line and specificity are ordered by symbol, so a load gives the
same edges in each process (they came from `HashMap` order before).

**Idempotent atomic swap.** A `TxGuard` (same pattern as
`engraph-ingest`) wraps the whole load:

1. `DELETE FROM relations WHERE src_entity IN (SELECT id FROM entities
   WHERE project = ?) AND kind != 'BAZEL_DEPENDS_ON'` — narrowed in
   two steps from the v2.1 original. v2.2 dropped the `dst_entity`
   variant (cross-repo: deleting inbound edges from *other* projects
   would silently break app_b → lib_a::foo when lib_a re-indexes) and
   stopped deleting `entities` entirely (an in-flight referrer's
   placeholder must not get FK-collapsed during a producer re-index).
   v2.3 #2 added the `kind != 'BAZEL_DEPENDS_ON'` clause so a SCIP
   load running under the same project as a prior target-level Bazel
   pass (§14.8) doesn't wipe its target-level edges. The `!=` form is
   future-proof: a new SCIP-derived kind (e.g. OVERRIDES) auto-cycles
   on re-index; an explicit IN-list would silently leak unknown kinds
   across runs.
2. Bulk re-insert from the current SCIP run. Entities are upserted;
   `name` / `qualified_name` / `project` are replaced and
   `file_path` / `line_range` / `signature` are refreshed on conflict,
   so a real definition takes ownership from any earlier placeholder —
   including its name: a reference loaded before the definition writes
   a placeholder named from the id alone (`ensure_placeholder_entity`),
   and document order varies between runs
   (scip-java converts in parallel), so without the replacement the same
   snapshot could yield different names on different runs.

   `ensure_placeholder_entity` upserts too, but only over another
   placeholder: `ON CONFLICT(id) DO UPDATE SET name, qualified_name
   WHERE entities.file_path IS NULL`. For a symbol no local document
   defines — every other crate's, for which rust-analyzer emits no
   `SymbolInformation` — this is the *only* statement that ever touches
   the row, since step 2's upsert iterates `doc.symbols` and the prune
   in step 3 skips any row a relation references. Before this guard
   (`INSERT OR IGNORE`), such a row kept whatever name the engraph that
   first saw it derived, through every later re-index: an index of this
   repo carried 514 pre-part-1 names (`Result#`, `Vec#`,
   ``impl#[`Pool<M>`]get``) that no re-index could clear. The
   `file_path IS NULL` guard preserves the ownership rule above — a
   referrer still never renames a definition or takes its
   `project`/`scheme` — and a `name IS NOT excluded.name` clause keeps
   the hot path a no-op, since the function runs once per reference
   *occurrence*.
3. When GC is enabled, delete project-owned `symbol` rows that are absent
   from the new SCIP blob and have no remaining relations. This removes
   moved/renamed stale definitions without dropping current edgeless
   symbols or cross-repo inbound targets.
4. `COMMIT`.

Readers see the prior snapshot until commit. Staging-tables-then-swap
(the heavier pattern) is overkill below ~10M
edges; a single `BEGIN…COMMIT` is sufficient at SQLite scale.

Entity-ID collision across the target-level (§14.8) and symbol-level
(§14.9) Bazel layers is ruled out by inspection: `bazel_target` IDs
are Bazel labels (`//foo:bar`); `symbol` IDs are SCIP monikers
(scheme-prefixed). Disjoint by construction, so both layers coexist
under one project key without ID clashes.

Regression test `loader_preserves_bazel_depends_on_edges`
(`tests/loader_unit.rs`) seeds a `BAZEL_DEPENDS_ON` row + `bazel_target`
entity under project X, runs `load(X, ...)`, asserts the row
survives.

**Local symbols.** A SCIP local symbol (`local 0`) names a symbol only
inside its document, but `entities.id` is one key for the whole
database. Before pass 1, the loader gives each local the id
`local <n>@<project tag>:<relative_path>` — in the document's symbols,
their relationships, and its occurrences. The tag is the first 16 hex
digits of the SHA-256 of the project key, so two projects with the same
file path (`src/main.rs`) also get different rows. The name comes from
the original id. Without this, each document wrote over the `local <n>`
rows of the documents before it, and the edges of all of them collected
on one row (in `jsoup-java`, 12,152 locals became 920 rows, and most
edges from a local anchor showed in a file that did not contain the
call). The tag makes local ids machine-specific; nothing links locals
across repos, so only a snapshot of ids must remove it.

Locals are anchors when their kind is (scip-java gives the methods of
anonymous and local classes the kind `Method`), so they are not removed.
The post-read list and the sibling list leave out locals that no
relation goes from (variables, parameters), and also the global
parameters and type parameters of scip-python and scip-typescript
(§5.6).

A load replaces only the rows of its own indexers (`IN_SCOPE`): global
symbols whose id starts with one of its schemes, and locals whose
`scheme` column (schema v13: the scheme of the local's document, that
of its first global symbol or reference) is one of them. Thus a load
removes the locals of a deleted file, and a `--lang` run or a prebuilt
SCIP file of one language keeps the locals of the others. A document with
no global symbol at all (a script with only local declarations and no
reference to another file) has no scheme of its own; its locals take the
load's scheme when the load has one, else — in a merged load, one indexer
per language — the scheme of the other documents with the same file
extension (`LoadSchemes`). Without that, their `scheme` stayed NULL, which
`IN_SCOPE` never matches, and the locals outlived the file. None of the
test projects has such a document.

**ID strategy.** `entities.id` is the SCIP moniker after
`scip_loader::normalize_moniker`
(`rust-analyzer cargo engraph-core 0.0.0 schema/run_migrations().`), so
an id is the same on each computer and after each commit (plan 05). The
loader runs one `normalize_index` pass over the parsed index before any
row is written, so the entity upsert, the placeholder insert, and both
ends of every relation see the normalized id. The rules, one `match`
arm per scheme: a `semanticdb` id with the empty package name `.` (a
Java package symbol) gets the project tag as its version; every other
`semanticdb` id and every `rust-analyzer` and `scip-typescript` id gets
the pinned version `0.0.0` (`driver::PINNED_VERSION`), dependencies
included, so cross-repo references keep connecting. scip-python and
scip-go ids are already pinned by their drivers. The snapshot test
suite (`tests/symbol_snapshots.rs`, `testdata/`) locks the resulting
ids per fixture and indexer version.

### 14.4 Subgraph query + markdown

`subgraph_for(conn, symbol, max_nodes)` (and `subgraph_for_in`, which
also takes the caller's project key — the CLI passes
`canonical_repo_key(cwd)`) returns a `Neighborhood`:

1. **Resolve** the input → entity row(s) via `WHERE name = ?1 OR id = ?1
   OR qualified_name = ?2`, where `?2` is the input with `::` and `#`
   turned into `.` and a trailing separator dropped: `Config`,
   `Config::full_path_base`, `Config#full_path_base`, and
   `Config.full_path_base` all work, and `Config::new` finds one symbol
   when bare `new` has many. With no match, `?2` becomes each shorter
   suffix of at least two segments, longest first (`qualified_candidates`):
   `crate::config::Config::new` and a Java FQN find `Config.new`, and
   `x::Outer::Config::new` prefers `Outer.Config.new`. Last, `?2` becomes the
   last segment alone, the qualified name of a top-level item:
   `divergence::in_linked_worktree` and `com.example.Config` resolve (the
   grep redirect stops at two segments). Global symbols shadow `local N` ones of the
   same project (`MATCH_WHERE_SQL`, shared with the grep redirect): rust-analyzer
   gives local variables a `display_name`, and a `let full_path_base`
   must not make the `Config.full_path_base` field ambiguous; a name
   only locals have (a TypeScript local function) still resolves when a
   relation goes from one of them, and locals have no `qualified_name`.
   Locals that no relation goes from (variables) never match: each file
   has its own local rows (§14.3), so a variable name used in a few
   files would otherwise fall in the grep redirect's 1–8 range and deny a
   search that `subgraph` can only answer with a list of locations. `LIMIT 8`, ordered so the useful rows
   survive the cap: exact moniker, then the caller's project, then files
   that aren't tests (`test`/`spec` in the path), then types (id ending
   in `#`) before members, then by qualified name and file.
   More than one match → emit a disambiguation block listing each
   match's qualified name and location, no edges. No "best guess".
2. **Outgoing** (CALLS / REFERENCES / IMPORTS): join `relations` and
   `entities` on `dst_entity`, filter `r.src_entity = ?` and
   `r.valid_to IS NULL`, `GROUP BY r.kind, e.id` with
   `group_concat(r.line)`, limit `max_nodes / 2`. One row per neighbour:
   the limit counts neighbours, not edges, and `EdgeRow.lines` has the
   lines of all the edges (ascending).
3. **Incoming** (Called by): same shape, swap src/dst. The markdown
   shows the lines of the calls (`caller` (file:30, 45)) — where a
   search for the symbol finds it — and the caller's definition only
   for an edge without a line (an index from before schema v14, or a
   source defined in several documents).
   Outgoing edges show where the target is defined.
4. **Siblings** (same file): the 10 entities nearest the symbol's start
   line (`ORDER BY abs(start - target)`), shown in line order; rows
   without a line last. The same filter as the post-read list (§5.6)
   leaves out variables, parameters, and type parameters.

`format_markdown()` lays out the four sections, dedupes by
`(kind, target_id)` for outgoing and by `target_id` for incoming
(the query already groups the edges of one neighbour, so
`migrations_apply_idempotently`, which calls `run_migrations` twice,
shows once with both lines), filters out
empty-name entries, and stops appending lines once cumulative byte
size hits `DEFAULT_BYTE_CAP = 8192`. `engraph subgraph <sym> --json`
emits the raw `Neighborhood` struct for programmatic callers.

### 14.5 Telemetry

`Index` events: `kind = Index, feature = "codegraph_index", filter_id =
<driver name>, input_tokens = scip_bytes, output_tokens = 0`. The dedicated
`index` kind (migration v7) keeps `input_tokens` (= SCIP bytes, not tokens) out
of the savings math — `saved_for` returns `None` for it. The driver name
(`"rust-analyzer"`, `"scip-go"`, …) lets `engraph gain` slice per-language
indexer cost.

`Subgraph` events: `kind = Retrieve, feature = "subgraph", filter_id =
"subgraph", input_tokens = subgraph::avoided_read_tokens(&neighborhood),
output_tokens = tokens::count(&markdown)`. Unlike `recall`, subgraph IS a
savings feature: `saved_for` credits it `max(input − output, 0)` — the symbol's
definition-file read it stands in for, minus the markdown emitted (§10.2).

### 14.6 Coverage on this machine

| Driver | Status |
|---|---|
| `rust-analyzer` | Real end-to-end pass (`drivers_live.rs`); 2400+ entities + 1200+ relations indexed against engraph itself |
| `scip-python` | Real end-to-end pass |
| `scip-go` | Real end-to-end pass |
| `scip-typescript` | Real end-to-end pass |
| `scip-java` | `drivers_live.rs` soft-skips unless `mvn` or `gradle` is on PATH (build-tool dependency). `detect()` + argv covered by `drivers_detect.rs`. |

### 14.7 Phase 2.2 — cross-repo stitching

Cross-repo is mostly free because `entities.id` *is* the SCIP moniker.
When two repos both reference the same fully-qualified symbol (e.g.
`rust-analyzer cargo lib_a 0.0.1 mod/lib_foo().`), they collapse onto
the same row automatically. The work in 2.2 is the surrounding plumbing
that makes this robust under realistic indexing patterns.

**Loader change: narrow entity cleanup.** v2.1's loader did
`DELETE FROM entities WHERE project = ?` on every re-index. That's safe
in a single-repo setting but breaks cross-repo: lib_a re-indexing would
delete lib_a's symbols, and any CALLS edge from app_b pointing to one
of them would be deleted to satisfy the FK, silently destroying app_b's
graph. v2.2 narrows the cleanup to *outgoing* relations only
(`WHERE src_entity IN (… project = ?)`) and stops bulk-deleting
entities. The loader then prunes only stale project-owned symbols absent
from the new SCIP blob and unreferenced by remaining relations (both
since narrowed further to the load's indexers and subtree, §14). The
UPSERT now also updates `project` on conflict so a real definition takes
ownership from any earlier placeholder a referrer had planted.

**Anchor heuristic — kind specificity.** With cross-crate references in
play, multiple definitions often share the same `start_line` (typically
the file's `crate/` module def sits at line 0 alongside the first
function def). v2.1's "nearest preceding by line" picked arbitrarily on
ties and would attribute calls to `crate/` instead of the actual
enclosing function. v2.2 ranks anchor candidates by kind specificity
(Function/Method = 100, Class/Struct/Enum = 50, Module/Namespace/File =
10; with no kind, the descriptor suffix: method 100, type 50, namespace
10) and breaks line ties in favor of the more specific kind. This is
what makes the workspace test pin `app_caller → lib_foo` instead of
`crate/ → lib_foo`.

**Suffix-fallback kind detection.** When the indexer is pointed at only
the consumer crate, the producer's symbols arrive as occurrences with
no matching `SymbolInformation` — `target_kind` is therefore unknown
and the v2.1 loader dropped the edge. v2.2 falls back to the SCIP
descriptor suffix when kind is missing. The id is parsed with
`parse_symbol`, and the suffix of its last descriptor decides: method
(`().`) → CALLS, type (`#`) → REFERENCES, anything else (parameters,
terms, type parameters, meta, macros, locals) → skip. The parse matters
for parameters: `…/C#m().(self)` also ends with `)`, and the older
last-character test made every use of a parameter a CALLS edge. Ids the
grammar rejects keep that textual test. Without this fallback every
cross-repo call goes missing.

**`engraph index --workspace <dir>`.** New subcommand. If `<dir>` itself
carries a build manifest, indexes just `<dir>`. Otherwise, walks
immediate children and indexes each whose `Driver::detect()` matches.
Per-repo failures are reported but don't abort the run; the CLI prints
per-repo results plus a workspace summary. Each discovered root's
`(project, subtree)` comes from the caller (`scope_for`; the CLI passes
`index_scope`): separate git repos get their own key, and roots inside
one git repo index into that repo's key as subtrees (§14). `--recursive`
extends discovery below immediate children (to `--max-depth`, default 16),
pruning build/dep dirs (`node_modules`, `target`, …) and stopping at Bazel
roots. Both modes skip a directory that `.gitignore` (inside a git repo
only), `.ignore`, `.git/info/exclude`, or the global git excludes name, the
same rules as `git ls-files --exclude-standard`. Discovery keeps its own
traversal and asks an `ignore::IncrementalIgnore` matcher about each child
directory; the matcher loads and caches the ignore files of each directory
on first use. An ignored directory that contains `.git` is still discovered,
because it is a separate repo: discovery walks it with a new matcher rooted
at it, so the parent's rules do not apply inside it.

`--include <glob>` and `--exclude <glob>` filter the discovered projects
after discovery, in both modes (`DiscoveryFilter`). A project that an
exclude glob matches is dropped; if an include glob matches it too,
`--exclude` wins and a `tracing` warning names it. Each glob matches a project's `/`-separated path
below the workspace root, with `.` for the root. The globs use `globset`
with `literal_separator`: `*` stays within one level, `**` crosses levels,
and a glob matches only the path that it names. A leading `./` and a
trailing `/` are dropped (`path_glob`). Discovery itself does not
change, so a member of a project above it cannot be included, and an
ignored directory stays ignored.

A directory with a manifest is a *member*, and is not indexed on its own,
when the nearest recorded project of the same language above it (its
parent) indexes it in the parent's run (`is_member`):

| Language | Member when |
|---|---|
| Rust | the parent's `Cargo.toml` has a `[workspace]` or `[workspace.*]` table (a line scan; `members` and `exclude` are not read), and the directory's own `Cargo.toml` has none (a `cargo fuzz` crate declares its own workspace) |
| TypeScript | the parent's `pnpm-workspace.yaml` `packages` list it, or, with a `yarn.lock`, its `package.json` `workspaces` (array or `{"packages": [...]}`) list it; `!` globs exclude; and `pnpm` or `yarn` is on `PATH`. An npm workspace has no member: scip-typescript cannot index its packages from the root |
| Go | never: Go tools leave a nested module out of the module above it |
| Python | always: scip-python indexes every file below the parent |
| Java | always: scip-java builds multi-module projects from the root |

A member is not recorded, so a directory below a member checks the same
parent. Workspace globs use the `--include` rules, relative to the parent.
A directory that contains `.git` (a nested repo or a submodule, ignored or
not) is a member of nothing above it: it has its own project key, so code
indexed under the outer key would be missing from lookups inside it. Its
subtree starts with no ancestor projects. `classify` gives the outcome of a
directory for both modes; plain `--workspace` calls it with no ancestors.

The TypeScript rule and the scip-typescript driver use the same checks,
`driver::TsWorkspace::of` and `which::on_path`, so a package is a member
only when its parent's run indexes it. A `pnpm-workspace.yaml` whose
`packages` list the line scan cannot read (the one-line flow form) is no
workspace. In a pnpm workspace (`pnpm-workspace.yaml`) the driver adds
`--pnpm-workspaces`; in a yarn workspace (`package.json` `workspaces` and a
`yarn.lock`) it adds `--yarn-workspaces`. With either flag, scip-typescript
indexes only the packages that the tool lists, and yarn 1 does not list the
root, so the driver also names the root (its real path: scip-typescript
skips a project that it already indexed only when the path is the same
string, and the tools print real paths). The flag makes scip-typescript run
`pnpm` or `yarn`; when that tool is not on `PATH`, the driver runs without
the flag and logs a warning, and discovery records each package as a
project of its own.

Discovery produces a report, a `DiscoveredDir` for each directory that
explains the result, with a `DirOutcome`: a project (with the languages that
it adds, and the languages that an ancestor project covers), a Bazel root, a
member (with the ancestor project of each language), dropped by `--exclude`
or not matched by `--include`, ignored, or beyond `--max-depth`. The
recursive walk tracks, for each language, the nearest ancestor project that
covers it, so a member names its project. A plain directory below the root,
or a directory pruned by name, is not in the report. Plain `--workspace`
lists every direct child it examines, with "no manifest" for a child
without one; it skips hidden and build/dependency directories by name, as
`--recursive` does (`is_pruned_dir`). The
real run and `--dry-run` use the same report: `index_workspace` indexes its
projects, and `plan_workspace` returns it (`WorkspacePlan`) for the dry-run
output.

**Cross-repo subgraph annotation.** `format_markdown` now compares the
queried entity's `project` with each related entity's. When they
differ, the location is prefixed with `repo:<basename>` so the user
sees `lib_foo (repo:lib_a :: src/lib.rs:1)` instead of a bare
`src/lib.rs:1` that could be ambiguous across repos.

**Moniker normalization.** `scip_loader::normalize_moniker` is wired in
as the hook for per-indexer rewrite rules (the scip-go pre-0.7
absolute-path strip, etc.) but is a pass-through
today. Real-world stitching of canonically-published deps (Cargo, npm,
PyPI, Go modules) works without any rewrites because their monikers
are already machine-stable.

**End-to-end test.** `tests/workspace_cross_repo.rs` builds a two-crate
fixture (`lib_a` + `app_b` with a `path = "../lib_a"` dep), runs
`index_workspace`, and asserts (1) both repos land in `entities` with
their canonical projects, (2) a `CALLS` edge exists from `app_caller`
to `lib_foo` with `src.project != dst.project`, and (3) the rendered
markdown contains the `repo:lib_a` annotation. Soft-skips when
rust-analyzer is absent.

**What Phase 2.2 left for later.** Per-driver moniker normalization
rules and a symbol-stability test suite were deferred here; plan 05
delivered both (§14.10).

### 14.8 Phase 2.3 #1/#3 — target-level Bazel via `bazel query`

`bazel.rs` is the target-level layer of Phase 2.3: one `bazel query
--output=streamed_jsonproto 'kind(rule, //...)'` invocation enumerates
every rule target with its direct deps, and the loader writes them as
`bazel_target` entities plus `BAZEL_DEPENDS_ON` edges. No build runs;
no per-language SCIP indexer is involved. This is intentionally the
language-agnostic, deterministic, fast cut, and it fires automatically
on any Bazel workspace. The symbol-level layer (§14.9) adds per-language
SCIP on top — defaulted ON for `--workspace` runs, OFF for single-repo
runs, with `--no-bazel-symbols` as the opt-out for workspace mode.

**Detection precedence.** `detect_bazel(repo)` checks for `WORKSPACE`,
`WORKSPACE.bazel`, or `MODULE.bazel` at the root. Phase 2.3 routes
Bazel workspaces away from the SCIP driver registry: in `index_repo`
the Bazel path takes precedence over the per-language drivers when no
`--scip` or `--lang` override is passed, because polyglot Bazel
monorepos commonly have a `Cargo.toml` / `pyproject.toml` / `package.json`
in some sub-directory for IDE integration that would otherwise mislead
the single-language drivers. `discover_workspace_repos` mirrors the
precedence so `engraph index --workspace <bazel-root>` picks the Bazel
path automatically.

**Output base placement.** Bazel keeps its analysis cache in an
`output_base` directory. Engraph defaults that to
`~/.cache/engraph/bazel-out/<sha-of-workspace-path>` so:

- The cache lives outside the workspace (Bazel placing it inside
  creates a self-referencing symlink loop that breaks subsequent
  `bazel query` invocations).
- Engraph's runs don't churn the user's own `~/.cache/bazel`.
- Re-runs against the same workspace reuse the same cache (fast).
- Override via `ENGRAPH_BAZEL_OUTPUT_BASE` (used by the live tests so
  per-test caches stay tempdir-scoped).

**Streamed JSON proto.** `bazel query --output=streamed_jsonproto`
emits one JSON object per line per target. Engraph parses with serde,
decoding only the fields it consumes (`name`, `ruleClass`, `location`,
`ruleInput`) — the full attribute list is dozens of fields per target
and would be wasted parsing. The loader skips non-`RULE` entries
(`SOURCE_FILE`, `PACKAGE_GROUP`, …).

**Edge filtering.** A target's `ruleInput` list typically contains
both first-party deps (`//foo:foo`) and Bazel-internal deps
(`@bazel_tools//tools/genrule:genrule-setup.sh`). The loader only
emits a `BAZEL_DEPENDS_ON` edge when the dep is itself a target in
the current workspace (i.e. appears as a `name` in the JSON stream).
Cross-workspace edges to `@external_repo//...` targets are skipped;
a future mode (not yet planned) would let users register external
workspaces and stitch them like Phase 2.2's cross-repo path does.

**Idempotent re-index.** Following the Phase 2.2 pattern, the Bazel
loader deletes only its own outgoing `BAZEL_DEPENDS_ON` edges
(`WHERE kind = 'BAZEL_DEPENDS_ON' AND src_entity IN (SELECT id FROM
entities WHERE project = ? AND kind = 'bazel_target')`) before
re-inserting. Entities are upserted with `ON CONFLICT(id) DO UPDATE
SET project, file_path, line_range`.

**Subgraph rendering.** `format_markdown` gives `BAZEL_DEPENDS_ON`
edges their own `**Bazel deps**` line rather than folding them into
`**References**`. Same `repo:<basename>` cross-project annotation as
v2.2 still applies if a Bazel monorepo and a downstream Cargo
workspace both live under the same `--workspace`.

**Bazel binary resolution.** The loader prefers `bazel` over
`bazelisk` (so a user with bazelisk symlinked as `bazel` gets
per-workspace version pinning via `.bazelversion`), and reports a
clear error if neither is on PATH. The companion install script
ships `bazelisk` via `go install`.

**End-to-end test.** `tests/bazel_live.rs` writes a two-genrule
fixture (no external rules), runs `index_repo`, and asserts both
targets land as `bazel_target` entities with the expected
`BAZEL_DEPENDS_ON` edge between them and repo-relative `file_path`s.
A separate test pins idempotency under re-index. Soft-skips when no
`bazel`/`bazelisk` is on PATH.

**What Phase 2.3 target-level explicitly does NOT do.**
- **Cross-workspace `@external_repo//...` edges**: today these are
  filtered. A future mode would let users register external
  workspaces and stitch them like Phase 2.2's cross-repo path does
  for non-Bazel projects.

### 14.9 Phase 2.3 #2 — symbol-level Bazel via per-language SCIP indexers

`bazel_symbols.rs` adds the symbol-level layer on top of §14.8. After
the target-level pass writes `bazel_target` entities and
`BAZEL_DEPENDS_ON` edges, this module produces per-language SCIP, merges
it in memory, and loads the result under the same project key. The
standalone SCIP indexers don't drive Bazel, so each language is handled
the way that actually works on a real Bazel monorepo — the paths
diverge (see **Per-language strategy**). The end result: `engraph
subgraph <name>` carries both a **Calls / References** symbol section
(from SCIP) and a **Bazel deps** section (from `bazel query`) in one
neighborhood rendering.

**Default policy.** `--bazel-symbols` is ON by default in `--workspace`
mode and OFF for single-repo `engraph index <repo>` runs. `--no-bazel-
symbols` is the opt-out for workspace runs; the two flags are mutually
exclusive at the clap layer. Rationale: a workspace pass is already a
one-time commitment to a long run, and the symbol layer is the only
path to function-level data inside Bazel — paying the cost once matches
the typical intent. Single-repo runs are the fast iteration path; the
deterministic target-level pass on its own is the right default there.
Toolchain downloads and full Bazel builds make `--bazel-symbols` heavy
(5s warm to minutes cold per language); the explicit `--bazel-symbols`
flag is still available to opt in on a single-repo run.

**Per-language strategy.** Rust and TypeScript share one flow
(`run_rooted_or_delegated`); the other languages each have their own:

- **Python** (`run_language`, single-shot). Gate on a
  `bazel query --output=label_kind` probe for the language's rule
  classes (shared `--output_base` with the target-level pass, so the
  analysis cache stays warm) → `SkippedNoTargets` if empty; gate on
  `which scip-python` → `SkippedNoIndexer`; then spawn the indexer at the
  workspace root (`run_indexer`, shared with Rust and TypeScript), SCIP
  landing under `~/.cache/engraph/bazel-scip-out/<sha>/`. The command is
  the standalone driver's own (`ScipPython::command`; the ts arm uses
  `typescript_command`), so the argv and the heap are defined once. Both
  Node indexers, scip-python and scip-typescript, get a heap ceiling
  through `NODE_OPTIONS=--max-old-space-size=<MB>` (`driver::set_node_heap`,
  called by those two commands, so a plain `engraph index` gets it too):
  `ENGRAPH_NODE_HEAP_MB`, else 12288. Node's own default (about 4 GB here)
  runs out on ray; measured there (scip-python 0.6.8, 5,100 files), an 8 GB
  ceiling completes but is GC-bound (7m54s, RSS pinned at 8.3 GiB) against
  5m21s and a 9.85 GiB peak under 16 GB, with byte-identical SCIP, so 12 GB
  leaves about 20% above what ray uses. It is a ceiling, not a
  reservation. The user's other `NODE_OPTIONS` flags stay, and a heap
  already set there wins over the default; `ENGRAPH_NODE_HEAP_MB` wins over
  both, because Node honors the last of repeated flags. On ray the pass
  indexes 425,006 symbols with 223,993 `CALLS` (6m25s with the load, release
  build), and 6,445 of the 6,908 textual `ray.get(` call sites resolve to
  its definition across 671 files, so per-project `rules_python` venv
  resolution is not built.
- **TypeScript and JavaScript** (`run_ts`, language id `ts`).
  scip-typescript indexes JavaScript too, so the count covers `ts_project`,
  `ts_library`, `js_library`, `js_binary`, and `js_test` (not
  `js_run_binary`, which runs a tool at build time). Labels with
  `node_modules` in them are not counted, for every language
  (`target_count_query`: `let t = <kinds> in $t except
  filter("node_modules", $t)`): `npm_link_all_packages` makes a `js_library`
  per third-party npm package, 187 of the 248 matches on
  `bazelbuild/examples` `frontend` (61 are first-party), and a repo that uses
  rules_js only for a tool would otherwise start scip-typescript with no TS
  or JS of its own. The id stays `ts`: it
  is only printed, never stored, and `ts/js` would break the
  `index-<language>.scip` output path. When `ENGRAPH_BAZEL_SCIP_TS_CMD` is
  set the pass delegates to it (`run_delegated`). Unset → with targets and
  no root `node_modules`, `SkippedNotConfigured { targets, env:
  "ENGRAPH_BAZEL_SCIP_TS_CMD" }`, before the PATH probe, so scip-typescript
  does not start: `rules_js` makes `node_modules` under `bazel-bin/<pkg>/`
  during a build, not at the root, and scip-typescript fails without them.
  With a root `node_modules`, `scip-typescript index --infer-tsconfig` runs
  with the standalone driver's command (`driver::typescript_command`, so the
  same `--pnpm-workspaces` / `--yarn-workspaces <root>` rule, §14.7);
  `--infer-tsconfig` because a Bazel root often has no `tsconfig.json`. That
  flag writes the inferred `tsconfig.json` into the repo and leaves it, so
  after the run engraph removes each `tsconfig.json` that is new since the
  run started and whose content is exactly one of the two the flag writes
  (`remove_inferred_tsconfigs`); a user's own file is never touched. The
  native pass indexes TypeScript only: each project is read through its
  tsconfig, and one without `allowJs` skips the `.js`/`.jsx` files
  (`--infer-tsconfig` does not help — its file walk enters `node_modules`
  and the first `.d.ts` there makes it write `{}`, the TypeScript-only
  config). The example driver below covers JavaScript with a second pass. A
  ready-made driver that installs the packages with the package manager of
  the lock file (`pnpm install --frozen-lockfile`, `yarn install
  --immutable`, or `--frozen-lockfile` on yarn 1, `npm ci`) and then runs the
  same command ships as `docs/examples/scip-typescript-bazel-index.sh`. When
  the pnpm on `PATH` cannot read the lockfile version (pnpm 12 refuses a v6
  lockfile, and a rules_js repo often pins no pnpm), the frozen install
  fails at once with `ERR_PNPM_BROKEN_LOCKFILE`; that is the check, so no
  table of which pnpm reads which version. The driver then stops and names
  the two fixes: upgrade the lockfile with `pnpm install --lockfile-only`
  (pnpm 12 rewrites a v6 lockfile as v9), or put the pnpm that writes that
  version on `PATH` (7 for v5, 8 for v6). It never runs another pnpm
  itself. When the lockfile is out of date with a `package.json` (`ERR_PNPM_OUTDATED_LOCKFILE`,
  as at `bazelbuild/examples` `efab5bd`), it installs with
  `--no-frozen-lockfile` and restores the lockfile after; the drifted
  packages then resolve from `package.json`, not from the lockfile Bazel
  builds with. yarn and npm stay strict. After the workspace pass the driver
  runs scip-typescript once more over a generated project (`allowJs`, in a
  temp directory outside the repo) whose `files` are exactly the JS files no
  project's tsconfig covers — a Node helper resolves every tsconfig with the
  TypeScript that ships inside scip-typescript, so an `extends` chain into
  `node_modules` counts (astro turns `allowJs` on that way) and no file is
  indexed twice (a duplicate document doubles its relations) — and
  concatenates the two SCIP indexes. The driver removes the `tsconfig.json`
  files `--infer-tsconfig` wrote, like the native pass.
- **Rust** (`run_rust`, Go's shape with one root). When
  `ENGRAPH_BAZEL_SCIP_RUST_CMD` is set the pass delegates to it
  (`run_delegated`, the Java contract). Unset → count the targets of
  `rust_library`, `rust_binary`, `rust_test`, `rust_proc_macro`,
  `rust_library_group`, and `rust_prost_library` (named classes, not
  `rust_.*`, which also counts toolchain rules such as
  `rust_prost_toolchain`; the group and prost classes cover a repo with no
  top-level `rust_library`) → `SkippedNoTargets` if none. With targets and
  no root `Cargo.toml`, rust-analyzer has no project to load →
  `SkippedNotConfigured { targets, env: "ENGRAPH_BAZEL_SCIP_RUST_CMD" }`.
  This check comes before the PATH probe, so rust-analyzer does not start
  and the status is the same whether or not it is installed. With a root
  `Cargo.toml`, `rust-analyzer scip` runs with the standalone driver's argv
  (`driver::RustAnalyzer`) through `run_indexer` → `Indexed`. A repo that
  is also indexed standalone (`engraph index .`) loads under the same
  project key, so the second load replaces the first.
- **Go** (`run_go_modules`, multi-module). scip-go needs a module root,
  and Bazel-go repos rarely have one at the workspace root.
  `discover_go_modules` walks for every `go.mod` (pruning symlinked /
  `vendor` / `testdata` / hidden trees); each module runs `scip-go index
  --module-root <rel> --module-version SCIP_GO_VERSION --skip-tests`
  (`--skip-tests` is left out with `--go-tests`, so `_test.go` files are
  indexed; the standalone driver always indexes them);
  a module run alone gets `GOWORK=off` when the nearest `go.work` above it
  does not list it, as in the driver. A reference into another module of
  the repo that scip-go cannot tie to the run (no `replace`, and the run
  does not start at the go.work root) gets the version `.`; the loader
  pins it to `0.0.0` (`normalize_moniker`), so it matches the
  definition (verified 2026-11-16, scip-go 0.2.7). `--go-tags` reaches
  each module's run the same way as in the driver (`apply_go_tags`).
  `rebase_documents` prepends the module's repo-relative dir to its
  document paths (scip-go emits module-root-relative paths and the loader
  stores them verbatim as `file_path`, so two modules' `main.go` would
  collide otherwise). Per-module failures are isolated; `--module-version`
  is pinned (like `SCIP_PYTHON_VERSION`) for cross-commit-stable IDs.
  A failed module's `WARN` line carries `failure_tail` (stderr, or stdout
  when stderr is empty). The `failed` count counts process failures — a
  nonzero scip-go exit, e.g. a malformed `go.mod`. A Go source file that
  does not parse is **not** a counted failure: scip-go exits 0 and writes a
  thin index for the module (verified 2026-11-14 on `func (`), so a module
  with broken source lowers the symbol count silently. That is scip-go's
  behavior; engraph has no signal to count it.
  `IndexedModules { indexed, failed, targets }` surfaces the gazelle gap:
  go.mod-rooted modules « `go_library` targets. When
  `ENGRAPH_BAZEL_SCIP_GO_CMD` is set the Go pass delegates to it instead
  (identical contract to Java, via the shared `run_delegated`), so a repo
  reaches the gazelle bulk through its own Bazel→scip-go glue; unset → the
  native multi-module pass above.
- **Java** (`run_java`, delegated). A Java SCIP build is too repo-specific
  to bake in — a Bazel SemanticDB aspect, Maven, Gradle, and custom
  annotation-processor toolchains all differ, and stock scip-java's bundled
  aspect is Bazel-7-only and does **not** auto-detect Bazel. engraph runs
  the command named by `ENGRAPH_BAZEL_SCIP_JAVA_CMD` as `<cmd> <repo>
  <out.scip>` and merges the SCIP it writes; unset →
  `SkippedNotConfigured { targets, env }`, or `SkippedNoTargets` when the
  workspace has no Java at all. The command owns all build-system
  knowledge. A ready-made Bazel driver — scip-java's SemanticDB aspect
  patched for Bazel 8 + custom annotation-processor toolchains, plus the
  per-target `.scip` merge — ships as
  `docs/examples/scip-java-bazel-index.sh` (not compiled in).

**Merge-in-memory, single load.** `scip_loader::load`'s DELETE is
per-project (§14.3). Calling it once per language under the same
project would have language 2 wipe language 1's edges, then language
3 wipe language 2's. The fix: `bazel_symbols::merge_scip_bytes`
concatenates `Index.documents` and `Index.external_symbols` vectors
across each language's SCIP output (both are `Vec<...>` in the
generated protobuf — `Vec::extend`), then reserializes. The merged
blob is loaded once. Metadata from the first non-empty input wins.

**Soft-skip semantics.** A failing language doesn't abort the rest of
the symbol-level pass. `LangStatus`: `Indexed`, `IndexedModules {
indexed, failed, targets }` (Go's per-module aggregate),
`SkippedNoTargets`, `SkippedNoIndexer { binary }`,
`SkippedNotConfigured { targets, env }`,
`SkippedNoTargetsForCommand { rule_kinds, env }`, `Failed(tail)` — each
language reports independently. The tail is the end of stderr, or of
stdout with the label `stdout (tail):` when stderr is empty
(scip-typescript writes its errors to stdout); the standalone driver
error uses the same `bazel::failure_tail`. The summary printer
(`output::format_symbol_langs`) keeps the first line of a failure on the
`symbol[…]` line and prints the tail under it, indented, blank lines
dropped: the exit code or signal alone never says what to do, while the
tail carries the reason (`JavaScript heap out of memory`). A failed target-count query is
`Failed` too, not `SkippedNoTargets`: its first line names the rule kinds
and the exit status (`bazel query for java_library, java_binary,
java_test exited with exit status: 2`). An unknown rule kind is not a
failure — Bazel 9.3.2 exits 0 with `INFO: Empty results` — and a broken
`BUILD` file fails the target-level query first.

**One skip report for a missing command.** Every delegated path gates
its command on the target count, so the skips say different
things: `SkippedNoTargets` ("no code of this language here", the same text
TS and Python use) versus `SkippedNotConfigured { targets, env }` ("N
targets this command would index"). Reading the env var first told a
Go-only workspace to configure a Java indexer, and told a Java workspace
only that the variable was unset, with no count. A set variable with a
zero count is `SkippedNoTargetsForCommand { rule_kinds, env }` —
`skipped (no java_library, java_binary, java_test targets;
ENGRAPH_BAZEL_SCIP_JAVA_CMD not run)`: the count still gates the command
(a `--workspace` run must not start the Java command in every repo without
Java), and the variable is read only to choose the message, so the user
who exported it sees which rule classes were counted instead of a bare
"no targets". One variant covers both
routes into that state — a language always delegated because its build is
repo-specific (Java), and one whose native pass found no root (Go with no
`go.mod`, a pure gazelle repo; Rust with no root `Cargo.toml`; TypeScript
with no root `node_modules`) — so a new delegated language needs no new
status:

```
symbol[go]:   skipped (3 targets, set ENGRAPH_BAZEL_SCIP_GO_CMD to index them)
symbol[java]: skipped (2 targets, set ENGRAPH_BAZEL_SCIP_JAVA_CMD to index them)
symbol[ts]:   skipped (5 targets, set ENGRAPH_BAZEL_SCIP_TS_CMD to index them)
symbol[rust]: skipped (4 targets, set ENGRAPH_BAZEL_SCIP_RUST_CMD to index them)
```

`SkippedNoIndexer` deliberately carries no count: its remedy is installing
a binary, not configuring a command. The `BazelSymbolStats` return value
carries per-language results plus aggregate `entities_inserted` /
`relations_inserted` / `scip_bytes_total`.

**CLI surface.** `--bazel-symbols` / `--no-bazel-symbols` on `Cmd::Index`
(mutually exclusive at the clap layer via `conflicts_with`). The CLI
computes an effective bool — explicit flags win, otherwise `workspace
.is_some()` decides — and threads it as `bazel_symbols: bool` through
`index_repo` and `index_workspace`. On a Bazel-detected repo with the
flag effectively set and no `--scip` override, the symbol-level pass
chains after the target-level pass; `driver_name` reports
`"bazel-query+symbols"` (vs the default `"bazel-query"`).

**Tests.** `run_java`'s delegation is unit-tested in-crate (a fake
command writes a known SCIP, `run_java` merges it; the unconfigured case
reports `SkippedNotConfigured` with the target count, and a workspace with
no targets reports `SkippedNoTargets`, or `SkippedNoTargetsForCommand`
when the variable is set, without running the command). `run_rust` is
unit-tested the same way: with targets and no root `Cargo.toml` it reports
`SkippedNotConfigured` naming `ENGRAPH_BAZEL_SCIP_RUST_CMD`, and a
configured command is merged even without a `Cargo.toml`. `LANGS` is
pinned to carry the Rust rule classes and no `rust_.*` pattern. `run_ts`
is tested the same way; its not-configured test also puts a fake
`scip-typescript` that leaves a marker ahead of the real one on `PATH`, to
show that neither the PATH probe nor an index run starts it (unix only:
on Windows `Command` does not resolve a script without `.exe`). The `ts`
entry is pinned to count the `js_*` rules, and the `ts` argv to carry
`--infer-tsconfig`. These
use a fake `bazel` that answers queries with `label_kind` lines: a shell
script on unix, a batch file on Windows (`Command` runs a `.cmd` through
`cmd.exe`). On unix a child process writes the script, so a parallel test's
fork cannot hold its write fd and fail the exec with ETXTBSY. The tests that
set a command env var hold one mutex. Also unit-tested: `discover_go_modules`,
`rebase_documents`, `rebase_subtree_documents`, `merge_scip_bytes`,
`count_label_kind_lines`, and the `LangStatus` displays. `tests/bazel_symbols_live.rs` is a live
integration check (gated behind `bazel` on PATH +
`ENGRAPH_LIVE_BAZEL_SYMBOLS=1`) that the full `--bazel-symbols` pass runs
on a real Bazel fixture and reports the (delegated) Java pass without
breaking the target-level pass.

**Helpers shared with §14.8.** Three private helpers in `bazel.rs`
(`bazel_binary`, `output_base_for`, `tail_lines`) were promoted to
`pub(crate)` so this module reuses them without restructuring the
target-level module into a directory.

**Known limitations / followups** (`docs/ROADMAP.md`, deferred until a real
workload trips them):
- **Go gazelle bulk**: `go_library` targets without a `go.mod` are
  unreachable by scip-go; the `IndexedModules` `targets` count makes the
  gap visible. The shipped `ENGRAPH_BAZEL_SCIP_GO_CMD` delegate reaches
  them per repo; `docs/plans/completed/03-all-go-modules-plan.md` describes
  the in-engraph alternative (synthesized go.mod) as an optional step that
  was not done.
- **TypeScript without a root `node_modules`**: the native pass needs the
  packages installed at the root. The example driver installs them, which
  writes `node_modules` into the repo and runs the packages' install
  scripts; after that the native pass can run without it. Plain `.js`/`.jsx`
  files reach the graph only through the driver's second pass; the native
  pass indexes what the projects' tsconfigs cover. With `--pnpm-workspaces`,
  scip-typescript itself runs `pnpm ls`, so the pnpm on `PATH` must read the
  repo's lockfile version; the driver checks this for its install, and the
  native pass rewrites the scip-typescript failure
  (`pnpm_broken_lockfile_help`) — both report the same two fixes: upgrade
  the lockfile with `pnpm install --lockfile-only`, or put the pnpm that
  writes that version on `PATH`.
- **scip-python rules_python venv**: per-project environment resolution
  is unbuilt; ray did not need it (about 93% of `ray.get` call sites
  resolve). A repo whose imports stay unresolved shows it as few
  relations, not as a failure.
- **scip-python module names follow the path from `--cwd`**: ray's
  `python/ray/_private/worker.py` is module `python.ray._private.worker`,
  while its code imports `ray._private.worker`. Inside the repo the ids
  match; another repo that imports `ray` makes `ray._private.worker` ids, so
  cross-repo stitching does not link the two. Changing it is an id rule
  (a `NORMALIZATION_VERSION` bump, §14.10).
- **Rust without a root `Cargo.toml`**: only the root is checked; a repo
  whose Cargo workspaces sit in subdirectories, or that has no Cargo at
  all, needs `ENGRAPH_BAZEL_SCIP_RUST_CMD`. A command built on `rules_rust`'s
  `rust-project.json` (`@rules_rust//tools/rust_analyzer:gen_rust_project`),
  which rust-analyzer accepts in place of Cargo, is the expected route; it
  is not tested.
- **Cross-repo moniker collisions**: Java first-party monikers carry a
  constant empty version (`semanticdb maven . . …`) — cross-commit
  stable but cross-repo collision-prone; `scip_loader::normalize_moniker`
  is a no-op today.

---

### 14.10 Stable symbol ids (plan 05)

A symbol id is the same on each computer and after each commit, and a
test shows when engraph or an indexer changes the ids of known symbols.

**Test suite.** `crates/engraph-codegraph/testdata/fixtures/<lang>/` holds
one small, dependency-free repo per indexer (Rust, Python, Go, TypeScript,
Java), each with 50+ symbols across three modules; `testdata/snapshots/
<lang>.json` records every defined non-local symbol (id, name, file path,
line range, `CALLS` callers and callees), the indexer version, and a hash
of the fixture sources; `testdata/scip/<lang>.scip` keeps the indexer's
blob with the machine paths normalized away and its set-like lists sorted
(`tests/common/mod.rs`). `tests/symbol_snapshots.rs` compares a live index
run of each fixture with its snapshot (skipping a fixture whose indexer,
build tool, or toolchain is absent, and printing a per-symbol diff with
both indexer versions on a mismatch), compares the prebuilt blob loaded
through the loader alone with the snapshot in every CI job, and regenerates
all of it with `ENGRAPH_UPDATE_SNAPSHOTS=1`. The `codegraph-live` CI job
pins the indexer versions the snapshots were made with. `testdata/` is a
name discovery prunes, so a dogfooded `engraph index .` never descends into
the fixture manifests.

**Rules.** `driver::python_project_name` gives scip-python `--project-name`
from `pyproject.toml` (`[project].name`, else `[tool.poetry].name`), not
the checkout directory's name. Without a name there it falls back to the
basename of the repo's **main worktree** (`utils::main_worktree`), so the
worktrees of one repo — `engraph/` and a `git worktree add ../elm` beside it —
write one id for a symbol instead of `scip-python python engraph …` and
`scip-python python elm …`. A project below the checkout root keeps its own
basename, which is already part of the repo (`services/api` is `api`
everywhere); only a project at the root took the name the user gave the
checkout. `scip_loader::normalize_moniker` applies, in
one pass over the parsed index before any row is written: the project tag
as version for a `semanticdb` id with the empty package name (Java package
symbols, otherwise one row for every repo with that package name), and the
pinned version `0.0.0` for every other `semanticdb`, `rust-analyzer`, and
`scip-typescript` id, dependencies included, so a release bump, the
machine's JDK major, or a differing dependency version never splits a
reference from its definition. scip-go and scip-python are pinned by their
drivers. A symbol defined in several documents (a Go package) records the
location of its lexicographically smallest document, not the last one the
indexer happened to write. `index_state.normalization` records the rule
version of each run, and `engraph index` names the projects indexed under
older rules and recommends a full `engraph index <repo>` of each (§12.1
v18).

### 14.11 Separate graphs per worktree (plan 10)

Several worktrees of one repo share one codegraph without overwriting each
other. The repo has a **base graph** — the rows a full index run wrote, owned
by a **base checkout** — and every other checkout has an **overlay**: rows for
the files whose content differs from the base commit. A lookup reads the
**view** of the checkout it runs in, the overlay over the base, so an agent in
a worktree sees its own branch and never another worktree's.

Nothing of engraph lives in the repo. The base is a *commit*, not a directory:
worktrees share one object store, so a checkout diffs its files against a base
commit on another branch without a copy of it on disk, and engraph writes no
refs, no checkouts and no commits (the plan's decision 3).

The pieces, each described where it belongs:

- **Where a run writes** — base or overlay, `--full` to move the base, the
  first run of a project claiming it: §8.0.1a.
- **Overlay index runs** — the narrowed indexer runs, the one loader with two
  destinations (`RowSink`), the `MAX_NARROW_RUNS` threshold: §8.0.1b.
- **The view** — temp views shadowing `entities`/`relations`, installed by the
  three read paths: §8.0.1c.
- **Staying current** — `overlay_state`, `divergence::overlay_stale`, the
  SessionStart refresh in every checkout, and pruning the overlay of a
  worktree git no longer lists: §8.0.1.
- **Tables** — `project_base` (v19), `overlay_files`/`overlay_entities`/
  `overlay_relations` (v20), `overlay_state` (v21): §12.1.

What makes it work is that a narrowed index run produces the *same symbol ids*
as a full one — verified per indexer for Go, Rust, TypeScript, Python and Java
— so overlay rows join base rows. The same requirement is why
`driver::python_project_name` takes its fallback from the repo's main worktree
(§14.8): two worktrees of one repo must spell a symbol the same way.

Known limits: a subtree indexed from prebuilt SCIP gets no overlay (engraph's
drivers need not reproduce that indexer's ids); an untracked file *removed*
after an overlay run is not noticed until the next change; and a base commit
`git gc` has pruned costs one full-repo overlay until the next base refresh.

## 15. Forward pointers

The roadmap (`docs/ROADMAP.md`, one plan per item in `docs/plans/`)
tracks features that aren't built, ranked by expected impact. The codegraph is shipped (target-level §14.8,
symbol-level §14.9, stable symbol ids §14.10, per-worktree graphs §14.11);
its open items there are the code-graph bugs of plan 01.
