//! A mock filefind daemon on a Windows named pipe, for tests of code that talks to the daemon over IPC.
//!
//! [`PipeDaemon`] serves one client at a time on a uniquely named pipe and answers each command with a handler.
//! It is the Windows counterpart of the Unix socket listeners that the same tests bind on other platforms.

use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{FlushFileBuffers, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
};

use crate::ipc::{DaemonCommand, DaemonResponse};

/// Size in bytes of the input and the output buffer of the pipe.
const PIPE_BUFFER_SIZE: u32 = 65536;

/// Longest time dropping a [`PipeDaemon`] waits for its server thread to stop.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Delay between the attempts to wake the server thread while stopping.
const STOP_RETRY_INTERVAL: Duration = Duration::from_millis(5);

/// Counter that gives every pipe of this process its own name.
static NEXT_PIPE_NUMBER: AtomicU32 = AtomicU32::new(0);

/// A mock daemon that answers IPC commands on a named pipe until it is dropped.
pub struct PipeDaemon {
    /// Name of the pipe, which a client takes as its IPC path.
    pipe_path: PathBuf,
    /// Set when the daemon is dropped, so the server thread stops after its current client.
    stopping: Arc<AtomicBool>,
    /// The thread that serves the clients.
    server: Option<JoinHandle<()>>,
}

impl PipeDaemon {
    /// Start a daemon on a new pipe that answers every command with `handler`.
    ///
    /// The pipe exists when this returns, so a client can connect at once.
    ///
    /// # Panics
    /// Panics if the pipe cannot be created.
    #[must_use]
    pub fn start(handler: impl Fn(DaemonCommand) -> DaemonResponse + Send + 'static) -> Self {
        let pipe_path = PathBuf::from(format!(
            r"\\.\pipe\filefind-test-{}-{}",
            std::process::id(),
            NEXT_PIPE_NUMBER.fetch_add(1, Ordering::Relaxed)
        ));
        let pipe = create_pipe(&pipe_path);
        let stopping = Arc::new(AtomicBool::new(false));
        let server_stopping = Arc::clone(&stopping);
        let server = std::thread::spawn(move || serve(&pipe, &server_stopping, &handler));
        Self {
            pipe_path,
            stopping,
            server: Some(server),
        }
    }

    /// Name of the pipe, for `IpcClient::with_pipe_path` and the `FILEFIND_IPC_PATH` variable.
    #[must_use]
    pub fn pipe_path(&self) -> &Path {
        &self.pipe_path
    }
}

impl Drop for PipeDaemon {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        let Some(server) = self.server.take() else {
            return;
        };
        // The server thread waits for a client, and only a connection lets it see the flag.
        // The pipe refuses a connection between two clients, so the attempt repeats until the thread is done.
        let deadline = Instant::now() + STOP_TIMEOUT;
        while !server.is_finished() && Instant::now() < deadline {
            drop(File::options().read(true).write(true).open(&self.pipe_path));
            std::thread::sleep(STOP_RETRY_INTERVAL);
        }
        if server.is_finished() {
            let _ = server.join();
        }
    }
}

/// Create the server end of a pipe that serves one client at a time.
fn create_pipe(pipe_path: &Path) -> File {
    let wide_name: Vec<u16> = pipe_path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: The name is a NUL terminated wide string and no security attributes are passed.
    #[expect(unsafe_code, reason = "creating a named pipe through the Win32 API")]
    let handle = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            PIPE_BUFFER_SIZE,
            PIPE_BUFFER_SIZE,
            0,
            std::ptr::null(),
        )
    };
    assert!(
        handle != INVALID_HANDLE_VALUE,
        "the pipe {} should be created: {}",
        pipe_path.display(),
        std::io::Error::last_os_error()
    );
    // SAFETY: The handle was just created, is valid, and has no other owner.
    #[expect(unsafe_code, reason = "taking ownership of the new pipe handle")]
    let owned = unsafe { OwnedHandle::from_raw_handle(handle) };
    File::from(owned)
}

/// Answer one command per client with `handler` until `stopping` is set.
fn serve(pipe: &File, stopping: &AtomicBool, handler: &impl Fn(DaemonCommand) -> DaemonResponse) {
    let handle = pipe.as_raw_handle();
    loop {
        // SAFETY: The handle is valid while `pipe` lives, and the call waits without an overlapped structure.
        // It also returns when a client connected before the call, which is not an error here.
        #[expect(unsafe_code, reason = "waiting for a pipe client through the Win32 API")]
        unsafe {
            ConnectNamedPipe(handle, std::ptr::null_mut());
        }
        if stopping.load(Ordering::Relaxed) {
            return;
        }
        let mut stream = pipe;
        if let Ok(command) = DaemonCommand::read_from(&mut stream) {
            let _ = handler(command).write_to(&mut stream);
        }
        // SAFETY: The handle is valid while `pipe` lives.
        // Flushing waits until the client has read the response, and disconnecting frees the pipe for the next client.
        #[expect(unsafe_code, reason = "finishing a pipe connection through the Win32 API")]
        unsafe {
            FlushFileBuffers(handle);
            DisconnectNamedPipe(handle);
        }
    }
}

#[cfg(test)]
mod test_pipe_daemon {
    use std::sync::Mutex;

    use super::*;
    use crate::ipc::IpcClient;

    #[test]
    fn answers_every_client_with_the_handler_and_stops_when_dropped() {
        let received = Arc::new(Mutex::new(Vec::new()));
        let handler_received = Arc::clone(&received);
        let daemon = PipeDaemon::start(move |command| {
            let response = match &command {
                DaemonCommand::Ping => DaemonResponse::Pong,
                DaemonCommand::GetIndexGeneration => DaemonResponse::IndexGeneration(42),
                _ => DaemonResponse::Error("unexpected command".to_string()),
            };
            handler_received.lock().unwrap().push(command);
            response
        });
        let pipe_path = daemon.pipe_path().to_path_buf();
        let client = IpcClient::with_timeout(Duration::from_secs(2)).with_pipe_path(pipe_path.clone());

        assert!(client.is_daemon_running());
        assert_eq!(client.get_index_generation().unwrap(), 42);
        assert!(client.rescan().is_err());
        assert_eq!(
            *received.lock().unwrap(),
            [
                DaemonCommand::Ping,
                DaemonCommand::GetIndexGeneration,
                DaemonCommand::Rescan
            ]
        );

        drop(daemon);
        assert!(!client.is_daemon_running());
        assert!(File::options().read(true).write(true).open(&pipe_path).is_err());
    }

    #[test]
    fn stops_without_ever_having_a_client() {
        let daemon = PipeDaemon::start(|_| DaemonResponse::Ok);
        let pipe_path = daemon.pipe_path().to_path_buf();

        drop(daemon);

        assert!(File::options().read(true).write(true).open(pipe_path).is_err());
    }
}
