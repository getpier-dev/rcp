//! Lifecycle adapters for agent apps. `hook` holds the shared behaviour, written for the
//! Claude-Code-style contract (JSON on stdin; `hookSpecificOutput.additionalContext` to
//! inject; `decision: block` on Stop/SubagentStop), which Codex shares. Verified against
//! Claude Code 2.1.337 and Codex CLI 0.167.0. `cursor`, `antigravity` and `opencode`
//! translate their app's hooks into it. Each app is a `Profile`; the `rcp-<app>` binaries only select one.
//!
//! The adapter always connects with the bridge role and never reads the user token.

pub mod antigravity;
pub mod bridge;
pub mod cursor;
pub mod hook;
mod journal;
pub mod opencode;
mod recover;
mod remind;
mod state;
pub mod usage;

use crate::client::{default_home, socket_path, standard_home, Client, ClientError};
use crate::sys;
use std::sync::OnceLock;
use std::time::Duration;

/// The hook format an app speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Claude,
    Cursor,
    Antigravity,
    OpenCode,
}

pub struct Profile {
    /// `client` value sent in sessions/register (part of a session's stable identity).
    pub client: &'static str,
    /// Prefix for lifecycle evidence kinds, e.g. `claude.SessionStart`.
    pub event_prefix: &'static str,
    /// Command name the model runs to write back.
    pub bin: &'static str,
    /// Prefix of tuning environment variables, e.g. `RCP_CLAUDE_NUDGE_TURNS`.
    pub env_prefix: &'static str,
    pub label: &'static str,
    pub dialect: Dialect,
    /// How the model can still save when the app's command sandbox blocks RCP's socket.
    pub sandbox_help: &'static str,
    /// The sandbox is on by default and blocks the socket: tell the model with every packet.
    pub sandboxed: bool,
}

pub const CLAUDE: Profile = Profile {
    client: "claude-code",
    event_prefix: "claude",
    bin: "rcp-claude",
    env_prefix: "RCP_CLAUDE",
    label: "Claude Code",
    dialect: Dialect::Claude,
    sandbox_help: "allow this one socket in the sandbox settings",
    sandboxed: false,
};

pub const CODEX: Profile = Profile {
    client: "codex",
    event_prefix: "codex",
    bin: "rcp-codex",
    env_prefix: "RCP_CODEX",
    label: "Codex",
    dialect: Dialect::Claude,
    // The permission profile names a Unix socket, which Codex only supports on macOS and Linux.
    sandbox_help: if cfg!(windows) {
        "run the same command again outside the sandbox and let the user approve it"
    } else {
        "`rcp-codex settings` prints a permission profile that allows it while keeping the internet blocked"
    },
    sandboxed: cfg!(windows),
};

pub const CURSOR: Profile = Profile {
    client: "cursor",
    event_prefix: "cursor",
    bin: "rcp-cursor",
    env_prefix: "RCP_CURSOR",
    label: "Cursor",
    dialect: Dialect::Cursor,
    sandbox_help: "run the same command again outside the sandbox and let the user approve it; they can add the command, with its full path, to Cursor's allowlist to stop being asked",
    sandboxed: true,
};

pub const ANTIGRAVITY: Profile = Profile {
    client: "antigravity",
    event_prefix: "antigravity",
    bin: "rcp-antigravity",
    env_prefix: "RCP_ANTIGRAVITY",
    label: "Antigravity",
    dialect: Dialect::Antigravity,
    sandbox_help: if cfg!(windows) {
        "run it with `BypassSandbox: true` and let the user approve it"
    } else {
        "run it with `BypassSandbox: true` and let the user approve it; to stop being asked, they can allow the program, with its full path, under Settings > Permissions"
    },
    sandboxed: true,
};

pub const OPENCODE: Profile = Profile {
    client: "opencode",
    event_prefix: "opencode",
    bin: "rcp-opencode",
    env_prefix: "RCP_OPENCODE",
    label: "OpenCode",
    dialect: Dialect::OpenCode,
    // It runs commands without a sandbox.
    sandbox_help: "run the same command again and let the user approve it",
    sandboxed: false,
};

static PROFILE: OnceLock<&'static Profile> = OnceLock::new();

pub fn profile() -> &'static Profile {
    PROFILE.get().copied().unwrap_or(&CLAUDE)
}

impl Profile {
    pub fn kind(&self, hook_event: &str) -> String {
        format!("{}.{hook_event}", self.event_prefix)
    }

    pub fn env(&self, key: &str) -> Option<String> {
        std::env::var(format!("{}_{key}", self.env_prefix)).ok()
    }

    /// How the model should invoke the bridge: the bare name if it is on PATH, else the full path.
    /// It names a data folder that isn't the standard one, or the command would ask another rcpd.
    /// Claude Code gets the folder from its settings, and its permission rules start at the name.
    pub fn bridge_cmd(&self) -> String {
        if let Ok(c) = std::env::var("RCP_BRIDGE_CMD") {
            return c;
        }
        let exe = std::env::current_exe().ok();
        let on_path = std::env::var_os("PATH").is_some_and(|p| {
            std::env::split_paths(&p).any(|d| exe.as_ref().is_some_and(|e| d.join(sys::exe(self.bin)) == *e))
        });
        let cmd = match exe {
            Some(e) if !on_path => program(&e, Shell::Any),
            _ => self.bin.into(),
        };
        let home = default_home();
        if self.client == CLAUDE.client || home == standard_home() { cmd } else { format!("{cmd} --home {}", program(&home, Shell::Any)) }
    }
}

/// A packet as text for the model, with how to write back from this app.
pub fn packet_text(packet: &serde_json::Value) -> String {
    let p = profile();
    let text = crate::render::render_packet(packet, Some(&p.bridge_cmd()));
    match text.strip_suffix("</rcp-memory>") {
        // Its sandbox can't even start RCP's programs, and its own rules say to try there first.
        Some(body) if p.dialect == Dialect::Antigravity => {
            format!("{body}These commands can't run inside Antigravity's command sandbox. Don't try there first: for each one, {}.\n</rcp-memory>", p.sandbox_help)
        }
        Some(body) if p.sandboxed => {
            format!("{body}{}'s command sandbox can block these commands. If one fails there, nothing was saved: {}.\n</rcp-memory>", p.label, p.sandbox_help)
        }
        _ => text,
    }
}

pub fn connect() -> Result<Client, ClientError> {
    let home = default_home();
    let p = profile();
    let timeout = p
        .env("TIMEOUT_MS")
        .or_else(|| std::env::var("RCP_ADAPTER_TIMEOUT_MS").ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000u64);
    Client::open(&socket_path(&home), p.bin, None, Duration::from_millis(timeout))
}

/// The folder a session works in, for apps that can have several open. It is the first one,
/// unless only another is bound. When others belong to different projects, nothing is guessed.
fn project_dir(c: &mut Client, dirs: &[String]) -> Option<String> {
    let first = dirs.first()?;
    if dirs.len() == 1 {
        return Some(first.clone());
    }
    let mut found: Vec<(String, &String)> = vec![];
    for d in dirs {
        let r = c.call("projects/resolve", serde_json::json!({"path": d})).ok();
        if let Some(id) = r.as_ref().and_then(|r| r["project"]["id"].as_str()) {
            if d == first {
                return Some(d.clone());
            }
            if !found.iter().any(|(f, _)| f == id) {
                found.push((id.into(), d));
            }
        }
    }
    Some(if found.len() == 1 { found[0].1 } else { first }.clone())
}

/// Which shell a command line is for. Only Windows makes a difference between them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    /// Git Bash or PowerShell: forward slashes, since Bash drops backslashes.
    Any,
    /// PowerShell or cmd: backslashes, since cmd takes a slash for an option.
    Native,
}

fn program(p: &std::path::Path, shell: Shell) -> String {
    #[cfg(windows)]
    {
        let p = sys::unquoted(p);
        let s = p.to_string_lossy();
        let s = if shell == Shell::Any { s.replace('\\', "/") } else { s.to_string() };
        if sys::is_unquoted(&p) { s } else { format!("\"{s}\"") }
    }
    #[cfg(not(windows))]
    {
        let _ = shell;
        quoted(&p.to_string_lossy())
    }
}

/// A word for a Unix shell, in quotes only if it needs them.
#[cfg(not(windows))]
fn quoted(s: &str) -> String {
    if s.chars().all(|c| c.is_alphanumeric() || "/._-+@%:,".contains(c)) { s.into() } else { single_quoted(s) }
}

fn single_quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The command line an app runs for `sub` (`hook`, `statusline`). It names the data folder, as
/// apps don't pass RCP_HOME on. Windows shells share no way to set a variable for one command,
/// so there it is an option, left out when it is the standard folder.
pub fn command_line(sub: &str, shell: Shell) -> String {
    let (exe, home) = exe_and_home();
    if cfg!(windows) {
        let cmd = format!("{} {sub}", program(exe.as_ref(), shell));
        return if default_home() == standard_home() { cmd } else { format!("{cmd} --home {}", program(home.as_ref(), shell)) };
    }
    format!("RCP_HOME={} {} {sub}", single_quoted(&home), single_quoted(&exe))
}

/// Permission rules that let the model run the bridge commands without asking.
pub fn allow_rules() -> Vec<String> {
    let exe = exe_and_home().0;
    let mut out = vec![];
    for sub in ["checkpoint", "recall", "propose", "complete"] {
        if cfg!(windows) {
            // Setup puts the folder on PATH, so the packet can name the program either way.
            for tool in ["Bash", "PowerShell"] {
                out.push(format!("{tool}({} {sub}:*)", program(exe.as_ref(), Shell::Any)));
                out.push(format!("{tool}({} {sub}:*)", profile().bin));
            }
        } else {
            out.push(format!("Bash({} {sub}:*)", program(exe.as_ref(), Shell::Any)));
        }
    }
    out
}

/// Entry point for an adapter binary. Returns false if `cmd` is not an adapter command.
pub fn dispatch(p: &'static Profile, args: &[String]) -> bool {
    let _ = PROFILE.set(p);
    let args = match args {
        [flag, home, rest @ ..] if flag == "--home" => {
            std::env::set_var("RCP_HOME", home);
            rest
        }
        _ => args,
    };
    let cmd = args.first().map(String::as_str).unwrap_or("");
    if let (true, Some("--home"), Some(h)) = (matches!(cmd, "hook" | "statusline"), args.get(1).map(String::as_str), args.get(2)) {
        std::env::set_var("RCP_HOME", h);
    }
    match cmd {
        "hook" => hook::run(),
        "checkpoint" | "recall" | "propose" | "complete" => bridge::run(cmd, &args[1..]),
        _ => return false,
    }
    true
}

/// Hook config in the shared JSON shape (`{"hooks": {Event: [{hooks: [{type, command, timeout}]}]}}`).
/// `extra` adds CLI-specific events (Claude Code: StopFailure, Notification).
pub fn hooks_json(command: &str, extra: &[&str]) -> serde_json::Value {
    let one = || serde_json::json!([{"hooks": [{"type": "command", "command": command, "timeout": 10}]}]);
    let mut h = serde_json::Map::new();
    for ev in ["SessionStart", "UserPromptSubmit", "SubagentStart", "SubagentStop", "PreCompact", "PostCompact", "Stop", "SessionEnd"]
        .iter()
        .chain(extra)
    {
        h.insert((*ev).into(), one());
    }
    serde_json::json!({"hooks": h})
}

/// Add the hook for the reminder in a long turn to what `hooks_json` returned, for these tools.
/// Reading and searching don't need it.
pub fn add_tool_hook(settings: &mut serde_json::Value, tools: &str) {
    let mut group = settings["hooks"]["Stop"].clone();
    group[0]["matcher"] = tools.into();
    settings["hooks"]["PostToolUse"] = group;
}

pub fn exe_and_home() -> (String, String) {
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| profile().bin.into());
    (exe, default_home().to_string_lossy().to_string())
}

/// Run a command line the way Claude Code would: on Windows in Git Bash if that is what called
/// us, else in PowerShell.
fn shell_command(line: &str) -> std::process::Command {
    let powershell = cfg!(windows) && std::env::var_os("MSYSTEM").is_none();
    let mut c = std::process::Command::new(if powershell { "powershell" } else { "sh" });
    c.args(if powershell { &["-NoProfile", "-Command"][..] } else { &["-c"] }).arg(line);
    c
}

/// `rcp-claude statusline`: cache the status line's `rate_limits` for the hooks (Claude Code
/// gives hooks no usage figures), then print the user's own status line if
/// `RCP_STATUSLINE_CMD` is set, else a short usage line. No socket call: it must stay fast.
pub fn statusline() {
    use std::io::{Read, Write};
    let mut raw = String::new();
    let _ = std::io::stdin().read_to_string(&mut raw);
    let input: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
    let u = input.get("rate_limits").filter(|v| v.is_object()).map(usage::from_claude_rate_limits);
    if let (Some(u), Some(sid)) = (&u, input["session_id"].as_str()) {
        usage::cache_write(profile().client, sid, u, crate::time::Clock::System.now_ms());
    }
    if let Ok(cmd) = std::env::var("RCP_STATUSLINE_CMD") {
        if let Ok(mut child) = shell_command(&cmd).stdin(std::process::Stdio::piped()).spawn() {
            if let Some(mut si) = child.stdin.take() {
                let _ = si.write_all(raw.as_bytes());
            }
            let _ = child.wait();
            return;
        }
    }
    match u.filter(|u| !u.windows.is_empty()) {
        Some(u) => println!("RCP · {}", u.windows.iter().map(|w| format!("{} {:.0}%", w.name, w.used_percent)).collect::<Vec<_>>().join(" · ")),
        None => println!("RCP"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn odd_folders_survive_the_shell() {
        for p in ["/opt/rcp/bin", "/My Programs/rcp", "/Users/o'brien/$x"] {
            for word in [quoted(p), single_quoted(p)] {
                let o = std::process::Command::new("sh").arg("-c").arg(format!("printf %s {word}")).output().unwrap();
                assert_eq!(String::from_utf8_lossy(&o.stdout), p);
            }
        }
        assert_eq!(quoted("/opt/rcp/bin"), "/opt/rcp/bin");
    }
}
