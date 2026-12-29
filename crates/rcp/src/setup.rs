//! `rcp setup`: wire RCP into Claude Code, Codex, Cursor, Antigravity and OpenCode and keep `rcpd` running, in one step.
//!
//! It only adds RCP's own entries and leaves everything else in the files as it was. Each file it
//! changes is copied to `<file>.rcp-backup` first, and `rcp setup remove` takes RCP's entries
//! out again. Codex hooks still have to be trusted in Codex (`/hooks`); setup never trusts them.

use crate::sys;
use serde_json::{json, Map, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{link_bins, service};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{link_bins, service};

fn home() -> PathBuf {
    sys::user_home().unwrap_or_else(|| PathBuf::from("/"))
}

pub fn claude_settings_path() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".claude")).join("settings.json")
}

pub fn codex_hooks_path() -> PathBuf {
    std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".codex")).join("hooks.json")
}

pub fn cursor_hooks_path() -> PathBuf {
    home().join(".cursor").join("hooks.json")
}

/// Shared by Antigravity's app, CLI and IDE.
pub fn antigravity_hooks_path() -> PathBuf {
    home().join(".gemini").join("config").join("hooks.json")
}

/// Where both OpenCode 1 and 2 load a user's own plugins from.
pub fn opencode_plugin_path() -> PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".config"));
    config.join("opencode").join("plugins").join("rcp.js")
}

/// Is this app on the machine? Cursor and Antigravity are often installed without a command.
pub fn installed(part: &str) -> bool {
    let any = |dirs: &[&str]| dirs.iter().any(|d| home().join(d).is_dir());
    let app = |name: &str| cfg!(target_os = "macos") && Path::new("/Applications").join(name).is_dir();
    match part {
        "cursor" => has("cursor") || any(&[".cursor"]) || app("Cursor.app") || app("Grok Build.app"),
        "antigravity" => has("agy") || any(&[".gemini/antigravity", ".gemini/antigravity-cli", ".gemini/antigravity-ide"]) || app("Antigravity.app"),
        "opencode" => has("opencode") || any(&[".opencode"]) || app("OpenCode.app") || opencode_plugin_path().ancestors().nth(2).is_some_and(Path::is_dir),
        // Their Windows installers don't always put them on PATH.
        p => has(p) || (cfg!(windows) && any(&[&format!(".{p}")])),
    }
}

/// The binaries live together; setup points hooks at the ones next to this `rcp`, not at the
/// links to them in ~/.local/bin, where a newly added one would be missing.
pub fn bin_dir() -> PathBuf {
    std::env::current_exe().ok().map(|p| sys::canonicalize(&p).unwrap_or(p)).and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_else(|| PathBuf::from("."))
}

fn ours(v: &Value, marker: &str) -> bool {
    v.to_string().contains(marker)
}

/// Drop RCP's own hooks from a list of groups. A hook of the user's that shares a group with
/// one of ours stays, along with the group's matcher.
fn drop_ours(groups: &mut Vec<Value>, marker: &str) -> usize {
    let mut n = 0;
    groups.retain_mut(|g| {
        if !ours(g, marker) {
            return true;
        }
        n += 1;
        let Some(hooks) = g.get_mut("hooks").and_then(Value::as_array_mut) else { return false };
        hooks.retain(|h| !ours(h, marker));
        !hooks.is_empty()
    });
    n
}

/// The options someone put in front of one of RCP's hook commands, like `RCP_CLAUDE_NUDGE_TURNS=1`.
fn options(command: &str) -> Vec<&str> {
    command
        .split(' ')
        .map_while(|w| w.split_once('=').filter(|(k, _)| k.starts_with("RCP_")).map(|(k, _)| (k, w)))
        .filter(|(k, w)| *k != "RCP_HOME" && !w.contains(['\'', '"', '\\']))
        .map(|(_, w)| w)
        .collect()
}

fn commands<'a>(v: &'a mut Value, marker: &str, out: &mut Vec<&'a mut String>) {
    match v {
        Value::Array(a) => a.iter_mut().for_each(|x| commands(x, marker, out)),
        Value::Object(o) => {
            for (k, x) in o {
                if k == "command" && x.as_str().is_some_and(|s| s.contains(marker)) {
                    if let Value::String(s) = x {
                        out.push(s);
                    }
                } else {
                    commands(x, marker, out);
                }
            }
        }
        _ => {}
    }
}

/// Setup writes RCP's commands afresh; carry over the options people added to the old ones,
/// event by event.
fn keep_options(old: &Value, add: &mut Value, marker: &str) {
    for (ev, groups) in add.as_object_mut().into_iter().flatten() {
        let Some(mut before) = old.get(ev).cloned() else { continue };
        let mut was = vec![];
        commands(&mut before, marker, &mut was);
        let mut now = vec![];
        commands(groups, marker, &mut now);
        for cmd in now {
            let mut keep: Vec<&str> = vec![];
            for o in was.iter().flat_map(|c| options(c)) {
                let name = &o[..=o.find('=').unwrap()];
                if !cmd.contains(name) && !keep.iter().any(|k| k.starts_with(name)) {
                    keep.push(o);
                }
            }
            if !keep.is_empty() {
                *cmd = format!("{} {cmd}", keep.join(" "));
            }
        }
    }
}

/// Add RCP's hook groups, replacing any older RCP entries, keeping everyone else's.
pub fn merge_hooks(target: &mut Value, add: &Value, marker: &str) {
    if !target.is_object() {
        *target = json!({});
    }
    let hooks = target.as_object_mut().unwrap().entry("hooks").or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    let mut add = add.clone();
    keep_options(hooks, &mut add, marker);
    let hooks = hooks.as_object_mut().unwrap();
    for (ev, groups) in add.as_object().into_iter().flatten() {
        let list = hooks.entry(ev.clone()).or_insert_with(|| json!([]));
        let mut kept: Vec<Value> = list.as_array().cloned().unwrap_or_default();
        drop_ours(&mut kept, marker);
        kept.extend(groups.as_array().cloned().unwrap_or_default());
        *list = Value::Array(kept);
    }
}

/// Take RCP's entries out; drop events left empty.
pub fn strip_hooks(target: &mut Value, marker: &str) -> usize {
    let mut n = 0;
    if let Some(hooks) = target.get_mut("hooks").and_then(Value::as_object_mut) {
        for list in hooks.values_mut() {
            if let Some(arr) = list.as_array_mut() {
                n += drop_ours(arr, marker);
            }
        }
        hooks.retain(|_, l| l.as_array().is_none_or(|a| !a.is_empty()));
    }
    n
}

/// Merge the snippet `rcp-claude settings` prints into Claude Code's user settings.
pub fn merge_claude(target: &mut Value, snippet: &Value) {
    merge_hooks(target, &snippet["hooks"], "rcp-claude");
    let o = target.as_object_mut().unwrap();
    let env = o.entry("env").or_insert_with(|| json!({}));
    if let (Some(env), Some(add)) = (env.as_object_mut(), snippet["env"].as_object()) {
        for (k, v) in add {
            env.insert(k.clone(), v.clone());
        }
    }
    let perms = o.entry("permissions").or_insert_with(|| json!({}));
    if let Some(perms) = perms.as_object_mut() {
        let allow = perms.entry("allow").or_insert_with(|| json!([]));
        if let Some(allow) = allow.as_array_mut() {
            allow.retain(|r| !ours(r, "rcp-claude"));
            allow.extend(snippet["permissions"]["allow"].as_array().cloned().unwrap_or_default());
        }
    }
    // A status line the user already has stays theirs; an RCP one from another copy moves to this one.
    if let Some(new) = snippet.get("statusLine") {
        match o.get_mut("statusLine") {
            None => {
                o.insert("statusLine".into(), new.clone());
            }
            Some(old) => {
                let cmd = old["command"].as_str().zip(new["command"].as_str()).and_then(|(old, new)| moved_statusline(old, new));
                if let Some(cmd) = cmd {
                    old["command"] = cmd.into();
                }
            }
        }
    }
}

/// `new` with the variables someone set in front of `old`, when `old` is nothing but RCP's own
/// status line command. A script or a longer command that happens to call RCP is the user's: None.
fn moved_statusline(old: &str, new: &str) -> Option<String> {
    let words = shell_words(old)?;
    let vars = words.iter().take_while(|w| is_assignment(w)).count();
    // PowerShell needs `&` in front of a quoted program.
    let rest = &words[vars..];
    let rest = rest.strip_prefix(&["&"]).unwrap_or(rest);
    let bare = rest.first()?.trim_matches(['\'', '"']);
    let name = bare.rsplit(['/', '\\']).next()?;
    let rcp = matches!(name, "rcp-claude" | "rcp-claude.exe");
    if !rcp || !matches!(rest[1..], ["statusline"] | ["statusline", "--home", _]) {
        return None;
    }
    let keep: Vec<&str> = words[..vars].iter().copied().filter(|w| !w.starts_with("RCP_HOME=")).collect();
    Some(keep.into_iter().chain([new]).collect::<Vec<_>>().join(" "))
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(k, _)| !k.is_empty() && !k.starts_with(|c: char| c.is_ascii_digit()) && k.chars().all(|c| c == '_' || c.is_ascii_alphanumeric()))
}

/// The words of one plain shell command, as written, quotes included. None when it is more than
/// that (a pipe, a second command, a redirect) or a quote is left open.
fn shell_words(cmd: &str) -> Option<Vec<&str>> {
    let mut words = vec![];
    let (mut start, mut quote) = (None, None);
    let mut chars = cmd.char_indices();
    while let Some((i, c)) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some('"') if c == '\\' && !cfg!(windows) => {
                chars.next();
            }
            Some(_) => {}
            None if c == ' ' || c == '\t' => {
                if let Some(s) = start.take() {
                    words.push(&cmd[s..i]);
                }
                continue;
            }
            // `&` alone at the start is PowerShell running a quoted program.
            None if c == '&' && words.is_empty() && start.is_none() && cmd[i + 1..].starts_with(' ') => {}
            None if ";|&<>()#\n\r".contains(c) => return None,
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == '\\' && !cfg!(windows) => {
                chars.next();
            }
            None => {}
        }
        start.get_or_insert(i);
    }
    if let Some(s) = start {
        words.push(&cmd[s..]);
    }
    quote.is_none().then_some(words)
}

pub fn strip_claude(target: &mut Value) -> usize {
    let mut n = strip_hooks(target, "rcp-claude");
    if let Some(o) = target.as_object_mut() {
        if let Some(allow) = o.get_mut("permissions").and_then(|p| p.get_mut("allow")).and_then(Value::as_array_mut) {
            let before = allow.len();
            allow.retain(|r| !ours(r, "rcp-claude"));
            n += before - allow.len();
        }
        if o.get("statusLine").is_some_and(|s| ours(s, "rcp-claude")) {
            o.remove("statusLine");
            n += 1;
        }
        if let Some(env) = o.get_mut("env").and_then(Value::as_object_mut) {
            env.remove("RCP_HOME");
        }
    }
    n
}

fn read_json(path: &Path) -> Result<Value, String> {
    match std::fs::read_to_string(path) {
        Ok(s) if s.trim().is_empty() => Ok(json!({})),
        // Notepad and older PowerShells put a byte order mark in front.
        Ok(s) => serde_json::from_str(s.trim_start_matches('\u{feff}')).map_err(|e| format!("{} isn't valid JSON ({e}); fix it and run setup again", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Object(Map::new())),
        Err(e) => Err(format!("can't read {}: {e}", path.display())),
    }
}

/// Write the file only when it changes, so running setup again keeps the backup of the original.
fn write_json(path: &Path, v: &Value) -> Result<(), String> {
    if read_json(path)? == *v {
        return Ok(());
    }
    // A dotfiles setup links this file elsewhere: replace what it points at, not the link.
    let real = sys::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if path.exists() {
        std::fs::copy(path, path.with_extension("json.rcp-backup")).map_err(|e| format!("can't back up {}: {e}", path.display()))?;
    } else if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    // These files can hold keys, so the new one is private until it has the old one's permissions.
    let tmp = real.with_extension("json.rcp-tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = sys::private(OpenOptions::new().write(true).create_new(true)).open(&tmp).map_err(|e| e.to_string())?;
    f.write_all((serde_json::to_string_pretty(v).unwrap() + "\n").as_bytes()).map_err(|e| e.to_string())?;
    drop(f);
    sys::replace_file(&tmp, &real).map_err(|e| format!("can't write {}: {e}", real.display()))
}

fn adapter_settings(bin: &str) -> Result<String, String> {
    let out = Command::new(bin_dir().join(sys::exe(bin))).arg("settings").output().map_err(|e| format!("can't run {bin}: {e}. Build the workspace so it sits next to rcp."))?;
    if !out.status.success() {
        return Err(format!("{bin} settings failed"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn adapter_json(bin: &str) -> Result<Value, String> {
    let text = adapter_settings(bin)?;
    // rcp-codex prints a comment, the hooks.json, then other forms; take the first JSON object.
    let start = text.find('{').ok_or(format!("{bin} settings printed no JSON"))?;
    let mut de = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
    de.next().ok_or(format!("{bin} settings printed no JSON"))?.map_err(|e| e.to_string())
}

pub fn has(bin: &str) -> bool {
    if cfg!(windows) {
        let dirs = std::env::var_os("PATH").unwrap_or_default();
        return std::env::split_paths(&dirs).any(|d| ["exe", "cmd", "bat", "ps1"].iter().any(|x| d.join(format!("{bin}.{x}")).is_file()));
    }
    Command::new("sh").arg("-c").arg(format!("command -v {bin}")).output().is_ok_and(|o| o.status.success())
}

pub fn claude(remove: bool) -> Result<String, String> {
    let path = claude_settings_path();
    let mut v = read_json(&path)?;
    if remove {
        let n = strip_claude(&mut v);
        write_json(&path, &v)?;
        return Ok(format!("Claude Code: removed {n} RCP entries from {}", path.display()));
    }
    merge_claude(&mut v, &adapter_json("rcp-claude")?);
    write_json(&path, &v)?;
    Ok(format!("Claude Code: hooks, bridge permissions and RCP_HOME added to {} (backup beside it)", path.display()))
}

pub fn codex(remove: bool) -> Result<String, String> {
    let path = codex_hooks_path();
    let mut v = read_json(&path)?;
    if remove {
        let n = strip_hooks(&mut v, "rcp-codex");
        write_json(&path, &v)?;
        return Ok(format!("Codex: removed {n} RCP hooks from {}", path.display()));
    }
    merge_hooks(&mut v, &adapter_json("rcp-codex")?["hooks"], "rcp-codex");
    write_json(&path, &v)?;
    let sandbox = if cfg!(windows) {
        "If Codex's sandbox stops the model from saving a checkpoint, it asks you to run the command outside it."
    } else {
        "To let the model save checkpoints from inside Codex's sandbox, add the permission profile from `rcp-codex settings` to config.toml."
    };
    Ok(format!("Codex: hooks added to {}. Open Codex and trust them with /hooks (Codex asks you; setup never does). {sandbox}", path.display()))
}

pub fn cursor(remove: bool) -> Result<String, String> {
    let path = cursor_hooks_path();
    let mut v = read_json(&path)?;
    if remove {
        let n = strip_hooks(&mut v, "rcp-cursor");
        write_json(&path, &v)?;
        return Ok(format!("Cursor: removed {n} RCP hooks from {}", path.display()));
    }
    let add = adapter_json("rcp-cursor")?;
    merge_hooks(&mut v, &add["hooks"], "rcp-cursor");
    v.as_object_mut().unwrap().entry("version").or_insert(add["version"].clone());
    write_json(&path, &v)?;
    Ok(format!(
        "Cursor: hooks added to {}. Cursor's sandbox asks you before the model can save a checkpoint; \
         add {} to its command allowlist to stop being asked.",
        path.display(),
        bin_dir().join(sys::exe("rcp-cursor")).display()
    ))
}

/// Antigravity's file maps a group's name to its hooks; ours is one group.
pub fn antigravity(remove: bool) -> Result<String, String> {
    use crate::adapter::antigravity::GROUP;
    let path = antigravity_hooks_path();
    let mut v = read_json(&path)?;
    let Some(o) = v.as_object_mut() else { return Err(format!("{} isn't a JSON object; fix it and run setup again", path.display())) };
    let mine = o.get(GROUP).is_some_and(|g| ours(g, "rcp-antigravity"));
    if remove {
        if mine {
            o.remove(GROUP);
        }
        write_json(&path, &v)?;
        return Ok(format!("Antigravity: removed {} RCP hook group from {}", i32::from(mine), path.display()));
    }
    if o.contains_key(GROUP) && !mine {
        return Err(format!("{} already has a hook group named {GROUP} that isn't RCP's; rename it and run setup again", path.display()));
    }
    let mut group = adapter_json("rcp-antigravity")?[GROUP].clone();
    if let Some(old) = o.get(GROUP) {
        keep_options(old, &mut group, "rcp-antigravity");
    }
    o.insert(GROUP.into(), group);
    write_json(&path, &v)?;
    Ok(format!(
        "Antigravity: hooks added to {}. It asks you before the model can save a checkpoint{}",
        path.display(),
        // On Windows it only matches a whole command, and every checkpoint is a different one.
        if cfg!(windows) { ".".into() } else {
            format!("; to stop being asked, add {} as an allowed command under Settings > Permissions.", bin_dir().join("rcp-antigravity").display())
        }
    ))
}

/// OpenCode loads plugins, not hooks. Ours is one file, and the whole file is RCP's.
pub fn opencode(remove: bool) -> Result<String, String> {
    let path = opencode_plugin_path();
    let old = match std::fs::read_to_string(&path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("can't read {}: {e}", path.display())),
    };
    let mine = old.as_ref().is_some_and(|t| t.starts_with(crate::adapter::opencode::MARK));
    if remove {
        if mine {
            std::fs::remove_file(&path).map_err(|e| format!("can't delete {}: {e}", path.display()))?;
        }
        return Ok(format!("OpenCode: {} {}", if mine { "removed the RCP plugin at" } else { "there was no RCP plugin at" }, path.display()));
    }
    if old.is_some() && !mine {
        return Err(format!("{} is a plugin that isn't RCP's; rename it and run setup again", path.display()));
    }
    let new = adapter_settings("rcp-opencode")?;
    if old.as_ref() != Some(&new) {
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
        // OpenCode loads every .js file in this folder, so the unfinished one is named otherwise.
        let real = sys::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let tmp = real.with_extension("rcp-tmp");
        std::fs::write(&tmp, &new).map_err(|e| format!("can't write {}: {e}", tmp.display()))?;
        sys::replace_file(&tmp, &real).map_err(|e| format!("can't write {}: {e}", real.display()))?;
    }
    Ok(format!("OpenCode: plugin added at {}. It needs OpenCode 1.18.29 or newer.", path.display()))
}

/// The commands printed next need rcpd answering; wait for its socket briefly.
fn wait_ready(rcp_home: &Path) -> Result<(), String> {
    let sock = crate::client::socket_path(rcp_home);
    for _ in 0..50 {
        if sys::Stream::connect(&sock).is_ok() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let log = rcp_home.join("rcpd.log").display().to_string();
    let see = match std::env::consts::OS {
        "linux" => "`journalctl --user -u rcpd`".to_string(),
        "macos" => format!("{log}. macOS may be asking you to let it into a folder"),
        _ => log,
    };
    Err(format!("rcpd was started but doesn't answer yet; see {see}"))
}

/// How `rcp setup` talks to rcpw, the program that keeps rcpd running on Windows.
#[cfg(windows)]
pub const WATCHER_LOCK: &str = "rcpw.lock";
#[cfg(windows)]
pub const WATCHER_SOCKET: &str = "rcpw.sock";
#[cfg(windows)]
pub const STOP: &str = "stop";

/// The commands people and agents type.
pub const BINS: [&str; 8] = ["rcp", "rcpd", "rcp-claude", "rcp-codex", "rcp-cursor", "rcp-antigravity", "rcp-opencode", "rcp-probe"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_keeps_other_hooks_and_is_idempotent() {
        let mut s = json!({"model": "x", "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "mine"}]}]}, "statusLine": {"command": "theirs"}});
        let snip = json!({"env": {"RCP_HOME": "/h"}, "hooks": {"Stop": [{"hooks": [{"command": "/b/rcp-claude hook"}]}], "SessionStart": [{"hooks": [{"command": "/b/rcp-claude hook"}]}]},
            "permissions": {"allow": ["Bash(/b/rcp-claude checkpoint:*)"]}, "statusLine": {"command": "/b/rcp-claude statusline"}});
        merge_claude(&mut s, &snip);
        merge_claude(&mut s, &snip);
        assert_eq!(s["hooks"]["Stop"].as_array().unwrap().len(), 2, "theirs kept, ours once");
        assert_eq!(s["permissions"]["allow"].as_array().unwrap().len(), 1);
        assert_eq!(s["statusLine"]["command"], "theirs");
        assert_eq!(s["model"], "x");
        let n = strip_claude(&mut s);
        assert_eq!(n, 3);
        assert_eq!(s["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert!(s["hooks"].get("SessionStart").is_none());
        assert!(s["env"].get("RCP_HOME").is_none());
    }

    #[test]
    fn an_old_rcp_status_line_moves_to_this_copy() {
        let new = "RCP_HOME='/h' '/new/rcp-claude' statusline";
        for (old, want) in [
            ("RCP_HOME='/h' '/old/rcp-claude' statusline", new.to_string()),
            // Only Unix shells write a quote inside quotes like this.
            #[cfg(unix)]
            ("RCP_HOME='/Users/o'\\''brien/.rcp' '/My Programs/rcp-claude' statusline", new.to_string()),
            ("/old/rcp-claude statusline", new.to_string()),
            ("RCP_STATUSLINE_CMD='~/mine.sh --a \"b\"; echo hi' RCP_HOME='/h' '/old/rcp-claude' statusline", format!("RCP_STATUSLINE_CMD='~/mine.sh --a \"b\"; echo hi' {new}")),
            ("RCP_HOME='/h' NO_COLOR=1 '/old/rcp-claude' statusline", format!("NO_COLOR=1 {new}")),
        ] {
            let mut s = json!({"statusLine": {"type": "command", "padding": 0, "command": old}});
            let snip = json!({"hooks": {}, "statusLine": {"type": "command", "command": new}});
            merge_claude(&mut s, &snip);
            merge_claude(&mut s, &snip);
            assert_eq!(s["statusLine"], json!({"type": "command", "padding": 0, "command": want}), "{old}");
        }
        // As Windows writes them.
        for old in [r#""C:\Old Dir\rcp-claude.exe" statusline --home "D:\my rcp""#, r#"& "C:\Old Dir\rcp-claude.exe" statusline"#, "C:/old/rcp-claude.exe statusline"] {
            assert_eq!(moved_statusline(old, "NEW").as_deref(), Some("NEW"), "{old}");
        }
    }

    #[test]
    fn a_status_line_that_only_mentions_rcp_stays_as_it_is() {
        for old in [
            "~/line.sh",
            "~/line.sh | '/old/rcp-claude' statusline",
            "'/old/rcp-claude' statusline; date",
            "'/old/rcp-claude' statusline > /tmp/x",
            "'/old/rcp-claude' statusline --extra",
            "~/rcp-claude-line.sh statusline",
            "bash /old/rcp-claude statusline",
            "'/old/rcp-claude statusline",
            "RCP_HOME=/h",
            "",
        ] {
            let mut s = json!({"statusLine": {"command": old}});
            merge_claude(&mut s, &json!({"hooks": {}, "statusLine": {"command": "NEW"}}));
            assert_eq!(s["statusLine"]["command"], old);
        }
        for odd in [json!("text"), json!(null), json!({"type": "static"}), json!([1])] {
            let mut s = json!({"statusLine": odd});
            merge_claude(&mut s, &json!({"hooks": {}, "statusLine": {"command": "NEW"}}));
            assert_eq!(s["statusLine"], odd);
        }
    }

    #[test]
    fn options_added_to_a_hook_survive_setup() {
        let stop = |c: &str| json!({"Stop": [{"hooks": [{"command": c}]}], "SessionStart": [{"hooks": [{"command": "RCP_HOME='/h' '/new/rcp-claude' hook"}]}]});
        let new = "RCP_HOME='/h' '/new/rcp-claude' hook";
        for (old, want) in [
            ("RCP_CLAUDE_NUDGE_TURNS=1 RCP_HOME='/h' '/old/rcp-claude' hook", format!("RCP_CLAUDE_NUDGE_TURNS=1 {new}")),
            ("RCP_CLAUDE_NUDGE_TURNS=1 RCP_CLAUDE_LIMIT_WARN=70 RCP_HOME='/a b' '/old/rcp-claude' hook", format!("RCP_CLAUDE_NUDGE_TURNS=1 RCP_CLAUDE_LIMIT_WARN=70 {new}")),
            ("RCP_HOME='/other' '/old/rcp-claude' hook", new.to_string()),
            ("OTHER=1 '/old/rcp-claude' hook", new.to_string()),
        ] {
            let mut s = json!({"hooks": stop(old)});
            merge_hooks(&mut s, &stop(new), "rcp-claude");
            merge_hooks(&mut s, &stop(new), "rcp-claude");
            assert_eq!(s["hooks"]["Stop"], json!([{"hooks": [{"command": want}]}]), "{old}");
            assert_eq!(s["hooks"]["SessionStart"][0]["hooks"][0]["command"], new, "only the event it was on");
        }
        // Someone else's hook on the same event has nothing to hand over.
        let mut s = json!({"hooks": {"Stop": [{"hooks": [{"command": "RCP_CLAUDE_NUDGE_TURNS=9 ./mine"}]}]}});
        merge_hooks(&mut s, &stop(new), "rcp-claude");
        assert_eq!(s["hooks"]["Stop"][1]["hooks"][0]["command"], new);
    }

    fn scratch() -> PathBuf {
        let d = std::env::temp_dir().join(crate::ids::new_id("setup"));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_hook_sharing_a_group_with_ours_is_kept() {
        let mut s = json!({"hooks": {"Stop": [{"matcher": "x", "hooks": [{"command": "mine"}, {"command": "/b/rcp-claude hook"}]}]}});
        merge_hooks(&mut s, &json!({"Stop": [{"hooks": [{"command": "/b/rcp-claude hook"}]}]}), "rcp-claude");
        assert_eq!(s["hooks"]["Stop"][0], json!({"matcher": "x", "hooks": [{"command": "mine"}]}));
        assert_eq!(s["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(strip_hooks(&mut s, "rcp-claude"), 1);
        assert_eq!(s["hooks"]["Stop"], json!([{"matcher": "x", "hooks": [{"command": "mine"}]}]));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_settings_file_stays_linked() {
        let d = scratch();
        let (real, link) = (d.join("dotfiles.json"), d.join("settings.json"));
        std::fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_json(&link, &json!({"a": 1})).unwrap();
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(read_json(&real).unwrap(), json!({"a": 1}));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_private_settings_file_stays_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch();
        let f = d.join("settings.json");
        std::fs::write(&f, "{}").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_json(&f, &json!({"a": 1})).unwrap();
        assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn running_setup_again_keeps_the_first_backup() {
        let d = scratch();
        let f = d.join("settings.json");
        std::fs::write(&f, "{\"original\": true}").unwrap();
        write_json(&f, &json!({"a": 1})).unwrap();
        write_json(&f, &json!({"a": 1})).unwrap();
        assert_eq!(read_json(&d.join("settings.json.rcp-backup")).unwrap(), json!({"original": true}));
        // Removing entries from a file that was never there leaves nothing behind.
        write_json(&d.join("absent.json"), &json!({})).unwrap();
        assert!(!d.join("absent.json").exists());
        std::fs::remove_dir_all(d).unwrap();
    }
}
