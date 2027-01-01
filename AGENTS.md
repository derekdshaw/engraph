# engraph

A Rust CLI that cuts coding-agent (Claude Code, Codex, Pi) token usage via
persistent session memory, scoped retrieval, deterministic compression of
command output, and telemetry measuring the savings. Local-first: one SQLite file at
`~/.local/share/engraph/engraph.db` (override `ENGRAPH_DB_PATH`). No daemon.

This repo **dogfoods itself** — the `engraph` binary is wired into Claude Code
hooks (`~/.claude/settings.json`: pre-bash, pre-grep, post-read, post-bash,
SessionStart, SessionEnd) and Codex hooks (`~/.codex/hooks.json`: SessionStart, Stop). Changes
here affect the live session you're in. Pi gets the same hooks through
`integrations/pi/engraph.ts`, which the installers copy to
`~/.pi/agent/extensions/`; it depends on the hooks' stdin and stdout JSON, so
change them together.

## Use engraph for search before broad grep/read

When you need context on a code symbol — what it is, what calls it, what it
calls, what lives beside it — start with `engraph subgraph <symbol>`. It returns
a 2-hop neighborhood in one call, which is cheaper than grepping the symbol and
reading each hit. It fits whenever you're about to grep for a function/type/method
name or open a file just to see what's around a definition.

- **Code symbol + its callers/callees/siblings** → `engraph subgraph <symbol>`
- **Prior context / decisions / conversation history** → `engraph recall "<topic>" --project "$(pwd)"`
- **A file's text, raw-text search, non-symbols, or an empty subgraph** → Read
  (with offset/limit for a range) or `rg`.

Under Claude Code the pre-grep / pre-bash hooks redirect a `grep`/`rg` for an
indexed symbol (including `fn x`, `x(`, `Foo::bar` shapes) to `engraph subgraph`.
Codex has no tool-use hooks wired, so there this section is the only steer. Add a
regex metachar (`x\b`) to get raw text for a symbol. Keep the graph fresh with
`engraph index .`.

## Crate map

| Crate | Responsibility |
|---|---|
| `engraph-core` | SQLite pool + schema/migrations (`db`), `budget`, `telemetry`/events, `memory` (do_not_repeat/bugs/context_items), `tokens` (tiktoken), feature-gated `embedding` |
| `engraph-compress` | Deterministic output compression; per-command filters in `filters/` (one fn + a `filters::pick` arm each); `preprocess`/`rank`/`sentinel`/`brevity` |
| `engraph-retrieve` | Recall: FTS5 (`lib`) + `hybrid` embeddings; project `scope`s |
| `engraph-ingest` | JSONL transcript → SQLite. `ingest` (parse + incremental offset/rotation handling), `sweep` (compress existing rows), `digest` (per-session `session_digest` context item), `common` (sha256 + threshold) |
| `engraph-codegraph` | SCIP indexing (`index`, `scip_loader`, `driver`, `bazel`, `bazel_symbols`, `gc`), `subgraph` neighborhoods, `relation_kind` |
| `engraph-cli` | The `engraph` binary. `main` (dispatch), `cli` (clap defs), `rewrite` (bash-rewrite parser), `redirect` (grep→subgraph), `divergence` (index scope + commit per checkout, files changed since, absolute path → indexed location), `hooks` (6 lifecycle hooks + brief + catch-up ingest), `output` (tables/plans) |

## Conventions

- `engraph-cli` and `engraph-ingest` are **multi-module** crates — add new code
  to the module it belongs in (see the crate map), keeping `main.rs` / `lib.rs`
  as entry points.
- `anyhow` in the binary, `thiserror` in libraries. Borrow over `clone`.
- Match existing module style: flat `.rs` files, subdirectory only for a real
  family (e.g. `filters/`).

## Build / test / install

```
cargo build --workspace
cargo test --workspace
cargo fmt --all
# ship the binary the hooks invoke (without `embeddings`, `recall --hybrid` stops working):
cargo build --release -p engraph-cli --features embeddings && install -m 755 target/release/engraph ~/.local/bin/engraph
```

`--features embeddings` gates the hybrid-recall / embedding code paths; build
with it when touching `engraph-core/embedding` or `engraph-retrieve/hybrid`.

`--features otel` compiles the OpenTelemetry metrics exporter. At runtime it's
off unless `ENGRAPH_OTEL=1`; point it at a collector with `ENGRAPH_OTEL_ENDPOINT`
(OTLP/gRPC, default `http://localhost:4317`). `ENGRAPH_OTEL_SESSION=1` additionally
tags metrics with the `session.id` resource attribute (from `CLAUDE_SESSION_ID`)
for per-session correlation — opt-in, since session ids are high-cardinality.
Because the hooks invoke the installed release binary, `ENGRAPH_OTEL=1` is a
**silent no-op** unless that binary was built with the feature — to get metrics
from the live session, ship:

```
cargo build --release -p engraph-cli --features embeddings,otel && install -m 755 target/release/engraph ~/.local/bin/engraph
```
