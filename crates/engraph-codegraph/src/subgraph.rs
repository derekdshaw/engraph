//! 2-hop neighborhood query + markdown formatter.
//!
//! The output is intentionally terse — ~8KB ceiling matches the F2 goal of
//! ~100x compression vs an exploratory Read+grep loop. If the symbol name is
//! ambiguous we emit a disambiguation block instead of guessing.

use anyhow::Result;
use engraph_core::db::PooledConn;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct EntityRow {
    pub id: String,
    pub name: String,
    /// The SCIP descriptors after the namespace, joined with `.`
    /// (`Config.full_path_base`); `None` for rows older than schema v12 and
    /// for Bazel targets.
    pub qualified_name: Option<String>,
    pub project: Option<String>,
    pub file_path: Option<String>,
    pub line_range: Option<String>,
    pub signature: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EdgeRow {
    pub kind: String,
    pub other: EntityRow,
    /// The lines (1-based, ascending) of the occurrences behind the edges of
    /// this `kind` between the symbol and `other`: the calls or references,
    /// in the file of the edge's source — `other`'s file for an incoming
    /// edge, the symbol's own file for an outgoing one. Empty when no edge
    /// records a line (relationship edges, Bazel dependencies, and indexes
    /// from before schema v14).
    pub lines: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Neighborhood {
    /// Always populated. If `matches.len() > 1` the request is ambiguous and
    /// no edges are returned — the caller renders a disambiguation block.
    pub matches: Vec<EntityRow>,
    pub outgoing: Vec<EdgeRow>,
    pub incoming: Vec<EdgeRow>,
    pub siblings: Vec<EntityRow>,
}

impl Neighborhood {
    pub fn is_ambiguous(&self) -> bool {
        self.matches.len() > 1
    }
    pub fn is_empty(&self) -> bool {
        self.matches.is_empty()
    }
}

pub const DEFAULT_BYTE_CAP: usize = 8192;
pub const DEFAULT_SIBLINGS_LIMIT: usize = 10;

pub fn subgraph_for(conn: &PooledConn, symbol: &str, max_nodes: usize) -> Result<Neighborhood> {
    subgraph_for_in(conn, symbol, max_nodes, None)
}

/// `subgraph_for` with the project key of the caller's checkout, which puts
/// that project's symbols first in a `## Multiple matches` list.
pub fn subgraph_for_in(
    conn: &PooledConn,
    symbol: &str,
    max_nodes: usize,
    current_project: Option<&str>,
) -> Result<Neighborhood> {
    let matches = resolve_matches(conn, symbol, current_project)?;
    if matches.len() != 1 {
        return Ok(Neighborhood {
            matches,
            ..Default::default()
        });
    }
    let target = &matches[0];
    let half = max_nodes / 2;

    let outgoing = query_edges(conn, &target.id, EdgeDir::Out, half.max(1))?;
    let remaining_for_in = max_nodes.saturating_sub(outgoing.len()).max(1);
    let incoming = query_edges(conn, &target.id, EdgeDir::In, remaining_for_in)?;
    let siblings = match target.file_path.as_deref() {
        Some(path) => query_siblings(conn, target, path, DEFAULT_SIBLINGS_LIMIT)?,
        None => Vec::new(),
    };

    Ok(Neighborhood {
        matches,
        outgoing,
        incoming,
        siblings,
    })
}

/// Conservative estimate of the source tokens a caller is spared by reading this
/// neighborhood instead of grepping the symbol and opening its definition file.
/// Returns the token count of the matched symbol's definition file (resolved as
/// `project/file_path`) — the file a grep→Read loop would have pulled in. Returns
/// 0 when there's no unique match or the file can't be read, so `gain` only ever
/// credits a baseline it can actually measure, never a fabricated one. This is a
/// floor (it ignores the neighbor files subgraph also spares you from opening).
pub fn avoided_read_tokens(n: &Neighborhood, current_root: Option<&std::path::Path>) -> usize {
    if n.matches.len() != 1 {
        return 0;
    }
    let m = &n.matches[0];
    let (Some(project), Some(file)) = (m.project.as_deref(), m.file_path.as_deref()) else {
        return 0;
    };
    // Prefer the current worktree's copy of the file (the branch you're on);
    // fall back to the indexed checkout. Reading from the worktree means a
    // symbol indexed elsewhere still measures against live source.
    let path = current_root
        .map(|r| r.join(file))
        .filter(|p| p.exists())
        .unwrap_or_else(|| std::path::Path::new(project).join(file));
    match std::fs::read_to_string(&path) {
        Ok(text) => engraph_core::tokens::count(&text) as usize,
        Err(_) => 0,
    }
}

/// A lookup in the form `qualified_name` uses: `::` (Rust) and `#` (SCIP)
/// become `.`, so `Config::full_path_base`, `Config#full_path_base`, and
/// `Config.full_path_base` are one key. A trailing `#`/`.` (`Config#`) is
/// dropped.
pub fn normalize_qualified(symbol: &str) -> String {
    symbol
        .trim()
        .replace("::", ".")
        .replace('#', ".")
        .trim_matches('.')
        .to_string()
}

/// The `qualified_name` forms to try for an input, longest first: the whole
/// path, then without its leading segments, down to two segments.
/// `qualified_name` drops namespaces, so `config::Config::new` (or a Java
/// fully qualified name) matches `Config.new` by a suffix, and
/// `x::Outer::Config::new` prefers `Outer.Config.new` to `Config.new`.
pub fn qualified_candidates(symbol: &str) -> Vec<String> {
    let full = normalize_qualified(symbol);
    let segments: Vec<&str> = full.split('.').collect();
    let mut out = vec![full.clone()];
    for start in 1..segments.len().saturating_sub(1) {
        out.push(segments[start..].join("."));
    }
    out
}

/// True when `path` looks like a test file: a `test`/`tests`/`spec`
/// directory, or a file name with `test`/`spec` in it. Used only to order
/// an ambiguous match list; a wrong guess costs a position, not a match.
const TEST_PATH_SQL: &str =
    "(instr(lower(file_path), 'test') > 0 OR instr(lower(file_path), 'spec') > 0)";

/// The entities a lookup names: by name, by exact moniker, or by qualified
/// name (`?1` is the input, `?2` its `normalize_qualified` form). Global
/// symbols shadow `local N` ones of their own project: rust-analyzer names
/// local variables, and a `let full_path_base` must not make the
/// `Config.full_path_base` field ambiguous. Locals alone (a TypeScript local
/// function), or in a project without that global, still match, but only
/// when a relation goes from them: each file has its own local rows, so a
/// variable name used in a few files would otherwise make the grep redirect
/// deny a search that `subgraph` can only answer with a list of locations.
/// The query using it must select `FROM entities` without an alias.
const MATCH_WHERE_SQL: &str = "(name = ?1 OR id = ?1 OR qualified_name = ?2)
    AND (id NOT LIKE 'local %'
         OR (EXISTS (SELECT 1 FROM relations r WHERE r.src_entity = entities.id)
             AND NOT EXISTS (SELECT 1 FROM entities g
                             WHERE (g.name = ?1 OR g.id = ?1 OR g.qualified_name = ?2)
                               AND g.id NOT LIKE 'local %'
                               AND g.project IS entities.project)))";

/// The entities a lookup names, ordered by how likely each is the one meant:
/// an exact moniker, then the caller's project, then files that are not
/// tests, then types before members. The query owns `MATCH_WHERE_SQL`'s
/// alias-free `entities` contract, so callers cannot break it.
pub fn entities_matching(
    conn: &PooledConn,
    symbol: &str,
    qualified: &str,
    limit: usize,
    current_project: Option<&str>,
) -> Result<Vec<EntityRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id, name, qualified_name, project, file_path, line_range, signature
         FROM entities
         WHERE {MATCH_WHERE_SQL}
         ORDER BY (CASE WHEN id = ?1 THEN 0 ELSE 1 END),
                  (CASE WHEN ?3 IS NOT NULL AND project = ?3 THEN 0 ELSE 1 END),
                  (CASE WHEN file_path IS NOT NULL AND {TEST_PATH_SQL} THEN 1 ELSE 0 END),
                  (CASE WHEN id LIKE '%#' THEN 0 ELSE 1 END),
                  COALESCE(qualified_name, name),
                  COALESCE(file_path, '')
         LIMIT ?4"
    ))?;
    let rows = stmt
        .query_map(
            rusqlite::params![symbol, qualified, current_project, limit as i64],
            row_to_entity,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn resolve_matches(
    conn: &PooledConn,
    symbol: &str,
    current_project: Option<&str>,
) -> Result<Vec<EntityRow>> {
    // Match by name (the common case), by exact moniker, or by qualified
    // name (`Config.new` when plain `new` is shared by many types). Limit to
    // 8 — more than that is a sign the user needs a more specific identifier.
    //
    // A module path to a top-level item (`divergence::in_linked_worktree`,
    // `com.example.Config`) has a one-segment qualified name, which
    // `qualified_candidates` leaves out so the grep redirect keeps dotted
    // text (`self.config`) a text search. An explicit lookup tries it last.
    let full = normalize_qualified(symbol);
    let last = full.rsplit_once('.').map(|(_, last)| last.to_string());
    for qualified in qualified_candidates(symbol).into_iter().chain(last) {
        let rows = entities_matching(conn, symbol, &qualified, 8, current_project)?;
        if !rows.is_empty() {
            return Ok(rows);
        }
    }
    Ok(Vec::new())
}

#[derive(Copy, Clone)]
enum EdgeDir {
    Out,
    In,
}

fn query_edges(
    conn: &PooledConn,
    sym_id: &str,
    dir: EdgeDir,
    limit: usize,
) -> Result<Vec<EdgeRow>> {
    // One row per (kind, neighbour): a caller that calls three times is one
    // row with three lines, and `limit` counts neighbours, not edges.
    let sql = match dir {
        EdgeDir::Out => {
            "SELECT r.kind, e.id, e.name, e.qualified_name, e.project, e.file_path, e.line_range, e.signature,
                    group_concat(r.line)
             FROM relations r
             JOIN entities e ON e.id = r.dst_entity
             WHERE r.src_entity = ?1 AND r.valid_to IS NULL
             GROUP BY r.kind, e.id
             ORDER BY r.kind, e.name
             LIMIT ?2"
        }
        EdgeDir::In => {
            "SELECT r.kind, e.id, e.name, e.qualified_name, e.project, e.file_path, e.line_range, e.signature,
                    group_concat(r.line)
             FROM relations r
             JOIN entities e ON e.id = r.src_entity
             WHERE r.dst_entity = ?1 AND r.valid_to IS NULL
             GROUP BY r.kind, e.id
             ORDER BY r.kind, e.name
             LIMIT ?2"
        }
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(rusqlite::params![sym_id, limit as i64], |r| {
            Ok(EdgeRow {
                kind: r.get::<_, String>(0)?,
                other: EntityRow {
                    id: r.get(1)?,
                    name: r.get(2)?,
                    qualified_name: r.get(3)?,
                    project: r.get(4)?,
                    file_path: r.get(5)?,
                    line_range: r.get(6)?,
                    signature: r.get(7)?,
                },
                lines: parse_lines(r.get::<_, Option<String>>(8)?.as_deref()),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The rows a list of a file's symbols shows (the post-read list, the
/// sibling list): all but variables, parameters, and type parameters that
/// no relation goes from, which only add tokens. Those are local symbols
/// (`local 3@…`), and the global parameters (`…m().(self)`, the last
/// descriptor ends with `)`) and type parameters (`…f().[T]`, ends with
/// `]`) that scip-python and scip-typescript write. A rust-analyzer impl
/// block (`…/impl#[Batch]`, named `impl Batch`) also ends with `]`, and
/// stays; so does a local function, which anchors calls, unless its name is
/// only its number (`local 8@…` named `8`: scip-typescript gives locals no
/// display name), which the agent cannot look up. Unqualified columns, for
/// `entities` statements.
const LISTED_IN_FILE: &str = "(NOT (id LIKE 'local %'
          OR id LIKE '%)'
          OR (id LIKE '%]' AND name NOT LIKE 'impl %'))
     OR (EXISTS (SELECT 1 FROM relations r WHERE r.src_entity = entities.id)
         AND NOT (id LIKE 'local %' AND name = substr(id, 7, instr(id, '@') - 7))))";

/// The start line of `line_range` (`"101:120"` → 101) as a number, for
/// `ORDER BY`: the text sorts `"101:…"` before `"22:…"`. NULL stays NULL.
const START_LINE: &str = "CAST(line_range AS INTEGER)";

/// All entities defined in `file_path` (of `project`, when given), ordered by
/// line. Used by the PostToolUse(Read) augment to enrich Claude's view of a
/// just-read file with the indexed-symbol map.
pub fn entities_in_file(
    conn: &PooledConn,
    project: Option<&str>,
    file_path: &str,
    limit: usize,
) -> Result<Vec<EntityRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id, name, qualified_name, project, file_path, line_range, signature FROM entities
         WHERE file_path = ?1 AND (?2 IS NULL OR project = ?2) AND {LISTED_IN_FILE}
         ORDER BY line_range IS NULL, {START_LINE}, id
         LIMIT ?3"
    ))?;
    let rows = stmt
        .query_map(
            rusqlite::params![file_path, project, limit as i64],
            row_to_entity,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Other entities in the target's file — the same `file_path` in the same
/// project, since another repo can have a file at the same relative path.
/// The `limit` nearest the target's line, in line order; entities without a
/// line come last.
fn query_siblings(
    conn: &PooledConn,
    target: &EntityRow,
    file_path: &str,
    limit: usize,
) -> Result<Vec<EntityRow>> {
    let target_line: Option<i64> = target
        .line_range
        .as_deref()
        .and_then(|r| r.split(':').next())
        .and_then(|l| l.parse().ok());
    let mut stmt = conn.prepare(&format!(
        "SELECT id, name, qualified_name, project, file_path, line_range, signature FROM (
           SELECT *, {START_LINE} AS start FROM entities
           WHERE file_path = ?1 AND project IS ?2 AND id != ?3 AND {LISTED_IN_FILE}
           ORDER BY start IS NULL, abs(start - ?5), start, id
           LIMIT ?4)
         ORDER BY start IS NULL, start, id"
    ))?;
    let rows = stmt
        .query_map(
            rusqlite::params![
                file_path,
                target.project,
                target.id,
                limit as i64,
                target_line
            ],
            row_to_entity,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn row_to_entity(r: &rusqlite::Row<'_>) -> rusqlite::Result<EntityRow> {
    Ok(EntityRow {
        id: r.get(0)?,
        name: r.get(1)?,
        qualified_name: r.get(2)?,
        project: r.get(3)?,
        file_path: r.get(4)?,
        line_range: r.get(5)?,
        signature: r.get(6)?,
    })
}

pub fn format_markdown(n: &Neighborhood, byte_cap: usize) -> String {
    let mut out = String::new();
    if n.is_empty() {
        out.push_str("No symbols matched.\n");
        return out;
    }
    if n.is_ambiguous() {
        // The qualified name (`Config.new`) tells the matches apart, and is
        // itself a valid `engraph subgraph` argument.
        out.push_str("## Multiple matches\n");
        for m in &n.matches {
            push_capped(
                &mut out,
                &format!(
                    "- `{}` ({})\n",
                    m.qualified_name.as_deref().unwrap_or(&m.name),
                    location(m, None).unwrap_or_else(|| "?".into())
                ),
                byte_cap,
            );
        }
        return out;
    }
    let head = &n.matches[0];
    let head_project = head.project.as_deref();
    let head_loc = location(head, None).unwrap_or_else(|| "?".into());
    push_capped(
        &mut out,
        &format!("## Symbol `{}` (defined in {})\n", head.name, head_loc),
        byte_cap,
    );
    if let Some(sig) = head.signature.as_deref()
        && !sig.is_empty()
    {
        push_capped(&mut out, &format!("```\n{sig}\n```\n"), byte_cap);
    }

    let mut calls = Vec::new();
    let mut refs = Vec::new();
    let mut imports = Vec::new();
    let mut bazel_deps = Vec::new();
    let mut seen_out: std::collections::HashSet<(&str, &str)> = std::collections::HashSet::new();
    for e in &n.outgoing {
        if e.other.name.is_empty() {
            continue;
        }
        if !seen_out.insert((e.kind.as_str(), e.other.id.as_str())) {
            continue;
        }
        match e.kind.as_str() {
            "CALLS" => calls.push(e),
            "IMPORTS" => imports.push(e),
            "BAZEL_DEPENDS_ON" => bazel_deps.push(e),
            _ => refs.push(e),
        }
    }
    if !calls.is_empty() {
        push_capped(
            &mut out,
            &format!("**Calls**: {}\n", join_short(&calls, head_project)),
            byte_cap,
        );
    }
    if !refs.is_empty() {
        push_capped(
            &mut out,
            &format!("**References**: {}\n", join_short(&refs, head_project)),
            byte_cap,
        );
    }
    if !bazel_deps.is_empty() {
        push_capped(
            &mut out,
            &format!(
                "**Bazel deps**: {}\n",
                join_short(&bazel_deps, head_project)
            ),
            byte_cap,
        );
    }
    if !n.incoming.is_empty() {
        let mut seen_in: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let inc: Vec<_> = n
            .incoming
            .iter()
            .filter(|e| !e.other.name.is_empty() && seen_in.insert(e.other.id.as_str()))
            .collect();
        if !inc.is_empty() {
            push_capped(
                &mut out,
                &format!("**Called by**: {}\n", join_callers(&inc, head_project)),
                byte_cap,
            );
        }
    }
    if !n.siblings.is_empty() {
        let names: Vec<String> = n
            .siblings
            .iter()
            .filter(|e| !e.name.is_empty())
            .map(|e| format!("`{}`", e.name))
            .collect();
        push_capped(
            &mut out,
            &format!("**Sibling symbols** (same file): {}\n", names.join(", ")),
            byte_cap,
        );
    }
    if !imports.is_empty() {
        let names: Vec<String> = imports
            .iter()
            .map(|e| format!("`{}`", e.other.name))
            .collect();
        push_capped(
            &mut out,
            &format!("**Imports**: {}\n", names.join(", ")),
            byte_cap,
        );
    }
    out
}

/// Render a "file_path:line" location for an entity. When `head_project` is
/// passed and the entity belongs to a *different* project, prepends
/// "repo:<basename> :: " so cross-repo edges are visually distinct in the
/// subgraph markdown.
fn location(e: &EntityRow, head_project: Option<&str>) -> Option<String> {
    let start = e.line_range.as_deref().and_then(|s| s.split(':').next());
    location_at(e, start, head_project)
}

/// `e`'s file with `lines` (`"30"`, `"30, 45"`) after it, and a
/// `repo:<name>` prefix when `e` is in another project than the head.
fn location_at(e: &EntityRow, lines: Option<&str>, head_project: Option<&str>) -> Option<String> {
    let path = e.file_path.as_deref()?;
    let base = match lines {
        Some(l) if !l.is_empty() => format!("{path}:{l}"),
        _ => path.to_string(),
    };
    let foreign = match (head_project, e.project.as_deref()) {
        (Some(h), Some(p)) if h != p => Some(p),
        _ => None,
    };
    Some(match foreign {
        Some(other) => {
            let repo = std::path::Path::new(other)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| other.to_string());
            format!("repo:{repo} :: {base}")
        }
        None => base,
    })
}

/// `group_concat(line)` → the distinct lines, ascending.
fn parse_lines(concat: Option<&str>) -> Vec<i64> {
    let mut lines: Vec<i64> = concat
        .unwrap_or("")
        .split(',')
        .filter_map(|l| l.trim().parse().ok())
        .collect();
    lines.sort_unstable();
    lines.dedup();
    lines
}

/// Callers with the location of their calls: `caller` (file:30, 45). An edge
/// without a line shows where the caller is defined, as before schema v14.
fn join_callers(edges: &[&EdgeRow], head_project: Option<&str>) -> String {
    edges
        .iter()
        .map(|e| {
            let loc = if e.lines.is_empty() {
                location(&e.other, head_project)
            } else {
                let lines: Vec<String> = e.lines.iter().map(i64::to_string).collect();
                location_at(&e.other, Some(&lines.join(", ")), head_project)
            };
            match loc {
                Some(loc) if !loc.is_empty() => format!("`{}` ({loc})", e.other.name),
                _ => format!("`{}`", e.other.name),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn join_short(edges: &[&EdgeRow], head_project: Option<&str>) -> String {
    edges
        .iter()
        .map(|e| {
            let loc = location(&e.other, head_project).unwrap_or_default();
            if loc.is_empty() {
                format!("`{}`", e.other.name)
            } else {
                format!("`{}` ({loc})", e.other.name)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn push_capped(out: &mut String, s: &str, cap: usize) {
    if out.len() >= cap {
        return;
    }
    let room = cap - out.len();
    if s.len() <= room {
        out.push_str(s);
    } else {
        out.push_str(&engraph_core::text::truncate_bytes(
            s,
            room,
            "\n…[truncated]\n",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engraph_core::db::open_pool;
    use tempfile::tempdir;

    fn seed(conn: &PooledConn) {
        conn.execute(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range, signature)
             VALUES ('e_foo', 'symbol', 'foo', '/p', 'src/lib.rs', '10:20', 'fn foo() -> i32')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range)
             VALUES ('e_bar', 'symbol', 'bar', '/p', 'src/lib.rs', '30:35')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range)
             VALUES ('e_baz', 'symbol', 'baz', '/p', 'src/other.rs', '5:5')",
            [],
        )
        .unwrap();
        // foo CALLS bar, baz CALLS foo
        conn.execute(
            "INSERT INTO relations (id, src_entity, dst_entity, kind, provenance)
             VALUES ('r1', 'e_foo', 'e_bar', 'CALLS', 'extracted')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO relations (id, src_entity, dst_entity, kind, provenance)
             VALUES ('r2', 'e_baz', 'e_foo', 'CALLS', 'extracted')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn subgraph_returns_calls_called_by_and_siblings() {
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        seed(&conn);

        let n = subgraph_for(&conn, "foo", 30).unwrap();
        assert_eq!(n.matches.len(), 1);
        assert_eq!(n.outgoing.len(), 1);
        assert_eq!(n.outgoing[0].other.name, "bar");
        assert_eq!(n.incoming.len(), 1);
        assert_eq!(n.incoming[0].other.name, "baz");
        assert_eq!(n.siblings.len(), 1);
        assert_eq!(n.siblings[0].name, "bar");

        let md = format_markdown(&n, DEFAULT_BYTE_CAP);
        assert!(md.contains("## Symbol `foo`"), "{md}");
        assert!(md.contains("**Calls**: `bar`"), "{md}");
        assert!(md.contains("**Called by**: `baz`"), "{md}");
        assert!(
            md.contains("**Sibling symbols** (same file): `bar`"),
            "{md}"
        );
        assert!(md.contains("fn foo() -> i32"), "signature missing: {md}");
    }

    #[test]
    fn siblings_come_from_the_targets_own_project() {
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        seed(&conn);
        // Another repo with a file at the same relative path.
        conn.execute(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range)
             VALUES ('e_qux', 'symbol', 'qux', '/other', 'src/lib.rs', '1:2')",
            [],
        )
        .unwrap();
        let n = subgraph_for(&conn, "foo", 30).unwrap();
        let names: Vec<&str> = n.siblings.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["bar"]);
    }

    #[test]
    fn ambiguous_name_emits_disambiguation() {
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range)
             VALUES ('e1', 'symbol', 'dup', '/p', 'a.rs', '1:1'),
                    ('e2', 'symbol', 'dup', '/p', 'b.rs', '2:2')",
            [],
        )
        .unwrap();
        let n = subgraph_for(&conn, "dup", 30).unwrap();
        assert!(n.is_ambiguous());
        let md = format_markdown(&n, DEFAULT_BYTE_CAP);
        assert!(md.starts_with("## Multiple matches"));
        assert!(md.contains("a.rs"));
        assert!(md.contains("b.rs"));
    }

    #[test]
    fn cross_repo_edge_gets_repo_annotation() {
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range, signature)
             VALUES ('e_caller', 'symbol', 'caller', '/proj/app_b', 'src/main.rs', '5:5', 'fn caller()')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range)
             VALUES ('e_lib_foo', 'symbol', 'lib_foo', '/proj/lib_a', 'src/lib.rs', '10:10')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO relations (id, src_entity, dst_entity, kind, provenance)
             VALUES ('r1', 'e_caller', 'e_lib_foo', 'CALLS', 'extracted')",
            [],
        )
        .unwrap();
        let n = subgraph_for(&conn, "caller", 30).unwrap();
        let md = format_markdown(&n, DEFAULT_BYTE_CAP);
        assert!(
            md.contains("repo:lib_a"),
            "missing cross-repo annotation: {md}"
        );
        assert!(md.contains("`lib_foo`"), "{md}");

        // Same-project edge should NOT carry the annotation.
        conn.execute(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range)
             VALUES ('e_local', 'symbol', 'local_helper', '/proj/app_b', 'src/main.rs', '20:20')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO relations (id, src_entity, dst_entity, kind, provenance)
             VALUES ('r2', 'e_caller', 'e_local', 'CALLS', 'extracted')",
            [],
        )
        .unwrap();
        let n = subgraph_for(&conn, "caller", 30).unwrap();
        let md = format_markdown(&n, DEFAULT_BYTE_CAP);
        // local_helper is same-project → no repo: prefix on its location.
        assert!(
            !md.contains("repo:app_b"),
            "same-project edge should not carry annotation: {md}"
        );
    }

    /// A `Config` type with `new`, a `Widget` type with `new`, a test-file
    /// `new`, and a `new` in another project.
    fn seed_qualified(conn: &PooledConn) {
        conn.execute(
            "INSERT INTO entities (id, kind, name, qualified_name, project, file_path, line_range)
             VALUES ('ra config/Config#', 'symbol', 'Config', 'Config', '/p', 'src/config.rs', '14:40'),
                    ('ra config/Config#new().', 'symbol', 'new', 'Config.new', '/p', 'src/config.rs', '20:25'),
                    ('ra config/Config#full_path_base().', 'symbol', 'full_path_base',
                     'Config.full_path_base', '/p', 'src/config.rs', '30:35'),
                    ('ra widget/Widget#new().', 'symbol', 'new', 'Widget.new', '/p', 'src/widget.rs', '3:9'),
                    ('ra tests/Fake#new().', 'symbol', 'new', 'Fake.new', '/p', 'tests/fake.rs', '1:2'),
                    ('ra other/Other#new().', 'symbol', 'new', 'Other.new', '/q', 'src/lib.rs', '1:2'),
                    ('ra other/New#', 'symbol', 'new', 'new', '/p', 'src/new.rs', '1:2')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn qualified_forms_resolve_the_same_symbol() {
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        seed_qualified(&conn);
        for q in [
            "Config::full_path_base",
            "Config#full_path_base",
            "Config.full_path_base",
            "full_path_base",
        ] {
            let n = subgraph_for(&conn, q, 30).unwrap();
            assert_eq!(n.matches.len(), 1, "{q}: {:?}", n.matches);
            assert_eq!(n.matches[0].id, "ra config/Config#full_path_base().", "{q}");
        }
        // A type by its bare name, and a qualified method where the bare
        // name is ambiguous.
        assert_eq!(
            subgraph_for(&conn, "Config", 30).unwrap().matches[0].id,
            "ra config/Config#"
        );
        let n = subgraph_for(&conn, "Config::new", 30).unwrap();
        assert_eq!(n.matches.len(), 1);
        assert_eq!(n.matches[0].id, "ra config/Config#new().");
    }

    #[test]
    fn multiple_matches_show_qualified_names_in_a_useful_sequence() {
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        seed_qualified(&conn);
        let n = subgraph_for_in(&conn, "new", 30, Some("/p")).unwrap();
        assert!(n.is_ambiguous());
        let ids: Vec<&str> = n.matches.iter().map(|m| m.id.as_str()).collect();
        // Current project first; then files that are not tests; types
        // before members; then by name and file.
        assert_eq!(
            ids,
            [
                "ra other/New#",
                "ra config/Config#new().",
                "ra widget/Widget#new().",
                "ra tests/Fake#new().",
                "ra other/Other#new().",
            ]
        );
        let md = format_markdown(&n, DEFAULT_BYTE_CAP);
        assert!(md.starts_with("## Multiple matches"), "{md}");
        assert!(md.contains("- `Config.new` (src/config.rs:20)"), "{md}");
        assert!(md.contains("- `Widget.new` (src/widget.rs:3)"), "{md}");
        assert!(
            md.find("`Config.new`").unwrap() < md.find("`Fake.new`").unwrap(),
            "{md}"
        );
    }

    /// `src/walk.rs` with a function, a local variable (nothing goes from it),
    /// and a local function (it calls `run`).
    fn seed_locals(conn: &PooledConn) {
        conn.execute_batch(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range, signature)
             VALUES ('ra walk/run().', 'symbol', 'run', '/p', 'src/walk.rs', '1:1', 'fn run()'),
                    ('local 1@t:src/walk.rs', 'symbol', 'count', '/p', 'src/walk.rs', '2:2', 'let count: usize'),
                    ('local 2@t:src/walk.rs', 'symbol', 'visit', '/p', 'src/walk.rs', '3:3', 'fn visit()');
             INSERT INTO relations (id, src_entity, dst_entity, kind)
             VALUES ('r1', 'local 2@t:src/walk.rs', 'ra walk/run().', 'CALLS'),
                    ('r2', 'ra walk/run().', 'local 1@t:src/walk.rs', 'REFERENCES');",
        )
        .unwrap();
    }

    #[test]
    fn file_lists_skip_locals_with_no_outgoing_relation() {
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        seed_locals(&conn);

        // The post-read list.
        let names: Vec<String> = entities_in_file(&conn, Some("/p"), "src/walk.rs", 30)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, vec!["run", "visit"]);

        // The sibling list of `run`.
        let n = subgraph_for(&conn, "run", 30).unwrap();
        let siblings: Vec<&str> = n.siblings.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(siblings, vec!["visit"]);
    }

    #[test]
    fn file_lists_are_in_line_order() {
        // `line_range` is text: "101:101" sorts before "22:30" as text.
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute_batch(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range) VALUES
                ('s a/x.', 'symbol', 'no_line', '/p', 'a.py', NULL),
                ('s a/l101.', 'symbol', 'l101', '/p', 'a.py', '101:101'),
                ('s a/l22.', 'symbol', 'l22', '/p', 'a.py', '22:30'),
                ('s a/l9.', 'symbol', 'l9', '/p', 'a.py', '9:9');",
        )
        .unwrap();
        let names: Vec<String> = entities_in_file(&conn, Some("/p"), "a.py", 30)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, vec!["l9", "l22", "l101", "no_line"]);
    }

    #[test]
    fn siblings_are_the_symbols_nearest_the_target() {
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute_batch(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range) VALUES
                ('s a/target().', 'symbol', 'target', '/p', 'a.py', '51:51'),
                ('s a/l3().', 'symbol', 'l3', '/p', 'a.py', '3:3'),
                ('s a/l45().', 'symbol', 'l45', '/p', 'a.py', '45:45'),
                ('s a/l60().', 'symbol', 'l60', '/p', 'a.py', '60:60'),
                ('s a/l101().', 'symbol', 'l101', '/p', 'a.py', '101:101'),
                ('s a/l200().', 'symbol', 'l200', '/p', 'a.py', '200:200'),
                ('s a/none().', 'symbol', 'none', '/p', 'a.py', NULL);",
        )
        .unwrap();
        let target = &resolve_matches(&conn, "target", None).unwrap()[0];
        let names: Vec<String> = query_siblings(&conn, target, "a.py", 3)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        // The three nearest to line 51, in line order.
        assert_eq!(names, vec!["l3", "l45", "l60"]);
    }

    #[test]
    fn file_lists_skip_parameters_and_type_parameters() {
        // scip-python and scip-typescript write parameters (`…m().(self)`)
        // and type parameters (`…f().[T]`) as global symbols, not locals.
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute_batch(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range) VALUES
                ('py m `a`/C#', 'symbol', 'C', '/p', 'a.py', '1:1'),
                ('py m `a`/C#m().', 'symbol', 'm', '/p', 'a.py', '2:2'),
                ('py m `a`/C#m().(self)', 'symbol', 'self', '/p', 'a.py', '2:2'),
                ('py m `a`/C#m().(size)', 'symbol', 'size', '/p', 'a.py', '2:2'),
                ('py m `a`/f().[T]', 'symbol', 'T', '/p', 'a.py', '5:5'),
                ('py m `a`/f().', 'symbol', 'f', '/p', 'a.py', '5:5'),
                ('ra cargo x 1 walk/impl#[Batch]', 'symbol', 'impl Batch', '/p', 'a.py', '8:8');",
        )
        .unwrap();
        let names: Vec<String> = entities_in_file(&conn, Some("/p"), "a.py", 30)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, vec!["C", "m", "f", "impl Batch"]);
        let n = subgraph_for(&conn, "C", 30).unwrap();
        let siblings: Vec<&str> = n.siblings.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(siblings, vec!["m", "f", "impl Batch"]);
    }

    #[test]
    fn file_lists_skip_locals_named_only_by_their_number() {
        // scip-typescript gives locals no display name, so a local function
        // is named by its number (`8`); `subgraph 8` finds nothing useful.
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        seed_locals(&conn);
        conn.execute_batch(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range)
             VALUES ('local 8@t:src/walk.rs', 'symbol', '8', '/p', 'src/walk.rs', '4:4');
             INSERT INTO relations (id, src_entity, dst_entity, kind)
             VALUES ('r3', 'local 8@t:src/walk.rs', 'ra walk/run().', 'CALLS');",
        )
        .unwrap();
        let names: Vec<String> = entities_in_file(&conn, Some("/p"), "src/walk.rs", 30)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, vec!["run", "visit"]);
    }

    #[test]
    fn called_by_shows_the_lines_of_the_calls() {
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute_batch(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range) VALUES
                ('s a/target().', 'symbol', 'target', '/p', 'a.py', '51:51'),
                ('s a/twice().', 'symbol', 'twice', '/p', 'a.py', '22:22'),
                ('s b/old().', 'symbol', 'old', '/p', 'b.py', '7:7');
             INSERT INTO relations (id, src_entity, dst_entity, kind, line) VALUES
                ('r1', 's a/twice().', 's a/target().', 'CALLS', 45),
                ('r2', 's a/twice().', 's a/target().', 'CALLS', 30),
                ('r3', 's b/old().', 's a/target().', 'CALLS', NULL);",
        )
        .unwrap();
        let n = subgraph_for(&conn, "target", 30).unwrap();
        let twice = n.incoming.iter().find(|e| e.other.name == "twice").unwrap();
        assert_eq!(twice.lines, vec![30, 45]);
        let md = format_markdown(&n, DEFAULT_BYTE_CAP);
        // The lines of the calls; an edge without a line (an index from
        // before schema v14) shows the caller's definition.
        assert!(
            md.contains("**Called by**: `old` (b.py:7), `twice` (a.py:30, 45)"),
            "{md}"
        );
    }

    #[test]
    fn global_symbols_shadow_locals_of_the_same_name() {
        // rust-analyzer names `local N` variables; a `let full_path_base`
        // must not make the `Config.full_path_base` field ambiguous.
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO entities (id, kind, name, qualified_name, project, file_path, line_range)
             VALUES ('ra config/Config#full_path_base.', 'symbol', 'full_path_base',
                     'Config.full_path_base', '/p', 'src/config.rs', '17:17'),
                    ('local 129', 'symbol', 'full_path_base', NULL, '/p', 'src/walk.rs', '686:686'),
                    ('local 137', 'symbol', 'full_path_base', NULL, '/p', 'src/walk.rs', '724:724'),
                    ('local 5', 'symbol', 'only_local', NULL, '/p', 'src/walk.rs', '10:10'),
                    ('local 6', 'symbol', 'only_a_variable', NULL, '/p', 'src/walk.rs', '11:11')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO relations (id, src_entity, dst_entity, kind)
             VALUES ('r1', 'local 5', 'ra config/Config#full_path_base.', 'REFERENCES')",
            [],
        )
        .unwrap();
        let n = subgraph_for(&conn, "full_path_base", 30).unwrap();
        assert_eq!(n.matches.len(), 1, "{:?}", n.matches);
        assert_eq!(n.matches[0].id, "ra config/Config#full_path_base.");
        // A name that only locals have (a TypeScript local function) still
        // resolves when a relation goes from it.
        let n = subgraph_for(&conn, "only_local", 30).unwrap();
        assert_eq!(n.matches.len(), 1);
        assert_eq!(n.matches[0].id, "local 5");
        // A local that no relation goes from (a variable) does not.
        let n = subgraph_for(&conn, "only_a_variable", 30).unwrap();
        assert!(n.matches.is_empty(), "{:?}", n.matches);
    }

    #[test]
    fn module_paths_match_the_longest_qualified_suffix() {
        // qualified_name drops namespaces, so a path written with its module
        // (`config::Config::new`, a Java FQN) matches by its longest suffix
        // that is a qualified name.
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        seed_qualified(&conn);
        conn.execute(
            "INSERT INTO entities (id, kind, name, qualified_name, project, file_path, line_range)
             VALUES ('ra outer/Outer#Config#new().', 'symbol', 'new', 'Outer.Config.new',
                     '/p', 'src/outer.rs', '5:6')",
            [],
        )
        .unwrap();
        for q in [
            "config::Config::new",
            "crate::config::Config::new",
            "com.example.Config.new",
        ] {
            let n = subgraph_for(&conn, q, 30).unwrap();
            let ids: Vec<&str> = n.matches.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(ids, ["ra config/Config#new()."], "{q}");
        }
        // The longest suffix wins: `Outer.Config.new`, not `Config.new`.
        let n = subgraph_for(&conn, "x::Outer::Config::new", 30).unwrap();
        let ids: Vec<&str> = n.matches.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["ra outer/Outer#Config#new()."]);
    }

    #[test]
    fn module_paths_resolve_top_level_items() {
        // A free function or a type has a one-segment qualified name, so
        // only the last segment of its module path can match it.
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        seed_qualified(&conn);
        conn.execute(
            "INSERT INTO entities (id, kind, name, qualified_name, project, file_path, line_range)
             VALUES ('ra divergence/in_linked_worktree().', 'symbol', 'in_linked_worktree',
                     'in_linked_worktree', '/p', 'src/divergence.rs', '9:9')",
            [],
        )
        .unwrap();
        for (q, want) in [
            (
                "divergence::in_linked_worktree",
                "ra divergence/in_linked_worktree().",
            ),
            (
                "crate::divergence::in_linked_worktree",
                "ra divergence/in_linked_worktree().",
            ),
            ("com.example.Config", "ra config/Config#"),
        ] {
            let n = subgraph_for(&conn, q, 30).unwrap();
            let ids: Vec<&str> = n.matches.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(ids, [want], "{q}");
        }
        // The last segment matches a qualified name, not a plain name: a
        // member `full_path_base` (qualified `Config.full_path_base`) does
        // not answer `other::full_path_base`.
        let n = subgraph_for(&conn, "other::full_path_base", 30).unwrap();
        assert!(n.matches.is_empty());
    }

    #[test]
    fn a_global_shadows_locals_only_in_its_own_project() {
        // A global `full_path_base` in project /a must not hide a local of
        // the same name in project /b (a TypeScript local function there).
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO entities (id, kind, name, qualified_name, project, file_path, line_range)
             VALUES ('ra config/Config#full_path_base.', 'symbol', 'full_path_base',
                     'Config.full_path_base', '/a', 'src/config.rs', '17:17'),
                    ('local 7', 'symbol', 'full_path_base', NULL, '/b', 'src/app.ts', '3:9')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO relations (id, src_entity, dst_entity, kind)
             VALUES ('r1', 'local 7', 'ra config/Config#full_path_base.', 'REFERENCES')",
            [],
        )
        .unwrap();
        let n = subgraph_for(&conn, "full_path_base", 30).unwrap();
        let ids: Vec<&str> = n.matches.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert!(ids.contains(&"local 7"), "{ids:?}");
    }

    #[test]
    fn unknown_symbol_says_so() {
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        let n = subgraph_for(&conn, "missing", 30).unwrap();
        assert!(n.is_empty());
        let md = format_markdown(&n, DEFAULT_BYTE_CAP);
        assert!(md.contains("No symbols matched"));
    }

    #[test]
    fn byte_cap_truncates_with_marker() {
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        seed(&conn);
        let n = subgraph_for(&conn, "foo", 30).unwrap();
        let md = format_markdown(&n, 30);
        assert!(md.len() <= 60, "got {} bytes: {md}", md.len());
        // Either truncated mid-section or stopped before adding more.
        assert!(md.contains("foo"));
    }

    #[test]
    fn avoided_read_tokens_counts_definition_file() {
        let dir = tempdir().unwrap();
        let proj = dir.path();
        std::fs::create_dir_all(proj.join("src")).unwrap();
        std::fs::write(proj.join("src/lib.rs"), "fn foo() -> i32 { 1 + 2 + 3 }\n").unwrap();
        let pool = open_pool(&proj.join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        let project = proj.to_string_lossy().into_owned();
        conn.execute(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range)
             VALUES ('e_foo', 'symbol', 'foo', ?1, 'src/lib.rs', '1:1')",
            [project],
        )
        .unwrap();

        let n = subgraph_for(&conn, "foo", 30).unwrap();
        // No current-root override → resolves against the stored project path.
        assert!(
            avoided_read_tokens(&n, None) > 0,
            "should count the def file's tokens"
        );

        // No unique match → nothing measurable to credit.
        let none = subgraph_for(&conn, "missing", 30).unwrap();
        assert_eq!(avoided_read_tokens(&none, None), 0);
    }

    #[test]
    fn avoided_read_tokens_prefers_current_root() {
        // A symbol indexed under a now-absent project still measures against the
        // current worktree's copy of the same relative path.
        let dir = tempdir().unwrap();
        let worktree = dir.path();
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        std::fs::write(worktree.join("src/lib.rs"), "fn foo() -> i32 { 42 }\n").unwrap();
        let pool = open_pool(&worktree.join("t.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO entities (id, kind, name, project, file_path, line_range)
             VALUES ('e_foo', 'symbol', 'foo', '/gone/indexed/checkout', 'src/lib.rs', '1:1')",
            [],
        )
        .unwrap();
        let n = subgraph_for(&conn, "foo", 30).unwrap();
        // Stored project doesn't exist; current_root resolves to live source.
        assert_eq!(avoided_read_tokens(&n, None), 0);
        assert!(avoided_read_tokens(&n, Some(worktree)) > 0);
    }
}
