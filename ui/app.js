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
window.addEventListener('error', event => {
  const s = document.getElementById('status');
  if (s) s.textContent = `JS error: ${event.message}`;
});
const section = location.hash.slice(1);
const allowed = ['settings', 'progress', 'selftest'];
if (allowed.includes(section)) document.getElementById(section).hidden = false;
if (section === 'progress') {
  document.body.classList.add('pill');
  const pill = document.getElementById('progress');
  const setPillText = text => {
    if (typeof text === 'string' && text.trim()) pill.textContent = text;
  };
  invoke('progress_message').then(setPillText).catch(() => {});
  let unlistenProgress = null;
  const sub = listenEvent('progress-text', event => {
    if (event) setPillText(event.payload);
  });
  if (sub) sub.then(fn => { unlistenProgress = fn; }).catch(() => {});
  const cleanupProgress = () => {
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
  const hotkeyInput = document.getElementById('hotkey');
  const recordButton = document.getElementById('hotkey-record');
  const engineSelect = document.getElementById('engine');
  const languageSelect = document.getElementById('language');
  const secondarySelect = document.getElementById('secondary-languages');
  const minConfidenceRow = document.getElementById('min-confidence-row');
  const minConfidenceInput = document.getElementById('min-confidence');
  const minConfidenceOutput = document.getElementById('min-confidence-value');
  const saveButton = () => form.querySelector('button[type=submit]');

  let currentVersion = '';
  let shippedEngine = '';

  function formatConfidence(value) {
    const n = Number(value);
    const clamped = Number.isFinite(n) ? Math.min(1, Math.max(0, n)) : 0.5;
    return clamped.toFixed(2);
  }

  function syncConfidenceVisibility() {
    const activeEngine = engineSelect.value || shippedEngine;
    minConfidenceRow.hidden = activeEngine !== 'macVision';
  }

  minConfidenceInput.addEventListener('input', () => {
    minConfidenceOutput.textContent = formatConfidence(minConfidenceInput.value);
  });
  engineSelect.addEventListener('change', syncConfidenceVisibility);

  // Interactive shortcut recorder: keeps `#hotkey` directly editable while
  // letting users press a key combination to populate Tauri's accelerator form.
  let recordingShortcut = false;
  let shortcutBeforeRecord = '';

  function formatRecordedKey(event) {
    const code = event.code || '';
    if (/^Key[A-Z]$/.test(code)) return code.slice(3);
    if (/^Digit[0-9]$/.test(code)) return code.slice(5);
    if (/^F([1-9]|1[0-9]|2[0-4])$/.test(code)) return code;
    const named = {
      Space: 'Space', Tab: 'Tab', Enter: 'Enter',
      Minus: '-', Equal: '=', BracketLeft: '[', BracketRight: ']',
      Backslash: '\\', Semicolon: ';', Quote: "'", Comma: ',',
      Period: '.', Slash: '/', Backquote: '`',
      ArrowUp: 'Up', ArrowDown: 'Down', ArrowLeft: 'Left', ArrowRight: 'Right',
      Home: 'Home', End: 'End', PageUp: 'PageUp', PageDown: 'PageDown', Insert: 'Insert',
    };
    if (named[code]) return named[code];
    if (typeof event.key === 'string' && event.key.length === 1 && !/\s/.test(event.key)) {
      return event.key.toUpperCase();
    }
    return null;
  }

  function stopRecording(restorePrevious) {
    if (!recordingShortcut) return;
    recordingShortcut = false;
    recordButton.setAttribute('aria-pressed', 'false');
    recordButton.textContent = 'Record shortcut';
    if (restorePrevious) hotkeyInput.value = shortcutBeforeRecord;
  }

  recordButton.addEventListener('click', () => {
    if (recordingShortcut) {
      stopRecording(true);
      return;
    }
    shortcutBeforeRecord = hotkeyInput.value;
    recordingShortcut = true;
    recordButton.setAttribute('aria-pressed', 'true');
    recordButton.textContent = 'Press keys… (Esc)';
    hotkeyInput.focus();
  });

  window.addEventListener('keydown', event => {
    if (!recordingShortcut) return;
    event.preventDefault();
    event.stopPropagation();
    const isModifierOnly = ['Control', 'Shift', 'Alt', 'Meta'].includes(event.key);
    if (isModifierOnly) return;
    const hasMod = event.metaKey || event.ctrlKey || event.altKey || event.shiftKey;
    if (!hasMod && event.key === 'Escape') {
      stopRecording(true);
      return;
    }
    if (!hasMod && (event.key === 'Backspace' || event.key === 'Delete')) {
      hotkeyInput.value = DEFAULT_HOTKEY;
      stopRecording(false);
      return;
    }
    if (!hasMod) {
      status.className = 'err';
      status.textContent = 'Include at least one modifier key (Cmd/Ctrl, Alt, or Shift).';
      return;
    }
    const keyToken = formatRecordedKey(event);
    if (!keyToken) return;
    const parts = [];
    if (event.metaKey || event.ctrlKey) parts.push('CmdOrCtrl');
    if (event.altKey) parts.push('Alt');
    if (event.shiftKey) parts.push('Shift');
    parts.push(keyToken);
    hotkeyInput.value = parts.join('+');
    status.className = '';
    status.textContent = 'Shortcut captured — click Save settings to apply.';
    stopRecording(false);
  }, true);

  window.addEventListener('blur', () => stopRecording(true));

  // Render ONLY the update region from a settings view or update-state event:
  // the read-only status line (result of the last ACTUAL check — never a
  // projection of the unsaved checkbox) and the visibility of "Review update…".
  // This must never write to any form control, the save-status element,
  // focus, or selection — it is the refresh path used for background updates,
  // where a full re-render would wipe the user's unsaved edits.
  function renderUpdateRegion(update, version) {
    const u = update || {};
    const v = version || currentVersion;
    const line = document.getElementById('update-status');
    const checkBtn = document.getElementById('update-check');
    const installBtn = document.getElementById('update-install');
    const review = document.getElementById('update-review');
    const last = u.last_checked ? `Last successful check: ${u.last_checked}.` : 'Last successful check: Never.';
    if (u.state === 'checking') {
      line.textContent = 'Checking for updates…';
    } else if (u.state === 'downloading') {
      const pct = typeof u.percent === 'number' ? ` ${u.percent}%` : '';
      line.textContent = `Downloading ClipOCR v${u.latest}…${pct}`;
    } else if (u.state === 'installing') {
      line.textContent = `Installing ClipOCR v${u.latest} and restarting…`;
    } else if (u.state === 'up_to_date') {
      line.textContent = `ClipOCR v${v} is up to date. Last checked: ${u.last_checked || 'Never'}.`;
    } else if (u.state === 'available') {
      line.textContent = `ClipOCR v${u.latest} is available. Installed: v${v}.`;
    } else if (u.state === 'failed') {
      const reason = u.reason || 'Update service unavailable';
      const isInstallFailure = reason !== 'Update service unavailable' && reason.startsWith('Update ');
      line.textContent = isInstallFailure
        ? `${reason}. ${last}`
        : `Could not check for updates: ${reason}. ${last}`;
    } else {
      // off / not_checked / unknown: no check result to project.
      line.textContent = 'No update check has been made yet.';
    }
    const busy = u.state === 'checking' || u.state === 'downloading' || u.state === 'installing';
    const canInstall = Boolean(u.can_install);
    const available = u.state === 'available';
    // "Check for updates now" STAYS visible even when an update is
    // available — a control the user may be reaching for must not be
    // displaced by an asynchronously appearing one. [hidden] display:none
    // keeps hidden controls out of the tab/focus order.
    installBtn.hidden = !(available && canInstall);
    review.hidden = !available;
    review.textContent = canInstall ? 'Release notes…' : 'Review update…';
    checkBtn.disabled = busy;
    installBtn.disabled = busy;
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
    document.getElementById('diag-last-status').textContent = diag.last_status || 'None yet';
    const errLabel = document.getElementById('diag-hotkey-error-label');
    const errValue = document.getElementById('diag-hotkey-error');
    const hasErr = typeof diag.hotkey_error === 'string' && diag.hotkey_error.trim().length > 0;
    errLabel.hidden = !hasErr;
    errValue.hidden = !hasErr;
    errValue.textContent = hasErr ? diag.hotkey_error : '';
  }

  function renderEngineOptions(shipped, configured) {
    const options = [];
    const primary = shipped || configured;
    if (primary) {
      const opt = document.createElement('option');
      opt.value = primary;
      opt.textContent = ENGINE_LABELS[primary] || primary;
      options.push(opt);
    }
    if (configured && configured !== primary) {
      const foreign = document.createElement('option');
      foreign.value = configured;
      foreign.textContent = `${ENGINE_LABELS[configured] || configured} (not available on this platform)`;
      options.push(foreign);
    }
    engineSelect.replaceChildren(...options);
    engineSelect.value = configured || primary || '';
  }

  // Full render — ONLY at load and after a successful save (the drafts
  // have just become the persisted values at that point).
  function render(view) {
    currentVersion = view.version || '';
    shippedEngine = view.shipped_engine || view.config.engine || '';
    document.getElementById('version').textContent = view.version;
    hotkeyInput.value = view.config.hotkey;
    hotkeyInput.placeholder = view.hotkey_display;
    document.getElementById('hotkey-label').textContent = `Global shortcut (${view.hotkey_display})`;
    renderEngineOptions(view.shipped_engine, view.config.engine);
    languageSelect.replaceChildren(...view.languages.map(language => {
      const option = document.createElement('option'); option.value = language; option.textContent = language; return option;
    }));
    languageSelect.value = view.config.language;
    const secondarySet = new Set(Array.isArray(view.config.secondary_languages) ? view.config.secondary_languages : []);
    secondarySelect.replaceChildren(...view.languages.map(language => {
      const option = document.createElement('option');
      option.value = language;
      option.textContent = language;
      option.selected = secondarySet.has(language);
      return option;
    }));
    const confStr = formatConfidence(
      typeof view.config.min_confidence === 'number' ? view.config.min_confidence : 0.5
    );
    minConfidenceInput.value = confStr;
    minConfidenceOutput.textContent = confStr;
    syncConfidenceVisibility();
    document.getElementById('collapse').checked = view.config.collapse_line_breaks;
    document.getElementById('login').checked = view.config.launch_at_login;
    document.getElementById('updates-auto').checked = view.config.update_checks;
    renderUpdateRegion(view.update, view.version);
    renderDiagnostics(view.diagnostics);
    status.className = '';
    status.textContent = view.warning || (view.hotkey_active ? 'Shortcut active.' : 'Shortcut INACTIVE — use tray Capture or choose a different shortcut.');
  }
  invoke('load_settings').then(render).catch(() => { status.textContent = 'Settings unavailable.' });

  function refreshPassiveState() {
    invoke('load_settings')
      .then(view => {
        currentVersion = view.version || currentVersion;
        renderUpdateRegion(view.update, view.version);
        renderDiagnostics(view.diagnostics);
      })
      .catch(() => {});
  }

  let unlistenUpdate = null;
  let fallbackTimer = null;
  const updateSub = listenEvent('update-state', event => {
    if (event && event.payload) {
      renderUpdateRegion(event.payload, currentVersion);
    }
  });
  if (updateSub) updateSub.then(fn => { unlistenUpdate = fn; }).catch(() => {});

  window.addEventListener('focus', refreshPassiveState);
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden) refreshPassiveState();
  });

  function cleanupSettings() {
    stopRecording(true);
    if (fallbackTimer !== null) {
      window.clearTimeout(fallbackTimer);
      fallbackTimer = null;
    }
    if (typeof unlistenUpdate === 'function') {
      unlistenUpdate();
      unlistenUpdate = null;
    }
  }
  window.addEventListener('beforeunload', cleanupSettings);
  window.addEventListener('pagehide', cleanupSettings);

  document.getElementById('update-check').addEventListener('click', () => {
    const line = document.getElementById('update-status');
    invoke('request_update_check').then(() => {
      // Request ACCEPTED is not a result: show pending state here; live
      // completion arrives via the 'update-state' Tauri push event (with a
      // single fallback refresh only if Tauri event API is unavailable).
      line.textContent = 'Checking for updates…';
      if (!updateSub) {
        if (fallbackTimer !== null) window.clearTimeout(fallbackTimer);
        fallbackTimer = window.setTimeout(() => {
          fallbackTimer = null;
          refreshPassiveState();
        }, 3000);
      }
    }).catch(() => {
      line.textContent = 'Check could not be started.';
    });
  });
  document.getElementById('update-install').addEventListener('click', () => {
    const installBtn = document.getElementById('update-install');
    const checkBtn = document.getElementById('update-check');
    installBtn.disabled = true;
    checkBtn.disabled = true;
    invoke('install_update')
      .then(() => {
        refreshPassiveState();
      })
      .catch(error => {
        const msg = extractErrorMessage(error);
        invoke('load_settings')
          .then(view => {
            renderUpdateRegion(view.update, view.version);
            if (msg && (!view.update || view.update.state !== 'failed')) {
              document.getElementById('update-status').textContent = msg;
            }
          })
          .catch(() => {
            installBtn.disabled = false;
            checkBtn.disabled = false;
            document.getElementById('update-status').textContent = msg || 'Update install failed.';
          });
      });
  });
  document.getElementById('update-review').addEventListener('click', () => {
    invoke('open_update_page').catch(error => {
      const msg = extractErrorMessage(error);
      document.getElementById('update-status').textContent = msg || 'Update link unavailable.';
    });
  });
  form.addEventListener('submit', async event => {
    event.preventDefault();
    stopRecording(false);
    const button = saveButton(); button.disabled = true;
    status.textContent = 'Saving…';
    const primaryLanguage = languageSelect.value;
    const secondaryLanguages = Array.from(secondarySelect.selectedOptions)
      .map(option => option.value)
      .filter(lang => lang && lang !== primaryLanguage);
    const minConfidence = Number(formatConfidence(minConfidenceInput.value));
    try {
      const view = await invoke('save_settings', { config: {
        hotkey: hotkeyInput.value,
        engine: engineSelect.value,
        language: primaryLanguage,
        secondary_languages: secondaryLanguages,
        min_confidence: minConfidence,
        collapse_line_breaks: document.getElementById('collapse').checked,
        launch_at_login: document.getElementById('login').checked,
        update_checks: document.getElementById('updates-auto').checked
      }});
      render(view);
      status.className = 'ok';
      status.textContent = `✓ Settings saved.${view.warning ? ' ' + view.warning : ''}`;
    } catch (error) {
      // Tauri v2 commands returning Result<_, String> reject with a bare
      // string; keep object fallback for framework errors. Surface the real
      // reason only — no internal ids or window URL. The user's edits stay
      // in the form untouched.
      const message = extractErrorMessage(error);
      status.className = 'err';
      status.textContent = `${message || 'Could not save settings.'} Your changes have not been saved.`;
    }
    finally {
      button.disabled = false;
      button.focus();
    }
  });
}
if (section === 'selftest') {
  document.getElementById('test-capture').addEventListener('click', async () => {
    const status = document.getElementById('test-status');
    try { const out = await invoke('selftest_capture'); status.textContent = `${out.status}; ${out.chars} characters. Verify clipboard contains only the selected synthetic text.`; }
    catch (_) { status.textContent = 'Selftest unavailable (debug build only).'; }
  });
}
