//! rcp-probe: a minimal RCP client written only against SPEC.md.
//!
//! It deliberately does not depend on the `rcp` crate, the Claude adapter, or any
//! Claude transcript. Its only dependency is a JSON library. It proves another
//! client can read the same standing instructions and checkpoints over the wire.
//!
//!   rcp-probe recall [--cwd DIR] [--event EVENT] [--id EXTERNAL_ID] [--json]
//!   rcp-probe call METHOD [JSON]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::net::UnixStream as Stream;

/// SPEC §2: Windows has Unix sockets too, but std doesn't offer them.
#[cfg(windows)]
struct Stream(std::sync::Arc<socket2::Socket>);

#[cfg(windows)]
impl Stream {
    fn connect(p: &PathBuf) -> std::io::Result<Stream> {
        let s = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        s.connect(&socket2::SockAddr::unix(p)?)?;
        Ok(Stream(std::sync::Arc::new(s)))
    }
    fn set_read_timeout(&self, t: Option<Duration>) -> std::io::Result<()> {
        self.0.set_read_timeout(t)
    }
    fn try_clone(&self) -> std::io::Result<Stream> {
        Ok(Stream(self.0.clone()))
    }
}

#[cfg(windows)]
impl std::io::Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        (&*self.0).read(buf)
    }
}

#[cfg(windows)]
impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        (&*self.0).write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Conn {
    r: BufReader<Stream>,
    w: Stream,
    id: u64,
}

impl Conn {
    fn open() -> Result<Conn, String> {
        // SPEC §2: socket is $RCP_SOCKET, else $RCP_HOME/rcp.sock, else ~/.rcp/rcp.sock.
        let sock = std::env::var_os("RCP_SOCKET").map(PathBuf::from).unwrap_or_else(|| {
            std::env::var_os("RCP_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default()).join(".rcp"))
                .join("rcp.sock")
        });
        let s = Stream::connect(&sock).map_err(|e| format!("connect {}: {e}", sock.display()))?;
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let w = s.try_clone().map_err(|e| e.to_string())?;
        Ok(Conn { r: BufReader::new(s), w, id: 0 })
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        self.id += 1;
        let req = json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params});
        writeln!(self.w, "{req}").map_err(|e| json!(e.to_string()))?;
        let mut line = String::new();
        self.r.read_line(&mut line).map_err(|e| json!(e.to_string()))?;
        let v: Value = serde_json::from_str(&line).map_err(|e| json!(e.to_string()))?;
        match v.get("error") {
            Some(e) => Err(e.clone()),
            None => Ok(v["result"].clone()),
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let mut c = Conn::open().unwrap_or_else(|e| fail(&e));
    // Bridge role is the default; we only announce ourselves and our version.
    c.call("rcp/hello", json!({"version": "0.1", "client": {"name": "rcp-probe", "version": "0.1.0"}}))
        .unwrap_or_else(|e| fail(&e.to_string()));
    match args.first().map(String::as_str) {
        Some("call") => {
            let m = args.get(1).unwrap_or_else(|| fail("call METHOD [JSON]"));
            let p = args.get(2).map(|s| serde_json::from_str(s).unwrap_or_else(|e| fail(&e.to_string()))).unwrap_or(json!({}));
            match c.call(m, p) {
                Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap()),
                Err(e) => fail(&e.to_string()),
            }
        }
        Some("recall") => {
            let d = c.call("rcp/discover", json!({})).unwrap_or_else(|e| fail(&e.to_string()));
            if d["version"] != "0.1" {
                fail(&format!("unsupported runtime version {}", d["version"]));
            }
            let cwd = flag("--cwd").unwrap_or_else(|| std::env::current_dir().unwrap().to_string_lossy().to_string());
            let ext = flag("--id").unwrap_or_else(|| format!("probe-{}", std::process::id()));
            let reg = c
                .call("sessions/register", json!({"client": "rcp-probe", "external_id": ext, "cwd": cwd}))
                .unwrap_or_else(|e| fail(&e.to_string()));
            let sid = reg["session"]["id"].as_str().unwrap_or_default().to_string();
            let event = flag("--event").unwrap_or_else(|| "session.start".into());
            let r = c
                .call("context/recall", json!({"session_id": sid, "event": event}))
                .unwrap_or_else(|e| fail(&e.to_string()));
            let p = &r["packet"];
            if args.iter().any(|a| a == "--json") {
                println!("{}", serde_json::to_string_pretty(p).unwrap());
                return;
            }
            println!("session {sid} bound={} complete={}", p["bound"], p["complete"]);
            for i in p["instructions"].as_array().into_iter().flatten() {
                println!("instruction {} r{}: {}", i["id"].as_str().unwrap_or(""), i["revision"], i["text"].as_str().unwrap_or(""));
            }
            for i in p["commitments"].as_array().into_iter().flatten() {
                println!("commitment {} r{}: {}", i["id"].as_str().unwrap_or(""), i["revision"], i["text"].as_str().unwrap_or(""));
            }
            let ck = &p["checkpoint"];
            if ck.is_object() {
                println!("checkpoint {} (session {}, r{}): goal={}", ck["id"].as_str().unwrap_or(""), ck["session_id"].as_str().unwrap_or(""), ck["revision"], ck["goal"]);
                for k in ["decisions", "tried", "verified", "unverified", "next"] {
                    if let Some(a) = ck[k].as_array() {
                        for e in a {
                            println!("  {k}: {}", e);
                        }
                    }
                }
            } else {
                println!("checkpoint: none");
            }
            for g in p["gaps"].as_array().into_iter().flatten() {
                println!("gap {}: {}", g["kind"].as_str().unwrap_or(""), g["detail"]);
            }
        }
        _ => fail("usage: rcp-probe recall [--cwd DIR] [--event E] [--id ID] [--json] | rcp-probe call METHOD [JSON]"),
    }
}

fn fail(m: &str) -> ! {
    eprintln!("rcp-probe: {m}");
    std::process::exit(1)
}
