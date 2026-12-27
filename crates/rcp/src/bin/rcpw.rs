//! rcpw: keeps rcpd running on Windows, without a console window.
//!
//!   rcpw [--home DIR]
//!
//! `rcp setup service` starts it now and at every login. It starts the rcpd beside it, writes
//! its output to <home>/rcpd.log and starts it again when it ends. macOS and Linux have
//! launchd and systemd for this.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("rcpw is for Windows; on this system `rcp setup service` keeps rcpd running");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    if let Err(e) = windows::run() {
        // There is no console to print to.
        let _ = std::fs::write(windows::home().join("rcpw-error.log"), format!("{e}\n"));
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod windows {
    use rcp_core::client::default_home;
    use rcp_core::setup::{STOP, WATCHER_LOCK, WATCHER_SOCKET};
    use rcp_core::sys;
    use std::fs::OpenOptions;
    use std::io::{self, BufRead, BufReader};
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    pub fn home() -> PathBuf {
        let mut args = std::env::args_os().skip(1);
        match (args.next(), args.next()) {
            (Some(k), Some(h)) if k == "--home" => h.into(),
            _ => default_home(),
        }
    }

    pub fn run() -> io::Result<()> {
        let home = home();
        sys::private_dir(&home)?;
        let lock = OpenOptions::new().create(true).truncate(false).write(true).open(home.join(WATCHER_LOCK))?;
        if lock.try_lock().is_err() {
            return Ok(()); // one is running already
        }
        let socket = home.join(WATCHER_SOCKET);
        let _ = std::fs::remove_file(&socket);
        let listener = sys::listen(&socket, &home)?;
        std::thread::spawn(move || loop {
            let Ok((s, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
            let mut line = String::new();
            let _ = BufReader::new(s).read_line(&mut line);
            if line.trim() == STOP {
                std::process::exit(0); // rcpd goes with us
            }
        });

        let job = Job::new()?;
        let rcpd = std::env::current_exe()?.with_file_name(sys::exe("rcpd"));
        let mut wait = Duration::from_secs(1);
        loop {
            let log = OpenOptions::new().create(true).append(true).open(home.join("rcpd.log"))?;
            let began = Instant::now();
            let mut child = Command::new(&rcpd)
                .arg("--home")
                .arg(&home)
                // Windows keeps a running program's folder from being deleted.
                .current_dir(&home)
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log)
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()?;
            job.add(&child)?;
            child.wait()?;
            // One that keeps failing, say because another rcpd runs, is tried ever less often.
            wait = if began.elapsed() > Duration::from_secs(30) { Duration::from_secs(1) } else { (wait * 2).min(Duration::from_secs(60)) };
            std::thread::sleep(wait);
        }
    }

    /// Windows ends everything in the job when its last handle closes, which happens when this
    /// process ends in any way. So rcpd never stays behind on its own.
    struct Job(HANDLE);

    impl Job {
        fn new() -> io::Result<Job> {
            // SAFETY: no name or attributes; the struct is plain data of the size we pass.
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let size = std::mem::size_of_val(&info) as u32;
                if SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as _, size) == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Job(job))
            }
        }

        fn add(&self, child: &Child) -> io::Result<()> {
            // SAFETY: both handles are open.
            if unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle() as HANDLE) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}
