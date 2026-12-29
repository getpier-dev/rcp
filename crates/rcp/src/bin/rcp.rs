//! rcp: the user's CLI. Connects with the user role (token in $RCP_HOME/user.token),
//! so it can confirm, revise and revoke memories. Model-facing adapters never use it.

use rcp_core::client::{default_home, socket_path, Client};
use rcp_core::render::render_packet;
use rcp_core::sys::{canonicalize, Hidden};
use rcp_core::time::{fmt_time, parse_time};
use serde_json::{json, Value};
use rcp_core::sink::{safe_url, PierConfig, PierHttp, DEFAULT_PIER_URL};
use std::io::{BufRead, Write};
use std::time::Duration;

const USAGE: &str = "usage: rcp [--json] <command>

  status                                   runtime info and projects
  project bind <path> [--name N] [--project ID]
  project list
  project sync <on|off> [--path P | --project ID]     opt this project in/out of the Pier sink
  remember <text...> [scope] [--path P | --project ID]   store a standing instruction
  commit <text...> --on EVENT [--not-before RFC3339|+30m|+2h|+1d] [scope] [--path P]
  list [--all] [--path P | --project ID]
  show <memory_id>                          revisions, presentations, resolution
  revise <memory_id> <text...>              new revision (stale bases are rejected)
  revoke <memory_id> [--reason R]
  proposals [--path P]                      drafts proposed by agents (not in force)
  confirm <draft_id> [--text T]             put a draft in force
  reject <draft_id>
  resolve <memory_id> <completed|cancelled> [--note N]
  checkpoints [--session S | --path P] [--limit N]
  recall --session S --event E              what a client would be given (read-only)
  handoff-ref --session S                   single-use reference for launching a separate session
  sync <status|flush|pull> [--path P]

  setup [claude] [codex] [cursor] [antigravity] [opencode] [service]
                                           wire the hooks and keep rcpd running (default: all that apply)
  setup remove [any of the above]           take RCP's entries and the service out again
  pier login [--url URL]                    paste a Pier API key (stored in $RCP_HOME/pier.json, 0600)
  pier link <pier-project> [--path P | --project ID]   which Pier project this RCP project syncs to
  pier status | pier logout
  clock now | every <seconds> <task> | list | take | watch | cancel <id>
  call <method> [json-params]               raw request with the user role

scope: [--audience all|main|delegated|session] [--agent-type T] [--session S]
events: session.start session.resume session.compact session.clear subagent.start turn handoff session.end";

const FLAGS: &[&str] =
    &["name", "project", "path", "on", "not-before", "audience", "agent-type", "session", "reason", "text", "note", "limit", "event", "url"];

struct Args {
    pos: Vec<String>,
    flags: Vec<(String, String)>,
    json: bool,
    all: bool,
}

impl Args {
    fn parse() -> Args {
        let mut pos = vec![];
        let mut flags = vec![];
        let mut json = false;
        let mut all = false;
        let mut it = std::env::args().skip(1);
        while let Some(a) = it.next() {
            match a.as_str() {
                "--json" => json = true,
                "--all" => all = true,
                "--version" => {
                    println!("rcp {}", env!("CARGO_PKG_VERSION"));
                    std::process::exit(0)
                }
                "-h" | "--help" => {
                    println!("{USAGE}");
                    std::process::exit(0)
                }
                f if f.starts_with("--") => {
                    let v = it.next().unwrap_or_else(|| die(&format!("{f} needs a value")));
                    // Ignoring one would store a rule for everyone that was meant for one session.
                    if !FLAGS.contains(&&f[2..]) {
                        die(&format!("unknown option {f}"));
                    }
                    if v.strip_prefix("--").is_some_and(|n| FLAGS.contains(&n)) {
                        die(&format!("{f} needs a value, but {v} came next"));
                    }
                    flags.push((f[2..].to_string(), v));
                }
                _ => pos.push(a),
            }
        }
        Args { pos, flags, json, all }
    }
    fn flag(&self, k: &str) -> Option<&str> {
        self.flags.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }
    fn text_from(&self, i: usize) -> String {
        let t = self.pos.get(i..).map(|s| s.join(" ")).unwrap_or_default();
        if t.trim().is_empty() {
            die("text is required");
        }
        t
    }
}

fn die(m: &str) -> ! {
    eprintln!("rcp: {m}");
    std::process::exit(2)
}

fn connect() -> Client {
    let home = default_home();
    let token = std::fs::read_to_string(home.join("user.token"))
        .unwrap_or_else(|e| die(&format!("cannot read {}/user.token ({e}); is rcpd running with this RCP_HOME?", home.display())));
    Client::open(&socket_path(&home), "rcp-cli", Some(token.trim()), Duration::from_secs(10))
        .unwrap_or_else(|e| die(&e.to_string()))
}

fn call(c: &mut Client, m: &str, p: Value) -> Value {
    c.call(m, p).unwrap_or_else(|e| die(&e.to_string()))
}

fn project_id(c: &mut Client, a: &Args) -> String {
    if let Some(p) = a.flag("project") {
        return p.to_string();
    }
    let path = abs(a.flag("path").unwrap_or("."));
    let r = call(c, "projects/resolve", json!({"path": path}));
    r["project"]["id"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| die(&format!("{path} is not inside a bound project; run `rcp project bind <dir>` first")))
}

/// `--path .` and other relative paths mean the folder as the shell sees it.
fn abs(p: &str) -> String {
    // One that doesn't exist still has to name the same place to rcpd, which runs elsewhere.
    canonicalize(p).or_else(|_| std::path::absolute(p)).map(|d| d.to_string_lossy().to_string()).unwrap_or_else(|_| p.to_string())
}

fn scope(a: &Args) -> Value {
    let mut s = json!({"audience": a.flag("audience").unwrap_or(if a.flag("session").is_some() { "session" } else if a.flag("agent-type").is_some() { "delegated" } else { "all" })});
    if let Some(t) = a.flag("agent-type") {
        s["agent_type"] = json!(t);
    }
    if let Some(t) = a.flag("session") {
        s["session_id"] = json!(t);
    }
    s
}

fn not_before(v: &str) -> String {
    if let Some(rest) = v.strip_prefix('+') {
        let unit = rest.char_indices().last().map_or("", |(i, _)| &rest[i..]);
        let num = &rest[..rest.len() - unit.len()];
        let n: i64 = num.parse().unwrap_or_else(|_| die("bad duration"));
        let mult = match unit {
            "s" => 1000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => die("duration unit must be s, m, h or d"),
        };
        let at = n.checked_mul(mult).and_then(|d| rcp_core::time::Clock::System.now_ms().checked_add(d));
        // RFC 3339 years have four digits.
        return at.filter(|t| (0..=253_402_300_799_999).contains(t)).map(fmt_time).unwrap_or_else(|| die("that duration is too long"));
    }
    parse_time(v).map(fmt_time).unwrap_or_else(|| die("--not-before must be RFC 3339 or +N[smhd]"))
}

fn print_mem(m: &Value) {
    let extra = if m["kind"] == "commitment" {
        format!(" on {} {} [{}]", m["trigger"]["event"].as_str().unwrap_or("?"),
            m["trigger"]["not_before"].as_str().map(|t| format!("not before {t}")).unwrap_or_default(),
            m["status"].as_str().unwrap_or("?"))
    } else {
        String::new()
    };
    println!(
        "{} r{} {} {} ({}){}\n    {}",
        m["id"].as_str().unwrap_or(""), m["revision"], m["state"].as_str().unwrap_or(""), m["kind"].as_str().unwrap_or(""),
        m["scope"]["audience"].as_str().unwrap_or(""), extra, m["text"].as_str().unwrap_or("")
    );
}

fn main() {
    let a = Args::parse();
    let Some(cmd) = a.pos.first().cloned() else {
        println!("{USAGE}");
        return;
    };
    if cmd == "setup" {
        return setup(&a);
    }
    if cmd == "pier" && a.pos.get(1).map(String::as_str) != Some("link") {
        return pier(&a);
    }
    let mut c = connect();
    let out: Value = match cmd.as_str() {
        "clock" => {
            let op = a.pos.get(1).map(String::as_str).unwrap_or("now");
            if op == "now" {
                call(&mut c, "clock/now", json!({}))
            } else {
                let pid = project_id(&mut c, &a);
                let args = json!({"project_id":pid});
                match op {
                    "every" => call(&mut c, "clock/every", json!({"project_id":pid,
                        "every_seconds":a.pos.get(2).and_then(|v|v.parse::<i64>().ok()),
                        "task":a.pos.get(3..).unwrap_or_default().join(" ")})),
                    "cancel" => call(&mut c, "clock/cancel", json!({"project_id":pid,"id":a.pos.get(2)})),
                    "list" | "take" => call(&mut c, &format!("clock/{op}"), args),
                    "watch" => loop {
                        let tick = call(&mut c, "clock/take", args.clone());
                        if tick["tasks"].as_array().is_some_and(|v| !v.is_empty()) {
                            println!("{tick}");
                        }
                        let ms = tick["wait_ms"].as_u64().unwrap_or(5000).clamp(1, 5000);
                        std::thread::sleep(std::time::Duration::from_millis(ms));
                    },
                    _ => die("clock now | every <seconds> <task> | list | take | watch | cancel <id>"),
                }
            }
        }
        "pier" => {
            let name = a.pos.get(2).cloned().unwrap_or_else(|| die("pier link <pier-project>  (a project name or git remote in Pier)"));
            let pid = project_id(&mut c, &a);
            let home = default_home();
            let mut cfg = PierConfig::load(&home).unwrap_or_else(|e| die(&e.to_string())).unwrap_or_else(|| die("sign in first: rcp pier login"));
            cfg.projects.insert(pid.clone(), name.clone());
            cfg.save(&home).unwrap_or_else(|e| die(&e.to_string()));
            let st = call(&mut c, "sync/status", json!({"project_id": pid}));
            let on = st["enabled"] == json!(true);
            println!("Linked {pid} to Pier project {name}.{}", if on { "" } else { " Sync is off: nothing is sent until you run `rcp project sync on`." });
            return;
        }
        "status" => {
            let d = call(&mut c, "rcp/discover", json!({}));
            let p = call(&mut c, "projects/list", json!({}));
            json!({"runtime": d, "projects": p["projects"]})
        }
        "project" => match a.pos.get(1).map(String::as_str) {
            Some("bind") => {
                let path = abs(a.pos.get(2).map(String::as_str).unwrap_or_else(|| die("project bind <path>")));
                let mut p = json!({"path": path});
                if let Some(n) = a.flag("name") { p["name"] = json!(n); }
                if let Some(n) = a.flag("project") { p["project_id"] = json!(n); }
                call(&mut c, "projects/bind", p)
            }
            Some("list") => call(&mut c, "projects/list", json!({})),
            Some("sync") => {
                let on = match a.pos.get(2).map(String::as_str) { Some("on") => true, Some("off") => false, _ => die("project sync on|off") };
                let pid = project_id(&mut c, &a);
                call(&mut c, "projects/setSync", json!({"project_id": pid, "sink": "pier", "enabled": on}))
            }
            _ => die("project bind|list|sync"),
        },
        "remember" | "commit" => {
            let text = a.text_from(1);
            let pid = project_id(&mut c, &a);
            let mut p = json!({"project_id": pid, "kind": if cmd == "remember" { "instruction" } else { "commitment" }, "text": text, "scope": scope(&a)});
            if cmd == "commit" {
                let ev = a.flag("on").unwrap_or_else(|| die("commit needs --on EVENT"));
                p["trigger"] = json!({"event": ev});
                if let Some(nb) = a.flag("not-before") { p["trigger"]["not_before"] = json!(not_before(nb)); }
            }
            let d = call(&mut c, "memory/propose", p);
            call(&mut c, "memory/confirm", json!({"draft_id": d["draft"]["draft_id"]}))
        }
        "list" => {
            let pid = project_id(&mut c, &a);
            call(&mut c, "memory/list", json!({"project_id": pid, "include_inactive": a.all}))
        }
        "show" => call(&mut c, "memory/get", json!({"memory_id": a.pos.get(1).unwrap_or_else(|| die("show <memory_id>"))})),
        "revise" => {
            let id = a.pos.get(1).cloned().unwrap_or_else(|| die("revise <memory_id> <text>"));
            let text = a.text_from(2);
            let cur = call(&mut c, "memory/get", json!({"memory_id": id}));
            let base = cur["memory"]["revision"].as_i64().unwrap_or(0);
            let d = call(&mut c, "memory/propose", json!({"text": text, "supersedes": {"memory_id": id, "base_revision": base}}));
            call(&mut c, "memory/confirm", json!({"draft_id": d["draft"]["draft_id"]}))
        }
        "revoke" => {
            let id = a.pos.get(1).cloned().unwrap_or_else(|| die("revoke <memory_id>"));
            let cur = call(&mut c, "memory/get", json!({"memory_id": id}));
            call(&mut c, "memory/revoke", json!({"memory_id": id, "base_revision": cur["memory"]["revision"], "reason": a.flag("reason")}))
        }
        "proposals" => {
            let pid = project_id(&mut c, &a);
            call(&mut c, "memory/proposals", json!({"project_id": pid}))
        }
        "confirm" => {
            let id = a.pos.get(1).cloned().unwrap_or_else(|| die("confirm <draft_id>"));
            let mut p = json!({"draft_id": id});
            if let Some(t) = a.flag("text") { p["text"] = json!(t); }
            call(&mut c, "memory/confirm", p)
        }
        "reject" => call(&mut c, "memory/reject", json!({"draft_id": a.pos.get(1).unwrap_or_else(|| die("reject <draft_id>"))})),
        "resolve" => {
            let id = a.pos.get(1).cloned().unwrap_or_else(|| die("resolve <memory_id> completed|cancelled"));
            let res = a.pos.get(2).cloned().unwrap_or_else(|| die("resolve <memory_id> completed|cancelled"));
            let cur = call(&mut c, "memory/get", json!({"memory_id": id}));
            call(&mut c, "commitments/resolve", json!({"memory_id": id, "revision": cur["memory"]["revision"], "resolution": res, "note": a.flag("note")}))
        }
        "checkpoints" => {
            let limit: i64 = a.flag("limit").map_or(10, |l| l.parse().unwrap_or_else(|_| die("--limit must be a number")));
            if let Some(s) = a.flag("session") {
                call(&mut c, "checkpoints/list", json!({"session_id": s, "limit": limit}))
            } else {
                let pid = project_id(&mut c, &a);
                call(&mut c, "checkpoints/list", json!({"project_id": pid, "limit": limit}))
            }
        }
        "recall" => {
            let s = a.flag("session").unwrap_or_else(|| die("recall --session S --event E"));
            let e = a.flag("event").unwrap_or("session.start");
            let r = call(&mut c, "context/recall", json!({"session_id": s, "event": e}));
            if !a.json {
                println!("{}", render_packet(&r["packet"], None));
                return;
            }
            r
        }
        "handoff-ref" => call(&mut c, "handoffs/create", json!({"session_id": a.flag("session").unwrap_or_else(|| die("handoff-ref --session S"))})),
        "sync" => {
            let pid = project_id(&mut c, &a);
            match a.pos.get(1).map(String::as_str) {
                Some("status") => call(&mut c, "sync/status", json!({"project_id": pid})),
                Some("flush") => call(&mut c, "sync/flush", json!({"project_id": pid})),
                Some("pull") => call(&mut c, "sync/pull", json!({"project_id": pid})),
                _ => die("sync status|flush|pull"),
            }
        }
        "call" => {
            let m = a.pos.get(1).cloned().unwrap_or_else(|| die("call <method> [json]"));
            let p = a.pos.get(2).map(|s| serde_json::from_str(s).unwrap_or_else(|e| die(&format!("params: {e}")))).unwrap_or(json!({}));
            call(&mut c, &m, p)
        }
        o => die(&format!("unknown command {o}\n{USAGE}")),
    };
    if a.json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return;
    }
    // Compact human output for the common cases.
    if let Some(m) = out.get("memory") {
        print_mem(m);
        if let Some(r) = out.get("revisions").and_then(Value::as_array) {
            for r in r {
                println!("    r{} {} by {} at {}{}", r["revision"], r["state"].as_str().unwrap_or(""), r["actor"].as_str().unwrap_or(""),
                    r["created_at"].as_str().unwrap_or(""), r["reason"].as_str().map(|x| format!(" ({x})")).unwrap_or_default());
            }
            let n = out["presentations"].as_array().map(Vec::len).unwrap_or(0);
            println!("    presented {n} time(s); resolution: {}", out["resolution"]);
        }
    } else if let Some(ms) = out.get("memories").and_then(Value::as_array) {
        if ms.is_empty() { println!("(no memories)"); }
        ms.iter().for_each(print_mem);
    } else {
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    }
}

/// Read one line from the terminal without echoing it (falls back to plain stdin when piped).
fn read_secret(prompt: &str) -> String {
    let hidden = Hidden::start();
    if hidden.is_some() {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
    }
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    if hidden.is_some() {
        drop(hidden);
        eprintln!();
    }
    // Windows PowerShell puts a byte order mark in front of what it pipes.
    line.trim_start_matches('\u{feff}').trim().to_string()
}

/// `rcp pier login|status|logout`: the only way a Pier key reaches RCP. Runs as the user,
/// writes $RCP_HOME/pier.json (0600) directly, and never prints the key.
fn pier(a: &Args) {
    let home = default_home();
    match a.pos.get(1).map(String::as_str) {
        Some("login") => {
            let url = a.flag("url").unwrap_or(DEFAULT_PIER_URL).trim_end_matches('/').to_string();
            if !safe_url(&url) {
                die("the Pier URL must be https (or http://localhost for a local server)");
            }
            eprintln!("Create a key at {url}/app/keys with the two Shared context scopes (lock it to one project if you like).");
            let key = read_secret("Paste the key: ");
            if !key.starts_with("pier_") {
                die("that doesn't look like a Pier API key (they start with pier_)");
            }
            let cfg = PierConfig { url, key, projects: PierConfig::links(&home) };
            let who = PierHttp::new(cfg.clone()).whoami().unwrap_or_else(|e| die(&e));
            let scopes: Vec<&str> = who["scopes"].as_array().map(|v| v.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            if !scopes.contains(&"context:write") {
                die("this key can't write shared context. Give it the context:read and context:write scopes.");
            }
            cfg.save(&home).unwrap_or_else(|e| die(&e.to_string()));
            println!(
                "Signed in to {} as key \"{}\"{}. Nothing is sent until you turn sync on for a project: rcp project sync on",
                cfg.url,
                who["name"].as_str().unwrap_or("?"),
                who["project"].as_str().map(|p| format!(", locked to {p}")).unwrap_or_default()
            );
        }
        Some("status") => match PierConfig::load(&home).unwrap_or_else(|e| die(&e.to_string())) {
            None => println!("Not signed in to Pier. RCP works fully without it; run `rcp pier login` to sync."),
            Some(c) => {
                println!("Pier: {} (key {}…)", c.url, c.key.chars().take(14).collect::<String>());
                for (pid, name) in &c.projects {
                    println!("  {pid} -> {name}");
                }
            }
        },
        Some("logout") => {
            let gone = PierConfig::remove(&home).unwrap_or_else(|e| die(&e.to_string()));
            println!("{}", if gone { "Signed out. Queued checkpoints stay saved locally." } else { "Not signed in." });
        }
        _ => die("pier login|link|status|logout"),
    }
}

fn setup(a: &Args) {
    use rcp_core::setup;
    let words: Vec<&str> = a.pos.iter().skip(1).map(String::as_str).collect();
    let remove = words.contains(&"remove");
    let named: Vec<&str> = words.iter().copied().filter(|w| *w != "remove").collect();
    if let Some(w) = named.iter().find(|w| !["claude", "codex", "cursor", "antigravity", "opencode", "service"].contains(w)) {
        die(&format!("unknown setup part {w}: use claude, codex, cursor, antigravity, opencode or service"));
    }
    let want = |p: &str| if named.is_empty() { remove || p == "service" || setup::installed(p) } else { named.contains(&p) };
    let mut ok = true;
    let mut report = |r: Result<String, String>| match r {
        Ok(m) => println!("  {m}"),
        Err(e) => {
            ok = false;
            eprintln!("  rcp: {e}")
        }
    };
    // Naming the service moves the links too, or `rcp` would still be the one from before.
    if named.is_empty() || (!remove && named.contains(&"service")) {
        report(setup::link_bins(remove));
    }
    if want("service") {
        report(setup::service(&default_home(), remove));
    }
    if want("claude") {
        report(setup::claude(remove));
    }
    if want("codex") {
        report(setup::codex(remove));
    }
    if want("cursor") {
        report(setup::cursor(remove));
    }
    if want("antigravity") {
        report(setup::antigravity(remove));
    }
    if want("opencode") {
        report(setup::opencode(remove));
    }
    if !remove && ok {
        println!(
            "\nNext, in each repo you want remembered:\n  rcp project bind .\n\nTo share memory with Pier (optional; you type the key, never an agent):\n  rcp pier login\n  rcp pier link <git remote or Pier project> --path .\n  rcp project sync on --path .\n\nRestart your agent apps to load the hooks."
        );
    }
    if !ok {
        std::process::exit(1);
    }
}
