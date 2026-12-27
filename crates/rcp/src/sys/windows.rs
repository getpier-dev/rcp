use socket2::{Domain, SockAddr, Socket, Type};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SetNamedSecurityInfoW, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorDacl, GetTokenInformation, TokenUser, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSID, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{GetShortPathNameW, ReplaceFileW};
use windows_sys::Win32::System::Console::{
    GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_ECHO_INPUT, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// The profile folder. Git Bash sets HOME, PowerShell and the login service don't, and all of
/// them have to find the same runtime, so HOME doesn't count here.
pub fn user_home() -> Option<PathBuf> {
    std::env::home_dir()
}

pub fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn check_code(code: u32) -> io::Result<()> {
    if code == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
}

/// Memory Windows handed us, freed with LocalFree.
struct Local(*mut core::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the pointer came from an API that documents LocalFree.
        unsafe { LocalFree(self.0 as _) };
    }
}

/// Nothing to do: files take the access list of the private folder they are created in.
pub fn private_by_default() {}

/// See `private_by_default`. Files elsewhere are as private as their folder.
pub fn private(o: &mut OpenOptions) -> &mut OpenOptions {
    o
}

fn sid_text(sid: PSID) -> io::Result<String> {
    let mut p: *mut u16 = null_mut();
    // SAFETY: `sid` is valid for the call; the text is NUL-terminated and freed by `Local`.
    unsafe {
        check(ConvertSidToStringSidW(sid, &mut p))?;
        let _free = Local(p as _);
        let len = (0..).take_while(|i| *p.add(*i) != 0).count();
        Ok(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)))
    }
}

/// The user this process runs as, as text ("S-1-5-21-…").
fn my_sid() -> io::Result<String> {
    // SAFETY: valid out-pointers; the buffer is aligned for TOKEN_USER and as long as we say.
    unsafe {
        let mut token: HANDLE = null_mut();
        check(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token))?;
        let mut buf = [0u64; 32];
        let mut len = 0;
        let got = check(GetTokenInformation(token, TokenUser, buf.as_mut_ptr() as _, std::mem::size_of_val(&buf) as u32, &mut len));
        CloseHandle(token);
        got?;
        sid_text((*(buf.as_ptr() as *const TOKEN_USER)).User.Sid)
    }
}

fn owner(path: &[u16]) -> io::Result<String> {
    let mut sid: PSID = null_mut();
    let mut sd = null_mut();
    // SAFETY: `path` is NUL-terminated; `sid` points into `sd`, which lives until the end.
    unsafe {
        check_code(GetNamedSecurityInfoW(path.as_ptr(), SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION, &mut sid, null_mut(), null_mut(), null_mut(), &mut sd))?;
        let _free = Local(sd);
        sid_text(sid)
    }
}

/// Create the folder if needed and close it, with everything in it, to other users. SYSTEM and
/// administrators keep access, as they could take it anyway.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let me = my_sid()?;
    let path = wide(dir);
    // Its owner could open it up again, so it can't be a folder someone else prepared.
    let owner = owner(&path)?;
    if owner != me && owner != "S-1-5-32-544" && owner != "S-1-5-18" {
        return Err(io::Error::other(format!("{} belongs to another user", dir.display())));
    }
    // Protected: nothing is inherited from above. Files and folders inside inherit this.
    let sddl = wide(format!("D:P(A;OICI;FA;;;{me})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"));
    let mut sd = null_mut();
    // SAFETY: NUL-terminated strings and valid out-pointers; `acl` points into `sd`.
    unsafe {
        check(ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut sd, null_mut()))?;
        let _free = Local(sd);
        let (mut present, mut acl, mut defaulted) = (0, null_mut(), 0);
        check(GetSecurityDescriptorDacl(sd, &mut present, &mut acl, &mut defaulted))?;
        check_code(SetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            acl,
            null(),
        ))
    }
}

/// Put `new` in place of `old`, keeping the access list `old` had.
pub fn replace_file(new: &Path, old: &Path) -> io::Result<()> {
    if !old.exists() {
        return std::fs::rename(new, old);
    }
    // SAFETY: NUL-terminated paths; the other arguments are optional.
    check(unsafe { ReplaceFileW(wide(old).as_ptr(), wide(new).as_ptr(), null(), 0, null(), null()) })
}

/// A Unix socket, which Windows has had since Windows 10 1803. std doesn't offer it yet.
pub struct Stream(Arc<Socket>);

fn address(p: &Path) -> io::Result<SockAddr> {
    SockAddr::unix(super::plain(p.to_path_buf()))
}

impl Stream {
    pub fn connect(p: &Path) -> io::Result<Stream> {
        let s = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        s.connect(&address(p)?)?;
        Ok(Stream(Arc::new(s)))
    }
    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(t)
    }
    pub fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(t)
    }
    pub fn try_clone(&self) -> io::Result<Stream> {
        Ok(Stream(self.0.clone()))
    }
    #[cfg(test)]
    pub fn pair() -> io::Result<(Stream, Stream)> {
        let p = std::env::temp_dir().join(crate::ids::new_id("s"));
        let l = Listener::bind(&p)?;
        let a = Stream::connect(&p)?;
        let b = l.accept()?.0;
        std::fs::remove_file(&p)?;
        Ok((a, b))
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0).write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Listener(Socket);

impl Listener {
    fn bind(p: &Path) -> io::Result<Listener> {
        let s = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        s.bind(&address(p)?)?;
        s.listen(128)?;
        Ok(Listener(s))
    }
    pub fn accept(&self) -> io::Result<(Stream, SockAddr)> {
        self.0.accept().map(|(s, a)| (Stream(Arc::new(s)), a))
    }
}

/// Listen where only this user can connect. That comes from the private folder, so a socket
/// anywhere else is refused.
pub fn listen(socket: &Path, home: &Path) -> io::Result<Listener> {
    let dir = socket.parent().map(super::canonicalize).transpose()?;
    if dir != Some(super::canonicalize(home)?) {
        return Err(io::Error::other(format!("on Windows the socket has to be directly in {}", home.display())));
    }
    Listener::bind(socket)
}

/// Windows checked the socket's access list before the connection got here.
pub fn same_user(_: &Stream) -> bool {
    true
}

/// Did an agent's command sandbox refuse the connection? (ERROR_ACCESS_DENIED, WSAEACCES)
pub fn sandbox_blocked(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(5 | 10013))
}

pub fn random_bytes(buf: &mut [u8]) {
    // SAFETY: writes exactly `buf.len()` bytes.
    let status = unsafe { BCryptGenRandom(null_mut(), buf.as_mut_ptr(), buf.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    assert!(status == 0, "no random bytes from the system");
}

/// While it lives, the console doesn't show what is typed.
pub struct Hidden(HANDLE, u32);

impl Hidden {
    /// None when stdin isn't a console.
    pub fn start() -> Option<Hidden> {
        let mut mode = 0;
        // SAFETY: stdin's handle, and a valid out-pointer.
        unsafe {
            let h = GetStdHandle(STD_INPUT_HANDLE);
            if GetConsoleMode(h, &mut mode) == 0 || SetConsoleMode(h, mode & !ENABLE_ECHO_INPUT) == 0 {
                return None;
            }
            Some(Hidden(h, mode))
        }
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        unsafe { SetConsoleMode(self.0, self.1) };
    }
}

/// Keep this process's own pipes out of what it starts: a program that stays running would
/// otherwise hold them open, and whoever reads our output would wait for it forever.
pub fn keep_pipes_to_ourselves() {
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: only clears a flag; an invalid handle is refused.
        unsafe { SetHandleInformation(GetStdHandle(id), HANDLE_FLAG_INHERIT, 0) };
    }
}

/// A path the way it can go into a command line of any shell without quotes. One with spaces
/// becomes its short name (`C:\Users\JANEDO~1`); on a drive without short names it stays as is.
/// The last part keeps its name if it can: setup knows its own hooks by it.
pub fn unquoted(p: &Path) -> PathBuf {
    if is_unquoted(p) {
        return p.to_path_buf();
    }
    if let (Some(dir), Some(name)) = (p.parent(), p.file_name()) {
        if is_unquoted(Path::new(name)) {
            return unquoted(dir).join(name);
        }
    }
    let long = wide(p);
    let mut buf = vec![0u16; 1024];
    // SAFETY: NUL-terminated input and a buffer of the length we pass.
    let n = unsafe { GetShortPathNameW(long.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return p.to_path_buf();
    }
    PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))
}

pub fn is_unquoted(p: &Path) -> bool {
    p.to_str().is_some_and(|s| s.chars().all(|c| c.is_alphanumeric() || matches!(c, '\\' | '/' | ':' | '.' | '-' | '_' | '~')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_keeps_its_name_in_a_folder_with_a_space() {
        let dir = std::env::temp_dir().join(crate::ids::new_id("rcp x"));
        std::fs::create_dir_all(&dir).unwrap();
        let p = unquoted(&dir.join("rcp-antigravity.exe"));
        assert!(p.ends_with("rcp-antigravity.exe"), "{}", p.display());
        std::fs::remove_dir(&dir).unwrap();
    }
}
