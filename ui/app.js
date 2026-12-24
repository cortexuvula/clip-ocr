'use strict';

const invoke = (cmd, args) => window.__TAURI__.core.invoke(cmd, args);
const listenEvent = (name, handler) => {
  if (window.__TAURI__ && window.__TAURI__.event && typeof window.__TAURI__.event.listen === 'function') {
    return window.__TAURI__.event.listen(name, handler);
  }
  return null;
};

function getCurrentTauriWindow() {
  const tauriWin = window.__TAURI__ && window.__TAURI__.window;
  if (tauriWin && typeof tauriWin.getCurrentWindow === 'function') {
    try {
      return tauriWin.getCurrentWindow();
    } catch (_) {
      return null;
    }
  }
  return null;
}

function extractErrorMessage(error) {
  const raw = typeof error === 'string'
    ? error
    : (error && (error.message || error.error)) || '';
  return typeof raw === 'string' ? raw.trim() : '';
}

const modeParam = new URLSearchParams(location.search).get('mode');
const section = (modeParam || location.hash.slice(1) || '').trim();
const allowed = ['settings', 'progress', 'review', 'selftest'];
if (allowed.includes(section)) document.getElementById(section).hidden = false;

function reportGlobalError(prefix, errorOrMsg) {
  const detail = extractErrorMessage(errorOrMsg) || 'Unexpected error';
  const text = `${prefix}: ${detail}`;
  if (section === 'settings') {
    const s = document.getElementById('status');
    if (s) {
      s.className = 'err';
      s.textContent = text;
    }
  } else if (section === 'review') {
    const s = document.getElementById('review-status');
    if (s) {
      s.className = 'review-status err';
      s.textContent = text;
    }
  } else if (section === 'selftest') {
    const s = document.getElementById('test-status');
    if (s) {
      s.className = 'err';
      s.textContent = text;
    }
  } else if (section === 'progress') {
    const label = document.getElementById('progress-label') || document.getElementById('progress');
    if (label) label.textContent = text;
  }
}

window.addEventListener('error', event => {
  reportGlobalError('JS error', event && (event.message || event.error));
});

window.addEventListener('unhandledrejection', event => {
  reportGlobalError('Unhandled error', event && event.reason);
});

async function copyPlainText(text) {
  if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch (_) {}
  }
  try {
    const area = document.createElement('textarea');
    area.value = text;
    area.setAttribute('readonly', '');
    area.style.position = 'fixed';
    area.style.opacity = '0';
    document.body.appendChild(area);
    area.select();
    const ok = document.execCommand('copy');
    document.body.removeChild(area);
    return Boolean(ok);
  } catch (_) {
    return false;
  }
}

if (section === 'progress') {
  document.body.classList.add('pill');
  const pillLabel = document.getElementById('progress-label') || document.getElementById('progress');
  let receivedProgressEvent = false;
  let disposed = false;
  let unlistenProgress = null;

  const setPillText = text => {
    if (typeof text === 'string' && text.trim()) {
      pillLabel.textContent = text;
    }
  };

  async function initProgress() {
    const sub = listenEvent('progress-text', event => {
      if (disposed || !event) return;
      if (typeof event.payload === 'string' && event.payload.trim()) {
        receivedProgressEvent = true;
        setPillText(event.payload);
      }
    });
    if (sub) {
      try {
        const fn = await sub;
        if (disposed) {
          if (typeof fn === 'function') fn();
          return;
        }
        unlistenProgress = fn;
      } catch (_) {}
    }
    if (disposed) return;
    try {
      const text = await invoke('progress_message');
      if (!disposed && !receivedProgressEvent) {
        setPillText(text);
      }
    } catch (_) {}
  }

  initProgress();

  const cleanupProgress = () => {
    disposed = true;
    if (typeof unlistenProgress === 'function') {
      unlistenProgress();
      unlistenProgress = null;
    }
  };
  window.addEventListener('beforeunload', cleanupProgress);
  window.addEventListener('pagehide', cleanupProgress);
}

if (section === 'review') {
  const reviewHeading = document.getElementById('review-heading');
  const reviewMeta = document.getElementById('review-meta');
  const reviewText = document.getElementById('review-text');
  const reviewStatus = document.getElementById('review-status');
  const copyBtn = document.getElementById('review-copy');
  const copyUnwrappedBtn = document.getElementById('review-copy-unwrapped');
  const appendBtn = document.getElementById('review-append');
  const cancelBtn = document.getElementById('review-cancel');

  let disposed = false;
  let submitting = false;
  let finished = false;
  let allowClose = false;
  let unlistenReview = null;
  let unlistenClose = null;

  function setReviewButtonsDisabled(disabled) {
    copyBtn.disabled = disabled;
    copyUnwrappedBtn.disabled = disabled;
    appendBtn.disabled = disabled;
    cancelBtn.disabled = disabled;
    reviewText.disabled = disabled;
  }

  function updateReviewMeta() {
    const value = reviewText.value || '';
    const chars = Array.from(value).length;
    const lines = value.length === 0 ? 0 : value.split(/\r\n|\r|\n/).length;
    reviewMeta.textContent = `${chars} ${chars === 1 ? 'char' : 'chars'} · ${lines} ${lines === 1 ? 'line' : 'lines'}`;
  }

  function applyReviewPayload(payload) {
    if (payload == null) return;
    const text = typeof payload === 'string'
      ? payload
      : (typeof payload.text === 'string' ? payload.text : '');
    reviewText.value = text;
    updateReviewMeta();
    reviewStatus.className = 'review-status';
    reviewStatus.textContent = '';
    reviewText.focus();
    reviewText.setSelectionRange(0, reviewText.value.length);
  }

  function closeReviewWindow() {
    allowClose = true;
    const current = getCurrentTauriWindow();
    if (current) {
      if (typeof current.destroy === 'function') {
        current.destroy().catch(() => {
          if (typeof current.close === 'function') {
            current.close().catch(() => window.close());
          } else {
            window.close();
          }
        });
        return;
      }
      if (typeof current.close === 'function') {
        current.close().catch(() => window.close());
        return;
      }
    }
    window.close();
  }

  async function submitReview(action) {
    if (submitting || finished) return;
    submitting = true;
    setReviewButtonsDisabled(true);
    reviewStatus.className = 'review-status';
    reviewStatus.textContent = action === 'cancel' ? 'Cancelling…' : 'Copying…';
    try {
      const out = await invoke('finish_review', {
        action,
        text: action === 'cancel' ? '' : reviewText.value,
      });
      if (action !== 'cancel' && out && out.status === 'failed') {
        submitting = false;
        if (!disposed) {
          setReviewButtonsDisabled(false);
          const reasonPart = out.reason ? ` (${out.reason})` : '';
          reviewStatus.className = 'review-status err';
          reviewStatus.textContent = `Could not write to clipboard${reasonPart}. Your text is preserved above.`;
        }
        return;
      }
      finished = true;
      closeReviewWindow();
    } catch (error) {
      submitting = false;
      if (!disposed) {
        setReviewButtonsDisabled(false);
        reviewStatus.className = 'review-status err';
        reviewStatus.textContent = extractErrorMessage(error) || 'Could not complete review action.';
      }
    }
  }

  reviewText.addEventListener('input', updateReviewMeta);
  copyBtn.addEventListener('click', () => submitReview('copy'));
  copyUnwrappedBtn.addEventListener('click', () => submitReview('copy_unwrapped'));
  appendBtn.addEventListener('click', () => submitReview('append'));
  cancelBtn.addEventListener('click', () => submitReview('cancel'));

  window.addEventListener('keydown', event => {
    if (submitting || finished) return;
    if ((event.metaKey || event.ctrlKey) && event.key === 'Enter') {
      event.preventDefault();
      submitReview('copy');
      return;
    }
    if (
      event.key === 'Escape' &&
      !event.metaKey &&
      !event.ctrlKey &&
      !event.altKey &&
      !event.shiftKey
    ) {
      event.preventDefault();
      submitReview('cancel');
    }
  });

  async function initReview() {
    updateReviewMeta();
    const sub = listenEvent('review-text', event => {
      if (disposed || !event) return;
      applyReviewPayload(event.payload);
    });
    const current = getCurrentTauriWindow();
    const closeSub =
      current && typeof current.onCloseRequested === 'function'
        ? current.onCloseRequested(async event => {
            if (allowClose || finished) return;
            event.preventDefault();
            await submitReview('cancel');
          })
        : null;

    await Promise.all([
      sub
        ? sub
            .then(fn => {
              if (disposed) {
                if (typeof fn === 'function') fn();
              } else {
                unlistenReview = fn;
              }
            })
            .catch(() => {})
        : Promise.resolve(),
      closeSub
        ? closeSub
            .then(fn => {
              if (disposed) {
                if (typeof fn === 'function') fn();
              } else {
                unlistenClose = fn;
              }
            })
            .catch(() => {})
        : Promise.resolve(),
    ]);

    if (disposed) return;
    try {
      const payload = await invoke('get_review_payload');
      if (!disposed && payload != null) {
        applyReviewPayload(payload);
      } else if (!disposed && reviewHeading) {
        reviewHeading.focus();
      }
    } catch (error) {
      if (!disposed) {
        reviewStatus.className = 'review-status err';
        reviewStatus.textContent = extractErrorMessage(error) || 'Could not load captured text.';
      }
    }
  }

  initReview();

  const cleanupReview = () => {
    disposed = true;
    if (typeof unlistenReview === 'function') {
      unlistenReview();
      unlistenReview = null;
    }
    if (typeof unlistenClose === 'function') {
      unlistenClose();
      unlistenClose = null;
    }
  };
  window.addEventListener('beforeunload', cleanupReview);
  window.addEventListener('pagehide', cleanupReview);
}

if (section === 'settings') {
  const DEFAULT_HOTKEY = 'CmdOrCtrl+Alt+X';
  const DEFAULT_PILL_DURATION_MS = 1800;
  const MIN_PILL_DURATION_MS = 500;
  const MAX_PILL_DURATION_MS = 10000;
  const ENGINE_LABELS = {
    macVision: 'Apple Vision (on-device)',
    Tesseract: 'Tesseract (on-device)',
    WinRT: 'Windows OCR (on-device)',
  };

  // Offline language display name helper with safe fallback to raw code.
  let languageDisplayNames = null;
  if (typeof Intl !== 'undefined' && typeof Intl.DisplayNames === 'function') {
    try {
      languageDisplayNames = new Intl.DisplayNames(undefined, { type: 'language' });
    } catch (_) {
      try {
        languageDisplayNames = new Intl.DisplayNames(['en'], { type: 'language' });
      } catch (_) {
        languageDisplayNames = null;
      }
    }
  }

  const TESSERACT_SPECIAL_TAGS = {
    chi_sim: { tag: 'zh-Hans', suffix: '' },
    chi_tra: { tag: 'zh-Hant', suffix: '' },
    chi_sim_vert: { tag: 'zh-Hans', suffix: 'Vertical' },
    chi_tra_vert: { tag: 'zh-Hant', suffix: 'Vertical' },
    jpn_vert: { tag: 'ja', suffix: 'Vertical' },
    kor_vert: { tag: 'ko', suffix: 'Vertical' },
    srp_latn: { tag: 'sr-Latn', suffix: '' },
    uzb_cyrl: { tag: 'uz-Cyrl', suffix: '' },
    aze_cyrl: { tag: 'az-Cyrl', suffix: '' },
    deu_frak: { tag: 'de', suffix: 'Fraktur' },
    frk: { tag: 'de', suffix: 'Fraktur' },
  };

  function formatLanguageLabel(code) {
    if (typeof code !== 'string') return '';
    const trimmed = code.trim();
    if (!trimmed) return '';
    if (!languageDisplayNames) return trimmed;

    const lower = trimmed.toLowerCase();
    const special = Object.prototype.hasOwnProperty.call(TESSERACT_SPECIAL_TAGS, lower)
      ? TESSERACT_SPECIAL_TAGS[lower]
      : null;
    const lookupTag = special ? special.tag : trimmed.replace(/_/g, '-');

    try {
      const resolved = languageDisplayNames.of(lookupTag);
      if (
        typeof resolved === 'string' &&
        resolved.trim() &&
        resolved.toLowerCase() !== lookupTag.toLowerCase() &&
        resolved.toLowerCase() !== trimmed.toLowerCase()
      ) {
        const display = special && special.suffix
          ? `${resolved} (${special.suffix})`
          : resolved;
        return `${display} — ${trimmed}`;
      }
    } catch (_) {}
    return trimmed;
  }

  const status = document.getElementById('status');
  const form = document.getElementById('form');
  const settingsHeading = document.getElementById('settings-heading');
  const fieldsEl = document.getElementById('settings-fields');

  // Onboarding banner elements
  const onboardingBanner = document.getElementById('onboarding-banner');
  const onboardingTitle = document.getElementById('onboarding-title');
  const onboardingSummary = document.getElementById('onboarding-summary');
  const onboardingHotkeyNote = document.getElementById('onboarding-hotkey-note');
  const onboardingWaylandWrap = document.getElementById('onboarding-wayland-wrap');
  const onboardingWaylandCmd = document.getElementById('onboarding-wayland-cmd');
  const onboardingWaylandCopy = document.getElementById('onboarding-wayland-copy');
  const onboardingPrereqs = document.getElementById('onboarding-prereqs');
  const onboardingScreenRecordingBtn = document.getElementById('onboarding-screen-recording');
  const onboardingWinLangBtn = document.getElementById('onboarding-win-lang');
  const onboardingDismissBtn = document.getElementById('onboarding-dismiss');

  // Shortcut elements
  const hotkeyInput = document.getElementById('hotkey');
  const hotkeyPreview = document.getElementById('hotkey-preview');
  const recordButton = document.getElementById('hotkey-record');
  const waylandHotkeyGuide = document.getElementById('wayland-hotkey-guide');
  const waylandBindCmd = document.getElementById('wayland-bind-cmd');
  const waylandCopyCmdBtn = document.getElementById('wayland-copy-cmd');
  const waylandCopyStatus = document.getElementById('wayland-copy-status');

  const hotkeyAltLinesInput = document.getElementById('hotkey-alt-lines');
  const hotkeyAltLinesRecord = document.getElementById('hotkey-alt-lines-record');
  const hotkeyAltLinesClear = document.getElementById('hotkey-alt-lines-clear');
  const hotkeyAltLinesPreview = document.getElementById('hotkey-alt-lines-preview');

  const hotkeyAppendInput = document.getElementById('hotkey-append');
  const hotkeyAppendRecord = document.getElementById('hotkey-append-record');
  const hotkeyAppendClear = document.getElementById('hotkey-append-clear');
  const hotkeyAppendPreview = document.getElementById('hotkey-append-preview');

  const hotkeyClipImageInput = document.getElementById('hotkey-clipboard-image');
  const hotkeyClipImageRecord = document.getElementById('hotkey-clipboard-image-record');
  const hotkeyClipImageClear = document.getElementById('hotkey-clipboard-image-clear');
  const hotkeyClipImagePreview = document.getElementById('hotkey-clipboard-image-preview');

  const hotkeyRepeatRegionRow = document.getElementById('hotkey-repeat-region-row');
  const hotkeyRepeatRegionInput = document.getElementById('hotkey-repeat-region');
  const hotkeyRepeatRegionRecord = document.getElementById('hotkey-repeat-region-record');
  const hotkeyRepeatRegionClear = document.getElementById('hotkey-repeat-region-clear');
  const hotkeyRepeatRegionPreview = document.getElementById('hotkey-repeat-region-preview');
  const repeatRegionUnsupportedNote = document.getElementById('repeat-region-unsupported-note');

  // Engine / language elements
  const engineLabel = document.getElementById('engine-label');
  const engineSelect = document.getElementById('engine');
  const engineReadonly = document.getElementById('engine-readonly');
  const languageSelect = document.getElementById('language');
  const refreshLanguagesBtn = document.getElementById('refresh-languages');
  const secondaryRow = document.getElementById('secondary-languages-row');
  const secondaryList = document.getElementById('secondary-languages');
  const secondaryChips = document.getElementById('secondary-languages-chips');
  const secondarySummary = document.getElementById('secondary-languages-summary');
  const secondaryFilterInput = document.getElementById('secondary-languages-filter');
  const secondaryHint = document.getElementById('secondary-languages-hint');
  const autoDetectRow = document.getElementById('auto-detect-language-row');
  const autoDetectCheckbox = document.getElementById('auto-detect-language');
  const minConfidenceRow = document.getElementById('min-confidence-row');
  const minConfidenceInput = document.getElementById('min-confidence');
  const minConfidenceOutput = document.getElementById('min-confidence-value');

  // Modes & behavior elements
  const collapseCheckbox = document.getElementById('collapse');
  const smartReflowCheckbox = document.getElementById('smart-reflow');
  const codeModeCheckbox = document.getElementById('code-mode');
  const tableModeCheckbox = document.getElementById('table-mode');
  const appendModeCheckbox = document.getElementById('append-mode');
  const loginCheckbox = document.getElementById('login');

  // Feedback, privacy & tray elements
  const reviewBeforeCopyCheckbox = document.getElementById('review-before-copy');
  const pillPreviewCheckbox = document.getElementById('pill-preview');
  const sessionHistoryCheckbox = document.getElementById('session-history');
  const soundFeedbackCheckbox = document.getElementById('sound-feedback');
  const pillEnabledCheckbox = document.getElementById('pill-enabled');
  const pillDurationRow = document.getElementById('pill-duration-row');
  const pillDurationInput = document.getElementById('pill-duration');
  const pillDurationOutput = document.getElementById('pill-duration-value');
  const monochromeTrayCheckbox = document.getElementById('monochrome-tray-icon');

  // Updates elements
  const updatesAutoCheckbox = document.getElementById('updates-auto');
  const updateChannelSelect = document.getElementById('update-channel');
  const updatesDisclosure = document.getElementById('updates-disclosure');
  const updateBanner = document.getElementById('update-banner');
  const updateBannerTitle = document.getElementById('update-banner-title');
  const updateBannerDate = document.getElementById('update-banner-date');
  const updateBannerNotes = document.getElementById('update-banner-notes');
  const updateBannerFallback = document.getElementById('update-banner-fallback');
  const updateBannerDismiss = document.getElementById('update-banner-dismiss');
  const updateBannerInstallBtn = document.getElementById('update-banner-install');
  const updateBannerSkipBtn = document.getElementById('update-banner-skip');
  const updateBannerReviewBtn = document.getElementById('update-banner-review');
  const updateLiveEl = document.getElementById('update-live');
  const updateStatusLine = document.getElementById('update-status');
  const updateProgressWrap = document.getElementById('update-progress-wrap');
  const updateProgressBar = document.getElementById('update-progress');
  const updateProgressText = document.getElementById('update-progress-text');
  const updateDetailsEl = document.getElementById('update-details');
  const updateReleaseMeta = document.getElementById('update-release-meta');
  const updateNotesEl = document.getElementById('update-notes');
  const updateFallbackNote = document.getElementById('update-fallback-note');
  const updateCheckBtn = document.getElementById('update-check');
  const updateInstallBtn = document.getElementById('update-install');
  const updateCancelBtn = document.getElementById('update-cancel');
  const updateSkipBtn = document.getElementById('update-skip');
  const updateClearSkipBtn = document.getElementById('update-clear-skip');
  const updateReviewBtn = document.getElementById('update-review');

  // Diagnostics & tools elements
  const diagPermissionAction = document.getElementById('diag-permission-action');
  const openScreenRecordingBtn = document.getElementById('open-screen-recording');
  const diagWinLangAction = document.getElementById('diag-win-lang-action');
  const openWinLangBtn = document.getElementById('open-windows-language-settings');
  const diagShortcutsPausedLabel = document.getElementById('diag-shortcuts-paused-label');
  const diagShortcutsPausedValue = document.getElementById('diag-shortcuts-paused');
  const diagLinuxBackendLabel = document.getElementById('diag-linux-backend-label');
  const diagLinuxBackendValue = document.getElementById('diag-linux-backend');
  const diagTessdataLabel = document.getElementById('diag-tessdata-label');
  const diagTessdataValue = document.getElementById('diag-tessdata');
  const testCaptureBtn = document.getElementById('test-capture-btn');
  const copyDiagnosticsBtn = document.getElementById('copy-diagnostics-btn');
  const revealConfigDirBtn = document.getElementById('reveal-config-dir-btn');
  const exportConfigBtn = document.getElementById('export-config-btn');
  const importConfigBtn = document.getElementById('import-config-btn');
  const resetSettingsBtn = document.getElementById('reset-settings-btn');
  const resetConfirmEl = document.getElementById('reset-confirm');
  const resetConfirmApplyBtn = document.getElementById('reset-confirm-apply');
  const resetConfirmCancelBtn = document.getElementById('reset-confirm-cancel');
  const toolsStatus = document.getElementById('tools-status');

  // Save bar elements
  const saveButton = document.getElementById('save-button');
  const dirtyIndicator = document.getElementById('dirty-indicator');
  const unsavedConfirmEl = document.getElementById('unsaved-confirm');
  const unsavedConfirmText = document.getElementById('unsaved-confirm-text');
  const unsavedConfirmSaveBtn = document.getElementById('unsaved-confirm-save');
  const unsavedConfirmDiscardBtn = document.getElementById('unsaved-confirm-discard');
  const unsavedConfirmCancelBtn = document.getElementById('unsaved-confirm-cancel');

  const SELF_UPDATE_DISCLOSURE =
    'When automatic checks are on, ClipOCR contacts github.com once a day to look for a new version. ' +
    'GitHub can see your IP address. The check does not send your app version, platform, an installation ' +
    'identifier, screenshots, recognized text or clipboard contents. Turning this off stops automatic checks. ' +
    '\u201cCheck for updates now\u201d makes one request even when automatic checks are off. Updates are only ' +
    'downloaded and installed after you confirm, and every package is verified with ClipOCR\u2019s embedded ' +
    'Ed25519 signing key before install.';
  const MANUAL_UPDATE_DISCLOSURE =
    'When automatic checks are on, ClipOCR contacts github.com once a day to look for a new version. ' +
    'GitHub can see your IP address. The check does not send your app version, platform, an installation ' +
    'identifier, screenshots, recognized text or clipboard contents. Turning this off stops automatic checks. ' +
    '\u201cCheck for updates now\u201d makes one request even when automatic checks are off. In-app installation ' +
    'is not available for this package format; when an update is found, you can review it on GitHub or update ' +
    'through your package manager.';
  const NON_SELF_UPDATE_NOTE =
    'In-app installation is not available for this package format. Open the release page or update via your package manager.';

  let currentVersion = '';
  let shippedEngine = '';
  let platformOs = '';
  let isWaylandSession = false;
  let supportsRepeatRegion = true;
  let linuxCaptureDiag = null;
  let tessdataDirs = [];
  let lastDiagnostics = null;
  let onboardingCompleted = false;
  let installedLanguages = [];
  let selectedSecondary = new Set();
  let formLoaded = false;
  let saveInFlight = false;
  let savedSnapshot = null;
  let allowProgrammaticClose = false;

  let disposed = false;
  let loadRequestId = 0;
  let lastAppliedUpdateSeq = -1;
  let bufferedUpdateEvent = null;
  let bufferedDiagnosticsEvent = null;
  let updateListenerReady = false;
  let diagEventSeq = 0;
  let lastUpdateState = null;
  let transientUpdateNotice = null;
  let dismissedBannerVersion = null;
  let manualCheckInFlight = false;
  let installPending = false;
  let cancelInFlight = false;
  let skipInFlight = false;
  let pendingUnsavedAction = null;
  let unlistenUpdate = null;
  let unlistenDiagnostics = null;
  let unlistenCloseRequested = null;
  let fallbackTimer = null;
  let fallbackPollCount = 0;

  function isMacPlatform() {
    return platformOs === 'macos' || shippedEngine === 'macVision';
  }

  function isWindowsPlatform() {
    return platformOs === 'windows' || shippedEngine === 'WinRT';
  }

  function isLinuxPlatform() {
    return platformOs === 'linux' || shippedEngine === 'Tesseract';
  }

  function getActiveEngine() {
    return engineSelect.value || shippedEngine || '';
  }

  function setFormInteractive(enabled) {
    fieldsEl.disabled = !enabled;
    saveButton.disabled = !enabled || saveInFlight;
  }

  function setToolsStatus(text, tone) {
    toolsStatus.className = tone ? `tools-status ${tone}` : 'tools-status';
    toolsStatus.textContent = text || '';
  }

  function formatConfidenceNumber(value) {
    const n = Number(value);
    const clamped = Number.isFinite(n) ? Math.min(1, Math.max(0, n)) : 0.5;
    return clamped.toFixed(2);
  }

  function formatConfidenceDisplay(value) {
    const fixed = formatConfidenceNumber(value);
    return fixed === '0.00' ? '0.00 (off)' : fixed;
  }

  function clampPillDuration(value) {
    const n = Math.round(Number(value));
    if (!Number.isFinite(n)) return DEFAULT_PILL_DURATION_MS;
    return Math.min(MAX_PILL_DURATION_MS, Math.max(MIN_PILL_DURATION_MS, n));
  }

  function formatPillDurationDisplay(ms) {
    return `${(clampPillDuration(ms) / 1000).toFixed(1)} s`;
  }

  function syncPillDurationRow() {
    const enabled = Boolean(pillEnabledCheckbox.checked);
    pillDurationInput.disabled = !enabled;
    pillDurationRow.classList.toggle('is-dimmed', !enabled);
    pillDurationOutput.textContent = formatPillDurationDisplay(pillDurationInput.value);
  }

  function formatHotkeyForPlatform(raw) {
    const mac = isMacPlatform();
    return raw
      .split('+')
      .map(part => {
        const trimmed = part.trim();
        if (!trimmed) return '';
        const upper = trimmed.toUpperCase();
        if (
          upper === 'CMDORCTRL' ||
          upper === 'COMMANDORCONTROL' ||
          upper === 'COMMANDORCTRL' ||
          upper === 'CMDORCONTROL'
        ) {
          return mac ? 'Cmd' : 'Ctrl';
        }
        if (upper === 'SUPER' || upper === 'CMD' || upper === 'COMMAND') {
          return mac ? 'Cmd' : (isWindowsPlatform() ? 'Win' : 'Super');
        }
        if (upper === 'CONTROL' || upper === 'CTRL') {
          return 'Ctrl';
        }
        if (upper === 'ALT' || upper === 'OPTION') {
          return 'Alt';
        }
        if (upper === 'SHIFT') {
          return 'Shift';
        }
        return trimmed;
      })
      .filter(Boolean)
      .join('+');
  }

  const HOTKEY_FIELDS = [
    {
      input: hotkeyInput,
      recordBtn: recordButton,
      clearBtn: null,
      previewEl: hotkeyPreview,
      isPrimary: true,
      idleLabel: 'Record shortcut',
    },
    {
      input: hotkeyAltLinesInput,
      recordBtn: hotkeyAltLinesRecord,
      clearBtn: hotkeyAltLinesClear,
      previewEl: hotkeyAltLinesPreview,
      isPrimary: false,
      idleLabel: 'Record',
    },
    {
      input: hotkeyAppendInput,
      recordBtn: hotkeyAppendRecord,
      clearBtn: hotkeyAppendClear,
      previewEl: hotkeyAppendPreview,
      isPrimary: false,
      idleLabel: 'Record',
    },
    {
      input: hotkeyClipImageInput,
      recordBtn: hotkeyClipImageRecord,
      clearBtn: hotkeyClipImageClear,
      previewEl: hotkeyClipImagePreview,
      isPrimary: false,
      idleLabel: 'Record',
    },
    {
      input: hotkeyRepeatRegionInput,
      recordBtn: hotkeyRepeatRegionRecord,
      clearBtn: hotkeyRepeatRegionClear,
      previewEl: hotkeyRepeatRegionPreview,
      isPrimary: false,
      idleLabel: 'Record',
    },
  ];

  function updateSingleHotkeyPreview(field) {
    const raw = field.input.value.trim();
    if (field.isPrimary) {
      if (!raw) {
        field.previewEl.textContent = `Default on this device: ${formatHotkeyForPlatform(DEFAULT_HOTKEY)}`;
      } else {
        field.previewEl.textContent = `On this device: ${formatHotkeyForPlatform(raw)}`;
      }
    } else {
      field.previewEl.textContent = raw
        ? `On this device: ${formatHotkeyForPlatform(raw)}`
        : 'Not set';
      if (field.clearBtn) {
        field.clearBtn.disabled = !raw;
      }
    }
  }

  function updateAllHotkeyPreviews() {
    for (const field of HOTKEY_FIELDS) {
      updateSingleHotkeyPreview(field);
    }
  }

  function getSelectedSecondaryList() {
    const primary = languageSelect.value;
    const ordered = [];
    for (const lang of installedLanguages) {
      if (lang && lang !== primary && selectedSecondary.has(lang)) {
        ordered.push(lang);
      }
    }
    for (const lang of selectedSecondary) {
      if (lang && lang !== primary && !ordered.includes(lang)) {
        ordered.push(lang);
      }
    }
    return ordered;
  }

  function buildConfigPayload() {
    return {
      hotkey: hotkeyInput.value.trim(),
      engine: getActiveEngine(),
      language: languageSelect.value,
      secondary_languages: getSelectedSecondaryList(),
      min_confidence: Number(formatConfidenceNumber(minConfidenceInput.value)),
      collapse_line_breaks: Boolean(collapseCheckbox.checked),
      code_mode: Boolean(codeModeCheckbox.checked),
      smart_reflow: Boolean(smartReflowCheckbox.checked),
      table_mode: Boolean(tableModeCheckbox.checked),
      append_mode: Boolean(appendModeCheckbox.checked),
      auto_detect_language: Boolean(autoDetectCheckbox.checked),
      hotkey_alt_lines: hotkeyAltLinesInput.value.trim(),
      hotkey_append: hotkeyAppendInput.value.trim(),
      hotkey_clipboard_image: hotkeyClipImageInput.value.trim(),
      hotkey_repeat_region: hotkeyRepeatRegionInput.value.trim(),
      review_before_copy: Boolean(reviewBeforeCopyCheckbox.checked),
      pill_preview: Boolean(pillPreviewCheckbox.checked),
      session_history: Boolean(sessionHistoryCheckbox.checked),
      sound_feedback: Boolean(soundFeedbackCheckbox.checked),
      pill_enabled: Boolean(pillEnabledCheckbox.checked),
      pill_duration_ms: clampPillDuration(pillDurationInput.value),
      monochrome_tray_icon: Boolean(monochromeTrayCheckbox.checked),
      launch_at_login: Boolean(loginCheckbox.checked),
      update_checks: Boolean(updatesAutoCheckbox.checked),
      update_channel: updateChannelSelect.value === 'beta' ? 'beta' : 'stable',
      onboarding_completed: Boolean(onboardingCompleted),
    };
  }

  function captureFormSnapshot() {
    const payload = buildConfigPayload();
    // onboarding_completed is mutated directly by "Got it" without marking form dirty.
    delete payload.onboarding_completed;
    return JSON.stringify(payload);
  }

  function isFormDirty() {
    return formLoaded && savedSnapshot !== null && captureFormSnapshot() !== savedSnapshot;
  }

  function syncUnsavedConfirmButtons() {
    unsavedConfirmSaveBtn.disabled = saveInFlight;
    unsavedConfirmDiscardBtn.disabled = saveInFlight;
    unsavedConfirmCancelBtn.disabled = saveInFlight;
  }

  function hideUnsavedConfirm(restoreFocus) {
    if (!pendingUnsavedAction && unsavedConfirmEl.hidden) return;
    const triggerEl = pendingUnsavedAction && pendingUnsavedAction.triggerEl;
    pendingUnsavedAction = null;
    unsavedConfirmEl.hidden = true;
    if (restoreFocus && triggerEl && triggerEl.isConnected && !triggerEl.hidden && !triggerEl.disabled) {
      triggerEl.focus();
    }
  }

  function showUnsavedConfirm(mode, triggerEl) {
    pendingUnsavedAction = { mode, triggerEl: triggerEl || null };
    if (mode === 'install') {
      unsavedConfirmText.textContent =
        'You have unsaved settings changes that will be lost when ClipOCR restarts.';
      unsavedConfirmSaveBtn.textContent = 'Save & install';
      unsavedConfirmDiscardBtn.textContent = 'Install without saving';
      unsavedConfirmCancelBtn.textContent = 'Cancel';
    } else {
      unsavedConfirmText.textContent =
        'You have unsaved settings changes. Save before closing?';
      unsavedConfirmSaveBtn.textContent = 'Save & close';
      unsavedConfirmDiscardBtn.textContent = 'Discard & close';
      unsavedConfirmCancelBtn.textContent = 'Keep editing';
    }
    syncUnsavedConfirmButtons();
    unsavedConfirmEl.hidden = false;
    if (mode === 'close') {
      unsavedConfirmCancelBtn.focus();
    } else {
      unsavedConfirmSaveBtn.focus();
    }
  }

  function updateDirtyState() {
    if (!formLoaded || savedSnapshot === null) {
      dirtyIndicator.hidden = true;
      saveButton.textContent = 'Save settings';
      hideUnsavedConfirm(false);
      return;
    }
    const dirty = isFormDirty();
    dirtyIndicator.hidden = !dirty;
    saveButton.textContent = dirty ? 'Save settings •' : 'Save settings';
    if (!dirty) {
      hideUnsavedConfirm(false);
    }
  }

  function renderSecondaryChipsAndSummary() {
    const active = getSelectedSecondaryList();
    if (active.length === 0) {
      secondaryChips.hidden = true;
      secondaryChips.replaceChildren();
      secondarySummary.textContent =
        getActiveEngine() === 'macVision' && autoDetectCheckbox.checked
          ? 'Automatic'
          : 'None';
      return;
    }

    secondarySummary.textContent = `${active.length} selected`;
    secondaryChips.hidden = false;
    const chipNodes = active.map(lang => {
      const chip = document.createElement('span');
      chip.className = 'chip';

      const text = document.createElement('span');
      const label = formatLanguageLabel(lang);
      text.textContent = installedLanguages.includes(lang) ? label : `${label} (not installed)`;
      chip.appendChild(text);

      const removeBtn = document.createElement('button');
      removeBtn.type = 'button';
      removeBtn.className = 'chip-remove';
      removeBtn.setAttribute('aria-label', `Remove secondary language ${lang}`);
      removeBtn.textContent = '×';
      removeBtn.addEventListener('click', () => {
        selectedSecondary.delete(lang);
        renderSecondaryLanguageList();
        updateDirtyState();
      });
      chip.appendChild(removeBtn);
      return chip;
    });
    secondaryChips.replaceChildren(...chipNodes);
  }

  function renderSecondaryLanguageList() {
    const primary = languageSelect.value;
    if (primary && selectedSecondary.has(primary)) {
      selectedSecondary.delete(primary);
    }

    const allOptions = [...installedLanguages];
    for (const lang of selectedSecondary) {
      if (lang && !allOptions.includes(lang)) {
        allOptions.push(lang);
      }
    }

    if (allOptions.length === 0) {
      const empty = document.createElement('p');
      empty.className = 'checkbox-empty';
      empty.textContent = 'No OCR languages available.';
      secondaryList.replaceChildren(empty);
      renderSecondaryChipsAndSummary();
      return;
    }

    const query = (secondaryFilterInput.value || '').trim().toLowerCase();
    const filtered = query
      ? allOptions.filter(lang => {
          const label = formatLanguageLabel(lang).toLowerCase();
          return lang.toLowerCase().includes(query) || label.includes(query);
        })
      : allOptions;

    if (filtered.length === 0) {
      const empty = document.createElement('p');
      empty.className = 'checkbox-empty';
      empty.textContent = 'No matching languages.';
      secondaryList.replaceChildren(empty);
      renderSecondaryChipsAndSummary();
      return;
    }

    const items = filtered.map(lang => {
      const isPrimary = lang === primary;
      const isInstalled = installedLanguages.includes(lang);

      const row = document.createElement('label');
      row.className = isPrimary ? 'checkbox-item is-disabled' : 'checkbox-item';

      const cb = document.createElement('input');
      cb.type = 'checkbox';
      cb.value = lang;
      cb.disabled = isPrimary;
      cb.checked = !isPrimary && selectedSecondary.has(lang);
      cb.addEventListener('change', () => {
        if (cb.checked) {
          selectedSecondary.add(lang);
        } else {
          selectedSecondary.delete(lang);
        }
        renderSecondaryChipsAndSummary();
        updateDirtyState();
      });

      const text = document.createElement('span');
      const label = formatLanguageLabel(lang);
      text.textContent = isInstalled ? label : `${label} (not installed)`;

      row.appendChild(cb);
      row.appendChild(text);

      if (isPrimary) {
        const tag = document.createElement('span');
        tag.className = 'checkbox-tag';
        tag.textContent = 'Primary';
        row.appendChild(tag);
      }

      return row;
    });

    secondaryList.replaceChildren(...items);
    renderSecondaryChipsAndSummary();
  }

  function syncEngineDependentRows() {
    const activeEngine = getActiveEngine();
    const isVision = activeEngine === 'macVision';
    const isWinRt = activeEngine.toLowerCase() === 'winrt';
    minConfidenceRow.hidden = !isVision;
    autoDetectRow.hidden = !isVision;
    secondaryRow.hidden = false;

    if (isVision) {
      secondaryHint.textContent = 'Optional fallback languages tried alongside the primary language.';
    } else if (isWinRt) {
      secondaryHint.textContent = 'Optional fallback languages tried sequentially if the primary Windows OCR language finds no text.';
    } else {
      secondaryHint.textContent = 'Optional fallback languages combined with the primary Tesseract language.';
    }

    const showRepeatRow = supportsRepeatRegion || Boolean(hotkeyRepeatRegionInput.value.trim());
    hotkeyRepeatRegionRow.hidden = !showRepeatRow;
    repeatRegionUnsupportedNote.hidden = supportsRepeatRegion;

    diagWinLangAction.hidden = !isWindowsPlatform();
    renderSecondaryChipsAndSummary();
  }

  function renderOnboardingBanner() {
    const prereqs = [];
    const permissionMissing =
      isMacPlatform() &&
      lastDiagnostics &&
      (typeof lastDiagnostics.permission_granted === 'boolean'
        ? !lastDiagnostics.permission_granted
        : lastDiagnostics.last_status === 'permission_denied');

    if (permissionMissing) {
      prereqs.push('Screen Recording permission is required on macOS before captures can read on-screen text.');
    }
    if (isLinuxPlatform() && linuxCaptureDiag && linuxCaptureDiag.missing_hint) {
      prereqs.push(linuxCaptureDiag.missing_hint);
    }
    if (installedLanguages.length === 0) {
      if (isLinuxPlatform()) {
        const dirsNote = tessdataDirs.length > 0
          ? ` Searched: ${tessdataDirs.join(', ')}.`
          : '';
        prereqs.push(
          `No Tesseract language packs found. Install e.g. tesseract-ocr-eng (Debian/Ubuntu), tesseract-data-eng (Arch), or tesseract-langpack-eng (Fedora), then click Refresh languages.${dirsNote}`
        );
      } else if (isWindowsPlatform()) {
        prereqs.push('No Windows OCR language packs detected. Open Windows Language Settings to install one, then click Refresh languages.');
      } else {
        prereqs.push('No OCR languages detected on this system.');
      }
    }

    const needsWelcome = !onboardingCompleted;
    const show = needsWelcome || prereqs.length > 0;
    if (!show) {
      onboardingBanner.hidden = true;
      return;
    }

    onboardingBanner.classList.toggle('is-warn', prereqs.length > 0);
    onboardingTitle.textContent = needsWelcome ? 'Welcome to ClipOCR' : 'Setup needed';

    if (isWaylandSession) {
      onboardingSummary.textContent =
        'ClipOCR runs silently in your tray. On Wayland, bind the capture command in your compositor or trigger Capture from the tray menu.';
      onboardingHotkeyNote.hidden = true;
      onboardingWaylandCmd.textContent = 'clipocr --capture-ocr';
      onboardingWaylandWrap.hidden = false;
    } else {
      const displayKey = formatHotkeyForPlatform(hotkeyInput.value.trim() || DEFAULT_HOTKEY);
      onboardingSummary.textContent =
        'ClipOCR runs silently in your menu bar or system tray — press your shortcut, drag over text, and paste anywhere.';
      onboardingHotkeyNote.textContent = `Active shortcut: ${displayKey}`;
      onboardingHotkeyNote.hidden = false;
      onboardingWaylandWrap.hidden = true;
    }

    if (prereqs.length > 0) {
      const nodes = prereqs.map(msg => {
        const li = document.createElement('li');
        li.textContent = msg;
        return li;
      });
      onboardingPrereqs.replaceChildren(...nodes);
      onboardingPrereqs.hidden = false;
    } else {
      onboardingPrereqs.replaceChildren();
      onboardingPrereqs.hidden = true;
    }

    onboardingScreenRecordingBtn.hidden = !permissionMissing;
    onboardingWinLangBtn.hidden = !(isWindowsPlatform() && installedLanguages.length === 0);
    onboardingDismissBtn.hidden = !needsWelcome;
    onboardingBanner.hidden = false;
  }

  minConfidenceInput.addEventListener('input', () => {
    minConfidenceOutput.textContent = formatConfidenceDisplay(minConfidenceInput.value);
    updateDirtyState();
  });

  pillDurationInput.addEventListener('input', () => {
    pillDurationOutput.textContent = formatPillDurationDisplay(pillDurationInput.value);
    updateDirtyState();
  });

  pillEnabledCheckbox.addEventListener('change', () => {
    syncPillDurationRow();
    updateDirtyState();
  });

  autoDetectCheckbox.addEventListener('change', () => {
    renderSecondaryChipsAndSummary();
    updateDirtyState();
  });

  engineSelect.addEventListener('change', () => {
    syncEngineDependentRows();
    updateDirtyState();
  });

  languageSelect.addEventListener('change', () => {
    renderSecondaryLanguageList();
    updateDirtyState();
  });

  secondaryFilterInput.addEventListener('input', renderSecondaryLanguageList);

  collapseCheckbox.addEventListener('change', updateDirtyState);
  smartReflowCheckbox.addEventListener('change', updateDirtyState);
  codeModeCheckbox.addEventListener('change', updateDirtyState);
  tableModeCheckbox.addEventListener('change', updateDirtyState);
  appendModeCheckbox.addEventListener('change', updateDirtyState);
  loginCheckbox.addEventListener('change', updateDirtyState);
  reviewBeforeCopyCheckbox.addEventListener('change', updateDirtyState);
  pillPreviewCheckbox.addEventListener('change', updateDirtyState);
  sessionHistoryCheckbox.addEventListener('change', updateDirtyState);
  soundFeedbackCheckbox.addEventListener('change', updateDirtyState);
  monochromeTrayCheckbox.addEventListener('change', updateDirtyState);
  updatesAutoCheckbox.addEventListener('change', updateDirtyState);
  updateChannelSelect.addEventListener('change', updateDirtyState);

  // Interactive shortcut recorder shared by primary + secondary shortcuts.
  let activeRecorder = null;
  let shortcutBeforeRecord = '';
  let suppressBlurCancel = false;

  const RECORDED_CODE_MAP = {
    NumpadAdd: 'NumpadAdd',
    NumpadSubtract: 'NumpadSubtract',
    NumpadMultiply: 'NumpadMultiply',
    NumpadDivide: 'NumpadDivide',
    NumpadDecimal: 'NumpadDecimal',
    NumpadEnter: 'NumpadEnter',
    NumpadEqual: 'NumpadEqual',
    Space: 'Space',
    Tab: 'Tab',
    Enter: 'Enter',
    Backspace: 'Backspace',
    Delete: 'Delete',
    Pause: 'Pause',
    PrintScreen: 'PrintScreen',
    Minus: '-',
    Equal: '=',
    BracketLeft: '[',
    BracketRight: ']',
    Backslash: '\\',
    Semicolon: ';',
    Quote: "'",
    Comma: ',',
    Period: '.',
    Slash: '/',
    Backquote: '`',
    ArrowUp: 'Up',
    ArrowDown: 'Down',
    ArrowLeft: 'Left',
    ArrowRight: 'Right',
    Home: 'Home',
    End: 'End',
    PageUp: 'PageUp',
    PageDown: 'PageDown',
    Insert: 'Insert',
    AudioVolumeDown: 'AudioVolumeDown',
    AudioVolumeUp: 'AudioVolumeUp',
    AudioVolumeMute: 'AudioVolumeMute',
    MediaPlay: 'MediaPlay',
    MediaPause: 'MediaPause',
    MediaPlayPause: 'MediaPlayPause',
    MediaStop: 'MediaStop',
    MediaTrackNext: 'MediaTrackNext',
    MediaTrackPrevious: 'MediaTrackPrevious',
  };

  function formatRecordedKey(event) {
    const code = event.code || '';
    if (/^Key[A-Z]$/.test(code)) return code.slice(3);
    if (/^Digit[0-9]$/.test(code)) return code.slice(5);
    if (/^Numpad[0-9]$/.test(code)) return code;
    if (/^F([1-9]|1[0-9]|2[0-4])$/.test(code)) return code;
    if (Object.prototype.hasOwnProperty.call(RECORDED_CODE_MAP, code)) {
      return RECORDED_CODE_MAP[code];
    }
    return null;
  }

  function stopRecording(restorePrevious) {
    if (!activeRecorder) return;
    const field = activeRecorder;
    activeRecorder = null;
    field.recordBtn.setAttribute('aria-pressed', 'false');
    field.recordBtn.textContent = field.idleLabel;
    if (restorePrevious) {
      field.input.value = shortcutBeforeRecord;
      updateSingleHotkeyPreview(field);
      updateDirtyState();
    }
  }

  for (const field of HOTKEY_FIELDS) {
    field.input.addEventListener('input', () => {
      updateSingleHotkeyPreview(field);
      updateDirtyState();
    });

    field.recordBtn.addEventListener('pointerdown', () => {
      if (activeRecorder === field) {
        suppressBlurCancel = true;
      }
    });

    field.recordBtn.addEventListener('click', () => {
      suppressBlurCancel = false;
      if (activeRecorder === field) {
        stopRecording(true);
        status.className = '';
        status.textContent = 'Shortcut recording cancelled.';
        return;
      }
      if (activeRecorder) {
        stopRecording(true);
      }
      shortcutBeforeRecord = field.input.value;
      activeRecorder = field;
      field.recordBtn.setAttribute('aria-pressed', 'true');
      field.recordBtn.textContent = 'Press keys… (Esc)';
      status.className = '';
      status.textContent = field.isPrimary
        ? 'Press keys… (Esc to cancel, Backspace to reset to default)'
        : 'Press keys… (Esc to cancel, Backspace to clear)';
      field.input.focus();
    });

    field.input.addEventListener('blur', event => {
      if (activeRecorder !== field) return;
      if (suppressBlurCancel || event.relatedTarget === field.recordBtn) {
        suppressBlurCancel = false;
        return;
      }
      stopRecording(true);
    });

    if (field.clearBtn) {
      field.clearBtn.addEventListener('click', () => {
        if (activeRecorder === field) {
          stopRecording(false);
        }
        field.input.value = '';
        updateSingleHotkeyPreview(field);
        updateDirtyState();
      });
    }
  }

  document.addEventListener('pointerdown', event => {
    if (!activeRecorder) return;
    const target = event.target;
    if (activeRecorder.recordBtn.contains(target)) return;
    stopRecording(true);
  }, true);

  window.addEventListener('keydown', event => {
    if (!activeRecorder) return;

    if (event.key === 'Tab' && !event.ctrlKey && !event.metaKey && !event.altKey) {
      stopRecording(true);
      return;
    }

    event.preventDefault();
    event.stopImmediatePropagation();

    const isModifierOnly = ['Control', 'Shift', 'Alt', 'Meta', 'OS'].includes(event.key);
    if (isModifierOnly) return;

    const field = activeRecorder;
    const hasMod = event.metaKey || event.ctrlKey || event.altKey || event.shiftKey;
    if (!hasMod && event.key === 'Escape') {
      stopRecording(true);
      status.className = '';
      status.textContent = 'Shortcut recording cancelled.';
      return;
    }
    if (!hasMod && (event.key === 'Backspace' || event.key === 'Delete')) {
      field.input.value = field.isPrimary ? DEFAULT_HOTKEY : '';
      stopRecording(false);
      updateSingleHotkeyPreview(field);
      updateDirtyState();
      status.className = '';
      status.textContent = field.isPrimary
        ? 'Shortcut reset to default — click Save settings to apply.'
        : 'Shortcut cleared — click Save settings to apply.';
      return;
    }
    if (!hasMod) {
      status.className = 'err';
      status.textContent = 'Include at least one modifier key (Ctrl, Cmd/Super, Alt, or Shift).';
      return;
    }

    const keyToken = formatRecordedKey(event);
    if (!keyToken) {
      status.className = 'err';
      status.textContent = 'That key is not supported as a global shortcut. Try a letter, number, function, or navigation key.';
      return;
    }

    const parts = [];
    if (event.ctrlKey) parts.push('Control');
    if (event.metaKey) parts.push('Super');
    if (event.altKey) parts.push('Alt');
    if (event.shiftKey) parts.push('Shift');
    parts.push(keyToken);

    field.input.value = parts.join('+');
    stopRecording(false);
    updateSingleHotkeyPreview(field);
    updateDirtyState();
    status.className = '';
    status.textContent = 'Shortcut captured — click Save settings to apply.';
  }, true);

  window.addEventListener('blur', () => stopRecording(true));

  function closeSettingsWindow() {
    allowProgrammaticClose = true;
    const current = getCurrentTauriWindow();
    if (current) {
      if (typeof current.destroy === 'function') {
        current.destroy().catch(() => {
          if (typeof current.close === 'function') {
            current.close().catch(() => window.close());
          } else {
            window.close();
          }
        });
        return;
      }
      if (typeof current.close === 'function') {
        current.close().catch(() => window.close());
        return;
      }
    }
    window.close();
  }

  // Global keyboard shortcuts when not recording a shortcut:
  // Cmd/Ctrl+S to save; Esc to close window.
  window.addEventListener('keydown', event => {
    if (activeRecorder || event.defaultPrevented) return;
    if (
      (event.metaKey || event.ctrlKey) &&
      !event.altKey &&
      !event.shiftKey &&
      typeof event.key === 'string' &&
      event.key.toLowerCase() === 's'
    ) {
      event.preventDefault();
      if (formLoaded && !saveInFlight && !saveButton.disabled) {
        if (typeof form.requestSubmit === 'function') {
          form.requestSubmit();
        } else {
          saveButton.click();
        }
      }
      return;
    }
    if (
      event.key === 'Escape' &&
      !event.metaKey &&
      !event.ctrlKey &&
      !event.altKey &&
      !event.shiftKey
    ) {
      event.preventDefault();
      if (saveInFlight) return;
      if (!resetConfirmEl.hidden) {
        resetConfirmEl.hidden = true;
        resetSettingsBtn.focus();
      } else if (pendingUnsavedAction) {
        hideUnsavedConfirm(true);
      } else if (isFormDirty()) {
        showUnsavedConfirm('close', document.activeElement);
      } else {
        closeSettingsWindow();
      }
    }
  });

  function ensureSentence(text) {
    const trimmed = typeof text === 'string' ? text.trim() : '';
    if (!trimmed) return '';
    return /[.!?]$/.test(trimmed) ? trimmed : `${trimmed}.`;
  }

  function parseUtcTimestamp(raw) {
    if (typeof raw !== 'string') return null;
    const trimmed = raw.trim();
    if (!trimmed) return null;
    const legacyMatch = /^(\d{4}-\d{2}-\d{2}) (\d{2}:\d{2}) UTC$/.exec(trimmed);
    const iso = legacyMatch ? `${legacyMatch[1]}T${legacyMatch[2]}:00Z` : trimmed;
    const date = new Date(iso);
    return Number.isNaN(date.getTime()) ? null : date;
  }

  function formatLocalDateTime(raw) {
    const date = parseUtcTimestamp(raw);
    if (!date) return typeof raw === 'string' ? raw.trim() : '';
    try {
      return new Intl.DateTimeFormat(undefined, {
        dateStyle: 'medium',
        timeStyle: 'short',
      }).format(date);
    } catch (_) {
      return typeof raw === 'string' ? raw.trim() : '';
    }
  }

  function formatLocalDate(raw) {
    const date = parseUtcTimestamp(raw);
    if (!date) return typeof raw === 'string' ? raw.trim() : '';
    try {
      return new Intl.DateTimeFormat(undefined, {
        dateStyle: 'medium',
      }).format(date);
    } catch (_) {
      return typeof raw === 'string' ? raw.trim() : '';
    }
  }

  function formatBytes(bytes) {
    const n = Number(bytes);
    if (!Number.isFinite(n) || n < 0) return '';
    if (n < 1024) return `${Math.round(n)} B`;
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
    if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
    return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GB`;
  }

  function hideElementSafely(el, fallbackFocusEl) {
    if (!el || el.hidden) return;
    const active = document.activeElement;
    const hadFocus = active === el || (active && el.contains(active));
    el.hidden = true;
    if (hadFocus && fallbackFocusEl && !fallbackFocusEl.hidden) {
      fallbackFocusEl.focus();
    }
  }

  function setUpdateStatusText(text, tone) {
    updateStatusLine.className = tone || '';
    if (updateStatusLine.textContent !== text) {
      updateStatusLine.textContent = text;
    }
  }

  function setTransientUpdateNotice(text, tone) {
    transientUpdateNotice = {
      forSeq: lastAppliedUpdateSeq,
      text,
      tone: tone || '',
    };
    setUpdateStatusText(text, tone);
  }

  function clearFallbackTimer() {
    if (fallbackTimer !== null) {
      window.clearTimeout(fallbackTimer);
      fallbackTimer = null;
    }
    fallbackPollCount = 0;
  }

  function scheduleCheckFallback() {
    clearFallbackTimer();
    const maxPolls = updateListenerReady ? 1 : 16;
    const delayMs = updateListenerReady ? 22000 : 1500;
    const poll = () => {
      fallbackTimer = null;
      if (disposed || !formLoaded) return;
      if (!lastUpdateState || lastUpdateState.state !== 'checking') {
        fallbackPollCount = 0;
        return;
      }
      fallbackPollCount += 1;
      refreshPassiveState();
      if (fallbackPollCount < maxPolls) {
        fallbackTimer = window.setTimeout(poll, delayMs);
      }
    };
    fallbackTimer = window.setTimeout(poll, delayMs);
  }

  function isUpdateBusy(u) {
    return Boolean(u && (u.state === 'checking' || u.state === 'downloading' || u.state === 'installing'));
  }

  function syncUpdateButtons() {
    const busy = isUpdateBusy(lastUpdateState) || manualCheckInFlight || installPending || cancelInFlight || skipInFlight;
    updateCheckBtn.disabled = !formLoaded || busy;
    updateInstallBtn.disabled = !formLoaded || busy;
    updateBannerInstallBtn.disabled = !formLoaded || busy;
    updateSkipBtn.disabled = !formLoaded || busy;
    updateBannerSkipBtn.disabled = !formLoaded || busy;
    updateClearSkipBtn.disabled = !formLoaded || busy;
    const canCancelNow = Boolean(
      lastUpdateState &&
      lastUpdateState.state === 'downloading' &&
      lastUpdateState.can_cancel
    );
    updateCancelBtn.disabled = !formLoaded || cancelInFlight || !canCancelNow;
    syncUnsavedConfirmButtons();
  }

  function getProgressPercent(u) {
    if (typeof u.progress_percent === 'number' && Number.isFinite(u.progress_percent)) {
      return Math.max(0, Math.min(100, Math.round(u.progress_percent)));
    }
    if (typeof u.percent === 'number' && Number.isFinite(u.percent)) {
      return Math.max(0, Math.min(100, Math.round(u.percent)));
    }
    return null;
  }

  // Render ONLY the update region and banner from a validated UpdateView:
  // never writes to form inputs, save-status, or selection.
  function renderUpdateRegion(update, version) {
    const u = update || {};
    lastUpdateState = u;
    const v = version || currentVersion;
    const canInstall = Boolean(u.can_install);
    const isAvailable = u.state === 'available';
    const isSkipped = Boolean(u.is_skipped);
    const skippedVersion = typeof u.skipped_version === 'string' ? u.skipped_version.trim() : '';
    const isInstallFailure =
      u.state === 'failed' &&
      (u.phase === 'install' ||
        (u.phase == null &&
          typeof u.reason === 'string' &&
          u.reason.startsWith('Update ') &&
          u.reason !== 'Update service unavailable'));
    const isInstallRetryable = isInstallFailure && Boolean(u.latest);
    const hasNotesUrl = typeof u.notes_url === 'string' && u.notes_url.trim().length > 0;
    const notesText = typeof u.notes === 'string' ? u.notes.trim() : '';
    const pubDateLabel = u.pub_date ? formatLocalDate(u.pub_date) : '';
    const lastCheckedLabel = u.last_checked ? formatLocalDateTime(u.last_checked) : '';
    const lastSuccessSentence = lastCheckedLabel
      ? `Last successful check: ${lastCheckedLabel}.`
      : 'Last successful check: Never.';

    if (updatesDisclosure) {
      updatesDisclosure.textContent = canInstall
        ? SELF_UPDATE_DISCLOSURE
        : MANUAL_UPDATE_DISCLOSURE;
    }

    const activeNotice =
      transientUpdateNotice &&
      (typeof u.seq !== 'number' || u.seq <= transientUpdateNotice.forSeq)
        ? transientUpdateNotice
        : null;

    if (activeNotice) {
      setUpdateStatusText(activeNotice.text, activeNotice.tone);
    } else if (u.state === 'checking') {
      setUpdateStatusText('Checking for updates…', '');
    } else if (u.state === 'downloading') {
      const target = u.latest ? `ClipOCR v${u.latest}` : 'update';
      setUpdateStatusText(`Downloading ${target}…`, '');
    } else if (u.state === 'installing') {
      const target = u.latest ? `ClipOCR v${u.latest}` : 'update';
      setUpdateStatusText(`Installing ${target} and restarting…`, '');
    } else if (u.state === 'up_to_date') {
      const checkedPart = lastCheckedLabel ? ` Last checked: ${lastCheckedLabel}.` : '';
      const queuedPart = u.pending_check ? ' Check queued.' : '';
      setUpdateStatusText(`ClipOCR v${v} is up to date.${checkedPart}${queuedPart}`, 'ok');
    } else if (u.state === 'available') {
      const queuedPart = u.pending_check ? ' Check queued.' : '';
      if (isSkipped) {
        setUpdateStatusText(
          `ClipOCR v${u.latest} is available (skipped; installed: v${v}).${queuedPart}`,
          ''
        );
      } else {
        setUpdateStatusText(
          `ClipOCR v${u.latest} is available (installed: v${v}).${queuedPart}`,
          'warn'
        );
      }
    } else if (u.state === 'failed') {
      const reason = u.reason || 'Update service unavailable';
      if (isInstallFailure) {
        const subject = u.latest ? `ClipOCR v${u.latest}` : 'update';
        setUpdateStatusText(
          `Could not install ${subject}: ${reason}. ${lastSuccessSentence}`,
          'err'
        );
      } else {
        setUpdateStatusText(
          `Could not check for updates: ${reason}. ${lastSuccessSentence}`,
          'err'
        );
      }
    } else if (u.state === 'off') {
      if (u.pending_check) {
        setUpdateStatusText(
          'Update check queued — will run after the current capture finishes.',
          'warn'
        );
      } else {
        setUpdateStatusText('Automatic update checks are off.', '');
      }
    } else if (u.pending_check) {
      setUpdateStatusText(
        'Update check queued — will run after the current capture finishes.',
        'warn'
      );
    } else {
      setUpdateStatusText('Automatic checks are on. No check has been made yet.', '');
    }

    if (u.state === 'downloading') {
      const pct = getProgressPercent(u);
      const hasDownloaded = typeof u.downloaded_bytes === 'number' && u.downloaded_bytes >= 0;
      const hasTotal = typeof u.total_bytes === 'number' && u.total_bytes > 0;
      let readout = 'Starting download…';
      if (hasDownloaded && hasTotal) {
        const bytesPart = `${formatBytes(u.downloaded_bytes)} / ${formatBytes(u.total_bytes)}`;
        readout = pct !== null ? `${pct}% · ${bytesPart}` : bytesPart;
      } else if (hasDownloaded && u.downloaded_bytes > 0) {
        readout = `${formatBytes(u.downloaded_bytes)} downloaded`;
      } else if (pct !== null) {
        readout = `${pct}%`;
      }
      if (pct !== null) {
        updateProgressBar.value = pct;
        updateProgressBar.setAttribute('aria-valuenow', String(pct));
      } else {
        updateProgressBar.removeAttribute('value');
        updateProgressBar.removeAttribute('aria-valuenow');
      }
      updateProgressBar.setAttribute('aria-valuetext', readout);
      updateProgressText.textContent = readout;
      updateProgressWrap.hidden = false;
    } else if (u.state === 'installing') {
      updateProgressBar.removeAttribute('value');
      updateProgressBar.removeAttribute('aria-valuenow');
      updateProgressBar.setAttribute('aria-valuetext', 'Installing update and restarting');
      updateProgressText.textContent = 'Installing update and restarting…';
      updateProgressWrap.hidden = false;
    } else {
      updateProgressWrap.hidden = true;
      updateProgressText.textContent = '';
    }

    const showDetails = Boolean(u.latest) && (
      isAvailable ||
      isInstallRetryable ||
      u.state === 'downloading' ||
      u.state === 'installing'
    );
    if (showDetails) {
      const versionDiff = v ? `v${v} → v${u.latest}` : `v${u.latest}`;
      updateReleaseMeta.textContent = pubDateLabel
        ? `${versionDiff} · Released ${pubDateLabel}`
        : versionDiff;
      updateReleaseMeta.hidden = false;
      updateNotesEl.textContent = notesText;
      updateNotesEl.hidden = !notesText;
      const showFallbackNote = !canInstall && (isAvailable || isInstallRetryable);
      updateFallbackNote.textContent = showFallbackNote ? NON_SELF_UPDATE_NOTE : '';
      updateFallbackNote.hidden = !showFallbackNote;
      updateDetailsEl.hidden = false;
    } else {
      updateDetailsEl.hidden = true;
      updateReleaseMeta.hidden = true;
      updateNotesEl.hidden = true;
      updateFallbackNote.hidden = true;
    }

    const showInstall = canInstall && (isAvailable || isInstallRetryable);
    const showCancel = u.state === 'downloading' && Boolean(u.can_cancel);
    const showSkip = Boolean(u.latest) && (isAvailable || isInstallRetryable) && !isSkipped;
    const showClearSkip = isSkipped || Boolean(skippedVersion);
    const skipLabel = u.latest ? `Skip v${u.latest}` : 'Skip version';
    const installLabel = isInstallRetryable ? 'Retry install…' : 'Install update & restart…';
    const reviewLabel = canInstall
      ? 'Release notes (opens in browser)'
      : 'Review update (opens in browser)';

    if (!showInstall && !updateInstallBtn.hidden) {
      hideElementSafely(updateInstallBtn, updateStatusLine);
    } else {
      updateInstallBtn.hidden = !showInstall;
    }
    updateInstallBtn.textContent = installLabel;

    if (!showCancel && !updateCancelBtn.hidden) {
      hideElementSafely(updateCancelBtn, updateStatusLine);
    } else {
      updateCancelBtn.hidden = !showCancel;
    }

    if (!showSkip && !updateSkipBtn.hidden) {
      hideElementSafely(updateSkipBtn, updateStatusLine);
    } else {
      updateSkipBtn.hidden = !showSkip;
    }
    updateSkipBtn.textContent = skipLabel;

    if (!showClearSkip && !updateClearSkipBtn.hidden) {
      hideElementSafely(updateClearSkipBtn, updateStatusLine);
    } else {
      updateClearSkipBtn.hidden = !showClearSkip;
    }
    updateClearSkipBtn.textContent = skippedVersion
      ? `Clear skipped version (v${skippedVersion})`
      : 'Clear skipped version';

    updateReviewBtn.hidden = !hasNotesUrl;
    updateReviewBtn.textContent = reviewLabel;

    if (updateLiveEl) {
      updateLiveEl.setAttribute('aria-busy', isUpdateBusy(u) ? 'true' : 'false');
    }

    // Top-of-Settings update banner: suppressed when skipped or dismissed for session.
    const showBanner = Boolean(u.latest) &&
      !isSkipped &&
      (isAvailable || isInstallRetryable) &&
      dismissedBannerVersion !== u.latest;
    if (showBanner) {
      const versionDiff = v ? `v${v} → v${u.latest}` : `v${u.latest}`;
      updateBanner.classList.toggle('is-error', isInstallRetryable);
      updateBannerTitle.textContent = isInstallRetryable
        ? `Update install failed (${versionDiff})`
        : `Update available: ${versionDiff}`;
      updateBannerDate.textContent = pubDateLabel ? `Released ${pubDateLabel}` : '';
      updateBannerDate.hidden = !pubDateLabel;
      updateBannerNotes.textContent = notesText;
      updateBannerNotes.hidden = !notesText;
      updateBannerFallback.textContent = canInstall ? '' : NON_SELF_UPDATE_NOTE;
      updateBannerFallback.hidden = canInstall;
      updateBannerInstallBtn.hidden = !canInstall;
      updateBannerInstallBtn.textContent = installLabel;
      updateBannerSkipBtn.hidden = !showSkip;
      updateBannerSkipBtn.textContent = skipLabel;
      updateBannerReviewBtn.hidden = !hasNotesUrl;
      updateBannerReviewBtn.textContent = reviewLabel;
      updateBanner.hidden = false;
    } else if (!updateBanner.hidden) {
      hideElementSafely(updateBanner, updateStatusLine);
    }

    syncUpdateButtons();
  }

  function applyUpdateView(update, version, options) {
    if (!update || typeof update !== 'object') return false;
    const force = Boolean(options && options.force);
    const hasSeq = typeof update.seq === 'number' && Number.isFinite(update.seq);
    if (hasSeq) {
      if (update.seq < lastAppliedUpdateSeq) {
        return false;
      }
      const sameSeqProgressChanged =
        update.seq === lastAppliedUpdateSeq &&
        lastUpdateState !== null &&
        update.state === 'downloading' &&
        (getProgressPercent(update) !== getProgressPercent(lastUpdateState) ||
          update.downloaded_bytes !== lastUpdateState.downloaded_bytes ||
          update.total_bytes !== lastUpdateState.total_bytes);
      if (
        update.seq === lastAppliedUpdateSeq &&
        lastUpdateState !== null &&
        !force &&
        !sameSeqProgressChanged
      ) {
        syncUpdateButtons();
        return false;
      }
      if (update.seq > lastAppliedUpdateSeq) {
        lastAppliedUpdateSeq = update.seq;
        if (transientUpdateNotice && update.seq > transientUpdateNotice.forSeq) {
          transientUpdateNotice = null;
        }
      }
    }
    if (update.state !== 'checking') {
      clearFallbackTimer();
    }
    renderUpdateRegion(update, version);
    return true;
  }

  function formatDiagnosticStatus(raw) {
    if (!raw || typeof raw !== 'string') return { text: 'None yet', tone: '' };
    const trimmed = raw.trim();
    if (!trimmed) return { text: 'None yet', tone: '' };

    const copiedMatch = /^copied \((\d+) chars?\)$/.exec(trimmed);
    if (copiedMatch) {
      const n = Number(copiedMatch[1]);
      return { text: `Copied (${n} ${n === 1 ? 'character' : 'characters'})`, tone: '' };
    }
    if (trimmed === 'copied') return { text: 'Copied to clipboard', tone: '' };
    if (trimmed === 'cancelled') return { text: 'Cancelled', tone: '' };
    if (trimmed === 'empty') return { text: 'No text found', tone: '' };
    if (trimmed === 'low_confidence') return { text: 'Skipped (low confidence)', tone: 'warn' };
    if (trimmed === 'permission_denied') return { text: 'Screen Recording permission required', tone: 'err' };
    if (trimmed === 'in_progress') return { text: 'Capture already in progress', tone: '' };
    if (trimmed === 'timeout') return { text: 'Timed out', tone: 'err' };

    const failedMap = {
      timeout: 'Failed — OCR timed out',
      invalid_png: 'Failed — invalid capture image',
      capture: 'Failed — screen capture error',
      clipboard: 'Failed — could not write to clipboard',
      engine: 'Failed — OCR engine error',
      unsupported: 'Failed — unsupported configuration',
      unsafe_storage: 'Failed — unsafe data directory permissions',
      unavailable: 'Failed — OCR engine unavailable',
    };
    if (trimmed === 'failed') return { text: 'Failed', tone: 'err' };
    const failedMatch = /^failed \(([^)]+)\)$/.exec(trimmed);
    if (failedMatch) {
      const key = failedMatch[1].trim();
      const label = failedMap[key] || `Failed — ${key.replace(/_/g, ' ')}`;
      return { text: label, tone: 'err' };
    }
    return { text: trimmed, tone: '' };
  }

  function renderDiagnostics(diag) {
    lastDiagnostics = diag || null;
    const sectionEl = document.getElementById('diagnostics');
    if (!diag) {
      sectionEl.hidden = true;
      return;
    }
    sectionEl.hidden = false;
    document.getElementById('diag-ipc').textContent = diag.ipc_bound ? 'Bound' : 'Unavailable';
    document.getElementById('diag-autostart').textContent = diag.autostart_active ? 'Active' : 'Inactive';

    const lastStatusEl = document.getElementById('diag-last-status');
    const formatted = formatDiagnosticStatus(diag.last_status);
    lastStatusEl.textContent = formatted.text;
    lastStatusEl.className = formatted.tone === 'err'
      ? 'diag-err'
      : (formatted.tone === 'warn' ? 'diag-warn' : '');

    const shortcutsPaused = Boolean(diag.shortcuts_paused);
    diagShortcutsPausedLabel.hidden = !shortcutsPaused;
    diagShortcutsPausedValue.hidden = !shortcutsPaused;
    diagShortcutsPausedValue.textContent = shortcutsPaused ? 'Paused (resume from tray)' : '';
    diagShortcutsPausedValue.className = shortcutsPaused ? 'diag-warn' : '';

    const errLabel = document.getElementById('diag-hotkey-error-label');
    const errValue = document.getElementById('diag-hotkey-error');
    const hasErr = typeof diag.hotkey_error === 'string' && diag.hotkey_error.trim().length > 0;
    errLabel.hidden = !hasErr;
    errValue.hidden = !hasErr;
    errValue.textContent = hasErr ? diag.hotkey_error : '';
    errValue.className = hasErr ? 'diag-warn' : '';

    const showLinuxDiag =
      linuxCaptureDiag &&
      typeof linuxCaptureDiag.session === 'string' &&
      linuxCaptureDiag.session !== 'n/a';
    diagLinuxBackendLabel.hidden = !showLinuxDiag;
    diagLinuxBackendValue.hidden = !showLinuxDiag;
    if (showLinuxDiag) {
      const toolsPart =
        Array.isArray(linuxCaptureDiag.available_tools) && linuxCaptureDiag.available_tools.length > 0
          ? ` (tools: ${linuxCaptureDiag.available_tools.join(', ')})`
          : '';
      const hintPart = linuxCaptureDiag.missing_hint ? ` — ${linuxCaptureDiag.missing_hint}` : '';
      diagLinuxBackendValue.textContent = `${linuxCaptureDiag.backend}${toolsPart}${hintPart}`;
      diagLinuxBackendValue.className = linuxCaptureDiag.missing_hint ? 'diag-warn' : '';
    } else {
      diagLinuxBackendValue.textContent = '';
      diagLinuxBackendValue.className = '';
    }

    const showTessdata = tessdataDirs.length > 0 || isLinuxPlatform();
    diagTessdataLabel.hidden = !showTessdata;
    diagTessdataValue.hidden = !showTessdata;
    if (showTessdata) {
      diagTessdataValue.textContent = tessdataDirs.length > 0
        ? tessdataDirs.join(', ')
        : 'None found';
      diagTessdataValue.className = tessdataDirs.length > 0 ? '' : 'diag-warn';
    } else {
      diagTessdataValue.textContent = '';
      diagTessdataValue.className = '';
    }

    const permissionMissing = typeof diag.permission_granted === 'boolean'
      ? !diag.permission_granted
      : diag.last_status === 'permission_denied';
    diagPermissionAction.hidden = !(isMacPlatform() && permissionMissing);

    renderOnboardingBanner();
  }

  function renderEngineControl(view) {
    const configured = view.config.engine || '';
    const available = view.shipped_engine
      ? [view.shipped_engine]
      : (configured ? [configured] : []);

    const options = [];
    for (const id of available) {
      const opt = document.createElement('option');
      opt.value = id;
      opt.textContent = ENGINE_LABELS[id] || id;
      options.push(opt);
    }
    const hasForeign = Boolean(configured && !available.includes(configured));
    if (hasForeign) {
      const foreign = document.createElement('option');
      foreign.value = configured;
      foreign.textContent = `${ENGINE_LABELS[configured] || configured} (not available on this platform)`;
      options.push(foreign);
    }
    engineSelect.replaceChildren(...options);
    engineSelect.value = configured || available[0] || '';

    const singleReadonly = available.length === 1 && !hasForeign;
    engineSelect.hidden = singleReadonly;
    engineReadonly.hidden = !singleReadonly;
    if (singleReadonly) {
      engineLabel.removeAttribute('for');
      engineReadonly.textContent = ENGINE_LABELS[available[0]] || available[0];
    } else {
      engineLabel.setAttribute('for', 'engine');
      engineReadonly.textContent = '';
    }
  }

  function renderLanguageSelect(languages, configuredLanguage) {
    const options = languages.map(language => {
      const option = document.createElement('option');
      option.value = language;
      option.textContent = formatLanguageLabel(language);
      return option;
    });

    if (configuredLanguage && !languages.includes(configuredLanguage)) {
      const missing = document.createElement('option');
      missing.value = configuredLanguage;
      missing.textContent = `${formatLanguageLabel(configuredLanguage)} (not installed)`;
      options.push(missing);
    } else if (options.length === 0) {
      const empty = document.createElement('option');
      empty.value = '';
      empty.disabled = true;
      empty.selected = true;
      empty.textContent = 'No OCR languages installed';
      options.push(empty);
    }

    languageSelect.replaceChildren(...options);
    languageSelect.value = configuredLanguage || (languages[0] || '');
  }

  function applySettingsStatusLine(view, afterSave) {
    const paused = Boolean(view.diagnostics && view.diagnostics.shortcuts_paused);
    if (view.warning) {
      status.className = afterSave ? 'warn' : 'err';
      status.textContent = afterSave
        ? `Settings saved with warning: ${view.warning}`
        : view.warning;
    } else if (isWaylandSession && !view.hotkey_active) {
      status.className = afterSave ? 'ok' : '';
      status.textContent = afterSave
        ? '✓ Settings saved. Wayland session — use your compositor shortcut or tray Capture.'
        : 'Wayland session — bind clipocr --capture-ocr in your compositor or use tray Capture.';
    } else if (paused) {
      status.className = afterSave ? 'ok' : 'warn';
      status.textContent = afterSave
        ? '✓ Settings saved (global shortcuts are paused in tray).'
        : 'Global shortcuts are paused — resume from the tray menu.';
    } else if (!view.hotkey_active) {
      status.className = 'warn';
      status.textContent = afterSave
        ? 'Settings saved, but shortcut is INACTIVE — use tray Capture or choose a different shortcut.'
        : 'Shortcut INACTIVE — use tray Capture or choose a different shortcut.';
    } else {
      status.className = afterSave ? 'ok' : '';
      status.textContent = afterSave ? '✓ Settings saved.' : 'Shortcut active.';
    }
  }

  // Full render — ONLY at load and after save/reset/import.
  function render(view) {
    currentVersion = view.version || '';
    shippedEngine = view.shipped_engine || view.config.engine || '';
    platformOs = typeof view.platform_os === 'string' ? view.platform_os : '';
    isWaylandSession = Boolean(view.is_wayland);
    supportsRepeatRegion =
      typeof view.supports_repeat_region === 'boolean'
        ? view.supports_repeat_region
        : !isMacPlatform();
    linuxCaptureDiag = view.linux_capture || null;
    tessdataDirs = Array.isArray(view.tessdata_dirs) ? view.tessdata_dirs.slice() : [];
    onboardingCompleted = Boolean(view.config.onboarding_completed);
    installedLanguages = Array.isArray(view.languages) ? view.languages.slice() : [];

    document.getElementById('version').textContent = view.version ? `v${view.version}` : '';
    hotkeyInput.value = view.config.hotkey || '';
    hotkeyInput.placeholder = view.hotkey_display || formatHotkeyForPlatform(DEFAULT_HOTKEY);
    hotkeyAltLinesInput.value = view.config.hotkey_alt_lines || '';
    hotkeyAppendInput.value = view.config.hotkey_append || '';
    hotkeyClipImageInput.value = view.config.hotkey_clipboard_image || '';
    hotkeyRepeatRegionInput.value = view.config.hotkey_repeat_region || '';
    updateAllHotkeyPreviews();

    waylandHotkeyGuide.hidden = !isWaylandSession;
    if (isWaylandSession) {
      waylandBindCmd.textContent = 'clipocr --capture-ocr';
    }

    renderEngineControl(view);
    renderLanguageSelect(installedLanguages, view.config.language || '');

    selectedSecondary = new Set(
      Array.isArray(view.config.secondary_languages)
        ? view.config.secondary_languages.filter(lang => lang && lang !== languageSelect.value)
        : []
    );
    renderSecondaryLanguageList();

    autoDetectCheckbox.checked =
      typeof view.config.auto_detect_language === 'boolean'
        ? view.config.auto_detect_language
        : true;

    const confFixed = formatConfidenceNumber(
      typeof view.config.min_confidence === 'number' ? view.config.min_confidence : 0.5
    );
    minConfidenceInput.value = confFixed;
    minConfidenceOutput.textContent = formatConfidenceDisplay(minConfidenceInput.value);
    syncEngineDependentRows();

    collapseCheckbox.checked = Boolean(view.config.collapse_line_breaks);
    smartReflowCheckbox.checked = Boolean(view.config.smart_reflow);
    codeModeCheckbox.checked = Boolean(view.config.code_mode);
    tableModeCheckbox.checked = Boolean(view.config.table_mode);
    appendModeCheckbox.checked = Boolean(view.config.append_mode);
    loginCheckbox.checked = Boolean(view.config.launch_at_login);

    reviewBeforeCopyCheckbox.checked = Boolean(view.config.review_before_copy);
    pillPreviewCheckbox.checked = Boolean(view.config.pill_preview);
    sessionHistoryCheckbox.checked = Boolean(view.config.session_history);
    soundFeedbackCheckbox.checked = Boolean(view.config.sound_feedback);
    pillEnabledCheckbox.checked =
      typeof view.config.pill_enabled === 'boolean' ? view.config.pill_enabled : true;
    pillDurationInput.value = String(clampPillDuration(view.config.pill_duration_ms));
    syncPillDurationRow();
    monochromeTrayCheckbox.checked = Boolean(view.config.monochrome_tray_icon);

    updatesAutoCheckbox.checked = Boolean(view.config.update_checks);
    updateChannelSelect.value = view.config.update_channel === 'beta' ? 'beta' : 'stable';

    formLoaded = true;
    setFormInteractive(true);

    applyUpdateView(view.update, view.version, { force: lastUpdateState === null });
    if (bufferedUpdateEvent) {
      const pending = bufferedUpdateEvent;
      bufferedUpdateEvent = null;
      applyUpdateView(pending, currentVersion);
    }
    renderDiagnostics(view.diagnostics);
    if (bufferedDiagnosticsEvent) {
      const pendingDiag = bufferedDiagnosticsEvent;
      bufferedDiagnosticsEvent = null;
      renderDiagnostics(pendingDiag);
    }

    savedSnapshot = captureFormSnapshot();
    updateDirtyState();
    applySettingsStatusLine(view, false);
  }

  function refreshPassiveState() {
    if (disposed || !formLoaded) return;
    const reqId = ++loadRequestId;
    const diagSeqAtStart = diagEventSeq;
    invoke('load_settings')
      .then(view => {
        if (disposed || reqId !== loadRequestId) return;
        currentVersion = view.version || currentVersion;
        if (view.linux_capture) linuxCaptureDiag = view.linux_capture;
        if (Array.isArray(view.tessdata_dirs)) tessdataDirs = view.tessdata_dirs.slice();
        applyUpdateView(view.update, view.version);
        if (diagEventSeq === diagSeqAtStart) {
          renderDiagnostics(view.diagnostics);
        }
      })
      .catch(() => {});
  }

  async function initSettings() {
    const updateSub = listenEvent('update-state', event => {
      if (disposed || !event || !event.payload) return;
      if (!formLoaded) {
        const incomingSeq = typeof event.payload.seq === 'number' ? event.payload.seq : -1;
        const bufferedSeq =
          bufferedUpdateEvent && typeof bufferedUpdateEvent.seq === 'number'
            ? bufferedUpdateEvent.seq
            : -1;
        if (!bufferedUpdateEvent || incomingSeq >= bufferedSeq) {
          bufferedUpdateEvent = event.payload;
        }
        return;
      }
      applyUpdateView(event.payload, currentVersion);
    });

    const diagSub = listenEvent('diagnostics-updated', event => {
      if (disposed || !event || !event.payload) return;
      diagEventSeq += 1;
      if (!formLoaded) {
        bufferedDiagnosticsEvent = event.payload;
        return;
      }
      renderDiagnostics(event.payload);
    });

    const currentWin = getCurrentTauriWindow();
    const closeSub =
      currentWin && typeof currentWin.onCloseRequested === 'function'
        ? currentWin.onCloseRequested(event => {
            if (allowProgrammaticClose) return;
            if (saveInFlight) {
              event.preventDefault();
              return;
            }
            if (isFormDirty()) {
              event.preventDefault();
              showUnsavedConfirm('close', document.activeElement);
            }
          })
        : null;

    await Promise.all([
      updateSub
        ? updateSub
            .then(fn => {
              if (disposed) {
                if (typeof fn === 'function') fn();
              } else {
                unlistenUpdate = fn;
                updateListenerReady = typeof fn === 'function';
              }
            })
            .catch(() => {})
        : Promise.resolve(),
      diagSub
        ? diagSub
            .then(fn => {
              if (disposed) {
                if (typeof fn === 'function') fn();
              } else {
                unlistenDiagnostics = fn;
              }
            })
            .catch(() => {})
        : Promise.resolve(),
      closeSub
        ? closeSub
            .then(fn => {
              if (disposed) {
                if (typeof fn === 'function') fn();
              } else {
                unlistenCloseRequested = fn;
              }
            })
            .catch(() => {})
        : Promise.resolve(),
    ]);

    if (disposed) return;

    const initialReqId = ++loadRequestId;
    try {
      const view = await invoke('load_settings');
      if (disposed || initialReqId !== loadRequestId) return;
      render(view);
    } catch (error) {
      if (disposed || initialReqId !== loadRequestId) return;
      formLoaded = false;
      setFormInteractive(false);
      const msg = extractErrorMessage(error);
      status.className = 'err';
      status.textContent = msg ? `Settings unavailable: ${msg}` : 'Settings unavailable.';
    }
  }

  initSettings();

  window.addEventListener('focus', refreshPassiveState);
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden) refreshPassiveState();
  });

  function cleanupSettings() {
    disposed = true;
    stopRecording(true);
    clearFallbackTimer();
    if (typeof unlistenUpdate === 'function') {
      unlistenUpdate();
      unlistenUpdate = null;
    }
    if (typeof unlistenDiagnostics === 'function') {
      unlistenDiagnostics();
      unlistenDiagnostics = null;
    }
    if (typeof unlistenCloseRequested === 'function') {
      unlistenCloseRequested();
      unlistenCloseRequested = null;
    }
  }
  window.addEventListener('beforeunload', cleanupSettings);
  window.addEventListener('pagehide', cleanupSettings);

  function triggerOpenScreenRecording(btn) {
    btn.disabled = true;
    invoke('open_screen_recording_settings')
      .catch(error => {
        const msg = extractErrorMessage(error);
        status.className = 'err';
        status.textContent = msg || 'Could not open Screen Recording settings.';
      })
      .finally(() => {
        btn.disabled = false;
      });
  }

  function triggerOpenWindowsLanguageSettings(btn) {
    btn.disabled = true;
    invoke('open_windows_language_settings')
      .catch(error => {
        const msg = extractErrorMessage(error);
        setToolsStatus(msg || 'Could not open Windows Language Settings.', 'err');
      })
      .finally(() => {
        btn.disabled = false;
      });
  }

  openScreenRecordingBtn.addEventListener('click', () => triggerOpenScreenRecording(openScreenRecordingBtn));
  onboardingScreenRecordingBtn.addEventListener('click', () => triggerOpenScreenRecording(onboardingScreenRecordingBtn));
  openWinLangBtn.addEventListener('click', () => triggerOpenWindowsLanguageSettings(openWinLangBtn));
  onboardingWinLangBtn.addEventListener('click', () => triggerOpenWindowsLanguageSettings(onboardingWinLangBtn));

  onboardingDismissBtn.addEventListener('click', async () => {
    onboardingDismissBtn.disabled = true;
    try {
      await invoke('complete_onboarding');
      if (disposed) return;
      onboardingCompleted = true;
      renderOnboardingBanner();
      if (onboardingBanner.hidden) {
        settingsHeading.focus();
      }
    } catch (error) {
      if (!disposed) {
        status.className = 'err';
        status.textContent = extractErrorMessage(error) || 'Could not dismiss onboarding banner.';
      }
    } finally {
      onboardingDismissBtn.disabled = false;
    }
  });

  async function handleCopyWaylandCmd(btn, feedbackEl) {
    const ok = await copyPlainText('clipocr --capture-ocr');
    if (feedbackEl) {
      feedbackEl.textContent = ok ? 'Copied "clipocr --capture-ocr" to clipboard.' : 'Could not copy command.';
    } else if (btn) {
      const orig = btn.textContent;
      btn.textContent = ok ? 'Copied!' : 'Copy failed';
      window.setTimeout(() => {
        if (!disposed) btn.textContent = orig;
      }, 1500);
    }
  }

  waylandCopyCmdBtn.addEventListener('click', () => handleCopyWaylandCmd(waylandCopyCmdBtn, waylandCopyStatus));
  onboardingWaylandCopy.addEventListener('click', () => handleCopyWaylandCmd(onboardingWaylandCopy, null));

  refreshLanguagesBtn.addEventListener('click', async () => {
    if (!formLoaded || refreshLanguagesBtn.disabled) return;
    refreshLanguagesBtn.disabled = true;
    const prevLabel = refreshLanguagesBtn.textContent;
    refreshLanguagesBtn.textContent = 'Refreshing…';
    try {
      const res = await invoke('refresh_languages');
      if (disposed) return;
      const freshLangs = Array.isArray(res)
        ? res
        : (res && Array.isArray(res.languages) ? res.languages : null);
      if (freshLangs) {
        installedLanguages = freshLangs.slice();
        if (res && Array.isArray(res.tessdata_dirs)) {
          tessdataDirs = res.tessdata_dirs.slice();
        }
        if (res && res.linux_capture) {
          linuxCaptureDiag = res.linux_capture;
        }
        const currentPrimary = languageSelect.value;
        renderLanguageSelect(installedLanguages, currentPrimary);
        renderSecondaryLanguageList();
        updateDirtyState();
        renderOnboardingBanner();
        if (res && res.diagnostics) {
          renderDiagnostics(res.diagnostics);
        } else if (lastDiagnostics) {
          renderDiagnostics(lastDiagnostics);
        }
        status.className = 'ok';
        status.textContent = `Refreshed OCR languages (${installedLanguages.length} available).`;
      }
    } catch (error) {
      if (!disposed) {
        status.className = 'err';
        status.textContent = extractErrorMessage(error) || 'Could not refresh OCR languages.';
      }
    } finally {
      refreshLanguagesBtn.disabled = false;
      refreshLanguagesBtn.textContent = prevLabel;
    }
  });

  updateBannerDismiss.addEventListener('click', () => {
    if (lastUpdateState && lastUpdateState.latest) {
      dismissedBannerVersion = lastUpdateState.latest;
    }
    hideElementSafely(updateBanner, settingsHeading);
  });

  async function handleSkipUpdate() {
    if (skipInFlight || !formLoaded || !lastUpdateState || !lastUpdateState.latest) return;
    skipInFlight = true;
    syncUpdateButtons();
    const versionToSkip = lastUpdateState.latest;
    try {
      const view = await invoke('skip_update_version', { version: versionToSkip });
      if (disposed) return;
      if (view && typeof view === 'object') {
        applyUpdateView(view, currentVersion, { force: true });
      } else {
        refreshPassiveState();
      }
      setTransientUpdateNotice(`Skipped ClipOCR v${versionToSkip}. You will be notified when a newer version arrives.`, '');
    } catch (error) {
      if (!disposed) {
        const msg = ensureSentence(extractErrorMessage(error)) || 'Could not skip version.';
        setTransientUpdateNotice(msg, 'err');
      }
    } finally {
      skipInFlight = false;
      if (!disposed) syncUpdateButtons();
    }
  }

  async function handleClearSkippedUpdate() {
    if (skipInFlight || !formLoaded) return;
    skipInFlight = true;
    syncUpdateButtons();
    try {
      const view = await invoke('clear_skipped_update');
      if (disposed) return;
      dismissedBannerVersion = null;
      if (view && typeof view === 'object') {
        applyUpdateView(view, currentVersion, { force: true });
      } else {
        refreshPassiveState();
      }
      setTransientUpdateNotice('Cleared skipped update version.', 'ok');
    } catch (error) {
      if (!disposed) {
        const msg = ensureSentence(extractErrorMessage(error)) || 'Could not clear skipped version.';
        setTransientUpdateNotice(msg, 'err');
      }
    } finally {
      skipInFlight = false;
      if (!disposed) syncUpdateButtons();
    }
  }

  updateSkipBtn.addEventListener('click', handleSkipUpdate);
  updateBannerSkipBtn.addEventListener('click', handleSkipUpdate);
  updateClearSkipBtn.addEventListener('click', handleClearSkippedUpdate);

  updateCheckBtn.addEventListener('click', async () => {
    if (manualCheckInFlight || installPending || cancelInFlight || !formLoaded) return;
    manualCheckInFlight = true;
    transientUpdateNotice = null;
    syncUpdateButtons();

    try {
      const res = await invoke('request_update_check');
      if (disposed) return;
      const updateObj = res && typeof res === 'object' && res.update ? res.update : null;
      const outcome = res && typeof res === 'object' ? res.outcome : null;

      if (updateObj) {
        applyUpdateView(updateObj, currentVersion, { force: true });
      }

      if (outcome === 'started') {
        if (!updateObj) {
          setUpdateStatusText('Checking for updates…', '');
        }
        if (!lastUpdateState || lastUpdateState.state === 'checking') {
          scheduleCheckFallback();
        }
      } else if (outcome === 'deferred') {
        setTransientUpdateNotice(
          'Update check queued — will run after the current capture finishes.',
          'warn'
        );
      } else if (outcome === 'throttled') {
        const secs =
          typeof res.retry_after_secs === 'number' && res.retry_after_secs > 0
            ? Math.ceil(res.retry_after_secs)
            : null;
        const msg = secs
          ? `Recently checked — please wait ${secs}s before checking again.`
          : 'Recently checked — please wait a moment before checking again.';
        setTransientUpdateNotice(msg, 'warn');
      } else if (outcome === 'busy') {
        if (!updateObj) {
          refreshPassiveState();
        }
      } else if (!updateObj) {
        scheduleCheckFallback();
      }
    } catch (error) {
      if (disposed) return;
      const msg = ensureSentence(extractErrorMessage(error)) || 'Check could not be started.';
      setTransientUpdateNotice(msg, 'err');
    } finally {
      manualCheckInFlight = false;
      if (!disposed) {
        syncUpdateButtons();
      }
    }
  });

  async function performInstallUpdate() {
    if (saveInFlight || installPending || manualCheckInFlight || cancelInFlight || !formLoaded) return;
    installPending = true;
    transientUpdateNotice = null;
    syncUpdateButtons();
    let installError = '';
    let result = null;

    try {
      result = await invoke('install_update');
    } catch (error) {
      installError = extractErrorMessage(error) || 'Update could not be started.';
    } finally {
      installPending = false;
      if (!disposed) {
        const updateObj = result && typeof result === 'object' && result.update ? result.update : null;
        if (updateObj) {
          applyUpdateView(updateObj, currentVersion, { force: true });
        }

        if (installError) {
          setTransientUpdateNotice(
            `Could not install update: ${ensureSentence(installError)}`,
            'err'
          );
          refreshPassiveState();
        } else if (!updateObj) {
          refreshPassiveState();
        }
        syncUpdateButtons();
      }
    }
  }

  function requestInstallUpdate(triggerEl) {
    if (saveInFlight || installPending || manualCheckInFlight || cancelInFlight || !formLoaded) return;
    if (isFormDirty()) {
      showUnsavedConfirm('install', triggerEl);
      return;
    }
    performInstallUpdate();
  }

  updateInstallBtn.addEventListener('click', () => requestInstallUpdate(updateInstallBtn));
  updateBannerInstallBtn.addEventListener('click', () => requestInstallUpdate(updateBannerInstallBtn));

  updateCancelBtn.addEventListener('click', async () => {
    if (cancelInFlight || !formLoaded) return;
    cancelInFlight = true;
    syncUpdateButtons();
    try {
      const view = await invoke('cancel_update');
      if (disposed) return;
      if (view && typeof view === 'object') {
        applyUpdateView(view, currentVersion, { force: true });
        if (view.state === 'available' && view.latest) {
          setTransientUpdateNotice(
            `Download cancelled. ClipOCR v${view.latest} is still available (installed: v${currentVersion}).`,
            'warn'
          );
        }
      } else {
        refreshPassiveState();
      }
    } catch (error) {
      if (disposed) return;
      const msg = ensureSentence(extractErrorMessage(error)) || 'Could not cancel download.';
      setTransientUpdateNotice(`Could not cancel download: ${msg}`, 'err');
    } finally {
      cancelInFlight = false;
      if (!disposed) {
        syncUpdateButtons();
      }
    }
  });

  function openUpdateReleasePage() {
    invoke('open_update_page').catch(error => {
      if (disposed) return;
      const msg = ensureSentence(extractErrorMessage(error)) || 'Update link unavailable.';
      setTransientUpdateNotice(msg, 'err');
    });
  }

  updateReviewBtn.addEventListener('click', openUpdateReleasePage);
  updateBannerReviewBtn.addEventListener('click', openUpdateReleasePage);

  // Diagnostics & Tools actions
  testCaptureBtn.addEventListener('click', async () => {
    if (!formLoaded || testCaptureBtn.disabled) return;
    testCaptureBtn.disabled = true;
    setToolsStatus('Starting test capture…', '');
    try {
      const out = await invoke('test_capture');
      if (disposed) return;
      if (out && out.status === 'copied') {
        setToolsStatus(`Test capture copied ${out.chars} characters.`, 'ok');
      } else if (out && out.status) {
        const reasonPart = out.reason ? ` (${out.reason})` : '';
        const tone = out.status === 'failed' || out.status === 'permission_denied' ? 'err' : 'warn';
        setToolsStatus(`Test capture outcome: ${out.status}${reasonPart}.`, tone);
      } else {
        setToolsStatus('Test capture finished.', 'ok');
      }
    } catch (error) {
      if (!disposed) {
        setToolsStatus(extractErrorMessage(error) || 'Test capture failed.', 'err');
      }
    } finally {
      testCaptureBtn.disabled = false;
    }
  });

  copyDiagnosticsBtn.addEventListener('click', async () => {
    if (!formLoaded || copyDiagnosticsBtn.disabled) return;
    copyDiagnosticsBtn.disabled = true;
    try {
      await invoke('copy_diagnostics');
      if (!disposed) {
        setToolsStatus('Copied privacy-safe diagnostics summary to clipboard.', 'ok');
      }
    } catch (error) {
      if (!disposed) {
        setToolsStatus(extractErrorMessage(error) || 'Could not copy diagnostics.', 'err');
      }
    } finally {
      copyDiagnosticsBtn.disabled = false;
    }
  });

  revealConfigDirBtn.addEventListener('click', async () => {
    if (!formLoaded || revealConfigDirBtn.disabled) return;
    revealConfigDirBtn.disabled = true;
    try {
      const openedPath = await invoke('reveal_config_dir');
      if (!disposed) {
        const suffix = typeof openedPath === 'string' && openedPath.trim()
          ? ` (${openedPath.trim()})`
          : '';
        setToolsStatus(`Opened configuration directory${suffix}.`, 'ok');
      }
    } catch (error) {
      if (!disposed) {
        setToolsStatus(extractErrorMessage(error) || 'Could not open configuration directory.', 'err');
      }
    } finally {
      revealConfigDirBtn.disabled = false;
    }
  });

  exportConfigBtn.addEventListener('click', async () => {
    if (!formLoaded || exportConfigBtn.disabled) return;
    exportConfigBtn.disabled = true;
    try {
      const res = await invoke('export_config');
      if (disposed) return;
      if (res === false || res === null || res === 'cancelled') {
        setToolsStatus('Config export cancelled.', '');
      } else {
        setToolsStatus('Exported configuration.', 'ok');
      }
    } catch (error) {
      if (!disposed) {
        setToolsStatus(extractErrorMessage(error) || 'Could not export configuration.', 'err');
      }
    } finally {
      exportConfigBtn.disabled = false;
    }
  });

  importConfigBtn.addEventListener('click', async () => {
    if (!formLoaded || importConfigBtn.disabled) return;
    importConfigBtn.disabled = true;
    try {
      const res = await invoke('import_config');
      if (disposed) return;
      if (res && typeof res === 'object' && res.config) {
        loadRequestId += 1;
        render(res);
        setToolsStatus('Imported configuration and applied settings.', 'ok');
      } else if (res === null || res === false) {
        setToolsStatus('Config import cancelled.', '');
      } else {
        refreshPassiveState();
        setToolsStatus('Imported configuration.', 'ok');
      }
    } catch (error) {
      if (!disposed) {
        setToolsStatus(extractErrorMessage(error) || 'Could not import configuration.', 'err');
      }
    } finally {
      importConfigBtn.disabled = false;
    }
  });

  resetSettingsBtn.addEventListener('click', () => {
    if (!formLoaded || saveInFlight) return;
    resetConfirmEl.hidden = false;
    resetConfirmCancelBtn.focus();
  });

  resetConfirmCancelBtn.addEventListener('click', () => {
    resetConfirmEl.hidden = true;
    resetSettingsBtn.focus();
  });

  resetConfirmApplyBtn.addEventListener('click', async () => {
    if (!formLoaded || saveInFlight) return;
    resetConfirmApplyBtn.disabled = true;
    resetConfirmCancelBtn.disabled = true;
    try {
      const view = await invoke('reset_settings');
      if (disposed) return;
      resetConfirmEl.hidden = true;
      if (view && typeof view === 'object' && view.config) {
        loadRequestId += 1;
        render(view);
      }
      setToolsStatus('Settings reset to defaults.', 'ok');
      status.className = 'ok';
      status.textContent = '✓ Settings reset to defaults.';
    } catch (error) {
      if (!disposed) {
        setToolsStatus(extractErrorMessage(error) || 'Could not reset settings.', 'err');
      }
    } finally {
      resetConfirmApplyBtn.disabled = false;
      resetConfirmCancelBtn.disabled = false;
    }
  });

  async function saveSettings(options) {
    const focusSaveButton = !options || options.focusSaveButton !== false;
    if (!formLoaded || saveInFlight) return false;
    stopRecording(false);
    saveInFlight = true;
    saveButton.disabled = true;
    syncUnsavedConfirmButtons();
    status.className = '';
    status.textContent = 'Saving…';

    try {
      const view = await invoke('save_settings', {
        config: buildConfigPayload(),
      });
      if (disposed) return false;
      loadRequestId += 1;
      render(view);
      applySettingsStatusLine(view, true);
      return true;
    } catch (error) {
      const message = extractErrorMessage(error);
      status.className = 'err';
      status.textContent = `${message || 'Could not save settings.'} Your changes have not been saved.`;
      return false;
    } finally {
      saveInFlight = false;
      saveButton.disabled = !formLoaded;
      syncUnsavedConfirmButtons();
      if (formLoaded && focusSaveButton) saveButton.focus();
    }
  }

  unsavedConfirmSaveBtn.addEventListener('click', async () => {
    if (saveInFlight) return;
    const action = pendingUnsavedAction;
    if (!action) return;
    const saved = await saveSettings({ focusSaveButton: false });
    if (disposed) return;
    if (!saved) {
      hideUnsavedConfirm(true);
      if (
        formLoaded &&
        (!document.activeElement || document.activeElement === document.body)
      ) {
        saveButton.focus();
      }
      return;
    }
    hideUnsavedConfirm(false);
    if (action.mode === 'close') {
      closeSettingsWindow();
    } else if (action.mode === 'install') {
      performInstallUpdate();
    }
  });

  unsavedConfirmDiscardBtn.addEventListener('click', () => {
    if (saveInFlight) return;
    const action = pendingUnsavedAction;
    if (!action) return;
    hideUnsavedConfirm(false);
    if (action.mode === 'close') {
      closeSettingsWindow();
    } else if (action.mode === 'install') {
      performInstallUpdate();
    }
  });

  unsavedConfirmCancelBtn.addEventListener('click', () => {
    if (saveInFlight) return;
    hideUnsavedConfirm(true);
  });

  form.addEventListener('submit', event => {
    event.preventDefault();
    hideUnsavedConfirm(false);
    saveSettings({ focusSaveButton: true });
  });
}

if (section === 'selftest') {
  const captureBtn = document.getElementById('test-capture');
  const testStatus = document.getElementById('test-status');

  captureBtn.addEventListener('click', async () => {
    if (captureBtn.disabled) return;
    captureBtn.disabled = true;
    testStatus.className = '';
    testStatus.textContent = 'Capturing sample region…';
    try {
      const out = await invoke('selftest_capture');
      if (out && out.status === 'copied') {
        testStatus.className = 'ok';
        testStatus.textContent = `copied; ${out.chars} characters. Verify clipboard contains only the selected synthetic text.`;
      } else {
        const outcomeStatus = (out && out.status) || 'unknown';
        const reasonPart = out && out.reason ? ` (${out.reason})` : '';
        testStatus.className = outcomeStatus === 'failed' || outcomeStatus === 'permission_denied' ? 'err' : 'warn';
        testStatus.textContent = `Outcome: ${outcomeStatus}${reasonPart}.`;
      }
    } catch (error) {
      testStatus.className = 'err';
      const msg = extractErrorMessage(error);
      testStatus.textContent = msg || 'Selftest failed.';
    } finally {
      captureBtn.disabled = false;
    }
  });
}
