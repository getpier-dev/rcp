//! What differs between Unix and Windows: private files and folders, the local socket, random
//! bytes, hidden input and paths. Everything else in the crate is written once.
//!
//! Who may reach the runtime: on Unix the 0600 socket in a 0700 folder and the peer's uid. On
//! Windows the socket is a file too, and Windows checks its access list on connect. `private_dir`
//! gives the folder a list with only this user, SYSTEM and administrators, and everything
//! created in it, the socket included, inherits that.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

use std::path::{Path, PathBuf};

/// The file name of one of RCP's programs.
pub fn exe(bin: &str) -> String {
    format!("{bin}{}", std::env::consts::EXE_SUFFIX)
}

/// Like `std::fs::canonicalize`, without the `\\?\` prefix Windows puts in front: apps, shells
/// and the socket don't take it, and people shouldn't have to read it.
pub fn canonicalize(p: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(p).map(plain)
}

fn plain(p: PathBuf) -> PathBuf {
    if cfg!(windows) {
        if let Some(rest) = p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
            if let Some(share) = rest.strip_prefix(r"UNC\") {
                return PathBuf::from(format!(r"\\{share}"));
            }
            if rest.as_bytes().get(1) == Some(&b':') {
                return PathBuf::from(rest);
            }
        }
    }
    p
}
