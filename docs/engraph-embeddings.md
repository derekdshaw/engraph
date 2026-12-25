# Engraph memory
Persist durable signals so the next session's SessionStart brief surfaces them.
These are plain Bash calls; the engraph pre-bash hook passes `engraph …` through
untouched.

- **User corrects you / states a hard rule** → `engraph remember "<imperative, specific rule>"`
- **After you fix a bug** → `engraph bug "<one-line summary incl. the error>" --content "<root cause + fix>"`; when a tracked bug is fixed, close it with `engraph bug --resolve <id>`
- **Architecture / library / design decision** → `engraph save "<decision + one-line rationale>" --kind architecture` (use `--kind convention` for style/naming/workflow rules, `--kind performance` for optimization choices, default `decision` otherwise)

Run these from the project root so the stored project key matches the session
cwd. From a subdirectory, pass `--project <repo-root-abs-path>`.

## Retrieval — `engraph subgraph` for code context
When you want context on a code symbol — what it is, what calls it, what it
calls, what lives beside it — start with `engraph subgraph <symbol>`. It returns
a 2-hop neighborhood (callers, callees, siblings) in one call, which is cheaper
than grepping the symbol and reading each hit. Use Read when you need a file's
text itself, and rg for raw text, when subgraph comes up empty, or when the
target isn't a symbol. The pre-grep hook redirects grep/rg on indexed symbols to
subgraph.

- **Code symbol + its callers/callees/siblings** → `engraph subgraph <symbol>` (the first move for code context; build the graph once with `engraph index .`)
- **Prior context / decisions / conversation history** → `engraph recall "<topic>" --project "$(pwd)"`

## Semantic recall — prefer `engraph recall --hybrid` for conversation memory
For recalling past **conversation** (decisions, discussion, why something was
done), use `engraph recall --hybrid "<query>" --project "$(pwd)"`. Hybrid fuses
lexical (BM25) + semantic (embedding-cosine) + recency, so it surfaces messages
that mean the same thing in different words — better than plain FTS for
conceptual or paraphrased queries. Use plain `recall` only for an exact term or
identifier. (For *code* symbols use `subgraph`, not recall — embeddings cover
conversation messages, not source.)

Hybrid reranks the FTS candidate pool, so keep at least one real content word in
the query — a query with zero keyword overlap returns nothing. `score` values are
small RRF fractions, comparable only within one result set.

**Keep embeddings current** — new transcripts are ingested at SessionEnd but not
auto-embedded, so run this after a substantive session (it's incremental and
idempotent — cheap when nothing is new):
```
engraph reindex-embeddings
```
