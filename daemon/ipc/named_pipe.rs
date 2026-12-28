//! Windows Named Pipe IPC server (`\\.\pipe\onehundo` by default).
//! Reuses the shared `handler::handle_ipc_stream` frame loop so wire semantics stay identical
//! to Unix domain sockets.

#[cfg(windows)]
mod win {
    use crate::core::engine::DaemonEngine;
    use crate::ipc::handler::handle_ipc_stream;
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use std::path::Path;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING,
        HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PeekNamedPipe,
        PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
        PIPE_WAIT,
    };

    const PIPE_BUFFER_BYTES: u32 = 64 * 1024;
    const IDLE_POLL_MS: u64 = 10;

    fn to_wide_null(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    struct PipeStream {
        file: File,
    }

    impl PipeStream {
        fn raw_handle(&self) -> HANDLE {
            self.file.as_raw_handle() as HANDLE
        }
    }

    impl Read for PipeStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut available: u32 = 0;
            let ok = unsafe {
                PeekNamedPipe(
                    self.raw_handle(),
                    ptr::null_mut(),
                    0,
                    ptr::null_mut(),
                    &mut available,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                return match err.raw_os_error().map(|c| c as u32) {
                    Some(ERROR_NO_DATA) => Ok(0),
                    Some(109 /* ERROR_BROKEN_PIPE */) => Ok(0),
                    _ => Err(err),
                };
            }
            if available == 0 {
                thread::sleep(Duration::from_millis(IDLE_POLL_MS));
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "WouldBlock"));
            }
            let mut read_bytes: u32 = 0;
            let want = buf.len().min(u32::MAX as usize) as u32;
            let rc = unsafe {
                ReadFile(
                    self.raw_handle(),
                    buf.as_mut_ptr(),
                    want,
                    &mut read_bytes,
                    ptr::null_mut(),
                )
            };
            if rc == 0 {
                let err = io::Error::last_os_error();
                return match err.raw_os_error().map(|c| c as u32) {
                    Some(109 /* ERROR_BROKEN_PIPE */) | Some(ERROR_NO_DATA) => Ok(0),
                    _ => Err(err),
                };
            }
            Ok(read_bytes as usize)
        }
    }

    impl Write for PipeStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut written: u32 = 0;
            let want = buf.len().min(u32::MAX as usize) as u32;
            let rc = unsafe {
                WriteFile(
                    self.raw_handle(),
                    buf.as_ptr(),
                    want,
                    &mut written,
                    ptr::null_mut(),
                )
            };
            if rc == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(written as usize)
        }

        fn flush(&mut self) -> io::Result<()> {
            let rc = unsafe { FlushFileBuffers(self.raw_handle()) };
            if rc == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for PipeStream {
        fn drop(&mut self) {
            unsafe {
                DisconnectNamedPipe(self.raw_handle());
            }
        }
    }

    fn wake_listener(pipe_path: &[u16]) {
        // Opening a dummy client handle unblocks ConnectNamedPipe so the accept loop can exit.
        let handle = unsafe {
            CreateFileW(
                pipe_path.as_ptr(),
                0,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(handle);
            }
        }
    }

    pub fn start_named_pipe_ipc_server(
        engine: Arc<DaemonEngine>,
        pipe_path: &Path,
        shutdown: Arc<AtomicBool>,
    ) -> Result<thread::JoinHandle<()>, String> {
        let wide_name = to_wide_null(pipe_path);
        // Probe creating the first instance up front so startup fails fast if the name is invalid.
        let first_handle = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_BUFFER_BYTES,
                PIPE_BUFFER_BYTES,
                0,
                ptr::null(),
            )
        };
        if first_handle == INVALID_HANDLE_VALUE {
            return Err(format!(
                "failed creating named pipe '{}': {}",
                pipe_path.display(),
                io::Error::last_os_error()
            ));
        }
        let initial = first_handle as usize;
        let stop_for_waker = Arc::clone(&shutdown);
        let wide_for_waker = wide_name.clone();

        // Background watcher wakes a blocking ConnectNamedPipe shortly after shutdown is requested.
        let _waker = thread::spawn(move || {
            while !stop_for_waker.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(50));
            }
            wake_listener(&wide_for_waker);
        });

        let handle = thread::spawn(move || {
            let mut next_handle: HANDLE = initial as HANDLE;
            while !shutdown.load(Ordering::Relaxed) {
                let pipe_handle = if next_handle != INVALID_HANDLE_VALUE {
                    let h = next_handle;
                    next_handle = INVALID_HANDLE_VALUE;
                    h
                } else {
                    unsafe {
                        CreateNamedPipeW(
                            wide_name.as_ptr(),
                            PIPE_ACCESS_DUPLEX,
                            PIPE_TYPE_BYTE
                                | PIPE_READMODE_BYTE
                                | PIPE_WAIT
                                | PIPE_REJECT_REMOTE_CLIENTS,
                            PIPE_UNLIMITED_INSTANCES,
                            PIPE_BUFFER_BYTES,
                            PIPE_BUFFER_BYTES,
                            0,
                            ptr::null(),
                        )
                    }
                };
                if pipe_handle == INVALID_HANDLE_VALUE {
                    crate::log_line!(
                        "[onehundod-ipc] CreateNamedPipeW failed: {}",
                        io::Error::last_os_error()
                    );
                    break;
                }

                let connected = unsafe { ConnectNamedPipe(pipe_handle, ptr::null_mut()) };
                if connected == 0 {
                    let err = unsafe { GetLastError() };
                    if err != ERROR_PIPE_CONNECTED {
                        unsafe {
                            CloseHandle(pipe_handle);
                        }
                        if err == ERROR_PIPE_LISTENING {
                            continue;
                        }
                        if shutdown.load(Ordering::Relaxed) {
                            break;
                        }
                        continue;
                    }
                }

                if shutdown.load(Ordering::Relaxed) {
                    unsafe {
                        DisconnectNamedPipe(pipe_handle);
                        CloseHandle(pipe_handle);
                    }
                    break;
                }

                let file = unsafe { File::from_raw_handle(pipe_handle as RawHandle) };
                let stream = PipeStream { file };
                let eng = Arc::clone(&engine);
                let sd = Arc::clone(&shutdown);
                thread::spawn(move || handle_ipc_stream(stream, eng, sd));
            }
            if next_handle != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(next_handle);
                }
            }
        });

        Ok(handle)
    }
}

#[cfg(windows)]
pub use win::start_named_pipe_ipc_server;
