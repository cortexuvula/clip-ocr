//! Local request/reply supplements Tauri's single-instance plugin: that plugin's
//! fire-and-forget callback cannot provide the CLI's terminal exit contract.
use crate::core::{Failure, Outcome};
use async_trait::async_trait;
#[cfg(windows)]
use std::path::PathBuf;
use std::{path::Path, sync::Arc, time::Duration};
pub const REQUEST: &[u8] = b"--capture-ocr\n";
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(640);
const COLD_START_TIMEOUT: Duration = Duration::from_secs(20);
const COLD_START_POLL: Duration = Duration::from_millis(50);
pub fn wants_capture(args: &[String]) -> bool {
    args.len() == 2 && args[1] == "--capture-ocr"
}
#[async_trait]
pub trait RequestHandler: Send + Sync {
    async fn capture(&self) -> Outcome;
}

#[cfg(unix)]
pub fn bind(root: &Path) -> Result<std::os::unix::net::UnixListener, Failure> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    let path = root.join("cli.sock");
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if !meta.file_type().is_socket()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o777 != 0o600
        {
            return Err(Failure::UnsafeStorage);
        }
        std::fs::remove_file(&path).map_err(|_| Failure::Unavailable)?;
    }
    let listener =
        std::os::unix::net::UnixListener::bind(&path).map_err(|_| Failure::Unavailable)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|_| Failure::UnsafeStorage)?;
    listener
        .set_nonblocking(true)
        .map_err(|_| Failure::Unavailable)?;
    Ok(listener)
}
#[cfg(unix)]
fn is_transient_accept_error(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
    ) {
        return true;
    }
    matches!(
        err.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    )
}
#[cfg(unix)]
pub async fn serve(listener: std::os::unix::net::UnixListener, handler: Arc<dyn RequestHandler>) {
    let Ok(listener) = tokio::net::UnixListener::from_std(listener) else {
        return;
    };
    let slots = Arc::new(tokio::sync::Semaphore::new(16));
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) if is_transient_accept_error(&err) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            Err(_) => break,
        };
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let handler = handler.clone();
        tokio::spawn(async move {
            let _permit = permit;
            respond(stream, handler).await;
        });
    }
}
#[cfg(unix)]
async fn respond(mut stream: tokio::net::UnixStream, handler: Arc<dyn RequestHandler>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut request = Vec::new();
    let read = tokio::time::timeout(
        Duration::from_secs(2),
        (&mut stream).take(64).read_to_end(&mut request),
    )
    .await;
    let out = if matches!(read, Ok(Ok(_))) && request == REQUEST {
        // Catch unexpected orchestration panic as a failed terminal response.
        match tokio::spawn(async move { handler.capture().await }).await {
            Ok(out) => out,
            Err(_) => Outcome::failed(Failure::Engine),
        }
    } else {
        Outcome::failed(Failure::Unavailable)
    };
    if let Ok(mut bytes) = serde_json::to_vec(&out) {
        bytes.push(b'\n');
        let _ = stream.write_all(&bytes).await;
    }
}
#[cfg(unix)]
fn connect_or_launch(
    root: &Path,
    launch: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<std::os::unix::net::UnixStream> {
    use fs2::FileExt;
    use std::{
        os::unix::{fs::OpenOptionsExt, net::UnixStream},
        time::Instant,
    };
    let path = root.join("cli.sock");
    if let Ok(stream) = UnixStream::connect(&path) {
        return Ok(stream);
    }
    // Serialize cold-start launchers, NOT captures. Concurrent captures must
    // receive in_progress, not queue another picker behind a long-held file lock.
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(root.join("launch.lock"))?;
    lock.lock_exclusive()?;
    if let Ok(stream) = UnixStream::connect(&path) {
        return Ok(stream);
    }
    launch()?;
    let start = Instant::now();
    loop {
        if let Ok(stream) = UnixStream::connect(&path) {
            return Ok(stream);
        }
        if start.elapsed() > COLD_START_TIMEOUT {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(COLD_START_POLL);
    }
}
#[cfg(unix)]
pub fn client(root: &Path) -> Outcome {
    use std::{
        io::{Read, Write},
        os::unix::process::CommandExt,
        process::{Command, Stdio},
    };
    let fail = || Outcome::failed(Failure::Unavailable);
    let connection = connect_or_launch(root, || {
        Command::new(std::env::current_exe()?)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(())
    });
    let Ok(mut stream) = connection else {
        return fail();
    };
    let _ = stream.set_read_timeout(Some(CLIENT_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
    if stream.write_all(REQUEST).is_err() || stream.shutdown(std::net::Shutdown::Write).is_err() {
        return fail();
    }
    let mut bytes = Vec::new();
    if stream.take(4096).read_to_end(&mut bytes).is_err() {
        return fail();
    }
    // Never retry a sent request: a lost response must not cause a second capture.
    serde_json::from_slice(&bytes).unwrap_or_else(|_| fail())
}

/// Maximum request frame read in one message (well above `REQUEST.len()`).
/// On Windows `PipeMode::Message`, any single write exceeding this triggers
/// `ERROR_MORE_DATA` (234), rejecting oversized requests immediately with
/// zero extra-byte probe delay.
#[cfg(any(windows, test))]
const MAX_REQUEST_FRAME: usize = 64;

/// Hard deadline for one request exchange; mirrors the Unix socket server's
/// 2s read deadline (and bounds a silent client that withholds its request).
#[cfg(any(windows, test))]
const REQUEST_DEADLINE: Duration = Duration::from_secs(2);

/// Pause after an instance creation attempt fails before retrying.
#[cfg(any(windows, test))]
const PIPE_RECYCLE_PAUSE: Duration = Duration::from_millis(25);

/// Total attempts (initial + retries) to bind the initial pipe instance
/// before `serve_blocking_with_ready` fails closed.
#[cfg(any(windows, test))]
const PIPE_CREATE_ATTEMPTS: u32 = 4;

/// Bounded message-framed responder behind the Windows named-pipe server (and
/// duplex streams in tests, which satisfy the same AsyncRead + AsyncWrite
/// contract as a NamedPipeServer). On Windows the pipe is created in
/// `PipeMode::Message`, so a single `read(&mut buf)` delivers the exact client
/// write boundary (or `ERROR_MORE_DATA` if larger than `MAX_REQUEST_FRAME`),
/// eliminating any post-request probe sleep while still failing closed on
/// `REQUEST + junk`.
#[cfg(any(windows, test))]
async fn respond_bounded<S>(mut stream: S, handler: Arc<dyn RequestHandler>) -> Outcome
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = [0u8; MAX_REQUEST_FRAME];
    let read = tokio::time::timeout(REQUEST_DEADLINE, stream.read(&mut buf)).await;
    // A 0-byte read or transport disconnect means the client is GONE (e.g., a
    // connect-and-drop readiness probe): skip the reply write.
    let client_gone = match &read {
        Ok(Ok(0)) => true,
        Ok(Err(e)) => matches!(
            e.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::UnexpectedEof
        ),
        _ => false,
    };
    let out = if let Ok(Ok(n)) = read {
        if n == REQUEST.len() && &buf[..n] == REQUEST {
            // Panic parity with the Unix responder (ipc.rs `respond`): a
            // panicking handler becomes a typed Engine failure instead of
            // unwinding through serve_blocking's block_on and silently
            // killing the clipocr-ipc thread until app restart.
            match tokio::spawn(async move { handler.capture().await }).await {
                Ok(out) => out,
                Err(_) => Outcome::failed(Failure::Engine),
            }
        } else {
            Outcome::failed(Failure::Unavailable)
        }
    } else {
        // Timeout or read error (including Windows ERROR_MORE_DATA = 234 on
        // messages exceeding MAX_REQUEST_FRAME): fail closed without dispatch.
        Outcome::failed(Failure::Unavailable)
    };
    if client_gone {
        // No reader left; never enter the reply-write block on this path.
        return out;
    }
    if let Ok(mut bytes) = serde_json::to_vec(&out) {
        bytes.push(b'\n');
        // Bound the reply too: a server-side pipe flush can block until the
        // client drains the pipe, so a silent client must not pin the
        // transport past the same deadline.
        let _ = tokio::time::timeout(REQUEST_DEADLINE, async {
            let _ = stream.write_all(&bytes).await;
            let _ = stream.flush().await;
        })
        .await;
    }
    out
}

/// Bounded CLI-side exchange for the Windows named-pipe transport (and duplex
/// streams in tests). Mirrors the Unix client's 2 s write / 640 s read timeout
/// and 4096-byte reply cap so a stalled server or impostor can neither hang
/// the CLI nor balloon its memory.
#[cfg(any(windows, test))]
async fn client_exchange_bounded<S>(
    mut stream: S,
    write_timeout: Duration,
    read_timeout: Duration,
) -> Outcome
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let fail = || Outcome::failed(Failure::Unavailable);
    let write_ok = tokio::time::timeout(write_timeout, async {
        stream.write_all(REQUEST).await?;
        // Flush the request. This is NOT a half-close on the pipe transport
        // (poll_shutdown is poll_flush there), which is exactly why the server
        // completes on the fixed request size instead of waiting for an EOF.
        let _ = stream.shutdown().await;
        Ok::<(), std::io::Error>(())
    })
    .await;
    if !matches!(write_ok, Ok(Ok(()))) {
        return fail();
    }
    let mut bytes = Vec::new();
    let read_ok =
        tokio::time::timeout(read_timeout, stream.take(4096).read_to_end(&mut bytes)).await;
    if !matches!(read_ok, Ok(Ok(_))) {
        return fail();
    }
    // Never retry a sent request: a lost response must not cause a second capture.
    serde_json::from_slice(&bytes).unwrap_or_else(|_| fail())
}

#[cfg(windows)]
mod named {
    use super::*;

    const ERROR_PIPE_BUSY: i32 = 231;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    pub fn pipe_name(root: &Path) -> String {
        // Windows named pipes are global; derive a per-profile name so two
        // users on one machine never collide. Hashing the private root gives a
        // stable, guess-resistant suffix without exposing the username.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        use std::hash::{Hash, Hasher};
        root.hash(&mut hasher);
        format!(r"\\.\pipe\clipocr-{:016x}", hasher.finish())
    }

    /// Create a named-pipe server instance protected by an explicit
    /// current-user-only SID DACL (`D:P(A;;GA;;;{user_sid})`), matching Unix's
    /// `0o600` owner-only socket boundary.
    fn create_owner_pipe(
        opts: &tokio::net::windows::named_pipe::ServerOptions,
        name: &str,
    ) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        use windows::core::{PCWSTR, PWSTR};
        use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
        use windows::Win32::Security::Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        };
        use windows::Win32::Security::{
            GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_USER,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        struct HandleGuard(HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                if !self.0.is_invalid() {
                    // SAFETY: `self.0` is an owned token handle opened by OpenProcessToken.
                    unsafe {
                        let _ = CloseHandle(self.0);
                    }
                }
            }
        }
        struct LocalFreeGuard(*mut std::ffi::c_void);
        impl Drop for LocalFreeGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: `self.0` was allocated by a Win32 Convert* API requiring LocalFree.
                    unsafe {
                        let _ = LocalFree(Some(HLOCAL(self.0)));
                    }
                }
            }
        }

        fn map_err<E>(_: E) -> std::io::Error {
            std::io::Error::other("owner-only pipe DACL failed")
        }
        let mut token = HANDLE::default();
        // SAFETY: queries the current process token with TOKEN_QUERY only.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(map_err)?;
        let _token_guard = HandleGuard(token);

        let mut len = 0u32;
        // SAFETY: length query with None buffer is documented to populate `len`.
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut len) };
        if len == 0 {
            return Err(std::io::Error::other("empty TokenUser length"));
        }
        let mut buf = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
        // SAFETY: `buf` is pointer-aligned and at least `len` bytes long.
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                len,
                &mut len,
            )
        }
        .map_err(map_err)?;
        // SAFETY: `GetTokenInformation(TokenUser)` populated a valid `TOKEN_USER` at `buf`.
        let user_sid = unsafe { (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid };

        let mut sid_pwstr = PWSTR::null();
        // SAFETY: `user_sid` points into `buf` which stays alive for this call.
        unsafe { ConvertSidToStringSidW(user_sid, &mut sid_pwstr) }.map_err(map_err)?;
        let _sid_guard = LocalFreeGuard(sid_pwstr.0.cast());
        // SAFETY: `sid_pwstr` is a NUL-terminated UTF-16 string from ConvertSidToStringSidW.
        let sid_str = unsafe { sid_pwstr.to_string() }.map_err(map_err)?;

        let sddl: Vec<u16> = format!("D:P(A;;GA;;;{sid_str})\0").encode_utf16().collect();
        let mut psd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is NUL-terminated UTF-16; `psd` is freed by `_sd_guard`.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut psd,
                None,
            )
        }
        .map_err(map_err)?;
        let _sd_guard = LocalFreeGuard(psd.0);

        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: psd.0,
            bInheritHandle: false.into(),
        };
        // SAFETY: `sa` and `psd` remain valid for the synchronous `CreateNamedPipeW` call.
        unsafe {
            opts.create_with_security_attributes_raw(
                name,
                (&mut sa as *mut SECURITY_ATTRIBUTES).cast(),
            )
        }
    }

    /// Resident (server) side: claim the pipe name exclusively once at startup
    /// (`first_pipe_instance(true)` + `PipeMode::Message` + owner-only SID DACL),
    /// signal initial bind readiness on `ready`, then on each accepted connection
    /// create the next listening instance immediately (without `first_pipe_instance`)
    /// and spawn the bounded responder so concurrent CLI requests connect
    /// immediately and receive `in_progress`.
    pub fn serve_blocking_with_ready(
        root: PathBuf,
        handler: Arc<dyn RequestHandler>,
        ready: Option<std::sync::mpsc::SyncSender<Result<(), Failure>>>,
    ) -> Result<(), Failure> {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(_) => {
                if let Some(tx) = ready {
                    let _ = tx.send(Err(Failure::Engine));
                }
                return Err(Failure::Engine);
            }
        };
        rt.block_on(async move {
            let name = pipe_name(&root);
            // Claim the pipe name exclusively on initial startup only.
            let mut init_opts = tokio::net::windows::named_pipe::ServerOptions::new();
            init_opts
                .first_pipe_instance(true)
                .pipe_mode(tokio::net::windows::named_pipe::PipeMode::Message);
            let mut server = {
                let mut attempt = 1;
                loop {
                    match create_owner_pipe(&init_opts, &name) {
                        Ok(s) => break s,
                        Err(_) if attempt < PIPE_CREATE_ATTEMPTS => {
                            attempt += 1;
                            tokio::time::sleep(PIPE_RECYCLE_PAUSE).await;
                        }
                        Err(_) => {
                            if let Some(tx) = ready {
                                let _ = tx.send(Err(Failure::Unavailable));
                            }
                            return Err(Failure::Unavailable);
                        }
                    }
                }
            };
            if let Some(tx) = ready {
                let _ = tx.send(Ok(()));
            }
            let mut next_opts = tokio::net::windows::named_pipe::ServerOptions::new();
            next_opts.pipe_mode(tokio::net::windows::named_pipe::PipeMode::Message);
            let slots = Arc::new(tokio::sync::Semaphore::new(16));
            loop {
                let connect_res = server.connect().await;
                // Create the next listening instance BEFORE handling the
                // connected client so the pipe always has an active listener
                // and lingering prior client handles never trigger
                // FILE_FLAG_FIRST_PIPE_INSTANCE ERROR_ACCESS_DENIED.
                let next_server = loop {
                    match create_owner_pipe(&next_opts, &name) {
                        Ok(s) => break s,
                        Err(_) => {
                            tokio::time::sleep(PIPE_RECYCLE_PAUSE).await;
                        }
                    }
                };
                let connected = std::mem::replace(&mut server, next_server);
                match connect_res {
                    Ok(()) => {
                        let Ok(permit) = slots.clone().try_acquire_owned() else {
                            drop(connected);
                            continue;
                        };
                        let handler = handler.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = respond_std(connected, handler).await;
                        });
                    }
                    Err(_) => drop(connected),
                }
            }
        })
    }

    #[cfg(test)]
    pub fn serve_blocking(root: PathBuf, handler: Arc<dyn RequestHandler>) -> Result<(), Failure> {
        serve_blocking_with_ready(root, handler, None)
    }
    async fn respond_std(
        pipe: tokio::net::windows::named_pipe::NamedPipeServer,
        handler: Arc<dyn RequestHandler>,
    ) -> Outcome {
        // Bounded read/deadline/exact-match contract; see respond_bounded.
        respond_bounded(pipe, handler).await
    }

    async fn try_open_existing(
        name: &str,
    ) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
        let busy_start = std::time::Instant::now();
        loop {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(name) {
                Ok(pipe) => return Ok(pipe),
                Err(e)
                    if e.raw_os_error() == Some(ERROR_PIPE_BUSY)
                        && busy_start.elapsed() < Duration::from_secs(2) =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub(super) async fn connect_or_launch(
        root: &Path,
        launch: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
        use fs2::FileExt;
        use std::time::Instant;
        let name = pipe_name(root);
        if let Ok(pipe) = try_open_existing(&name).await {
            return Ok(pipe);
        }
        // Serialize cold-start launchers, NOT captures (mirrors Unix launch.lock).
        let lock_path = root.join("launch.lock");
        let _lock = tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(lock_path)?;
            file.lock_exclusive()?;
            Ok(file)
        })
        .await
        .map_err(|_| std::io::Error::other("launch lock task failed"))??;
        if let Ok(pipe) = try_open_existing(&name).await {
            return Ok(pipe);
        }
        launch()?;
        let start = Instant::now();
        loop {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(&name) {
                Ok(pipe) => return Ok(pipe),
                Err(_) if start.elapsed() > COLD_START_TIMEOUT => {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                Err(_) => tokio::time::sleep(COLD_START_POLL).await,
            }
        }
    }

    /// CLI side: connect to the resident (cold-starting it if needed), send the
    /// request, and return the parsed terminal outcome without retrying.
    pub fn client(root: &Path) -> Outcome {
        use std::os::windows::process::CommandExt;
        let fail = || Outcome::failed(Failure::Unavailable);
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(_) => return fail(),
        };
        rt.block_on(async move {
            let Ok(pipe) = connect_or_launch(root, || {
                std::process::Command::new(std::env::current_exe()?)
                    .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()?;
                Ok(())
            })
            .await
            else {
                return fail();
            };
            client_exchange_bounded(pipe, CLIENT_WRITE_TIMEOUT, CLIENT_READ_TIMEOUT).await
        })
    }
}

/// Windows: spawn the named-pipe server on a dedicated thread and wait for its
/// initial exclusive owner-only bind to succeed (fail-closed parity with Unix
/// `ipc::bind`).
#[cfg(windows)]
pub fn spawn_server(root: PathBuf, handler: Arc<dyn RequestHandler>) -> Result<(), Failure> {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("clipocr-ipc".into())
        .spawn(move || {
            let _ = named::serve_blocking_with_ready(root, handler, Some(ready_tx));
        })
        .map_err(|_| Failure::Unavailable)?;
    ready_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| Failure::Unavailable)?
}

/// Windows CLI entry: connect (cold-starting the resident if needed), send the
/// capture request, and return the parsed terminal outcome.
#[cfg(windows)]
pub fn named_client(root: &Path) -> Outcome {
    named::client(root)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::core::Status;
    struct Handler(Outcome);
    #[async_trait]
    impl RequestHandler for Handler {
        async fn capture(&self) -> Outcome {
            self.0.clone()
        }
    }
    #[test]
    fn only_exact_capture_argv_is_accepted() {
        assert!(wants_capture(&["app".into(), "--capture-ocr".into()]));
        for args in [
            vec![],
            vec!["app".into()],
            vec![
                "app".into(),
                "--capture-ocr".into(),
                "--engine=remote".into(),
            ],
            vec!["app".into(), "--capture-ocr-selftest".into()],
        ] {
            assert!(!wants_capture(&args));
        }
    }
    #[tokio::test]
    async fn delegation_returns_terminal_outcomes_and_rejects_other_messages() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for status in [
            Status::Copied,
            Status::Cancelled,
            Status::Empty,
            Status::PermissionDenied,
            Status::InProgress,
            Status::Failed,
            Status::LowConfidence,
        ] {
            let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
            let expected = Outcome::new(status);
            let task = tokio::spawn(respond(server, Arc::new(Handler(expected.clone()))));
            client.write_all(REQUEST).await.unwrap();
            client.shutdown().await.unwrap();
            let mut bytes = Vec::new();
            client.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(serde_json::from_slice::<Outcome>(&bytes).unwrap(), expected);
            task.await.unwrap();
        }
        for bad in [
            b"--capture-ocr\n--engine=remote".as_slice(),
            b"--quit\n",
            b"",
            b"--capture-ocr-selftest\n",
        ] {
            let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
            let task = tokio::spawn(respond(
                server,
                Arc::new(Handler(Outcome::new(Status::Copied))),
            ));
            client.write_all(bad).await.unwrap();
            client.shutdown().await.unwrap();
            let mut bytes = Vec::new();
            client.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Outcome>(&bytes).unwrap().status,
                Status::Failed
            );
            task.await.unwrap();
        }
    }
    #[test]
    fn simultaneous_cold_clients_launch_one_resident() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Mutex,
        };
        let t = tempfile::tempdir().unwrap();
        let launches = Arc::new(AtomicUsize::new(0));
        let listener = Arc::new(Mutex::new(None));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let root = t.path().to_owned();
                let launches = launches.clone();
                let listener = listener.clone();
                std::thread::spawn(move || {
                    connect_or_launch(&root, || {
                        launches.fetch_add(1, Ordering::SeqCst);
                        *listener.lock().unwrap() = Some(bind(&root).unwrap());
                        Ok(())
                    })
                    .unwrap()
                })
            })
            .collect();
        for thread in threads {
            drop(thread.join().unwrap());
        }
        assert_eq!(launches.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn socket_refuses_symlink_or_non_socket() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("cli.sock"), b"synthetic").unwrap();
        assert!(bind(t.path()).is_err());
    }
    #[test]
    fn transient_accept_errors_are_classified_for_retry() {
        for code in [
            libc::EINTR,
            libc::EAGAIN,
            libc::ECONNABORTED,
            libc::ECONNRESET,
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
        ] {
            let err = std::io::Error::from_raw_os_error(code);
            assert!(
                is_transient_accept_error(&err),
                "errno {code} should be treated as transient"
            );
        }
        for code in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK] {
            let err = std::io::Error::from_raw_os_error(code);
            assert!(
                !is_transient_accept_error(&err),
                "errno {code} should be fatal"
            );
        }
    }
}

/// Contract tests for the bounded responder the Windows named-pipe server
/// delegates to. The Windows transport itself cannot run off-Windows, so the
/// same code path is exercised over tokio duplex streams, which satisfy the
/// same AsyncRead + AsyncWrite + Unpin contract as a NamedPipeServer.
#[cfg(test)]
mod respond_bounded_tests {
    use super::*;
    use crate::core::Status;
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Instant,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Hang-class regression guard: the transport deadline is 2s, so every
    /// healthy exchange must settle far inside this bound.
    const WATCHDOG: Duration = Duration::from_secs(8);

    struct CountingHandler {
        called: AtomicBool,
        out: Outcome,
    }

    impl CountingHandler {
        fn new(out: Outcome) -> Arc<Self> {
            Arc::new(Self {
                called: AtomicBool::new(false),
                out,
            })
        }

        fn was_called(&self) -> bool {
            self.called.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl RequestHandler for CountingHandler {
        async fn capture(&self) -> Outcome {
            self.called.store(true, Ordering::SeqCst);
            self.out.clone()
        }
    }

    /// One full client/server exchange, optionally half-closing the client
    /// write side; fails the test if the exchange outlives the watchdog.
    async fn exchange(
        payload: &[u8],
        half_close: bool,
        out: Outcome,
    ) -> (Vec<u8>, Arc<CountingHandler>) {
        tokio::time::timeout(WATCHDOG, async {
            let (mut client, server) = tokio::io::duplex(64);
            let handler = CountingHandler::new(out);
            let task = tokio::spawn(respond_bounded(server, handler.clone()));
            client.write_all(payload).await.unwrap();
            if half_close {
                client.shutdown().await.unwrap();
            }
            let mut bytes = Vec::new();
            client.read_to_end(&mut bytes).await.unwrap();
            task.await.unwrap();
            (bytes, handler)
        })
        .await
        .expect("exchange settled within the watchdog")
    }

    #[test]
    fn read_bounds_pin_the_shared_contract() {
        assert_eq!(REQUEST_DEADLINE, Duration::from_secs(2));
        assert_eq!(MAX_REQUEST_FRAME, 64);
        assert_eq!(CLIENT_WRITE_TIMEOUT, Duration::from_secs(2));
        assert_eq!(CLIENT_READ_TIMEOUT, Duration::from_secs(640));
        assert_eq!(COLD_START_TIMEOUT, Duration::from_secs(20));
        assert_eq!(COLD_START_POLL, Duration::from_millis(50));
        assert_eq!(PIPE_RECYCLE_PAUSE, Duration::from_millis(25));
        assert_eq!(PIPE_CREATE_ATTEMPTS, 4);
        assert_eq!(REQUEST.len(), 14);
    }

    #[tokio::test]
    async fn exact_request_dispatches_and_replies_with_each_terminal_status() {
        for status in [
            Status::Copied,
            Status::Cancelled,
            Status::Empty,
            Status::PermissionDenied,
            Status::InProgress,
            Status::Failed,
            Status::LowConfidence,
        ] {
            let expected = Outcome::new(status);
            let (bytes, handler) = exchange(REQUEST, true, expected.clone()).await;
            assert_eq!(serde_json::from_slice::<Outcome>(&bytes).unwrap(), expected);
            assert!(handler.was_called());
        }
    }

    #[tokio::test]
    async fn empty_eof_gets_no_reply_and_never_dispatches() {
        // Connect-and-drop probe (0 bytes before EOF): client_gone skips the
        // reply write and never dispatches.
        let (bytes, handler) = exchange(b"", true, Outcome::new(Status::Copied)).await;
        assert!(
            bytes.is_empty(),
            "empty EOF probe must get zero reply bytes (client gone)"
        );
        assert!(!handler.was_called(), "empty EOF probe must not dispatch");
    }

    #[tokio::test]
    async fn short_and_non_matching_payloads_are_rejected_without_dispatch() {
        for bad in [
            b"--quit\n".as_slice(),
            &REQUEST[..REQUEST.len() - 1],
            b"--capture-ocr\n--engine=remote".as_slice(),
            b"--capture-ocr-selftest\n".as_slice(),
        ] {
            let (bytes, handler) = exchange(bad, true, Outcome::new(Status::Copied)).await;
            assert_eq!(
                serde_json::from_slice::<Outcome>(&bytes).unwrap().status,
                Status::Failed,
                "payload {bad:?} must be rejected"
            );
            assert!(!handler.was_called());
        }
    }

    #[tokio::test]
    async fn request_plus_junk_fails_closed_immediately_in_message_frame() {
        let mut oversize = REQUEST.to_vec();
        oversize.extend_from_slice(b"--engine=remote");
        // Both with and without a half-close: a matching REQUEST prefix
        // followed by any trailing bytes must fail closed without dispatching.
        for half_close in [false, true] {
            let (bytes, handler) =
                exchange(&oversize, half_close, Outcome::new(Status::Copied)).await;
            assert_eq!(
                serde_json::from_slice::<Outcome>(&bytes).unwrap().status,
                Status::Failed
            );
            assert!(!handler.was_called());
        }
    }

    #[tokio::test]
    async fn silent_client_withholding_request_is_cut_off_by_the_read_deadline() {
        let started = Instant::now();
        // Connected client sends nothing and never closes: the read deadline
        // must end the exchange and reply Failed without dispatching.
        let (bytes, handler) = exchange(b"", false, Outcome::new(Status::Copied)).await;
        assert_eq!(
            serde_json::from_slice::<Outcome>(&bytes).unwrap().status,
            Status::Failed
        );
        assert!(!handler.was_called());
        assert!(
            started.elapsed() >= REQUEST_DEADLINE - Duration::from_millis(50),
            "failure must come from the deadline, not an early abort"
        );
    }

    #[tokio::test]
    async fn exact_request_without_eof_dispatches_without_probe_delay() {
        // Message-mode pipes deliver the exact client write in one read with no
        // half-close EOF and no 100 ms extra-byte probe delay.
        let expected = Outcome::new(Status::Copied);
        let started = Instant::now();
        let (bytes, handler) = exchange(REQUEST, false, expected.clone()).await;
        assert_eq!(serde_json::from_slice::<Outcome>(&bytes).unwrap(), expected);
        assert!(handler.was_called());
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "dispatch must complete immediately without waiting for EOF or probe sleep"
        );
    }

    struct PanickingHandler;

    #[async_trait]
    impl RequestHandler for PanickingHandler {
        async fn capture(&self) -> Outcome {
            panic!("synthetic handler panic");
        }
    }

    #[tokio::test]
    async fn panicking_handler_answers_engine_failure_and_returns_normally() {
        // Panic parity with the Unix responder: a panicking handler must
        // become a typed Engine-failure reply, and the responder must
        // RETURN (so serve_blocking's loop can serve the next request)
        // instead of unwinding through the server thread's block_on.
        let (mut client, server) = tokio::io::duplex(64);
        let task = tokio::spawn(respond_bounded(server, Arc::new(PanickingHandler)));
        client.write_all(REQUEST).await.unwrap();
        client.shutdown().await.unwrap();
        let mut bytes = Vec::new();
        client.read_to_end(&mut bytes).await.unwrap();
        let out: Outcome = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(out.status, Status::Failed);
        assert_eq!(out.reason, Some(Failure::Engine));
        assert_eq!(task.await.unwrap(), out);
    }

    #[tokio::test]
    async fn client_exchange_bounded_round_trips_with_respond_bounded() {
        let expected = Outcome::new(Status::Copied);
        let (client, server) = tokio::io::duplex(64);
        let handler = CountingHandler::new(expected.clone());
        let srv = tokio::spawn(respond_bounded(server, handler.clone()));
        let out = tokio::time::timeout(
            WATCHDOG,
            client_exchange_bounded(client, CLIENT_WRITE_TIMEOUT, CLIENT_READ_TIMEOUT),
        )
        .await
        .expect("round-trip settled within watchdog");
        assert_eq!(out, expected);
        assert!(handler.was_called());
        assert_eq!(srv.await.unwrap(), expected);
    }

    #[tokio::test]
    async fn client_exchange_bounded_times_out_on_stalled_server_read() {
        let (client, mut server) = tokio::io::duplex(64);
        let server_task = tokio::spawn(async move {
            let mut req = [0u8; REQUEST.len()];
            let _ = server.read_exact(&mut req).await;
            // Hold the stream open without replying past the client read timeout.
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let started = Instant::now();
        let out = tokio::time::timeout(
            WATCHDOG,
            client_exchange_bounded(
                client,
                Duration::from_millis(200),
                Duration::from_millis(120),
            ),
        )
        .await
        .expect("stalled server must be bounded by read timeout");
        assert_eq!(out, Outcome::failed(Failure::Unavailable));
        assert!(started.elapsed() >= Duration::from_millis(100));
        server_task.abort();
    }

    #[tokio::test]
    async fn client_exchange_bounded_times_out_on_stalled_write() {
        // Buffer smaller than REQUEST.len() with a peer that never reads forces
        // write_all to block until write_timeout fires.
        let (client, _server) = tokio::io::duplex(4);
        let started = Instant::now();
        let out = tokio::time::timeout(
            WATCHDOG,
            client_exchange_bounded(
                client,
                Duration::from_millis(120),
                Duration::from_millis(500),
            ),
        )
        .await
        .expect("stalled write must be bounded by write timeout");
        assert_eq!(out, Outcome::failed(Failure::Unavailable));
        assert!(started.elapsed() >= Duration::from_millis(100));
    }
}

/// Real-transport regression for the EOF-independent read: the CLI's
/// shutdown() delivers no EOF on the named-pipe transport (tokio's
/// NamedPipeClient maps poll_shutdown to poll_flush), so this drives the
/// actual serve_blocking + client pair end to end and asserts the exchange
/// completes on the fixed request size alone. Runs only on Windows — the
/// duplex tests above carry the shared logic on other hosts.
#[cfg(all(test, windows))]
mod named_pipe_tests {
    use super::*;
    use crate::core::Status;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::net::windows::named_pipe::ClientOptions;

    struct CountingHandler {
        called: AtomicBool,
    }

    #[async_trait]
    impl RequestHandler for CountingHandler {
        async fn capture(&self) -> Outcome {
            self.called.store(true, Ordering::SeqCst);
            Outcome::new(Status::Copied)
        }
    }

    /// Poll until the server has demonstrably rebound a fresh instance: the
    /// FIRST connect-and-drop consumes the instance serve_blocking initially
    /// parked on, and a SECOND successful connect proves the server finished
    /// that probe's dropped-handle exchange (the disconnect read surfaces as
    /// read_exact's UnexpectedEof, so the client-gone skip path returns
    /// without any reply write) and parked a new listening instance — a
    /// connected pipe instance never returns to listening, so only a rebound
    /// instance can accept the second connect. Both probes share the same
    /// 5s deadline.
    fn wait_until_listening(root: &Path) {
        let start = std::time::Instant::now();
        // Constructing a tokio named-pipe client registers it with a
        // reactor, so each open attempt must run inside a runtime. The
        // runtime is built here (not via #[tokio::test]) because
        // named::client below builds and block_ons its own.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut connected_probes = 0;
        while connected_probes < 2 {
            // Connect and drop immediately; the disconnect surfaces as
            // read_exact's UnexpectedEof, driving the client-gone skip
            // path (no reply write) and the rebind.
            match rt.block_on(async { ClientOptions::new().open(named::pipe_name(root)) }) {
                Ok(_) => connected_probes += 1,
                Err(_) if start.elapsed() < Duration::from_secs(5) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => panic!("pipe server never rebound a fresh instance"),
            }
        }
    }

    #[test]
    fn real_pipe_round_trip_dispatches_without_client_eof() {
        let root = tempfile::tempdir().unwrap();
        let handler = Arc::new(CountingHandler {
            called: AtomicBool::new(false),
        });
        let server_root = root.path().to_owned();
        let server_handler = handler.clone();
        // serve_blocking loops until pipe creation fails, so the thread is
        // intentionally left running for the rest of the test process.
        std::thread::Builder::new()
            .name("clipocr-test-pipe-server".into())
            .spawn(move || {
                let _ = named::serve_blocking(server_root, server_handler);
            })
            .unwrap();
        wait_until_listening(root.path());
        // The second probe's dropped-handle exchange takes the client-gone
        // skip path (no reply write), so the rebind follows the disconnect
        // within PIPE_RECYCLE_PAUSE; settle well past that window so the
        // real client's first open lands on the parked instance and never
        // takes the cold-start branch (which would spawn this test binary
        // as the "resident", recursively re-running the suite as a process
        // farm). serve_blocking parks on connect() with no deadline, so
        // once rebound there is no recycle cycle left to race: the instance
        // stays parked until this client opens it.
        std::thread::sleep(REQUEST_DEADLINE + Duration::from_millis(500));
        // A hang must fail the test, never the suite: bound the client call
        // with a watchdog instead of blocking the test thread indefinitely.
        let client_root = root.path().to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("clipocr-test-pipe-client".into())
            .spawn(move || {
                let _ = tx.send(named::client(&client_root));
            })
            .unwrap();
        let outcome = match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(outcome) => outcome,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("named::client did not finish the pipe exchange within 30s (hung exchange)")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("named::client thread ended without reporting an outcome")
            }
        };
        assert_eq!(outcome.status, Status::Copied);
        assert!(handler.called.load(Ordering::SeqCst));
    }

    #[test]
    fn lingering_client_handle_does_not_kill_pipe_server() {
        let root = tempfile::tempdir().unwrap();
        let handler = Arc::new(CountingHandler {
            called: AtomicBool::new(false),
        });
        let server_root = root.path().to_owned();
        let server_handler = handler.clone();
        std::thread::Builder::new()
            .name("clipocr-test-pipe-linger".into())
            .spawn(move || {
                let _ = named::serve_blocking(server_root, server_handler);
            })
            .unwrap();
        wait_until_listening(root.path());
        // Hold a client handle open without closing it well past the old ~100 ms
        // recycle budget; the server must keep serving subsequent CLI requests.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _lingering = rt.block_on(async {
            use tokio::io::AsyncWriteExt;
            let mut c = ClientOptions::new()
                .open(named::pipe_name(root.path()))
                .unwrap();
            let _ = c.write_all(&REQUEST[..4]).await;
            c
        });
        std::thread::sleep(Duration::from_millis(200));
        let outcome = named::client(root.path());
        assert_eq!(outcome.status, Status::Copied);
        assert!(handler.called.load(Ordering::SeqCst));
    }

    #[test]
    fn concurrent_clients_receive_in_progress_during_active_capture() {
        struct BlockingHandler {
            active: AtomicBool,
            started: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        #[async_trait]
        impl RequestHandler for BlockingHandler {
            async fn capture(&self) -> Outcome {
                if self
                    .active
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    return Outcome::new(Status::InProgress);
                }
                self.started.notify_one();
                self.release.notified().await;
                self.active.store(false, Ordering::SeqCst);
                Outcome::new(Status::Copied)
            }
        }
        let root = tempfile::tempdir().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let handler = Arc::new(BlockingHandler {
            active: AtomicBool::new(false),
            started: started.clone(),
            release: release.clone(),
        });
        let server_root = root.path().to_owned();
        std::thread::Builder::new()
            .name("clipocr-test-pipe-concurrent".into())
            .spawn(move || {
                let _ = named::serve_blocking(server_root, handler);
            })
            .unwrap();
        wait_until_listening(root.path());
        let first_root = root.path().to_owned();
        let first = std::thread::spawn(move || named::client(&first_root));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), started.notified())
                .await
                .unwrap();
        });
        let second = named::client(root.path());
        assert_eq!(second.status, Status::InProgress);
        assert_eq!(second.exit_code(), 5);
        release.notify_one();
        let first_outcome = first.join().unwrap();
        assert_eq!(first_outcome.status, Status::Copied);
    }

    #[test]
    fn simultaneous_cold_windows_clients_launch_one_resident() {
        use std::sync::atomic::AtomicUsize;
        let root = tempfile::tempdir().unwrap();
        let launches = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(CountingHandler {
            called: AtomicBool::new(false),
        });
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let root = root.path().to_owned();
                let launches = launches.clone();
                let handler = handler.clone();
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    rt.block_on(async {
                        named::connect_or_launch(&root, || {
                            launches.fetch_add(1, Ordering::SeqCst);
                            let server_root = root.clone();
                            let server_handler = handler.clone();
                            std::thread::spawn(move || {
                                let _ = named::serve_blocking(server_root, server_handler);
                            });
                            Ok(())
                        })
                        .await
                        .unwrap()
                    })
                })
            })
            .collect();
        for thread in threads {
            drop(thread.join().unwrap());
        }
        assert_eq!(launches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn spawn_server_reports_initial_bind_and_rejects_duplicate_pipe() {
        let root = tempfile::tempdir().unwrap();
        let handler = Arc::new(CountingHandler {
            called: AtomicBool::new(false),
        });
        assert!(spawn_server(root.path().to_owned(), handler.clone()).is_ok());
        // A second initial bind with first_pipe_instance(true) must fail closed.
        assert_eq!(
            spawn_server(root.path().to_owned(), handler),
            Err(Failure::Unavailable)
        );
    }
}
