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

    let oversized = vec![b'A'; 128];
    for (is_oversized, payload) in [
        (false, b"--quit\n".as_slice()),
        (false, b"--capture-ocr\n--engine=remote".as_slice()),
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
