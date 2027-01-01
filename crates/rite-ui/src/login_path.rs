//! The `PATH` of an app opened from Finder, the Dock or Spotlight (ticket
//! 444). macOS starts those with `/usr/bin:/bin:/usr/sbin:/sbin` only, so
//! riteui wouldn't find `gh`, `rite` or anything else the user's shell adds.
//! The login shell is asked for its `PATH` once, at start.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// What launchd gives an app.
const BARE: [&str; 4] = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
/// Printed before the value, after whatever the startup files print.
const MARK: &str = "__KANRITE_PATH__";

/// Takes the login shell's `PATH` when riteui was started with the bare one.
///
/// # Safety
///
/// Changes the environment, so it must be called while the program has one
/// thread: first thing in `main`.
pub unsafe fn adopt() {
    let current = std::env::var("PATH").unwrap_or_default();
    if !is_bare(&current) {
        return;
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    if let Some(path) = ask(&shell) {
        // SAFETY: one thread, as this function requires; the reader thread
        // in `ask` only reads a pipe.
        unsafe { std::env::set_var("PATH", path) };
    }
}

fn is_bare(path: &str) -> bool {
    path.split(':').all(|p| p.is_empty() || BARE.contains(&p))
}

/// The `PATH` a login, interactive SHELL ends up with, or `None` if it takes
/// more than five seconds or says nothing.
fn ask(shell: &str) -> Option<String> {
    let mut child = Command::new(shell)
        .args(["-ilc", &format!("printf '%s%s\\n' {MARK} \"$PATH\"")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let out = child.stdout.take()?;
    let (send, receive) = mpsc::channel();
    // Read as it comes: a startup file that prints a lot would fill the pipe.
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::BufReader::new(out).read_to_string(&mut text);
        let _ = send.send(text);
    });
    let text = receive.recv_timeout(Duration::from_secs(5));
    let _ = child.kill();
    let _ = child.wait();
    found(&text.ok()?)
}

fn found(output: &str) -> Option<String> {
    let path = output.rsplit_once(MARK)?.1.lines().next()?.trim();
    (!path.is_empty()).then(|| path.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_bare_path_is_replaced() {
        assert!(is_bare("/usr/bin:/bin:/usr/sbin:/sbin"));
        assert!(is_bare(""));
        assert!(!is_bare("/Users/ann/bin:/usr/bin:/bin"));
    }

    #[test]
    fn the_path_is_read_past_what_startup_files_print() {
        let out = format!("welcome\n{MARK}/a:/b\n");
        assert_eq!(found(&out).as_deref(), Some("/a:/b"));
        assert_eq!(found("welcome\n"), None);
        assert_eq!(found(&format!("{MARK}\n")), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_real_shell_answers() {
        assert!(ask("/bin/sh").is_some_and(|p| p.contains("/bin")));
    }
}
