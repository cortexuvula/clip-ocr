pub use crate::core::EngineId;
use serde::{Deserialize, Serialize};
use std::path::Path;
pub const DEFAULT_HOTKEY: &str = "CmdOrCtrl+Alt+X";
pub const MAX_CONFIG_BYTES: usize = 16_384;
pub const DEFAULT_PILL_DURATION_MS: u32 = 1800;
pub const MIN_PILL_DURATION_MS: u32 = 500;
pub const MAX_PILL_DURATION_MS: u32 = 10_000;
fn default_min_confidence() -> f32 {
    crate::core::DEFAULT_MIN_CONFIDENCE
}
fn default_true() -> bool {
    true
}
fn default_pill_duration_ms() -> u32 {
    DEFAULT_PILL_DURATION_MS
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub hotkey: String,
    pub engine: EngineId,
    pub language: String,
    #[serde(default)]
    pub secondary_languages: Vec<String>,
    #[serde(default = "default_min_confidence")]
    pub min_confidence: f32,
    pub collapse_line_breaks: bool,
    #[serde(default)]
    pub code_mode: bool,
    #[serde(default)]
    pub smart_reflow: bool,
    #[serde(default)]
    pub table_mode: bool,
    #[serde(default)]
    pub append_mode: bool,
    #[serde(default = "default_true")]
    pub auto_detect_language: bool,
    #[serde(default)]
    pub hotkey_alt_lines: String,
    #[serde(default)]
    pub hotkey_append: String,
    #[serde(default)]
    pub hotkey_clipboard_image: String,
    #[serde(default)]
    pub hotkey_repeat_region: String,
    #[serde(default)]
    pub review_before_copy: bool,
    #[serde(default)]
    pub pill_preview: bool,
    #[serde(default)]
    pub session_history: bool,
    #[serde(default)]
    pub sound_feedback: bool,
    #[serde(default = "default_true")]
    pub pill_enabled: bool,
    #[serde(default = "default_pill_duration_ms")]
    pub pill_duration_ms: u32,
    #[serde(default)]
    pub monochrome_tray_icon: bool,
    pub launch_at_login: bool,
    /// Opt-in automatic update checks (default OFF: no request is ever
    /// made unless the user enables this or clicks Check for updates).
    #[serde(default)]
    pub update_checks: bool,
    #[serde(default)]
    pub update_channel: crate::update::UpdateChannel,
    #[serde(default)]
    pub onboarding_completed: bool,
}
pub fn default_engine() -> EngineId {
    EngineId::current_platform()
}
pub fn default_language() -> String {
    if cfg!(target_os = "linux") {
        // Tesseract tag; the engine also normalizes from macOS-style tags.
        "eng".into()
    } else {
        "en-US".into()
    }
}
impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: DEFAULT_HOTKEY.into(),
            engine: default_engine(),
            language: default_language(),
            secondary_languages: Vec::new(),
            min_confidence: default_min_confidence(),
            collapse_line_breaks: false,
            code_mode: false,
            smart_reflow: false,
            table_mode: false,
            append_mode: false,
            auto_detect_language: true,
            hotkey_alt_lines: String::new(),
            hotkey_append: String::new(),
            hotkey_clipboard_image: String::new(),
            hotkey_repeat_region: String::new(),
            review_before_copy: false,
            pill_preview: false,
            session_history: false,
            sound_feedback: false,
            pill_enabled: true,
            pill_duration_ms: DEFAULT_PILL_DURATION_MS,
            monochrome_tray_icon: false,
            launch_at_login: false,
            update_checks: false,
            update_channel: crate::update::UpdateChannel::Stable,
            onboarding_completed: false,
        }
    }
}
pub fn resolve_hotkey(s: &str) -> &str {
    if s.trim().is_empty() {
        DEFAULT_HOTKEY
    } else {
        s.trim()
    }
}

/// Platform label for display in Settings/tray: the stored token is
/// `CmdOrCtrl+Alt+X` (the cross-platform registration form); users should see
/// `Cmd+Alt+X` on macOS and `Ctrl+Alt+X` elsewhere. Case-insensitive for
/// `CmdOrCtrl`/`CommandOrControl`, `Control`/`Ctrl`, and `Super`/`Cmd`/`Command`.
pub fn display_hotkey(s: &str) -> String {
    let resolved = resolve_hotkey(s);
    resolved
        .split('+')
        .map(|raw| {
            let part = raw.trim();
            match part.to_ascii_lowercase().as_str() {
                "cmdorctrl" | "commandorcontrol" | "commandorctrl" | "cmdorcontrol" => {
                    if cfg!(target_os = "macos") {
                        "Cmd"
                    } else {
                        "Ctrl"
                    }
                }
                "control" | "ctrl" => "Ctrl",
                "super" | "command" | "cmd" | "meta" => {
                    if cfg!(target_os = "macos") {
                        "Cmd"
                    } else if cfg!(target_os = "windows") {
                        "Win"
                    } else {
                        "Super"
                    }
                }
                "alt" | "option" => "Alt",
                "shift" => "Shift",
                _ => part,
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}
pub fn parse_hotkey(s: &str) -> Result<tauri_plugin_global_shortcut::Shortcut, String> {
    use std::str::FromStr;
    let trimmed = s.trim();
    let shortcut = tauri_plugin_global_shortcut::Shortcut::from_str(trimmed)
        .map_err(|_| "Invalid hotkey; use e.g. CmdOrCtrl+Alt+X".to_owned())?;
    if shortcut.mods.is_empty() {
        return Err(
            "Hotkey must include a modifier (Ctrl, Alt, Shift, or Cmd); use e.g. CmdOrCtrl+Alt+X"
                .into(),
        );
    }
    Ok(shortcut)
}
pub fn validate_hotkey(s: &str) -> Result<(), String> {
    parse_hotkey(resolve_hotkey(s)).map(|_| ())
}
#[cfg(any(target_os = "windows", test))]
fn winrt_default_fallback(language: &str, languages: &[String]) -> bool {
    // Matches winrt::recognize's TryCreateFromUserProfileLanguages fallback
    // for default/stale "en-US" configs on non-en-US Windows hosts.
    language == "en-US" && !languages.is_empty()
}

fn canonical_language(
    language: &str,
    engine: EngineId,
    languages: &[String],
    allow_windows_default_fallback: bool,
) -> Option<String> {
    if languages.iter().any(|l| l == language) {
        return Some(language.to_owned());
    }
    #[cfg(target_os = "linux")]
    if engine == EngineId::Tesseract {
        let trimmed = language.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('-') {
            let normalized = crate::engine::normalize_linux_language(trimmed);
            if !normalized.is_empty() && languages.iter().any(|l| l == normalized.as_str()) {
                return Some(normalized);
            }
        }
    }
    #[cfg(target_os = "windows")]
    if allow_windows_default_fallback
        && engine == EngineId::WinRt
        && winrt_default_fallback(language, languages)
    {
        return languages.first().cloned();
    }
    let _ = (engine, allow_windows_default_fallback);
    None
}

fn is_supported_language(language: &str, engine: EngineId, languages: &[String]) -> bool {
    canonical_language(language, engine, languages, true).is_some()
}

impl Config {
    pub fn to_recognize_options(&self) -> crate::core::RecognizeOptions {
        crate::core::RecognizeOptions {
            language: self.language.clone(),
            secondary_languages: self.secondary_languages.clone(),
            min_confidence: self.min_confidence,
            code_mode: self.code_mode,
            table_mode: self.table_mode,
            auto_detect_language: self.auto_detect_language,
        }
    }
    /// Canonicalize `self.language` (and `self.secondary_languages`) in-memory to
    /// installed entries in `languages` so Settings always displays a valid option
    /// (e.g., Linux BCP-47/short tag -> installed stem, Windows `"en-US"` fallback
    /// -> first installed pack). Returns `true` if any field changed.
    pub fn resolve_language(&mut self, languages: &[String]) -> bool {
        let mut changed = false;
        if let Some(canonical) = canonical_language(&self.language, self.engine, languages, true) {
            if canonical != self.language {
                self.language = canonical;
                changed = true;
            }
        }
        let mut resolved_secondary = Vec::with_capacity(self.secondary_languages.len());
        for raw in &self.secondary_languages {
            let entry = canonical_language(raw, self.engine, languages, false)
                .unwrap_or_else(|| raw.clone());
            if entry != self.language && !resolved_secondary.contains(&entry) {
                resolved_secondary.push(entry);
            }
        }
        if resolved_secondary != self.secondary_languages {
            self.secondary_languages = resolved_secondary;
            changed = true;
        }
        changed
    }
    pub fn validate(&self, languages: &[String]) -> Result<(), String> {
        let primary = parse_hotkey(resolve_hotkey(&self.hotkey))?;
        let mut seen_hotkeys = vec![primary];
        for secondary in [
            &self.hotkey_alt_lines,
            &self.hotkey_append,
            &self.hotkey_clipboard_image,
            &self.hotkey_repeat_region,
        ] {
            let trimmed = secondary.trim();
            if trimmed.is_empty() {
                continue;
            }
            let sc = parse_hotkey(trimmed)?;
            if seen_hotkeys.contains(&sc) {
                return Err("Duplicate hotkey; each shortcut must be unique".into());
            }
            seen_hotkeys.push(sc);
        }
        let shipped = match self.engine {
            EngineId::MacVision => cfg!(target_os = "macos"),
            EngineId::Tesseract => cfg!(target_os = "linux"),
            EngineId::WinRt => cfg!(target_os = "windows"),
        };
        if !shipped {
            return Err("Engine is not shipped on this platform".into());
        }
        if !self.min_confidence.is_finite() || !(0.0..=1.0).contains(&self.min_confidence) {
            return Err("Minimum confidence must be between 0.0 and 1.0".into());
        }
        if !(MIN_PILL_DURATION_MS..=MAX_PILL_DURATION_MS).contains(&self.pill_duration_ms) {
            return Err(format!(
                "Status pill duration must be between {MIN_PILL_DURATION_MS} and {MAX_PILL_DURATION_MS} ms"
            ));
        }
        if !is_supported_language(&self.language, self.engine, languages) {
            return Err("Language is not supported by this platform's OCR engine".into());
        }
        for lang in &self.secondary_languages {
            if canonical_language(lang, self.engine, languages, false).is_none() {
                return Err(
                    "Secondary language is not supported by this platform's OCR engine".into(),
                );
            }
        }
        Ok(())
    }
    pub fn export_toml(&self) -> Result<String, String> {
        let text = toml::to_string_pretty(self).map_err(|_| "Cannot serialize settings")?;
        if text.len() > MAX_CONFIG_BYTES {
            return Err("Config is too large".into());
        }
        Ok(text)
    }
    pub fn import_toml(raw: &str, languages: &[String]) -> Result<Self, String> {
        if raw.len() > MAX_CONFIG_BYTES {
            return Err("Config is too large".into());
        }
        let mut cfg: Self = toml::from_str(raw)
            .map_err(|_| "Invalid config.toml (offline engine allowlist enforced)".to_owned())?;
        cfg.hotkey = resolve_hotkey(&cfg.hotkey).to_owned();
        cfg.hotkey_alt_lines = cfg.hotkey_alt_lines.trim().to_owned();
        cfg.hotkey_append = cfg.hotkey_append.trim().to_owned();
        cfg.hotkey_clipboard_image = cfg.hotkey_clipboard_image.trim().to_owned();
        cfg.hotkey_repeat_region = cfg.hotkey_repeat_region.trim().to_owned();
        cfg.resolve_language(languages);
        cfg.validate(languages)?;
        Ok(cfg)
    }
    pub fn load(root: &Path) -> Result<Self, String> {
        use std::io::Read;
        let path = root.join("config.toml");
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err("Cannot read config.toml".into()),
        };
        let is_reparse_point = {
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
                (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            }
            #[cfg(not(target_os = "windows"))]
            {
                false
            }
        };
        if meta.file_type().is_symlink() || is_reparse_point || !meta.file_type().is_file() {
            return Err("Cannot read config.toml".into());
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        match options.open(&path) {
            Ok(file) => {
                let file_meta = file.metadata().map_err(|_| "Cannot read config.toml")?;
                if !file_meta.file_type().is_file() {
                    return Err("Cannot read config.toml".into());
                }
                let mut bytes = Vec::new();
                file.take(MAX_CONFIG_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| "Cannot read config.toml")?;
                if bytes.len() > MAX_CONFIG_BYTES {
                    return Err("Config is too large".into());
                }
                let text = String::from_utf8(bytes).map_err(|_| "Cannot read config.toml")?;
                toml::from_str(&text)
                    .map_err(|_| "Invalid config.toml (offline engine allowlist enforced)".into())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(_) => Err("Cannot read config.toml".into()),
        }
    }
    pub fn save(&self, root: &Path) -> Result<(), String> {
        use std::io::Write;
        crate::storage::assure_private_dir(root).map_err(|_| "Unsafe private storage directory")?;
        let text = toml::to_string_pretty(self).map_err(|_| "Cannot serialize settings")?;
        let path = root.join(format!("config-{}.tmp", uuid::Uuid::new_v4()));
        let _cleanup = crate::storage::RemoveOnDrop(path.clone());
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(&path).map_err(|_| "Cannot create settings")?;
        file.write_all(text.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|_| "Cannot write settings")?;
        // Close handle before atomic rename (safer on Windows AV/network FS).
        drop(file);
        std::fs::rename(&path, root.join("config.toml")).map_err(|_| "Cannot replace settings")?;
        #[cfg(unix)]
        if let Ok(dir) = std::fs::File::open(root) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hotkey_resolves_and_validates() {
        for s in ["", " ", DEFAULT_HOTKEY, "Ctrl+Shift+O"] {
            assert!(validate_hotkey(s).is_ok());
        }
        assert_eq!(resolve_hotkey(" "), DEFAULT_HOTKEY);
        assert_eq!(resolve_hotkey(" Ctrl+Shift+O "), "Ctrl+Shift+O");
        assert!(validate_hotkey("not a shortcut").is_err());
        // Reject bare unmodified keys that would hijack normal typing globally.
        for bare in ["X", "A", "Space", "F1"] {
            assert!(
                validate_hotkey(bare).is_err(),
                "bare key {bare:?} must fail"
            );
        }
    }
    #[test]
    fn hotkey_displays_platform_form() {
        // The stored token is always CmdOrCtrl+Alt+X; the label must show the
        // platform form (Cmd on macOS, Ctrl elsewhere).
        let shown = display_hotkey(DEFAULT_HOTKEY);
        if cfg!(target_os = "macos") {
            assert_eq!(shown, "Cmd+Alt+X");
        } else {
            assert_eq!(shown, "Ctrl+Alt+X");
        }
        assert_eq!(display_hotkey(""), display_hotkey(DEFAULT_HOTKEY));
        // Case-insensitive CmdOrCtrl / CommandOrControl and explicit Control / Super.
        let expected_primary = if cfg!(target_os = "macos") {
            "Cmd"
        } else {
            "Ctrl"
        };
        assert_eq!(
            display_hotkey("cmdorctrl+alt+X"),
            format!("{expected_primary}+Alt+X")
        );
        assert_eq!(
            display_hotkey("CommandOrControl+Shift+O"),
            format!("{expected_primary}+Shift+O")
        );
        assert_eq!(
            display_hotkey("CommandOrCtrl+Option+X"),
            format!("{expected_primary}+Alt+X")
        );
        assert_eq!(
            display_hotkey("CmdOrControl+option+X"),
            format!("{expected_primary}+Alt+X")
        );
        assert_eq!(display_hotkey("Control+Alt+X"), "Ctrl+Alt+X");
        let expected_super = if cfg!(target_os = "macos") {
            "Cmd"
        } else if cfg!(target_os = "windows") {
            "Win"
        } else {
            "Super"
        };
        assert_eq!(
            display_hotkey("Super+Shift+X"),
            format!("{expected_super}+Shift+X")
        );
    }

    #[test]
    fn config_load_reports_too_large_even_with_multibyte_utf8_at_boundary() {
        let t = tempfile::tempdir().unwrap();
        // Place a 3-byte UTF-8 character ('€' = 0xE2 0x82 0xAC) straddling byte 16_385.
        let mut raw = vec![b'#'; 16_383];
        raw.extend_from_slice("€".as_bytes());
        assert_eq!(raw.len(), 16_386);
        std::fs::write(t.path().join("config.toml"), &raw).unwrap();
        assert_eq!(Config::load(t.path()), Err("Config is too large".into()));
    }
    #[test]
    fn update_opt_in_defaults_off_and_fails_closed() {
        // Existing configs (no update key) default to OFF.
        let without_key: Config = toml::from_str(
            "hotkey = \"CmdOrCtrl+Alt+X\"\nengine = \"Tesseract\"\nlanguage = \"eng\"\ncollapse_line_breaks = false\nlaunch_at_login = false",
        )
        .unwrap();
        assert!(!without_key.update_checks);
        // A malformed value is an INVALID config (strict TOML like every
        // other field) — it can never silently opt in.
        assert!(toml::from_str::<Config>(
            "hotkey = \"CmdOrCtrl+Alt+X\"\nengine = \"Tesseract\"\nlanguage = \"eng\"\ncollapse_line_breaks = false\nlaunch_at_login = false\nupdate_checks = \"yes\""
        )
        .is_err());
        // And a config that fails to load resolves to defaults: OFF.
        assert!(!Config::default().update_checks);
    }

    #[test]
    fn update_opt_in_roundtrips_atomically() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("private");
        let opted_in = Config {
            update_checks: true,
            ..Config::default()
        };
        opted_in.save(&root).unwrap();
        assert!(Config::load(&root).unwrap().update_checks);
        // Saving false over the file that said true (atomic replace).
        let opted_out = Config {
            update_checks: false,
            ..opted_in
        };
        opted_out.save(&root).unwrap();
        assert!(!Config::load(&root).unwrap().update_checks);
        // Exactly one config.toml exists (no stray temp files).
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            1,
            "atomic save must leave exactly one config file"
        );
    }

    #[test]
    fn config_roundtrip_and_remote_override_rejection() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("private");
        let c = Config::default();
        c.save(&root).unwrap();
        assert_eq!(Config::load(&root).unwrap(), c);
        assert!(toml::from_str::<Config>("engine = 'cloud'").is_err());
        assert!(toml::from_str::<Config>("provider = 'remote'").is_err());
        assert!(c.validate(&[]).is_err());
    }

    #[test]
    fn config_load_rejects_directories_and_non_regular_files() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("config.toml")).unwrap();
        assert_eq!(
            Config::load(t.path()),
            Err("Cannot read config.toml".into())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let t_link = tempfile::tempdir().unwrap();
            let target = t_link.path().join("real.toml");
            std::fs::write(&target, "").unwrap();
            symlink(&target, t_link.path().join("config.toml")).unwrap();
            assert_eq!(
                Config::load(t_link.path()),
                Err("Cannot read config.toml".into())
            );

            let t_fifo = tempfile::tempdir().unwrap();
            let fifo = t_fifo.path().join("config.toml");
            let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
            // Must fail immediately via symlink_metadata without blocking on open(2).
            assert_eq!(
                Config::load(t_fifo.path()),
                Err("Cannot read config.toml".into())
            );
        }
    }

    #[test]
    fn config_save_rejects_unsafe_private_directory() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("unsafe");
        std::fs::create_dir(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(Config::default().save(&root).is_err());
        assert!(!root.join("config.toml").exists());
    }

    #[test]
    fn winrt_default_fallback_allows_default_en_us_only_when_languages_exist() {
        let installed = vec!["de-DE".to_owned()];
        assert!(winrt_default_fallback("en-US", &installed));
        assert!(!winrt_default_fallback("en-US", &[]));
        assert!(!winrt_default_fallback("fr-FR", &installed));
        assert!(!winrt_default_fallback("xx-YY", &installed));
    }

    #[test]
    fn secondary_languages_and_min_confidence_validate_and_resolve() {
        let installed = vec![default_language(), "fr-FR".to_owned(), "de-DE".to_owned()];
        let mut c = Config {
            secondary_languages: vec![
                default_language(),
                "fr-FR".to_owned(),
                "fr-FR".to_owned(),
                "de-DE".to_owned(),
            ],
            min_confidence: 0.25,
            ..Config::default()
        };
        assert!(c.validate(&installed).is_ok());
        assert!(c.resolve_language(&installed));
        assert_eq!(
            c.secondary_languages,
            vec!["fr-FR".to_owned(), "de-DE".to_owned()]
        );
        assert!(!c.resolve_language(&installed));

        for bad_conf in [-0.1, 1.1, f32::NAN, f32::INFINITY] {
            let bad = Config {
                min_confidence: bad_conf,
                ..c.clone()
            };
            assert!(bad.validate(&installed).is_err());
        }
        let bad_secondary = Config {
            secondary_languages: vec!["xx-INVALID".to_owned()],
            ..c
        };
        assert!(bad_secondary.validate(&installed).is_err());
    }

    #[test]
    fn winrt_resolve_language_deduplicates_secondary_languages() {
        let installed = vec!["en-US".to_owned(), "de-DE".to_owned()];
        let mut c = Config {
            engine: EngineId::WinRt,
            language: "en-US".into(),
            secondary_languages: vec!["en-US".into(), "de-DE".into(), "de-DE".into()],
            ..Config::default()
        };
        assert!(c.resolve_language(&installed));
        assert_eq!(c.secondary_languages, vec!["de-DE".to_owned()]);
        assert!(!c.resolve_language(&installed));
    }

    #[test]
    fn v08_config_deserializes_with_v09_defaults() {
        let legacy = format!(
            "hotkey = \"CmdOrCtrl+Alt+X\"\nengine = {:?}\nlanguage = {:?}\ncollapse_line_breaks = false\nlaunch_at_login = false\n",
            match default_engine() {
                EngineId::MacVision => "macVision",
                EngineId::Tesseract => "Tesseract",
                EngineId::WinRt => "WinRT",
            },
            default_language(),
        );
        let cfg: Config = toml::from_str(&legacy).unwrap();
        assert!(!cfg.code_mode);
        assert!(!cfg.smart_reflow);
        assert!(!cfg.table_mode);
        assert!(!cfg.append_mode);
        assert!(cfg.auto_detect_language);
        assert!(cfg.hotkey_alt_lines.is_empty());
        assert!(cfg.hotkey_append.is_empty());
        assert!(cfg.hotkey_clipboard_image.is_empty());
        assert!(cfg.hotkey_repeat_region.is_empty());
        assert!(!cfg.review_before_copy);
        assert!(!cfg.pill_preview);
        assert!(!cfg.session_history);
        assert!(!cfg.sound_feedback);
        assert!(cfg.pill_enabled);
        assert_eq!(cfg.pill_duration_ms, DEFAULT_PILL_DURATION_MS);
        assert!(!cfg.monochrome_tray_icon);
        assert_eq!(cfg.update_channel, crate::update::UpdateChannel::Stable);
        assert!(!cfg.onboarding_completed);
    }

    #[test]
    fn hotkey_error_mentions_default_x_and_validates_secondary_and_duplicates() {
        let err = validate_hotkey("X").unwrap_err();
        assert!(err.contains("CmdOrCtrl+Alt+X"));
        assert!(!err.contains("CmdOrCtrl+Alt+O"));
        let err_bad = validate_hotkey("not a shortcut").unwrap_err();
        assert!(err_bad.contains("CmdOrCtrl+Alt+X"));

        let installed = vec![default_language()];
        // Distinct valid secondary hotkeys pass.
        let valid = Config {
            hotkey_alt_lines: "CmdOrCtrl+Shift+X".into(),
            hotkey_append: "CmdOrCtrl+Alt+A".into(),
            hotkey_clipboard_image: "CmdOrCtrl+Alt+V".into(),
            hotkey_repeat_region: "CmdOrCtrl+Alt+R".into(),
            ..Config::default()
        };
        assert!(valid.validate(&installed).is_ok());

        // Invalid secondary hotkey fails.
        let bad_secondary = Config {
            hotkey_append: "A".into(),
            ..Config::default()
        };
        assert!(bad_secondary.validate(&installed).is_err());

        // Duplicate with primary fails.
        let dup_primary = Config {
            hotkey_alt_lines: DEFAULT_HOTKEY.into(),
            ..Config::default()
        };
        assert!(dup_primary.validate(&installed).is_err());

        // Duplicate between two secondary hotkeys fails (even with different case/whitespace).
        let dup_secondary = Config {
            hotkey_append: "Ctrl+Shift+A".into(),
            hotkey_repeat_region: " ctrl+shift+a ".into(),
            ..Config::default()
        };
        assert!(dup_secondary.validate(&installed).is_err());
    }

    #[test]
    fn pill_duration_ms_validation_enforces_bounds() {
        let installed = vec![default_language()];
        for ok in [MIN_PILL_DURATION_MS, 1800, MAX_PILL_DURATION_MS] {
            let cfg = Config {
                pill_duration_ms: ok,
                ..Config::default()
            };
            assert!(
                cfg.validate(&installed).is_ok(),
                "duration {ok} should pass"
            );
        }
        for bad in [0, 499, 10_001, u32::MAX] {
            let cfg = Config {
                pill_duration_ms: bad,
                ..Config::default()
            };
            assert!(
                cfg.validate(&installed).is_err(),
                "duration {bad} should fail"
            );
        }
    }

    #[test]
    fn export_and_import_toml_roundtrip_and_enforce_safety() {
        let installed = vec![default_language(), "fr-FR".to_owned()];
        let original = Config {
            code_mode: true,
            smart_reflow: true,
            table_mode: true,
            append_mode: true,
            auto_detect_language: false,
            hotkey_alt_lines: "CmdOrCtrl+Shift+X".into(),
            pill_duration_ms: 2500,
            update_channel: crate::update::UpdateChannel::Beta,
            onboarding_completed: true,
            ..Config::default()
        };
        let exported = original.export_toml().unwrap();
        let imported = Config::import_toml(&exported, &installed).unwrap();
        assert_eq!(imported, original);

        // Rejects oversized input.
        let oversized = "#".repeat(MAX_CONFIG_BYTES + 1);
        assert_eq!(
            Config::import_toml(&oversized, &installed),
            Err("Config is too large".into())
        );
        // Rejects unknown fields and remote engines.
        assert!(Config::import_toml("provider = 'cloud'", &installed).is_err());
        assert!(Config::import_toml("engine = 'cloud'", &installed).is_err());
        // Rejects invalid bounds even on valid TOML.
        assert!(Config::import_toml("pill_duration_ms = 100", &installed).is_err());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_default_config_validates_on_non_en_us_hosts_but_rejects_invalid_or_empty() {
        let installed = vec!["de-DE".to_owned()];
        let mut default_cfg = Config::default();
        assert!(default_cfg.validate(&installed).is_ok());
        assert!(default_cfg.resolve_language(&installed));
        assert_eq!(default_cfg.language, "de-DE");
        assert!(Config::default().validate(&[]).is_err());
        let invalid = Config {
            language: "fr-FR".into(),
            ..Config::default()
        };
        assert!(invalid.validate(&installed).is_err());
        let bad_secondary = Config {
            language: "de-DE".into(),
            secondary_languages: vec!["xx-UNINSTALLED".into()],
            ..Config::default()
        };
        assert!(bad_secondary.validate(&installed).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_validate_accepts_normalized_and_exact_custom_tags_and_rejects_missing() {
        let installed = vec![
            "eng".to_owned(),
            "deu".to_owned(),
            "MyModel".to_owned(),
            "en-custom".to_owned(),
        ];
        for ok in ["eng", "en-US", "de", "de-DE", "MyModel", "en-custom"] {
            let c = Config {
                language: ok.into(),
                ..Config::default()
            };
            assert!(c.validate(&installed).is_ok(), "expected {ok:?} to pass");
        }
        let mut migrated = Config {
            language: "de-DE".into(),
            secondary_languages: vec!["en-US".into(), "de".into()],
            ..Config::default()
        };
        assert!(migrated.resolve_language(&installed));
        assert_eq!(migrated.language, "deu");
        assert_eq!(migrated.secondary_languages, vec!["eng".to_owned()]);
        for bad in ["", "   ", "-invalid", "-en", "fra", "fr-CA", "xx-YY"] {
            let c = Config {
                language: bad.into(),
                ..Config::default()
            };
            assert!(c.validate(&installed).is_err(), "expected {bad:?} to fail");
            let mut sec = Config {
                language: "deu".into(),
                secondary_languages: vec![bad.into()],
                ..Config::default()
            };
            assert!(
                sec.validate(&installed).is_err(),
                "expected secondary {bad:?} to fail"
            );
            assert!(
                !sec.resolve_language(&installed),
                "invalid secondary {bad:?} must not mutate into eng"
            );
            assert_eq!(sec.secondary_languages, vec![bad.to_owned()]);
        }
        assert!(Config::default().validate(&[]).is_err());
    }
}
