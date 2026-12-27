use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub use std::os::unix::net::{UnixListener as Listener, UnixStream as Stream};

pub fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Files this process creates from here on are the user's only.
pub fn private_by_default() {
    // SAFETY: umask is process-wide and only tightens permissions.
    unsafe { libc::umask(0o077) };
}

/// A new file only the user can read.
pub fn private(o: &mut OpenOptions) -> &mut OpenOptions {
    o.mode(0o600)
}

/// Create the folder if needed and close it to everyone else.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Put `new` in place of `old`, keeping the permissions `old` had.
pub fn replace_file(new: &Path, old: &Path) -> io::Result<()> {
    if let Ok(m) = fs::metadata(old) {
        fs::set_permissions(new, m.permissions())?;
    }
    fs::rename(new, old)
}

/// Listen where only this user can connect. `_home` is the runtime's private folder.
pub fn listen(socket: &Path, _home: &Path) -> io::Result<Listener> {
    let l = Listener::bind(socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

/// Is the other end this user?
pub fn same_user(s: &Stream) -> bool {
    peer_uid(s) == Some(unsafe { libc::geteuid() })
}

fn peer_uid(s: &Stream) -> Option<u32> {
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: valid fd and out-pointers.
        let rc = unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) };
        if rc == 0 { Some(uid) } else { None }
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: valid fd and correctly sized out-buffer.
        let rc = unsafe {
            libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred as *mut _ as *mut libc::c_void, &mut len)
        };
        if rc == 0 { Some(cred.uid) } else { None }
    }
}

/// Did an agent's command sandbox refuse the connection?
pub fn sandbox_blocked(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::EPERM)
}

pub fn random_bytes(buf: &mut [u8]) {
    for chunk in buf.chunks_mut(256) {
        let p = chunk.as_mut_ptr() as *mut libc::c_void;
        // SAFETY: both write at most 256 bytes into a valid buffer.
        // The libc crate has no getentropy for musl, which the Linux releases use.
        #[cfg(target_os = "linux")]
        let ok = loop {
            let n = unsafe { libc::getrandom(p, chunk.len(), 0) };
            if n >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break n == chunk.len() as libc::ssize_t;
            }
        };
        #[cfg(not(target_os = "linux"))]
        let ok = unsafe { libc::getentropy(p, chunk.len()) } == 0;
        assert!(ok, "no random bytes from the system");
    }
}

/// While it lives, the terminal doesn't show what is typed.
pub struct Hidden(libc::termios);

impl Hidden {
    /// None when stdin isn't a terminal.
    pub fn start() -> Option<Hidden> {
        // SAFETY: termios is plain data; we only flip ECHO on stdin and restore it.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::isatty(0) } != 1 || unsafe { libc::tcgetattr(0, &mut t) } != 0 {
            return None;
        }
        let mut quiet = t;
        quiet.c_lflag &= !libc::ECHO;
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &quiet) };
        Some(Hidden(t))
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.0) };
    }
}
