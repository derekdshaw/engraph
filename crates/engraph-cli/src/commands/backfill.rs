//! `engraph backfill-project-keys`: rewrite stored project keys to the
//! canonical repo key.
//!
//! Before the canonical key was applied at the write boundary, ingest stored a
//! session's raw `cwd` as its project. This one-shot migration canonicalizes
//! those rows and merges the project scopes they created, so recall and the
//! SessionStart brief see one key per repo. It shells out to git, which is why
//! it is a command and not a SQL migration.

use anyhow::Result;
use engraph_core::db;
use engraph_core::utils::canonical_repo_key;
use engraph_retrieve::scope;
use rusqlite::{OptionalExtension, params};
use std::path::Path;

pub(crate) fn run(conn: &db::PooledConn) -> Result<()> {
    let mut raws: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT project FROM sessions WHERE project IS NOT NULL
             UNION SELECT DISTINCT project FROM context_items WHERE project IS NOT NULL",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    raws.sort();

    let mut rows = 0usize;
    let mut scopes_merged = 0usize;
    for raw in raws {
        let canon = canonical_repo_key(Path::new(&raw));
        if canon == raw {
            continue;
        }
        rows += conn.execute(
            "UPDATE sessions SET project = ?1 WHERE project = ?2",
            params![canon, raw],
        )?;
        rows += conn.execute(
            "UPDATE context_items SET project = ?1 WHERE project = ?2",
            params![canon, raw],
        )?;
        scopes_merged += merge_scope(conn, &raw, &canon)?;
    }
    println!("backfilled {rows} row(s), merged {scopes_merged} scope(s)");
    Ok(())
}

/// Move the members and children of the active project scope named `from`
/// onto the scope named `to`, then delete `from`. Returns 1 when a scope moved.
fn merge_scope(conn: &db::PooledConn, from: &str, to: &str) -> Result<usize> {
    let from_id: Option<String> = conn
        .query_row(
            "SELECT id FROM scopes WHERE kind = 'project' AND name = ?1 AND archived = 0",
            [from],
            |r| r.get(0),
        )
        .optional()?;
    let Some(from_id) = from_id else {
        return Ok(0);
    };
    let to_id = scope::ensure_project_scope(conn, to)?;
    conn.execute(
        "INSERT OR IGNORE INTO scope_members (scope_id, target_kind, target_id)
         SELECT ?1, target_kind, target_id FROM scope_members WHERE scope_id = ?2",
        params![to_id, from_id],
    )?;
    conn.execute("DELETE FROM scope_members WHERE scope_id = ?1", [&from_id])?;
    conn.execute(
        "UPDATE scopes SET parent_id = ?1 WHERE parent_id = ?2",
        params![to_id, from_id],
    )?;
    conn.execute("DELETE FROM scopes WHERE id = ?1", [&from_id])?;
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use engraph_core::db::open_pool;
    use tempfile::tempdir;

    #[test]
    fn backfill_canonicalizes_rows_and_merges_scopes() {
        let dir = tempdir().unwrap();
        let base = dir.path().join("repo");
        std::fs::create_dir_all(&base).unwrap();
        let canon = base.canonicalize().unwrap();
        let canon = canon.to_string_lossy().into_owned();
        // A raw key that canonicalizes to `canon`: `repo/../repo`, built from
        // the non-canonical temp path. (Windows would not normalize `..` in an
        // already-verbatim `\\?\` path.)
        let raw = base.join("..").join("repo").to_string_lossy().into_owned();
        assert_ne!(raw, canon);

        let pool = open_pool(&dir.path().join("b.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO sessions (id, project, cwd, started_at) VALUES ('s', ?1, ?1, 't')",
            [&raw],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO context_items (id, kind, content, project) VALUES ('c', 'decision', 'x', ?1)",
            [&raw],
        )
        .unwrap();
        let raw_scope = scope::ensure_project_scope(&conn, &raw).unwrap();
        scope::add_member(&conn, &raw_scope, "message", "m1").unwrap();

        run(&conn).unwrap();

        let project: String = conn
            .query_row("SELECT project FROM sessions WHERE id='s'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(project, canon);
        let items: String = conn
            .query_row("SELECT project FROM context_items WHERE id='c'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(items, canon);
        // The raw scope is gone; its member sits on the canonical one.
        let raw_left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM scopes WHERE kind='project' AND name=?1",
                [&raw],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw_left, 0);
        let canon_scope = scope::ensure_project_scope(&conn, &canon).unwrap();
        let member: String = conn
            .query_row(
                "SELECT scope_id FROM scope_members WHERE target_id='m1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(member, canon_scope);
    }
}
