//! Tauri shell: no main window; settings and progress exist only on demand.
use crate::{
    capture,
    config::{self, Config},
    core::{self, Clipboard, Failure, Feedback, Outcome, Pipeline, Progress, Status},
    engine, ipc, storage, update,
};
use std::{
    fs::File,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    Emitter, Manager,
};
use tauri_plugin_global_shortcut::GlobalShortcutExt;

const STATUS_PILL_DURATION: Duration = Duration::from_millis(1800);
const PROGRESS_DROP_GRACE: Duration = Duration::from_millis(100);
const IDLE_TICK_INTERVAL: Duration = Duration::from_secs(30);
const WINDOW_CLOSE_EXIT_WINDOW: Duration = Duration::from_millis(250);

#[derive(Default, PartialEq, Eq, Clone)]
struct TraySnapshot {
    hotkey_text: String,
    engine_text: String,
    update_text: String,
    update_action_text: String,
    permission_text: String,
    tooltip: String,
}

pub struct AppState {
    pub pipeline: Pipeline,
    config: Mutex<Config>,
    config_error: Mutex<Option<String>>,
    config_blocked: AtomicBool,
    settings_save: tokio::sync::Mutex<()>,
    languages: Mutex<Vec<String>>,
    root: PathBuf,
    hotkey_active: AtomicBool,
    hotkey_error: Mutex<Option<String>>,
    ipc_bound: AtomicBool,
    autostart_active: AtomicBool,
    last_status: Mutex<Option<String>>,
    progress_text: Mutex<String>,
    progress_gen: AtomicU64,
    tray_snapshot: Mutex<TraySnapshot>,
    tick_wake: Arc<tokio::sync::Notify>,
    recent_window_close_at: Mutex<Option<Instant>>,
    restarting_for_update: AtomicBool,
    update_prompt_open: Arc<AtomicBool>,
    hotkey_item: MenuItem<tauri::Wry>,
    engine_item: MenuItem<tauri::Wry>,
    permission_item: MenuItem<tauri::Wry>,
    update_item: MenuItem<tauri::Wry>,
    update_action: MenuItem<tauri::Wry>,
    update: Arc<update::UpdateManager>,
    _instance_lock: File,
}
struct DesktopClipboard(tauri::AppHandle);
impl Clipboard for DesktopClipboard {
    fn write_text(&self, text: &str) -> Result<(), Failure> {
        use tauri_plugin_clipboard_manager::ClipboardExt;
        self.0
            .clipboard()
            .write_text(text)
            .map_err(|_| Failure::Clipboard)
    }
}
fn show_pill(app: &tauri::AppHandle, text: &str) -> u64 {
    let state = app.state::<AppState>();
    let gen = state.progress_gen.fetch_add(1, Ordering::SeqCst) + 1;
    *state
        .progress_text
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = text.to_owned();
    if app.get_webview_window("progress").is_some() {
        let _ = app.emit_to("progress", "progress-text", text.to_owned());
        return gen;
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
    .inner_size(220.0, 44.0)
    .background_color(tauri::window::Color(20, 20, 24, 255));
    if let Ok(Some(monitor)) = app.primary_monitor() {
        let p = monitor.position();
        let (x, y) = crate::geometry::indicator_position(
            p.x,
            p.y,
            monitor.size().width,
            monitor.scale_factor(),
        );
        builder = builder.position(x, y);
    }
    if let Ok(w) = builder.build() {
        let _ = w.set_ignore_cursor_events(true);
        let _ = app.emit_to("progress", "progress-text", text.to_owned());
    }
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
            if app.state::<AppState>().progress_gen.load(Ordering::SeqCst) == gen {
                if let Some(w) = app.get_webview_window("progress") {
                    let _ = w.destroy();
                }
            }
        });
    }
}
impl Feedback for DesktopFeedback {
    fn recognizing(&self) -> Box<dyn Progress> {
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

fn status_pill_message(out: &Outcome) -> String {
    // Fixed statuses/counts only. No recognized text or framework/helper errors.
    match out.status {
        Status::Copied => format!("Copied {} characters", out.chars),
        Status::Cancelled => "Capture cancelled".into(),
        Status::Empty => "No text found".into(),
        Status::PermissionDenied => "Screen Recording required".into(),
        Status::LowConfidence => "Low confidence — unchanged".into(),
        Status::InProgress => "Capture already running".into(),
        Status::Failed => "Capture failed — check Settings".into(),
    }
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

pub async fn run_capture(app: &tauri::AppHandle) -> Outcome {
    let state = app.state::<AppState>();
    let config = state
        .config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let langs = state
        .languages
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let options = core::RecognizeOptions {
        language: config.language.clone(),
        secondary_languages: config.secondary_languages.clone(),
        min_confidence: config.min_confidence,
    };
    let out = if state.config_blocked.load(Ordering::SeqCst) || config.validate(&langs).is_err() {
        Outcome::failed(Failure::Unsupported)
    } else {
        state
            .pipeline
            .run_with_options(
                &options,
                config.collapse_line_breaks,
                &DesktopFeedback(app.clone()),
            )
            .await
    };
    *state.last_status.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(diagnostic_status_label(&out));
    state.tick_wake.notify_one();
    refresh_menu(app);
    notify(app, &out);
    out
}
pub fn trigger(app: &tauri::AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        run_capture(&app).await;
    });
}
struct AppRequest(tauri::AppHandle);
#[async_trait::async_trait]
impl ipc::RequestHandler for AppRequest {
    async fn capture(&self) -> Outcome {
        run_capture(&self.0).await
    }
}

fn show_status_pill(app: &tauri::AppHandle, message: &str) {
    let gen = show_pill(app, message);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(STATUS_PILL_DURATION).await;
        if app.state::<AppState>().progress_gen.load(Ordering::SeqCst) == gen {
            if let Some(w) = app.get_webview_window("progress") {
                let _ = w.destroy();
            }
        }
    });
}

fn notify(app: &tauri::AppHandle, out: &Outcome) {
    let message = status_pill_message(out);
    show_status_pill(app, &message);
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

fn open_release_page(url: &str) {
    if !update::is_canonical_release_url(url) {
        return; // typed rejection: never open a non-canonical URL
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
    let _ = spawn_detached_and_reap(cmd);
}

/// Resident tick: run the update manager's cadence (deferred while a
/// capture/OCR lease is held), push status transitions to Settings, and refresh
/// the tray. No network in the startup critical path.
fn update_tick(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let manager = state.update.clone();
    let busy = state.pipeline.busy();
    if let Some(lease) = manager.tick(Instant::now(), update::current_jitter(), busy) {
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
    } else {
        refresh_menu(app);
        let _ = app.emit_to("settings", "update-state", update_view(&manager));
    }
}

fn refresh_menu(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let config = state
        .config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let config_warning = state
        .config_error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    // Never hold a state mutex while calling a main-thread menu API: the main
    // thread can simultaneously be servicing a Settings command needing it.
    let active = state.hotkey_active.load(Ordering::SeqCst);
    let wayland = cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some();
    let update_status = state.update.status();
    let permission = capture::permission_granted();

    let hotkey_text = format!(
        "Hotkey: {}{}",
        config::display_hotkey(&config.hotkey),
        if wayland {
            " (compositor bind)"
        } else if active {
            ""
        } else {
            " — INACTIVE (use Capture)"
        }
    );
    let engine_text = format!(
        "Engine: {}{}",
        engine_label(),
        if config_warning {
            " — SETTINGS REQUIRED"
        } else {
            ""
        }
    );
    let update_text = update_status.tray_label();
    let can_install = update::UpdateManager::self_update_supported();
    let update_action_text = match &update_status {
        update::UpdateStatus::Available { latest } => {
            if can_install {
                format!("Update to v{latest}…")
            } else {
                format!("Review update v{latest}…")
            }
        }
        update::UpdateStatus::Downloading { .. } | update::UpdateStatus::Installing { .. } => {
            update_status.tray_label()
        }
        _ => "Check for updates…".to_owned(),
    };
    let permission_text = if cfg!(target_os = "macos") {
        if permission {
            "Screen Recording: granted (Open Settings)"
        } else {
            "⚠ Screen Recording REQUIRED — Open Settings"
        }
    } else if cfg!(target_os = "linux") {
        "Capture: grim + slurp (Wayland)"
    } else if cfg!(target_os = "windows") {
        "Capture: crosshair region"
    } else {
        "⚠ Capture unsupported on this platform"
    }
    .to_owned();
    let base = if cfg!(not(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "windows"
    ))) {
        "ClipOCR — unsupported platform"
    } else if !permission && cfg!(target_os = "macos") {
        "ClipOCR — Screen Recording permission required"
    } else if wayland {
        "ClipOCR — Wayland: bind Ctrl+Alt+X to clipocr --capture-ocr in your compositor"
    } else if !active {
        "ClipOCR — hotkey INACTIVE; use tray Capture"
    } else {
        "ClipOCR — on-device OCR"
    };
    // Update text only ever APPENDS in the no-warning branch; it
    // never displaces a capture warning.
    let tooltip = if let (update::UpdateStatus::Available { latest }, "ClipOCR — on-device OCR") =
        (&update_status, base)
    {
        format!("{base} — update v{latest} available")
    } else {
        base.to_owned()
    };

    let next = TraySnapshot {
        hotkey_text,
        engine_text,
        update_text,
        update_action_text,
        permission_text,
        tooltip,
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
    if next.permission_text != prev.permission_text {
        let _ = state.permission_item.set_text(&next.permission_text);
    }
    if next.tooltip != prev.tooltip {
        if let Some(tray) = app.tray_by_id("clipocr") {
            let _ = tray.set_tooltip(Some(&next.tooltip));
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
    let shortcuts = app.global_shortcut();
    let unreg_ok = shortcuts.unregister_all();
    let reg = unreg_ok.and_then(|_| shortcuts.register(config::resolve_hotkey(&config.hotkey)));
    // On Wayland the X11 grab registers but never receives key events (the
    // compositor routes keys to native Wayland clients), so it is effectively
    // inactive: users bind `clipocr --capture-ocr` in their compositor instead.
    let wayland = cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some();
    let active = reg.is_ok() && !wayland;
    let error = if wayland {
        Some("Wayland session (bind shortcut in compositor)".to_owned())
    } else if reg.is_err() {
        Some("Shortcut registration failed (conflict or unavailable)".to_owned())
    } else {
        None
    };
    let state = app.state::<AppState>();
    state.hotkey_active.store(active, Ordering::SeqCst);
    *state.hotkey_error.lock().unwrap_or_else(|e| e.into_inner()) = error;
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
    .inner_size(500.0, 680.0)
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
}

#[derive(serde::Serialize, Clone)]
pub struct DiagnosticsView {
    pub ipc_bound: bool,
    pub autostart_active: bool,
    pub last_status: Option<String>,
    pub hotkey_error: Option<String>,
}

#[derive(serde::Serialize, Clone)]
pub struct UpdateView {
    /// One of: off | not_checked | checking | up_to_date | available | downloading | installing | failed.
    pub state: String,
    pub latest: Option<String>,
    /// Download percentage (`0..=100`) while `state == "downloading"`.
    pub percent: Option<u8>,
    /// Whether in-app signed self-update is supported on this installation.
    pub can_install: bool,
    /// Fixed reason label (never a framework error string).
    pub reason: Option<&'static str>,
    pub last_checked: Option<String>,
    pub notes_url: Option<String>,
}

fn update_view(manager: &update::UpdateManager) -> UpdateView {
    use update::UpdateStatus as S;
    let (state, latest, percent, reason) = match manager.status() {
        S::Off => ("off", None, None, None),
        S::NotChecked => ("not_checked", None, None, None),
        S::Checking => ("checking", None, None, None),
        S::UpToDate { latest } => ("up_to_date", Some(latest), None, None),
        S::Available { latest } => ("available", Some(latest), None, None),
        S::Downloading { latest, percent } => ("downloading", Some(latest), percent, None),
        S::Installing { latest } => ("installing", Some(latest), None, None),
        S::Failed { reason } => ("failed", None, None, Some(reason.label())),
    };
    UpdateView {
        state: state.to_owned(),
        latest,
        percent,
        can_install: update::UpdateManager::self_update_supported(),
        reason,
        last_checked: manager.last_success(),
        notes_url: manager.notes_url(),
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
        E::Reqwest(_)
        | E::Network(_)
        | E::Http(_)
        | E::ReleaseNotFound
        | E::UrlParse(_)
        | E::TargetNotFound(_)
        | E::TargetsNotFound(_)
        | E::EmptyEndpoints => R::DownloadFailed,
        _ => R::InstallFailed,
    }
}

async fn start_confirmed_update(app: tauri::AppHandle) -> Result<(), String> {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    use tauri_plugin_updater::UpdaterExt;

    let (latest, notes_url, prompt_flag) = {
        let state = app.state::<AppState>();
        if state.pipeline.busy() {
            return Err("Wait for the current capture to finish before updating".into());
        }
        if state.update.is_installing() {
            return Err("Update already in progress".into());
        }
        let latest = match state.update.status() {
            update::UpdateStatus::Available { latest } => latest,
            _ => return Err("No update available".into()),
        };
        (
            latest,
            state.update.notes_url(),
            state.update_prompt_open.clone(),
        )
    };

    if !update::UpdateManager::self_update_supported() {
        if let Some(url) = notes_url {
            open_release_page(&url);
        }
        return Ok(());
    }

    let Some(_prompt_guard) = core::InFlightGuard::acquire(&prompt_flag) else {
        return Err("Update confirmation already open".into());
    };

    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .message(format!(
            "Install ClipOCR v{latest}?\n\nClipOCR will download the signed update from GitHub, verify its Ed25519 signature, install it, and restart."
        ))
        .title("Update ClipOCR")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Update & Restart".into(),
            "Cancel".into(),
        ))
        .show(move |confirmed| {
            let _ = tx.send(confirmed);
        });
    if !rx.await.unwrap_or(false) {
        return Ok(());
    }

    {
        let state = app.state::<AppState>();
        if state.pipeline.busy() {
            return Err("Wait for the current capture to finish before updating".into());
        }
        if !state.update.begin_download(latest.clone()) {
            return Err("Update already in progress".into());
        }
        let _ = app.emit_to("settings", "update-state", update_view(&state.update));
    }
    refresh_menu(&app);

    let app_handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let fail_with = |app: &tauri::AppHandle, reason: update::CheckReason| {
            let state = app.state::<AppState>();
            state.restarting_for_update.store(false, Ordering::SeqCst);
            state.update.fail_install(reason);
            let _ = app.emit_to("settings", "update-state", update_view(&state.update));
            refresh_menu(app);
            show_status_pill(app, reason.label());
        };

        let updater = match app_handle.updater() {
            Ok(u) => u,
            Err(err) => {
                fail_with(&app_handle, classify_updater_error(&err));
                return;
            }
        };
        let upd = match updater.check().await {
            Ok(Some(upd)) => upd,
            Ok(None) => {
                fail_with(&app_handle, update::CheckReason::Unavailable);
                return;
            }
            Err(err) => {
                fail_with(&app_handle, classify_updater_error(&err));
                return;
            }
        };
        if update::is_newer(&upd.version, env!("CARGO_PKG_VERSION")) != Some(true)
            || !update::is_allowed_download_url(upd.download_url.as_str())
        {
            fail_with(&app_handle, update::CheckReason::VerificationFailed);
            return;
        }

        let mut downloaded: u64 = 0;
        let mut last_percent: Option<u8> = None;
        let mut last_emit: Option<Instant> = None;
        let progress_app = app_handle.clone();
        let progress_latest = latest.clone();
        let finish_app = app_handle.clone();
        let finish_latest = latest.clone();

        let res = upd
            .download_and_install(
                move |chunk_len, content_len| {
                    downloaded = downloaded.saturating_add(chunk_len as u64);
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
                        state
                            .update
                            .set_download_progress(&progress_latest, percent);
                        let _ = progress_app.emit_to(
                            "settings",
                            "update-state",
                            update_view(&state.update),
                        );
                        refresh_menu(&progress_app);
                    }
                },
                move || {
                    let state = finish_app.state::<AppState>();
                    // Windows `download_and_install` may exit the app inside
                    // `install_inner` after launching the installer; allow clean exit.
                    state.restarting_for_update.store(true, Ordering::SeqCst);
                    state.update.begin_install(finish_latest);
                    let _ =
                        finish_app.emit_to("settings", "update-state", update_view(&state.update));
                    refresh_menu(&finish_app);
                },
            )
            .await;

        match res {
            Ok(()) => {
                app_handle
                    .state::<AppState>()
                    .restarting_for_update
                    .store(true, Ordering::SeqCst);
                app_handle.restart();
            }
            Err(err) => {
                fail_with(&app_handle, classify_updater_error(&err));
            }
        }
    });

    Ok(())
}
#[tauri::command]
fn progress_message(state: tauri::State<'_, AppState>) -> String {
    state
        .progress_text
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}
#[tauri::command]
fn load_settings(
    window: tauri::WebviewWindow,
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
        }
    }
    let diagnostics = DiagnosticsView {
        ipc_bound: state.ipc_bound.load(Ordering::SeqCst),
        autostart_active: state.autostart_active.load(Ordering::SeqCst),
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
    })
}
#[tauri::command]
async fn save_settings(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    mut config: Config,
) -> Result<SettingsView, String> {
    use tauri_plugin_autostart::ManagerExt;
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    let languages = state
        .languages
        .lock()
        .map_err(|_| "Settings unavailable")?
        .clone();
    config.validate(&languages)?;
    let save_guard = state.settings_save.lock().await;
    if state.pipeline.busy() {
        return Err("Wait for the current capture to finish before saving".into());
    }
    config.hotkey = config::resolve_hotkey(&config.hotkey).to_owned();
    config.resolve_language(&languages);
    let new_engine = engine::create(config.engine)
        .map_err(|_| "Engine is not shipped on this platform".to_owned())?;
    {
        let autostart = app.autolaunch();
        let was_enabled = autostart
            .is_enabled()
            .map_err(|_| "Cannot query launch-at-login")?;
        if was_enabled != config.launch_at_login {
            if config.launch_at_login {
                autostart.enable()
            } else {
                autostart.disable()
            }
            .map_err(|_| "Cannot change launch-at-login")?;
        }
        if let Err(e) = config.save(&state.root) {
            if was_enabled != config.launch_at_login {
                let _ = if was_enabled {
                    autostart.enable()
                } else {
                    autostart.disable()
                };
            }
            return Err(e);
        }
        state
            .autostart_active
            .store(config.launch_at_login, Ordering::SeqCst);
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
    // Update opt-in follows the saved config (default OFF).
    state.update.set_enabled(config.update_checks);
    state.tick_wake.notify_one();
    // Main-thread APIs must never execute while holding the config mutex.
    sync_hotkey(&app, &config);
    refresh_menu(&app);
    drop(save_guard);
    load_settings(window, state)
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
/// immediately kicks the resident tick (matching tray "update_action") so the
/// async check begins right away instead of waiting up to 5 s for the periodic
/// loop. No network, transport, or update logic is exposed to the webview.
#[tauri::command]
fn request_update_check(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    state.update.request_manual();
    state.tick_wake.notify_one();
    update_tick(&app);
    Ok(())
}

/// Settings button "Review update…": opens the validated release page in
/// the system browser. No download, no install.
#[tauri::command]
fn open_update_page(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    let Some(url) = state.update.notes_url() else {
        return Ok(());
    };
    if !update::is_canonical_release_url(&url) {
        // Typed failure (fixed label — no URL contents in the reply).
        return Err("Update link unavailable".into());
    }
    open_release_page(&url);
    Ok(())
}

/// Settings button "Install update & restart…": prompts native confirmation,
/// then downloads, verifies the Ed25519 signature, installs, and restarts.
#[tauri::command]
async fn install_update(window: tauri::WebviewWindow, app: tauri::AppHandle) -> Result<(), String> {
    if window.label() != "settings" {
        return Err("Settings window required".into());
    }
    start_confirmed_update(app).await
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
                .with_handler(|app, _, event| {
                    if event.state() == tauri_plugin_global_shortcut::ShortcutState::Pressed {
                        trigger(app);
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            load_settings,
            save_settings,
            selftest_capture,
            request_update_check,
            open_update_page,
            install_update,
            progress_message
        ])
        .setup(move |app| {
            use fs2::FileExt;
            storage::assure_private_dir(&root)
                .map_err(|_| "Unsafe application data directory (requires owner-only 0700)")?;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            let lock = options.open(root.join("instance.lock"))?;
            lock.try_lock_exclusive()
                .map_err(|_| "Another ClipOCR instance owns this profile")?;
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
            menu.append_items(&[
                &capture_item,
                &PredefinedMenuItem::separator(app)?,
                &hotkey_item,
                &engine_item,
                &permission_item,
                &update_item,
                &update_action,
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
            let pipeline = Pipeline::new(
                Arc::new(capture::PlatformCapture::new(root.clone())),
                engine::create(config.engine).unwrap_or_else(|_| Arc::new(UnsupportedEngine)),
                Arc::new(DesktopClipboard(app.handle().clone())),
            );
            let update_manager = Arc::new(
                update::UpdateManager::new(Arc::new(update::UreqTransport), config.update_checks)
                    .with_state_path(root.join("update-cadence.toml")),
            );
            app.manage(AppState {
                pipeline,
                config: Mutex::new(config.clone()),
                config_error: Mutex::new(warning),
                config_blocked: AtomicBool::new(config_blocked),
                settings_save: tokio::sync::Mutex::new(()),
                languages: Mutex::new(languages),
                root: root.clone(),
                hotkey_active: AtomicBool::new(false),
                hotkey_error: Mutex::new(None),
                ipc_bound: AtomicBool::new(false),
                autostart_active: AtomicBool::new(false),
                last_status: Mutex::new(None),
                progress_text: Mutex::new("Recognizing text…".to_owned()),
                progress_gen: AtomicU64::new(0),
                tray_snapshot: Mutex::new(TraySnapshot::default()),
                tick_wake: Arc::new(tokio::sync::Notify::new()),
                recent_window_close_at: Mutex::new(None),
                restarting_for_update: AtomicBool::new(false),
                update_prompt_open: Arc::new(AtomicBool::new(false)),
                hotkey_item,
                engine_item,
                permission_item,
                update_item,
                update_action,
                update: update_manager,
                _instance_lock: lock,
            });
            // Small generated icon; no external assets needed.
            // A filled square with two text lines — reads clearly as "OCR" at
            // menu-bar size. Rendered in "hacker" green (#00FF41), so it is not
            // a template image (macOS would otherwise force it monochrome).
            const GREEN: [u8; 3] = [0x00, 0xFF, 0x41];
            let mut pixels = vec![0u8; 22 * 22 * 4];
            for y in 0..22 {
                for x in 0..22 {
                    let border = !(2..20).contains(&x) || !(2..20).contains(&y);
                    let textline = (y == 8 || y == 13) && (4..18).contains(&x);
                    if border || textline {
                        let i = (y * 22 + x) * 4;
                        pixels[i] = GREEN[0];
                        pixels[i + 1] = GREEN[1];
                        pixels[i + 2] = GREEN[2];
                        pixels[i + 3] = 255;
                    }
                }
            }
            TrayIconBuilder::with_id("clipocr")
                .icon(tauri::image::Image::new_owned(pixels, 22, 22))
                .icon_as_template(false)
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| {
                    match event.id.as_ref() {
                        "capture" => trigger(app),
                        "settings" => open_settings(app),
                        "permission" => {
                            #[cfg(target_os = "macos")]
                            {
                                tauri::async_runtime::spawn_blocking(|| {
                                    if !capture::permission_granted() {
                                        capture::request_permission();
                                    }
                                    let _ = std::process::Command::new("/usr/bin/open")
                                        .arg(core::PERMISSION_LINK)
                                        .status();
                                });
                            }
                        }
                        "update_action" => {
                            let state = app.state::<AppState>();
                            match state.update.status() {
                                update::UpdateStatus::Available { .. } => {
                                    if update::UpdateManager::self_update_supported() {
                                        let handle = app.clone();
                                        tauri::async_runtime::spawn(async move {
                                            if let Err(msg) =
                                                start_confirmed_update(handle.clone()).await
                                            {
                                                show_status_pill(&handle, &msg);
                                            }
                                        });
                                    } else if let Some(url) = state.update.notes_url() {
                                        open_release_page(&url);
                                    }
                                }
                                update::UpdateStatus::Downloading { .. }
                                | update::UpdateStatus::Installing { .. } => {
                                    show_status_pill(app, "Update in progress");
                                }
                                _ => {
                                    // Flag only — the network request is made
                                    // by the resident tick when idle, never
                                    // from the menu callback itself.
                                    state.update.request_manual();
                                    update_tick(app);
                                }
                            }
                        }
                        "about" => {
                            open_settings(app);
                        }
                        "quit" => {
                            if app
                                .state::<AppState>()
                                .pipeline
                                .in_flight
                                .load(Ordering::SeqCst)
                            {
                                // Let the picker finish/cancel and reap its child before
                                // orderly exit. Force-kill remains outside RAII guarantees.
                                notify(app, &Outcome::new(Status::InProgress));
                            } else {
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
                    .unwrap()
                    .get_or_insert_with(|| {
                        "Launch-at-login could not be applied; save Settings to retry".into()
                    });
            }
            refresh_menu(app.handle());
            #[cfg(unix)]
            {
                let listener = ipc::bind(&root).map_err(|_| "Cannot bind private CLI socket")?;
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(ipc::serve(listener, Arc::new(AppRequest(app_handle))));
            }
            #[cfg(windows)]
            {
                let app_handle = app.handle().clone();
                ipc::spawn_server(root.clone(), Arc::new(AppRequest(app_handle)))
                    .map_err(|_| "Cannot bind private CLI pipe")?;
            }
            app.state::<AppState>()
                .ipc_bound
                .store(true, Ordering::SeqCst);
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
                if app.webview_windows().len() <= 1 {
                    *app.state::<AppState>()
                        .recent_window_close_at
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                }
                #[cfg(target_os = "macos")]
                if (label == "settings" || label == "selftest")
                    && app.get_webview_window("settings").is_none()
                    && app.get_webview_window("selftest").is_none()
                {
                    let _ = app.set_activation_policy(tauri::ActivationPolicy::Accessory);
                }
                #[cfg(not(target_os = "macos"))]
                let _ = label;
            }
            tauri::RunEvent::ExitRequested { code, api, .. } => {
                let state = app.state::<AppState>();
                let active = state.pipeline.in_flight.load(Ordering::SeqCst);
                let restarting = state.restarting_for_update.load(Ordering::SeqCst);
                let from_window_close = state
                    .recent_window_close_at
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .is_some_and(|t| t.elapsed() < WINDOW_CLOSE_EXIT_WINDOW);
                if prevent_resident_exit(code, active, from_window_close, restarting) {
                    api.prevent_exit();
                    if active && !from_window_close {
                        notify(app, &Outcome::new(Status::InProgress));
                    }
                }
            }
            _ => {}
        });
    Ok(())
}

fn prevent_resident_exit(
    code: Option<i32>,
    capture_active: bool,
    from_window_close: bool,
    restarting_for_update: bool,
) -> bool {
    if restarting_for_update {
        return false;
    }
    // Only block ExitRequested while a capture is active (so the picker child
    // is reaped and its capture file removed) or when closing the last
    // on-demand window (Settings/progress/selftest) triggered code=None. Idle
    // Cmd+Q, OS logout/shutdown, and explicit tray Quit exit cleanly.
    capture_active || (code.is_none() && from_window_close)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn last_window_closing_never_exits_the_resident_while_idle_quit_and_update_restart_exit() {
        assert!(prevent_resident_exit(None, false, true, false));
        assert!(prevent_resident_exit(None, true, true, false));
        assert!(prevent_resident_exit(None, true, false, false));
        assert!(!prevent_resident_exit(None, false, false, false));
        assert!(prevent_resident_exit(Some(0), true, false, false));
        assert!(!prevent_resident_exit(Some(0), false, false, false));
        // Self-update restart always allows exit cleanly.
        assert!(!prevent_resident_exit(None, false, true, true));
        assert!(!prevent_resident_exit(Some(0), false, false, true));
        assert!(!prevent_resident_exit(None, true, false, true));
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
            classify_updater_error(&E::InvalidUpdaterFormat),
            R::InstallFailed
        );
        assert_eq!(
            classify_updater_error(&E::TempDirNotFound),
            R::InstallFailed
        );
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
        let failed = Outcome::failed(Failure::Timeout);
        assert_eq!(
            status_pill_message(&failed),
            "Capture failed — check Settings"
        );
        assert_eq!(diagnostic_status_label(&failed), "failed (timeout)");
    }
    #[cfg(unix)]
    #[test]
    fn spawn_detached_and_reap_reaps_exited_child() {
        let cmd = std::process::Command::new("/usr/bin/true");
        let handle = spawn_detached_and_reap(cmd).expect("reaper thread spawned");
        handle.join().expect("reaper thread completed cleanly");
    }
}
