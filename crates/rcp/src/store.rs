//! SQLite-backed implementation of the RCP methods.
//!
//! This layout is an implementation detail of the reference runtime and is NOT
//! part of the wire contract. Every write runs in one IMMEDIATE transaction with
//! `synchronous=FULL`, so a successful reply means the record is durable locally.

use crate::error::{code, RpcError};
use crate::ids::new_id;
use crate::sink::{Delivery, Sink, Target};
use crate::time::{fmt_time, parse_time, Clock};
use crate::{EVENTS, PROTOCOL_VERSION};
use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    /// Model-facing adapters and tools. May read, propose, checkpoint, complete commitments.
    Bridge,
    /// The human, authenticated with the local user token. May also confirm, revoke, bind.
    User,
}

mod clock;

type R = Result<Value, RpcError>;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS timers(id TEXT PRIMARY KEY, project_id TEXT NOT NULL, task TEXT NOT NULL, period_ms INTEGER NOT NULL, due INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS timers_due ON timers(project_id,due,id);
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS projects(id TEXT PRIMARY KEY, name TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS bindings(path TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id), created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS sync_policies(project_id TEXT NOT NULL REFERENCES projects(id), sink TEXT NOT NULL, enabled INTEGER NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY(project_id, sink));
CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY, client TEXT NOT NULL, external_id TEXT NOT NULL, project_id TEXT REFERENCES projects(id), parent_id TEXT REFERENCES sessions(id), agent_type TEXT, lineage_source TEXT, cwd TEXT, last_fingerprint TEXT, created_at INTEGER NOT NULL, last_seen_at INTEGER NOT NULL, UNIQUE(client, external_id));
CREATE INDEX IF NOT EXISTS sessions_parent ON sessions(parent_id);
CREATE TABLE IF NOT EXISTS handoffs(ref TEXT PRIMARY KEY, from_session_id TEXT NOT NULL REFERENCES sessions(id), project_id TEXT NOT NULL, created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, consumed_by TEXT, consumed_at INTEGER);
CREATE TABLE IF NOT EXISTS drafts(id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id), kind TEXT NOT NULL, text TEXT NOT NULL, scope_json TEXT NOT NULL, trigger_json TEXT, supersedes_id TEXT, base_revision INTEGER, actor TEXT NOT NULL, session_id TEXT, state TEXT NOT NULL, memory_id TEXT, created_at INTEGER NOT NULL, resolved_at INTEGER);
CREATE TABLE IF NOT EXISTS memories(id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id), kind TEXT NOT NULL, revision INTEGER NOT NULL, state TEXT NOT NULL, text TEXT NOT NULL, scope_json TEXT NOT NULL, trigger_json TEXT, status TEXT, owner TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS memories_project ON memories(project_id, state, kind);
CREATE TABLE IF NOT EXISTS memory_revisions(memory_id TEXT NOT NULL REFERENCES memories(id), revision INTEGER NOT NULL, state TEXT NOT NULL, text TEXT NOT NULL, scope_json TEXT NOT NULL, trigger_json TEXT, actor TEXT NOT NULL, draft_id TEXT, reason TEXT, created_at INTEGER NOT NULL, PRIMARY KEY(memory_id, revision));
CREATE TABLE IF NOT EXISTS presentations(id INTEGER PRIMARY KEY, memory_id TEXT NOT NULL, revision INTEGER NOT NULL, session_id TEXT NOT NULL, event TEXT NOT NULL, presented_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS presentations_mem ON presentations(memory_id);
CREATE TABLE IF NOT EXISTS resolutions(memory_id TEXT PRIMARY KEY REFERENCES memories(id), revision INTEGER NOT NULL, resolution TEXT NOT NULL, session_id TEXT, actor TEXT NOT NULL, note TEXT, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS checkpoints(id TEXT PRIMARY KEY, project_id TEXT NOT NULL, session_id TEXT NOT NULL REFERENCES sessions(id), revision INTEGER NOT NULL, payload_json TEXT NOT NULL, created_at INTEGER NOT NULL, UNIQUE(session_id, revision));
CREATE INDEX IF NOT EXISTS checkpoints_project ON checkpoints(project_id, created_at);
CREATE TABLE IF NOT EXISTS events(id INTEGER PRIMARY KEY, project_id TEXT, session_id TEXT, client TEXT NOT NULL, kind TEXT NOT NULL, gap INTEGER NOT NULL, detail_json TEXT, occurred_at INTEGER NOT NULL, recorded_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS events_session ON events(session_id, gap);
CREATE INDEX IF NOT EXISTS events_gaps ON events(project_id, id) WHERE gap=1;
CREATE TABLE IF NOT EXISTS outbox(checkpoint_id TEXT NOT NULL, sink TEXT NOT NULL, project_id TEXT NOT NULL, status TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT, updated_at INTEGER NOT NULL, confirmed_at INTEGER, receipt TEXT, PRIMARY KEY(checkpoint_id, sink));
CREATE INDEX IF NOT EXISTS outbox_pending ON outbox(sink, project_id, attempts, updated_at) WHERE status='pending';
CREATE TABLE IF NOT EXISTS pier_pull_errors(project_id TEXT PRIMARY KEY REFERENCES projects(id), error TEXT NOT NULL, tried_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS clipped_snapshots(project_id TEXT PRIMARY KEY REFERENCES projects(id));
CREATE TABLE IF NOT EXISTS pier_snapshots(project_id TEXT PRIMARY KEY REFERENCES projects(id), body TEXT NOT NULL, fetched_at INTEGER NOT NULL, last_error TEXT, tried_at INTEGER NOT NULL);
INSERT OR IGNORE INTO meta(key, value) VALUES ('schema_version', '1');
"#;

// ---------------------------------------------------------------- wire types

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Scope {
    #[serde(default = "aud_all")]
    pub audience: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}
fn aud_all() -> String {
    "all".into()
}
impl Default for Scope {
    fn default() -> Self {
        Scope { audience: aud_all(), agent_type: None, session_id: None }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Trigger {
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Decision {
    text: String,
    #[serde(default)]
    why: Option<String>,
    #[serde(default)]
    source: Option<String>,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Tried {
    text: String,
    #[serde(default)]
    why_ruled_out: Option<String>,
    #[serde(default)]
    source: Option<String>,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Item {
    text: String,
    #[serde(default)]
    source: Option<String>,
}

/// `null` / absent means "not reported" (unknown); `[]` means "reported: none".
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
struct CheckpointPayload {
    goal: Option<String>,
    decisions: Option<Vec<Decision>>,
    tried: Option<Vec<Tried>>,
    verified: Option<Vec<Item>>,
    unverified: Option<Vec<Item>>,
    next: Option<Vec<Item>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovered: Option<Recovered>,
}

/// Marks a checkpoint that no agent wrote: an adapter found this work in the app's own log.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Recovered {
    /// Time of the last log entry it covers.
    through: String,
    /// Project files the session's edit tools changed, latest first.
    #[serde(default)]
    files: Vec<String>,
    /// How the session stopped: `stop-failure`, `session-end` or `work` (no sign of an end).
    #[serde(default)]
    reason: Option<String>,
}
/// SQL for "an agent or the user wrote this one".
const WRITTEN: &str = "json_extract(c.payload_json,'$.recovered') IS NULL";
/// Older unsaved work than this is history, not something to pick up.
const RECOVER_WITHIN_MS: i64 = 7 * 86_400_000;
/// Recovered sessions shown in one packet.
const RECOVERED_SHOWN: usize = 3;

#[derive(Clone, Debug)]
struct Session {
    id: String,
    client: String,
    external_id: String,
    project_id: Option<String>,
    parent_id: Option<String>,
    agent_type: Option<String>,
    lineage_source: Option<String>,
    cwd: Option<String>,
    last_fingerprint: Option<String>,
    created_at: i64,
}
const SESSION_COLS: &str =
    "id, client, external_id, project_id, parent_id, agent_type, lineage_source, cwd, last_fingerprint, created_at";

fn row_session(r: &Row) -> rusqlite::Result<Session> {
    Ok(Session {
        id: r.get(0)?,
        client: r.get(1)?,
        external_id: r.get(2)?,
        project_id: r.get(3)?,
        parent_id: r.get(4)?,
        agent_type: r.get(5)?,
        lineage_source: r.get(6)?,
        cwd: r.get(7)?,
        last_fingerprint: r.get(8)?,
        created_at: r.get(9)?,
    })
}

fn session_json(s: &Session) -> Value {
    json!({
        "id": s.id, "client": s.client, "external_id": s.external_id,
        "project_id": s.project_id, "parent_id": s.parent_id, "agent_type": s.agent_type,
        "lineage_source": s.lineage_source, "bound": s.project_id.is_some(),
        "created_at": fmt_time(s.created_at),
    })
}

#[derive(Clone, Debug)]
struct Memory {
    id: String,
    project_id: String,
    kind: String,
    revision: i64,
    state: String,
    text: String,
    scope: Scope,
    trigger: Option<Trigger>,
    status: Option<String>,
    owner: String,
    created_at: i64,
    updated_at: i64,
}
const MEM_COLS: &str = "id, project_id, kind, revision, state, text, scope_json, trigger_json, status, owner, created_at, updated_at";

fn row_memory(r: &Row) -> rusqlite::Result<Memory> {
    let scope_json: String = r.get(6)?;
    let trig: Option<String> = r.get(7)?;
    Ok(Memory {
        id: r.get(0)?,
        project_id: r.get(1)?,
        kind: r.get(2)?,
        revision: r.get(3)?,
        state: r.get(4)?,
        text: r.get(5)?,
        scope: serde_json::from_str(&scope_json).unwrap_or_default(),
        trigger: trig.and_then(|t| serde_json::from_str(&t).ok()),
        status: r.get(8)?,
        owner: r.get(9)?,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

fn memory_json(m: &Memory) -> Value {
    let mut v = json!({
        "id": m.id, "project_id": m.project_id, "kind": m.kind, "revision": m.revision,
        "state": m.state, "text": m.text, "scope": m.scope, "owner": m.owner,
        "created_at": fmt_time(m.created_at), "updated_at": fmt_time(m.updated_at),
    });
    if m.kind == "commitment" {
        v["trigger"] = json!(m.trigger);
        v["status"] = json!(m.status);
    }
    v
}

fn p<T: DeserializeOwned>(v: Value) -> Result<T, RpcError> {
    serde_json::from_value(v).map_err(|e| RpcError::invalid_params(e.to_string()))
}

fn require_user(role: Role, what: &str) -> Result<(), RpcError> {
    if role != Role::User {
        return Err(RpcError::forbidden(format!(
            "{what} requires the user role; a model-facing bridge may only propose"
        )));
    }
    Ok(())
}

fn validate_text(t: &str, field: &str, max: usize) -> Result<(), RpcError> {
    if t.trim().is_empty() {
        return Err(RpcError::invalid_params(format!("{field} must not be empty")));
    }
    if t.len() > max {
        return Err(RpcError::invalid_params(format!("{field} exceeds {max} bytes")));
    }
    Ok(())
}

fn validate_event(e: &str) -> Result<(), RpcError> {
    if EVENTS.contains(&e) {
        Ok(())
    } else {
        Err(RpcError::invalid_params(format!("unknown lifecycle event {e:?}; supported: {EVENTS:?}")))
    }
}

/// A finished commitment never comes due again, so a new text for it would silently do nothing.
fn need_open(m: &Memory) -> Result<(), RpcError> {
    match m.status.as_deref() {
        None | Some("open") => Ok(()),
        Some(s) => Err(RpcError::conflict(format!("commitment {} is already {s}; make a new one instead", m.id), m.revision)),
    }
}

fn validate_scope(s: &Scope) -> Result<(), RpcError> {
    match s.audience.as_str() {
        "all" | "main" => {
            if s.agent_type.is_some() || s.session_id.is_some() {
                return Err(RpcError::invalid_params("agent_type/session_id only apply to audience delegated/session"));
            }
        }
        "delegated" => {
            if s.session_id.is_some() {
                return Err(RpcError::invalid_params("session_id requires audience \"session\""));
            }
        }
        "session" => {
            if s.session_id.is_none() || s.agent_type.is_some() {
                return Err(RpcError::invalid_params("audience \"session\" requires session_id only"));
            }
        }
        other => return Err(RpcError::invalid_params(format!("unknown audience {other:?}"))),
    }
    Ok(())
}

fn applies(scope: &Scope, s: &Session) -> bool {
    match scope.audience.as_str() {
        "all" => true,
        "main" => s.parent_id.is_none(),
        "delegated" => {
            s.parent_id.is_some() && scope.agent_type.as_ref().is_none_or(|t| s.agent_type.as_ref() == Some(t))
        }
        "session" => scope.session_id.as_deref() == Some(s.id.as_str()),
        _ => false,
    }
}

fn validate_id(id: &str, field: &str) -> Result<(), RpcError> {
    if id.is_empty() || id.len() > 128 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b)) {
        return Err(RpcError::invalid_params(format!("{field} must be 1-128 chars of [A-Za-z0-9_.:-]")));
    }
    Ok(())
}

// ---------------------------------------------------------------- store

pub struct Store {
    conn: Connection,
    clock: Clock,
    sink: Option<Sink>,
}

impl Store {
    pub fn open(path: &Path, clock: Clock, sink: Option<Sink>) -> Result<Self, RpcError> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.execute_batch(SCHEMA)?;
        conn.set_prepared_statement_cache_capacity(64);
        Ok(Store { conn, clock, sink })
    }

    pub fn sink_configured(&self) -> bool {
        self.sink_kind() != "absent"
    }

    pub fn sink_kind(&self) -> &'static str {
        self.sink.as_ref().map_or("absent", Sink::kind)
    }

    /// Dispatch one method. Unknown methods return METHOD_NOT_FOUND.
    pub fn handle(&mut self, method: &str, params: Value, role: Role) -> R {
        let params = if params.is_null() { json!({}) } else { params };
        match method {
            "clock/now" | "clock/every" | "clock/list" | "clock/take" | "clock/cancel" => self.timers(method, params),
            "rcp/discover" => Ok(self.discover()),
            "projects/bind" => self.projects_bind(params, role),
            "projects/resolve" => self.projects_resolve(params),
            "projects/list" => self.projects_list(),
            "projects/setSync" => self.projects_set_sync(params, role),
            "sessions/register" => self.sessions_register(params),
            "sessions/linkChild" => self.sessions_link_child(params),
            "sessions/get" => self.sessions_get(params),
            "sessions/lookup" => self.sessions_lookup(params),
            "sessions/unsaved" => self.sessions_unsaved(params),
            "handoffs/create" => self.handoffs_create(params),
            "memory/propose" => self.memory_propose(params, role),
            "memory/confirm" => self.memory_confirm(params, role),
            "memory/reject" => self.memory_reject(params, role),
            "memory/revoke" => self.memory_revoke(params, role),
            "memory/get" => self.memory_get(params),
            "memory/list" => self.memory_list(params),
            "memory/proposals" => self.memory_proposals(params),
            "context/recall" => self.context_recall(params),
            "checkpoints/append" => self.checkpoints_append(params, role),
            "checkpoints/get" => self.checkpoints_get(params),
            "checkpoints/list" => self.checkpoints_list(params),
            "commitments/resolve" => self.commitments_resolve(params, role),
            "events/record" => self.events_record(params),
            "events/list" => self.events_list(params),
            "sync/status" => self.sync_status(params),
            "sync/flush" => self.sync_flush(params),
            "sync/pull" => self.sync_pull(params),
            _ => Err(RpcError::new(code::METHOD_NOT_FOUND, format!("method not found: {method}"))),
        }
    }

    pub fn discover(&self) -> Value {
        json!({
            "protocol": "rcp",
            "version": PROTOCOL_VERSION,
            "supported_versions": [PROTOCOL_VERSION],
            "runtime": {"name": "rcpd", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {
                "events": EVENTS,
                "memory_kinds": ["instruction", "commitment"],
                "audiences": ["all", "main", "delegated", "session"],
                "time_gate": true,
                "clock": true,
                "delta_recall": true,
                "handoff_refs": true,
                "recovery": true,
                "roles": ["bridge", "user"],
                "sinks": {"pier": self.sink_kind()},
                "fake_clock": self.clock.is_fake(),
            }
        })
    }

    // ------------------------------------------------------------ projects

    fn resolve_path(c: &Connection, path: &str) -> Result<Option<(String, String)>, RpcError> {
        let path = Path::new(path);
        // The runtime's own folder means nothing to a client.
        if !path.is_absolute() {
            return Ok(None);
        }
        // A folder that is gone, like a removed worktree, still belongs where it was.
        let canon = path
            .ancestors()
            .find_map(|a| Some(crate::sys::canonicalize(a).ok()?.join(path.strip_prefix(a).ok()?)))
            .unwrap_or_else(|| PathBuf::from(path));
        let mut stmt = c.prepare_cached("SELECT path, project_id FROM bindings")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut best: Option<(String, String)> = None;
        for row in rows {
            let (bp, pid) = row?;
            if canon.starts_with(Path::new(&bp)) && best.as_ref().is_none_or(|(b, _)| bp.len() > b.len()) {
                best = Some((bp, pid));
            }
        }
        Ok(best)
    }

    fn project_json(c: &Connection, id: &str) -> R {
        let (name, created): (String, i64) = c
            .query_row("SELECT name, created_at FROM projects WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .ok_or_else(|| RpcError::not_found("project", id))?;
        let mut stmt = c.prepare_cached("SELECT path FROM bindings WHERE project_id=?1 ORDER BY path")?;
        let paths: Vec<String> = stmt.query_map([id], |r| r.get(0))?.collect::<Result<_, _>>()?;
        let pier: Option<i64> = c
            .query_row("SELECT enabled FROM sync_policies WHERE project_id=?1 AND sink='pier'", [id], |r| r.get(0))
            .optional()?;
        Ok(json!({"id": id, "name": name, "bindings": paths, "sync": {"pier": pier == Some(1)}, "created_at": fmt_time(created)}))
    }

    fn projects_bind(&mut self, params: Value, role: Role) -> R {
        require_user(role, "projects/bind")?;
        #[derive(Deserialize)]
        struct P {
            path: String,
            name: Option<String>,
            project_id: Option<String>,
        }
        let a: P = p(params)?;
        if !Path::new(&a.path).is_absolute() {
            return Err(RpcError::invalid_params(format!("path {:?} must be absolute", a.path)));
        }
        let canon = crate::sys::canonicalize(&a.path)
            .map_err(|e| RpcError::invalid_params(format!("path {:?}: {e}", a.path)))?;
        if !canon.is_dir() {
            return Err(RpcError::invalid_params("path must be a directory"));
        }
        let canon_s = canon.to_string_lossy().to_string();
        let now = self.clock.now_ms();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<String> = tx
            .query_row("SELECT project_id FROM bindings WHERE path=?1", [&canon_s], |r| r.get(0))
            .optional()?;
        let pid = match (existing, a.project_id) {
            (Some(e), Some(want)) if e != want => {
                return Err(RpcError::new(code::CONFLICT, format!("{canon_s} is already bound to {e}")));
            }
            (Some(e), _) => e,
            (None, Some(want)) => {
                Self::project_json(&tx, &want)?;
                tx.execute("INSERT INTO bindings(path, project_id, created_at) VALUES (?1,?2,?3)", params![canon_s, want, now])?;
                want
            }
            (None, None) => {
                let id = new_id("prj");
                let name = a.name.unwrap_or_else(|| {
                    canon.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| canon_s.clone())
                });
                tx.execute("INSERT INTO projects(id, name, created_at) VALUES (?1,?2,?3)", params![id, name, now])?;
                tx.execute("INSERT INTO bindings(path, project_id, created_at) VALUES (?1,?2,?3)", params![canon_s, id, now])?;
                id
            }
        };
        let proj = Self::project_json(&tx, &pid)?;
        tx.commit()?;
        Ok(json!({"project": proj, "path": canon_s}))
    }

    fn projects_resolve(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            path: String,
        }
        let a: P = p(params)?;
        match Self::resolve_path(&self.conn, &a.path)? {
            Some((bp, pid)) => Ok(json!({"project": Self::project_json(&self.conn, &pid)?, "binding": bp})),
            None => Ok(json!({"project": null, "binding": null})),
        }
    }

    fn projects_list(&mut self) -> R {
        let ids: Vec<String> = {
            let mut s = self.conn.prepare_cached("SELECT id FROM projects ORDER BY created_at")?;
            let v = s.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            v
        };
        let projects: Vec<Value> = ids.iter().map(|id| Self::project_json(&self.conn, id)).collect::<Result<_, _>>()?;
        Ok(json!({"projects": projects}))
    }

    fn projects_set_sync(&mut self, params: Value, role: Role) -> R {
        require_user(role, "projects/setSync")?;
        #[derive(Deserialize)]
        struct P {
            project_id: String,
            sink: String,
            enabled: bool,
        }
        let a: P = p(params)?;
        if a.sink != "pier" {
            return Err(RpcError::invalid_params("only sink \"pier\" exists"));
        }
        let now = self.clock.now_ms();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::project_json(&tx, &a.project_id)?;
        tx.execute(
            "INSERT INTO sync_policies(project_id, sink, enabled, updated_at) VALUES (?1,?2,?3,?4)
             ON CONFLICT(project_id, sink) DO UPDATE SET enabled=excluded.enabled, updated_at=excluded.updated_at",
            params![a.project_id, a.sink, a.enabled as i64, now],
        )?;
        let proj = Self::project_json(&tx, &a.project_id)?;
        tx.commit()?;
        Ok(json!({"project": proj}))
    }

    // ------------------------------------------------------------ sessions

    fn get_session(c: &Connection, id: &str) -> Result<Option<Session>, RpcError> {
        Ok(c
            .query_row(&format!("SELECT {SESSION_COLS} FROM sessions WHERE id=?1"), [id], row_session)
            .optional()?)
    }

    fn need_session(c: &Connection, id: &str) -> Result<Session, RpcError> {
        Self::get_session(c, id)?.ok_or_else(|| RpcError::not_found("session", id))
    }

    fn lookup_session(c: &Connection, client: &str, ext: &str) -> Result<Option<Session>, RpcError> {
        Ok(c
            .query_row(
                &format!("SELECT {SESSION_COLS} FROM sessions WHERE client=?1 AND external_id=?2"),
                [client, ext],
                row_session,
            )
            .optional()?)
    }

    fn sessions_register(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            client: String,
            external_id: String,
            cwd: Option<String>,
            handoff_ref: Option<String>,
        }
        let a: P = p(params)?;
        validate_text(&a.client, "client", 128)?;
        validate_text(&a.external_id, "external_id", 256)?;
        let now = self.clock.now_ms();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut notes: Vec<Value> = vec![];
        if let Some(mut s) = Self::lookup_session(&tx, &a.client, &a.external_id)? {
            // Stable identity: same (client, external_id) is the same session across
            // compaction/resume. An unbound top-level session may become bound once
            // the user binds its folder; a bound session never changes project.
            if s.project_id.is_none() && s.parent_id.is_none() {
                if let Some(cwd) = a.cwd.as_deref().or(s.cwd.as_deref()) {
                    if let Some((_, pid)) = Self::resolve_path(&tx, cwd)? {
                        // Unbound descendants were linked before the folder was
                        // bound. They inherit that binding with their parent.
                        tx.execute(
                            "WITH RECURSIVE family(id) AS (
                                SELECT ?2 UNION SELECT s.id FROM sessions s JOIN family f ON s.parent_id=f.id
                                WHERE s.project_id IS NULL
                            ) UPDATE sessions SET project_id=?1 WHERE id IN (SELECT id FROM family) AND project_id IS NULL",
                            params![pid, s.id],
                        )?;
                        s.project_id = Some(pid);
                    }
                    if s.cwd.as_deref() != Some(cwd) {
                        tx.execute("UPDATE sessions SET cwd=?1 WHERE id=?2", params![cwd, s.id])?;
                    }
                }
            }
            tx.execute("UPDATE sessions SET last_seen_at=?1 WHERE id=?2", params![now, s.id])?;
            tx.commit()?;
            return Ok(json!({"session": session_json(&s), "existing": true, "notes": notes}));
        }
        let mut parent: Option<(String, String)> = None; // (parent session, project)
        let mut lineage: Option<String> = None;
        if let Some(r) = &a.handoff_ref {
            let row: Option<(String, String, i64, Option<String>)> = tx
                .query_row(
                    "SELECT from_session_id, project_id, expires_at, consumed_by FROM handoffs WHERE ref=?1",
                    [r],
                    |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?)),
                )
                .optional()?;
            match row {
                Some((from, pid, exp, None)) if exp > now => {
                    parent = Some((from, pid));
                    lineage = Some("rcp:handoff_ref".into());
                }
                _ => notes.push(json!({"kind": "handoff_ref_rejected", "detail": "handoff reference unknown, expired or already used; session registered without lineage"})),
            }
        }
        let project_id = match &parent {
            Some((_, pid)) => Some(pid.clone()),
            None => match &a.cwd {
                Some(cwd) => Self::resolve_path(&tx, cwd)?.map(|(_, pid)| pid),
                None => None,
            },
        };
        let id = new_id("ses");
        tx.execute(
            "INSERT INTO sessions(id, client, external_id, project_id, parent_id, agent_type, lineage_source, cwd, created_at, last_seen_at)
             VALUES (?1,?2,?3,?4,?5,NULL,?6,?7,?8,?8)",
            params![id, a.client, a.external_id, project_id, parent.as_ref().map(|x| &x.0), lineage, a.cwd, now],
        )?;
        if let (Some(r), Some(_)) = (&a.handoff_ref, &parent) {
            tx.execute("UPDATE handoffs SET consumed_by=?1, consumed_at=?2 WHERE ref=?3", params![id, now, r])?;
        }
        let s = Self::need_session(&tx, &id)?;
        tx.commit()?;
        Ok(json!({"session": session_json(&s), "existing": false, "notes": notes}))
    }

    fn sessions_link_child(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            parent_session_id: String,
            client: String,
            external_id: String,
            agent_type: Option<String>,
            lineage_source: String,
        }
        let a: P = p(params)?;
        validate_text(&a.external_id, "external_id", 256)?;
        validate_text(&a.client, "client", 128)?;
        validate_text(&a.lineage_source, "lineage_source", 128)?;
        let now = self.clock.now_ms();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let parent = Self::get_session(&tx, &a.parent_session_id)?.ok_or_else(|| {
            RpcError::new(code::LINEAGE_UNKNOWN, format!("parent session {} is unknown; child stays unlinked", a.parent_session_id))
        })?;
        if let Some(s) = Self::lookup_session(&tx, &a.client, &a.external_id)? {
            if s.parent_id.as_deref() != Some(parent.id.as_str()) {
                return Err(RpcError::new(code::CONFLICT, "external_id already registered with a different lineage"));
            }
            tx.commit()?;
            return Ok(json!({"session": session_json(&s), "existing": true}));
        }
        let id = new_id("ses");
        tx.execute(
            "INSERT INTO sessions(id, client, external_id, project_id, parent_id, agent_type, lineage_source, cwd, created_at, last_seen_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?9)",
            params![id, a.client, a.external_id, parent.project_id, parent.id, a.agent_type, a.lineage_source, parent.cwd, now],
        )?;
        let s = Self::need_session(&tx, &id)?;
        tx.commit()?;
        Ok(json!({"session": session_json(&s), "existing": false}))
    }

    fn sessions_get(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            session_id: String,
        }
        let a: P = p(params)?;
        let s = Self::need_session(&self.conn, &a.session_id)?;
        let n: i64 = self.conn.query_row("SELECT COUNT(*) FROM checkpoints WHERE session_id=?1", [&s.id], |r| r.get(0))?;
        // Turns (events of kind "turn") recorded since this session's last event of another kind.
        let turns_since = |kind: &str| -> Result<i64, RpcError> {
            Ok(self.conn.query_row(
                "SELECT COUNT(*) FROM events WHERE session_id=?1 AND kind='turn' AND id > COALESCE(
                   (SELECT MAX(id) FROM events WHERE session_id=?1 AND kind=?2), 0)",
                [s.id.as_str(), kind],
                |r| r.get(0),
            )?)
        };
        let mut v = session_json(&s);
        v["checkpoint_count"] = json!(n);
        v["turns_since_checkpoint"] = json!(turns_since("checkpoint.appended")?);
        v["turns_since_nudge"] = json!(turns_since("nudge.checkpoint")?);
        Ok(json!({"session": v}))
    }

    fn sessions_lookup(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            client: String,
            external_id: String,
        }
        let a: P = p(params)?;
        Ok(json!({"session": Self::lookup_session(&self.conn, &a.client, &a.external_id)?.as_ref().map(session_json)}))
    }

    /// Sessions whose work an adapter should look for in their app's log: the one named, or the
    /// project's top-level sessions with a recent turn (`except` leaves out the one asking). A
    /// log's path comes from the turn that recorded it, `looked_bytes` from who last read it.
    fn sessions_unsaved(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            session_id: Option<String>,
            project_id: Option<String>,
            except: Option<String>,
        }
        let a: P = p(params)?;
        let c = &self.conn;
        let ids: Vec<String> = match (&a.session_id, &a.project_id) {
            (Some(sid), project) => {
                let s = Self::need_session(c, sid)?;
                if a.except.as_ref() == Some(sid) || (project.is_some() && project != &s.project_id) {
                    vec![]
                } else {
                    vec![s.id]
                }
            }
            (None, Some(pid)) => {
                let mut st = c.prepare_cached(
                    "SELECT s.id FROM sessions s JOIN events t ON t.session_id=s.id AND t.kind='turn'
                     WHERE s.project_id=?1 AND s.parent_id IS NULL AND s.id IS NOT ?2 AND t.recorded_at >= ?3
                       AND json_type(t.detail_json,'$.log')='text' AND trim(json_extract(t.detail_json,'$.log'))<>''
                     GROUP BY s.id ORDER BY MAX(t.id) DESC LIMIT 40",
                )?;
                let since = self.clock.now_ms() - RECOVER_WITHIN_MS;
                let v = st.query_map(params![pid, a.except, since], |r| r.get(0))?.collect::<Result<_, _>>()?;
                v
            }
            _ => return Err(RpcError::invalid_params("session_id or project_id is required")),
        };
        let mut out = vec![];
        for id in ids {
            let s = Self::need_session(c, &id)?;
            let Some(pid) = &s.project_id else { continue };
            let log: Option<String> = c
                .query_row(
                    "SELECT json_extract(detail_json,'$.log') FROM events WHERE session_id=?1 AND kind='turn' AND json_type(detail_json,'$.log')='text' AND trim(json_extract(detail_json,'$.log'))<>''
                     ORDER BY id DESC LIMIT 1",
                    [&id],
                    |r| r.get(0),
                )
                .optional()?;
            let looked: Option<i64> = c
                .query_row(
                    "SELECT json_extract(detail_json,'$.bytes') FROM events WHERE session_id=?1 AND kind='recover.looked'
                       AND json_type(detail_json,'$.bytes')='integer' AND typeof(json_extract(detail_json,'$.bytes'))='integer'
                       AND json_extract(detail_json,'$.bytes')>=0
                       AND (SELECT json_extract(t.detail_json,'$.log') FROM events t
                            WHERE t.session_id=?1 AND t.kind='turn' AND t.id<events.id
                              AND json_type(t.detail_json,'$.log')='text' AND trim(json_extract(t.detail_json,'$.log'))<>''
                            ORDER BY t.id DESC LIMIT 1)=?2
                     ORDER BY id DESC LIMIT 1",
                    params![id,log],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let saved = Self::latest_checkpoint_for_session(c, &id)?.map(|cid| Self::checkpoint_json(c, &cid)).transpose()?.flatten();
            let through: Option<String> = c
                .query_row(
                    "SELECT json_extract(payload_json,'$.recovered.through') FROM checkpoints
                     WHERE session_id=?1 AND json_extract(payload_json,'$.recovered') IS NOT NULL ORDER BY revision DESC LIMIT 1",
                    [&id],
                    |r| r.get(0),
                )
                .optional()?;
            let mut roots: Vec<String> = {
                let mut st = c.prepare_cached("SELECT path FROM bindings WHERE project_id=?1 ORDER BY path")?;
                let v = st.query_map([pid], |r| r.get(0))?.collect::<Result<_, _>>()?;
                v
            };
            roots.extend(s.cwd.clone().filter(|w| !roots.contains(w)));
            out.push(json!({
                "session_id": id, "client": s.client, "log": log, "roots": roots,
                "created_at": fmt_time(s.created_at), "looked_bytes": looked,
                "saved_at": saved.as_ref().map(|v| v["created_at"].clone()),
                "saved_checks": saved.as_ref().is_some_and(|v| v["verified"].as_array().is_some_and(|x| !x.is_empty())),
                "recovered_through": through,
            }));
        }
        Ok(json!({"sessions": out}))
    }

    fn handoffs_create(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            session_id: String,
            ttl_seconds: Option<i64>,
        }
        let a: P = p(params)?;
        let now = self.clock.now_ms();
        let ttl = a.ttl_seconds.unwrap_or(86_400).clamp(60, 7 * 86_400);
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let s = Self::need_session(&tx, &a.session_id)?;
        let pid = s.project_id.ok_or_else(|| RpcError::new(code::UNBOUND, "session is not bound to a project"))?;
        let r = format!("rcpref_{}", crate::ids::new_secret());
        let exp = now.checked_add(ttl * 1000)
            .filter(|v| crate::time::UTC_RANGE.contains(v))
            .ok_or_else(|| RpcError::invalid_params("handoff expiration outside supported date range"))?;
        tx.execute(
            "INSERT INTO handoffs(ref, from_session_id, project_id, created_at, expires_at) VALUES (?1,?2,?3,?4,?5)",
            params![r, s.id, pid, now, exp],
        )?;
        tx.commit()?;
        Ok(json!({"handoff_ref": r, "project_id": pid, "expires_at": fmt_time(exp), "single_use": true}))
    }

    // ------------------------------------------------------------ memory

    fn get_memory(c: &Connection, id: &str) -> Result<Memory, RpcError> {
        c.query_row(&format!("SELECT {MEM_COLS} FROM memories WHERE id=?1"), [id], row_memory)
            .optional()?
            .ok_or_else(|| RpcError::not_found("memory", id))
    }

    fn normalize_trigger(kind: &str, t: Option<Trigger>) -> Result<Option<Trigger>, RpcError> {
        match (kind, t) {
            ("instruction", None) => Ok(None),
            ("instruction", Some(_)) => Err(RpcError::invalid_params("instructions have no trigger; use kind \"commitment\"")),
            ("commitment", None) => Err(RpcError::invalid_params("commitments need trigger.event")),
            ("commitment", Some(mut t)) => {
                validate_event(&t.event)?;
                if let Some(nb) = &t.not_before {
                    let ms = parse_time(nb).ok_or_else(|| RpcError::invalid_params("trigger.not_before must be RFC 3339"))?;
                    t.not_before = Some(fmt_time(ms));
                }
                Ok(Some(t))
            }
            (k, _) => Err(RpcError::invalid_params(format!("unknown kind {k:?}"))),
        }
    }

    fn draft_json(c: &Connection, id: &str) -> R {
        c.query_row(
            "SELECT id, project_id, kind, text, scope_json, trigger_json, supersedes_id, base_revision, actor, session_id, state, memory_id, created_at FROM drafts WHERE id=?1",
            [id],
            |r| {
                let scope: String = r.get(4)?;
                let trig: Option<String> = r.get(5)?;
                Ok(json!({
                    "draft_id": r.get::<_, String>(0)?, "project_id": r.get::<_, String>(1)?,
                    "kind": r.get::<_, String>(2)?, "text": r.get::<_, String>(3)?,
                    "scope": serde_json::from_str::<Value>(&scope).unwrap_or(Value::Null),
                    "trigger": trig.and_then(|t| serde_json::from_str::<Value>(&t).ok()),
                    "supersedes": r.get::<_, Option<String>>(6)?.map(|m| json!({"memory_id": m, "base_revision": r.get::<_, Option<i64>>(7).ok().flatten()})),
                    "proposed_by": {"actor": r.get::<_, String>(8)?, "session_id": r.get::<_, Option<String>>(9)?},
                    "state": r.get::<_, String>(10)?, "memory_id": r.get::<_, Option<String>>(11)?,
                    "created_at": fmt_time(r.get(12)?),
                }))
            },
        )
        .optional()?
        .ok_or_else(|| RpcError::not_found("draft", id))
    }

    fn memory_propose(&mut self, params: Value, role: Role) -> R {
        #[derive(Deserialize)]
        struct Sup {
            memory_id: String,
            base_revision: i64,
        }
        #[derive(Deserialize)]
        struct By {
            session_id: Option<String>,
        }
        #[derive(Deserialize)]
        struct P {
            project_id: Option<String>,
            kind: Option<String>,
            text: String,
            scope: Option<Scope>,
            trigger: Option<Trigger>,
            supersedes: Option<Sup>,
            proposed_by: Option<By>,
        }
        let a: P = p(params)?;
        validate_text(&a.text, "text", 8000)?;
        let now = self.clock.now_ms();
        let actor = if role == Role::User { "user" } else { "agent" };
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (project_id, kind, scope, trigger) = if let Some(s) = &a.supersedes {
            let m = Self::get_memory(&tx, &s.memory_id)?;
            if m.state == "revoked" {
                return Err(RpcError::revoked(&m.id, m.revision));
            }
            if m.revision != s.base_revision {
                return Err(RpcError::conflict(
                    format!("memory {} is at revision {}, not {}", m.id, m.revision, s.base_revision),
                    m.revision,
                ));
            }
            need_open(&m)?;
            if a.project_id.as_ref().is_some_and(|x| *x != m.project_id) || a.kind.as_ref().is_some_and(|k| *k != m.kind) {
                return Err(RpcError::invalid_params("a revision keeps the memory's project and kind"));
            }
            (m.project_id.clone(), m.kind.clone(), a.scope.unwrap_or(m.scope.clone()), a.trigger.or(m.trigger.clone()))
        } else {
            let pid = a.project_id.ok_or_else(|| RpcError::invalid_params("project_id is required"))?;
            Self::project_json(&tx, &pid)?;
            (pid, a.kind.unwrap_or_else(|| "instruction".into()), a.scope.unwrap_or_default(), a.trigger)
        };
        validate_scope(&scope)?;
        if let Some(sid) = &scope.session_id {
            let target = Self::need_session(&tx, sid)?;
            if target.project_id.as_deref() != Some(project_id.as_str()) {
                return Err(RpcError::invalid_params("target session does not belong to the memory project"));
            }
        }
        if let Some(agent) = &scope.agent_type {
            validate_text(agent, "agent_type", 128)?;
        }
        let trigger = Self::normalize_trigger(&kind, trigger)?;
        let session_id = a.proposed_by.and_then(|b| b.session_id);
        if let Some(sid) = &session_id {
            let s = Self::need_session(&tx, sid)?;
            if s.project_id.as_deref() != Some(project_id.as_str()) {
                return Err(RpcError::forbidden("proposing session is not bound to this project"));
            }
        }
        let id = new_id("drf");
        tx.execute(
            "INSERT INTO drafts(id, project_id, kind, text, scope_json, trigger_json, supersedes_id, base_revision, actor, session_id, state, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'pending',?11)",
            params![
                id, project_id, kind, a.text, serde_json::to_string(&scope)?,
                trigger.as_ref().map(serde_json::to_string).transpose()?,
                a.supersedes.as_ref().map(|s| &s.memory_id), a.supersedes.as_ref().map(|s| s.base_revision),
                actor, session_id, now
            ],
        )?;
        let d = Self::draft_json(&tx, &id)?;
        tx.commit()?;
        Ok(json!({"draft": d, "effective": false, "note": "a draft has no effect until the user confirms it with memory/confirm"}))
    }

    fn memory_confirm(&mut self, params: Value, role: Role) -> R {
        require_user(role, "memory/confirm")?;
        #[derive(Deserialize)]
        struct P {
            draft_id: String,
            text: Option<String>,
            confirmed_by: Option<String>,
        }
        let a: P = p(params)?;
        let now = self.clock.now_ms();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        type DraftRow = (String, String, String, String, Option<String>, Option<String>, Option<i64>, String, Option<String>);
        let d: DraftRow = tx
            .query_row(
                "SELECT project_id, kind, text, scope_json, trigger_json, supersedes_id, base_revision, state, memory_id FROM drafts WHERE id=?1",
                [&a.draft_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)),
            )
            .optional()?
            .ok_or_else(|| RpcError::not_found("draft", &a.draft_id))?;
        let (project_id, kind, dtext, scope_json, trig_json, sup, base, state, done_mem) = d;
        if state == "confirmed" {
            let m = Self::get_memory(&tx, done_mem.as_deref().unwrap_or(""))?;
            return Ok(json!({"memory": memory_json(&m), "duplicate": true}));
        }
        if state != "pending" {
            return Err(RpcError::new(code::CONFLICT, format!("draft {} is {state}", a.draft_id)));
        }
        let text = a.text.unwrap_or(dtext);
        validate_text(&text, "text", 8000)?;
        let owner = a.confirmed_by.unwrap_or_else(|| "user".into());
        let mid = if let Some(mid) = sup {
            let m = Self::get_memory(&tx, &mid)?;
            if m.state == "revoked" {
                return Err(RpcError::revoked(&m.id, m.revision));
            }
            need_open(&m)?;
            let base = base.unwrap_or(-1);
            if m.revision != base {
                return Err(RpcError::conflict(
                    format!("stale draft: memory {} is at revision {}, draft was based on {}", m.id, m.revision, base),
                    m.revision,
                ));
            }
            let rev = m.revision + 1;
            tx.execute("UPDATE memory_revisions SET state='superseded' WHERE memory_id=?1 AND revision=?2", params![mid, m.revision])?;
            tx.execute(
                "INSERT INTO memory_revisions(memory_id, revision, state, text, scope_json, trigger_json, actor, draft_id, created_at) VALUES (?1,?2,'active',?3,?4,?5,?6,?7,?8)",
                params![mid, rev, text, scope_json, trig_json, owner, a.draft_id, now],
            )?;
            tx.execute(
                "UPDATE memories SET revision=?1, text=?2, scope_json=?3, trigger_json=?4, owner=?5, updated_at=?6 WHERE id=?7",
                params![rev, text, scope_json, trig_json, owner, now, mid],
            )?;
            mid
        } else {
            let mid = new_id("mem");
            let status = if kind == "commitment" { Some("open") } else { None };
            tx.execute(
                "INSERT INTO memories(id, project_id, kind, revision, state, text, scope_json, trigger_json, status, owner, created_at, updated_at) VALUES (?1,?2,?3,1,'active',?4,?5,?6,?7,?8,?9,?9)",
                params![mid, project_id, kind, text, scope_json, trig_json, status, owner, now],
            )?;
            tx.execute(
                "INSERT INTO memory_revisions(memory_id, revision, state, text, scope_json, trigger_json, actor, draft_id, created_at) VALUES (?1,1,'active',?2,?3,?4,?5,?6,?7)",
                params![mid, text, scope_json, trig_json, owner, a.draft_id, now],
            )?;
            mid
        };
        tx.execute("UPDATE drafts SET state='confirmed', memory_id=?1, resolved_at=?2 WHERE id=?3", params![mid, now, a.draft_id])?;
        let m = Self::get_memory(&tx, &mid)?;
        tx.commit()?;
        Ok(json!({"memory": memory_json(&m), "duplicate": false}))
    }

    fn memory_reject(&mut self, params: Value, role: Role) -> R {
        require_user(role, "memory/reject")?;
        #[derive(Deserialize)]
        struct P {
            draft_id: String,
        }
        let a: P = p(params)?;
        let now = self.clock.now_ms();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = tx.execute("UPDATE drafts SET state='rejected', resolved_at=?1 WHERE id=?2 AND state='pending'", params![now, a.draft_id])?;
        let d = Self::draft_json(&tx, &a.draft_id)?;
        if n == 0 && d["state"] != "rejected" {
            return Err(RpcError::new(code::CONFLICT, format!("draft is {}", d["state"])));
        }
        tx.commit()?;
        Ok(json!({"draft": d}))
    }

    fn memory_revoke(&mut self, params: Value, role: Role) -> R {
        require_user(role, "memory/revoke")?;
        #[derive(Deserialize)]
        struct P {
            memory_id: String,
            base_revision: i64,
            reason: Option<String>,
        }
        let a: P = p(params)?;
        let now = self.clock.now_ms();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let m = Self::get_memory(&tx, &a.memory_id)?;
        if m.state == "revoked" {
            // Retrying the exact revoke that produced the current revision is a no-op.
            if m.revision == a.base_revision + 1 {
                return Ok(json!({"memory": memory_json(&m), "duplicate": true}));
            }
            return Err(RpcError::revoked(&m.id, m.revision));
        }
        if m.revision != a.base_revision {
            return Err(RpcError::conflict(
                format!("memory {} is at revision {}, not {}", m.id, m.revision, a.base_revision),
                m.revision,
            ));
        }
        let rev = m.revision + 1;
        tx.execute("UPDATE memory_revisions SET state='superseded' WHERE memory_id=?1 AND revision=?2", params![m.id, m.revision])?;
        tx.execute(
            "INSERT INTO memory_revisions(memory_id, revision, state, text, scope_json, trigger_json, actor, reason, created_at) VALUES (?1,?2,'revoked',?3,?4,?5,'user',?6,?7)",
            params![m.id, rev, m.text, serde_json::to_string(&m.scope)?, m.trigger.as_ref().map(serde_json::to_string).transpose()?, a.reason, now],
        )?;
        tx.execute("UPDATE memories SET state='revoked', revision=?1, updated_at=?2 WHERE id=?3", params![rev, now, m.id])?;
        // Pending drafts that would revise this memory can never apply now.
        tx.execute("UPDATE drafts SET state='rejected', resolved_at=?1 WHERE supersedes_id=?2 AND state='pending'", params![now, m.id])?;
        let m = Self::get_memory(&tx, &m.id)?;
        tx.commit()?;
        Ok(json!({"memory": memory_json(&m), "duplicate": false}))
    }

    fn memory_get(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            memory_id: String,
        }
        let a: P = p(params)?;
        let m = Self::get_memory(&self.conn, &a.memory_id)?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT revision, state, text, actor, draft_id, reason, created_at FROM memory_revisions WHERE memory_id=?1 ORDER BY revision",
        )?;
        let revisions: Vec<Value> = stmt
            .query_map([&m.id], |r| {
                Ok(json!({"revision": r.get::<_, i64>(0)?, "state": r.get::<_, String>(1)?, "text": r.get::<_, String>(2)?,
                    "actor": r.get::<_, String>(3)?, "draft_id": r.get::<_, Option<String>>(4)?, "reason": r.get::<_, Option<String>>(5)?,
                    "created_at": fmt_time(r.get(6)?)}))
            })?
            .collect::<Result<_, _>>()?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT revision, session_id, event, presented_at FROM presentations WHERE memory_id=?1 ORDER BY id",
        )?;
        let presentations: Vec<Value> = stmt
            .query_map([&m.id], |r| {
                Ok(json!({"revision": r.get::<_, i64>(0)?, "session_id": r.get::<_, String>(1)?, "event": r.get::<_, String>(2)?, "presented_at": fmt_time(r.get(3)?)}))
            })?
            .collect::<Result<_, _>>()?;
        let resolution: Option<Value> = self
            .conn
            .query_row(
                "SELECT revision, resolution, session_id, actor, note, created_at FROM resolutions WHERE memory_id=?1",
                [&m.id],
                |r| {
                    Ok(json!({"revision": r.get::<_, i64>(0)?, "resolution": r.get::<_, String>(1)?, "session_id": r.get::<_, Option<String>>(2)?,
                        "actor": r.get::<_, String>(3)?, "note": r.get::<_, Option<String>>(4)?, "created_at": fmt_time(r.get(5)?)}))
                },
            )
            .optional()?;
        Ok(json!({"memory": memory_json(&m), "revisions": revisions, "presentations": presentations, "resolution": resolution}))
    }

    fn memory_list(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            project_id: String,
            #[serde(default)]
            include_inactive: bool,
        }
        let a: P = p(params)?;
        let sql = if a.include_inactive {
            format!("SELECT {MEM_COLS} FROM memories WHERE project_id=?1 ORDER BY created_at, id")
        } else {
            format!("SELECT {MEM_COLS} FROM memories WHERE project_id=?1 AND state='active' ORDER BY created_at, id")
        };
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let v: Vec<Value> = stmt.query_map([&a.project_id], row_memory)?.map(|m| m.map(|m| memory_json(&m))).collect::<Result<_, _>>()?;
        Ok(json!({"memories": v}))
    }

    fn memory_proposals(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            project_id: String,
        }
        let a: P = p(params)?;
        let ids: Vec<String> = {
            let mut s = self.conn.prepare_cached("SELECT id FROM drafts WHERE project_id=?1 AND state='pending' ORDER BY created_at")?;
            let v = s.query_map([&a.project_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
            v
        };
        let drafts: Vec<Value> = ids.iter().map(|id| Self::draft_json(&self.conn, id)).collect::<Result<_, _>>()?;
        Ok(json!({"drafts": drafts}))
    }

    // ------------------------------------------------------------ recall

    fn checkpoint_json(c: &Connection, id: &str) -> Result<Option<Value>, RpcError> {
        let row: Option<(String, String, i64, String, i64)> = c
            .query_row(
                "SELECT project_id, session_id, revision, payload_json, created_at FROM checkpoints WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((pid, sid, rev, payload, created)) = row else { return Ok(None) };
        let mut v: Value = serde_json::from_str(&payload)?;
        let sync: Option<(String, Option<String>)> = c
            .query_row("SELECT status, receipt FROM outbox WHERE checkpoint_id=?1 AND sink='pier'", [id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let o = v.as_object_mut().ok_or_else(|| RpcError::internal("corrupt checkpoint payload"))?;
        o.insert("id".into(), json!(id));
        o.insert("project_id".into(), json!(pid));
        o.insert("session_id".into(), json!(sid));
        o.insert("revision".into(), json!(rev));
        o.insert("created_at".into(), json!(fmt_time(created)));
        o.insert("durability".into(), json!("saved_locally"));
        o.insert(
            "sync".into(),
            json!({"pier": match sync { None => json!("not_queued"), Some((st, rc)) => json!({"status": st, "receipt": rc}) }}),
        );
        Ok(Some(v))
    }

    /// The latest one written for the session. Recovered work is shown beside it, never instead.
    fn latest_checkpoint_for_session(c: &Connection, sid: &str) -> Result<Option<String>, RpcError> {
        Ok(c
            .query_row(
                &format!("SELECT c.id FROM checkpoints c WHERE c.session_id=?1 AND {WRITTEN} ORDER BY c.revision DESC LIMIT 1"),
                [sid],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Own latest → nearest ancestor's latest → (top-level sessions only) the
    /// project's latest checkpoint from any top-level session. Children never see
    /// siblings' checkpoints.
    fn pick_checkpoint(c: &Connection, s: &Session) -> Result<Option<(String, &'static str)>, RpcError> {
        if let Some(id) = Self::latest_checkpoint_for_session(c, &s.id)? {
            return Ok(Some((id, "own")));
        }
        let mut cur = s.parent_id.clone();
        let mut hops = 0;
        while let Some(pid) = cur {
            if let Some(id) = Self::latest_checkpoint_for_session(c, &pid)? {
                return Ok(Some((id, "ancestor")));
            }
            cur = Self::get_session(c, &pid)?.and_then(|x| x.parent_id);
            hops += 1;
            if hops > 64 {
                break;
            }
        }
        if s.parent_id.is_none() {
            if let Some(pid) = &s.project_id {
                let id: Option<String> = c
                    .query_row(
                        &format!(
                            "SELECT c.id FROM checkpoints c JOIN sessions s ON s.id=c.session_id
                             WHERE c.project_id=?1 AND s.parent_id IS NULL AND {WRITTEN} ORDER BY c.created_at DESC, c.rowid DESC LIMIT 1"
                        ),
                        [pid],
                        |r| r.get(0),
                    )
                    .optional()?;
                return Ok(id.map(|i| (i, "project_latest")));
            }
        }
        Ok(None)
    }

    /// Recovered work saved since the checkpoint a top-level session is shown: its own when that
    /// checkpoint is its own, else every session's. One entry per session, latest first.
    fn recovered_since(c: &Connection, s: &Session, picked: Option<&(String, &'static str)>) -> Result<Vec<Value>, RpcError> {
        let Some(pid) = s.project_id.as_ref().filter(|_| s.parent_id.is_none()) else { return Ok(vec![]) };
        let own = picked.is_some_and(|(_, origin)| *origin == "own");
        let ids: Vec<String> = {
            let mut st = c.prepare_cached(
                "SELECT c.id FROM checkpoints c JOIN sessions s ON s.id=c.session_id
                 WHERE c.project_id=?1 AND s.parent_id IS NULL AND (?2 IS NULL OR c.session_id=?2)
                   AND c.rowid > COALESCE((SELECT rowid FROM checkpoints WHERE id=?3), 0)
                   AND json_extract(c.payload_json,'$.recovered') IS NOT NULL
                   AND c.revision = (SELECT MAX(revision) FROM checkpoints WHERE session_id=c.session_id)
                 ORDER BY c.rowid DESC LIMIT ?4",
            )?;
            let v = st
                .query_map(params![pid, own.then_some(&s.id), picked.map(|(id, _)| id), RECOVERED_SHOWN as i64], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            v
        };
        let mut out = vec![];
        for id in ids {
            out.extend(Self::checkpoint_json(c, &id)?);
        }
        Ok(out)
    }

    /// Pier keeps one row per session, so recovered work goes there on top of what the session
    /// had last saved. Everything keeps its own source.
    fn on_top_of_saved(c: &Connection, mut cp: Value) -> Result<Value, RpcError> {
        if !cp["recovered"].is_object() {
            return Ok(cp);
        }
        let id: Option<String> = c
            .query_row(
                &format!("SELECT c.id FROM checkpoints c WHERE c.session_id=?1 AND c.revision<?2 AND {WRITTEN} ORDER BY c.revision DESC LIMIT 1"),
                params![cp["session_id"].as_str(), cp["revision"].as_i64()],
                |r| r.get(0),
            )
            .optional()?;
        let Some(saved) = id.map(|i| Self::checkpoint_json(c, &i)).transpose()?.flatten() else { return Ok(cp) };
        for k in ["goal", "decisions", "tried", "verified"] {
            cp[k] = saved[k].clone();
        }
        for k in ["unverified", "next"] {
            let mut all = cp[k].as_array().cloned().unwrap_or_default();
            all.extend(saved[k].as_array().cloned().unwrap_or_default());
            cp[k] = json!(all);
        }
        Ok(cp)
    }

    fn context_recall(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            session_id: String,
            event: String,
            budget_chars: Option<usize>,
            #[serde(default)]
            record_presentation: bool,
            mode: Option<String>,
        }
        let a: P = p(params)?;
        validate_event(&a.event)?;
        let delta = match a.mode.as_deref() {
            None | Some("full") => false,
            Some("delta") => true,
            Some(m) => return Err(RpcError::invalid_params(format!("unknown mode {m:?}"))),
        };
        let budget = a.budget_chars.unwrap_or(6000).max(200);
        let now = self.clock.now_ms();
        let tx = self.conn.transaction_with_behavior(if a.record_presentation {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        })?;
        let s = Self::need_session(&tx, &a.session_id)?;
        let Some(project_id) = s.project_id.clone() else {
            return Ok(json!({"unchanged": false, "packet": {
                "session": session_json(&s), "event": a.event, "bound": false,
                "instructions": [], "commitments": [], "checkpoint": null, "references": [],
                "withdrawn": [], "deferred_commitments": 0, "pending_proposals": 0,
                "gaps": [{"kind": "unbound_session", "detail": "session has no explicit project binding or established lineage; nothing is injected"}],
                "complete": true, "generated_at": fmt_time(now),
            }}));
        };

        let mems: Vec<Memory> = {
            let mut stmt = tx.prepare_cached(&format!(
                "SELECT {MEM_COLS} FROM memories WHERE project_id=?1 AND state='active' ORDER BY created_at, id"
            ))?;
            let v = stmt.query_map([&project_id], row_memory)?.collect::<Result<_, _>>()?;
            v
        };
        let mut instructions = vec![];
        let mut eligible = vec![];
        let mut deferred = 0usize;
        // Still in force, only not due at this event.
        let mut waiting = vec![];
        for m in mems.into_iter().filter(|m| applies(&m.scope, &s)) {
            if m.kind == "instruction" {
                instructions.push(m);
            } else if m.status.as_deref() == Some("open") {
                let t = m.trigger.clone();
                let event_ok = t.as_ref().is_some_and(|t| t.event == a.event);
                let time_ok = t
                    .as_ref()
                    .and_then(|t| t.not_before.as_deref())
                    .and_then(parse_time)
                    .is_none_or(|nb| now >= nb);
                if event_ok && time_ok {
                    eligible.push(m);
                } else {
                    deferred += 1;
                    waiting.push(format!("{}:{}", m.id, m.revision));
                }
            }
        }

        // Delta mode: only answer when the applicable set changed since the last presented packet.
        let mut fp: Vec<String> = instructions.iter().chain(eligible.iter()).map(|m| format!("{}:{}", m.id, m.revision)).collect();
        fp.sort();
        let fp_s = fp.join(",");
        let prev: Vec<String> = s
            .last_fingerprint
            .as_deref()
            .filter(|x| !x.is_empty())
            .map(|x| x.split(',').map(String::from).collect())
            .unwrap_or_default();
        if delta && fp.iter().all(|f| prev.contains(f)) && prev.iter().all(|e| fp.contains(e) || waiting.contains(e)) {
            return Ok(json!({"unchanged": true, "packet": null}));
        }
        let mut withdrawn = vec![];
        for entry in &prev {
            let (id, rev) = entry.split_once(':').unwrap_or((entry, "0"));
            if fp.contains(entry) || waiting.contains(entry) {
                continue;
            }
            if let Ok(m) = Self::get_memory(&tx, id) {
                let how = if m.state == "revoked" {
                    "revoked"
                } else if m.revision.to_string() != rev {
                    if fp.iter().any(|f| f.starts_with(&format!("{id}:"))) { "revised" } else { "no_longer_applicable" }
                } else {
                    "no_longer_applicable"
                };
                withdrawn.push(json!({"id": id, "revision": rev.parse::<i64>().unwrap_or(0), "now": how, "current_revision": m.revision}));
            }
        }

        // Budgeted assembly: rules first, then checkpoint, then commitments. Overflow becomes references.
        let mut used = 0usize;
        let mut complete = true;
        let mut references = vec![];
        let mut inst_out = vec![];
        for m in &instructions {
            let cost = m.text.chars().count() + 64;
            if used + cost <= budget {
                used += cost;
                inst_out.push(json!({"id": m.id, "revision": m.revision, "text": m.text, "scope": m.scope, "owner": m.owner, "confirmed_at": fmt_time(m.updated_at)}));
            } else {
                complete = false;
                references.push(json!({"type": "instruction", "id": m.id, "revision": m.revision, "reason": "over_budget"}));
            }
        }
        let mut checkpoint = Value::Null;
        let mut gaps: Vec<Value> = vec![];
        // Session whose checkpoint is inherited, and when it was written: that session's
        // later gaps (e.g. a usage limit that cut it off) travel with the checkpoint.
        let mut inherited: Option<(String, i64)> = None;
        let picked = Self::pick_checkpoint(&tx, &s)?;
        let found = Self::recovered_since(&tx, &s, picked.as_ref())?;
        if let Some((cid, origin)) = picked {
            if let Some(mut cv) = Self::checkpoint_json(&tx, &cid)? {
                if let (Some(csid), Some(at)) = (cv["session_id"].as_str(), cv["created_at"].as_str().and_then(crate::time::parse_time)) {
                    if csid != s.id {
                        inherited = Some((csid.to_string(), at));
                    }
                }
                cv["origin"] = json!(origin);
                if let Some(ds) = cv.get("decisions").and_then(Value::as_array) {
                    for (i, d) in ds.iter().enumerate() {
                        if d.get("why").and_then(Value::as_str).is_none_or(|value| value.trim().is_empty()) {
                            gaps.push(json!({"kind": "missing_reason", "checkpoint_id": cid, "entry": format!("decisions[{i}]"), "detail": "decision recorded without a reason; the reason is unknown"}));
                        }
                    }
                }
                if let Some(ts) = cv.get("tried").and_then(Value::as_array) {
                    for (i, t) in ts.iter().enumerate() {
                        if t.get("why_ruled_out").and_then(Value::as_str).is_none_or(|value| value.trim().is_empty()) {
                            gaps.push(json!({"kind": "missing_reason", "checkpoint_id": cid, "entry": format!("tried[{i}]"), "detail": "nobody recorded why this was ruled out"}));
                        }
                    }
                }
                let cost = serde_json::to_string(&cv)?.chars().count();
                if used + cost <= budget {
                    used += cost;
                    checkpoint = cv;
                } else {
                    complete = false;
                    references.push(json!({"type": "checkpoint", "id": cid, "reason": "over_budget"}));
                }
            }
        } else {
            gaps.push(json!({"kind": "no_checkpoint", "detail": "no checkpoint has been recorded for this session or its lineage"}));
        }
        let mut recovered = vec![];
        for r in found {
            let cost = serde_json::to_string(&r)?.chars().count();
            if used + cost <= budget {
                used += cost;
                recovered.push(r);
            } else {
                complete = false;
                references.push(json!({"type": "recovered_work", "id": r["id"], "reason": "over_budget"}));
            }
        }
        let mut com_out = vec![];
        for m in &eligible {
            let cost = m.text.chars().count() + 96;
            let presented: i64 = tx.query_row("SELECT COUNT(*) FROM presentations WHERE memory_id=?1", [&m.id], |r| r.get(0))?;
            if used + cost <= budget {
                used += cost;
                com_out.push(json!({"id": m.id, "revision": m.revision, "text": m.text, "trigger": m.trigger, "status": m.status, "times_presented_before": presented}));
            } else {
                complete = false;
                references.push(json!({"type": "commitment", "id": m.id, "revision": m.revision, "reason": "over_budget"}));
            }
        }

        // Recorded gap events for this session and its ancestors, plus those the inherited
        // checkpoint's session recorded after writing it (most recent 10).
        {
            let mut ids = vec![s.id.clone()];
            let mut cur = s.parent_id.clone();
            while let Some(pid) = cur {
                ids.push(pid.clone());
                cur = Self::get_session(&tx, &pid)?.and_then(|x| x.parent_id);
                if ids.len() > 64 {
                    break;
                }
            }
            let mut stmt = tx.prepare_cached(
                "SELECT kind, detail_json, occurred_at, session_id FROM events WHERE gap=1 AND project_id=?1 ORDER BY id DESC LIMIT 200",
            )?;
            let rows = stmt.query_map([&project_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?))
            })?;
            let mut n = 0;
            for row in rows {
                let (kind, detail, at, sid) = row?;
                let from_inherited = inherited.as_ref().is_some_and(|(isid, iat)| sid.as_deref() == Some(isid.as_str()) && at >= *iat);
                if from_inherited || sid.as_ref().is_none_or(|x| ids.contains(x)) {
                    gaps.push(json!({"kind": kind, "detail": detail.and_then(|d| serde_json::from_str::<Value>(&d).ok()), "at": fmt_time(at), "session_id": sid}));
                    n += 1;
                    if n >= 10 {
                        break;
                    }
                }
            }
        }
        let pending: i64 = tx.query_row("SELECT COUNT(*) FROM drafts WHERE project_id=?1 AND state='pending'", [&project_id], |r| r.get(0))?;

        // Pier's shared state, when sync is on and a pull has run: shown as from Pier, never as authority.
        let mut pier = Value::Null;
        let snap: Option<(String, i64, bool)> = tx
            .query_row(
                "SELECT ps.body, ps.fetched_at, EXISTS(SELECT 1 FROM clipped_snapshots WHERE project_id=ps.project_id) FROM pier_snapshots ps JOIN sync_policies sp ON sp.project_id=ps.project_id AND sp.sink='pier' AND sp.enabled=1 WHERE ps.project_id=?1",
                [&project_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((body, at, clipped)) = snap {
            let room = budget.saturating_sub(used);
            if room >= 400 {
                let (text, cut) = crate::snapshot::fit(&body, room - 200);
                let cut = cut || clipped;
                if cut {
                    complete = false;
                }
                pier = json!({"from": "pier", "authority": "shared_state_not_user_confirmed", "fetched_at": fmt_time(at), "text": text, "truncated": cut});
            } else {
                complete = false;
                references.push(json!({"type": "pier_snapshot", "reason": "over_budget"}));
            }
        }

        if a.record_presentation {
            for c in &com_out {
                tx.execute(
                    "INSERT INTO presentations(memory_id, revision, session_id, event, presented_at) VALUES (?1,?2,?3,?4,?5)",
                    params![c["id"].as_str(), c["revision"].as_i64(), s.id, a.event, now],
                )?;
            }
            tx.execute("UPDATE sessions SET last_fingerprint=?1, last_seen_at=?2 WHERE id=?3", params![fp_s, now, s.id])?;
            tx.execute(
                "INSERT INTO events(project_id, session_id, client, kind, gap, detail_json, occurred_at, recorded_at) VALUES (?1,?2,'rcpd','packet.presented',0,?3,?4,?4)",
                params![project_id, s.id, serde_json::to_string(&json!({"event": a.event, "fingerprint": fp, "complete": complete}))?, now],
            )?;
        }
        tx.commit()?;
        Ok(json!({"unchanged": false, "packet": {
            "session": session_json(&s), "event": a.event, "bound": true, "project_id": project_id,
            "instructions": inst_out, "commitments": com_out, "checkpoint": checkpoint, "recovered": recovered, "pier": pier,
            "references": references, "withdrawn": withdrawn, "deferred_commitments": deferred,
            "pending_proposals": pending, "gaps": gaps, "complete": complete, "generated_at": fmt_time(now),
        }}))
    }

    // ------------------------------------------------------------ checkpoints

    fn checkpoints_append(&mut self, params: Value, role: Role) -> R {
        #[derive(Deserialize)]
        struct P {
            event_id: String,
            session_id: String,
            #[serde(flatten)]
            payload: CheckpointPayload,
        }
        let a: P = p(params)?;
        validate_id(&a.event_id, "event_id")?;
        let mut payload = a.payload;
        let default_src = if payload.recovered.is_some() { "runtime_observed" } else if role == Role::User { "user_stated" } else { "agent_reported" };
        let check = |src: &mut Option<String>| -> Result<(), RpcError> {
            let v = src.get_or_insert_with(|| default_src.to_string());
            match (v.as_str(), role) {
                ("agent_reported" | "runtime_observed", _) | ("user_stated", Role::User) => Ok(()),
                ("user_stated", Role::Bridge) => Err(RpcError::forbidden("a bridge cannot attribute entries to the user")),
                (o, _) => Err(RpcError::invalid_params(format!("unknown source {o:?}"))),
            }
        };
        if let Some(g) = &payload.goal {
            validate_text(g, "goal", 4000)?;
        }
        for d in payload.decisions.iter_mut().flatten() {
            validate_text(&d.text, "decisions[].text", 4000)?;
            check(&mut d.source)?;
        }
        for t in payload.tried.iter_mut().flatten() {
            validate_text(&t.text, "tried[].text", 4000)?;
            check(&mut t.source)?;
        }
        for list in [&mut payload.verified, &mut payload.unverified, &mut payload.next] {
            for i in list.iter_mut().flatten() {
                validate_text(&i.text, "item.text", 4000)?;
                check(&mut i.source)?;
            }
        }
        if let Some(r) = &payload.recovered {
            if parse_time(&r.through).is_none() {
                return Err(RpcError::invalid_params("recovered.through must be an RFC 3339 time"));
            }
            if !matches!(r.reason.as_deref(), None | Some("work" | "stop-failure" | "session-end")) {
                return Err(RpcError::invalid_params("unknown recovery reason"));
            }
            if r.files.len() > 100 || r.files.iter().any(|f| f.trim().is_empty() || f.len() > 1000) {
                return Err(RpcError::invalid_params("recovered.files takes up to 100 paths"));
            }
        }
        let kind = if payload.recovered.is_some() { "checkpoint.recovered" } else { "checkpoint.appended" };
        let canonical = serde_json::to_string(&payload)?;
        if canonical.len() > 64 * 1024 {
            return Err(RpcError::invalid_params("checkpoint exceeds 64 KiB"));
        }
        let now = self.clock.now_ms();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String)> = tx
            .query_row("SELECT session_id, payload_json FROM checkpoints WHERE id=?1", [&a.event_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((sid, pj)) = existing {
            if sid == a.session_id && pj == canonical {
                let cv = Self::checkpoint_json(&tx, &a.event_id)?;
                return Ok(json!({"checkpoint": cv, "duplicate": true}));
            }
            return Err(RpcError::new(
                code::IDEMPOTENCY_MISMATCH,
                format!("event_id {} was already used for a different checkpoint", a.event_id),
            ));
        }
        let s = Self::need_session(&tx, &a.session_id)?;
        let pid = s.project_id.ok_or_else(|| RpcError::new(code::UNBOUND, "session is not bound to a project; checkpoint not stored"))?;
        // Keep old event IDs retryable, but never replace useful progress
        // with an empty checkpoint that Pier would refuse to store.
        if payload.goal.is_none()
            && payload.decisions.as_deref().unwrap_or_default().is_empty()
            && payload.tried.as_deref().unwrap_or_default().is_empty()
            && [&payload.verified, &payload.unverified, &payload.next].iter().all(|items| items.as_deref().unwrap_or_default().is_empty())
            && payload.recovered.as_ref().is_none_or(|r| r.files.is_empty())
        {
            return Err(RpcError::invalid_params("checkpoint needs progress"));
        }
        let rev: i64 = tx.query_row("SELECT COALESCE(MAX(revision),0)+1 FROM checkpoints WHERE session_id=?1", [&s.id], |r| r.get(0))?;
        tx.execute(
            "INSERT INTO checkpoints(id, project_id, session_id, revision, payload_json, created_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![a.event_id, pid, s.id, rev, canonical, now],
        )?;
        let sync_on: bool = tx
            .query_row("SELECT enabled FROM sync_policies WHERE project_id=?1 AND sink='pier'", [&pid], |r| r.get::<_, i64>(0))
            .optional()?
            == Some(1);
        if sync_on {
            tx.execute(
                "INSERT OR IGNORE INTO outbox(checkpoint_id, sink, project_id, status, updated_at) VALUES (?1,'pier',?2,'pending',?3)",
                params![a.event_id, pid, now],
            )?;
        }
        tx.execute(
            "INSERT INTO events(project_id, session_id, client, kind, gap, detail_json, occurred_at, recorded_at) VALUES (?1,?2,'rcpd',?5,0,?3,?4,?4)",
            params![pid, s.id, serde_json::to_string(&json!({"checkpoint_id": a.event_id, "revision": rev}))?, now, kind],
        )?;
        let cv = Self::checkpoint_json(&tx, &a.event_id)?;
        tx.commit()?;
        Ok(json!({"checkpoint": cv, "duplicate": false}))
    }

    fn checkpoints_get(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            checkpoint_id: String,
        }
        let a: P = p(params)?;
        let cv = Self::checkpoint_json(&self.conn, &a.checkpoint_id)?.ok_or_else(|| RpcError::not_found("checkpoint", &a.checkpoint_id))?;
        Ok(json!({"checkpoint": cv}))
    }

    fn checkpoints_list(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            session_id: Option<String>,
            project_id: Option<String>,
            limit: Option<i64>,
        }
        let a: P = p(params)?;
        let limit = a.limit.unwrap_or(50).clamp(1, 1000);
        let ids: Vec<String> = match (&a.session_id, &a.project_id) {
            (Some(s), project) => {
                let mut st = self.conn.prepare_cached(
                    "SELECT id FROM checkpoints WHERE session_id=?1 AND (?3 IS NULL OR project_id=?3) ORDER BY revision DESC LIMIT ?2",
                )?;
                let v = st.query_map(params![s, limit, project], |r| r.get(0))?.collect::<Result<_, _>>()?;
                v
            }
            (None, Some(pj)) => {
                let mut st = self.conn.prepare_cached("SELECT id FROM checkpoints WHERE project_id=?1 ORDER BY created_at DESC, rowid DESC LIMIT ?2")?;
                let v = st.query_map(params![pj, limit], |r| r.get(0))?.collect::<Result<_, _>>()?;
                v
            }
            _ => return Err(RpcError::invalid_params("session_id or project_id is required")),
        };
        let mut out = vec![];
        for id in ids {
            if let Some(c) = Self::checkpoint_json(&self.conn, &id)? {
                out.push(c);
            }
        }
        Ok(json!({"checkpoints": out}))
    }

    // ------------------------------------------------------------ commitments

    fn commitments_resolve(&mut self, params: Value, role: Role) -> R {
        #[derive(Deserialize)]
        struct P {
            memory_id: String,
            revision: i64,
            resolution: String,
            session_id: Option<String>,
            note: Option<String>,
        }
        let a: P = p(params)?;
        match a.resolution.as_str() {
            "completed" => {
                if role == Role::Bridge && a.session_id.is_none() {
                    return Err(RpcError::invalid_params("a bridge must name the session that completed the commitment"));
                }
            }
            "cancelled" => require_user(role, "cancelling a commitment")?,
            o => return Err(RpcError::invalid_params(format!("resolution must be completed or cancelled, not {o:?}"))),
        }
        let now = self.clock.now_ms();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let m = Self::get_memory(&tx, &a.memory_id)?;
        if m.kind != "commitment" {
            return Err(RpcError::invalid_params("only commitments can be resolved"));
        }
        if m.state == "revoked" {
            return Err(RpcError::revoked(&m.id, m.revision));
        }
        if m.status.as_deref() != Some("open") {
            if m.status.as_deref() == Some(a.resolution.as_str()) {
                let r = self_resolution(&tx, &m.id)?;
                return Ok(json!({"memory": memory_json(&m), "resolution": r, "duplicate": true}));
            }
            return Err(RpcError::new(code::CONFLICT, format!("commitment is already {}", m.status.unwrap_or_default())));
        }
        if m.revision != a.revision {
            return Err(RpcError::conflict(format!("commitment is at revision {}, not {}", m.revision, a.revision), m.revision));
        }
        if let Some(sid) = &a.session_id {
            let s = Self::need_session(&tx, sid)?;
            if s.project_id.as_deref() != Some(m.project_id.as_str()) {
                return Err(RpcError::forbidden("session is not bound to the commitment's project"));
            }
        }
        let actor = if role == Role::User { "user" } else { "agent" };
        tx.execute(
            "INSERT INTO resolutions(memory_id, revision, resolution, session_id, actor, note, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![m.id, m.revision, a.resolution, a.session_id, actor, a.note, now],
        )?;
        tx.execute("UPDATE memories SET status=?1, updated_at=?2 WHERE id=?3", params![a.resolution, now, m.id])?;
        let m = Self::get_memory(&tx, &m.id)?;
        let r = self_resolution(&tx, &m.id)?;
        tx.commit()?;
        Ok(json!({"memory": memory_json(&m), "resolution": r, "duplicate": false}))
    }

    // ------------------------------------------------------------ events

    fn events_record(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            session_id: Option<String>,
            project_id: Option<String>,
            client: String,
            kind: String,
            #[serde(default)]
            gap: bool,
            detail: Option<Value>,
            occurred_at: Option<String>,
        }
        let a: P = p(params)?;
        validate_text(&a.kind, "kind", 128)?;
        let now = self.clock.now_ms();
        let at = match a.occurred_at {
            Some(t) => parse_time(&t).ok_or_else(|| RpcError::invalid_params("invalid occurred_at"))?,
            None => now,
        };
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pid = if let Some(sid) = &a.session_id {
            let pid = Self::need_session(&tx, sid)?.project_id;
            if a.project_id.is_some() && a.project_id != pid {
                return Err(RpcError::invalid_params("project_id does not match session"));
            }
            pid
        } else {
            if let Some(id) = &a.project_id {
                Self::project_json(&tx, id)?;
            }
            a.project_id
        };
        let detail = a.detail.map(|d| serde_json::to_string(&d)).transpose()?;
        if detail.as_ref().is_some_and(|d| d.len() > 16 * 1024) {
            return Err(RpcError::invalid_params("detail exceeds 16 KiB"));
        }
        tx.execute(
            "INSERT INTO events(project_id, session_id, client, kind, gap, detail_json, occurred_at, recorded_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![pid, a.session_id, a.client, a.kind, a.gap as i64, detail, at, now],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(json!({"event_id": id, "recorded_at": fmt_time(now), "observed_by": "runtime"}))
    }

    fn events_list(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            project_id: Option<String>,
            session_id: Option<String>,
            limit: Option<i64>,
            after_id: Option<i64>,
        }
        let a: P = p(params)?;
        if a.project_id.is_none() && a.session_id.is_none() {
            return Err(RpcError::invalid_params("project_id or session_id is required"));
        }
        let limit = a.limit.unwrap_or(500).clamp(1, 5000);
        let after = a.after_id.unwrap_or(0);
        if after < 0 {
            return Err(RpcError::invalid_params("after_id must be non-negative"));
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, session_id, client, kind, gap, detail_json, occurred_at FROM events
             WHERE (?1 IS NULL OR project_id=?1) AND (?2 IS NULL OR session_id=?2) AND id > ?4 ORDER BY id LIMIT ?3",
        )?;
        let mut v: Vec<Value> = stmt
            .query_map(params![a.project_id, a.session_id, limit + 1, after], |r| {
                let d: Option<String> = r.get(5)?;
                Ok(json!({"id": r.get::<_, i64>(0)?, "session_id": r.get::<_, Option<String>>(1)?, "client": r.get::<_, String>(2)?,
                    "kind": r.get::<_, String>(3)?, "gap": r.get::<_, i64>(4)? == 1,
                    "detail": d.and_then(|d| serde_json::from_str::<Value>(&d).ok()), "occurred_at": fmt_time(r.get(6)?)}))
            })?
            .collect::<Result<_, _>>()?;
        if v.len() > limit as usize {
            v.pop();
            let next = v.last().map(|event| &event["id"]);
            return Ok(json!({"events": v, "next_after_id": next}));
        }
        Ok(json!({"events": v}))
    }

    // ------------------------------------------------------------ sync

    fn sync_status(&mut self, params: Value) -> R {
        #[derive(Deserialize)]
        struct P {
            project_id: String,
        }
        let a: P = p(params)?;
        let proj = Self::project_json(&self.conn, &a.project_id)?;
        let count = |st: &str| -> Result<i64, RpcError> {
            Ok(self.conn.query_row(
                "SELECT COUNT(*) FROM outbox WHERE project_id=?1 AND sink='pier' AND status=?2",
                params![a.project_id, st],
                |r| r.get(0),
            )?)
        };
        // A failed first pull has no snapshot. Also read errors saved by older runtimes.
        let pull_error: Option<String> = self.conn.query_row(
            "SELECT COALESCE((SELECT error FROM pier_pull_errors WHERE project_id=?1),
                             (SELECT last_error FROM pier_snapshots WHERE project_id=?1))",
            [&a.project_id], |r| r.get(0))?;
        Ok(json!({
            "pull_error": pull_error,
            "project_id": a.project_id, "enabled": proj["sync"]["pier"],
            "sink": self.sink_kind(),
            "pending": count("pending")?, "confirmed": count("confirmed")?,
            "last_error": self.conn.query_row(
                "SELECT last_error FROM outbox WHERE project_id=?1 AND sink='pier' AND status='pending' AND last_error IS NOT NULL ORDER BY updated_at DESC LIMIT 1",
                [&a.project_id], |r| r.get::<_, String>(0)).optional()?.or(pull_error),
            "pulled_at": self.conn.query_row("SELECT fetched_at FROM pier_snapshots WHERE project_id=?1", [&a.project_id], |r| r.get::<_, i64>(0)).optional()?.map(fmt_time),
        }))
    }

    /// Deliver pending outbox items for projects whose pier sync is enabled. Never
    /// called implicitly by the runtime; a client (e.g. the adapter at Stop) asks.
    /// The server runs the three steps with the store unlocked during delivery.
    fn sync_flush(&mut self, params: Value) -> R {
        let plan = self.flush_plan(params)?;
        let Some((sink, items)) = plan else { return Ok(Self::no_sink()) };
        self.flush_record(sink.kind(), Self::deliver_all(&sink, items))
    }

    /// Step 2 of a flush, run without the store lock by the server.
    pub fn deliver_all(sink: &Sink, items: Vec<(String, Target, Value)>) -> Vec<(String, Result<Delivery, String>)> {
        let mut transport = None;
        items.into_iter().map(|(cid, t, payload)| {
            let result = sink.deliver_with(&cid, &t, &payload, &mut transport);
            (cid, result)
        }).collect()
    }

    pub fn no_sink() -> Value {
        json!({"sink": "absent", "delivered": 0, "already_had": 0, "failed": 0, "note": "no sink configured; checkpoints stay saved locally and pending. Run `rcp pier login` to deliver to Pier."})
    }

    /// Step 1 of a flush: what to deliver, and where. None when no sink is configured.
    #[allow(clippy::type_complexity)]
    pub fn flush_plan(&self, params: Value) -> Result<Option<(Sink, Vec<(String, Target, Value)>)>, RpcError> {
        #[derive(Deserialize)]
        struct P {
            project_id: Option<String>,
            checkpoint_id: Option<String>,
        }
        let a: P = p(if params.is_null() { json!({}) } else { params })?;
        let Some(sink) = self.sink.clone().filter(|s| s.kind() != "absent") else { return Ok(None) };
        let rows: Vec<(String, String, String, String)> = {
            // Use an indexed equality for immediate delivery. A nullable OR here
            // would make SQLite walk the pending queue even for one known ID.
            let tail = if a.checkpoint_id.is_some() {
                "AND o.checkpoint_id=?2"
            } else {
                "ORDER BY o.attempts, o.updated_at, c.created_at, c.revision, o.rowid LIMIT 50"
            };
            let mut stmt = self.conn.prepare_cached(&format!(
                "SELECT o.checkpoint_id, o.project_id, pr.name, COALESCE(se.client, 'agent') FROM outbox o
                   JOIN sync_policies sp ON sp.project_id=o.project_id AND sp.sink=o.sink
                   JOIN projects pr ON pr.id=o.project_id
                   JOIN checkpoints c ON c.id=o.checkpoint_id LEFT JOIN sessions se ON se.id=c.session_id
                 WHERE o.sink='pier' AND o.status='pending' AND sp.enabled=1 AND (?1 IS NULL OR o.project_id=?1)
                 {tail}",
            ))?;
            let mut args = vec![a.project_id.as_deref()];
            if let Some(id) = a.checkpoint_id.as_deref() {
                args.push(Some(id));
            }
            let v = stmt.query_map(rusqlite::params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, _>>()?;
            v
        };
        let mut items = vec![];
        for (cid, pid, name, client) in rows {
            if let Some(payload) = Self::checkpoint_json(&self.conn, &cid)? {
                let payload = Self::on_top_of_saved(&self.conn, payload)?;
                items.push((cid, Target { project: sink.project_name(&pid, &name), client }, payload));
            }
        }
        Ok(Some((sink, items)))
    }

    /// Step 3 of a flush: record what each delivery returned.
    pub fn flush_record(&mut self, kind: &str, results: Vec<(String, Result<Delivery, String>)>) -> R {
        let (mut delivered, mut had, mut failed) = (0, 0, 0);
        let mut last_error = None;
        if results.is_empty() {
            return Ok(json!({"sink": kind, "delivered": 0, "already_had": 0, "failed": 0}));
        }
        let now = self.clock.now_ms();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (cid, res) in results {
            let (status, receipt, err) = match &res {
                Ok(Delivery::Accepted(r) | Delivery::AlreadyHad(r)) => ("confirmed", Some(r), None),
                Err(e) => ("pending", None, Some(e)),
            };
            let changed = tx.prepare_cached(
                "UPDATE outbox SET status=?1, receipt=?2, last_error=?3, attempts=attempts+1, updated_at=?4,
                 confirmed_at=CASE WHEN ?1='confirmed' THEN ?4 ELSE confirmed_at END WHERE checkpoint_id=?5 AND sink='pier' AND status='pending'",
            )?.execute(params![status, receipt, err, now, cid])?;
            if changed == 0 {
                continue;
            }
            match res {
                Ok(Delivery::Accepted(_)) => delivered += 1,
                Ok(Delivery::AlreadyHad(_)) => had += 1,
                Err(e) => {
                    failed += 1;
                    last_error = Some(e);
                }
            }
        }
        tx.commit()?;
        let mut out = json!({"sink": kind, "delivered": delivered, "already_had": had, "failed": failed});
        if let Some(e) = last_error {
            out["last_error"] = json!(e);
        }
        Ok(out)
    }

    /// Fetch the project's shared state from Pier into a local snapshot, which recall shows
    /// as "from Pier", never as user-confirmed. Only for projects with sync on.
    fn sync_pull(&mut self, params: Value) -> R {
        let Some((sink, pid, target)) = self.pull_plan(params)? else {
            return Ok(json!({"pulled": false, "reason": "sync is off for this project, or no sink is configured"}));
        };
        let res = sink.pull(&target);
        self.pull_record(&pid, res)
    }

    pub fn pull_plan(&self, params: Value) -> Result<Option<(Sink, String, Target)>, RpcError> {
        #[derive(Deserialize)]
        struct P {
            project_id: String,
        }
        let a: P = p(params)?;
        let Some(sink) = self.sink.clone().filter(|s| s.kind() != "absent") else { return Ok(None) };
        let row: Option<String> = self
            .conn
            .query_row(
                "SELECT pr.name FROM projects pr JOIN sync_policies sp ON sp.project_id=pr.id AND sp.sink='pier' AND sp.enabled=1 WHERE pr.id=?1",
                [&a.project_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(name) = row else { return Ok(None) };
        Ok(Some((sink.clone(), a.project_id.clone(), Target { project: sink.project_name(&a.project_id, &name), client: "rcp".into() })))
    }

    pub fn pull_record(&mut self, project_id: &str, res: Result<Option<String>, String>) -> R {
        let now = self.clock.now_ms();
        match res {
            Ok(Some(body)) => {
                let (body, clipped) = crate::snapshot::fit(&body, 16_000);
                if body.trim().is_empty() {
                    return self.pull_record(project_id, Err("empty shared context".into()));
                }
                let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                if clipped {
                    tx.execute("INSERT OR IGNORE INTO clipped_snapshots(project_id) VALUES (?1)", [project_id])?;
                } else {
                    tx.execute("DELETE FROM clipped_snapshots WHERE project_id=?1", [project_id])?;
                }
                tx.execute("DELETE FROM pier_pull_errors WHERE project_id=?1", [project_id])?;
                tx.execute(
                    "INSERT INTO pier_snapshots(project_id, body, fetched_at, last_error, tried_at) VALUES (?1,?2,?3,NULL,?3)
                     ON CONFLICT(project_id) DO UPDATE SET body=excluded.body, fetched_at=excluded.fetched_at, last_error=NULL, tried_at=excluded.tried_at",
                    params![project_id, body, now],
                )?;
                tx.commit()?;
                Ok(json!({"pulled": true, "chars": body.chars().count(), "fetched_at": fmt_time(now)}))
            }
            Ok(None) => Ok(json!({"pulled": false, "reason": "the sink has no shared state to offer"})),
            Err(e) => {
                self.conn.execute(
                    "INSERT INTO pier_pull_errors(project_id,error,tried_at) VALUES (?1,?2,?3)
                     ON CONFLICT(project_id) DO UPDATE SET error=excluded.error, tried_at=excluded.tried_at",
                    params![project_id, e, now],
                )?;
                Ok(json!({"pulled": false, "error": e}))
            }
        }
    }
}

fn self_resolution(c: &Connection, id: &str) -> Result<Option<Value>, RpcError> {
    Ok(c
        .query_row(
            "SELECT revision, resolution, session_id, actor, note, created_at FROM resolutions WHERE memory_id=?1",
            [id],
            |r| {
                Ok(json!({"revision": r.get::<_, i64>(0)?, "resolution": r.get::<_, String>(1)?, "session_id": r.get::<_, Option<String>>(2)?,
                    "actor": r.get::<_, String>(3)?, "note": r.get::<_, Option<String>>(4)?, "created_at": fmt_time(r.get(5)?)}))
            },
        )
        .optional()?)
}

#[cfg(test)]
mod pull_tests {
    use super::*;

    #[test]
    fn pull_error_is_visible_before_first_snapshot_and_clears_on_recovery() {
        let mut db = Store::open(Path::new(":memory:"), Clock::System, None).unwrap();
        let path = std::env::current_dir().unwrap();
        let project = db.handle("projects/bind", json!({"path":path}), Role::User).unwrap();
        let pid = project["project"]["id"].as_str().unwrap();
        let status = |db: &mut Store| db.sync_status(json!({"project_id":pid})).unwrap();

        db.pull_record(pid, Err("offline".into())).unwrap();
        let first = status(&mut db);
        assert_eq!(first["pull_error"], "offline");
        assert_eq!(first["last_error"], "offline");
        assert!(first["pulled_at"].is_null());

        db.pull_record(pid, Ok(Some("snapshot".into()))).unwrap();
        let good = status(&mut db);
        assert!(good["last_error"].is_null());
        assert!(good["pull_error"].is_null());
        assert!(good["pulled_at"].is_string());
        db.pull_record(pid, Err("later".into())).unwrap();
        assert_eq!(status(&mut db)["pulled_at"], good["pulled_at"]);
        assert_eq!(status(&mut db)["pull_error"], "later");
        db.pull_record(pid, Ok(Some("updated".into()))).unwrap();
        assert!(status(&mut db)["last_error"].is_null());
    }
}
