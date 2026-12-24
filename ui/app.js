'use strict';

const invoke = (cmd, args) => window.__TAURI__.core.invoke(cmd, args);
const listenEvent = (name, handler) => {
  if (window.__TAURI__ && window.__TAURI__.event && typeof window.__TAURI__.event.listen === 'function') {
    return window.__TAURI__.event.listen(name, handler);
  }
  return null;
};

function extractErrorMessage(error) {
  const raw = typeof error === 'string'
    ? error
    : (error && (error.message || error.error)) || '';
  return typeof raw === 'string' ? raw.trim() : '';
}

const section = location.hash.slice(1);
const allowed = ['settings', 'progress', 'selftest'];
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

if (section === 'settings') {
  const DEFAULT_HOTKEY = 'CmdOrCtrl+Alt+X';
  const ENGINE_LABELS = {
    macVision: 'Apple Vision (on-device)',
    Tesseract: 'Tesseract (on-device)',
    WinRT: 'Windows OCR (on-device)',
  };

  const status = document.getElementById('status');
  const form = document.getElementById('form');
  const settingsHeading = document.getElementById('settings-heading');
  const fieldsEl = document.getElementById('settings-fields');
  const hotkeyInput = document.getElementById('hotkey');
  const hotkeyPreview = document.getElementById('hotkey-preview');
  const recordButton = document.getElementById('hotkey-record');
  const engineLabel = document.getElementById('engine-label');
  const engineSelect = document.getElementById('engine');
  const engineReadonly = document.getElementById('engine-readonly');
  const languageSelect = document.getElementById('language');
  const secondaryRow = document.getElementById('secondary-languages-row');
  const secondaryList = document.getElementById('secondary-languages');
  const secondaryChips = document.getElementById('secondary-languages-chips');
  const secondarySummary = document.getElementById('secondary-languages-summary');
  const secondaryHint = document.getElementById('secondary-languages-hint');
  const minConfidenceRow = document.getElementById('min-confidence-row');
  const minConfidenceInput = document.getElementById('min-confidence');
  const minConfidenceOutput = document.getElementById('min-confidence-value');
  const collapseCheckbox = document.getElementById('collapse');
  const loginCheckbox = document.getElementById('login');
  const updatesAutoCheckbox = document.getElementById('updates-auto');
  const updatesDisclosure = document.getElementById('updates-disclosure');
  const saveButton = document.getElementById('save-button');
  const dirtyIndicator = document.getElementById('dirty-indicator');
  const unsavedConfirmEl = document.getElementById('unsaved-confirm');
  const unsavedConfirmText = document.getElementById('unsaved-confirm-text');
  const unsavedConfirmSaveBtn = document.getElementById('unsaved-confirm-save');
  const unsavedConfirmDiscardBtn = document.getElementById('unsaved-confirm-discard');
  const unsavedConfirmCancelBtn = document.getElementById('unsaved-confirm-cancel');
  const updateBanner = document.getElementById('update-banner');
  const updateBannerTitle = document.getElementById('update-banner-title');
  const updateBannerDate = document.getElementById('update-banner-date');
  const updateBannerNotes = document.getElementById('update-banner-notes');
  const updateBannerFallback = document.getElementById('update-banner-fallback');
  const updateBannerDismiss = document.getElementById('update-banner-dismiss');
  const updateBannerInstallBtn = document.getElementById('update-banner-install');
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
  const updateReviewBtn = document.getElementById('update-review');
  const diagPermissionAction = document.getElementById('diag-permission-action');
  const openScreenRecordingBtn = document.getElementById('open-screen-recording');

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
  let installedLanguages = [];
  let selectedSecondary = new Set();
  let formLoaded = false;
  let saveInFlight = false;
  let savedSnapshot = null;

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
  let pendingUnsavedAction = null;
  let unlistenUpdate = null;
  let unlistenDiagnostics = null;
  let fallbackTimer = null;
  let fallbackPollCount = 0;

  function isMacPlatform() {
    return shippedEngine === 'macVision';
  }

  function isWindowsPlatform() {
    return shippedEngine === 'WinRT';
  }

  function getActiveEngine() {
    return engineSelect.value || shippedEngine || '';
  }

  function isWinRtEngine() {
    return getActiveEngine().toLowerCase() === 'winrt';
  }

  function setFormInteractive(enabled) {
    fieldsEl.disabled = !enabled;
    saveButton.disabled = !enabled || saveInFlight;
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

  function updateHotkeyPreview() {
    const raw = hotkeyInput.value.trim();
    if (!raw) {
      hotkeyPreview.textContent = `Default on this device: ${formatHotkeyForPlatform(DEFAULT_HOTKEY)}`;
    } else {
      hotkeyPreview.textContent = `On this device: ${formatHotkeyForPlatform(raw)}`;
    }
  }

  function getSelectedSecondaryList() {
    if (isWinRtEngine()) return [];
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

  function captureFormSnapshot() {
    return JSON.stringify({
      hotkey: hotkeyInput.value.trim(),
      engine: getActiveEngine(),
      language: languageSelect.value,
      secondary_languages: getSelectedSecondaryList(),
      min_confidence: formatConfidenceNumber(minConfidenceInput.value),
      collapse_line_breaks: collapseCheckbox.checked,
      launch_at_login: loginCheckbox.checked,
      update_checks: updatesAutoCheckbox.checked,
    });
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
      secondarySummary.textContent = getActiveEngine() === 'macVision' ? 'Automatic' : 'None';
      return;
    }

    secondarySummary.textContent = `${active.length} selected`;
    secondaryChips.hidden = false;
    const chipNodes = active.map(lang => {
      const chip = document.createElement('span');
      chip.className = 'chip';

      const text = document.createElement('span');
      text.textContent = installedLanguages.includes(lang) ? lang : `${lang} (not installed)`;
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

    const items = allOptions.map(lang => {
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
      text.textContent = isInstalled ? lang : `${lang} (not installed)`;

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
    minConfidenceRow.hidden = activeEngine !== 'macVision';
    secondaryRow.hidden = isWinRtEngine();
    if (activeEngine === 'macVision') {
      secondaryHint.textContent = 'Optional fallback languages. Leave empty to let Apple Vision automatically detect languages on macOS 13+.';
    } else {
      secondaryHint.textContent = 'Optional fallback languages tried alongside the primary language.';
    }
    renderSecondaryChipsAndSummary();
  }

  minConfidenceInput.addEventListener('input', () => {
    minConfidenceOutput.textContent = formatConfidenceDisplay(minConfidenceInput.value);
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

  hotkeyInput.addEventListener('input', () => {
    updateHotkeyPreview();
    updateDirtyState();
  });

  collapseCheckbox.addEventListener('change', updateDirtyState);
  loginCheckbox.addEventListener('change', updateDirtyState);
  updatesAutoCheckbox.addEventListener('change', updateDirtyState);

  // Interactive shortcut recorder: keeps `#hotkey` directly editable while
  // letting users press a key combination to populate Tauri's accelerator form.
  let recordingShortcut = false;
  let shortcutBeforeRecord = '';
  let suppressBlurCancel = false;

  // Keys supported by global-hotkey 0.8 `parse_key`, mapped strictly from
  // physical `event.code` so numpad and non-US keyboard layouts never emit
  // unparseable tokens.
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
    if (!recordingShortcut) return;
    recordingShortcut = false;
    recordButton.setAttribute('aria-pressed', 'false');
    recordButton.textContent = 'Record shortcut';
    if (restorePrevious) {
      hotkeyInput.value = shortcutBeforeRecord;
      updateHotkeyPreview();
      updateDirtyState();
    }
  }

  recordButton.addEventListener('pointerdown', () => {
    if (recordingShortcut) {
      suppressBlurCancel = true;
    }
  });

  recordButton.addEventListener('click', () => {
    suppressBlurCancel = false;
    if (recordingShortcut) {
      stopRecording(true);
      status.className = '';
      status.textContent = 'Shortcut recording cancelled.';
      return;
    }
    shortcutBeforeRecord = hotkeyInput.value;
    recordingShortcut = true;
    recordButton.setAttribute('aria-pressed', 'true');
    recordButton.textContent = 'Press keys… (Esc)';
    status.className = '';
    status.textContent = 'Press keys… (Esc to cancel, Backspace to reset to default)';
    hotkeyInput.focus();
  });

  hotkeyInput.addEventListener('blur', event => {
    if (!recordingShortcut) return;
    if (suppressBlurCancel || event.relatedTarget === recordButton) {
      suppressBlurCancel = false;
      return;
    }
    stopRecording(true);
  });

  document.addEventListener('pointerdown', event => {
    if (!recordingShortcut) return;
    const target = event.target;
    if (recordButton.contains(target)) return;
    // Clicking anywhere outside the record button (including other controls or
    // clicking `#hotkey` to type manually) cleanly exits recording mode.
    stopRecording(true);
  }, true);

  window.addEventListener('keydown', event => {
    if (!recordingShortcut) return;

    // Never trap keyboard navigation: Tab and Shift+Tab cancel recording and
    // let focus move normally.
    if (event.key === 'Tab' && !event.ctrlKey && !event.metaKey && !event.altKey) {
      stopRecording(true);
      return;
    }

    event.preventDefault();
    event.stopImmediatePropagation();

    const isModifierOnly = ['Control', 'Shift', 'Alt', 'Meta', 'OS'].includes(event.key);
    if (isModifierOnly) return;

    const hasMod = event.metaKey || event.ctrlKey || event.altKey || event.shiftKey;
    if (!hasMod && event.key === 'Escape') {
      stopRecording(true);
      status.className = '';
      status.textContent = 'Shortcut recording cancelled.';
      return;
    }
    if (!hasMod && (event.key === 'Backspace' || event.key === 'Delete')) {
      hotkeyInput.value = DEFAULT_HOTKEY;
      stopRecording(false);
      updateHotkeyPreview();
      updateDirtyState();
      status.className = '';
      status.textContent = 'Shortcut reset to default — click Save settings to apply.';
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

    hotkeyInput.value = parts.join('+');
    stopRecording(false);
    updateHotkeyPreview();
    updateDirtyState();
    status.className = '';
    status.textContent = 'Shortcut captured — click Save settings to apply.';
  }, true);

  window.addEventListener('blur', () => stopRecording(true));

  function closeSettingsWindow() {
    const tauriWin = window.__TAURI__ && window.__TAURI__.window;
    if (tauriWin && typeof tauriWin.getCurrentWindow === 'function') {
      try {
        const current = tauriWin.getCurrentWindow();
        if (current && typeof current.close === 'function') {
          current.close().catch(() => window.close());
          return;
        }
      } catch (_) {}
    }
    window.close();
  }

  // Global keyboard shortcuts when not recording a shortcut:
  // Cmd/Ctrl+S to save; Esc to close window.
  window.addEventListener('keydown', event => {
    if (recordingShortcut || event.defaultPrevented) return;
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
      if (pendingUnsavedAction) {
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
    const busy = isUpdateBusy(lastUpdateState) || manualCheckInFlight || installPending || cancelInFlight;
    updateCheckBtn.disabled = !formLoaded || busy;
    updateInstallBtn.disabled = !formLoaded || busy;
    updateBannerInstallBtn.disabled = !formLoaded || busy;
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
      setUpdateStatusText(`ClipOCR v${u.latest} is available (installed: v${v}).${queuedPart}`, 'warn');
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

    // Visual progress bar + bytes readout lives OUTSIDE the aria-live status node.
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

    // Release metadata & notes preview inside #updates (strictly textContent).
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

    updateReviewBtn.hidden = !hasNotesUrl;
    updateReviewBtn.textContent = reviewLabel;

    if (updateLiveEl) {
      updateLiveEl.setAttribute('aria-busy', isUpdateBusy(u) ? 'true' : 'false');
    }

    // Top-of-Settings update banner (dismissible per version for the session).
    const showBanner = Boolean(u.latest) &&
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

    const errLabel = document.getElementById('diag-hotkey-error-label');
    const errValue = document.getElementById('diag-hotkey-error');
    const hasErr = typeof diag.hotkey_error === 'string' && diag.hotkey_error.trim().length > 0;
    errLabel.hidden = !hasErr;
    errValue.hidden = !hasErr;
    errValue.textContent = hasErr ? diag.hotkey_error : '';
    errValue.className = hasErr ? 'diag-warn' : '';

    const permissionMissing = typeof diag.permission_granted === 'boolean'
      ? !diag.permission_granted
      : diag.last_status === 'permission_denied';
    diagPermissionAction.hidden = !(isMacPlatform() && permissionMissing);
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
      option.textContent = language;
      return option;
    });

    if (configuredLanguage && !languages.includes(configuredLanguage)) {
      const missing = document.createElement('option');
      missing.value = configuredLanguage;
      missing.textContent = `${configuredLanguage} (not installed)`;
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

  // Full render — ONLY at load and after a successful save (the drafts
  // have just become the persisted values at that point).
  function render(view) {
    currentVersion = view.version || '';
    shippedEngine = view.shipped_engine || view.config.engine || '';
    installedLanguages = Array.isArray(view.languages) ? view.languages.slice() : [];

    document.getElementById('version').textContent = view.version ? `v${view.version}` : '';
    hotkeyInput.value = view.config.hotkey || '';
    hotkeyInput.placeholder = view.hotkey_display || formatHotkeyForPlatform(DEFAULT_HOTKEY);
    updateHotkeyPreview();

    renderEngineControl(view);
    renderLanguageSelect(installedLanguages, view.config.language || '');

    selectedSecondary = new Set(
      Array.isArray(view.config.secondary_languages)
        ? view.config.secondary_languages.filter(lang => lang && lang !== languageSelect.value)
        : []
    );
    renderSecondaryLanguageList();

    const confFixed = formatConfidenceNumber(
      typeof view.config.min_confidence === 'number' ? view.config.min_confidence : 0.5
    );
    minConfidenceInput.value = confFixed;
    minConfidenceOutput.textContent = formatConfidenceDisplay(minConfidenceInput.value);
    syncEngineDependentRows();

    collapseCheckbox.checked = Boolean(view.config.collapse_line_breaks);
    loginCheckbox.checked = Boolean(view.config.launch_at_login);
    updatesAutoCheckbox.checked = Boolean(view.config.update_checks);

    formLoaded = true;
    setFormInteractive(true);

    // Apply update state monotonically by backend seq so save/load never
    // regresses past a newer push event.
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

    if (view.warning) {
      status.className = 'err';
      status.textContent = view.warning;
    } else if (!view.hotkey_active) {
      status.className = 'warn';
      status.textContent = 'Shortcut INACTIVE — use tray Capture or choose a different shortcut.';
    } else {
      status.className = '';
      status.textContent = 'Shortcut active.';
    }
  }

  function refreshPassiveState() {
    if (disposed || !formLoaded) return;
    const reqId = ++loadRequestId;
    const diagSeqAtStart = diagEventSeq;
    invoke('load_settings')
      .then(view => {
        if (disposed || reqId !== loadRequestId) return;
        currentVersion = view.version || currentVersion;
        applyUpdateView(view.update, view.version);
        if (diagEventSeq === diagSeqAtStart) {
          renderDiagnostics(view.diagnostics);
        }
      })
      .catch(() => {});
  }

  async function initSettings() {
    // Register event listeners BEFORE initial load_settings so no update-state
    // or diagnostics-updated push events are missed in the startup gap.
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
  }
  window.addEventListener('beforeunload', cleanupSettings);
  window.addEventListener('pagehide', cleanupSettings);

  openScreenRecordingBtn.addEventListener('click', () => {
    openScreenRecordingBtn.disabled = true;
    invoke('open_screen_recording_settings')
      .catch(error => {
        const msg = extractErrorMessage(error);
        status.className = 'err';
        status.textContent = msg || 'Could not open Screen Recording settings.';
      })
      .finally(() => {
        openScreenRecordingBtn.disabled = false;
      });
  });

  updateBannerDismiss.addEventListener('click', () => {
    if (lastUpdateState && lastUpdateState.latest) {
      dismissedBannerVersion = lastUpdateState.latest;
    }
    hideElementSafely(updateBanner, settingsHeading);
  });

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
          // Always surface install_update rejection unconditionally, even if
          // a focus event from the closing native dialog triggered a passive
          // load_settings refresh and incremented loadRequestId.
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

  async function saveSettings(options) {
    const focusSaveButton = !options || options.focusSaveButton !== false;
    if (!formLoaded || saveInFlight) return false;
    stopRecording(false);
    saveInFlight = true;
    saveButton.disabled = true;
    syncUnsavedConfirmButtons();
    status.className = '';
    status.textContent = 'Saving…';

    const primaryLanguage = languageSelect.value;
    const secondaryLanguages = getSelectedSecondaryList();
    const minConfidence = Number(formatConfidenceNumber(minConfidenceInput.value));

    try {
      const view = await invoke('save_settings', {
        config: {
          hotkey: hotkeyInput.value,
          engine: getActiveEngine(),
          language: primaryLanguage,
          secondary_languages: secondaryLanguages,
          min_confidence: minConfidence,
          collapse_line_breaks: collapseCheckbox.checked,
          launch_at_login: loginCheckbox.checked,
          update_checks: updatesAutoCheckbox.checked,
        },
      });
      if (disposed) return false;
      // Advance loadRequestId so any passive refresh started before save
      // completed cannot overwrite the newly saved state.
      loadRequestId += 1;
      render(view);
      if (view.warning) {
        status.className = 'warn';
        status.textContent = `Settings saved with warning: ${view.warning}`;
      } else if (!view.hotkey_active) {
        status.className = 'warn';
        status.textContent = 'Settings saved, but shortcut is INACTIVE — use tray Capture or choose a different shortcut.';
      } else {
        status.className = 'ok';
        status.textContent = '✓ Settings saved.';
      }
      return true;
    } catch (error) {
      // Surface the real reason only — no internal ids or window URL.
      // The user's edits stay in the form untouched.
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
