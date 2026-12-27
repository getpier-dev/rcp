//! rcp-antigravity: Antigravity adapter for RCP. No MCP involved.
//!
//!   rcp-antigravity hook         read one Antigravity hook event on stdin; restore memory into context
//!   rcp-antigravity checkpoint|recall|propose|complete ...
//!                    native bridge commands the agent runs in its shell to write back
//!   rcp-antigravity settings     print the hooks for ~/.gemini/config/hooks.json (prints only; installs nothing)

use rcp_core::adapter::{antigravity, command_line, dispatch, Shell, ANTIGRAVITY};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if dispatch(&ANTIGRAVITY, &args) {
        return;
    }
    match args.first().map(String::as_str) {
        Some("settings") => {
            println!("{}", serde_json::to_string_pretty(&antigravity::hooks_json(&command_line("hook", Shell::Native))).unwrap());
        }
        Some("--version") => println!("rcp-antigravity {}", env!("CARGO_PKG_VERSION")),
        _ => {
            eprintln!("usage: rcp-antigravity hook | checkpoint | recall | propose | complete | settings");
            std::process::exit(2);
        }
    }
}
