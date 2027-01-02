//! Listening for clients and serving each one on its own thread.

#[cfg(not(windows))]
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
#[cfg(not(windows))]
use std::io;
#[cfg(not(windows))]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
#[cfg(not(windows))]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
#[cfg(windows)]
use windows_sys::Win32::Foundation::{ERROR_NO_DATA, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE, LocalFree};
#[cfg(windows)]
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
#[cfg(windows)]
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, FlushFileBuffers, PIPE_ACCESS_DUPLEX};
#[cfg(windows)]
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_MESSAGE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

use super::IpcStream;
#[cfg(windows)]
use super::client::open_pipe;
#[cfg(windows)]
use crate::utils::null_terminated;

/// Delay between two attempts to create the next pipe instance after a failure.
#[cfg(windows)]
const RECREATE_INTERVAL: Duration = Duration::from_secs(1);

/// Delay between two looks at the shutdown flag while no client connects.
#[cfg(not(windows))]
const ACCEPT_INTERVAL: Duration = Duration::from_millis(50);

/// How a listener treats its clients.
#[derive(Debug, Clone, Copy)]
pub struct IpcListenerOptions {
    /// The accounts that may connect on Windows. A Unix socket is always private to its user.
    pub access: IpcAccess,
    /// Longest wait for a client to send its request on a Unix socket. A named pipe has no timeouts.
    pub read_timeout: Duration,
    /// Longest wait for a client to take its answer on a Unix socket. A named pipe has no timeouts.
    pub write_timeout: Duration,
}

/// A bound pipe or socket, which no other process can bind until this one is done with it.
pub struct IpcListener {
    /// Name of the pipe or socket.
    path: PathBuf,
    /// How clients are treated.
    #[cfg_attr(windows, allow(dead_code, reason = "a named pipe has no timeouts"))]
    options: IpcListenerOptions,
    /// The pipe instance that waits for the next client.
    #[cfg(windows)]
    instance: IpcStream,
    /// Access rules of every pipe instance.
    #[cfg(windows)]
    security: PipeSecurity,
    /// The listening socket.
    #[cfg(not(windows))]
    socket: BoundUnixSocket,
}

/// Bound Unix domain socket paired with the exclusive lock file that owns it for the lifetime of the server.
#[cfg(not(windows))]
struct BoundUnixSocket {
    /// Listening Unix domain socket.
    listener: UnixListener,
    /// Open lock file holding the kernel advisory lock until the server shuts down.
    _lock_file: File,
}

/// Security descriptor of a pipe, freed when dropped.
#[cfg(windows)]
struct PipeSecurity {
    /// Self-relative descriptor allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
    descriptor: PSECURITY_DESCRIPTOR,
}

/// The accounts that may connect to a named pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcAccess {
    /// Interactively logged on users, SYSTEM, administrators, and the owner of the pipe.
    ///
    /// Programs of the user connect also when the server runs elevated.
    /// Other local accounts, such as services and network logons, are denied.
    InteractiveUsers,
    /// Only the owner of the pipe and SYSTEM.
    Owner,
}

impl IpcListener {
    /// Bind `path`, so that clients can connect as soon as this returns.
    ///
    /// # Errors
    /// Returns an error if another process already listens at `path`, or if it cannot be created.
    #[cfg(windows)]
    pub fn bind(path: &Path, options: IpcListenerOptions) -> Result<Self> {
        let security = PipeSecurity::new(options.access)?;
        let instance = create_pipe_instance(path, &security, true).with_context(|| {
            format!(
                "Failed to create IPC pipe {}, another instance may already be running",
                path.display()
            )
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            options,
            instance,
            security,
        })
    }

    /// Bind `path`, so that clients can connect as soon as this returns.
    ///
    /// # Errors
    /// Returns an error if another process already listens at `path`, or if it cannot be created.
    #[cfg(not(windows))]
    pub fn bind(path: &Path, options: IpcListenerOptions) -> Result<Self> {
        let socket = bind_exclusive_unix_socket(path)?;
        if let Err(error) = socket.listener.set_nonblocking(true) {
            let _ = std::fs::remove_file(path);
            return Err(anyhow::Error::new(error).context("Failed to configure IPC listener"));
        }
        Ok(Self {
            path: path.to_path_buf(),
            options,
            socket,
        })
    }

    /// Serve clients with `handler` until `shutdown` is set, and pass problems of the listener to `on_error`.
    ///
    /// Each client is served on its own thread, so a client that connects and never writes keeps no other waiting.
    /// On Windows the flag is only seen when a client connects, which [`wake_listener`] does.
    #[cfg(windows)]
    pub fn serve(
        self,
        shutdown: &AtomicBool,
        on_error: impl Fn(anyhow::Error),
        handler: impl Fn(&IpcStream) + Send + Sync + 'static,
    ) {
        let handler = Arc::new(handler);
        let mut instance = self.instance;
        while !shutdown.load(Ordering::Relaxed) {
            // SAFETY: The handle is valid while `instance` lives, and the call waits without an overlapped structure.
            #[expect(unsafe_code, reason = "waiting for a pipe client through the Win32 API")]
            let connected = unsafe { ConnectNamedPipe(instance.as_raw_handle(), std::ptr::null_mut()) } != 0;
            let error = std::io::Error::last_os_error();
            if shutdown.load(Ordering::Relaxed) {
                return;
            }
            // The code means that a client connected between the creation and the wait, which is a success.
            let is_connected = connected || error.raw_os_error() == Some(ERROR_PIPE_CONNECTED.cast_signed());
            // The code means that a client connected and left again before the wait.
            let has_left = !is_connected && error.raw_os_error() == Some(ERROR_NO_DATA.cast_signed());
            if is_connected || has_left {
                // The next instance exists before this client is served,
                // so a client connecting meanwhile finds the pipe.
                let next = create_pipe_instance(&self.path, &self.security, false);
                let client = match next {
                    Ok(next) => std::mem::replace(&mut instance, next),
                    Err(error) => {
                        on_error(error);
                        spawn_client(instance, &handler);
                        let Some(next) = recreate_pipe_instance(&self.path, &self.security, shutdown, &on_error) else {
                            return;
                        };
                        instance = next;
                        continue;
                    }
                };
                if is_connected {
                    spawn_client(client, &handler);
                }
            } else {
                on_error(anyhow::Error::new(error).context("ConnectNamedPipe failed"));
                drop(instance);
                let Some(next) = recreate_pipe_instance(&self.path, &self.security, shutdown, &on_error) else {
                    return;
                };
                instance = next;
            }
        }
    }

    /// Serve clients with `handler` until `shutdown` is set, and pass problems of the listener to `on_error`.
    ///
    /// Each client is served on its own thread, so a client that connects and never writes keeps no other waiting.
    #[cfg(not(windows))]
    pub fn serve(
        self,
        shutdown: &AtomicBool,
        on_error: impl Fn(anyhow::Error),
        handler: impl Fn(&IpcStream) + Send + Sync + 'static,
    ) {
        let handler = Arc::new(handler);
        while !shutdown.load(Ordering::Relaxed) {
            match self.socket.listener.accept() {
                Ok((stream, _)) => {
                    if let Err(error) = configure_client(&stream, self.options) {
                        // macOS fails socket options with EINVAL once the peer has closed,
                        // which only means the client left before it was served.
                        if error.kind() != io::ErrorKind::InvalidInput {
                            on_error(anyhow::Error::new(error).context("Failed to configure an IPC client"));
                        }
                        continue;
                    }
                    let handler = Arc::clone(&handler);
                    thread::spawn(move || handler(&stream));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(ACCEPT_INTERVAL),
                Err(error) => {
                    on_error(anyhow::Error::new(error).context("Failed to accept an IPC client"));
                    thread::sleep(ACCEPT_INTERVAL);
                }
            }
        }

        // Drop the listener and unlink our owned socket before releasing the lock file.
        let BoundUnixSocket { listener, _lock_file } = self.socket;
        drop(listener);
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(windows)]
impl PipeSecurity {
    /// Build the security descriptor that allows `access`.
    fn new(access: IpcAccess) -> Result<Self> {
        Self::from_sddl(access.sddl())
    }

    /// Build the security descriptor that `sddl` describes.
    fn from_sddl(sddl: &str) -> Result<Self> {
        let sddl = null_terminated(sddl.encode_utf16());
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: The SDDL is a NUL terminated wide string, and the allocated descriptor is freed in `drop`.
        #[expect(unsafe_code, reason = "building a security descriptor through the Win32 API")]
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if converted == 0 {
            return Err(anyhow::Error::new(std::io::Error::last_os_error())
                .context("ConvertStringSecurityDescriptorToSecurityDescriptorW failed"));
        }
        Ok(Self { descriptor })
    }

    /// Security attributes that point at this descriptor, valid while `self` is alive.
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).expect("SECURITY_ATTRIBUTES size fits u32"),
            lpSecurityDescriptor: self.descriptor,
            bInheritHandle: 0,
        }
    }
}

#[cfg(windows)]
impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // SAFETY: The descriptor was allocated with LocalAlloc by the conversion and is freed once.
        #[expect(unsafe_code, reason = "freeing a security descriptor through the Win32 API")]
        unsafe {
            LocalFree(self.descriptor);
        }
    }
}

// SAFETY: The descriptor is never changed after it was built, and `LocalFree` works on any thread.
#[cfg(windows)]
#[expect(unsafe_code, reason = "the descriptor is a pointer to memory that this value owns")]
unsafe impl Send for PipeSecurity {}

impl IpcAccess {
    /// Access rules of the pipe in the security descriptor definition language.
    ///
    /// Interactive users get the rights that [`open_pipe`] asks for, and not generic write,
    /// which would let another account serve clients on an instance of its own.
    #[cfg(windows)]
    const fn sddl(self) -> &'static str {
        match self {
            Self::InteractiveUsers => "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x12019b;;;IU)",
            Self::Owner => "D:P(A;;GA;;;SY)(A;;GA;;;OW)",
        }
    }
}

/// Connect to a listener once, so it sees its shutdown flag.
///
/// Does nothing where a listener looks at the flag by itself.
#[cfg_attr(
    not(windows),
    expect(clippy::missing_const_for_fn, reason = "the Windows body calls a non-const function")
)]
pub fn wake_listener(path: &Path) {
    #[cfg(windows)]
    drop(open_pipe(path, 0));
    #[cfg(not(windows))]
    let _ = path;
}

/// Serve one connected client on its own thread, and close its pipe instance after it took its answer.
#[cfg(windows)]
fn spawn_client(client: IpcStream, handler: &Arc<impl Fn(&IpcStream) + Send + Sync + 'static>) {
    let handler = Arc::clone(handler);
    thread::spawn(move || {
        handler(&client);
        // SAFETY: The handle is valid while `client` lives.
        // Flushing waits until the client has read everything, which disconnecting would throw away.
        #[expect(unsafe_code, reason = "finishing a pipe connection through the Win32 API")]
        unsafe {
            FlushFileBuffers(client.as_raw_handle());
            DisconnectNamedPipe(client.as_raw_handle());
        }
    });
}

/// Create one instance of the pipe `path`.
///
/// With `first_instance`, creation fails when any process already owns an instance of the pipe.
#[cfg(windows)]
fn create_pipe_instance(path: &Path, security: &PipeSecurity, first_instance: bool) -> Result<IpcStream> {
    /// Size of the pipe input and output buffers in bytes.
    const PIPE_BUFFER_SIZE: u32 = 65_536;

    let wide_path = null_terminated(path.as_os_str().encode_wide());
    let attributes = security.attributes();
    let open_mode = if first_instance {
        PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE
    } else {
        PIPE_ACCESS_DUPLEX
    };
    // SAFETY: The path is a NUL terminated wide string and the security attributes outlive the call.
    #[expect(unsafe_code, reason = "creating a named pipe through the Win32 API")]
    let handle = unsafe {
        CreateNamedPipeW(
            wide_path.as_ptr(),
            open_mode,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER_SIZE,
            PIPE_BUFFER_SIZE,
            0,
            &raw const attributes,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(anyhow::Error::new(std::io::Error::last_os_error()).context("CreateNamedPipeW failed"));
    }
    // SAFETY: The handle was just created, is valid, and has no other owner.
    #[expect(unsafe_code, reason = "taking ownership of the new pipe handle")]
    let owned = unsafe { OwnedHandle::from_raw_handle(handle) };
    Ok(IpcStream::from(owned))
}

/// Retry creating a pipe instance until it succeeds or shutdown is requested.
#[cfg(windows)]
fn recreate_pipe_instance(
    path: &Path,
    security: &PipeSecurity,
    shutdown: &AtomicBool,
    on_error: &impl Fn(anyhow::Error),
) -> Option<IpcStream> {
    while !shutdown.load(Ordering::Relaxed) {
        match create_pipe_instance(path, security, false) {
            Ok(instance) => return Some(instance),
            Err(error) => {
                on_error(error);
                thread::sleep(RECREATE_INTERVAL);
            }
        }
    }
    None
}

/// Let a client block for a bounded time.
#[cfg(not(windows))]
fn configure_client(stream: &UnixStream, options: IpcListenerOptions) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(options.read_timeout))?;
    stream.set_write_timeout(Some(options.write_timeout))
}

/// Acquire an exclusive lifetime lock, recover only a stale socket, and bind `socket_path` with `0600` permissions.
#[cfg(not(windows))]
fn bind_exclusive_unix_socket(socket_path: &Path) -> Result<BoundUnixSocket> {
    if let Some(parent) = socket_path.parent()
        && !parent.exists()
    {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("Failed to create private socket directory {}", parent.display()))?;
    }

    let lock_path = socket_lock_path(socket_path);
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("Failed to open socket lock file {}", lock_path.display()))?;

    match lock_file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            anyhow::bail!(
                "Another instance already owns the control socket {}",
                socket_path.display()
            );
        }
        Err(std::fs::TryLockError::Error(error)) => {
            return Err(
                anyhow::Error::new(error).context(format!("Failed to lock socket lock file {}", lock_path.display()))
            );
        }
    }

    if let Ok(metadata) = std::fs::symlink_metadata(socket_path) {
        if !metadata.file_type().is_socket() {
            anyhow::bail!(
                "Refusing to overwrite non-socket file at IPC path {}",
                socket_path.display()
            );
        }
        if UnixStream::connect(socket_path).is_ok() {
            anyhow::bail!(
                "Another instance is already listening on IPC socket {}",
                socket_path.display()
            );
        }
        std::fs::remove_file(socket_path)
            .with_context(|| format!("Failed to remove stale IPC socket {}", socket_path.display()))?;
    }

    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("Failed to bind Unix IPC socket {}", socket_path.display()))?;
    std::fs::set_permissions(socket_path, Permissions::from_mode(0o600))
        .with_context(|| format!("Failed to restrict permissions on IPC socket {}", socket_path.display()))?;

    Ok(BoundUnixSocket {
        listener,
        _lock_file: lock_file,
    })
}

/// Derive the adjacent exclusive lock file path for a Unix domain socket.
#[cfg(not(windows))]
fn socket_lock_path(socket_path: &Path) -> PathBuf {
    let mut lock_name = socket_path.as_os_str().to_os_string();
    lock_name.push(".lock");
    PathBuf::from(lock_name)
}

#[cfg(test)]
mod test_listener {
    use std::sync::atomic::AtomicU32;
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::Instant;

    use tempfile::TempDir;

    use super::*;
    use crate::ipc::{connect, exchange, read_message, write_message};

    const WAIT: Duration = Duration::from_secs(5);

    const OPTIONS: IpcListenerOptions = IpcListenerOptions {
        access: IpcAccess::Owner,
        read_timeout: Duration::from_secs(2),
        write_timeout: Duration::from_secs(2),
    };

    /// A server that answers each message with itself, until it is dropped.
    struct EchoServer {
        path: PathBuf,
        shutdown: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
        /// Holds the socket on Unix.
        _directory: TempDir,
    }

    impl EchoServer {
        fn start(access: IpcAccess) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let path = unique_path(&directory);
            let listener = IpcListener::bind(&path, IpcListenerOptions { access, ..OPTIONS }).unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&shutdown);
            let thread = thread::spawn(move || listener.serve(&flag, |error| panic!("{error:#}"), echo));
            Self {
                path,
                shutdown,
                thread: Some(thread),
                _directory: directory,
            }
        }

        fn stop(&mut self) {
            if let Some(thread) = self.thread.take() {
                self.shutdown.store(true, Ordering::Relaxed);
                wake_listener(&self.path);
                thread.join().unwrap();
            }
        }
    }

    impl Drop for EchoServer {
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// Answer one message with itself.
    fn echo(mut stream: &IpcStream) {
        if let Ok(message) = read_message(&mut stream) {
            let _ = write_message(&mut stream, &message);
        }
    }

    /// A pipe or socket path that no other test uses.
    fn unique_path(directory: &TempDir) -> PathBuf {
        static NEXT_NUMBER: AtomicU32 = AtomicU32::new(0);
        let number = NEXT_NUMBER.fetch_add(1, Ordering::Relaxed);
        if cfg!(windows) {
            PathBuf::from(format!(r"\\.\pipe\cli-tools-test-{}-{number}", std::process::id()))
        } else {
            directory.path().join("private").join(format!("{number}.sock"))
        }
    }

    /// Send a message and return the answer.
    fn send(path: &Path, message: &[u8], timeout: Duration) -> Result<Vec<u8>> {
        let message = message.to_vec();
        exchange(connect(path, WAIT)?, timeout, move |mut stream| {
            write_message(&mut stream, &message)?;
            read_message(&mut stream)
        })
    }

    #[test]
    fn messages_of_every_size_are_answered() {
        for access in [IpcAccess::Owner, IpcAccess::InteractiveUsers] {
            let server = EchoServer::start(access);
            for size in [0, 1, 65_535, 65_536, 1_000_000] {
                let message = vec![7; size];
                assert_eq!(send(&server.path, &message, WAIT).unwrap(), message, "{size} bytes");
            }
        }
    }

    #[test]
    fn many_clients_are_served_at_once() {
        let server = EchoServer::start(IpcAccess::Owner);
        thread::scope(|scope| {
            for client in 0..8_u8 {
                let path = &server.path;
                scope.spawn(move || {
                    for number in 0..5 {
                        assert_eq!(send(path, &[client, number], WAIT).unwrap(), [client, number]);
                    }
                });
            }
        });
    }

    #[test]
    fn clients_that_leave_at_once_never_hide_the_server() {
        // A Unix socket refuses connections past its listen backlog, 128 on macOS,
        // and the server accepts a burst only after its poll interval.
        let client_count = if cfg!(windows) { 300 } else { 100 };
        let server = EchoServer::start(IpcAccess::Owner);
        for _ in 0..client_count {
            drop(connect(&server.path, WAIT).unwrap());
        }
        assert_eq!(send(&server.path, b"hello", WAIT).unwrap(), b"hello");
    }

    #[test]
    fn a_silent_client_does_not_block_the_next_one() {
        let server = EchoServer::start(IpcAccess::Owner);
        let silent = connect(&server.path, WAIT).unwrap();
        assert_eq!(send(&server.path, b"hello", WAIT).unwrap(), b"hello");
        drop(silent);
    }

    #[test]
    fn a_second_listener_is_refused_until_the_first_is_done() {
        let mut server = EchoServer::start(IpcAccess::Owner);
        assert!(IpcListener::bind(&server.path, OPTIONS).is_err());
        assert_eq!(send(&server.path, b"hello", WAIT).unwrap(), b"hello");

        server.stop();
        send(&server.path, b"hello", WAIT).unwrap_err();
        IpcListener::bind(&server.path, OPTIONS).unwrap();
    }

    #[test]
    fn a_server_that_never_answers_times_out() {
        let directory = tempfile::tempdir().unwrap();
        let path = unique_path(&directory);
        let listener = IpcListener::bind(&path, OPTIONS).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let (release, released) = mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        let server = thread::spawn(move || {
            listener.serve(
                &flag,
                |_| {},
                move |_| {
                    let _ = released.lock().unwrap().recv_timeout(WAIT);
                },
            );
        });

        let start = Instant::now();
        send(&path, b"hello", Duration::from_millis(300)).unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(3));

        drop(release);
        shutdown.store(true, Ordering::Relaxed);
        wake_listener(&path);
        server.join().unwrap();
    }

    #[test]
    fn no_server_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        send(&unique_path(&directory), b"hello", WAIT).unwrap_err();
    }
}

#[cfg(all(test, not(windows)))]
mod test_unix_socket_ownership {
    use std::fs;
    use std::io::Write;

    use tempfile::tempdir;

    use super::*;
    use crate::ipc::connect;

    const OPTIONS: IpcListenerOptions = IpcListenerOptions {
        access: IpcAccess::Owner,
        read_timeout: Duration::from_millis(200),
        write_timeout: Duration::from_millis(200),
    };

    #[test]
    fn the_socket_and_its_directory_are_private() {
        let temp = tempdir().unwrap();
        let private_dir = temp.path().join("private");
        let socket_path = private_dir.join("daemon.sock");
        let _listener = IpcListener::bind(&socket_path, OPTIONS).unwrap();
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&private_dir), 0o700);
        assert_eq!(mode(&socket_path), 0o600);
    }

    #[test]
    fn a_stale_socket_is_replaced_and_a_regular_file_is_kept() {
        let temp = tempdir().unwrap();
        let sentinel_path = temp.path().join("sentinel.sock");
        fs::write(&sentinel_path, "do not delete").unwrap();
        assert!(IpcListener::bind(&sentinel_path, OPTIONS).is_err());
        assert_eq!(fs::read_to_string(&sentinel_path).unwrap(), "do not delete");

        let stale_path = temp.path().join("stale.sock");
        drop(UnixListener::bind(&stale_path).unwrap());
        assert!(fs::symlink_metadata(&stale_path).is_ok());
        let _listener = IpcListener::bind(&stale_path, OPTIONS).unwrap();
        connect(&stale_path, Duration::ZERO).unwrap();
    }

    #[test]
    fn a_client_that_stops_in_the_middle_of_a_message_is_given_up() {
        let temp = tempdir().unwrap();
        let socket_path = temp.path().join("bounded.sock");
        let listener = IpcListener::bind(&socket_path, OPTIONS).unwrap();
        let shutdown = AtomicBool::new(false);
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        thread::scope(|scope| {
            scope.spawn(|| {
                listener.serve(
                    &shutdown,
                    |_| {},
                    move |mut stream| {
                        let _ = sender.send(crate::ipc::read_message(&mut stream).is_err());
                    },
                );
            });
            let mut stalled = connect(&socket_path, Duration::ZERO).unwrap();
            stalled.write_all(&[0x01]).unwrap();
            assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(true));
            shutdown.store(true, Ordering::Relaxed);
        });
        assert!(!socket_path.exists());
    }
}

#[cfg(all(test, windows))]
mod test_pipe_access {
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;

    use super::*;
    use crate::ipc::connect;

    /// The right to create another instance of a pipe, `FILE_CREATE_PIPE_INSTANCE`.
    const CREATE_PIPE_INSTANCE: u32 = 0x4;

    fn pipe_path(name: &str) -> PathBuf {
        PathBuf::from(format!(r"\\.\pipe\cli-tools-test-access-{}-{name}", std::process::id()))
    }

    /// Read the access rules back from a pipe handle.
    #[expect(unsafe_code, reason = "reading a security descriptor through the Win32 API")]
    fn stored_sddl(pipe: &IpcStream) -> String {
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let mut text: *mut u16 = std::ptr::null_mut();
        let mut length = 0_u32;
        // SAFETY: The handle is open, and both allocations are freed once after the text was copied.
        unsafe {
            let status = GetSecurityInfo(
                pipe.as_raw_handle(),
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut descriptor,
            );
            assert_eq!(status, 0);
            let converted = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &raw mut text,
                &raw mut length,
            );
            assert_ne!(converted, 0);
            let units = std::slice::from_raw_parts(text, length as usize);
            let sddl = String::from_utf16_lossy(units);
            LocalFree(text.cast());
            LocalFree(descriptor);
            sddl.trim_end_matches('\0').to_string()
        }
    }

    #[test]
    fn interactive_users_get_no_right_to_create_an_instance() {
        let security = PipeSecurity::new(IpcAccess::InteractiveUsers).unwrap();
        let pipe = create_pipe_instance(&pipe_path("stored"), &security, true).unwrap();

        let sddl = stored_sddl(&pipe);

        let rule = sddl.split(['(', ')']).find(|rule| rule.ends_with(";;;IU")).unwrap();
        let rights = rule.split(';').nth(2).unwrap();
        let mask = u32::from_str_radix(rights.trim_start_matches("0x"), 16)
            .unwrap_or_else(|_| panic!("the rights should be a mask: {sddl}"));
        assert_eq!(mask, 0x0012_019B, "{sddl}");
        assert_eq!(mask & CREATE_PIPE_INSTANCE, 0, "{sddl}");
    }

    #[test]
    fn a_client_with_only_the_rights_of_interactive_users_connects_and_creates_no_instance() {
        // The rule of interactive users alone, for everyone, since this process also owns the pipe.
        let sddl = IpcAccess::InteractiveUsers.sddl();
        let rule = sddl.rsplit('(').next().unwrap().replace("IU", "WD");
        let security = PipeSecurity::from_sddl(&format!("D:P({rule}")).unwrap();
        let path = pipe_path("limited");
        let server = create_pipe_instance(&path, &security, true).unwrap();

        assert!(create_pipe_instance(&path, &security, false).is_err());
        let client = connect(&path, Duration::from_secs(5)).unwrap();
        crate::ipc::write_message(&mut &client, b"hello").unwrap();
        assert_eq!(crate::ipc::read_message(&mut &server).unwrap(), b"hello");
    }
}
