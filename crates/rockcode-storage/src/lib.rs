use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    path::Path,
    sync::{Mutex, MutexGuard},
    time::Duration,
};
use thiserror::Error;
use time::{format_description::well_known::Rfc3339, OffsetDateTime, UtcOffset};
use uuid::Uuid;

const MAX_REPLAY_LIMIT: usize = 1_000;
const INITIAL_MIGRATION: &str = include_str!("../migrations/0001_initial.sql");
const CHECKPOINT_MIGRATION: &str = include_str!("../migrations/0002_runtime_checkpoints.sql");
const SESSION_CONTEXT_MIGRATION: &str = include_str!("../migrations/0003_session_context.sql");

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("storage database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("stored JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("resource not found")]
    NotFound,
    #[error("resource state conflicts with the requested operation")]
    Conflict,
    #[error("invalid storage input: {0}")]
    InvalidInput(&'static str),
    #[error("storage mutex was poisoned")]
    Poisoned,
    #[error("database schema version {0} is newer than this binary supports")]
    UnsupportedSchema(i64),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionRecord {
    pub session_id: String,
    pub workspace_id: String,
    pub title: String,
    pub status: String,
    pub owner_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub current_run_id: Option<String>,
    pub version: i64,
    pub last_event_seq: i64,
    pub archived_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunRecord {
    pub run_id: String,
    pub session_id: String,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventRecord {
    pub event_id: String,
    pub aggregate_type: String,
    pub aggregate_id: String,
    pub seq: i64,
    pub schema_version: i64,
    pub event_type: String,
    pub occurred_at: String,
    pub correlation_id: String,
    pub causation_id: Option<String>,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApprovalRecord {
    pub approval_id: String,
    pub session_id: String,
    pub run_id: String,
    pub tool_call_id: String,
    pub status: String,
    pub request: Value,
    pub decision: Option<ApprovalDecision>,
    pub actor_id: Option<String>,
    pub justification: Option<String>,
    pub requested_at: String,
    pub decided_at: Option<String>,
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    ApproveOnce,
    ApproveForSession,
    Deny,
}

impl ApprovalDecision {
    fn as_str(self) -> &'static str {
        match self {
            Self::ApproveOnce => "approve_once",
            Self::ApproveForSession => "approve_for_session",
            Self::Deny => "deny",
        }
    }

    fn is_approval(self) -> bool {
        matches!(self, Self::ApproveOnce | Self::ApproveForSession)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NewEvent {
    pub event_type: String,
    pub correlation_id: String,
    pub causation_id: Option<String>,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NewApproval {
    pub tool_call_id: String,
    pub request: Value,
    pub expires_at: Option<String>,
}

pub struct SessionStore {
    connection: Mutex<Connection>,
}

impl SessionStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let mut connection = Connection::open(path)?;
        Self::configure(&connection)?;
        Self::migrate(&mut connection)?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    pub fn in_memory() -> Result<Self, StorageError> {
        let mut connection = Connection::open_in_memory()?;
        Self::configure(&connection)?;
        Self::migrate(&mut connection)?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    fn configure(connection: &Connection) -> Result<(), StorageError> {
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        Ok(())
    }

    fn migrate(connection: &mut Connection) -> Result<(), StorageError> {
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                applied_at TEXT NOT NULL
            );",
        )?;

        let current: i64 = connection.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )?;
        if current > 3 {
            return Err(StorageError::UnsupportedSchema(current));
        }
        if current < 1 {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            transaction.execute_batch(INITIAL_MIGRATION)?;
            transaction.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
                params![1_i64, "initial_session_event_approval_store", timestamp()],
            )?;
            transaction.commit()?;
        }
        let applied: i64 = connection.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )?;
        if applied < 2 {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            transaction.execute_batch(CHECKPOINT_MIGRATION)?;
            transaction.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
                params![2_i64, "runtime_checkpoint_and_local_metadata", timestamp()],
            )?;
            transaction.commit()?;
        }
        let applied: i64 = connection.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )?;
        if applied < 3 {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            transaction.execute_batch(SESSION_CONTEXT_MIGRATION)?;
            transaction.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
                params![3_i64, "durable_session_message_context", timestamp()],
            )?;
            transaction.commit()?;
        }
        Ok(())
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>, StorageError> {
        self.connection.lock().map_err(|_| StorageError::Poisoned)
    }

    pub fn get_or_create_workspace_id(&self, workspace_root: &str) -> Result<String, StorageError> {
        validate_non_empty(workspace_root, 4_096, "workspace_root")?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let existing_id: Option<String> = transaction
            .query_row(
                "SELECT value FROM app_metadata WHERE key = 'default_workspace_id'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let existing_root: Option<String> = transaction
            .query_row(
                "SELECT value FROM app_metadata WHERE key = 'default_workspace_root'",
                [],
                |row| row.get(0),
            )
            .optional()?;

        let workspace_id = match (existing_id, existing_root) {
            (Some(id), Some(root)) if root == workspace_root => id,
            (Some(_), Some(_)) => return Err(StorageError::Conflict),
            (Some(id), None) => {
                transaction.execute(
                    "INSERT INTO app_metadata (key, value, updated_at)
                     VALUES ('default_workspace_root', ?1, ?2)",
                    params![workspace_root, timestamp()],
                )?;
                id
            }
            (None, Some(_)) => {
                return Err(StorageError::InvalidInput(
                    "workspace metadata is incomplete",
                ))
            }
            (None, None) => {
                let id = new_id("wsp");
                let now = timestamp();
                transaction.execute(
                    "INSERT INTO app_metadata (key, value, updated_at)
                     VALUES ('default_workspace_id', ?1, ?2)",
                    params![id, now],
                )?;
                transaction.execute(
                    "INSERT INTO app_metadata (key, value, updated_at)
                     VALUES ('default_workspace_root', ?1, ?2)",
                    params![workspace_root, now],
                )?;
                id
            }
        };

        transaction.commit()?;
        Ok(workspace_id)
    }

    pub fn load_session_context(&self, session_id: &str) -> Result<Value, StorageError> {
        let connection = self.connection()?;
        let context: String = connection
            .query_row(
                "SELECT context_json FROM sessions WHERE session_id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StorageError::NotFound)?;
        let value: Value = serde_json::from_str(&context)?;
        if !value.is_array() {
            return Err(StorageError::InvalidInput(
                "stored session context is invalid",
            ));
        }
        Ok(value)
    }

    pub fn append_session_message(
        &self,
        session_id: &str,
        message: &Value,
    ) -> Result<(), StorageError> {
        if !message.is_object() {
            return Err(StorageError::InvalidInput(
                "session message must be a JSON object",
            ));
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let context: String = transaction
            .query_row(
                "SELECT context_json FROM sessions WHERE session_id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StorageError::NotFound)?;
        let mut messages: Value = serde_json::from_str(&context)?;
        let array = messages.as_array_mut().ok_or(StorageError::InvalidInput(
            "stored session context is invalid",
        ))?;
        array.push(message.clone());
        let serialized = serde_json::to_string(&messages)?;
        if serialized.len() > 4 * 1024 * 1024 {
            return Err(StorageError::InvalidInput("session context exceeds 4 MiB"));
        }
        let now = timestamp();
        transaction.execute(
            "UPDATE sessions SET context_json = ?2, version = version + 1, updated_at = ?3
             WHERE session_id = ?1",
            params![session_id, serialized, now],
        )?;
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        append_session_event_tx(
            &transaction,
            session_id,
            NewEvent {
                event_type: "message.created".to_string(),
                correlation_id: new_id("corr"),
                causation_id: None,
                payload: serde_json::json!({"role": role}),
            },
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn replace_session_context(
        &self,
        session_id: &str,
        messages: &Value,
    ) -> Result<(), StorageError> {
        if !messages.is_array() {
            return Err(StorageError::InvalidInput(
                "session context must be a JSON array",
            ));
        }
        let serialized = serde_json::to_string(messages)?;
        if serialized.len() > 4 * 1024 * 1024 {
            return Err(StorageError::InvalidInput("session context exceeds 4 MiB"));
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = timestamp();
        let changed = transaction.execute(
            "UPDATE sessions
             SET context_json = ?2, version = version + 1, updated_at = ?3
             WHERE session_id = ?1",
            params![session_id, serialized, now],
        )?;
        if changed != 1 {
            return Err(StorageError::NotFound);
        }
        append_session_event_tx(
            &transaction,
            session_id,
            NewEvent {
                event_type: "session.context_updated".to_string(),
                correlation_id: new_id("corr"),
                causation_id: None,
                payload: serde_json::json!({"message_count": messages.as_array().map_or(0, Vec::len)}),
            },
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn create_session(
        &self,
        workspace_id: &str,
        title: &str,
        owner_id: Option<&str>,
    ) -> Result<SessionRecord, StorageError> {
        validate_non_empty(workspace_id, 128, "workspace_id")?;
        validate_non_empty(title, 240, "title")?;
        if let Some(owner) = owner_id {
            validate_non_empty(owner, 128, "owner_id")?;
        }

        let session_id = new_id("ses");
        let now = timestamp();
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

        transaction.execute(
            "INSERT INTO sessions (
                session_id, workspace_id, title, status, owner_id,
                created_at, updated_at, current_run_id, version, last_event_seq
            ) VALUES (?1, ?2, ?3, 'created', ?4, ?5, ?5, NULL, 1, 0)",
            params![session_id, workspace_id, title, owner_id, now],
        )?;

        append_session_event_tx(
            &transaction,
            &session_id,
            NewEvent {
                event_type: "session.created".to_string(),
                correlation_id: new_id("corr"),
                causation_id: None,
                payload: serde_json::json!({
                    "session_id": session_id,
                    "workspace_id": workspace_id,
                    "title": title
                }),
            },
        )?;

        let session = read_session(&transaction, &session_id)?;
        transaction.commit()?;
        Ok(session)
    }

    pub fn list_sessions(&self, limit: usize) -> Result<Vec<SessionRecord>, StorageError> {
        let limit = limit.clamp(1, 100) as i64;
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT session_id, workspace_id, title, status, owner_id, created_at,
                    updated_at, current_run_id, version, last_event_seq, archived_at
             FROM sessions ORDER BY updated_at DESC, session_id ASC LIMIT ?1",
        )?;
        let rows = statement.query_map([limit], |row| {
            Ok(SessionRecord {
                session_id: row.get(0)?,
                workspace_id: row.get(1)?,
                title: row.get(2)?,
                status: row.get(3)?,
                owner_id: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
                current_run_id: row.get(7)?,
                version: row.get(8)?,
                last_event_seq: row.get(9)?,
                archived_at: row.get(10)?,
            })
        })?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row?);
        }
        Ok(sessions)
    }

    pub fn get_session(&self, session_id: &str) -> Result<SessionRecord, StorageError> {
        let connection = self.connection()?;
        read_session(&connection, session_id)
    }

    pub fn create_run(&self, session_id: &str) -> Result<RunRecord, StorageError> {
        validate_non_empty(session_id, 128, "session_id")?;
        let run_id = new_id("run");
        let now = timestamp();
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let session_state: Option<(Option<String>, String)> = transaction
            .query_row(
                "SELECT current_run_id, status FROM sessions WHERE session_id = ?1",
                [session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (current_run_id, session_status) = session_state.ok_or(StorageError::NotFound)?;
        if current_run_id.is_some() || session_status == "archived" {
            return Err(StorageError::Conflict);
        }

        transaction.execute(
            "INSERT INTO runs (run_id, session_id, status, created_at, updated_at)
             VALUES (?1, ?2, 'running', ?3, ?3)",
            params![run_id, session_id, now],
        )?;
        transaction.execute(
            "UPDATE sessions
             SET current_run_id = ?2, status = 'running', version = version + 1, updated_at = ?3
             WHERE session_id = ?1",
            params![session_id, run_id, now],
        )?;
        append_session_event_tx(
            &transaction,
            session_id,
            NewEvent {
                event_type: "run.started".to_string(),
                correlation_id: new_id("corr"),
                causation_id: None,
                payload: serde_json::json!({"run_id": run_id}),
            },
        )?;

        let run = read_run(&transaction, &run_id)?;
        transaction.commit()?;
        Ok(run)
    }

    pub fn finish_run(
        &self,
        run_id: &str,
        terminal_status: &str,
    ) -> Result<RunRecord, StorageError> {
        self.finish_run_with_context(run_id, terminal_status, None)
    }

    pub fn finish_run_with_context(
        &self,
        run_id: &str,
        terminal_status: &str,
        context: Option<&Value>,
    ) -> Result<RunRecord, StorageError> {
        let session_status = match terminal_status {
            "completed" => "completed",
            "failed" => "failed",
            "cancelled" => "cancelled",
            _ => return Err(StorageError::InvalidInput("invalid terminal run status")),
        };
        let serialized_context = context
            .map(|value| {
                if !value.is_array() {
                    return Err(StorageError::InvalidInput(
                        "session context must be a JSON array",
                    ));
                }
                let serialized = serde_json::to_string(value)?;
                if serialized.len() > 4 * 1024 * 1024 {
                    return Err(StorageError::InvalidInput("session context exceeds 4 MiB"));
                }
                Ok(serialized)
            })
            .transpose()?;
        let event_type = format!("run.{terminal_status}");
        let now = timestamp();
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let session_id: Option<String> = transaction
            .query_row(
                "SELECT r.session_id FROM runs r
                 INNER JOIN sessions s ON s.session_id = r.session_id
                 WHERE r.run_id = ?1 AND s.current_run_id = r.run_id
                   AND r.status NOT IN ('completed', 'failed', 'cancelled', 'lost')",
                [run_id],
                |row| row.get(0),
            )
            .optional()?;
        let session_id = session_id.ok_or(StorageError::Conflict)?;

        transaction.execute(
            "UPDATE runs
             SET status = ?2, updated_at = ?3, completed_at = ?3,
                 checkpoint_json = NULL, checkpoint_version = NULL, checkpoint_state = 'ready'
             WHERE run_id = ?1",
            params![run_id, terminal_status, now],
        )?;
        if let Some(context_json) = serialized_context {
            transaction.execute(
                "UPDATE sessions SET context_json = ?2
                 WHERE session_id = ?1",
                params![session_id, context_json],
            )?;
        }
        transaction.execute(
            "UPDATE sessions
             SET current_run_id = NULL, status = ?2, version = version + 1, updated_at = ?3
             WHERE session_id = ?1 AND current_run_id = ?4",
            params![session_id, session_status, now, run_id],
        )?;
        append_session_event_tx(
            &transaction,
            &session_id,
            NewEvent {
                event_type,
                correlation_id: new_id("corr"),
                causation_id: None,
                payload: serde_json::json!({"run_id": run_id, "status": terminal_status}),
            },
        )?;

        let run = read_run(&transaction, run_id)?;
        transaction.commit()?;
        Ok(run)
    }

    pub fn append_event(
        &self,
        session_id: &str,
        event: NewEvent,
    ) -> Result<EventRecord, StorageError> {
        validate_event(&event)?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = append_session_event_tx(&transaction, session_id, event)?;
        transaction.commit()?;
        Ok(record)
    }

    pub fn replay_events(
        &self,
        session_id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<EventRecord>, StorageError> {
        if after_seq < 0 {
            return Err(StorageError::InvalidInput("after_seq must be non-negative"));
        }
        let limit = limit.clamp(1, MAX_REPLAY_LIMIT) as i64;
        let connection = self.connection()?;
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE session_id = ?1)",
            [session_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(StorageError::NotFound);
        }
        let mut statement = connection.prepare(
            "SELECT event_id, aggregate_type, aggregate_id, seq, schema_version,
                    event_type, occurred_at, correlation_id, causation_id, payload_json
             FROM session_events
             WHERE aggregate_type = 'session' AND aggregate_id = ?1 AND seq > ?2
             ORDER BY seq ASC LIMIT ?3",
        )?;
        let rows = statement.query_map(params![session_id, after_seq, limit], event_from_row)?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row?);
        }
        Ok(events)
    }

    pub fn record_approval(
        &self,
        session_id: &str,
        run_id: &str,
        tool_call_id: &str,
        mut request: Value,
        expires_at: Option<&str>,
    ) -> Result<ApprovalRecord, StorageError> {
        validate_non_empty(tool_call_id, 128, "tool_call_id")?;
        let normalized_expiry = expires_at.map(normalize_expiry).transpose()?;
        validate_approval_request(&request)?;
        let approval_id = new_id("apr");
        let requested_at = timestamp();
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let workspace_id: Option<String> = transaction
            .query_row(
                "SELECT s.workspace_id FROM sessions s
                 INNER JOIN runs r ON r.session_id = s.session_id
                 WHERE s.session_id = ?1 AND r.run_id = ?2
                   AND r.status IN ('running', 'waiting_approval')",
                params![session_id, run_id],
                |row| row.get(0),
            )
            .optional()?;
        let workspace_id = workspace_id.ok_or(StorageError::Conflict)?;

        let existing: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM approvals WHERE run_id = ?1 AND tool_call_id = ?2)",
            params![run_id, tool_call_id],
            |row| row.get(0),
        )?;
        if existing {
            return Err(StorageError::Conflict);
        }

        let request_object = request.as_object_mut().ok_or(StorageError::InvalidInput(
            "approval request must be a JSON object",
        ))?;
        request_object.insert(
            "approval_id".to_string(),
            Value::String(approval_id.clone()),
        );
        request_object.insert(
            "session_id".to_string(),
            Value::String(session_id.to_string()),
        );
        request_object.insert("run_id".to_string(), Value::String(run_id.to_string()));
        request_object.insert(
            "tool_call_id".to_string(),
            Value::String(tool_call_id.to_string()),
        );
        request_object.insert("workspace_id".to_string(), Value::String(workspace_id));
        request_object.insert("status".to_string(), Value::String("pending".to_string()));
        request_object.insert(
            "requested_at".to_string(),
            Value::String(requested_at.clone()),
        );
        request_object.insert(
            "expires_at".to_string(),
            normalized_expiry
                .as_ref()
                .map_or(Value::Null, |value| Value::String(value.clone())),
        );
        request_object
            .entry("allowed_decisions".to_string())
            .or_insert_with(|| serde_json::json!(["approve_once", "deny"]));
        let request_json = serde_json::to_string(&request)?;

        transaction.execute(
            "INSERT INTO approvals (
                approval_id, session_id, run_id, tool_call_id, status,
                request_json, requested_at, expires_at
             ) VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6, ?7)",
            params![
                approval_id,
                session_id,
                run_id,
                tool_call_id,
                request_json,
                requested_at,
                normalized_expiry
            ],
        )?;
        transaction.execute(
            "UPDATE runs SET status = 'waiting_approval', updated_at = ?2 WHERE run_id = ?1",
            params![run_id, requested_at],
        )?;
        transaction.execute(
            "UPDATE sessions
             SET status = 'waiting_approval', version = version + 1, updated_at = ?2
             WHERE session_id = ?1",
            params![session_id, requested_at],
        )?;
        append_session_event_tx(
            &transaction,
            session_id,
            NewEvent {
                event_type: "approval.requested".to_string(),
                correlation_id: new_id("corr"),
                causation_id: None,
                payload: serde_json::json!({
                    "approval_id": approval_id,
                    "run_id": run_id,
                    "tool_call_id": tool_call_id
                }),
            },
        )?;

        let approval = read_approval(&transaction, &approval_id)?;
        transaction.commit()?;
        Ok(approval)
    }

    pub fn decide_approval(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
        actor_id: &str,
        justification: Option<&str>,
    ) -> Result<ApprovalRecord, StorageError> {
        validate_non_empty(actor_id, 128, "actor_id")?;
        if let Some(text) = justification {
            if text.chars().count() > 2_000 {
                return Err(StorageError::InvalidInput(
                    "justification exceeds 2000 characters",
                ));
            }
        }
        let decided_at = timestamp();
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let current = read_approval(&transaction, approval_id)?;
        if current.status != "pending" {
            return Err(StorageError::Conflict);
        }
        let allowed = current
            .request
            .get("allowed_decisions")
            .and_then(Value::as_array)
            .is_some_and(|values| {
                values
                    .iter()
                    .any(|value| value.as_str() == Some(decision.as_str()))
            });
        if !allowed {
            return Err(StorageError::InvalidInput(
                "decision is not allowed by the approval request",
            ));
        }
        if let Some(expires_at) = &current.expires_at {
            let expiry = OffsetDateTime::parse(expires_at, &Rfc3339)
                .map_err(|_| StorageError::InvalidInput("stored expires_at is invalid"))?;
            if expiry <= OffsetDateTime::now_utc() {
                return Err(StorageError::Conflict);
            }
        }

        let status = if decision.is_approval() {
            "approved"
        } else {
            "denied"
        };
        let changed = transaction.execute(
            "UPDATE approvals
             SET status = ?2, decision = ?3, actor_id = ?4, justification = ?5, decided_at = ?6
             WHERE approval_id = ?1 AND status = 'pending'",
            params![
                approval_id,
                status,
                decision.as_str(),
                actor_id,
                justification,
                decided_at
            ],
        )?;
        if changed != 1 {
            return Err(StorageError::Conflict);
        }

        let remaining_pending: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM approvals WHERE run_id = ?1 AND status = 'pending'",
            [&current.run_id],
            |row| row.get(0),
        )?;
        if remaining_pending == 0 {
            transaction.execute(
                "UPDATE runs SET status = 'running', updated_at = ?2
                 WHERE run_id = ?1 AND status = 'waiting_approval'",
                params![current.run_id, decided_at],
            )?;
            transaction.execute(
                "UPDATE sessions SET status = 'running', version = version + 1, updated_at = ?2
                 WHERE session_id = ?1 AND current_run_id = ?3 AND status = 'waiting_approval'",
                params![current.session_id, decided_at, current.run_id],
            )?;
        }
        append_session_event_tx(
            &transaction,
            &current.session_id,
            NewEvent {
                event_type: "approval.resolved".to_string(),
                correlation_id: new_id("corr"),
                causation_id: None,
                payload: serde_json::json!({
                    "approval_id": approval_id,
                    "run_id": current.run_id,
                    "decision": decision,
                    "actor_id": actor_id
                }),
            },
        )?;

        let approval = read_approval(&transaction, approval_id)?;
        transaction.commit()?;
        Ok(approval)
    }

    pub fn expire_pending_approvals(&self) -> Result<usize, StorageError> {
        let now = timestamp();
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let mut statement = transaction.prepare(
            "SELECT approval_id, session_id, run_id FROM approvals
             WHERE status = 'pending' AND expires_at IS NOT NULL AND expires_at <= ?1
             ORDER BY expires_at ASC",
        )?;
        let rows = statement.query_map([&now], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut expired = Vec::new();
        for row in rows {
            expired.push(row?);
        }
        drop(statement);

        let mut expired_count = 0;
        let mut handled_runs = std::collections::HashSet::new();
        for (approval_id, session_id, run_id) in &expired {
            let changed = transaction.execute(
                "UPDATE approvals SET status = 'expired'
                 WHERE approval_id = ?1 AND status = 'pending'",
                [approval_id],
            )?;
            if changed != 1 {
                continue;
            }
            expired_count += 1;
            append_session_event_tx(
                &transaction,
                session_id,
                NewEvent {
                    event_type: "approval.expired".to_string(),
                    correlation_id: new_id("corr"),
                    causation_id: None,
                    payload: serde_json::json!({
                        "approval_id": approval_id,
                        "run_id": run_id
                    }),
                },
            )?;

            if !handled_runs.insert(run_id.clone()) {
                continue;
            }

            let mut pending_statement = transaction.prepare(
                "SELECT approval_id FROM approvals
                 WHERE run_id = ?1 AND status = 'pending'
                 ORDER BY requested_at ASC",
            )?;
            let pending_rows =
                pending_statement.query_map([run_id], |row| row.get::<_, String>(0))?;
            let mut pending_ids = Vec::new();
            for row in pending_rows {
                pending_ids.push(row?);
            }
            drop(pending_statement);

            for pending_id in pending_ids {
                let cancelled = transaction.execute(
                    "UPDATE approvals SET status = 'cancelled'
                     WHERE approval_id = ?1 AND status = 'pending'",
                    [&pending_id],
                )?;
                if cancelled == 1 {
                    append_session_event_tx(
                        &transaction,
                        session_id,
                        NewEvent {
                            event_type: "approval.cancelled".to_string(),
                            correlation_id: new_id("corr"),
                            causation_id: None,
                            payload: serde_json::json!({
                                "approval_id": pending_id,
                                "run_id": run_id,
                                "reason": "approval_batch_expired"
                            }),
                        },
                    )?;
                }
            }

            let failed = transaction.execute(
                "UPDATE runs
                 SET status = 'failed', updated_at = ?2, completed_at = ?2,
                     checkpoint_json = NULL, checkpoint_version = NULL, checkpoint_state = 'ready'
                 WHERE run_id = ?1 AND status = 'waiting_approval'",
                params![run_id, now],
            )?;
            if failed == 1 {
                transaction.execute(
                    "UPDATE sessions
                     SET current_run_id = NULL, status = 'failed',
                         version = version + 1, updated_at = ?2
                     WHERE session_id = ?1 AND current_run_id = ?3",
                    params![session_id, now, run_id],
                )?;
                append_session_event_tx(
                    &transaction,
                    session_id,
                    NewEvent {
                        event_type: "run.failed".to_string(),
                        correlation_id: new_id("corr"),
                        causation_id: None,
                        payload: serde_json::json!({
                            "run_id": run_id,
                            "reason": "approval_expired"
                        }),
                    },
                )?;
            }
        }

        transaction.commit()?;
        Ok(expired_count)
    }

    pub fn persist_waiting_state(
        &self,
        run_id: &str,
        checkpoint: &Value,
        approvals: Vec<NewApproval>,
    ) -> Result<Vec<ApprovalRecord>, StorageError> {
        if !checkpoint.is_object() {
            return Err(StorageError::InvalidInput(
                "runtime checkpoint must be a JSON object",
            ));
        }
        let checkpoint_json = serde_json::to_string(checkpoint)?;
        if checkpoint_json.len() > 2_000_000 {
            return Err(StorageError::InvalidInput(
                "runtime checkpoint exceeds 2 MiB",
            ));
        }
        if approvals.is_empty() || approvals.len() > 32 {
            return Err(StorageError::InvalidInput(
                "waiting state must include 1 to 32 approvals",
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for approval in &approvals {
            validate_non_empty(&approval.tool_call_id, 128, "tool_call_id")?;
            if !seen.insert(approval.tool_call_id.clone()) {
                return Err(StorageError::Conflict);
            }
            validate_approval_request(&approval.request)?;
            if let Some(expires_at) = &approval.expires_at {
                normalize_expiry(expires_at)?;
            }
        }

        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(String, String, String)> = transaction
            .query_row(
                "SELECT s.session_id, s.workspace_id, r.status
                 FROM runs r INNER JOIN sessions s ON s.session_id = r.session_id
                 WHERE r.run_id = ?1 AND s.current_run_id = r.run_id",
                [run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (session_id, workspace_id, run_status) = row.ok_or(StorageError::NotFound)?;
        if !matches!(run_status.as_str(), "running" | "waiting_approval") {
            return Err(StorageError::Conflict);
        }

        for approval in &approvals {
            let exists: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM approvals WHERE run_id = ?1 AND tool_call_id = ?2)",
                params![run_id, approval.tool_call_id],
                |row| row.get(0),
            )?;
            if exists {
                return Err(StorageError::Conflict);
            }
        }

        let now = timestamp();
        transaction.execute(
            "UPDATE runs
             SET status = 'waiting_approval', updated_at = ?2,
                 checkpoint_json = ?3, checkpoint_version = 1, checkpoint_state = 'ready'
             WHERE run_id = ?1",
            params![run_id, now, checkpoint_json],
        )?;
        transaction.execute(
            "UPDATE sessions
             SET status = 'waiting_approval', version = version + 1, updated_at = ?2
             WHERE session_id = ?1",
            params![session_id, now],
        )?;

        let mut records = Vec::with_capacity(approvals.len());
        for approval in approvals {
            let approval_id = new_id("apr");
            let normalized_expiry = approval
                .expires_at
                .as_deref()
                .map(normalize_expiry)
                .transpose()?;
            let requested_at = timestamp();
            let mut request = approval.request;
            let object = request.as_object_mut().ok_or(StorageError::InvalidInput(
                "approval request must be an object",
            ))?;
            object.insert(
                "approval_id".to_string(),
                Value::String(approval_id.clone()),
            );
            object.insert("session_id".to_string(), Value::String(session_id.clone()));
            object.insert("run_id".to_string(), Value::String(run_id.to_string()));
            object.insert(
                "tool_call_id".to_string(),
                Value::String(approval.tool_call_id.clone()),
            );
            object.insert(
                "workspace_id".to_string(),
                Value::String(workspace_id.clone()),
            );
            object.insert("status".to_string(), Value::String("pending".to_string()));
            object.insert(
                "requested_at".to_string(),
                Value::String(requested_at.clone()),
            );
            object.insert(
                "expires_at".to_string(),
                normalized_expiry
                    .as_ref()
                    .map_or(Value::Null, |value| Value::String(value.clone())),
            );
            object
                .entry("allowed_decisions".to_string())
                .or_insert_with(|| serde_json::json!(["approve_once", "deny"]));
            let request_json = serde_json::to_string(&request)?;

            transaction.execute(
                "INSERT INTO approvals (
                    approval_id, session_id, run_id, tool_call_id, status,
                    request_json, requested_at, expires_at
                 ) VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6, ?7)",
                params![
                    approval_id,
                    session_id,
                    run_id,
                    approval.tool_call_id,
                    request_json,
                    requested_at,
                    normalized_expiry
                ],
            )?;
            append_session_event_tx(
                &transaction,
                &session_id,
                NewEvent {
                    event_type: "approval.requested".to_string(),
                    correlation_id: new_id("corr"),
                    causation_id: None,
                    payload: serde_json::json!({
                        "approval_id": approval_id,
                        "run_id": run_id,
                        "tool_call_id": approval.tool_call_id
                    }),
                },
            )?;
            records.push(read_approval(&transaction, &approval_id)?);
        }

        transaction.commit()?;
        Ok(records)
    }

    pub fn claim_run_checkpoint(&self, run_id: &str) -> Result<Value, StorageError> {
        let now = timestamp();
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let session_id: Option<String> = transaction
            .query_row(
                "SELECT s.session_id FROM runs r
                 INNER JOIN sessions s ON s.session_id = r.session_id
                 WHERE r.run_id = ?1 AND s.current_run_id = r.run_id
                   AND r.status IN ('running', 'waiting_approval')
                   AND r.checkpoint_json IS NOT NULL
                   AND r.checkpoint_state = 'ready'",
                [run_id],
                |row| row.get(0),
            )
            .optional()?;
        let session_id = session_id.ok_or(StorageError::Conflict)?;
        let changed = transaction.execute(
            "UPDATE runs
             SET checkpoint_state = 'claimed', status = 'running', updated_at = ?2
             WHERE run_id = ?1 AND checkpoint_state = 'ready'",
            params![run_id, now],
        )?;
        if changed != 1 {
            return Err(StorageError::Conflict);
        }
        transaction.execute(
            "UPDATE sessions SET status = 'running', version = version + 1, updated_at = ?2
             WHERE session_id = ?1 AND current_run_id = ?3",
            params![session_id, now, run_id],
        )?;
        let checkpoint: String = transaction.query_row(
            "SELECT checkpoint_json FROM runs WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )?;
        append_session_event_tx(
            &transaction,
            &session_id,
            NewEvent {
                event_type: "run.resume_started".to_string(),
                correlation_id: new_id("corr"),
                causation_id: None,
                payload: serde_json::json!({"run_id": run_id}),
            },
        )?;
        transaction.commit()?;
        Ok(serde_json::from_str(&checkpoint)?)
    }

    pub fn load_run_checkpoint(&self, run_id: &str) -> Result<Value, StorageError> {
        let connection = self.connection()?;
        let checkpoint: Option<String> = connection
            .query_row(
                "SELECT checkpoint_json FROM runs WHERE run_id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StorageError::NotFound)?;
        let checkpoint = checkpoint.ok_or(StorageError::NotFound)?;
        Ok(serde_json::from_str(&checkpoint)?)
    }

    pub fn list_approvals_for_run(
        &self,
        run_id: &str,
    ) -> Result<Vec<ApprovalRecord>, StorageError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT approval_id, session_id, run_id, tool_call_id, status, request_json,
                    decision, actor_id, justification, requested_at, decided_at, expires_at
             FROM approvals WHERE run_id = ?1 ORDER BY requested_at ASC",
        )?;
        let rows = statement.query_map([run_id], approval_from_row)?;
        let mut approvals = Vec::new();
        for row in rows {
            approvals.push(row?);
        }
        Ok(approvals)
    }

    pub fn get_approval(&self, approval_id: &str) -> Result<ApprovalRecord, StorageError> {
        let connection = self.connection()?;
        read_approval(&connection, approval_id)
    }

    pub fn list_pending_approvals(
        &self,
        session_id: &str,
    ) -> Result<Vec<ApprovalRecord>, StorageError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT approval_id, session_id, run_id, tool_call_id, status, request_json,
                    decision, actor_id, justification, requested_at, decided_at, expires_at
             FROM approvals WHERE session_id = ?1 AND status = 'pending'
             ORDER BY requested_at ASC",
        )?;
        let rows = statement.query_map([session_id], approval_from_row)?;
        let mut approvals = Vec::new();
        for row in rows {
            approvals.push(row?);
        }
        Ok(approvals)
    }

    pub fn recover_interrupted_runs(&self) -> Result<usize, StorageError> {
        let now = timestamp();
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let mut statement = transaction.prepare(
            "SELECT r.run_id, r.session_id, r.checkpoint_json, r.checkpoint_state
             FROM runs r
             INNER JOIN sessions s ON s.session_id = r.session_id
             WHERE s.current_run_id = r.run_id
               AND r.status IN ('queued', 'starting', 'running', 'cancelling')
             ORDER BY r.created_at ASC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut interrupted = Vec::new();
        for row in rows {
            interrupted.push(row?);
        }
        drop(statement);

        for (run_id, session_id, checkpoint, checkpoint_state) in &interrupted {
            if checkpoint.is_some() && checkpoint_state == "ready" {
                transaction.execute(
                    "UPDATE runs SET status = 'waiting_approval', updated_at = ?2
                     WHERE run_id = ?1",
                    params![run_id, now],
                )?;
                transaction.execute(
                    "UPDATE sessions
                     SET status = 'waiting_approval', version = version + 1, updated_at = ?2
                     WHERE session_id = ?1 AND current_run_id = ?3",
                    params![session_id, now, run_id],
                )?;
                append_session_event_tx(
                    &transaction,
                    session_id,
                    NewEvent {
                        event_type: "run.recovered".to_string(),
                        correlation_id: new_id("corr"),
                        causation_id: None,
                        payload: serde_json::json!({
                            "run_id": run_id,
                            "reason": "daemon_restart_checkpoint_available"
                        }),
                    },
                )?;
            } else {
                transaction.execute(
                    "UPDATE runs
                     SET status = 'failed', updated_at = ?2, completed_at = ?2,
                         checkpoint_json = NULL, checkpoint_version = NULL, checkpoint_state = 'ready'
                     WHERE run_id = ?1",
                    params![run_id, now],
                )?;
                transaction.execute(
                    "UPDATE sessions
                     SET current_run_id = NULL, status = 'failed',
                         version = version + 1, updated_at = ?2
                     WHERE session_id = ?1 AND current_run_id = ?3",
                    params![session_id, now, run_id],
                )?;
                append_session_event_tx(
                    &transaction,
                    session_id,
                    NewEvent {
                        event_type: "run.failed".to_string(),
                        correlation_id: new_id("corr"),
                        causation_id: None,
                        payload: serde_json::json!({
                            "run_id": run_id,
                            "reason": "daemon_restart_without_checkpoint"
                        }),
                    },
                )?;
            }
        }

        transaction.commit()?;
        Ok(interrupted.len())
    }

    pub fn get_run(&self, run_id: &str) -> Result<RunRecord, StorageError> {
        let connection = self.connection()?;
        read_run(&connection, run_id)
    }
}

fn append_session_event_tx(
    transaction: &Transaction<'_>,
    session_id: &str,
    event: NewEvent,
) -> Result<EventRecord, StorageError> {
    validate_event(&event)?;
    let previous_seq: Option<i64> = transaction
        .query_row(
            "SELECT last_event_seq FROM sessions WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )
        .optional()?;
    let next_seq = previous_seq.ok_or(StorageError::NotFound)? + 1;
    let occurred_at = timestamp();
    let event_id = new_id("evt");
    let payload_json = serde_json::to_string(&event.payload)?;

    transaction.execute(
        "INSERT INTO session_events (
            event_id, aggregate_type, aggregate_id, seq, schema_version,
            event_type, occurred_at, correlation_id, causation_id, payload_json
         ) VALUES (?1, 'session', ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8)",
        params![
            event_id,
            session_id,
            next_seq,
            event.event_type,
            occurred_at,
            event.correlation_id,
            event.causation_id,
            payload_json
        ],
    )?;
    transaction.execute(
        "UPDATE sessions SET last_event_seq = ?2, version = version + 1, updated_at = ?3
         WHERE session_id = ?1",
        params![session_id, next_seq, occurred_at],
    )?;

    Ok(EventRecord {
        event_id,
        aggregate_type: "session".to_string(),
        aggregate_id: session_id.to_string(),
        seq: next_seq,
        schema_version: 1,
        event_type: event.event_type,
        occurred_at,
        correlation_id: event.correlation_id,
        causation_id: event.causation_id,
        payload: event.payload,
    })
}

fn read_session(connection: &Connection, session_id: &str) -> Result<SessionRecord, StorageError> {
    connection
        .query_row(
            "SELECT session_id, workspace_id, title, status, owner_id, created_at,
                    updated_at, current_run_id, version, last_event_seq, archived_at
             FROM sessions WHERE session_id = ?1",
            [session_id],
            |row| {
                Ok(SessionRecord {
                    session_id: row.get(0)?,
                    workspace_id: row.get(1)?,
                    title: row.get(2)?,
                    status: row.get(3)?,
                    owner_id: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                    current_run_id: row.get(7)?,
                    version: row.get(8)?,
                    last_event_seq: row.get(9)?,
                    archived_at: row.get(10)?,
                })
            },
        )
        .optional()?
        .ok_or(StorageError::NotFound)
}

fn read_run(connection: &Connection, run_id: &str) -> Result<RunRecord, StorageError> {
    connection
        .query_row(
            "SELECT run_id, session_id, status, created_at, updated_at, completed_at
             FROM runs WHERE run_id = ?1",
            [run_id],
            |row| {
                Ok(RunRecord {
                    run_id: row.get(0)?,
                    session_id: row.get(1)?,
                    status: row.get(2)?,
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                    completed_at: row.get(5)?,
                })
            },
        )
        .optional()?
        .ok_or(StorageError::NotFound)
}

fn read_approval(
    connection: &Connection,
    approval_id: &str,
) -> Result<ApprovalRecord, StorageError> {
    connection
        .query_row(
            "SELECT approval_id, session_id, run_id, tool_call_id, status, request_json,
                    decision, actor_id, justification, requested_at, decided_at, expires_at
             FROM approvals WHERE approval_id = ?1",
            [approval_id],
            approval_from_row,
        )
        .optional()?
        .ok_or(StorageError::NotFound)
}

fn approval_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApprovalRecord> {
    let request_json: String = row.get(5)?;
    let decision: Option<String> = row.get(6)?;
    let decision = decision
        .map(|value| match value.as_str() {
            "approve_once" => Ok(ApprovalDecision::ApproveOnce),
            "approve_for_session" => Ok(ApprovalDecision::ApproveForSession),
            "deny" => Ok(ApprovalDecision::Deny),
            _ => Err(rusqlite::Error::InvalidQuery),
        })
        .transpose()?;
    let approval_id: String = row.get(0)?;
    let session_id: String = row.get(1)?;
    let run_id: String = row.get(2)?;
    let tool_call_id: String = row.get(3)?;
    let status: String = row.get(4)?;
    let mut request =
        serde_json::from_str::<Value>(&request_json).map_err(|_| rusqlite::Error::InvalidQuery)?;
    if let Some(object) = request.as_object_mut() {
        object.insert(
            "approval_id".to_string(),
            Value::String(approval_id.clone()),
        );
        object.insert("session_id".to_string(), Value::String(session_id.clone()));
        object.insert("run_id".to_string(), Value::String(run_id.clone()));
        object.insert(
            "tool_call_id".to_string(),
            Value::String(tool_call_id.clone()),
        );
        object.insert("status".to_string(), Value::String(status.clone()));
    }

    Ok(ApprovalRecord {
        approval_id,
        session_id,
        run_id,
        tool_call_id,
        status,
        request,
        decision,
        actor_id: row.get(7)?,
        justification: row.get(8)?,
        requested_at: row.get(9)?,
        decided_at: row.get(10)?,
        expires_at: row.get(11)?,
    })
}

fn event_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EventRecord> {
    let payload_json: String = row.get(9)?;
    let payload = serde_json::from_str(&payload_json).map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(EventRecord {
        event_id: row.get(0)?,
        aggregate_type: row.get(1)?,
        aggregate_id: row.get(2)?,
        seq: row.get(3)?,
        schema_version: row.get(4)?,
        event_type: row.get(5)?,
        occurred_at: row.get(6)?,
        correlation_id: row.get(7)?,
        causation_id: row.get(8)?,
        payload,
    })
}

fn validate_event(event: &NewEvent) -> Result<(), StorageError> {
    let event_type = &event.event_type;
    if !(3..=160).contains(&event_type.len())
        || !event_type.chars().all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || character == '_'
                || character == '.'
        })
        || !event_type.contains('.')
    {
        return Err(StorageError::InvalidInput(
            "event_type must be a lowercase dotted event name",
        ));
    }
    validate_non_empty(&event.correlation_id, 128, "correlation_id")?;
    if !event.payload.is_object() {
        return Err(StorageError::InvalidInput(
            "event payload must be a JSON object",
        ));
    }
    Ok(())
}

fn validate_object(value: &Value) -> Result<(), StorageError> {
    if !value.is_object() {
        return Err(StorageError::InvalidInput(
            "approval request must be a JSON object",
        ));
    }
    Ok(())
}

fn validate_approval_request(value: &Value) -> Result<(), StorageError> {
    validate_object(value)?;
    let object = value.as_object().ok_or(StorageError::InvalidInput(
        "approval request must be an object",
    ))?;
    for field in [
        "title",
        "exact_action",
        "target",
        "risk",
        "capability",
        "policy_revision",
    ] {
        let field_value =
            object
                .get(field)
                .and_then(Value::as_str)
                .ok_or(StorageError::InvalidInput(
                    "approval request is missing a required text field",
                ))?;
        let maximum = match field {
            "title" => 200,
            "exact_action" => 12_000,
            "target" => 4_096,
            "risk" => 16,
            "capability" => 128,
            "policy_revision" => 128,
            _ => 128,
        };
        validate_non_empty(field_value, maximum, "approval request field")?;
    }
    if !matches!(
        object.get("risk").and_then(Value::as_str),
        Some("low" | "medium" | "high" | "critical" | "unknown")
    ) {
        return Err(StorageError::InvalidInput("approval risk is invalid"));
    }
    let executor = object
        .get("executor")
        .and_then(Value::as_object)
        .ok_or(StorageError::InvalidInput("approval executor is required"))?;
    for field in ["executor_id", "kind", "display_name"] {
        let value =
            executor
                .get(field)
                .and_then(Value::as_str)
                .ok_or(StorageError::InvalidInput(
                    "approval executor is incomplete",
                ))?;
        validate_non_empty(value, 160, "approval executor field")?;
    }
    let allowed = object.get("allowed_decisions");
    if let Some(allowed) = allowed {
        let decisions = allowed.as_array().ok_or(StorageError::InvalidInput(
            "allowed_decisions must be an array",
        ))?;
        if decisions.is_empty()
            || decisions.iter().any(|decision| {
                !matches!(
                    decision.as_str(),
                    Some("approve_once" | "approve_for_session" | "deny")
                )
            })
        {
            return Err(StorageError::InvalidInput(
                "allowed_decisions contains an invalid choice",
            ));
        }
    }
    Ok(())
}

fn validate_non_empty(
    value: &str,
    max_length: usize,
    field: &'static str,
) -> Result<(), StorageError> {
    if value.trim().is_empty() || value.chars().count() > max_length {
        return Err(StorageError::InvalidInput(field));
    }
    Ok(())
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::now_v7().simple())
}

fn timestamp() -> String {
    format_utc_timestamp(OffsetDateTime::now_utc())
}

fn normalize_expiry(value: &str) -> Result<String, StorageError> {
    let expiry = OffsetDateTime::parse(value, &Rfc3339)
        .map_err(|_| StorageError::InvalidInput("expires_at must be RFC3339"))?;
    if expiry <= OffsetDateTime::now_utc() {
        return Err(StorageError::InvalidInput(
            "expires_at must be in the future",
        ));
    }
    Ok(format_utc_timestamp(expiry.to_offset(UtcOffset::UTC)))
}

fn format_utc_timestamp(value: OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        value.year(),
        u8::from(value.month()),
        value.day(),
        value.hour(),
        value.minute(),
        value.second(),
        value.millisecond()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> SessionStore {
        SessionStore::in_memory().unwrap()
    }

    #[test]
    fn default_workspace_identity_is_pinned_to_its_canonical_root() {
        let store = store();
        let first = store
            .get_or_create_workspace_id("/srv/projects/rockcode")
            .unwrap();
        let same = store
            .get_or_create_workspace_id("/srv/projects/rockcode")
            .unwrap();
        assert_eq!(first, same);
        assert!(matches!(
            store.get_or_create_workspace_id("/srv/projects/another-project"),
            Err(StorageError::Conflict)
        ));
    }

    #[test]
    fn creates_session_and_appends_first_durable_event() {
        let store = store();
        let session = store
            .create_session("wsp_0123456789abcdef", "RockCode", Some("local-user"))
            .unwrap();

        assert_eq!(session.status, "created");
        assert_eq!(session.version, 2);
        assert_eq!(session.last_event_seq, 1);
        assert!(session.session_id.starts_with("ses_"));

        let events = store.replay_events(&session.session_id, 0, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, 1);
        assert_eq!(events[0].event_type, "session.created");
    }

    #[test]
    fn event_sequence_is_monotonic_and_replay_is_exclusive() {
        let store = store();
        let session = store
            .create_session("wsp_0123456789abcdef", "Replay", None)
            .unwrap();

        for index in 0..3 {
            store
                .append_event(
                    &session.session_id,
                    NewEvent {
                        event_type: "message.created".to_string(),
                        correlation_id: new_id("corr"),
                        causation_id: None,
                        payload: serde_json::json!({"index": index}),
                    },
                )
                .unwrap();
        }

        let events = store.replay_events(&session.session_id, 2, 10).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].seq, 3);
        assert_eq!(events[1].seq, 4);
        assert!(
            store
                .replay_events(&session.session_id, 0, 0)
                .unwrap()
                .len()
                <= 1
        );
    }

    #[test]
    fn creates_and_finishes_a_run_as_atomic_session_events() {
        let store = store();
        let session = store
            .create_session("wsp_0123456789abcdef", "Run", None)
            .unwrap();
        let run = store.create_run(&session.session_id).unwrap();

        assert_eq!(run.status, "running");
        assert_eq!(
            store
                .get_session(&session.session_id)
                .unwrap()
                .current_run_id
                .as_deref(),
            Some(run.run_id.as_str())
        );

        let finished = store.finish_run(&run.run_id, "completed").unwrap();
        assert_eq!(finished.status, "completed");
        let updated = store.get_session(&session.session_id).unwrap();
        assert_eq!(updated.status, "completed");
        assert_eq!(updated.current_run_id, None);

        let events = store.replay_events(&session.session_id, 0, 10).unwrap();
        assert_eq!(
            events.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn approval_is_durable_and_can_only_be_decided_once() {
        let store = store();
        let session = store
            .create_session("wsp_0123456789abcdef", "Approval", None)
            .unwrap();
        let run = store.create_run(&session.session_id).unwrap();
        let approval = store
            .record_approval(
                &session.session_id,
                &run.run_id,
                "tcl_0123456789abcdef",
                serde_json::json!({
                    "title": "Apply workspace patch",
                    "exact_action": "Write one file",
                    "target": "src/lib.rs",
                    "risk": "medium",
                    "capability": "workspace.write",
                    "policy_revision": "local-read-write-v1",
                    "executor": {
                        "executor_id": "exe_0123456789abcdef",
                        "kind": "local",
                        "display_name": "Local workspace"
                    }
                }),
                None,
            )
            .unwrap();

        assert_eq!(approval.status, "pending");
        assert_eq!(
            store
                .list_pending_approvals(&session.session_id)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store.get_session(&session.session_id).unwrap().status,
            "waiting_approval"
        );

        let decided = store
            .decide_approval(
                &approval.approval_id,
                ApprovalDecision::ApproveOnce,
                "local-user",
                Some("Reviewed the exact diff."),
            )
            .unwrap();
        assert_eq!(decided.status, "approved");
        assert_eq!(decided.decision, Some(ApprovalDecision::ApproveOnce));
        assert_eq!(
            store
                .list_pending_approvals(&session.session_id)
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            store.get_session(&session.session_id).unwrap().status,
            "running"
        );

        let repeated = store.decide_approval(
            &approval.approval_id,
            ApprovalDecision::Deny,
            "local-user",
            None,
        );
        assert!(matches!(repeated, Err(StorageError::Conflict)));
    }

    #[test]
    fn persists_sessions_events_and_approvals_across_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("rockcode.sqlite3");
        let (session_id, approval_id);
        {
            let store = SessionStore::open(&database).unwrap();
            let session = store
                .create_session("wsp_0123456789abcdef", "Persistent", None)
                .unwrap();
            let run = store.create_run(&session.session_id).unwrap();
            let approval = store
                .record_approval(
                    &session.session_id,
                    &run.run_id,
                    "tcl_0123456789abcdef",
                    serde_json::json!({
                        "title": "Run a constrained command",
                        "exact_action": "Execute the approved command in the sandbox",
                        "target": "workspace",
                        "risk": "high",
                        "capability": "process.exec",
                        "policy_revision": "policy-v1",
                        "executor": {
                            "executor_id": "exe_0123456789abcdef",
                            "kind": "local",
                            "display_name": "Local executor"
                        }
                    }),
                    None,
                )
                .unwrap();
            session_id = session.session_id;
            approval_id = approval.approval_id;
        }

        let reopened = SessionStore::open(&database).unwrap();
        assert_eq!(
            reopened.get_session(&session_id).unwrap().status,
            "waiting_approval"
        );
        assert_eq!(
            reopened.get_approval(&approval_id).unwrap().status,
            "pending"
        );
        assert_eq!(reopened.replay_events(&session_id, 0, 20).unwrap().len(), 3);
    }

    #[test]
    fn expires_pending_approvals_and_fails_closed_when_last_one_expires() {
        let store = store();
        let session = store
            .create_session("wsp_0123456789abcdef", "Expiry", None)
            .unwrap();
        let run = store.create_run(&session.session_id).unwrap();
        let approval = store
            .record_approval(
                &session.session_id,
                &run.run_id,
                "tcl_0123456789abcdef",
                serde_json::json!({
                    "title": "Run a constrained command",
                    "exact_action": "Execute the approved command in the sandbox",
                    "target": "workspace",
                    "risk": "high",
                    "capability": "process.exec",
                    "policy_revision": "policy-v1",
                    "executor": {
                        "executor_id": "exe_0123456789abcdef",
                        "kind": "local",
                        "display_name": "Local executor"
                    }
                }),
                None,
            )
            .unwrap();

        {
            let connection = store.connection().unwrap();
            connection
                .execute(
                    "UPDATE approvals SET expires_at = ?2 WHERE approval_id = ?1",
                    params![approval.approval_id, "2000-01-01T00:00:00Z"],
                )
                .unwrap();
        }

        assert_eq!(store.expire_pending_approvals().unwrap(), 1);
        assert_eq!(
            store.get_approval(&approval.approval_id).unwrap().status,
            "expired"
        );
        assert_eq!(store.get_run(&run.run_id).unwrap().status, "failed");
        assert_eq!(
            store.get_session(&session.session_id).unwrap().status,
            "failed"
        );
    }

    #[test]
    fn one_expired_approval_cancels_the_entire_pending_batch() {
        let store = store();
        let session = store
            .create_session("wsp_0123456789abcdef", "Batch expiry", None)
            .unwrap();
        let run = store.create_run(&session.session_id).unwrap();
        let request = serde_json::json!({
            "title": "Review operation",
            "exact_action": "Apply one operation",
            "target": "workspace",
            "risk": "high",
            "capability": "process.exec",
            "policy_revision": "policy-v1",
            "executor": {
                "executor_id": "exe_0123456789abcdef",
                "kind": "local",
                "display_name": "Local executor"
            }
        });
        let approvals = store
            .persist_waiting_state(
                &run.run_id,
                &serde_json::json!({"turns_used": 1}),
                vec![
                    NewApproval {
                        tool_call_id: "call_expiring_1234567890".to_string(),
                        request: request.clone(),
                        expires_at: None,
                    },
                    NewApproval {
                        tool_call_id: "call_pending_1234567890".to_string(),
                        request,
                        expires_at: None,
                    },
                ],
            )
            .unwrap();
        {
            let connection = store.connection().unwrap();
            connection
                .execute(
                    "UPDATE approvals SET expires_at = ?2 WHERE approval_id = ?1",
                    params![approvals[0].approval_id, "2000-01-01T00:00:00Z"],
                )
                .unwrap();
        }

        assert_eq!(store.expire_pending_approvals().unwrap(), 1);
        let expired = store.get_approval(&approvals[0].approval_id).unwrap();
        let cancelled = store.get_approval(&approvals[1].approval_id).unwrap();
        assert_eq!(expired.status, "expired");
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(store.get_run(&run.run_id).unwrap().status, "failed");
        assert_eq!(
            store.get_session(&session.session_id).unwrap().status,
            "failed"
        );
        assert!(matches!(
            store.decide_approval(
                &approvals[1].approval_id,
                ApprovalDecision::ApproveOnce,
                "local-user",
                None
            ),
            Err(StorageError::Conflict)
        ));
    }

    #[test]
    fn rejects_decisions_not_listed_in_the_approval_request() {
        let store = store();
        let session = store
            .create_session("wsp_0123456789abcdef", "Decision scope", None)
            .unwrap();
        let run = store.create_run(&session.session_id).unwrap();
        let approval = store
            .record_approval(
                &session.session_id,
                &run.run_id,
                "tcl_0123456789abcdef",
                serde_json::json!({
                    "title": "Review operation",
                    "exact_action": "Apply one change",
                    "target": "src/main.rs",
                    "risk": "medium",
                    "capability": "workspace.write",
                    "policy_revision": "policy-v1",
                    "allowed_decisions": ["deny"],
                    "executor": {
                        "executor_id": "exe_0123456789abcdef",
                        "kind": "local",
                        "display_name": "Local executor"
                    }
                }),
                None,
            )
            .unwrap();

        assert!(matches!(
            store.decide_approval(
                &approval.approval_id,
                ApprovalDecision::ApproveOnce,
                "local-user",
                None
            ),
            Err(StorageError::InvalidInput(_))
        ));
    }

    #[test]
    fn session_context_survives_updates_and_is_replaced_atomically_on_finish() {
        let store = store();
        let session = store
            .create_session("wsp_0123456789abcdef", "Conversation", None)
            .unwrap();
        store
            .append_session_message(
                &session.session_id,
                &serde_json::json!({"role":"user","content":"Summarize this project"}),
            )
            .unwrap();

        let context = store.load_session_context(&session.session_id).unwrap();
        assert_eq!(context.as_array().unwrap().len(), 1);
        assert_eq!(context[0]["role"], "user");

        let run = store.create_run(&session.session_id).unwrap();
        let updated_context = serde_json::json!([
            {"role":"user","content":"Summarize this project"},
            {"role":"assistant","content":"The project is a Rust coding agent."}
        ]);
        store
            .finish_run_with_context(&run.run_id, "completed", Some(&updated_context))
            .unwrap();

        assert_eq!(
            store.load_session_context(&session.session_id).unwrap(),
            updated_context
        );
    }

    #[test]
    fn waiting_state_persists_checkpoint_and_approval_in_one_transaction() {
        let store = store();
        let session = store
            .create_session("wsp_0123456789abcdef", "Checkpoint", None)
            .unwrap();
        let run = store.create_run(&session.session_id).unwrap();
        let checkpoint = serde_json::json!({
            "messages": [{"role":"user","content":"Make a change"}],
            "turns_used": 1,
            "max_turns": 8
        });
        let approvals = store
            .persist_waiting_state(
                &run.run_id,
                &checkpoint,
                vec![NewApproval {
                    tool_call_id: "call_write_1234567890".to_string(),
                    request: serde_json::json!({
                        "title": "Apply workspace patch",
                        "exact_action": "Write one file after reviewing the patch",
                        "target": "src/main.rs",
                        "risk": "medium",
                        "capability": "workspace.write",
                        "policy_revision": "local-v1",
                        "executor": {
                            "executor_id": "exe_local_rockcode_agentd01",
                            "kind": "local",
                            "display_name": "Local workspace"
                        }
                    }),
                    expires_at: None,
                }],
            )
            .unwrap();

        assert_eq!(approvals.len(), 1);
        assert_eq!(
            store.get_session(&session.session_id).unwrap().status,
            "waiting_approval"
        );
        assert_eq!(
            store.get_run(&run.run_id).unwrap().status,
            "waiting_approval"
        );
        assert_eq!(store.load_run_checkpoint(&run.run_id).unwrap(), checkpoint);
        assert_eq!(
            store
                .list_pending_approvals(&session.session_id)
                .unwrap()
                .len(),
            1
        );

        let events = store.replay_events(&session.session_id, 0, 20).unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "approval.requested"));
    }

    #[test]
    fn startup_recovery_preserves_ready_checkpoints_but_never_replays_claimed_runs() {
        let store = store();
        let ready_session = store
            .create_session("wsp_0123456789abcdef", "Ready checkpoint", None)
            .unwrap();
        let ready_run = store.create_run(&ready_session.session_id).unwrap();
        let request = serde_json::json!({
            "title": "Review action",
            "exact_action": "Apply approved action",
            "target": "workspace",
            "risk": "medium",
            "capability": "workspace.write",
            "policy_revision": "local-v1",
            "executor": {
                "executor_id": "exe_local_rockcode_agentd01",
                "kind": "local",
                "display_name": "Local workspace"
            }
        });
        store
            .persist_waiting_state(
                &ready_run.run_id,
                &serde_json::json!({"turns_used":1,"messages":[]}),
                vec![NewApproval {
                    tool_call_id: "call_ready_1234567890".to_string(),
                    request: request.clone(),
                    expires_at: None,
                }],
            )
            .unwrap();
        store
            .decide_approval(
                &store.list_approvals_for_run(&ready_run.run_id).unwrap()[0].approval_id,
                ApprovalDecision::ApproveOnce,
                "local-user",
                None,
            )
            .unwrap();

        let claimed_session = store
            .create_session("wsp_0123456789abcdef", "Claimed checkpoint", None)
            .unwrap();
        let claimed_run = store.create_run(&claimed_session.session_id).unwrap();
        store
            .persist_waiting_state(
                &claimed_run.run_id,
                &serde_json::json!({"turns_used":1,"messages":[]}),
                vec![NewApproval {
                    tool_call_id: "call_claimed_1234567890".to_string(),
                    request,
                    expires_at: None,
                }],
            )
            .unwrap();
        let first_claim = store.claim_run_checkpoint(&claimed_run.run_id).unwrap();
        assert_eq!(first_claim["turns_used"], 1);
        assert!(matches!(
            store.claim_run_checkpoint(&claimed_run.run_id),
            Err(StorageError::Conflict)
        ));

        let interrupted_session = store
            .create_session("wsp_0123456789abcdef", "No checkpoint", None)
            .unwrap();
        let interrupted_run = store.create_run(&interrupted_session.session_id).unwrap();

        assert_eq!(store.recover_interrupted_runs().unwrap(), 3);
        assert_eq!(
            store.get_run(&ready_run.run_id).unwrap().status,
            "waiting_approval"
        );
        assert_eq!(
            store.get_session(&ready_session.session_id).unwrap().status,
            "waiting_approval"
        );
        assert!(store.load_run_checkpoint(&ready_run.run_id).is_ok());
        assert_eq!(store.get_run(&claimed_run.run_id).unwrap().status, "failed");
        assert_eq!(
            store
                .get_session(&claimed_session.session_id)
                .unwrap()
                .status,
            "failed"
        );
        assert!(matches!(
            store.load_run_checkpoint(&claimed_run.run_id),
            Err(StorageError::NotFound)
        ));
        assert_eq!(
            store.get_run(&interrupted_run.run_id).unwrap().status,
            "failed"
        );
        assert_eq!(
            store
                .get_session(&interrupted_session.session_id)
                .unwrap()
                .status,
            "failed"
        );
    }

    #[test]
    fn refuses_to_start_a_second_concurrent_run() {
        let store = store();
        let session = store
            .create_session("wsp_0123456789abcdef", "Concurrency", None)
            .unwrap();
        store.create_run(&session.session_id).unwrap();

        assert!(matches!(
            store.create_run(&session.session_id),
            Err(StorageError::Conflict)
        ));
    }
}
