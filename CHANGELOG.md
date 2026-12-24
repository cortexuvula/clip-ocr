# Changelog

All notable changes to ClipOCR are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.9.0] - 2026-12-24

### Added
- **Clipboard image & local file OCR**: Recognize text directly from an image on the clipboard or from local PNG, JPEG, WebP, and TIFF image files without capturing the screen.
- **OCR formatting & recognition modes**:
  - **Code / literal mode**: Disables language autocorrection (Apple Vision) and dictionary DAWGs (Linux Tesseract) for accurate code, identifiers, and terminal snippets.
  - **Smart reflow mode**: Joins wrapped prose lines and de-hyphenates soft line breaks while preserving paragraph boundaries.
  - **Table / column layout mode**: Reconstructs tabular column alignment from word/line bounding geometry across macOS Vision, Windows WinRT, and Linux Tesseract.
  - **Append mode**: Appends recognized text to the existing clipboard contents instead of replacing it.
  - **On-device QR & barcode decoding**: Decodes QR codes and barcodes locally (Apple Vision on macOS; pure-Rust `rqrr` fallback cross-platform) when a capture contains no text.
- **Workflow & UI enhancements**:
  - Configurable secondary global hotkeys (alternate line mode, append capture, clipboard-image OCR, and repeat last region).
  - Optional Quick Review popup before copying, optional pill text preview, opt-in RAM-only session history (cleared on quit, never persisted to disk), configurable status pill duration, optional monochrome tray icon, and sound feedback.
  - First-run onboarding prompt and privacy-safe Diagnostics summary export in Settings, plus TOML config export/import.
- **Cross-platform capture & engine parity**:
  - Windows overlay frozen-screen capture option, Spacebar drag-repositioning, Arrow/Shift+Arrow 1 px / 10 px nudging, and reliable `Esc` cancellation without foreground focus.
  - Windows WinRT sequential secondary-language fallback, dark-mode contrast preprocessing, and perimeter-color padding.
  - macOS Vision explicit `auto_detect_language` toggle and 2x tiny-crop upscaling.
  - Linux `slurp -d` live dimension readout, `wl-copy` Wayland clipboard fallback, BCP-47 script tag normalization (`zh-Hans`/`zh-Hant`), and merged multi-directory `tessdata` language discovery.
- **Updater & release ecosystem**:
  - Opt-in **Beta** update channel (`beta.json`) with full SemVer 2.0.0 prerelease precedence and seamless prerelease-to-stable upgrades.
  - Persistent **Skip this version** option in Settings/tray.
  - Automated release notes extracted from `CHANGELOG.md` (with GitHub release-notes fallback) populating both GitHub Releases and `latest.json` / `beta.json`.
  - SLSA build provenance attestations (`actions/attest-build-provenance`) for all release assets and `SHA256SUMS.txt`.
  - Linux `.deb` and `.rpm` runtime dependency declarations (`tesseract-ocr` / `tesseract-ocr-eng` and recommended Wayland/X11 capture helpers) and Ubuntu 22.04 (glibc 2.35) Linux release builds for wider distro compatibility.
  - Package manager manifest templates under `packaging/` for Homebrew Cask, Winget, Scoop, and Arch AUR (`clipocr-bin`).
  - Troubleshooting guide (`docs/troubleshooting.md`), `SECURITY.md`, and `CONTRIBUTING.md`.

### Fixed
- Fixed `README.md` Linux portal documentation (clarified `python3` + `python3-gi` PyGObject dependency instead of `gdbus`).
- Fixed stale `CmdOrCtrl+Alt+O` example in hotkey validation error text to match the `CmdOrCtrl+Alt+X` default.
- Added macOS `.dmg` signature and notarization staple verification and cross-platform resident smoke tests (`scripts/smoke_resident.py`) to CI and release workflows.

## [0.8.0] - 2026-12-24

### Added
- Hardened user-confirmed self-update pipeline with download cancellation, progress reporting, explicit rustls `ring` provider initialization, and Windows UAC-decline IPC recovery.
- Atomic capture-vs-install locking so in-flight captures finish cleanly before update swaps and restarts.

### Fixed
- Resolved 26 bugs across update cadence persistence, redirect validation, Windows named-pipe handling, Settings state sequencing, and tray menu synchronization.

## [0.7.0] - 2026-12-24

### Added
- Redesigned Settings UI with interactive shortcut recorder, secondary language chips, Apple Vision minimum confidence slider, live Diagnostics panel, and accessible update banner.
- Expanded local diagnostics reporting (`ipc_bound`, `autostart_active`, `permission_granted`, `last_status`, `hotkey_error`).

### Fixed
- Resolved 43 verified bugs across keyboard accessibility, unsaved-changes confirmation, Windows/Linux language resolution, and Settings window lifecycle.

## [0.6.0] - 2026-12-24

### Added
- User-confirmed Ed25519-signed in-app self-update pipeline (`tauri-plugin-updater` with `requireSignedVersion = true`) for macOS universal `.app`, Windows x64 NSIS/MSI, and Linux x64 AppImage.
- Pre-publish cryptographic manifest verification (`scripts/verify_release_manifest.js`) and `SHA256SUMS.txt` generation in GitHub Releases.

## [0.5.0] - 2026-12-24

### Added
- Cross-platform capture and OCR improvements across macOS (in-process Apple Vision via `objc2-vision`), Linux (`slurp`+`grim`, `xdg-desktop-portal` fallback for GNOME/KDE Wayland, `maim` fallback for X11, multi-distro `tessdata` discovery), and Windows (Win32 per-monitor crosshair overlay with WGC direct RGBA crop and `Windows.Media.Ocr`).
- Optional secondary OCR languages and configurable Apple Vision minimum confidence threshold.

### Fixed
- Resolved 29 cross-platform bugs covering mixed-DPI geometry, Linux pipe capture, Windows SID DACL hardening, and single-instance startup races.

[Unreleased]: https://github.com/cortexuvula/clip-ocr/compare/v0.8.0...HEAD
[0.8.0]: https://github.com/cortexuvula/clip-ocr/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/cortexuvula/clip-ocr/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/cortexuvula/clip-ocr/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/cortexuvula/clip-ocr/releases/tag/v0.5.0
