//! Consented update check and user-confirmed signed self-update state machine.
//!
//! Update checks perform a single HTTPS GET to a fixed GitHub endpoint,
//! triggered by the tray/Settings action or (opt-in, default OFF) at most once
//! per 24h in the background. When a newer version is available, the user can
//! review release notes in a browser or confirm an in-app Ed25519-signed
//! download, install, and restart (supported on macOS `.app`, Windows x64, and
//! Linux x64 AppImage; other installations open the release page instead).
//!
//! Hard constraints encoded here:
//! - Fixed endpoint, never runtime-configurable.
//! - Redirects are handled MANUALLY and each hop must stay on the
//!   allowlisted hosts over HTTPS (GitHub serves release assets via signed
//!   CDN URLs — that is why the CDN hosts are on the list at all).
//! - Bounded response body, hard per-hop and overall timeouts.
//! - Every failure maps to a fixed typed reason; a failure is NEVER
//!   reported as "up to date".
//! - The check request carries no install-id, version, or platform telemetry.
//!
//! Network access lives only on the Rust side (`UreqTransport` for checks and
//! hardened `tauri-plugin-updater` for confirmed installs). The webview/UI
//! never gains direct HTTP capability; it only reads passive `UpdateView`
//! snapshots and invokes typed commands.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::core::InFlightGuard;

pub const ENDPOINT: &str =
    "https://github.com/cortexuvula/clip-ocr/releases/latest/download/latest.json";
pub const BETA_ENDPOINT: &str =
    "https://github.com/cortexuvula/clip-ocr/releases/latest/download/beta.json";

/// Release channel selected by the user (persisted in `config.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateChannel::Stable => "stable",
            UpdateChannel::Beta => "beta",
        }
    }
}
/// Hard cap on the manifest body (unified multi-platform Tauri `latest.json`
/// with Ed25519 signatures and release notes is ~3–5 KiB today; 32 KiB leaves
/// ample headroom while bounding memory strictly).
pub const MAX_BODY_BYTES: usize = 32 * 1024;
/// Per-hop hard timeout (connect + read) for update checks.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Overall wall-clock timeout across all redirect hops of one update check.
pub const CHECK_TOTAL_TIMEOUT: Duration = Duration::from_secs(20);
/// Download transport connect timeout for user-confirmed installs.
pub const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Per-read stall timeout for user-confirmed artifact downloads.
pub const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Overall wall-clock timeout for user-confirmed artifact downloads.
pub const DOWNLOAD_TOTAL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Hard byte cap on downloaded update artifacts (200 MiB).
pub const MAX_DOWNLOAD_BYTES: u64 = 200 * 1024 * 1024;
/// Maximum plain-text release notes characters surfaced to Settings/dialogs.
pub const MAX_NOTES_CHARS: usize = 1000;
/// Automatic checks: at most one per 24h of elapsed time.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// Never check sooner than this after launch.
pub const MIN_DELAY_AFTER_LAUNCH: Duration = Duration::from_secs(120);
/// Maximum added jitter on the automatic schedule (never subtracts).
pub const MAX_JITTER: Duration = Duration::from_secs(300);
/// Failure backoff ladder for automatic checks.
pub const BACKOFF_LADDER: [Duration; 3] = [
    Duration::from_secs(6 * 60 * 60),
    Duration::from_secs(12 * 60 * 60),
    Duration::from_secs(24 * 60 * 60),
];
/// Maximum `Retry-After` (429) honored from the service: 7 days
/// (604800 s), comfortably above the 24h ladder top. The transport clamps
/// to this at the source, so a hostile or misbehaving endpoint can neither
/// stretch the backoff without bound nor push `Instant` deadline
/// arithmetic out of range ([`Cadence::due`] is checked regardless).
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Manual redirect hops before giving up during manifest check.
pub const MAX_REDIRECT_HOPS: usize = 3;
/// Maximum allowlisted redirect hops during artifact download.
pub const MAX_DOWNLOAD_REDIRECT_HOPS: usize = 5;

/// Repository-scoped GitHub release download path prefix. Any `github.com` URL
/// must stay strictly under this prefix (never arbitrary repositories).
const GITHUB_DOWNLOAD_PATH_PREFIX: &str = "/cortexuvula/clip-ocr/releases/download/";

/// CDN redirect hosts GitHub serves signed, expiring release assets from.
/// Anything else — including http:// variants — is a typed failure, never followed.
const CDN_REDIRECT_HOSTS: [&str; 2] = [
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Which pipeline phase produced a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailurePhase {
    Check,
    Install,
}

impl FailurePhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            FailurePhase::Check => "check",
            FailurePhase::Install => "install",
        }
    }
}

/// Fixed failure reasons (UI copy, exactly these labels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckReason {
    Offline,
    Connection,
    Tls,
    Unavailable,
    RateLimited,
    DownloadFailed,
    VerificationFailed,
    InstallFailed,
    ElevationCancelled,
    BackupNotRestored,
}

impl CheckReason {
    pub fn label(&self) -> &'static str {
        match self {
            CheckReason::Offline => "Offline",
            CheckReason::Connection => "Connection or proxy error",
            CheckReason::Tls => "Secure connection could not be verified",
            CheckReason::Unavailable => "Update service unavailable",
            CheckReason::RateLimited => "Too many requests",
            CheckReason::DownloadFailed => "Update download failed",
            CheckReason::VerificationFailed => "Update signature verification failed",
            CheckReason::InstallFailed => "Update install failed",
            CheckReason::ElevationCancelled => {
                "Update install cancelled (permission prompt dismissed)"
            }
            CheckReason::BackupNotRestored => "Update install failed — previous app kept as backup",
        }
    }

    pub fn phase(&self) -> FailurePhase {
        match self {
            CheckReason::Offline
            | CheckReason::Connection
            | CheckReason::Tls
            | CheckReason::Unavailable
            | CheckReason::RateLimited => FailurePhase::Check,
            CheckReason::DownloadFailed
            | CheckReason::VerificationFailed
            | CheckReason::InstallFailed
            | CheckReason::ElevationCancelled
            | CheckReason::BackupNotRestored => FailurePhase::Install,
        }
    }
}

/// A single dot-separated SemVer 2.0.0 prerelease identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrereleaseIdent {
    Numeric(u64),
    AlphaNumeric(String),
}

impl Ord for PrereleaseIdent {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (PrereleaseIdent::Numeric(a), PrereleaseIdent::Numeric(b)) => a.cmp(b),
            (PrereleaseIdent::AlphaNumeric(a), PrereleaseIdent::AlphaNumeric(b)) => a.cmp(b),
            // SemVer 2.0.0 §11.4.3: numeric identifiers always have lower
            // precedence than non-numeric identifiers.
            (PrereleaseIdent::Numeric(_), PrereleaseIdent::AlphaNumeric(_)) => Ordering::Less,
            (PrereleaseIdent::AlphaNumeric(_), PrereleaseIdent::Numeric(_)) => Ordering::Greater,
        }
    }
}

impl PartialOrd for PrereleaseIdent {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Strict SemVer 2.0.0 version (without `+build` metadata).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Vec<PrereleaseIdent>,
}

impl Version {
    pub fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(
                || match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
                    (true, true) => Ordering::Equal,
                    // SemVer 2.0.0 §11.3: a normal version has higher precedence
                    // than a pre-release version of the same X.Y.Z.
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    // SemVer 2.0.0 §11.4: compare identifiers left-to-right;
                    // fewer identifiers has lower precedence when all preceding match.
                    (false, false) => self.prerelease.cmp(&other.prerelease),
                },
            )
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_version_component(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if part.len() > 1 && part.starts_with('0') {
        return None;
    }
    part.parse().ok()
}

fn parse_prerelease_ident(part: &str) -> Option<PrereleaseIdent> {
    if part.is_empty()
        || part.starts_with('-')
        || part.ends_with('-')
        || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    if part.bytes().all(|b| b.is_ascii_digit()) {
        if part.len() > 1 && part.starts_with('0') {
            return None;
        }
        return part.parse::<u64>().ok().map(PrereleaseIdent::Numeric);
    }
    Some(PrereleaseIdent::AlphaNumeric(part.to_owned()))
}

/// Strict SemVer 2.0.0 `X.Y.Z` with optional `-prerelease` identifiers
/// (rejecting leading zeros on numeric components/prerelease identifiers,
/// empty segments, trailing `-`/`.`, and `+build` metadata).
pub fn parse_version(s: &str) -> Option<Version> {
    if s.is_empty() || s.contains('+') || s.ends_with('-') || s.ends_with('.') {
        return None;
    }
    let (core, pre_opt) = match s.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (s, None),
    };
    let mut parts = core.split('.');
    let major = parse_version_component(parts.next()?)?;
    let minor = parse_version_component(parts.next()?)?;
    let patch = parse_version_component(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    let prerelease = match pre_opt {
        None => Vec::new(),
        Some(pre) => {
            if pre.is_empty() {
                return None;
            }
            let mut idents = Vec::new();
            for ident in pre.split('.') {
                idents.push(parse_prerelease_ident(ident)?);
            }
            idents
        }
    };
    Some(Version {
        major,
        minor,
        patch,
        prerelease,
    })
}

/// `Some(true)` iff `latest` is strictly newer than `current` (both must
/// parse). Unparseable input is `None` — callers treat that as a failure,
/// never as "equal".
pub fn is_newer(latest: &str, current: &str) -> Option<bool> {
    Some(parse_version(latest)? > parse_version(current)?)
}

/// One GET's raw outcome (transport layer; redirects NOT followed).
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub location: Option<String>,
    /// `Retry-After` as delay-seconds, when the service sent a parseable
    /// one — clamped to [`MAX_RETRY_AFTER`] at the transport.
    pub retry_after: Option<Duration>,
    pub body: Vec<u8>,
}

/// Low-level transport failure classification. The production ureq mapping
/// is heuristic (offline vs connection vs TLS); the CHECK layer never turns
/// any of these into success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportError {
    Offline,
    Connection,
    Tls,
}

/// Injected transport seam: exactly ONE request per call. Tests script it;
/// production uses [`UreqTransport`].
pub trait UpdateTransport: Send + Sync {
    fn get(
        &self,
        url: &str,
        timeout: Duration,
        max_body: usize,
    ) -> Result<HttpResponse, TransportError>;
}

/// The exact URL shape `release.yml` writes into `latest.json`
/// (`releases/tag/v` + the validated tag). The open-browser path validates
/// AGAIN, at the point of use, and only ever launches this shape.
const TAG_URL_PREFIX: &str = "https://github.com/cortexuvula/clip-ocr/releases/tag/v";

/// Is this exactly the canonical release-tag URL: the repo tag prefix
/// followed by `[0-9A-Za-z.-]+` and nothing else? Rejects quotes, spaces,
/// `&`, `|`, `%`, `;`, backslashes, `..` segments, query strings and
/// fragments — so a crafted manifest can never put shell or URL
/// metacharacters in front of the OS launcher.
pub fn is_canonical_release_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix(TAG_URL_PREFIX) else {
        return false;
    };
    !rest.is_empty()
        && !rest.contains("..")
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

/// Validated release metadata discovered by an update check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableRelease {
    pub version: String,
    pub notes_url: String,
    pub notes: Option<String>,
    pub pub_date: Option<String>,
    /// True when the manifest's `platforms` table includes an artifact matching
    /// the current OS/architecture target.
    pub has_platform_artifact: bool,
    /// Validated raw JSON manifest for `tauri_plugin_updater::Updater::restore_update`.
    pub raw_manifest: Option<serde_json::Value>,
}

/// Parsed-and-validated manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    UpToDate { latest: String },
    Available(Box<AvailableRelease>),
}

/// Updater target keys matching `tauri-plugin-updater` for the current build.
pub fn current_updater_targets() -> &'static [&'static str] {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        &["darwin-aarch64-app", "darwin-aarch64"]
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        &["darwin-x86_64-app", "darwin-x86_64"]
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        &[
            "windows-x86_64-nsis",
            "windows-x86_64-msi",
            "windows-x86_64",
        ]
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        &["linux-x86_64-appimage", "linux-x86_64"]
    }
    #[cfg(not(any(
        all(
            target_os = "macos",
            any(target_arch = "aarch64", target_arch = "x86_64")
        ),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
    )))]
    {
        &[]
    }
}

fn contains_encoded_traversal_or_slash(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains("..")
        || lower.contains('\\')
        || lower.contains("%2e")
        || lower.contains("%5c")
        || lower.contains("%2f")
}

fn parse_strict_https_url(raw: &str) -> Option<url::Url> {
    if raw.is_empty()
        || raw
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return None;
    }
    Some(parsed)
}

/// Strict validator for `platforms.*.url` inside `latest.json`: MUST be an
/// HTTPS URL on `github.com` scoped strictly to
/// `/cortexuvula/clip-ocr/releases/download/v{version}/<asset>` with no query,
/// fragment, or path traversal (raw or percent-encoded).
pub fn is_allowed_manifest_asset_url(url_str: &str, version: &str) -> bool {
    if parse_version(version).is_none() {
        return false;
    }
    let Some(parsed) = parse_strict_https_url(url_str) else {
        return false;
    };
    if parsed.host_str() != Some("github.com")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    // Check raw path before normalization too, so `v0.5.0/../evil` or `%2e%2e`
    // is never normalized into a valid path by the URL parser.
    let expected_raw_prefix = format!("https://github.com{GITHUB_DOWNLOAD_PATH_PREFIX}v{version}/");
    let Some(raw_rest) = url_str.strip_prefix(&expected_raw_prefix) else {
        return false;
    };
    if raw_rest.is_empty()
        || raw_rest.starts_with('/')
        || raw_rest.contains('/')
        || contains_encoded_traversal_or_slash(raw_rest)
    {
        return false;
    }
    let expected_path_prefix = format!("{GITHUB_DOWNLOAD_PATH_PREFIX}v{version}/");
    parsed
        .path()
        .strip_prefix(&expected_path_prefix)
        .is_some_and(|file| !file.is_empty() && !file.contains('/') && file != "." && file != "..")
}

/// Is `url` an HTTPS URL under ClipOCR's GitHub releases download path or one
/// of the allowlisted GitHub release CDN hosts? Used for redirect validation
/// in both update checks and `tauri-plugin-updater` downloads.
pub fn is_allowed_download_url(url_str: &str) -> bool {
    let Some(parsed) = parse_strict_https_url(url_str) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host == "github.com" {
        let expected_raw_prefix = format!("https://github.com{GITHUB_DOWNLOAD_PATH_PREFIX}");
        let Some(raw_after_host) = url_str.strip_prefix(&expected_raw_prefix) else {
            return false;
        };
        let raw_path_tail = raw_after_host.split(['?', '#']).next().unwrap_or("");
        if raw_path_tail.is_empty()
            || raw_path_tail.starts_with('/')
            || contains_encoded_traversal_or_slash(raw_path_tail)
        {
            return false;
        }
        return parsed
            .path()
            .strip_prefix(GITHUB_DOWNLOAD_PATH_PREFIX)
            .is_some_and(|rest| {
                !rest.is_empty()
                    && !rest.starts_with('/')
                    && rest.split('/').all(|seg| seg != "." && seg != "..")
            });
    }
    if CDN_REDIRECT_HOSTS.contains(&host) {
        let Some(after_scheme) = url_str.strip_prefix("https://") else {
            return false;
        };
        let Some((raw_authority, raw_after_host)) = after_scheme.split_once('/') else {
            return false;
        };
        if raw_authority != host {
            return false;
        }
        let raw_path_tail = raw_after_host.split(['?', '#']).next().unwrap_or("");
        if raw_path_tail.is_empty() || contains_encoded_traversal_or_slash(raw_path_tail) {
            return false;
        }
        let path = parsed.path();
        if path.len() <= 1 || contains_encoded_traversal_or_slash(path) {
            return false;
        }
        return path.split('/').all(|seg| seg != "." && seg != "..");
    }
    false
}

/// Validate a redirect target: absolute HTTPS URL whose host is on the
/// allowlist. Relative locations are rejected (the endpoint never sends
/// them; if it ever does, failing closed is correct).
fn validate_redirect(location: &str) -> Result<String, CheckReason> {
    if is_allowed_download_url(location) {
        return Ok(location.to_owned());
    }
    Err(CheckReason::Unavailable)
}

/// Sanitize release notes into bounded plain text (`<= MAX_NOTES_CHARS` chars)
/// stripped of control characters.
pub fn sanitize_notes(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let cleaned: String = normalized
        .chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let count = trimmed.chars().count();
    if count <= MAX_NOTES_CHARS {
        Some(trimmed.to_owned())
    } else {
        let mut truncated: String = trimmed.chars().take(MAX_NOTES_CHARS - 1).collect();
        while truncated.ends_with(char::is_whitespace) {
            truncated.pop();
        }
        truncated.push('…');
        Some(truncated)
    }
}

fn sanitize_pub_date(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 || trimmed.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Parse and validate the manifest body (both the legacy `{version, notes_url}`
/// shape and the unified Tauri updater `latest.json` / `beta.json` with `notes`,
/// `pub_date`, and `platforms`). Any deviation — size, JSON shape, version
/// grammar, channel eligibility, `notes_url` tag binding, or non-allowlisted
/// platform URL — fails closed.
fn parse_manifest_for_channel(
    body: &[u8],
    current_version: &str,
    channel: UpdateChannel,
) -> Result<CheckOutcome, CheckReason> {
    if body.len() > MAX_BODY_BYTES {
        return Err(CheckReason::Unavailable);
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PlatformArtifact {
        signature: String,
        url: String,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Manifest {
        version: String,
        notes_url: String,
        #[serde(default)]
        notes: Option<String>,
        #[serde(default)]
        pub_date: Option<String>,
        #[serde(default)]
        platforms: Option<std::collections::BTreeMap<String, PlatformArtifact>>,
    }
    let manifest: Manifest = serde_json::from_slice(body).map_err(|_| CheckReason::Unavailable)?;
    let Some(manifest_version) = parse_version(&manifest.version) else {
        return Err(CheckReason::Unavailable);
    };
    // Stable channel strictly ignores/rejects prerelease manifests while still
    // letting a prerelease client (e.g. 0.9.0-rc.1) upgrade to a stable release.
    if channel == UpdateChannel::Stable && manifest_version.is_prerelease() {
        return Err(CheckReason::Unavailable);
    }
    // notes_url: bind strictly to the canonical release-tag URL for this exact
    // manifest version (matching release.yml), so a manifest cannot advertise
    // one version while linking to an unrelated tag or non-canonical URL.
    let expected_notes_url = format!("{TAG_URL_PREFIX}{}", manifest.version);
    if !is_canonical_release_url(&manifest.notes_url) || manifest.notes_url != expected_notes_url {
        return Err(CheckReason::Unavailable);
    }
    let mut has_platform_artifact = false;
    if let Some(platforms) = &manifest.platforms {
        for artifact in platforms.values() {
            if artifact.signature.trim().is_empty()
                || !is_allowed_manifest_asset_url(&artifact.url, &manifest.version)
            {
                return Err(CheckReason::Unavailable);
            }
        }
        has_platform_artifact = current_updater_targets()
            .iter()
            .any(|target| platforms.contains_key(*target));
    }
    match is_newer(&manifest.version, current_version) {
        Some(true) => {
            let raw_manifest = if manifest.platforms.is_some() {
                serde_json::from_slice::<serde_json::Value>(body).ok()
            } else {
                None
            };
            Ok(CheckOutcome::Available(Box::new(AvailableRelease {
                version: manifest.version,
                notes_url: manifest.notes_url,
                notes: sanitize_notes(manifest.notes),
                pub_date: sanitize_pub_date(manifest.pub_date),
                has_platform_artifact,
                raw_manifest,
            })))
        }
        Some(false) => Ok(CheckOutcome::UpToDate {
            latest: manifest.version,
        }),
        None => Err(CheckReason::Unavailable),
    }
}

enum FetchError {
    NotFound,
    Other(CheckReason, Option<Duration>),
}

impl FetchError {
    fn into_check_err(self) -> (CheckReason, Option<Duration>) {
        match self {
            FetchError::NotFound => (CheckReason::Unavailable, None),
            FetchError::Other(reason, retry_after) => (reason, retry_after),
        }
    }
}

fn fetch_manifest_once(
    transport: &dyn UpdateTransport,
    start_url: &str,
    current_version: &str,
    channel: UpdateChannel,
    deadline: Instant,
) -> Result<CheckOutcome, FetchError> {
    let mut url = start_url.to_owned();
    for hop in 0..=MAX_REDIRECT_HOPS {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(FetchError::Other(CheckReason::Connection, None));
        };
        if remaining.is_zero() {
            return Err(FetchError::Other(CheckReason::Connection, None));
        }
        let hop_timeout = REQUEST_TIMEOUT.min(remaining);
        let resp = transport
            .get(&url, hop_timeout, MAX_BODY_BYTES)
            .map_err(|e| FetchError::Other(from_transport(e), None))?;
        match resp.status {
            200 => {
                return parse_manifest_for_channel(&resp.body, current_version, channel)
                    .map_err(|r| FetchError::Other(r, None));
            }
            301 | 302 | 303 | 307 | 308 => {
                if hop == MAX_REDIRECT_HOPS {
                    return Err(FetchError::Other(CheckReason::Unavailable, None));
                }
                let Some(location) = resp.location else {
                    return Err(FetchError::Other(CheckReason::Unavailable, None));
                };
                url = validate_redirect(&location).map_err(|r| FetchError::Other(r, None))?;
            }
            404 => return Err(FetchError::NotFound),
            429 => {
                return Err(FetchError::Other(
                    CheckReason::RateLimited,
                    resp.retry_after,
                ))
            }
            500..=599 => return Err(FetchError::Other(CheckReason::Unavailable, None)),
            _ => return Err(FetchError::Other(CheckReason::Unavailable, None)),
        }
    }
    Err(FetchError::Other(CheckReason::Unavailable, None))
}

fn outcome_version(outcome: &CheckOutcome) -> Option<Version> {
    match outcome {
        CheckOutcome::Available(rel) => parse_version(&rel.version),
        CheckOutcome::UpToDate { latest } => parse_version(latest),
    }
}

fn pick_higher_outcome(beta: CheckOutcome, stable: CheckOutcome) -> CheckOutcome {
    match (outcome_version(&beta), outcome_version(&stable)) {
        (Some(vb), Some(vs)) if vb > vs => beta,
        (Some(_), Some(_)) => stable,
        (Some(_), None) => beta,
        (None, _) => stable,
    }
}

/// One complete check for the given channel: manual redirect handling across
/// allowlisted hosts, bounded body, overall deadline across hops, typed
/// failure for everything else. `Retry-After` (429) is surfaced for the
/// backoff override.
///
/// - `Stable`: checks `ENDPOINT` (`latest.json`) and rejects prereleases.
/// - `Beta`: checks `BETA_ENDPOINT` (`beta.json`); falls back to `ENDPOINT`
///   (`latest.json`) on 404, and when `beta.json` succeeds also consults
///   `latest.json` so the highest eligible version always wins.
pub fn check_once_for_channel(
    transport: &dyn UpdateTransport,
    current_version: &str,
    channel: UpdateChannel,
) -> Result<CheckOutcome, (CheckReason, Option<Duration>)> {
    let deadline = Instant::now() + CHECK_TOTAL_TIMEOUT;
    match channel {
        UpdateChannel::Stable => {
            fetch_manifest_once(transport, ENDPOINT, current_version, channel, deadline)
                .map_err(FetchError::into_check_err)
        }
        UpdateChannel::Beta => {
            match fetch_manifest_once(transport, BETA_ENDPOINT, current_version, channel, deadline)
            {
                Err(FetchError::NotFound) => {
                    fetch_manifest_once(transport, ENDPOINT, current_version, channel, deadline)
                        .map_err(FetchError::into_check_err)
                }
                Err(FetchError::Other(reason, retry_after)) => Err((reason, retry_after)),
                Ok(beta_outcome) => {
                    match fetch_manifest_once(
                        transport,
                        ENDPOINT,
                        current_version,
                        channel,
                        deadline,
                    ) {
                        Ok(stable_outcome) => Ok(pick_higher_outcome(beta_outcome, stable_outcome)),
                        Err(_) => Ok(beta_outcome),
                    }
                }
            }
        }
    }
}

/// One complete check on the default (`Stable`) channel.
pub fn check_once(
    transport: &dyn UpdateTransport,
    current_version: &str,
) -> Result<CheckOutcome, (CheckReason, Option<Duration>)> {
    check_once_for_channel(transport, current_version, UpdateChannel::Stable)
}

fn from_transport(e: TransportError) -> CheckReason {
    match e {
        TransportError::Offline => CheckReason::Offline,
        TransportError::Connection => CheckReason::Connection,
        TransportError::Tls => CheckReason::Tls,
    }
}

/// Pure schedule for automatic checks. All instants are injected so the
/// rules are unit-testable.
#[derive(Debug, Clone)]
pub struct Cadence {
    pub launch: Instant,
    pub last_attempt: Option<Instant>,
    pub last_success: Option<Instant>,
    pub failures: u32,
    /// A `Retry-After` longer than the standard backoff extends the wait.
    pub retry_after_override: Option<Duration>,
    /// Single jitter drawn once per cadence window (never re-rolled on ticks).
    pub jitter: Duration,
}

impl Cadence {
    /// Standard backoff after `failures` consecutive failures: 6h, 12h,
    /// 24h — extended by a longer `Retry-After` when the service sent one.
    pub fn effective_backoff(&self) -> Duration {
        let idx = usize::try_from(self.failures.saturating_sub(1))
            .unwrap_or(BACKOFF_LADDER.len() - 1)
            .min(BACKOFF_LADDER.len() - 1);
        let mut backoff = BACKOFF_LADDER[idx];
        if let Some(ra) = self.retry_after_override {
            backoff = backoff.max(ra);
        }
        backoff
    }

    /// Whether an AUTOMATIC check is due NOW using this window's persisted
    /// `self.jitter`.
    pub fn due(&self, now: Instant, check_in_flight: bool, capture_busy: bool) -> bool {
        self.due_with_jitter(now, self.jitter, check_in_flight, capture_busy)
    }

    /// Whether an AUTOMATIC check is due NOW for an explicit `jitter`. Never
    /// while a check is in flight or a capture/OCR lease is held (defer, do
    /// not catch up). Jitter only ever ADDS delay, so the 24h minimum holds.
    /// All deadline arithmetic is checked: an `Instant + Duration` sum that
    /// does not fit defers the check (returns false) instead of panicking — a
    /// panic in the resident tick loop would kill periodic checks until restart.
    pub fn due_with_jitter(
        &self,
        now: Instant,
        jitter: Duration,
        check_in_flight: bool,
        capture_busy: bool,
    ) -> bool {
        if check_in_flight || capture_busy {
            return false;
        }
        let Some(launch_gate) = self
            .launch
            .checked_add(MIN_DELAY_AFTER_LAUNCH)
            .and_then(|t| t.checked_add(jitter))
        else {
            return false; // unrepresentable gate: defer
        };
        if now < launch_gate {
            return false;
        }
        let deadline = match (self.failures, self.last_success, self.last_attempt) {
            // Healthy: once per 24h since the last SUCCESS.
            (0, Some(t), _) => t.checked_add(CHECK_INTERVAL),
            // Failure ladder: since the last ATTEMPT, 6h/12h/24h
            // (or a longer Retry-After).
            (f, _, Some(t)) if f > 0 => t.checked_add(self.effective_backoff()),
            // Never attempted: gated only by the launch delay above.
            _ => return true,
        };
        match deadline.and_then(|d| d.checked_add(jitter)) {
            Some(d) => now >= d,
            // Unrepresentable deadline (extreme Retry-After): defer,
            // never panic.
            None => false,
        }
    }
}

/// Tray/Settings-visible update state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    /// Opt-out and no check has ever been made.
    Off,
    /// Automatic checks enabled, none run yet (or none since enabling).
    NotChecked,
    Checking,
    UpToDate {
        latest: String,
    },
    Available {
        latest: String,
    },
    Downloading {
        latest: String,
        percent: Option<u8>,
        downloaded_bytes: Option<u64>,
        total_bytes: Option<u64>,
    },
    Installing {
        latest: String,
    },
    Failed {
        reason: CheckReason,
    },
}

impl UpdateStatus {
    /// Exact tray row strings (ui-consultant contract).
    pub fn tray_label(&self) -> String {
        match self {
            UpdateStatus::Off => "Updates: Off".into(),
            UpdateStatus::NotChecked => "Updates: Not checked".into(),
            UpdateStatus::Checking => "Updates: Checking…".into(),
            UpdateStatus::UpToDate { .. } => "Updates: Up to date".into(),
            UpdateStatus::Available { latest } => format!("Update available: v{latest}"),
            UpdateStatus::Downloading {
                latest,
                percent: Some(pct),
                ..
            } => format!("Downloading v{latest}… {pct}%"),
            UpdateStatus::Downloading {
                latest,
                percent: None,
                ..
            } => format!("Downloading v{latest}…"),
            UpdateStatus::Installing { latest } => format!("Installing v{latest}…"),
            UpdateStatus::Failed { reason } if reason.phase() == FailurePhase::Install => {
                "Updates: Update failed".into()
            }
            UpdateStatus::Failed { .. } => "Updates: Check failed".into(),
        }
    }
}

/// Atomic snapshot of [`UpdateManager`] state for constructing `UpdateView`.
#[derive(Debug, Clone)]
pub struct UpdateSnapshot {
    pub seq: u64,
    pub enabled: bool,
    pub channel: UpdateChannel,
    pub status: UpdateStatus,
    pub available: Option<AvailableRelease>,
    pub skipped_version: Option<String>,
    pub is_skipped: bool,
    pub last_checked_iso: Option<String>,
    pub pending_manual: bool,
    pub can_install: bool,
    pub can_cancel: bool,
}

/// Outcome of a manual check request from Settings/tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualRequestOutcome {
    /// Queued and ready to start immediately.
    Queued,
    /// Queued, waiting for an active capture or confirmation dialog to finish.
    Deferred,
    /// Ignored because a check started within [`MANUAL_REQUEST_WINDOW`].
    Throttled { retry_after_secs: u32 },
    /// A check, download, or install is already running.
    Busy,
}

/// Strictly local cadence timestamps and user-muted version persisted across
/// restarts. Contains ONLY local Unix epoch seconds and an optional user-chosen
/// skipped version — never server-issued tokens or ETags — preserving the
/// zero-install-id privacy contract.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PersistedCadence {
    last_success_epoch: Option<u64>,
    backoff_until_epoch: Option<u64>,
    #[serde(default)]
    pub skipped_version: Option<String>,
}

const MAX_CADENCE_FILE_BYTES: u64 = 4096;

fn load_persisted_cadence(path: &Path) -> Option<PersistedCadence> {
    use std::io::Read;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_CADENCE_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_CADENCE_FILE_BYTES {
        return None;
    }
    toml::from_str(&text).ok()
}

fn save_persisted_cadence(path: &Path, state: &PersistedCadence) {
    use std::io::Write;
    let Ok(text) = toml::to_string_pretty(state) else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    let tmp = parent.join(format!("update-cadence-{}.tmp", uuid::Uuid::new_v4()));
    let _cleanup = crate::storage::RemoveOnDrop(tmp.clone());
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let Ok(mut file) = opts.open(&tmp) else {
        return;
    };
    if file.write_all(text.as_bytes()).is_err() || file.sync_all().is_err() {
        return;
    }
    drop(file);
    if std::fs::rename(&tmp, path).is_ok() {
        #[cfg(unix)]
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
}

fn persisted_not_before(
    persisted: &PersistedCadence,
    now_epoch: u64,
    now_inst: Instant,
) -> Option<Instant> {
    let mut wait_secs = 0u64;
    if let Some(last_ok) = persisted.last_success_epoch {
        if last_ok > 0 && last_ok <= now_epoch {
            let elapsed = now_epoch - last_ok;
            if elapsed < CHECK_INTERVAL.as_secs() {
                wait_secs = wait_secs.max(CHECK_INTERVAL.as_secs() - elapsed);
            }
        }
    }
    if let Some(backoff_until) = persisted.backoff_until_epoch {
        if backoff_until > now_epoch {
            // Clamp persisted backoff to MAX_RETRY_AFTER so clock jumps or a
            // hand-edited file cannot stall automatic checks indefinitely.
            let rem = (backoff_until - now_epoch).min(MAX_RETRY_AFTER.as_secs());
            wait_secs = wait_secs.max(rem);
        }
    }
    (wait_secs > 0)
        .then(|| now_inst.checked_add(Duration::from_secs(wait_secs)))
        .flatten()
}

struct DownloadCancelHandle {
    tx: tokio::sync::oneshot::Sender<()>,
    cancelled: Arc<AtomicBool>,
    completed: Arc<AtomicBool>,
}

struct ManagerInner {
    seq: u64,
    enabled: bool,
    channel: UpdateChannel,
    status: UpdateStatus,
    available: Option<AvailableRelease>,
    skipped_version: Option<String>,
    last_success: Option<String>,
    last_success_iso: Option<String>,
    last_success_epoch: Option<u64>,
    backoff_until_epoch: Option<u64>,
    cadence: Cadence,
    /// Earliest instant an automatic check may run based on persisted local
    /// cadence timestamps; cleared once any check finishes in this process.
    persisted_not_before: Option<Instant>,
    state_path: Option<PathBuf>,
    /// Set by the tray action / Settings button; consumed by the next tick.
    pending_manual: bool,
    /// When the last check STARTED. Re-arming a manual request inside
    /// this window is ignored, so a webview tight loop becomes a trickle.
    last_started: Option<Instant>,
    /// Active cancellation handle while `status` is `Downloading`.
    download_cancel: Option<DownloadCancelHandle>,
}

impl ManagerInner {
    fn bump_seq(&mut self) {
        self.seq = self.seq.saturating_add(1);
    }

    fn persisted_state(&self) -> PersistedCadence {
        PersistedCadence {
            last_success_epoch: self.last_success_epoch,
            backoff_until_epoch: self.backoff_until_epoch,
            skipped_version: self.skipped_version.clone(),
        }
    }
}

/// A manual check request inside this window of the last started check is
/// ignored (anti-spam for repeated UI requests).
pub const MANUAL_REQUEST_WINDOW: Duration = Duration::from_secs(30);

/// Resident-side manager. Checks and installs are single-flighted through the
/// SAME [`InFlightGuard`] machinery the capture pipeline uses.
pub struct UpdateManager {
    inner: Arc<Mutex<ManagerInner>>,
    /// In-flight flag for the CHECK (not the capture).
    check_flag: Arc<AtomicBool>,
    /// In-flight flag for an active download/install.
    install_flag: Arc<AtomicBool>,
    /// True while the native update confirmation dialog is open; suppresses
    /// concurrent ticks so `Available` cannot transition while awaiting user confirmation.
    prompt_flag: Arc<AtomicBool>,
    transport: Arc<dyn UpdateTransport>,
    current_version: &'static str,
}

impl UpdateManager {
    pub fn new(transport: Arc<dyn UpdateTransport>, enabled: bool) -> Self {
        Self::with_version(transport, enabled, env!("CARGO_PKG_VERSION"))
    }

    pub fn with_version(
        transport: Arc<dyn UpdateTransport>,
        enabled: bool,
        current_version: &'static str,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ManagerInner {
                seq: 1,
                enabled,
                channel: UpdateChannel::Stable,
                status: if enabled {
                    UpdateStatus::NotChecked
                } else {
                    UpdateStatus::Off
                },
                available: None,
                skipped_version: None,
                last_success: None,
                last_success_iso: None,
                last_success_epoch: None,
                backoff_until_epoch: None,
                cadence: Cadence {
                    launch: Instant::now(),
                    last_attempt: None,
                    last_success: None,
                    failures: 0,
                    retry_after_override: None,
                    jitter: current_jitter(),
                },
                persisted_not_before: None,
                state_path: None,
                pending_manual: false,
                last_started: None,
                download_cancel: None,
            })),
            check_flag: Arc::new(AtomicBool::new(false)),
            install_flag: Arc::new(AtomicBool::new(false)),
            prompt_flag: Arc::new(AtomicBool::new(false)),
            transport,
            current_version,
        }
    }

    /// Attach a local cadence state file (`last_success_epoch` and
    /// `backoff_until_epoch` only — zero server tokens/ETags). Fails open if
    /// the file is missing or unreadable/corrupt.
    pub fn with_state_path(self, path: PathBuf) -> Self {
        let now_sys = SystemTime::now();
        let now_inst = Instant::now();
        self.load_state_at(path, now_sys, now_inst)
    }

    /// Configure the initial release channel before starting checks.
    pub fn with_channel(self, channel: UpdateChannel) -> Self {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.channel = channel;
        }
        self
    }

    pub fn channel(&self) -> UpdateChannel {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).channel
    }

    /// Update the active release channel. When the channel changes and no
    /// download or install is currently in flight, stale check state and
    /// cadence throttle are cleared so the user can check the new channel
    /// immediately.
    pub fn set_channel(&self, channel: UpdateChannel) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.channel == channel {
            return;
        }
        inner.channel = channel;
        if !matches!(
            inner.status,
            UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
        ) {
            inner.available = None;
            inner.status = if inner.enabled {
                UpdateStatus::NotChecked
            } else {
                UpdateStatus::Off
            };
            inner.last_started = None;
            inner.persisted_not_before = None;
            inner.cadence.last_success = None;
            inner.cadence.last_attempt = None;
            inner.cadence.failures = 0;
            inner.cadence.retry_after_override = None;
        }
        inner.bump_seq();
    }

    pub fn skipped_version(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .skipped_version
            .clone()
    }

    /// Persist a user-muted version in `update-cadence.toml` so passive update
    /// banners/notifications stay quiet until a newer version is published.
    /// Returns `false` if `version` is not a valid SemVer string.
    pub fn skip_version(&self, version: &str) -> bool {
        if parse_version(version).is_none() {
            return false;
        }
        let to_persist = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.skipped_version = Some(version.to_owned());
            inner.bump_seq();
            inner
                .state_path
                .clone()
                .map(|p| (p, inner.persisted_state()))
        };
        if let Some((path, persisted)) = to_persist {
            save_persisted_cadence(&path, &persisted);
        }
        true
    }

    /// Clear any persisted skipped version and update `update-cadence.toml`.
    pub fn clear_skipped_version(&self) {
        let to_persist = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.skipped_version.is_none() {
                return;
            }
            inner.skipped_version = None;
            inner.bump_seq();
            inner
                .state_path
                .clone()
                .map(|p| (p, inner.persisted_state()))
        };
        if let Some((path, persisted)) = to_persist {
            save_persisted_cadence(&path, &persisted);
        }
    }

    fn load_state_at(self, path: PathBuf, now_sys: SystemTime, now_inst: Instant) -> Self {
        let loaded = load_persisted_cadence(&path);
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.state_path = Some(path);
            inner.cadence.launch = now_inst;
            if let Some(persisted) = loaded {
                let now_epoch = now_sys
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                if let Some(epoch) = persisted.last_success_epoch {
                    if epoch > 0 && epoch <= now_epoch {
                        let ts = UNIX_EPOCH + Duration::from_secs(epoch);
                        inner.last_success_epoch = Some(epoch);
                        inner.last_success = Some(format_utc(ts));
                        inner.last_success_iso = Some(format_utc_iso(ts));
                    }
                }
                inner.persisted_not_before = persisted_not_before(&persisted, now_epoch, now_inst);
                inner.backoff_until_epoch = persisted.backoff_until_epoch;
                inner.skipped_version = persisted
                    .skipped_version
                    .filter(|v| parse_version(v).is_some());
            }
        }
        self
    }

    pub fn set_enabled(&self, enabled: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let changed = inner.enabled != enabled;
        inner.enabled = enabled;
        // Move between Off and NotChecked when nothing has been observed yet;
        // a known result stays visible (it is still true information).
        if enabled && inner.status == UpdateStatus::Off {
            inner.status = UpdateStatus::NotChecked;
        } else if !enabled && inner.status == UpdateStatus::NotChecked {
            inner.status = UpdateStatus::Off;
        }
        if changed {
            inner.bump_seq();
        }
    }

    /// Acquire the single-flight guard for the native update confirmation
    /// dialog. While held, [`UpdateManager::tick`] defers all update checks so
    /// the confirmed `Available` state cannot race or be clobbered.
    pub fn acquire_confirmation_guard(&self) -> Option<InFlightGuard> {
        InFlightGuard::acquire(&self.prompt_flag)
    }

    /// User asked for a check (tray / Settings). Returns a typed outcome so
    /// the UI can distinguish started vs deferred vs throttled vs busy.
    pub fn request_manual_checked(&self, now: Instant, capture_busy: bool) -> ManualRequestOutcome {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if self.check_flag.load(Ordering::SeqCst)
            || matches!(
                inner.status,
                UpdateStatus::Checking
                    | UpdateStatus::Downloading { .. }
                    | UpdateStatus::Installing { .. }
            )
        {
            return ManualRequestOutcome::Busy;
        }
        if let Some(t) = inner.last_started {
            let elapsed = now.saturating_duration_since(t);
            if elapsed < MANUAL_REQUEST_WINDOW {
                let rem = MANUAL_REQUEST_WINDOW - elapsed;
                let secs = rem.as_secs() + u64::from(rem.subsec_nanos() > 0);
                return ManualRequestOutcome::Throttled {
                    retry_after_secs: u32::try_from(secs.max(1)).unwrap_or(30),
                };
            }
        }
        inner.pending_manual = true;
        inner.bump_seq();
        if capture_busy || self.prompt_flag.load(Ordering::SeqCst) {
            ManualRequestOutcome::Deferred
        } else {
            ManualRequestOutcome::Queued
        }
    }

    /// Convenience wrapper for callers that only need to queue a manual check.
    pub fn request_manual(&self) {
        let _ = self.request_manual_checked(Instant::now(), false);
    }

    /// Begin a user-confirmed download. Allowed from `Available { latest }` or
    /// `Failed { reason }` (install phase) when `available` matches `latest`.
    /// Returns an RAII [`InstallLease`] (recovering on panic/early drop) plus a
    /// cancellation receiver triggered by [`Self::cancel_download`].
    pub fn begin_download(
        &self,
        latest: String,
    ) -> Option<(InstallLease, tokio::sync::oneshot::Receiver<()>)> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let allowed = match &inner.status {
            UpdateStatus::Available { latest: current } => *current == latest,
            UpdateStatus::Failed { reason } if reason.phase() == FailurePhase::Install => inner
                .available
                .as_ref()
                .is_some_and(|a| a.version == latest),
            _ => false,
        };
        if !allowed {
            return None;
        }
        let guard = InFlightGuard::acquire(&self.install_flag)?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let completed = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        inner.pending_manual = false;
        inner.download_cancel = Some(DownloadCancelHandle {
            tx,
            cancelled: cancelled.clone(),
            completed: completed.clone(),
        });
        inner.status = UpdateStatus::Downloading {
            latest,
            percent: None,
            downloaded_bytes: Some(0),
            total_bytes: None,
        };
        inner.bump_seq();
        Some((
            InstallLease {
                inner: self.inner.clone(),
                completed,
                cancelled,
                on_abnormal_drop: None,
                _guard: guard,
            },
            rx,
        ))
    }

    /// Cancel an active download (never allowed once `Installing` begins).
    /// Reverts `Downloading` -> `Available` while preserving release metadata.
    pub fn cancel_download(&self) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let latest = match &inner.status {
            UpdateStatus::Downloading { latest, .. } => latest.clone(),
            _ => return false,
        };
        if let Some(handle) = inner.download_cancel.take() {
            handle.cancelled.store(true, Ordering::SeqCst);
            handle.completed.store(true, Ordering::SeqCst);
            let _ = handle.tx.send(());
        }
        inner.status = UpdateStatus::Available { latest };
        inner.bump_seq();
        true
    }

    /// Update download progress percentage (`0..=100`) and byte counters while
    /// in `Downloading`.
    pub fn set_download_progress(
        &self,
        latest: &str,
        percent: Option<u8>,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let UpdateStatus::Downloading {
            latest: cur,
            percent: cur_pct,
            downloaded_bytes: cur_dl,
            total_bytes: cur_total,
        } = &mut inner.status
        {
            if cur == latest {
                *cur_pct = percent.map(|p| p.min(100));
                *cur_dl = Some(downloaded_bytes);
                *cur_total = total_bytes;
                inner.bump_seq();
            }
        }
    }

    /// Transition `Downloading` -> `Installing` AFTER download and Ed25519
    /// signature verification succeed. Clears the cancellation handle so the
    /// disk swap cannot be interrupted. Returns `false` if cancelled first.
    pub fn begin_install(&self, lease: &InstallLease, latest: String) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if lease.is_cancelled() {
            return false;
        }
        match &inner.status {
            UpdateStatus::Downloading { latest: cur, .. } if *cur == latest => {}
            _ => return false,
        }
        inner.download_cancel = None;
        inner.status = UpdateStatus::Installing { latest };
        inner.bump_seq();
        true
    }

    /// Record a download, signature-verification, or installation failure.
    /// Preserves `available` release metadata and clears `last_started` so the
    /// user can retry immediately without hitting the 30s manual check window.
    /// Returns `false` without mutating state if the download was already
    /// cancelled by the user (preventing a cancel-vs-failure race from
    /// clobbering `Available` into `Failed`).
    pub fn fail_install(&self, lease: &InstallLease, reason: CheckReason) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if lease.is_cancelled() {
            lease.mark_completed();
            return false;
        }
        lease.mark_completed();
        inner.download_cancel = None;
        inner.last_started = None;
        inner.status = UpdateStatus::Failed { reason };
        inner.bump_seq();
        true
    }

    /// True while a signed self-update is downloading (cancellable; captures
    /// and explicit Quit remain allowed).
    pub fn is_downloading(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        matches!(inner.status, UpdateStatus::Downloading { .. })
    }

    /// True ONLY during the non-cancellable install swap (`Installing`), when
    /// captures and user Quit must be blocked.
    pub fn is_applying_install(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        matches!(inner.status, UpdateStatus::Installing { .. })
    }

    /// True while a signed self-update is either downloading or installing.
    pub fn is_installing(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        matches!(
            inner.status,
            UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
        )
    }

    /// Whether in-app signed self-update & restart is supported for the
    /// current platform/packaging (macOS writable `.app` bundle not under
    /// Gatekeeper AppTranslocation, Windows x64, and Linux x64 AppImage).
    pub fn self_update_supported() -> bool {
        let exe = std::env::current_exe().ok();
        let appimage = std::env::var_os("APPIMAGE");
        Self::self_update_supported_for(exe.as_deref(), appimage.as_deref(), |dir| {
            !is_readonly_mount(dir)
        })
    }

    fn self_update_supported_for(
        exe_path: Option<&Path>,
        appimage_env: Option<&OsStr>,
        is_writable_mount: impl FnOnce(&Path) -> bool,
    ) -> bool {
        #[cfg(all(
            target_os = "macos",
            any(target_arch = "aarch64", target_arch = "x86_64")
        ))]
        {
            let _ = appimage_env;
            macos_bundle_self_update_supported(exe_path, is_writable_mount)
        }
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        {
            let _ = (exe_path, appimage_env, is_writable_mount);
            true
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            let _ = (exe_path, is_writable_mount);
            appimage_env.is_some_and(|v| !v.is_empty())
        }
        #[cfg(not(any(
            all(
                target_os = "macos",
                any(target_arch = "aarch64", target_arch = "x86_64")
            ),
            all(target_os = "windows", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "x86_64"),
        )))]
        {
            let _ = (exe_path, appimage_env, is_writable_mount);
            false
        }
    }

    pub fn snapshot(&self) -> UpdateSnapshot {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let base_supported = Self::self_update_supported();
        let can_install = base_supported
            && inner
                .available
                .as_ref()
                .is_none_or(|a| a.has_platform_artifact);
        let can_cancel = matches!(inner.status, UpdateStatus::Downloading { .. })
            && inner.download_cancel.is_some();
        let is_skipped = inner
            .available
            .as_ref()
            .zip(inner.skipped_version.as_ref())
            .is_some_and(|(avail, skipped)| avail.version == *skipped);
        UpdateSnapshot {
            seq: inner.seq,
            enabled: inner.enabled,
            channel: inner.channel,
            status: inner.status.clone(),
            available: inner.available.clone(),
            skipped_version: inner.skipped_version.clone(),
            is_skipped,
            last_checked_iso: inner.last_success_iso.clone(),
            pending_manual: inner.pending_manual,
            can_install,
            can_cancel,
        }
    }

    pub fn status(&self) -> UpdateStatus {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .clone()
    }

    pub fn available(&self) -> Option<AvailableRelease> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .available
            .clone()
    }

    pub fn notes_url(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .available
            .as_ref()
            .map(|a| a.notes_url.clone())
    }

    pub fn last_success(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_success
            .clone()
    }

    /// Resident tick: decide whether to START a check now using the cadence
    /// window's persisted jitter. Returns the guard holder when a check should
    /// run on a blocking thread.
    pub fn tick(&self, now: Instant, capture_busy: bool) -> Option<CheckLease> {
        let jitter = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cadence
            .jitter;
        self.tick_with_jitter(now, jitter, capture_busy)
    }

    fn tick_with_jitter(
        &self,
        now: Instant,
        jitter: Duration,
        capture_busy: bool,
    ) -> Option<CheckLease> {
        // ANY check (manual or automatic) defers while a capture is active,
        // a confirmation dialog is open, or another check is in flight — never
        // compete with OCR or clobber a pending confirmation dialog.
        let in_flight = self.check_flag.load(Ordering::SeqCst);
        let prompt_open = self.prompt_flag.load(Ordering::SeqCst);
        if capture_busy || in_flight || prompt_open {
            return None; // pending flags survive the deferral
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            inner.status,
            UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
        ) {
            return None;
        }
        let manual = inner.pending_manual;
        let persisted_ready = match inner.persisted_not_before {
            Some(not_before) => not_before
                .checked_add(jitter)
                .is_some_and(|gate| now >= gate),
            None => true,
        };
        let auto = inner.enabled
            && persisted_ready
            && inner
                .cadence
                .due_with_jitter(now, jitter, in_flight, capture_busy);
        if !manual && !auto {
            return None;
        }
        let Some(guard) = InFlightGuard::acquire(&self.check_flag) else {
            return None; // one check in flight
        };
        let channel = inner.channel;
        inner.pending_manual = false;
        inner.last_started = Some(now);
        inner.status = UpdateStatus::Checking;
        inner.bump_seq();
        Some(CheckLease {
            inner: self.inner.clone(),
            manual,
            channel,
            completed: AtomicBool::new(false),
            _guard: guard,
        })
    }

    /// Run the check (blocking thread, holding the [`CheckLease`]).
    /// Records the outcome; a failure is never recorded as up to date.
    /// Background check failures preserve any already-known `Available` release
    /// so transient offline blips do not discard a pending update notice.
    pub fn run_check(&self, lease: &CheckLease, now_utc: SystemTime) {
        let result =
            check_once_for_channel(self.transport.as_ref(), self.current_version, lease.channel);
        let now_epoch = now_utc
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let to_persist =
            {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.channel != lease.channel {
                    // User switched channels while this check was in flight; ignore
                    // stale results from the previous channel.
                    lease.completed.store(true, Ordering::SeqCst);
                    return;
                }
                let attempt = Instant::now();
                inner.persisted_not_before = None;
                // Draw a fresh single jitter value for the NEXT cadence window.
                inner.cadence.jitter = current_jitter();
                match result {
                    Ok(CheckOutcome::UpToDate { latest }) => {
                        inner.status = UpdateStatus::UpToDate { latest };
                        inner.available = None;
                        if inner.skipped_version.as_deref().is_some_and(|skipped| {
                            is_newer(skipped, self.current_version) != Some(true)
                        }) {
                            inner.skipped_version = None;
                        }
                        inner.last_success = Some(format_utc(now_utc));
                        inner.last_success_iso = Some(format_utc_iso(now_utc));
                        inner.last_success_epoch = Some(now_epoch);
                        inner.backoff_until_epoch = None;
                        inner.cadence.last_success = Some(attempt);
                        inner.cadence.last_attempt = Some(attempt);
                        inner.cadence.failures = 0;
                        inner.cadence.retry_after_override = None;
                    }
                    Ok(CheckOutcome::Available(release)) => {
                        // Auto-clear skipped_version when a strictly newer release
                        // arrives so users are never muted forever.
                        if inner.skipped_version.as_deref().is_some_and(|skipped| {
                            is_newer(&release.version, skipped) != Some(false)
                        }) {
                            inner.skipped_version = None;
                        }
                        inner.status = UpdateStatus::Available {
                            latest: release.version.clone(),
                        };
                        inner.available = Some(*release);
                        inner.last_success = Some(format_utc(now_utc));
                        inner.last_success_iso = Some(format_utc_iso(now_utc));
                        inner.last_success_epoch = Some(now_epoch);
                        inner.backoff_until_epoch = None;
                        inner.cadence.last_success = Some(attempt);
                        inner.cadence.last_attempt = Some(attempt);
                        inner.cadence.failures = 0;
                        inner.cadence.retry_after_override = None;
                    }
                    Err((reason, retry_after)) => {
                        if !lease.manual {
                            if let Some(avail) = &inner.available {
                                inner.status = UpdateStatus::Available {
                                    latest: avail.version.clone(),
                                };
                            } else {
                                inner.status = UpdateStatus::Failed { reason };
                            }
                        } else {
                            inner.status = UpdateStatus::Failed { reason };
                        }
                        inner.cadence.last_attempt = Some(attempt);
                        inner.cadence.failures = inner.cadence.failures.saturating_add(1);
                        inner.cadence.retry_after_override =
                            retry_after.filter(|ra| *ra > Duration::ZERO);
                        let backoff_secs = inner.cadence.effective_backoff().as_secs();
                        inner.backoff_until_epoch = Some(now_epoch.saturating_add(backoff_secs));
                    }
                }
                let persisted = inner.persisted_state();
                inner.bump_seq();
                lease.completed.store(true, Ordering::SeqCst);
                inner.state_path.clone().map(|p| (p, persisted))
            };
        if let Some((path, persisted)) = to_persist {
            save_persisted_cadence(&path, &persisted);
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn macos_bundle_self_update_supported(
    exe_path: Option<&Path>,
    is_writable_mount: impl FnOnce(&Path) -> bool,
) -> bool {
    let Some(exe) = exe_path else {
        return false;
    };
    if exe.to_string_lossy().contains("/AppTranslocation/") {
        return false;
    }
    let Some(macos_dir) = exe.parent() else {
        return false;
    };
    if macos_dir.file_name() != Some(OsStr::new("MacOS")) {
        return false;
    }
    let Some(contents_dir) = macos_dir.parent() else {
        return false;
    };
    if contents_dir.file_name() != Some(OsStr::new("Contents")) {
        return false;
    }
    let Some(app_bundle) = contents_dir.parent() else {
        return false;
    };
    if app_bundle.extension() != Some(OsStr::new("app")) {
        return false;
    }
    let Some(parent_dir) = app_bundle.parent() else {
        return false;
    };
    is_writable_mount(parent_dir)
}

#[cfg(target_os = "macos")]
fn is_readonly_mount(dir: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
        return true;
    };
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `cpath` is NUL-terminated and `stat` is valid writable storage.
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return true;
    }
    // SAFETY: `statvfs` returned 0, so `stat` is initialized.
    let stat = unsafe { stat.assume_init() };
    (stat.f_flag & libc::ST_RDONLY) != 0
}

#[cfg(not(target_os = "macos"))]
fn is_readonly_mount(_dir: &Path) -> bool {
    false
}

/// Ownership token proving the single-flight guard is held; dropped when
/// the blocking check finishes. If dropped without [`UpdateManager::run_check`]
/// completing (e.g. a panic inside the transport), recovers `UpdateManager`
/// out of `Checking` into `Failed { Unavailable }` (or preserves `Available`
/// on background checks) with backoff so the tick loop never spins.
pub struct CheckLease {
    inner: Arc<Mutex<ManagerInner>>,
    manual: bool,
    channel: UpdateChannel,
    completed: AtomicBool,
    _guard: InFlightGuard,
}

impl Drop for CheckLease {
    fn drop(&mut self) {
        if !self.completed.load(Ordering::SeqCst) {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.channel == self.channel && inner.status == UpdateStatus::Checking {
                let attempt = Instant::now();
                if !self.manual {
                    if let Some(avail) = &inner.available {
                        inner.status = UpdateStatus::Available {
                            latest: avail.version.clone(),
                        };
                    } else {
                        inner.status = UpdateStatus::Failed {
                            reason: CheckReason::Unavailable,
                        };
                    }
                } else {
                    inner.status = UpdateStatus::Failed {
                        reason: CheckReason::Unavailable,
                    };
                }
                inner.persisted_not_before = None;
                inner.cadence.last_attempt = Some(attempt);
                inner.cadence.failures = inner.cadence.failures.saturating_add(1);
                inner.cadence.retry_after_override = None;
                inner.cadence.jitter = current_jitter();
                inner.bump_seq();
            }
        }
    }
}

/// RAII ownership token for an active download/install. If dropped without
/// [`Self::mark_completed`] (e.g. a panic inside the spawned install task),
/// recovers `UpdateManager` out of `Downloading`/`Installing` into
/// `Failed { InstallFailed }`, preserves `available` metadata, clears
/// `last_started`, and runs any registered recovery hook.
pub struct InstallLease {
    inner: Arc<Mutex<ManagerInner>>,
    completed: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    on_abnormal_drop: Option<Box<dyn FnOnce() + Send>>,
    _guard: InFlightGuard,
}

impl InstallLease {
    pub fn mark_completed(&self) {
        self.completed.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn set_on_abnormal_drop(&mut self, hook: impl FnOnce() + Send + 'static) {
        self.on_abnormal_drop = Some(Box::new(hook));
    }
}

impl Drop for InstallLease {
    fn drop(&mut self) {
        if !self.completed.load(Ordering::SeqCst) {
            {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(
                    inner.status,
                    UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
                ) {
                    inner.download_cancel = None;
                    inner.last_started = None;
                    inner.status = UpdateStatus::Failed {
                        reason: CheckReason::InstallFailed,
                    };
                    inner.bump_seq();
                }
            }
            if let Some(hook) = self.on_abnormal_drop.take() {
                hook();
            }
        }
    }
}

/// Small deterministic jitter in `[0, MAX_JITTER)` from wall-clock entropy
/// (no new dependency). Only ever ADDS delay.
pub fn current_jitter() -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    jitter_from_subsec_nanos(nanos)
}

/// Spread `subsec_nanos` (`0..1_000_000_000`) across the full `[0, MAX_JITTER)`
/// range using a multiplicative mix so jitter covers 0..300 s without
/// correlating with wall-clock minute boundaries.
fn jitter_from_subsec_nanos(subsec_nanos: u32) -> Duration {
    let mixed = u64::from(subsec_nanos)
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1);
    let max_ms = MAX_JITTER.as_millis() as u64;
    Duration::from_millis((mixed >> 16) % max_ms)
}

/// Format epoch seconds as UTC `YYYY-MM-DD HH:MM UTC` (no chrono dep).
pub fn format_utc(t: SystemTime) -> String {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        (rem % 3600) / 60
    )
}

/// Format epoch seconds as RFC 3339 / ISO-8601 UTC `YYYY-MM-DDTHH:MM:SSZ`
/// for reliable browser `Intl.DateTimeFormat` localization.
pub fn format_utc_iso(t: SystemTime) -> String {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnant's `civil_from_days` (public-domain algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Production transport: ureq + rustls, blocking, redirects disabled
/// (the checker validates hops itself), no User-Agent that identifies the
/// version, bounded body read, hard timeout. Reuses a shared `ureq::Agent`
/// connection pool across redirect hops so the two `github.com` hops share a
/// TLS session. A proxy/TLS policy failure is a typed failure — never a
/// downgrade to plain HTTP.
pub struct UreqTransport;

static SHARED_AGENT: OnceLock<ureq::Agent> = OnceLock::new();

impl UreqTransport {
    fn agent() -> &'static ureq::Agent {
        SHARED_AGENT.get_or_init(|| {
            ureq::AgentBuilder::new()
                .redirects(0) // manual, allowlist-checked hops only
                .build()
        })
    }
}

/// Howard Hinnant's `days_from_civil` (inverse of `civil_from_days`).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m_adj = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Parse an RFC 7231 IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) into Unix
/// epoch seconds. Rejects non-GMT zones, malformed fields, and invalid
/// calendar dates (e.g. Feb 30, Apr 31).
fn parse_imf_fixdate(s: &str) -> Option<u64> {
    let (dow, rest) = s.split_once(", ")?;
    if !matches!(dow, "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun") {
        return None;
    }
    let parts: Vec<&str> = rest.split_ascii_whitespace().collect();
    if parts.len() != 5 || parts[4] != "GMT" {
        return None;
    }
    if parts[0].len() != 2 || !parts[0].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month: u32 = match parts[1] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    if parts[2].len() != 4 || !parts[2].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: i64 = parts[2].parse().ok()?;
    if year < 1970 {
        return None;
    }
    let hms: Vec<&str> = parts[3].split(':').collect();
    if hms.len() != 3
        || hms
            .iter()
            .any(|p| p.len() != 2 || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let hour: u64 = hms[0].parse().ok()?;
    let min: u64 = hms[1].parse().ok()?;
    let sec: u64 = hms[2].parse().ok()?;
    if hour >= 24 || min >= 60 || sec > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 || civil_from_days(days) != (year, month, day) {
        return None;
    }
    let epoch = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + min * 60 + sec.min(59))?;
    Some(epoch)
}

/// Parse a `Retry-After` header value (delay-seconds or RFC 7231 IMF-fixdate)
/// into a bounded [`Duration`] for [`HttpResponse::retry_after`]: values beyond
/// [`MAX_RETRY_AFTER`] clamp to it, anything unparseable is `None` (the
/// backoff ladder then governs on its own). The clamp lives HERE, at the
/// transport, so no unbounded server value ever crosses into cadence
/// `Instant` arithmetic.
fn parse_retry_after(value: &str) -> Option<Duration> {
    parse_retry_after_at(value, SystemTime::now())
}

fn parse_retry_after_at(value: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let secs: u64 = trimmed.parse().ok()?;
        return Some(Duration::from_secs(secs.min(MAX_RETRY_AFTER.as_secs())));
    }
    let target_epoch = parse_imf_fixdate(trimmed)?;
    let now_epoch = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let delta = target_epoch.saturating_sub(now_epoch);
    Some(Duration::from_secs(delta.min(MAX_RETRY_AFTER.as_secs())))
}

impl UpdateTransport for UreqTransport {
    fn get(
        &self,
        url: &str,
        timeout: Duration,
        max_body: usize,
    ) -> Result<HttpResponse, TransportError> {
        let resp = match Self::agent().get(url).timeout(timeout).call() {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r, // non-2xx: read headers, map by status
            Err(ureq::Error::Transport(t)) => return Err(map_ureq_transport(&t)),
        };
        let status = resp.status();
        use std::io::Read;
        if status != 200 {
            let retry_after = resp.header("retry-after").and_then(parse_retry_after);
            let location = resp.header("location").map(str::to_owned);
            // Drain tiny redirect/error bodies (bounded) so keep-alive
            // connections can return to the shared agent pool across hops.
            let _ = std::io::copy(&mut resp.into_reader().take(1024), &mut std::io::sink());
            return Ok(HttpResponse {
                status,
                location,
                retry_after,
                body: Vec::new(),
            });
        }
        // Bounded read: take one extra byte so oversize is detectable.
        let mut body = Vec::new();
        resp.into_reader()
            .take(max_body as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|_| TransportError::Connection)?;
        Ok(HttpResponse {
            status,
            location: None,
            retry_after: None,
            body,
        })
    }
}

/// Heuristic classification of ureq transport errors: DNS resolution is
/// "offline", certificate/TLS strings (walking the full `Error::source()`
/// chain) are "TLS", everything else (connection refused, proxy failures,
/// timeouts) is "connection".
fn map_ureq_transport(t: &ureq::Transport) -> TransportError {
    if t.kind() == ureq::ErrorKind::Dns {
        return TransportError::Offline;
    }
    if error_chain_indicates_tls(t.message(), std::error::Error::source(t)) {
        return TransportError::Tls;
    }
    TransportError::Connection
}

fn error_chain_indicates_tls(
    message: Option<&str>,
    mut source: Option<&(dyn std::error::Error + 'static)>,
) -> bool {
    let mentions_tls = |s: &str| {
        let lower = s.to_lowercase();
        lower.contains("certificate")
            || lower.contains("tls")
            || lower.contains("rustls")
            || lower.contains("handshake")
            || lower.contains("unknownissuer")
            || lower.contains("invalidcertificate")
    };
    if message.is_some_and(mentions_tls) {
        return true;
    }
    while let Some(err) = source {
        if mentions_tls(&err.to_string()) {
            return true;
        }
        source = err.source();
    }
    false
}

/// Counting, scripted transport for tests.
#[cfg(test)]
pub struct FakeTransport {
    pub calls: std::sync::atomic::AtomicUsize,
    pub script: Mutex<std::collections::VecDeque<Result<HttpResponse, TransportError>>>,
}

#[cfg(test)]
impl FakeTransport {
    pub fn new(script: Vec<Result<HttpResponse, TransportError>>) -> Arc<Self> {
        Arc::new(Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
            script: Mutex::new(script.into()),
        })
    }
}

#[cfg(test)]
impl UpdateTransport for FakeTransport {
    fn get(
        &self,
        _url: &str,
        _timeout: Duration,
        _max_body: usize,
    ) -> Result<HttpResponse, TransportError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.script
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .unwrap_or(Err(TransportError::Connection))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_body(version: &str, notes_url: &str) -> Vec<u8> {
        format!(r#"{{"version":"{version}","notes_url":"{notes_url}"}}"#).into_bytes()
    }

    fn notes_for(version: &str) -> String {
        format!("{TAG_URL_PREFIX}{version}")
    }

    fn ok_version(version: &str) -> Vec<u8> {
        ok_body(version, &notes_for(version))
    }

    const CURRENT: &str = "0.3.0";

    fn resp(status: u16, body: Vec<u8>) -> Result<HttpResponse, TransportError> {
        Ok(HttpResponse {
            status,
            location: None,
            retry_after: None,
            body,
        })
    }

    // ---- version comparison ----

    #[test]
    fn version_comparison_newer_equal_older() {
        assert_eq!(is_newer("0.4.0", CURRENT), Some(true));
        assert_eq!(is_newer("1.0.0", "0.99.99"), Some(true));
        assert_eq!(is_newer("0.3.0", CURRENT), Some(false));
        assert_eq!(is_newer("0.2.9", CURRENT), Some(false));
        assert_eq!(is_newer("0.3.1", CURRENT), Some(true));
        // Minor/major rollovers compare numerically, not lexically.
        assert_eq!(is_newer("0.10.0", "0.9.0"), Some(true));
    }

    #[test]
    fn version_prerelease_parsing_precedence_and_rejections() {
        // SemVer 2.0.0 §11 full precedence chain.
        let ordered = [
            "0.9.0-alpha",
            "0.9.0-alpha.1",
            "0.9.0-alpha.beta",
            "0.9.0-beta",
            "0.9.0-beta.1",
            "0.9.0-beta.2",
            "0.9.0-beta.11",
            "0.9.0-rc.1",
            "0.9.0",
            "0.9.1-alpha.1",
            "0.9.1",
        ];
        for pair in ordered.windows(2) {
            let lo =
                parse_version(pair[0]).unwrap_or_else(|| panic!("failed to parse {}", pair[0]));
            let hi =
                parse_version(pair[1]).unwrap_or_else(|| panic!("failed to parse {}", pair[1]));
            assert!(lo < hi, "expected {} < {}", pair[0], pair[1]);
            assert_eq!(is_newer(pair[1], pair[0]), Some(true));
            assert_eq!(is_newer(pair[0], pair[1]), Some(false));
        }

        // Valid edge cases: numeric 0 and alphanumeric identifier with leading zero.
        let v_zero = parse_version("0.9.0-0").unwrap();
        assert_eq!(v_zero.prerelease, vec![PrereleaseIdent::Numeric(0)]);
        assert!(v_zero.is_prerelease());
        let v_alnum = parse_version("0.9.0-01a").unwrap();
        assert_eq!(
            v_alnum.prerelease,
            vec![PrereleaseIdent::AlphaNumeric("01a".into())]
        );
        // Numeric prerelease identifier always has lower precedence than alphanumeric.
        assert!(v_zero < v_alnum);

        // Hyphenated prerelease identifier is valid, stable has empty prerelease.
        let v_hyph = parse_version("0.9.0-beta-1.2").unwrap();
        assert_eq!(
            v_hyph.prerelease,
            vec![
                PrereleaseIdent::AlphaNumeric("beta-1".into()),
                PrereleaseIdent::Numeric(2),
            ]
        );
        let v_stable = parse_version("0.4.0").unwrap();
        assert_eq!(
            v_stable,
            Version {
                major: 0,
                minor: 4,
                patch: 0,
                prerelease: Vec::new(),
            }
        );
        assert!(!v_stable.is_prerelease());
        assert_eq!(
            parse_version("0.0.0"),
            Some(Version {
                major: 0,
                minor: 0,
                patch: 0,
                prerelease: Vec::new(),
            })
        );

        // Invalid shapes must all be rejected.
        for bad in [
            "v0.4.0",
            "0.4",
            "0.4.0.1",
            "",
            "+0.+7.+0",
            "00.07.00",
            "0.07.0",
            "0.7.00",
            "0.9.0-01",
            "0.9.0-beta.01",
            "0.9.0-",
            "0.9.0-alpha-",
            "0.9.0--alpha",
            "0.9.0-alpha.",
            "0.9.0-.alpha",
            "0.9.0-alpha..1",
            "0.9.0.",
            "0.9.0+build.1",
            "0.9.0-rc.1+build",
            "0.9.0-beta_1",
            "banana",
        ] {
            assert_eq!(parse_version(bad), None, "expected {bad:?} to be rejected");
            assert_eq!(is_newer(bad, CURRENT), None, "expected {bad:?} to fail");
        }
    }

    #[test]
    fn manifest_with_prerelease_version_is_typed_failure_not_update() {
        let t = FakeTransport::new(vec![resp(200, ok_version("0.4.0-beta"))]);
        assert_eq!(
            check_once(t.as_ref(), CURRENT),
            Err((CheckReason::Unavailable, None))
        );
    }

    // ---- failed is never reported as up to date ----

    #[test]
    fn failure_404_is_typed_not_uptodate() {
        let t = FakeTransport::new(vec![resp(404, Vec::new())]);
        assert_eq!(
            check_once(t.as_ref(), CURRENT),
            Err((CheckReason::Unavailable, None))
        );
    }

    #[test]
    fn failure_429_carries_retry_after() {
        let t = FakeTransport::new(vec![Ok(HttpResponse {
            status: 429,
            location: None,
            retry_after: Some(Duration::from_secs(7200)),
            body: Vec::new(),
        })]);
        assert_eq!(
            check_once(t.as_ref(), CURRENT),
            Err((CheckReason::RateLimited, Some(Duration::from_secs(7200))))
        );
    }

    #[test]
    fn failure_tls_is_typed_not_uptodate() {
        let t = FakeTransport::new(vec![Err(TransportError::Tls)]);
        assert_eq!(
            check_once(t.as_ref(), CURRENT),
            Err((CheckReason::Tls, None))
        );
    }

    #[test]
    fn failure_offline_and_connection_are_typed() {
        for (e, reason) in [
            (TransportError::Offline, CheckReason::Offline),
            (TransportError::Connection, CheckReason::Connection),
        ] {
            let t = FakeTransport::new(vec![Err(e)]);
            assert_eq!(check_once(t.as_ref(), CURRENT), Err((reason, None)));
        }
    }

    #[test]
    fn failure_oversized_body_is_typed_not_uptodate() {
        let huge = vec![b'x'; MAX_BODY_BYTES + 1];
        let t = FakeTransport::new(vec![resp(200, huge)]);
        assert_eq!(
            check_once(t.as_ref(), CURRENT),
            Err((CheckReason::Unavailable, None))
        );
    }

    #[test]
    fn failure_malformed_json_is_typed_not_uptodate() {
        for body in [
            b"not json".to_vec(),
            b"{}".to_vec(),
            br#"{"version":"0.4.0"}"#.to_vec(),
            // Extra fields: the manifest contract is exact.
            br#"{"version":"0.4.0","notes_url":"https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0","extra":1}"#.to_vec(),
        ] {
            let t = FakeTransport::new(vec![resp(200, body)]);
            assert_eq!(
                check_once(t.as_ref(), CURRENT),
                Err((CheckReason::Unavailable, None)),
                "body must fail closed"
            );
        }
    }

    #[test]
    fn failure_foreign_notes_url_is_typed_not_uptodate() {
        for url in [
            "http://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0",
            "https://evil.test/cortexuvula/clip-ocr",
            "https://github.com/other/repo/releases/tag/v0.4.0",
            "https://github.com.evil.test/cortexuvula/clip-ocr",
            // Non-canonical URLs under the repo prefix must also fail closed at
            // parse time instead of entering Available and failing on click.
            "https://github.com/cortexuvula/clip-ocr",
            "https://github.com/cortexuvula/clip-ocr/releases/latest",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/0.4.0",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0?x=1",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0/../evil",
            // Mismatched tag vs manifest version must fail closed.
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v9.9.9",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0-rc.1",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.3.0",
        ] {
            let t = FakeTransport::new(vec![resp(200, ok_body("0.4.0", url))]);
            assert_eq!(
                check_once(t.as_ref(), CURRENT),
                Err((CheckReason::Unavailable, None)),
                "{url} must fail closed"
            );
        }
    }

    #[test]
    fn unparseable_current_version_fails_closed_not_uptodate() {
        for current in [
            "0.4.5-01",
            "0.4.5-",
            "0.4.5+build",
            "v0.4.5",
            "not-a-version",
            "",
        ] {
            let t = FakeTransport::new(vec![resp(200, ok_version("0.5.0"))]);
            assert_eq!(
                check_once(t.as_ref(), current),
                Err((CheckReason::Unavailable, None)),
                "unparseable current version {current:?} must fail closed"
            );
        }
    }

    #[test]
    fn prerelease_client_upgrades_seamlessly_to_final_stable_on_stable_channel() {
        // Running 0.9.0-rc.1 on Stable receives 0.9.0 as Available.
        let t_upgrade = FakeTransport::new(vec![resp(200, ok_version("0.9.0"))]);
        match check_once_for_channel(t_upgrade.as_ref(), "0.9.0-rc.1", UpdateChannel::Stable) {
            Ok(CheckOutcome::Available(rel)) => {
                assert_eq!(rel.version, "0.9.0");
                assert_eq!(rel.notes_url, notes_for("0.9.0"));
            }
            other => panic!("expected Available(0.9.0), got {other:?}"),
        }

        // Running 0.9.0-rc.1 on Stable when latest stable is older (0.8.0) -> UpToDate.
        let t_older = FakeTransport::new(vec![resp(200, ok_version("0.8.0"))]);
        assert_eq!(
            check_once_for_channel(t_older.as_ref(), "0.9.0-rc.1", UpdateChannel::Stable),
            Ok(CheckOutcome::UpToDate {
                latest: "0.8.0".into()
            })
        );
    }

    #[test]
    fn beta_channel_checks_beta_endpoint_falls_back_on_404_and_picks_highest() {
        struct RecordingTransport {
            urls: Mutex<Vec<String>>,
            script: Mutex<std::collections::VecDeque<Result<HttpResponse, TransportError>>>,
        }
        impl RecordingTransport {
            fn new(script: Vec<Result<HttpResponse, TransportError>>) -> Arc<Self> {
                Arc::new(Self {
                    urls: Mutex::new(Vec::new()),
                    script: Mutex::new(script.into()),
                })
            }
            fn recorded_urls(&self) -> Vec<String> {
                self.urls.lock().unwrap().clone()
            }
        }
        impl UpdateTransport for RecordingTransport {
            fn get(
                &self,
                url: &str,
                _timeout: Duration,
                _max_body: usize,
            ) -> Result<HttpResponse, TransportError> {
                self.urls.lock().unwrap().push(url.to_owned());
                self.script
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Err(TransportError::Connection))
            }
        }

        // 1. Beta channel receives newer prerelease when beta.json > latest.json.
        let t1 = RecordingTransport::new(vec![
            resp(200, ok_version("0.9.0-rc.2")),
            resp(200, ok_version("0.8.0")),
        ]);
        match check_once_for_channel(t1.as_ref(), "0.9.0-rc.1", UpdateChannel::Beta) {
            Ok(CheckOutcome::Available(rel)) => {
                assert_eq!(rel.version, "0.9.0-rc.2");
                assert_eq!(rel.notes_url, notes_for("0.9.0-rc.2"));
            }
            other => panic!("expected Available(0.9.0-rc.2), got {other:?}"),
        }
        assert_eq!(t1.recorded_urls(), vec![BETA_ENDPOINT, ENDPOINT]);

        // 2. Beta channel picks final stable 0.9.0 when latest.json > beta.json.
        let t2 = RecordingTransport::new(vec![
            resp(200, ok_version("0.9.0-rc.2")),
            resp(200, ok_version("0.9.0")),
        ]);
        match check_once_for_channel(t2.as_ref(), "0.9.0-rc.1", UpdateChannel::Beta) {
            Ok(CheckOutcome::Available(rel)) => assert_eq!(rel.version, "0.9.0"),
            other => panic!("expected Available(0.9.0), got {other:?}"),
        }
        assert_eq!(t2.recorded_urls(), vec![BETA_ENDPOINT, ENDPOINT]);

        // 3. Beta channel falls back to latest.json when beta.json returns 404.
        let t3 =
            RecordingTransport::new(vec![resp(404, Vec::new()), resp(200, ok_version("0.9.0"))]);
        match check_once_for_channel(t3.as_ref(), "0.8.0", UpdateChannel::Beta) {
            Ok(CheckOutcome::Available(rel)) => assert_eq!(rel.version, "0.9.0"),
            other => panic!("expected fallback Available(0.9.0), got {other:?}"),
        }
        assert_eq!(t3.recorded_urls(), vec![BETA_ENDPOINT, ENDPOINT]);

        // 4. Beta channel still succeeds with beta.json if latest.json returns 404.
        let t4 = RecordingTransport::new(vec![
            resp(200, ok_version("0.9.0-beta.1")),
            resp(404, Vec::new()),
        ]);
        match check_once_for_channel(t4.as_ref(), "0.8.0", UpdateChannel::Beta) {
            Ok(CheckOutcome::Available(rel)) => assert_eq!(rel.version, "0.9.0-beta.1"),
            other => panic!("expected Available(0.9.0-beta.1), got {other:?}"),
        }

        // 5. Non-404 error on beta.json (e.g. Offline) fails closed without fallback.
        let t5 = RecordingTransport::new(vec![Err(TransportError::Offline)]);
        assert_eq!(
            check_once_for_channel(t5.as_ref(), "0.8.0", UpdateChannel::Beta),
            Err((CheckReason::Offline, None))
        );
        assert_eq!(t5.recorded_urls(), vec![BETA_ENDPOINT]);

        // 6. Both beta.json and latest.json returning 404 fails closed as Unavailable.
        let t6 = RecordingTransport::new(vec![resp(404, Vec::new()), resp(404, Vec::new())]);
        assert_eq!(
            check_once_for_channel(t6.as_ref(), "0.8.0", UpdateChannel::Beta),
            Err((CheckReason::Unavailable, None))
        );
        assert_eq!(t6.recorded_urls(), vec![BETA_ENDPOINT, ENDPOINT]);

        // 7. Prerelease manifest with platform download URL passes strict URL validator.
        let beta_unified = br#"{
            "version": "0.9.0-rc.1",
            "notes": "Beta candidate",
            "notes_url": "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.9.0-rc.1",
            "pub_date": "2026-12-24T12:00:00Z",
            "platforms": {
                "darwin-aarch64": {
                    "signature": "dW50cnVzdGVk",
                    "url": "https://github.com/cortexuvula/clip-ocr/releases/download/v0.9.0-rc.1/ClipOCR_universal.app.tar.gz"
                }
            }
        }"#;
        let t7 = RecordingTransport::new(vec![
            resp(200, beta_unified.to_vec()),
            resp(404, Vec::new()),
        ]);
        match check_once_for_channel(t7.as_ref(), "0.8.0", UpdateChannel::Beta) {
            Ok(CheckOutcome::Available(rel)) => {
                assert_eq!(rel.version, "0.9.0-rc.1");
                assert!(rel.raw_manifest.is_some());
            }
            other => panic!("expected Available(0.9.0-rc.1), got {other:?}"),
        }
    }

    #[test]
    fn update_channel_serde_roundtrip_and_manager_channel_switch() {
        assert_eq!(UpdateChannel::default(), UpdateChannel::Stable);
        assert_eq!(
            serde_json::to_string(&UpdateChannel::Stable).unwrap(),
            "\"stable\""
        );
        assert_eq!(
            serde_json::to_string(&UpdateChannel::Beta).unwrap(),
            "\"beta\""
        );
        assert_eq!(
            serde_json::from_str::<UpdateChannel>("\"beta\"").unwrap(),
            UpdateChannel::Beta
        );
        assert_eq!(
            serde_json::from_str::<UpdateChannel>("\"stable\"").unwrap(),
            UpdateChannel::Stable
        );

        let t = FakeTransport::new(vec![
            resp(200, ok_version("0.5.0")),
            resp(200, ok_version("0.6.0-beta.1")),
            resp(404, Vec::new()),
        ]);
        let m = UpdateManager::with_version(t, true, CURRENT);
        assert_eq!(m.channel(), UpdateChannel::Stable);
        assert_eq!(m.snapshot().channel, UpdateChannel::Stable);

        // Discover 0.5.0 on Stable.
        m.request_manual();
        let lease1 = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m.run_check(&lease1, SystemTime::UNIX_EPOCH);
        drop(lease1);
        assert_eq!(
            m.status(),
            UpdateStatus::Available {
                latest: "0.5.0".into()
            }
        );

        // Switching to Beta clears stale Available status and resets throttle.
        let seq_before = m.snapshot().seq;
        m.set_channel(UpdateChannel::Beta);
        let snap = m.snapshot();
        assert_eq!(snap.channel, UpdateChannel::Beta);
        assert_eq!(snap.status, UpdateStatus::NotChecked);
        assert!(snap.available.is_none());
        assert!(snap.seq > seq_before);

        // No-op set_channel does not bump seq.
        m.set_channel(UpdateChannel::Beta);
        assert_eq!(m.snapshot().seq, snap.seq);

        // Immediate manual check on Beta is NOT throttled by the prior Stable check.
        assert_eq!(
            m.request_manual_checked(Instant::now(), false),
            ManualRequestOutcome::Queued
        );
        let lease2 = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m.run_check(&lease2, SystemTime::UNIX_EPOCH);
        drop(lease2);
        assert_eq!(
            m.status(),
            UpdateStatus::Available {
                latest: "0.6.0-beta.1".into()
            }
        );
    }

    #[test]
    fn skipped_version_persists_mutes_matching_and_auto_clears_on_newer() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("update-cadence.toml");
        let check_epoch = 1_786_665_600u64;
        let check_time = UNIX_EPOCH + Duration::from_secs(check_epoch);

        // 1. Discover 0.5.0 and skip it.
        let t1 = FakeTransport::new(vec![resp(200, ok_version("0.5.0"))]);
        let m1 = UpdateManager::with_version(t1, true, CURRENT).with_state_path(state_path.clone());
        m1.request_manual();
        let lease1 = m1
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m1.run_check(&lease1, check_time);
        drop(lease1);

        let snap_before = m1.snapshot();
        assert!(!snap_before.is_skipped);
        assert_eq!(snap_before.skipped_version, None);

        // Invalid versions are rejected without mutating state.
        assert!(!m1.skip_version("not-a-version"));
        assert!(!m1.skip_version("0.5.0-01"));
        assert_eq!(m1.snapshot().seq, snap_before.seq);

        // Valid skip persists to update-cadence.toml and marks is_skipped=true.
        assert!(m1.skip_version("0.5.0"));
        let snap_skipped = m1.snapshot();
        assert!(snap_skipped.seq > snap_before.seq);
        assert_eq!(snap_skipped.skipped_version.as_deref(), Some("0.5.0"));
        assert!(snap_skipped.is_skipped);

        let raw_toml = std::fs::read_to_string(&state_path).unwrap();
        assert!(raw_toml.contains("skipped_version = \"0.5.0\""));
        assert!(raw_toml.contains(&check_epoch.to_string()));

        // 2. Restart preserves skipped_version, and re-checking 0.5.0 stays skipped.
        let t2 = FakeTransport::new(vec![
            resp(200, ok_version("0.5.0")),
            resp(200, ok_version("0.6.0")),
        ]);
        let m2 = UpdateManager::with_version(t2, true, CURRENT).load_state_at(
            state_path.clone(),
            UNIX_EPOCH + Duration::from_secs(check_epoch + 3600),
            Instant::now(),
        );
        assert_eq!(m2.skipped_version().as_deref(), Some("0.5.0"));
        assert!(!m2.snapshot().is_skipped); // no available yet

        m2.request_manual();
        let lease2 = m2
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m2.run_check(
            &lease2,
            UNIX_EPOCH + Duration::from_secs(check_epoch + 3600),
        );
        drop(lease2);
        let snap_same = m2.snapshot();
        assert_eq!(snap_same.skipped_version.as_deref(), Some("0.5.0"));
        assert!(snap_same.is_skipped);

        // 3. When a strictly newer version (0.6.0 > 0.5.0) arrives, skipped_version auto-clears.
        let after_window = Instant::now() + MANUAL_REQUEST_WINDOW + Duration::from_secs(1);
        assert_eq!(
            m2.request_manual_checked(after_window, false),
            ManualRequestOutcome::Queued
        );
        let lease3 = m2
            .tick_with_jitter(after_window, Duration::ZERO, false)
            .unwrap();
        m2.run_check(
            &lease3,
            UNIX_EPOCH + Duration::from_secs(check_epoch + 7200),
        );
        drop(lease3);
        let snap_newer = m2.snapshot();
        assert_eq!(snap_newer.skipped_version, None);
        assert!(!snap_newer.is_skipped);
        assert_eq!(
            snap_newer.status,
            UpdateStatus::Available {
                latest: "0.6.0".into()
            }
        );
        let raw_after = std::fs::read_to_string(&state_path).unwrap();
        assert!(!raw_after.contains("skipped_version"));

        // 4. Explicit clear_skipped_version clears persisted state and bumps seq.
        assert!(m2.skip_version("0.6.0"));
        assert!(m2.snapshot().is_skipped);
        let seq_s = m2.snapshot().seq;
        m2.clear_skipped_version();
        assert!(m2.snapshot().seq > seq_s);
        assert_eq!(m2.skipped_version(), None);
        assert!(!m2.snapshot().is_skipped);
        assert!(!std::fs::read_to_string(&state_path)
            .unwrap()
            .contains("skipped_version"));
    }

    // ---- request discipline ----

    #[test]
    fn success_path_makes_exactly_one_request_and_reports_available() {
        let t = FakeTransport::new(vec![resp(200, ok_version("0.4.0"))]);
        match check_once(t.as_ref(), CURRENT) {
            Ok(CheckOutcome::Available(rel)) => {
                assert_eq!(rel.version, "0.4.0");
                assert_eq!(rel.notes_url, notes_for("0.4.0"));
                assert_eq!(rel.notes, None);
                assert_eq!(rel.pub_date, None);
                assert!(!rel.has_platform_artifact);
                assert!(rel.raw_manifest.is_none());
            }
            other => panic!("expected Available, got {other:?}"),
        }
        assert_eq!(t.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn equal_version_reports_up_to_date_not_available() {
        let t = FakeTransport::new(vec![resp(200, ok_version(CURRENT))]);
        assert_eq!(
            check_once(t.as_ref(), CURRENT),
            Ok(CheckOutcome::UpToDate {
                latest: CURRENT.into()
            })
        );
    }

    #[test]
    fn allowlisted_redirect_hops_are_followed_exactly_once_each() {
        let t = FakeTransport::new(vec![
            Ok(HttpResponse {
                status: 302,
                location: Some("https://objects.githubusercontent.com/signed/asset?x=1".into()),
                retry_after: None,
                body: Vec::new(),
            }),
            resp(200, ok_version("0.4.0")),
        ]);
        assert!(check_once(t.as_ref(), CURRENT).is_ok());
        assert_eq!(t.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn redirect_to_non_allowlisted_host_is_rejected() {
        for host in [
            "evil.test",
            "http://github.com",
            "objects.githubusercontent.com.evil.test",
        ] {
            let location = format!("https://{host}/asset");
            let t = FakeTransport::new(vec![Ok(HttpResponse {
                status: 302,
                location: Some(location),
                retry_after: None,
                body: Vec::new(),
            })]);
            assert_eq!(
                check_once(t.as_ref(), CURRENT),
                Err((CheckReason::Unavailable, None))
            );
            // One request only: the redirect was never followed.
            assert_eq!(t.calls.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn redirect_loop_terminates_typed() {
        let hop = || {
            Ok(HttpResponse {
                status: 302,
                location: Some(
                    "https://github.com/cortexuvula/clip-ocr/releases/download/v0.4.0/latest.json"
                        .into(),
                ),
                retry_after: None,
                body: Vec::new(),
            })
        };
        let t = FakeTransport::new(vec![hop(), hop(), hop(), hop()]);
        assert_eq!(
            check_once(t.as_ref(), CURRENT),
            Err((CheckReason::Unavailable, None))
        );
        assert_eq!(t.calls.load(Ordering::SeqCst), MAX_REDIRECT_HOPS + 1);
    }

    #[test]
    fn three_allowlisted_redirects_succeed_fourth_fails() {
        let hop = |url: &str| {
            Ok(HttpResponse {
                status: 302,
                location: Some(url.into()),
                retry_after: None,
                body: Vec::new(),
            })
        };
        // Initial GET + 3 redirect hops = 4 total requests -> succeeds.
        let t3 = FakeTransport::new(vec![
            hop("https://github.com/cortexuvula/clip-ocr/releases/download/v0.4.0/latest.json"),
            hop("https://objects.githubusercontent.com/hop2"),
            hop("https://release-assets.githubusercontent.com/hop3"),
            resp(200, ok_version("0.4.0")),
        ]);
        match check_once(t3.as_ref(), CURRENT) {
            Ok(CheckOutcome::Available(rel)) => {
                assert_eq!(rel.version, "0.4.0");
                assert_eq!(rel.notes_url, notes_for("0.4.0"));
            }
            other => panic!("expected Available after 3 redirects, got {other:?}"),
        }
        assert_eq!(t3.calls.load(Ordering::SeqCst), MAX_REDIRECT_HOPS + 1);

        // 4th redirect exceeds MAX_REDIRECT_HOPS -> fails closed after 4 requests.
        let t4 = FakeTransport::new(vec![
            hop("https://github.com/cortexuvula/clip-ocr/releases/download/v0.4.0/hop1"),
            hop("https://github.com/cortexuvula/clip-ocr/releases/download/v0.4.0/hop2"),
            hop("https://objects.githubusercontent.com/hop3"),
            hop("https://release-assets.githubusercontent.com/hop4"),
            resp(200, ok_version("0.4.0")),
        ]);
        assert_eq!(
            check_once(t4.as_ref(), CURRENT),
            Err((CheckReason::Unavailable, None))
        );
        assert_eq!(t4.calls.load(Ordering::SeqCst), MAX_REDIRECT_HOPS + 1);
    }

    #[test]
    fn missing_location_on_redirect_fails_closed() {
        let t = FakeTransport::new(vec![Ok(HttpResponse {
            status: 302,
            location: None,
            retry_after: None,
            body: Vec::new(),
        })]);
        assert_eq!(
            check_once(t.as_ref(), CURRENT),
            Err((CheckReason::Unavailable, None))
        );
    }

    // ---- cadence ----

    #[test]
    fn cadence_not_due_before_launch_delay_or_24h() {
        let launch = Instant::now();
        let c = Cadence {
            launch,
            last_attempt: None,
            last_success: Some(launch),
            failures: 0,
            retry_after_override: None,
            jitter: Duration::ZERO,
        };
        // Healthy cadence: exactly 24h after the last success, no sooner.
        assert!(!c.due_with_jitter(
            launch + MIN_DELAY_AFTER_LAUNCH,
            Duration::ZERO,
            false,
            false
        ));
        assert!(!c.due_with_jitter(
            launch + CHECK_INTERVAL - Duration::from_secs(1),
            Duration::ZERO,
            false,
            false
        ));
        assert!(c.due_with_jitter(launch + CHECK_INTERVAL, Duration::ZERO, false, false));
    }

    #[test]
    fn cadence_first_check_waits_for_launch_delay_plus_jitter() {
        let launch = Instant::now();
        let c = Cadence {
            launch,
            last_attempt: None,
            last_success: None,
            failures: 0,
            retry_after_override: None,
            jitter: Duration::ZERO,
        };
        assert!(!c.due_with_jitter(
            launch + Duration::from_secs(10),
            Duration::ZERO,
            false,
            false
        ));
        assert!(!c.due_with_jitter(
            launch + MIN_DELAY_AFTER_LAUNCH - Duration::from_secs(1),
            Duration::ZERO,
            false,
            false
        ));
        // Jitter only ever ADDS delay.
        assert!(!c.due_with_jitter(
            launch + MIN_DELAY_AFTER_LAUNCH,
            Duration::from_secs(60),
            false,
            false
        ));
        assert!(c.due_with_jitter(
            launch + MIN_DELAY_AFTER_LAUNCH + Duration::from_secs(60),
            Duration::from_secs(60),
            false,
            false
        ));
    }

    #[test]
    fn cadence_jitter_bounds() {
        assert!(current_jitter() < MAX_JITTER);
        let mut min = MAX_JITTER;
        let mut max = Duration::ZERO;
        for i in 0..1_000u32 {
            let j = jitter_from_subsec_nanos(i * 999_983);
            assert!(j < MAX_JITTER, "jitter {j:?} must be < MAX_JITTER");
            min = min.min(j);
            max = max.max(j);
        }
        // Must span across the full 0..300 s window, not stay stuck under 1 s.
        assert!(
            max >= Duration::from_secs(200),
            "jitter max {max:?} did not span MAX_JITTER"
        );
        assert!(
            min <= Duration::from_secs(100),
            "jitter min {min:?} unexpectedly skewed high"
        );
    }

    #[test]
    fn cadence_deferred_while_busy_or_in_flight() {
        let launch = Instant::now();
        let mut c = Cadence {
            launch,
            last_attempt: None,
            last_success: None,
            failures: 0,
            retry_after_override: None,
            jitter: Duration::ZERO,
        };
        // Overdue by any measure (virtual now = 24h past the last
        // success), but a capture/OCR lease or a check in flight defers
        // it (no catch-up stacking).
        c.last_success = Some(launch);
        let now = launch + CHECK_INTERVAL;
        assert!(!c.due(now, true, false));
        assert!(!c.due(now, false, true));
        assert!(c.due(now, false, false));
    }

    #[test]
    fn cadence_backoff_ladder_and_retry_after_override() {
        let launch = Instant::now();
        let mut c = Cadence {
            launch,
            last_attempt: Some(launch),
            last_success: None,
            failures: 1,
            retry_after_override: None,
            jitter: Duration::ZERO,
        };
        assert_eq!(c.effective_backoff(), BACKOFF_LADDER[0]); // 6h
        assert!(!c.due(
            launch + BACKOFF_LADDER[0] - Duration::from_secs(1),
            false,
            false
        ));
        assert!(c.due(launch + BACKOFF_LADDER[0], false, false));

        c.failures = 2;
        assert_eq!(c.effective_backoff(), BACKOFF_LADDER[1]); // 12h
        c.failures = 5; // beyond the ladder: capped at 24h
        assert_eq!(c.effective_backoff(), BACKOFF_LADDER[2]);

        // A longer Retry-After extends the wait; a shorter one does not.
        c.retry_after_override = Some(Duration::from_secs(48 * 60 * 60));
        assert_eq!(c.effective_backoff(), Duration::from_secs(48 * 60 * 60));
        c.retry_after_override = Some(Duration::from_secs(60));
        assert_eq!(c.effective_backoff(), BACKOFF_LADDER[2]);
    }

    #[test]
    fn cadence_due_with_extreme_override_defers_instead_of_panicking() {
        // Regression (red against the pre-fix baseline): a Retry-After at
        // the top of the u64 range made the unchecked `Instant + Duration`
        // sum PANIC inside `due`, killing the resident's periodic-check
        // task until restart. The deadline is unrepresentable, so the
        // check must defer — never panic.
        let launch = Instant::now();
        let c = Cadence {
            launch,
            last_attempt: Some(launch),
            last_success: None,
            failures: 1,
            retry_after_override: Some(Duration::from_secs(u64::MAX)),
            jitter: Duration::ZERO,
        };
        for elapsed in [
            Duration::ZERO,
            MIN_DELAY_AFTER_LAUNCH,
            BACKOFF_LADDER[0],
            BACKOFF_LADDER[2],
            CHECK_INTERVAL,
            CHECK_INTERVAL * 7,
        ] {
            let now = launch + elapsed;
            assert!(
                !c.due_with_jitter(now, Duration::ZERO, false, false),
                "unrepresentable deadline must defer (elapsed {elapsed:?})"
            );
        }
        // Jitter on top of the unrepresentable deadline stays safe too.
        assert!(!c.due_with_jitter(launch + MAX_JITTER, MAX_JITTER, false, false));
    }

    #[test]
    fn extreme_429_through_check_once_keeps_cadence_safe() {
        // End-to-end regression: a 429 whose Retry-After is the extreme
        // valid u64 — exactly what the pre-fix transport produced — must
        // survive check_once AND every later due() call without a panic.
        let t = FakeTransport::new(vec![Ok(HttpResponse {
            status: 429,
            location: None,
            retry_after: Some(Duration::from_secs(u64::MAX)),
            body: Vec::new(),
        })]);
        let (reason, override_) = check_once(t.as_ref(), CURRENT).unwrap_err();
        assert_eq!(reason, CheckReason::RateLimited);

        let launch = Instant::now();
        let c = Cadence {
            launch,
            last_attempt: Some(launch),
            last_success: None,
            failures: 1,
            retry_after_override: override_,
            jitter: Duration::ZERO,
        };
        let now = launch + BACKOFF_LADDER[2] + MAX_JITTER;
        assert!(!c.due_with_jitter(now, Duration::ZERO, false, false));
        assert!(!c.due_with_jitter(now, MAX_JITTER, false, false));
    }

    #[test]
    fn retry_after_header_clamps_extreme_valid_u64_to_seven_days() {
        // u64::MAX as a decimal header: a syntactically VALID
        // delay-seconds value whose raw Duration overflows every Instant
        // deadline sum. The transport clamps it to the documented ceiling.
        assert_eq!(
            parse_retry_after(&u64::MAX.to_string()),
            Some(MAX_RETRY_AFTER)
        );
        // At the cap it stays; just under it passes through untouched.
        assert_eq!(
            parse_retry_after(&MAX_RETRY_AFTER.as_secs().to_string()),
            Some(MAX_RETRY_AFTER)
        );
        assert_eq!(
            parse_retry_after("604799"),
            Some(Duration::from_secs(604_799))
        );
        // Trims surrounding whitespace and parses ordinary values.
        assert_eq!(parse_retry_after("7200"), Some(Duration::from_secs(7200)));
        assert_eq!(
            parse_retry_after("  3600 \t "),
            Some(Duration::from_secs(3600))
        );
        // RFC 7231 IMF-fixdate support (future, past, far-future clamped).
        let now = UNIX_EPOCH + Duration::from_secs(1_786_665_600); // 2026-08-14 00:00:00 GMT
        assert_eq!(
            parse_retry_after_at("Fri, 14 Aug 2026 02:00:00 GMT", now),
            Some(Duration::from_secs(7200))
        );
        assert_eq!(
            parse_retry_after_at("  Fri, 14 Aug 2026 00:05:00 GMT  ", now),
            Some(Duration::from_secs(300))
        );
        // Past HTTP-date -> 0s delay.
        assert_eq!(
            parse_retry_after_at("Thu, 13 Aug 2026 23:00:00 GMT", now),
            Some(Duration::ZERO)
        );
        // Far-future HTTP-date -> clamped to MAX_RETRY_AFTER (7 days).
        assert_eq!(
            parse_retry_after_at("Sat, 14 Nov 2026 00:00:00 GMT", now),
            Some(MAX_RETRY_AFTER)
        );
        // Leap day valid in 2028, invalid in 2027.
        assert!(parse_imf_fixdate("Tue, 29 Feb 2028 12:00:00 GMT").is_some());
        assert_eq!(parse_imf_fixdate("Mon, 29 Feb 2027 12:00:00 GMT"), None);
        // Unparseable (or out of u64 range) stays None — the ladder
        // governs on its own.
        for bad in [
            "soon",
            "",
            "   ",
            "-1",
            "+60",
            "1.5",
            "99999999999999999999",
            "Fri, 14 Aug 2026 02:00:00 UTC",
            "Fri, 31 Apr 2026 02:00:00 GMT",
        ] {
            assert_eq!(parse_retry_after_at(bad, now), None, "{bad:?}");
        }
    }

    #[test]
    fn clamped_429_override_bounds_the_wait_at_seven_days() {
        // The post-clamp contract: the fixed transport surfaces an extreme
        // Retry-After as exactly MAX_RETRY_AFTER, the override beats the
        // ladder top, and due() flips exactly at the 7-day deadline.
        let t = FakeTransport::new(vec![Ok(HttpResponse {
            status: 429,
            location: None,
            retry_after: Some(MAX_RETRY_AFTER),
            body: Vec::new(),
        })]);
        assert_eq!(
            check_once(t.as_ref(), CURRENT),
            Err((CheckReason::RateLimited, Some(MAX_RETRY_AFTER)))
        );

        let launch = Instant::now();
        let c = Cadence {
            launch,
            last_attempt: Some(launch),
            last_success: None,
            failures: 1,
            retry_after_override: Some(MAX_RETRY_AFTER),
            jitter: Duration::ZERO,
        };
        assert_eq!(c.effective_backoff(), MAX_RETRY_AFTER);
        // Ladder top (24h) no longer governs; the clamped override does.
        assert!(!c.due(launch + BACKOFF_LADDER[2], false, false));
        let just_under = MAX_RETRY_AFTER - Duration::from_secs(1);
        assert!(!c.due(launch + just_under, false, false));
        assert!(c.due(launch + MAX_RETRY_AFTER, false, false));
    }

    // ---- manager state machine ----

    #[test]
    fn manager_records_failure_never_as_uptodate_and_backs_off() {
        let t = FakeTransport::new(vec![resp(404, Vec::new())]);
        let m = UpdateManager::with_version(t.clone(), true, CURRENT);
        m.request_manual();
        let lease = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .expect("manual check due");
        assert_eq!(m.status(), UpdateStatus::Checking);
        m.run_check(&lease, SystemTime::UNIX_EPOCH);
        assert_eq!(
            m.status(),
            UpdateStatus::Failed {
                reason: CheckReason::Unavailable
            }
        );
        assert!(m.last_success().is_none());
        // Not due again until the 6h backoff elapses (failures = 1).
        let now = Instant::now();
        assert!(
            m.tick_with_jitter(now + Duration::from_secs(60), Duration::ZERO, false)
                .is_none(),
            "automatic re-check must respect the backoff ladder"
        );
    }

    #[test]
    fn manager_429_stores_override_and_success_clears_it() {
        let t = FakeTransport::new(vec![
            Ok(HttpResponse {
                status: 429,
                location: None,
                retry_after: Some(Duration::from_secs(2 * 60 * 60)),
                body: Vec::new(),
            }),
            resp(200, ok_version(CURRENT)),
        ]);
        let m = UpdateManager::with_version(t.clone(), true, CURRENT);
        m.request_manual();
        let lease = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .expect("manual check starts");
        m.run_check(&lease, SystemTime::UNIX_EPOCH);
        assert_eq!(
            m.status(),
            UpdateStatus::Failed {
                reason: CheckReason::RateLimited
            }
        );
        {
            let inner = m.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(inner.cadence.failures, 1);
            assert_eq!(
                inner.cadence.retry_after_override,
                Some(Duration::from_secs(2 * 60 * 60))
            );
        }
        drop(lease);
        // +3h: not due yet — the 6h ladder rung governs (a SHORTER
        // Retry-After does not shorten the wait).
        let at_3h = Instant::now() + Duration::from_secs(3 * 60 * 60);
        assert!(m.tick_with_jitter(at_3h, Duration::ZERO, false).is_none());
        // +7h: due past the rung; the scripted SUCCESS clears failures
        // and the override.
        let at_7h = Instant::now() + Duration::from_secs(7 * 60 * 60);
        let lease2 = m
            .tick_with_jitter(at_7h, Duration::ZERO, false)
            .expect("auto check due at +7h");
        m.run_check(&lease2, SystemTime::UNIX_EPOCH);
        assert_eq!(
            m.status(),
            UpdateStatus::UpToDate {
                latest: CURRENT.into()
            }
        );
        let inner = m.inner.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(inner.cadence.failures, 0);
        assert_eq!(inner.cadence.retry_after_override, None);
    }

    #[test]
    fn manager_single_flight_and_manual_pending() {
        let t = FakeTransport::new(vec![resp(200, ok_version(CURRENT))]);
        let m = UpdateManager::with_version(t.clone(), false, CURRENT);
        // Manual request while not busy starts exactly one check.
        m.request_manual();
        let lease = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .expect("manual check starts");
        // While in flight: a second manual request defers (no second lease).
        m.request_manual();
        assert!(m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .is_none());
        m.run_check(&lease, SystemTime::UNIX_EPOCH);
        drop(lease); // the resident drops the guard when the check returns
        assert_eq!(
            m.status(),
            UpdateStatus::UpToDate {
                latest: CURRENT.into()
            }
        );
        // The in-window re-arm is now IGNORED (anti-spam, 30s window):
        // no lease, no second request. The re-arm policy is covered in
        // manager_manual_rearm_inside_window_is_ignored.
        assert!(
            m.tick_with_jitter(Instant::now(), Duration::ZERO, false)
                .is_none(),
            "in-window manual re-arm must be ignored"
        );
        assert_eq!(t.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn manager_manual_rearm_inside_window_is_ignored() {
        let t = FakeTransport::new(vec![
            resp(200, ok_version(CURRENT)),
            resp(200, ok_version(CURRENT)),
        ]);
        let m = UpdateManager::with_version(t.clone(), false, CURRENT);
        m.request_manual();
        let lease = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m.run_check(&lease, SystemTime::UNIX_EPOCH);
        drop(lease);
        assert_eq!(t.calls.load(Ordering::SeqCst), 1);
        // A tight re-arm loop inside the window: requests are IGNORED (the
        // flag never becomes pending, so no second network call happens).
        for _ in 0..5 {
            m.request_manual();
            assert!(
                m.tick_with_jitter(Instant::now(), Duration::ZERO, false)
                    .is_none(),
                "no second check inside the manual window"
            );
        }
        assert_eq!(t.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn manager_deferred_while_capture_busy() {
        let t = FakeTransport::new(vec![resp(200, ok_version(CURRENT))]);
        let m = UpdateManager::with_version(t.clone(), true, CURRENT);
        m.request_manual();
        assert!(m
            .tick_with_jitter(Instant::now(), Duration::ZERO, true)
            .is_none());
        assert_eq!(t.calls.load(Ordering::SeqCst), 0);
        // The pending flag survives the deferral.
        assert!(m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .is_some());
    }

    #[test]
    fn manager_available_keeps_notes_url_and_label() {
        let t = FakeTransport::new(vec![resp(200, ok_version("0.4.0"))]);
        let m = UpdateManager::with_version(t, true, CURRENT);
        m.request_manual();
        let lease = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m.run_check(&lease, SystemTime::UNIX_EPOCH);
        assert_eq!(m.status().tray_label(), "Update available: v0.4.0");
        assert_eq!(m.notes_url().as_deref(), Some(notes_for("0.4.0").as_str()));
    }

    #[test]
    fn manager_initial_states_off_vs_not_checked_and_disable_transitions_to_off() {
        let off = UpdateManager::with_version(FakeTransport::new(vec![]), false, CURRENT);
        assert_eq!(off.status().tray_label(), "Updates: Off");
        off.set_enabled(true);
        assert_eq!(off.status(), UpdateStatus::NotChecked);
        off.set_enabled(false);
        assert_eq!(off.status(), UpdateStatus::Off);

        let on = UpdateManager::with_version(FakeTransport::new(vec![]), true, CURRENT);
        assert_eq!(on.status().tray_label(), "Updates: Not checked");
        on.set_enabled(false);
        assert_eq!(on.status(), UpdateStatus::Off);
    }

    #[test]
    fn manager_persists_single_jitter_across_repeated_ticks() {
        let m = UpdateManager::with_version(FakeTransport::new(vec![]), true, CURRENT);
        let launch = {
            let mut inner = m.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.cadence.jitter = Duration::from_secs(200);
            inner.cadence.launch
        };
        // Repeated ticks before launch + MIN_DELAY_AFTER_LAUNCH + 200s must
        // NEVER re-roll jitter and fire early.
        let before = launch + MIN_DELAY_AFTER_LAUNCH + Duration::from_secs(199);
        for _ in 0..50 {
            assert!(m.tick(before, false).is_none());
        }
        // Fires once the single persisted jitter elapses.
        let at = launch + MIN_DELAY_AFTER_LAUNCH + Duration::from_secs(200);
        assert!(m.tick(at, false).is_some());
    }

    #[test]
    fn manager_defers_ticks_while_confirmation_guard_held_and_validates_version() {
        let t = FakeTransport::new(vec![
            resp(200, ok_version("0.5.0")),
            resp(200, ok_version("0.6.0")),
        ]);
        let m = UpdateManager::with_version(t, true, CURRENT);
        m.request_manual();
        let lease = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m.run_check(&lease, SystemTime::UNIX_EPOCH);
        drop(lease);
        assert_eq!(
            m.status(),
            UpdateStatus::Available {
                latest: "0.5.0".into()
            }
        );

        // Hold confirmation dialog guard: even an overdue auto tick or manual
        // request must defer and leave Available intact.
        let guard = m
            .acquire_confirmation_guard()
            .expect("confirmation guard acquired");
        assert!(m.acquire_confirmation_guard().is_none());
        m.request_manual();
        assert!(m
            .tick_with_jitter(Instant::now() + CHECK_INTERVAL, Duration::ZERO, false)
            .is_none());
        assert_eq!(
            m.status(),
            UpdateStatus::Available {
                latest: "0.5.0".into()
            }
        );

        // begin_download rejects mismatched version and accepts exact match.
        assert!(m.begin_download("0.4.0".into()).is_none());
        assert!(m.begin_download("0.6.0".into()).is_none());
        let (install_lease, _cancel_rx) = m
            .begin_download("0.5.0".into())
            .expect("exact version begins download");
        install_lease.mark_completed();
        drop(install_lease);
        drop(guard);
    }

    #[test]
    fn check_lease_drop_recovers_from_panic_in_run_check() {
        struct PanickingTransport;
        impl UpdateTransport for PanickingTransport {
            fn get(
                &self,
                _url: &str,
                _timeout: Duration,
                _max_body: usize,
            ) -> Result<HttpResponse, TransportError> {
                panic!("synthetic transport panic");
            }
        }
        let m = Arc::new(UpdateManager::with_version(
            Arc::new(PanickingTransport),
            true,
            CURRENT,
        ));
        m.request_manual();
        let lease = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .expect("manual check starts");
        assert_eq!(m.status(), UpdateStatus::Checking);

        let m_clone = m.clone();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let lease = lease;
            m_clone.run_check(&lease, SystemTime::UNIX_EPOCH);
        }));
        assert!(res.is_err());

        // CheckLease::drop must have recovered status out of Checking and
        // recorded backoff so automatic ticks do not spin every 30s.
        assert_eq!(
            m.status(),
            UpdateStatus::Failed {
                reason: CheckReason::Unavailable
            }
        );
        {
            let inner = m.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(inner.cadence.failures, 1);
            assert!(inner.cadence.last_attempt.is_some());
        }
        assert!(m
            .tick_with_jitter(
                Instant::now() + Duration::from_secs(60),
                Duration::ZERO,
                false
            )
            .is_none());
    }

    // ---- local cadence persistence ----

    #[test]
    fn manager_persists_last_success_and_defers_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("update-cadence.toml");
        let check_epoch = 1_786_665_600u64; // 2026-08-14 00:00 UTC
        let check_time = UNIX_EPOCH + Duration::from_secs(check_epoch);

        let t1 = FakeTransport::new(vec![resp(200, ok_version(CURRENT))]);
        let m1 = UpdateManager::with_version(t1, true, CURRENT).with_state_path(state_path.clone());
        m1.request_manual();
        let lease = m1
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m1.run_check(&lease, check_time);
        drop(lease);

        let contents = std::fs::read_to_string(&state_path).unwrap();
        assert!(contents.contains(&check_epoch.to_string()));
        assert!(!contents.contains("etag"));

        // Simulated restart 1 hour later: auto check must defer for the
        // remaining 23h, while last_success label is immediately restored.
        let restart_sys = UNIX_EPOCH + Duration::from_secs(check_epoch + 3600);
        let restart_inst = Instant::now();
        let t2 = FakeTransport::new(vec![resp(200, ok_version(CURRENT))]);
        let m2 = UpdateManager::with_version(t2, true, CURRENT).load_state_at(
            state_path,
            restart_sys,
            restart_inst,
        );
        assert_eq!(m2.last_success().as_deref(), Some("2026-08-14 00:00 UTC"));
        assert!(
            m2.tick_with_jitter(
                restart_inst + MIN_DELAY_AFTER_LAUNCH + Duration::from_secs(60),
                Duration::ZERO,
                false,
            )
            .is_none(),
            "persisted 24h cadence must suppress immediate post-restart check"
        );
        assert!(
            m2.tick_with_jitter(
                restart_inst + Duration::from_secs(23 * 3600),
                Duration::ZERO,
                false,
            )
            .is_some(),
            "auto check becomes due once the remaining 23h elapses"
        );
    }

    #[test]
    fn manager_persists_backoff_and_ignores_corrupt_state_file() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("update-cadence.toml");
        let fail_epoch = 1_786_665_600u64;
        let fail_time = UNIX_EPOCH + Duration::from_secs(fail_epoch);

        // 429 with 48h Retry-After persists backoff_until_epoch.
        let t1 = FakeTransport::new(vec![Ok(HttpResponse {
            status: 429,
            location: None,
            retry_after: Some(Duration::from_secs(48 * 3600)),
            body: Vec::new(),
        })]);
        let m1 = UpdateManager::with_version(t1, true, CURRENT).with_state_path(state_path.clone());
        m1.request_manual();
        let lease = m1
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m1.run_check(&lease, fail_time);
        drop(lease);

        let restart_sys = UNIX_EPOCH + Duration::from_secs(fail_epoch + 3600);
        let restart_inst = Instant::now();
        let m2 = UpdateManager::with_version(FakeTransport::new(vec![]), true, CURRENT)
            .load_state_at(state_path.clone(), restart_sys, restart_inst);
        assert!(m2
            .tick_with_jitter(
                restart_inst + Duration::from_secs(46 * 3600),
                Duration::ZERO,
                false,
            )
            .is_none());
        assert!(m2
            .tick_with_jitter(
                restart_inst + Duration::from_secs(47 * 3600),
                Duration::ZERO,
                false,
            )
            .is_some());

        // Corrupt or unknown-field state file fails open without blocking checks.
        std::fs::write(&state_path, "not valid toml = = =").unwrap();
        let m3 = UpdateManager::with_version(FakeTransport::new(vec![]), true, CURRENT)
            .load_state_at(state_path, restart_sys, restart_inst);
        assert!(m3.last_success().is_none());
        assert!(m3
            .tick_with_jitter(restart_inst + MIN_DELAY_AFTER_LAUNCH, Duration::ZERO, false)
            .is_some());
    }

    #[test]
    fn error_chain_walks_source_to_classify_tls() {
        #[derive(Debug)]
        struct Leaf(&'static str);
        impl std::fmt::Display for Leaf {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.0)
            }
        }
        impl std::error::Error for Leaf {}

        #[derive(Debug)]
        struct Wrapper {
            inner: Leaf,
        }
        impl std::fmt::Display for Wrapper {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("io failure")
            }
        }
        impl std::error::Error for Wrapper {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.inner)
            }
        }

        let tls_wrapped = Wrapper {
            inner: Leaf("invalid peer certificate: UnknownIssuer"),
        };
        assert!(error_chain_indicates_tls(
            Some("connection failed"),
            Some(&tls_wrapped),
        ));

        let plain_wrapped = Wrapper {
            inner: Leaf("connection refused"),
        };
        assert!(!error_chain_indicates_tls(
            Some("connection failed"),
            Some(&plain_wrapped),
        ));

        // Shared agent singleton returns the exact same static reference.
        assert!(std::ptr::eq(UreqTransport::agent(), UreqTransport::agent()));
    }

    #[test]
    fn unified_tauri_manifest_parses_and_validates_platform_urls() {
        let unified = br#"{
            "version": "0.5.0",
            "notes": "ClipOCR v0.5.0 - see release notes on GitHub.",
            "notes_url": "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.5.0",
            "pub_date": "2026-12-20T18:00:00Z",
            "platforms": {
                "darwin-aarch64": {
                    "signature": "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWdu",
                    "url": "https://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/ClipOCR_universal.app.tar.gz"
                },
                "darwin-x86_64": {
                    "signature": "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWdu",
                    "url": "https://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/ClipOCR_universal.app.tar.gz"
                },
                "windows-x86_64": {
                    "signature": "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWdu",
                    "url": "https://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/ClipOCR_0.5.0_x64-setup.exe"
                },
                "linux-x86_64": {
                    "signature": "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWdu",
                    "url": "https://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/ClipOCR_0.5.0_amd64.AppImage"
                }
            }
        }"#;
        let t = FakeTransport::new(vec![resp(200, unified.to_vec())]);
        match check_once(t.as_ref(), CURRENT) {
            Ok(CheckOutcome::Available(rel)) => {
                assert_eq!(rel.version, "0.5.0");
                assert_eq!(rel.notes_url, notes_for("0.5.0"));
                assert_eq!(
                    rel.notes.as_deref(),
                    Some("ClipOCR v0.5.0 - see release notes on GitHub.")
                );
                assert_eq!(rel.pub_date.as_deref(), Some("2026-12-20T18:00:00Z"));
                assert!(rel.raw_manifest.is_some());
                if !current_updater_targets().is_empty() {
                    assert!(rel.has_platform_artifact);
                }
            }
            other => panic!("expected Available, got {other:?}"),
        }

        // Non-allowlisted host, CDN host inside manifest, or wrong version tag must fail closed.
        for bad_url in [
            "https://evil.test/ClipOCR.app.tar.gz",
            "https://objects.githubusercontent.com/signed/ClipOCR_0.5.0_x64-setup.exe",
            "https://github.com/cortexuvula/clip-ocr/releases/download/v0.4.0/ClipOCR_universal.app.tar.gz",
            "https://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/%2e%2e/v0.4.0/ClipOCR.tar.gz",
            "https://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/ClipOCR.tar.gz?x=1",
        ] {
            let bad_platform = format!(
                r#"{{
                    "version": "0.5.0",
                    "notes": "ClipOCR v0.5.0",
                    "notes_url": "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.5.0",
                    "pub_date": "2026-12-20T18:00:00Z",
                    "platforms": {{
                        "darwin-aarch64": {{
                            "signature": "dW50cnVzdGVk",
                            "url": "{bad_url}"
                        }}
                    }}
                }}"#
            );
            let t_bad = FakeTransport::new(vec![resp(200, bad_platform.into_bytes())]);
            assert_eq!(
                check_once(t_bad.as_ref(), CURRENT),
                Err((CheckReason::Unavailable, None)),
                "manifest platform URL {bad_url:?} must fail closed"
            );
        }
    }

    #[test]
    fn allowed_download_url_enforces_https_and_host_allowlist() {
        for ok in [
            "https://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/ClipOCR.app.tar.gz",
            "https://objects.githubusercontent.com/signed/asset?x=1",
            "https://release-assets.githubusercontent.com/asset",
        ] {
            assert!(is_allowed_download_url(ok), "{ok} should be allowed");
        }
        for bad in [
            "http://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/ClipOCR.app.tar.gz",
            "https://github.com/other/repo/releases/download/v0.5.0/evil.tar.gz",
            "https://github.com/cortexuvula/clip-ocr/releases/download/",
            "https://github.com/cortexuvula/clip-ocr/releases/download/../evil",
            "https://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/../../other",
            "https://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/%2e%2e/evil",
            "https://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/%2E%2E/evil",
            "https://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/a%5cb",
            "https://github.com/cortexuvula/clip-ocr/releases/download/v0.5.0/a%2fb",
            "https://github.com:443/cortexuvula/clip-ocr/releases/download/v0.5.0/a",
            "https://github.com/anything",
            "https://objects.githubusercontent.com",
            "https://objects.githubusercontent.com/",
            "https://objects.githubusercontent.com/?x=1",
            "https://objects.githubusercontent.com/%2e%2e/secret",
            "https://objects.githubusercontent.com:8443/signed/asset",
            "https://user:pass@objects.githubusercontent.com/signed/asset",
            "https://evil.test/asset",
            "https://github.com.evil.test/asset",
            "https://github.com@evil.test/asset",
            "https://objects.githubusercontent.com/signed/asset\r\nEvil: 1",
            "/relative/path",
            "",
        ] {
            assert!(!is_allowed_download_url(bad), "{bad} must be rejected");
        }
    }

    #[test]
    fn manager_install_lifecycle_transitions_and_guards() {
        let t = FakeTransport::new(vec![resp(200, ok_version("0.5.0"))]);
        let m = UpdateManager::with_version(t, true, CURRENT);

        // Cannot start download before an update is Available.
        assert!(m.begin_download("0.5.0".into()).is_none());
        assert!(!m.is_installing());

        // Discover v0.5.0 -> Available.
        m.request_manual();
        let lease = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m.run_check(&lease, SystemTime::UNIX_EPOCH);
        drop(lease);
        assert_eq!(
            m.status(),
            UpdateStatus::Available {
                latest: "0.5.0".into()
            }
        );

        // Available -> Downloading; second concurrent begin_download returns None.
        let (install_lease, _cancel_rx) = m
            .begin_download("0.5.0".into())
            .expect("begin_download succeeds");
        assert!(m.begin_download("0.5.0".into()).is_none());
        assert!(m.is_installing());
        assert!(m.is_downloading());
        assert!(!m.is_applying_install());
        assert_eq!(m.status().tray_label(), "Downloading v0.5.0…");

        // Progress updates clamp to 100 and ignore mismatched versions.
        m.set_download_progress("0.9.9", Some(50), 500, Some(1000));
        assert_eq!(
            m.status(),
            UpdateStatus::Downloading {
                latest: "0.5.0".into(),
                percent: None,
                downloaded_bytes: Some(0),
                total_bytes: None,
            }
        );
        m.set_download_progress("0.5.0", Some(42), 420, Some(1000));
        assert_eq!(m.status().tray_label(), "Downloading v0.5.0… 42%");
        m.set_download_progress("0.5.0", Some(150), 1500, Some(1000));
        assert_eq!(
            m.status(),
            UpdateStatus::Downloading {
                latest: "0.5.0".into(),
                percent: Some(100),
                downloaded_bytes: Some(1500),
                total_bytes: Some(1000),
            }
        );

        // Periodic/manual ticks defer while downloading/installing.
        assert!(m
            .tick_with_jitter(Instant::now() + CHECK_INTERVAL, Duration::ZERO, false)
            .is_none());

        // Downloading -> Installing.
        assert!(m.begin_install(&install_lease, "0.5.0".into()));
        assert!(m.is_installing());
        assert!(!m.is_downloading());
        assert!(m.is_applying_install());
        // Cannot cancel once Installing has begun.
        assert!(!m.cancel_download());
        assert!(m.begin_download("0.5.0".into()).is_none());
        assert_eq!(m.status().tray_label(), "Installing v0.5.0…");

        // Failure transitions cleanly out of installing, preserves Available
        // metadata, and allows immediate retry without 30s throttle.
        m.fail_install(&install_lease, CheckReason::VerificationFailed);
        drop(install_lease);
        assert!(!m.is_installing());
        assert!(!m.is_applying_install());
        assert_eq!(
            m.status(),
            UpdateStatus::Failed {
                reason: CheckReason::VerificationFailed
            }
        );
        assert_eq!(m.notes_url().as_deref(), Some(notes_for("0.5.0").as_str()));
        assert_eq!(
            m.available().as_ref().map(|a| a.version.as_str()),
            Some("0.5.0")
        );
        assert_eq!(
            CheckReason::VerificationFailed.label(),
            "Update signature verification failed"
        );
        assert_eq!(
            CheckReason::DownloadFailed.label(),
            "Update download failed"
        );
        assert_eq!(CheckReason::InstallFailed.label(), "Update install failed");
        assert_eq!(m.status().tray_label(), "Updates: Update failed");

        // Immediate retry install from Failed (install phase) succeeds!
        let (retry_lease, _retry_rx) = m
            .begin_download("0.5.0".into())
            .expect("retry install from Failed must succeed immediately");
        assert!(m.is_downloading());
        retry_lease.mark_completed();
        drop(retry_lease);
    }

    #[test]
    fn fail_install_clears_manual_throttle_and_preserves_metadata_for_recheck() {
        let t = FakeTransport::new(vec![
            resp(200, ok_version("0.5.0")),
            resp(200, ok_version("0.5.0")),
        ]);
        let m = UpdateManager::with_version(t.clone(), true, CURRENT);
        let now = Instant::now();
        assert_eq!(
            m.request_manual_checked(now, false),
            ManualRequestOutcome::Queued
        );
        let lease = m.tick_with_jitter(now, Duration::ZERO, false).unwrap();
        m.run_check(&lease, SystemTime::UNIX_EPOCH);
        drop(lease);

        // Immediately after check, manual request is throttled.
        assert!(matches!(
            m.request_manual_checked(now + Duration::from_secs(1), false),
            ManualRequestOutcome::Throttled {
                retry_after_secs: 29
            }
        ));

        // Start download and fail it: last_started clears so manual recheck
        // works immediately inside the 30s window.
        let (install_lease, _rx) = m.begin_download("0.5.0".into()).unwrap();
        m.fail_install(&install_lease, CheckReason::DownloadFailed);
        drop(install_lease);
        assert_eq!(
            m.request_manual_checked(now + Duration::from_secs(2), false),
            ManualRequestOutcome::Queued
        );
    }

    #[test]
    fn download_cancellation_reverts_to_available_preserving_metadata() {
        let unified = br#"{
            "version": "0.5.0",
            "notes": "Fix OCR crash",
            "notes_url": "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.5.0",
            "pub_date": "2026-12-20T18:00:00Z"
        }"#;
        let t = FakeTransport::new(vec![resp(200, unified.to_vec())]);
        let m = UpdateManager::with_version(t, true, CURRENT);
        m.request_manual();
        let lease = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m.run_check(&lease, SystemTime::UNIX_EPOCH);
        drop(lease);

        let seq_before = m.snapshot().seq;
        let (install_lease, mut cancel_rx) = m.begin_download("0.5.0".into()).unwrap();
        assert!(m.snapshot().can_cancel);
        assert!(m.cancel_download());
        // Cancel signal fired!
        assert!(cancel_rx.try_recv().is_ok());
        assert!(install_lease.is_cancelled());
        // begin_install must refuse a cancelled lease.
        assert!(!m.begin_install(&install_lease, "0.5.0".into()));
        // Dropping the cancelled lease must NOT turn Available into Failed.
        drop(install_lease);

        let snap = m.snapshot();
        assert!(snap.seq > seq_before);
        assert_eq!(
            snap.status,
            UpdateStatus::Available {
                latest: "0.5.0".into()
            }
        );
        assert!(!snap.can_cancel);
        let avail = snap.available.expect("available metadata preserved");
        assert_eq!(avail.notes.as_deref(), Some("Fix OCR crash"));
        assert_eq!(avail.pub_date.as_deref(), Some("2026-12-20T18:00:00Z"));
    }

    #[test]
    fn fail_install_after_cancel_download_preserves_available() {
        let t = FakeTransport::new(vec![resp(200, ok_version("0.5.0"))]);
        let m = UpdateManager::with_version(t, true, CURRENT);
        m.request_manual();
        let check_lease = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m.run_check(&check_lease, SystemTime::UNIX_EPOCH);
        drop(check_lease);

        let (install_lease, _cancel_rx) = m.begin_download("0.5.0".into()).unwrap();
        assert!(m.cancel_download());
        let seq_after_cancel = m.snapshot().seq;

        // A racing failure after cancellation must return false and leave
        // Available + seq untouched.
        assert!(!m.fail_install(&install_lease, CheckReason::DownloadFailed));
        drop(install_lease);

        let snap = m.snapshot();
        assert_eq!(snap.seq, seq_after_cancel);
        assert_eq!(
            snap.status,
            UpdateStatus::Available {
                latest: "0.5.0".into()
            }
        );
        assert_eq!(m.notes_url().as_deref(), Some(notes_for("0.5.0").as_str()));
    }

    #[test]
    fn install_lease_drop_recovers_from_panic_and_runs_hook() {
        let t = FakeTransport::new(vec![resp(200, ok_version("0.5.0"))]);
        let m = Arc::new(UpdateManager::with_version(t, true, CURRENT));
        m.request_manual();
        let check_lease = m
            .tick_with_jitter(Instant::now(), Duration::ZERO, false)
            .unwrap();
        m.run_check(&check_lease, SystemTime::UNIX_EPOCH);
        drop(check_lease);

        let hook_ran = Arc::new(AtomicBool::new(false));
        let (mut install_lease, _rx) = m.begin_download("0.5.0".into()).unwrap();
        let hook_flag = hook_ran.clone();
        install_lease.set_on_abnormal_drop(move || {
            hook_flag.store(true, Ordering::SeqCst);
        });

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _lease = install_lease;
            panic!("synthetic install panic");
        }));
        assert!(res.is_err());
        assert!(hook_ran.load(Ordering::SeqCst));
        assert!(!m.is_installing());
        assert_eq!(
            m.status(),
            UpdateStatus::Failed {
                reason: CheckReason::InstallFailed
            }
        );
        // Available metadata still intact and retryable!
        assert_eq!(m.notes_url().as_deref(), Some(notes_for("0.5.0").as_str()));
        let (retry_lease, _rx2) = m.begin_download("0.5.0".into()).unwrap();
        retry_lease.mark_completed();
    }

    #[test]
    fn background_check_failure_preserves_available_update_while_recording_backoff() {
        let t = FakeTransport::new(vec![
            resp(200, ok_version("0.5.0")),
            Err(TransportError::Offline),
        ]);
        let m = UpdateManager::with_version(t, true, CURRENT);
        let launch = {
            let inner = m.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.cadence.launch
        };
        // First automatic check discovers v0.5.0.
        let lease1 = m
            .tick_with_jitter(launch + MIN_DELAY_AFTER_LAUNCH, Duration::ZERO, false)
            .unwrap();
        m.run_check(&lease1, SystemTime::UNIX_EPOCH);
        drop(lease1);
        assert_eq!(
            m.status(),
            UpdateStatus::Available {
                latest: "0.5.0".into()
            }
        );

        // Next automatic check 24h later fails offline: must preserve Available
        // + notes_url while still incrementing cadence failures for backoff.
        let lease2 = m
            .tick_with_jitter(
                Instant::now() + CHECK_INTERVAL + Duration::from_secs(60),
                Duration::ZERO,
                false,
            )
            .unwrap();
        m.run_check(&lease2, SystemTime::UNIX_EPOCH);
        drop(lease2);
        assert_eq!(
            m.status(),
            UpdateStatus::Available {
                latest: "0.5.0".into()
            }
        );
        assert_eq!(m.notes_url().as_deref(), Some(notes_for("0.5.0").as_str()));
        let inner = m.inner.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(inner.cadence.failures, 1);
    }

    #[test]
    fn request_manual_checked_reports_deferred_busy_and_throttled() {
        let t = FakeTransport::new(vec![resp(200, ok_version(CURRENT))]);
        let m = UpdateManager::with_version(t, false, CURRENT);
        let now = Instant::now();

        // Capture busy -> Deferred (and pending_manual is set).
        assert_eq!(
            m.request_manual_checked(now, true),
            ManualRequestOutcome::Deferred
        );
        assert!(m.snapshot().pending_manual);

        // Start check -> Busy while in flight.
        let lease = m.tick_with_jitter(now, Duration::ZERO, false).unwrap();
        assert_eq!(
            m.request_manual_checked(now, false),
            ManualRequestOutcome::Busy
        );
        m.run_check(&lease, SystemTime::UNIX_EPOCH);
        drop(lease);

        // Inside 30s window -> Throttled with positive retry_after_secs.
        match m.request_manual_checked(now + Duration::from_secs(5), false) {
            ManualRequestOutcome::Throttled { retry_after_secs } => {
                assert_eq!(retry_after_secs, 25);
            }
            other => panic!("expected Throttled, got {other:?}"),
        }
        // Past 30s window -> Queued.
        assert_eq!(
            m.request_manual_checked(now + MANUAL_REQUEST_WINDOW, false),
            ManualRequestOutcome::Queued
        );
    }

    #[test]
    fn sanitize_notes_strips_control_chars_and_truncates_cleanly() {
        assert_eq!(sanitize_notes(None), None);
        assert_eq!(sanitize_notes(Some("   \n\t ".into())), None);
        assert_eq!(
            sanitize_notes(Some("Line 1\r\nLine\x00 2\x07".into())),
            Some("Line 1\nLine 2".into())
        );
        let long = "a".repeat(MAX_NOTES_CHARS + 50);
        let out = sanitize_notes(Some(long)).unwrap();
        assert_eq!(out.chars().count(), MAX_NOTES_CHARS);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn macos_bundle_self_update_gating_checks_app_translocation_and_writable_mount() {
        assert!(macos_bundle_self_update_supported(
            Some(Path::new(
                "/Applications/ClipOCR.app/Contents/MacOS/clipocr"
            )),
            |_| true
        ));
        // Read-only mounted DMG rejected.
        assert!(!macos_bundle_self_update_supported(
            Some(Path::new(
                "/Volumes/ClipOCR/ClipOCR.app/Contents/MacOS/clipocr"
            )),
            |_| false
        ));
        // Gatekeeper AppTranslocation rejected.
        assert!(!macos_bundle_self_update_supported(
            Some(Path::new(
                "/private/var/folders/xx/AppTranslocation/ABC/d/ClipOCR.app/Contents/MacOS/clipocr"
            )),
            |_| true
        ));
        // Non-.app dev/CLI binary rejected.
        assert!(!macos_bundle_self_update_supported(
            Some(Path::new("/Users/dev/clip-ocr/target/debug/clipocr")),
            |_| true
        ));
        assert!(!macos_bundle_self_update_supported(None, |_| true));
    }

    #[test]
    fn persisted_cadence_rejects_oversize_and_unix_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let oversize_path = dir.path().join("oversize.toml");
        std::fs::write(
            &oversize_path,
            "#".repeat(MAX_CADENCE_FILE_BYTES as usize + 10),
        )
        .unwrap();
        assert!(load_persisted_cadence(&oversize_path).is_none());

        #[cfg(unix)]
        {
            let real = dir.path().join("real.toml");
            std::fs::write(&real, "last_success_epoch = 1786665600\n").unwrap();
            let link = dir.path().join("link.toml");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(load_persisted_cadence(&link).is_none());
        }
    }

    #[test]
    fn ureq_transport_real_http_loopback_enforces_size_cap_redirects_429_and_timeout() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        fn spawn_once(reply: Vec<u8>, delay: Duration) -> (String, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut req_buf = [0u8; 512];
                    let _ = stream.read(&mut req_buf);
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                    let _ = stream.write_all(&reply);
                    let _ = stream.flush();
                }
            });
            (format!("http://{addr}/test"), handle)
        }

        let transport = UreqTransport;

        // 1. 200 OK with body within max_body.
        let (url, h) = spawn_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_vec(),
            Duration::ZERO,
        );
        let r = transport.get(&url, Duration::from_secs(2), 16).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello");
        h.join().unwrap();

        // 2. 200 OK exceeding max_body returns exactly max_body + 1 bytes so caller rejects it.
        let big = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{}",
            "x".repeat(64)
        );
        let (url, h) = spawn_once(big.into_bytes(), Duration::ZERO);
        let r = transport.get(&url, Duration::from_secs(2), 16).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body.len(), 17);
        h.join().unwrap();

        // 3. 302 redirect returns Location without following automatically.
        let (url, h) = spawn_once(
            b"HTTP/1.1 302 Found\r\nLocation: https://objects.githubusercontent.com/a\r\nContent-Length: 4\r\nConnection: close\r\n\r\nmove"
                .to_vec(),
            Duration::ZERO,
        );
        let r = transport.get(&url, Duration::from_secs(2), 64).unwrap();
        assert_eq!(r.status, 302);
        assert_eq!(
            r.location.as_deref(),
            Some("https://objects.githubusercontent.com/a")
        );
        h.join().unwrap();

        // 4. 429 extracts and clamps Retry-After.
        let (url, h) = spawn_once(
            b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 999999999\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
            Duration::ZERO,
        );
        let r = transport.get(&url, Duration::from_secs(2), 64).unwrap();
        assert_eq!(r.status, 429);
        assert_eq!(r.retry_after, Some(MAX_RETRY_AFTER));
        h.join().unwrap();

        // 5. Slow server triggers Connection timeout error.
        let (url, h) = spawn_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
            Duration::from_millis(400),
        );
        let err = transport
            .get(&url, Duration::from_millis(80), 64)
            .unwrap_err();
        assert_eq!(err, TransportError::Connection);
        h.join().unwrap();
    }

    // ---- time formatting ----

    #[test]
    fn format_utc_known_timestamps() {
        assert_eq!(format_utc(SystemTime::UNIX_EPOCH), "1970-01-01 00:00 UTC");
        assert_eq!(
            format_utc_iso(SystemTime::UNIX_EPOCH),
            "1970-01-01T00:00:00Z"
        );
        // 2026-08-14 00:00:00 UTC = 1786665600.
        let t = UNIX_EPOCH + Duration::from_secs(1_786_665_600);
        assert_eq!(format_utc(t), "2026-08-14 00:00 UTC");
        assert_eq!(format_utc_iso(t), "2026-08-14T00:00:00Z");
        // End-of-month and leap-day boundaries.
        let t = UNIX_EPOCH + Duration::from_secs(1_782_624_000);
        let s = format_utc(t);
        assert!(s.ends_with("UTC") && s.len() == "YYYY-MM-DD HH:MM UTC".len());
    }
}

#[cfg(test)]
mod hostile_url_tests {
    use super::*;

    #[test]
    fn canonical_release_url_rejects_hostile_inputs() {
        // Exact shapes the launcher accepts: the tag URLs release.yml
        // generates.
        assert!(is_canonical_release_url(
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0"
        ));
        assert!(is_canonical_release_url(
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v1.2.3-rc.1"
        ));
        // Nothing hostile reaches the launch path: quotes (cmd metachars
        // via `start`), ampersands, pipes, semicolons, percent-encoding,
        // dot-dot segments, backslashes, spaces, queries, fragments, other
        // hosts, and empty/degenerate tails are all rejected.
        for hostile in [
            r#"https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0\"&calc"#,
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0&calc",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0|calc",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0;calc",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0%00",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0%41",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v..",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0/../evil",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0\\evil",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v 0.4.0",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0?x=1",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.4.0#frag",
            "https://evil.test/cortexuvula/clip-ocr/releases/tag/v0.4.0",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/",
            "https://github.com/cortexuvula/clip-ocr/releases/tag/v#",
            "",
        ] {
            assert!(
                !is_canonical_release_url(hostile),
                "{hostile:?} must never reach the launch path"
            );
        }
    }
}
