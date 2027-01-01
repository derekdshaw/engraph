# Engraph

A Rust CLI that cuts Claude Code token usage by combining persistent session memory, scoped retrieval, deterministic compression of command output, and telemetry that measures the savings.

Engraph is local-first. Storage is one SQLite file at `~/.local/share/engraph/engraph.db` (override with `ENGRAPH_DB_PATH`). No daemon, no cloud service required.

For a deep walkthrough of the algorithms and internal architecture, see [`DETAILS.md`](DETAILS.md).

---

## Features

### Command output compression

`engraph run <cmd> [args...]` wraps a command, runs a per-command filter on its output, and emits the compressed result. The PreToolUse hook on Bash silently rewrites eligible commands through `engraph run` before they execute — Claude never sees the uncompressed output.

Recognized commands:

| Bucket | Commands |
|---|---|
| git | `log`, `diff`, `status`, `show` (all forms, incl. `--graph`, `--stat`, `--oneline`) |
| cargo | `test`, `build`, `check`, `clippy`, `doc`, `bench`, `audit`, `tree` |
| npm | `install` (+ `i`, `ci`), `test` (+ `t`) |
| Python | `pytest`, `pip install`, `pip list`, `uv install`/`sync`/`add` |
| Launchers | `uv run`, `python -m`, `python3 -m`, `npx`, `pnpm exec` — the launched command picks the filter (`uv run pytest` → pytest) |
| Lint | `ruff`, `mypy`, `eslint`, `tsc` |
| Go | `go test`, `go build`, `go vet`, `go mod tidy` |
| JS/TS extras | `yarn install`/`add`/`test`, `pnpm install`/`add`/`i`/`test`/`t`, `jest`/`vitest`/`mocha` |
| Containers | `docker ps`/`images`, `docker logs`, `docker compose ps`/`logs`, `kubectl get`/`logs`/`describe` |
| GitHub CLI | `gh pr`/`issue`/`repo` with `list` or `view` |
| Build systems | `make`, `mvn`, `gradle` (and `./gradlew`) |
| Search | `rg`, `grep` |
| Listings | `tree`, `fd`, `ls` |
| File reads | `cat`, `bat`, `less` (whole-file: head + elided middle + tail window when large); `head`, `tail` (user-windowed: comment-strip + blank-run collapse only) |

Every wrapped command's output is cleaned before its filter sees it: ANSI escapes are stripped (some tools color their output even into a pipe, and most filters key on line prefixes), and text a terminal would have overwritten — progress bars repositioned with `\r`, cursor movement, or line erase (`gradle --console=rich`, forced-color cargo and pip) — is dropped, keeping what a terminal shows at the end. For event-stream commands (tests, builds, lints, installs, logs), repeated log lines collapse to the first plus `[engraph: + N more lines like the one above]` — lines equal after their leading timestamp, or runs of 3+ identical lines in a row. Content commands (file reads, diffs, searches, listings) are never collapsed: every line is data. Unrecognized commands route through a generic fallback that collapses runs of identical lines and applies extractive ranking. Adding a new filter is a single function in `crates/engraph-compress/src/filters/` plus an arm in `filters::pick`.

File-read filters strip line comments by extension (Python `#`; Rust / Go / JS / TS / JSX / TSX `//`) and collapse runs of blank lines. Whole-file reads over ~500 lines get a head + elided-middle + tail window. If language stripping accidentally empties a non-empty input, the raw text is returned with a marker so Claude never sees a blank file by mistake.

The cargo test wrapper recognizes both libtest (`test foo ... ok` / `---- foo stdout ----`) and cargo-nextest (`PASS [   0.005s] pkg test`) output formats.

The pre-bash parser handles common command shapes that would otherwise misroute. Env prefixes like `FOO=bar cmd args` are peeled for classification and re-emitted ahead of `engraph run` so the assignment lands in the child's environment. A path-like command word (`/usr/bin/git`, `./gradlew`) classifies by its basename and stays verbatim in the wrapped command, so the binary the user named is the one that runs. Git's global options (`-C`, `-c`, `--git-dir=…`, `--work-tree=…`) are stripped before subcommand classification so `git -C /tmp status` routes to the `git status` filter. Heredocs (`cat <<'EOF' … EOF`), `sudo`, and `env <vars> cmd` pass through unmodified — rewriting them would corrupt the body or drop privileges.

### Session memory

`engraph ingest` ingests Claude Code's JSONL transcript files and Codex rollout files (`$CODEX_HOME/sessions`) into SQLite. Wired as a `SessionEnd` hook (Codex: `Stop`), it runs automatically when a session closes. Ingestion is incremental — it tracks file offsets and handles log rotation and truncation correctly.

`engraph recall <query>` retrieves relevant messages and context items using FTS5 full-text search. Results are scoped by working directory so queries in one project don't surface noise from another.

### SessionStart context injection

`engraph hook session-start` injects prior project context as `additionalContext` at the start of each Claude session: stored do-not-repeat rules, open bugs, a one-line summary of the last session (full digest via `engraph resume`), recent decisions, and budget status (rules, bugs, and decisions each capped at the 5 most-recent entries). It also performs a best-effort catch-up ingest of the project's transcripts first, so sessions that closed without a clean `SessionEnd` are still captured (incremental and idempotent via `ingestion_log` offsets). Empty briefs cost zero tokens. The cap is 2KB to keep the per-session opening cost predictable.

It also keeps the code graph fresh: for a repo that has been indexed before, and only from the repo's main worktree, the hook starts `engraph index --if-changed <cwd>` as a detached background process and returns immediately. That run re-indexes only the recorded parts of the repo whose files changed since their index commit (see [Structure-aware code indexing](#structure-aware-code-indexing)); a repo that was never indexed is left alone, so the first `engraph index` is always an explicit choice. Its output goes to `auto-index.log` in the engraph data directory (next to `engraph.db`; `ENGRAPH_DB_PATH` moves it too), one dated `=== … engraph index --if-changed --auto <cwd>` header per run followed by that run's lines. Each automatic run records one `index` telemetry event with filter `auto` (a hand-run `--if-changed` records `if_changed`), whatever its outcome; `index` rows never count toward savings. Set `ENGRAPH_AUTO_INDEX=0` to turn the refresh off.

### Structure-aware code indexing

`engraph index <repo>` runs a per-language SCIP indexer, decodes the resulting `index.scip`, and populates the `entities` and `relations` tables with symbols, calls, references, imports, and inheritance edges. When a repo's root advertises multiple build manifests (e.g. `pyproject.toml` + `tsconfig.json` for a Python+TypeScript project, or `pyproject.toml` + `pom.xml` for a Python+Java mono-service), every matching driver runs and their SCIP outputs are merged into one index. Per-driver failures are surfaced as warnings; the load proceeds with whatever succeeded. `--lang <name>` or `--scip <path>` pin to a single source as before. `--scip-manifest <file>` ingests externally-produced SCIP files (tab-separated `<repo-relative-root>` + `<scip-file>` lines), rebasing each to repo-root and merging them into one load — for orchestrators that build SCIP per language or module out-of-band.

`engraph index --if-changed` refreshes an existing index incrementally: every `index_state` row (the whole repo, or a sub-project indexed on its own) is checked with `git diff --quiet <indexed-commit> -- <subtree>` — and, since `git diff` never sees untracked files, a clean subtree is also checked for untracked files newer than its recorded index time, counting only files with an extension the subtree's indexers read — and only the rows that differ are re-indexed, each at its own directory. Each subtree is re-indexed the way it was first indexed (a `--lang` pin and `--bazel-symbols` are repeated); a subtree indexed from prebuilt SCIP (`--scip`, `--scip-manifest`) is skipped, since only its producer can rebuild it. A repo with no recorded index is skipped, so automatic refreshes only begin after one manual `engraph index`. The SessionStart hook runs this detached when a session starts in any checkout of the repo. In the base checkout it refreshes the base graph; in any other worktree it brings that worktree's **overlay** up to date — the rows for the files that differ from the base commit — so a session in one worktree never replaces the graph the others read, and only what changed is indexed.

Index runs are serialized per project with an OS file lock on `locks/index-<hash>.lock` in the data directory (next to the database). While another run holds it, an explicit `engraph index` of that project waits for it, and `--if-changed` skips. The OS releases the lock when the holding process ends, even if it is killed, so a dead run never blocks the next one.

`engraph subgraph <symbol>` returns a 2-hop markdown neighborhood — typically orders of magnitude smaller than the file-read-and-grep loop Claude would otherwise run to answer "what calls `processOrder`."

**Supported languages:**

| Driver | Detected by | Upstream indexer |
|---|---|---|
| `rust-analyzer` | `Cargo.toml` | `rust-analyzer` (rustup component) |
| `scip-python` | `pyproject.toml` / `setup.py` | `@sourcegraph/scip-python` (npm) |
| `scip-go` | `go.mod` / `go.work` | `github.com/scip-code/scip-go/cmd/scip-go` (go install) |
| `scip-typescript` | `package.json` + `tsconfig.json` | `@sourcegraph/scip-typescript` (npm) |
| `scip-java` | `pom.xml` / `build.gradle*` / `build.sbt` / `build.sc` | `scip-java` via Coursier (`cs install --contrib scip-java`) |

**Node heap:** scip-python and scip-typescript are Node programs, and Node's default heap (about 4 GB) runs out on a large repo (ray, 5,100 Python files), so engraph gives them a 12 GB heap ceiling through `NODE_OPTIONS` — for a plain `engraph index` and for `--bazel-symbols` alike. It is a ceiling, not a reservation: Node only grows to what the repo needs. Set **`ENGRAPH_NODE_HEAP_MB`** to change it. Your other `NODE_OPTIONS` flags stay, and a `--max-old-space-size` you already set there wins over the default.

**Go build tags and tests:** scip-go indexes one build configuration, so a file behind a `//go:build` line that the build does not meet is not in the code graph. `engraph index --go-tags integration,e2e` gives scip-go those tags (through `GOFLAGS`, keeping your other Go flags), and `--if-changed` repeats them. `GOOS` / `GOARCH` in the environment of the run select the platform files the same way. The Bazel Go pass skips `_test.go` files, so one module with unresolved test-only dependencies does not lose its library symbols; `--go-tests` indexes them too. The standalone Go driver always indexes tests.

`scripts/install-scip-indexers.sh` is an idempotent installer for all five upstream indexers with per-toolchain prerequisite checks.

**Cross-repo stitching:** `engraph index --workspace <dir>` indexes every sub-repo with a recognized build manifest in one pass — immediate children only, or add **`--recursive`** to discover projects at any depth (nested and mixed-language modules, e.g. a `go/` submodule inside a Rust crate) down to `--max-depth` levels (default 16), stopping at Bazel roots. Both modes skip hidden dirs and build/dep dirs (`node_modules`, `target`, …), and directories that `.gitignore` (inside a git repo), `.ignore`, `.git/info/exclude`, or your global git excludes name, except a directory that is its own git repo. A nested git repo is always its own project. `--include <glob>` (repeatable, with either mode) keeps only the discovered projects whose path below the workspace root matches: `*` stays within one level, `**` crosses levels, a glob matches only the path it names (`svc/a/**` leaves out `svc/a` itself), and `.` is the root. `--exclude <glob>` drops the projects it matches, with the same rules; when both match a project, `--exclude` wins and engraph prints a warning. With `--dry-run`, the output lists each directory that explains the result, with its cause: projects, workspace members (and the project they belong to), Bazel roots, ignored directories, directories beyond `--max-depth`, and projects that `--include` or `--exclude` dropped. Because `entities.id` is the SCIP moniker, cross-repo references collapse onto the same row automatically. `engraph subgraph app_caller` surfaces calls into a dependency library with a `repo:<name>` annotation on the location:

```text
**Calls**: `lib_foo` (repo:lib_a :: src/lib.rs:1)
```

**Bazel monorepos:** `engraph index` on a directory containing `WORKSPACE`, `WORKSPACE.bazel`, or `MODULE.bazel` runs `bazel query --output=streamed_jsonproto 'kind(rule, //...)'` and writes one `bazel_target` entity per rule target plus `BAZEL_DEPENDS_ON` edges. No build runs. Fast and deterministic.

`engraph index --bazel-symbols` adds symbol-level indexing on top of the target-level pass. **Defaults: on for `--workspace` runs** (a workspace index is already a one-time commitment, and the symbol pass is the only path to function-level data inside Bazel), **off for single-repo `engraph index <repo>`** (the target-level Bazel pass is fast and deterministic by itself). Use `--no-bazel-symbols` to disable inside a workspace run. Each language is driven the way that actually works on real Bazel monorepos:

- **Go** — *delegated when configured.* If **`ENGRAPH_BAZEL_SCIP_GO_CMD`** is set, engraph runs it as `<cmd> <repo> <out.scip>` and merges the SCIP it writes (the same contract as Java) — the only way to reach gazelle-managed `go_library` targets that have no `go.mod` (scip-go needs a module root *and* Bazel-resolved deps, both repo-specific). A ready-made best-effort driver ships as **`docs/examples/scip-go-bazel-index.sh`** (scope module roots with `ENGRAPH_BAZEL_SCIP_GO_ROOTS`). Unset → the native multi-module pass: enumerate every `go.mod` under the workspace, run `scip-go` per module, rebase paths to repo-root, and merge — its `symbol[go]: indexed N go.mod modules of M go targets` line makes that pass's coverage gap visible (`go_library` targets without a `go.mod` are unreachable by the native pass).
- **Java** — *delegated*. A Java SCIP build is too repo-specific to bake in (a Bazel SemanticDB aspect, Maven, Gradle, and custom annotation-processor toolchains all differ), so engraph runs the command named by **`ENGRAPH_BAZEL_SCIP_JAVA_CMD`** as `<cmd> <repo> <out.scip>` and merges the SCIP it writes; unset reports `skipped (2 targets, set ENGRAPH_BAZEL_SCIP_JAVA_CMD to index them)`, or `skipped (no targets in this workspace)` when the workspace has no Java; set with none of the `java_library`/`java_binary`/`java_test` targets engraph counts, it reports `skipped (no java_library, java_binary, java_test targets; ENGRAPH_BAZEL_SCIP_JAVA_CMD not run)` — the count gates the command either way. A ready-made Bazel driver — the scip-java SemanticDB aspect patched for Bazel 8 + custom annotation-processor toolchains — ships as **`docs/examples/scip-java-bazel-index.sh`**. Point the env var at it (optionally scope with `ENGRAPH_BAZEL_SCIP_JAVA_TARGETS`, default first-party Java roots):

  ```sh
  export ENGRAPH_BAZEL_SCIP_JAVA_CMD="$PWD/docs/examples/scip-java-bazel-index.sh"
  export ENGRAPH_BAZEL_SCIP_JAVA_TARGETS='//src/java/...'   # optional; scope to your repo's first-party Java roots
  engraph index --bazel-symbols ~/src/monorepo
  ```

  Any other Java build system plugs in by pointing the same env var at its own SCIP-producing command — engraph stays build-system-agnostic.
- **Rust** — *delegated when configured.* If **`ENGRAPH_BAZEL_SCIP_RUST_CMD`** is set, engraph runs it as `<cmd> <repo> <out.scip>` (the Java contract). Unset → `rust-analyzer scip` on the root `Cargo.toml`, as the standalone driver runs it. engraph counts `rust_library`, `rust_binary`, `rust_test`, `rust_proc_macro`, `rust_library_group`, and `rust_prost_library` targets (not toolchain rules); with targets but no root `Cargo.toml` it reports `skipped (N targets, set ENGRAPH_BAZEL_SCIP_RUST_CMD to index them)` and does not start rust-analyzer.
- **TypeScript and JavaScript** (reported as `symbol[ts]`) — *delegated when configured.* engraph counts `ts_project`, `ts_library`, `js_library`, `js_binary`, and `js_test` targets — scip-typescript indexes JavaScript too — but not the `node_modules` link targets rules_js makes for third-party npm packages, so a repo that uses rules_js only for a tool is not a TS repo. If **`ENGRAPH_BAZEL_SCIP_TS_CMD`** is set, engraph runs it as `<cmd> <repo> <out.scip>` (the Java contract). Unset → `scip-typescript index --infer-tsconfig` at the workspace root, with `--pnpm-workspaces` / `--yarn-workspaces` as the standalone driver gives them, when the root has a `node_modules`. `rules_js` makes `node_modules` under `bazel-bin` during a build, not at the root, so without one engraph reports `skipped (N targets, set ENGRAPH_BAZEL_SCIP_TS_CMD to index them)` and does not start scip-typescript. A ready-made driver ships as **`docs/examples/scip-typescript-bazel-index.sh`**: it installs the packages with the package manager of the lock file (`pnpm`, `yarn`, or `npm ci`), which writes `node_modules` into the repo, and then runs the same command. For pnpm, when the pnpm on `PATH` cannot read the lockfile version, it stops and names the fixes (upgrade the lockfile with `pnpm install --lockfile-only`, or put the pnpm that writes that version on `PATH`); when the lockfile is out of date with a `package.json` it installs with `--no-frozen-lockfile` and restores the lockfile after. It then runs a second scip-typescript pass over exactly the `.js`/`.jsx` files no project's tsconfig covers (a tsconfig without `allowJs` skips them), and removes the `tsconfig.json` files `--infer-tsconfig` writes into the repo — the native pass removes those too, but indexes TypeScript only:

  ```sh
  export ENGRAPH_BAZEL_SCIP_TS_CMD="$PWD/docs/examples/scip-typescript-bazel-index.sh"
  engraph index --bazel-symbols ~/src/monorepo
  ```
- **Python** — runs scip-python against the workspace root (best-effort; `rules_python` venv resolution is not built — ray did not need it). The Node heap ceiling (**Node heap**, above) applies.

### Hybrid retrieval

When built with `--features embeddings`, `engraph recall --hybrid <query>` combines lexical search (BM25 via FTS5) and semantic search (cosine similarity over locally-computed embeddings) using Reciprocal Rank Fusion.

Lexical-only retrieval misses synonyms; semantic-only retrieval misses exact identifier matches. RRF combines ranks rather than scores, so the two signals are scale-independent and composable:

```
rrf_score(d) = w_lex / (k + lex_rank(d))
             + w_sem / (k + sem_rank(d))
             + w_rec / (k + rec_rank(d))   # recency tiebreaker
```

Constants: `K_RRF = 60.0` (standard RRF paper value), `W_LEXICAL = W_SEMANTIC = 1.0`, `W_RECENCY = 0.5` (freshness as tiebreaker, not primary signal).

To make Claude actually reach for `--hybrid`, import the embeddings variant of the memory-guidance file (`docs/engraph-embeddings.md`) instead of `docs/engraph.md` — see [Install](#from-a-release-archive-recommended). Keep embeddings fresh with `engraph reindex-embeddings` (new transcripts are ingested at `SessionEnd` but not auto-embedded); the bundled [`engraph-refresh` skill](#claude-code-skill-engraph-refresh) wraps this.

### Token savings telemetry

Every compression, retrieval, and wrapped-command invocation writes a row to `events`. `engraph gain` prints a savings summary, a three-bucket "by source" breakdown, and a per-feature table (all with a Save% column):

```
== engraph gain ==
commands : 93
input_tk : 37323
output_tk: 22570
saved_tk : 14753
save%    : 39.5

by source
source        count   input_tk  output_tk   saved_tk   share  save%
command          91      31444      22073       9371   63.5%   29.8
codegraph         2       5879        497       5382   36.5%   91.5
kind         feature         count   input_tk  output_tk   saved_tk  save%
retrieve     subgraph            2       5879        497       5382   91.5
wrapped_cmd  output_filter      90      31090      22073       9017   29.0
TOTAL_SAVED                                                   14753
```

Savings come from three sources, partitioned by the `by source` table: **command** output compression (`wrapped_cmd`), **codegraph** retrieval (`subgraph` replacing a file-read+grep loop), and **memory** (message compression by the `compress-existing` sweep). Save% is computed only over these savings-bearing rows; rows where input/output carry no savings semantic — `recall`, `hook`, and `index` (which records millions of input tokens against 0 output) — show `-` and never inflate the totals. Flags add detail without changing the underlying numbers:

| Flag | Report |
|---|---|
| `--by-filter` | itemized breakdown across **all** sources — commands by name (`rg`, `git_log`), plus `subgraph` and `compress_*` rows; its TOTAL matches the summary |
| `--by-project` / `--by-session` | savings scoped via the `sessions` join |
| `--daily` / `--weekly` / `--monthly` / `--all` | time-bucketed breakdowns |
| `--graph` | horizontal bar chart of saved tokens/day over the last 30 days |
| `--history [N]` | the most recent N savings events |
| `--reads` | tokens of all file reads, of repeats (a range of a file that the session read before), and of new ranges (another range of such a file) (not savings; included in `--all`) |
| `--index` | index runs per type (`auto`, `if_changed`, `workspace`, driver name): runs that produced SCIP, their total and mean time, SCIP bytes, and no-op runs (not savings; included in `--all`) |
| `--format text\|json\|csv` (or `--json`) | machine-readable export |

The same telemetry can be exported to an OpenTelemetry collector (OTLP/gRPC) for
dashboards — off by default, behind the `otel` build feature and `ENGRAPH_OTEL`.
See [docs/opentelemetry.md](docs/opentelemetry.md), which covers enabling it and
the required collector `deltatocumulative` config.

---

## Install

Engraph builds and runs on Linux, macOS, and Windows.

### From a release archive (recommended)

Pre-built archives are attached to each GitHub Release. Each archive contains `engraph` (or `engraph.exe`), the README, and platform-specific install scripts.

**Targets:** `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-apple-darwin`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`.

```bash
# macOS / Linux
tar -xzf engraph-<version>-<target>.tar.gz
cd engraph-<version>-<target>
./install.sh
```

```powershell
# Windows
Expand-Archive engraph-<version>-x86_64-pc-windows-msvc.zip
cd engraph-<version>-x86_64-pc-windows-msvc
.\install.ps1
```

The install script places the binary under a per-user prefix, merges the `SessionStart`, `PreToolUse(Bash, Grep)`, `PostToolUse(Read, Bash)`, and `SessionEnd` hooks into `~/.claude/settings.json`, and merges Codex `SessionStart`/`Stop` hooks into `$CODEX_HOME/hooks.json` (default `~/.codex/hooks.json`). When it finds Pi, it also installs the [Pi extension](#wire-into-pi). It also installs the memory-capture guidance (`docs/engraph.md` → `~/.claude/engraph.md`, imported via `@engraph.md` in your `CLAUDE.md`), offers to install the [`engraph-refresh` skill](#claude-code-skill-engraph-refresh), and offers to run the SCIP-indexer installer. Re-running replaces existing entries in-place rather than duplicating them. If one of these JSON files is malformed, the script reports it and stops before it changes anything.

If you build with `--features embeddings`, swap the memory-guidance import to the embeddings variant — `docs/engraph-embeddings.md`, a superset of `docs/engraph.md` that adds a *Semantic recall* section steering Claude to prefer `engraph recall --hybrid` for conversation memory. Copy it to `~/.claude/engraph-embeddings.md` and import `@engraph-embeddings.md` (instead of `@engraph.md`) in your `CLAUDE.md`. Use exactly one of the two. When you run the install script again, it keeps that import and refreshes the file.

### From source

```bash
git clone <repo>
cd engraph
cargo build --release                       # default: lexical retrieval only
cargo build --release --features embeddings # opt-in: semantic retrieval (~150MB ONNX runtime + model)
cargo build --release --features otel       # opt-in: OTLP/gRPC metrics export (see docs/opentelemetry.md)

# Install the binary:
install -m 0755 target/release/engraph ~/.local/bin/engraph

# Or use the bundled installer (falls back to ./target/release/):
./scripts/install.sh
```

---

## Wire into Claude Code

Add to `~/.claude/settings.json`:

```jsonc
{
  "hooks": {
    "SessionStart": [
      { "matcher": "", "hooks": [{ "type": "command", "command": "engraph hook session-start" }] }
    ],
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [{ "type": "command", "command": "engraph hook pre-bash" }] },
      { "matcher": "Grep", "hooks": [{ "type": "command", "command": "engraph hook pre-grep" }] }
    ],
    "PostToolUse": [
      { "matcher": "Read", "hooks": [{ "type": "command", "command": "engraph hook post-read" }] },
      { "matcher": "Bash", "hooks": [{ "type": "command", "command": "engraph hook post-bash" }] }
    ],
    "SessionEnd": [
      { "matcher": "", "hooks": [{ "type": "command", "command": "engraph hook session-end" }] }
    ]
  }
}
```

The install script does this automatically.

### How `pre-bash` rewrites commands

The PreToolUse hook uses Claude Code's `hookSpecificOutput.updatedInput` to silently rewrite eligible commands through `engraph run` before they execute. When Claude tries `git log -n 5`, the hook returns:

```json
{
  "hookSpecificOutput": {
    "hookEventName": "PreToolUse",
    "permissionDecision": "allow",
    "updatedInput": { "command": "engraph run git log -n 5" }
  }
}
```

Claude Code substitutes the rewritten command before running it. The rewrite is invisible to Claude's reasoning loop: the transcript keeps the command Claude wrote, and its result is the compressed output. PostToolUse hooks cannot replace tool results (only append), so this PreToolUse-rewrite pattern is the only path to transparent compression inside Claude Code.

Display-sink pipelines (`git log | head`, `git diff | less`) are rewritten by wrapping the producer and keeping the pipe intact, so the window command still sees compressed output. Env-prefixed forms (`FOO=bar git log`) are peeled and re-emitted ahead of `engraph run`. A command list (`cd /tmp && git log`, `a; b`, one command per line) is rewritten command by command: each command that has a filter is wrapped in place, and the rest of the list, its operators included, stays as written. `engraph run` exits with the wrapped command's code, so `&&` and `||` branch the same way. A command with a redirect or a byte-consuming pipe (`git log | grep x`) is left unwrapped, and a list with a group, subshell, loop, conditional, background job, or command substitution passes through unmodified. Quoted args with spaces or shell metacharacters are preserved correctly through `shell-words` quoting.

### How `pre-grep` redirects symbol lookups

After `engraph index .` populates the codegraph, the PreToolUse hook on Grep watches for symbol-shaped patterns (a bareword like `parse`, or `parse(`, `fn parse`, or a path like `Foo::new` / `Foo#new` / `Foo.new`; identifiers ≥ 3 characters) that resolve to **1–8 entities** by `name` or moniker — a path is matched as a whole against the qualified name first (`Foo.new`), so it finds one symbol even when bare `new` has dozens. On a hit, it returns `permissionDecision: "deny"` with a message pointing Claude at `engraph subgraph <symbol>` — typically orders of magnitude smaller than the file-read-and-grep loop Claude would otherwise run.

The gate is deliberately narrow:

| Pattern | Resolves to | Decision |
|---|---|---|
| `processOrder` | 1 entity | deny + suggest `engraph subgraph processOrder` |
| `parse` | 12 entities | passthrough (ambiguous; subgraph would emit a disambiguation block) |
| `Config::new` (or `Config#new`, `Config.new`) | 1 entity by qualified name, although `new` alone has 12 | deny + suggest `engraph subgraph Config::new` |
| `unindexed_helper` | 0 entities | passthrough (not in graph) |
| `process.*` | — | passthrough (regex metachar) |
| `id` | — | passthrough (too short) |
| `processOrder`, its file changed in this checkout since the index | 1 entity | passthrough (the graph shows the indexed version, not this branch's) |

The same redirect fires for `rg <symbol>` and `grep <symbol>` invoked via the Bash tool — checked inside `pre-bash` before the compression rewrite, so subgraph wins over `engraph run rg <symbol>` when both apply.

Every lookup reads the view of the checkout it runs in: the base graph with that checkout's overlay over it, so an agent in a worktree sees its own branch's code and not another worktree's. `engraph subgraph` prints one note when the graph is behind the checkout — an index run for it has not landed yet.

When Claude wants the raw grep anyway (e.g. to search for a literal occurrence in comments), adding a regex metachar like `\b` bypasses the redirect.

### How `post-read` enriches Read results

PostToolUse(Read) appends a brief listing of indexed symbols in the just-read file as `hookSpecificOutput.additionalContext` — name, line range, and signature for up to 30 entities (local variables and parameters are left out; local functions stay). Often answers "what's in this file" without a follow-up grep or subgraph call. Silent passthrough for files that aren't in the graph; the augment never displaces or rewrites the actual Read output.

### How `post-bash` measures coverage

PostToolUse(Bash) records the token size of every Bash call's output, wrapped by `engraph run` or not, as a `hook` / `bash_output` row in `engraph gain`. Next to the `wrapped_cmd` rows it shows how much of the Bash output engraph's filters see. A detached child counts the tokens, so the hook returns at once, and it adds nothing to the conversation. It is not a saving, so gain's totals do not change.

The pre-bash hook also counts Python heredoc scripts that read a file and write it back (`hook` / `python_edit`), edits the Edit tool would make. They run unchanged.

## Wire into Codex

Add to `$CODEX_HOME/hooks.json` (default `~/.codex/hooks.json`):

```jsonc
{
  "hooks": {
    "SessionStart": [
      { "matcher": "", "hooks": [{ "type": "command", "command": "engraph hook session-start --client codex" }] }
    ],
    "Stop": [
      { "hooks": [{ "type": "command", "command": "engraph hook session-end" }] }
    ]
  }
}
```

The install script does this automatically.

## Wire into Pi

[Pi](https://github.com/earendil-works/pi) has no hooks file, so engraph ships an extension, [`integrations/pi/engraph.ts`](integrations/pi/engraph.ts), that calls the same hooks:

| Pi event | engraph hook | Effect |
|---|---|---|
| `tool_call` (`bash`) | `pre-bash` | compresses the command's output, or redirects a symbol search to `engraph subgraph` |
| `tool_result` (`read`) | `post-read` | appends the file's indexed symbols |
| `tool_result` (`bash`) | `post-bash` | counts output tokens in the background |
| `before_agent_start` | `session-start` | adds the project brief, once per session |
| `session_shutdown` | `session-end` | ingests the conversation |

The install script copies it to `~/.pi/agent/extensions/engraph.ts` (or under `$PI_CODING_AGENT_DIR`) when that agent directory exists or `pi` is on `PATH`. Use `--pi` / `--no-pi` (`-Pi` / `-NoPi` on Windows) to decide yourself. To install it by hand, copy the file there. `engraph` must be on `PATH`. Run `/reload` in open Pi sessions.

- With [`pi-claude-bridge`](https://github.com/elidickinson/pi-claude-bridge), Claude Code runs the session hooks of `~/.claude/settings.json` itself, so the extension leaves those two to it. The tool hooks stay active, because Pi runs the tools.
- If `engraph` is missing or fails, commands and reads run unchanged.
- Sessions started with `--no-session` are not ingested. The optional `powershell` tool is not covered.

---

## Claude Code skill: `engraph-refresh`

A bundled skill that brings engraph's local indexes up to date after a work session. The source lives at [`skills/engraph-refresh/SKILL.md`](skills/engraph-refresh/SKILL.md); the installer offers (opt-in, like the SCIP installer) to copy it to `~/.claude/skills/engraph-refresh/`. If it installed the Pi extension, it also copies the skill to `~/.pi/agent/skills/engraph-refresh/`, unless Pi's `settings.json` already lists `~/.claude/skills` under `skills`. Invoke it from Claude Code (in Pi, `/skill:engraph-refresh`):

| Invocation | What it does |
|---|---|
| `/engraph-refresh` | Re-embeds new conversation messages (`engraph reindex-embeddings`; incremental + idempotent). This is how semantic recall stays current — transcripts are ingested at `SessionEnd` but not auto-embedded. |
| `/engraph-refresh index` (or `all` / `code` / `scip`) | Additionally rebuilds the code graph for the current repo (`engraph index .`). |

The code-graph step is opt-in: a bare invocation only touches embeddings. The reindex step needs an embeddings build (see [Feature flags](#feature-flags)); on a lean binary the skill reports that and stops rather than failing silently.

---

## Usage

```bash
# Index a repo (auto-detects language)
engraph index .
# indexed /home/me/project (2416 entities, 1236 relations, 14s, driver=rust-analyzer)

# Index one sub-project of a monorepo (refreshes just that directory of the repo's index)
engraph index services/svc-a

# Re-index only the recorded parts of the repo whose files changed since they
# were indexed (what the SessionStart hook runs in the background); no-op on a
# never-indexed repo. --dry-run lists what would be re-indexed.
engraph index --if-changed

# Index a workspace (separate repos get their own index; sub-projects of
# one repo merge into its index)
engraph index --workspace /path/to/monorepo

# Query the code graph
engraph subgraph run_migrations
```

````markdown
## Symbol `run_migrations` (defined in crates/engraph-core/src/schema.rs:359)
```
pub fn run_migrations(conn: &mut Connection) -> Result<()>
```
**Calls**: `run_migrations_to` (crates/engraph-core/src/schema.rs:365)
**Called by**: `migrations_apply_idempotently` (crates/engraph-core/src/schema.rs:402, 404), `open_pool` (crates/engraph-core/src/db.rs:81)
**Sibling symbols** (same file): `current_version`, `run_migrations_to`, `check_drift`
````

**Calls** and **References** give where each target is defined. **Called by** gives the lines of the calls themselves, so they match a search for the symbol; a caller that calls twice shows both lines, and a caller defined in several files (a Go package) shows its definition. The sibling list is the symbols defined nearest the symbol, in line order, without local variables and parameters.

```bash
# JSON output for programmatic use
engraph subgraph run_migrations --json

# Recall from session memory
engraph recall "auth flow"
engraph recall --hybrid "auth flow"    # requires --features embeddings

# Print the last session's digest (each prompt + its final reply, verbatim)
engraph resume

# Ingest a transcript file (one path, or - for stdin)
engraph ingest ~/.claude/projects/<project>/<session>.jsonl

# Compress existing stored messages
engraph compress-existing

# Token savings report
engraph gain                       # summary + per-feature table
engraph gain --by-filter           # per-command breakdown
engraph gain --daily               # (or --weekly / --monthly / --all)
engraph gain --graph               # ASCII saved-tokens/day chart
engraph gain --reads               # file-read tokens, and the share of repeat reads
engraph gain --index               # index runs per type: count, time, SCIP bytes, no-op runs
engraph gain --all --format json   # machine-readable export (--json still works)

# Per-session token budget (--session-id is required)
engraph budget status --session-id <id>
engraph budget set --session-id <id> --soft 80000 --hard 120000

# Run a command through a filter directly
engraph run git log -n 20
engraph run cargo test

# Embeddings (requires --features embeddings)
engraph init-embeddings          # download model (~130MB) to ~/.cache/engraph/fastembed
                                 # (override with ENGRAPH_EMBED_CACHE); shared by all projects
engraph reindex-embeddings       # embed all stored messages
```

### Symbol names and qualified lookups

Symbols are named by their last SCIP descriptor, so a Rust or Python type is `Config` (not `Config#`) and a method is `full_path_base`. Each symbol also has a qualified name — the descriptors after the namespace, joined with `.` — and `engraph subgraph` (like the grep redirect) accepts it in any of the usual spellings: `Config::full_path_base`, `Config#full_path_base`, and `Config.full_path_base` find the same symbol. Use the qualified form when a bare name such as `new` is shared by many types. A path that includes the module (`config::Config::new`, or a Java fully qualified name) also works: it matches the longest suffix that is a qualified name, so `divergence::in_linked_worktree` finds the free function and `com.example.Config` the class.

After an upgrade to schema 12, the next session start re-indexes each repo that has an automatic refresh, which writes the new names; until then, greps in that repo pass through to grep. In a linked worktree or a bare-repo layout, run `engraph index .` by hand.

### Subgraph disambiguation

Ambiguous symbol names return a disambiguation block listing each match by qualified name and location rather than a best-guess pick — symbols of the current project first, then files that are not tests, then types before members:

```
## Multiple matches
- `Config.new` (src/config.rs:20)
- `Widget.new` (src/widget.rs:3)
- `Fake.new` (tests/fake.rs:1)
```

Any line's qualified name is itself a valid `engraph subgraph` argument.

---

## Build and test

```bash
# Default build
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all --check

# With embeddings
cargo build --release --features embeddings
cargo test --features embeddings
cargo clippy --all-targets --features embeddings -- -D warnings

# With OTel export
cargo build --release --features otel
cargo test --features otel
cargo clippy --all-targets --features otel -- -D warnings
```

GitHub Actions (`.github/workflows/ci.yml`) runs `cargo build`, `cargo test`, `cargo clippy`, and `cargo fmt --check` on `ubuntu-latest`, `macos-latest`, and `windows-latest` for every push and pull request. On pushes to `main`, a separate job detects a workspace version bump, pushes the tag, fans out a build matrix across the five release targets, and publishes the archives to a GitHub Release.

### Test coverage

Key test locations:

| What's tested | Location |
|---|---|
| Per-filter compression ratios | `engraph-compress/tests/filter_ratios.rs` |
| Golden snapshot output (git log, cargo check, cargo test) | `engraph-compress/tests/golden_fixtures.rs` |
| Compress idempotency (fixed-point property) | `engraph-compress/src/lib.rs` |
| Pre-bash hook branches (rewrite, deny, passthrough, parser shapes) | `engraph-cli/tests/pre_bash_hook.rs` |
| Pre-grep subgraph redirect gate | `engraph-cli/tests/pre_grep_hook.rs` |
| Indexed commit + branch-divergence redirect/subgraph | `engraph-cli/tests/index_divergence.rs` |
| `index --if-changed` subtree selection, index-mode replay, SessionStart refresh gates (indexed before, main worktree, opt-out) | `engraph-cli/tests/index_if_changed.rs` |
| Per-project index lock: exclusion, release on success/failure, explicit runs wait, leftover files don't block | `engraph-codegraph/src/lock.rs`, `engraph-cli/tests/index_lock.rs` |
| Post-read augment shape and passthrough on unindexed files | `engraph-cli/tests/post_read_hook.rs` |
| Read-bucket filter (cat/head/tail) per-language strip + windowing | `engraph-compress/tests/read_filter.rs` |
| SessionStart brief content and size cap | `engraph-cli/tests/session_start_hook.rs` |
| `engraph run` budget tracking and stdin inheritance | `engraph-cli/tests/run_budget.rs` |
| Ingest: rotation/truncation replay, partial-line handling, sidechain skip | `engraph-ingest/src/lib.rs` |
| FTS retention through compress-existing sweep | `engraph-ingest/src/lib.rs` |
| Recall, scope restriction, KG entity search | `engraph-ingest/tests/ingest_retrieve_roundtrip.rs` |
| Hybrid RRF reordering, recency tiebreak, missing embeddings | `engraph-retrieve/tests/hybrid_path.rs` |
| SCIP loader: entities, edges, idempotency, project scoping | `engraph-codegraph/tests/loader_unit.rs` |
| Subgraph markdown shape, disambiguation, byte-cap truncation | `engraph-codegraph/src/subgraph.rs` |
| Driver file-probe detection (one per build system) | `engraph-codegraph/tests/drivers_detect.rs` |
| Driver live end-to-end (soft-skips when indexer absent) | `engraph-codegraph/tests/drivers_live.rs` |
| Cross-repo workspace discovery and CALLS edge annotation | `engraph-codegraph/tests/workspace_cross_repo.rs` |
| Bazel target-level index and re-index idempotency | `engraph-codegraph/tests/bazel_live.rs` |
| Bazel symbol pass runs with Java delegated (gated behind env var) | `engraph-codegraph/tests/bazel_symbols_live.rs` |

---

## Crate layout

```
crates/
├── engraph-core/          # schema, db pool, telemetry, budget, tokens, embedding trait
├── engraph-compress/      # compressor + per-command output filters
├── engraph-retrieve/      # FTS, scoping, knowledge graph, hybrid retrieval (feature-gated)
├── engraph-ingest/        # JSONL → SQLite with rotation guard and compress sweep
├── engraph-codegraph/     # SCIP indexer drivers, loader, subgraph queries
└── engraph-cli/           # the `engraph` binary
```

The dependency graph is strictly layered: `engraph-cli` consumes everything; `engraph-core` has no dependencies on the other engraph crates.

---

## Storage

One SQLite database, WAL mode. Schema migrations are versioned and applied automatically on open; a binary built against an older schema version refuses to run against a newer database.

| Table | Purpose |
|---|---|
| `sessions`, `messages` | Session-state snapshot from JSONL ingestion |
| `scopes`, `scope_members` | Hierarchical scoping (project / topic / time-window) |
| `context_items`, `bugs`, `do_not_repeat` | Curated decisions and rules |
| `entities`, `relations` | Knowledge graph; codegraph stores symbols here with `name`, `qualified_name`, `file_path`, `line_range`, `signature`, and the `scheme` of the indexer; SCIP local symbols get an id per project and file (`local 3@<project tag>:src/a.rs`) |
| `messages_fts`, `context_items_fts` | FTS5 virtual tables auto-synced via triggers |
| `embeddings` | Vector store (populated only with `--features embeddings`) |
| `events`, `session_budget` | Telemetry and per-session token budget |
| `ingestion_log` | JSONL ingest offsets and rotation fingerprint |

Useful queries:

```bash
engraph gain --json
```

```sql
-- Largest single compressions in the last day:
SELECT kind, feature, filter_id, input_tokens, output_tokens, ts
FROM events
WHERE kind = 'compress' AND ts > datetime('now', '-1 day')
ORDER BY (input_tokens - output_tokens) DESC LIMIT 20;

-- Per-filter compression ratio:
SELECT filter_id, AVG(1.0 * output_tokens / NULLIF(input_tokens, 0)) AS avg_ratio,
       COUNT(*) AS samples
FROM events
WHERE kind IN ('compress','wrapped_cmd') AND input_tokens > 0
GROUP BY filter_id ORDER BY avg_ratio ASC;
```

---

## Feature flags

| Feature | Effect |
|---|---|
| (default) | Lexical retrieval only; no ONNX dependency |
| `embeddings` | Adds fastembed-rs (~150MB transitive), enables `engraph init-embeddings`, `engraph reindex-embeddings`, and `engraph recall --hybrid` |
| `otel` | Adds OpenTelemetry OTLP/gRPC export of the `events` telemetry. Off at runtime unless `ENGRAPH_OTEL=1`; see [docs/opentelemetry.md](docs/opentelemetry.md). To get metrics from live sessions, the installed binary the hooks invoke must be built with it. |

---

## License

MIT — see [LICENSE](LICENSE).
