//! Native model-facing bridge commands. The agent runs these through its normal
//! shell; they speak the RCP socket protocol directly with the bridge role. No
//! MCP server is involved. They can read, checkpoint, propose and record
//! completion; they can never confirm or revoke (no user token is ever read).
//!
//!   <adapter> checkpoint --session S [--goal G] [--decision D [--why W]]...
//!                         [--tried T [--why-ruled-out W]]... [--verified V]...
//!                         [--unverified U]... [--next N]... [--event-id E] [--json FILE|-]
//!   <adapter> recall     --session S [--event turn] [--budget CHARS]
//!   <adapter> propose    --session S [--kind instruction|commitment] [--on EVENT]
//!                         [--not-before RFC3339] [--supersedes MEM --base-revision N] TEXT...
//!   <adapter> complete   --session S --memory M --revision N --note TEXT

use super::{connect, packet_text, profile};
use crate::client::{default_home, socket_path, ClientError};
use crate::client::Client;
use crate::ids::fnv64;
use serde_json::{json, Value};
use std::io::Read;

fn die(m: &str) -> ! {
    eprintln!("{}: {m}", profile().bin);
    std::process::exit(1)
}

/// Ordered flag list, so `--why` binds to the `--decision` right before it.
const FLAGS: &[&str] = &[
    "session", "event", "event-id", "json", "budget", "goal", "decision", "why", "tried", "why-ruled-out", "verified", "unverified", "next", "none",
    "kind", "on", "not-before", "supersedes", "base-revision", "memory", "revision", "note",
];

fn parse(args: &[String]) -> (Vec<(String, String)>, Vec<String>) {
    let mut flags = vec![];
    let mut pos = vec![];
    let mut i = 0;
    while i < args.len() {
        if let Some(f) = args[i].strip_prefix("--") {
            let v = args.get(i + 1).cloned().unwrap_or_else(|| die(&format!("--{f} needs a value")));
            // `--goal --next "x"` is a forgotten value, not a goal called "--next".
            if v.strip_prefix("--").is_some_and(|n| FLAGS.contains(&n)) {
                die(&format!("--{f} needs a value, but {v} came next; nothing was saved"));
            }
            flags.push((f.to_string(), v));
            i += 2;
        } else {
            pos.push(args[i].clone());
            i += 1;
        }
    }
    (flags, pos)
}

fn get<'a>(flags: &'a [(String, String)], k: &str) -> Option<&'a str> {
    flags.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
}

/// Resolve the session and check it belongs to the project bound to the current directory.
fn session(c: &mut Client, flags: &[(String, String)]) -> (String, String) {
    let sid = get(flags, "session").unwrap_or_else(|| die("--session is required (your RCP session id is in the <rcp-memory> block)"));
    let s = c.call("sessions/get", json!({"session_id": sid})).unwrap_or_else(|e| die(&e.to_string()));
    let pid = s["session"]["project_id"].as_str().unwrap_or_else(|| die("that RCP session is not bound to a project")).to_string();
    if let Ok(cwd) = std::env::current_dir() {
        if let Ok(r) = c.call("projects/resolve", json!({"path": cwd})) {
            if let Some(here) = r["project"]["id"].as_str() {
                if here != pid {
                    die(&format!("session {sid} belongs to another project than {}", cwd.display()));
                }
            }
        }
    }
    (sid.to_string(), pid)
}

/// Refuse what a command would otherwise ignore: a flag it doesn't know, or words left over
/// because the quotes around a value were missing or lost in the shell.
fn check(cmd: &str, flags: &[(String, String)], pos: &[String]) {
    let known: &[&str] = match cmd {
        "recall" => &["session", "event", "budget"],
        "propose" => &["session", "kind", "on", "not-before", "supersedes", "base-revision"],
        "complete" => &["session", "memory", "revision", "note"],
        _ => &["session", "event-id", "json", "goal", "decision", "why", "tried", "why-ruled-out", "verified", "unverified", "next", "none"],
    };
    if let Some((f, _)) = flags.iter().find(|(f, _)| !known.contains(&f.as_str())) {
        die(&format!("unknown flag --{f} for {cmd}; nothing was saved"));
    }
    if cmd != "propose" && !pos.is_empty() {
        die(&format!("{:?} belongs to no flag; put each value in quotes. Nothing was saved", pos.join(" ")));
    }
}

pub fn run(cmd: &str, args: &[String]) {
    let (flags, pos) = parse(args);
    check(cmd, &flags, &pos);
    let mut c = connect().unwrap_or_else(|e| {
        if let ClientError::Io(io) = &e {
            if crate::sys::sandbox_blocked(io) {
                die(&format!(
                    "the sandbox blocked the RCP socket {}; NOTHING was saved. Tell the user: their agent sandbox must allow this one socket ({}).",
                    socket_path(&default_home()).display(),
                    profile().sandbox_help
                ));
            }
        }
        die(&e.to_string())
    });
    let (sid, pid) = session(&mut c, &flags);
    let out = match cmd {
        "checkpoint" => checkpoint(&mut c, &sid, &flags),
        "recall" => {
            let ev = get(&flags, "event").unwrap_or("turn");
            let mut p = json!({"session_id": sid, "event": ev});
            if let Some(b) = get(&flags, "budget") {
                p["budget_chars"] = json!(b.parse::<usize>().unwrap_or_else(|_| die("--budget must be a number of characters")));
            }
            let r = c.call("context/recall", p).unwrap_or_else(|e| die(&e.to_string()));
            packet_text(&r["packet"])
        }
        "propose" => {
            let text = pos.join(" ");
            if text.trim().is_empty() {
                die("propose needs the proposed text");
            }
            let mut p = json!({"text": text, "proposed_by": {"session_id": sid}});
            if let Some(m) = get(&flags, "supersedes") {
                let base = get(&flags, "base-revision").and_then(|b| b.parse::<i64>().ok()).unwrap_or_else(|| die("--supersedes needs --base-revision"));
                p["supersedes"] = json!({"memory_id": m, "base_revision": base});
            } else {
                let kind = get(&flags, "kind").unwrap_or(if get(&flags, "on").is_some() { "commitment" } else { "instruction" });
                p["project_id"] = json!(pid);
                p["kind"] = json!(kind);
                if kind == "commitment" {
                    p["trigger"] = json!({"event": get(&flags, "on").unwrap_or("handoff")});
                    if let Some(nb) = get(&flags, "not-before") {
                        p["trigger"]["not_before"] = json!(nb);
                    }
                }
            }
            let r = c.call("memory/propose", p).unwrap_or_else(|e| die(&e.to_string()));
            let id = r["draft"]["draft_id"].as_str().unwrap_or("");
            format!("Draft {id} recorded. It is NOT in force until the user confirms it outside this chat (`rcp confirm {id}`).")
        }
        "complete" => {
            let mem = get(&flags, "memory").unwrap_or_else(|| die("--memory is required"));
            let rev: i64 = get(&flags, "revision").and_then(|r| r.parse().ok()).unwrap_or_else(|| die("--revision is required"));
            let note = get(&flags, "note").unwrap_or_else(|| die("--note is required: say what you actually did"));
            let r = c
                .call("commitments/resolve", json!({"memory_id": mem, "revision": rev, "resolution": "completed", "session_id": sid, "note": note}))
                .unwrap_or_else(|e| die(&e.to_string()));
            format!("Commitment {mem} r{rev} recorded as completed by {sid}{}.", if r["duplicate"] == true { " (already recorded)" } else { "" })
        }
        _ => die("unknown bridge command"),
    };
    println!("{out}");
}

fn checkpoint(c: &mut Client, sid: &str, flags: &[(String, String)]) -> String {
    let mut p = json!({"session_id": sid});
    if let Some(src) = get(flags, "json") {
        let txt = if src == "-" {
            let mut s = String::new();
            let _ = std::io::stdin().read_to_string(&mut s);
            s
        } else {
            std::fs::read_to_string(src).unwrap_or_else(|e| die(&format!("{src}: {e}")))
        };
        let v: Value = serde_json::from_str(txt.trim_start_matches('\u{feff}')).unwrap_or_else(|e| die(&format!("--json: {e}")));
        for k in ["goal", "decisions", "tried", "verified", "unverified", "next"] {
            if let Some(x) = v.get(k) {
                p[k] = x.clone();
            }
        }
        for k in ["decisions", "tried", "verified", "unverified", "next"] {
            if let Some(a) = p[k].as_array().cloned() {
                p[k] = Value::Array(a.into_iter().map(|e| if e.is_string() { json!({"text": e}) } else { e }).collect());
            }
        }
    }
    // Flags: lists only exist if mentioned, so an omitted field stays "unknown".
    for (k, v) in flags {
        match k.as_str() {
            "goal" => p["goal"] = json!(v),
            "decision" => push(&mut p, "decisions", json!({"text": v})),
            "why" => attach(&mut p, "decisions", "why", v),
            "tried" => push(&mut p, "tried", json!({"text": v})),
            "why-ruled-out" => attach(&mut p, "tried", "why_ruled_out", v),
            "verified" | "unverified" | "next" => push(&mut p, k, json!({"text": v})),
            "none" => {
                // `--none verified` records "reported: none" rather than unknown.
                if ["decisions", "tried", "verified", "unverified", "next"].contains(&v.as_str()) && p.get(v.as_str()).is_none() {
                    p[v.as_str()] = json!([]);
                }
            }
            _ => {}
        }
    }
    // Everything a model reports through the bridge is agent-reported.
    for k in ["decisions", "tried", "verified", "unverified", "next"] {
        if let Some(a) = p.get_mut(k).and_then(Value::as_array_mut) {
            for e in a.iter_mut().filter(|e| e.is_object()) {
                e["source"] = json!("agent_reported");
            }
        }
    }
    let eid = match get(flags, "event-id") {
        Some(e) => e.to_string(),
        None => format!("ckpt_{:016x}", fnv64(p.to_string().as_bytes())),
    };
    p["event_id"] = json!(eid);
    let mut r = c.call("checkpoints/append", p.clone()).unwrap_or_else(|e| die(&e.to_string()));
    // The same words as an older checkpoint, after others in between: the work went back to
    // that state, so it has to become the latest again rather than count as a repeat.
    if r["duplicate"] == true && get(flags, "event-id").is_none() {
        let l = c.call("checkpoints/list", json!({"session_id": sid, "limit": 1})).unwrap_or_else(|e| die(&e.to_string()));
        let last = &l["checkpoints"][0];
        let same = ["goal", "decisions", "tried", "verified", "unverified", "next"].iter().all(|k| last[k] == r["checkpoint"][k]);
        if !same {
            p["event_id"] = json!(format!("ckpt_{:016x}", fnv64(format!("{eid}{}", last["id"]).as_bytes())));
            r = c.call("checkpoints/append", p).unwrap_or_else(|e| die(&e.to_string()));
        }
    }
    let mut ck = r["checkpoint"].clone();
    let status = |ck: &Value| match &ck["sync"]["pier"] {
        Value::String(s) => s.clone(),
        v => v["status"].as_str().unwrap_or("?").to_string(),
    };
    // Send it to Pier now rather than at the next Stop: near a usage limit this
    // command may be the last thing the session runs.
    let mut note = String::new();
    if status(&ck) == "pending" {
        if let (Some(pid), Some(id)) = (ck["project_id"].as_str().map(String::from), ck["id"].as_str().map(String::from)) {
            match c.call("sync/flush", json!({"project_id": pid, "checkpoint_id": id})) {
                Ok(f) => {
                    if let Ok(g) = c.call("checkpoints/get", json!({"checkpoint_id": id})) {
                        ck = g["checkpoint"].clone();
                    }
                    if let Some(e) = f["last_error"].as_str().filter(|_| status(&ck) == "pending") {
                        note = format!(" ({e}; it stays queued and is retried at the next Stop)");
                    }
                }
                Err(e) => note = format!(" ({e}; it stays queued and is retried at the next Stop)"),
            }
        }
    }
    let pier = status(&ck) + &note;
    format!(
        "Checkpoint {} r{} saved locally for session {sid}{}. Pier: {pier}.",
        ck["id"].as_str().unwrap_or(""),
        ck["revision"],
        if r["duplicate"] == true { " (duplicate of an existing record; nothing new written)" } else { "" }
    )
}

fn push(p: &mut Value, k: &str, v: Value) {
    if !p[k].is_array() {
        p[k] = json!([]);
    }
    p[k].as_array_mut().unwrap().push(v);
}

fn attach(p: &mut Value, list: &str, field: &str, v: &str) {
    match p[list].as_array_mut().and_then(|a| a.last_mut()) {
        Some(last) => last[field] = json!(v),
        None => die(&format!("--{} must follow a --{} entry", field.replace('_', "-"), if list == "decisions" { "decision" } else { "tried" })),
    }
}
