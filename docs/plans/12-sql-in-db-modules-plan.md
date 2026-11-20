# Plan 12: SQL in one `db` module for each crate

Read [the general information for all plans](00-general-info-plan.md)
before you use this plan. It gives the rules for the work and the sequence
of the plans.

## Result

- In each library crate, only the `db` module uses `rusqlite`. Other modules
  call typed functions in `db` (for example
  `db::edges::neighbours(conn, sym_id, Dir::In, limit) -> Result<Vec<EdgeRow>>`).
  They do not contain SQL text.
- The row structs (`EdgeRow`, `EntityRow`, `BaseState`, and others) are in
  `db`, with the queries that make them.
- The SQL for a table is in the `db` module of the crate that writes the
  table. Search queries are the one exception: they are in
  `engraph-retrieve/src/db/`, also when they read the tables of a different
  crate.
- `engraph-cli` contains no SQL and has no `db` module.
- The DDL stays in `engraph-core`. There is one migration sequence and one
  `SCHEMA_VERSION` for the database file.
- Each `db` module has a submodule for each family of tables, not for each
  caller. For example, all the queries on `relations` are in
  `codegraph::db::edges`.

## Condition at this time (2026-11-20)

The SQL calls (`execute`, `prepare`, `prepare_cached`, `query_row`,
`query_map`, `transaction`) are in 20 files:

| Crate | File (number of calls) |
|---|---|
| `engraph-core` | `schema.rs` (60), `telemetry.rs` (23), `memory.rs` (8), `budget.rs` (7), `db.rs` (1) |
| `engraph-codegraph` | `subgraph.rs` (34), `scip_loader.rs` (31), `index.rs` (16), `bazel.rs` (7), `gc.rs` (4), `view.rs` (2) |
| `engraph-ingest` | `lib.rs` (32, tests), `digest.rs` (8), `ingest.rs` (7), `sweep.rs` (5) |
| `engraph-retrieve` | `lib.rs` (8), `hybrid.rs` (5), `scope.rs` (5) |
| `engraph-cli` | `hooks.rs` (6), `divergence.rs` (4), `redirect.rs` (2) |

The `engraph-cli` SQL does not change data. The only mutations are two
`UPDATE` statements in test fixtures (`divergence.rs:688`, `divergence.rs:911`).
The production queries read tables that other crates write:

| Function | Tables | Writer |
|---|---|---|
| `recent_do_not_repeat` (`hooks.rs:467`) | `do_not_repeat` | `engraph-core` `memory.rs` |
| `open_bugs` (`hooks.rs:476`) | `bugs` | `engraph-core` `memory.rs` |
| `recent_decisions` (`hooks.rs:486`) | `context_items` | `engraph-core` `memory.rs` |
| `entities_matching` (`redirect.rs:175`) | `entities` | `engraph-codegraph` |
| `prune_overlays` (`divergence.rs:467`) | `overlay_state`, `overlay_files` | `engraph-codegraph` `scip_loader.rs` |

`entities_matching` uses SQL from `engraph-codegraph` already:

```rust
"SELECT project, file_path FROM entities WHERE {} LIMIT 9",
engraph_codegraph::MATCH_WHERE_SQL
```

`engraph-retrieve` writes `scopes` and `scope_members` (`scope.rs`) and
`embeddings` (`hybrid.rs`). `search` (`lib.rs:69`) reads the tables of three
crates: `messages_fts`/`messages` (ingest), `context_items_fts`/`context_items`
and `bugs` (core), and `entities` (codegraph). `engraph-ingest` depends on
`engraph-retrieve` only for `scope::ensure_project_scope` and
`scope::add_member`.

About 35 files import `engraph_core::db::{Pool, PooledConn, open_pool,
default_db_path}`. No file outside `engraph-core` imports `schema`.

## Rules for the `db` modules

1. A `db` function takes `&Connection`. A `Transaction` dereferences to
   `Connection`, so the caller can start and commit the transaction. The
   transaction boundary stays in the logic module (for example, the load in
   `scip_loader.rs:536`).
2. Hot-loop statements keep `prepare_cached`.
3. A function that builds SQL at run time moves to `db` with its query.
4. Test fixtures can use SQL directly to seed rows. This is the only
   permitted SQL outside `db`.
5. Callers use the new `db::` paths. The old top-level modules (`budget`,
   `memory`) are removed, not kept as re-exports.

## Steps

Do one pull request for each step 1 to 6.

### 1. `engraph-core`

1. Move `db.rs` to `db/pool.rs` and `schema.rs` to `db/schema.rs` with
   `git mv`. Move `SCHEMA_VERSION` to `db/mod.rs`.
2. In `db/mod.rs`, re-export `Pool`, `PooledConn`, `SqliteConnectionManager`,
   `open_pool`, `open_default_pool`, and `default_db_path`. The
   `engraph_core::db::X` paths do not change. Keep
   `pub use db::SCHEMA_VERSION` in `lib.rs`.
3. Move `budget.rs` to `db/budget.rs` and `memory.rs` to `db/memory.rs`.
   Update the callers.
4. Split `telemetry.rs`. The event inserts and the `gain_*` queries move to
   `db/events.rs`. `emit_metrics` and the report structs that are not rows
   stay in `telemetry.rs`.
5. Add `db/scope.rs` from `engraph-retrieve/src/scope.rs`. Update the callers
   in `engraph-ingest` and `engraph-cli`. Remove the `engraph-retrieve`
   dependency from `engraph-ingest/Cargo.toml`.

### 2. `engraph-cli`: move the reads to their writers

1. Move `recent_do_not_repeat`, `open_bugs`, and `recent_decisions` to
   `engraph_core::db::memory`.
2. Move `entities_matching` to `engraph_codegraph::db::entities`. Make
   `MATCH_WHERE_SQL` private to that module. If plan 11 is complete,
   `entities_matching` is possibly gone already. Make sure of the condition
   first.
3. Move the overlay list in `prune_overlays` to
   `engraph_codegraph::db::overlay`.
4. Replace the two test `UPDATE` statements with test helpers in
   `engraph-codegraph`, or with calls to its `db` functions.

### 3. `engraph-retrieve`

Make `db/fts.rs` (the queries of `search`, `search_bugs`, and
`search_entities`) and `db/embeddings.rs` (`upsert_embedding`, the
`reindex_messages` query, and the vector read of `search_hybrid`). The
ranking and the RRF merge stay in `lib.rs` and `hybrid.rs`.

### 4. `engraph-ingest`

Make `db/messages.rs`, `db/offsets.rs`, and `db/digest.rs` from `ingest.rs`,
`digest.rs`, and `sweep.rs`. The tests in `lib.rs` stay there.

### 5. `engraph-codegraph`

Make `db/entities.rs`, `db/edges.rs`, `db/overlay.rs`, `db/index_state.rs`,
and `db/gc.rs` from `subgraph.rs`, `scip_loader.rs`, `index.rs`, `bazel.rs`,
`gc.rs`, and `view.rs`. `RowSink` (`scip_loader.rs`) moves to
`db::entities`, because its `match` selects the table (`entities` or
`overlay_entities`).

### 6. Keep the SQL in `db`

Add a test that fails if a `.rs` file under `crates/*/src/` uses `rusqlite`
outside `db/` and outside `#[cfg(test)]` code.

## Tests

- Each step moves code without a change in behavior. The tests that exist must
  pass before and after each step, with and without
  `--features embeddings`. Each step does not need a new failing test (rule
  3.2 of the general information does not apply).
- Step 6 adds the test that keeps the rule.

## Risks

- The diff is large (about 230 call sites). One pull request for each crate
  keeps each review small.
- A query that moves out of a transaction scope changes atomicity. Rule 1
  prevents this. Examine each moved call in `scip_loader.rs` and `index.rs`.
- Plan 11 changes `redirect.rs`. Do step 2.2 after plan 11, or merge the two
  changes with care.

## Dependencies

None. Do step 1 first, because step 1.5 removes the `engraph-ingest` to
`engraph-retrieve` dependency, and step 2 uses `engraph_core::db::memory`.

## Effort

Approximately 3 days. `engraph-codegraph` (step 5) is half of the work.
