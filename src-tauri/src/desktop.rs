//! Tauri shell: no main window; settings and progress exist only on demand.
use crate::{
    capture,
    config::{self, Config},
    core::{
        self, CaptureOverrides, CapturedImage, Clipboard, Failure, Feedback, Outcome, Pipeline,
        Progress, Status,
    },
    engine, ipc, storage, tessdata, update,
};
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::TrayIconBuilder,
    Emitter, Manager,
};
use tauri_plugin_global_shortcut::GlobalShortcutExt;

const ERROR_PILL_DURATION: Duration = Duration::from_secs(5);
const PROGRESS_DROP_GRACE: Duration = Duration::from_millis(100);
const IDLE_TICK_INTERVAL: Duration = Duration::from_secs(30);
const INSTANCE_LOCK_TIMEOUT: Duration = Duration::from_secs(3);
const INSTANCE_LOCK_POLL: Duration = Duration::from_millis(25);
const PILL_WIDTH: f64 = 360.0;
const PILL_HEIGHT: f64 = 56.0;
const SETTINGS_DEFAULT_WIDTH: f64 = 520.0;
const SETTINGS_DEFAULT_HEIGHT: f64 = 720.0;
const SETTINGS_MIN_WIDTH: f64 = 420.0;
const SETTINGS_MIN_HEIGHT: f64 = 520.0;
const REVIEW_DEFAULT_WIDTH: f64 = 480.0;
const REVIEW_DEFAULT_HEIGHT: f64 = 320.0;
const REVIEW_MIN_WIDTH: f64 = 360.0;
const REVIEW_MIN_HEIGHT: f64 = 240.0;
const MAX_SESSION_HISTORY: usize = 10;
const PILL_PREVIEW_MAX_CHARS: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeyAction {
    Primary,
    AltLines,
    Append,
    ClipboardImage,
    RepeatRegion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerKind {
    Capture,
    RepeatLastRegion,
    ClipboardImage,
}

#[derive(Clone)]
struct HistoryEntry {
    text: String,
    chars: usize,
    timestamp: String,
}

#[derive(serde::Serialize, Clone, Debug, PartialEq, Eq)]
pub struct ReviewPayload {
    pub text: String,
    pub chars: usize,
    pub lines: usize,
}

impl ReviewPayload {
    fn from_text(text: String) -> Self {
        let chars = text.chars().count();
        let lines = if text.is_empty() {
            0
        } else {
            text.lines().count()
        };
        Self { text, chars, lines }
    }
}

#[derive(Default, PartialEq, Eq, Clone)]
struct TraySnapshot {
    hotkey_text: String,
    engine_text: String,
    update_text: String,
    update_action_text: String,
    update_notes_text: String,
    update_notes_enabled: bool,
    permission_text: String,
    tooltip: String,
    collapse_checked: bool,
    code_checked: bool,
    table_checked: bool,
    append_checked: bool,
    paused_checked: bool,
    repeat_enabled: bool,
    languages_key: (String, Vec<String>),
    history_enabled: bool,
    history_labels: Vec<String>,
    icon_key: (bool, bool, bool),
}

pub struct AppState {
    pub pipeline: Pipeline,
    platform_capture: Arc<capture::PlatformCapture>,
    config: Mutex<Config>,
    config_error: Mutex<Option<String>>,
    config_blocked: AtomicBool,
    settings_save: tokio::sync::Mutex<()>,
    languages: Mutex<Vec<String>>,
    root: PathBuf,
    hotkey_active: AtomicBool,
    shortcuts_paused: AtomicBool,
    hotkey_error: Mutex<Option<String>>,
    hotkey_map: Mutex<HashMap<u32, HotkeyAction>>,
    ipc_bound: AtomicBool,
    autostart_active: AtomicBool,
    last_status: Mutex<Option<String>>,
    progress_text: Mutex<String>,
    progress_gen: AtomicU64,
    pill_lock: Mutex<()>,
    tray_snapshot: Mutex<TraySnapshot>,
    session_history: Mutex<VecDeque<HistoryEntry>>,
    review_buffer: Mutex<Option<ReviewPayload>>,
    tick_wake: Arc<tokio::sync::Notify>,
    explicit_quit: AtomicBool,
    restarting_for_update: AtomicBool,
    /// Coordinates capture entry vs install-swap transition atomically so
    /// neither can slip past the other's guard.
    capture_install_lock: Mutex<()>,
    capture_entering: Arc<AtomicUsize>,
    tray_menu: Menu<tauri::Wry>,
    repeat_item: MenuItem<tauri::Wry>,
    toggle_collapse_item: CheckMenuItem<tauri::Wry>,
    toggle_code_item: CheckMenuItem<tauri::Wry>,
    toggle_table_item: CheckMenuItem<tauri::Wry>,
    toggle_append_item: CheckMenuItem<tauri::Wry>,
    toggle_pause_item: CheckMenuItem<tauri::Wry>,
    lang_submenu: Submenu<tauri::Wry>,
    history_submenu: Submenu<tauri::Wry>,
    hotkey_item: MenuItem<tauri::Wry>,
    engine_item: MenuItem<tauri::Wry>,
    permission_item: MenuItem<tauri::Wry>,
    update_item: MenuItem<tauri::Wry>,
    update_action: MenuItem<tauri::Wry>,
    update_notes: MenuItem<tauri::Wry>,
    update: Arc<update::UpdateManager>,
    instance_lock: Mutex<Option<File>>,
    #[cfg(unix)]
    ipc_server: Mutex<Option<ipc::UnixServerHandle>>,
    #[cfg(windows)]
    ipc_server: Mutex<Option<ipc::ServerHandle>>,
}

impl AppState {
    fn capture_busy(&self) -> bool {
        self.pipeline.busy() || self.capture_entering.load(Ordering::SeqCst) > 0
    }
}

struct CaptureEnteringGuard(Arc<AtomicUsize>);
impl CaptureEnteringGuard {
    fn enter(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}
impl Drop for CaptureEnteringGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
struct DesktopClipboard(tauri::AppHandle);
impl Clipboard for DesktopClipboard {
    fn write_text(&self, text: &str) -> Result<(), Failure> {
        use tauri_plugin_clipboard_manager::ClipboardExt;
        match self.0.clipboard().write_text(text) {
            Ok(()) => Ok(()),
            Err(_) => {
                #[cfg(target_os = "linux")]
                if is_wayland_session() {
                    return capture::write_clipboard_wl_copy(text);
                }
                Err(Failure::Clipboard)
            }
        }
    }

    fn read_text(&self) -> Result<String, Failure> {
        use tauri_plugin_clipboard_manager::ClipboardExt;
        self.0
            .clipboard()
            .read_text()
            .map_err(|_| Failure::Clipboard)
    }
}

fn read_clipboard_image(app: &tauri::AppHandle) -> Result<CapturedImage, Failure> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    let img = app
        .clipboard()
        .read_image()
        .map_err(|_| Failure::Unavailable)?;
    let width = img.width();
    let height = img.height();
    let pixels = img.rgba().to_vec();
    let captured = CapturedImage::from_rgba(width, height, pixels);
    core::validate_captured_image(&captured)?;
    Ok(captured)
}
fn acquire_instance_lock(path: &std::path::Path, timeout: Duration) -> Result<File, &'static str> {
    use fs2::FileExt;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock = options
        .open(path)
        .map_err(|_| "Cannot open instance lock")?;
    let start = Instant::now();
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => return Ok(lock),
            Err(_) if start.elapsed() < timeout => {
                std::thread::sleep(INSTANCE_LOCK_POLL);
            }
            Err(_) => return Err("Another ClipOCR instance owns this profile"),
        }
    }
}

fn release_instance_resources(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    #[cfg(any(unix, windows))]
    if let Some(mut srv) = state
        .ipc_server
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        srv.shutdown();
        state.ipc_bound.store(false, Ordering::SeqCst);
    }
    // Release instance.lock after shutting down IPC so a replacement instance
    // spawned by self-update restart can bind both immediately.
    drop(
        state
            .instance_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(),
    );
}

/// Windows recovery hook: `tauri-plugin-updater` invokes `on_before_exit`
/// BEFORE `ShellExecuteW`. If the user declines UAC or launch fails, the
/// process stays alive — re-acquire `instance.lock` and respawn the named-pipe
/// IPC server so the resident remains fully functional.
#[cfg(windows)]
fn restore_instance_resources_if_released(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    {
        let mut lock_slot = state
            .instance_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if lock_slot.is_none() {
            if let Ok(lock) =
                acquire_instance_lock(&state.root.join("instance.lock"), INSTANCE_LOCK_TIMEOUT)
            {
                *lock_slot = Some(lock);
            }
        }
    }
    let needs_ipc = state
        .ipc_server
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_none();
    if needs_ipc {
        let app_handle = app.clone();
        let exit_handle = app.clone();
        if let Ok(server) = ipc::spawn_server_with_exit_hook(
            state.root.clone(),
            Arc::new(AppRequest(app_handle)),
            move || {
                exit_handle
                    .state::<AppState>()
                    .ipc_bound
                    .store(false, Ordering::SeqCst);
                emit_diagnostics(&exit_handle);
            },
        ) {
            *state.ipc_server.lock().unwrap_or_else(|e| e.into_inner()) = Some(server);
            state.ipc_bound.store(true, Ordering::SeqCst);
            emit_diagnostics(app);
        }
    }
}

#[cfg(target_os = "macos")]
fn open_screen_recording_pane() {
    tauri::async_runtime::spawn_blocking(|| {
        if !capture::permission_granted() {
            capture::request_permission();
        }
        let _ = std::process::Command::new("/usr/bin/open")
            .arg(core::PERMISSION_LINK)
            .status();
    });
}

fn pill_target_monitor(app: &tauri::AppHandle) -> Option<tauri::Monitor> {
    if let (Ok(cursor), Ok(monitors)) = (app.cursor_position(), app.available_monitors()) {
        for monitor in monitors {
            let pos = monitor.position();
            let size = monitor.size();
            let left = f64::from(pos.x);
            let top = f64::from(pos.y);
            let right = left + f64::from(size.width);
            let bottom = top + f64::from(size.height);
            if cursor.x >= left && cursor.x < right && cursor.y >= top && cursor.y < bottom {
                return Some(monitor);
            }
        }
    }
    app.primary_monitor().ok().flatten()
}

fn show_pill_on_main(app: &tauri::AppHandle, gen: u64) {
    let state = app.state::<AppState>();
    let text = {
        let _guard = state.pill_lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.progress_gen.load(Ordering::SeqCst) != gen {
            return;
        }
        state
            .progress_text
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    };
    if app.get_webview_window("progress").is_some() {
        let _ = app.emit_to("progress", "progress-text", text);
        return;
    }
    let mut builder = tauri::WebviewWindowBuilder::new(
        app,
        "progress",
        tauri::WebviewUrl::App("index.html#progress".into()),
    )
    .title("ClipOCR — recognizing")
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .resizable(false)
    .shadow(false)
    .focused(false)
    .inner_size(PILL_WIDTH, PILL_HEIGHT)
    .background_color(tauri::window::Color(20, 20, 24, 255));
    if let Some(monitor) = pill_target_monitor(app) {
        let p = monitor.position();
        let (x, y) = crate::geometry::indicator_position(
            p.x,
            p.y,
            monitor.size().width,
            monitor.scale_factor(),
        );
        let centered_x = x - (PILL_WIDTH - crate::geometry::PROGRESS_WIDTH) / 2.0;
        builder = builder.position(centered_x, y);
    }
    match builder.build() {
        Ok(w) => {
            let _ = w.set_ignore_cursor_events(true);
            let _ = app.emit_to("progress", "progress-text", text);
        }
        Err(_) => {
            if app.get_webview_window("progress").is_some() {
                let _ = app.emit_to("progress", "progress-text", text);
            }
        }
    }
}

fn destroy_pill_if_gen(app: &tauri::AppHandle, gen: u64) {
    let app_handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let state = app_handle.state::<AppState>();
        let should_destroy = {
            let _guard = state.pill_lock.lock().unwrap_or_else(|e| e.into_inner());
            state.progress_gen.load(Ordering::SeqCst) == gen
        };
        if should_destroy {
            if let Some(w) = app_handle.get_webview_window("progress") {
                let _ = w.destroy();
            }
        }
    });
}

fn show_pill(app: &tauri::AppHandle, text: &str) -> u64 {
    let state = app.state::<AppState>();
    let gen = {
        let _guard = state.pill_lock.lock().unwrap_or_else(|e| e.into_inner());
        let gen = state.progress_gen.fetch_add(1, Ordering::SeqCst) + 1;
        *state
            .progress_text
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = text.to_owned();
        gen
    };
    // Dispatch window create/reuse onto the main thread so creation, reuse,
    // and destruction are strictly serialized without holding `pill_lock`
    // across main-thread window calls.
    let app_handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        show_pill_on_main(&app_handle, gen);
    });
    gen
}
struct DesktopFeedback(tauri::AppHandle);
struct ProgressIndicator {
    app: tauri::AppHandle,
    gen: u64,
}
impl Progress for ProgressIndicator {}
impl Drop for ProgressIndicator {
    fn drop(&mut self) {
        let app = self.app.clone();
        let gen = self.gen;
        // Brief grace allows `run_capture` -> `notify` to transition the
        // existing pill seamlessly without recreating the webview, while still
        // cleaning up promptly on unwind/cancellation.
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(PROGRESS_DROP_GRACE).await;
            destroy_pill_if_gen(&app, gen);
        });
    }
}
impl Feedback for DesktopFeedback {
    fn recognizing(&self) -> Box<dyn Progress> {
        let enabled = self
            .0
            .state::<AppState>()
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pill_enabled;
        if !enabled {
            return Box::new(());
        }
        let gen = show_pill(&self.0, "Recognizing text…");
        Box::new(ProgressIndicator {
            app: self.0.clone(),
            gen,
        })
    }
}
struct UnsupportedEngine;
impl core::OcrEngine for UnsupportedEngine {
    fn recognize(
        &self,
        _: &core::CapturedImage,
        _: &core::RecognizeOptions,
    ) -> Result<core::OcrResult, Failure> {
        Err(Failure::Unsupported)
    }
}

fn sanitize_pill_preview(raw: &str) -> String {
    let mut out = String::new();
    let mut last_space = true;
    let mut count = 0usize;
    let mut truncated = false;
    for ch in raw.chars() {
        let mapped = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if !last_space {
                if count >= PILL_PREVIEW_MAX_CHARS {
                    truncated = true;
                    break;
                }
                out.push(' ');
                count += 1;
                last_space = true;
            }
        } else {
            if count >= PILL_PREVIEW_MAX_CHARS {
                truncated = true;
                break;
            }
            out.push(mapped);
            count += 1;
            last_space = false;
        }
    }
    let trimmed = out.trim_end();
    if truncated {
        format!("{trimmed}…")
    } else {
        trimmed.to_owned()
    }
}

fn failure_pill_label(reason: Option<Failure>) -> &'static str {
    match reason {
        Some(Failure::Timeout) => "OCR timed out",
        Some(Failure::InvalidPng) => "Invalid capture image",
        Some(Failure::Capture) => "Screen capture failed",
        Some(Failure::Clipboard) => "Clipboard write failed",
        Some(Failure::Engine) => "OCR engine error",
        Some(Failure::Unsupported) => "Unsupported OCR configuration",
        Some(Failure::UnsafeStorage) => "Unsafe storage permissions",
        Some(Failure::Unavailable) => "OCR service unavailable",
        None => "Capture failed — check Settings",
    }
}

fn status_pill_message_with_preview(out: &Outcome, preview_text: Option<&str>) -> String {
    match out.status {
        Status::Copied => {
            if let Some(raw) = preview_text {
                let snippet = sanitize_pill_preview(raw);
                if !snippet.is_empty() {
                    return format!("Copied ({}): {snippet}", out.chars);
                }
            }
            format!("Copied {} characters", out.chars)
        }
        Status::Cancelled => "Capture cancelled".into(),
        Status::Empty => "No text found".into(),
        Status::PermissionDenied => "Screen Recording permission required".into(),
        Status::LowConfidence => "Low confidence — unchanged".into(),
        Status::InProgress => "Capture already running".into(),
        Status::Failed => failure_pill_label(out.reason).into(),
    }
}

#[cfg(test)]
fn status_pill_message(out: &Outcome) -> String {
    status_pill_message_with_preview(out, None)
}

fn play_sound_cue(success: bool) {
    let _ = std::thread::Builder::new()
        .name("clipocr-sound".into())
        .spawn(move || {
            #[cfg(target_os = "macos")]
            {
                let sound = if success {
                    "/System/Library/Sounds/Pop.aiff"
                } else {
                    "/System/Library/Sounds/Basso.aiff"
                };
                let _ = std::process::Command::new("/usr/bin/afplay")
                    .arg(sound)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            #[cfg(target_os = "windows")]
            {
                #[link(name = "user32")]
                unsafe extern "system" {
                    fn MessageBeep(u_type: u32) -> i32;
                }
                const MB_OK: u32 = 0x0000_0000;
                const MB_ICONHAND: u32 = 0x0000_0010;
                unsafe {
                    MessageBeep(if success { MB_OK } else { MB_ICONHAND });
                }
            }
            #[cfg(target_os = "linux")]
            {
                let event = if success { "complete" } else { "dialog-error" };
                let _ = std::process::Command::new("canberra-gtk-play")
                    .args(["-i", event])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        });
}

fn current_hm_timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    #[cfg(unix)]
    {
        let t = now as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
        if ok {
            return format!("{:02}:{:02}", tm.tm_hour, tm.tm_min);
        }
    }
    let mins = (now / 60) % (24 * 60);
    format!("{:02}:{:02}", mins / 60, mins % 60)
}

fn record_session_history(state: &AppState, text: &str) {
    let enabled = state
        .config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .session_history;
    if !enabled || text.is_empty() {
        return;
    }
    let entry = HistoryEntry {
        chars: text.chars().count(),
        timestamp: current_hm_timestamp(),
        text: text.to_owned(),
    };
    let mut history = state
        .session_history
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    history.push_front(entry);
    while history.len() > MAX_SESSION_HISTORY {
        history.pop_back();
    }
}

fn clear_session_history(state: &AppState) {
    state
        .session_history
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

fn supports_repeat_region() -> bool {
    cfg!(target_os = "windows") || is_wayland_session()
}

fn build_tray_icon_pixels(monochrome: bool, warning: bool, paused: bool) -> Vec<u8> {
    const GREEN: [u8; 3] = [0x00, 0xFF, 0x41];
    const MONO: [u8; 3] = [0xFF, 0xFF, 0xFF];
    const WARN_DOT: [u8; 3] = [0xF5, 0x9E, 0x0B];
    let rgb = if monochrome { MONO } else { GREEN };
    let alpha = if paused { 115 } else { 255 };
    let mut pixels = vec![0u8; 22 * 22 * 4];
    for y in 0..22 {
        for x in 0..22 {
            let border = !(2..20).contains(&x) || !(2..20).contains(&y);
            let textline = (y == 8 || y == 13) && (4..18).contains(&x);
            let warn_badge = warning && (15..21).contains(&x) && (15..21).contains(&y);
            if warn_badge {
                let i = (y * 22 + x) * 4;
                let badge_rgb = if monochrome { MONO } else { WARN_DOT };
                pixels[i] = badge_rgb[0];
                pixels[i + 1] = badge_rgb[1];
                pixels[i + 2] = badge_rgb[2];
                pixels[i + 3] = 255;
            } else if border || textline {
                let i = (y * 22 + x) * 4;
                pixels[i] = rgb[0];
                pixels[i + 1] = rgb[1];
                pixels[i + 2] = rgb[2];
                pixels[i + 3] = alpha;
            }
        }
    }
    pixels
}

fn diagnostic_status_label(out: &Outcome) -> String {
    match (out.status, out.reason) {
        (Status::Copied, _) => format!("copied ({} chars)", out.chars),
        (Status::Cancelled, _) => "cancelled".into(),
        (Status::Empty, _) => "empty".into(),
        (Status::PermissionDenied, _) => "permission_denied".into(),
        (Status::LowConfidence, _) => "low_confidence".into(),
        (Status::InProgress, _) => "in_progress".into(),
        (Status::Failed, Some(reason)) => {
            let r = match reason {
                Failure::Timeout => "timeout",
                Failure::InvalidPng => "invalid_png",
                Failure::Capture => "capture",
                Failure::Clipboard => "clipboard",
                Failure::Engine => "engine",
                Failure::Unsupported => "unsupported",
                Failure::UnsafeStorage => "unsafe_storage",
                Failure::Unavailable => "unavailable",
            };
            format!("failed ({r})")
        }
        (Status::Failed, None) => "failed".into(),
    }
}

fn diagnostics_view(state: &AppState) -> DiagnosticsView {
    DiagnosticsView {
        ipc_bound: state.ipc_bound.load(Ordering::SeqCst),
        autostart_active: state.autostart_active.load(Ordering::SeqCst),
        permission_granted: capture::permission_granted(),
        last_status: state
            .last_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
        hotkey_error: state
            .hotkey_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
        shortcuts_paused: state.shortcuts_paused.load(Ordering::SeqCst),
    }
}

fn emit_diagnostics(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let _ = app.emit_to("settings", "diagnostics-updated", diagnostics_view(&state));
}

fn open_review_window(app: &tauri::AppHandle, payload: ReviewPayload) {
    let app_handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        #[cfg(target_os = "macos")]
        let _ = app_handle.set_activation_policy(tauri::ActivationPolicy::Regular);
        if let Some(w) = app_handle.get_webview_window("review") {
            let _ = w.show();
            let _ = w.set_focus();
            let _ = app_handle.emit_to("review", "review-text", payload);
            return;
        }
        if let Ok(w) = tauri::WebviewWindowBuilder::new(
            &app_handle,
            "review",
            tauri::WebviewUrl::App("index.html?mode=review".into()),
        )
        .title("ClipOCR — Review Text")
        .always_on_top(true)
        .inner_size(REVIEW_DEFAULT_WIDTH, REVIEW_DEFAULT_HEIGHT)
        .min_inner_size(REVIEW_MIN_WIDTH, REVIEW_MIN_HEIGHT)
        .resizable(true)
        .build()
        {
            let _ = w.set_focus();
            let _ = app_handle.emit_to("review", "review-text", payload);
        }
    });
}

enum OcrSource {
    Trigger(TriggerKind),
    Image(CapturedImage),
}

async fn run_ocr_source(
    app: &tauri::AppHandle,
    source: OcrSource,
    overrides: CaptureOverrides,
    interactive: bool,
) -> (Outcome, Option<String>) {
    let state = app.state::<AppState>();
    // Atomically check install-swap / restart state and register capture entry
    // so captures remain allowed during Downloading, are strictly blocked
    // during Installing / restart, and cannot race with `begin_install`.
    let entering = {
        let _gate = state
            .capture_install_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.update.is_applying_install() || state.restarting_for_update.load(Ordering::SeqCst)
        {
            None
        } else {
            Some(CaptureEnteringGuard::enter(state.capture_entering.clone()))
        }
    };
    let Some(_entering) = entering else {
        let out = Outcome::new(Status::InProgress);
        *state.last_status.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(diagnostic_status_label(&out));
        emit_diagnostics(app);
        refresh_menu(app);
        show_status_pill(app, "Update installing");
        return (out, None);
    };

    let base_config = state
        .config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let langs = state
        .languages
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    let mut effective_cfg = base_config.clone();
    if let Some(ref lang) = overrides.language {
        effective_cfg.language = lang.clone();
    }
    if let Some(ref sec) = overrides.secondary_languages {
        effective_cfg.secondary_languages = sec.clone();
    }
    if let Some(conf) = overrides.min_confidence {
        effective_cfg.min_confidence = conf;
    }
    if let Some(code_mode) = overrides.code_mode {
        effective_cfg.code_mode = code_mode;
    }
    if let Some(table_mode) = overrides.table_mode {
        effective_cfg.table_mode = table_mode;
    }
    effective_cfg.resolve_language(&langs);

    let collapse = overrides
        .collapse_line_breaks
        .unwrap_or(base_config.collapse_line_breaks);
    let smart_reflow = overrides.smart_reflow.unwrap_or(base_config.smart_reflow);
    let append = overrides.append.unwrap_or(base_config.append_mode);
    let requested_clipboard = overrides.should_write_clipboard();
    let defer_to_review = interactive && requested_clipboard && base_config.review_before_copy;
    let write_clipboard = requested_clipboard && !defer_to_review;

    let (out, text) = if state.config_blocked.load(Ordering::SeqCst)
        || effective_cfg.validate(&langs).is_err()
    {
        (Outcome::failed(Failure::Unsupported), None)
    } else {
        let options = effective_cfg.to_recognize_options();
        let feedback = DesktopFeedback(app.clone());
        match source {
            OcrSource::Trigger(TriggerKind::Capture) => {
                state
                    .pipeline
                    .run_capture_with_overrides(
                        options,
                        collapse,
                        smart_reflow,
                        append,
                        write_clipboard,
                        &feedback,
                    )
                    .await
            }
            OcrSource::Trigger(TriggerKind::RepeatLastRegion) => {
                state
                    .pipeline
                    .run_last_region_with_overrides(
                        options,
                        collapse,
                        smart_reflow,
                        append,
                        write_clipboard,
                        &feedback,
                    )
                    .await
            }
            OcrSource::Trigger(TriggerKind::ClipboardImage) => match read_clipboard_image(app) {
                Ok(image) => {
                    state
                        .pipeline
                        .run_on_image(
                            image,
                            options,
                            collapse,
                            smart_reflow,
                            append,
                            write_clipboard,
                            &feedback,
                        )
                        .await
                }
                Err(e) => (Outcome::failed(e), None),
            },
            OcrSource::Image(image) => {
                state
                    .pipeline
                    .run_on_image(
                        image,
                        options,
                        collapse,
                        smart_reflow,
                        append,
                        write_clipboard,
                        &feedback,
                    )
                    .await
            }
        }
    };

    if defer_to_review && out.status == Status::Copied {
        if let Some(ref recognized) = text {
            let payload = ReviewPayload::from_text(recognized.clone());
            *state
                .review_buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(payload.clone());
            state.tick_wake.notify_one();
            refresh_menu(app);
            open_review_window(app, payload);
            return (out, text);
        }
    }

    if out.status == Status::Copied && write_clipboard {
        if let Some(ref recognized) = text {
            record_session_history(&state, recognized);
        }
    }

    *state.last_status.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(diagnostic_status_label(&out));
    emit_diagnostics(app);
    state.tick_wake.notify_one();
    refresh_menu(app);
    notify_capture(app, &out, text.as_deref());
    (out, text)
}

pub async fn run_capture(app: &tauri::AppHandle) -> Outcome {
    run_ocr_source(
        app,
        OcrSource::Trigger(TriggerKind::Capture),
        CaptureOverrides::default(),
        true,
    )
    .await
    .0
}

fn trigger_mode(app: &tauri::AppHandle, kind: TriggerKind, overrides: CaptureOverrides) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        run_ocr_source(&app, OcrSource::Trigger(kind), overrides, true).await;
    });
}

pub fn trigger(app: &tauri::AppHandle) {
    trigger_mode(app, TriggerKind::Capture, CaptureOverrides::default());
}

fn trigger_image_file_picker(app: &tauri::AppHandle) {
    use tauri_plugin_dialog::DialogExt;
    let app_handle = app.clone();
    tauri::async_runtime::spawn(async move {
        #[cfg(target_os = "macos")]
        let activated = {
            let no_windows = app_handle.get_webview_window("settings").is_none()
                && app_handle.get_webview_window("selftest").is_none()
                && app_handle.get_webview_window("review").is_none();
            if no_windows {
                let _ = app_handle.set_activation_policy(tauri::ActivationPolicy::Regular);
                true
            } else {
                false
            }
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        app_handle
            .dialog()
            .file()
            .set_title("Choose an image to OCR")
            .add_filter("Images", &["png", "jpg", "jpeg", "webp", "tif", "tiff"])
            .pick_file(move |picked| {
                let _ = tx.send(picked);
            });
        let picked = rx.await.ok().flatten();
        #[cfg(target_os = "macos")]
        if activated
            && app_handle.get_webview_window("settings").is_none()
            && app_handle.get_webview_window("selftest").is_none()
            && app_handle.get_webview_window("review").is_none()
        {
            let _ = app_handle.set_activation_policy(tauri::ActivationPolicy::Accessory);
        }
        let Some(file_path) = picked else {
            return;
        };
        let Ok(path) = file_path.into_path() else {
            show_error_pill(&app_handle, "Unsupported file path");
            return;
        };
        let read_res = tokio::task::spawn_blocking(move || -> Result<CapturedImage, Failure> {
            use std::io::Read;
            let file = std::fs::File::open(&path).map_err(|_| Failure::InvalidPng)?;
            let mut bytes = Vec::new();
            file.take(core::MAX_CAPTURE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| Failure::InvalidPng)?;
            if bytes.len() > core::MAX_CAPTURE_BYTES {
                return Err(Failure::InvalidPng);
            }
            core::decode_local_image_bytes(&bytes)
        })
        .await;
        match read_res {
            Ok(Ok(image)) => {
                run_ocr_source(
                    &app_handle,
                    OcrSource::Image(image),
                    CaptureOverrides::default(),
                    true,
                )
                .await;
            }
            _ => {
                let out = Outcome::failed(Failure::InvalidPng);
                notify_capture(&app_handle, &out, None);
            }
        }
    });
}

struct AppRequest(tauri::AppHandle);
#[async_trait::async_trait]
impl ipc::RequestHandler for AppRequest {
    async fn capture(&self) -> Outcome {
        run_ocr_source(
            &self.0,
            OcrSource::Trigger(TriggerKind::Capture),
            CaptureOverrides::default(),
            false,
        )
        .await
        .0
    }

    async fn handle(&self, req: ipc::IpcRequest) -> ipc::IpcResponse {
        match req {
            ipc::IpcRequest::Capture {
                overrides,
                return_text,
            } => {
                let (outcome, text) = run_ocr_source(
                    &self.0,
                    OcrSource::Trigger(TriggerKind::Capture),
                    overrides.into(),
                    false,
                )
                .await;
                ipc::IpcResponse {
                    outcome,
                    text: if return_text { text } else { None },
                    languages: None,
                    status_info: None,
                }
            }
            ipc::IpcRequest::CaptureLastRegion {
                overrides,
                return_text,
            } => {
                let (outcome, text) = run_ocr_source(
                    &self.0,
                    OcrSource::Trigger(TriggerKind::RepeatLastRegion),
                    overrides.into(),
                    false,
                )
                .await;
                ipc::IpcResponse {
                    outcome,
                    text: if return_text { text } else { None },
                    languages: None,
                    status_info: None,
                }
            }
            ipc::IpcRequest::ClipboardImage {
                overrides,
                return_text,
            } => {
                let (outcome, text) = run_ocr_source(
                    &self.0,
                    OcrSource::Trigger(TriggerKind::ClipboardImage),
                    overrides.into(),
                    false,
                )
                .await;
                ipc::IpcResponse {
                    outcome,
                    text: if return_text { text } else { None },
                    languages: None,
                    status_info: None,
                }
            }
            ipc::IpcRequest::Status => {
                let state = self.0.state::<AppState>();
                let cfg = state
                    .config
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let last_status = state
                    .last_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let info = ipc::IpcStatusInfo {
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    engine: cfg.engine,
                    language: cfg.language,
                    hotkey: config::display_hotkey(&cfg.hotkey),
                    hotkey_active: state.hotkey_active.load(Ordering::SeqCst),
                    shortcuts_paused: state.shortcuts_paused.load(Ordering::SeqCst),
                    permission_granted: capture::permission_granted(),
                    ipc_bound: state.ipc_bound.load(Ordering::SeqCst),
                    is_wayland: is_wayland_session(),
                    supports_repeat_region: supports_repeat_region(),
                    last_status,
                };
                ipc::IpcResponse {
                    outcome: Outcome::new(Status::Copied),
                    text: None,
                    languages: None,
                    status_info: Some(info),
                }
            }
            ipc::IpcRequest::ListLanguages => {
                let state = self.0.state::<AppState>();
                if let Ok(fresh) = engine::languages() {
                    *state.languages.lock().unwrap_or_else(|e| e.into_inner()) = fresh;
                }
                let langs = state
                    .languages
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                ipc::IpcResponse {
                    outcome: Outcome::new(Status::Copied),
                    text: None,
                    languages: Some(langs),
                    status_info: None,
                }
            }
        }
    }
}

fn show_status_pill_for(app: &tauri::AppHandle, message: &str, duration: Duration) {
    let gen = show_pill(app, message);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(duration).await;
        destroy_pill_if_gen(&app, gen);
    });
}

fn show_status_pill(app: &tauri::AppHandle, message: &str) {
    let duration_ms = app
        .state::<AppState>()
        .config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pill_duration_ms;
    show_status_pill_for(app, message, Duration::from_millis(u64::from(duration_ms)));
}

fn show_error_pill(app: &tauri::AppHandle, message: &str) {
    show_status_pill_for(app, message, ERROR_PILL_DURATION);
}

fn notify_capture(app: &tauri::AppHandle, out: &Outcome, recognized_text: Option<&str>) {
    let (pill_enabled, pill_duration_ms, pill_preview, sound_feedback) = {
        let state = app.state::<AppState>();
        let cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
        (
            cfg.pill_enabled,
            cfg.pill_duration_ms,
            cfg.pill_preview,
            cfg.sound_feedback,
        )
    };
    if sound_feedback {
        match out.status {
            Status::Copied => play_sound_cue(true),
            Status::Failed | Status::PermissionDenied | Status::LowConfidence => {
                play_sound_cue(false)
            }
            Status::Cancelled | Status::Empty | Status::InProgress => {}
        }
    }
    if !pill_enabled {
        return;
    }
    let preview = if pill_preview && out.status == Status::Copied {
        recognized_text
    } else {
        None
    };
    let message = status_pill_message_with_preview(out, preview);
    let base_ms = u64::from(pill_duration_ms);
    let duration = match out.status {
        Status::Failed | Status::PermissionDenied => Duration::from_millis(base_ms.max(3000)),
        _ => Duration::from_millis(base_ms),
    };
    show_status_pill_for(app, &message, duration);
}

fn notify(app: &tauri::AppHandle, out: &Outcome) {
    notify_capture(app, out, None);
}
/// Open the canonical release page in the system browser (Rust side).
/// The URL is validated at the POINT OF USE against the exact shape
/// release.yml generates (`is_canonical_release_url`): a crafted manifest
/// must never put quotes or shell metacharacters in front of an OS
/// launcher. Windows deliberately does NOT shell out through cmd
/// (`std::process::Command` cannot use ShellExecute for a bare URL); the
/// no-shell launcher is `explorer.exe <url>`, which opens the default
/// browser via the shell URL association with plain CreateProcessW argv —
/// no cmd parsing anywhere in the path.
fn spawn_detached_and_reap(mut cmd: std::process::Command) -> Option<std::thread::JoinHandle<()>> {
    use std::process::Stdio;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    std::thread::Builder::new()
        .name("clipocr-open-reap".into())
        .spawn(move || {
            let _ = child.wait();
        })
        .ok()
}

fn open_release_page(url: &str) -> Result<(), &'static str> {
    if !update::is_canonical_release_url(url) {
        return Err("Update link unavailable");
    }
    #[cfg(target_os = "windows")]
    let cmd = {
        let mut c = std::process::Command::new("explorer.exe");
        c.arg(url);
        c
    };
    #[cfg(not(target_os = "windows"))]
    let cmd = {
        let mut c = std::process::Command::new(if cfg!(target_os = "macos") {
            "/usr/bin/open"
        } else {
            "xdg-open"
        });
        c.arg(url);
        c
    };
    if spawn_detached_and_reap(cmd).is_none() {
        return Err("Could not open release page in browser");
    }
    Ok(())
}

/// Resident tick: run the update manager's cadence (deferred while a
/// capture/OCR lease is held or a confirmation dialog is open), push status
/// transitions to Settings, and refresh the tray. No network in the startup
/// critical path. Returns `true` if a check was started on this tick.
fn update_tick(app: &tauri::AppHandle) -> bool {
    let state = app.state::<AppState>();
    let manager = state.update.clone();
    let busy = state.capture_busy();
    if let Some(lease) = manager.tick(Instant::now(), busy) {
        refresh_menu(app);
        let _ = app.emit_to("settings", "update-state", update_view(&manager));
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let check_manager = manager.clone();
            tauri::async_runtime::spawn_blocking(move || {
                check_manager.run_check(&lease, std::time::SystemTime::now());
            })
            .await
            .ok();
            refresh_menu(&app);
            let _ = app.emit_to("settings", "update-state", update_view(&manager));
        });
        true
    } else {
        refresh_menu(app);
        let _ = app.emit_to("settings", "update-state", update_view(&manager));
        false
    }
}

fn linux_capture_label(wayland_display: Option<&str>, x11_display: Option<&str>) -> &'static str {
    if wayland_display.is_some_and(|v| !v.trim().is_empty()) {
        "Capture: Wayland (grim/slurp or portal)"
    } else if x11_display.is_some_and(|v| !v.trim().is_empty()) {
        "Capture: X11 (maim)"
    } else {
        "⚠ Capture: no display session detected"
    }
}

fn is_wayland_session() -> bool {
    cfg!(target_os = "linux")
        && std::env::var("WAYLAND_DISPLAY").is_ok_and(|v| !v.trim().is_empty())
}

fn refresh_menu(app: &tauri::AppHandle) {
    // Dispatch the state snapshot, diff against `tray_snapshot`, and OS menu
    // mutations together on the main thread so concurrent callers (e.g.
    // download progress chunks vs cancel/install transitions) can never apply
    // out-of-order `set_text` updates that desynchronize the tray cache.
    let app_handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        refresh_menu_on_main(&app_handle);
    });
}

fn rebuild_lang_submenu(
    app: &tauri::AppHandle,
    submenu: &Submenu<tauri::Wry>,
    active_lang: &str,
    languages: &[String],
) {
    if let Ok(existing) = submenu.items() {
        for _ in 0..existing.len() {
            let _ = submenu.remove_at(0);
        }
    }
    if languages.is_empty() {
        if let Ok(empty) = MenuItem::with_id(
            app,
            "lang_none",
            "No OCR languages installed",
            false,
            None::<&str>,
        ) {
            let _ = submenu.append(&empty);
        }
        return;
    }
    for lang in languages {
        let id = format!("lang:{lang}");
        let checked = lang == active_lang;
        if let Ok(item) = CheckMenuItem::with_id(app, id, lang, true, checked, None::<&str>) {
            let _ = submenu.append(&item);
        }
    }
}

fn rebuild_history_submenu(
    app: &tauri::AppHandle,
    submenu: &Submenu<tauri::Wry>,
    labels: &[String],
) {
    if let Ok(existing) = submenu.items() {
        for _ in 0..existing.len() {
            let _ = submenu.remove_at(0);
        }
    }
    if labels.is_empty() {
        if let Ok(empty) = MenuItem::with_id(
            app,
            "history_empty",
            "No recent captures",
            false,
            None::<&str>,
        ) {
            let _ = submenu.append(&empty);
        }
        return;
    }
    for (idx, label) in labels.iter().enumerate() {
        let id = format!("history:{idx}");
        if let Ok(item) = MenuItem::with_id(app, id, label, true, None::<&str>) {
            let _ = submenu.append(&item);
        }
    }
    if let Ok(sep) = PredefinedMenuItem::separator(app) {
        let _ = submenu.append(&sep);
    }
    if let Ok(clear) = MenuItem::with_id(app, "history_clear", "Clear history", true, None::<&str>)
    {
        let _ = submenu.append(&clear);
    }
}

fn refresh_menu_on_main(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let config = state
        .config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let languages = state
        .languages
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let config_warning = state
        .config_error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    let history_labels: Vec<String> = if config.session_history {
        state
            .session_history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .enumerate()
            .map(|(idx, e)| format!("Item #{} ({} chars, {})", idx + 1, e.chars, e.timestamp))
            .collect()
    } else {
        Vec::new()
    };
    // Never hold a state mutex while calling a main-thread menu API: the main
    // thread can simultaneously be servicing a Settings command needing it.
    let active = state.hotkey_active.load(Ordering::SeqCst);
    let paused = state.shortcuts_paused.load(Ordering::SeqCst);
    let wayland = is_wayland_session();
    let update_snap = state.update.snapshot();
    let update_status = update_snap.status;
    let is_skipped = update_snap.is_skipped;
    let permission = capture::permission_granted();
    let hotkey_display = config::display_hotkey(&config.hotkey);
    let repeat_enabled = supports_repeat_region() && state.platform_capture.has_last_region();

    let hotkey_text = format!(
        "Hotkey: {hotkey_display}{}",
        if wayland {
            " (compositor bind)"
        } else if paused {
            " — PAUSED"
        } else if active {
            ""
        } else {
            " — INACTIVE (use Capture)"
        }
    );
    let engine_text = format!(
        "Engine: {} ({}){}",
        engine_label(),
        config.language,
        if config_warning {
            " — SETTINGS REQUIRED"
        } else {
            ""
        }
    );
    let update_text = match &update_status {
        update::UpdateStatus::Available { latest } if is_skipped => {
            format!("Updates: Skipped v{latest}")
        }
        _ => update_status.tray_label(),
    };
    let can_install = update_snap.can_install;
    let update_action_text = match &update_status {
        update::UpdateStatus::Available { latest } => {
            if can_install {
                format!("Update to v{latest}…")
            } else {
                format!("Review update v{latest}…")
            }
        }
        update::UpdateStatus::Failed { reason }
            if reason.phase() == update::FailurePhase::Install =>
        {
            if let Some(avail) = &update_snap.available {
                if can_install {
                    format!("Retry update v{}…", avail.version)
                } else {
                    format!("Review update v{}…", avail.version)
                }
            } else {
                "Check for updates…".to_owned()
            }
        }
        update::UpdateStatus::Downloading { .. } | update::UpdateStatus::Installing { .. } => {
            update_status.tray_label()
        }
        _ => "Check for updates…".to_owned(),
    };
    let (update_notes_text, update_notes_enabled) = match &update_snap.available {
        Some(avail) => (format!("Release notes (v{})…", avail.version), true),
        None => ("Release notes…".to_owned(), false),
    };
    let permission_text = if cfg!(target_os = "macos") {
        if permission {
            "Screen Recording: granted (Open Settings)"
        } else {
            "⚠ Screen Recording REQUIRED — Open Settings"
        }
    } else if cfg!(target_os = "linux") {
        let wl = std::env::var("WAYLAND_DISPLAY").ok();
        let x11 = std::env::var("DISPLAY").ok();
        linux_capture_label(wl.as_deref(), x11.as_deref())
    } else if cfg!(target_os = "windows") {
        "Capture: crosshair region"
    } else {
        "⚠ Capture unsupported on this platform"
    }
    .to_owned();
    let base: String = if cfg!(not(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "windows"
    ))) {
        "ClipOCR — unsupported platform".into()
    } else if !permission && cfg!(target_os = "macos") {
        "ClipOCR — Screen Recording permission required".into()
    } else if wayland {
        format!(
            "ClipOCR — Wayland: bind {hotkey_display} to clipocr --capture-ocr in your compositor"
        )
    } else if paused {
        "ClipOCR — global shortcuts paused".into()
    } else if !active {
        "ClipOCR — hotkey INACTIVE; use tray Capture".into()
    } else {
        "ClipOCR — on-device OCR".into()
    };
    // Update text only ever APPENDS in the no-warning branch, and is muted
    // when the user explicitly skipped this version.
    let tooltip = if !is_skipped {
        if let (update::UpdateStatus::Available { latest }, "ClipOCR — on-device OCR") =
            (&update_status, base.as_str())
        {
            format!("{base} — update v{latest} available")
        } else {
            base
        }
    } else {
        base
    };

    let has_warning = (!permission && cfg!(target_os = "macos"))
        || config_warning
        || (!active && !wayland && !paused);
    let icon_key = (config.monochrome_tray_icon, has_warning, paused);

    let next = TraySnapshot {
        hotkey_text,
        engine_text,
        update_text,
        update_action_text,
        update_notes_text,
        update_notes_enabled,
        permission_text,
        tooltip,
        collapse_checked: config.collapse_line_breaks,
        code_checked: config.code_mode,
        table_checked: config.table_mode,
        append_checked: config.append_mode,
        paused_checked: paused,
        repeat_enabled,
        languages_key: (config.language.clone(), languages.clone()),
        history_enabled: config.session_history,
        history_labels: history_labels.clone(),
        icon_key,
    };
    let prev = {
        let mut guard = state
            .tray_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *guard, next.clone())
    };
    if next.hotkey_text != prev.hotkey_text {
        let _ = state.hotkey_item.set_text(&next.hotkey_text);
    }
    if next.engine_text != prev.engine_text {
        let _ = state.engine_item.set_text(&next.engine_text);
    }
    if next.update_text != prev.update_text {
        let _ = state.update_item.set_text(&next.update_text);
    }
    if next.update_action_text != prev.update_action_text {
        let _ = state.update_action.set_text(&next.update_action_text);
    }
    if next.update_notes_text != prev.update_notes_text {
        let _ = state.update_notes.set_text(&next.update_notes_text);
    }
    if next.update_notes_enabled != prev.update_notes_enabled {
        let _ = state.update_notes.set_enabled(next.update_notes_enabled);
    }
    if next.permission_text != prev.permission_text {
        let _ = state.permission_item.set_text(&next.permission_text);
    }
    if next.collapse_checked != prev.collapse_checked {
        let _ = state
            .toggle_collapse_item
            .set_checked(next.collapse_checked);
    }
    if next.code_checked != prev.code_checked {
        let _ = state.toggle_code_item.set_checked(next.code_checked);
    }
    if next.table_checked != prev.table_checked {
        let _ = state.toggle_table_item.set_checked(next.table_checked);
    }
    if next.append_checked != prev.append_checked {
        let _ = state.toggle_append_item.set_checked(next.append_checked);
    }
    if next.paused_checked != prev.paused_checked {
        let _ = state.toggle_pause_item.set_checked(next.paused_checked);
    }
    if next.repeat_enabled != prev.repeat_enabled {
        let _ = state.repeat_item.set_enabled(next.repeat_enabled);
    }
    if next.languages_key != prev.languages_key {
        rebuild_lang_submenu(app, &state.lang_submenu, &config.language, &languages);
    }
    if next.history_enabled != prev.history_enabled {
        if next.history_enabled {
            rebuild_history_submenu(app, &state.history_submenu, &history_labels);
            if state.tray_menu.get("history_submenu").is_none() {
                let insert_pos = state
                    .tray_menu
                    .items()
                    .ok()
                    .and_then(|items| {
                        items
                            .iter()
                            .position(|i| i.id().as_ref() == "lang_submenu")
                            .map(|p| p + 1)
                    })
                    .unwrap_or(5);
                let _ = state.tray_menu.insert(&state.history_submenu, insert_pos);
            }
        } else if state.tray_menu.get("history_submenu").is_some() {
            let _ = state.tray_menu.remove(&state.history_submenu);
        }
    } else if next.history_enabled && next.history_labels != prev.history_labels {
        rebuild_history_submenu(app, &state.history_submenu, &history_labels);
    }
    if next.tooltip != prev.tooltip {
        if let Some(tray) = app.tray_by_id("clipocr") {
            let _ = tray.set_tooltip(Some(&next.tooltip));
        }
    }
    if next.icon_key != prev.icon_key {
        if let Some(tray) = app.tray_by_id("clipocr") {
            let (mono, warn, paused_flag) = next.icon_key;
            let pixels = build_tray_icon_pixels(mono, warn, paused_flag);
            let _ = tray.set_icon(Some(tauri::image::Image::new_owned(pixels, 22, 22)));
            let _ = tray.set_icon_as_template(mono && cfg!(target_os = "macos"));
        }
    }
}
fn engine_label() -> &'static str {
    if cfg!(target_os = "windows") {
        "WinRT"
    } else if cfg!(target_os = "linux") {
        "Tesseract"
    } else {
        "macVision"
    }
}
fn sync_hotkey(app: &tauri::AppHandle, config: &Config) {
    let state = app.state::<AppState>();
    let shortcuts = app.global_shortcut();
    // On Wayland the X11 grab never receives native Wayland key events; users
    // bind `clipocr --capture-ocr` in their compositor instead. Skip calling
    // `register(...)` so we never grab keys under XWayland.
    if is_wayland_session() {
        let _ = shortcuts.unregister_all();
        state
            .hotkey_map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        state.hotkey_active.store(false, Ordering::SeqCst);
        *state.hotkey_error.lock().unwrap_or_else(|e| e.into_inner()) =
            Some("Wayland session (bind shortcut in compositor)".to_owned());
        emit_diagnostics(app);
        return;
    }
    if shortcuts.unregister_all().is_err() {
        // Keep existing `hotkey_active` rather than falsely claiming inactive
        // while the previous shortcut may still be registered.
        *state.hotkey_error.lock().unwrap_or_else(|e| e.into_inner()) =
            Some("Could not release previous shortcut before re-registering".to_owned());
        emit_diagnostics(app);
        return;
    }
    let mut map = HashMap::new();
    if state.shortcuts_paused.load(Ordering::SeqCst) {
        *state.hotkey_map.lock().unwrap_or_else(|e| e.into_inner()) = map;
        state.hotkey_active.store(false, Ordering::SeqCst);
        *state.hotkey_error.lock().unwrap_or_else(|e| e.into_inner()) =
            Some("Global shortcuts paused".to_owned());
        emit_diagnostics(app);
        return;
    }

    let mut errors: Vec<String> = Vec::new();
    let primary_str = config::resolve_hotkey(&config.hotkey);
    let primary_active = match config::parse_hotkey(primary_str) {
        Ok(sc) => {
            if shortcuts.register(sc).is_ok() {
                map.insert(sc.id(), HotkeyAction::Primary);
                true
            } else {
                errors.push("Shortcut registration failed (conflict or unavailable)".to_owned());
                false
            }
        }
        Err(_) => {
            errors.push("Primary shortcut is invalid".to_owned());
            false
        }
    };

    let secondaries = [
        (
            &config.hotkey_alt_lines,
            HotkeyAction::AltLines,
            "Alt line-break",
        ),
        (&config.hotkey_append, HotkeyAction::Append, "Append"),
        (
            &config.hotkey_clipboard_image,
            HotkeyAction::ClipboardImage,
            "Clipboard image",
        ),
        (
            &config.hotkey_repeat_region,
            HotkeyAction::RepeatRegion,
            "Repeat region",
        ),
    ];
    for (raw, action, label) in secondaries {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match config::parse_hotkey(trimmed) {
            Ok(sc) => {
                if map.contains_key(&sc.id()) {
                    continue;
                }
                if shortcuts.register(sc).is_ok() {
                    map.insert(sc.id(), action);
                } else {
                    errors.push(format!("{label} shortcut registration failed"));
                }
            }
            Err(_) => {
                errors.push(format!("{label} shortcut is invalid"));
            }
        }
    }

    *state.hotkey_map.lock().unwrap_or_else(|e| e.into_inner()) = map;
    state.hotkey_active.store(primary_active, Ordering::SeqCst);
    *state.hotkey_error.lock().unwrap_or_else(|e| e.into_inner()) = if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    };
    emit_diagnostics(app);
}
fn open_settings(app: &tauri::AppHandle) {
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let _ = tauri::WebviewWindowBuilder::new(
        app,
        "settings",
        tauri::WebviewUrl::App("index.html#settings".into()),
    )
    .title("ClipOCR Settings")
    .inner_size(SETTINGS_DEFAULT_WIDTH, SETTINGS_DEFAULT_HEIGHT)
    .min_inner_size(SETTINGS_MIN_WIDTH, SETTINGS_MIN_HEIGHT)
    .resizable(true)
    .build();
}
#[derive(serde::Serialize)]
pub struct SettingsView {
    config: Config,
    /// Platform-form shortcut label (Cmd+Alt+X on macOS, Ctrl+Alt+X elsewhere).
    hotkey_display: String,
    languages: Vec<String>,
    shipped_engine: config::EngineId,
    hotkey_active: bool,
    warning: Option<String>,
    version: &'static str,
    /// Passive update-check state for the Updates section (no network
    /// happens through this view — the resident performs any request).
    update: UpdateView,
    /// Fixed non-sensitive diagnostic status fields (never OCR text).
    diagnostics: DiagnosticsView,
    is_wayland: bool,
    platform_os: String,
    linux_capture: Option<capture::LinuxCaptureDiagnostics>,
    tessdata_dirs: Vec<String>,
    supports_repeat_region: bool,
}

#[derive(serde::Serialize, Clone)]
pub struct DiagnosticsView {
    pub ipc_bound: bool,
    pub autostart_active: bool,
    pub permission_granted: bool,
    pub last_status: Option<String>,
    pub hotkey_error: Option<String>,
    pub shortcuts_paused: bool,
}

#[derive(serde::Serialize, Clone, Debug, PartialEq, Eq)]
pub struct UpdateView {
    /// Monotonically increasing sequence number for stale-snapshot rejection in UI.
    pub seq: u64,
    /// Whether automatic background update checks are enabled.
    pub enabled: bool,
    /// Active release channel (`"stable"` | `"beta"`).
    pub channel: update::UpdateChannel,
    /// One of: off | not_checked | checking | up_to_date | available | downloading | installing | failed.
    pub state: String,
    pub latest: Option<String>,
    pub notes_url: Option<String>,
    /// Sanitized plain-text release notes preview (<= 1000 chars).
    pub notes: Option<String>,
    /// RFC 3339 release publish timestamp from manifest, if present.
    pub pub_date: Option<String>,
    /// ISO-8601 UTC timestamp of the last successful check (`YYYY-MM-DDTHH:MM:SSZ`).
    pub last_checked: Option<String>,
    /// Fixed reason label (never a framework error string).
    pub reason: Option<&'static str>,
    /// Pipeline phase when `state == "failed"`: `"check"` or `"install"`.
    pub phase: Option<&'static str>,
    /// Download percentage (`0..=100`) while `state == "downloading"`.
    pub progress_percent: Option<u8>,
    pub downloaded_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    /// Whether in-app signed self-update is supported on this installation.
    pub can_install: bool,
    /// True while a download is active and cancellable (false once Installing begins).
    pub can_cancel: bool,
    /// True when a manual check is queued waiting for an active capture or dialog.
    pub pending_check: bool,
    /// Persisted user-muted version, if any.
    pub skipped_version: Option<String>,
    /// True when `latest == skipped_version` (suppresses passive banner/tooltip).
    pub is_skipped: bool,
}

#[derive(serde::Serialize, Clone, Debug)]
pub struct UpdateCheckResult {
    /// One of: `"started"` | `"deferred"` | `"throttled"` | `"busy"`.
    pub outcome: &'static str,
    pub retry_after_secs: Option<u32>,
    pub update: UpdateView,
}

#[derive(serde::Serialize, Clone, Debug)]
pub struct InstallUpdateResult {
    /// One of: `"started"` | `"cancelled"` | `"opened_release_page"`.
    pub outcome: &'static str,
    pub update: UpdateView,
}

fn update_view(manager: &update::UpdateManager) -> UpdateView {
    use update::UpdateStatus as S;
    let snap = manager.snapshot();
    let avail_version = snap.available.as_ref().map(|a| a.version.clone());
    let (state, latest, progress_percent, downloaded_bytes, total_bytes, reason, phase) =
        match snap.status {
            S::Off => ("off", avail_version, None, None, None, None, None),
            S::NotChecked => ("not_checked", avail_version, None, None, None, None, None),
            S::Checking => ("checking", avail_version, None, None, None, None, None),
            S::UpToDate { latest } => ("up_to_date", Some(latest), None, None, None, None, None),
            S::Available { latest } => ("available", Some(latest), None, None, None, None, None),
            S::Downloading {
                latest,
                percent,
                downloaded_bytes,
                total_bytes,
            } => (
                "downloading",
                Some(latest),
                percent,
                downloaded_bytes,
                total_bytes,
                None,
                None,
            ),
            S::Installing { latest } => ("installing", Some(latest), None, None, None, None, None),
            S::Failed { reason } => (
                "failed",
                avail_version,
                None,
                None,
                None,
                Some(reason.label()),
                Some(reason.phase().as_str()),
            ),
        };
    let (notes_url, notes, pub_date) = match snap.available {
        Some(avail) => (Some(avail.notes_url), avail.notes, avail.pub_date),
        None => (None, None, None),
    };
    UpdateView {
        seq: snap.seq,
        enabled: snap.enabled,
        channel: snap.channel,
        state: state.to_owned(),
        latest,
        notes_url,
        notes,
        pub_date,
        last_checked: snap.last_checked_iso,
        reason,
        phase,
        progress_percent,
        downloaded_bytes,
        total_bytes,
        can_install: snap.can_install,
        can_cancel: snap.can_cancel,
        pending_check: snap.pending_manual,
        skipped_version: snap.skipped_version,
        is_skipped: snap.is_skipped,
    }
}

fn classify_updater_error(err: &tauri_plugin_updater::Error) -> update::CheckReason {
    use tauri_plugin_updater::Error as E;
    use update::CheckReason as R;
    match err {
        E::Minisign(_)
        | E::Base64(_)
        | E::SignatureUtf8(_)
        | E::SignedVersionMismatch { .. }
        | E::MissingSignedVersion
        | E::InsecureTransportProtocol => R::VerificationFailed,
        E::AuthenticationFailed => R::ElevationCancelled,
        E::Io(io_err) if io_err.kind() == std::io::ErrorKind::PermissionDenied => {
            R::ElevationCancelled
        }
        E::PreviousAppNotRestored(_) => R::BackupNotRestored,
        E::Reqwest(_)
        | E::Network(_)
        | E::Http(_)
        | E::ReleaseNotFound
        | E::UrlParse(_)
        | E::TargetNotFound(_)
        | E::TargetsNotFound(_)
        | E::EmptyEndpoints
        | E::Serialization(_)
        | E::Semver(_) => R::DownloadFailed,
        _ => R::InstallFailed,
    }
}

fn validate_download_redirect_url(url: &str, previous_hops: usize) -> Result<(), &'static str> {
    if previous_hops >= update::MAX_DOWNLOAD_REDIRECT_HOPS {
        return Err("too many update download redirects");
    }
    if update::is_allowed_download_url(url) {
        Ok(())
    } else {
        Err("update download redirect target not allowlisted")
    }
}

fn check_download_size_limit(
    downloaded: u64,
    content_len: Option<u64>,
) -> Result<(), &'static str> {
    if content_len.is_some_and(|total| total > update::MAX_DOWNLOAD_BYTES)
        || downloaded > update::MAX_DOWNLOAD_BYTES
    {
        return Err("update artifact exceeds maximum allowed size");
    }
    Ok(())
}

fn configure_updater_http_client(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    // `tauri-plugin-updater` enables `reqwest/rustls-no-provider` and only
    // installs the default rustls CryptoProvider inside `Updater::check()`.
    // When using `Updater::restore_update()` + `Update::download()`, ensure the
    // process-level ring provider is installed before `reqwest::ClientBuilder::build()`
    // so building the client never panics.
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    builder
        .https_only(true)
        .connect_timeout(update::DOWNLOAD_CONNECT_TIMEOUT)
        .read_timeout(update::DOWNLOAD_READ_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(
            |attempt| match validate_download_redirect_url(
                attempt.url().as_str(),
                attempt.previous().len(),
            ) {
                Ok(()) => attempt.follow(),
                Err(msg) => attempt.error(msg),
            },
        ))
}

fn build_confirmation_dialog_body(
    current: &str,
    latest: &str,
    pub_date: Option<&str>,
    notes: Option<&str>,
) -> String {
    let mut body = format!("Install ClipOCR v{current} → v{latest}?");
    if let Some(date) = pub_date {
        let short_date = date.get(..10).unwrap_or(date);
        body.push_str(&format!("\nReleased: {short_date}"));
    }
    if let Some(notes_text) = notes {
        let trimmed = notes_text.trim();
        if !trimmed.is_empty() {
            let preview: String = trimmed.chars().take(240).collect();
            body.push_str(&format!("\n\n{preview}"));
            if trimmed.chars().count() > 240 {
                body.push('…');
            }
        }
    }
    body.push_str("\n\nClipOCR will download the signed update from GitHub, verify its Ed25519 signature, install it, and restart.");
    body
}

async fn start_confirmed_update(app: tauri::AppHandle) -> Result<InstallUpdateResult, String> {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    use tauri_plugin_updater::UpdaterExt;

    let (available, can_install, update_mgr) = {
        let state = app.state::<AppState>();
        if state.capture_busy() {
            return Err("Wait for the current capture to finish before updating".into());
        }
        if state.update.is_installing() {
            return Err("Update already in progress".into());
        }
        let snap = state.update.snapshot();
        let eligible = match &snap.status {
            update::UpdateStatus::Available { .. } => true,
            update::UpdateStatus::Failed { reason }
                if reason.phase() == update::FailurePhase::Install =>
            {
                snap.available.is_some()
            }
            _ => false,
        };
        let Some(available) = snap.available.filter(|_| eligible) else {
            return Err("No update available".into());
        };
        (available, snap.can_install, state.update.clone())
    };

    if !can_install {
        open_release_page(&available.notes_url).map_err(str::to_owned)?;
        return Ok(InstallUpdateResult {
            outcome: "opened_release_page",
            update: update_view(&update_mgr),
        });
    }

    // Hold the confirmation guard across the modal dialog and `begin_download`
    // so `UpdateManager::tick` cannot clobber `Available` while awaiting user input.
    let Some(_prompt_guard) = update_mgr.acquire_confirmation_guard() else {
        return Err("Update confirmation already open".into());
    };

    // On macOS, tray-triggered dialogs while Settings is closed run under
    // `ActivationPolicy::Accessory` and can appear occluded behind other apps.
    // Temporarily activate to `Regular` and restore `Accessory` afterward if
    // no windows are open.
    #[cfg(target_os = "macos")]
    let activated_for_dialog = {
        let no_windows = app.get_webview_window("settings").is_none()
            && app.get_webview_window("selftest").is_none()
            && app.get_webview_window("review").is_none();
        if no_windows {
            let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
            true
        } else {
            false
        }
    };

    let latest = available.version.clone();
    let dialog_body = build_confirmation_dialog_body(
        env!("CARGO_PKG_VERSION"),
        &latest,
        available.pub_date.as_deref(),
        available.notes.as_deref(),
    );

    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .message(dialog_body)
        .title("Update ClipOCR")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Update & Restart".into(),
            "Cancel".into(),
        ))
        .show(move |confirmed| {
            let _ = tx.send(confirmed);
        });
    let confirmed = rx.await.unwrap_or(false);

    #[cfg(target_os = "macos")]
    if activated_for_dialog
        && app.get_webview_window("settings").is_none()
        && app.get_webview_window("selftest").is_none()
        && app.get_webview_window("review").is_none()
    {
        let _ = app.set_activation_policy(tauri::ActivationPolicy::Accessory);
    }

    if !confirmed {
        return Ok(InstallUpdateResult {
            outcome: "cancelled",
            update: update_view(&update_mgr),
        });
    }

    let (mut lease, mut cancel_rx, view_after_start) = {
        let state = app.state::<AppState>();
        let Some((lease, cancel_rx)) = state.update.begin_download(latest.clone()) else {
            return Err("Update is no longer available — check for updates again".into());
        };
        let view = update_view(&state.update);
        let _ = app.emit_to("settings", "update-state", view.clone());
        (lease, cancel_rx, view)
    };
    refresh_menu(&app);

    let drop_app = app.clone();
    lease.set_on_abnormal_drop(move || {
        let state = drop_app.state::<AppState>();
        state.restarting_for_update.store(false, Ordering::SeqCst);
        let _ = drop_app.emit_to("settings", "update-state", update_view(&state.update));
        refresh_menu(&drop_app);
        show_error_pill(&drop_app, update::CheckReason::InstallFailed.label());
    });

    let app_handle = app.clone();
    let raw_manifest = available.raw_manifest;
    tauri::async_runtime::spawn(async move {
        let lease = lease;
        let fail_with =
            |app: &tauri::AppHandle, lease: &update::InstallLease, reason: update::CheckReason| {
                let state = app.state::<AppState>();
                state.restarting_for_update.store(false, Ordering::SeqCst);
                if state.update.fail_install(lease, reason) {
                    let _ = app.emit_to("settings", "update-state", update_view(&state.update));
                    refresh_menu(app);
                    show_error_pill(app, reason.label());
                }
            };

        // Harden the reqwest client used by tauri-plugin-updater: HTTPS-only,
        // connect + per-read stall timeouts, and strict per-hop redirect
        // allowlist matching `update::is_allowed_download_url`.
        //
        // On Windows, `on_before_exit` runs BEFORE `ShellExecuteW`: release
        // ONLY reversible resources (`ipc_server` + `instance.lock`) and NEVER
        // call irreversible `cleanup_before_exit()` here, so a declined UAC
        // prompt can cleanly restore `instance.lock` + `ipc_server` below.
        let exit_app = app_handle.clone();
        let updater = match app_handle
            .updater_builder()
            .timeout(update::CHECK_TOTAL_TIMEOUT)
            .configure_client(configure_updater_http_client)
            .on_before_exit(move || {
                release_instance_resources(&exit_app);
            })
            .build()
        {
            Ok(u) => u,
            Err(err) => {
                fail_with(&app_handle, &lease, classify_updater_error(&err));
                return;
            }
        };

        // Prefer `restore_update` with the already-fetched, validated raw JSON
        // manifest: avoids a redundant second HTTP fetch, prevents benign
        // release rollovers from misreporting `VerificationFailed`, and forces
        // `require_signed_version = true`.
        let mut upd = if let Some(raw_json) = raw_manifest {
            if lease.is_cancelled() {
                lease.mark_completed();
                return;
            }
            match updater.restore_update(raw_json) {
                Ok(Some(upd)) => upd,
                Ok(None) => {
                    fail_with(&app_handle, &lease, update::CheckReason::InstallFailed);
                    return;
                }
                Err(err) => {
                    fail_with(&app_handle, &lease, classify_updater_error(&err));
                    return;
                }
            }
        } else {
            let check_fut = tokio::time::timeout(update::CHECK_TOTAL_TIMEOUT, updater.check());
            tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    lease.mark_completed();
                    return;
                }
                res = check_fut => match res {
                    Ok(Ok(Some(upd))) => upd,
                    Ok(Ok(None)) => {
                        fail_with(&app_handle, &lease, update::CheckReason::InstallFailed);
                        return;
                    }
                    Ok(Err(err)) => {
                        fail_with(&app_handle, &lease, classify_updater_error(&err));
                        return;
                    }
                    Err(_) => {
                        fail_with(&app_handle, &lease, update::CheckReason::DownloadFailed);
                        return;
                    }
                }
            }
        };

        if upd.version != latest {
            // A newer release rolled out between check and fallback fetch:
            // report a non-alarmist download failure rather than signature error.
            let reason = if update::is_newer(&upd.version, &latest) == Some(true) {
                update::CheckReason::DownloadFailed
            } else {
                update::CheckReason::VerificationFailed
            };
            fail_with(&app_handle, &lease, reason);
            return;
        }
        if update::is_newer(&upd.version, env!("CARGO_PKG_VERSION")) != Some(true)
            || !update::is_allowed_manifest_asset_url(upd.download_url.as_str(), &latest)
        {
            fail_with(&app_handle, &lease, update::CheckReason::VerificationFailed);
            return;
        }

        // `Updater::update_from_release` leaves `Update.timeout = None`; set it
        // explicitly and also bound the entire download future with `tokio::time::timeout`.
        upd.timeout = Some(update::DOWNLOAD_TOTAL_TIMEOUT);

        let mut downloaded: u64 = 0;
        let mut last_percent: Option<u8> = None;
        let mut last_emit: Option<Instant> = None;
        let progress_app = app_handle.clone();
        let progress_latest = latest.clone();
        let size_exceeded = Arc::new(AtomicBool::new(false));
        let size_exceeded_cb = size_exceeded.clone();
        let (size_abort_tx, mut size_abort_rx) = tokio::sync::oneshot::channel::<()>();
        let mut size_abort_tx = Some(size_abort_tx);

        // Split `download` (which downloads AND verifies the Ed25519 signature +
        // signed version before returning `Ok(bytes)`) from `install` (blocking
        // decompression/file-swap/elevation). Never transition to `Installing`
        // inside `on_download_finish`, which fires BEFORE signature verification.
        let download_fut = tokio::time::timeout(
            update::DOWNLOAD_TOTAL_TIMEOUT,
            upd.download(
                move |chunk_len, content_len| {
                    downloaded = downloaded.saturating_add(chunk_len as u64);
                    if check_download_size_limit(downloaded, content_len).is_err() {
                        size_exceeded_cb.store(true, Ordering::SeqCst);
                        if let Some(tx) = size_abort_tx.take() {
                            let _ = tx.send(());
                        }
                        return;
                    }
                    let percent = content_len.and_then(|total| {
                        (total > 0).then(|| {
                            let pct = downloaded.saturating_mul(100) / total;
                            u8::try_from(pct.min(100)).unwrap_or(100)
                        })
                    });
                    let percent_changed = match (last_percent, percent) {
                        (Some(prev), Some(curr)) => curr >= prev.saturating_add(2) || curr == 100,
                        (None, Some(_)) => true,
                        _ => false,
                    };
                    if percent_changed
                        || last_emit.is_none_or(|t| t.elapsed() >= Duration::from_millis(250))
                    {
                        last_percent = percent;
                        last_emit = Some(Instant::now());
                        let state = progress_app.state::<AppState>();
                        state.update.set_download_progress(
                            &progress_latest,
                            percent,
                            downloaded,
                            content_len,
                        );
                        let _ = progress_app.emit_to(
                            "settings",
                            "update-state",
                            update_view(&state.update),
                        );
                        refresh_menu(&progress_app);
                    }
                },
                || {},
            ),
        );

        let bytes = tokio::select! {
            biased;
            _ = &mut cancel_rx => {
                // User cancelled download; `cancel_download` already reverted
                // status to `Available` and marked the lease completed.
                lease.mark_completed();
                return;
            }
            _ = &mut size_abort_rx => {
                fail_with(&app_handle, &lease, update::CheckReason::DownloadFailed);
                return;
            }
            res = download_fut => match res {
                Ok(Ok(bytes)) => {
                    if size_exceeded.load(Ordering::SeqCst)
                        || check_download_size_limit(bytes.len() as u64, None).is_err()
                    {
                        fail_with(&app_handle, &lease, update::CheckReason::DownloadFailed);
                        return;
                    }
                    bytes
                }
                Ok(Err(err)) => {
                    fail_with(&app_handle, &lease, classify_updater_error(&err));
                    return;
                }
                Err(_elapsed) => {
                    fail_with(&app_handle, &lease, update::CheckReason::DownloadFailed);
                    return;
                }
            }
        };

        // Signature verified! Wait asynchronously for any in-flight capture to
        // settle, then atomically transition `Downloading -> Installing` and
        // block new captures under `capture_install_lock`.
        loop {
            if lease.is_cancelled() {
                lease.mark_completed();
                return;
            }
            let entered_install = {
                let state = app_handle.state::<AppState>();
                let _gate = state
                    .capture_install_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !state.capture_busy() {
                    if !state.update.begin_install(&lease, latest.clone()) {
                        lease.mark_completed();
                        return;
                    }
                    true
                } else {
                    false
                }
            };
            if entered_install {
                break;
            }
            tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    lease.mark_completed();
                    return;
                }
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }

        {
            let state = app_handle.state::<AppState>();
            let _ = app_handle.emit_to("settings", "update-state", update_view(&state.update));
        }
        refresh_menu(&app_handle);

        // Execute blocking decompression, filesystem swap, and OS elevation
        // prompts on the blocking pool so Tokio async workers stay responsive.
        let install_res = tokio::task::spawn_blocking(move || upd.install(bytes)).await;

        match install_res {
            Ok(Ok(())) => {
                app_handle
                    .state::<AppState>()
                    .restarting_for_update
                    .store(true, Ordering::SeqCst);
                lease.mark_completed();
                // Trigger clean exit -> `RunEvent::Exit` calls
                // `release_instance_resources` right before Tauri spawns the
                // replacement process. Avoids parking a Tokio worker forever
                // inside `app_handle.restart()`.
                app_handle.request_restart();
            }
            Ok(Err(err)) => {
                #[cfg(windows)]
                restore_instance_resources_if_released(&app_handle);
                fail_with(&app_handle, &lease, classify_updater_error(&err));
            }
            Err(_join_err) => {
                #[cfg(windows)]
                restore_instance_resources_if_released(&app_handle);
                fail_with(&app_handle, &lease, update::CheckReason::InstallFailed);
            }
        }
    });

    Ok(InstallUpdateResult {
        outcome: "started",
        update: view_after_start,
    })
}
#[tauri::command]
fn progress_message(state: tauri::State<'_, AppState>) -> String {
    state
        .progress_text
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}
fn should_sync_autostart(prev_cfg: bool, new_cfg: bool, active: bool) -> bool {
    new_cfg != prev_cfg || (new_cfg && !active)
}

#[tauri::command]
fn open_screen_recording_settings(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let _ = &app;
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    #[cfg(target_os = "macos")]
    {
        open_screen_recording_pane();
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("Not applicable on this platform".into())
    }
}

#[tauri::command]
fn load_settings(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<SettingsView, String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    if let Ok(fresh) = engine::languages() {
        *state.languages.lock().map_err(|_| "Settings unavailable")? = fresh;
    }
    let languages = state
        .languages
        .lock()
        .map_err(|_| "Settings unavailable")?
        .clone();
    let config = {
        let mut cfg = state.config.lock().map_err(|_| "Settings unavailable")?;
        cfg.resolve_language(&languages);
        cfg.clone()
    };
    let mut cleared_warning = false;
    if !state.config_blocked.load(Ordering::SeqCst) && config.validate(&languages).is_ok() {
        let mut warn = state
            .config_error
            .lock()
            .map_err(|_| "Settings unavailable")?;
        if matches!(
            warn.as_deref(),
            Some("Language is not supported by this platform's OCR engine")
                | Some("Secondary language is not supported by this platform's OCR engine")
        ) {
            *warn = None;
            cleared_warning = true;
        }
    }
    if cleared_warning {
        refresh_menu(&app);
    }
    let diagnostics = diagnostics_view(&state);
    let linux_capture = if cfg!(target_os = "linux") {
        Some(capture::linux_capture_diagnostics())
    } else {
        None
    };
    let tessdata_dirs = if cfg!(target_os = "linux") {
        tessdata::resolved_tessdata_dirs()
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    } else {
        Vec::new()
    };
    Ok(SettingsView {
        hotkey_display: config::display_hotkey(&config.hotkey),
        config,
        languages,
        shipped_engine: config::EngineId::current_platform(),
        hotkey_active: state.hotkey_active.load(Ordering::SeqCst),
        warning: state
            .config_error
            .lock()
            .map_err(|_| "Settings unavailable")?
            .clone(),
        version: env!("CARGO_PKG_VERSION"),
        update: update_view(&state.update),
        diagnostics,
        is_wayland: is_wayland_session(),
        platform_os: std::env::consts::OS.to_owned(),
        linux_capture,
        tessdata_dirs,
        supports_repeat_region: supports_repeat_region(),
    })
}

async fn apply_and_save_config(
    app: &tauri::AppHandle,
    state: &AppState,
    mut config: Config,
) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let languages = state
        .languages
        .lock()
        .map_err(|_| "Settings unavailable")?
        .clone();
    config.hotkey = config::resolve_hotkey(&config.hotkey).to_owned();
    config.hotkey_alt_lines = config.hotkey_alt_lines.trim().to_owned();
    config.hotkey_append = config.hotkey_append.trim().to_owned();
    config.hotkey_clipboard_image = config.hotkey_clipboard_image.trim().to_owned();
    config.hotkey_repeat_region = config.hotkey_repeat_region.trim().to_owned();
    config.resolve_language(&languages);
    config.validate(&languages)?;
    let save_guard = state.settings_save.lock().await;
    if state.pipeline.busy() {
        return Err("Wait for the current capture to finish before saving".into());
    }
    let new_engine = engine::create(config.engine)
        .map_err(|_| "Engine is not shipped on this platform".to_owned())?;
    let prev_launch_at_login = state
        .config
        .lock()
        .map_err(|_| "Settings unavailable")?
        .launch_at_login;
    let prev_autostart_active = state.autostart_active.load(Ordering::SeqCst);
    let sync_autostart = should_sync_autostart(
        prev_launch_at_login,
        config.launch_at_login,
        prev_autostart_active,
    );
    {
        let autostart = app.autolaunch();
        let mut toggled_from: Option<bool> = None;
        if sync_autostart {
            let was_enabled = if !config.launch_at_login && !prev_autostart_active {
                autostart.is_enabled().unwrap_or(false)
            } else {
                autostart
                    .is_enabled()
                    .map_err(|_| "Cannot query launch-at-login")?
            };
            if was_enabled != config.launch_at_login {
                if config.launch_at_login {
                    autostart.enable()
                } else {
                    autostart.disable()
                }
                .map_err(|_| "Cannot change launch-at-login")?;
                toggled_from = Some(was_enabled);
            }
        }
        if let Err(e) = config.save(&state.root) {
            if let Some(was_enabled) = toggled_from {
                let _ = if was_enabled {
                    autostart.enable()
                } else {
                    autostart.disable()
                };
            }
            return Err(e);
        }
        if sync_autostart {
            state
                .autostart_active
                .store(config.launch_at_login, Ordering::SeqCst);
        }
        if !config.session_history {
            clear_session_history(state);
        }
        *state.config.lock().map_err(|_| "Settings unavailable")? = config.clone();
        *state
            .config_error
            .lock()
            .map_err(|_| "Settings unavailable")? = None;
        state.config_blocked.store(false, Ordering::SeqCst);
        // Replace the live OCR engine so fixing an invalid/unsupported engine
        // in Settings takes effect immediately without requiring a restart.
        state.pipeline.set_engine(new_engine);
    }
    // Update opt-in and release channel follow the saved config.
    state.update.set_enabled(config.update_checks);
    state.update.set_channel(config.update_channel);
    let _ = app.emit_to("settings", "update-state", update_view(&state.update));
    state.tick_wake.notify_one();
    // Main-thread APIs must never execute while holding the config mutex.
    sync_hotkey(app, &config);
    refresh_menu(app);
    drop(save_guard);
    Ok(())
}

#[tauri::command]
async fn save_settings(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    config: Config,
) -> Result<SettingsView, String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    apply_and_save_config(&app, &state, config).await?;
    load_settings(window, app, state)
}

#[tauri::command]
fn refresh_languages(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<SettingsView, String> {
    let view = load_settings(window, app.clone(), state)?;
    refresh_menu(&app);
    Ok(view)
}

#[tauri::command]
async fn reset_settings(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<SettingsView, String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    let defaults = Config::default();
    apply_and_save_config(&app, &state, defaults).await?;
    load_settings(window, app, state)
}

#[tauri::command]
async fn export_config(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<bool, String> {
    use tauri_plugin_dialog::DialogExt;
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    let exported = {
        let cfg = state.config.lock().map_err(|_| "Settings unavailable")?;
        cfg.export_toml()?
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Export ClipOCR settings")
        .set_file_name("clipocr-config.toml")
        .add_filter("TOML", &["toml"])
        .save_file(move |picked| {
            let _ = tx.send(picked);
        });
    let Some(file_path) = rx.await.ok().flatten() else {
        return Ok(false);
    };
    let path = file_path
        .into_path()
        .map_err(|_| "Unsupported export path".to_owned())?;
    tokio::task::spawn_blocking(move || std::fs::write(&path, exported.as_bytes()))
        .await
        .map_err(|_| "Export failed".to_owned())?
        .map_err(|_| "Could not write exported config file".to_owned())?;
    Ok(true)
}

#[tauri::command]
async fn import_config(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<Option<SettingsView>, String> {
    use tauri_plugin_dialog::DialogExt;
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Import ClipOCR settings")
        .add_filter("TOML", &["toml"])
        .pick_file(move |picked| {
            let _ = tx.send(picked);
        });
    let Some(file_path) = rx.await.ok().flatten() else {
        return Ok(None);
    };
    let path = file_path
        .into_path()
        .map_err(|_| "Unsupported import path".to_owned())?;
    let raw = tokio::task::spawn_blocking(move || -> Result<String, String> {
        use std::io::Read;
        let file = std::fs::File::open(&path).map_err(|_| "Cannot read selected config file")?;
        let mut bytes = Vec::new();
        file.take(config::MAX_CONFIG_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "Cannot read selected config file")?;
        if bytes.len() > config::MAX_CONFIG_BYTES {
            return Err("Config is too large".into());
        }
        String::from_utf8(bytes).map_err(|_| "Config file is not valid UTF-8".into())
    })
    .await
    .map_err(|_| "Import failed".to_owned())??;

    let languages = state
        .languages
        .lock()
        .map_err(|_| "Settings unavailable")?
        .clone();
    let imported = Config::import_toml(&raw, &languages)?;
    apply_and_save_config(&app, &state, imported).await?;
    let view = load_settings(window, app, state)?;
    Ok(Some(view))
}

#[tauri::command]
fn reveal_config_dir(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> Result<String, String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    let dir = storage::config_dir_path(&state.root)
        .map_err(|_| "Unsafe private storage directory".to_owned())?;
    #[cfg(target_os = "windows")]
    let mut cmd = std::process::Command::new("explorer.exe");
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("/usr/bin/open");
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(&dir);
    if spawn_detached_and_reap(cmd).is_none() {
        return Err("Could not open config directory".into());
    }
    Ok(dir.to_string_lossy().into_owned())
}

#[tauri::command]
async fn test_capture(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
) -> Result<Outcome, String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    Ok(run_capture(&app).await)
}

struct SupportDiagnosticsContext<'a> {
    version: &'a str,
    os: &'a str,
    arch: &'a str,
    config: &'a Config,
    diag: &'a DiagnosticsView,
    update_view: &'a UpdateView,
    is_wayland: bool,
    linux_capture: Option<&'a capture::LinuxCaptureDiagnostics>,
    tessdata_dirs: &'a [String],
}

fn format_support_diagnostics(ctx: &SupportDiagnosticsContext<'_>) -> String {
    let mut lines = vec![
        format!("ClipOCR Diagnostics (v{})", ctx.version),
        format!(
            "Platform: {}/{} (wayland={})",
            ctx.os, ctx.arch, ctx.is_wayland
        ),
        format!("Engine: {:?}", ctx.config.engine),
        format!(
            "Language: {} (secondary: {}, auto_detect={})",
            ctx.config.language,
            if ctx.config.secondary_languages.is_empty() {
                "none".to_owned()
            } else {
                ctx.config.secondary_languages.join(",")
            },
            ctx.config.auto_detect_language
        ),
        format!(
            "Modes: collapse={}, smart_reflow={}, code={}, table={}, append={}, review={}",
            ctx.config.collapse_line_breaks,
            ctx.config.smart_reflow,
            ctx.config.code_mode,
            ctx.config.table_mode,
            ctx.config.append_mode,
            ctx.config.review_before_copy
        ),
        format!(
            "Status: ipc_bound={}, autostart_active={}, permission_granted={}, shortcuts_paused={}",
            ctx.diag.ipc_bound,
            ctx.diag.autostart_active,
            ctx.diag.permission_granted,
            ctx.diag.shortcuts_paused
        ),
        format!(
            "Last capture: {}",
            ctx.diag.last_status.as_deref().unwrap_or("none")
        ),
        format!(
            "Updates: enabled={}, channel={}, state={}",
            ctx.update_view.enabled,
            ctx.update_view.channel.as_str(),
            ctx.update_view.state
        ),
    ];
    if let Some(ref err) = ctx.diag.hotkey_error {
        lines.push(format!("Shortcut error: {err}"));
    }
    if let Some(lc) = ctx.linux_capture {
        lines.push(format!(
            "Linux capture: session={}, backend={}, tools=[{}]",
            lc.session,
            lc.backend,
            lc.available_tools.join(", ")
        ));
    }
    if !ctx.tessdata_dirs.is_empty() {
        lines.push(format!("Tessdata dirs: {}", ctx.tessdata_dirs.join(", ")));
    }
    lines.join("\n")
}

#[tauri::command]
fn copy_diagnostics(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<String, String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    let cfg = state
        .config
        .lock()
        .map_err(|_| "Settings unavailable")?
        .clone();
    let diag = diagnostics_view(&state);
    let uview = update_view(&state.update);
    let linux_capture = if cfg!(target_os = "linux") {
        Some(capture::linux_capture_diagnostics())
    } else {
        None
    };
    let tessdata_dirs = if cfg!(target_os = "linux") {
        tessdata::resolved_tessdata_dirs()
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    } else {
        Vec::new()
    };
    let summary = format_support_diagnostics(&SupportDiagnosticsContext {
        version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        config: &cfg,
        diag: &diag,
        update_view: &uview,
        is_wayland: is_wayland_session(),
        linux_capture: linux_capture.as_ref(),
        tessdata_dirs: &tessdata_dirs,
    });
    DesktopClipboard(app)
        .write_text(&summary)
        .map_err(|_| "Could not copy diagnostics to clipboard".to_owned())?;
    Ok(summary)
}

#[tauri::command]
async fn complete_onboarding(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<SettingsView, String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    let mut cfg = state
        .config
        .lock()
        .map_err(|_| "Settings unavailable")?
        .clone();
    if !cfg.onboarding_completed {
        cfg.onboarding_completed = true;
        if !state.config_blocked.load(Ordering::SeqCst) {
            let _ = cfg.save(&state.root);
        }
        *state.config.lock().map_err(|_| "Settings unavailable")? = cfg;
    }
    load_settings(window, app, state)
}

#[tauri::command]
fn open_windows_language_settings(window: tauri::WebviewWindow) -> Result<(), String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("explorer.exe");
        cmd.arg("ms-settings:regionlanguage");
        if spawn_detached_and_reap(cmd).is_none() {
            return Err("Could not open Windows Language Settings".into());
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Not applicable on this platform".into())
    }
}

#[tauri::command]
fn skip_update_version(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    version: String,
) -> Result<UpdateView, String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    if !state.update.skip_version(version.trim()) {
        return Err("Invalid version to skip".into());
    }
    let view = update_view(&state.update);
    let _ = app.emit_to("settings", "update-state", view.clone());
    refresh_menu(&app);
    Ok(view)
}

#[tauri::command]
fn clear_skipped_update(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<UpdateView, String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    state.update.clear_skipped_version();
    let view = update_view(&state.update);
    let _ = app.emit_to("settings", "update-state", view.clone());
    refresh_menu(&app);
    Ok(view)
}

#[tauri::command]
fn get_review_payload(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> Result<Option<ReviewPayload>, String> {
    if window.label() != "review" {
        return Err("Review window required".into());
    }
    Ok(state
        .review_buffer
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone())
}

#[tauri::command]
fn finish_review(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    action: String,
    text: String,
) -> Result<Outcome, String> {
    if window.label() != "review" {
        return Err("Review window required".into());
    }
    let clip = DesktopClipboard(app.clone());
    let (out, final_text) = match action.as_str() {
        "cancel" => (Outcome::new(Status::Cancelled), None),
        "copy" => {
            if text.trim().is_empty() {
                (Outcome::new(Status::Empty), None)
            } else if clip.write_text(&text).is_err() {
                (Outcome::failed(Failure::Clipboard), None)
            } else {
                let chars = text.chars().count();
                (
                    Outcome {
                        chars,
                        ..Outcome::new(Status::Copied)
                    },
                    Some(text),
                )
            }
        }
        "copy_unwrapped" => {
            let unwrapped = core::format_recognized_text(&text, true, false);
            if unwrapped.is_empty() {
                (Outcome::new(Status::Empty), None)
            } else if clip.write_text(&unwrapped).is_err() {
                (Outcome::failed(Failure::Clipboard), None)
            } else {
                let chars = unwrapped.chars().count();
                (
                    Outcome {
                        chars,
                        ..Outcome::new(Status::Copied)
                    },
                    Some(unwrapped),
                )
            }
        }
        "append" => {
            if text.trim().is_empty() {
                (Outcome::new(Status::Empty), None)
            } else {
                let combined = match clip.read_text() {
                    Ok(existing) if !existing.is_empty() => format!("{existing}\n{text}"),
                    _ => text.clone(),
                };
                if clip.write_text(&combined).is_err() {
                    (Outcome::failed(Failure::Clipboard), None)
                } else {
                    let chars = text.chars().count();
                    (
                        Outcome {
                            chars,
                            ..Outcome::new(Status::Copied)
                        },
                        Some(text),
                    )
                }
            }
        }
        _ => return Err("Unknown review action".into()),
    };

    if out.status != Status::Failed {
        *state
            .review_buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
    if out.status == Status::Copied {
        if let Some(ref copied_text) = final_text {
            record_session_history(&state, copied_text);
        }
    }
    *state.last_status.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(diagnostic_status_label(&out));
    emit_diagnostics(&app);
    refresh_menu(&app);
    notify_capture(&app, &out, final_text.as_deref());
    Ok(out)
}
#[tauri::command]
async fn selftest_capture(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
) -> Result<Outcome, String> {
    if !cfg!(debug_assertions) || window.label() != "selftest" {
        return Err("Development selftest only".into());
    }
    // Keep the synthetic text window visible. A human selects ONLY that text.
    Ok(run_capture(&app).await)
}

/// Settings button "Check for updates": sets the manual request flag and
/// immediately kicks the resident tick so the async check begins right away.
/// Returns a typed outcome (`started`, `deferred`, `throttled`, or `busy`)
/// alongside the current `UpdateView` snapshot.
#[tauri::command]
fn request_update_check(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<UpdateCheckResult, String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    let req = state
        .update
        .request_manual_checked(Instant::now(), state.capture_busy());
    match req {
        update::ManualRequestOutcome::Queued => {
            let started = update_tick(&app);
            if !started {
                state.tick_wake.notify_one();
            }
            let outcome = if started {
                "started"
            } else if state.update.is_installing()
                || matches!(state.update.status(), update::UpdateStatus::Checking)
            {
                "busy"
            } else {
                "deferred"
            };
            Ok(UpdateCheckResult {
                outcome,
                retry_after_secs: None,
                update: update_view(&state.update),
            })
        }
        update::ManualRequestOutcome::Deferred => {
            state.tick_wake.notify_one();
            let view = update_view(&state.update);
            let _ = app.emit_to("settings", "update-state", view.clone());
            Ok(UpdateCheckResult {
                outcome: "deferred",
                retry_after_secs: None,
                update: view,
            })
        }
        update::ManualRequestOutcome::Throttled { retry_after_secs } => Ok(UpdateCheckResult {
            outcome: "throttled",
            retry_after_secs: Some(retry_after_secs),
            update: update_view(&state.update),
        }),
        update::ManualRequestOutcome::Busy => Ok(UpdateCheckResult {
            outcome: "busy",
            retry_after_secs: None,
            update: update_view(&state.update),
        }),
    }
}

/// Settings button "Review update…" / "Release notes": opens the validated
/// release page in the system browser. Fails cleanly when no link is available
/// or launching the browser fails.
#[tauri::command]
fn open_update_page(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    let Some(url) = state.update.notes_url() else {
        return Err("Update link unavailable".into());
    };
    open_release_page(&url).map_err(str::to_owned)
}

/// Settings button "Install update & restart…" / "Retry install…": prompts
/// native confirmation, then downloads, verifies the Ed25519 signature,
/// installs, and restarts.
#[tauri::command]
async fn install_update(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
) -> Result<InstallUpdateResult, String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    start_confirmed_update(app).await
}

/// Settings button "Cancel download": aborts an in-flight download and reverts
/// state to `Available` preserving release metadata. Rejected once `Installing`
/// begins.
#[tauri::command]
fn cancel_update(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<UpdateView, String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    if !state.update.cancel_download() {
        return Err("Download cannot be cancelled right now".into());
    }
    let view = update_view(&state.update);
    let _ = app.emit_to("settings", "update-state", view.clone());
    refresh_menu(&app);
    Ok(view)
}

pub fn run(root: PathBuf, selftest: bool) -> Result<(), Box<dyn std::error::Error>> {
    tauri::Builder::default()
        // Secondary GUI launches never accept arbitrary argv. CLI uses the private
        // request/reply server; it does NOT initialize Tauri in the second process.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _| {
            if ipc::wants_capture(&argv) {
                trigger(app);
            }
        }))
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_autostart::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state() == tauri_plugin_global_shortcut::ShortcutState::Pressed {
                        let state = app.state::<AppState>();
                        let action = state
                            .hotkey_map
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&shortcut.id())
                            .copied();
                        match action {
                            Some(HotkeyAction::Primary) => trigger(app),
                            Some(HotkeyAction::AltLines) => {
                                let collapse = state
                                    .config
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .collapse_line_breaks;
                                trigger_mode(
                                    app,
                                    TriggerKind::Capture,
                                    CaptureOverrides {
                                        collapse_line_breaks: Some(!collapse),
                                        smart_reflow: Some(false),
                                        ..CaptureOverrides::default()
                                    },
                                );
                            }
                            Some(HotkeyAction::Append) => {
                                trigger_mode(
                                    app,
                                    TriggerKind::Capture,
                                    CaptureOverrides {
                                        append: Some(true),
                                        ..CaptureOverrides::default()
                                    },
                                );
                            }
                            Some(HotkeyAction::ClipboardImage) => {
                                trigger_mode(
                                    app,
                                    TriggerKind::ClipboardImage,
                                    CaptureOverrides::default(),
                                );
                            }
                            Some(HotkeyAction::RepeatRegion) => {
                                trigger_mode(
                                    app,
                                    TriggerKind::RepeatLastRegion,
                                    CaptureOverrides::default(),
                                );
                            }
                            None => {}
                        }
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            load_settings,
            save_settings,
            refresh_languages,
            reset_settings,
            export_config,
            import_config,
            reveal_config_dir,
            test_capture,
            copy_diagnostics,
            complete_onboarding,
            open_windows_language_settings,
            selftest_capture,
            request_update_check,
            open_update_page,
            install_update,
            cancel_update,
            skip_update_version,
            clear_skipped_update,
            progress_message,
            open_screen_recording_settings,
            get_review_payload,
            finish_review
        ])
        .setup(move |app| {
            storage::assure_private_dir(&root)
                .map_err(|_| "Unsafe application data directory (requires owner-only 0700)")?;
            let lock = acquire_instance_lock(&root.join("instance.lock"), INSTANCE_LOCK_TIMEOUT)?;
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                let dir = storage::capture_dir(&root)
                    .map_err(|_| "Unsafe capture directory; move it aside and restart ClipOCR")?;
                storage::sweep(&dir).map_err(|_| "Cannot clean stale captures")?;
            }
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let languages = engine::languages().unwrap_or_default();
            let loaded = Config::load(&root);
            let config_blocked = loaded.is_err();
            let (mut config, warning) = match loaded {
                Ok(mut c) => {
                    c.resolve_language(&languages);
                    let warning = c.validate(&languages).err();
                    (c, warning)
                }
                Err(e) => (Config::default(), Some(e)),
            };
            if config_blocked {
                config.resolve_language(&languages);
            }
            let menu = Menu::new(app)?;
            let capture_item = MenuItem::with_id(app, "capture", "Capture", true, None::<&str>)?;
            let clipboard_item = MenuItem::with_id(
                app,
                "capture_clipboard",
                "OCR Clipboard Image",
                true,
                None::<&str>,
            )?;
            let file_item =
                MenuItem::with_id(app, "capture_file", "OCR Image File…", true, None::<&str>)?;
            let repeat_item = MenuItem::with_id(
                app,
                "capture_repeat",
                "Repeat Last Region",
                false,
                None::<&str>,
            )?;
            let lang_submenu = Submenu::with_id(app, "lang_submenu", "Language", true)?;
            let history_submenu =
                Submenu::with_id(app, "history_submenu", "Recent captures", true)?;
            let toggle_collapse_item = CheckMenuItem::with_id(
                app,
                "toggle_collapse",
                "Collapse line breaks",
                true,
                config.collapse_line_breaks,
                None::<&str>,
            )?;
            let toggle_code_item = CheckMenuItem::with_id(
                app,
                "toggle_code_mode",
                "Code / Literal mode",
                true,
                config.code_mode,
                None::<&str>,
            )?;
            let toggle_table_item = CheckMenuItem::with_id(
                app,
                "toggle_table_mode",
                "Table mode",
                true,
                config.table_mode,
                None::<&str>,
            )?;
            let toggle_append_item = CheckMenuItem::with_id(
                app,
                "toggle_append_mode",
                "Append to clipboard",
                true,
                config.append_mode,
                None::<&str>,
            )?;
            let toggle_pause_item = CheckMenuItem::with_id(
                app,
                "toggle_pause_shortcuts",
                "Pause global shortcuts",
                true,
                false,
                None::<&str>,
            )?;
            let hotkey_item =
                MenuItem::with_id(app, "hotkey", "Hotkey: INACTIVE", false, None::<&str>)?;
            let engine_item =
                MenuItem::with_id(app, "engine", "Engine: INACTIVE", false, None::<&str>)?;
            let permission_item = MenuItem::with_id(
                app,
                "permission",
                "Screen Recording",
                cfg!(target_os = "macos"),
                None::<&str>,
            )?;
            let update_item =
                MenuItem::with_id(app, "updates", "Updates: Off", false, None::<&str>)?;
            let update_action = MenuItem::with_id(
                app,
                "update_action",
                "Check for updates…",
                true,
                None::<&str>,
            )?;
            let update_notes =
                MenuItem::with_id(app, "update_notes", "Release notes…", false, None::<&str>)?;
            menu.append_items(&[
                &capture_item,
                &clipboard_item,
                &file_item,
                &repeat_item,
                &PredefinedMenuItem::separator(app)?,
                &lang_submenu,
                &toggle_collapse_item,
                &toggle_code_item,
                &toggle_table_item,
                &toggle_append_item,
                &toggle_pause_item,
                &PredefinedMenuItem::separator(app)?,
                &hotkey_item,
                &engine_item,
                &permission_item,
                &update_item,
                &update_action,
                &update_notes,
                &MenuItem::with_id(app, "settings", "Open Settings…", true, None::<&str>)?,
                &MenuItem::with_id(
                    app,
                    "about",
                    format!("About ClipOCR {}", env!("CARGO_PKG_VERSION")),
                    true,
                    None::<&str>,
                )?,
                &PredefinedMenuItem::separator(app)?,
                &MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?,
            ])?;
            let platform_capture = Arc::new(capture::PlatformCapture::new(root.clone()));
            let pipeline = Pipeline::new(
                platform_capture.clone(),
                engine::create(config.engine).unwrap_or_else(|_| Arc::new(UnsupportedEngine)),
                Arc::new(DesktopClipboard(app.handle().clone())),
            );
            let update_manager = Arc::new(
                update::UpdateManager::new(Arc::new(update::UreqTransport), config.update_checks)
                    .with_channel(config.update_channel)
                    .with_state_path(root.join("update-cadence.toml")),
            );
            app.manage(AppState {
                pipeline,
                platform_capture,
                config: Mutex::new(config.clone()),
                config_error: Mutex::new(warning),
                config_blocked: AtomicBool::new(config_blocked),
                settings_save: tokio::sync::Mutex::new(()),
                languages: Mutex::new(languages),
                root: root.clone(),
                hotkey_active: AtomicBool::new(false),
                shortcuts_paused: AtomicBool::new(false),
                hotkey_error: Mutex::new(None),
                hotkey_map: Mutex::new(HashMap::new()),
                ipc_bound: AtomicBool::new(false),
                autostart_active: AtomicBool::new(false),
                last_status: Mutex::new(None),
                progress_text: Mutex::new("Recognizing text…".to_owned()),
                progress_gen: AtomicU64::new(0),
                pill_lock: Mutex::new(()),
                tray_snapshot: Mutex::new(TraySnapshot::default()),
                session_history: Mutex::new(VecDeque::new()),
                review_buffer: Mutex::new(None),
                tick_wake: Arc::new(tokio::sync::Notify::new()),
                explicit_quit: AtomicBool::new(false),
                restarting_for_update: AtomicBool::new(false),
                capture_install_lock: Mutex::new(()),
                capture_entering: Arc::new(AtomicUsize::new(0)),
                tray_menu: menu.clone(),
                repeat_item,
                toggle_collapse_item,
                toggle_code_item,
                toggle_table_item,
                toggle_append_item,
                toggle_pause_item,
                lang_submenu,
                history_submenu,
                hotkey_item,
                engine_item,
                permission_item,
                update_item,
                update_action,
                update_notes,
                update: update_manager,
                instance_lock: Mutex::new(Some(lock)),
                #[cfg(any(unix, windows))]
                ipc_server: Mutex::new(None),
            });
            let init_pixels = build_tray_icon_pixels(config.monochrome_tray_icon, false, false);
            TrayIconBuilder::with_id("clipocr")
                .icon(tauri::image::Image::new_owned(init_pixels, 22, 22))
                .icon_as_template(config.monochrome_tray_icon && cfg!(target_os = "macos"))
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| {
                    let id = event.id.as_ref();
                    if let Some(lang) = id.strip_prefix("lang:") {
                        let state = app.state::<AppState>();
                        if state.config_blocked.load(Ordering::SeqCst) {
                            show_error_pill(app, "Fix config.toml in Settings first");
                        } else {
                            let langs = state
                                .languages
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            let mut next_cfg = state
                                .config
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            next_cfg.language = lang.to_owned();
                            next_cfg.resolve_language(&langs);
                            if next_cfg.validate(&langs).is_ok()
                                && next_cfg.save(&state.root).is_ok()
                            {
                                *state.config.lock().unwrap_or_else(|e| e.into_inner()) = next_cfg;
                            } else {
                                show_error_pill(app, "Could not switch language");
                            }
                        }
                        refresh_menu(app);
                        return;
                    }
                    if let Some(idx_str) = id.strip_prefix("history:") {
                        if let Ok(idx) = idx_str.parse::<usize>() {
                            let state = app.state::<AppState>();
                            let entry = state
                                .session_history
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(idx)
                                .cloned();
                            if let Some(entry) = entry {
                                if DesktopClipboard(app.clone())
                                    .write_text(&entry.text)
                                    .is_ok()
                                {
                                    let out = Outcome {
                                        chars: entry.chars,
                                        ..Outcome::new(Status::Copied)
                                    };
                                    notify_capture(app, &out, Some(&entry.text));
                                } else {
                                    show_error_pill(app, "Clipboard write failed");
                                }
                            }
                        }
                        refresh_menu(app);
                        return;
                    }
                    match id {
                        "capture" => trigger(app),
                        "capture_clipboard" => {
                            trigger_mode(
                                app,
                                TriggerKind::ClipboardImage,
                                CaptureOverrides::default(),
                            );
                        }
                        "capture_file" => trigger_image_file_picker(app),
                        "capture_repeat" => {
                            trigger_mode(
                                app,
                                TriggerKind::RepeatLastRegion,
                                CaptureOverrides::default(),
                            );
                        }
                        "history_clear" => {
                            let state = app.state::<AppState>();
                            clear_session_history(&state);
                            show_status_pill(app, "Recent captures cleared");
                        }
                        "toggle_collapse" | "toggle_code_mode" | "toggle_table_mode"
                        | "toggle_append_mode" => {
                            let state = app.state::<AppState>();
                            if state.config_blocked.load(Ordering::SeqCst) {
                                show_error_pill(app, "Fix config.toml in Settings first");
                            } else {
                                let mut next_cfg = state
                                    .config
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clone();
                                match id {
                                    "toggle_collapse" => {
                                        next_cfg.collapse_line_breaks =
                                            !next_cfg.collapse_line_breaks;
                                    }
                                    "toggle_code_mode" => {
                                        next_cfg.code_mode = !next_cfg.code_mode;
                                    }
                                    "toggle_table_mode" => {
                                        next_cfg.table_mode = !next_cfg.table_mode;
                                    }
                                    "toggle_append_mode" => {
                                        next_cfg.append_mode = !next_cfg.append_mode;
                                    }
                                    _ => {}
                                }
                                if next_cfg.save(&state.root).is_ok() {
                                    *state.config.lock().unwrap_or_else(|e| e.into_inner()) =
                                        next_cfg;
                                } else {
                                    show_error_pill(app, "Could not save setting");
                                }
                            }
                        }
                        "toggle_pause_shortcuts" => {
                            let state = app.state::<AppState>();
                            let was_paused =
                                state.shortcuts_paused.fetch_xor(true, Ordering::SeqCst);
                            let now_paused = !was_paused;
                            let cfg = state
                                .config
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            sync_hotkey(app, &cfg);
                            show_status_pill(
                                app,
                                if now_paused {
                                    "Global shortcuts paused"
                                } else {
                                    "Global shortcuts resumed"
                                },
                            );
                        }
                        "settings" => open_settings(app),
                        "permission" => {
                            #[cfg(target_os = "macos")]
                            open_screen_recording_pane();
                        }
                        "update_action" => {
                            let state = app.state::<AppState>();
                            let snap = state.update.snapshot();
                            match snap.status {
                                update::UpdateStatus::Available { .. } => {
                                    if snap.can_install {
                                        let handle = app.clone();
                                        tauri::async_runtime::spawn(async move {
                                            if let Err(msg) =
                                                start_confirmed_update(handle.clone()).await
                                            {
                                                show_error_pill(&handle, &msg);
                                            }
                                        });
                                    } else if let Some(avail) = snap.available {
                                        if let Err(msg) = open_release_page(&avail.notes_url) {
                                            show_error_pill(app, msg);
                                        }
                                    }
                                }
                                update::UpdateStatus::Failed { reason }
                                    if reason.phase() == update::FailurePhase::Install
                                        && snap.available.is_some() =>
                                {
                                    if snap.can_install {
                                        let handle = app.clone();
                                        tauri::async_runtime::spawn(async move {
                                            if let Err(msg) =
                                                start_confirmed_update(handle.clone()).await
                                            {
                                                show_error_pill(&handle, &msg);
                                            }
                                        });
                                    } else if let Some(avail) = snap.available {
                                        if let Err(msg) = open_release_page(&avail.notes_url) {
                                            show_error_pill(app, msg);
                                        }
                                    }
                                }
                                update::UpdateStatus::Downloading { .. } => {
                                    show_status_pill(
                                        app,
                                        "Downloading update — open Settings to cancel",
                                    );
                                }
                                update::UpdateStatus::Installing { .. } => {
                                    show_status_pill(app, "Update installing");
                                }
                                _ => {
                                    // Flag only — the network request is made
                                    // by the resident tick when idle, never
                                    // from the menu callback itself.
                                    state.update.request_manual();
                                    let _ = update_tick(app);
                                }
                            }
                        }
                        "update_notes" => {
                            let state = app.state::<AppState>();
                            match state.update.notes_url() {
                                Some(url) => {
                                    if let Err(msg) = open_release_page(&url) {
                                        show_error_pill(app, msg);
                                    }
                                }
                                None => {
                                    show_status_pill(app, "No release notes available");
                                }
                            }
                        }
                        "about" => {
                            open_settings(app);
                        }
                        "quit" => {
                            let state = app.state::<AppState>();
                            if state.capture_busy() {
                                // Let the picker/OCR finish/cancel and reap its child before
                                // orderly exit. Force-kill remains outside RAII guarantees.
                                notify(app, &Outcome::new(Status::InProgress));
                            } else if state.update.is_applying_install() {
                                show_status_pill(app, "Update installing");
                            } else {
                                if state.update.is_downloading() {
                                    state.update.cancel_download();
                                }
                                clear_session_history(&state);
                                *state
                                    .review_buffer
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) = None;
                                state.explicit_quit.store(true, Ordering::SeqCst);
                                app.exit(0);
                            }
                        }
                        _ => {}
                    }
                    refresh_menu(app);
                })
                .build(app)?;
            sync_hotkey(app.handle(), &config);
            // Reconcile stored login preference at boot; report failures in Settings.
            use tauri_plugin_autostart::ManagerExt;
            let login = app.autolaunch();
            let login_result = if config.launch_at_login {
                login.enable()
            } else {
                login.disable()
            };
            let autostart_ok = login_result.is_ok();
            app.state::<AppState>().autostart_active.store(
                if autostart_ok {
                    config.launch_at_login
                } else {
                    login.is_enabled().unwrap_or(false)
                },
                Ordering::SeqCst,
            );
            if !autostart_ok {
                app.state::<AppState>()
                    .config_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert_with(|| {
                        "Launch-at-login could not be applied; save Settings to retry".into()
                    });
            }
            refresh_menu(app.handle());
            #[cfg(unix)]
            {
                let listener = ipc::bind(&root).map_err(|_| "Cannot bind private CLI socket")?;
                let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
                *app.state::<AppState>()
                    .ipc_server
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) =
                    Some(ipc::UnixServerHandle::new(shutdown_tx, &root));
                app.state::<AppState>()
                    .ipc_bound
                    .store(true, Ordering::SeqCst);
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let exit_handle = app_handle.clone();
                    ipc::serve_with_shutdown(
                        listener,
                        Arc::new(AppRequest(app_handle)),
                        shutdown_rx,
                    )
                    .await;
                    exit_handle
                        .state::<AppState>()
                        .ipc_bound
                        .store(false, Ordering::SeqCst);
                    emit_diagnostics(&exit_handle);
                });
            }
            #[cfg(windows)]
            {
                let app_handle = app.handle().clone();
                let exit_handle = app.handle().clone();
                let server = ipc::spawn_server_with_exit_hook(
                    root.clone(),
                    Arc::new(AppRequest(app_handle)),
                    move || {
                        exit_handle
                            .state::<AppState>()
                            .ipc_bound
                            .store(false, Ordering::SeqCst);
                        emit_diagnostics(&exit_handle);
                    },
                )
                .map_err(|_| "Cannot bind private CLI pipe")?;
                *app.state::<AppState>()
                    .ipc_server
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(server);
                app.state::<AppState>()
                    .ipc_bound
                    .store(true, Ordering::SeqCst);
            }
            let handle = app.handle().clone();
            let wake = app.state::<AppState>().tick_wake.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    let _ = tokio::time::timeout(IDLE_TICK_INTERVAL, wake.notified()).await;
                    update_tick(&handle);
                    refresh_menu(&handle);
                }
            });
            if selftest && cfg!(debug_assertions) {
                #[cfg(target_os = "macos")]
                app.set_activation_policy(tauri::ActivationPolicy::Regular);
                tauri::WebviewWindowBuilder::new(
                    app,
                    "selftest",
                    tauri::WebviewUrl::App("index.html#selftest".into()),
                )
                .title("ClipOCR — synthetic interactive selftest")
                .inner_size(700.0, 420.0)
                .build()?;
            }
            Ok(())
        })
        .build(tauri::generate_context!())?
        .run(|app, event| match event {
            tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::Destroyed,
                ..
            } => {
                if label == "review" {
                    let state = app.state::<AppState>();
                    *state
                        .review_buffer
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = None;
                }
                #[cfg(target_os = "macos")]
                if (label == "settings" || label == "selftest" || label == "review")
                    && app.get_webview_window("settings").is_none()
                    && app.get_webview_window("selftest").is_none()
                    && app.get_webview_window("review").is_none()
                {
                    let _ = app.set_activation_policy(tauri::ActivationPolicy::Accessory);
                }
            }
            tauri::RunEvent::ExitRequested { code, api, .. } => {
                let state = app.state::<AppState>();
                let active = state.capture_busy();
                let applying_install = state.update.is_applying_install();
                let explicit_quit = state.explicit_quit.load(Ordering::SeqCst);
                let restarting = state.restarting_for_update.load(Ordering::SeqCst);
                if prevent_resident_exit(code, active, applying_install, explicit_quit, restarting)
                {
                    api.prevent_exit();
                    if code.is_some() || explicit_quit {
                        if active {
                            notify(app, &Outcome::new(Status::InProgress));
                        } else if applying_install {
                            show_status_pill(app, "Update installing");
                        }
                        state.explicit_quit.store(false, Ordering::SeqCst);
                    }
                } else if state.update.is_downloading() {
                    state.update.cancel_download();
                }
            }
            tauri::RunEvent::Exit => {
                let state = app.state::<AppState>();
                clear_session_history(&state);
                *state
                    .review_buffer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                release_instance_resources(app);
            }
            _ => {}
        });
    Ok(())
}

fn prevent_resident_exit(
    code: Option<i32>,
    capture_active: bool,
    update_installing: bool,
    explicit_quit: bool,
    restarting_for_update: bool,
) -> bool {
    // Never terminate mid-capture (even if a restart flag is set) so the picker
    // child is reaped and temporary capture files are cleaned up.
    if capture_active {
        return true;
    }
    // Self-update restart exits cleanly once no capture is active, ONLY on an
    // explicit exit code (e.g. `RESTART_EXIT_CODE` from `request_restart()`),
    // never on a last-window-close (`code: None`) event.
    if restarting_for_update && code.is_some() {
        return false;
    }
    // Do not abort an in-progress update download/install on user quit.
    if update_installing {
        return true;
    }
    // Resident tray app: never exit merely because the last on-demand window
    // closed with `code: None`; exit only on explicit quit or `code.is_some()`.
    code.is_none() && !explicit_quit
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn last_window_closing_never_exits_the_resident_while_idle_quit_and_update_restart_exit() {
        // Window close (`code: None`, `explicit_quit: false`) always stays resident.
        assert!(prevent_resident_exit(None, false, false, false, false));
        assert!(prevent_resident_exit(None, true, false, false, false));
        assert!(prevent_resident_exit(None, false, true, false, false));

        // Explicit quit / `code: Some(0)` exits when idle, but blocks while capturing or installing.
        assert!(!prevent_resident_exit(None, false, false, true, false));
        assert!(!prevent_resident_exit(Some(0), false, false, false, false));
        assert!(!prevent_resident_exit(Some(0), false, false, true, false));
        assert!(prevent_resident_exit(Some(0), true, false, true, false));
        assert!(prevent_resident_exit(Some(0), false, true, true, false));
        assert!(prevent_resident_exit(None, false, true, true, false));

        // Self-update restart exits cleanly when idle with an explicit exit code
        // (even while update_installing=true), but NEVER on a last-window-close
        // (`code: None`) event and NEVER while capture_active is true.
        assert!(prevent_resident_exit(None, false, true, false, true));
        assert!(prevent_resident_exit(None, false, false, false, true));
        assert!(!prevent_resident_exit(Some(0), false, true, false, true));
        assert!(!prevent_resident_exit(
            Some(tauri::RESTART_EXIT_CODE),
            false,
            true,
            false,
            true
        ));
        assert!(prevent_resident_exit(None, true, true, false, true));
        assert!(prevent_resident_exit(Some(0), true, true, false, true));
        assert!(prevent_resident_exit(
            Some(tauri::RESTART_EXIT_CODE),
            true,
            true,
            false,
            true
        ));
    }

    #[test]
    fn acquire_instance_lock_retries_until_parent_releases_and_times_out_when_held() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("instance.lock");

        // Holding the lock past timeout fails with the single-instance message.
        let held = acquire_instance_lock(&lock_path, Duration::from_millis(100)).unwrap();
        let err = acquire_instance_lock(&lock_path, Duration::from_millis(80)).unwrap_err();
        assert_eq!(err, "Another ClipOCR instance owns this profile");

        // Releasing the lock mid-retry window lets the replacement acquire it.
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(held);
        });
        let acquired = acquire_instance_lock(&lock_path, Duration::from_secs(2))
            .expect("replacement process must acquire lock once parent drops it");
        releaser.join().unwrap();
        drop(acquired);
    }

    #[test]
    fn should_sync_autostart_only_probes_when_changed_or_retrying_failed_enable() {
        // Unchanged false -> skip (never block saving other settings on broken autostart).
        assert!(!should_sync_autostart(false, false, false));
        assert!(!should_sync_autostart(false, false, true));
        // Unchanged true when already active -> skip.
        assert!(!should_sync_autostart(true, true, true));
        // Unchanged true when boot enable failed -> retry on Save.
        assert!(should_sync_autostart(true, true, false));
        // Any actual toggle -> sync.
        assert!(should_sync_autostart(false, true, false));
        assert!(should_sync_autostart(false, true, true));
        assert!(should_sync_autostart(true, false, true));
        assert!(should_sync_autostart(true, false, false));
    }

    #[test]
    fn linux_capture_label_reflects_active_display_session() {
        assert_eq!(
            linux_capture_label(Some("wayland-0"), Some(":0")),
            "Capture: Wayland (grim/slurp or portal)"
        );
        assert_eq!(
            linux_capture_label(Some("  "), Some(":0")),
            "Capture: X11 (maim)"
        );
        assert_eq!(linux_capture_label(None, Some(":0")), "Capture: X11 (maim)");
        assert_eq!(
            linux_capture_label(None, None),
            "⚠ Capture: no display session detected"
        );
    }
    #[test]
    fn updater_errors_classify_into_typed_verification_download_and_install_reasons() {
        use tauri_plugin_updater::Error as E;
        use update::CheckReason as R;
        assert_eq!(
            classify_updater_error(&E::MissingSignedVersion),
            R::VerificationFailed
        );
        assert_eq!(
            classify_updater_error(&E::InsecureTransportProtocol),
            R::VerificationFailed
        );
        assert_eq!(
            classify_updater_error(&E::SignedVersionMismatch {
                signed: "0.4.0".into(),
                announced: "0.5.0".into(),
            }),
            R::VerificationFailed
        );
        assert_eq!(
            classify_updater_error(&E::SignatureUtf8("bad".into())),
            R::VerificationFailed
        );
        assert_eq!(
            classify_updater_error(&E::Network("timeout".into())),
            R::DownloadFailed
        );
        assert_eq!(
            classify_updater_error(&E::ReleaseNotFound),
            R::DownloadFailed
        );
        assert_eq!(
            classify_updater_error(&E::TargetNotFound("darwin-aarch64".into())),
            R::DownloadFailed
        );
        assert_eq!(
            classify_updater_error(&E::Serialization(
                serde_json::from_str::<serde_json::Value>("{").unwrap_err()
            )),
            R::DownloadFailed
        );
        assert_eq!(
            classify_updater_error(&E::AuthenticationFailed),
            R::ElevationCancelled
        );
        assert_eq!(
            classify_updater_error(&E::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "uac declined"
            ))),
            R::ElevationCancelled
        );
        assert_eq!(
            classify_updater_error(&E::PreviousAppNotRestored(PathBuf::from(
                "/tmp/ClipOCR (previous version).app"
            ))),
            R::BackupNotRestored
        );
        assert_eq!(
            classify_updater_error(&E::InvalidUpdaterFormat),
            R::InstallFailed
        );
        assert_eq!(
            classify_updater_error(&E::TempDirNotFound),
            R::InstallFailed
        );
    }

    #[test]
    fn download_redirect_policy_and_size_cap_enforce_bounds() {
        assert!(validate_download_redirect_url(
            "https://objects.githubusercontent.com/signed/asset.tar.gz",
            0
        )
        .is_ok());
        assert!(validate_download_redirect_url(
            "https://github.com/cortexuvula/clip-ocr/releases/download/v0.7.0/ClipOCR.app.tar.gz",
            update::MAX_DOWNLOAD_REDIRECT_HOPS - 1
        )
        .is_ok());
        assert!(validate_download_redirect_url(
            "https://objects.githubusercontent.com/signed/asset.tar.gz",
            update::MAX_DOWNLOAD_REDIRECT_HOPS
        )
        .is_err());
        for bad in [
            "http://objects.githubusercontent.com/signed/asset.tar.gz",
            "https://evil.test/asset.tar.gz",
            "https://github.com/other/repo/releases/download/v0.7.0/a",
            "https://objects.githubusercontent.com/?x=1",
        ] {
            assert!(
                validate_download_redirect_url(bad, 0).is_err(),
                "{bad} must be blocked"
            );
        }

        assert!(check_download_size_limit(0, Some(update::MAX_DOWNLOAD_BYTES)).is_ok());
        assert!(check_download_size_limit(update::MAX_DOWNLOAD_BYTES, None).is_ok());
        assert!(check_download_size_limit(0, Some(update::MAX_DOWNLOAD_BYTES + 1)).is_err());
        assert!(check_download_size_limit(update::MAX_DOWNLOAD_BYTES + 1, None).is_err());
    }

    #[test]
    fn configure_updater_http_client_builds_without_panicking_when_default_provider_unset() {
        let client = configure_updater_http_client(reqwest::ClientBuilder::new())
            .build()
            .expect("hardened updater reqwest client must build with ring rustls provider");
        drop(client);
    }

    #[test]
    fn update_view_serialization_and_monotonic_seq_contract() {
        struct StaticManifestTransport(Vec<u8>);
        impl update::UpdateTransport for StaticManifestTransport {
            fn get(
                &self,
                _url: &str,
                _timeout: Duration,
                _max_body: usize,
            ) -> Result<update::HttpResponse, update::TransportError> {
                Ok(update::HttpResponse {
                    status: 200,
                    location: None,
                    retry_after: None,
                    body: self.0.clone(),
                })
            }
        }

        let manifest = br#"{
            "version": "0.7.0",
            "notes": "Faster OCR and safer updates.",
            "notes_url": "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.7.0",
            "pub_date": "2026-12-24T12:00:00Z"
        }"#;
        let mgr = update::UpdateManager::with_version(
            Arc::new(StaticManifestTransport(manifest.to_vec())),
            false,
            "0.6.0",
        );

        let v0 = update_view(&mgr);
        assert_eq!(v0.state, "off");
        assert!(!v0.enabled);
        assert!(!v0.can_cancel);
        assert!(!v0.pending_check);

        // Verify all 16 JSON schema fields are serialized with exact names.
        let json0 = serde_json::to_value(&v0).unwrap();
        for key in [
            "seq",
            "enabled",
            "channel",
            "state",
            "latest",
            "notes_url",
            "notes",
            "pub_date",
            "last_checked",
            "reason",
            "phase",
            "progress_percent",
            "downloaded_bytes",
            "total_bytes",
            "can_install",
            "can_cancel",
            "pending_check",
            "skipped_version",
            "is_skipped",
        ] {
            assert!(json0.get(key).is_some(), "missing UpdateView field {key}");
        }

        mgr.set_enabled(true);
        let v1 = update_view(&mgr);
        assert!(v1.seq > v0.seq);
        assert_eq!(v1.state, "not_checked");
        assert!(v1.enabled);

        mgr.request_manual();
        let lease = mgr.tick(Instant::now(), false).unwrap();
        let v2 = update_view(&mgr);
        assert!(v2.seq > v1.seq);
        assert_eq!(v2.state, "checking");

        mgr.run_check(
            &lease,
            std::time::UNIX_EPOCH + Duration::from_secs(1_786_665_600),
        );
        drop(lease);
        let v3 = update_view(&mgr);
        assert!(v3.seq > v2.seq);
        assert_eq!(v3.state, "available");
        assert_eq!(v3.latest.as_deref(), Some("0.7.0"));
        assert_eq!(v3.notes.as_deref(), Some("Faster OCR and safer updates."));
        assert_eq!(v3.pub_date.as_deref(), Some("2026-12-24T12:00:00Z"));
        assert_eq!(v3.last_checked.as_deref(), Some("2026-08-14T00:00:00Z"));
        assert_eq!(v3.phase, None);

        let (install_lease, _rx) = mgr.begin_download("0.7.0".into()).unwrap();
        mgr.set_download_progress("0.7.0", Some(50), 500, Some(1000));
        let v4 = update_view(&mgr);
        assert!(v4.seq > v3.seq);
        assert_eq!(v4.state, "downloading");
        assert_eq!(v4.progress_percent, Some(50));
        assert_eq!(v4.downloaded_bytes, Some(500));
        assert_eq!(v4.total_bytes, Some(1000));
        assert!(v4.can_cancel);

        mgr.fail_install(&install_lease, update::CheckReason::DownloadFailed);
        drop(install_lease);
        let v5 = update_view(&mgr);
        assert!(v5.seq > v4.seq);
        assert_eq!(v5.state, "failed");
        assert_eq!(v5.phase, Some("install"));
        assert_eq!(v5.reason, Some("Update download failed"));
        // Metadata preserved across install failure for Retry / Release notes.
        assert_eq!(v5.latest.as_deref(), Some("0.7.0"));
        assert_eq!(
            v5.notes_url.as_deref(),
            Some("https://github.com/cortexuvula/clip-ocr/releases/tag/v0.7.0")
        );
        assert_eq!(v5.notes.as_deref(), Some("Faster OCR and safer updates."));
        assert!(!v5.can_cancel);
    }

    #[test]
    fn confirmation_dialog_body_includes_version_diff_date_and_bounded_notes() {
        let long_notes = "x".repeat(300);
        let msg = build_confirmation_dialog_body(
            "0.6.0",
            "0.7.0",
            Some("2026-12-24T18:00:00Z"),
            Some(&long_notes),
        );
        assert!(msg.contains("v0.6.0 → v0.7.0"));
        assert!(msg.contains("Released: 2026-12-24"));
        assert!(msg.contains('…'));
        assert!(msg.contains("Ed25519"));
    }
    #[test]
    fn status_pill_and_diagnostic_labels_are_fixed_and_privacy_safe() {
        let copied = Outcome {
            chars: 42,
            ..Outcome::new(Status::Copied)
        };
        assert_eq!(status_pill_message(&copied), "Copied 42 characters");
        assert_eq!(diagnostic_status_label(&copied), "copied (42 chars)");
        for status in [
            Status::Cancelled,
            Status::Empty,
            Status::PermissionDenied,
            Status::LowConfidence,
            Status::InProgress,
        ] {
            let out = Outcome::new(status);
            assert!(!status_pill_message(&out).is_empty());
            assert!(!diagnostic_status_label(&out).is_empty());
        }
        for (reason, expected) in [
            (Failure::Timeout, "OCR timed out"),
            (Failure::InvalidPng, "Invalid capture image"),
            (Failure::Capture, "Screen capture failed"),
            (Failure::Clipboard, "Clipboard write failed"),
            (Failure::Engine, "OCR engine error"),
            (Failure::Unsupported, "Unsupported OCR configuration"),
            (Failure::UnsafeStorage, "Unsafe storage permissions"),
            (Failure::Unavailable, "OCR service unavailable"),
        ] {
            let failed = Outcome::failed(reason);
            assert_eq!(status_pill_message(&failed), expected);
        }
        assert_eq!(
            diagnostic_status_label(&Outcome::failed(Failure::Timeout)),
            "failed (timeout)"
        );
        // Opt-in pill preview sanitizes control chars/newlines and truncates to <= 60 chars.
        let long_raw = format!("line1\n\tline2 {}", "x".repeat(80));
        let with_preview = status_pill_message_with_preview(&copied, Some(&long_raw));
        assert!(with_preview.starts_with("Copied (42): line1 line2 "));
        assert!(with_preview.ends_with('…'));
        assert!(!with_preview.contains('\n'));
    }

    #[test]
    fn tray_icon_and_support_diagnostics_are_well_formed() {
        let green = build_tray_icon_pixels(false, false, false);
        let mono_warn = build_tray_icon_pixels(true, true, true);
        assert_eq!(green.len(), 22 * 22 * 4);
        assert_eq!(mono_warn.len(), 22 * 22 * 4);
        assert_ne!(green, mono_warn);

        let mgr =
            update::UpdateManager::with_version(Arc::new(update::UreqTransport), false, "0.9.0");
        let uview = update_view(&mgr);
        assert_eq!(uview.channel, update::UpdateChannel::Stable);
        assert!(!uview.is_skipped);
        assert_eq!(uview.skipped_version, None);

        let diag = DiagnosticsView {
            ipc_bound: true,
            autostart_active: false,
            permission_granted: true,
            last_status: Some("copied (12 chars)".into()),
            hotkey_error: None,
            shortcuts_paused: false,
        };
        let summary = format_support_diagnostics(&SupportDiagnosticsContext {
            version: "0.9.0",
            os: "macos",
            arch: "aarch64",
            config: &Config::default(),
            diag: &diag,
            update_view: &uview,
            is_wayland: false,
            linux_capture: None,
            tessdata_dirs: &[],
        });
        assert!(summary.contains("ClipOCR Diagnostics (v0.9.0)"));
        assert!(summary.contains("ipc_bound=true"));
    }
    #[cfg(unix)]
    #[test]
    fn spawn_detached_and_reap_reaps_exited_child() {
        let cmd = std::process::Command::new("/usr/bin/true");
        let handle = spawn_detached_and_reap(cmd).expect("reaper thread spawned");
        handle.join().expect("reaper thread completed cleanly");
    }
}
