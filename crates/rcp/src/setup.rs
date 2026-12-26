//! `rcp setup`: wire RCP into Claude Code, Codex, Cursor and Antigravity and keep `rcpd` running, in one step.
//!
//! It only adds RCP's own entries and leaves everything else in the files as it was. Each file it
//! changes is copied to `<file>.rcp-backup` first, and `rcp setup --remove` takes RCP's entries
//! out again. Codex hooks still have to be trusted in Codex (`/hooks`); setup never trusts them.

use serde_json::{json, Map, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const LABEL: &str = "dev.getpier.rcpd";

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

pub fn claude_settings_path() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".claude")).join("settings.json")
}

pub fn codex_hooks_path() -> PathBuf {
    std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".codex")).join("hooks.json")
}

pub fn cursor_hooks_path() -> PathBuf {
    home().join(".cursor/hooks.json")
}

/// Shared by Antigravity's app, CLI and IDE.
pub fn antigravity_hooks_path() -> PathBuf {
    home().join(".gemini/config/hooks.json")
}

/// Is this app on the machine? Cursor and Antigravity are often installed without a command.
pub fn installed(part: &str) -> bool {
    let any = |dirs: &[&str]| dirs.iter().any(|d| home().join(d).is_dir());
    let app = |name: &str| cfg!(target_os = "macos") && Path::new("/Applications").join(name).is_dir();
    match part {
        "cursor" => has("cursor") || any(&[".cursor"]) || app("Cursor.app"),
        "antigravity" => has("agy") || any(&[".gemini/antigravity", ".gemini/antigravity-cli", ".gemini/antigravity-ide"]) || app("Antigravity.app"),
        p => has(p),
    }
}

/// The binaries live together; setup points hooks at the ones next to this `rcp`, not at the
/// links to them in ~/.local/bin, where a newly added one would be missing.
pub fn bin_dir() -> PathBuf {
    std::env::current_exe().ok().map(|p| p.canonicalize().unwrap_or(p)).and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_else(|| PathBuf::from("."))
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
    // A status line the user already has stays theirs.
    if !o.contains_key("statusLine") {
        if let Some(s) = snippet.get("statusLine") {
            o.insert("statusLine".into(), s.clone());
        }
    }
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
        Ok(s) => serde_json::from_str(&s).map_err(|e| format!("{} isn't valid JSON ({e}); fix it and run setup again", path.display())),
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
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if path.exists() {
        std::fs::copy(path, path.with_extension("json.rcp-backup")).map_err(|e| format!("can't back up {}: {e}", path.display()))?;
    } else if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    // These files can hold keys, so the new one is private until it has the old one's permissions.
    let tmp = real.with_extension("json.rcp-tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).map_err(|e| e.to_string())?;
    f.write_all((serde_json::to_string_pretty(v).unwrap() + "\n").as_bytes()).map_err(|e| e.to_string())?;
    if let Ok(m) = std::fs::metadata(&real) {
        std::fs::set_permissions(&tmp, m.permissions()).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, &real).map_err(|e| e.to_string())
}

fn adapter_json(bin: &str) -> Result<Value, String> {
    let out = Command::new(bin_dir().join(bin)).arg("settings").output().map_err(|e| format!("can't run {bin}: {e}. Build the workspace so it sits next to rcp."))?;
    let text = String::from_utf8_lossy(&out.stdout);
    // rcp-codex prints a comment, the hooks.json, then other forms; take the first JSON object.
    let start = text.find('{').ok_or(format!("{bin} settings printed no JSON"))?;
    let mut de = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
    de.next().ok_or(format!("{bin} settings printed no JSON"))?.map_err(|e| e.to_string())
}

pub fn has(bin: &str) -> bool {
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
    Ok(format!(
        "Codex: hooks added to {}. Open Codex and trust them with /hooks (Codex asks you; setup never does). \
         To let the model save checkpoints from inside Codex's sandbox, add the permission profile from `rcp-codex settings` to config.toml.",
        path.display()
    ))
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
        bin_dir().join("rcp-cursor").display()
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
        "Antigravity: hooks added to {}. Its sandbox asks you before the model can save a checkpoint; \
         allow command({}) in its permissions to stop being asked.",
        path.display(),
        bin_dir().join("rcp-antigravity").display()
    ))
}

fn plist(rcpd: &Path, home: &Path) -> String {
    let xml = |p: &Path| p.display().to_string().replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let log = home.join("rcpd.log");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key><array><string>{}</string><string>--home</string><string>{}</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{}</string>
  <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
        xml(rcpd),
        xml(home),
        xml(&log),
        xml(&log)
    )
}

fn unit(rcpd: &Path, home: &Path) -> String {
    // systemd reads % as a specifier and \ and " as quoting.
    let esc = |p: &Path| p.display().to_string().replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%");
    format!(
        "[Unit]\nDescription=RCP runtime (Remember Context Protocol)\n\n[Service]\nExecStart=\"{}\" --home \"{}\"\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n",
        esc(rcpd),
        esc(home)
    )
}

/// The commands printed next need rcpd answering; wait for its socket briefly.
fn wait_ready(rcp_home: &Path) {
    let sock = crate::client::socket_path(rcp_home);
    for _ in 0..50 {
        if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn run(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd).args(args).status().is_ok_and(|s| s.success())
}

/// Keep `rcpd` running for this user: a LaunchAgent on macOS, a systemd user unit on Linux.
pub fn service(rcp_home: &Path, remove: bool) -> Result<String, String> {
    let rcpd = bin_dir().join("rcpd");
    if cfg!(target_os = "macos") {
        let path = home().join("Library/LaunchAgents").join(format!("{LABEL}.plist"));
        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{uid}");
        let _ = Command::new("launchctl").args(["bootout", &format!("{domain}/{LABEL}")]).output();
        if remove {
            let _ = std::fs::remove_file(&path);
            return Ok("rcpd: stopped, and it no longer starts at login".into());
        }
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(rcp_home).map_err(|e| e.to_string())?;
        std::fs::write(&path, plist(&rcpd, rcp_home)).map_err(|e| e.to_string())?;
        // An rcpd that was running takes a moment to stop, and launchd refuses a second one until then.
        let start = || Command::new("launchctl").args(["bootstrap", &domain, &path.to_string_lossy()]).output().is_ok_and(|o| o.status.success());
        let started = (0..40).any(|i| {
            if i > 0 {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            start()
        });
        if !started {
            return Err(format!("launchctl couldn't start {}; try `launchctl bootstrap {domain} {}`", LABEL, path.display()));
        }
        wait_ready(rcp_home);
        Ok(format!("rcpd: running now and at every login ({})", path.display()))
    } else {
        let path = home().join(".config/systemd/user/rcpd.service");
        if remove {
            let _ = run("systemctl", &["--user", "disable", "--now", "rcpd.service"]);
            let _ = std::fs::remove_file(&path);
            return Ok("rcpd: stopped and disabled".into());
        }
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(&path, unit(&rcpd, rcp_home)).map_err(|e| e.to_string())?;
        // `restart`, since one from before an update may be running; it also starts a stopped one.
        if !(run("systemctl", &["--user", "daemon-reload"])
            && run("systemctl", &["--user", "enable", "rcpd.service"])
            && run("systemctl", &["--user", "restart", "rcpd.service"]))
        {
            return Err(format!("systemd didn't start it; the unit is at {}. Without systemd, run rcpd yourself.", path.display()));
        }
        wait_ready(rcp_home);
        Ok(format!("rcpd: running now and at every login ({})", path.display()))
    }
}

pub const BINS: [&str; 7] = ["rcp", "rcpd", "rcp-claude", "rcp-codex", "rcp-cursor", "rcp-antigravity", "rcp-probe"];

/// Did an RCP installed elsewhere make this link? Its binaries sit together, so rcpd is next to
/// what the link points at. A link into a source build that's gone counts too.
fn older_link(target: &Path, bin: &str) -> bool {
    let Some(dir) = target.parent() else { return false };
    target.ends_with(bin) && (dir.join("rcpd").exists() || (!target.exists() && dir.ends_with("target/release")))
}

/// Link the binaries into ~/.local/bin, so `rcp` works in any terminal. Links from an RCP
/// installed elsewhere move to this one; anything else in the way is left alone.
pub fn link_bins(remove: bool) -> Result<String, String> {
    let dir = home().join(".local/bin");
    let src = bin_dir();
    let mut done = vec![];
    for b in BINS {
        let to = dir.join(b);
        let from = src.join(b);
        let mine = std::fs::read_link(&to).is_ok_and(|t| t == from);
        if remove {
            if mine {
                std::fs::remove_file(&to).map_err(|e| e.to_string())?;
                done.push(b);
            }
            continue;
        }
        if !from.exists() || mine {
            continue;
        }
        if std::fs::read_link(&to).is_ok_and(|t| older_link(&dir.join(t), b)) {
            std::fs::remove_file(&to).map_err(|e| e.to_string())?;
        } else if to.symlink_metadata().is_ok() {
            return Err(format!("{} already exists and isn't RCP's; remove it or put {} on your PATH", to.display(), src.display()));
        }
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(&from, &to).map_err(|e| e.to_string())?;
        done.push(b);
    }
    let on_path = std::env::var("PATH").unwrap_or_default().split(':').any(|p| Path::new(p) == dir);
    let verb = if remove { "unlinked" } else { "linked" };
    let mut msg = if done.is_empty() { format!("commands: already in {}", dir.display()) } else { format!("commands: {verb} {} in {}", done.join(", "), dir.display()) };
    if !remove && !on_path {
        msg.push_str(". Add it to your PATH: echo 'export PATH=\"$HOME/.local/bin:$PATH\"' >> ~/.zshrc");
    }
    Ok(msg)
}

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

    #[test]
    fn links_from_another_rcp_are_recognised() {
        let d = scratch();
        std::fs::write(d.join("rcpd"), "").unwrap();
        std::fs::write(d.join("rcp"), "").unwrap();
        assert!(older_link(&d.join("rcp"), "rcp"));
        assert!(older_link(Path::new("/gone/rcp/target/release/rcp"), "rcp"));
        assert!(!older_link(Path::new("/gone/bin/rcp"), "rcp"));
        assert!(!older_link(&d.join("rcpd"), "rcp"));
        std::fs::remove_file(d.join("rcpd")).unwrap();
        assert!(!older_link(&d.join("rcp"), "rcp"), "some other tool called rcp");
        std::fs::remove_dir_all(d).unwrap();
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

    #[test]
    fn service_files_escape_the_paths() {
        let p = plist(Path::new("/A & B/<x>/rcpd"), Path::new("/h"));
        assert!(p.contains("<string>/A &amp; B/&lt;x&gt;/rcpd</string>"), "{p}");
        let u = unit(Path::new("/100%/rcpd"), Path::new("/h"));
        assert!(u.contains("/100%%/rcpd"), "{u}");
    }
}
