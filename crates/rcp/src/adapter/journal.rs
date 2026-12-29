//! A session's own record of what its tools did, for apps whose log RCP can't read (Cursor,
//! Antigravity, OpenCode). `recover` reads it when a session stopped without saving.
//!
//! It is reduced before it is written: the paths of files an edit tool changed, the names of
//! well-known commands without their arguments, whether they worked, and when. Nothing said,
//! no output and no file contents. It is written only for sessions in a bound project, never
//! leaves this computer, and is deleted once it is too old to be recovered from.

use super::{profile, recover, state};
use crate::client::default_home;
use crate::sys;
use crate::time::{fmt_time, Clock};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

/// Recovery looks back seven days.
const KEEP: Duration = Duration::from_secs(14 * 24 * 3600);
const MAX_PATHS: usize = 100;

pub(super) fn path(conversation: &str) -> PathBuf {
    default_home().join("journal").join(profile().client).join(format!("{}.jsonl", state::safe(conversation)))
}

/// Whether this app needs one.
pub(super) fn kept_for(client: &str) -> bool {
    matches!(client, "cursor" | "antigravity" | "opencode")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Result {
    Worked,
    /// The tool itself says it failed.
    Failed,
    /// Refused, timed out, still running, or the app didn't say.
    Unclear,
}

/// The arguments the apps name a file with.
const FILE_KEYS: [&str; 10] = ["file_path", "filePath", "path", "Path", "target_file", "TargetFile", "notebook_path", "target_notebook", "file", "AbsolutePath"];

#[derive(Debug, PartialEq)]
enum Kind {
    Edit,
    Run,
}

/// `apply_patch`, `ApplyPatch` and `write_to_file` alike: only the letters count.
fn kind(tool: &str) -> Option<Kind> {
    let t: String = tool.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect();
    match t.as_str() {
        "edit" | "write" | "multiedit" | "notebookedit" | "editnotebook" | "strreplace" | "searchreplace" | "delete" | "patch" | "applypatch"
        | "editfile" | "writefile" | "deletefile" | "writetofile" | "replacefilecontent" | "multireplacefilecontent" => Some(Kind::Edit),
        "bash" | "shell" | "powershell" | "runcommand" | "runterminalcmd" => Some(Kind::Run),
        _ => None,
    }
}

/// Files a patch names in its headers.
fn patched(text: &str) -> impl Iterator<Item = String> + '_ {
    text.lines().filter_map(|l| {
        ["*** Add File: ", "*** Update File: ", "*** Delete File: ", "*** Move to: "].iter().find_map(|h| l.strip_prefix(h)).map(|p| p.trim().to_string())
    })
}

/// What to keep of one finished tool call. None when it changed nothing worth telling.
fn entry(tool: &str, args: &Value, result: Result) -> Option<Value> {
    let mut result = result;
    let mut v = json!({});
    match kind(tool)? {
        Kind::Edit => {
            let mut files: Vec<String> = FILE_KEYS.iter().find_map(|k| args[*k].as_str()).map(String::from).into_iter().collect();
            files.extend(args["files"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from));
            // Codex names the patch like a shell command.
            for k in ["patch", "patchText", "input", "command"] {
                files.extend(args[k].as_str().into_iter().flat_map(patched));
            }
            // Cursor and others may pass a patch as the whole input.
            files.extend(args.as_str().into_iter().flat_map(patched));
            let mut seen = std::collections::HashSet::new();
            files.retain(|f| !f.is_empty() && f.len() <= 1000 && seen.insert(f.clone()));
            files.truncate(MAX_PATHS);
            // An edit that didn't happen changed nothing.
            if files.is_empty() || result == Result::Failed {
                return None;
            }
            v["files"] = json!(files);
        }
        Kind::Run => {
            let line = ["command", "CommandLine", "cmd"].iter().find_map(|k| args[*k].as_str()).unwrap_or("");
            let (names, clear) = recover::named(line);
            if names.is_empty() {
                return None;
            }
            if !clear && result == Result::Worked {
                result = Result::Unclear;
            }
            v["ran"] = json!(names);
        }
    }
    v["result"] = json!(match result {
        Result::Worked => "worked",
        Result::Failed => "failed",
        Result::Unclear => "unclear",
    });
    Some(v)
}

/// Whether a finished tool call changed files, as far as its name and arguments say.
pub(super) fn edits(tool: &str, args: &Value, result: Result) -> bool {
    entry(tool, args, result).is_some_and(|v| v.get("files").is_some())
}

/// Note one finished tool call. Failing to must never get in the way of the session.
pub(super) fn note(conversation: &str, tool: &str, args: &Value, result: Result) {
    if !recover::on() {
        return;
    }
    let Some(mut v) = entry(tool, args, result) else { return };
    v["timestamp"] = json!(fmt_time(Clock::System.now_ms()));
    let path = path(conversation);
    let Some(dir) = path.parent() else { return };
    let _ = std::fs::create_dir_all(dir);
    if !path.exists() {
        state::prune(dir, KEEP);
    }
    // One write per line, so parallel tool calls don't mix theirs.
    if let Ok(mut f) = sys::private(std::fs::OpenOptions::new().append(true).create(true)).open(&path) {
        let _ = f.write_all(format!("{v}\n").as_bytes());
    }
}

/// The user deleted the conversation.
pub(super) fn forget(conversation: &str) {
    let _ = std::fs::remove_file(path(conversation));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_keeps_paths_and_command_names_only() {
        let e = |t: &str, a: Value| entry(t, &a, Result::Worked);
        for (tool, args) in [
            ("Write", json!({"file_path": "/p/a.rs", "content": "SECRET"})),
            ("StrReplace", json!({"path": "/p/a.rs", "old_string": "SECRET", "new_string": "SECRET"})),
            ("replace_file_content", json!({"TargetFile": "/p/a.rs", "ReplacementContent": "SECRET"})),
            ("write_file", json!({"Path": "/p/a.rs", "Content": "SECRET"})),
            ("edit", json!({"filePath": "/p/a.rs", "newString": "SECRET"})),
            ("apply_patch", json!({"patchText": "*** Begin Patch\n*** Update File: /p/a.rs\n+SECRET\n*** End Patch"})),
            ("apply_patch", json!({"command": "*** Begin Patch\n*** Add File: /p/a.rs\n+SECRET\n*** End Patch"})),
            ("ApplyPatch", json!("*** Begin Patch\n*** Add File: /p/a.rs\n+SECRET\n*** End Patch")),
        ] {
            assert_eq!(e(tool, args), Some(json!({"files": ["/p/a.rs"], "result": "worked"})), "{tool}");
        }
        for (tool, key) in [("Shell", "command"), ("run_command", "CommandLine"), ("bash", "command")] {
            assert_eq!(e(tool, json!({key: "KEY=SECRET npm run build -- --token SECRET"})), Some(json!({"ran": ["npm run build"], "result": "worked"})));
        }
        assert_eq!(e("bash", json!({"command": "npm test | tail"})).unwrap()["result"], "unclear", "its own result was hidden");
        for (tool, args) in [("Read", json!({"path": "/p/a"})), ("bash", json!({"command": "psql -c SECRET"})), ("Write", json!({"content": "SECRET"})), ("MCP:x", json!({"command": "npm test"}))] {
            assert_eq!(e(tool, args), None, "{tool}");
        }
        assert_eq!(entry("Write", &json!({"path": "/p/a"}), Result::Failed), None, "nothing was changed");
        assert_eq!(entry("Shell", &json!({"command": "npm test"}), Result::Failed).unwrap()["result"], "failed");
        assert_eq!(entry("edit", &json!({"filePath": "a", "files": ["a", "b"]}), Result::Worked).unwrap()["files"], json!(["a", "b"]));
    }
}
