//! rcp-cursor: Cursor adapter for RCP. No MCP involved.
//!
//!   rcp-cursor hook         read one Cursor hook event on stdin; restore memory into context
//!   rcp-cursor checkpoint|recall|propose|complete ...
//!                    native bridge commands the agent runs in its shell to write back
//!   rcp-cursor settings     print the hooks for ~/.cursor/hooks.json (prints only; installs nothing)

use rcp_core::adapter::{cursor, dispatch, exe_and_home, CURSOR};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if dispatch(&CURSOR, &args) {
        return;
    }
    match args.first().map(String::as_str) {
        Some("settings") => {
            let (exe, home) = exe_and_home();
            println!("{}", serde_json::to_string_pretty(&cursor::hooks_json(&format!("RCP_HOME='{home}' '{exe}' hook"))).unwrap());
        }
        Some("--version") => println!("rcp-cursor {}", env!("CARGO_PKG_VERSION")),
        _ => {
            eprintln!("usage: rcp-cursor hook | checkpoint | recall | propose | complete | settings");
            std::process::exit(2);
        }
    }
}
