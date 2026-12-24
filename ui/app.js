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

  const sub = listenEvent('progress-text', event => {
    if (disposed || !event) return;
    if (typeof event.payload === 'string' && event.payload.trim()) {
      receivedProgressEvent = true;
      setPillText(event.payload);
    }
  });
  if (sub) {
    sub.then(fn => {
      if (disposed) {
        if (typeof fn === 'function') fn();
      } else {
        unlistenProgress = fn;
      }
    }).catch(() => {});
  }

  invoke('progress_message')
    .then(text => {
      if (!disposed && !receivedProgressEvent) {
        setPillText(text);
      }
    })
    .catch(() => {});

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
  const saveButton = document.getElementById('save-button');
  const dirtyIndicator = document.getElementById('dirty-indicator');
  const updateStatusLine = document.getElementById('update-status');
  const updateCheckBtn = document.getElementById('update-check');
  const updateInstallBtn = document.getElementById('update-install');
  const updateReviewBtn = document.getElementById('update-review');
  const diagPermissionAction = document.getElementById('diag-permission-action');
  const openScreenRecordingBtn = document.getElementById('open-screen-recording');

  let currentVersion = '';
  let shippedEngine = '';
  let currentPlatform = '';
  let installedLanguages = [];
  let selectedSecondary = new Set();
  let formLoaded = false;
  let saveInFlight = false;
  let savedSnapshot = null;

  let disposed = false;
  let loadRequestId = 0;
  let updateEventSeq = 0;
  let diagEventSeq = 0;
  let lastUpdateState = null;
  let manualCheckInFlight = false;
  let installPending = false;
  let lastActionWasInstall = false;
  let unlistenUpdate = null;
  let unlistenDiagnostics = null;
  let fallbackTimer = null;

  function isMacPlatform() {
    return currentPlatform === 'macos' || shippedEngine === 'macVision';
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
          return mac ? 'Cmd' : 'Super';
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

  function updateDirtyState() {
    if (!formLoaded || savedSnapshot === null) {
      dirtyIndicator.hidden = true;
      saveButton.textContent = 'Save settings';
      return;
    }
    const dirty = captureFormSnapshot() !== savedSnapshot;
    dirtyIndicator.hidden = !dirty;
    saveButton.textContent = dirty ? 'Save settings •' : 'Save settings';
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
      closeSettingsWindow();
    }
  });

  function isUpdateBusy(u) {
    return Boolean(u && (u.state === 'checking' || u.state === 'downloading' || u.state === 'installing'));
  }

  function syncUpdateButtons() {
    const busy = isUpdateBusy(lastUpdateState) || manualCheckInFlight || installPending;
    updateCheckBtn.disabled = !formLoaded || busy;
    updateInstallBtn.disabled = !formLoaded || busy;
  }

  // Render ONLY the update region from a settings view or update-state event:
  // never writes to form inputs, save-status, focus, or selection.
  function renderUpdateRegion(update, version) {
    const u = update || {};
    lastUpdateState = u;
    const v = version || currentVersion;
    const last = u.last_checked ? `Last successful check: ${u.last_checked}.` : 'Last successful check: Never.';

    if (u.state === 'checking') {
      updateStatusLine.textContent = 'Checking for updates…';
    } else if (u.state === 'downloading') {
      lastActionWasInstall = true;
      const pct = typeof u.percent === 'number' ? ` ${u.percent}%` : '';
      updateStatusLine.textContent = `Downloading ClipOCR v${u.latest}…${pct}`;
    } else if (u.state === 'installing') {
      lastActionWasInstall = true;
      updateStatusLine.textContent = `Installing ClipOCR v${u.latest} and restarting…`;
    } else if (u.state === 'up_to_date') {
      if (!installPending) lastActionWasInstall = false;
      updateStatusLine.textContent = `ClipOCR v${v} is up to date. Last checked: ${u.last_checked || 'Never'}.`;
    } else if (u.state === 'available') {
      if (!installPending) lastActionWasInstall = false;
      updateStatusLine.textContent = `ClipOCR v${u.latest} is available. Installed: v${v}.`;
    } else if (u.state === 'failed') {
      const reason = u.reason || 'Update service unavailable';
      const isInstallFailure =
        u.phase === 'install' ||
        (reason.startsWith('Update ') && reason !== 'Update service unavailable') ||
        (lastActionWasInstall && reason === 'Update service unavailable');
      updateStatusLine.textContent = isInstallFailure
        ? `Could not install update: ${reason}. ${last}`
        : `Could not check for updates: ${reason}. ${last}`;
    } else {
      updateStatusLine.textContent = 'No update check has been made yet.';
    }

    const canInstall = Boolean(u.can_install);
    const available = u.state === 'available';
    const hasNotes = typeof u.notes_url === 'string' && u.notes_url.trim().length > 0;

    updateInstallBtn.hidden = !(available && canInstall);
    updateReviewBtn.hidden = !hasNotes;
    updateReviewBtn.textContent = canInstall ? 'Release notes…' : 'Review update…';
    syncUpdateButtons();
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
    const available = Array.isArray(view.available_engines) && view.available_engines.length > 0
      ? view.available_engines.filter(Boolean)
      : (view.shipped_engine ? [view.shipped_engine] : (configured ? [configured] : []));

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
    currentPlatform = typeof view.platform === 'string' ? view.platform : '';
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
    minConfidenceOutput.textContent = formatConfidenceDisplay(confFixed);
    syncEngineDependentRows();

    collapseCheckbox.checked = Boolean(view.config.collapse_line_breaks);
    loginCheckbox.checked = Boolean(view.config.launch_at_login);
    updatesAutoCheckbox.checked = Boolean(view.config.update_checks);

    formLoaded = true;
    setFormInteractive(true);

    renderUpdateRegion(view.update, view.version);
    renderDiagnostics(view.diagnostics);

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

  // Initial settings load with monotonic request ID guard.
  const initialReqId = ++loadRequestId;
  invoke('load_settings')
    .then(view => {
      if (disposed || initialReqId !== loadRequestId) return;
      render(view);
    })
    .catch(error => {
      if (disposed || initialReqId !== loadRequestId) return;
      formLoaded = false;
      setFormInteractive(false);
      const msg = extractErrorMessage(error);
      status.className = 'err';
      status.textContent = msg ? `Settings unavailable: ${msg}` : 'Settings unavailable.';
    });

  function refreshPassiveState() {
    if (disposed || !formLoaded) return;
    const reqId = ++loadRequestId;
    const updateSeqAtStart = updateEventSeq;
    const diagSeqAtStart = diagEventSeq;
    invoke('load_settings')
      .then(view => {
        if (disposed || reqId !== loadRequestId) return;
        currentVersion = view.version || currentVersion;
        if (updateEventSeq === updateSeqAtStart) {
          renderUpdateRegion(view.update, view.version);
        }
        if (diagEventSeq === diagSeqAtStart) {
          renderDiagnostics(view.diagnostics);
        }
      })
      .catch(() => {});
  }

  const updateSub = listenEvent('update-state', event => {
    if (disposed || !event || !event.payload) return;
    if (fallbackTimer !== null) {
      window.clearTimeout(fallbackTimer);
      fallbackTimer = null;
    }
    updateEventSeq += 1;
    renderUpdateRegion(event.payload, currentVersion);
  });
  if (updateSub) {
    updateSub.then(fn => {
      if (disposed) {
        if (typeof fn === 'function') fn();
      } else {
        unlistenUpdate = fn;
      }
    }).catch(() => {});
  }

  const diagSub = listenEvent('diagnostics-updated', event => {
    if (disposed || !event || !event.payload) return;
    diagEventSeq += 1;
    renderDiagnostics(event.payload);
  });
  if (diagSub) {
    diagSub.then(fn => {
      if (disposed) {
        if (typeof fn === 'function') fn();
      } else {
        unlistenDiagnostics = fn;
      }
    }).catch(() => {});
  }

  window.addEventListener('focus', refreshPassiveState);
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden) refreshPassiveState();
  });

  function cleanupSettings() {
    disposed = true;
    stopRecording(true);
    if (fallbackTimer !== null) {
      window.clearTimeout(fallbackTimer);
      fallbackTimer = null;
    }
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

  updateCheckBtn.addEventListener('click', () => {
    if (manualCheckInFlight || installPending || !formLoaded) return;
    manualCheckInFlight = true;
    lastActionWasInstall = false;
    syncUpdateButtons();
    const seqBefore = updateEventSeq;
    // Set optimistic pending text BEFORE invoke so any synchronously emitted
    // update-state event (e.g. throttled, deferred, or fast-failed) wins.
    updateStatusLine.textContent = 'Checking for updates…';

    invoke('request_update_check')
      .then(() => {
        if (disposed) return;
        if (updateEventSeq === seqBefore) {
          if (fallbackTimer !== null) window.clearTimeout(fallbackTimer);
          fallbackTimer = window.setTimeout(() => {
            fallbackTimer = null;
            refreshPassiveState();
          }, updateSub ? 1500 : 3000);
        }
      })
      .catch(error => {
        if (disposed) return;
        if (updateEventSeq === seqBefore) {
          const msg = extractErrorMessage(error);
          updateStatusLine.textContent = msg || 'Check could not be started.';
        }
      })
      .finally(() => {
        manualCheckInFlight = false;
        if (disposed) return;
        syncUpdateButtons();
      });
  });

  updateInstallBtn.addEventListener('click', async () => {
    if (installPending || manualCheckInFlight || !formLoaded) return;
    installPending = true;
    lastActionWasInstall = true;
    syncUpdateButtons();
    let installError = '';

    try {
      await invoke('install_update');
    } catch (error) {
      installError = extractErrorMessage(error);
    } finally {
      installPending = false;
      if (!disposed) {
        const reqId = ++loadRequestId;
        const updateSeqAtStart = updateEventSeq;
        const diagSeqAtStart = diagEventSeq;
        try {
          const view = await invoke('load_settings');
          if (!disposed && reqId === loadRequestId) {
            currentVersion = view.version || currentVersion;
            if (updateEventSeq === updateSeqAtStart) {
              renderUpdateRegion(view.update, view.version);
            } else {
              syncUpdateButtons();
            }
            if (diagEventSeq === diagSeqAtStart) {
              renderDiagnostics(view.diagnostics);
            }
            if (installError && (!view.update || view.update.state !== 'failed')) {
              updateStatusLine.textContent = `Could not install update: ${installError}.`;
            }
          } else if (!disposed) {
            syncUpdateButtons();
          }
        } catch (_) {
          if (!disposed) {
            syncUpdateButtons();
            if (installError) {
              updateStatusLine.textContent = `Could not install update: ${installError}.`;
            }
          }
        }
      }
    }
  });

  updateReviewBtn.addEventListener('click', () => {
    invoke('open_update_page').catch(error => {
      const msg = extractErrorMessage(error);
      updateStatusLine.textContent = msg || 'Update link unavailable.';
    });
  });

  form.addEventListener('submit', async event => {
    event.preventDefault();
    if (!formLoaded || saveInFlight) return;
    stopRecording(false);
    saveInFlight = true;
    saveButton.disabled = true;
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
      if (disposed) return;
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
    } catch (error) {
      // Surface the real reason only — no internal ids or window URL.
      // The user's edits stay in the form untouched.
      const message = extractErrorMessage(error);
      status.className = 'err';
      status.textContent = `${message || 'Could not save settings.'} Your changes have not been saved.`;
    } finally {
      saveInFlight = false;
      saveButton.disabled = !formLoaded;
      if (formLoaded) saveButton.focus();
    }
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
