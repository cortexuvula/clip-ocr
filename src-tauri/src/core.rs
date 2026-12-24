//! Desktop-independent orchestration. Only statuses/counts cross the UI/CLI boundary.
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::{
    io::Cursor,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, RwLock,
    },
    time::Duration,
};

pub const MAX_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_CAPTURE_BYTES: usize = MAX_BYTES;
pub const MAX_DIMENSION: u32 = 16_384;
pub const MAX_PIXELS: u64 = 32_000_000;
pub const DEFAULT_MIN_CONFIDENCE: f32 = 0.5;
pub const OCR_DEADLINE: Duration = Duration::from_secs(30);
pub const PERMISSION_LINK: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Copied,
    Cancelled,
    Empty,
    PermissionDenied,
    LowConfidence,
    InProgress,
    Failed,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub status: Status,
    pub chars: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Failure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_url: Option<String>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Timeout,
    InvalidPng,
    Capture,
    Clipboard,
    Engine,
    Unsupported,
    UnsafeStorage,
    Unavailable,
}
impl Outcome {
    pub fn new(status: Status) -> Self {
        Self {
            status,
            chars: 0,
            reason: None,
            settings_url: (status == Status::PermissionDenied).then(|| PERMISSION_LINK.into()),
        }
    }
    pub fn failed(reason: Failure) -> Self {
        Self {
            reason: Some(reason),
            ..Self::new(Status::Failed)
        }
    }
    pub fn exit_code(&self) -> i32 {
        match self.status {
            Status::Copied => 0,
            Status::Cancelled => 2,
            Status::Empty => 3,
            Status::PermissionDenied => 4,
            Status::InProgress => 5,
            Status::Failed => 6,
            Status::LowConfidence => 7,
        }
    }
}
#[derive(Debug, Clone, Copy)]
pub enum CaptureError {
    Cancelled,
    PermissionDenied,
    Failed(Failure),
}
impl From<CaptureError> for Outcome {
    fn from(e: CaptureError) -> Self {
        match e {
            CaptureError::Cancelled => Self::new(Status::Cancelled),
            CaptureError::PermissionDenied => Self::new(Status::PermissionDenied),
            CaptureError::Failed(e) => Self::failed(e),
        }
    }
}
// The allowlist is encoded in the type: arbitrary providers cannot deserialize.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EngineId {
    #[serde(rename = "macVision")]
    MacVision,
    #[serde(rename = "Tesseract")]
    Tesseract,
    #[serde(rename = "WinRT")]
    WinRt,
}
impl EngineId {
    pub const fn current_platform() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::WinRt
        }
        #[cfg(target_os = "linux")]
        {
            Self::Tesseract
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            Self::MacVision
        }
    }
}
/// In-memory captured region handed from `CaptureDevice` through `Pipeline` to
/// `OcrEngine`. Keeping raw RGBA avoids redundant PNG encode/decode roundtrips
/// on platforms whose capture API already yields raw pixels.
#[derive(Clone, Debug)]
pub enum CapturedImage {
    Png(Vec<u8>),
    Rgba {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
}
impl CapturedImage {
    pub fn from_png(bytes: Vec<u8>) -> Self {
        Self::Png(bytes)
    }
    pub fn from_rgba(width: u32, height: u32, pixels: Vec<u8>) -> Self {
        Self::Rgba {
            width,
            height,
            pixels,
        }
    }
    pub fn to_png(&self) -> Result<Vec<u8>, Failure> {
        match self {
            Self::Png(bytes) => Ok(bytes.clone()),
            Self::Rgba {
                width,
                height,
                pixels,
            } => crate::geometry::rgba_to_png(*width, *height, pixels),
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct RecognizeOptions {
    pub language: String,
    pub secondary_languages: Vec<String>,
    pub min_confidence: f32,
    pub code_mode: bool,
    pub table_mode: bool,
    pub auto_detect_language: bool,
}
pub type OcrOptions = RecognizeOptions;
impl Default for RecognizeOptions {
    fn default() -> Self {
        Self {
            language: String::new(),
            secondary_languages: Vec::new(),
            min_confidence: 0.0,
            code_mode: false,
            table_mode: false,
            auto_detect_language: true,
        }
    }
}
impl RecognizeOptions {
    pub fn new(language: impl Into<String>) -> Self {
        Self {
            language: language.into(),
            secondary_languages: Vec::new(),
            min_confidence: DEFAULT_MIN_CONFIDENCE,
            code_mode: false,
            table_mode: false,
            auto_detect_language: true,
        }
    }
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureOverrides {
    pub collapse_line_breaks: Option<bool>,
    pub smart_reflow: Option<bool>,
    pub code_mode: Option<bool>,
    pub table_mode: Option<bool>,
    pub append: Option<bool>,
    pub write_clipboard: Option<bool>,
    pub language: Option<String>,
    pub secondary_languages: Option<Vec<String>>,
    pub min_confidence: Option<f32>,
}
impl CaptureOverrides {
    pub fn should_write_clipboard(&self) -> bool {
        self.write_clipboard.unwrap_or(true)
    }
}
// Deliberately not Debug/Serialize: never emit recognized text into diagnostics.
pub struct OcrResult {
    pub text: String,
    pub confidence: Option<f64>,
}
pub type Recognition = OcrResult;
pub trait OcrEngine: Send + Sync {
    fn recognize(
        &self,
        image: &CapturedImage,
        options: &RecognizeOptions,
    ) -> Result<Recognition, Failure>;
    fn confidence_threshold(&self) -> Option<f64> {
        None
    }
}
#[async_trait]
pub trait CaptureDevice: Send + Sync {
    async fn capture(&self) -> Result<CapturedImage, CaptureError>;
    async fn capture_last_region(&self) -> Result<CapturedImage, CaptureError> {
        Err(CaptureError::Failed(Failure::Unavailable))
    }
}
pub trait Clipboard: Send + Sync {
    fn write_text(&self, text: &str) -> Result<(), Failure>;
    fn read_text(&self) -> Result<String, Failure> {
        Ok(String::new())
    }
}
pub trait Progress: Send {}
impl Progress for () {}
pub trait Feedback: Send + Sync {
    fn recognizing(&self) -> Box<dyn Progress> {
        Box::new(())
    }
}
impl Feedback for () {}

/// Owned atomic guard survives async moves and releases on unwind/cancellation.
pub struct InFlightGuard(Arc<AtomicBool>);
impl InFlightGuard {
    pub fn acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self(flag.clone()))
    }
}
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub struct Pipeline {
    capture: Arc<dyn CaptureDevice>,
    engine: RwLock<Arc<dyn OcrEngine>>,
    clipboard: Arc<dyn Clipboard>,
    pub in_flight: Arc<AtomicBool>,
    engine_live: Arc<AtomicBool>,
    deadline: Duration,
}
impl Pipeline {
    pub fn new(
        capture: Arc<dyn CaptureDevice>,
        engine: Arc<dyn OcrEngine>,
        clipboard: Arc<dyn Clipboard>,
    ) -> Self {
        Self {
            capture,
            engine: RwLock::new(engine),
            clipboard,
            in_flight: Arc::default(),
            engine_live: Arc::default(),
            deadline: OCR_DEADLINE,
        }
    }
    pub fn set_engine(&self, engine: Arc<dyn OcrEngine>) {
        *self.engine.write().unwrap_or_else(|e| e.into_inner()) = engine;
    }
    pub fn busy(&self) -> bool {
        self.in_flight.load(Ordering::SeqCst) || self.engine_live.load(Ordering::SeqCst)
    }
    pub async fn run(&self, language: String, collapse: bool, feedback: &dyn Feedback) -> Outcome {
        let options = RecognizeOptions::new(language);
        self.run_with_options(&options, collapse, feedback).await
    }
    pub async fn run_with_options(
        &self,
        options: &RecognizeOptions,
        collapse_line_breaks: bool,
        feedback: &dyn Feedback,
    ) -> Outcome {
        self.run_capture_with_overrides(
            options.clone(),
            collapse_line_breaks,
            false,
            false,
            true,
            feedback,
        )
        .await
        .0
    }
    pub async fn run_capture_with_overrides(
        &self,
        opts: OcrOptions,
        collapse_line_breaks: bool,
        smart_reflow: bool,
        append: bool,
        write_clipboard: bool,
        feedback: &dyn Feedback,
    ) -> (Outcome, Option<String>) {
        let Some(_flight) = InFlightGuard::acquire(&self.in_flight) else {
            return (Outcome::new(Status::InProgress), None);
        };
        // A timed-out native call cannot be killed safely. Keep a SECOND lease in
        // that worker; release the request guard but reject further captures until
        // the worker exits. Never accumulate live engines or overlap selection.
        let Some(engine_lease) = InFlightGuard::acquire(&self.engine_live) else {
            return (Outcome::new(Status::InProgress), None);
        };
        let image = match self.capture.capture().await {
            Ok(image) => image,
            Err(e) => return (e.into(), None),
        };
        self.recognize_and_finish(
            image,
            engine_lease,
            opts,
            collapse_line_breaks,
            smart_reflow,
            append,
            write_clipboard,
            feedback,
        )
        .await
    }
    pub async fn run_last_region_with_overrides(
        &self,
        opts: OcrOptions,
        collapse_line_breaks: bool,
        smart_reflow: bool,
        append: bool,
        write_clipboard: bool,
        feedback: &dyn Feedback,
    ) -> (Outcome, Option<String>) {
        let Some(_flight) = InFlightGuard::acquire(&self.in_flight) else {
            return (Outcome::new(Status::InProgress), None);
        };
        let Some(engine_lease) = InFlightGuard::acquire(&self.engine_live) else {
            return (Outcome::new(Status::InProgress), None);
        };
        let image = match self.capture.capture_last_region().await {
            Ok(image) => image,
            Err(e) => return (e.into(), None),
        };
        self.recognize_and_finish(
            image,
            engine_lease,
            opts,
            collapse_line_breaks,
            smart_reflow,
            append,
            write_clipboard,
            feedback,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn run_on_image(
        &self,
        image: CapturedImage,
        opts: OcrOptions,
        collapse_line_breaks: bool,
        smart_reflow: bool,
        append: bool,
        write_clipboard: bool,
        feedback: &dyn Feedback,
    ) -> (Outcome, Option<String>) {
        let Some(_flight) = InFlightGuard::acquire(&self.in_flight) else {
            return (Outcome::new(Status::InProgress), None);
        };
        let Some(engine_lease) = InFlightGuard::acquire(&self.engine_live) else {
            return (Outcome::new(Status::InProgress), None);
        };
        self.recognize_and_finish(
            image,
            engine_lease,
            opts,
            collapse_line_breaks,
            smart_reflow,
            append,
            write_clipboard,
            feedback,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn recognize_and_finish(
        &self,
        image: CapturedImage,
        engine_lease: InFlightGuard,
        options: OcrOptions,
        collapse_line_breaks: bool,
        smart_reflow: bool,
        append: bool,
        write_clipboard: bool,
        feedback: &dyn Feedback,
    ) -> (Outcome, Option<String>) {
        let _progress = feedback.recognizing();
        let engine = self
            .engine
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let threshold = engine.confidence_threshold();
        let min_confidence = options.min_confidence;
        let task = tokio::task::spawn_blocking(move || {
            let _lease = engine_lease;
            validate_captured_image(&image)?;
            engine.recognize(&image, &options)
        });
        let result = match tokio::time::timeout(self.deadline, task).await {
            Err(_) => return (Outcome::failed(Failure::Timeout), None),
            Ok(Err(_)) => return (Outcome::failed(Failure::Engine), None),
            Ok(Ok(Err(e))) => return (Outcome::failed(e), None),
            Ok(Ok(Ok(result))) => result,
        };
        let text = format_recognized_text(&result.text, collapse_line_breaks, smart_reflow);
        if text.is_empty() {
            return (Outcome::new(Status::Empty), None);
        }
        let effective_threshold = if min_confidence.is_finite() {
            (min_confidence > 0.0).then(|| f64::from(min_confidence))
        } else {
            threshold
        };
        if let (Some(confidence), Some(minimum)) = (result.confidence, effective_threshold) {
            if !confidence.is_finite() || confidence < minimum {
                return (Outcome::new(Status::LowConfidence), None);
            }
        }
        if write_clipboard {
            let to_write = if append {
                match self.clipboard.read_text() {
                    Ok(existing) if !existing.is_empty() => format!("{existing}\n{text}"),
                    _ => text.clone(),
                }
            } else {
                text.clone()
            };
            if self.clipboard.write_text(&to_write).is_err() {
                return (Outcome::failed(Failure::Clipboard), None);
            }
        }
        let chars = text.chars().count();
        (
            Outcome {
                chars,
                ..Outcome::new(Status::Copied)
            },
            Some(text),
        )
    }
}

/// Format recognized text according to line-break and reflow preferences:
/// - When `smart_reflow` is `true`, preserve paragraph breaks (`\n\n+`),
///   de-hyphenate soft word breaks across single newlines (`foo-\nbar` ->
///   `foobar`), and join intra-paragraph line wraps with spaces.
/// - Otherwise preserve exact legacy `collapse_line_breaks` vs `trim()` behavior.
pub fn format_recognized_text(raw: &str, collapse_line_breaks: bool, smart_reflow: bool) -> String {
    if !smart_reflow {
        return if collapse_line_breaks {
            raw.split_whitespace().collect::<Vec<_>>().join(" ")
        } else {
            raw.trim().to_owned()
        };
    }
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current_lines: Vec<&str> = Vec::new();
    for line in normalized.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !current_lines.is_empty() {
                paragraphs.push(reflow_paragraph(&current_lines));
                current_lines.clear();
            }
        } else {
            current_lines.push(trimmed);
        }
    }
    if !current_lines.is_empty() {
        paragraphs.push(reflow_paragraph(&current_lines));
    }
    paragraphs.join("\n\n")
}

fn should_dehyphenate(prev: &str, next: &str) -> Option<usize> {
    let first_next = next.chars().next()?;
    if !first_next.is_alphabetic() {
        return None;
    }
    if let Some(stem) = prev.strip_suffix('\u{00AD}') {
        if stem.chars().last().is_some_and(char::is_alphabetic) {
            return Some('\u{00AD}'.len_utf8());
        }
        return None;
    }
    let stem = prev.strip_suffix('-')?;
    let prev_char = stem.chars().last()?;
    if !prev_char.is_alphabetic() {
        return None;
    }
    if first_next.is_lowercase() {
        return Some(1);
    }
    // Also de-hyphenate ALL-CAPS wrapped words (e.g. "RECOG-\nNITION").
    let trailing_word = stem.rsplit(char::is_whitespace).next().unwrap_or("");
    let all_upper = trailing_word.chars().count() >= 2
        && trailing_word
            .chars()
            .all(|c| c.is_alphabetic() && c.is_uppercase());
    if all_upper && first_next.is_uppercase() {
        return Some(1);
    }
    None
}

fn reflow_paragraph(lines: &[&str]) -> String {
    let mut out = String::new();
    for &line in lines {
        if out.is_empty() {
            out.push_str(line);
        } else if let Some(strip_bytes) = should_dehyphenate(&out, line) {
            out.truncate(out.len() - strip_bytes);
            out.push_str(line);
        } else {
            out.push(' ');
            out.push_str(line);
        }
    }
    out
}

/// Decode local image file bytes (PNG, JPEG, WebP, or TIFF) under strict byte,
/// dimension, and allocation bounds into a `CapturedImage`.
pub fn decode_local_image_bytes(bytes: &[u8]) -> Result<CapturedImage, Failure> {
    if bytes.is_empty() || bytes.len() > MAX_CAPTURE_BYTES {
        return Err(Failure::InvalidPng);
    }
    let guessed = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| Failure::InvalidPng)?;
    let fmt = match guessed.format() {
        Some(
            f @ (image::ImageFormat::Png
            | image::ImageFormat::Jpeg
            | image::ImageFormat::WebP
            | image::ImageFormat::Tiff),
        ) => f,
        _ => return Err(Failure::InvalidPng),
    };
    let make_reader = || {
        let mut reader = image::ImageReader::with_format(Cursor::new(bytes), fmt);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_DIMENSION);
        limits.max_image_height = Some(MAX_DIMENSION);
        limits.max_alloc = Some(MAX_PIXELS * 8);
        reader.limits(limits);
        reader
    };
    let (width, height) = make_reader()
        .into_dimensions()
        .map_err(|_| Failure::InvalidPng)?;
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(Failure::InvalidPng);
    }
    let decoded = make_reader().decode().map_err(|_| Failure::InvalidPng)?;
    if fmt == image::ImageFormat::Png {
        Ok(CapturedImage::Png(bytes.to_vec()))
    } else {
        let rgba = decoded.to_rgba8();
        Ok(CapturedImage::Rgba {
            width: rgba.width(),
            height: rgba.height(),
            pixels: rgba.into_raw(),
        })
    }
}

pub fn validate_captured_image(image: &CapturedImage) -> Result<(), Failure> {
    match image {
        CapturedImage::Png(bytes) => validate_png(bytes).map_err(|_| Failure::InvalidPng),
        CapturedImage::Rgba {
            width,
            height,
            pixels,
        } => {
            if *width == 0 || *height == 0 || *width > MAX_DIMENSION || *height > MAX_DIMENSION {
                return Err(Failure::InvalidPng);
            }
            let total_pixels = u64::from(*width) * u64::from(*height);
            if total_pixels > MAX_PIXELS {
                return Err(Failure::InvalidPng);
            }
            let expected_bytes = total_pixels.checked_mul(4).ok_or(Failure::InvalidPng)?;
            if u64::try_from(pixels.len()).ok() != Some(expected_bytes) {
                return Err(Failure::InvalidPng);
            }
            Ok(())
        }
    }
}

fn png_reader_with_limits(bytes: &[u8]) -> image::ImageReader<Cursor<&[u8]>> {
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_PIXELS * 8);
    reader.limits(limits);
    reader
}

pub fn validate_png(bytes: &[u8]) -> Result<(), &'static str> {
    if bytes.len() > MAX_BYTES || !crate::geometry::is_png(bytes) {
        return Err("invalid_png");
    }
    // Dimensions are checked BEFORE allocating a decoded image. Apply decoder
    // limits to BOTH the dimension probe (which parses pre-IDAT chunks) and
    // the full decode; a successful signature alone proves nothing.
    let (width, height) = png_reader_with_limits(bytes)
        .into_dimensions()
        .map_err(|_| "invalid_png")?;
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err("invalid_png");
    }
    png_reader_with_limits(bytes)
        .decode()
        .map_err(|_| "invalid_png")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicUsize, Mutex};
    pub fn png() -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 2)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }
    #[test]
    fn truncated_png_is_rejected_before_engine() {
        assert!(validate_png(b"\x89PNG\r\n\x1a\n").is_err());
    }
    #[test]
    fn oversized_input_is_rejected_before_engine() {
        let mut bytes = vec![0; MAX_BYTES + 1];
        bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        assert!(validate_png(&bytes).is_err());
    }
    #[test]
    fn valid_png_and_oversized_dimensions() {
        assert!(validate_png(&png()).is_ok());
        let mut buffer = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(MAX_DIMENSION + 1, 1)
            .write_to(&mut buffer, image::ImageFormat::Png)
            .unwrap();
        let bytes = buffer.into_inner();
        assert_eq!(
            image::ImageReader::with_format(Cursor::new(&bytes), image::ImageFormat::Png)
                .into_dimensions()
                .unwrap(),
            (MAX_DIMENSION + 1, 1)
        );
        assert!(validate_png(&bytes).is_err());
        let mut truncated = png();
        truncated.truncate(truncated.len() / 2);
        assert!(validate_png(&truncated).is_err());
    }
    #[test]
    fn png_dimension_probe_enforces_decoder_limits() {
        for (w, h) in [(MAX_DIMENSION + 1, 1), (1, MAX_DIMENSION + 1)] {
            let mut buffer = Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(w, h)
                .write_to(&mut buffer, image::ImageFormat::Png)
                .unwrap();
            let bytes = buffer.into_inner();
            // Sanity check: an un-limited reader accepts the oversized dimensions.
            assert_eq!(
                image::ImageReader::with_format(Cursor::new(&bytes), image::ImageFormat::Png)
                    .into_dimensions()
                    .unwrap(),
                (w, h)
            );
            // The limited dimension probe must reject it directly.
            assert!(png_reader_with_limits(&bytes).into_dimensions().is_err());
            assert!(validate_png(&bytes).is_err());
        }
    }
    struct Capture {
        image: CapturedImage,
        count: Arc<AtomicUsize>,
        error: Option<CaptureError>,
    }
    #[async_trait]
    impl CaptureDevice for Capture {
        async fn capture(&self) -> Result<CapturedImage, CaptureError> {
            self.count.fetch_add(1, Ordering::SeqCst);
            self.error.map_or_else(|| Ok(self.image.clone()), Err)
        }
    }
    struct Engine {
        text: &'static str,
        confidence: Option<f64>,
        delay: Duration,
        count: Arc<AtomicUsize>,
        panic: bool,
    }
    impl OcrEngine for Engine {
        fn recognize(&self, _: &CapturedImage, _: &RecognizeOptions) -> Result<OcrResult, Failure> {
            self.count.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(self.delay);
            assert!(!self.panic, "synthetic engine panic");
            Ok(OcrResult {
                text: self.text.into(),
                confidence: self.confidence,
            })
        }
        fn confidence_threshold(&self) -> Option<f64> {
            Some(0.5)
        }
    }
    #[derive(Default)]
    struct Clip {
        text: Mutex<String>,
        fail: bool,
    }
    impl Clipboard for Clip {
        fn write_text(&self, text: &str) -> Result<(), Failure> {
            if self.fail {
                return Err(Failure::Clipboard);
            }
            *self.text.lock().unwrap() = text.into();
            Ok(())
        }
        fn read_text(&self) -> Result<String, Failure> {
            if self.fail {
                return Err(Failure::Clipboard);
            }
            Ok(self.text.lock().unwrap().clone())
        }
    }
    fn fixture(
        text: &'static str,
        confidence: Option<f64>,
        fail: bool,
    ) -> (Pipeline, Arc<Clip>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let captures = Arc::new(AtomicUsize::new(0));
        let engines = Arc::new(AtomicUsize::new(0));
        let clip = Arc::new(Clip {
            fail,
            ..Clip::default()
        });
        (
            Pipeline::new(
                Arc::new(Capture {
                    image: CapturedImage::from_png(png()),
                    count: captures.clone(),
                    error: None,
                }),
                Arc::new(Engine {
                    text,
                    confidence,
                    delay: Duration::ZERO,
                    count: engines.clone(),
                    panic: false,
                }),
                clip.clone(),
            ),
            clip,
            captures,
            engines,
        )
    }
    #[tokio::test]
    async fn copies_text_only_and_collapses_lines() {
        let (p, clip, _, _) = fixture("hello\nworld", Some(0.9), false);
        let out = p.run("en-US".into(), true, &()).await;
        assert_eq!(out.status, Status::Copied);
        assert_eq!(out.chars, 11);
        assert_eq!(*clip.text.lock().unwrap(), "hello world");
    }
    #[tokio::test]
    async fn no_confidence_can_never_be_low_confidence() {
        let (p, _, _, _) = fixture("hello", None, false);
        assert_eq!(p.run("en".into(), false, &()).await.status, Status::Copied);
    }
    #[tokio::test]
    async fn empty_low_confidence_and_clipboard_failure_do_not_copy() {
        for (text, confidence, fail, expected) in [
            (" ", None, false, Status::Empty),
            ("text", Some(0.1), false, Status::LowConfidence),
            ("text", None, true, Status::Failed),
        ] {
            let (p, clip, _, _) = fixture(text, confidence, fail);
            let out = p.run("en".into(), false, &()).await;
            assert_eq!(out.status, expected);
            assert!(clip.text.lock().unwrap().is_empty());
            if fail {
                assert_eq!(out.reason, Some(Failure::Clipboard));
            }
        }
    }
    #[tokio::test]
    async fn malformed_capture_never_reaches_engine() {
        let (mut p, _, _, engines) = fixture("text", None, false);
        p.capture = Arc::new(Capture {
            image: CapturedImage::from_png(b"\x89PNG\r\n\x1a\n".to_vec()),
            count: Arc::default(),
            error: None,
        });
        assert_eq!(
            p.run("en".into(), false, &()).await.reason,
            Some(Failure::InvalidPng)
        );
        assert_eq!(engines.load(Ordering::SeqCst), 0);
    }
    #[tokio::test]
    async fn capture_outcomes_are_typed() {
        for (error, status) in [
            (CaptureError::Cancelled, Status::Cancelled),
            (CaptureError::PermissionDenied, Status::PermissionDenied),
            (CaptureError::Failed(Failure::Capture), Status::Failed),
        ] {
            let (mut p, _, _, engines) = fixture("text", None, false);
            p.capture = Arc::new(Capture {
                image: CapturedImage::from_png(vec![]),
                count: Arc::default(),
                error: Some(error),
            });
            let out = p.run("en".into(), false, &()).await;
            assert_eq!(out.status, status);
            assert_eq!(engines.load(Ordering::SeqCst), 0);
            assert!(!p.busy());
            if status == Status::PermissionDenied {
                assert_eq!(out.settings_url.as_deref(), Some(PERMISSION_LINK));
            }
        }
    }
    #[tokio::test]
    async fn hung_engine_times_out_releases_request_but_prevents_overlap() {
        let (mut p, _, captures, engines) = fixture("text", None, false);
        p.deadline = Duration::from_millis(10);
        p.set_engine(Arc::new(Engine {
            text: "text",
            confidence: None,
            delay: Duration::from_millis(150),
            count: engines,
            panic: false,
        }));
        assert_eq!(
            p.run("en".into(), false, &()).await.reason,
            Some(Failure::Timeout)
        );
        assert!(!p.in_flight.load(Ordering::SeqCst));
        assert!(p.busy());
        assert_eq!(
            p.run("en".into(), false, &()).await.status,
            Status::InProgress
        );
        assert_eq!(captures.load(Ordering::SeqCst), 1);
        // The engine thread releases its lease asynchronously; poll for it to
        // clear rather than sleeping a fixed margin (a fixed sleep flaked on
        // loaded CI runners where the 150ms engine delay + scheduling could
        // exceed the 180ms sleep).
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while p.busy() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!p.busy());
    }
    #[tokio::test]
    async fn engine_panic_releases_both_leases() {
        let (p, _, _, engines) = fixture("text", None, false);
        p.set_engine(Arc::new(Engine {
            text: "",
            confidence: None,
            delay: Duration::ZERO,
            count: engines,
            panic: true,
        }));
        assert_eq!(
            p.run("en".into(), false, &()).await.reason,
            Some(Failure::Engine)
        );
        assert!(!p.busy());
    }
    #[tokio::test]
    async fn set_engine_replaces_failing_engine_at_runtime() {
        struct Unsupported;
        impl OcrEngine for Unsupported {
            fn recognize(
                &self,
                _: &CapturedImage,
                _: &RecognizeOptions,
            ) -> Result<OcrResult, Failure> {
                Err(Failure::Unsupported)
            }
        }
        let (p, clip, _, engines) = fixture("recovered", Some(0.9), false);
        p.set_engine(Arc::new(Unsupported));
        let failed = p.run("en-US".into(), false, &()).await;
        assert_eq!(failed.status, Status::Failed);
        assert_eq!(failed.reason, Some(Failure::Unsupported));
        assert!(clip.text.lock().unwrap().is_empty());

        p.set_engine(Arc::new(Engine {
            text: "recovered",
            confidence: Some(0.9),
            delay: Duration::ZERO,
            count: engines,
            panic: false,
        }));
        let ok = p.run("en-US".into(), false, &()).await;
        assert_eq!(ok.status, Status::Copied);
        assert_eq!(*clip.text.lock().unwrap(), "recovered");
    }
    #[tokio::test]
    async fn rgba_captured_image_validates_without_png_decode_and_rejects_bad_lengths() {
        let (mut p, clip, _, engines) = fixture("rgba-ok", Some(0.9), false);
        p.capture = Arc::new(Capture {
            image: CapturedImage::from_rgba(2, 2, vec![255; 16]),
            count: Arc::default(),
            error: None,
        });
        let ok = p.run("en-US".into(), false, &()).await;
        assert_eq!(ok.status, Status::Copied);
        assert_eq!(*clip.text.lock().unwrap(), "rgba-ok");
        assert_eq!(engines.load(Ordering::SeqCst), 1);

        p.capture = Arc::new(Capture {
            image: CapturedImage::from_rgba(2, 2, vec![255; 12]),
            count: Arc::default(),
            error: None,
        });
        let bad = p.run("en-US".into(), false, &()).await;
        assert_eq!(bad.status, Status::Failed);
        assert_eq!(bad.reason, Some(Failure::InvalidPng));
        assert_eq!(engines.load(Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn min_confidence_option_controls_low_confidence_gating() {
        let (p, clip, _, _) = fixture("hex-0xdeadbeef", Some(0.35), false);
        let strict = RecognizeOptions {
            language: "en-US".into(),
            min_confidence: 0.5,
            ..RecognizeOptions::default()
        };
        assert_eq!(
            p.run_with_options(&strict, false, &()).await.status,
            Status::LowConfidence
        );
        assert!(clip.text.lock().unwrap().is_empty());

        let relaxed = RecognizeOptions {
            language: "en-US".into(),
            min_confidence: 0.25,
            ..RecognizeOptions::default()
        };
        assert_eq!(
            p.run_with_options(&relaxed, false, &()).await.status,
            Status::Copied
        );
        assert_eq!(*clip.text.lock().unwrap(), "hex-0xdeadbeef");

        let (p2, clip2, _, _) = fixture("any-conf", Some(0.05), false);
        let disabled = RecognizeOptions {
            language: "en-US".into(),
            min_confidence: 0.0,
            ..RecognizeOptions::default()
        };
        assert_eq!(
            p2.run_with_options(&disabled, false, &()).await.status,
            Status::Copied
        );
        assert_eq!(*clip2.text.lock().unwrap(), "any-conf");
    }
    #[test]
    fn ocr_options_default_enables_auto_detect_and_zeros_other_fields() {
        let opts = OcrOptions::default();
        assert!(opts.language.is_empty());
        assert!(opts.secondary_languages.is_empty());
        assert_eq!(opts.min_confidence, 0.0);
        assert!(!opts.code_mode);
        assert!(!opts.table_mode);
        assert!(opts.auto_detect_language);

        let named = RecognizeOptions::new("en-US");
        assert_eq!(named.language, "en-US");
        assert_eq!(named.min_confidence, DEFAULT_MIN_CONFIDENCE);
        assert!(named.auto_detect_language);
        assert!(!named.code_mode);
        assert!(!named.table_mode);
    }
    #[test]
    fn format_recognized_text_handles_legacy_and_smart_reflow() {
        // Legacy modes preserved verbatim.
        assert_eq!(
            format_recognized_text("  hello\nworld  ", false, false),
            "hello\nworld"
        );
        assert_eq!(
            format_recognized_text("  hello\n\nworld  ", true, false),
            "hello world"
        );
        // Smart reflow: preserves paragraph breaks, joins single wraps, de-hyphenates.
        let sample = "This is a recog-\nnition test across\ntwo lines.\n\nSecond para-\ngraph with a dash -\nand a number item-\n1 plus ALL-\nCAPS.";
        assert_eq!(
            format_recognized_text(sample, false, true),
            "This is a recognition test across two lines.\n\nSecond paragraph with a dash - and a number item- 1 plus ALLCAPS."
        );
        // CRLF and multiple blank lines collapse to clean double-newline paragraph breaks.
        assert_eq!(
            format_recognized_text("first-\r\nword\r\n\r\n\r\nnext\r\nline", true, true),
            "firstword\n\nnext line"
        );
        // Soft hyphen U+00AD is always stripped when joining alphabetic tokens.
        assert_eq!(
            format_recognized_text("soft\u{00AD}\nhyphen", false, true),
            "softhyphen"
        );
        // Whitespace-only input returns empty string.
        assert_eq!(format_recognized_text("  \n \r\n\t ", false, true), "");
    }
    #[test]
    fn decode_local_image_bytes_supports_png_jpeg_webp_tiff_and_rejects_bad_inputs() {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            4,
            3,
            image::Rgb([12, 34, 56]),
        ));
        for fmt in [
            image::ImageFormat::Png,
            image::ImageFormat::Jpeg,
            image::ImageFormat::WebP,
            image::ImageFormat::Tiff,
        ] {
            let mut buf = Cursor::new(Vec::new());
            img.write_to(&mut buf, fmt).unwrap();
            let decoded = decode_local_image_bytes(&buf.into_inner()).unwrap();
            assert!(validate_captured_image(&decoded).is_ok());
            if fmt == image::ImageFormat::Png {
                assert!(matches!(decoded, CapturedImage::Png(_)));
            } else {
                assert!(matches!(
                    decoded,
                    CapturedImage::Rgba {
                        width: 4,
                        height: 3,
                        ..
                    }
                ));
            }
        }
        // Empty, non-image, and oversized buffers are rejected.
        assert_eq!(
            decode_local_image_bytes(&[]).unwrap_err(),
            Failure::InvalidPng
        );
        assert_eq!(
            decode_local_image_bytes(b"plain text, not an image").unwrap_err(),
            Failure::InvalidPng
        );
        let mut oversized = vec![0u8; MAX_CAPTURE_BYTES + 1];
        oversized[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        assert_eq!(
            decode_local_image_bytes(&oversized).unwrap_err(),
            Failure::InvalidPng
        );
    }
    #[tokio::test]
    async fn run_capture_with_overrides_supports_append_reflow_and_no_clipboard() {
        let (p, clip, _, _) = fixture("recog-\nnition", Some(0.9), false);
        *clip.text.lock().unwrap() = "existing".into();

        // Append mode reads existing clipboard and joins with newline.
        let (out, text) = p
            .run_capture_with_overrides(
                RecognizeOptions::new("en-US"),
                false,
                true,
                true,
                true,
                &(),
            )
            .await;
        assert_eq!(out.status, Status::Copied);
        assert_eq!(out.chars, "recognition".chars().count());
        assert_eq!(text.as_deref(), Some("recognition"));
        assert_eq!(*clip.text.lock().unwrap(), "existing\nrecognition");

        // write_clipboard = false returns recognized text without mutating clipboard.
        let (out_no_clip, text_no_clip) = p
            .run_capture_with_overrides(
                RecognizeOptions::new("en-US"),
                false,
                true,
                false,
                false,
                &(),
            )
            .await;
        assert_eq!(out_no_clip.status, Status::Copied);
        assert_eq!(text_no_clip.as_deref(), Some("recognition"));
        assert_eq!(*clip.text.lock().unwrap(), "existing\nrecognition");
    }
    #[tokio::test]
    async fn run_on_image_and_last_region_bypass_or_delegate_capture() {
        let (p, clip, captures, engines) = fixture("from-image", Some(0.95), false);
        let (out, text) = p
            .run_on_image(
                CapturedImage::from_png(png()),
                RecognizeOptions::new("en-US"),
                false,
                false,
                false,
                true,
                &(),
            )
            .await;
        assert_eq!(out.status, Status::Copied);
        assert_eq!(text.as_deref(), Some("from-image"));
        assert_eq!(*clip.text.lock().unwrap(), "from-image");
        assert_eq!(captures.load(Ordering::SeqCst), 0);
        assert_eq!(engines.load(Ordering::SeqCst), 1);

        // Default CaptureDevice::capture_last_region returns Unavailable.
        let (last_out, last_text) = p
            .run_last_region_with_overrides(
                RecognizeOptions::new("en-US"),
                false,
                false,
                false,
                true,
                &(),
            )
            .await;
        assert_eq!(last_out.status, Status::Failed);
        assert_eq!(last_out.reason, Some(Failure::Unavailable));
        assert!(last_text.is_none());
    }
    #[test]
    fn guard_releases_on_panic_and_rejects_second_acquire() {
        let flag = Arc::default();
        let _ = std::panic::catch_unwind(|| {
            let _guard = InFlightGuard::acquire(&flag).unwrap();
            assert!(InFlightGuard::acquire(&flag).is_none());
            panic!("synthetic");
        });
        assert!(!flag.load(Ordering::SeqCst));
    }
    #[test]
    fn outcome_contract_has_all_statuses_and_no_content() {
        for (status, name, code) in [
            (Status::Copied, "copied", 0),
            (Status::Cancelled, "cancelled", 2),
            (Status::Empty, "empty", 3),
            (Status::PermissionDenied, "permission_denied", 4),
            (Status::InProgress, "in_progress", 5),
            (Status::Failed, "failed", 6),
            (Status::LowConfidence, "low_confidence", 7),
        ] {
            let out = Outcome::new(status);
            let json = serde_json::to_value(&out).unwrap();
            assert_eq!(json["status"], name);
            assert_eq!(out.exit_code(), code);
            assert!(json.get("text").is_none());
        }
    }
    #[test]
    fn remote_engine_is_rejected() {
        assert!(serde_json::from_str::<EngineId>("\"https://remote.example\"").is_err());
    }
}
