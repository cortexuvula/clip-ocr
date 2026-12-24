# ClipOCR Troubleshooting Guide

This guide covers the most common setup, permission, capture, OCR language, hotkey, and update issues across macOS, Linux, and Windows.

> **Privacy note:** ClipOCR never logs screenshots, recognized text, or clipboard contents. When opening an issue, you can safely share the **Status / Diagnostics** details from Settings (app version, OS/arch, capture backend, IPC state, and last typed status).

---

## macOS

### Screen Recording permission denied or captures only wallpaper
- ClipOCR calls `CGPreflightScreenCaptureAccess()` before every capture and returns `permission_denied` (CLI exit code `4`) until permission is granted.
- Click the tray menu's **Screen Recording** item (or **Open Screen Recording Settings** in Settings → Status) to open `System Settings → Privacy & Security → Screen & System Audio Recording`.
- Enable **ClipOCR**, then **quit and relaunch** ClipOCR when macOS prompts.
- **After rebuilding or moving the app:** Always keep the signed release bundle at a stable path (normally `/Applications/ClipOCR.app`). Moving the bundle or replacing it with an ad-hoc/unsigned build changes its code-signing requirement (`cdhash`) and can cause macOS TCC to ignore the old grant. Remove the stale entry with `−` in System Settings, re-add `/Applications/ClipOCR.app`, and relaunch.
- **Running from a terminal:** If you launch an unbundled debug binary (`cargo run`), macOS may attribute Screen Recording permission to your terminal app rather than ClipOCR. Always use the packaged `ClipOCR.app` for acceptance testing.

### Gatekeeper warns or refuses to open
- Official releases from [GitHub Releases](https://github.com/cortexuvula/clip-ocr/releases) are signed with a Developer ID Application certificate and notarized by Apple (both `ClipOCR.app` and the `.dmg`).
- Verify locally:
  ```sh
  codesign --verify --deep --strict --verbose=2 /Applications/ClipOCR.app
  spctl --assess --type execute --verbose=2 /Applications/ClipOCR.app
  ```
- If you ran `ClipOCR.app` directly from the mounted `.dmg` or Downloads folder (App Translocation), copy it into `/Applications/` first—in-app self-update is disabled on read-only mounts and translocated paths.

### Launch at login fails or launches the wrong copy
- Enable **Launch at login** only after moving `ClipOCR.app` into `/Applications/`. Delete older copies from `~/Downloads` or `target/` so LaunchServices registers the installed bundle.

---

## Linux (Wayland and X11)

### Capture fails immediately on Wayland or X11
Install the helper tools matching your session:

| Session | Required tools | Notes |
| --- | --- | --- |
| **wlroots Wayland** (Hyprland, Sway, River) | `slurp`, `grim` | Zero-temp-file pipe capture; `slurp -d` displays live `W×H` dimensions. |
| **GNOME / KDE Wayland** (non-wlroots fallback) | `python3`, `python3-gi` (PyGObject) + `xdg-desktop-portal` + desktop portal backend (`xdg-desktop-portal-gnome` / `xdg-desktop-portal-kde`) | Invokes `org.freedesktop.portal.Screenshot` (`interactive: true`) over session D-Bus and unlinks the temporary file immediately after reading. |
| **X11** (`WAYLAND_DISPLAY` unset) | `maim` | Zero-temp-file pipe capture (`maim -s -u -f png`). |

Check what is installed on your host:
```sh
echo "WAYLAND_DISPLAY=$WAYLAND_DISPLAY DISPLAY=$DISPLAY"
command -v slurp grim maim wl-copy python3
python3 -c "import gi; gi.require_version('Gio','2.0'); from gi.repository import Gio, GLib; print('PyGObject OK')"
```

### Global hotkey does not fire on Wayland
- In-app global hotkeys use `global-hotkey` (X11-only) and cannot intercept key events while a native Wayland window has focus. The tray intentionally displays `(compositor bind)` on Wayland.
- Bind `clipocr --capture-ocr` directly in your Wayland compositor:
  - **Hyprland:** `bind = CTRL ALT, X, exec, clipocr --capture-ocr` (or Omarchy `bindings.lua`).
  - **Sway:** `bindsym Ctrl+Alt+x exec clipocr --capture-ocr`
  - **GNOME / KDE:** System Settings → Keyboard → Custom Shortcuts → command `clipocr --capture-ocr`.

### No OCR languages found or `failed (engine)` / `unsupported`
ClipOCR uses `libtesseract` with runtime multi-distro `tessdata` discovery across:
1. `TESSDATA_PREFIX` (directory itself or `<prefix>/tessdata`)
2. `/usr/share/tessdata` (Arch, Fedora, openSUSE)
3. `/usr/share/tesseract-ocr/{5,4.00}/tessdata` and `/usr/share/tesseract-ocr/*/tessdata` (Debian/Ubuntu)
4. `/usr/local/share/tessdata`, `/opt/homebrew/share/tessdata`, `/run/current-system/sw/share/tessdata`

Install English (and any additional) traineddata packs:
- **Debian / Ubuntu:** `sudo apt install tesseract-ocr tesseract-ocr-eng` (plus e.g. `tesseract-ocr-fra`, `tesseract-ocr-deu`, `tesseract-ocr-chi-sim`)
- **Fedora:** `sudo dnf install tesseract tesseract-langpack-eng`
- **Arch Linux:** `sudo pacman -S tesseract tesseract-data-eng`

If your traineddata lives in a custom path, export `TESSDATA_PREFIX=/path/to/tessdata` before starting ClipOCR.

### Blank / crashing Settings window on NVIDIA + Wayland
WebKitGTK DMA-BUF rendering can render blank or crash on some NVIDIA + wlroots setups. Start the resident with:
```sh
env WEBKIT_DISABLE_DMABUF_RENDERER=1 WEBKIT_DISABLE_COMPOSITING_MODE=1 clipocr
```
Include these environment variables in your `~/.config/autostart/clipocr.desktop` `Exec=` line.

### Clipboard does not retain copied text on Wayland
- `arboard` relies on the Wayland `ext-data-control` protocol (supported on Hyprland, Sway, KDE, and GNOME 48+).
- On compositors without `ext-data-control`, install `wl-clipboard` (`wl-copy`) so ClipOCR's Wayland clipboard fallback can write the selection cleanly.

### AppImage fails to launch with `GLIBC_2.xx not found` or FUSE error
- Release AppImages are built on Ubuntu 24.04 (Tesseract 5 ABI, glibc 2.39); on older distros (Ubuntu 22.04, Debian 12), build from source with Tesseract 5 or install via native packages.
- If `libfuse2` is missing on Ubuntu 22.04+, install `libfuse2` (or `libfuse2t64` on Ubuntu 24.04+) or run with `--appimage-extract-and-run`.

---

## Windows

### Missing OCR languages or `failed (engine)` on Windows
ClipOCR uses the built-in on-device `Windows.Media.Ocr` (WinRT) recognizer. Only Windows language packs with OCR capability installed appear in Settings:
- Open **Settings → Time & language → Language & region → Add a language**, pick the language you need, and ensure **Optical character recognition** / basic typing features are installed.
- You can also verify installed OCR languages in PowerShell:
  ```powershell
  [Windows.Media.Ocr.OcrEngine, Windows.Media.Ocr, ContentType = WindowsRuntime]::AvailableRecognizerLanguages | Select-Object LanguageTag, DisplayName
  ```
- Reopen ClipOCR Settings after installing a language pack; the language list refreshes automatically on load.

### Overlay does not appear over elevated (Administrator) windows
- Windows User Interface Privilege Isolation (UIPI) prevents any non-elevated overlay window from drawing above an Administrator window. This is an OS security boundary that ClipOCR intentionally does not bypass.
- Press `Esc` or right-click to cancel and select a region outside elevated windows, or copy a screenshot/image and run clipboard-image OCR.

### SmartScreen or "Unknown Publisher" prompt
- If a release was built without an Authenticode certificate, Windows SmartScreen may show a warning on first download. Always verify the installer's SHA-256 hash against `SHA256SUMS.txt` (or verify GitHub SLSA build provenance with `gh attestation verify`) before running it.

### Brief terminal flash when launched at login
- `clipocr.exe` uses the console subsystem so `--capture-ocr` can wait and print its JSON status to the calling shell. On login autostart, ClipOCR detaches its own console immediately (`FreeConsole`), which can cause a brief flash before closing.

---

## Hotkeys, Storage, and Startup

### Hotkey shows `INACTIVE` in tray
- Another application or OS shortcut already holds that key combination, or (on Linux) you are in a Wayland session.
- Open **Settings → Capture & OCR**, click **Record shortcut**, choose an unused combo with at least one modifier (e.g., `CmdOrCtrl+Alt+X`), and save. Duplicate primary/secondary hotkeys are rejected at save time.

### Startup error: `Unsafe application data directory` or `Cannot read config.toml`
- On macOS and Linux, ClipOCR requires its data directory (`~/Library/Application Support/ca.clipocr.desktop` or `~/.local/share/ca.clipocr.desktop`) and `capture-tmp` to be real directories (not symlinks) owned by your user with `0700` permissions.
- Inspect ownership/permissions before modifying anything:
  ```sh
  ls -ld ~/Library/Application\ Support/ca.clipocr.desktop   # macOS
  ls -ld ~/.local/share/ca.clipocr.desktop                   # Linux
  ```
- If `config.toml` has a syntax error or an unsupported engine/language value, ClipOCR blocks captures until you fix or save valid settings in the Settings window (or move `config.toml` aside to reset to defaults).

---

## Updates and Recovery

### Update check fails (`Offline`, `TLS`, `RateLimited`, `Unavailable`)
- ClipOCR never misreports a failed check as "Up to date", and failed checks never affect OCR.
- Automatic daily checks apply exponential backoff (6h → 12h → 24h, honoring `Retry-After` up to 7 days).
- Corporate HTTPS proxies or custom root CAs that fail `rustls` certificate verification report `Secure connection could not be verified`; you can still download installers manually from [GitHub Releases](https://github.com/cortexuvula/clip-ocr/releases/latest) and verify them with `SHA256SUMS.txt`.

### In-app update says "Review update…" instead of "Install update & restart…"
In-app signed self-update is intentionally enabled only where atomic replacement is supported:
- **Supported:** macOS writable `/Applications/ClipOCR.app` (not AppTranslocated or on a read-only DMG), Windows x64 (NSIS/MSI), and Linux x64 **AppImage**.
- **Manual / package-manager upgrade:** Linux `.deb`/`.rpm` installs, read-only macOS locations, or custom source builds open the GitHub Release page instead.

### Self-update failed partway through
- Ed25519 signature verification happens **before** any files are replaced; a `VerificationFailed` or `DownloadFailed` error leaves your current install completely untouched.
- If elevation/UAC was dismissed (`ElevationCancelled`), ClipOCR restores its single-instance lock and IPC server automatically so you can keep working or click **Retry install…**.
- If macOS reports `BackupNotRestored`, check `/Applications/` for the backup `.app` or reinstall the latest signed `.dmg` from GitHub Releases (your `config.toml` is preserved in application data).
