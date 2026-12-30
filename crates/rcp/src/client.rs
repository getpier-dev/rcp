//! Blocking JSON-RPC client over the runtime's local socket.

use crate::error::RpcError;
use crate::sys::{self, Stream};
use serde_json::{json, Value};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `$RCP_HOME`, else `~/.rcp`.
pub fn default_home() -> PathBuf {
    if let Some(h) = std::env::var_os("RCP_HOME") {
        return PathBuf::from(h);
    }
    standard_home()
}

/// Where RCP keeps its data when `$RCP_HOME` says nothing.
pub fn standard_home() -> PathBuf {
    sys::user_home().unwrap_or_else(|| PathBuf::from(".")).join(".rcp")
}

/// `$RCP_SOCKET`, else `<home>/rcp.sock`.
pub fn socket_path(home: &Path) -> PathBuf {
    std::env::var_os("RCP_SOCKET").map(PathBuf::from).unwrap_or_else(|| home.join("rcp.sock"))
}

#[derive(Debug)]
pub enum ClientError {
    Io(std::io::Error),
    Rpc(RpcError),
    Protocol(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Io(e) => write!(f, "rcp runtime unreachable: {e}"),
            ClientError::Rpc(e) => write!(f, "{e}"),
            ClientError::Protocol(m) => write!(f, "protocol error: {m}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<std::io::Error> for ClientError {
    fn from(e: std::io::Error) -> Self {
        ClientError::Io(e)
    }
}

impl ClientError {
    pub fn rpc(&self) -> Option<&RpcError> {
        match self {
            ClientError::Rpc(e) => Some(e),
            _ => None,
        }
    }
}

pub struct Client {
    reader: BufReader<Stream>,
    writer: Stream,
    next_id: u64,
    /// The reply being read. After a timeout it keeps what had arrived, so the rest still lines up.
    line: Vec<u8>,
}

impl Client {
    pub fn connect(socket: &Path, timeout: Duration) -> Result<Self, ClientError> {
        let s = Stream::connect(socket)?;
        s.set_read_timeout(Some(timeout))?;
        s.set_write_timeout(Some(timeout))?;
        let writer = s.try_clone()?;
        Ok(Client { reader: BufReader::new(s), writer, next_id: 1, line: vec![] })
    }

    /// Connect and announce this client (`rcp/hello`). `user_token` selects the user role.
    pub fn open(socket: &Path, name: &str, user_token: Option<&str>, timeout: Duration) -> Result<Self, ClientError> {
        let mut c = Self::connect(socket, timeout)?;
        let mut p = json!({"version": crate::PROTOCOL_VERSION, "client": {"name": name, "version": env!("CARGO_PKG_VERSION")}});
        if let Some(t) = user_token {
            p["role"] = json!("user");
            p["user_token"] = json!(t);
        }
        c.call("rcp/hello", p)?;
        Ok(c)
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        let mut req = serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .map_err(|e| ClientError::Protocol(e.to_string()))?;
        req.push(b'\n');
        self.writer.write_all(&req)?;
        let v = loop {
            let n = self.reader.read_until(b'\n', &mut self.line)?;
            if n == 0 {
                return Err(ClientError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "runtime closed the connection before replying",
                )));
            }
            let line = std::mem::take(&mut self.line);
            let v: Value = serde_json::from_slice(&line).map_err(|e| ClientError::Protocol(e.to_string()))?;
            match v.get("id").and_then(Value::as_u64) {
                Some(got) if got == id => break v,
                // The late reply to an earlier call that timed out.
                Some(got) if got < id => continue,
                _ => return Err(ClientError::Protocol("response id mismatch".into())),
            }
        };
        if v["jsonrpc"] != "2.0" || v.get("method").is_some()
            || v.get("result").is_some() == v.get("error").is_some()
        {
            return Err(ClientError::Protocol("invalid response envelope".into()));
        }
        if let Some(e) = v.get("error") {
            if !e["code"].is_i64() || !e["message"].is_string() {
                return Err(ClientError::Protocol("invalid response error".into()));
            }
            return Err(ClientError::Rpc(RpcError::from_json(e)));
        }
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_reply_is_not_taken_for_the_next_one() {
        let (a, b) = Stream::pair().unwrap();
        a.set_read_timeout(Some(Duration::from_millis(80))).unwrap();
        let mut c = Client { reader: BufReader::new(a.try_clone().unwrap()), writer: a, next_id: 1, line: vec![] };
        let server = std::thread::spawn(move || {
            let mut w = b.try_clone().unwrap();
            let mut r = BufReader::new(b);
            let mut l = String::new();
            r.read_line(&mut l).unwrap();
            // Half of the first reply, then nothing until the client has given up on it.
            w.write_all(br#"{"jsonrpc":"2.0","id":1,"result":"ol"#).unwrap();
            r.read_line(&mut l).unwrap();
            w.write_all(b"d\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":\"new\"}\n").unwrap();
        });
        assert!(matches!(c.call("slow", json!({})), Err(ClientError::Io(_))));
        assert_eq!(c.call("next", json!({})).unwrap(), "new");
        server.join().unwrap();
    }

    #[test]
    fn malformed_acknowledgements_do_not_confirm_writes() {
        for frame in [
            json!({"jsonrpc":"2.0","id":1}),
            json!({"jsonrpc":"1.0","id":1,"result":{}}),
            json!({"jsonrpc":"2.0","id":1,"method":"ping","result":{}}),
            json!({"jsonrpc":"2.0","id":1,"result":{},"error":{"code":1,"message":"bad"}}),
            json!({"jsonrpc":"2.0","id":1,"error":"oops"}),
        ] {
            let (a, mut b) = Stream::pair().unwrap();
            let mut c = Client { reader: BufReader::new(a.try_clone().unwrap()), writer: a, next_id: 1, line: vec![] };
            writeln!(b, "{frame}").unwrap();
            assert!(matches!(c.call("write", json!({})), Err(ClientError::Protocol(_))), "{frame}");
        }
    }
}
