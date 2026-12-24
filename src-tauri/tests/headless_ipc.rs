#![cfg(any(unix, windows))]
//! Real private IPC transport (Unix socket or Windows named pipe), CLI client,
//! and injected capture/engine/clipboard. No desktop, permissions, live
//! screenshots, or network required.
use async_trait::async_trait;
use clipocr::{core::*, ipc};
use std::sync::{mpsc, Arc, Mutex};

enum CaptureBehavior {
    Png,
    Error(CaptureError),
}

struct Capture {
    behavior: CaptureBehavior,
}

impl Capture {
    fn ok() -> Self {
        Self {
            behavior: CaptureBehavior::Png,
        }
    }
    fn err(e: CaptureError) -> Self {
        Self {
            behavior: CaptureBehavior::Error(e),
        }
    }
}

#[async_trait]
impl CaptureDevice for Capture {
    async fn capture(&self) -> Result<CapturedImage, CaptureError> {
        match self.behavior {
            CaptureBehavior::Png => {
                let mut png = std::io::Cursor::new(Vec::new());
                image::DynamicImage::new_rgb8(8, 8)
                    .write_to(&mut png, image::ImageFormat::Png)
                    .unwrap();
                Ok(CapturedImage::from_png(png.into_inner()))
            }
            CaptureBehavior::Error(e) => Err(e),
        }
    }
}

struct BlockingEngine {
    started: Arc<tokio::sync::Notify>,
    release: Mutex<mpsc::Receiver<()>>,
    text: &'static str,
}

impl OcrEngine for BlockingEngine {
    fn recognize(&self, _: &CapturedImage, _: &RecognizeOptions) -> Result<OcrResult, Failure> {
        self.started.notify_one();
        self.release.lock().unwrap().recv().unwrap();
        Ok(OcrResult {
            text: self.text.into(),
            confidence: None,
        })
    }
}

struct StaticEngine {
    text: &'static str,
    confidence: Option<f64>,
}

impl OcrEngine for StaticEngine {
    fn recognize(&self, _: &CapturedImage, _: &RecognizeOptions) -> Result<OcrResult, Failure> {
        Ok(OcrResult {
            text: self.text.into(),
            confidence: self.confidence,
        })
    }
}

struct Clip {
    fail: bool,
    writes: Mutex<Vec<String>>,
}

impl Clipboard for Clip {
    fn write_text(&self, text: &str) -> Result<(), Failure> {
        if self.fail {
            return Err(Failure::Clipboard);
        }
        self.writes.lock().unwrap().push(text.into());
        Ok(())
    }
}

struct Handler(Arc<Pipeline>);

#[async_trait]
impl ipc::RequestHandler for Handler {
    async fn capture(&self) -> Outcome {
        let options = RecognizeOptions::new("en-US");
        self.0.run_with_options(&options, false, &()).await
    }
}

struct TestServer {
    #[cfg(unix)]
    task: Option<tokio::task::JoinHandle<()>>,
    #[cfg(windows)]
    handle: Option<ipc::ServerHandle>,
}

impl TestServer {
    fn start(root: &std::path::Path, handler: Arc<dyn ipc::RequestHandler>) -> Self {
        #[cfg(unix)]
        {
            let listener = ipc::bind(root).unwrap();
            let task = tokio::spawn(ipc::serve(listener, handler));
            Self { task: Some(task) }
        }
        #[cfg(windows)]
        {
            let handle = ipc::spawn_server(root.to_owned(), handler).unwrap();
            Self {
                handle: Some(handle),
            }
        }
    }

    async fn shutdown(&mut self) {
        #[cfg(unix)]
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
        #[cfg(windows)]
        if let Some(mut handle) = self.handle.take() {
            handle.shutdown();
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(task) = self.task.take() {
            task.abort();
        }
        #[cfg(windows)]
        if let Some(mut handle) = self.handle.take() {
            handle.shutdown();
        }
    }
}

fn run_client(path: &std::path::Path) -> Outcome {
    #[cfg(unix)]
    {
        ipc::client(path)
    }
    #[cfg(windows)]
    {
        ipc::named_client(path)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_cli_requests_report_real_terminal_clipboard_outcome() {
    for (text, fail, expected) in [
        ("synthetic text", false, Status::Copied),
        ("", false, Status::Empty),
        ("synthetic text", true, Status::Failed),
    ] {
        let root = tempfile::tempdir().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let (release_tx, release) = mpsc::channel();
        let clip = Arc::new(Clip {
            fail,
            writes: Mutex::new(vec![]),
        });
        let pipeline = Arc::new(Pipeline::new(
            Arc::new(Capture::ok()),
            Arc::new(BlockingEngine {
                started: started.clone(),
                release: Mutex::new(release),
                text,
            }),
            clip.clone(),
        ));
        let handler = Arc::new(Handler(pipeline));
        let mut server = TestServer::start(root.path(), handler);
        let path = root.path().to_owned();
        let first = tokio::task::spawn_blocking(move || run_client(&path));
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let path = root.path().to_owned();
        let second = tokio::task::spawn_blocking(move || run_client(&path))
            .await
            .unwrap();
        assert_eq!(second.status, Status::InProgress);
        assert_eq!(second.exit_code(), 5);
        release_tx.send(()).unwrap();
        let result = first.await.unwrap();
        assert_eq!(result.status, expected);
        assert_eq!(
            clip.writes.lock().unwrap().len(),
            usize::from(expected == Status::Copied)
        );
        if fail {
            assert_eq!(result.reason, Some(Failure::Clipboard));
            assert_ne!(result.exit_code(), 0);
        }
        server.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipc_reports_cancelled_permission_denied_low_confidence_and_timeout() {
    let cases = [
        (
            "cancelled",
            Capture::err(CaptureError::Cancelled),
            StaticEngine {
                text: "unused",
                confidence: None,
            },
            Status::Cancelled,
            None,
            2,
        ),
        (
            "permission_denied",
            Capture::err(CaptureError::PermissionDenied),
            StaticEngine {
                text: "unused",
                confidence: None,
            },
            Status::PermissionDenied,
            None,
            4,
        ),
        (
            "low_confidence",
            Capture::ok(),
            StaticEngine {
                text: "noisy ocr",
                confidence: Some(0.1),
            },
            Status::LowConfidence,
            None,
            7,
        ),
        (
            "timeout",
            Capture::err(CaptureError::Failed(Failure::Timeout)),
            StaticEngine {
                text: "unused",
                confidence: None,
            },
            Status::Failed,
            Some(Failure::Timeout),
            6,
        ),
    ];

    for (label, capture, engine, expected_status, expected_reason, expected_exit) in cases {
        let root = tempfile::tempdir().unwrap();
        let clip = Arc::new(Clip {
            fail: false,
            writes: Mutex::new(vec![]),
        });
        let pipeline = Arc::new(Pipeline::new(
            Arc::new(capture),
            Arc::new(engine),
            clip.clone(),
        ));
        let mut server = TestServer::start(root.path(), Arc::new(Handler(pipeline)));
        let path = root.path().to_owned();
        let outcome = tokio::task::spawn_blocking(move || run_client(&path))
            .await
            .unwrap();
        assert_eq!(outcome.status, expected_status, "case {label}");
        assert_eq!(outcome.reason, expected_reason, "case {label}");
        assert_eq!(outcome.exit_code(), expected_exit, "case {label}");
        assert!(
            clip.writes.lock().unwrap().is_empty(),
            "case {label} must not write clipboard"
        );
        if expected_status == Status::PermissionDenied {
            assert_eq!(outcome.settings_url.as_deref(), Some(PERMISSION_LINK));
        }
        server.shutdown().await;
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_socket_rejects_malformed_and_oversized_requests_without_dispatch() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct SpyHandler(AtomicBool);
    #[async_trait]
    impl ipc::RequestHandler for SpyHandler {
        async fn capture(&self) -> Outcome {
            self.0.store(true, Ordering::SeqCst);
            Outcome::new(Status::Copied)
        }
    }

    let root = tempfile::tempdir().unwrap();
    let handler = Arc::new(SpyHandler(AtomicBool::new(false)));
    let mut server = TestServer::start(root.path(), handler.clone());
    let sock_path = root.path().join("cli.sock");

    let oversized = vec![b'A'; ipc::MAX_REQUEST_BYTES + 128];
    for (is_oversized, payload) in [
        (false, b"--quit\n".as_slice()),
        (false, b"--capture-ocr\n--engine=remote".as_slice()),
        (
            false,
            br#"{"action":"capture","overrides":{"engine":"remote"}}"#.as_slice(),
        ),
        (
            false,
            br#"{"action":"capture","unknown_top":true}"#.as_slice(),
        ),
        (true, oversized.as_slice()),
    ] {
        let mut stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        if let Err(e) = stream.write_all(payload).await {
            assert!(
                is_oversized
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                    ),
                "unexpected write error: {e}"
            );
        }
        let _ = stream.shutdown().await;
        let mut reply = Vec::new();
        match stream.read_to_end(&mut reply).await {
            Ok(_) => {}
            Err(e)
                if is_oversized
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
                    ) => {}
            Err(e) => panic!("unexpected read error: {e}"),
        }
        if !reply.is_empty() || !is_oversized {
            let out: Outcome = serde_json::from_slice(&reply).unwrap();
            assert_eq!(out.status, Status::Failed);
            assert_eq!(out.reason, Some(Failure::Unavailable));
        }
    }
    assert!(
        !handler.0.load(Ordering::SeqCst),
        "malformed/oversized requests must never dispatch capture"
    );
    server.shutdown().await;
}

#[cfg(unix)]
#[test]
fn unix_bind_rejects_unsafe_existing_non_socket_and_symlink() {
    let root = tempfile::tempdir().unwrap();
    let sock = root.path().join("cli.sock");
    std::fs::write(&sock, b"not a socket").unwrap();
    assert_eq!(ipc::bind(root.path()).unwrap_err(), Failure::UnsafeStorage);
    std::fs::remove_file(&sock).unwrap();
    std::os::unix::fs::symlink(root.path(), &sock).unwrap();
    assert_eq!(ipc::bind(root.path()).unwrap_err(), Failure::UnsafeStorage);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_ipc_shutdown_releases_socket_and_allows_restart_rebind_handoff() {
    let root = tempfile::tempdir().unwrap();
    let clip = Arc::new(Clip {
        fail: false,
        writes: Mutex::new(vec![]),
    });
    let pipeline = Arc::new(Pipeline::new(
        Arc::new(Capture::ok()),
        Arc::new(StaticEngine {
            text: "before restart",
            confidence: Some(0.95),
        }),
        clip.clone(),
    ));

    // Instance 1 binds and serves with a clean UnixServerHandle.
    let listener1 = ipc::bind(root.path()).unwrap();
    let (tx1, rx1) = tokio::sync::oneshot::channel();
    let mut handle1 = ipc::UnixServerHandle::new(tx1, root.path());
    let task1 = tokio::spawn(ipc::serve_with_shutdown(
        listener1,
        Arc::new(Handler(pipeline.clone())),
        rx1,
    ));

    let p = root.path().to_owned();
    let out1 = tokio::task::spawn_blocking(move || run_client(&p))
        .await
        .unwrap();
    assert_eq!(out1.status, Status::Copied);

    // Self-update restart shutdown: signal server, remove owned socket, await loop exit.
    handle1.shutdown();
    tokio::time::timeout(std::time::Duration::from_secs(2), task1)
        .await
        .expect("unix ipc server must exit promptly on shutdown")
        .unwrap();
    assert!(!root.path().join("cli.sock").exists());

    // Replacement instance 2 rebinds immediately on the same profile dir and serves.
    let listener2 = ipc::bind(root.path()).unwrap();
    let (tx2, rx2) = tokio::sync::oneshot::channel();
    let mut handle2 = ipc::UnixServerHandle::new(tx2, root.path());
    let task2 = tokio::spawn(ipc::serve_with_shutdown(
        listener2,
        Arc::new(Handler(pipeline)),
        rx2,
    ));

    let p = root.path().to_owned();
    let out2 = tokio::task::spawn_blocking(move || run_client(&p))
        .await
        .unwrap();
    assert_eq!(out2.status, Status::Copied);

    handle2.shutdown();
    tokio::time::timeout(std::time::Duration::from_secs(2), task2)
        .await
        .expect("replacement unix ipc server must exit promptly")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipc_blocks_capture_only_during_install_swap_and_allows_during_download() {
    use clipocr::update::{HttpResponse, TransportError, UpdateManager, UpdateTransport};

    struct OneRelease;
    impl UpdateTransport for OneRelease {
        fn get(
            &self,
            _url: &str,
            _timeout: std::time::Duration,
            _max_body: usize,
        ) -> Result<HttpResponse, TransportError> {
            Ok(HttpResponse {
                status: 200,
                location: None,
                retry_after: None,
                body: br#"{"version":"0.7.0","notes_url":"https://github.com/cortexuvula/clip-ocr/releases/tag/v0.7.0"}"#
                    .to_vec(),
            })
        }
    }

    struct UpdateAwareHandler {
        pipeline: Arc<Pipeline>,
        update: Arc<UpdateManager>,
    }

    #[async_trait]
    impl ipc::RequestHandler for UpdateAwareHandler {
        async fn capture(&self) -> Outcome {
            if self.update.is_applying_install() {
                return Outcome::new(Status::InProgress);
            }
            let options = RecognizeOptions::new("en-US");
            self.pipeline.run_with_options(&options, false, &()).await
        }
    }

    let root = tempfile::tempdir().unwrap();
    let clip = Arc::new(Clip {
        fail: false,
        writes: Mutex::new(vec![]),
    });
    let pipeline = Arc::new(Pipeline::new(
        Arc::new(Capture::ok()),
        Arc::new(StaticEngine {
            text: "ocr text",
            confidence: Some(0.95),
        }),
        clip.clone(),
    ));
    let update = Arc::new(UpdateManager::with_version(
        Arc::new(OneRelease),
        true,
        "0.6.0",
    ));
    update.request_manual();
    let check_lease = update.tick(std::time::Instant::now(), false).unwrap();
    update.run_check(&check_lease, std::time::SystemTime::UNIX_EPOCH);
    drop(check_lease);

    let (install_lease, _cancel_rx) = update.begin_download("0.7.0".into()).unwrap();
    let mut server = TestServer::start(
        root.path(),
        Arc::new(UpdateAwareHandler {
            pipeline,
            update: update.clone(),
        }),
    );

    // During Downloading: CLI --capture-ocr MUST succeed.
    let p = root.path().to_owned();
    let during_download = tokio::task::spawn_blocking(move || run_client(&p))
        .await
        .unwrap();
    assert_eq!(during_download.status, Status::Copied);
    assert_eq!(clip.writes.lock().unwrap().len(), 1);

    // Transition to Installing: CLI --capture-ocr MUST return InProgress (exit 5) without touching clipboard.
    assert!(update.begin_install(&install_lease, "0.7.0".into()));
    let p = root.path().to_owned();
    let during_install = tokio::task::spawn_blocking(move || run_client(&p))
        .await
        .unwrap();
    assert_eq!(during_install.status, Status::InProgress);
    assert_eq!(during_install.exit_code(), 5);
    assert_eq!(clip.writes.lock().unwrap().len(), 1);

    // After install failure recovery: CLI --capture-ocr succeeds again.
    update.fail_install(&install_lease, clipocr::update::CheckReason::InstallFailed);
    drop(install_lease);
    let p = root.path().to_owned();
    let after_fail = tokio::task::spawn_blocking(move || run_client(&p))
        .await
        .unwrap();
    assert_eq!(after_fail.status, Status::Copied);
    assert_eq!(clip.writes.lock().unwrap().len(), 2);

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_json_ipc_supports_overrides_opt_in_text_and_rejects_unknown_fields() {
    struct RichHandler {
        pipeline: Arc<Pipeline>,
    }

    #[async_trait]
    impl ipc::RequestHandler for RichHandler {
        async fn capture(&self) -> Outcome {
            let options = RecognizeOptions::new("en-US");
            self.pipeline.run_with_options(&options, false, &()).await
        }

        async fn handle(&self, req: ipc::IpcRequest) -> ipc::IpcResponse {
            match req {
                ipc::IpcRequest::Capture {
                    overrides,
                    return_text,
                } => {
                    let mut opts =
                        RecognizeOptions::new(overrides.language.unwrap_or_else(|| "en-US".into()));
                    opts.code_mode = overrides.code_mode.unwrap_or(false);
                    opts.table_mode = overrides.table_mode.unwrap_or(false);
                    let collapse = overrides.collapse_line_breaks.unwrap_or(false);
                    let reflow = overrides.smart_reflow.unwrap_or(false);
                    let append = overrides.append.unwrap_or(false);
                    let write_clip = overrides.write_clipboard.unwrap_or(true);
                    let (outcome, text) = self
                        .pipeline
                        .run_capture_with_overrides(opts, collapse, reflow, append, write_clip, &())
                        .await;
                    ipc::IpcResponse {
                        outcome,
                        text: if return_text { text } else { None },
                        languages: None,
                        status_info: None,
                    }
                }
                ipc::IpcRequest::ListLanguages => ipc::IpcResponse {
                    outcome: Outcome::new(Status::Copied),
                    text: None,
                    languages: Some(vec!["en-US".into(), "fr-FR".into()]),
                    status_info: None,
                },
                ipc::IpcRequest::Status => ipc::IpcResponse {
                    outcome: Outcome::new(Status::Copied),
                    text: None,
                    languages: None,
                    status_info: Some(ipc::IpcStatusInfo {
                        version: "0.9.0".into(),
                        engine: EngineId::current_platform(),
                        language: "en-US".into(),
                        hotkey: "Cmd+Alt+X".into(),
                        hotkey_active: true,
                        shortcuts_paused: false,
                        permission_granted: true,
                        ipc_bound: true,
                        is_wayland: false,
                        supports_repeat_region: false,
                        last_status: None,
                    }),
                },
                _ => ipc::IpcResponse::failed(Failure::Unsupported),
            }
        }
    }

    let root = tempfile::tempdir().unwrap();
    let clip = Arc::new(Clip {
        fail: false,
        writes: Mutex::new(vec![]),
    });
    let pipeline = Arc::new(Pipeline::new(
        Arc::new(Capture::ok()),
        Arc::new(StaticEngine {
            text: "hello\nworld",
            confidence: Some(0.95),
        }),
        clip.clone(),
    ));
    let mut server = TestServer::start(root.path(), Arc::new(RichHandler { pipeline }));

    // 1. Default legacy `--capture-ocr` omits text and writes clipboard.
    let p = root.path().to_owned();
    let legacy = tokio::task::spawn_blocking(move || run_client(&p))
        .await
        .unwrap();
    assert_eq!(legacy.status, Status::Copied);
    assert_eq!(clip.writes.lock().unwrap().as_slice(), ["hello\nworld"]);

    // 2. Typed JSON with collapse + no-clipboard + return_text returns text without touching clipboard.
    let p = root.path().to_owned();
    let req = ipc::IpcRequest::Capture {
        overrides: ipc::IpcCaptureOverrides {
            collapse_line_breaks: Some(true),
            write_clipboard: Some(false),
            ..ipc::IpcCaptureOverrides::default()
        },
        return_text: true,
    };
    let resp = tokio::task::spawn_blocking(move || ipc::send_request(&p, &req))
        .await
        .unwrap();
    assert_eq!(resp.outcome.status, Status::Copied);
    assert_eq!(resp.text.as_deref(), Some("hello world"));
    assert_eq!(clip.writes.lock().unwrap().len(), 1);

    // 3. Status and ListLanguages return typed diagnostics/languages.
    let p = root.path().to_owned();
    let status_resp =
        tokio::task::spawn_blocking(move || ipc::send_request(&p, &ipc::IpcRequest::Status))
            .await
            .unwrap();
    assert_eq!(status_resp.outcome.status, Status::Copied);
    assert_eq!(
        status_resp.status_info.as_ref().map(|s| s.version.as_str()),
        Some("0.9.0")
    );

    let p = root.path().to_owned();
    let langs_resp =
        tokio::task::spawn_blocking(move || ipc::send_request(&p, &ipc::IpcRequest::ListLanguages))
            .await
            .unwrap();
    assert_eq!(
        langs_resp.languages,
        Some(vec!["en-US".to_owned(), "fr-FR".to_owned()])
    );

    server.shutdown().await;
}
