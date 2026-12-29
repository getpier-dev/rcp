//! rcp-opencode: OpenCode adapter for RCP. No MCP involved.
//!
//!   rcp-opencode hook         read one event from RCP's OpenCode plugin on stdin; answer in JSON
//!   rcp-opencode checkpoint|recall|propose|complete ...
//!                    native bridge commands the agent runs in its shell to write back
//!   rcp-opencode settings     print the plugin for ~/.config/opencode/plugins/rcp.js (prints only; installs nothing)

use rcp_core::adapter::{dispatch, opencode, OPENCODE};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if dispatch(&OPENCODE, &args) {
        return;
    }
    match args.first().map(String::as_str) {
        Some("settings") => print!("{}", opencode::plugin()),
        Some("--version") => println!("rcp-opencode {}", env!("CARGO_PKG_VERSION")),
        _ => {
            eprintln!("usage: rcp-opencode hook | checkpoint | recall | propose | complete | settings");
            std::process::exit(2);
        }
    }
}
