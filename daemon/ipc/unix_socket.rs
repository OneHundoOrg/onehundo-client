use crate::core::engine::DaemonEngine;
use crate::ipc::handler::handle_ipc_stream;
use std::fs;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub fn start_unix_ipc_server(
    engine: Arc<DaemonEngine>,
    socket_path: &Path,
    shutdown: Arc<AtomicBool>,
) -> Result<thread::JoinHandle<()>, String> {
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() && parent != Path::new("/tmp") {
            fs::create_dir_all(parent).map_err(|e| {
                format!("failed creating IPC socket directory '{}': {}", parent.display(), e)
            })?;
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            extern "C" {
                fn geteuid() -> u32;
            }
            let meta = fs::symlink_metadata(parent).map_err(|e| {
                format!("failed inspecting IPC socket directory '{}': {}", parent.display(), e)
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(format!("IPC socket directory '{}' is not a real directory", parent.display()));
            }
            if meta.uid() != unsafe { geteuid() } {
                return Err(format!("IPC socket directory '{}' is not owned by the current user", parent.display()));
            }
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let _ = fs::remove_file(socket_path);

    let listener = UnixListener::bind(socket_path)
        .map_err(|e| format!("failed binding Unix socket '{}': {}", socket_path.display(), e))?;
    // Owner-only, whatever the umask: connecting needs write permission on the socket file, so
    // other local users (notably under the shared /tmp fallback) can't submit events or read state.
    restrict_socket_permissions(socket_path)?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed setting nonblocking on UnixListener: {}", e))?;

    let handle = thread::spawn(move || {
        while !shutdown.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let eng = Arc::clone(&engine);
                    let sd = Arc::clone(&shutdown);
                    thread::spawn(move || handle_ipc_client(stream, eng, sd));
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    Ok(handle)
}

/// Sets the bound socket file to `0600`. Fails closed: a socket we can't restrict isn't served.
pub fn restrict_socket_permissions(socket_path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600)).map_err(|e| {
        let _ = fs::remove_file(socket_path);
        format!(
            "failed restricting Unix socket '{}' to 0600: {}",
            socket_path.display(),
            e
        )
    })
}

fn handle_ipc_client(
    stream: UnixStream,
    engine: Arc<DaemonEngine>,
    daemon_shutdown: Arc<AtomicBool>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    handle_ipc_stream(stream, engine, daemon_shutdown);
}
