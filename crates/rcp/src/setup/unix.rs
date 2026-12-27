//! The login service and the commands on PATH, on macOS and Linux.

use super::{bin_dir, home, wait_ready, BINS};
use std::path::Path;
use std::process::Command;

const LABEL: &str = "dev.getpier.rcpd";

fn plist(rcpd: &Path, home: &Path) -> String {
    let xml = |p: &Path| p.display().to_string().replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let log = home.join("rcpd.log");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key><array><string>{}</string><string>--home</string><string>{}</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{}</string>
  <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
        xml(rcpd),
        xml(home),
        xml(&log),
        xml(&log)
    )
}

fn unit(rcpd: &Path, home: &Path) -> String {
    // systemd reads % as a specifier and \ and " as quoting.
    let esc = |p: &Path| p.display().to_string().replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%");
    format!(
        "[Unit]\nDescription=RCP runtime (Remember Context Protocol)\n\n[Service]\nExecStart=\"{}\" --home \"{}\"\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n",
        esc(rcpd),
        esc(home)
    )
}

fn run(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd).args(args).status().is_ok_and(|s| s.success())
}

/// Keep `rcpd` running for this user: a LaunchAgent on macOS, a systemd user unit on Linux.
pub fn service(rcp_home: &Path, remove: bool) -> Result<String, String> {
    let rcpd = bin_dir().join("rcpd");
    if cfg!(target_os = "macos") {
        let path = home().join("Library/LaunchAgents").join(format!("{LABEL}.plist"));
        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{uid}");
        let _ = Command::new("launchctl").args(["bootout", &format!("{domain}/{LABEL}")]).output();
        if remove {
            let _ = std::fs::remove_file(&path);
            return Ok("rcpd: stopped, and it no longer starts at login".into());
        }
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(rcp_home).map_err(|e| e.to_string())?;
        std::fs::write(&path, plist(&rcpd, rcp_home)).map_err(|e| e.to_string())?;
        // An rcpd that was running takes a moment to stop, and launchd refuses a second one until then.
        let start = || Command::new("launchctl").args(["bootstrap", &domain, &path.to_string_lossy()]).output().is_ok_and(|o| o.status.success());
        let started = (0..40).any(|i| {
            if i > 0 {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            start()
        });
        if !started {
            return Err(format!("launchctl couldn't start {}; try `launchctl bootstrap {domain} {}`", LABEL, path.display()));
        }
        wait_ready(rcp_home)?;
        Ok(format!("rcpd: running now and at every login ({})", path.display()))
    } else {
        let path = home().join(".config/systemd/user/rcpd.service");
        if remove {
            let _ = run("systemctl", &["--user", "disable", "--now", "rcpd.service"]);
            let _ = std::fs::remove_file(&path);
            return Ok("rcpd: stopped and disabled".into());
        }
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(&path, unit(&rcpd, rcp_home)).map_err(|e| e.to_string())?;
        // `restart`, since one from before an update may be running; it also starts a stopped one.
        if !(run("systemctl", &["--user", "daemon-reload"])
            && run("systemctl", &["--user", "enable", "rcpd.service"])
            && run("systemctl", &["--user", "restart", "rcpd.service"]))
        {
            return Err(format!("systemd didn't start it; the unit is at {}. Without systemd, run rcpd yourself.", path.display()));
        }
        wait_ready(rcp_home)?;
        Ok(format!("rcpd: running now and at every login ({})", path.display()))
    }
}

/// Did an RCP installed elsewhere make this link? Its binaries sit together, so rcpd is next to
/// what the link points at. A link into a source build that's gone counts too.
fn older_link(target: &Path, bin: &str) -> bool {
    let Some(dir) = target.parent() else { return false };
    target.ends_with(bin) && (dir.join("rcpd").exists() || (!target.exists() && dir.ends_with("target/release")))
}

/// Link the binaries into ~/.local/bin, so `rcp` works in any terminal. Links from an RCP
/// installed elsewhere move to this one; anything else in the way is left alone.
pub fn link_bins(remove: bool) -> Result<String, String> {
    let dir = home().join(".local/bin");
    let src = bin_dir();
    let mut done = vec![];
    for b in BINS {
        let to = dir.join(b);
        let from = src.join(b);
        let mine = std::fs::read_link(&to).is_ok_and(|t| t == from);
        if remove {
            if mine {
                std::fs::remove_file(&to).map_err(|e| e.to_string())?;
                done.push(b);
            }
            continue;
        }
        if !from.exists() || mine {
            continue;
        }
        if std::fs::read_link(&to).is_ok_and(|t| older_link(&dir.join(t), b)) {
            std::fs::remove_file(&to).map_err(|e| e.to_string())?;
        } else if to.symlink_metadata().is_ok() {
            return Err(format!("{} already exists and isn't RCP's; remove it or put {} on your PATH", to.display(), src.display()));
        }
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(&from, &to).map_err(|e| e.to_string())?;
        done.push(b);
    }
    let on_path = std::env::var("PATH").unwrap_or_default().split(':').any(|p| Path::new(p) == dir);
    let verb = if remove { "unlinked" } else { "linked" };
    let mut msg = if done.is_empty() { format!("commands: already in {}", dir.display()) } else { format!("commands: {verb} {} in {}", done.join(", "), dir.display()) };
    if !remove && !on_path {
        msg.push_str(". Add it to your PATH: echo 'export PATH=\"$HOME/.local/bin:$PATH\"' >> ~/.zshrc");
    }
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_from_another_rcp_are_recognised() {
        let d = std::env::temp_dir().join(crate::ids::new_id("setup"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("rcpd"), "").unwrap();
        std::fs::write(d.join("rcp"), "").unwrap();
        assert!(older_link(&d.join("rcp"), "rcp"));
        assert!(older_link(Path::new("/gone/rcp/target/release/rcp"), "rcp"));
        assert!(!older_link(Path::new("/gone/bin/rcp"), "rcp"));
        assert!(!older_link(&d.join("rcpd"), "rcp"));
        std::fs::remove_file(d.join("rcpd")).unwrap();
        assert!(!older_link(&d.join("rcp"), "rcp"), "some other tool called rcp");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn service_files_escape_the_paths() {
        let p = plist(Path::new("/A & B/<x>/rcpd"), Path::new("/h"));
        assert!(p.contains("<string>/A &amp; B/&lt;x&gt;/rcpd</string>"), "{p}");
        let u = unit(Path::new("/100%/rcpd"), Path::new("/h"));
        assert!(u.contains("/100%%/rcpd"), "{u}");
    }
}
