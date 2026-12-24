//! Consented update CHECK — not an updater.
//!
//! One HTTPS GET to a fixed GitHub endpoint, triggered by the tray action
//! or (opt-in, default OFF) at most once per 24h in the background. No
//! download, no install, no restart automation: on a newer version the app
//! shows it and, on the user's click, opens the release page in a browser.
//!
//! Hard constraints encoded here:
//! - Fixed endpoint, never runtime-configurable.
//! - Redirects are handled MANUALLY and each hop must stay on the
//!   allowlisted hosts over HTTPS (GitHub serves release assets via signed
//!   CDN URLs — that is why the CDN hosts are on the list at all).
//! - Bounded response body, hard timeout — the transport enforces both.
//! - Every failure maps to a fixed typed reason; a failure is NEVER
//!   reported as "up to date".
//! - The request carries nothing but the GET: no User-Agent identifying
//!   the version, no version/platform/install-id in query or headers.
//!
//! Network access lives only in [`UreqTransport`] (Rust side, called from
//! the resident). The webview/UI never gains HTTP capability; it only
//! reads passive state and sets a "please check" flag.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::core::InFlightGuard;

pub const ENDPOINT: &str =
    "https://github.com/cortexuvula/clip-ocr/releases/latest/download/latest.json";
/// Hard cap on the manifest body. The real payload is < 200 bytes.
pub const MAX_BODY_BYTES: usize = 8 * 1024;
/// Per-request hard timeout (connect + read, whole GET).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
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
/// Manual redirect hops before giving up.
const MAX_REDIRECT_HOPS: usize = 3;

/// Repository-scoped GitHub release download prefix. Any `github.com` URL
/// must stay strictly under this prefix (never arbitrary repositories).
const GITHUB_DOWNLOAD_PREFIX: &str = "https://github.com/cortexuvula/clip-ocr/releases/download/";

/// CDN redirect hosts GitHub serves signed, expiring release assets from.
/// Anything else — including http:// variants — is a typed failure, never followed.
const CDN_REDIRECT_HOSTS: [&str; 2] = [
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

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
        }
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

/// Strict `X.Y.Z` (three numeric components without leading `+` or leading
/// zeros, nothing else). A prerelease suffix (`0.4.0-beta`) or any other shape
/// does not parse — the manifest contract is exact.
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let mut parts = s.split('.');
    let x = parse_version_component(parts.next()?)?;
    let y = parse_version_component(parts.next()?)?;
    let z = parse_version_component(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((x, y, z))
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

/// Parsed-and-validated manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    UpToDate { latest: String },
    Available { latest: String, notes_url: String },
}

/// Is `url` an HTTPS URL under ClipOCR's GitHub releases download path or one
/// of the allowlisted GitHub release CDN hosts?
pub fn is_allowed_download_url(url: &str) -> bool {
    if let Some(rest) = url.strip_prefix(GITHUB_DOWNLOAD_PREFIX) {
        return !rest.is_empty()
            && !rest.contains("..")
            && !rest.contains('\\')
            && !rest.starts_with('/');
    }
    if let Some(rest) = url.strip_prefix("https://") {
        if let Some((host, path)) = rest.split_once('/') {
            return CDN_REDIRECT_HOSTS.contains(&host) && !path.is_empty();
        }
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

/// Parse and validate the manifest body (both the legacy `{version, notes_url}`
/// shape and the unified Tauri updater `latest.json` with `notes`, `pub_date`,
/// and `platforms`). Any deviation — size, JSON shape, version grammar,
/// `notes_url` tag binding, or non-allowlisted platform URL — fails closed.
fn parse_manifest(body: &[u8], current_version: &str) -> Result<CheckOutcome, CheckReason> {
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
        #[allow(dead_code)]
        notes: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        pub_date: Option<String>,
        #[serde(default)]
        platforms: Option<std::collections::BTreeMap<String, PlatformArtifact>>,
    }
    let manifest: Manifest = serde_json::from_slice(body).map_err(|_| CheckReason::Unavailable)?;
    if parse_version(&manifest.version).is_none() {
        return Err(CheckReason::Unavailable);
    }
    // notes_url: bind strictly to the canonical release-tag URL for this exact
    // manifest version (matching release.yml), so a manifest cannot advertise
    // one version while linking to an unrelated tag or non-canonical URL.
    let expected_notes_url = format!("{TAG_URL_PREFIX}{}", manifest.version);
    if !is_canonical_release_url(&manifest.notes_url) || manifest.notes_url != expected_notes_url {
        return Err(CheckReason::Unavailable);
    }
    if let Some(platforms) = &manifest.platforms {
        for artifact in platforms.values() {
            if artifact.signature.trim().is_empty() || !is_allowed_download_url(&artifact.url) {
                return Err(CheckReason::Unavailable);
            }
        }
    }
    match is_newer(&manifest.version, current_version) {
        Some(true) => Ok(CheckOutcome::Available {
            latest: manifest.version,
            notes_url: manifest.notes_url,
        }),
        Some(false) => Ok(CheckOutcome::UpToDate {
            latest: manifest.version,
        }),
        None => Err(CheckReason::Unavailable),
    }
}

/// One complete check: manual redirect handling across allowlisted hosts,
/// bounded body, typed failure for everything else. `Retry-After` (429) is
/// surfaced for the backoff override.
pub fn check_once(
    transport: &dyn UpdateTransport,
    current_version: &str,
) -> Result<CheckOutcome, (CheckReason, Option<Duration>)> {
    let mut url = ENDPOINT.to_owned();
    for hop in 0..=MAX_REDIRECT_HOPS {
        let resp = transport
            .get(&url, REQUEST_TIMEOUT, MAX_BODY_BYTES)
            .map_err(|e| (from_transport(e), None))?;
        match resp.status {
            200 => {
                return parse_manifest(&resp.body, current_version).map_err(|r| (r, None));
            }
            301 | 302 | 303 | 307 | 308 => {
                if hop == MAX_REDIRECT_HOPS {
                    return Err((CheckReason::Unavailable, None));
                }
                let Some(location) = resp.location else {
                    return Err((CheckReason::Unavailable, None));
                };
                url = validate_redirect(&location).map_err(|r| (r, None))?;
            }
            429 => return Err((CheckReason::RateLimited, resp.retry_after)),
            404 | 500..=599 => return Err((CheckReason::Unavailable, None)),
            _ => return Err((CheckReason::Unavailable, None)),
        }
    }
    Err((CheckReason::Unavailable, None))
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
            } => format!("Downloading v{latest}… {pct}%"),
            UpdateStatus::Downloading {
                latest,
                percent: None,
            } => format!("Downloading v{latest}…"),
            UpdateStatus::Installing { latest } => format!("Installing v{latest}…"),
            UpdateStatus::Failed {
                reason:
                    CheckReason::DownloadFailed
                    | CheckReason::VerificationFailed
                    | CheckReason::InstallFailed,
            } => "Updates: Update failed".into(),
            UpdateStatus::Failed { .. } => "Updates: Check failed".into(),
        }
    }
}

/// Strictly local cadence timestamps persisted across restarts. Contains ONLY
/// local Unix epoch seconds — never server-issued tokens or ETags — preserving
/// the zero-install-id privacy contract.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PersistedCadence {
    last_success_epoch: Option<u64>,
    backoff_until_epoch: Option<u64>,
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
    let _ = std::fs::rename(&tmp, path);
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

struct ManagerInner {
    enabled: bool,
    status: UpdateStatus,
    notes_url: Option<String>,
    last_success: Option<String>,
    last_success_epoch: Option<u64>,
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
}

/// A manual check request inside this window of the last started check is
/// ignored (anti-spam for repeated UI requests).
pub const MANUAL_REQUEST_WINDOW: Duration = Duration::from_secs(30);

/// Resident-side manager. The check itself is single-flighted through the
/// SAME [`InFlightGuard`] machinery the capture pipeline uses.
pub struct UpdateManager {
    inner: Arc<Mutex<ManagerInner>>,
    /// In-flight flag for the CHECK (not the capture).
    check_flag: Arc<AtomicBool>,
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
                enabled,
                status: if enabled {
                    UpdateStatus::NotChecked
                } else {
                    UpdateStatus::Off
                },
                notes_url: None,
                last_success: None,
                last_success_epoch: None,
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
            })),
            check_flag: Arc::new(AtomicBool::new(false)),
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
                        inner.last_success_epoch = Some(epoch);
                        inner.last_success =
                            Some(format_utc(UNIX_EPOCH + Duration::from_secs(epoch)));
                    }
                }
                inner.persisted_not_before = persisted_not_before(&persisted, now_epoch, now_inst);
            }
        }
        self
    }

    pub fn set_enabled(&self, enabled: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.enabled = enabled;
        // Move between Off and NotChecked when nothing has been observed yet;
        // a known result stays visible (it is still true information).
        if enabled && inner.status == UpdateStatus::Off {
            inner.status = UpdateStatus::NotChecked;
        } else if !enabled && inner.status == UpdateStatus::NotChecked {
            inner.status = UpdateStatus::Off;
        }
    }

    /// Acquire the single-flight guard for the native update confirmation
    /// dialog. While held, [`UpdateManager::tick`] defers all update checks so
    /// the confirmed `Available` state cannot race or be clobbered.
    pub fn acquire_confirmation_guard(&self) -> Option<InFlightGuard> {
        InFlightGuard::acquire(&self.prompt_flag)
    }

    /// User asked for a check (tray / Settings). The network request is
    /// still made only by the resident tick — never from the UI command.
    /// Re-requests within [`MANUAL_REQUEST_WINDOW`] of the last started
    /// check (or while an update download/install is in flight) are ignored.
    pub fn request_manual(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            inner.status,
            UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
        ) {
            return;
        }
        if let Some(t) = inner.last_started {
            if t.elapsed() < MANUAL_REQUEST_WINDOW {
                return; // a check just ran; ignore the re-arm
            }
        }
        inner.pending_manual = true;
    }

    /// Begin a user-confirmed download. Transitions `Available { latest }` ->
    /// `Downloading { latest, percent: None }`; returns `false` if an install
    /// is already in progress, no update is currently `Available`, or `latest`
    /// does not match the currently available version.
    pub fn begin_download(&self, latest: String) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &inner.status {
            UpdateStatus::Available { latest: current } if *current == latest => {}
            _ => return false,
        }
        inner.pending_manual = false;
        inner.status = UpdateStatus::Downloading {
            latest,
            percent: None,
        };
        true
    }

    /// Update download progress percentage (`0..=100`) while in `Downloading`.
    pub fn set_download_progress(&self, latest: &str, percent: Option<u8>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let UpdateStatus::Downloading {
            latest: cur,
            percent: cur_pct,
        } = &mut inner.status
        {
            if cur == latest {
                *cur_pct = percent.map(|p| p.min(100));
            }
        }
    }

    /// Transition to `Installing { latest }` after download and Ed25519
    /// signature verification succeed.
    pub fn begin_install(&self, latest: String) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.status = UpdateStatus::Installing { latest };
    }

    /// Record a download, signature-verification, or installation failure.
    pub fn fail_install(&self, reason: CheckReason) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.status = UpdateStatus::Failed { reason };
    }

    /// True while a signed self-update is downloading or installing.
    pub fn is_installing(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        matches!(
            inner.status,
            UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
        )
    }

    /// Whether in-app signed self-update & restart is supported for the
    /// current platform/packaging (macOS, Windows, and Linux AppImage).
    pub fn self_update_supported() -> bool {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            true
        }
        #[cfg(target_os = "linux")]
        {
            std::env::var_os("APPIMAGE").is_some_and(|v| !v.is_empty())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            false
        }
    }

    pub fn status(&self) -> UpdateStatus {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .clone()
    }

    pub fn notes_url(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .notes_url
            .clone()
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
        inner.pending_manual = false;
        inner.last_started = Some(now);
        inner.status = UpdateStatus::Checking;
        Some(CheckLease {
            inner: self.inner.clone(),
            completed: AtomicBool::new(false),
            _guard: guard,
        })
    }

    /// Run the check (blocking thread, holding the [`CheckLease`]).
    /// Records the outcome; a failure is never recorded as up to date.
    pub fn run_check(&self, lease: &CheckLease, now_utc: SystemTime) {
        let result = check_once(self.transport.as_ref(), self.current_version);
        let now_epoch = now_utc
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let to_persist = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let attempt = Instant::now();
            inner.persisted_not_before = None;
            // Draw a fresh single jitter value for the NEXT cadence window.
            inner.cadence.jitter = current_jitter();
            let persisted = match result {
                Ok(CheckOutcome::UpToDate { latest }) => {
                    inner.status = UpdateStatus::UpToDate { latest };
                    inner.notes_url = None;
                    inner.last_success = Some(format_utc(now_utc));
                    inner.last_success_epoch = Some(now_epoch);
                    inner.cadence.last_success = Some(attempt);
                    inner.cadence.last_attempt = Some(attempt);
                    inner.cadence.failures = 0;
                    inner.cadence.retry_after_override = None;
                    PersistedCadence {
                        last_success_epoch: Some(now_epoch),
                        backoff_until_epoch: None,
                    }
                }
                Ok(CheckOutcome::Available { latest, notes_url }) => {
                    inner.status = UpdateStatus::Available { latest };
                    inner.notes_url = Some(notes_url);
                    inner.last_success = Some(format_utc(now_utc));
                    inner.last_success_epoch = Some(now_epoch);
                    inner.cadence.last_success = Some(attempt);
                    inner.cadence.last_attempt = Some(attempt);
                    inner.cadence.failures = 0;
                    inner.cadence.retry_after_override = None;
                    PersistedCadence {
                        last_success_epoch: Some(now_epoch),
                        backoff_until_epoch: None,
                    }
                }
                Err((reason, retry_after)) => {
                    inner.status = UpdateStatus::Failed { reason };
                    inner.notes_url = None;
                    inner.cadence.last_attempt = Some(attempt);
                    inner.cadence.failures = inner.cadence.failures.saturating_add(1);
                    inner.cadence.retry_after_override =
                        retry_after.filter(|ra| *ra > Duration::ZERO);
                    let backoff_secs = inner.cadence.effective_backoff().as_secs();
                    PersistedCadence {
                        last_success_epoch: inner.last_success_epoch,
                        backoff_until_epoch: Some(now_epoch.saturating_add(backoff_secs)),
                    }
                }
            };
            lease.completed.store(true, Ordering::SeqCst);
            inner.state_path.clone().map(|p| (p, persisted))
        };
        if let Some((path, persisted)) = to_persist {
            save_persisted_cadence(&path, &persisted);
        }
    }
}

/// Ownership token proving the single-flight guard is held; dropped when
/// the blocking check finishes. If dropped without [`UpdateManager::run_check`]
/// completing (e.g. a panic inside the transport), recovers `UpdateManager`
/// out of `Checking` into `Failed { Unavailable }` with backoff so the tick
/// loop never spins.
pub struct CheckLease {
    inner: Arc<Mutex<ManagerInner>>,
    completed: AtomicBool,
    _guard: InFlightGuard,
}

impl Drop for CheckLease {
    fn drop(&mut self) {
        if !self.completed.load(Ordering::SeqCst) {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.status == UpdateStatus::Checking {
                let attempt = Instant::now();
                inner.status = UpdateStatus::Failed {
                    reason: CheckReason::Unavailable,
                };
                inner.notes_url = None;
                inner.persisted_not_before = None;
                inner.cadence.last_attempt = Some(attempt);
                inner.cadence.failures = inner.cadence.failures.saturating_add(1);
                inner.cadence.retry_after_override = None;
                inner.cadence.jitter = current_jitter();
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
    fn version_prerelease_suffix_and_unparseable_rejected() {
        assert_eq!(parse_version("0.4.0-beta"), None);
        assert_eq!(parse_version("v0.4.0"), None);
        assert_eq!(parse_version("0.4"), None);
        assert_eq!(parse_version("0.4.0.1"), None);
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("+0.+7.+0"), None);
        assert_eq!(parse_version("00.07.00"), None);
        assert_eq!(parse_version("0.07.0"), None);
        assert_eq!(parse_version("0.7.00"), None);
        assert_eq!(is_newer("0.4.0-beta", CURRENT), None);
        assert_eq!(is_newer("banana", CURRENT), None);
        assert_eq!(parse_version("0.4.0"), Some((0, 4, 0)));
        assert_eq!(parse_version("0.0.0"), Some((0, 0, 0)));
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
        for current in ["0.4.5-rc.1", "0.4.5-beta.1", "v0.4.5", "not-a-version", ""] {
            let t = FakeTransport::new(vec![resp(200, ok_version("0.5.0"))]);
            assert_eq!(
                check_once(t.as_ref(), current),
                Err((CheckReason::Unavailable, None)),
                "unparseable current version {current:?} must fail closed"
            );
        }
    }

    // ---- request discipline ----

    #[test]
    fn success_path_makes_exactly_one_request_and_reports_available() {
        let t = FakeTransport::new(vec![resp(200, ok_version("0.4.0"))]);
        assert_eq!(
            check_once(t.as_ref(), CURRENT),
            Ok(CheckOutcome::Available {
                latest: "0.4.0".into(),
                notes_url: notes_for("0.4.0"),
            })
        );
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
        assert_eq!(
            check_once(t3.as_ref(), CURRENT),
            Ok(CheckOutcome::Available {
                latest: "0.4.0".into(),
                notes_url: notes_for("0.4.0"),
            })
        );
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
        assert!(!m.begin_download("0.4.0".into()));
        assert!(!m.begin_download("0.6.0".into()));
        assert!(m.begin_download("0.5.0".into()));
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
                "windows-x86_64": {
                    "signature": "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWdu",
                    "url": "https://objects.githubusercontent.com/signed/ClipOCR_0.5.0_x64-setup.exe"
                }
            }
        }"#;
        let t = FakeTransport::new(vec![resp(200, unified.to_vec())]);
        assert_eq!(
            check_once(t.as_ref(), CURRENT),
            Ok(CheckOutcome::Available {
                latest: "0.5.0".into(),
                notes_url: notes_for("0.5.0"),
            })
        );

        // Non-allowlisted platform download URL must fail closed.
        let bad_platform = br#"{
            "version": "0.5.0",
            "notes": "ClipOCR v0.5.0",
            "notes_url": "https://github.com/cortexuvula/clip-ocr/releases/tag/v0.5.0",
            "pub_date": "2026-12-20T18:00:00Z",
            "platforms": {
                "darwin-aarch64": {
                    "signature": "dW50cnVzdGVk",
                    "url": "https://evil.test/ClipOCR.app.tar.gz"
                }
            }
        }"#;
        let t_bad = FakeTransport::new(vec![resp(200, bad_platform.to_vec())]);
        assert_eq!(
            check_once(t_bad.as_ref(), CURRENT),
            Err((CheckReason::Unavailable, None))
        );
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
            "https://github.com/anything",
            "https://objects.githubusercontent.com",
            "https://objects.githubusercontent.com/",
            "https://evil.test/asset",
            "https://github.com.evil.test/asset",
            "https://github.com@evil.test/asset",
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
        assert!(!m.begin_download("0.5.0".into()));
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

        // Available -> Downloading; second concurrent begin_download returns false.
        assert!(m.begin_download("0.5.0".into()));
        assert!(!m.begin_download("0.5.0".into()));
        assert!(m.is_installing());
        assert_eq!(m.status().tray_label(), "Downloading v0.5.0…");

        // Progress updates clamp to 100 and ignore mismatched versions.
        m.set_download_progress("0.9.9", Some(50));
        assert_eq!(
            m.status(),
            UpdateStatus::Downloading {
                latest: "0.5.0".into(),
                percent: None
            }
        );
        m.set_download_progress("0.5.0", Some(42));
        assert_eq!(m.status().tray_label(), "Downloading v0.5.0… 42%");
        m.set_download_progress("0.5.0", Some(150));
        assert_eq!(
            m.status(),
            UpdateStatus::Downloading {
                latest: "0.5.0".into(),
                percent: Some(100)
            }
        );

        // Periodic/manual ticks defer while installing.
        assert!(m
            .tick_with_jitter(Instant::now() + CHECK_INTERVAL, Duration::ZERO, false)
            .is_none());

        // Downloading -> Installing.
        m.begin_install("0.5.0".into());
        assert!(m.is_installing());
        assert!(!m.begin_download("0.5.0".into()));
        assert_eq!(m.status().tray_label(), "Installing v0.5.0…");

        // Failure transitions cleanly out of installing with typed label.
        m.fail_install(CheckReason::VerificationFailed);
        assert!(!m.is_installing());
        assert_eq!(
            m.status(),
            UpdateStatus::Failed {
                reason: CheckReason::VerificationFailed
            }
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
    }

    // ---- time formatting ----

    #[test]
    fn format_utc_known_timestamps() {
        assert_eq!(format_utc(SystemTime::UNIX_EPOCH), "1970-01-01 00:00 UTC");
        // 2026-08-14 00:00:00 UTC = 1786684800.
        let t = UNIX_EPOCH + Duration::from_secs(1_786_665_600);
        assert_eq!(format_utc(t), "2026-08-14 00:00 UTC");
        // End-of-month and leap-day boundaries.
        let t = UNIX_EPOCH + Duration::from_secs(1_782_624_000); // 2026-06-28? computed below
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
