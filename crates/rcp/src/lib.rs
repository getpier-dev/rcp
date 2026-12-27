//! Reference implementation of RCP, the Remember Context Protocol.
//!
//! The wire contract lives in `SPEC.md`; this crate is one implementation of it.
//! Storage (`store`) is private to the runtime: other implementations may use a
//! different database as long as they honour the wire semantics.

pub mod adapter;
pub mod client;
pub mod error;
pub mod ids;
pub mod render;
pub mod server;
pub mod setup;
pub mod sink;
mod snapshot;
pub mod store;
pub mod sys;
pub mod time;

pub use error::RpcError;

/// Wire protocol version implemented here.
pub const PROTOCOL_VERSION: &str = "0.1";

/// Lifecycle events a recall can be made for. Commitments trigger on exactly one of these.
pub const EVENTS: &[&str] = &[
    "session.start",
    "session.resume",
    "session.compact",
    "session.clear",
    "subagent.start",
    "turn",
    "handoff",
    "session.end",
];
