//! Durable state: SQLite schema, sessions, checkpoints, plans/tasks, handoffs.
//!
//! The database uses WAL with `synchronous=FULL`, and each checkpoint is a
//! transactional snapshot of the conversation. This survives a kill -9: the
//! last committed snapshot is always readable.

pub mod checkpoint;

use crate::agent::plan::{Plan, StepStatus};
use crate::provider::types::Role;
use crate::provider::{Message, ToolCall};
use crate::tools::todo::TodoItem;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::debug;

pub const SESSION_ACTIVE: &str = "active";
pub const SESSION_IDLE: &str = "idle";
pub const SESSION_INTERRUPTED: &str = "interrupted";

#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub id: String,
    pub title: String,
    pub provider: String,
    pub model: String,
    pub cwd: String,
    pub status: String,
    pub turns: usize,
    pub created_at: i64,
    pub updated_at: i64,
}

impl SessionRecord {
    pub fn interrupted(&self) -> bool {
        self.status == SESSION_INTERRUPTED
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageSearchHit {
    pub session_id: String,
    pub title: String,
    pub role: String,
    pub seq: i64,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryCandidate {
    pub id: i64,
    pub project: String,
    pub kind: String,
    pub content: String,
    pub source_session: Option<String>,
    pub created_at: i64,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub session_id: String,
    pub index: usize,
    pub title: String,
    pub description: String,
    pub status: String,
    pub depends_on: Vec<String>,
    pub result: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Thread-safe handle to the SQLite database. Cheap to clone.
#[derive(Clone)]
pub struct StateStore {
    connection: Arc<Mutex<Connection>>,
    path: PathBuf,
    fts: bool,
}

impl StateStore {
    pub fn open() -> Result<Self> {
        Self::open_at(&default_path()?)
    }

    pub fn open_at(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }

        let mut connection = Connection::open(path)
            .with_context(|| format!("cannot open state database {}", path.display()))?;
        connection
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))
            .context("cannot enable WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.busy_timeout(Duration::from_secs(5))?;
        migrate(&mut connection)?;
        let fts = table_exists(&connection, "messages_fts")?;
        if fts {
            debug!("using FTS5 message search");
        } else {
            debug!("FTS5 unavailable; using LIKE message search");
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            // WAL/SHM files contain conversation data too.
            for suffix in ["-wal", "-shm"] {
                let sidecar = PathBuf::from(format!("{}{suffix}", path.display()));
                if sidecar.exists() {
                    let _ =
                        std::fs::set_permissions(sidecar, std::fs::Permissions::from_mode(0o600));
                }
            }
        }

        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            path: path.to_path_buf(),
            fts,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether FTS5-backed search is available for this database.
    pub fn fts_enabled(&self) -> bool {
        self.fts
    }

    /// Switch the WAL durability level for the next write.
    ///
    /// Intermediate checkpoints use `NORMAL` (still crash-safe; kill -9 keeps
    /// committed pages), while turn boundaries upgrade to `FULL`.
    pub fn set_synchronous(&self, level: &str) -> Result<()> {
        let connection = self.lock()?;
        connection.pragma_update(None, "synchronous", level)?;
        Ok(())
    }

    /// Index of the last message written for a session, or -1 when empty.
    pub fn last_seq(&self, session_id: &str) -> Result<i64> {
        let connection = self.lock()?;
        let seq = connection
            .query_row(
                "SELECT last_seq FROM sessions WHERE id=?1",
                params![session_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(-1);
        Ok(seq)
    }

    /// Delete sessions older than `cutoff` (Unix seconds). Returns the count.
    pub fn purge_sessions_before(&self, cutoff: i64) -> Result<usize> {
        let connection = self.lock()?;
        let deleted = connection.execute(
            "DELETE FROM sessions WHERE updated_at < ?1",
            params![cutoff],
        )?;
        Ok(deleted)
    }

    pub fn purge_all_sessions(&self) -> Result<usize> {
        let connection = self.lock()?;
        let deleted = connection.execute("DELETE FROM sessions", [])?;
        Ok(deleted)
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| anyhow::anyhow!("state database lock poisoned"))
    }

    pub fn insert_session(&self, session: &SessionRecord) -> Result<()> {
        let connection = self.lock()?;
        connection.execute(
            "INSERT INTO sessions
                (id, title, provider, model, cwd, status, turns, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
                title=excluded.title,
                provider=excluded.provider,
                model=excluded.model,
                cwd=excluded.cwd,
                status=excluded.status,
                turns=excluded.turns,
                updated_at=excluded.updated_at",
            params![
                session.id,
                session.title,
                session.provider,
                session.model,
                session.cwd,
                session.status,
                session.turns as i64,
                session.created_at,
                session.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn update_session_meta(&self, id: &str, title: &str, turns: usize) -> Result<()> {
        let connection = self.lock()?;
        connection.execute(
            "UPDATE sessions SET title=?2, turns=?3, updated_at=?4 WHERE id=?1",
            params![id, title, turns as i64, now_epoch()],
        )?;
        Ok(())
    }

    pub fn set_status(&self, id: &str, status: &str) -> Result<()> {
        let connection = self.lock()?;
        connection.execute(
            "UPDATE sessions SET status=?2, updated_at=?3 WHERE id=?1",
            params![id, status, now_epoch()],
        )?;
        Ok(())
    }

    /// Primary agent saved for a session (empty/missing means default).
    pub fn session_agent(&self, id: &str) -> Result<Option<String>> {
        let connection = self.lock()?;
        let agent: Option<String> = connection
            .query_row(
                "SELECT active_agent FROM sessions WHERE id=?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(agent.filter(|agent| !agent.is_empty()))
    }

    pub fn set_session_agent(&self, id: &str, agent: &str) -> Result<()> {
        let connection = self.lock()?;
        connection.execute(
            "UPDATE sessions SET active_agent=?2, updated_at=?3 WHERE id=?1",
            params![id, agent, now_epoch()],
        )?;
        Ok(())
    }

    pub fn set_active_session(&self, id: &str) -> Result<()> {
        {
            let connection = self.lock()?;
            connection.execute(
                "UPDATE sessions SET status=?1
                 WHERE status=?2 AND cwd=(SELECT cwd FROM sessions WHERE id=?3)",
                params![SESSION_IDLE, SESSION_ACTIVE, id],
            )?;
        }
        self.set_status(id, SESSION_ACTIVE)
    }

    pub fn list_sessions_for_cwd(&self, cwd: &str) -> Result<Vec<SessionRecord>> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT id, title, provider, model, cwd, status, turns, created_at, updated_at
             FROM sessions WHERE cwd=?1 ORDER BY updated_at DESC",
        )?;
        let rows = statement.query_map(params![cwd], map_session_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("cannot read sessions")
    }

    pub fn get_session(&self, id: &str) -> Result<Option<SessionRecord>> {
        let connection = self.lock()?;
        connection
            .query_row(
                "SELECT id, title, provider, model, cwd, status, turns, created_at, updated_at
                 FROM sessions WHERE id=?1",
                params![id],
                |row| {
                    Ok(SessionRecord {
                        id: row.get(0)?,
                        title: row.get(1)?,
                        provider: row.get(2)?,
                        model: row.get(3)?,
                        cwd: row.get(4)?,
                        status: row.get(5)?,
                        turns: row.get::<_, i64>(6)? as usize,
                        created_at: row.get(7)?,
                        updated_at: row.get(8)?,
                    })
                },
            )
            .optional()
            .context("cannot read session")
    }

    /// Copy a session's messages, plan, and todos into a new session.
    pub fn fork_session(&self, source_id: &str, title: Option<&str>) -> Result<SessionRecord> {
        let source = self
            .get_session(source_id)?
            .with_context(|| format!("unknown session '{source_id}'"))?;
        let now = now_epoch();
        let fork = SessionRecord {
            id: uuid::Uuid::new_v4().to_string(),
            title: title
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{} (fork)", source.title)),
            provider: source.provider.clone(),
            model: source.model.clone(),
            cwd: source.cwd.clone(),
            status: SESSION_ACTIVE.to_string(),
            turns: source.turns,
            created_at: now,
            updated_at: now,
        };

        {
            let mut connection = self.lock()?;
            let transaction = connection.transaction()?;
            transaction.execute(
                "INSERT INTO sessions
                    (id, title, provider, model, cwd, status, turns, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    fork.id,
                    fork.title,
                    fork.provider,
                    fork.model,
                    fork.cwd,
                    fork.status,
                    fork.turns as i64,
                    fork.created_at,
                    fork.updated_at,
                ],
            )?;
            transaction.execute(
                "INSERT INTO messages
                    (session_id, seq, role, content, tool_calls, tool_call_id)
                 SELECT ?1, seq, role, content, tool_calls, tool_call_id
                 FROM messages WHERE session_id=?2 ORDER BY seq",
                params![fork.id, source_id],
            )?;
            transaction.execute(
                "UPDATE sessions SET last_seq = COALESCE(
                    (SELECT MAX(seq) FROM messages WHERE session_id=?1), -1
                 ) WHERE id=?1",
                params![fork.id],
            )?;
            transaction.commit()?;
        }

        if let Some(plan) = self.load_plan(source_id)? {
            self.save_plan(&fork.id, &plan)?;
        }
        let todos = self.load_todos(source_id)?;
        if !todos.is_empty() {
            self.save_todos(&fork.id, &todos)?;
        }
        Ok(fork)
    }

    /// Mark sessions left `active` by a crash in this project as interrupted.
    pub fn mark_active_interrupted_for_cwd(&self, cwd: &str) -> Result<Vec<SessionRecord>> {
        {
            let connection = self.lock()?;
            connection.execute(
                "UPDATE sessions SET status=?1 WHERE status=?2 AND cwd=?3",
                params![SESSION_INTERRUPTED, SESSION_ACTIVE, cwd],
            )?;
        }
        Ok(self
            .list_sessions_for_cwd(cwd)?
            .into_iter()
            .filter(SessionRecord::interrupted)
            .collect())
    }

    pub fn delete_session(&self, id: &str) -> Result<()> {
        let connection = self.lock()?;
        connection.execute("DELETE FROM sessions WHERE id=?1", params![id])?;
        Ok(())
    }

    /// Transactional full-snapshot checkpoint.
    pub fn save_checkpoint(
        &self,
        session_id: &str,
        messages: &[Message],
        kind: &str,
    ) -> Result<()> {
        let _timing = crate::trace::db();
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let now = now_epoch();
        transaction.execute(
            "INSERT OR IGNORE INTO sessions
                (id, title, provider, model, cwd, status, turns, created_at, updated_at)
             VALUES (?1, ?2, '', '', '', ?3, 0, ?4, ?4)",
            params![session_id, "Session", SESSION_IDLE, now],
        )?;
        transaction.execute(
            "DELETE FROM messages WHERE session_id=?1",
            params![session_id],
        )?;
        for (seq, message) in messages.iter().enumerate() {
            let tool_calls =
                serde_json::to_string(&message.tool_calls).context("cannot encode tool calls")?;
            let content = message.content.as_deref().map(crate::redact::redact);
            transaction.execute(
                "INSERT INTO messages
                    (session_id, seq, role, content, tool_calls, tool_call_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    session_id,
                    seq as i64,
                    message.role.as_str(),
                    content,
                    crate::redact::redact(&tool_calls),
                    message.tool_call_id,
                ],
            )?;
        }
        transaction.execute(
            "INSERT INTO checkpoints (session_id, kind, created_at) VALUES (?1, ?2, ?3)",
            params![session_id, kind, now],
        )?;
        transaction.execute(
            "UPDATE sessions SET updated_at=?2, last_seq=?3 WHERE id=?1",
            params![session_id, now, messages.len() as i64 - 1],
        )?;
        transaction.execute(
            "DELETE FROM checkpoints WHERE session_id=?1 AND id NOT IN (
                SELECT id FROM checkpoints WHERE session_id=?1 ORDER BY id DESC LIMIT 50
             )",
            params![session_id],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Incrementally write messages starting at `start_seq`.
    ///
    /// Rows that already exist are updated in place; only the new/changed tail
    /// is touched. Redaction happens here, once, on the way to disk. Any stale
    /// rows at or after the new tail are removed so a rewound conversation
    /// never leaves ghosts behind.
    pub fn append_messages(
        &self,
        session_id: &str,
        start_seq: i64,
        messages: &[Message],
    ) -> Result<()> {
        let _timing = crate::trace::db();
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let now = now_epoch();
        transaction.execute(
            "INSERT OR IGNORE INTO sessions
                (id, title, provider, model, cwd, status, turns, created_at, updated_at)
             VALUES (?1, ?2, '', '', '', ?3, 0, ?4, ?4)",
            params![session_id, "Session", SESSION_IDLE, now],
        )?;
        let start = start_seq.max(0);
        for (offset, message) in messages.iter().enumerate() {
            let seq = start + offset as i64;
            let tool_calls =
                serde_json::to_string(&message.tool_calls).context("cannot encode tool calls")?;
            let content = message.content.as_deref().map(crate::redact::redact);
            transaction.execute(
                "INSERT INTO messages
                    (session_id, seq, role, content, tool_calls, tool_call_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(session_id, seq) DO UPDATE SET
                    role=excluded.role,
                    content=excluded.content,
                    tool_calls=excluded.tool_calls,
                    tool_call_id=excluded.tool_call_id",
                params![
                    session_id,
                    seq,
                    message.role.as_str(),
                    content,
                    crate::redact::redact(&tool_calls),
                    message.tool_call_id,
                ],
            )?;
        }
        let end = start + messages.len() as i64;
        transaction.execute(
            "DELETE FROM messages WHERE session_id=?1 AND seq >= ?2",
            params![session_id, end],
        )?;
        transaction.execute(
            "UPDATE sessions SET updated_at=?2, last_seq=?3 WHERE id=?1",
            params![session_id, now, end - 1],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn load_messages(&self, session_id: &str) -> Result<Vec<Message>> {
        let _timing = crate::trace::db();
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT role, content, tool_calls, tool_call_id
             FROM messages WHERE session_id=?1 ORDER BY seq",
        )?;
        let rows = statement.query_map(params![session_id], |row| {
            let role: String = row.get(0)?;
            let content: Option<String> = row.get(1)?;
            let tool_calls: String = row.get(2)?;
            let tool_call_id: Option<String> = row.get(3)?;
            Ok((role, content, tool_calls, tool_call_id))
        })?;

        let mut messages = Vec::new();
        for row in rows {
            let (role, content, tool_calls, tool_call_id) = row?;
            let role = match role.as_str() {
                "system" => Role::System,
                "user" => Role::User,
                "assistant" => Role::Assistant,
                "tool" => Role::Tool,
                _ => Role::User,
            };
            let tool_calls: Vec<ToolCall> = serde_json::from_str(&tool_calls).unwrap_or_default();
            messages.push(Message {
                role,
                content,
                images: Vec::new(),
                tool_calls,
                tool_call_id,
            });
        }
        Ok(messages)
    }

    pub fn save_plan(&self, session_id: &str, plan: &Plan) -> Result<()> {
        let plan_json = serde_json::to_string(plan).context("cannot encode plan")?;
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let now = now_epoch();
        transaction.execute(
            "INSERT INTO plans (session_id, plan_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(session_id) DO UPDATE SET plan_json=excluded.plan_json,
                                                   updated_at=excluded.updated_at",
            params![session_id, plan_json, now],
        )?;
        transaction.execute("DELETE FROM tasks WHERE session_id=?1", params![session_id])?;
        for (index, step) in plan.steps.iter().enumerate() {
            let id = task_id(session_id, index);
            let depends_on = if index == 0 {
                Vec::new()
            } else {
                vec![task_id(session_id, index - 1)]
            };
            transaction.execute(
                "INSERT INTO tasks
                    (id, session_id, idx, title, description, status, depends_on, result, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, NULL, ?7, ?7)",
                params![
                    id,
                    session_id,
                    index as i64,
                    step.description,
                    step_status(step.status),
                    serde_json::to_string(&depends_on)?,
                    now,
                ],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn clear_plan(&self, session_id: &str) -> Result<()> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        transaction.execute("DELETE FROM plans WHERE session_id=?1", params![session_id])?;
        transaction.execute("DELETE FROM tasks WHERE session_id=?1", params![session_id])?;
        transaction.commit()?;
        Ok(())
    }

    /// Full-text-ish search over stored messages for one project.
    pub fn search_messages(
        &self,
        cwd: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MessageSearchHit>> {
        let _timing = crate::trace::db();
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        if self.fts
            && let Ok(hits) = self.search_messages_fts(cwd, query, limit)
        {
            return Ok(hits);
        }
        let connection = self.lock()?;
        let pattern = format!("%{}%", query);
        let mut statement = connection.prepare(
            "SELECT m.session_id, s.title, m.role, m.seq, m.content
             FROM messages m JOIN sessions s ON s.id = m.session_id
             WHERE s.cwd = ?1 AND m.content LIKE ?2
             ORDER BY m.id DESC LIMIT ?3",
        )?;
        let rows = statement.query_map(params![cwd, pattern, limit as i64], |row| {
            Ok(MessageSearchHit {
                session_id: row.get(0)?,
                title: row.get(1)?,
                role: row.get(2)?,
                seq: row.get(3)?,
                content: row.get(4)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .context("cannot search messages")
    }

    fn search_messages_fts(
        &self,
        cwd: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MessageSearchHit>> {
        let connection = self.lock()?;
        let pattern = fts_query(query);
        // FTS5 has to score every match when ordering by bm25, which turns a
        // common term into a full-corpus sort. Instead take the most recent
        // matches (FTS yields rowids in order, so this stops early) and rank
        // that bounded window with a cheap term-frequency score.
        let scan_limit = (limit.saturating_mul(20)).clamp(200, 2_000);
        let mut statement = connection.prepare(
            "SELECT session_id, title, role, seq, content
             FROM messages_fts
             WHERE cwd = ?1 AND messages_fts MATCH ?2
             ORDER BY rowid DESC LIMIT ?3",
        )?;
        let rows = statement.query_map(params![cwd, pattern, scan_limit as i64], |row| {
            Ok(MessageSearchHit {
                session_id: row.get(0)?,
                title: row.get(1)?,
                role: row.get(2)?,
                seq: row.get(3)?,
                content: row.get(4)?,
            })
        })?;
        let hits = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|term| term.to_lowercase())
            .filter(|term| !term.is_empty())
            .collect();
        let mut scored: Vec<(i64, MessageSearchHit)> = hits
            .into_iter()
            .map(|hit| (search_score(&hit, &terms), hit))
            .collect();
        scored.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| right.1.seq.cmp(&left.1.seq))
        });
        Ok(scored.into_iter().take(limit).map(|(_, hit)| hit).collect())
    }

    /// Record a checkpoint marker without touching message rows.
    pub fn save_checkpoint_marker(&self, session_id: &str, kind: &str) -> Result<()> {
        let _timing = crate::trace::db();
        let connection = self.lock()?;
        connection.execute(
            "INSERT INTO checkpoints (session_id, kind, created_at) VALUES (?1, ?2, ?3)",
            params![session_id, kind, now_epoch()],
        )?;
        connection.execute(
            "DELETE FROM checkpoints WHERE session_id=?1 AND id NOT IN (
                SELECT id FROM checkpoints WHERE session_id=?1 ORDER BY id DESC LIMIT 50
             )",
            params![session_id],
        )?;
        Ok(())
    }

    /// Store a candidate fact, returning false when it is a duplicate.
    pub fn add_memory_candidate(
        &self,
        project: &str,
        kind: &str,
        content: &str,
        source_session: Option<&str>,
    ) -> Result<bool> {
        let fingerprint = crate::autolearn::normalize(content);
        if fingerprint.is_empty() {
            return Ok(false);
        }
        let connection = self.lock()?;
        let inserted = connection.execute(
            "INSERT OR IGNORE INTO memories
                (project, kind, content, fingerprint, source_session, created_at, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending')",
            params![
                project,
                kind,
                content.trim(),
                fingerprint,
                source_session,
                now_epoch()
            ],
        )?;
        Ok(inserted > 0)
    }

    pub fn list_memory_candidates(
        &self,
        project: &str,
        status: Option<&str>,
    ) -> Result<Vec<MemoryCandidate>> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT id, project, kind, content, source_session, created_at, status
             FROM memories
             WHERE project=?1 AND (?2 IS NULL OR status=?2)
             ORDER BY id",
        )?;
        let rows = statement.query_map(params![project, status], |row| {
            Ok(MemoryCandidate {
                id: row.get(0)?,
                project: row.get(1)?,
                kind: row.get(2)?,
                content: row.get(3)?,
                source_session: row.get(4)?,
                created_at: row.get(5)?,
                status: row.get(6)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .context("cannot read memory candidates")
    }

    pub fn set_memory_status(&self, id: i64, status: &str) -> Result<bool> {
        let connection = self.lock()?;
        let changed = connection.execute(
            "UPDATE memories SET status=?2 WHERE id=?1",
            params![id, status],
        )?;
        Ok(changed > 0)
    }

    pub fn count_pending_memories(&self, project: &str) -> Result<usize> {
        let connection = self.lock()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM memories WHERE project=?1 AND status='pending'",
            params![project],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    pub fn save_todos(&self, session_id: &str, todos: &[TodoItem]) -> Result<()> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        transaction.execute("DELETE FROM todos WHERE session_id=?1", params![session_id])?;
        for (index, todo) in todos.iter().enumerate() {
            transaction.execute(
                "INSERT INTO todos (session_id, idx, content, status, active_form)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    session_id,
                    index as i64,
                    todo.content,
                    todo.status,
                    todo.active_form,
                ],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn load_todos(&self, session_id: &str) -> Result<Vec<TodoItem>> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT content, status, active_form FROM todos WHERE session_id=?1 ORDER BY idx",
        )?;
        let rows = statement.query_map(params![session_id], |row| {
            Ok(TodoItem {
                content: row.get(0)?,
                status: row.get(1)?,
                active_form: row.get(2)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .context("cannot read todos")
    }

    pub fn load_plan(&self, session_id: &str) -> Result<Option<Plan>> {
        let connection = self.lock()?;
        let plan_json: Option<String> = connection
            .query_row(
                "SELECT plan_json FROM plans WHERE session_id=?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        match plan_json {
            Some(json) => Ok(Some(serde_json::from_str(&json)?)),
            None => Ok(None),
        }
    }

    pub fn list_tasks(&self, session_id: &str) -> Result<Vec<TaskRecord>> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT id, session_id, idx, title, description, status, depends_on, result,
                    created_at, updated_at
             FROM tasks WHERE session_id=?1 ORDER BY idx",
        )?;
        let rows = statement.query_map(params![session_id], |row| {
            let depends_on: String = row.get(6)?;
            Ok(TaskRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                index: row.get::<_, i64>(2)? as usize,
                title: row.get(3)?,
                description: row.get(4)?,
                status: row.get(5)?,
                depends_on: serde_json::from_str(&depends_on).unwrap_or_default(),
                result: row.get(7)?,
                created_at: row.get(8)?,
                updated_at: row.get(9)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("cannot read tasks")
    }

    pub fn update_task_status(
        &self,
        session_id: &str,
        index: usize,
        status: StepStatus,
    ) -> Result<()> {
        let connection = self.lock()?;
        connection.execute(
            "UPDATE tasks SET status=?3, updated_at=?4 WHERE id=?1 AND session_id=?2",
            params![
                task_id(session_id, index),
                session_id,
                step_status(status),
                now_epoch()
            ],
        )?;
        Ok(())
    }

    pub fn save_handoff(&self, session_id: &str, path: &str, summary: &str) -> Result<()> {
        let connection = self.lock()?;
        connection.execute(
            "INSERT INTO handoffs (session_id, path, summary, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![session_id, path, summary, now_epoch()],
        )?;
        Ok(())
    }
}

fn map_session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    Ok(SessionRecord {
        id: row.get(0)?,
        title: row.get(1)?,
        provider: row.get(2)?,
        model: row.get(3)?,
        cwd: row.get(4)?,
        status: row.get(5)?,
        turns: row.get::<_, i64>(6)? as usize,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn migrate(connection: &mut Connection) -> Result<()> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version < 1 {
        connection.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                provider TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL DEFAULT '',
                cwd TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'idle',
                turns INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                seq INTEGER NOT NULL,
                role TEXT NOT NULL,
                content TEXT,
                tool_calls TEXT NOT NULL DEFAULT '[]',
                tool_call_id TEXT,
                UNIQUE(session_id, seq)
            );

            CREATE TABLE IF NOT EXISTS checkpoints (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                kind TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS plans (
                session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
                plan_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS tasks (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                idx INTEGER NOT NULL,
                title TEXT NOT NULL,
                description TEXT,
                status TEXT NOT NULL,
                depends_on TEXT NOT NULL DEFAULT '[]',
                result TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS handoffs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                path TEXT NOT NULL,
                summary TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id, seq);
            CREATE INDEX IF NOT EXISTS idx_checkpoints_session ON checkpoints(session_id, id);
            CREATE INDEX IF NOT EXISTS idx_tasks_session ON tasks(session_id, idx);
            PRAGMA user_version = 1;
            "#,
        )?;
        debug!(version = 1, "applied state database migration");
    }
    if version < 2 {
        connection.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS todos (
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                idx INTEGER NOT NULL,
                content TEXT NOT NULL,
                status TEXT NOT NULL,
                active_form TEXT,
                PRIMARY KEY (session_id, idx)
            );
            PRAGMA user_version = 2;
            "#,
        )?;
        debug!(version = 2, "applied state database migration");
    }
    if version < 3 {
        connection.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS memories (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                project TEXT NOT NULL,
                kind TEXT NOT NULL,
                content TEXT NOT NULL,
                fingerprint TEXT NOT NULL,
                source_session TEXT,
                created_at INTEGER NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                UNIQUE(project, fingerprint)
            );
            CREATE INDEX IF NOT EXISTS idx_memories_project ON memories(project, status);
            PRAGMA user_version = 3;
            "#,
        )?;
        debug!(version = 3, "applied state database migration");
    }
    if version < 4 {
        if !column_exists(connection, "sessions", "last_seq")? {
            connection.execute_batch(
                r#"
                ALTER TABLE sessions ADD COLUMN last_seq INTEGER NOT NULL DEFAULT -1;
                "#,
            )?;
        }
        connection.execute_batch(
            r#"
            UPDATE sessions SET last_seq =
                COALESCE((SELECT MAX(m.seq) + 1 FROM messages m WHERE m.session_id = sessions.id), 0) - 1;
            PRAGMA user_version = 4;
            "#,
        )?;
        debug!(version = 4, "applied state database migration");
    }
    if version < 5 {
        // FTS5 is optional: a bundled SQLite without it simply keeps using the
        // LIKE fallback. The user_version still advances so we do not retry on
        // every open.
        let result = create_fts_schema(connection, false);
        if let Err(err) = &result {
            debug!(error = %err, "FTS5 unavailable; search will use LIKE");
        }
        connection.execute_batch("PRAGMA user_version = 5;")?;
        debug!(version = 5, "applied state database migration");
    }
    if version < 6 {
        // v5 duplicated the message rows in the index but still needed a join
        // per match to filter by project. v6 denormalizes the session fields
        // into the FTS row. Fresh databases already have the new shape.
        let legacy = table_exists(connection, "messages_fts")?
            && !column_exists(connection, "messages_fts", "cwd")?;
        if legacy {
            let result = create_fts_schema(connection, true);
            if let Err(err) = &result {
                debug!(error = %err, "cannot migrate FTS index; search will use LIKE");
            }
        }
        connection.execute_batch("PRAGMA user_version = 6;")?;
        debug!(version = 6, "applied state database migration");
    }
    if version < 7 {
        if !column_exists(connection, "sessions", "active_agent")? {
            connection.execute_batch(
                "ALTER TABLE sessions ADD COLUMN active_agent TEXT NOT NULL DEFAULT '';",
            )?;
        }
        connection.execute_batch("PRAGMA user_version = 7;")?;
        debug!(version = 7, "applied state database migration");
    }
    Ok(())
}

/// (Re)build the FTS5 index and its sync triggers.
///
/// The session cwd/title are denormalized so a project-scoped search never has
/// to join every matching row back to `sessions` or `messages`.
fn create_fts_schema(connection: &Connection, replace: bool) -> Result<()> {
    if replace {
        connection.execute_batch(
            r#"
            DROP TRIGGER IF EXISTS messages_fts_ai;
            DROP TRIGGER IF EXISTS messages_fts_au;
            DROP TRIGGER IF EXISTS messages_fts_ad;
            DROP TRIGGER IF EXISTS sessions_fts_au;
            DROP TABLE IF EXISTS messages_fts;
            "#,
        )?;
    }
    connection.execute_batch(
        r#"
        CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
            content,
            session_id UNINDEXED,
            role UNINDEXED,
            seq UNINDEXED,
            cwd UNINDEXED,
            title UNINDEXED,
            tokenize='unicode61'
        );
        CREATE TRIGGER IF NOT EXISTS messages_fts_ai AFTER INSERT ON messages BEGIN
            INSERT INTO messages_fts(rowid, content, session_id, role, seq, cwd, title)
            VALUES (
                new.id,
                new.content,
                new.session_id,
                new.role,
                new.seq,
                COALESCE((SELECT cwd FROM sessions WHERE id = new.session_id), ''),
                COALESCE((SELECT title FROM sessions WHERE id = new.session_id), '')
            );
        END;
        CREATE TRIGGER IF NOT EXISTS messages_fts_au AFTER UPDATE OF content ON messages BEGIN
            UPDATE messages_fts SET content = new.content WHERE rowid = old.id;
        END;
        CREATE TRIGGER IF NOT EXISTS messages_fts_ad AFTER DELETE ON messages BEGIN
            DELETE FROM messages_fts WHERE rowid = old.id;
        END;
        CREATE TRIGGER IF NOT EXISTS sessions_fts_au AFTER UPDATE OF title ON sessions BEGIN
            UPDATE messages_fts SET title = new.title WHERE session_id = new.id;
        END;
        "#,
    )?;
    if replace {
        connection.execute_batch(
            r#"
            INSERT INTO messages_fts(rowid, content, session_id, role, seq, cwd, title)
            SELECT m.id, m.content, m.session_id, m.role, m.seq, s.cwd, s.title
            FROM messages m JOIN sessions s ON s.id = m.session_id;
            "#,
        )?;
    }
    Ok(())
}

fn table_exists(connection: &Connection, name: &str) -> Result<bool> {
    let exists: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE name=?1 LIMIT 1",
            params![name],
            |row| row.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

fn column_exists(connection: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn search_score(hit: &MessageSearchHit, terms: &[String]) -> i64 {
    let content = hit.content.to_lowercase();
    let title = hit.title.to_lowercase();
    let mut score = 0i64;
    for term in terms {
        let occurrences = content.match_indices(term.as_str()).count() as i64;
        if occurrences > 0 {
            score += 10 + occurrences.min(5) * 2;
        }
        if title.contains(term.as_str()) {
            score += 4;
        }
    }
    if hit.role == "user" {
        score += 1;
    }
    score
}

/// Translate a user query into a safe FTS5 expression.
fn fts_query(query: &str) -> String {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| {
            term.trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .to_string()
        })
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect();
    if terms.is_empty() {
        format!("\"{}\"", query.replace('"', "\"\""))
    } else {
        terms.join(" ")
    }
}

fn task_id(session_id: &str, index: usize) -> String {
    format!("{session_id}:{index}")
}

fn step_status(status: StepStatus) -> &'static str {
    match status {
        StepStatus::Pending => "pending",
        StepStatus::Running => "running",
        StepStatus::Done => "done",
        StepStatus::Failed => "failed",
        StepStatus::Skipped => "skipped",
    }
}

pub fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

pub fn default_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("PALICODE_DB")
        && !path.is_empty()
    {
        return Ok(PathBuf::from(path));
    }
    let base = dirs::data_dir().context("cannot determine data directory")?;
    Ok(base.join("palicode").join("palicode.db"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::plan::{Plan, PlanStep, Risk};
    use tempfile::tempdir;

    fn store() -> (StateStore, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let store = StateStore::open_at(&dir.path().join("test.db")).unwrap();
        (store, dir)
    }

    fn session_record(id: &str, status: &str) -> SessionRecord {
        SessionRecord {
            id: id.to_string(),
            title: "Test session".to_string(),
            provider: "ollama".to_string(),
            model: "qwen3.5:9b".to_string(),
            cwd: "/tmp/work".to_string(),
            status: status.to_string(),
            turns: 2,
            created_at: now_epoch(),
            updated_at: now_epoch(),
        }
    }

    #[test]
    fn sessions_round_trip_and_crash_marking() {
        let (store, _dir) = store();
        store
            .insert_session(&session_record("a", SESSION_ACTIVE))
            .unwrap();
        store
            .insert_session(&session_record("b", SESSION_IDLE))
            .unwrap();
        let sessions = store.list_sessions_for_cwd("/tmp/work").unwrap();
        assert_eq!(sessions.len(), 2);

        let interrupted = store.mark_active_interrupted_for_cwd("/tmp/work").unwrap();
        assert_eq!(interrupted.len(), 1);
        assert_eq!(interrupted[0].id, "a");
        assert_eq!(
            store.get_session("a").unwrap().unwrap().status,
            SESSION_INTERRUPTED
        );
        assert_eq!(
            store.get_session("b").unwrap().unwrap().status,
            SESSION_IDLE
        );
    }

    #[test]
    fn sessions_are_scoped_to_a_project() {
        let (store, _dir) = store();
        let mut first = session_record("a", SESSION_ACTIVE);
        first.cwd = "/project/one".to_string();
        let mut second = session_record("b", SESSION_ACTIVE);
        second.cwd = "/project/two".to_string();
        store.insert_session(&first).unwrap();
        store.insert_session(&second).unwrap();

        let one = store.list_sessions_for_cwd("/project/one").unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].id, "a");

        let interrupted = store
            .mark_active_interrupted_for_cwd("/project/one")
            .unwrap();
        assert_eq!(interrupted.len(), 1);
        assert_eq!(interrupted[0].id, "a");
        assert_eq!(
            store.get_session("b").unwrap().unwrap().status,
            SESSION_ACTIVE
        );
        let two = store.list_sessions_for_cwd("/project/two").unwrap();
        assert_eq!(two[0].status, SESSION_ACTIVE);
    }

    #[test]
    fn memory_candidates_dedupe_and_transition() {
        let (store, _dir) = store();
        assert!(
            store
                .add_memory_candidate("/tmp/work", "note", "Always use rustfmt", None)
                .unwrap()
        );
        assert!(
            !store
                .add_memory_candidate("/tmp/work", "turn", "- always   use RUSTFMT", Some("s"))
                .unwrap()
        );
        let candidates = store
            .list_memory_candidates("/tmp/work", Some("pending"))
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].content, "Always use rustfmt");
        assert_eq!(store.count_pending_memories("/tmp/work").unwrap(), 1);
        assert!(store.set_memory_status(candidates[0].id, "merged").unwrap());
        assert_eq!(store.count_pending_memories("/tmp/work").unwrap(), 0);
        assert_eq!(
            store
                .list_memory_candidates("/tmp/work", Some("merged"))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn fork_copies_messages_plan_and_todos() {
        let (store, _dir) = store();
        store
            .insert_session(&session_record("source", SESSION_ACTIVE))
            .unwrap();
        let messages = vec![
            Message::user("first"),
            Message::assistant(Some("answer".to_string()), Vec::new()),
        ];
        store
            .save_checkpoint("source", &messages, "turn_end")
            .unwrap();
        let plan = Plan {
            title: "Plan".to_string(),
            goal: "goal".to_string(),
            steps: vec![PlanStep {
                description: "step".to_string(),
                files: vec!["src/main.rs".to_string()],
                risk: Risk::Low,
                status: StepStatus::Pending,
            }],
            notes: None,
        };
        store.save_plan("source", &plan).unwrap();
        let todos = vec![TodoItem {
            content: "task".to_string(),
            status: "pending".to_string(),
            active_form: None,
        }];
        store.save_todos("source", &todos).unwrap();

        let fork = store.fork_session("source", Some("Fork title")).unwrap();
        assert_ne!(fork.id, "source");
        assert_eq!(fork.title, "Fork title");
        assert_eq!(fork.turns, 2);
        let forked_messages = store.load_messages(&fork.id).unwrap();
        assert_eq!(forked_messages.len(), messages.len());
        for (left, right) in forked_messages.iter().zip(messages.iter()) {
            assert_eq!(left.role, right.role);
            assert_eq!(left.content, right.content);
        }
        assert_eq!(store.load_plan(&fork.id).unwrap().unwrap().title, "Plan");
        assert_eq!(store.load_todos(&fork.id).unwrap(), todos);

        // The fork is independent: clearing the source leaves the fork intact.
        store.clear_plan("source").unwrap();
        assert!(store.load_plan(&fork.id).unwrap().is_some());
    }

    #[test]
    fn checkpoints_round_trip_messages() {
        let (store, _dir) = store();
        store
            .insert_session(&session_record("s", SESSION_ACTIVE))
            .unwrap();
        let messages = vec![
            Message::system("sys"),
            Message::user("hello"),
            Message::assistant(
                Some("calling".to_string()),
                vec![ToolCall {
                    id: "call_1".to_string(),
                    name: "read_file".to_string(),
                    arguments: "{\"path\":\"a\"}".to_string(),
                }],
            ),
            Message::tool_result("call_1", "contents"),
        ];
        store
            .save_checkpoint("s", &messages, "tool_result")
            .unwrap();
        let loaded = store.load_messages("s").unwrap();
        assert_eq!(loaded.len(), 4);
        assert_eq!(loaded[1].content.as_deref(), Some("hello"));
        assert_eq!(loaded[2].tool_calls[0].name, "read_file");
        assert_eq!(loaded[3].tool_call_id.as_deref(), Some("call_1"));

        store
            .save_checkpoint("s", &messages[..2], "turn_end")
            .unwrap();
        assert_eq!(store.load_messages("s").unwrap().len(), 2);
    }

    #[test]
    fn session_agent_persists() {
        let (store, _dir) = store();
        store
            .insert_session(&session_record("s", SESSION_ACTIVE))
            .unwrap();
        assert!(store.session_agent("s").unwrap().is_none());
        store.set_session_agent("s", "plan").unwrap();
        assert_eq!(store.session_agent("s").unwrap().as_deref(), Some("plan"));
    }

    #[test]
    fn todos_round_trip() {
        let (store, _dir) = store();
        store
            .insert_session(&session_record("s", SESSION_ACTIVE))
            .unwrap();
        let todos = vec![
            TodoItem {
                content: "first".to_string(),
                status: "completed".to_string(),
                active_form: None,
            },
            TodoItem {
                content: "second".to_string(),
                status: "in_progress".to_string(),
                active_form: Some("working on second".to_string()),
            },
        ];
        store.save_todos("s", &todos).unwrap();
        assert_eq!(store.load_todos("s").unwrap(), todos);
        store.save_todos("s", &[]).unwrap();
        assert!(store.load_todos("s").unwrap().is_empty());
    }

    #[test]
    fn append_messages_is_incremental_and_survives_reopen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.db");
        let store = StateStore::open_at(&path).unwrap();
        store
            .insert_session(&session_record("s", SESSION_ACTIVE))
            .unwrap();
        let base: Vec<Message> = (0..1_000)
            .map(|index| Message::user(format!("message {index}")))
            .collect();
        store.append_messages("s", 0, &base).unwrap();
        assert_eq!(store.last_seq("s").unwrap(), 999);
        assert_eq!(store.load_messages("s").unwrap().len(), 1_000);

        // Updating one row and appending a tail must not duplicate anything.
        let mut updated = base.clone();
        updated[500] = Message::user("changed content");
        updated.push(Message::assistant(Some("tail".to_string()), Vec::new()));
        store.append_messages("s", 500, &updated[500..]).unwrap();
        let loaded = store.load_messages("s").unwrap();
        assert_eq!(loaded.len(), 1_001);
        assert_eq!(loaded[500].content.as_deref(), Some("changed content"));
        assert_eq!(loaded[1_000].content.as_deref(), Some("tail"));

        // Shrinking the tail removes the stale rows.
        store.append_messages("s", 999, &[]).unwrap();
        assert_eq!(store.load_messages("s").unwrap().len(), 999);
        assert_eq!(store.last_seq("s").unwrap(), 998);

        // Reopening is what a kill -9 leaves behind: committed rows readable.
        drop(store);
        let reopened = StateStore::open_at(&path).unwrap();
        assert_eq!(reopened.load_messages("s").unwrap().len(), 999);
        assert_eq!(reopened.last_seq("s").unwrap(), 998);
    }

    #[test]
    fn incremental_writes_keep_search_in_sync() {
        let (store, _dir) = store();
        store
            .insert_session(&session_record("s", SESSION_ACTIVE))
            .unwrap();
        store
            .append_messages("s", 0, &[Message::user("alpha needle")])
            .unwrap();
        assert_eq!(
            store
                .search_messages("/tmp/work", "needle", 10)
                .unwrap()
                .len(),
            1
        );

        store
            .append_messages("s", 0, &[Message::user("beta not present")])
            .unwrap();
        assert!(
            store
                .search_messages("/tmp/work", "needle", 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .search_messages("/tmp/work", "beta", 10)
                .unwrap()
                .len(),
            1
        );

        store.append_messages("s", 0, &[]).unwrap();
        assert!(
            store
                .search_messages("/tmp/work", "beta", 10)
                .unwrap()
                .is_empty()
        );

        // The LIKE fallback must agree with the FTS path.
        let mut fallback = store.clone();
        fallback.fts = false;
        store
            .append_messages("s", 0, &[Message::user("gamma needle")])
            .unwrap();
        assert_eq!(
            fallback
                .search_messages("/tmp/work", "gamma", 10)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn searches_messages_across_sessions() {
        let (store, _dir) = store();
        store
            .insert_session(&session_record("s", SESSION_ACTIVE))
            .unwrap();
        let messages = vec![
            Message::user("find the needle in this haystack"),
            Message::assistant(Some("here is the needle".to_string()), Vec::new()),
        ];
        store.save_checkpoint("s", &messages, "turn_end").unwrap();
        let hits = store.search_messages("/tmp/work", "needle", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|hit| hit.title == "Test session"));
        assert!(
            store
                .search_messages("/tmp/work", "absent", 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn plans_and_tasks_round_trip() {
        let (store, _dir) = store();
        store
            .insert_session(&session_record("s", SESSION_ACTIVE))
            .unwrap();
        let plan = Plan {
            title: "Plan".to_string(),
            goal: "Do work".to_string(),
            steps: vec![
                PlanStep {
                    description: "First".to_string(),
                    files: vec!["a.rs".to_string()],
                    risk: Risk::Low,
                    status: StepStatus::Pending,
                },
                PlanStep {
                    description: "Second".to_string(),
                    files: Vec::new(),
                    risk: Risk::Medium,
                    status: StepStatus::Pending,
                },
            ],
            notes: None,
        };
        store.save_plan("s", &plan).unwrap();
        let loaded = store.load_plan("s").unwrap().unwrap();
        assert_eq!(loaded.steps.len(), 2);
        let tasks = store.list_tasks("s").unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[1].depends_on, vec!["s:0".to_string()]);

        store.update_task_status("s", 0, StepStatus::Done).unwrap();
        assert_eq!(store.list_tasks("s").unwrap()[0].status, "done");
    }

    #[test]
    fn deleting_a_session_cascades() {
        let (store, _dir) = store();
        store
            .insert_session(&session_record("s", SESSION_ACTIVE))
            .unwrap();
        store
            .save_checkpoint("s", &[Message::user("hi")], "turn_end")
            .unwrap();
        store.delete_session("s").unwrap();
        assert!(store.get_session("s").unwrap().is_none());
        assert!(store.load_messages("s").unwrap().is_empty());
    }

    #[test]
    fn database_uses_wal() {
        let (store, _dir) = store();
        let connection = store.lock().unwrap();
        let mode: String = connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }
}
