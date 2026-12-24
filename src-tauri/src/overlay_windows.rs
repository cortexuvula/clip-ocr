//! Win32 crosshair drag-to-select region overlay (Snipping Tool style).
//!
//! Replaces the WinRT `GraphicsCapturePicker` (which made the user pick a
//! WINDOW) with a per-monitor dimmed overlay: left-drag draws a rectangle,
//! mouse-up returns it in desktop PHYSICAL pixel coordinates.
//!
//! Doctrine honoured (geometry.rs): one overlay per monitor; the drag is
//! constrained to the monitor where it began (`constrained_drag` — clamp +
//! scale mapping), never a desktop-wide overlay. Coordinates are physical
//! pixels throughout: the selector forces PER_MONITOR_AWARE_V2 on its
//! thread so mouse coordinates are unscaled desktop pixels regardless of
//! what process-level DPI awareness the host (Tauri) picked.
//!
//! Cancel paths → `Ok(None)` (mapped to `CaptureError::Cancelled`, CLI exit
//! 2): Esc, right-click, or a left-click without a drag (zero-size). The
//! whole selection is bounded by `capture::OVERLAY_SELECT_TIMEOUT`.
//!
//! Native window code cannot be unit-tested headlessly; the pure mapping
//! math it relies on (`constrained_drag`, `monitor_local_crop`) lives in
//! non-cfg-gated geometry.rs and IS unit tested on every platform.
//!
//! UIPI limitation: an overlay cannot draw above an elevated (admin)
//! window — Windows blocks lower-integrity processes from drawing over
//! higher ones. Documented, not defeated.

use std::cell::RefCell;
use std::ffi::c_void;
use std::time::Instant;

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, ExtTextOutW,
    GdiFlush, GetDC, GetTextExtentPoint32W, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS,
    ETO_CLIPPED, FF_SWISS, FW_SEMIBOLD, HBITMAP, HDC, HFONT, HGDIOBJ, HMONITOR, OUT_DEFAULT_PRECIS,
    TRANSPARENT,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, SetCapture, VIRTUAL_KEY, VK_DOWN, VK_ESCAPE, VK_LEFT,
    VK_RIGHT, VK_SHIFT, VK_SPACE, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetWindowLongPtrW, LoadCursorW, MsgWaitForMultipleObjectsEx, PeekMessageW, RegisterClassW,
    SetCursor, SetForegroundWindow, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, TranslateMessage, UpdateLayeredWindow, UpdateLayeredWindowIndirect, GWLP_USERDATA,
    HWND_TOPMOST, IDC_CROSS, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, ULW_ALPHA, UPDATELAYEREDWINDOWINFO, WDA_EXCLUDEFROMCAPTURE,
    WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_QUIT, WM_RBUTTONUP, WM_SETCURSOR, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::capture::OVERLAY_SELECT_TIMEOUT;
use crate::core::{CaptureError, CapturedImage, Failure};
use crate::geometry::{
    constrained_drag, crop_rgba_opaque, monitor_local_crop, rgba_to_frozen_bgra_layers,
    translate_drag_clamped, CaptureRect, FrozenBgraLayers,
};

/// Dimming alpha for the overlay background (~47% black).
const DIM_ALPHA: u8 = 120;
/// Accent colour (repo identity: hacker green #00FF41), BGRA byte order.
const ACCENT: [u8; 4] = [0x41, 0xFF, 0x00, 0xFF]; // B, G, R, A
/// Readout background (near-black), BGRA.
const READOUT_BG: [u8; 4] = [0x28, 0x28, 0x28, 0xFF];

/// Pre-captured per-monitor RGBA8 frame used to freeze tooltips, dropdowns,
/// and live video while the user drags a selection rectangle.
pub struct FrozenMonitorFrame {
    pub monitor: HMONITOR,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Result of a completed region selection on a specific monitor, already
/// mapped to monitor-local physical pixels under `PER_MONITOR_AWARE_V2`.
pub struct SelectedMonitorRegion {
    pub monitor: HMONITOR,
    pub monitor_rect: CaptureRect,
    pub local: CaptureRect,
    pub excluded_from_capture: bool,
    /// Present when frozen-screen capture succeeded: cropped directly from the
    /// pre-captured frame in RAM so no post-selection WGC grab is needed.
    pub frozen_crop: Option<CapturedImage>,
}

fn is_vkey_down(vk: VIRTUAL_KEY) -> bool {
    // SAFETY: GetAsyncKeyState takes only a virtual key code and reads async key state.
    ((unsafe { GetAsyncKeyState(i32::from(vk.0)) } as u16) & 0x8000) != 0
}

/// Convert a BGRA pixel (`[B, G, R, A]`) to a Win32 `COLORREF` (`0x00BBGGRR`).
fn bgra_to_colorref(bgra: [u8; 4]) -> COLORREF {
    COLORREF((u32::from(bgra[0]) << 16) | (u32::from(bgra[1]) << 8) | u32::from(bgra[2]))
}

/// Selection border thickness in physical pixels: 1 per 100% scale, rounded.
fn border_px(scale: f64) -> i32 {
    (scale.round() as i32).max(1)
}

/// Inclusive-exclusive pixel rectangle inside a monitor DIB, used for dirty
/// region tracking and incremental dim restoration.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct PixelRect {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl PixelRect {
    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    fn to_win32_rect(self) -> RECT {
        RECT {
            left: self.x0 as i32,
            top: self.y0 as i32,
            right: self.x1 as i32,
            bottom: self.y1 as i32,
        }
    }
}

fn union_opt(a: Option<PixelRect>, b: Option<PixelRect>) -> Option<PixelRect> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.union(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// One monitor's overlay inputs: HMONITOR identity, physical rect, and DPI scale.
#[derive(Clone, Copy)]
struct MonEntry {
    hmon: HMONITOR,
    rect: CaptureRect,
    scale: f64,
}

/// RAII guard for `SetThreadDpiAwarenessContext`. Restores the previous
/// thread DPI awareness context on every exit path, including panic/unwind.
struct DpiContextGuard(DPI_AWARENESS_CONTEXT);

impl DpiContextGuard {
    fn enter_per_monitor_v2() -> Self {
        // SAFETY: thread-local context switch, restored in Drop.
        let old =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        Self(old)
    }
}

impl Drop for DpiContextGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: restore the previously-current context on this thread.
            unsafe {
                let _ = SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

/// Validate monitor dimensions before allocating a Win32 DIB / overlay window.
fn valid_monitor_dimensions(rect: CaptureRect) -> Option<(i32, i32)> {
    if rect.width == 0 || rect.height == 0 {
        return None;
    }
    let w = i32::try_from(rect.width).ok()?;
    let h = i32::try_from(rect.height).ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

/// RAII guard that clears `GWLP_USERDATA` and destroys every created overlay
/// HWND before `Shared` is dropped — including on early error returns and
/// panic/unwind paths.
struct OverlayCleanupGuard<'a>(&'a RefCell<Shared>);

impl OverlayCleanupGuard<'_> {
    fn teardown(self) -> Vec<HWND> {
        destroy_overlays(self.0)
    }
}

impl Drop for OverlayCleanupGuard<'_> {
    fn drop(&mut self) {
        let _ = destroy_overlays(self.0);
    }
}

/// RAII guard for a screen DC acquired via `GetDC(None)`. Ensures `ReleaseDC`
/// runs on every exit path, including mid-loop `CreateWindowExW` failures.
struct ScreenDcGuard(HDC);

impl ScreenDcGuard {
    fn acquire() -> Self {
        // SAFETY: screen DC for DIB creation.
        Self(unsafe { GetDC(None) })
    }
}

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: paired with GetDC(None) in acquire().
            let _ = unsafe { ReleaseDC(None, self.0) };
        }
    }
}

/// Borrowed bright/dimmed frozen BGRA backing layers for a monitor scratch DIB.
type FrozenLayerSlices<'a> = (&'a [[u8; 4]], &'a [[u8; 4]]);

/// Per-window render scratch: a DIB sized to the monitor plus a DPI-scaled
/// readout font, reused for every layered update during the drag.
struct Scratch {
    mem_dc: HDC,
    dib: HBITMAP,
    old: HGDIOBJ,
    font: Option<HFONT>,
    old_font: Option<HGDIOBJ>,
    base: *mut u8,
    w: i32,
    h: i32,
    initialized: bool,
    last_sel: Option<(i32, i32, i32, i32)>,
    prev_sel_rect: Option<PixelRect>,
    prev_readout_rect: Option<PixelRect>,
    frozen_bright: Option<Vec<[u8; 4]>>,
    frozen_dimmed: Option<Vec<[u8; 4]>>,
}

impl Scratch {
    /// SAFETY: `mon_dc` must be a valid screen DC; dimensions > 0.
    unsafe fn new(
        mon_dc: HDC,
        w: i32,
        h: i32,
        scale: f64,
        frozen_layers: Option<FrozenBgraLayers>,
    ) -> Option<Self> {
        if mon_dc.is_invalid() || w <= 0 || h <= 0 {
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down rows
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut base: *mut c_void = std::ptr::null_mut();
        // SAFETY: bmi outlives the call; base points into the DIB we own.
        let dib =
            unsafe { CreateDIBSection(Some(mon_dc), &bmi, DIB_RGB_COLORS, &mut base, None, 0) }
                .ok()?;
        if dib.is_invalid() || base.is_null() {
            return None;
        }
        // SAFETY: screen DC is compatible with this thread's DCs.
        let mem_dc: HDC = unsafe { CreateCompatibleDC(Some(mon_dc)) };
        if mem_dc.is_invalid() {
            // SAFETY: DIB created above and nothing selected into any DC.
            let _ = unsafe { DeleteObject(dib.into()) };
            return None;
        }
        // SAFETY: freshly created DC; selecting our DIB is safe.
        let old = unsafe { SelectObject(mem_dc, dib.into()) };
        let font_height = -((14.0 * scale).round() as i32).max(12);
        let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
        // SAFETY: null-terminated face name; falls back to stock font if invalid.
        let created_font = unsafe {
            CreateFontW(
                font_height,
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                u32::from(DEFAULT_PITCH.0) | u32::from(FF_SWISS.0),
                PCWSTR(face.as_ptr()),
            )
        };
        let (font, old_font) = if !created_font.is_invalid() {
            // SAFETY: our DC; selecting our font returns the previous font handle.
            let prev = unsafe { SelectObject(mem_dc, created_font.into()) };
            (Some(created_font), Some(prev))
        } else {
            (None, None)
        };
        let (frozen_bright, frozen_dimmed) = match frozen_layers {
            Some((b, d)) => (Some(b), Some(d)),
            None => (None, None),
        };
        Some(Scratch {
            mem_dc,
            dib,
            old,
            font,
            old_font,
            base: base as *mut u8,
            w,
            h,
            initialized: false,
            last_sel: None,
            prev_sel_rect: None,
            prev_readout_rect: None,
            frozen_bright,
            frozen_dimmed,
        })
    }

    /// The DIB as a BGRA pixel slice.
    fn pixels(&mut self) -> &mut [[u8; 4]] {
        // SAFETY: base..base+w*h*4 is the DIB allocation (negative height
        // made it top-down); alive as long as `self`.
        unsafe {
            std::slice::from_raw_parts_mut(
                self.base as *mut [u8; 4],
                self.w as usize * self.h as usize,
            )
        }
    }

    /// Split-borrow the DIB slice alongside the optional frozen bright/dimmed
    /// BGRA backing layers.
    fn pixels_and_frozen(&mut self) -> (&mut [[u8; 4]], Option<FrozenLayerSlices<'_>>) {
        // SAFETY: `self.base` points to the Win32 DIB memory, completely
        // disjoint from the heap Vecs in `frozen_bright` / `frozen_dimmed`.
        let px = unsafe {
            std::slice::from_raw_parts_mut(
                self.base as *mut [u8; 4],
                self.w as usize * self.h as usize,
            )
        };
        let frozen = match (&self.frozen_bright, &self.frozen_dimmed) {
            (Some(b), Some(d)) if b.len() == px.len() && d.len() == px.len() => {
                Some((b.as_slice(), d.as_slice()))
            }
            _ => None,
        };
        (px, frozen)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // SAFETY: Win32 handle cleanup; each handle owned exclusively here.
        unsafe {
            if let Some(old_font) = self.old_font {
                let _ = SelectObject(self.mem_dc, old_font);
            }
            let _ = SelectObject(self.mem_dc, self.old); // unselect DIB first
            let _ = DeleteDC(self.mem_dc);
            let _ = DeleteObject(self.dib.into());
            if let Some(font) = self.font {
                let _ = DeleteObject(font.into());
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Selected(CaptureRect),
    Cancelled,
    TimedOut,
}

/// Shared state for the whole selection interaction (all overlay windows).
struct Shared {
    monitors: Vec<MonEntry>,
    scratch: Vec<Scratch>, // parallel to hwnds
    hwnds: Vec<HWND>,
    /// Drag in progress: (monitor index, logical start relative to monitor).
    drag: Option<(usize, (f64, f64))>,
    /// Current logical drag point, monitor-relative.
    cur: (f64, f64),
    /// Last raw mouse position in monitor-local logical coordinates (used for
    /// Spacebar-drag translation deltas).
    last_mouse: (f64, f64),
    /// True after Spacebar reposition or Arrow-key nudge so `WM_LBUTTONUP`
    /// keeps the exact adjusted box instead of snapping back to raw cursor coords.
    repositioned: bool,
    /// Monitor needing a coalesced redraw after draining pending `WM_MOUSEMOVE`.
    dirty_monitor: Option<usize>,
    done: Option<Outcome>,
}

impl Shared {
    fn monitor_index_of_hwnd(&self, hwnd: HWND) -> Option<usize> {
        self.hwnds.iter().position(|&h| h == hwnd)
    }
}

fn class_name_wide() -> Vec<u16> {
    let mut v: Vec<u16> = "ClipOCRRegionOverlay".encode_utf16().collect();
    v.push(0);
    v
}

/// Extract signed (x, y) from a mouse-message LPARAM.
fn mouse_lparam(lp: LPARAM) -> (i32, i32) {
    let x = (lp.0 & 0xFFFF) as u16 as i16 as i32;
    let y = ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

/// Cancel an active overlay interaction (Esc, right-click, `WM_CLOSE`,
/// `WM_DESTROY`, or `WM_QUIT`), returning `true` when an active drag was
/// cleared and the caller must call `ReleaseCapture`.
fn cancel_overlay(shared: &mut Shared) -> bool {
    let had_drag = shared.drag.take().is_some();
    shared.dirty_monitor = None;
    if shared.done.is_none() {
        shared.done = Some(Outcome::Cancelled);
    }
    had_drag
}

/// Update drag state from a `WM_MOUSEMOVE`. When `space_down` is true, move
/// the whole selection rectangle by the cursor delta clamped to monitor bounds.
fn apply_mouse_move(shared: &mut Shared, hwnd: HWND, lparam: LPARAM, space_down: bool) {
    if let Some((idx, start)) = shared.drag {
        if shared.hwnds.get(idx).copied() == Some(hwnd) {
            let mon = shared.monitors[idx];
            let (px, py) = mouse_lparam(lparam);
            let pt = (f64::from(px) / mon.scale, f64::from(py) / mon.scale);
            if space_down {
                let dx = pt.0 - shared.last_mouse.0;
                let dy = pt.1 - shared.last_mouse.1;
                let max_w = f64::from(mon.rect.width) / mon.scale;
                let max_h = f64::from(mon.rect.height) / mon.scale;
                let (new_start, new_cur) =
                    translate_drag_clamped(start, shared.cur, dx, dy, max_w, max_h);
                shared.drag = Some((idx, new_start));
                shared.cur = new_cur;
                shared.repositioned = true;
            } else {
                shared.cur = pt;
                shared.repositioned = false;
            }
            shared.last_mouse = pt;
            // Coalesce rapid mouse moves: the pump redraws once
            // after draining the current PeekMessageW batch.
            shared.dirty_monitor = Some(idx);
        }
    }
}

/// Nudge an active selection rectangle by `(dx_px, dy_px)` physical pixels
/// (clamped to the origin monitor), returning the affected monitor index.
fn nudge_active_drag(shared: &mut Shared, dx_px: i32, dy_px: i32) -> Option<usize> {
    let (idx, start) = shared.drag?;
    let mon = *shared.monitors.get(idx)?;
    let dx = f64::from(dx_px) / mon.scale;
    let dy = f64::from(dy_px) / mon.scale;
    let max_w = f64::from(mon.rect.width) / mon.scale;
    let max_h = f64::from(mon.rect.height) / mon.scale;
    let (new_start, new_cur) = translate_drag_clamped(start, shared.cur, dx, dy, max_w, max_h);
    shared.drag = Some((idx, new_start));
    shared.cur = new_cur;
    shared.repositioned = true;
    shared.dirty_monitor = Some(idx);
    Some(idx)
}

/// Process `WM_LBUTTONUP` against `Shared`. Returns `true` when an active drag
/// finished (caller must call `ReleaseCapture`), or `false` for a stray
/// button-up when no drag is active (e.g. after `WM_CAPTURECHANGED`).
fn finish_left_button_up(shared: &mut Shared, hwnd: HWND, lparam: LPARAM) -> bool {
    if let Some((idx, start)) = shared.drag.take() {
        let mon = shared.monitors[idx];
        let was_repositioned = shared.repositioned;
        shared.repositioned = false;
        if !was_repositioned && shared.hwnds.get(idx).copied() == Some(hwnd) {
            let (px, py) = mouse_lparam(lparam);
            shared.cur = (f64::from(px) / mon.scale, f64::from(py) / mon.scale);
        }
        shared.done = Some(
            match constrained_drag(mon.rect, mon.scale, start, shared.cur) {
                Some(rect) => Outcome::Selected(rect),
                // Zero-size or fully-outside drag = plain click: cancel.
                None => Outcome::Cancelled,
            },
        );
        true
    } else {
        // Ignore stray WM_LBUTTONUP when no drag is active (for instance after
        // WM_CAPTURECHANGED cleared `shared.drag`) so the user can retry.
        false
    }
}

/// SAFETY: `RefCell<Shared>` is only touched between `select_region_inner`'s
/// setup and teardown on the same thread that runs the message pump below, so
/// the raw pointer is never shared across threads and `GWLP_USERDATA` is
/// cleared on every HWND via `OverlayCleanupGuard` before `DestroyWindow` and
/// before `Shared` is dropped (including on panic/unwind). Every `RefCell`
/// borrow is dropped BEFORE calling any Win32 API that can synchronously
/// reenter this wndproc (`SetCapture`, `ReleaseCapture`,
/// `UpdateLayeredWindow`, `DefWindowProcW`, etc.).
unsafe extern "system" fn overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: USERDATA is set/cleared on this thread only (see above).
    let shared_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<Shared>;
    // SAFETY: non-null pointer points to the stack-pinned `RefCell<Shared>`
    // in `select_region_inner` for the duration of the pump.
    let Some(shared_cell) = (unsafe { shared_ptr.as_ref() }) else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        WM_SETCURSOR => {
            // SAFETY: load-only cursor resource; a failed load falls back
            // to the default cursor rather than aborting the selection.
            if let Ok(cross) = unsafe { LoadCursorW(None, IDC_CROSS) } {
                unsafe { SetCursor(Some(cross)) };
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let idx = {
                let Ok(mut shared) = shared_cell.try_borrow_mut() else {
                    return LRESULT(0);
                };
                let Some(idx) = shared.monitor_index_of_hwnd(hwnd) else {
                    return LRESULT(0);
                };
                let scale = shared.monitors[idx].scale;
                let (px, py) = mouse_lparam(lparam);
                let pt = (f64::from(px) / scale, f64::from(py) / scale);
                shared.drag = Some((idx, pt));
                shared.cur = pt;
                shared.last_mouse = pt;
                shared.repositioned = false;
                shared.dirty_monitor = None;
                idx
            };
            // SAFETY: this window belongs to our thread; borrow dropped above
            // in case SetCapture synchronously sends WM_CAPTURECHANGED.
            unsafe { SetCapture(hwnd) };
            redraw(shared_cell, idx);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let space_down = is_vkey_down(VK_SPACE);
            if let Ok(mut shared) = shared_cell.try_borrow_mut() {
                apply_mouse_move(&mut shared, hwnd, lparam, space_down);
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            // Capture was stolen externally mid-drag (e.g. Alt+Tab, UAC,
            // toast): abort the active drag and restore the plain dim layer so
            // subsequent cursor moves on other monitors cannot corrupt it.
            let redraw_idx = {
                let Ok(mut shared) = shared_cell.try_borrow_mut() else {
                    return LRESULT(0);
                };
                match shared.drag {
                    Some((idx, _)) if shared.hwnds.get(idx).copied() == Some(hwnd) => {
                        shared.drag = None;
                        shared.dirty_monitor = None;
                        Some(idx)
                    }
                    _ => None,
                }
            };
            if let Some(idx) = redraw_idx {
                redraw(shared_cell, idx);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let had_drag = {
                let Ok(mut shared) = shared_cell.try_borrow_mut() else {
                    return LRESULT(0);
                };
                finish_left_button_up(&mut shared, hwnd, lparam)
            };
            if had_drag {
                // SAFETY: paired with SetCapture on button-down; borrow
                // dropped above because ReleaseCapture synchronously sends
                // WM_CAPTURECHANGED back to this wndproc.
                let _ = unsafe { ReleaseCapture() };
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let had_drag = {
                let Ok(mut shared) = shared_cell.try_borrow_mut() else {
                    return LRESULT(0);
                };
                cancel_overlay(&mut shared)
            };
            if had_drag {
                let _ = unsafe { ReleaseCapture() };
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_ESCAPE.0 {
                let had_drag = {
                    let Ok(mut shared) = shared_cell.try_borrow_mut() else {
                        return LRESULT(0);
                    };
                    cancel_overlay(&mut shared)
                };
                if had_drag {
                    let _ = unsafe { ReleaseCapture() };
                }
            } else if vk == VK_LEFT.0 || vk == VK_RIGHT.0 || vk == VK_UP.0 || vk == VK_DOWN.0 {
                let step = if is_vkey_down(VK_SHIFT) { 10 } else { 1 };
                let (dx, dy) = if vk == VK_LEFT.0 {
                    (-step, 0)
                } else if vk == VK_RIGHT.0 {
                    (step, 0)
                } else if vk == VK_UP.0 {
                    (0, -step)
                } else {
                    (0, step)
                };
                let nudged = {
                    let Ok(mut shared) = shared_cell.try_borrow_mut() else {
                        return LRESULT(0);
                    };
                    nudge_active_drag(&mut shared, dx, dy)
                };
                if let Some(idx) = nudged {
                    redraw(shared_cell, idx);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            // Alt+F4 / external close (`WM_CLOSE`) must cancel and let
            // `overlay_guard.teardown()` destroy all HWNDs cleanly, rather
            // than letting `DefWindowProcW` destroy one overlay while the
            // modal pump stays wedged until `OVERLAY_SELECT_TIMEOUT`.
            // `WM_DESTROY` is a defensive fallback if an HWND is destroyed
            // externally while the pump is active (normal teardown clears
            // GWLP_USERDATA before DestroyWindow, so it never enters here).
            let had_drag = {
                let Ok(mut shared) = shared_cell.try_borrow_mut() else {
                    return LRESULT(0);
                };
                cancel_overlay(&mut shared)
            };
            if had_drag {
                let _ = unsafe { ReleaseCapture() };
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Redraw `idx`'s overlay from the drag state and push changed pixels to the screen.
fn redraw(shared_cell: &RefCell<Shared>, idx: usize) {
    let target = {
        let Ok(mut shared) = shared_cell.try_borrow_mut() else {
            return;
        };
        let Some(&mon) = shared.monitors.get(idx) else {
            return;
        };
        let Some(&hwnd) = shared.hwnds.get(idx) else {
            return;
        };
        let sel: Option<(i32, i32, i32, i32)> = match shared.drag {
            Some((di, start)) if di == idx => {
                constrained_drag(mon.rect, mon.scale, start, shared.cur).map(|r| {
                    (
                        r.x - mon.rect.x,
                        r.y - mon.rect.y,
                        r.width as i32,
                        r.height as i32,
                    )
                })
            }
            // No drag (initial dim frame) or drag on another monitor.
            _ => None,
        };
        let Some(scratch) = shared.scratch.get_mut(idx) else {
            return;
        };
        let Some(dirty_rect) = draw_layer(scratch, mon.scale, sel) else {
            return; // clamped selection unchanged: skip DWM upload
        };
        (hwnd, mon.rect, scratch.mem_dc, dirty_rect)
    }; // Drop RefMut before calling UpdateLayeredWindow / Indirect.
    let (hwnd, rect, mem_dc, dirty_rect) = target;
    let dst_pt = POINT {
        x: rect.x,
        y: rect.y,
    };
    let wnd_size = SIZE {
        cx: rect.width as i32,
        cy: rect.height as i32,
    };
    let src_pt = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    if let Some(dirty) = dirty_rect {
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: HDC::default(),
            pptDst: &dst_pt,
            psize: &wnd_size,
            hdcSrc: mem_dc,
            pptSrc: &src_pt,
            crKey: COLORREF(0),
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: &dirty,
        };
        // SAFETY: window + DC owned by this thread and live until teardown;
        // all pointers in `info` remain valid for the duration of the call.
        if unsafe { UpdateLayeredWindowIndirect(hwnd, &info) }.as_bool() {
            return;
        }
    }
    // Full initial paint (or fallback if UpdateLayeredWindowIndirect failed).
    // SAFETY: window + DC owned by this thread and live until teardown;
    // ULW_ALPHA pushes per-pixel alpha from the DIB (position/size fixed at
    // creation).
    let _ = unsafe {
        UpdateLayeredWindow(
            hwnd,
            None,
            Some(&dst_pt),
            Some(&wnd_size),
            Some(mem_dc),
            Some(&src_pt),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
    };
}

fn fill_rect(px: &mut [[u8; 4]], stride: usize, r: PixelRect, color: [u8; 4]) {
    for y in r.y0..r.y1 {
        let row = &mut px[y * stride..(y + 1) * stride];
        row[r.x0..r.x1].fill(color);
    }
}

fn copy_rect(dst: &mut [[u8; 4]], src: &[[u8; 4]], stride: usize, r: PixelRect) {
    for y in r.y0..r.y1 {
        let row_off = y * stride;
        dst[row_off + r.x0..row_off + r.x1].copy_from_slice(&src[row_off + r.x0..row_off + r.x1]);
    }
}

/// Paint the DIB incrementally: dim on first paint, restore only the previous
/// selection + readout rects on updates, then punch the transparent hole,
/// accent border, and DPI-scaled clipped `W × H` readout box.
///
/// Returns `None` when the clamped selection is unchanged (caller can skip
/// DWM upload), `Some(None)` on the initial full-surface paint, or
/// `Some(Some(dirty_rect))` for an incremental `UpdateLayeredWindowIndirect`.
fn draw_layer(
    scratch: &mut Scratch,
    scale: f64,
    sel: Option<(i32, i32, i32, i32)>,
) -> Option<Option<RECT>> {
    let dc = scratch.mem_dc;
    let mon_w = scratch.w;
    let mon_h = scratch.h;
    let w = scratch.w as usize;

    let full_paint = !scratch.initialized;
    if !full_paint && scratch.last_sel == sel {
        return None;
    }

    let prev_sel_rect = scratch.prev_sel_rect.take();
    let prev_readout_rect = scratch.prev_readout_rect.take();
    let mut dirty = union_opt(prev_sel_rect, prev_readout_rect);
    scratch.initialized = true;
    scratch.last_sel = sel;

    // Pre-measure readout label via GDI BEFORE taking any `&mut` pixel borrow
    // so no Rust slice borrow is ever live across a GDI call.
    let valid_sel = sel.and_then(|(sx, sy, sw, sh)| {
        if sw <= 0 || sh <= 0 {
            return None;
        }
        let x0 = sx.max(0) as usize;
        let x1 = (sx + sw).min(mon_w).max(0) as usize;
        let y0 = sy.max(0) as usize;
        let y1 = (sy + sh).min(mon_h).max(0) as usize;
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let label = format!("{sw} × {sh}");
        let wide_chars: Vec<u16> = label.encode_utf16().collect();
        let mut text_size = SIZE::default();
        // SAFETY: our scratch DC with DPI-scaled font already selected.
        let measured = unsafe { GetTextExtentPoint32W(dc, &wide_chars, &mut text_size) }.as_bool();
        let pad_x = (8.0 * scale).round().max(6.0) as i32;
        let pad_y = (4.0 * scale).round().max(3.0) as i32;
        let margin = (4.0 * scale).round().max(4.0) as i32;
        let offset = (8.0 * scale).round().max(6.0) as i32;
        let text_w = if measured && text_size.cx > 0 {
            text_size.cx
        } else {
            estimate_text_w(&label, scale)
        };
        let text_h = if measured && text_size.cy > 0 {
            text_size.cy
        } else {
            (16.0 * scale).round().max(12.0) as i32
        };
        let box_w = text_w + pad_x * 2;
        let box_h = text_h + pad_y * 2;
        let bx = (sx + sw + offset).min(mon_w - box_w - margin).max(margin);
        let by = (sy + sh + offset).min(mon_h - box_h - margin).max(margin);
        let bx0 = bx.max(0) as usize;
        let bx1 = (bx + box_w).min(mon_w).max(0) as usize;
        let by0 = by.max(0) as usize;
        let by1 = (by + box_h).min(mon_h).max(0) as usize;
        let readout_rect = (bx1 > bx0 && by1 > by0).then_some(PixelRect {
            x0: bx0,
            y0: by0,
            x1: bx1,
            y1: by1,
        });
        Some((
            PixelRect { x0, y0, x1, y1 },
            readout_rect,
            wide_chars,
            pad_x,
            pad_y,
        ))
    });

    let text_draw = {
        let (px, frozen) = scratch.pixels_and_frozen();
        if full_paint {
            // Initial dim fill across the whole monitor DIB (frozen dimmed
            // frame when pre-captured, else translucent dim).
            if let Some((_, dimmed)) = frozen {
                px.copy_from_slice(dimmed);
            } else {
                px.fill([0, 0, 0, DIM_ALPHA]);
            }
        } else {
            // Incremental update: restore only previously modified regions.
            if let Some(r) = prev_sel_rect {
                if let Some((_, dimmed)) = frozen {
                    copy_rect(px, dimmed, w, r);
                } else {
                    fill_rect(px, w, r, [0, 0, 0, DIM_ALPHA]);
                }
            }
            if let Some(r) = prev_readout_rect {
                if let Some((_, dimmed)) = frozen {
                    copy_rect(px, dimmed, w, r);
                } else {
                    fill_rect(px, w, r, [0, 0, 0, DIM_ALPHA]);
                }
            }
        }

        if let Some((sel_rect, readout_rect, wide_chars, pad_x, pad_y)) = valid_sel {
            // Selection interior: bright frozen pixels when frozen, else transparent hole.
            if let Some((bright, _)) = frozen {
                copy_rect(px, bright, w, sel_rect);
            } else {
                fill_rect(px, w, sel_rect, [0, 0, 0, 0]);
            }
            // Opaque accent border strips strictly clamped inside `sel_rect`
            // so restoring `prev_sel_rect` always erases 100% of border pixels.
            let b = border_px(scale) as usize;
            let strips = [
                PixelRect {
                    x0: sel_rect.x0,
                    y0: sel_rect.y0,
                    x1: sel_rect.x1,
                    y1: (sel_rect.y0 + b).min(sel_rect.y1),
                },
                PixelRect {
                    x0: sel_rect.x0,
                    y0: sel_rect.y1.saturating_sub(b).max(sel_rect.y0),
                    x1: sel_rect.x1,
                    y1: sel_rect.y1,
                },
                PixelRect {
                    x0: sel_rect.x0,
                    y0: sel_rect.y0,
                    x1: (sel_rect.x0 + b).min(sel_rect.x1),
                    y1: sel_rect.y1,
                },
                PixelRect {
                    x0: sel_rect.x1.saturating_sub(b).max(sel_rect.x0),
                    y0: sel_rect.y0,
                    x1: sel_rect.x1,
                    y1: sel_rect.y1,
                },
            ];
            for strip in strips {
                if strip.x1 > strip.x0 && strip.y1 > strip.y0 {
                    fill_rect(px, w, strip, ACCENT);
                }
            }
            if let Some(rr) = readout_rect {
                fill_rect(px, w, rr, READOUT_BG);
            }
            Some((sel_rect, readout_rect, wide_chars, pad_x, pad_y))
        } else {
            None
        }
    }; // End `&mut` pixel borrow BEFORE GDI writes to the DIB via `dc`.

    if let Some((sel_rect, readout_rect, mut wide, pad_x, pad_y)) = text_draw {
        scratch.prev_sel_rect = Some(sel_rect);
        scratch.prev_readout_rect = readout_rect;
        dirty = union_opt(dirty, Some(sel_rect));
        dirty = union_opt(dirty, readout_rect);

        if let Some(rr) = readout_rect {
            let char_count = wide.len() as u32;
            wide.push(0); // NUL-terminate for PCWSTR
            let clip = rr.to_win32_rect();
            // SAFETY: DC is our scratch DC with our DIB & font selected, no
            // Rust slice borrow of DIB pixels is live, and ETO_CLIPPED bounds
            // every glyph strictly inside `rr`.
            unsafe {
                let _ = SetBkMode(dc, TRANSPARENT);
                let _ = SetTextColor(dc, bgra_to_colorref(ACCENT));
                let _ = ExtTextOutW(
                    dc,
                    rr.x0 as i32 + pad_x,
                    rr.y0 as i32 + pad_y,
                    ETO_CLIPPED,
                    Some(&clip),
                    PCWSTR(wide.as_ptr()),
                    char_count,
                    None,
                );
                let _ = GdiFlush();
            }
            let px = scratch.pixels();
            for y in rr.y0..rr.y1 {
                for x in rr.x0..rr.x1 {
                    px[y * w + x][3] = 255;
                }
            }
        }
    }

    if full_paint {
        Some(None)
    } else {
        dirty.map(|r| Some(r.to_win32_rect()))
    }
}

/// Fallback label width when `GetTextExtentPoint32W` is unavailable.
fn estimate_text_w(s: &str, scale: f64) -> i32 {
    (8.0 * scale * s.chars().count() as f64).round() as i32
}

/// Enumerate physical monitor rects via `EnumDisplayMonitors` +
/// `GetMonitorInfoW`. Rects are desktop PHYSICAL pixels and may have
/// negative origins.
pub fn enumerate_monitors() -> Result<Vec<(HMONITOR, CaptureRect)>, Failure> {
    extern "system" fn enum_proc(hmon: HMONITOR, _: HDC, rect: *mut RECT, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam is the Vec pointer we passed; rect is the caller's.
        let out = unsafe { &mut *(lparam.0 as *mut Vec<(HMONITOR, CaptureRect)>) };
        let r = unsafe { *rect };
        out.push((
            hmon,
            CaptureRect {
                x: r.left,
                y: r.top,
                width: (r.right - r.left).max(0) as u32,
                height: (r.bottom - r.top).max(0) as u32,
            },
        ));
        BOOL(1)
    }
    let mut out: Vec<(HMONITOR, CaptureRect)> = Vec::new();
    // SAFETY: callback + lparam point at our Vec for the call's duration.
    let ok = unsafe {
        windows::Win32::Graphics::Gdi::EnumDisplayMonitors(
            None,
            None,
            Some(enum_proc),
            LPARAM(&mut out as *mut _ as isize),
        )
    };
    if !ok.as_bool() || out.is_empty() {
        return Err(Failure::Capture);
    }
    Ok(out)
}

fn monitor_scale(hmon: HMONITOR) -> f64 {
    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    // SAFETY: out-params are valid; hmon from enumeration.
    let ok = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    if ok.is_ok() && dpi_x > 0 {
        f64::from(dpi_x) / 96.0
    } else {
        1.0 // pre-1607 fallback: treat as 100%
    }
}

/// The Win32 region selector: implements the geometry.rs platform seam.
pub struct Win32RegionSelector;

/// Outcome of the one-per-process overlay class registration.
static CLASS_REGISTERED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Register the overlay window class exactly once per process (B1).
///
/// `RegisterClassW` fails with `ERROR_CLASS_ALREADY_EXISTS` (atom 0) when
/// the same class name is registered a second time with the same HINSTANCE
/// — in a tray resident the second capture would therefore always fail.
/// The OnceLock makes registration idempotent: the first call registers,
/// every later call returns the cached outcome. A genuinely failed FIRST
/// registration stays a failure (nothing is retried); the class is never
/// unregistered, so it cannot be torn down under live windows.
fn ensure_overlay_class(hinstance: windows::Win32::Foundation::HMODULE) -> bool {
    *CLASS_REGISTERED.get_or_init(|| {
        let cname = class_name_wide();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(overlay_wndproc),
            hInstance: HINSTANCE(hinstance.0),
            lpszClassName: PCWSTR(cname.as_ptr()),
            ..Default::default()
        };
        // SAFETY: wc is fully initialised above; single registration.
        let atom = unsafe { RegisterClassW(&wc) };
        atom != 0
    })
}

impl Win32RegionSelector {
    /// Show per-monitor overlays and run the modal drag interaction.
    /// Returns `Ok(Some(rect))` in desktop physical pixels, `Ok(None)` on
    /// cancel (Esc / right-click / click without drag), `Err(Timeout)` when
    /// [`OVERLAY_SELECT_TIMEOUT`] elapses. Synchronous by design: it pumps
    /// messages; callers run it on a blocking thread, matching the existing
    /// picker flow.
    pub fn select_region(&self) -> Result<Option<CaptureRect>, Failure> {
        let result = self.select_region_with_dpi(None)?;
        match result {
            Some((rect, region)) => {
                if !region.excluded_from_capture {
                    std::thread::sleep(crate::capture::OVERLAY_HIDE_GRACE);
                }
                Ok(Some(rect))
            }
            None => Ok(None),
        }
    }

    /// Run the per-monitor selection under `PER_MONITOR_AWARE_V2` and return
    /// the matched `HMONITOR`, already-validated monitor-local physical crop
    /// rect, and whether every overlay window was excluded from capture via
    /// `WDA_EXCLUDEFROMCAPTURE`. Does NOT sleep `OVERLAY_HIDE_GRACE` — callers
    /// decide between `DwmFlush()` and `OVERLAY_HIDE_GRACE` based on
    /// `excluded_from_capture`.
    pub fn select_region_on_monitor(&self) -> Result<Option<SelectedMonitorRegion>, CaptureError> {
        self.select_region_on_monitor_with_frozen(None)
    }

    /// Like [`Self::select_region_on_monitor`], optionally displaying
    /// pre-captured per-monitor frozen frames and cropping directly from RAM
    /// (dropping all frozen frames immediately on completion, cancel, or error).
    pub fn select_region_on_monitor_with_frozen(
        &self,
        frozen: Option<Vec<FrozenMonitorFrame>>,
    ) -> Result<Option<SelectedMonitorRegion>, CaptureError> {
        match self.select_region_with_dpi(frozen) {
            Ok(Some((_, region))) => Ok(Some(region)),
            Ok(None) => Ok(None),
            Err(e) => Err(CaptureError::Failed(e)),
        }
    }

    fn select_region_with_dpi(
        &self,
        frozen: Option<Vec<FrozenMonitorFrame>>,
    ) -> Result<Option<(CaptureRect, SelectedMonitorRegion)>, Failure> {
        // Force physical-pixel coordinates on this thread for the whole
        // interaction, regardless of the host process's DPI awareness.
        // RAII guard restores the previous context on every exit / unwind.
        let _dpi_guard = DpiContextGuard::enter_per_monitor_v2();
        self.select_region_inner(frozen)
    }

    fn select_region_inner(
        &self,
        frozen: Option<Vec<FrozenMonitorFrame>>,
    ) -> Result<Option<(CaptureRect, SelectedMonitorRegion)>, Failure> {
        let monitors: Vec<MonEntry> = enumerate_monitors()?
            .into_iter()
            .map(|(hmon, rect)| MonEntry {
                hmon,
                rect,
                scale: monitor_scale(hmon),
            })
            .collect();

        // Align optional pre-captured frozen frames with enumerated monitors.
        // Only enable frozen mode when EVERY monitor has a matching frame so
        // multi-monitor dimming stays visually consistent; otherwise drop all
        // pre-captured frames immediately and fall back to live overlay + WGC.
        let mut mon_frozen: Vec<Option<FrozenMonitorFrame>> =
            (0..monitors.len()).map(|_| None).collect();
        let mut mon_layers: Vec<Option<FrozenBgraLayers>> =
            (0..monitors.len()).map(|_| None).collect();
        if let Some(frames) = frozen {
            let mut matched = 0usize;
            for frame in frames {
                if let Some((idx, mon)) = monitors
                    .iter()
                    .enumerate()
                    .find(|(_, m)| m.hmon == frame.monitor)
                {
                    if mon_frozen[idx].is_none()
                        && frame.width == mon.rect.width
                        && frame.height == mon.rect.height
                    {
                        if let Some(layers) = rgba_to_frozen_bgra_layers(
                            frame.width,
                            frame.height,
                            &frame.rgba,
                            DIM_ALPHA,
                        ) {
                            mon_frozen[idx] = Some(frame);
                            mon_layers[idx] = Some(layers);
                            matched += 1;
                        }
                    }
                }
            }
            if matched != monitors.len() {
                mon_frozen.iter_mut().for_each(|slot| *slot = None);
                mon_layers.iter_mut().for_each(|slot| *slot = None);
            }
        }

        // SAFETY: module handle of our own process.
        let hinstance =
            // SAFETY: module handle of our own process.
            unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None) }
            .map_err(|_| Failure::Capture)?;
        // B1: idempotent, once-per-process registration (see
        // ensure_overlay_class). A bare RegisterClassW here used to return
        // atom 0 with ERROR_CLASS_ALREADY_EXISTS on the SECOND capture in
        // the resident — every capture after the first failed.
        if !ensure_overlay_class(hinstance) {
            return Err(Failure::Capture);
        }
        let cname = class_name_wide();

        let monitor_count = monitors.len();
        let shared = RefCell::new(Shared {
            monitors,
            scratch: Vec::new(),
            hwnds: Vec::new(),
            drag: None,
            cur: (0.0, 0.0),
            last_mouse: (0.0, 0.0),
            repositioned: false,
            dirty_monitor: None,
            done: None,
        });
        let shared_ptr = &shared as *const RefCell<Shared> as isize;
        // Declared AFTER `shared` so Rust's reverse drop order guarantees
        // GWLP_USERDATA is cleared and every overlay HWND is destroyed BEFORE
        // `shared` drops on any normal return, error return, or panic unwind.
        let overlay_guard = OverlayCleanupGuard(&shared);

        // One topmost layered tool window per monitor + its render scratch.
        // RAII guard ensures ReleaseDC runs even if setup fails mid-loop.
        let mut excluded_from_capture = true;
        let screen_dc = ScreenDcGuard::acquire();
        if screen_dc.0.is_invalid() {
            return Err(Failure::Capture);
        }
        for (idx, layer_slot) in mon_layers.iter_mut().enumerate().take(monitor_count) {
            let mon = shared.borrow().monitors[idx];
            let (mon_w, mon_h) = valid_monitor_dimensions(mon.rect).ok_or(Failure::Capture)?;
            // Allocate render scratch BEFORE creating the window; fail fast
            // with Failure::Capture instead of entering an invisible 120 s
            // modal pump if GDI allocation fails.
            // SAFETY: screen DC validated above; monitor dimensions > 0.
            let scratch =
                unsafe { Scratch::new(screen_dc.0, mon_w, mon_h, mon.scale, layer_slot.take()) }
                    .ok_or(Failure::Capture)?;
            // SAFETY: class registered above; ex-style/tool/topmost keeps
            // the overlay off the taskbar and above normal windows.
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    PCWSTR(cname.as_ptr()),
                    None,
                    WS_POPUP,
                    mon.rect.x,
                    mon.rect.y,
                    mon_w,
                    mon_h,
                    None,
                    None,
                    Some(HINSTANCE(hinstance.0)),
                    None,
                )
            }
            .map_err(|_| Failure::Capture)?;
            // Register immediately upon creation — BEFORE SetWindowLongPtrW —
            // so OverlayCleanupGuard clears GWLP_USERDATA and destroys every
            // created HWND on any subsequent error or panic/unwind.
            {
                let mut s = shared.borrow_mut();
                s.hwnds.push(hwnd);
                s.scratch.push(scratch);
            }
            // SAFETY: our window, this thread; borrow dropped above. Exclude
            // from WGC capture (Windows 10 2004+) so capture.rs can skip the
            // 250 ms hide grace.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, shared_ptr);
                if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_err() {
                    excluded_from_capture = false;
                }
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                let _ = ShowWindow(
                    hwnd,
                    windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE,
                );
            }
        }
        drop(screen_dc);

        // Initial dim frame on every overlay.
        let hwnd_count = shared.borrow().hwnds.len();
        for idx in 0..hwnd_count {
            redraw(&shared, idx);
        }
        // Raise the first overlay so Esc has a shot at reaching us (best
        // effort: foreground activation may be denied; right-click always
        // cancels).
        let first_hwnd = shared.borrow().hwnds.first().copied();
        if let Some(first) = first_hwnd {
            // SAFETY: our window; no borrow held across Win32 call.
            let _ = unsafe { SetForegroundWindow(first) };
        }

        // Message pump, bounded by the deadline. MsgWait + Peek avoids both
        // a busy loop and the GetMessage-cannot-be-unblocked problem.
        // Also poll GetAsyncKeyState(VK_ESCAPE) so Esc reliably cancels even
        // when Windows refuses SetForegroundWindow, and poll arrow keys when
        // unfocused for 1 px / Shift+10 px nudging.
        let deadline = Instant::now() + OVERLAY_SELECT_TIMEOUT;
        let mut msg = MSG::default();
        let mut esc_was_down = is_vkey_down(VK_ESCAPE);
        let mut prev_arrows = [
            is_vkey_down(VK_LEFT),
            is_vkey_down(VK_RIGHT),
            is_vkey_down(VK_UP),
            is_vkey_down(VK_DOWN),
        ];
        while shared.borrow().done.is_none() {
            if Instant::now() >= deadline {
                shared.borrow_mut().done = Some(Outcome::TimedOut);
                break;
            }
            // SAFETY: no handles; wake on any input for this thread, or every
            // 25 ms to service async Escape / unfocused arrow-key polling.
            unsafe {
                MsgWaitForMultipleObjectsEx(Some(&[]), 25, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
            // SAFETY: msg buffer valid for the call.
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                if msg.message == WM_QUIT {
                    let had_drag = {
                        let mut s = shared.borrow_mut();
                        cancel_overlay(&mut s)
                    };
                    if had_drag {
                        let _ = unsafe { ReleaseCapture() };
                    }
                    break;
                }
                // SAFETY: standard translate/dispatch of a removed message;
                // no RefCell borrow is held during DispatchMessageW.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if shared.borrow().done.is_some() {
                    break;
                }
            }
            if shared.borrow().done.is_none() {
                let esc_now = is_vkey_down(VK_ESCAPE);
                if esc_now && !esc_was_down {
                    let had_drag = {
                        let mut s = shared.borrow_mut();
                        cancel_overlay(&mut s)
                    };
                    if had_drag {
                        let _ = unsafe { ReleaseCapture() };
                    }
                    break;
                }
                esc_was_down = esc_now;

                // SAFETY: read-only query for foreground HWND.
                let fg = unsafe { GetForegroundWindow() };
                let overlay_focused = shared.borrow().hwnds.contains(&fg);
                let cur_arrows = [
                    is_vkey_down(VK_LEFT),
                    is_vkey_down(VK_RIGHT),
                    is_vkey_down(VK_UP),
                    is_vkey_down(VK_DOWN),
                ];
                if !overlay_focused {
                    let step = if is_vkey_down(VK_SHIFT) { 10 } else { 1 };
                    let deltas = [(-step, 0), (step, 0), (0, -step), (0, step)];
                    for (i, &(dx, dy)) in deltas.iter().enumerate() {
                        if cur_arrows[i] && !prev_arrows[i] {
                            let mut s = shared.borrow_mut();
                            let _ = nudge_active_drag(&mut s, dx, dy);
                        }
                    }
                }
                prev_arrows = cur_arrows;

                let dirty = shared.borrow_mut().dirty_monitor.take();
                if let Some(idx) = dirty {
                    redraw(&shared, idx);
                }
            }
        }

        // Result BEFORE dropping Shared.
        let outcome = shared.borrow_mut().done.take();

        // Clear USERDATA on every overlay, destroy it, and pump until the
        // destroys settle, so no overlay pixel can land in the capture.
        let hwnds = overlay_guard.teardown();
        pump_until_settled(&hwnds, &mut msg);
        // Immediately drop per-monitor DIBs and frozen BGRA backing layers.
        shared.borrow_mut().scratch.clear();

        let result = match outcome {
            Some(Outcome::Selected(rect)) => {
                // Defensive double-check against the tested pure mapping: a
                // clamped selection must be fully inside one monitor. Fail
                // loudly rather than crop a wrong region.
                let s = shared.borrow();
                let rects: Vec<CaptureRect> = s.monitors.iter().map(|m| m.rect).collect();
                let (idx, local) = monitor_local_crop(&rects, rect).ok_or(Failure::Capture)?;
                let frozen_crop = mon_frozen
                    .get_mut(idx)
                    .and_then(Option::take)
                    .and_then(|f| {
                        crop_rgba_opaque(f.width, f.height, &f.rgba, local).map(|pixels| {
                            CapturedImage::Rgba {
                                width: local.width,
                                height: local.height,
                                pixels,
                            }
                        })
                    });
                Ok(Some((
                    rect,
                    SelectedMonitorRegion {
                        monitor: s.monitors[idx].hmon,
                        monitor_rect: s.monitors[idx].rect,
                        local,
                        excluded_from_capture,
                        frozen_crop,
                    },
                )))
            }
            Some(Outcome::Cancelled) => Ok(None),
            Some(Outcome::TimedOut) | None => Err(Failure::Timeout),
        };
        drop(mon_frozen);
        result
    }
}

/// Clear USERDATA on every overlay window, release any active capture, and
/// destroy every HWND (shared by normal teardown and `OverlayCleanupGuard` on
/// error/unwind). Must run BEFORE `Shared` goes out of scope: USERDATA is
/// cleared on EVERY window BEFORE `ReleaseCapture` / `DestroyWindow` so
/// synchronous `WM_CAPTURECHANGED` / `WM_DESTROY` / `WM_NCDESTROY` callbacks
/// never touch `Shared`.
fn destroy_overlays_with(
    shared_cell: &RefCell<Shared>,
    mut clear_userdata: impl FnMut(HWND),
    mut release_capture: impl FnMut(),
    mut destroy_window: impl FnMut(HWND),
) -> Vec<HWND> {
    let (hwnds, had_drag) = {
        let mut s = shared_cell.borrow_mut();
        (std::mem::take(&mut s.hwnds), s.drag.take().is_some())
    };
    for &hwnd in &hwnds {
        clear_userdata(hwnd);
    }
    if had_drag {
        release_capture();
    }
    for &hwnd in &hwnds {
        destroy_window(hwnd);
    }
    hwnds
}

fn destroy_overlays(shared_cell: &RefCell<Shared>) -> Vec<HWND> {
    destroy_overlays_with(
        shared_cell,
        |hwnd| {
            // SAFETY: our window on this thread; no RefCell borrow is held.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
        },
        || {
            // SAFETY: paired with SetCapture; USERDATA already cleared.
            let _ = unsafe { ReleaseCapture() };
        },
        |hwnd| {
            // SAFETY: our window on this thread; USERDATA already cleared.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        },
    )
}

/// Drain the message queue until the overlay destroys have settled: exit
/// EARLY once nothing is pending and every overlay HWND is gone (two
/// consecutive quiet polls), capped at 1 s so a wedged queue cannot hang
/// the capture. Without the early exit every capture paid the full second.
fn pump_until_settled(hwnds: &[HWND], msg: &mut MSG) {
    let settle_by = Instant::now() + std::time::Duration::from_secs(1);
    let mut quiet_polls = 0u32;
    while Instant::now() < settle_by {
        let mut drained = false;
        // SAFETY: msg buffer valid.
        while unsafe { PeekMessageW(msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            // SAFETY: standard translate/dispatch.
            unsafe {
                let _ = TranslateMessage(msg);
                DispatchMessageW(msg);
            }
            drained = true;
        }
        // SAFETY: read-only window-liveness query.
        let any_alive = hwnds.iter().any(|h| {
            unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(*h)) }.as_bool()
        });
        if drained || any_alive {
            quiet_polls = 0;
        } else {
            quiet_polls += 1;
            if quiet_polls >= 2 {
                break; // destroys settled; do not burn the remaining budget
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[async_trait::async_trait]
impl crate::geometry::OverlaySelector for Win32RegionSelector {
    /// Async seam (see geometry.rs). The Windows capture path calls the
    /// concrete [`Win32RegionSelector::select_region`] from a blocking
    /// thread; this impl keeps the trait wired for async callers.
    async fn select(&self, monitors: &[CaptureRect]) -> Result<Option<CaptureRect>, Failure> {
        let _ = monitors; // re-enumerated inside for HMONITOR identity/DPI
        tokio::task::spawn_blocking(|| Win32RegionSelector.select_region())
            .await
            .map_err(|_| Failure::Capture)?
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    /// B1 regression: a second capture in the same process used to fail at
    /// `RegisterClassW` with `ERROR_CLASS_ALREADY_EXISTS` (atom 0 →
    /// `Failure::Capture` → exit 6). Registration must be idempotent per
    /// process. No window is created — this only exercises the
    /// registration helper, so it runs headlessly on the Windows CI job.
    #[test]
    fn overlay_class_registration_is_idempotent_per_process() {
        let hinstance = unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None) }
            .expect("module handle");
        assert!(
            ensure_overlay_class(hinstance),
            "first registration must succeed"
        );
        assert!(
            ensure_overlay_class(hinstance),
            "second registration in the same process must succeed (B1)"
        );
    }

    #[test]
    fn bgra_to_colorref_preserves_rgb_channels() {
        // ACCENT is #00FF41 (R=0x00, G=0xFF, B=0x41); COLORREF is 0x00BBGGRR.
        assert_eq!(bgra_to_colorref(ACCENT), COLORREF(0x0041_FF00));
        // Pure red in BGRA is [0x00, 0x00, 0xFF, 0xFF] -> COLORREF 0x0000_00FF.
        assert_eq!(
            bgra_to_colorref([0x00, 0x00, 0xFF, 0xFF]),
            COLORREF(0x0000_00FF)
        );
    }

    #[test]
    fn pixel_rect_union_covers_both_regions() {
        let a = PixelRect {
            x0: 10,
            y0: 20,
            x1: 50,
            y1: 60,
        };
        let b = PixelRect {
            x0: 40,
            y0: 5,
            x1: 120,
            y1: 45,
        };
        assert_eq!(
            union_opt(Some(a), Some(b)),
            Some(PixelRect {
                x0: 10,
                y0: 5,
                x1: 120,
                y1: 60,
            })
        );
        assert_eq!(union_opt(None, Some(b)), Some(b));
        assert_eq!(union_opt(Some(a), None), Some(a));
        assert_eq!(union_opt(None, None), None);
    }

    #[test]
    fn valid_monitor_dimensions_rejects_zero_and_overflow() {
        assert_eq!(
            valid_monitor_dimensions(CaptureRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }),
            Some((1920, 1080))
        );
        assert_eq!(
            valid_monitor_dimensions(CaptureRect {
                x: 0,
                y: 0,
                width: 0,
                height: 1080,
            }),
            None
        );
        assert_eq!(
            valid_monitor_dimensions(CaptureRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 0,
            }),
            None
        );
        assert_eq!(
            valid_monitor_dimensions(CaptureRect {
                x: 0,
                y: 0,
                width: u32::MAX,
                height: 100,
            }),
            None
        );
    }

    #[test]
    fn stray_lbuttonup_without_active_drag_is_ignored() {
        let hwnd = HWND(std::ptr::without_provenance_mut(0x1234));
        let mon = MonEntry {
            hmon: HMONITOR(std::ptr::without_provenance_mut(0x5678)),
            rect: CaptureRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            scale: 1.0,
        };
        let mut shared = Shared {
            monitors: vec![mon],
            scratch: Vec::new(),
            hwnds: vec![hwnd],
            drag: None,
            cur: (0.0, 0.0),
            last_mouse: (0.0, 0.0),
            repositioned: false,
            dirty_monitor: None,
            done: None,
        };
        // No active drag (e.g. after WM_CAPTURECHANGED): WM_LBUTTONUP must NOT cancel.
        let lp = LPARAM(((50i32 as u16 as usize) | ((60i32 as u16 as usize) << 16)) as isize);
        assert!(!finish_left_button_up(&mut shared, hwnd, lp));
        assert_eq!(shared.done, None);

        // Active zero-size click cancels cleanly and requests ReleaseCapture.
        shared.drag = Some((0, (50.0, 60.0)));
        assert!(finish_left_button_up(&mut shared, hwnd, lp));
        assert_eq!(shared.done, Some(Outcome::Cancelled));

        // Active drag selects the constrained rectangle.
        shared.done = None;
        shared.drag = Some((0, (10.0, 20.0)));
        let lp2 = LPARAM(((110i32 as u16 as usize) | ((120i32 as u16 as usize) << 16)) as isize);
        assert!(finish_left_button_up(&mut shared, hwnd, lp2));
        assert_eq!(
            shared.done,
            Some(Outcome::Selected(CaptureRect {
                x: 10,
                y: 20,
                width: 100,
                height: 100,
            }))
        );
    }

    #[test]
    fn destroy_overlays_clears_userdata_before_release_and_destroy_and_is_idempotent() {
        let h1 = HWND(std::ptr::without_provenance_mut(0x1001));
        let h2 = HWND(std::ptr::without_provenance_mut(0x1002));
        let shared = RefCell::new(Shared {
            monitors: Vec::new(),
            scratch: Vec::new(),
            hwnds: vec![h1, h2],
            drag: Some((0, (1.0, 2.0))),
            cur: (1.0, 2.0),
            last_mouse: (1.0, 2.0),
            repositioned: false,
            dirty_monitor: None,
            done: None,
        });
        let events = RefCell::new(Vec::new());
        let hwnds = destroy_overlays_with(
            &shared,
            |h| events.borrow_mut().push(("clear", h.0 as usize)),
            || events.borrow_mut().push(("release", 0)),
            |h| events.borrow_mut().push(("destroy", h.0 as usize)),
        );
        assert_eq!(hwnds, vec![h1, h2]);
        assert_eq!(
            *events.borrow(),
            vec![
                ("clear", 0x1001),
                ("clear", 0x1002),
                ("release", 0),
                ("destroy", 0x1001),
                ("destroy", 0x1002),
            ]
        );
        assert!(shared.borrow().hwnds.is_empty());
        assert!(shared.borrow().drag.is_none());

        // Second teardown (e.g. Drop after explicit teardown) is a no-op.
        events.borrow_mut().clear();
        let second = destroy_overlays_with(
            &shared,
            |h| events.borrow_mut().push(("clear", h.0 as usize)),
            || events.borrow_mut().push(("release", 0)),
            |h| events.borrow_mut().push(("destroy", h.0 as usize)),
        );
        assert!(second.is_empty());
        assert!(events.borrow().is_empty());
    }

    #[test]
    fn overlay_cleanup_guard_runs_on_unwind() {
        let shared = RefCell::new(Shared {
            monitors: Vec::new(),
            scratch: Vec::new(),
            hwnds: Vec::new(),
            drag: Some((0, (1.0, 2.0))),
            cur: (1.0, 2.0),
            last_mouse: (1.0, 2.0),
            repositioned: false,
            dirty_monitor: None,
            done: None,
        });
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = OverlayCleanupGuard(&shared);
            panic!("synthetic overlay unwind");
        }));
        assert!(res.is_err());
        assert!(shared.borrow().drag.is_none());
    }

    #[test]
    fn dpi_context_guard_restores_previous_context_on_unwind() {
        use windows::Win32::UI::HiDpi::{
            AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext,
        };
        let before = unsafe { GetThreadDpiAwarenessContext() };
        let res = std::panic::catch_unwind(|| {
            let _guard = DpiContextGuard::enter_per_monitor_v2();
            panic!("synthetic unwind");
        });
        assert!(res.is_err());
        let after = unsafe { GetThreadDpiAwarenessContext() };
        assert!(unsafe { AreDpiAwarenessContextsEqual(before, after) }.as_bool());
    }

    #[test]
    fn cancel_overlay_clears_drag_dirty_state_and_preserves_existing_outcome() {
        let mut shared = Shared {
            monitors: Vec::new(),
            scratch: Vec::new(),
            hwnds: Vec::new(),
            drag: Some((0, (10.0, 20.0))),
            cur: (30.0, 40.0),
            last_mouse: (30.0, 40.0),
            repositioned: false,
            dirty_monitor: Some(0),
            done: None,
        };
        assert!(cancel_overlay(&mut shared));
        assert!(shared.drag.is_none());
        assert!(shared.dirty_monitor.is_none());
        assert_eq!(shared.done, Some(Outcome::Cancelled));

        // Second cancel (e.g. WM_DESTROY after WM_CLOSE) is a no-op and does
        // not overwrite an already-recorded selection outcome.
        let rect = CaptureRect {
            x: 1,
            y: 2,
            width: 3,
            height: 4,
        };
        shared.done = Some(Outcome::Selected(rect));
        assert!(!cancel_overlay(&mut shared));
        assert_eq!(shared.done, Some(Outcome::Selected(rect)));
    }

    #[test]
    fn spacebar_reposition_and_arrow_nudge_preserve_box_size_and_commit_on_mouseup() {
        let hwnd = HWND(std::ptr::without_provenance_mut(0x2222));
        let mon = MonEntry {
            hmon: HMONITOR(std::ptr::without_provenance_mut(0x3333)),
            rect: CaptureRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            scale: 1.0,
        };
        let mut shared = Shared {
            monitors: vec![mon],
            scratch: Vec::new(),
            hwnds: vec![hwnd],
            drag: Some((0, (10.0, 20.0))),
            cur: (110.0, 70.0),
            last_mouse: (110.0, 70.0),
            repositioned: false,
            dirty_monitor: None,
            done: None,
        };
        // Hold Spacebar and move cursor by (+40, +30).
        let lp_move =
            LPARAM(((150i32 as u16 as usize) | ((100i32 as u16 as usize) << 16)) as isize);
        apply_mouse_move(&mut shared, hwnd, lp_move, true);
        assert_eq!(shared.drag, Some((0, (50.0, 50.0))));
        assert_eq!(shared.cur, (150.0, 100.0));
        assert!(shared.repositioned);

        // Nudge by (+10, -1) physical pixels (Shift+Right, Up).
        assert_eq!(nudge_active_drag(&mut shared, 10, -1), Some(0));
        assert_eq!(shared.drag, Some((0, (60.0, 49.0))));
        assert_eq!(shared.cur, (160.0, 99.0));

        // Release mouse at old cursor pos: repositioned rect must NOT snap back.
        assert!(finish_left_button_up(&mut shared, hwnd, lp_move));
        assert_eq!(
            shared.done,
            Some(Outcome::Selected(CaptureRect {
                x: 60,
                y: 49,
                width: 100,
                height: 50,
            }))
        );
    }
}
