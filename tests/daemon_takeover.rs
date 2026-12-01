//! The app takes the daemon's place from an older one (`core::takeover`).

mod common;

use common::{isolated_daemon_env, temp_test_dir, DaemonGuard};
use onehundo_client::core::lockfile::InstanceLock;
use onehundo_client::core::takeover::{acquire_or_replace, is_stale, terminate_daemon, Takeover};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const OWN: &str = env!("CARGO_PKG_VERSION");

fn free_addr() -> String {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string()
}

/// A real `onehundod` in `dir`, holding `dir/d.lock`.
fn daemon(dir: &Path, health: &str) -> DaemonGuard {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_onehundod"));
    isolated_daemon_env(&mut cmd, dir)
        .arg("--socket")
        .arg(dir.join("d.sock"))
        .arg("--lock-file")
        .arg(dir.join("d.lock"))
        .arg("--config-dir")
        .arg(dir.join("cfg"))
        .arg("--data-dir")
        .arg(dir.join("data"))
        .args(["--no-notify", "--retroarch-addr", "none", "--health-addr", health])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let guard = DaemonGuard::new(cmd.spawn().unwrap());
    // The socket comes after the signal handlers and the lock. Not probed through the lock: a
    // probe takes it for a moment and could turn the daemon away.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.join("d.sock").exists() {
        assert!(Instant::now() < deadline, "onehundod did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    guard
}

/// Answers every request with `body`, as a daemon of another version would `/health`.
struct Health {
    base: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Health {
    fn saying(body: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.read(&mut [0u8; 4096]);
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
            }
        });
        Self { base, stop, thread: Some(thread) }
    }
}

impl Drop for Health {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take().map(|t| t.join());
    }
}

fn take(dir: &Path, base: &str) -> Takeover {
    acquire_or_replace(&dir.join("d.lock"), base, OWN).unwrap()
}

/// Took over: the old daemon left by itself with status 0 (a service manager restarts only failures)
/// and the lock at the path is ours.
fn assert_replaced(dir: &Path, base: &str, old: &mut DaemonGuard) {
    let Takeover::Acquired(_lock) = take(dir, base) else {
        panic!("the old daemon kept the lock");
    };
    let status = old.wait_timeout_or_kill(Duration::from_secs(5)).expect("the old daemon left");
    assert!(status.success(), "{status:?}");
    assert_eq!(InstanceLock::probe_running(&dir.join("d.lock")), Some(Some(std::process::id())));
}

#[test]
fn only_older_versions_and_those_that_name_none_are_stale() {
    for (reported, stale) in [
        (None, true),
        (Some(""), true),
        (Some("0.1.9"), true),
        (Some("0.1.10"), false),
        (Some("0.1.11"), false),
        (Some("0.2.0"), false),
    ] {
        assert_eq!(is_stale(reported, "0.1.10"), stale, "{reported:?}");
    }
}

#[test]
fn an_older_daemon_is_replaced() {
    // 0.1.5 and before say the protocol version only.
    for body in [r#"{"daemon_version":"0.1.0"}"#, r#"{"daemon_version":"0.1.0","client_version":"0.0.9"}"#] {
        let dir = temp_test_dir("takeover_old");
        let mut old = daemon(&dir, "none");
        assert_replaced(&dir, &Health::saying(body).base, &mut old);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_daemon_that_never_answers_is_replaced() {
    let dir = temp_test_dir("takeover_hung");
    let mut old = daemon(&dir, "none");
    assert_replaced(&dir, &format!("http://{}", free_addr()), &mut old);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_same_or_a_newer_version_is_attached_to_and_left_running() {
    let dir = temp_test_dir("takeover_same");
    let addr = free_addr();
    let mut same = daemon(&dir, &addr);
    assert!(matches!(take(&dir, &format!("http://{addr}")), Takeover::Attach));
    let newer = Health::saying(r#"{"client_version":"99.0.0"}"#);
    assert!(matches!(take(&dir, &newer.base), Takeover::Attach));
    assert!(same.wait_timeout_or_kill(Duration::from_millis(300)).is_none(), "still running");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_lock_held_by_anything_else_is_never_signalled() {
    let dir = temp_test_dir("takeover_foreign");
    // Held by this test process, which would not survive a SIGTERM.
    let _lock = InstanceLock::acquire(&dir.join("d.lock")).unwrap();
    let old = Health::saying(r#"{"daemon_version":"0.1.0"}"#);
    assert!(matches!(take(&dir, &old.base), Takeover::Attach));
    for pid in [0, 1, u32::MAX, std::process::id()] {
        assert!(!terminate_daemon(pid), "{pid}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_released_lock_is_never_shared_by_two() {
    let dir = temp_test_dir("takeover_contended");
    let path = dir.join("d.lock");
    let held = Arc::new(AtomicBool::new(false));
    let threads: Vec<_> = (0..6)
        .map(|_| {
            let (path, held) = (path.clone(), Arc::clone(&held));
            std::thread::spawn(move || {
                for _ in 0..2000 {
                    if let Ok(lock) = InstanceLock::acquire(&path) {
                        assert!(!held.swap(true, Ordering::SeqCst), "two holders");
                        std::thread::yield_now();
                        held.store(false, Ordering::SeqCst);
                        drop(lock);
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
}
