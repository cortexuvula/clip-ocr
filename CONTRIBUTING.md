# Contributing to ClipOCR

Thank you for your interest in contributing to ClipOCR! ClipOCR is a lean, privacy-first, on-device OCR menu-bar utility built with **Tauri 2**, **Rust**, and vanilla HTML/CSS/JS (no Node build pipeline).

## Core Principles

Before opening a PR, please keep ClipOCR's non-negotiable invariants in mind:
1. **Strictly on-device OCR:** Never introduce cloud OCR providers, telemetry, analytics, accounts, or hidden network calls. The only network code lives in `src-tauri/src/update.rs` (opt-in checks + user-confirmed signed updates).
2. **Privacy-safe logging & errors:** Never format screenshots, recognized text, clipboard contents, or raw framework/helper stdout/stderr into logs, status pills, notifications, or CLI JSON replies.
3. **Fail closed:** Invalid configs, unsafe directory permissions (`0700`/DACL), oversized/malformed images, and failed update checks must produce typed failures—never silently degrade to insecure defaults or fake "up to date" statuses.
4. **Cross-platform single codebase:** Changes to shared types (`core.rs`, `config.rs`, `update.rs`, `ui/`) must stay clean across macOS, Linux, and Windows (`#[cfg(...)]` boundaries carefully audited).

## Prerequisites

- **Rust:** Stable toolchain meeting `rust-version = "1.90"` (`src-tauri/Cargo.toml`), with `clippy` and `rustfmt`.
- **Tauri CLI v2 (pinned):** Match CI's pinned CLI version (`2.13.1`):
  ```sh
  npm install -g @tauri-apps/cli@2.13.1
  # or via Cargo:
  cargo install tauri-cli --version '=2.13.1' --locked
  ```
- **Node.js 20+:** Used only for syntax/unit checks on `ui/app.js` and `scripts/verify_release_manifest.js` (no npm build step for the app UI).
- **Python 3.10+:** Used for `scripts/smoke_resident.py` and `scripts/check_tessdata_mutations.py`.
- **Platform SDKs:**
  - **macOS:** Xcode Command Line Tools (`objc2-vision` / `CoreGraphics`).
  - **Linux:** `libwebkit2gtk-4.1-dev`, `libayatana-appindicator3-dev`, `librsvg2-dev`, `patchelf`, `libssl-dev`, `pkg-config`, `libtesseract-dev`, `libleptonica-dev`, `tesseract-ocr`, `tesseract-ocr-eng` (plus `xvfb` for headless smoke tests).
  - **Windows:** Visual Studio Build Tools (MSVC) and WebView2 runtime.

## Local Development & Verification

Run the full local quality gate from the repository root before submitting a PR:

```sh
# Rust formatting, lints, and unit/integration tests
(cd src-tauri && cargo fmt --all -- --check)
(cd src-tauri && cargo clippy --locked --all-targets -- -D warnings)
(cd src-tauri && cargo test --locked)

# Frontend JS syntax & release manifest verifier tests
node --check ui/app.js
node --check scripts/verify_release_manifest.js
node --test scripts/verify_release_manifest.test.js
node scripts/verify_release_manifest.js check-config src-tauri/tauri.conf.json

# Non-capturing resident smoke test (quit any running ClipOCR instance first)
cargo build --locked
python3 scripts/smoke_resident.py --debug-build
```

On Linux, also run the native tessdata mutation proof:
```sh
python3 scripts/check_tessdata_mutations.py --linux
```

For local interactive capture/OCR testing (debug builds only, never shipped in release builds):
```sh
cargo run -- --capture-ocr-selftest
```

## Source Layout

- `src-tauri/src/core.rs`: Platform-agnostic traits (`CaptureDevice`, `OcrEngine`, `Clipboard`), typed outcomes/exit codes, bounded image decode, text reflow/formatting, and single-flight/worker leases.
- `src-tauri/src/config.rs`: Strict TOML config (`deny_unknown_fields`), hotkey parser/validator, atomic save, and TOML import/export.
- `src-tauri/src/capture.rs` & `overlay_windows.rs`: Platform region capture (macOS `screencapture` + TCC preflight, Linux `slurp`+`grim` / `xdg-desktop-portal` / `maim`, Windows Win32 overlay + WGC).
- `src-tauri/src/engine.rs` & `tessdata.rs`: On-device OCR engines (Apple Vision, Tesseract, `Windows.Media.Ocr`), QR/barcode decoding, table reconstruction, and Linux `tessdata` resolution.
- `src-tauri/src/update.rs`: Consented update checker, SemVer 2.0.0 stable/beta channel state machine, persistent skip-version, and hardened redirect/size bounds.
- `src-tauri/src/desktop.rs` & `ipc.rs`: Tauri tray/windows/commands, private local IPC server/client, and self-update orchestration.
- `ui/`: Bundled vanilla HTML/CSS/JS Settings, progress pill, and quick review UI.
- `scripts/`: Release manifest verifier (`verify_release_manifest.js`), cross-platform resident smoke test (`smoke_resident.py`), and Linux tessdata proof (`check_tessdata_mutations.py`).
- `packaging/`: Distribution manifest templates for Homebrew Cask, Winget, Scoop, and Arch AUR.

## Pull Request Guidelines

- Keep PRs focused and small; include unit tests for every bug fix or behavior change.
- Update `CHANGELOG.md` under `## [Unreleased]` for user-visible changes.
- Never commit signing keys, certificates, credentials, or real screenshots containing personal data.
- Ensure CI passes across Ubuntu, macOS, and Windows before requesting review.
