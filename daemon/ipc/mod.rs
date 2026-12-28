pub mod handler;
#[cfg(windows)]
pub mod named_pipe;
pub mod retroarch;
pub mod shm_arena;
#[cfg(unix)]
pub mod unix_socket;
pub mod wire;

use crate::core::engine::DaemonEngine;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::thread;

/// Starts the platform IPC listener: Unix domain socket on Unix, named pipe on Windows.
pub fn start_ipc_server(
    engine: Arc<DaemonEngine>,
    endpoint_path: &Path,
    shutdown: Arc<AtomicBool>,
) -> Result<thread::JoinHandle<()>, String> {
    #[cfg(unix)]
    {
        unix_socket::start_unix_ipc_server(engine, endpoint_path, shutdown)
    }
    #[cfg(windows)]
    {
        named_pipe::start_named_pipe_ipc_server(engine, endpoint_path, shutdown)
    }
}
