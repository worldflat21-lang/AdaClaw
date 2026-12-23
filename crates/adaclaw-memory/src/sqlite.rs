//! `SqliteMemory` — Async-safe SQLite memory engine with:
//! - Non-blocking Tokio execution (`tokio::task::spawn_blocking`)
//! - WAL + `busy_timeout = 5000` + `synchronous = NORMAL` + composite indexes
//! - Dual FTS5 full-text search: `unicode61` (Latin/words) + `trigram` (CJK/substrings)
//! - Safe tokenized BM25 queries (no broken full-string phrase quoting)
//! - Fixed session scoping (`Core`/`Daily`/`Global` always recalled alongside session `Conversation`)
//! - Optional `sqlite-vec` KNN + RRF hybrid search (with transactional DELETE+INSERT upsert)

use adaclaw_core::memory::{Category, Memory, MemoryEntry, RecallScope};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{Connection, TransactionBehavior, params};
use std::collections::HashSet;
use std::sync::Arc;

use crate::embeddings::EmbeddingProvider;
use crate::rrf::rrf_merge;

#[cfg(feature = "sqlite-vec")]
use crate::embeddings::vec_to_bytes;

const SECONDS_PER_DAY: i64 = 24 * 60 * 60;

pub struct SqliteMemory {
    pool: Pool<SqliteConnectionManager>,
    embedder: Option<Arc<dyn EmbeddingProvider>>,
    embed_dim: usize,
}

impl SqliteMemory {
    pub fn new() -> Self {
        #[allow(clippy::expect_used)]
        Self::open(":memory:", None).expect("Failed to create in-memory SQLite database")
    }

    pub fn open(path: &str, embedder: Option<Arc<dyn EmbeddingProvider>>) -> Result<Self> {
        #[cfg(feature = "sqlite-vec")]
        {
            static SQLITE_VEC_INIT: std::sync::Once = std::sync::Once::new();
            SQLITE_VEC_INIT.call_once(|| {
                #[allow(unsafe_code)]
                unsafe {
                    rusqlite::ffi::sqlite3_auto_extension(Some(std::mem::transmute::<
                        *const (),
                        unsafe extern "C" fn(
                            *mut rusqlite::ffi::sqlite3,
                            *mut *const std::ffi::c_char,
                            *const rusqlite::ffi::sqlite3_api_routines,
                        ) -> std::ffi::c_int,
                    >(
                        sqlite_vec::sqlite3_vec_init as *const (),
                    )));
                }
            });
        }

        let embed_dim = embedder.as_ref().map(|e| e.dim()).unwrap_or(0);
        let is_memory = path == ":memory:";

        // Per-connection pragmas only (fast, no DDL races during pool warmup).
        let manager = if is_memory {
            SqliteConnectionManager::memory()
        } else {
            SqliteConnectionManager::file(path)
        }
        .with_init(|conn| {
            conn.execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=NORMAL;
                 PRAGMA busy_timeout=5000;
                 PRAGMA foreign_keys=ON;
                 PRAGMA temp_store=MEMORY;",
            )
        });

        let pool = r2d2::Pool::builder()
            .max_size(if is_memory { 1 } else { 4 })
            .build(manager)
            .map_err(|e| anyhow!("Failed to create SQLite connection pool: {}", e))?;

        // Run schema initialization once on startup.
        {
            let mut conn = pool.get().map_err(|e| anyhow!("Pool error: {}", e))?;
            setup_schema(&mut conn, embed_dim)?;
        }

        Ok(Self {
            pool,
            embedder,
            embed_dim,
        })
    }

    pub fn has_vector_index(&self) -> bool {
        cfg!(feature = "sqlite-vec") && self.embed_dim > 0 && self.embedder.is_some()
    }

    // ── Vector helpers ───────────────────────────────────────────────────────

    #[cfg(feature = "sqlite-vec")]
    fn upsert_embedding_tx(
        tx: &rusqlite::Transaction<'_>,
        embed_dim: usize,
        key: &str,
        embedding: &[f32],
    ) -> Result<()> {
        if embed_dim == 0 || embedding.is_empty() {
            return Ok(());
        }
        let blob = vec_to_bytes(embedding);
        // `vec0` virtual tables do NOT support `ON CONFLICT DO UPDATE`; use DELETE + INSERT.
        tx.execute("DELETE FROM memory_vss WHERE key = ?1", params![key])?;
        tx.execute(
            "INSERT INTO memory_vss (key, embedding) VALUES (?1, ?2)",
            params![key, blob],
        )?;
        Ok(())
    }

    #[cfg(not(feature = "sqlite-vec"))]
    fn upsert_embedding_tx(
        _tx: &rusqlite::Transaction<'_>,
        _embed_dim: usize,
        _key: &str,
        _embedding: &[f32],
    ) -> Result<()> {
        Ok(())
    }

    #[cfg(feature = "sqlite-vec")]
    fn delete_embedding_tx(
        tx: &rusqlite::Transaction<'_>,
        embed_dim: usize,
        key: &str,
    ) -> Result<()> {
        if embed_dim == 0 {
            return Ok(());
        }
        tx.execute("DELETE FROM memory_vss WHERE key = ?1", params![key])?;
        Ok(())
    }

    #[cfg(not(feature = "sqlite-vec"))]
    fn delete_embedding_tx(
        _tx: &rusqlite::Transaction<'_>,
        _embed_dim: usize,
        _key: &str,
    ) -> Result<()> {
        Ok(())
    }

    #[cfg(feature = "sqlite-vec")]
    fn vector_search(
        conn: &Connection,
        query_bytes: &[u8],
        k: usize,
        session: Option<&str>,
    ) -> Result<Vec<String>> {
        // Fetch slightly wider global KNN when session-scoped to mitigate post-filter starvation.
        let knn_k = if session.is_some() {
            (k * 4).max(40)
        } else {
            k
        };
        let sql = if session.is_some() {
            "SELECT v.key FROM memory_vss v
             JOIN memory m ON v.key = m.key
             WHERE v.embedding MATCH ?1 AND k = ?2
               AND (m.category != 'Conversation' OR m.session = ?3)
             ORDER BY distance"
        } else {
            "SELECT v.key FROM memory_vss v
             WHERE v.embedding MATCH ?1 AND k = ?2
             ORDER BY distance"
        };

        let mut stmt = conn.prepare_cached(sql)?;
        let keys: Vec<String> = if let Some(sess) = session {
            stmt.query_map(params![query_bytes, knn_k as i64, sess], |row| row.get(0))?
                .collect::<std::result::Result<_, _>>()?
        } else {
            stmt.query_map(params![query_bytes, knn_k as i64], |row| row.get(0))?
                .collect::<std::result::Result<_, _>>()?
        };
        Ok(keys.into_iter().take(k).collect())
    }

    // ── Dual FTS5 keyword search (unicode61 + trigram CJK) ───────────────────

    fn fts_search(
        conn: &Connection,
        query: &str,
        k: usize,
        session: Option<&str>,
    ) -> Result<Vec<String>> {
        let word_keys = Self::fts_unicode61_search(conn, query, k, session).unwrap_or_default();
        let trigram_keys = Self::fts_trigram_search(conn, query, k, session).unwrap_or_default();

        if word_keys.is_empty() {
            return Ok(trigram_keys);
        }
        if trigram_keys.is_empty() {
            return Ok(word_keys);
        }

        let merged = rrf_merge(&word_keys, &trigram_keys);
        Ok(merged.into_iter().take(k).map(|r| r.key).collect())
    }

    fn fts_unicode61_search(
        conn: &Connection,
        query: &str,
        k: usize,
        session: Option<&str>,
    ) -> Result<Vec<String>> {
        let fts_query = build_fts5_word_query(query);
        if fts_query.is_empty() {
            return Ok(vec![]);
        }

        let sql = if session.is_some() {
            "SELECT m.key
             FROM memory m
             JOIN memory_fts f ON m.rowid = f.rowid
             WHERE memory_fts MATCH ?1
               AND (m.category != 'Conversation' OR m.session = ?3)
             ORDER BY rank
             LIMIT ?2"
        } else {
            "SELECT m.key
             FROM memory m
             JOIN memory_fts f ON m.rowid = f.rowid
             WHERE memory_fts MATCH ?1
             ORDER BY rank
             LIMIT ?2"
        };

        let mut stmt = conn.prepare_cached(sql)?;
        let keys: Vec<String> = if let Some(sess) = session {
            stmt.query_map(params![fts_query, k as i64, sess], |row| row.get(0))?
                .collect::<std::result::Result<_, _>>()?
        } else {
            stmt.query_map(params![fts_query, k as i64], |row| row.get(0))?
                .collect::<std::result::Result<_, _>>()?
        };
        Ok(keys)
    }

    /// Trigram FTS5 search — enables fast indexed Chinese / Japanese / Korean
    /// and substring matching without requiring whitespace word boundaries.
    fn fts_trigram_search(
        conn: &Connection,
        query: &str,
        k: usize,
        session: Option<&str>,
    ) -> Result<Vec<String>> {
        let terms = extract_trigram_terms(query);
        if terms.is_empty() {
            return Ok(vec![]);
        }
        let fts_query = terms
            .into_iter()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR ");

        let sql = if session.is_some() {
            "SELECT m.key
             FROM memory m
             JOIN memory_fts_trigram f ON m.rowid = f.rowid
             WHERE memory_fts_trigram MATCH ?1
               AND (m.category != 'Conversation' OR m.session = ?3)
             ORDER BY rank
             LIMIT ?2"
        } else {
            "SELECT m.key
             FROM memory m
             JOIN memory_fts_trigram f ON m.rowid = f.rowid
             WHERE memory_fts_trigram MATCH ?1
             ORDER BY rank
             LIMIT ?2"
        };

        let mut stmt = conn.prepare_cached(sql)?;
        let keys: Vec<String> = if let Some(sess) = session {
            stmt.query_map(params![fts_query, k as i64, sess], |row| row.get(0))?
                .collect::<std::result::Result<_, _>>()?
        } else {
            stmt.query_map(params![fts_query, k as i64], |row| row.get(0))?
                .collect::<std::result::Result<_, _>>()?
        };
        Ok(keys)
    }

    fn fetch_by_keys(conn: &Connection, keys: &[String]) -> Result<Vec<MemoryEntry>> {
        if keys.is_empty() {
            return Ok(vec![]);
        }
        let placeholders: String = (1..=keys.len())
            .map(|i| format!("?{}", i))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT key, content, category, session, topic, agent_id FROM memory WHERE key IN ({})",
            placeholders
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(keys.iter()), |row| {
            Ok(row_to_entry(
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?;
        let mut map: std::collections::HashMap<String, MemoryEntry> = rows
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .map(|e| (e.key.clone(), e))
            .collect();

        Ok(keys.iter().filter_map(|k| map.remove(k)).collect())
    }

    fn filter_keys_by_scope(
        conn: &Connection,
        keys: Vec<String>,
        scope: &RecallScope,
    ) -> Result<Vec<String>> {
        if keys.is_empty() {
            return Ok(keys);
        }
        let placeholders: String = (1..=keys.len())
            .map(|i| format!("?{}", i))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT key, category, topic FROM memory WHERE key IN ({})",
            placeholders
        );
        let mut stmt = conn.prepare(&sql)?;
        let meta: std::collections::HashMap<String, (String, Option<String>)> = stmt
            .query_map(rusqlite::params_from_iter(keys.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?),
                ))
            })?
            .collect::<std::result::Result<_, _>>()?;

        Ok(keys
            .into_iter()
            .filter(|k| {
                if let Some((cat_str, topic)) = meta.get(k) {
                    let stub = MemoryEntry {
                        key: k.clone(),
                        content: String::new(),
                        category: str_to_category(cat_str),
                        session: None,
                        topic: topic.clone(),
                        agent_id: None,
                    };
                    scope_matches_entry(&stub, scope)
                } else {
                    false
                }
            })
            .collect())
    }

    /// Delete memory entries whose `updated_at` is older than `ttl_days`.
    pub async fn hygiene(&self, category: &Category, ttl_days: u32) -> Result<usize> {
        if ttl_days == 0 {
            return Ok(0);
        }
        let cat_str = category_to_str(category);
        let cutoff_secs = ttl_days as i64 * SECONDS_PER_DAY;
        let pool = self.pool.clone();
        let embed_dim = self.embed_dim;

        let deleted = tokio::task::spawn_blocking(move || -> Result<usize> {
            let mut conn = pool.get().map_err(|e| anyhow!("Pool error: {}", e))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let keys: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT key FROM memory
                     WHERE category = ?1
                       AND updated_at < (strftime('%s','now') - ?2)",
                )?;
                stmt.query_map(params![cat_str, cutoff_secs], |row| row.get(0))?
                    .collect::<std::result::Result<Vec<String>, _>>()?
            };

            for key in &keys {
                Self::delete_embedding_tx(&tx, embed_dim, key)?;
            }

            let n = tx.execute(
                "DELETE FROM memory
                 WHERE category = ?1
                   AND updated_at < (strftime('%s','now') - ?2)",
                params![cat_str, cutoff_secs],
            )?;

            tx.commit()?;
            Ok(n)
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))??;

        tracing::info!(
            category = %category_to_str(category),
            ttl_days,
            deleted,
            "memory_hygiene complete"
        );
        Ok(deleted)
    }
}

impl Default for SqliteMemory {
    fn default() -> Self {
        Self::new()
    }
}

// ── FTS5 query builders ───────────────────────────────────────────────────────

/// Tokenize a natural-language query into a safe FTS5 `OR` expression over
/// quoted terms so multi-word queries rank by BM25 instead of demanding an exact
/// contiguous phrase match.
fn build_fts5_word_query(query: &str) -> String {
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    for raw in query.split(|c: char| !c.is_alphanumeric() && c != '_') {
        let tok = raw.trim();
        if tok.chars().count() < 2 {
            continue;
        }
        let lower = tok.to_lowercase();
        if seen.insert(lower) {
            terms.push(format!("\"{}\"", tok.replace('"', "\"\"")));
            if terms.len() >= 12 {
                break;
            }
        }
    }
    terms.join(" OR ")
}

/// Extract terms with >= 3 Unicode scalar values suitable for FTS5 `trigram` matching
/// (especially effective for CJK phrases without spaces).
fn extract_trigram_terms(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in query.split(|c: char| c.is_whitespace() || is_cjk_or_ascii_punct(c)) {
        let tok = raw.trim();
        let char_count = tok.chars().count();
        if char_count >= 3 && seen.insert(tok.to_lowercase()) {
            // For long unbroken CJK clauses, emit sliding 3-char windows as well as short chunks
            if char_count > 6 && tok.chars().any(is_cjk) {
                let chars: Vec<char> = tok.chars().collect();
                for win in chars.windows(3).take(8) {
                    let s: String = win.iter().collect();
                    if seen.insert(s.clone()) {
                        out.push(s);
                    }
                }
            } else {
                out.push(tok.to_string());
            }
            if out.len() >= 10 {
                break;
            }
        }
    }
    out
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

fn is_cjk_or_ascii_punct(c: char) -> bool {
    c.is_ascii_punctuation()
        || matches!(
            c,
            '，' | '。'
                | '？'
                | '！'
                | '、'
                | '；'
                | '：'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '“'
                | '”'
                | '‘'
                | '’'
        )
}

fn escape_like_pattern(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(c);
            }
            other => out.push(other),
        }
    }
    out
}

// ── Schema setup ──────────────────────────────────────────────────────────────

fn setup_schema(conn: &mut Connection, embed_dim: usize) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS memory (
             key         TEXT    PRIMARY KEY,
             content     TEXT    NOT NULL,
             category    TEXT    NOT NULL DEFAULT 'Daily',
             session     TEXT,
             topic       TEXT,
             agent_id    TEXT,
             created_at  INTEGER NOT NULL DEFAULT (strftime('%s','now')),
             updated_at  INTEGER NOT NULL DEFAULT (strftime('%s','now'))
         );

         CREATE INDEX IF NOT EXISTS idx_memory_cat_updated
             ON memory(category, updated_at DESC);
         CREATE INDEX IF NOT EXISTS idx_memory_session_updated
             ON memory(session, updated_at DESC);
         CREATE INDEX IF NOT EXISTS idx_memory_cat_created
             ON memory(category, created_at);

         CREATE TABLE IF NOT EXISTS topics (
             topic_id        TEXT    PRIMARY KEY,
             label           TEXT,
             created_at      INTEGER NOT NULL DEFAULT (strftime('%s','now')),
             last_used_at    INTEGER NOT NULL DEFAULT (strftime('%s','now'))
         );

         CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts
             USING fts5(key UNINDEXED, content,
                        content='memory', content_rowid='rowid',
                        tokenize='unicode61');

         CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts_trigram
             USING fts5(key UNINDEXED, content,
                        content='memory', content_rowid='rowid',
                        tokenize='trigram');

         CREATE TRIGGER IF NOT EXISTS memory_ai
             AFTER INSERT ON memory BEGIN
                 INSERT INTO memory_fts(rowid, key, content)
                 VALUES (new.rowid, new.key, new.content);
             END;

         CREATE TRIGGER IF NOT EXISTS memory_au
             AFTER UPDATE ON memory BEGIN
                 INSERT INTO memory_fts(memory_fts, rowid, key, content)
                 VALUES ('delete', old.rowid, old.key, old.content);
                 INSERT INTO memory_fts(rowid, key, content)
                 VALUES (new.rowid, new.key, new.content);
             END;

         CREATE TRIGGER IF NOT EXISTS memory_ad
             AFTER DELETE ON memory BEGIN
                 INSERT INTO memory_fts(memory_fts, rowid, key, content)
                 VALUES ('delete', old.rowid, old.key, old.content);
             END;

         CREATE TRIGGER IF NOT EXISTS memory_tri_ai
             AFTER INSERT ON memory BEGIN
                 INSERT INTO memory_fts_trigram(rowid, key, content)
                 VALUES (new.rowid, new.key, new.content);
             END;

         CREATE TRIGGER IF NOT EXISTS memory_tri_au
             AFTER UPDATE ON memory BEGIN
                 INSERT INTO memory_fts_trigram(memory_fts_trigram, rowid, key, content)
                 VALUES ('delete', old.rowid, old.key, old.content);
                 INSERT INTO memory_fts_trigram(rowid, key, content)
                 VALUES (new.rowid, new.key, new.content);
             END;

         CREATE TRIGGER IF NOT EXISTS memory_tri_ad
             AFTER DELETE ON memory BEGIN
                 INSERT INTO memory_fts_trigram(memory_fts_trigram, rowid, key, content)
                 VALUES ('delete', old.rowid, old.key, old.content);
             END;
        ",
    )?;

    // Idempotent column migrations for existing databases
    let _ = conn.execute_batch("ALTER TABLE memory ADD COLUMN topic TEXT;");
    let _ = conn.execute_batch("ALTER TABLE memory ADD COLUMN agent_id TEXT;");

    #[cfg(feature = "sqlite-vec")]
    if embed_dim > 0 {
        conn.execute_batch(&format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS memory_vss
                 USING vec0(key TEXT PRIMARY KEY, embedding float[{dim}]);",
            dim = embed_dim
        ))?;
    }

    #[cfg(not(feature = "sqlite-vec"))]
    let _ = embed_dim;

    Ok(())
}

// ── helpers ───────────────────────────────────────────────────────────────────

fn category_to_str(cat: &Category) -> String {
    match cat {
        Category::Core => "Core".to_string(),
        Category::Daily => "Daily".to_string(),
        Category::Conversation => "Conversation".to_string(),
        Category::Global => "Global".to_string(),
        Category::Custom(s) => s.clone(),
    }
}

fn str_to_category(s: &str) -> Category {
    match s {
        "Core" => Category::Core,
        "Daily" => Category::Daily,
        "Conversation" => Category::Conversation,
        "Global" => Category::Global,
        other => Category::Custom(other.to_string()),
    }
}

fn row_to_entry(
    key: String,
    content: String,
    category: String,
    session: Option<String>,
    topic: Option<String>,
    agent_id: Option<String>,
) -> MemoryEntry {
    MemoryEntry {
        key,
        content,
        category: str_to_category(&category),
        session,
        topic,
        agent_id,
    }
}

fn scope_matches_entry(entry: &MemoryEntry, scope: &RecallScope) -> bool {
    match scope {
        RecallScope::Clean => false,
        RecallScope::Full => true,
        RecallScope::FactsOnly => entry.category != Category::Conversation,
        RecallScope::CurrentTopic { topic_id } => match entry.category {
            Category::Conversation => entry.topic.as_deref() == Some(topic_id.as_str()),
            _ => true,
        },
    }
}

// ── Memory trait impl (all DB I/O offloaded via spawn_blocking) ──────────────

#[async_trait]
impl Memory for SqliteMemory {
    fn name(&self) -> &str {
        "sqlite"
    }

    async fn store(
        &self,
        key: &str,
        content: &str,
        category: Category,
        session: Option<&str>,
        topic: Option<&str>,
    ) -> Result<()> {
        let cat_str = category_to_str(&category);

        // Only compute embeddings if the sqlite-vec index is actually enabled!
        let embedding: Option<Vec<f32>> = if self.has_vector_index() {
            if let Some(ref embedder) = self.embedder {
                match embedder.embed_one(content).await {
                    Ok(v) => Some(v),
                    Err(e) => {
                        tracing::warn!(
                            "Embedding failed for key '{}': {}; skipping vector index",
                            key,
                            e
                        );
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let pool = self.pool.clone();
        let embed_dim = self.embed_dim;
        let key_owned = key.to_string();
        let content_owned = content.to_string();
        let session_owned = session.map(str::to_string);
        let topic_owned = topic.map(str::to_string);

        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut conn = pool.get().map_err(|e| anyhow!("Pool error: {}", e))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO memory (key, content, category, session, topic)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(key) DO UPDATE SET
                     content    = excluded.content,
                     category   = excluded.category,
                     session    = excluded.session,
                     topic      = excluded.topic,
                     updated_at = strftime('%s','now')",
                params![
                    key_owned,
                    content_owned,
                    cat_str,
                    session_owned,
                    topic_owned
                ],
            )?;
            if let Some(ref emb) = embedding {
                Self::upsert_embedding_tx(&tx, embed_dim, &key_owned, emb)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))?
    }

    async fn recall(
        &self,
        query: &str,
        limit: usize,
        session: Option<&str>,
        scope: RecallScope,
    ) -> Result<Vec<MemoryEntry>> {
        if scope == RecallScope::Clean || limit == 0 {
            return Ok(vec![]);
        }

        let fetch_n = (limit * 3).max(20);

        // Compute query embedding asynchronously BEFORE entering spawn_blocking.
        #[cfg(feature = "sqlite-vec")]
        let query_vec_bytes: Option<Vec<u8>> = if self.has_vector_index() {
            if let Some(ref embedder) = self.embedder {
                match embedder.embed_one(query).await {
                    Ok(v) => Some(vec_to_bytes(&v)),
                    Err(e) => {
                        tracing::warn!("Query embedding failed: {}; falling back to FTS5", e);
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let pool = self.pool.clone();
        let query_owned = query.to_string();
        let session_owned = session.map(str::to_string);

        tokio::task::spawn_blocking(move || -> Result<Vec<MemoryEntry>> {
            let conn = pool.get().map_err(|e| anyhow!("Pool error: {}", e))?;
            let sess_ref = session_owned.as_deref();

            // Path A: Hybrid sqlite-vec + FTS5 + RRF
            #[cfg(feature = "sqlite-vec")]
            if let Some(ref q_bytes) = query_vec_bytes {
                let vec_keys =
                    Self::vector_search(&conn, q_bytes, fetch_n, sess_ref).unwrap_or_default();
                let fts_keys =
                    Self::fts_search(&conn, &query_owned, fetch_n, sess_ref).unwrap_or_default();
                if !vec_keys.is_empty() || !fts_keys.is_empty() {
                    let rrf = rrf_merge(&vec_keys, &fts_keys);
                    let top_keys: Vec<String> = rrf.into_iter().map(|r| r.key).collect();
                    let filtered = Self::filter_keys_by_scope(&conn, top_keys, &scope)?;
                    let slice = &filtered[..limit.min(filtered.len())];
                    return Self::fetch_by_keys(&conn, slice);
                }
            }

            // Path B: Dual FTS5 (unicode61 + trigram CJK)
            let fts_keys =
                Self::fts_search(&conn, &query_owned, fetch_n, sess_ref).unwrap_or_default();
            if !fts_keys.is_empty() {
                let filtered = Self::filter_keys_by_scope(&conn, fts_keys, &scope)?;
                let top_keys: Vec<String> = filtered.into_iter().take(limit).collect();
                return Self::fetch_by_keys(&conn, &top_keys);
            }

            // Path C: Escaped LIKE fallback (with fixed session predicate!)
            let like_pat = format!("%{}%", escape_like_pattern(&query_owned));
            let sql = if sess_ref.is_some() {
                "SELECT key, content, category, session, topic, agent_id FROM memory
                 WHERE content LIKE ?1 ESCAPE '\\'
                   AND (category != 'Conversation' OR session = ?2)
                 ORDER BY updated_at DESC
                 LIMIT ?3"
            } else {
                "SELECT key, content, category, session, topic, agent_id FROM memory
                 WHERE content LIKE ?1 ESCAPE '\\'
                 ORDER BY updated_at DESC
                 LIMIT ?2"
            };
            let mut stmt = conn.prepare_cached(sql)?;
            let entries: Vec<MemoryEntry> = if let Some(sess) = sess_ref {
                stmt.query_map(params![like_pat, sess, fetch_n as i64], |row| {
                    Ok(row_to_entry(
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
            } else {
                stmt.query_map(params![like_pat, fetch_n as i64], |row| {
                    Ok(row_to_entry(
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
            };

            Ok(entries
                .into_iter()
                .filter(|e| scope_matches_entry(e, &scope))
                .take(limit)
                .collect())
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))?
    }

    async fn get(&self, key: &str) -> Result<Option<MemoryEntry>> {
        let pool = self.pool.clone();
        let key_owned = key.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<MemoryEntry>> {
            let conn = pool.get().map_err(|e| anyhow!("Pool error: {}", e))?;
            let mut stmt = conn.prepare_cached(
                "SELECT key, content, category, session, topic, agent_id FROM memory WHERE key = ?1",
            )?;
            let mut rows = stmt.query(params![key_owned])?;
            if let Some(row) = rows.next()? {
                Ok(Some(row_to_entry(
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                )))
            } else {
                Ok(None)
            }
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))?
    }

    async fn list(
        &self,
        category: Option<&Category>,
        session: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let pool = self.pool.clone();
        let cat_str = category.map(category_to_str);
        let session_owned = session.map(str::to_string);

        tokio::task::spawn_blocking(move || -> Result<Vec<MemoryEntry>> {
            let conn = pool.get().map_err(|e| anyhow!("Pool error: {}", e))?;
            let sql = match (&cat_str, &session_owned) {
                (Some(_), Some(_)) => {
                    "SELECT key, content, category, session, topic, agent_id FROM memory
                     WHERE category = ?1 AND session = ?2
                     ORDER BY updated_at DESC"
                }
                (Some(_), None) => {
                    "SELECT key, content, category, session, topic, agent_id FROM memory
                     WHERE category = ?1 ORDER BY updated_at DESC"
                }
                (None, Some(_)) => {
                    "SELECT key, content, category, session, topic, agent_id FROM memory
                     WHERE session = ?1 ORDER BY updated_at DESC"
                }
                (None, None) => {
                    "SELECT key, content, category, session, topic, agent_id FROM memory
                     ORDER BY updated_at DESC"
                }
            };

            let mut stmt = conn.prepare_cached(sql)?;
            let entries = match (cat_str, session_owned) {
                (Some(cat), Some(sess)) => stmt
                    .query_map(params![cat, sess], |row| {
                        Ok(row_to_entry(
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?,
                (Some(cat), None) => stmt
                    .query_map(params![cat], |row| {
                        Ok(row_to_entry(
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?,
                (None, Some(sess)) => stmt
                    .query_map(params![sess], |row| {
                        Ok(row_to_entry(
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?,
                (None, None) => stmt
                    .query_map([], |row| {
                        Ok(row_to_entry(
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?,
            };
            Ok(entries)
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))?
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        let pool = self.pool.clone();
        let embed_dim = self.embed_dim;
        let key_owned = key.to_string();

        tokio::task::spawn_blocking(move || -> Result<bool> {
            let mut conn = pool.get().map_err(|e| anyhow!("Pool error: {}", e))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            Self::delete_embedding_tx(&tx, embed_dim, &key_owned)?;
            let affected = tx.execute("DELETE FROM memory WHERE key = ?1", params![key_owned])?;
            tx.commit()?;
            Ok(affected > 0)
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))?
    }

    async fn count(&self) -> Result<usize> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || -> Result<usize> {
            let conn = pool.get().map_err(|e| anyhow!("Pool error: {}", e))?;
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM memory", [], |row| row.get(0))?;
            Ok(count as usize)
        })
        .await
        .map_err(|e| anyhow!("spawn_blocking error: {}", e))?
    }

    async fn health_check(&self) -> bool {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let Ok(conn) = pool.get() else {
                return false;
            };
            conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                .is_ok()
        })
        .await
        .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recall_multiword_english_and_cjk_and_core_with_session() {
        let mem = SqliteMemory::new();
        mem.store(
            "user:stack",
            "We decided to deploy our Rust service on Kubernetes",
            Category::Core,
            None,
            None,
        )
        .await
        .unwrap();
        mem.store(
            "user:pref_zh",
            "用户偏好使用中文回复，并且喜欢简洁的技术方案",
            Category::Core,
            None,
            None,
        )
        .await
        .unwrap();

        // Multi-word non-contiguous English query + session filter must STILL return Core!
        let en = mem
            .recall(
                "Rust Kubernetes deploy",
                5,
                Some("sess-1"),
                RecallScope::Full,
            )
            .await
            .unwrap();
        assert_eq!(en.len(), 1);
        assert_eq!(en[0].key, "user:stack");

        // Chinese query without spaces must match via FTS5 trigram!
        let zh = mem
            .recall("中文回复技术方案", 5, Some("sess-1"), RecallScope::Full)
            .await
            .unwrap();
        assert_eq!(zh.len(), 1);
        assert_eq!(zh[0].key, "user:pref_zh");
    }
}
