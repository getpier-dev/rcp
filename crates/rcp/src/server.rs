//! Foreground runtime: newline-delimited JSON-RPC 2.0 over a private local socket.

use crate::error::{code, RpcError};
use crate::sink::{MockPier, Sink};
use crate::store::{Role, Store};
use crate::sys::{self, Stream};
use crate::time::Clock;
use crate::PROTOCOL_VERSION;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub struct Config {
    pub home: PathBuf,
    pub socket: PathBuf,
    pub clock: Clock,
    pub mock_pier_dir: Option<PathBuf>,
    /// Test hook: exit right after committing (before replying to) this method.
    pub crash_after_commit: Option<String>,
    pub verbose: bool,
}

/// Read or create the 0600 user token that grants the `user` role.
pub fn ensure_user_token(home: &Path) -> std::io::Result<String> {
    let p = home.join("user.token");
    match fs::read_to_string(&p) {
        // An empty token would match a client that sends none, so it counts as missing.
        Ok(t) if !t.trim().is_empty() => return Ok(t.trim().to_string()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    // Moved into place whole: a crash or a full disk can't leave half of it.
    let t = crate::ids::new_secret();
    let tmp = home.join("user.token.tmp");
    let _ = fs::remove_file(&tmp);
    let mut f = sys::private(OpenOptions::new().write(true).create_new(true)).open(&tmp)?;
    f.write_all(t.as_bytes())?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, &p)?;
    Ok(t)
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

struct Shared {
    store: Mutex<Store>,
    sending: Mutex<HashSet<String>>,
    user_token: String,
    crash_after_commit: Option<String>,
    verbose: bool,
}

pub fn run(cfg: Config) -> std::io::Result<()> {
    sys::private_by_default();
    sys::private_dir(&cfg.home)?;

    // Single instance per home.
    let lock = sys::private(OpenOptions::new().create(true).truncate(false).write(true)).open(cfg.home.join("rcpd.lock"))?;
    if lock.try_lock().is_err() {
        return Err(std::io::Error::other(format!("another rcpd is already running for {}", cfg.home.display())));
    }

    let user_token = ensure_user_token(&cfg.home)?;
    // The mock (tests) when asked for; otherwise the real Pier sink, which stays absent until
    // the user signs in with `rcp pier login` and delivers only projects with sync on.
    let sink = match &cfg.mock_pier_dir {
        Some(d) => Sink::Mock(MockPier::new(d.clone())?),
        None => Sink::Pier { home: cfg.home.clone() },
    };
    let sink_kind = sink.kind();
    let store = Store::open(&cfg.home.join("rcp.db"), cfg.clock.clone(), Some(sink))
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    // We hold the lock, so a socket that is there is stale.
    match fs::remove_file(&cfg.socket) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = sys::listen(&cfg.socket, &cfg.home)?;

    let shared = Arc::new(Shared {
        store: Mutex::new(store),
        sending: Mutex::default(),
        user_token,
        crash_after_commit: cfg.crash_after_commit,
        verbose: cfg.verbose,
    });
    eprintln!(
        "rcpd {} ready: protocol {PROTOCOL_VERSION}, socket {}, db {}, pier sink {}",
        env!("CARGO_PKG_VERSION"),
        cfg.socket.display(),
        cfg.home.join("rcp.db").display(),
        if sink_kind == "absent" { "absent (run `rcp pier login`)" } else { sink_kind }
    );
    loop {
        let Ok((stream, _)) = listener.accept() else {
            // Out of file handles, say: that takes a moment to pass, and retrying at once is a busy loop.
            std::thread::sleep(std::time::Duration::from_millis(50));
            continue;
        };
        if !sys::same_user(&stream) {
            eprintln!("rcpd: rejected connection from another user");
            continue;
        }
        let shared = shared.clone();
        std::thread::spawn(move || {
            if let Err(e) = serve(stream, &shared) {
                if shared.verbose {
                    eprintln!("rcpd: connection ended: {e}");
                }
            }
        });
    }
}

fn serve(stream: Stream, sh: &Shared) -> std::io::Result<()> {
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut role = Role::Bridge;
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        let started = Instant::now();
        let (id, method, result) = match serde_json::from_slice::<Value>(&line) {
            Err(e) => (Value::Null, String::new(), Err(RpcError::new(code::PARSE, e.to_string()))),
            Ok(req) if req.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
                || req.get("id").is_some_and(|id| !(id.is_null() || id.is_string() || id.is_number())) =>
            {
                (Value::Null, String::new(), Err(RpcError::new(code::INVALID_REQUEST, "invalid request envelope")))
            }
            Ok(req) => {
                let id = req.get("id").cloned();
                let method = req.get("method").and_then(Value::as_str).map(str::to_string);
                let res = match (&method, req.get("jsonrpc").and_then(Value::as_str)) {
                    (Some(m), Some("2.0")) => {
                        let params = req.get("params").cloned().unwrap_or(Value::Null);
                        if !params.is_null() && !params.is_object() && !params.is_array() {
                            Err(RpcError::invalid_params("params must be structured"))
                        } else if m == "rcp/hello" {
                            hello(params, sh, &mut role)
                        } else if m == "sync/flush" || m == "sync/pull" {
                            network(m, params, sh)
                        } else {
                            sh.store.lock().unwrap_or_else(|p| p.into_inner()).handle(m, params, role)
                        }
                    }
                    _ => Err(RpcError::new(code::INVALID_REQUEST, "expected a JSON-RPC 2.0 request object")),
                };
                match id {
                    None if method.is_some() => continue, // notification: no reply
                    // Not a request at all, such as a batch. Silence would leave the client waiting.
                    None => (Value::Null, String::new(), res),
                    Some(id) => (id, method.unwrap_or_default(), res),
                }
            }
        };
        if result.is_ok() && sh.crash_after_commit.as_deref() == Some(method.as_str()) {
            eprintln!("rcpd: test crash after committing {method}, before acknowledging");
            std::process::exit(86);
        }
        if sh.verbose {
            eprintln!("rcpd: {method} {:?} {}", started.elapsed(), if result.is_ok() { "ok" } else { "err" });
        }
        let resp = match result {
            Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
            Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": e.to_json()}),
        };
        let mut out = serde_json::to_vec(&resp).unwrap_or_default();
        out.push(b'\n');
        writer.write_all(&out)?;
    }
}

/// Flush and pull reach the network, so the store is unlocked while they wait: plan under
/// the lock, talk to the sink without it, then record under the lock again.
fn network(method: &str, params: Value, sh: &Shared) -> Result<Value, RpcError> {
    let lock = || sh.store.lock().unwrap_or_else(|p| p.into_inner());
    if method == "sync/flush" {
        // Reserve checkpoint IDs while planning, including when a global
        // flush overlaps a project flush. No locks are held during HTTP.
        let (sink, items) = {
            let db = lock();
            let Some((sink, mut items)) = db.flush_plan(params)? else { return Ok(Store::no_sink()) };
            let mut busy = sh.sending.lock().unwrap_or_else(|p| p.into_inner());
            items.retain(|(id, _, _)| busy.insert(id.clone()));
            (sink, items)
        };
        let results = Store::deliver_all(&sink, items);
        let mut db = lock();
        let mut busy = sh.sending.lock().unwrap_or_else(|p| p.into_inner());
        for (id, _) in &results {
            busy.remove(id);
        }
        db.flush_record(sink.kind(), results)
    } else {
        let plan = lock().pull_plan(params)?;
        let Some((sink, pid, target)) = plan else {
            return Ok(json!({"pulled": false, "reason": "sync is off for this project, or no sink is configured"}));
        };
        let res = sink.pull(&target);
        lock().pull_record(&pid, res)
    }
}

fn hello(params: Value, sh: &Shared, role: &mut Role) -> Result<Value, RpcError> {
    let version = params.get("version").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION);
    if version != PROTOCOL_VERSION {
        return Err(RpcError::new(code::UNSUPPORTED_VERSION, format!("unsupported protocol version {version}"))
            .with_data(json!({"supported_versions": [PROTOCOL_VERSION]})));
    }
    match params.get("role").and_then(Value::as_str).unwrap_or("bridge") {
        "bridge" => *role = Role::Bridge,
        "user" => {
            let t = params.get("user_token").and_then(Value::as_str).unwrap_or("");
            if !ct_eq(t, &sh.user_token) {
                return Err(RpcError::forbidden("invalid user token"));
            }
            *role = Role::User;
        }
        r => return Err(RpcError::invalid_params(format!("unknown role {r:?}"))),
    }
    Ok(json!({"version": PROTOCOL_VERSION, "role": if *role == Role::User { "user" } else { "bridge" }}))
}
