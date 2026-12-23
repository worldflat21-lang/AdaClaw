//! `SessionStore` — Async-safe SQLite conversation history store.
//!
//! Uses `tokio::task::spawn_blocking`, `PRAGMA busy_timeout=5000`, and RAII
//! `TransactionBehavior::Immediate` (guaranteeing automatic rollback on error).

use anyhow::{Result, anyhow};
use rusqlite::{Connection, TransactionBehavior, params};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct SessionEntry {
    pub id: i64,
    pub session_id: String,
    pub role: String,
    pub content: String,
    pub created_at: i64,
}

pub struct SessionStore {
    conn: Arc<Mutex<Connection>>,
}

impl SessionStore {
    pub fn new(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=5000;
             PRAGMA foreign_keys=ON;

             CREATE TABLE IF NOT EXISTS sessions (
                 id          INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id  TEXT    NOT NULL,
                 role        TEXT    NOT NULL,
                 content     TEXT    NOT NULL,
                 created_at  INTEGER NOT NULL DEFAULT (strftime('%s','now'))
             );

             CREATE INDEX IF NOT EXISTS idx_sessions_session_id
                 ON sessions(session_id, id);
            ",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn new_in_memory() -> Result<Self> {
        Self::new(":memory:")
    }

    // ── Async operations (offloaded via spawn_blocking) ───────────────────────

    pub async fn append(&self, session_id: &str, role: &str, content: &str) -> Result<()> {
        let conn = Arc::clone(&self.conn);
        let sid = session_id.to_string();
        let role = role.to_string();
        let content = content.to_string();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let conn = conn.lock().map_err(|e| anyhow!("lock error: {}", e))?;
            conn.execute(
                "INSERT INTO sessions (session_id, role, content) VALUES (?1, ?2, ?3)",
                params![sid, role, content],
            )?;
            Ok(())
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))?
    }

    pub async fn compact(&self, session_id: &str, summary: &str) -> Result<()> {
        let conn = Arc::clone(&self.conn);
        let sid = session_id.to_string();
        let summary = summary.to_string();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut conn = conn.lock().map_err(|e| anyhow!("lock error: {}", e))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM sessions WHERE session_id = ?1", params![sid])?;
            tx.execute(
                "INSERT INTO sessions (session_id, role, content) VALUES (?1, 'system', ?2)",
                params![sid, summary],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))?
    }

    pub async fn clear(&self, session_id: &str) -> Result<()> {
        let conn = Arc::clone(&self.conn);
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let conn = conn.lock().map_err(|e| anyhow!("lock error: {}", e))?;
            conn.execute("DELETE FROM sessions WHERE session_id = ?1", params![sid])?;
            Ok(())
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))?
    }

    pub async fn load(&self, session_id: &str, limit: usize) -> Result<Vec<SessionEntry>> {
        let conn = Arc::clone(&self.conn);
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Vec<SessionEntry>> {
            let conn = conn.lock().map_err(|e| anyhow!("lock error: {}", e))?;
            load_inner(&conn, &sid, limit)
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))?
    }

    pub async fn count(&self, session_id: &str) -> Result<usize> {
        let conn = Arc::clone(&self.conn);
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<usize> {
            let conn = conn.lock().map_err(|e| anyhow!("lock error: {}", e))?;
            let n: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sessions WHERE session_id = ?1",
                params![sid],
                |row| row.get(0),
            )?;
            Ok(n as usize)
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))?
    }

    pub async fn list_sessions(&self) -> Result<Vec<String>> {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
            let conn = conn.lock().map_err(|e| anyhow!("lock error: {}", e))?;
            let mut stmt = conn
                .prepare_cached("SELECT DISTINCT session_id FROM sessions ORDER BY session_id")?;
            let ids = stmt
                .query_map([], |row| row.get(0))?
                .collect::<std::result::Result<Vec<String>, _>>()?;
            Ok(ids)
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))?
    }

    // ── Synchronous variants ──────────────────────────────────────────────────

    pub fn append_sync(&self, session_id: &str, role: &str, content: &str) -> Result<()> {
        let conn = self.conn.lock().map_err(|e| anyhow!("lock error: {}", e))?;
        conn.execute(
            "INSERT INTO sessions (session_id, role, content) VALUES (?1, ?2, ?3)",
            params![session_id, role, content],
        )?;
        Ok(())
    }

    pub fn load_sync(&self, session_id: &str, limit: usize) -> Result<Vec<SessionEntry>> {
        let conn = self.conn.lock().map_err(|e| anyhow!("lock error: {}", e))?;
        load_inner(&conn, session_id, limit)
    }

    pub fn compact_sync(&self, session_id: &str, summary: &str) -> Result<()> {
        let mut conn = self.conn.lock().map_err(|e| anyhow!("lock error: {}", e))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM sessions WHERE session_id = ?1",
            params![session_id],
        )?;
        tx.execute(
            "INSERT INTO sessions (session_id, role, content) VALUES (?1, 'system', ?2)",
            params![session_id, summary],
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn load_inner(conn: &Connection, session_id: &str, limit: usize) -> Result<Vec<SessionEntry>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, session_id, role, content, created_at
         FROM (
             SELECT id, session_id, role, content, created_at
             FROM sessions
             WHERE session_id = ?1
             ORDER BY id DESC
             LIMIT ?2
         ) sub
         ORDER BY id ASC",
    )?;
    let entries = stmt
        .query_map(params![session_id, limit as i64], |row| {
            Ok(SessionEntry {
                id: row.get(0)?,
                session_id: row.get(1)?,
                role: row.get(2)?,
                content: row.get(3)?,
                created_at: row.get(4)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_append_load_compact_and_isolation() {
        let store = SessionStore::new_in_memory().unwrap();
        store.append("s1", "user", "hello").await.unwrap();
        store.append("s1", "assistant", "hi").await.unwrap();
        store.append("s2", "user", "other").await.unwrap();

        assert_eq!(store.load("s1", 10).await.unwrap().len(), 2);
        store.compact("s1", "Summary").await.unwrap();
        let after = store.load("s1", 10).await.unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].content, "Summary");
        assert_eq!(store.load("s2", 10).await.unwrap().len(), 1);
    }
}
