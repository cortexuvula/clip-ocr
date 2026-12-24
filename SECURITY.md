# Security Policy

## Privacy and Offline Guarantees

ClipOCR is designed as a strictly **on-device** OCR utility:

- **Zero remote OCR or telemetry:** Recognized text, screenshots, clipboard contents, app version, OS/platform, and installation identifiers are never transmitted anywhere.
- **Minimal, consented network surface:** The only network traffic ClipOCR ever initiates is the optional update check (default **OFF**, or explicit manual check) and user-confirmed signed update downloads. Both enforce HTTPS-only redirects strictly allowlisted to `github.com/cortexuvula/clip-ocr/releases/download/` and GitHub's release-asset CDN hosts (`objects.githubusercontent.com`, `release-assets.githubusercontent.com`).
- **Ephemeral capture hygiene:**
  - Pixels never touch the clipboard; only recognized text is copied.
  - Linux wlroots (`slurp`+`grim`), Linux X11 (`maim`), and Windows (WGC RGBA) keep captured pixels strictly in RAM.
  - macOS `screencapture` writes only into a validated owner-only `0700` directory with `0600` pre-created files, unlinked before OCR runs; Linux GNOME/KDE `xdg-desktop-portal` temporary files are verified (`O_NOFOLLOW`, owner UID, size/PNG bounds) and unlinked immediately after reading.
  - Optional session history (when opted in) is strictly **RAM-only** and cleared on exit; ClipOCR never writes OCR history to disk.
- **Private local IPC & storage:** Application data directories enforce `0700` ownership on Unix and current-user-only SID DACLs on Windows. CLI IPC uses an owner-only `0600` Unix-domain socket (`cli.sock`) or a SID-DACL-hardened Windows named pipe (`\\.\pipe\clipocr-<hash>`).
- **Bounded inputs & strict allowlists:** Encoded images are capped at 32 MiB, 16,384 px per dimension, and 32 million pixels before decode. Only the offline engine allowlist (`macVision`, `Tesseract`, `WinRT`) is accepted; unknown config fields and remote providers fail closed.

## Release Artifact Verification

Every official GitHub release ships:

1. **Ed25519 (minisign) signed updater artifacts** (`.app.tar.gz.sig`, `*-setup.exe.sig`, `*.msi.sig`, `*.AppImage.sig`) with signed version metadata (`requireSignedVersion = true`), verified both in CI before publish (`scripts/verify_release_manifest.js`) and inside the app before installation against the embedded public key in `src-tauri/tauri.conf.json`:
   ```text
   untrusted comment: minisign public key: 174EE988C36A963D
   RWQ9lmrDiOlOF61cDhoAxCCjjlLlAbrA6e9eIsKMHwgXqnyPsrPENOiW
   ```
   (Base64 in `src-tauri/tauri.conf.json`: `dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDE3NEVFOTg4QzM2QTk2M0QKUldROWxtckRpT2xPRjYxY0Rob0F4Q0NqamxMbEFickE2ZTllSXNLTUh3Z1hxbnlQc3JQRU5PaVcK`)
2. **`SHA256SUMS.txt`** covering every uploaded release asset.
3. **SLSA build provenance attestations** (`actions/attest-build-provenance`) for all release assets and `SHA256SUMS.txt`. Verify any downloaded artifact with the GitHub CLI:
   ```sh
   gh attestation verify <downloaded-file> --repo cortexuvula/clip-ocr
   ```
4. **Apple Developer ID signing & notarization** on macOS universal `.app` and `.dmg` bundles (`codesign`, `xcrun stapler validate`, `spctl --assess` verified in CI).

## Supported Versions

Security fixes are released on the latest minor release line (`0.9.x` / latest tag on `main`). Users are encouraged to upgrade to the latest release.

## Reporting a Vulnerability

Please **do not** open public GitHub issues for security vulnerabilities (especially anything affecting updater signature verification, redirect allowlists, IPC/storage permissions, or capture file hygiene).

Instead, report vulnerabilities privately via **GitHub Security Advisories**:
- Open a private report at <https://github.com/cortexuvula/clip-ocr/security/advisories/new>.

Please include:
- A clear description of the vulnerability and impact
- Affected ClipOCR version, OS, architecture, and package format
- Minimal reproduction steps or proof-of-concept

We aim to acknowledge reports within 72 hours and coordinate a fix and disclosure timeline with you.
