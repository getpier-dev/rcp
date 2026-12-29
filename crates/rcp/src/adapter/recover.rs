//! Recover work that a session never checkpointed, from the log its app keeps on this computer,
//! or, for apps whose log can't be read, from the notes RCP's own hooks made (`journal`).
//!
//! A usage limit, a crash or a closed window can stop an agent before it saves. The log still
//! shows what it did. This reads three facts from it: the files its edit tools changed, the
//! commands it ran and whether they failed, and what it was in the middle of. They go into a
//! checkpoint marked as recovered, shown beside what the agent itself last saved.
//!
//! What was said in the conversation, command output and file contents are never copied. Of a
//! command only the tool and its subcommand are kept (`npm run build`, `git push`): arguments
//! can hold keys, and an allowlist can't miss one the way a filter for secrets can.

use super::{hook, journal, profile, usage};
use crate::client::Client;
use crate::time::{fmt_time, parse_time};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Logs reach hundreds of megabytes; the unsaved part is at the end.
const TAIL: u64 = 24 * 1024 * 1024;
/// Without a sign that a session ended, its log must have been quiet this long.
const QUIET: Duration = Duration::from_secs(10 * 60);
/// Time one starting session spends on other sessions' logs.
const READ_FOR: Duration = Duration::from_secs(2);
const MAX_FILES: usize = 40;
const SHOWN_FILES: usize = 6;
const SHOWN_COMMANDS: usize = 6;
/// Pier keeps this much of one entry.
const LINE: usize = 235;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Worked,
    Failed,
    /// It returned, but that doesn't say whether it worked: still running in the background,
    /// piped into something else, or never allowed to run.
    Unclear,
    /// The log has no result for it.
    Unfinished,
}

#[derive(Debug, PartialEq)]
enum Did {
    Edit(Vec<String>),
    /// Named commands. Empty when it ran nothing worth naming.
    Run(Vec<String>),
    Other(String),
}

#[derive(Debug)]
struct Action {
    id: String,
    did: Did,
    outcome: Outcome,
    /// How it turned out if it returns without an error.
    fine: Outcome,
}

#[derive(Debug, Default)]
struct Log {
    actions: Vec<Action>,
    /// Calls already in `actions`: Claude Code can write one twice.
    ids: HashSet<String>,
    /// Time of the last entry, in Unix ms.
    through: i64,
    /// Time of the last call or result.
    acted: i64,
    /// The unsaved part starts before what was read.
    cut: bool,
}

/// Why work is being recovered.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Why<'a> {
    /// The turn died on this error.
    Failed(&'a str),
    Ended,
    /// No sign of an end: found by another session.
    Found,
}

/// Off with e.g. `RCP_CLAUDE_RECOVER=0`: then the log's path isn't recorded either, so no other
/// session can recover it.
pub(super) fn on() -> bool {
    profile().env("RECOVER").as_deref() != Some("0")
}

/// The log of a session: its app's, if we can read that one, else our own journal.
pub(super) fn log_of(input: &Value) -> Option<String> {
    if !on() {
        return None;
    }
    if journal::kept_for(profile().client) {
        return hook::s(input, "session_id").map(|id| journal::path(id).to_string_lossy().to_string());
    }
    hook::s(input, "transcript_path").map(String::from)
}

/// This session just stopped. Returns whether something was recovered.
pub(super) fn own(c: &mut Client, sid: &str, input: &Value, why: Why) -> bool {
    let Some(log) = log_of(input) else { return false };
    let Ok(r) = c.call("sessions/unsaved", json!({"session_id": sid})) else { return false };
    r["sessions"].as_array().and_then(|a| a.first()).is_some_and(|s| look(c, s, &log, why))
}

/// Sessions in this project that stopped without a word. Called when a new one starts.
/// Returns whether something was recovered.
pub(super) fn others(c: &mut Client, sid: &str, project_id: &str) -> bool {
    if !on() {
        return false;
    }
    let Ok(r) = c.call("sessions/unsaved", json!({"project_id": project_id, "except": sid})) else { return false };
    let start = Instant::now();
    let mut found = false;
    for s in r["sessions"].as_array().into_iter().flatten() {
        // The session waits for this hook. The rest is found by the next one.
        if start.elapsed() > READ_FOR {
            break;
        }
        let Some(log) = s["log"].as_str() else { continue };
        if stopped(s["client"].as_str().unwrap_or(""), Path::new(log)) {
            found |= look(c, s, log, Why::Found);
        }
    }
    found
}

fn stopped(client: &str, log: &Path) -> bool {
    if client == "codex" && usage::from_codex_rollout(log).is_some_and(|u| u.reached.is_some()) {
        return true;
    }
    let quiet = std::fs::metadata(log).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    quiet.is_some_and(|q| q >= QUIET)
}

fn look(c: &mut Client, s: &Value, log: &str, why: Why) -> bool {
    // A log is read again only once it has grown. A turn can go on long after it seemed to stop.
    let Ok(bytes) = std::fs::metadata(log).map(|m| m.len()) else { return false };
    if s["looked_bytes"].as_u64() == Some(bytes) {
        return false;
    }
    let found = match checkpoint(s, log, why).map(|p| c.call("checkpoints/append", p)) {
        None => false,
        Some(Ok(_)) => true,
        Some(Err(e)) => {
            eprintln!("{}: recover: {e}", profile().bin);
            return false;
        }
    };
    hook::record(c, s["session_id"].as_str(), "recover.looked", false, json!({"bytes": bytes, "found": found}));
    found
}

/// What the log shows since the session last saved, as a checkpoint. None when it adds nothing.
fn checkpoint(s: &Value, log: &str, why: Why) -> Option<Value> {
    let sid = s["session_id"].as_str()?;
    let client = s["client"].as_str().unwrap_or("");
    let saved_at = s["saved_at"].as_str();
    let roots: Vec<PathBuf> = s["roots"].as_array().into_iter().flatten().filter_map(Value::as_str).map(PathBuf::from).collect();
    // A session branched off another starts with a copy of its log. That work isn't this one's.
    let since = saved_at.or(s["created_at"].as_str()).and_then(parse_time).unwrap_or(0);
    let read = read_log(client, Path::new(log), since)?;
    if s["recovered_through"].as_str().and_then(parse_time).is_some_and(|t| t >= read.acted) {
        return None;
    }
    let found = summarize(&read, &roots, why)?;

    let at = fmt_time(read.through);
    let how = match why {
        Why::Failed(e) => format!("its turn ended on `{}`", tool_name(e)),
        Why::Ended => "it ended without saving this".into(),
        Why::Found => format!("it went quiet at {at} without saving this, and may still be open"),
    };
    let since = saved_at.map_or("It had saved nothing before".into(), |t| format!("Its last save was at {t}"));
    let mut lines = vec![format!("Recovered by RCP from {} session's log, not reported by an agent: {how}. {since}.", label(client))];
    lines.extend(found.lines);
    if s["saved_checks"] == true {
        lines.push("Whatever it had saved as verified was checked before these changes.".into());
    }
    let ours = |texts: Vec<String>| texts.into_iter().map(|t| json!({"text": clip(&t, LINE), "source": "runtime_observed"})).collect::<Vec<_>>();
    Some(json!({
        // The same work found twice at once is one checkpoint.
        "event_id": format!("ckpt_rec_{}_{}", sid.trim_start_matches("ses_"), read.through),
        "session_id": sid,
        "unverified": ours(lines),
        "next": ours(vec!["Run `git status` and `git diff` to see what that unsaved work really changed; where they disagree with this, trust the code.".into()]),
        "recovered": {"through": at, "files": found.files, "reason": match why {
            Why::Failed(_) => "stop-failure", Why::Ended => "session-end", Why::Found => "work" }},
    }))
}

fn label(client: &str) -> &'static str {
    match client {
        "codex" => "a Codex",
        "cursor" => "a Cursor",
        "antigravity" => "an Antigravity",
        "opencode" => "an OpenCode",
        _ => "a Claude Code",
    }
}

struct Found {
    lines: Vec<String>,
    files: Vec<String>,
}

/// None when nothing happened that the next agent needs to know.
fn summarize(r: &Log, roots: &[PathBuf], why: Why) -> Option<Found> {
    let mut files: Vec<String> = vec![];
    let mut outside: Vec<&str> = vec![];
    let mut ran: Vec<(String, Outcome)> = vec![];
    for a in &r.actions {
        match &a.did {
            // An edit that failed changed nothing. One without a result may have.
            Did::Edit(paths) if a.outcome != Outcome::Failed => {
                for p in paths {
                    match relative(p, roots) {
                        Some(f) => {
                            files.retain(|x| *x != f);
                            files.push(f);
                        }
                        None if !outside.contains(&p.as_str()) => outside.push(p),
                        None => {}
                    }
                }
            }
            // One line that failed doesn't say which of its commands did, so they stay together.
            Did::Run(names) if !names.is_empty() => ran.push((names.join(" + "), a.outcome)),
            _ => {}
        }
    }
    let stuck = r.actions.last().filter(|a| a.outcome == Outcome::Unfinished);
    // Someone who closes a session after running a test left nothing behind.
    if files.is_empty() && outside.is_empty() && (why == Why::Ended || (ran.is_empty() && stuck.is_none())) {
        return None;
    }
    // The latest matter most.
    files.reverse();
    let total = files.len();
    files.truncate(MAX_FILES);

    let mut lines = vec![];
    if total > 0 || !outside.is_empty() {
        let mut l = String::from("Files it edited since: ");
        let mut shown = 0;
        for f in files.iter().take(SHOWN_FILES) {
            if shown > 0 && l.chars().count() + f.chars().count() > LINE - 60 {
                break;
            }
            l.push_str(if shown > 0 { ", " } else { "" });
            l.push_str(f);
            shown += 1;
        }
        if total > shown {
            l.push_str(&format!(" and {} more", total - shown));
        }
        if !outside.is_empty() {
            l.push_str(&format!("{}{} outside the project", if total > 0 { ", plus " } else { "" }, outside.len()));
        }
        l.push('.');
        lines.push(l);
    }
    if total > 0 || !outside.is_empty() || !ran.is_empty() {
        lines.push("Shell commands and subagents may have changed other files.".into());
    }
    if !ran.is_empty() {
        // The same command again and again is one entry, with how it went last.
        let mut last: Vec<(String, Outcome)> = vec![];
        for (n, o) in ran {
            last.retain(|(x, _)| *x != n);
            last.push((n, o));
        }
        let from = last.len().saturating_sub(SHOWN_COMMANDS);
        let list: Vec<String> = last[from..]
            .iter()
            .map(|(n, o)| match o {
                Outcome::Worked => format!("`{n}`"),
                Outcome::Failed => format!("`{n}` (failed)"),
                Outcome::Unclear => format!("`{n}` (result unclear)"),
                Outcome::Unfinished => format!("`{n}` (no result)"),
            })
            .collect();
        lines.push(format!("Last commands, without their arguments: {}.", list.join(", ")));
    }
    if let Some(a) = stuck {
        lines.push(match &a.did {
            Did::Edit(p) => match p.first().and_then(|p| relative(p, roots)) {
                Some(f) => format!("It stopped while editing {f}."),
                None => "It stopped while editing a file outside the project.".into(),
            },
            Did::Run(n) if !n.is_empty() => format!("It stopped while running `{}`.", n.join(" + ")),
            Did::Run(_) => "It stopped while running a command.".into(),
            Did::Other(t) => format!("It stopped while using {t}."),
        });
    }
    if r.cut {
        lines.push("The log is long, so only its last part was read; earlier unsaved work may be missing here.".into());
    }
    Some(Found { lines, files })
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.into();
    }
    s.chars().take(max - 1).collect::<String>() + "…"
}

/// A path inside the project, with forward slashes: from its Git root, so it reads the same in
/// another worktree or on another computer, else from the project's folder.
fn relative(p: &str, roots: &[PathBuf]) -> Option<String> {
    let path = Path::new(p);
    let rel = if path.is_absolute() {
        let real = path.ancestors().skip(1).find_map(|a| Some(crate::sys::canonicalize(a).ok()?.join(path.strip_prefix(a).ok()?)));
        [Some(path.to_path_buf()), real].into_iter().flatten().find_map(|f| {
            let root = roots.iter().filter(|r| f.starts_with(r)).min_by_key(|r| r.components().count())?;
            let git = f.ancestors().skip(1).take_while(|a| a.starts_with(root)).find(|a| a.join(".git").is_file());
            f.strip_prefix(git.unwrap_or(root)).ok().map(Path::to_path_buf)
        })?
    } else {
        path.to_path_buf()
    };
    let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
    let ok = !parts.is_empty() && !parts.iter().any(|x| x == "..") && !p.chars().any(char::is_control) && p.len() <= 1000;
    ok.then(|| parts.join("/"))
}

// ------------------------------------------------------------------ logs

fn read_log(client: &str, path: &Path, since: i64) -> Option<Log> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.take(TAIL).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let mut r = parse(client, &text, start > 0, since);
    (r.through > since).then(|| {
        if client == "codex" {
            finish_codex(&mut r);
        }
        r
    })
}

/// `partial`: the text starts in the middle of the log, so in the middle of a line.
fn parse(client: &str, text: &str, partial: bool, since: i64) -> Log {
    let mut r = Log::default();
    let mut first = true;
    for line in text.lines().skip(usize::from(partial)) {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let Some(at) = v["timestamp"].as_str().and_then(parse_time) else { continue };
        if first {
            r.cut = partial && at > since;
            first = false;
        }
        if at <= since {
            continue;
        }
        match client {
            "codex" => codex_line(&v, at, &mut r),
            c if journal::kept_for(c) => journal_line(&v, at, &mut r),
            _ => claude_line(&v, at, &mut r),
        }
    }
    r
}

/// One of our own notes. They are made once a tool finished, so nothing is ever unfinished.
fn journal_line(v: &Value, at: i64, r: &mut Log) {
    let list = |k: &str| v[k].as_array().map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect::<Vec<_>>());
    let did = match (list("files"), list("ran")) {
        (Some(files), _) => Did::Edit(files),
        (None, Some(names)) => Did::Run(names),
        _ => return,
    };
    let outcome = match v["result"].as_str() {
        Some("worked") => Outcome::Worked,
        Some("failed") => Outcome::Failed,
        _ => Outcome::Unclear,
    };
    r.through = r.through.max(at);
    r.acted = r.acted.max(at);
    r.actions.push(Action { id: String::new(), did, outcome, fine: Outcome::Worked });
}

fn claude_line(v: &Value, at: i64, r: &mut Log) {
    if !matches!(v["type"].as_str(), Some("user" | "assistant")) || v["isSidechain"] == true {
        return;
    }
    r.through = r.through.max(at);
    for part in v["message"]["content"].as_array().into_iter().flatten() {
        let str_of = |k: &str| part[k].as_str().unwrap_or("");
        match str_of("type") {
            "tool_use" => {
                r.acted = r.acted.max(at);
                if !r.ids.insert(str_of("id").into()) {
                    continue;
                }
                let input = &part["input"];
                let mut fine = Outcome::Worked;
                let did = match str_of("name") {
                    "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
                        let p = input["file_path"].as_str().or(input["notebook_path"].as_str());
                        Did::Edit(p.into_iter().map(String::from).collect())
                    }
                    "Bash" | "PowerShell" => {
                        let (names, clear) = named(input["command"].as_str().unwrap_or(""));
                        if !clear || input["run_in_background"] == true {
                            fine = Outcome::Unclear;
                        }
                        Did::Run(names)
                    }
                    other => Did::Other(tool_name(other)),
                };
                r.actions.push(Action { id: str_of("id").into(), did, outcome: Outcome::Unfinished, fine });
            }
            "tool_result" => {
                let id = str_of("tool_use_id");
                if let Some(a) = r.actions.iter_mut().rev().find(|a| a.id == id) {
                    r.acted = r.acted.max(at);
                    a.outcome = match (&a.did, part["is_error"] == true) {
                        (_, false) => a.fine,
                        // Any other error means it was refused, interrupted or timed out.
                        (Did::Run(_), true) if !exited(&part["content"]) => Outcome::Unclear,
                        _ => Outcome::Failed,
                    };
                }
            }
            _ => {}
        }
    }
}

/// Whether a shell error is the command's own: Claude Code starts those with "Exit code 1".
fn exited(content: &Value) -> bool {
    let text = content.as_str().or(content[0]["text"].as_str()).unwrap_or("");
    text.chars().take(40).collect::<String>().contains("xit code ")
}

/// Codex writes a structured item once something finished, and the model's own call before that.
fn codex_line(v: &Value, at: i64, r: &mut Log) {
    r.through = r.through.max(at);
    let p = &v["payload"];
    let str_of = |k: &str| p[k].as_str().unwrap_or("");
    match (v["type"].as_str().unwrap_or(""), str_of("type")) {
        ("event_msg", "item_completed") => {
            let item = &p["item"];
            let mut fine = Outcome::Worked;
            let did = match item["type"].as_str().unwrap_or("") {
                "FileChange" => {
                    let changes = item["changes"].as_object();
                    let moved = changes.into_iter().flatten().filter_map(|(_, c)| c["move_path"].as_str());
                    Did::Edit(changes.into_iter().flatten().map(|(k, _)| k.clone()).chain(moved.map(String::from)).collect())
                }
                "CommandExecution" => {
                    let words: Vec<&str> = item["command"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    // `bash -lc "<script>"`: the script is what was run.
                    let (names, clear) = argv_names(&words);
                    if !clear {
                        fine = Outcome::Unclear;
                    }
                    Did::Run(names)
                }
                _ => return,
            };
            let outcome = match item["status"].as_str() {
                Some("completed") => fine,
                Some("declined") => Outcome::Unclear,
                _ => Outcome::Failed,
            };
            // A declined change was never made.
            if outcome == Outcome::Unclear && matches!(did, Did::Edit(_)) {
                return;
            }
            r.acted = r.acted.max(at);
            r.actions.push(Action { id: String::new(), did, outcome, fine });
        }
        ("response_item", "custom_tool_call" | "function_call") => {
            r.actions.push(Action { id: str_of("call_id").into(), did: Did::Other(tool_name(str_of("name"))), outcome: Outcome::Unfinished, fine: Outcome::Worked });
            r.acted = r.acted.max(at);
        }
        // The turn is over, so nothing is still running.
        ("event_msg", "task_complete" | "turn_aborted") => {
            if r.actions.iter().any(|a| !a.id.is_empty()) {
                r.acted = r.acted.max(at);
            }
            r.actions.retain(|a| a.id.is_empty());
        }
        ("response_item", "custom_tool_call_output" | "function_call_output") => {
            let id = str_of("call_id");
            r.actions.retain(|a| a.id.is_empty() || a.id != id);
        }
        _ => {}
    }
}

/// A call whose items finished but that has no output of its own yet is still the last thing it did.
fn finish_codex(r: &mut Log) {
    let Some(i) = r.actions.iter().rposition(|a| !a.id.is_empty()) else { return };
    let mut open = r.actions.remove(i);
    r.actions.retain(|a| a.id.is_empty());
    if matches!(&open.did, Did::Other(t) if t == "exec" || t == "shell") {
        open.did = Did::Run(vec![]);
    }
    r.actions.push(open);
}

fn tool_name(s: &str) -> String {
    let t: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || "_-.".contains(*c)).take(60).collect();
    if t.is_empty() { "a tool".into() } else { t }
}

// ------------------------------------------------------------------ commands

/// Tools whose subcommand says what happened. Everything else (`curl`, `echo`, `psql`, a script
/// of the user's) is left out: its name alone says little, and the rest could be private.
const TOOLS: [&str; 52] = [
    "git", "gh", "npm", "npx", "pnpm", "yarn", "bun", "bunx", "deno", "node", "tsc", "eslint", "prettier", "vitest", "jest", "playwright",
    "vite", "next", "wrangler", "cargo", "rustc", "go", "python", "python3", "pytest", "pip", "pip3", "uv", "poetry", "ruff", "mypy", "tox",
    "make", "cmake", "ninja", "gradle", "gradlew", "mvn", "dotnet", "swift", "xcodebuild", "ruby", "rake", "bundle", "rspec", "php", "composer",
    "mix", "docker", "terraform", "kubectl", "flutter",
];
/// Looking changes nothing, and would crowd out the commands that did.
const LOOKS: [&str; 9] = ["status", "diff", "log", "show", "branch", "rev-parse", "ls-files", "blame", "grep"];
/// Options in front of the subcommand that take a value.
const VALUED: [&str; 7] = ["-C", "-c", "--prefix", "--cwd", "--dir", "--filter", "--manifest-path"];
/// Subcommands followed by a name worth keeping: `npm run build`, `docker compose up`.
const THEN: [&str; 4] = ["run", "compose", "exec", "pr"];

/// The commands in a shell line that are worth naming, without their arguments, and whether the
/// line's own result says how they went: `npm test | tail` and `npm test; echo done` always work.
pub(super) fn named(script: &str) -> (Vec<String>, bool) {
    let (commands, certain) = split(script);
    let (names, clear) = describe_commands(commands);
    (names, clear && certain)
}

fn argv_names(words: &[&str]) -> (Vec<String>, bool) {
    if let [program, option, script, ..] = words {
        let exe = program.rsplit(['/', '\\']).next().unwrap_or("").to_ascii_lowercase();
        let shell = exe.strip_suffix(".exe").unwrap_or(&exe);
        if (matches!(shell, "sh" | "bash" | "zsh" | "dash" | "fish") && option.starts_with('-') && option.ends_with('c'))
            || (matches!(shell, "pwsh" | "powershell") && option.eq_ignore_ascii_case("-command"))
            || (shell == "cmd" && option.eq_ignore_ascii_case("/c")) {
            return named(script);
        }
    }
    describe_commands(vec![(words.iter().map(|w| w.to_string()).collect(), false)])
}

fn describe_commands(commands: Vec<(Vec<String>, bool)>) -> (Vec<String>, bool) {
    let mut out: Vec<String> = vec![];
    let mut clear = true;
    let mut hidden = false;
    for (words, hides) in commands {
        // Something runs after a named command whatever that one returned.
        clear &= !hidden;
        // `KEY=value cmd`: the settings in front are not the command.
        let mut w = words.iter().skip_while(|w| w.contains('='));
        let Some(first) = w.next() else { continue };
        let tool = first.rsplit(['/', '\\']).next().unwrap_or("");
        let lower = tool.to_ascii_lowercase();
        let tool = if cfg!(windows) || [".cmd", ".bat", ".exe"].iter().any(|s| lower.ends_with(s)) { lower.as_str() } else { tool };
        let tool = tool.strip_suffix(".exe").or(tool.strip_suffix(".cmd")).or(tool.strip_suffix(".bat")).unwrap_or(tool);
        if !TOOLS.contains(&tool) {
            continue;
        }
        let mut name = tool.to_string();
        let mut sub = w.next();
        while let Some(flag) = sub {
            if VALUED.contains(&flag.as_str()) {
                sub = w.nth(1);
            } else if matches!(flag.as_str(), "--no-pager" | "--paginate") || flag.split_once('=').is_some_and(|(key, _)| VALUED.contains(&key)) {
                sub = w.next();
            } else {
                break;
            }
        }
        if tool.starts_with("python") && sub.is_some_and(|x| x == "-m") {
            sub = w.next();
        }
        if let Some(sub) = sub.filter(|x| plain(x)) {
            let mutation = sub == "branch" && w.clone().any(|x| matches!(x.as_str(), "-D" | "-d" | "-m" | "-M" | "--delete" | "--move") || !x.starts_with('-'));
            if tool == "git" && LOOKS.contains(&sub.as_str()) && !mutation {
                continue;
            }
            name = format!("{name} {sub}");
            if THEN.contains(&sub.as_str()) {
                if let Some(x) = w.next().filter(|x| plain(x)) {
                    name = format!("{name} {x}");
                }
            }
        }
        if !out.contains(&name) {
            out.push(name);
        }
        hidden = hides;
    }
    (out, clear)
}

/// A subcommand or script name: short, lower-case words. A key has digits, capitals or length.
fn plain(w: &str) -> bool {
    w.len() <= 24 && w.starts_with(|c: char| c.is_ascii_lowercase()) && w.chars().all(|c| c.is_ascii_lowercase() || c == '-' || c == ':')
}

/// The words of each command in a shell line. Quotes keep a word together, so text inside them
/// is never taken for a command. Stops at a heredoc: what follows is data. With each command:
/// whether what comes next hides its result, which only `&&` doesn't.
type Commands = Vec<(Vec<String>, bool)>;
fn split(script: &str) -> (Commands, bool) {
    let mut certain = true;
    let mut pipefail = false;
    let mut all: Vec<(Vec<String>, bool)> = vec![];
    let mut cmd: Vec<String> = vec![];
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut it = script.chars().peekable();
    let end_word = |word: &mut String, cmd: &mut Vec<String>| {
        if !word.is_empty() {
            cmd.push(std::mem::take(word));
        }
    };
    while let Some(ch) = it.next() {
        match (quote, ch) {
            (Some('"') | None, '\\') => {
                if let Some(n) = it.next() {
                    if n == '\n' {
                        continue;
                    }
                    // On Windows it is part of a path.
                    word.push('\\');
                    word.push(n);
                }
            }
            (Some(q), _) if ch == q => quote = None,
            // Marked, so a quoted word can't pass for a plain one.
            (Some(_), _) => word.push(ch),
            (None, '\'' | '"') => {
                quote = Some(ch);
                word.push('"');
            }
            (None, '<') if it.peek() == Some(&'<') => {
                it.next();
                if it.peek() != Some(&'<') {
                    break;
                }
                it.next();
                end_word(&mut word, &mut cmd);
            },
            (None, '#') if word.is_empty() => {
                while it.peek().is_some_and(|c| *c != '\n') {
                    it.next();
                }
            }
            // `2>&1` and `&> file` redirect; they don't end the command.
            (None, '&') if word.ends_with('>') || it.peek() == Some(&'>') => word.push(ch),
            (None, ';' | '|' | '&' | '\n' | '(' | ')' | '{' | '}' | '`') => {
                end_word(&mut word, &mut cmd);
                let twice = matches!(ch, '&' | '|') && it.peek() == Some(&ch);
                if twice {
                    it.next();
                }
                if cmd == ["set", "-o", "pipefail"] { pipefail = true; }
                if cmd == ["set", "+o", "pipefail"] { pipefail = false; }
                if (ch == '|' && twice) || (ch == '&' && !twice) {
                    // A short circuit may skip the next command. Background success means launch only.
                    certain = false;
                }
                let hides = !(ch == '&' && twice || ch == '|' && !twice && pipefail);
                match all.last_mut() {
                    // Between two commands the stronger one counts: `(a); b`.
                    Some(last) if cmd.is_empty() => last.1 |= hides && ch != '\n',
                    _ => all.push((std::mem::take(&mut cmd), hides)),
                }
            }
            (None, c) if c.is_whitespace() => end_word(&mut word, &mut cmd),
            (None, c) => word.push(c),
        }
    }
    end_word(&mut word, &mut cmd);
    all.push((cmd, false));
    all.retain(|(c, _)| !c.is_empty());
    (all, certain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_keep_their_name_and_never_their_arguments() {
        let n = |s: &str| named(s).0.join(", ");
        assert_eq!(n("cd web && npm run build -- --token=abc123"), "npm run build");
        assert_eq!(n("OPENAI_API_KEY=sk-live-123 python -m pytest tests/ -k login"), "python pytest");
        assert_eq!(n("git commit -m \"rotate key sk-live-123; npm publish\" && git push https://me:hunter2@host/x"), "git commit, git push");
        assert_eq!(n("curl -H 'Authorization: Bearer abc' https://x | node -e 'process.env.KEY'"), "node");
        assert_eq!(n("echo s3cret | docker login -u me --password-stdin"), "docker login");
        assert_eq!(n("git -C /Users/me/private-client status; git -C /Users/me/x push"), "git push");
        assert_eq!(n("cat > .env <<EOF\nnpm_token=abc\nnpm publish\nEOF"), "");
        assert_eq!(n("npm run hunter2"), "npm run", "a name with digits could be anything");
        assert_eq!(n("git AKIAIOSFODNN7EXAMPLE"), "git");
        assert_eq!(n("npx 'secret thing'"), "npx", "quoted text is never a subcommand");
        assert_eq!(n("mysql -phunter2; export TOKEN=abc; ./deploy.sh prod-password"), "");
        assert_eq!(n("# npm test with the prod key\ncargo test --workspace"), "cargo test");
        assert_eq!(n(r"C:\tools\npm.cmd test && C:\Python\python.exe manage.py"), "npm test, python");
        assert_eq!(n("./gradlew testDebugUnitTest"), "gradlew");
        assert_eq!(n("$(npm test) \"unclosed"), "npm test");
        assert_eq!(n(""), "");
    }

    #[test]
    fn a_line_that_hides_a_result_says_so() {
        let clear = |s: &str| named(s).1;
        for s in ["npm test", "cd web && npm test 2>&1", "npm test &> out.log", "npm run build && npm test\n", "echo a; npm test", "(npm test)", "set -o pipefail; npm test | tail -5", "ls | head"] {
            assert!(clear(s), "{s}");
        }
        for s in ["npm test | tail -5", "npm test; echo done", "npm test || true", "npm test & sleep 1", "npm test\necho done", "npm test 2>&1 | tail", "(npm test); echo done", "npm test | tail && npm run build"] {
            assert!(!clear(s), "{s}");
        }
        assert_eq!(named("npm test 2>&1").0, ["npm test"]);
    }

    #[test]
    fn only_the_end_of_a_long_log_is_read_and_it_says_so() {
        let line = |at: &str| json!({"type": "assistant", "timestamp": at, "message": {"content": [{"type": "tool_use", "id": "a", "name": "Edit", "input": {"file_path": "src/a.rs"}}]}}).to_string();
        let text = format!("half a line\n{}\n", line("2026-12-01T10:00:00Z"));
        let since = parse_time("2026-12-01T09:00:00Z").unwrap();
        assert!(parse("claude-code", &text, true, since).cut);
        assert!(!parse("claude-code", &text, true, parse_time("2026-12-01T10:00:00Z").unwrap()).cut, "what was read reaches back to the last save");
        assert!(!parse("claude-code", &line("2026-12-01T10:00:00Z"), false, since).cut);
    }
}

#[test]
fn recovery_commands() {
    assert_eq!(argv_names(&["echo","x; npm test"]).0, Vec::<String>::new());
    assert_eq!(argv_names(&["sh","-c","cargo test","label"]).0, ["cargo test"]);
    for cmd in ["echo pipefail; npm test | cat", "npm test &", "true || npm test"] {
        assert!(!named(cmd).1);
    }
    assert_eq!(named("git branch -D obsolete").0, ["git branch"]);
    assert!(named("git --no-pager diff").0.is_empty());
    assert_eq!(named("cat <<< text; cargo test").0, ["cargo test"]);
    assert_eq!(named("npm test && \\\n cargo test").0, ["npm test","cargo test"]);
    assert_eq!(named(r"C:\Tools\NPM.CMD --prefix=dir test").0, ["npm test"]);
    assert_ne!(super::state::safe("a.b"),super::state::safe("ab"));
    let usage = super::usage::for_hook("claude", &json!({"rate_limits":{"five_hour":{"used_percentage":89,"resets_at":1}}}), 2000).unwrap();
    assert!(usage.windows.is_empty());
}
