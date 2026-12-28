//! One daemon per player, and it is the app's: on start the app takes the instance lock, replacing
//! an older or hung `onehundod` that still holds it. An equal or newer one is attached to instead.

use super::lockfile::{InstanceLock, LockAcquireError};
use crate::sync::http::http_request;
use crate::ui::desktop::updater::parse_version;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

/// A holder that just started may not answer `/health` yet; one silent for this long is hung.
const HEALTH_GRACE: Duration = Duration::from_secs(5);
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);

pub enum Takeover {
    /// We hold the lock and run the daemon.
    Acquired(InstanceLock),
    /// Another daemon keeps it: the same or a newer version, or one that could not be replaced.
    Attach,
}

/// Whether a daemon reporting `reported` must give way to `own`. Daemons up to 0.1.5 report no
/// client version (`daemon_version` is the protocol's), so a missing one is older.
pub fn is_stale(reported: Option<&str>, own: &str) -> bool {
    match (reported.and_then(parse_version), parse_version(own)) {
        (Some(running), Some(own)) => running < own,
        (None, _) => true,
        (Some(_), None) => false,
    }
}

pub fn acquire_or_replace(lock_path: &Path, health_base: &str, own: &str) -> Result<Takeover, String> {
    let started = Instant::now();
    let holder = loop {
        let holder = match try_acquire(lock_path)? {
            Ok(lock) => return Ok(Takeover::Acquired(lock)),
            Err(pid) => pid,
        };
        match http_request("GET", &format!("{}/health", health_base), None, None, None) {
            Ok(resp) if resp.status < 300 => {
                let health: serde_json::Value = serde_json::from_str(&resp.body).unwrap_or_default();
                if !is_stale(health["client_version"].as_str(), own) {
                    return Ok(Takeover::Attach);
                }
                break holder;
            }
            _ if started.elapsed() >= HEALTH_GRACE => break holder,
            _ => thread::sleep(POLL),
        }
    };

    let Some(pid) = holder.filter(|pid| terminate_daemon(*pid)) else {
        crate::log_line!("[onehundo] An older onehundod is running and could not be replaced.");
        return Ok(Takeover::Attach);
    };
    crate::log_line!("[onehundo] Replacing an older onehundod (pid {}).", pid);
    let deadline = Instant::now() + EXIT_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(lock) = try_acquire(lock_path)? {
            return Ok(Takeover::Acquired(lock));
        }
        thread::sleep(POLL);
    }
    crate::log_line!("[onehundo] The older onehundod (pid {}) did not stop.", pid);
    Ok(Takeover::Attach)
}

/// The lock, or the pid its holder wrote.
fn try_acquire(lock_path: &Path) -> Result<Result<InstanceLock, Option<u32>>, String> {
    match InstanceLock::acquire(lock_path) {
        Ok(lock) => Ok(Ok(lock)),
        Err(LockAcquireError::AlreadyRunning { pid, .. }) => Ok(Err(pid)),
        Err(LockAcquireError::Io(e)) => Err(e),
    }
}

/// Asks the lock's holder to stop (SIGTERM), only if that process really is OneHundo.
#[cfg(target_os = "linux")]
pub fn terminate_daemon(pid: u32) -> bool {
    const SIGTERM: i32 = 15;
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let Ok(exe) = std::fs::read_link(format!("/proc/{}/exe", pid)) else {
        return false;
    };
    let name = exe.file_name().unwrap_or_default().to_string_lossy();
    // An executable replaced while it runs reads "onehundod (deleted)".
    let ours = matches!(
        name.strip_suffix(" (deleted)").unwrap_or(&name),
        "onehundod" | "onehundo-desktop"
    );
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    ours && pid > 1 && unsafe { kill(pid, SIGTERM) } == 0
}

#[cfg(windows)]
pub fn terminate_daemon(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, TerminateProcess,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };

    if pid <= 4 {
        return false;
    }
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return false;
    }

    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
    let ours = if ok != 0 && len > 0 {
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let name = Path::new(&full)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        matches!(name.as_str(), "onehundod.exe" | "onehundo-desktop.exe")
    } else {
        false
    };
    let terminated = ours && unsafe { TerminateProcess(handle, 1) } != 0;
    unsafe {
        CloseHandle(handle);
    }
    terminated
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn terminate_daemon(_pid: u32) -> bool {
    false
}
