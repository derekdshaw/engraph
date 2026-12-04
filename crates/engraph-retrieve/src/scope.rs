//! Hierarchical scoping: resolve a ScopeFilter to the set of scope IDs whose
//! members should be included in a search. Returns `None` for unscoped queries.

use crate::ScopeFilter;
use engraph_core::{Result, db::PooledConn};
use uuid::Uuid;

pub fn resolve(conn: &PooledConn, f: &ScopeFilter) -> Result<Option<Vec<String>>> {
    match f {
        ScopeFilter::All => Ok(None),
        ScopeFilter::Project(name) => Ok(Some(ids_by_project(conn, name)?)),
        ScopeFilter::Scope(id) => Ok(Some(vec![id.clone()])),
    }
}

fn ids_by_project(conn: &PooledConn, name: &str) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT id FROM scopes WHERE kind = 'project' AND name = ?1 AND archived = 0")?;
    let rows = stmt
        .query_map([name], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Ensure a scope row exists for a project name; return its id (existing or new).
/// The upsert is one statement so two concurrent hooks cannot both insert:
/// `idx_scopes_kind_name_active` is unique, and `DO UPDATE` (a no-op rename)
/// makes `RETURNING` yield the existing row's id (`DO NOTHING` yields none).
pub fn ensure_project_scope(conn: &PooledConn, project: &str) -> Result<String> {
    let id = Uuid::now_v7().to_string();
    let id = conn.query_row(
        "INSERT INTO scopes (id, parent_id, kind, name) VALUES (?1, NULL, 'project', ?2)
         ON CONFLICT(kind, name) WHERE archived = 0
         DO UPDATE SET name = excluded.name
         RETURNING id",
        rusqlite::params![id, project],
        |r| r.get::<_, String>(0),
    )?;
    Ok(id)
}

pub fn add_member(
    conn: &PooledConn,
    scope_id: &str,
    target_kind: &str,
    target_id: &str,
) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO scope_members (scope_id, target_kind, target_id) VALUES (?1, ?2, ?3)",
        rusqlite::params![scope_id, target_kind, target_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use engraph_core::db::open_pool;
    use tempfile::tempdir;

    #[test]
    fn ensure_project_scope_is_idempotent() {
        let dir = tempdir().unwrap();
        let pool = open_pool(&dir.path().join("s.db")).unwrap();
        let conn = pool.get().unwrap();
        let a = ensure_project_scope(&conn, "/p").unwrap();
        let b = ensure_project_scope(&conn, "/p").unwrap();
        assert_eq!(a, b);
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM scopes WHERE kind='project' AND name='/p' AND archived=0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }
}
