//! `rcp setup` against a throwaway HOME.

use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

fn setup(home: &Path, args: &[&str]) -> (bool, String) {
    setup_with(Path::new(env!("CARGO_BIN_EXE_rcp")), home, args)
}
fn setup_with(rcp: &Path, home: &Path, args: &[&str]) -> (bool, String) {
    let o = Command::new(rcp).arg("setup").args(args).env("HOME", home).env("USERPROFILE", home).env("RCP_HOME", home.join("rcp")).output().unwrap();
    (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}
/// How a hook command goes on after the folder.
fn hook(bin: &str) -> String {
    if cfg!(windows) { format!("{bin}.exe hook --home ") } else { format!("{bin}' hook") }
}
fn read(p: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

#[cfg(unix)]
#[test]
fn it_works_through_the_link_in_local_bin() {
    let home = std::env::temp_dir().join(rcp_core::ids::new_id("home"));
    std::fs::create_dir_all(home.join(".local/bin")).unwrap();
    // An older setup linked `rcp`, before rcp-cursor existed.
    let link = home.join(".local/bin/rcp");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_rcp"), &link).unwrap();
    let (ok, out) = setup_with(&link, &home, &["cursor"]);
    assert!(ok, "{out}");
    let cmd = read(&home.join(".cursor/hooks.json"))["hooks"]["stop"][0]["command"].to_string();
    let real = std::fs::canonicalize(env!("CARGO_BIN_EXE_rcp-cursor")).unwrap();
    assert!(cmd.contains(real.to_str().unwrap()), "{cmd}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn it_adds_only_its_own_hooks_and_takes_them_out_again() {
    let home = std::env::temp_dir().join(rcp_core::ids::new_id("home"));
    let (cur, ag) = (home.join(".cursor/hooks.json"), home.join(".gemini/config/hooks.json"));
    std::fs::create_dir_all(cur.parent().unwrap()).unwrap();
    std::fs::create_dir_all(ag.parent().unwrap()).unwrap();
    let cur0 = json!({"version": 1, "hooks": {"stop": [{"command": "./mine.sh"}]}});
    let ag0 = json!({"lint": {"enabled": false, "PostToolUse": [{"matcher": "write_file", "hooks": [{"command": "./lint.sh"}]}]}});
    std::fs::write(&cur, cur0.to_string()).unwrap();
    std::fs::write(&ag, ag0.to_string()).unwrap();
    for _ in 0..2 {
        let (ok, out) = setup(&home, &["cursor", "antigravity"]);
        assert!(ok, "{out}");
    }
    let c = read(&cur);
    assert_eq!(c["hooks"]["stop"].as_array().unwrap().len(), 2);
    assert_eq!(c["hooks"]["stop"][0], cur0["hooks"]["stop"][0]);
    assert_eq!(c["hooks"]["stop"][1]["loop_limit"], Value::Null);
    assert!(c["hooks"]["sessionStart"][0]["command"].as_str().unwrap().contains(&hook("rcp-cursor")));
    let a = read(&ag);
    assert_eq!(a["lint"], ag0["lint"]);
    assert!(a["rcp"]["PreInvocation"][0]["command"].as_str().unwrap().contains(&hook("rcp-antigravity")));
    assert_eq!(read(&cur.with_extension("json.rcp-backup")), cur0);
    assert!(setup(&home, &["remove", "cursor", "antigravity"]).0);
    assert_eq!(read(&cur), cur0);
    assert_eq!(read(&ag), ag0);

    // A group of the user's with our name is not ours to replace.
    let theirs = json!({"rcp": {"Stop": [{"command": "./theirs.sh"}]}});
    std::fs::write(&ag, theirs.to_string()).unwrap();
    assert!(!setup(&home, &["antigravity"]).0);
    assert!(setup(&home, &["remove", "antigravity"]).0);
    assert_eq!(read(&ag), theirs);
    std::fs::remove_dir_all(home).unwrap();
}

// On Windows the options are environment variables; the command has none.
#[cfg(unix)]
#[test]
fn an_option_on_antigravitys_stop_hook_survives_setup() {
    let home = std::env::temp_dir().join(rcp_core::ids::new_id("home"));
    let ag = home.join(".gemini/config/hooks.json");
    assert!(setup(&home, &["antigravity"]).0);
    let text = std::fs::read_to_string(&ag).unwrap();
    let mut v = read(&ag);
    let stop = v["rcp"]["Stop"].to_string();
    v["rcp"]["Stop"] = serde_json::from_str(&stop.replacen("\"RCP_HOME=", "\"RCP_ANTIGRAVITY_NUDGE_TURNS=1 RCP_HOME=", 1)).unwrap();
    assert_ne!(v["rcp"]["Stop"].to_string(), stop, "{text}");
    std::fs::write(&ag, v.to_string()).unwrap();
    assert!(setup(&home, &["antigravity"]).0);
    assert_eq!(read(&ag), v);
    std::fs::remove_dir_all(home).unwrap();
}

// Someone who built RCP themselves and then installs the download.
#[cfg(unix)]
#[test]
fn claudes_status_line_moves_with_the_hooks() {
    let home = std::env::temp_dir().join(rcp_core::ids::new_id("home"));
    let f = home.join(".claude/settings.json");
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    let old = json!({"statusLine": {"type": "command", "command": "RCP_STATUSLINE_CMD='my line' RCP_HOME='/x' '/src/target/release/rcp-claude' statusline"}});
    std::fs::write(&f, old.to_string()).unwrap();
    let (ok, out) = setup(&home, &["claude"]);
    assert!(ok, "{out}");
    let v = read(&f);
    let cmd = v["statusLine"]["command"].as_str().unwrap();
    assert!(cmd.starts_with("RCP_STATUSLINE_CMD='my line' RCP_HOME=") && cmd.ends_with(" statusline"), "{cmd}");
    assert!(!v.to_string().contains("/src/target/release"), "{v}");
    assert!(setup(&home, &["claude"]).0);
    assert_eq!(read(&f), v, "a second run changes nothing");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn opencodes_plugin_is_one_file_of_our_own() {
    let home = std::env::temp_dir().join(rcp_core::ids::new_id("home"));
    let f = home.join(".config/opencode/plugins/rcp.js");
    let run = |args: &[&str]| {
        let rcp = env!("CARGO_BIN_EXE_rcp");
        let o = Command::new(rcp).arg("setup").args(args).env("HOME", &home).env("USERPROFILE", &home).env("RCP_HOME", home.join("rcp")).env_remove("XDG_CONFIG_HOME").output().unwrap();
        (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    };
    for _ in 0..2 {
        let (ok, out) = run(&["opencode"]);
        assert!(ok && out.contains("1.18.29"), "{out}");
    }
    let text = std::fs::read_to_string(&f).unwrap();
    assert!(text.contains("rcp-opencode") && text.contains("id: \"rcp\""), "{text}");
    assert!(run(&["remove", "opencode"]).0);
    assert!(!f.exists());
    assert!(run(&["remove", "opencode"]).0, "nothing left to remove is fine");

    // A plugin of the user's with our name is not ours to replace or delete.
    std::fs::write(&f, "export default {}").unwrap();
    assert!(!run(&["opencode"]).0);
    run(&["remove", "opencode"]);
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "export default {}");
    std::fs::remove_dir_all(home).unwrap();
}
