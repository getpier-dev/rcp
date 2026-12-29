//! rcp-codex: Codex CLI adapter for RCP. No MCP involved.
//!
//!   rcp-codex hook         read one Codex hook event on stdin; restore memory into context
//!   rcp-codex checkpoint|recall|propose|complete ...
//!                          native bridge commands the agent runs in its shell to write back
//!   rcp-codex settings     print hooks.json content and the equivalent one-run `-c` flags
//!                          (prints only; installs nothing, trusts nothing)
//!
//! Codex requires hooks to be reviewed and trusted (`/hooks`) unless they are managed
//! or the run passes `--dangerously-bypass-hook-trust`. This binary never changes that.

use rcp_core::adapter::{add_tool_hook, command_line, dispatch, exe_and_home, hooks_json, Shell, CODEX};

/// Codex's names for the tools that edit files and run commands.
const TOOLS: &str = "apply_patch|Bash";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if dispatch(&CODEX, &args) {
        return;
    }
    match args.first().map(String::as_str) {
        Some("settings") => {
            let (exe, home) = exe_and_home();
            let mut hooks = hooks_json(&command_line("hook", Shell::Any), &[]);
            add_tool_hook(&mut hooks, TOOLS);
            if cfg!(windows) {
                // Codex runs hooks in the user's shell there, PowerShell or cmd.
                for group in hooks["hooks"].as_object_mut().unwrap().values_mut() {
                    group[0]["hooks"][0]["commandWindows"] = command_line("hook", Shell::Native).into();
                }
            }
            println!("# hooks.json for $CODEX_HOME/hooks.json or <repo>/.codex/hooks.json; review and trust with /hooks");
            println!("{}", serde_json::to_string_pretty(&hooks).unwrap());
            if cfg!(windows) {
                return;
            }
            println!("\n# or, for a single run, these codex flags (paths must not contain spaces or quotes):");
            let cmd1 = format!("env RCP_HOME={home} {exe} hook");
            for ev in ["SessionStart", "UserPromptSubmit", "SubagentStart", "SubagentStop", "PreCompact", "PostCompact", "Stop", "SessionEnd"] {
                println!("-c 'hooks.{ev}=[{{hooks=[{{type=\"command\",command=\"{cmd1}\",timeout=10}}]}}]' \\");
            }
            println!("-c 'hooks.PostToolUse=[{{matcher=\"{TOOLS}\",hooks=[{{type=\"command\",command=\"{cmd1}\",timeout=10}}]}}]' \\");
            let sock = rcp_core::client::socket_path(std::path::Path::new(&home));
            println!(
                "\n# Codex's sandbox blocks Unix sockets, so the model's `rcp-codex checkpoint` cannot reach RCP by default.\n\
                 # This permission profile is workspace-write plus that ONE socket. The network proxy with no allowed\n\
                 # domains keeps the internet blocked (without it, network.enabled=true would open outbound access).\n\
                 # Do not combine with sandbox_mode / --sandbox: those override default_permissions.\n\
                 default_permissions = \"rcp\"\n\n[features]\nnetwork_proxy = true\n\n[permissions.rcp]\nextends = \":workspace\"\n\n\
                 [permissions.rcp.network]\nenabled = true\n\n[permissions.rcp.network.unix_sockets]\n\"{}\" = \"allow\"",
                sock.display()
            );
        }
        Some("--version") => println!("rcp-codex {}", env!("CARGO_PKG_VERSION")),
        _ => {
            eprintln!("usage: rcp-codex hook | checkpoint | recall | propose | complete | settings");
            std::process::exit(2);
        }
    }
}
