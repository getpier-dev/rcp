//! What an adapter must remember between two hook processes of one conversation: since when it has
//! unsaved edits and, for apps whose hooks don't say it themselves (Cursor, Antigravity, OpenCode), what
//! still has to be shown to the model and how far their log was read. It holds no prompt text and
//! no memory, only positions and times.
//!
//! The file stays locked while a hook runs, so hooks of one conversation that run at the same
//! time (Cursor's parallel tool calls) deliver a packet once.

use super::profile;
use crate::client::default_home;
use crate::sys;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A packet the model should get as soon as the app lets a hook add context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pending {
    /// Only if the rules changed since the last packet.
    Turn,
    /// A new session's first packet.
    Start,
    /// The session's first packet: it started before RCP could reach it.
    Resume,
    Compact,
    /// The user asked for a handoff: commitments are due. A full packet, so it covers the rest.
    Handoff,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Data {
    /// The conversation is in a bound project, and the model has had a full packet or one is waiting.
    pub greeted: bool,
    pub pending: Option<Pending>,
    /// The last Stop asked for a checkpoint, so the next one must not.
    pub nudged: bool,
    /// The model was told the runtime is unreachable.
    pub warned: bool,
    /// When the runtime last failed to answer (Unix ms).
    pub down_at: i64,
    /// Bytes of the app's log already read.
    pub offset: u64,
    /// Hash of the last prompt seen.
    pub prompt: Option<u64>,
    /// First edit since the last save we know of (Unix ms; 0: none).
    pub unsaved_since: i64,
    pub edited_at: i64,
    pub recent_edits: Vec<i64>,
    /// When the agent was last asked for a checkpoint.
    pub asked_at: i64,
}

impl Data {
    /// Queue a packet; a fuller one that is already waiting stays.
    pub fn queue(&mut self, p: Pending) {
        self.pending = self.pending.max(Some(p));
    }
}

pub struct State {
    file: Option<File>,
    pub d: Data,
}

/// After the runtime failed to answer, tool calls don't try again for this long.
pub const RETRY_MS: i64 = 30_000;

const KEEP: Duration = Duration::from_secs(60 * 24 * 3600);

impl State {
    /// The state of a conversation that already has one.
    pub fn existing(conversation: &str) -> Option<State> {
        path(conversation).exists().then(|| State::open(conversation))
    }

    /// Open and lock the state of one conversation. Without a usable file it still works for
    /// this one process.
    pub fn open(conversation: &str) -> State {
        let path = path(conversation);
        let dir = path.parent().unwrap();
        let _ = std::fs::create_dir_all(dir);
        if !path.exists() {
            prune(dir, KEEP);
        }
        let Ok(mut file) = sys::private(OpenOptions::new().read(true).write(true).create(true).truncate(false)).open(&path) else {
            return State { file: None, d: Data::default() };
        };
        let _ = file.lock();
        let mut text = String::new();
        let _ = file.read_to_string(&mut text);
        State { file: Some(file), d: serde_json::from_str(&text).unwrap_or_default() }
    }

    /// Returns false when it could not be saved.
    pub fn save(&mut self) -> bool {
        let Some(f) = self.file.as_mut() else { return false };
        let text = serde_json::to_string(&self.d).unwrap_or_default();
        f.seek(SeekFrom::Start(0)).and_then(|_| f.write_all(text.as_bytes())).and_then(|_| f.set_len(text.len() as u64)).is_ok()
    }
}

fn path(conversation: &str) -> PathBuf {
    default_home().join("hooks").join(profile().client).join(format!("{}.json", safe(conversation)))
}

/// A conversation's id as a file name.
pub(super) fn safe(conversation: &str) -> String {
    if !conversation.is_empty() && conversation.len() <= 128 && conversation.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')) {
        return conversation.to_string();
    }
    format!("id.{:016x}", crate::ids::fnv64(conversation.as_bytes()))
}

/// Forget conversations nobody touched for a while. One that comes back gets a full packet again.
pub(super) fn prune(dir: &Path, keep: Duration) {
    let now = SystemTime::now();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok()).is_some_and(|a| a > keep);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fuller_packet_is_never_replaced_by_a_smaller_one() {
        let mut d = Data::default();
        d.queue(Pending::Compact);
        d.queue(Pending::Turn);
        assert_eq!(d.pending, Some(Pending::Compact));
        d.queue(Pending::Handoff);
        assert_eq!(d.pending, Some(Pending::Handoff));
    }
}
