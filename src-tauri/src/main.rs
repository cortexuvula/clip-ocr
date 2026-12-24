use clipocr::{
    capture,
    config::{self, Config},
    core::{self, Failure, Outcome, Status},
    engine,
    ipc::{self, IpcCaptureOverrides, IpcRequest, IpcResponse, IpcStatusInfo},
    storage,
};
use std::io::Read;

/// Detach this process from the console Windows created for a console-subsystem
/// launch, which closes the terminal window the login autostart entry would
/// otherwise leave sitting on the desktop for the whole session.
///
/// Detaching is deliberate rather than hiding a window: Windows 11 hosts the
/// console in Windows Terminal (`PseudoConsoleWindow` inside a separate
/// `CASCADIA_HOSTING_WINDOW_CLASS` window), so hiding the pseudo-console leaves
/// the terminal window visible. FreeConsole tears the whole host down without
/// touching a window this process does not own.
///
/// An inherited console is left alone: a `--capture-ocr` caller is waiting for
/// JSON on it, while cold-start spawns from `ipc::named_client` pass
/// `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP` so they attach to no console
/// at all. Only the resident (no arguments) reaches this.
#[cfg(windows)]
fn detach_owned_console() {
    use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    // SAFETY: both calls take no caller pointers beyond the fixed local array
    // and affect only this process's own console attachment.
    unsafe {
        // A single attached process means this console belongs to us alone.
        // More than one means it was inherited and is still serving the CLI.
        let mut attached = [0u32; 2];
        if GetConsoleProcessList(&mut attached) != 1 {
            return;
        }
        let _ = FreeConsole();
    }
}

#[cfg(not(windows))]
fn detach_owned_console() {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Json,
    JsonText,
    Stdout,
}

#[derive(Debug, PartialEq)]
enum CliCommand {
    Resident,
    Help,
    Version,
    Selftest,
    ListLanguages,
    Status,
    Image {
        path: String,
        overrides: IpcCaptureOverrides,
        output: OutputFormat,
    },
    Ipc {
        request: IpcRequest,
        output: OutputFormat,
    },
}

const HELP_TEXT: &str = "\
ClipOCR — private, on-device screen text recognition

USAGE:
  clipocr                         Start the resident tray utility
  clipocr --capture-ocr [FLAGS]   Capture a screen region and run OCR
  clipocr --clipboard-image [FLAGS]  Run OCR on the image in the clipboard
  clipocr --repeat-last-region [FLAGS] Re-capture the previous screen region
  clipocr --image <PATH|-> [FLAGS]   Run OCR locally on an image file (PNG/JPEG/WebP/TIFF) or stdin
  clipocr --list-languages        Print installed on-device OCR languages as JSON
  clipocr --status                Print resident/platform diagnostics as JSON
  clipocr --version, -V           Print ClipOCR version
  clipocr --help, -h              Show this help

FLAGS (for capture/image actions):
  --lang <TAG>                    Override primary OCR language
  --secondary-lang <TAG>          Add secondary fallback language (repeatable)
  --collapse-lines                Collapse line breaks into spaces
  --preserve-lines                Keep original line breaks
  --smart-reflow                  Reflow wrapped lines & de-hyphenate paragraphs
  --code-mode                     Disable spellcheck autocorrection (literal text)
  --table-mode                    Preserve multi-column table layout (tab-separated)
  --append                        Append recognized text to existing clipboard
  --min-confidence <0.0..1.0>     Override minimum confidence threshold
  --no-clipboard                  Do not modify the clipboard
  --stdout                        Print raw recognized text to stdout (opt-in)
  --json-text                     Include recognized text field in JSON output (opt-in)

EXIT CODES:
  0 copied | 2 cancelled | 3 empty | 4 permission_denied | 5 in_progress | 6 failed | 7 low_confidence
Debug builds only: --capture-ocr-selftest (local interactive synthetic smoke test).";

fn parse_cli(args: &[String]) -> Result<CliCommand, String> {
    if args.len() <= 1 {
        return Ok(CliCommand::Resident);
    }
    if args.len() == 2 {
        match args[1].as_str() {
            "-h" | "--help" => return Ok(CliCommand::Help),
            "-V" | "--version" => return Ok(CliCommand::Version),
            "--list-languages" => return Ok(CliCommand::ListLanguages),
            "--status" => return Ok(CliCommand::Status),
            "--capture-ocr-selftest" if cfg!(debug_assertions) => return Ok(CliCommand::Selftest),
            _ => {}
        }
    }

    #[derive(Clone, PartialEq, Eq)]
    enum Action {
        Capture,
        ClipboardImage,
        RepeatLastRegion,
        Image(String),
    }

    let mut action: Option<Action> = None;
    let mut overrides = IpcCaptureOverrides::default();
    let mut secondary_langs: Vec<String> = Vec::new();
    let mut saw_collapse = false;
    let mut saw_preserve = false;
    let mut output_stdout = false;
    let mut output_json_text = false;

    let mut idx = 1usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (arg, None),
        };
        let take_value =
            |idx: &mut usize, inline: Option<&str>, name: &str| -> Result<String, String> {
                if let Some(v) = inline {
                    if v.is_empty() {
                        return Err(format!("Missing value for {name}"));
                    }
                    return Ok(v.to_owned());
                }
                *idx += 1;
                args.get(*idx)
                    .filter(|v| !v.is_empty())
                    .cloned()
                    .ok_or_else(|| format!("Missing value for {name}"))
            };

        match flag {
            "--capture-ocr" if inline_val.is_none() => {
                if action.is_some() {
                    return Err("Only one primary action flag may be specified".into());
                }
                action = Some(Action::Capture);
            }
            "--clipboard-image" if inline_val.is_none() => {
                if action.is_some() {
                    return Err("Only one primary action flag may be specified".into());
                }
                action = Some(Action::ClipboardImage);
            }
            "--repeat-last-region" if inline_val.is_none() => {
                if action.is_some() {
                    return Err("Only one primary action flag may be specified".into());
                }
                action = Some(Action::RepeatLastRegion);
            }
            "--image" => {
                if action.is_some() {
                    return Err("Only one primary action flag may be specified".into());
                }
                let path = take_value(&mut idx, inline_val, "--image")?;
                action = Some(Action::Image(path));
            }
            "--lang" => {
                overrides.language = Some(take_value(&mut idx, inline_val, "--lang")?);
            }
            "--secondary-lang" => {
                secondary_langs.push(take_value(&mut idx, inline_val, "--secondary-lang")?);
            }
            "--collapse-lines" if inline_val.is_none() => {
                saw_collapse = true;
                overrides.collapse_line_breaks = Some(true);
            }
            "--preserve-lines" if inline_val.is_none() => {
                saw_preserve = true;
                overrides.collapse_line_breaks = Some(false);
                overrides.smart_reflow = Some(false);
            }
            "--smart-reflow" if inline_val.is_none() => {
                overrides.smart_reflow = Some(true);
            }
            "--code-mode" if inline_val.is_none() => {
                overrides.code_mode = Some(true);
            }
            "--table-mode" if inline_val.is_none() => {
                overrides.table_mode = Some(true);
            }
            "--append" if inline_val.is_none() => {
                overrides.append = Some(true);
            }
            "--no-clipboard" if inline_val.is_none() => {
                overrides.write_clipboard = Some(false);
            }
            "--min-confidence" => {
                let raw = take_value(&mut idx, inline_val, "--min-confidence")?;
                let val: f32 = raw
                    .parse()
                    .map_err(|_| format!("Invalid --min-confidence value: {raw}"))?;
                if !val.is_finite() || !(0.0..=1.0).contains(&val) {
                    return Err("--min-confidence must be between 0.0 and 1.0".into());
                }
                overrides.min_confidence = Some(val);
            }
            "--stdout" if inline_val.is_none() => {
                output_stdout = true;
            }
            "--json-text" if inline_val.is_none() => {
                output_json_text = true;
            }
            other => {
                return Err(format!("Unknown or unsupported argument: {other}"));
            }
        }
        idx += 1;
    }

    if saw_collapse && saw_preserve {
        return Err("Cannot combine --collapse-lines and --preserve-lines".into());
    }
    if output_stdout && output_json_text {
        return Err("Cannot combine --stdout and --json-text".into());
    }
    if !secondary_langs.is_empty() {
        overrides.secondary_languages = Some(secondary_langs);
    }
    if !overrides.is_valid() {
        return Err("Invalid capture options".into());
    }
    let output = if output_stdout {
        OutputFormat::Stdout
    } else if output_json_text {
        OutputFormat::JsonText
    } else {
        OutputFormat::Json
    };
    let return_text = output != OutputFormat::Json;

    match action {
        Some(Action::Capture) => Ok(CliCommand::Ipc {
            request: IpcRequest::Capture {
                overrides,
                return_text,
            },
            output,
        }),
        Some(Action::ClipboardImage) => Ok(CliCommand::Ipc {
            request: IpcRequest::ClipboardImage {
                overrides,
                return_text,
            },
            output,
        }),
        Some(Action::RepeatLastRegion) => Ok(CliCommand::Ipc {
            request: IpcRequest::CaptureLastRegion {
                overrides,
                return_text,
            },
            output,
        }),
        Some(Action::Image(path)) => Ok(CliCommand::Image {
            path,
            overrides,
            output,
        }),
        None => Err("Missing action flag (use --capture-ocr, --image, or --help)".into()),
    }
}

fn read_cli_clipboard() -> Result<String, Failure> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/bin/pbpaste")
            .output()
            .map_err(|_| Failure::Clipboard)?;
        if !out.status.success() {
            return Err(Failure::Clipboard);
        }
        String::from_utf8(out.stdout).map_err(|_| Failure::Clipboard)
    }
    #[cfg(target_os = "linux")]
    {
        let wayland = std::env::var("WAYLAND_DISPLAY").is_ok_and(|v| !v.trim().is_empty());
        let out = if wayland {
            std::process::Command::new("wl-paste")
                .arg("--no-newline")
                .output()
        } else {
            std::process::Command::new("xclip")
                .args(["-o", "-selection", "clipboard"])
                .output()
        }
        .map_err(|_| Failure::Clipboard)?;
        if !out.status.success() {
            return Err(Failure::Clipboard);
        }
        String::from_utf8(out.stdout).map_err(|_| Failure::Clipboard)
    }
    #[cfg(target_os = "windows")]
    {
        let out = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "Get-Clipboard -Raw"])
            .output()
            .map_err(|_| Failure::Clipboard)?;
        if !out.status.success() {
            return Err(Failure::Clipboard);
        }
        String::from_utf8(out.stdout).map_err(|_| Failure::Clipboard)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err(Failure::Unsupported)
    }
}

fn write_cli_clipboard(text: &str) -> Result<(), Failure> {
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let wayland = std::env::var("WAYLAND_DISPLAY").is_ok_and(|v| !v.trim().is_empty());
        if wayland {
            return capture::write_clipboard_wl_copy(text);
        }
        let mut cmd = Command::new("xclip");
        cmd.args(["-selection", "clipboard"]);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| Failure::Clipboard)?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .map_err(|_| Failure::Clipboard)?;
        }
        let status = child.wait().map_err(|_| Failure::Clipboard)?;
        if status.success() {
            Ok(())
        } else {
            Err(Failure::Clipboard)
        }
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};

        #[cfg(target_os = "macos")]
        let mut cmd = Command::new("/usr/bin/pbcopy");
        #[cfg(target_os = "windows")]
        let mut cmd = Command::new("clip.exe");

        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| Failure::Clipboard)?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .map_err(|_| Failure::Clipboard)?;
        }
        let status = child.wait().map_err(|_| Failure::Clipboard)?;
        if status.success() {
            Ok(())
        } else {
            Err(Failure::Clipboard)
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = text;
        Err(Failure::Unsupported)
    }
}

fn run_local_image_ocr(
    root: &std::path::Path,
    path: &str,
    overrides: &IpcCaptureOverrides,
) -> IpcResponse {
    let mut bytes = Vec::new();
    let read_res = if path == "-" {
        std::io::stdin()
            .take(core::MAX_CAPTURE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
    } else {
        std::fs::File::open(path).and_then(|f| {
            f.take(core::MAX_CAPTURE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
        })
    };
    if read_res.is_err() || bytes.len() > core::MAX_CAPTURE_BYTES {
        return IpcResponse::failed(Failure::InvalidPng);
    }
    let image = match core::decode_local_image_bytes(&bytes) {
        Ok(img) => img,
        Err(e) => return IpcResponse::failed(e),
    };
    let languages = match engine::languages() {
        Ok(langs) => langs,
        Err(e) => return IpcResponse::failed(e),
    };
    let mut cfg = Config::load(root).unwrap_or_default();
    if let Some(ref lang) = overrides.language {
        cfg.language = lang.clone();
    }
    if let Some(ref sec) = overrides.secondary_languages {
        cfg.secondary_languages = sec.clone();
    }
    if let Some(conf) = overrides.min_confidence {
        cfg.min_confidence = conf;
    }
    if let Some(code_mode) = overrides.code_mode {
        cfg.code_mode = code_mode;
    }
    if let Some(table_mode) = overrides.table_mode {
        cfg.table_mode = table_mode;
    }
    cfg.resolve_language(&languages);
    if cfg.validate(&languages).is_err() {
        return IpcResponse::failed(Failure::Unsupported);
    }
    let ocr_engine = match engine::create(cfg.engine) {
        Ok(e) => e,
        Err(e) => return IpcResponse::failed(e),
    };
    let options = cfg.to_recognize_options();
    let result = match ocr_engine.recognize(&image, &options) {
        Ok(r) => r,
        Err(e) => return IpcResponse::failed(e),
    };
    let collapse = overrides
        .collapse_line_breaks
        .unwrap_or(cfg.collapse_line_breaks);
    let smart_reflow = overrides.smart_reflow.unwrap_or(cfg.smart_reflow);
    let text = core::format_recognized_text(&result.text, collapse, smart_reflow);
    if text.is_empty() {
        return IpcResponse::from_outcome(Outcome::new(Status::Empty));
    }
    let effective_threshold = if options.min_confidence.is_finite() {
        (options.min_confidence > 0.0).then(|| f64::from(options.min_confidence))
    } else {
        ocr_engine.confidence_threshold()
    };
    if let (Some(confidence), Some(minimum)) = (result.confidence, effective_threshold) {
        if !confidence.is_finite() || confidence < minimum {
            return IpcResponse::from_outcome(Outcome::new(Status::LowConfidence));
        }
    }
    let write_clipboard = overrides.write_clipboard.unwrap_or(true);
    let append = overrides.append.unwrap_or(cfg.append_mode);
    if write_clipboard {
        let to_write = if append {
            match read_cli_clipboard() {
                Ok(existing) if !existing.is_empty() => format!("{existing}\n{text}"),
                _ => text.clone(),
            }
        } else {
            text.clone()
        };
        if write_cli_clipboard(&to_write).is_err() {
            return IpcResponse::failed(Failure::Clipboard);
        }
    }
    let chars = text.chars().count();
    IpcResponse {
        outcome: Outcome {
            chars,
            ..Outcome::new(Status::Copied)
        },
        text: Some(text),
        languages: None,
        status_info: None,
    }
}

fn finish_response(mut resp: IpcResponse, output: OutputFormat) -> ! {
    match output {
        OutputFormat::Stdout => {
            if resp.outcome.status == Status::Copied {
                if let Some(text) = resp.text {
                    println!("{text}");
                }
            } else {
                eprintln!(
                    "{}",
                    serde_json::to_string(&resp.outcome).expect("typed outcome serialization")
                );
            }
            std::process::exit(resp.outcome.exit_code());
        }
        OutputFormat::JsonText => {
            println!(
                "{}",
                serde_json::to_string(&resp).expect("typed response serialization")
            );
            std::process::exit(resp.outcome.exit_code());
        }
        OutputFormat::Json => {
            resp.text = None;
            println!(
                "{}",
                serde_json::to_string(&resp.outcome).expect("typed outcome serialization")
            );
            std::process::exit(resp.outcome.exit_code());
        }
    }
}

fn finish(out: Outcome) -> ! {
    println!(
        "{}",
        serde_json::to_string(&out).expect("typed outcome serialization")
    );
    std::process::exit(out.exit_code());
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 1 {
        // Resident launch (login autostart, or the cold-start spawn below).
        detach_owned_console();
    }
    let cmd = match parse_cli(&args) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("ClipOCR: {msg}. Run `clipocr --help` for usage.");
            finish(Outcome::failed(Failure::Unavailable));
        }
    };
    match cmd {
        CliCommand::Help => {
            println!("{HELP_TEXT}");
            return;
        }
        CliCommand::Version => {
            println!("ClipOCR {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        CliCommand::ListLanguages => match engine::languages() {
            Ok(langs) => {
                println!(
                    "{}",
                    serde_json::to_string(&langs).expect("languages serialization")
                );
                return;
            }
            Err(e) => finish(Outcome::failed(e)),
        },
        _ => {}
    }

    let root = match storage::data_dir() {
        Ok(root) => root,
        Err(e) => finish(Outcome::failed(e)),
    };
    if storage::assure_private_dir(&root).is_err() {
        finish(Outcome::failed(Failure::UnsafeStorage));
    }

    match cmd {
        CliCommand::Status => {
            if let Some(resp) = ipc::try_send_request_if_running(&root, &IpcRequest::Status) {
                if let Some(info) = resp.status_info {
                    println!(
                        "{}",
                        serde_json::to_string(&info).expect("status serialization")
                    );
                    std::process::exit(0);
                }
            }
            let cfg = Config::load(&root).unwrap_or_default();
            let is_wayland = cfg!(target_os = "linux")
                && std::env::var("WAYLAND_DISPLAY").is_ok_and(|v| !v.trim().is_empty());
            let info = IpcStatusInfo {
                version: env!("CARGO_PKG_VERSION").to_owned(),
                engine: cfg.engine,
                language: cfg.language,
                hotkey: config::display_hotkey(&cfg.hotkey),
                hotkey_active: false,
                shortcuts_paused: false,
                permission_granted: capture::permission_granted(),
                ipc_bound: false,
                is_wayland,
                supports_repeat_region: cfg!(target_os = "windows") || is_wayland,
                last_status: None,
            };
            println!(
                "{}",
                serde_json::to_string(&info).expect("status serialization")
            );
        }
        CliCommand::Image {
            path,
            overrides,
            output,
        } => {
            let resp = run_local_image_ocr(&root, &path, &overrides);
            finish_response(resp, output);
        }
        CliCommand::Ipc { request, output } => {
            let resp = ipc::send_request(&root, &request);
            finish_response(resp, output);
        }
        CliCommand::Resident => {
            if clipocr::desktop::run(root, false).is_err() {
                eprintln!("ClipOCR startup failed. Check private storage permissions and config.toml; see README troubleshooting.");
                std::process::exit(6);
            }
        }
        CliCommand::Selftest => {
            if clipocr::desktop::run(root, true).is_err() {
                eprintln!("ClipOCR startup failed. Check private storage permissions and config.toml; see README troubleshooting.");
                std::process::exit(6);
            }
        }
        CliCommand::Help | CliCommand::Version | CliCommand::ListLanguages => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn cli_parser_supports_v09_flags_and_rejects_unknown_or_conflicting() {
        assert_eq!(
            parse_cli(&argv(&["clipocr"])).unwrap(),
            CliCommand::Resident
        );
        assert_eq!(
            parse_cli(&argv(&["clipocr", "--help"])).unwrap(),
            CliCommand::Help
        );
        assert_eq!(
            parse_cli(&argv(&["clipocr", "-V"])).unwrap(),
            CliCommand::Version
        );
        assert_eq!(
            parse_cli(&argv(&["clipocr", "--list-languages"])).unwrap(),
            CliCommand::ListLanguages
        );
        assert_eq!(
            parse_cli(&argv(&["clipocr", "--status"])).unwrap(),
            CliCommand::Status
        );

        let parsed = parse_cli(&argv(&[
            "clipocr",
            "--capture-ocr",
            "--lang",
            "en-US",
            "--secondary-lang=fr-FR",
            "--secondary-lang",
            "de-DE",
            "--code-mode",
            "--table-mode",
            "--smart-reflow",
            "--append",
            "--no-clipboard",
            "--min-confidence",
            "0.25",
            "--stdout",
        ]))
        .unwrap();
        match parsed {
            CliCommand::Ipc {
                request:
                    IpcRequest::Capture {
                        overrides,
                        return_text,
                    },
                output,
            } => {
                assert!(return_text);
                assert_eq!(output, OutputFormat::Stdout);
                assert_eq!(overrides.language.as_deref(), Some("en-US"));
                assert_eq!(
                    overrides.secondary_languages,
                    Some(vec!["fr-FR".into(), "de-DE".into()])
                );
                assert_eq!(overrides.code_mode, Some(true));
                assert_eq!(overrides.table_mode, Some(true));
                assert_eq!(overrides.smart_reflow, Some(true));
                assert_eq!(overrides.append, Some(true));
                assert_eq!(overrides.write_clipboard, Some(false));
                assert_eq!(overrides.min_confidence, Some(0.25));
            }
            other => panic!("unexpected parse result: {other:?}"),
        }

        // Unknown/remote engine flags rejected cleanly.
        assert!(parse_cli(&argv(&["clipocr", "--capture-ocr", "--engine=remote"])).is_err());
        assert!(parse_cli(&argv(&["clipocr", "--bogus"])).is_err());
        // Conflicting flags rejected.
        assert!(parse_cli(&argv(&[
            "clipocr",
            "--capture-ocr",
            "--collapse-lines",
            "--preserve-lines"
        ]))
        .is_err());
        assert!(parse_cli(&argv(&[
            "clipocr",
            "--capture-ocr",
            "--stdout",
            "--json-text"
        ]))
        .is_err());
        assert!(parse_cli(&argv(&[
            "clipocr",
            "--capture-ocr",
            "--min-confidence",
            "1.5"
        ]))
        .is_err());
    }
}
