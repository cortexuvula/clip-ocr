pub use crate::core::CaptureError;
#[cfg(target_os = "macos")]
use crate::core::InFlightGuard;
#[cfg(any(target_os = "macos", target_os = "linux", all(test, unix)))]
use crate::core::MAX_BYTES;
use crate::core::{CaptureDevice, CapturedImage, Failure};
use async_trait::async_trait;
#[cfg(target_os = "macos")]
use std::sync::{atomic::AtomicBool, Arc};
use std::{path::PathBuf, time::Duration};
pub const CAPTURE_DEADLINE: Duration = Duration::from_secs(600);
pub const OVERLAY_SELECT_TIMEOUT: Duration = Duration::from_secs(120);
/// Non-interactive deadline for grabbing a single frame after region selection
/// has already completed (Windows WGC frame grab, Linux `grim`).
pub const FRAME_CAPTURE_DEADLINE: Duration = Duration::from_secs(15);
/// Slow compositors may need this raised. The Windows overlay sleeps this long
/// after hiding its windows so the dim layer is gone before the frame grab.
pub const OVERLAY_HIDE_GRACE: Duration = Duration::from_millis(250);

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}
/// Explicit user gesture only; unlike preflight this may display a TCC prompt.
pub fn request_permission() {
    #[cfg(target_os = "macos")]
    unsafe {
        CGRequestScreenCaptureAccess();
    }
}
pub fn permission_granted() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { CGPreflightScreenCaptureAccess() }
    }
    #[cfg(target_os = "linux")]
    {
        // Wayland (wlroots/omarchy) does not gate screen capture behind a
        // permission grant the way macOS TCC does: grim/slurp capture what the
        // compositor shows. Report granted; the spawn itself fails loudly if
        // grim/slurp are missing or the session is X11 (grim exits non-zero).
        true
    }
    #[cfg(target_os = "windows")]
    {
        // Windows region capture draws its own overlay (monitor capture
        // needs no consent UI on 1903+). No separate permission gate
        // exists, so report granted; failures surface as capture errors.
        true
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        false
    }
}
#[cfg(target_os = "macos")]
trait ScreenPermission: Send + Sync {
    fn granted(&self) -> bool;
}
#[cfg(target_os = "macos")]
struct NativePermission;
#[cfg(target_os = "macos")]
impl ScreenPermission for NativePermission {
    fn granted(&self) -> bool {
        permission_granted()
    }
}
pub struct PlatformCapture {
    pub root: PathBuf,
    #[cfg(target_os = "macos")]
    live: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    permission: Arc<dyn ScreenPermission>,
}
impl PlatformCapture {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            #[cfg(target_os = "macos")]
            live: Arc::default(),
            #[cfg(target_os = "macos")]
            permission: Arc::new(NativePermission),
        }
    }
}
#[async_trait]
impl CaptureDevice for PlatformCapture {
    async fn capture(&self) -> Result<CapturedImage, CaptureError> {
        #[cfg(target_os = "macos")]
        {
            // Check EACH time. Without TCC, screencapture can return wallpaper!
            if !self.permission.granted() {
                return Err(CaptureError::PermissionDenied);
            }
            let lease = InFlightGuard::acquire(&self.live)
                .ok_or(CaptureError::Failed(Failure::Unavailable))?;
            let root = self.root.clone();
            let bytes = tokio::task::spawn_blocking(move || {
                let _lease = lease;
                let dir = crate::storage::capture_dir(&root).map_err(CaptureError::Failed)?;
                capture_with_command(&dir, CAPTURE_DEADLINE, |path| {
                    let mut cmd = std::process::Command::new("/usr/sbin/screencapture");
                    cmd.args(["-i", "-x", "-t", "png"]).arg(path);
                    Ok(cmd)
                })
            })
            .await
            .map_err(|_| CaptureError::Failed(Failure::Capture))??;
            Ok(CapturedImage::Png(bytes))
        }
        #[cfg(target_os = "linux")]
        {
            let bytes = tokio::task::spawn_blocking(capture_linux_png)
                .await
                .map_err(|_| CaptureError::Failed(Failure::Capture))??;
            Ok(CapturedImage::Png(bytes))
        }
        #[cfg(target_os = "windows")]
        {
            use std::sync::mpsc;
            use windows::Win32::Graphics::Dwm::DwmFlush;
            use windows_capture::{
                capture::GraphicsCaptureApiHandler,
                frame::Frame,
                graphics_capture_api::InternalCaptureControl,
                monitor::Monitor,
                settings::{
                    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
                    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
                },
            };

            // Region selection (Snipping-Tool style crosshair overlay, see
            // overlay_windows.rs) returns the validated HMONITOR, monitor-local
            // crop rect, and whether WDA_EXCLUDEFROMCAPTURE succeeded.
            tokio::task::spawn_blocking(move || {
                let selector = crate::overlay_windows::Win32RegionSelector;
                let selected = match selector.select_region_on_monitor()? {
                    Some(region) => region,
                    // Esc / right-click / click without drag.
                    None => return Err(CaptureError::Cancelled),
                };
                let hmon = selected.monitor;
                let local = selected.local;
                if hmon.is_invalid() {
                    return Err(CaptureError::Failed(Failure::Capture));
                }
                if selected.excluded_from_capture {
                    // Overlay windows were hidden from capture via
                    // WDA_EXCLUDEFROMCAPTURE; flush one DWM composition pass
                    // instead of paying the fixed 250 ms grace sleep.
                    // SAFETY: DwmFlush takes no pointers and synchronizes with DWM.
                    unsafe {
                        let _ = DwmFlush();
                    }
                } else {
                    std::thread::sleep(OVERLAY_HIDE_GRACE);
                }

                // Free-threaded WGC runs on its own thread so `collect_first_frame`
                // enforces `CAPTURE_DEADLINE` and stops stalled sessions cleanly.
                struct FirstFrame {
                    tx: mpsc::Sender<FrameMessage>,
                    local: crate::geometry::CaptureRect,
                }
                impl GraphicsCaptureApiHandler for FirstFrame {
                    type Flags = (mpsc::Sender<FrameMessage>, crate::geometry::CaptureRect);
                    type Error = Box<dyn std::error::Error + Send + Sync>;
                    fn new(
                        ctx: windows_capture::capture::Context<Self::Flags>,
                    ) -> Result<Self, Self::Error> {
                        let (tx, local) = ctx.flags;
                        Ok(FirstFrame { tx, local })
                    }
                    fn on_frame_arrived(
                        &mut self,
                        frame: &mut Frame<'_>,
                        capture_control: InternalCaptureControl,
                    ) -> Result<(), Self::Error> {
                        let buffer = frame.buffer()?;
                        let width = buffer.width();
                        let height = buffer.height();
                        // Guard via pure preflight BEFORE touching/copying pixels.
                        if !crate::geometry::region_preflight(width, height, self.local) {
                            let _ = self.tx.send(Err(Failure::Capture));
                            capture_control.stop();
                            return Ok(());
                        }
                        let mut scratch = Vec::new();
                        let nopad = buffer.as_nopadding_buffer(&mut scratch);
                        let result =
                            crate::geometry::crop_rgba_opaque(width, height, nopad, self.local)
                                .map(|pixels| (self.local.width, self.local.height, pixels))
                                .ok_or(Failure::Capture);
                        let _ = self.tx.send(result);
                        capture_control.stop();
                        Ok(())
                    }
                    fn on_closed(&mut self) -> Result<(), Self::Error> {
                        let _ = self.tx.send(Err(Failure::Capture));
                        Ok(())
                    }
                }

                let make_settings =
                    |cursor: CursorCaptureSettings,
                     border: DrawBorderSettings,
                     tx: mpsc::Sender<FrameMessage>| {
                        Settings::new(
                            Monitor::from_raw_hmonitor(hmon.0),
                            cursor,
                            border,
                            SecondaryWindowSettings::Default,
                            MinimumUpdateIntervalSettings::Default,
                            DirtyRegionSettings::Default,
                            ColorFormat::Rgba8,
                            (tx, local),
                        )
                    };
                // Hide cursor & yellow capture border when supported; fall back
                // to Default on older Windows builds that reject WithoutBorder.
                let (tx, rx) = mpsc::channel::<FrameMessage>();
                let (rx, control) = match FirstFrame::start_free_threaded(make_settings(
                    CursorCaptureSettings::WithoutCursor,
                    DrawBorderSettings::WithoutBorder,
                    tx,
                )) {
                    Ok(control) => (rx, control),
                    Err(_) => {
                        let (tx_fb, rx_fb) = mpsc::channel::<FrameMessage>();
                        let control = FirstFrame::start_free_threaded(make_settings(
                            CursorCaptureSettings::Default,
                            DrawBorderSettings::Default,
                            tx_fb,
                        ))
                        .map_err(|_| CaptureError::Failed(Failure::Capture))?;
                        (rx_fb, control)
                    }
                };
                collect_first_frame(rx, FRAME_CAPTURE_DEADLINE, local, move || {
                    let _ = control.stop();
                })
            })
            .await
            .map_err(|_| CaptureError::Failed(Failure::Capture))?
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            Err(CaptureError::Failed(Failure::Unsupported))
        }
    }
}

#[cfg(any(target_os = "windows", test))]
type CapturedFrame = (u32, u32, Vec<u8>);
#[cfg(any(target_os = "windows", test))]
type FrameMessage = Result<CapturedFrame, Failure>;

#[cfg(any(target_os = "windows", test))]
const STOP_DETACH_WINDOW: Duration = Duration::from_millis(500);

/// Map the result of waiting on the WGC frame channel, distinguishing
/// immediate capture/callback errors (`Disconnected` / `Ok(Err)`) from a real
/// `CAPTURE_DEADLINE` expiry (`Timeout`).
#[cfg(any(target_os = "windows", test))]
fn map_frame_recv(
    recv: Result<FrameMessage, std::sync::mpsc::RecvTimeoutError>,
) -> Result<CapturedFrame, CaptureError> {
    match recv {
        Ok(Ok(frame)) => Ok(frame),
        Ok(Err(e)) => Err(CaptureError::Failed(e)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(CaptureError::Failed(Failure::Capture))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err(CaptureError::Failed(Failure::Timeout))
        }
    }
}

/// Wait for the first cropped RGBA frame on `rx` within `deadline`, stopping
/// the capture session via `stop` (off-thread with a bounded detach window on
/// timeout so a wedged session cannot pin `Pipeline::in_flight`).
#[cfg(any(target_os = "windows", test))]
fn collect_first_frame(
    rx: std::sync::mpsc::Receiver<FrameMessage>,
    deadline: Duration,
    expected: crate::geometry::CaptureRect,
    stop: impl FnOnce() + Send + 'static,
) -> Result<CapturedImage, CaptureError> {
    let raw = rx.recv_timeout(deadline);
    if matches!(raw, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
        let stopper = std::thread::spawn(stop);
        let stopped_at = std::time::Instant::now();
        while !stopper.is_finished() && stopped_at.elapsed() < STOP_DETACH_WINDOW {
            std::thread::sleep(Duration::from_millis(5));
        }
        if stopper.is_finished() {
            let _ = stopper.join();
        }
    } else {
        stop();
    }
    let (w, h, pixels) = map_frame_recv(raw)?;
    if w != expected.width
        || h != expected.height
        || w == 0
        || h == 0
        || w > crate::core::MAX_DIMENSION
        || h > crate::core::MAX_DIMENSION
        || u64::from(w) * u64::from(h) > crate::core::MAX_PIXELS
        || pixels.len() != (w as usize) * (h as usize) * 4
    {
        return Err(CaptureError::Failed(Failure::Capture));
    }
    Ok(CapturedImage::Rgba {
        width: w,
        height: h,
        pixels,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(any(target_os = "linux", test))]
enum LinuxBackend {
    /// Wayland: try fast zero-file wlroots (`slurp` + `grim`), falling back to
    /// `xdg-desktop-portal` Screenshot on GNOME Mutter / KDE KWin.
    WlrootsThenPortal,
    /// X11 (`WAYLAND_DISPLAY` unset): `maim -s` over `capture_via_pipe`.
    X11Maim,
}

#[cfg(any(target_os = "linux", test))]
fn select_linux_backend(
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
) -> Option<LinuxBackend> {
    if wayland_display.is_some_and(|v| !v.trim().is_empty()) {
        Some(LinuxBackend::WlrootsThenPortal)
    } else if x11_display.is_some_and(|v| !v.trim().is_empty()) {
        Some(LinuxBackend::X11Maim)
    } else {
        None
    }
}

/// Classify `maim -s` non-zero exits: Esc / right-click cancellation reports
/// `CaptureError::Cancelled`; missing binary, display errors, or signal death
/// report `CaptureError::Failed(Failure::Capture)`.
#[cfg(any(target_os = "linux", test))]
fn classify_maim_error(exit_code: Option<i32>, stderr: &str) -> CaptureError {
    let lower = stderr.to_ascii_lowercase();
    let cancelled = exit_code == Some(1)
        && (lower.contains("selection was cancelled")
            || lower.contains("selection was canceled")
            || lower.contains("failed to detect a selection"));
    if cancelled {
        CaptureError::Cancelled
    } else {
        CaptureError::Failed(Failure::Capture)
    }
}

/// Decode a `file://` URI returned by `org.freedesktop.portal.Screenshot` into
/// an absolute local filesystem path, rejecting non-`file` schemes, non-local
/// hosts, malformed percent-escapes, and NUL bytes.
#[cfg(any(target_os = "linux", test))]
fn parse_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path_encoded = if let Some(after_local) = rest.strip_prefix("localhost/") {
        format!("/{after_local}")
    } else if rest.starts_with('/') {
        rest.to_owned()
    } else {
        // Non-local hostname or relative path.
        return None;
    };
    let bytes = path_encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            let decoded = ((hi << 4) | lo) as u8;
            if decoded == 0 {
                return None;
            }
            out.push(decoded);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return None;
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    if !decoded.starts_with('/') {
        return None;
    }
    let path = PathBuf::from(decoded);
    // Reject any `..` path traversal component (including percent-encoded %2e%2e).
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(path)
}

/// Single-connection `org.freedesktop.portal.Screenshot` client via PyGObject
/// (`gi.repository.Gio` + `GLib`). Opens ONE session D-Bus connection,
/// subscribes to the predicted unicast `Request.Response` path BEFORE calling
/// `Screenshot` (and also subscribes to the returned path if it differs), then
/// prints one structured line (`OK <uri>`, `CANCEL`, `TIMEOUT`, or `ERR`).
#[cfg(any(target_os = "linux", test))]
const PORTAL_SCREENSHOT_PY: &str = r#"import sys
import gi
gi.require_version("Gio", "2.0")
gi.require_version("GLib", "2.0")
from gi.repository import Gio, GLib

token = sys.argv[1]
timeout_ms = max(1, int(sys.argv[2]))
conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
sender = conn.get_unique_name().lstrip(":").replace(".", "_")
expected_path = f"/org/freedesktop/portal/desktop/request/{sender}/{token}"
loop = GLib.MainLoop()
state = {"done": False, "line": "ERR", "subs": []}

def finish(line):
    if state["done"]:
        return
    state["done"] = True
    state["line"] = line
    if loop.is_running():
        loop.quit()

def on_response(_conn, _sender, _path, _iface, _signal, params, *_extra):
    code, results = params.unpack()
    if code == 1:
        finish("CANCEL")
    elif code == 0 and isinstance(results, dict):
        uri = results.get("uri")
        if isinstance(uri, str) and "\n" not in uri and "\r" not in uri:
            finish("OK " + uri)
        else:
            finish("ERR")
    else:
        finish("ERR")

def subscribe(path):
    sub_id = conn.signal_subscribe(
        "org.freedesktop.portal.Desktop",
        "org.freedesktop.portal.Request",
        "Response",
        path,
        None,
        Gio.DBusSignalFlags.NONE,
        on_response,
        None,
    )
    state["subs"].append(sub_id)

subscribe(expected_path)
try:
    res = conn.call_sync(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Screenshot",
        "Screenshot",
        GLib.Variant(
            "(sa{sv})",
            (
                "",
                {
                    "handle_token": GLib.Variant("s", token),
                    "interactive": GLib.Variant("b", True),
                },
            ),
        ),
        GLib.VariantType("(o)"),
        Gio.DBusCallFlags.NONE,
        10000,
        None,
    )
    actual_path = res.unpack()[0]
    if actual_path and actual_path != expected_path:
        subscribe(actual_path)
except Exception:
    finish("ERR")

if not state["done"]:
    GLib.timeout_add(timeout_ms, lambda: (finish("TIMEOUT"), False)[1])
    loop.run()

for sub_id in state["subs"]:
    conn.signal_unsubscribe(sub_id)

sys.stdout.write(state["line"] + "\n")
sys.stdout.flush()
"#;

/// Parse the structured stdout emitted by [`PORTAL_SCREENSHOT_PY`]
/// (`OK <file://...>`, `CANCEL`, `TIMEOUT`, or `ERR`).
#[cfg(any(target_os = "linux", test))]
fn parse_portal_response(stdout: &str) -> Result<PathBuf, CaptureError> {
    let line = stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line == "CANCEL" {
        return Err(CaptureError::Cancelled);
    }
    if line == "TIMEOUT" {
        return Err(CaptureError::Failed(Failure::Timeout));
    }
    if let Some(uri) = line.strip_prefix("OK ") {
        return parse_file_uri(uri.trim()).ok_or(CaptureError::Failed(Failure::Capture));
    }
    Err(CaptureError::Failed(Failure::Capture))
}

#[cfg(target_os = "linux")]
fn capture_linux_png() -> Result<Vec<u8>, CaptureError> {
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    let x11 = std::env::var("DISPLAY").ok();
    match select_linux_backend(wayland.as_deref(), x11.as_deref()) {
        Some(LinuxBackend::WlrootsThenPortal) => {
            match capture_via_pipe(FRAME_CAPTURE_DEADLINE, || {
                // slurp prints the selected region as "x,y WxH" on stdout.
                // grim -g captures exactly that region; "-" makes it write
                // the PNG to stdout, so no capture file ever exists.
                let geometry = slurp_geometry()?;
                let mut cmd = std::process::Command::new("grim");
                cmd.args(["-g", &geometry, "-t", "png", "-"]);
                Ok::<std::process::Command, CaptureError>(cmd)
            }) {
                Ok(bytes) => Ok(bytes),
                // Do not show a second picker if the user explicitly cancelled
                // or timed out, or if grim produced malformed PNG bytes.
                Err(CaptureError::Cancelled) => Err(CaptureError::Cancelled),
                Err(CaptureError::Failed(Failure::Timeout)) => {
                    Err(CaptureError::Failed(Failure::Timeout))
                }
                Err(CaptureError::Failed(Failure::InvalidPng)) => {
                    Err(CaptureError::Failed(Failure::InvalidPng))
                }
                // Missing slurp/grim or non-wlroots Wayland compositor (GNOME
                // Mutter / KDE KWin): fall back to xdg-desktop-portal.
                Err(_) => capture_via_portal(OVERLAY_SELECT_TIMEOUT),
            }
        }
        Some(LinuxBackend::X11Maim) => capture_via_pipe_with_classifier(
            OVERLAY_SELECT_TIMEOUT,
            || {
                let mut cmd = std::process::Command::new("maim");
                cmd.args(["-s", "-u", "-f", "png"]);
                Ok(cmd)
            },
            classify_maim_error,
        ),
        None => Err(CaptureError::Failed(Failure::Capture)),
    }
}

/// Open, validate, read, and ONLY THEN unlink a portal-returned screenshot
/// file. Never unlinks symlinks, FIFOs, foreign-owned files, oversized files,
/// non-PNGs, or paths replaced between open and unlink.
#[cfg(any(target_os = "linux", test))]
#[cfg(unix)]
fn read_and_remove_portal_file(path: &std::path::Path) -> Result<Vec<u8>, CaptureError> {
    // SAFETY: geteuid takes no arguments and has no memory preconditions.
    read_and_remove_portal_file_for_uid(path, unsafe { libc::geteuid() })
}

#[cfg(any(target_os = "linux", test))]
#[cfg(unix)]
fn read_and_remove_portal_file_for_uid(
    path: &std::path::Path,
    expected_uid: u32,
) -> Result<Vec<u8>, CaptureError> {
    use std::{
        fs::OpenOptions,
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };
    // O_NOFOLLOW rejects symlinks; O_NONBLOCK prevents blocking indefinitely if
    // a tampered/buggy reply points to a FIFO.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| CaptureError::Failed(Failure::Capture))?;
    let meta = file
        .metadata()
        .map_err(|_| CaptureError::Failed(Failure::Capture))?;
    if !meta.is_file()
        || meta.uid() != expected_uid
        || meta.len() == 0
        || meta.len() > MAX_BYTES as u64
    {
        return Err(CaptureError::Failed(Failure::Capture));
    }
    let mut bytes = Vec::new();
    Read::take(&file, MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| CaptureError::Failed(Failure::Capture))?;
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return Err(CaptureError::Failed(Failure::Capture));
    }
    if !crate::geometry::is_png(&bytes) {
        return Err(CaptureError::Failed(Failure::InvalidPng));
    }
    // Keep `file` open across lstat+unlink so the kernel cannot reuse
    // (dev, ino) while we verify the path still refers to the validated file.
    match std::fs::symlink_metadata(path) {
        Ok(lmeta)
            if !lmeta.file_type().is_symlink()
                && lmeta.is_file()
                && lmeta.dev() == meta.dev()
                && lmeta.ino() == meta.ino() =>
        {
            crate::storage::RemoveOnDrop(path.to_path_buf())
                .remove()
                .map_err(CaptureError::Failed)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Err(CaptureError::Failed(Failure::UnsafeStorage)),
    }
    drop(file);
    Ok(bytes)
}

/// Interactive Wayland screenshot via `org.freedesktop.portal.Screenshot`
/// driven over a single persistent session D-Bus connection (`python3 -B` +
/// `gi.repository.Gio`/`GLib`, zero new crate dependencies). Subscribes to the
/// unicast `Request.Response` signal on the same connection BEFORE invoking
/// `Screenshot`, bounds waits by `deadline`, and unlinks the returned temp file
/// only after validating it is a regular user-owned PNG.
#[cfg(target_os = "linux")]
fn capture_via_portal(deadline: Duration) -> Result<Vec<u8>, CaptureError> {
    use std::{
        io::Read,
        process::{Command, Stdio},
        thread,
        time::Instant,
    };

    let token = format!("clipocr_{}", uuid::Uuid::new_v4().simple());
    let timeout_ms = deadline
        .as_millis()
        .clamp(1, u128::from(u32::MAX))
        .to_string();
    let mut child = ChildGuard(
        Command::new("python3")
            .args(["-B", "-c", PORTAL_SCREENSHOT_PY, &token, &timeout_ms])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| CaptureError::Failed(Failure::Capture))?,
    );
    let start = Instant::now();
    let status = loop {
        match child.0.try_wait() {
            Ok(Some(status)) => break status,
            Err(_) => return Err(CaptureError::Failed(Failure::Capture)),
            Ok(None) if start.elapsed() >= deadline => {
                let _ = child.0.kill();
                let _ = child.0.wait();
                return Err(CaptureError::Failed(Failure::Timeout));
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
        }
    };
    let mut stdout_buf = Vec::new();
    child
        .0
        .stdout
        .take()
        .ok_or(CaptureError::Failed(Failure::Capture))?
        .take(4096)
        .read_to_end(&mut stdout_buf)
        .map_err(|_| CaptureError::Failed(Failure::Capture))?;
    drop(child);
    if !status.success() {
        return Err(CaptureError::Failed(Failure::Capture));
    }
    let stdout = String::from_utf8_lossy(&stdout_buf);
    let path = parse_portal_response(&stdout)?;
    read_and_remove_portal_file(&path)
}

/// Classify `slurp`'s exit status and outputs: user abort (exit 1 with
/// `"selection cancelled"` on stderr, or exit 0 with empty/zero-size selection)
/// maps to [`CaptureError::Cancelled`]; X11/compositor/runtime errors or signal
/// termination map to [`CaptureError::Failed`] (`Failure::Capture`).
#[cfg(any(target_os = "linux", test))]
fn classify_slurp_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<String, CaptureError> {
    if exit_code != Some(0) {
        let cancelled =
            exit_code == Some(1) && stderr.to_ascii_lowercase().contains("selection cancelled");
        return if cancelled {
            Err(CaptureError::Cancelled)
        } else {
            Err(CaptureError::Failed(Failure::Capture))
        };
    }
    let geometry = stdout.trim();
    if geometry.is_empty() {
        return Err(CaptureError::Cancelled);
    }
    let Some(rect) = crate::geometry::parse_slurp_geometry(geometry) else {
        return Err(CaptureError::Cancelled);
    };
    // Re-serialize through the canonical formatter so grim receives exactly the
    // grammar it accepts, regardless of slurp's output quirks.
    Ok(crate::geometry::slurp_geometry_string(rect))
}

#[cfg(any(target_os = "linux", test))]
#[cfg(unix)]
const STDERR_CAPTURE_CAP: usize = 8192;

#[cfg(any(target_os = "linux", test))]
#[cfg(unix)]
const SLURP_STDOUT_CAP: usize = 4096;

/// Drain a pipe to EOF while retaining at most the first `cap` bytes in memory,
/// preventing both pipe-full deadlocks and premature `SIGPIPE`.
#[cfg(any(target_os = "linux", test))]
#[cfg(unix)]
fn drain_bounded_head(mut reader: impl std::io::Read, cap: usize) -> std::io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if kept.len() < cap {
            let take = (cap - kept.len()).min(n);
            kept.extend_from_slice(&chunk[..take]);
        }
    }
    Ok(kept)
}

/// Drain a pipe to EOF while retaining at most the last `cap` bytes in memory,
/// so verbose Wayland/Mesa/X11 stderr logs (> 64 KiB) never deadlock the child
/// and the final error/cancellation line stays available for classification.
#[cfg(any(target_os = "linux", test))]
#[cfg(unix)]
fn drain_bounded_tail(mut reader: impl std::io::Read, cap: usize) -> Vec<u8> {
    use std::collections::VecDeque;
    if cap == 0 {
        let mut chunk = [0u8; 4096];
        while matches!(reader.read(&mut chunk), Ok(n) if n > 0) {}
        return Vec::new();
    }
    let mut kept = VecDeque::with_capacity(cap.min(4096));
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let slice = &chunk[..n];
                if slice.len() >= cap {
                    kept.clear();
                    kept.extend(&slice[slice.len() - cap..]);
                } else {
                    let overflow = (kept.len() + slice.len()).saturating_sub(cap);
                    if overflow > 0 {
                        kept.drain(..overflow);
                    }
                    kept.extend(slice);
                }
            }
        }
    }
    kept.into_iter().collect()
}

/// Wait up to `window` for a pipe-draining helper thread to finish before
/// detaching it, so a grandchild that inherited a write end cannot hang capture.
#[cfg(any(target_os = "linux", test))]
#[cfg(unix)]
fn join_with_detach_window<T>(handle: std::thread::JoinHandle<T>, window: Duration) -> Option<T> {
    let started = std::time::Instant::now();
    while !handle.is_finished() && started.elapsed() < window {
        std::thread::sleep(Duration::from_millis(5));
    }
    if handle.is_finished() {
        handle.join().ok()
    } else {
        None
    }
}

/// Execute a `slurp`-compatible command while concurrently draining BOTH stdout
/// and stderr (with bounded memory caps) so > 64 KiB of verbose stderr cannot
/// deadlock the child before exit.
#[cfg(any(target_os = "linux", test))]
#[cfg(unix)]
fn run_slurp_command(
    mut cmd: std::process::Command,
    deadline: Duration,
) -> Result<String, CaptureError> {
    use std::process::Stdio;
    let mut child = ChildGuard(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| CaptureError::Failed(Failure::Capture))?,
    );
    let stdout = child
        .0
        .stdout
        .take()
        .ok_or(CaptureError::Failed(Failure::Capture))?;
    let stderr = child.0.stderr.take();
    let stdout_reader = std::thread::spawn(move || drain_bounded_head(stdout, SLURP_STDOUT_CAP));
    let stderr_reader =
        stderr.map(|err| std::thread::spawn(move || drain_bounded_tail(err, STDERR_CAPTURE_CAP)));
    let start = std::time::Instant::now();
    // slurp is interactive; wait for it to finish but bound the wait.
    let status = loop {
        match child.0.try_wait() {
            Ok(Some(status)) => break status,
            Err(_) => return Err(CaptureError::Failed(Failure::Capture)),
            Ok(None) if start.elapsed() >= deadline => {
                let _ = child.0.kill();
                let _ = child.0.wait();
                let killed_at = std::time::Instant::now();
                let _ = join_with_detach_window(
                    stdout_reader,
                    READER_DETACH_WINDOW.saturating_sub(killed_at.elapsed()),
                );
                if let Some(handle) = stderr_reader {
                    let _ = join_with_detach_window(
                        handle,
                        READER_DETACH_WINDOW.saturating_sub(killed_at.elapsed()),
                    );
                }
                return Err(CaptureError::Failed(Failure::Timeout));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    drop(child);
    let done_at = std::time::Instant::now();
    let stdout_buf = join_with_detach_window(stdout_reader, READER_DETACH_WINDOW)
        .ok_or(CaptureError::Failed(Failure::Capture))?
        .map_err(|_| CaptureError::Failed(Failure::Capture))?;
    let stderr_buf = stderr_reader
        .and_then(|handle| {
            join_with_detach_window(
                handle,
                READER_DETACH_WINDOW.saturating_sub(done_at.elapsed()),
            )
        })
        .unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_buf);
    let stderr = String::from_utf8_lossy(&stderr_buf);
    classify_slurp_output(status.code(), &stdout, &stderr)
}

/// Run `slurp` for interactive region selection on Wayland (wlroots). Prints
/// the selected geometry as `x,y WxH` used by `grim -g`. A cancelled or empty
/// selection maps to [`CaptureError::Cancelled`]; a slurp that is not present
/// or exits abnormally maps to [`CaptureError::Failed`].
#[cfg(target_os = "linux")]
fn slurp_geometry() -> Result<String, CaptureError> {
    let mut cmd = std::process::Command::new("slurp");
    cmd.args(["-f", "%x,%y %wx%h"]);
    run_slurp_command(cmd, OVERLAY_SELECT_TIMEOUT)
}

/// Synchronous child ownership is deliberate: Drop kills AND reaps before file
/// cleanup, even on unwinding. A dropped Tokio handle alone cannot guarantee this.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
#[cfg(unix)]
struct ChildGuard(std::process::Child);
#[cfg(any(target_os = "macos", target_os = "linux", test))]
#[cfg(unix)]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
// Linux capture is pipe-based (capture_via_pipe); this file-based path is
// macOS-only in production but stays compiled for tests on all Unix.
#[cfg(any(target_os = "macos", test))]
#[cfg(unix)]
fn capture_with_command(
    dir: &std::path::Path,
    deadline: Duration,
    command: impl FnOnce(&std::path::Path) -> Result<std::process::Command, CaptureError>,
) -> Result<Vec<u8>, CaptureError> {
    use std::{
        fs::OpenOptions,
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        process::Stdio,
        time::Instant,
    };
    let path = dir.join(format!("capture-{}.png", uuid::Uuid::new_v4()));
    let cleanup = crate::storage::RemoveOnDrop(path.clone());
    let prepared = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|_| CaptureError::Failed(Failure::Capture))?;
    drop(prepared);
    // Declare after cleanup so child Drop always runs first.
    let mut cmd = match command(&path) {
        Ok(cmd) => cmd,
        Err(e) => {
            cleanup.remove().map_err(CaptureError::Failed)?;
            return Err(e);
        }
    };
    let mut child = ChildGuard(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| CaptureError::Failed(Failure::Capture))?,
    );
    let start = Instant::now();
    let status = loop {
        match child.0.try_wait() {
            Ok(Some(status)) => break status,
            Err(_) => return Err(CaptureError::Failed(Failure::Capture)),
            Ok(None) if start.elapsed() >= deadline => {
                // Terminate + wait before the cleanup guard can unlink the path.
                let _ = child.0.kill();
                child
                    .0
                    .wait()
                    .map_err(|_| CaptureError::Failed(Failure::Capture))?;
                return Err(CaptureError::Failed(Failure::Timeout));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    drop(child);
    if !status.success() {
        cleanup.remove().map_err(CaptureError::Failed)?;
        // Signal-killed child (SIGKILL/SIGSEGV/SIGTERM -> code() == None) is a
        // capture failure; normal non-zero exit from interactive screencapture
        // indicates user cancellation.
        if status.code().is_none() {
            return Err(CaptureError::Failed(Failure::Capture));
        }
        return Err(CaptureError::Cancelled);
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            cleanup.remove().map_err(CaptureError::Failed)?;
            return Err(CaptureError::Cancelled);
        }
        Err(_) => return Err(CaptureError::Failed(Failure::Capture)),
    };
    // screencapture can replace the pre-created 0600 inode with a new 0644
    // file. The private 0700 directory confines it while the child runs; restore
    // owner-only permissions before validation/read. Use the O_NOFOLLOW-opened
    // descriptor, not a path chmod that could follow a replacement symlink.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|_| CaptureError::Failed(Failure::Capture))?;
    let meta = file
        .metadata()
        .map_err(|_| CaptureError::Failed(Failure::Capture))?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o777 != 0o600
        || meta.len() > MAX_BYTES as u64
    {
        return Err(CaptureError::Failed(Failure::Capture));
    }
    let mut bytes = Vec::new();
    let read_result = file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes);
    // Unlink even on read failure; insist on successful removal BEFORE any OCR.
    cleanup.remove().map_err(CaptureError::Failed)?;
    read_result.map_err(|_| CaptureError::Failed(Failure::Capture))?;
    if bytes.is_empty() {
        return Err(CaptureError::Cancelled);
    }
    if bytes.len() > MAX_BYTES {
        return Err(CaptureError::Failed(Failure::Capture));
    }
    Ok(bytes)
}

/// How long the timeout branch of [`capture_via_pipe`] waits, after the
/// child is killed and reaped, for the reader thread to finish before
/// detaching (leaking) it. Bounded because a pipe-inheriting grandchild can
/// keep the reader's read in progress forever.
#[cfg(any(target_os = "linux", test))]
#[cfg(unix)]
const READER_DETACH_WINDOW: Duration = Duration::from_millis(500);

/// Linux capture pipeline: the child (`grim` / `maim`) writes the PNG to
/// stdout, so no capture file is ever created. The read is bounded to
/// `MAX_BYTES + 1`, the whole exchange is deadline-bounded with the same
/// kill-and-reap discipline as [`capture_with_command`] (via [`ChildGuard`]),
/// and an O(1) PNG signature check rejects garbage before `Pipeline` runs the
/// single authoritative full PNG validation.
///
/// After a timeout, the reader thread is given at most
/// [`READER_DETACH_WINDOW`] to finish on its own; a grandchild that
/// inherited the stdout write end can keep the pipe open indefinitely, so
/// past that window the reader is detached (leaked) rather than joined —
/// it holds only a pipe handle and bounded scratch.
#[cfg(any(target_os = "linux", test))]
#[cfg(unix)]
fn capture_via_pipe(
    deadline: Duration,
    command: impl FnOnce() -> Result<std::process::Command, CaptureError>,
) -> Result<Vec<u8>, CaptureError> {
    capture_via_pipe_with_classifier(deadline, command, |_, _| {
        CaptureError::Failed(Failure::Capture)
    })
}

#[cfg(any(target_os = "linux", test))]
#[cfg(unix)]
fn capture_via_pipe_with_classifier(
    deadline: Duration,
    command: impl FnOnce() -> Result<std::process::Command, CaptureError>,
    classify_error: impl FnOnce(Option<i32>, &str) -> CaptureError,
) -> Result<Vec<u8>, CaptureError> {
    use std::{io::Read, process::Stdio, thread, time::Instant};
    let mut child = ChildGuard(
        command()?
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| CaptureError::Failed(Failure::Capture))?,
    );
    let stdout = child
        .0
        .stdout
        .take()
        .ok_or(CaptureError::Failed(Failure::Capture))?;
    // Drain stderr concurrently with a bounded tail buffer so verbose
    // Wayland/Mesa/X11 diagnostics (> 64 KiB) cannot deadlock the child while
    // we wait for stdout EOF / exit.
    let stderr_reader = child
        .0
        .stderr
        .take()
        .map(|err| thread::spawn(move || drain_bounded_tail(err, STDERR_CAPTURE_CAP)));
    // Bounded read on a helper thread: a hung child must not pin the deadline
    // loop below, and killing the child closes the pipe and unblocks this read.
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes);
        (result, bytes)
    });
    let start = Instant::now();
    let (read_result, bytes) = loop {
        if reader.is_finished() {
            break reader
                .join()
                .map_err(|_| CaptureError::Failed(Failure::Capture))?;
        }
        if start.elapsed() >= deadline {
            // Terminate + reap before returning. The killed child's closed
            // handle usually lets the readers finish on their own — but a
            // grandchild that inherited a pipe WRITE end can keep it open
            // indefinitely, and joining it would pin this thread (and
            // Pipeline::in_flight) until restart. Poll briefly, then detach.
            let _ = child.0.kill();
            child
                .0
                .wait()
                .map_err(|_| CaptureError::Failed(Failure::Capture))?;
            let killed_at = Instant::now();
            let _ = join_with_detach_window(
                reader,
                READER_DETACH_WINDOW.saturating_sub(killed_at.elapsed()),
            );
            if let Some(handle) = stderr_reader {
                let _ = join_with_detach_window(
                    handle,
                    READER_DETACH_WINDOW.saturating_sub(killed_at.elapsed()),
                );
            }
            return Err(CaptureError::Failed(Failure::Timeout));
        }
        thread::sleep(Duration::from_millis(10));
    };
    if bytes.len() > MAX_BYTES {
        // Over budget: the writer is likely blocked on a full pipe after the
        // bounded read stopped at the cap. Kill and reap before failing.
        let _ = child.0.kill();
        child
            .0
            .wait()
            .map_err(|_| CaptureError::Failed(Failure::Capture))?;
        if let Some(handle) = stderr_reader {
            let _ = join_with_detach_window(handle, READER_DETACH_WINDOW);
        }
        return Err(CaptureError::Failed(Failure::Capture));
    }
    // The child may still be running after closing stdout; bound its exit with
    // the SAME deadline, exactly like capture_with_command's wait loop.
    let status = loop {
        match child.0.try_wait() {
            Ok(Some(status)) => break status,
            Err(_) => return Err(CaptureError::Failed(Failure::Capture)),
            Ok(None) if start.elapsed() >= deadline => {
                let _ = child.0.kill();
                child
                    .0
                    .wait()
                    .map_err(|_| CaptureError::Failed(Failure::Capture))?;
                if let Some(handle) = stderr_reader {
                    let _ = join_with_detach_window(handle, READER_DETACH_WINDOW);
                }
                return Err(CaptureError::Failed(Failure::Timeout));
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
        }
    };
    drop(child);
    let stderr_buf = stderr_reader
        .and_then(|handle| join_with_detach_window(handle, READER_DETACH_WINDOW))
        .unwrap_or_default();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_buf);
        return Err(classify_error(status.code(), &stderr));
    }
    read_result.map_err(|_| CaptureError::Failed(Failure::Capture))?;
    if bytes.is_empty() {
        return Err(CaptureError::Failed(Failure::Capture));
    }
    if !crate::geometry::is_png(&bytes) {
        return Err(CaptureError::Failed(Failure::InvalidPng));
    }
    Ok(bytes)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn denied_permission_is_preflighted_each_time_without_creating_a_file() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Denied(Arc<AtomicUsize>);
        impl ScreenPermission for Denied {
            fn granted(&self) -> bool {
                self.0.fetch_add(1, Ordering::SeqCst);
                false
            }
        }
        let root = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let device = PlatformCapture {
            root: root.path().to_owned(),
            live: Arc::default(),
            permission: Arc::new(Denied(calls.clone())),
        };
        for _ in 0..2 {
            assert!(matches!(
                device.capture().await,
                Err(CaptureError::PermissionDenied)
            ));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
    #[test]
    fn timed_out_child_is_reaped_before_file_cleanup() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("capture");
        std::fs::create_dir(&dir).unwrap();
        let pid_file = t.path().join("pid");
        // One fake capture process: records its PID, waits, then tries to create
        // the screenshot. No subprocesses that could outlive the process we kill.
        let result = capture_with_command(&dir, Duration::from_millis(80), |path| {
            let mut c = std::process::Command::new("/usr/bin/perl");
            c.arg("-e").arg("open(my $pid, '>', $ARGV[1]) or die; print $pid $$; close $pid; select(undef,undef,undef,0.3); open(my $out, '>', $ARGV[0]) or die; print $out 'late synthetic screenshot'; close $out;")
                .arg(path).arg(&pid_file);
            Ok(c)
        });
        assert!(matches!(
            result,
            Err(CaptureError::Failed(Failure::Timeout))
        ));
        let pid: i32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::thread::sleep(Duration::from_millis(350));
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "killed child must never recreate a PNG later"
        );
    }
    #[test]
    fn replaced_capture_file_restores_private_mode_before_read_and_unlinks() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let mut original = None;
        let result = capture_with_command(root.path(), Duration::from_secs(1), |path| {
            // Keep the original inode alive so the replacement cannot reuse it.
            let file = std::fs::File::open(path).unwrap();
            let inode = file.metadata().unwrap().ino();
            original = Some(file);
            let mut cmd = std::process::Command::new("/usr/bin/perl");
            // Match real screencapture: replace, rather than truncate, then leave
            // a fresh 0644 file regardless of the test process's current umask.
            cmd.arg("-e")
                .arg("unlink $ARGV[0] or die; open(my $out, '>', $ARGV[0]) or die; print $out 'synthetic'; close $out or die; chmod 0644, $ARGV[0] or die; my @st = stat $ARGV[0]; die if $st[1] == $ARGV[1] || ($st[2] & 0777) != 0644;")
                .arg(path)
                .arg(inode.to_string());
            Ok(cmd)
        });
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        assert_eq!(original.unwrap().metadata().unwrap().len(), 0);
        assert_eq!(result.unwrap(), b"synthetic");
    }

    #[test]
    fn replacement_symlink_is_rejected_without_changing_target_permissions() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("capture");
        std::fs::create_dir(&dir).unwrap();
        let target = root.path().join("synthetic-target");
        std::fs::write(&target, b"synthetic").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let result = capture_with_command(&dir, Duration::from_secs(1), |path| {
            std::fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink(&target, path).unwrap();
            Ok(std::process::Command::new("/usr/bin/true"))
        });
        assert!(matches!(
            result,
            Err(CaptureError::Failed(Failure::Capture))
        ));
        assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o777, 0o644);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn spawn_cancel_read_failures_cleanup_and_read_then_unlink() {
        let t = tempfile::tempdir().unwrap();
        assert!(capture_with_command(t.path(), Duration::from_secs(1), |_| {
            Ok(std::process::Command::new("/nonexistent-clipocr-test"))
        })
        .is_err());
        assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 0);
        let out = capture_with_command(t.path(), Duration::from_secs(1), |_| {
            Ok(std::process::Command::new("/usr/bin/false"))
        });
        assert!(matches!(out, Err(CaptureError::Cancelled)));
        assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 0);
        let bytes = capture_with_command(t.path(), Duration::from_secs(1), |p| {
            std::fs::write(p, b"synthetic bytes").unwrap();
            Ok(std::process::Command::new("/usr/bin/true"))
        })
        .unwrap();
        assert_eq!(bytes, b"synthetic bytes");
        assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 0);
        assert!(capture_with_command(t.path(), Duration::from_secs(1), |p| {
            std::fs::remove_file(p).unwrap();
            std::os::unix::fs::symlink("/nonexistent", p).unwrap();
            Ok(std::process::Command::new("/usr/bin/true"))
        })
        .is_err());
        assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 0);
    }

    fn synthetic_png() -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 2)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    /// storage::capture_dir insists on an exactly-0700 root; tempfile dirs
    /// inherit the umask, so tighten before validating.
    fn private_capture_dir(root: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::storage::capture_dir(root).unwrap()
    }

    #[test]
    fn piped_capture_writes_no_file_and_returns_png_bytes() {
        let root = tempfile::tempdir().unwrap();
        let dir = private_capture_dir(root.path());
        let png = synthetic_png();
        let source = root.path().join("synthetic.png");
        std::fs::write(&source, &png).unwrap();
        let bytes = capture_via_pipe(Duration::from_secs(5), || {
            let mut c = std::process::Command::new("/bin/cat");
            c.arg(&source);
            Ok(c)
        })
        .unwrap();
        assert_eq!(bytes, png);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn piped_oversized_stdout_fails_typed_and_reaps_child() {
        let root = tempfile::tempdir().unwrap();
        let dir = private_capture_dir(root.path());
        let pid_file = root.path().join("pid");
        let result = capture_via_pipe(Duration::from_secs(10), || {
            let mut c = std::process::Command::new("/usr/bin/perl");
            c.arg("-e")
                .arg(format!(
                    "open(my $pid, '>', $ARGV[0]) or die; print $pid $$; close $pid; print \"A\" x {};",
                    MAX_BYTES + 8
                ))
                .arg(&pid_file);
            Ok(c)
        });
        assert!(matches!(
            result,
            Err(CaptureError::Failed(Failure::Capture))
        ));
        let pid: i32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn piped_hung_stdout_times_out_reaps_child_and_writes_no_file() {
        let root = tempfile::tempdir().unwrap();
        let dir = private_capture_dir(root.path());
        let pid_file = root.path().join("pid");
        let result = capture_via_pipe(Duration::from_millis(80), || {
            let mut c = std::process::Command::new("/usr/bin/perl");
            c.arg("-e").arg("open(my $pid, '>', $ARGV[0]) or die; print $pid $$; close $pid; select(undef,undef,undef,10);").arg(&pid_file);
            Ok(c)
        });
        assert!(matches!(
            result,
            Err(CaptureError::Failed(Failure::Timeout))
        ));
        let pid: i32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn piped_invalid_png_output_is_rejected_before_engine() {
        let root = tempfile::tempdir().unwrap();
        let dir = private_capture_dir(root.path());
        let result = capture_via_pipe(Duration::from_secs(5), || {
            let mut c = std::process::Command::new("/usr/bin/perl");
            c.arg("-e").arg("print \"definitely not a png\";");
            Ok(c)
        });
        assert!(matches!(
            result,
            Err(CaptureError::Failed(Failure::InvalidPng))
        ));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn piped_timeout_detaches_reader_when_grandchild_holds_the_pipe() {
        // The direct child exits fast, but a backgrounded grandchild
        // inherits the stdout write end and outlives it, so the pipe never
        // closes and the reader thread can never see EOF. The timeout
        // branch must not join that reader forever (it would pin this
        // spawn_blocking thread and Pipeline::in_flight until restart).
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = capture_via_pipe(Duration::from_millis(80), || {
                let mut c = std::process::Command::new("/bin/sh");
                c.arg("-c").arg("sleep 30 & exec sleep 1");
                Ok(c)
            });
            let _ = tx.send(result);
        });
        // Watchdog: pre-fix, the timeout branch joins a reader pinned by
        // the grandchild and blocks until the 30s sleeper exits.
        let result = rx
            .recv_timeout(Duration::from_secs(8))
            .expect("capture_via_pipe must return within the watchdog");
        assert!(matches!(
            result,
            Err(CaptureError::Failed(Failure::Timeout))
        ));
    }

    #[test]
    fn piped_nonzero_exit_and_empty_stdout_fail_as_capture_not_cancelled() {
        let nonzero = capture_via_pipe(Duration::from_secs(5), || {
            Ok(std::process::Command::new("/usr/bin/false"))
        });
        assert!(matches!(
            nonzero,
            Err(CaptureError::Failed(Failure::Capture))
        ));
        let empty = capture_via_pipe(Duration::from_secs(5), || {
            Ok(std::process::Command::new("/usr/bin/true"))
        });
        assert!(matches!(empty, Err(CaptureError::Failed(Failure::Capture))));
    }

    #[test]
    fn signal_killed_command_fails_as_capture_not_cancelled() {
        let t = tempfile::tempdir().unwrap();
        let out = capture_with_command(t.path(), Duration::from_secs(5), |_| {
            let mut c = std::process::Command::new("/usr/bin/perl");
            c.arg("-e").arg("kill 9, $$;");
            Ok(c)
        });
        assert!(matches!(out, Err(CaptureError::Failed(Failure::Capture))));
        assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 0);
    }

    #[test]
    fn piped_classifier_distinguishes_maim_cancel_from_failure() {
        let cancelled = capture_via_pipe_with_classifier(
            Duration::from_secs(5),
            || {
                let mut c = std::process::Command::new("/usr/bin/perl");
                c.arg("-e")
                    .arg("print STDERR \"Selection was cancelled.\\n\"; exit 1;");
                Ok(c)
            },
            classify_maim_error,
        );
        assert!(matches!(cancelled, Err(CaptureError::Cancelled)));

        let failed = capture_via_pipe_with_classifier(
            Duration::from_secs(5),
            || {
                let mut c = std::process::Command::new("/usr/bin/perl");
                c.arg("-e")
                    .arg("print STDERR \"Failed to open display.\\n\"; exit 1;");
                Ok(c)
            },
            classify_maim_error,
        );
        assert!(matches!(
            failed,
            Err(CaptureError::Failed(Failure::Capture))
        ));
    }

    #[test]
    fn portal_file_validation_never_unlinks_rejected_paths_and_unlinks_valid_png() {
        let root = tempfile::tempdir().unwrap();
        let png = synthetic_png();

        // 1. Valid user-owned regular PNG is read and unlinked.
        let valid = root.path().join("valid.png");
        std::fs::write(&valid, &png).unwrap();
        let bytes = read_and_remove_portal_file(&valid).unwrap();
        assert_eq!(bytes, png);
        assert!(!valid.exists(), "valid portal PNG must be unlinked");

        // 2. Symlink is rejected and neither the symlink nor its target is unlinked.
        let target = root.path().join("target.png");
        std::fs::write(&target, &png).unwrap();
        let link = root.path().join("link.png");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(
            read_and_remove_portal_file(&link),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert!(target.exists());

        // 3. FIFO is rejected without blocking and is NOT unlinked.
        let fifo = root.path().join("pipe.png");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(matches!(
            read_and_remove_portal_file(&fifo),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        assert!(std::fs::symlink_metadata(&fifo).is_ok());

        // 4. Non-PNG file is rejected with InvalidPng and is NOT unlinked.
        let non_png = root.path().join("notes.txt");
        std::fs::write(&non_png, b"not a png").unwrap();
        assert!(matches!(
            read_and_remove_portal_file(&non_png),
            Err(CaptureError::Failed(Failure::InvalidPng))
        ));
        assert!(non_png.exists());

        // 5. Empty file is rejected and is NOT unlinked.
        let empty = root.path().join("empty.png");
        std::fs::write(&empty, b"").unwrap();
        assert!(matches!(
            read_and_remove_portal_file(&empty),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        assert!(empty.exists());

        // 6. Oversized file (> MAX_BYTES) is rejected and is NOT unlinked.
        let oversized = root.path().join("huge.png");
        let f = std::fs::File::create(&oversized).unwrap();
        f.set_len(MAX_BYTES as u64 + 1).unwrap();
        drop(f);
        assert!(matches!(
            read_and_remove_portal_file(&oversized),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        assert!(oversized.exists());

        // 7. Foreign-owned file (uid mismatch) is rejected and is NOT unlinked.
        let foreign = root.path().join("foreign.png");
        std::fs::write(&foreign, &png).unwrap();
        let wrong_uid = unsafe { libc::geteuid() }.wrapping_add(1);
        assert!(matches!(
            read_and_remove_portal_file_for_uid(&foreign, wrong_uid),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        assert!(foreign.exists());
    }

    #[test]
    fn piped_capture_drains_large_stderr_without_deadlock_and_preserves_classifier_tail() {
        let root = tempfile::tempdir().unwrap();
        let png = synthetic_png();
        let source = root.path().join("synthetic.png");
        std::fs::write(&source, &png).unwrap();

        // Write 128 KiB (> 64 KiB pipe buffer) to stderr BEFORE writing PNG to stdout.
        let bytes = capture_via_pipe_with_classifier(
            Duration::from_secs(5),
            || {
                let mut c = std::process::Command::new("/usr/bin/perl");
                c.arg("-e")
                    .arg("print STDERR 'W' x 131072; open(my $f, '<', $ARGV[0]) or die; binmode $f; local $/; binmode STDOUT; print STDOUT <$f>;")
                    .arg(&source);
                Ok(c)
            },
            classify_maim_error,
        )
        .unwrap();
        assert_eq!(bytes, png);

        // Write 128 KiB of noise to stderr followed by maim's cancel line: must
        // neither deadlock nor lose the trailing cancellation message.
        let cancelled = capture_via_pipe_with_classifier(
            Duration::from_secs(5),
            || {
                let mut c = std::process::Command::new("/usr/bin/perl");
                c.arg("-e")
                    .arg("print STDERR 'X' x 131072; print STDERR \"Selection was cancelled.\\n\"; exit 1;");
                Ok(c)
            },
            classify_maim_error,
        );
        assert!(matches!(cancelled, Err(CaptureError::Cancelled)));
    }

    #[test]
    fn slurp_command_drains_large_stderr_without_deadlock() {
        // Write 128 KiB to stderr BEFORE emitting valid slurp geometry on stdout.
        let mut ok_cmd = std::process::Command::new("/usr/bin/perl");
        ok_cmd
            .arg("-e")
            .arg("print STDERR 'D' x 131072; print STDOUT \"10,20 300x200\\n\";");
        assert_eq!(
            run_slurp_command(ok_cmd, Duration::from_secs(5)).unwrap(),
            "10,20 300x200"
        );

        // Write 128 KiB to stderr followed by slurp's cancellation line on exit 1.
        let mut cancel_cmd = std::process::Command::new("/usr/bin/perl");
        cancel_cmd
            .arg("-e")
            .arg("print STDERR 'D' x 131072; print STDERR \"selection cancelled\\n\"; exit 1;");
        assert!(matches!(
            run_slurp_command(cancel_cmd, Duration::from_secs(5)),
            Err(CaptureError::Cancelled)
        ));
    }
}

#[cfg(test)]
mod cross_platform_tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    };

    #[test]
    fn slurp_output_classification_distinguishes_cancel_from_failures() {
        // Valid selection canonicalizes cleanly.
        assert_eq!(
            classify_slurp_output(Some(0), "  -1920,0 800x600\n", "").unwrap(),
            "-1920,0 800x600"
        );
        // User cancel: exit 1 with "selection cancelled" on stderr, or empty / 0x0 on exit 0.
        assert!(matches!(
            classify_slurp_output(Some(1), "", "selection cancelled\n"),
            Err(CaptureError::Cancelled)
        ));
        assert!(matches!(
            classify_slurp_output(Some(0), "", ""),
            Err(CaptureError::Cancelled)
        ));
        assert!(matches!(
            classify_slurp_output(Some(0), "10,20 0x0\n", ""),
            Err(CaptureError::Cancelled)
        ));
        // Runtime/compositor/X11/signal failures must NOT masquerade as Cancelled.
        assert!(matches!(
            classify_slurp_output(Some(1), "", "failed to connect to display\n"),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        assert!(matches!(
            classify_slurp_output(
                Some(1),
                "",
                "compositor doesn't support zwlr_layer_shell_v1\n"
            ),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        assert!(matches!(
            classify_slurp_output(Some(2), "", "selection cancelled\n"),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        assert!(matches!(
            classify_slurp_output(None, "", ""),
            Err(CaptureError::Failed(Failure::Capture))
        ));
    }

    #[test]
    fn windows_frame_recv_distinguishes_disconnected_failure_from_timeout() {
        assert_eq!(
            map_frame_recv(Ok(Ok((2, 2, vec![0; 16])))).unwrap(),
            (2, 2, vec![0; 16])
        );
        assert!(matches!(
            map_frame_recv(Ok(Err(Failure::Capture))),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        assert!(matches!(
            map_frame_recv(Err(mpsc::RecvTimeoutError::Disconnected)),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        assert!(matches!(
            map_frame_recv(Err(mpsc::RecvTimeoutError::Timeout)),
            Err(CaptureError::Failed(Failure::Timeout))
        ));
    }

    #[test]
    fn collect_first_frame_returns_rgba_and_stops_on_all_paths() {
        let expected = crate::geometry::CaptureRect {
            x: 10,
            y: 20,
            width: 2,
            height: 2,
        };
        // Happy path returns CapturedImage::Rgba and calls stop.
        let (tx, rx) = mpsc::channel();
        tx.send(Ok((2, 2, vec![255; 16]))).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        let img = collect_first_frame(rx, Duration::from_secs(1), expected, move || {
            flag.store(true, Ordering::SeqCst);
        })
        .unwrap();
        assert!(stopped.load(Ordering::SeqCst));
        assert!(matches!(
            img,
            CapturedImage::Rgba {
                width: 2,
                height: 2,
                ref pixels
            } if pixels.len() == 16
        ));

        // Disconnected sender maps to Failure::Capture (not Timeout) and stops.
        let (tx, rx) = mpsc::channel::<FrameMessage>();
        drop(tx);
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        let err = collect_first_frame(rx, Duration::from_secs(1), expected, move || {
            flag.store(true, Ordering::SeqCst);
        });
        assert!(matches!(err, Err(CaptureError::Failed(Failure::Capture))));
        assert!(stopped.load(Ordering::SeqCst));

        // Dimension/byte-length mismatch is rejected.
        let (tx, rx) = mpsc::channel();
        tx.send(Ok((2, 2, vec![255; 8]))).unwrap();
        let err = collect_first_frame(rx, Duration::from_secs(1), expected, || {});
        assert!(matches!(err, Err(CaptureError::Failed(Failure::Capture))));

        // Timeout triggers off-thread stop and returns Failure::Timeout promptly.
        let (_tx_held, rx) = mpsc::channel::<FrameMessage>();
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        let err = collect_first_frame(rx, Duration::from_millis(20), expected, move || {
            flag.store(true, Ordering::SeqCst);
        });
        assert!(matches!(err, Err(CaptureError::Failed(Failure::Timeout))));
        assert!(stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn linux_backend_selection_handles_wayland_x11_and_headless() {
        assert_eq!(
            select_linux_backend(Some("wayland-0"), Some(":0")),
            Some(LinuxBackend::WlrootsThenPortal)
        );
        assert_eq!(
            select_linux_backend(Some("wayland-1"), None),
            Some(LinuxBackend::WlrootsThenPortal)
        );
        assert_eq!(
            select_linux_backend(Some(""), Some(":0")),
            Some(LinuxBackend::X11Maim)
        );
        assert_eq!(
            select_linux_backend(None, Some(":0")),
            Some(LinuxBackend::X11Maim)
        );
        assert_eq!(select_linux_backend(None, None), None);
        assert_eq!(select_linux_backend(Some("  "), Some("")), None);
    }

    #[test]
    fn maim_error_classification_distinguishes_cancel_from_failure() {
        assert!(matches!(
            classify_maim_error(Some(1), "Selection was cancelled.\n"),
            CaptureError::Cancelled
        ));
        assert!(matches!(
            classify_maim_error(Some(1), "Failed to detect a selection\n"),
            CaptureError::Cancelled
        ));
        assert!(matches!(
            classify_maim_error(Some(1), "Failed to open X display\n"),
            CaptureError::Failed(Failure::Capture)
        ));
        assert!(matches!(
            classify_maim_error(None, "Selection was cancelled.\n"),
            CaptureError::Failed(Failure::Capture)
        ));
    }

    #[test]
    fn portal_uri_and_response_parsing_handles_success_cancel_errors_and_escaping() {
        assert_eq!(
            parse_file_uri("file:///tmp/Screenshot%20from%202026.png"),
            Some(PathBuf::from("/tmp/Screenshot from 2026.png"))
        );
        assert_eq!(
            parse_file_uri("file://localhost/tmp/shot.png"),
            Some(PathBuf::from("/tmp/shot.png"))
        );
        // Reject non-local hosts, wrong schemes, NUL escapes, truncated escapes,
        // and `..` path traversal components (literal or percent-encoded).
        assert_eq!(parse_file_uri("file://evil.example/tmp/shot.png"), None);
        assert_eq!(parse_file_uri("https://example.com/shot.png"), None);
        assert_eq!(parse_file_uri("file:///tmp/bad%00.png"), None);
        assert_eq!(parse_file_uri("file:///tmp/bad%2"), None);
        assert_eq!(parse_file_uri("file:///tmp/../etc/passwd"), None);
        assert_eq!(parse_file_uri("file:///tmp/%2e%2e/etc/passwd"), None);
        assert_eq!(parse_file_uri("file:///tmp/.."), None);
        // Normal filenames containing ".." inside a component stay allowed.
        assert_eq!(
            parse_file_uri("file:///tmp/shot..1.png"),
            Some(PathBuf::from("/tmp/shot..1.png"))
        );

        // Structured portal helper outputs.
        assert_eq!(
            parse_portal_response("OK file:///tmp/my%20shot.png\n").unwrap(),
            PathBuf::from("/tmp/my shot.png")
        );
        assert_eq!(
            parse_portal_response("OK file:///tmp/user's%20shot.png\n").unwrap(),
            PathBuf::from("/tmp/user's shot.png")
        );
        assert!(matches!(
            parse_portal_response("CANCEL\n"),
            Err(CaptureError::Cancelled)
        ));
        assert!(matches!(
            parse_portal_response("TIMEOUT\n"),
            Err(CaptureError::Failed(Failure::Timeout))
        ));
        assert!(matches!(
            parse_portal_response("ERR\n"),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        assert!(matches!(
            parse_portal_response(""),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        // Non-local URI fails closed.
        assert!(matches!(
            parse_portal_response("OK file://remote/tmp/a.png\n"),
            Err(CaptureError::Failed(Failure::Capture))
        ));
        // Verify the embedded Python helper preserves single-connection subscribe-before-call.
        assert!(PORTAL_SCREENSHOT_PY.contains("Gio.bus_get_sync"));
        assert!(PORTAL_SCREENSHOT_PY.contains("signal_subscribe"));
        assert!(PORTAL_SCREENSHOT_PY.contains("actual_path != expected_path"));
    }

    #[test]
    fn frame_capture_deadline_is_bounded_below_interactive_timeouts() {
        assert!(FRAME_CAPTURE_DEADLINE > Duration::ZERO);
        assert!(FRAME_CAPTURE_DEADLINE < OVERLAY_SELECT_TIMEOUT);
        assert!(OVERLAY_SELECT_TIMEOUT < CAPTURE_DEADLINE);
    }
}
