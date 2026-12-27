//! The login service and the commands on PATH, on Windows. Both are entries in the user's own
//! registry, so setup needs no administrator.

use super::{bin_dir, wait_ready, STOP, WATCHER_LOCK, WATCHER_SOCKET};
use crate::client::standard_home;
use crate::sys::{self, wide, Stream};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_EXPAND_SZ, REG_SZ, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
};
use windows_sys::Win32::System::Threading::CREATE_BREAKAWAY_FROM_JOB;
use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE};

/// What Windows starts at login.
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const NAME: &str = "RCP";
/// Windows ignores longer entries.
const RUN_MAX: usize = 260;

fn code(c: u32) -> io::Result<()> {
    if c == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(c as i32)) }
}

/// A text value of the user's, with its type and with `%NAME%` left as written.
fn reg_get(key: &str, name: &str) -> io::Result<Option<(String, u32)>> {
    let (key, name) = (wide(key), wide(name));
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let (mut kind, mut len) = (0, 0u32);
    // SAFETY: NUL-terminated names; the second call gets a buffer of the length it is told.
    unsafe {
        let c = RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), flags, &mut kind, std::ptr::null_mut(), &mut len);
        if c == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        code(c)?;
        let mut buf = vec![0u16; len as usize / 2 + 1];
        len = buf.len() as u32 * 2;
        code(RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), flags, &mut kind, buf.as_mut_ptr() as _, &mut len))?;
        let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        // Written back later, so it must come through whole.
        let text = String::from_utf16(&buf[..end]).map_err(io::Error::other)?;
        Ok(Some((text, kind)))
    }
}

fn reg_set(key: &str, name: &str, value: &str, kind: u32) -> io::Result<()> {
    let v = wide(value);
    // SAFETY: NUL-terminated strings; the length is the value's, in bytes, with its NUL.
    code(unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, wide(key).as_ptr(), wide(name).as_ptr(), kind, v.as_ptr() as _, v.len() as u32 * 2) })
}

fn reg_delete(key: &str, name: &str) -> io::Result<()> {
    // SAFETY: NUL-terminated names.
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(key).as_ptr(), wide(name).as_ptr()) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        c => code(c),
    }
}

/// Does a process hold this lock file?
fn held(lock: &Path) -> bool {
    OpenOptions::new().write(true).open(lock).is_ok_and(|f| f.try_lock().is_err())
}

/// End the rcpw of an earlier setup, and rcpd with it. False if an rcpd is still running, which
/// is then one somebody started by hand.
fn stop(home: &Path) -> bool {
    if let Ok(mut s) = Stream::connect(&home.join(WATCHER_SOCKET)) {
        let _ = writeln!(s, "{STOP}");
    }
    let busy = || held(&home.join(WATCHER_LOCK)) || held(&home.join("rcpd.lock"));
    for _ in 0..50 {
        if !busy() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Keep `rcpd` running for this user: rcpw, started now and by Windows at every login.
pub fn service(rcp_home: &Path, remove: bool) -> Result<String, String> {
    if remove {
        reg_delete(RUN, NAME).map_err(|e| format!("can't remove RCP from the programs that start at login: {e}"))?;
        return Ok(if stop(rcp_home) {
            "rcpd: stopped, and it no longer starts at login".into()
        } else {
            "rcpd: it no longer starts at login, but one is still running; end rcpd in Task Manager".into()
        });
    }
    let rcpw = bin_dir().join(sys::exe("rcpw"));
    if !rcpw.is_file() {
        return Err(format!("{} is missing; install RCP again", rcpw.display()));
    }
    let mut line = format!("\"{}\"", rcpw.display());
    if rcp_home != standard_home() {
        line.push_str(&format!(" --home \"{}\"", rcp_home.display()));
    }
    if line.len() > RUN_MAX {
        return Err(format!("the path to RCP is too long for Windows to start it at login: {line}"));
    }
    if !stop(rcp_home) {
        return Err("another rcpd is already running for this folder; end it (Ctrl+C where you started it, or rcpd in Task Manager) and run setup again".into());
    }
    reg_set(RUN, NAME, &line, REG_SZ).map_err(|e| format!("can't make rcpd start at login: {e}"))?;
    sys::private_dir(rcp_home).map_err(|e| e.to_string())?;
    sys::keep_pipes_to_ourselves();
    // A terminal or an agent may end everything it started when it closes, and it may also not
    // let anything leave.
    let start = |flags| {
        Command::new(&rcpw).arg("--home").arg(rcp_home).current_dir(rcp_home)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .creation_flags(flags).spawn()
    };
    start(CREATE_BREAKAWAY_FROM_JOB).or_else(|_| start(0)).map_err(|e| format!("can't start {}: {e}", rcpw.display()))?;
    wait_ready(rcp_home)?;
    Ok("rcpd: running now and at every login".into())
}

/// PATH with `ours` in it, or without. Everything else keeps its place and spelling. A folder with
/// an RCP installed elsewhere stays too, as it can hold other programs (`.cargo\bin` does); ours
/// goes in front of it.
fn new_path(old: &str, ours: &Path, remove: bool, other_rcp: impl Fn(&str) -> bool) -> String {
    let same = |d: &str| d.trim_end_matches('\\').eq_ignore_ascii_case(ours.to_string_lossy().trim_end_matches('\\'));
    let mut dirs: Vec<&str> = if old.is_empty() { vec![] } else { old.split(';').collect() };
    if remove {
        dirs.retain(|d| !same(d));
        return dirs.join(";");
    }
    let other = dirs.iter().position(|d| !d.is_empty() && !same(d) && other_rcp(d));
    let mine = dirs.iter().position(|d| same(d));
    if mine.is_some_and(|m| other.is_none_or(|o| m < o)) {
        return old.to_string();
    }
    dirs.retain(|d| !same(d));
    // Else at the end, before the empty part a closing `;` leaves, so that removal gives back the old text.
    let at = other.unwrap_or_else(|| dirs.iter().rposition(|d| !d.is_empty()).map_or(0, |i| i + 1));
    let ours = ours.to_string_lossy();
    dirs.insert(at, &ours);
    dirs.join(";")
}

/// Put the folder the programs are in on the user's PATH, so `rcp` works in any new terminal.
/// Links would need administrator rights or developer mode.
pub fn link_bins(remove: bool) -> Result<String, String> {
    let dir = bin_dir();
    let fail = |e: io::Error| format!("can't change your PATH: {e}");
    let (old, kind) = reg_get("Environment", "Path").map_err(fail)?.unwrap_or((String::new(), REG_EXPAND_SZ));
    let other_rcp = |d: &str| Path::new(d).join("rcpd.exe").is_file() && Path::new(d).join("rcp.exe").is_file();
    let new = new_path(&old, &dir, remove, other_rcp);
    if new == old {
        return Ok(if remove { format!("commands: {} isn't on your PATH", dir.display()) } else { format!("commands: {} is already on your PATH", dir.display()) });
    }
    reg_set("Environment", "Path", &new, kind).map_err(fail)?;
    // Without this, new terminals keep the old PATH until the next login.
    let what = wide("Environment");
    // SAFETY: the text outlives the call, which waits at most a second per hung window.
    unsafe { SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, what.as_ptr() as isize, SMTO_ABORTIFHUNG, 1000, std::ptr::null_mut()) };
    Ok(if remove { format!("commands: took {} off your PATH", dir.display()) } else { format!("commands: added {} to your PATH; open a new terminal to use them", dir.display()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_keeps_what_is_not_ours() {
        let ours = Path::new(r"C:\rcp\bin");
        let add = |old: &str| new_path(old, ours, false, |d| d == r"D:\old\rcp");
        assert_eq!(add(""), r"C:\rcp\bin");
        assert_eq!(add(r"%USERPROFILE%\x;C:\y;"), r"%USERPROFILE%\x;C:\y;C:\rcp\bin;");
        assert_eq!(add(r"C:\y;D:\old\rcp;C:\z"), r"C:\y;C:\rcp\bin;D:\old\rcp;C:\z", "the other folder stays");
        assert_eq!(add(r"D:\old\rcp;C:\y;C:\rcp\bin"), r"C:\rcp\bin;D:\old\rcp;C:\y", "ours moves in front");
        assert_eq!(add(r"C:\rcp\bin;D:\old\rcp"), r"C:\rcp\bin;D:\old\rcp");
        assert_eq!(add(r"c:\RCP\bin\;C:\y"), r"c:\RCP\bin\;C:\y");
        assert_eq!(new_path(r"C:\y;C:\rcp\bin;;C:\z", ours, true, |_| true), r"C:\y;;C:\z");
        for old in ["", r"C:\y", r"C:\y;", r"%A%\x;;C:\z", r"C:\y;D:\old\rcp;"] {
            assert_eq!(new_path(&add(old), ours, true, |_| false), old, "removal gives it back");
        }
    }
}
