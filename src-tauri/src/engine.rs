//! Only native, on-device engines ship: Apple Vision (macOS), Tesseract (Linux)
//! and `Windows.Media.Ocr` (Windows). No provider resolution, remote overrides,
//! helpers or IPC image files exist here.
use crate::core::{CapturedImage, EngineId, Failure, OcrEngine, OcrResult, RecognizeOptions};
use std::sync::Arc;
// Vision candidate confidence is 0..1, NOT comparable to Tesseract's scale.
pub const VISION_MIN_CONFIDENCE: f64 = 0.5;
pub fn create(id: EngineId) -> Result<Arc<dyn OcrEngine>, Failure> {
    #[cfg(target_os = "macos")]
    if id == EngineId::MacVision {
        return Ok(Arc::new(MacVision));
    }
    #[cfg(target_os = "linux")]
    if id == EngineId::Tesseract {
        return Ok(Arc::new(TesseractEngine));
    }
    #[cfg(target_os = "windows")]
    if id == EngineId::WinRt {
        return Ok(Arc::new(WinRtEngine));
    }
    let _ = id;
    Err(Failure::Unsupported)
}
pub fn languages() -> Result<Vec<String>, Failure> {
    #[cfg(target_os = "macos")]
    {
        mac::languages()
    }
    #[cfg(target_os = "linux")]
    {
        linux::languages()
    }
    #[cfg(target_os = "windows")]
    {
        winrt::languages()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err(Failure::Unsupported)
    }
}
#[cfg(target_os = "macos")]
pub struct MacVision;
#[cfg(target_os = "macos")]
impl OcrEngine for MacVision {
    fn recognize(
        &self,
        image: &CapturedImage,
        options: &RecognizeOptions,
    ) -> Result<OcrResult, Failure> {
        mac::recognize(image, options)
    }
    fn confidence_threshold(&self) -> Option<f64> {
        Some(VISION_MIN_CONFIDENCE)
    }
}
#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use objc2::{rc::autoreleasepool, AnyThread, ClassType};
    use objc2_foundation::{NSArray, NSData, NSDictionary, NSProcessInfo, NSString};
    use objc2_vision::{
        VNImageRequestHandler, VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
    };
    pub fn languages() -> Result<Vec<String>, Failure> {
        autoreleasepool(|_| {
            let request = VNRecognizeTextRequest::new();
            request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
            // SAFETY: a freshly initialized, thread-local request; framework returns
            // owned strings. No object is shared across worker threads.
            let languages = unsafe { request.supportedRecognitionLanguagesAndReturnError() }
                .map_err(|_| Failure::Engine)?;
            Ok(languages.iter().map(|s| s.to_string()).collect())
        })
    }
    pub fn recognize(
        image: &CapturedImage,
        options: &RecognizeOptions,
    ) -> Result<OcrResult, Failure> {
        autoreleasepool(|_| {
            let request = VNRecognizeTextRequest::new();
            request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
            request.setUsesLanguageCorrection(true);
            let mut langs = vec![options.language.as_str()];
            for sec in &options.secondary_languages {
                if !sec.is_empty() && !langs.contains(&sec.as_str()) {
                    langs.push(sec.as_str());
                }
            }
            let ns_langs: Vec<_> = langs.into_iter().map(NSString::from_str).collect();
            request.setRecognitionLanguages(&NSArray::from_retained_slice(&ns_langs));
            // automaticallyDetectsLanguage requires macOS 13+; Info.plist
            // targets macOS 12.0, so gate at runtime via NSProcessInfo.
            let macos_13_or_newer = NSProcessInfo::processInfo()
                .operatingSystemVersion()
                .majorVersion
                >= 13;
            if macos_13_or_newer && options.secondary_languages.is_empty() {
                request.setAutomaticallyDetectsLanguage(true);
            }
            let owned_png;
            let png_bytes: &[u8] = match image {
                CapturedImage::Png(bytes) => bytes.as_slice(),
                CapturedImage::Rgba { .. } => {
                    owned_png = image.to_png()?;
                    &owned_png
                }
            };
            let data = NSData::with_bytes(png_bytes);
            let handler = VNImageRequestHandler::initWithData_options(
                VNImageRequestHandler::alloc(),
                &data,
                &NSDictionary::new(),
            );
            // Synchronous: perform, THEN inspect results. Caller is spawn_blocking.
            // Drop NSError without formatting it: it may contain image information.
            handler
                .performRequests_error(&NSArray::<VNRequest>::from_slice(&[request.as_super()]))
                .map_err(|_| Failure::Engine)?;
            let observations = request.results().ok_or(Failure::Engine)?;
            let mut lines = Vec::new();
            let mut confidences = Vec::new();
            for observation in observations.iter() {
                if let Some(candidate) = observation.topCandidates(1).firstObject() {
                    lines.push(candidate.string().to_string());
                    confidences.push(f64::from(candidate.confidence()));
                }
            }
            let confidence = (!confidences.is_empty())
                .then(|| confidences.iter().sum::<f64>() / confidences.len() as f64);
            Ok(OcrResult {
                text: lines.join("\n"),
                confidence,
            })
        })
    }
}
/// Decode a `CapturedImage` once (zero PNG decoding for `Rgba`) for engines
/// that consume raw pixel frames.
#[cfg(any(target_os = "linux", test))]
fn decode_captured_image(image: &CapturedImage) -> Result<image::DynamicImage, Failure> {
    match image {
        CapturedImage::Png(bytes) => {
            let mut reader = image::ImageReader::with_format(
                std::io::Cursor::new(bytes),
                image::ImageFormat::Png,
            );
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(crate::core::MAX_DIMENSION);
            limits.max_image_height = Some(crate::core::MAX_DIMENSION);
            limits.max_alloc = Some(crate::core::MAX_PIXELS * 8);
            reader.limits(limits);
            reader.decode().map_err(|_| Failure::InvalidPng)
        }
        CapturedImage::Rgba {
            width,
            height,
            pixels,
        } => image::RgbaImage::from_raw(*width, *height, pixels.clone())
            .map(image::DynamicImage::ImageRgba8)
            .ok_or(Failure::InvalidPng),
    }
}

/// Mean luminance of the 1-pixel perimeter of a grayscale image.
#[cfg(any(target_os = "linux", test))]
fn border_mean_luma(gray: &image::GrayImage) -> u8 {
    let (w, h) = gray.dimensions();
    if w == 0 || h == 0 {
        return 255;
    }
    let mut sum: u64 = 0;
    let mut count: u64 = 0;
    for x in 0..w {
        sum += u64::from(gray.get_pixel(x, 0).0[0]);
        count += 1;
        if h > 1 {
            sum += u64::from(gray.get_pixel(x, h - 1).0[0]);
            count += 1;
        }
    }
    for y in 1..h.saturating_sub(1) {
        sum += u64::from(gray.get_pixel(0, y).0[0]);
        count += 1;
        if w > 1 {
            sum += u64::from(gray.get_pixel(w - 1, y).0[0]);
            count += 1;
        }
    }
    sum.checked_div(count).map_or(255, |v| v as u8)
}

/// Preprocess a captured image into a 1-bpp grayscale frame for Tesseract:
/// 1. Detect dark-mode UI (light text on dark background) and invert so
///    Tesseract always sees dark ink on a light background.
/// 2. Upscale small desktop crops (< 120 px tall or < 200 px wide) 2×–3×
///    bounded by `MAX_DIMENSION` / `MAX_PIXELS`.
/// 3. Add a 16 px quiet border matching the background luminance so glyphs
///    near the crop boundary are not clipped.
#[cfg(any(target_os = "linux", test))]
fn preprocess_for_tesseract(img: &image::DynamicImage) -> (u32, u32, Vec<u8>) {
    let mut gray = img.to_luma8();
    let (w, h) = gray.dimensions();
    if w == 0 || h == 0 {
        return (w, h, gray.into_raw());
    }
    let border_luma = border_mean_luma(&gray);
    let total_sum: u64 = gray.as_raw().iter().map(|&p| u64::from(p)).sum();
    let mean_luma = (total_sum / (u64::from(w) * u64::from(h))) as u8;
    if border_luma < 128 && mean_luma < 128 {
        for p in gray.as_mut() {
            *p = 255 - *p;
        }
    }
    if h < 120 || w < 200 {
        let desired_scale: u32 = if h < 48 { 3 } else { 2 };
        let mut scale = desired_scale;
        while scale > 1 {
            let sw = u64::from(w) * u64::from(scale);
            let sh = u64::from(h) * u64::from(scale);
            if sw <= u64::from(crate::core::MAX_DIMENSION)
                && sh <= u64::from(crate::core::MAX_DIMENSION)
                && sw * sh <= crate::core::MAX_PIXELS
            {
                break;
            }
            scale -= 1;
        }
        if scale > 1 {
            gray = image::imageops::resize(
                &gray,
                w * scale,
                h * scale,
                image::imageops::FilterType::CatmullRom,
            );
        }
    }
    const PAD: u32 = 16;
    let (gw, gh) = gray.dimensions();
    let pw = u64::from(gw) + u64::from(PAD) * 2;
    let ph = u64::from(gh) + u64::from(PAD) * 2;
    if pw <= u64::from(crate::core::MAX_DIMENSION)
        && ph <= u64::from(crate::core::MAX_DIMENSION)
        && pw * ph <= crate::core::MAX_PIXELS
    {
        let bg = border_mean_luma(&gray);
        let fill = if bg >= 200 { 255 } else { bg };
        let mut padded = image::GrayImage::from_pixel(pw as u32, ph as u32, image::Luma([fill]));
        image::imageops::overlay(&mut padded, &gray, i64::from(PAD), i64::from(PAD));
        (padded.width(), padded.height(), padded.into_raw())
    } else {
        (gw, gh, gray.into_raw())
    }
}

/// Mirror of `tessdata::is_plain_language`: refuse anything that is not a plain
/// single-token language identifier before passing it to libtesseract when
/// `datapath` is `None`.
#[cfg(any(target_os = "linux", test))]
fn is_plain_language(lang: &str) -> bool {
    !lang.is_empty()
        && !lang.starts_with('.')
        && lang
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Map a configured language tag onto the code tesseract's traineddata
/// files are named after (ISO 639-2/T), so a config written for macOS
/// Vision keeps working on Linux: `en-US`, `fr-CA` and `de` all have to
/// find `eng`, `fra` and `deu`.
///
/// Only the primary BCP-47 subtag is considered (`fr-CA` → `fr`), while a
/// `traineddata` code keeps its underscore (`chi_sim` → itself).
///
/// An unrecognised tag is returned with only its primary subtag (`xx-YY` →
/// `xx`) so the engine fails loudly at init. It is never rewritten to
/// English: copying text in the wrong language is worse than copying
/// nothing, and a silent fallback would turn a missing language pack into
/// plausible-looking garbage. Codes that name more than one model are
/// deliberately not guessed — `zh` would have to pick chi_sim or chi_tra,
/// and `sr` would have to pick srp (Cyrillic) or srp_latn (Latin), where
/// guessing puts the wrong *script* on the clipboard with no error. Those
/// must be configured as the traineddata code itself.
#[cfg(any(target_os = "linux", test))]
fn normalize_linux_tag(code: &str) -> String {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return "eng".to_owned();
    }
    let primary = trimmed
        .split('-')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let mapped = match primary.as_str() {
        "en" | "us" => "eng",
        "af" => "afr",
        "ar" => "ara",
        "bg" => "bul",
        "bn" => "ben",
        "ca" => "cat",
        "cs" => "ces",
        "cy" => "cym",
        "da" => "dan",
        "de" | "deu" | "ger" => "deu",
        "el" => "ell",
        "es" => "spa",
        "et" => "est",
        "eu" => "eus",
        "fa" => "fas",
        "fi" => "fin",
        "fr" | "fra" | "fre" => "fra",
        "ga" => "gle",
        "gl" => "glg",
        "gu" => "guj",
        "he" => "heb",
        "hi" => "hin",
        "hr" => "hrv",
        "hu" => "hun",
        "hy" => "hye",
        "id" => "ind",
        "is" => "isl",
        "it" => "ita",
        "ja" => "jpn",
        "ka" => "kat",
        "kk" => "kaz",
        "km" => "khm",
        "kn" => "kan",
        "ko" => "kor",
        "ky" => "kir",
        "lo" => "lao",
        "lt" => "lit",
        "lv" => "lav",
        "mk" => "mkd",
        "ml" => "mal",
        "mn" => "mon",
        "mr" => "mar",
        "ms" => "msa",
        "mt" => "mlt",
        "my" => "mya",
        "ne" => "nep",
        "nl" => "nld",
        "no" => "nor",
        "pa" => "pan",
        "pl" => "pol",
        "pt" => "por",
        "ro" => "ron",
        "ru" => "rus",
        "si" => "sin",
        "sk" => "slk",
        "sl" => "slv",
        "sq" => "sqi",
        "sv" => "swe",
        "sw" => "swa",
        "ta" => "tam",
        "te" => "tel",
        "th" => "tha",
        "tl" => "fil",
        "tr" => "tur",
        "uk" => "ukr",
        "ur" => "urd",
        "uz" => "uzb",
        "vi" => "vie",
        other => return other.to_owned(),
    };
    mapped.to_owned()
}

/// Convert a resolved tessdata directory to a UTF-8 `String` without lossy
/// U+FFFD replacement so non-UTF-8 `TESSDATA_PREFIX` values fail cleanly to
/// `None` instead of passing a corrupted path to libtesseract.
#[cfg(any(target_os = "linux", test))]
fn path_to_utf8(path: &std::path::Path) -> Option<String> {
    path.to_str().map(str::to_owned)
}

#[cfg(any(target_os = "linux", test))]
fn normalize(code: &str) -> String {
    normalize_linux_tag(code)
}

#[cfg(any(target_os = "linux", test))]
fn datapath_for(dirs: &[std::path::PathBuf], lang: &str) -> Option<String> {
    dirs.iter()
        .filter(|d| crate::tessdata::has_language(d, lang))
        .find_map(|d| path_to_utf8(d))
}

/// Join a primary Tesseract language code with deduplicated, resolved secondary
/// language codes using Tesseract's `+` multi-language syntax (`eng+deu`).
#[cfg(any(target_os = "linux", test))]
fn join_tesseract_languages(
    primary: &str,
    secondary: &[String],
    mut resolve_secondary: impl FnMut(&str) -> Option<String>,
) -> String {
    let mut langs = vec![primary.to_owned()];
    for raw in secondary {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(code) = resolve_secondary(trimmed) {
            if !code.is_empty() && !langs.contains(&code) {
                langs.push(code);
            }
        }
    }
    langs.join("+")
}

/// Resolve `(tesseract_lang_spec, optional_datapath)` for `options` against
/// `dirs`, skipping empty/whitespace-only secondary entries and validating
/// language tokens with `is_plain_language` whenever `datapath` is `None`.
#[cfg(any(target_os = "linux", test))]
fn resolve_tesseract_spec(
    options: &RecognizeOptions,
    dirs: &[std::path::PathBuf],
) -> Result<(String, Option<String>), Failure> {
    let language = options.language.as_str();
    let (primary, datapath) = if let Some(exact) = datapath_for(dirs, language) {
        (language.to_owned(), Some(exact))
    } else {
        let lang = normalize(language);
        let datapath = datapath_for(dirs, &lang);
        (lang, datapath)
    };
    if datapath.is_none() && !is_plain_language(&primary) {
        return Err(Failure::Engine);
    }
    let resolved_dir = datapath.as_deref().map(std::path::Path::new);
    let mut resolved_secondaries = Vec::with_capacity(options.secondary_languages.len());
    for raw in &options.secondary_languages {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(dir) = resolved_dir {
            if crate::tessdata::has_language(dir, trimmed) {
                resolved_secondaries.push(trimmed.to_owned());
            } else {
                let norm = normalize_linux_tag(trimmed);
                if crate::tessdata::has_language(dir, &norm) {
                    resolved_secondaries.push(norm);
                }
            }
        } else if datapath_for(dirs, trimmed).is_some() {
            resolved_secondaries.push(trimmed.to_owned());
        } else {
            let norm = normalize_linux_tag(trimmed);
            if !is_plain_language(&norm) {
                return Err(Failure::Engine);
            }
            resolved_secondaries.push(norm);
        }
    }
    let lang = join_tesseract_languages(&primary, &resolved_secondaries, |code| {
        Some(code.to_owned())
    });
    Ok((lang, datapath))
}

#[cfg(target_os = "linux")]
pub(crate) fn normalize_linux_language(code: &str) -> String {
    linux::normalize(code)
}

#[cfg(target_os = "linux")]
pub struct TesseractEngine;
#[cfg(target_os = "linux")]
impl OcrEngine for TesseractEngine {
    fn recognize(
        &self,
        image: &CapturedImage,
        options: &RecognizeOptions,
    ) -> Result<OcrResult, Failure> {
        linux::recognize(image, options)
    }
    fn confidence_threshold(&self) -> Option<f64> {
        // Tesseract exposes word-level confidences but the Rust binding does
        // not surface them per line; gate only on emptiness, not confidence.
        None
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    pub(super) fn normalize(code: &str) -> String {
        super::normalize(code)
    }

    /// `TESSDATA_PREFIX`, if the environment sets a non-empty value.
    pub(super) fn env_prefix() -> Option<std::path::PathBuf> {
        std::env::var_os("TESSDATA_PREFIX")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
    }

    pub fn languages() -> Result<Vec<String>, Failure> {
        languages_in(&crate::tessdata::search_dirs(env_prefix().as_deref()))
    }

    pub(super) fn languages_in(dirs: &[std::path::PathBuf]) -> Result<Vec<String>, Failure> {
        let langs = crate::tessdata::languages_in(dirs);
        if langs.is_empty() {
            Err(Failure::Unsupported)
        } else {
            Ok(langs)
        }
    }

    /// The data directory handed to libtesseract for `lang`, or `None` when
    /// nothing on this host holds `<lang>.traineddata` (the library's own
    /// resolution then applies).
    ///
    /// A bundled libtesseract carries its BUILD distro's compiled-in prefix —
    /// Debian's `/usr/share/tesseract-ocr/5/tessdata` — and that directory does
    /// not exist on Arch/Fedora, where the same files live in
    /// `/usr/share/tessdata`. With a NULL datapath the init therefore fails on
    /// those distributions and every capture reports `reason: engine` after the
    /// selection already succeeded. Always resolve explicitly; see
    /// `linux_tests::an_unusable_tessdata_prefix_does_not_break_ocr`.
    #[cfg(test)]
    pub(super) fn datapath_for(dirs: &[std::path::PathBuf], lang: &str) -> Option<String> {
        super::datapath_for(dirs, lang)
    }

    pub fn recognize(
        image: &CapturedImage,
        options: &RecognizeOptions,
    ) -> Result<OcrResult, Failure> {
        recognize_in(
            image,
            options,
            &crate::tessdata::search_dirs(env_prefix().as_deref()),
        )
    }

    /// The same initialization/recognition path, with host discovery supplied by
    /// the caller. No engine override: always the local Tesseract implementation.
    pub(super) fn recognize_in(
        image: &CapturedImage,
        options: &RecognizeOptions,
        dirs: &[std::path::PathBuf],
    ) -> Result<OcrResult, Failure> {
        let (lang, datapath) = resolve_tesseract_spec(options, dirs)?;
        let decoded = decode_captured_image(image)?;
        let (width, height, gray) = preprocess_for_tesseract(&decoded);
        let width = i32::try_from(width).map_err(|_| Failure::Engine)?;
        let height = i32::try_from(height).map_err(|_| Failure::Engine)?;
        // tesseract's API is builder-style: set_frame/set_variable consume self.
        let mut tess = tesseract::Tesseract::new(datapath.as_deref(), Some(&lang))
            .map_err(|_| Failure::Engine)?
            .set_frame(&gray, width, height, 1, width)
            .map_err(|_| Failure::Engine)?
            .set_variable("user_defined_dpi", "300")
            .map_err(|_| Failure::Engine)?;
        let text = tess.get_text().map_err(|_| Failure::Engine)?;
        Ok(OcrResult {
            text,
            confidence: None,
        })
    }
}

/// Proportionally fit `(width, height)` inside `max_dim × max_dim`, returning
/// `Some((scaled_w, scaled_h))` only when downscaling is needed (each output
/// dimension clamped to `1..=max_dim`).
#[cfg(any(target_os = "windows", test))]
fn fit_max_dimension(width: u32, height: u32, max_dim: u32) -> Option<(u32, u32)> {
    if max_dim == 0 || (width <= max_dim && height <= max_dim) {
        return None;
    }
    let scale = f64::from(max_dim) / f64::from(width.max(height));
    let scaled_w = ((f64::from(width) * scale).round() as u32).clamp(1, max_dim);
    let scaled_h = ((f64::from(height) * scale).round() as u32).clamp(1, max_dim);
    Some((scaled_w, scaled_h))
}

/// Compute target dimensions for `Windows.Media.Ocr`: downscale images exceeding
/// `max_dim`, and upscale tiny crops (< 64 px tall) bounded by `max_dim` and
/// `MAX_PIXELS`.
#[cfg(any(target_os = "windows", test))]
fn fit_winrt_dimensions(width: u32, height: u32, max_dim: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 || max_dim == 0 {
        return None;
    }
    if width > max_dim || height > max_dim {
        return fit_max_dimension(width, height, max_dim);
    }
    const MIN_HEIGHT: u32 = 64;
    if height < MIN_HEIGHT {
        let desired = (f64::from(MIN_HEIGHT) / f64::from(height)).ceil().min(3.0);
        let max_by_dim = f64::from(max_dim) / f64::from(width.max(height));
        let max_by_pixels =
            (crate::core::MAX_PIXELS as f64 / (f64::from(width) * f64::from(height))).sqrt();
        let scale = desired.min(max_by_dim).min(max_by_pixels);
        if scale > 1.0 {
            let scaled_w = ((f64::from(width) * scale).round() as u32).clamp(1, max_dim);
            let scaled_h = ((f64::from(height) * scale).round() as u32).clamp(1, max_dim);
            if (scaled_w > width || scaled_h > height)
                && u64::from(scaled_w) * u64::from(scaled_h) <= crate::core::MAX_PIXELS
            {
                return Some((scaled_w, scaled_h));
            }
        }
    }
    None
}

/// Convert tightly-packed RGBA8 pixels into BGRA8 premultiplied alpha for
/// `SoftwareBitmap::CreateCopyWithAlphaFromBuffer`.
#[cfg(any(target_os = "windows", test))]
fn rgba_to_bgra_premultiplied(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.as_chunks::<4>().0 {
        let a = u16::from(px[3]);
        if a == 255 {
            out.extend_from_slice(&[px[2], px[1], px[0], 255]);
        } else if a == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
        } else {
            let b = ((u16::from(px[2]) * a + 127) / 255) as u8;
            let g = ((u16::from(px[1]) * a + 127) / 255) as u8;
            let r = ((u16::from(px[0]) * a + 127) / 255) as u8;
            out.extend_from_slice(&[b, g, r, px[3]]);
        }
    }
    out
}

/// Choose the resampling filter for WinRT RGBA preprocessing: always use
/// `Triangle` when downscaling either dimension (including wide tiny strips
/// whose width exceeds `max_dim`), and `CatmullRom` only when upscaling.
#[cfg(any(target_os = "windows", test))]
fn winrt_resize_filter(
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
) -> image::imageops::FilterType {
    if target_w < src_w || target_h < src_h {
        image::imageops::FilterType::Triangle
    } else {
        image::imageops::FilterType::CatmullRom
    }
}

/// Whether `winrt::recognize` may fall back to `TryCreateFromUserProfileLanguages()`
/// when `TryCreateFromLanguage` fails for `requested`. Only an empty tag or the
/// default `"en-US"` may fall back; explicit non-default languages must fail
/// loudly with `Failure::Engine` instead of silently OCRing in the OS language.
#[cfg(any(target_os = "windows", test))]
fn winrt_allows_profile_fallback(requested: &str) -> bool {
    let trimmed = requested.trim();
    trimmed.is_empty() || trimmed == "en-US"
}

/// Resolve a WinRT OCR engine for `requested`: empty tags use the user profile
/// languages directly; `"en-US"` tries `from_lang` and falls back to
/// `from_profile`; any explicit non-default language uses `from_lang` only.
#[cfg(any(target_os = "windows", test))]
fn resolve_winrt_engine<E>(
    requested: &str,
    from_lang: impl FnOnce(&str) -> Option<E>,
    from_profile: impl FnOnce() -> Option<E>,
) -> Result<E, Failure> {
    let trimmed = requested.trim();
    let engine = if trimmed.is_empty() {
        from_profile()
    } else {
        from_lang(trimmed).or_else(|| {
            winrt_allows_profile_fallback(trimmed)
                .then(from_profile)
                .flatten()
        })
    };
    engine.ok_or(Failure::Engine)
}

/// Prepare a raw RGBA8 region directly for WinRT `SoftwareBitmap` without any
/// PNG encode/decode: scale down above `max_dim`, upscale+pad tiny crops
/// (< 64 px tall), and convert RGBA8 -> BGRA8 premultiplied.
#[cfg(any(target_os = "windows", test))]
fn prepare_winrt_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
    max_dim: u32,
) -> Result<(u32, u32, Vec<u8>), Failure> {
    let expected = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4))
        .ok_or(Failure::InvalidPng)?;
    if width == 0 || height == 0 || u64::try_from(rgba.len()).ok() != Some(expected) {
        return Err(Failure::InvalidPng);
    }
    let tiny = height < 64;
    if let Some((sw, sh)) = fit_winrt_dimensions(width, height, max_dim) {
        let img =
            image::RgbaImage::from_raw(width, height, rgba.to_vec()).ok_or(Failure::InvalidPng)?;
        let downscaling = sw < width || sh < height;
        let filter = winrt_resize_filter(width, height, sw, sh);
        let resized = image::imageops::resize(&img, sw, sh, filter);
        const PAD: u32 = 12;
        if tiny && !downscaling {
            let pw = u64::from(sw) + u64::from(PAD) * 2;
            let ph = u64::from(sh) + u64::from(PAD) * 2;
            if pw <= u64::from(max_dim)
                && ph <= u64::from(max_dim)
                && pw * ph <= crate::core::MAX_PIXELS
            {
                let fill = *resized.get_pixel(0, 0);
                let mut padded = image::RgbaImage::from_pixel(pw as u32, ph as u32, fill);
                image::imageops::overlay(&mut padded, &resized, i64::from(PAD), i64::from(PAD));
                let bgra = rgba_to_bgra_premultiplied(padded.as_raw());
                return Ok((padded.width(), padded.height(), bgra));
            }
        }
        let bgra = rgba_to_bgra_premultiplied(resized.as_raw());
        Ok((resized.width(), resized.height(), bgra))
    } else {
        Ok((width, height, rgba_to_bgra_premultiplied(rgba)))
    }
}

#[cfg(target_os = "windows")]
pub struct WinRtEngine;
#[cfg(target_os = "windows")]
impl OcrEngine for WinRtEngine {
    fn recognize(
        &self,
        image: &CapturedImage,
        options: &RecognizeOptions,
    ) -> Result<OcrResult, Failure> {
        winrt::recognize(image, options)
    }
    fn confidence_threshold(&self) -> Option<f64> {
        // This windows-rs binding does not surface per-word confidence, so gate
        // only on emptiness (same as Tesseract), never on a fabricated value.
        None
    }
}

#[cfg(target_os = "windows")]
mod winrt {
    use super::*;
    use windows::{
        Globalization::Language,
        Graphics::Imaging::{
            BitmapAlphaMode, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat,
            BitmapTransform, ColorManagementMode, ExifOrientationMode, SoftwareBitmap,
        },
        Media::Ocr::OcrEngine,
        Storage::Streams::{DataWriter, InMemoryRandomAccessStream},
    };

    pub fn languages() -> Result<Vec<String>, Failure> {
        let languages = OcrEngine::AvailableRecognizerLanguages().map_err(|_| Failure::Engine)?;
        let mut out = Vec::new();
        for i in 0..languages.Size().map_err(|_| Failure::Engine)? {
            let lang = languages.GetAt(i).map_err(|_| Failure::Engine)?;
            out.push(lang.LanguageTag().map_err(|_| Failure::Engine)?.to_string());
        }
        Ok(out)
    }

    /// Build a WinRT `SoftwareBitmap` directly from raw RGBA8 pixels (zero PNG
    /// encode/decode) or from a PNG byte slice via `BitmapDecoder`, enforcing
    /// `OcrEngine::MaxImageDimension` and upscaling tiny crops.
    fn software_bitmap(image: &CapturedImage) -> Result<SoftwareBitmap, Failure> {
        let max_dim = OcrEngine::MaxImageDimension().map_err(|_| Failure::Engine)?;
        match image {
            CapturedImage::Rgba {
                width,
                height,
                pixels,
            } => {
                let (out_w, out_h, bgra) = prepare_winrt_rgba(*width, *height, pixels, max_dim)?;
                let w = i32::try_from(out_w).map_err(|_| Failure::Engine)?;
                let h = i32::try_from(out_h).map_err(|_| Failure::Engine)?;
                let writer = DataWriter::new().map_err(|_| Failure::Engine)?;
                writer.WriteBytes(&bgra).map_err(|_| Failure::Engine)?;
                let buffer = writer.DetachBuffer().map_err(|_| Failure::Engine)?;
                SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
                    &buffer,
                    BitmapPixelFormat::Bgra8,
                    w,
                    h,
                    BitmapAlphaMode::Premultiplied,
                )
                .map_err(|_| Failure::Engine)
            }
            CapturedImage::Png(png) => {
                let stream = InMemoryRandomAccessStream::new().map_err(|_| Failure::Engine)?;
                let writer = DataWriter::CreateDataWriter(&stream).map_err(|_| Failure::Engine)?;
                writer.WriteBytes(png).map_err(|_| Failure::Engine)?;
                writer
                    .StoreAsync()
                    .map_err(|_| Failure::Engine)?
                    .join()
                    .map_err(|_| Failure::Engine)?;
                writer
                    .FlushAsync()
                    .map_err(|_| Failure::Engine)?
                    .join()
                    .map_err(|_| Failure::Engine)?;
                stream.Seek(0).map_err(|_| Failure::Engine)?;
                let decoder = BitmapDecoder::CreateAsync(&stream)
                    .map_err(|_| Failure::Engine)?
                    .join()
                    .map_err(|_| Failure::Engine)?;
                let width = decoder.PixelWidth().map_err(|_| Failure::Engine)?;
                let height = decoder.PixelHeight().map_err(|_| Failure::Engine)?;
                if let Some((scaled_w, scaled_h)) = fit_winrt_dimensions(width, height, max_dim) {
                    let transform = BitmapTransform::new().map_err(|_| Failure::Engine)?;
                    transform
                        .SetScaledWidth(scaled_w)
                        .map_err(|_| Failure::Engine)?;
                    transform
                        .SetScaledHeight(scaled_h)
                        .map_err(|_| Failure::Engine)?;
                    transform
                        .SetInterpolationMode(BitmapInterpolationMode::Fant)
                        .map_err(|_| Failure::Engine)?;
                    decoder
                        .GetSoftwareBitmapTransformedAsync(
                            BitmapPixelFormat::Bgra8,
                            BitmapAlphaMode::Premultiplied,
                            &transform,
                            ExifOrientationMode::IgnoreExifOrientation,
                            ColorManagementMode::DoNotColorManage,
                        )
                        .map_err(|_| Failure::Engine)?
                        .join()
                        .map_err(|_| Failure::Engine)
                } else {
                    decoder
                        .GetSoftwareBitmapConvertedAsync(
                            BitmapPixelFormat::Bgra8,
                            BitmapAlphaMode::Premultiplied,
                        )
                        .map_err(|_| Failure::Engine)?
                        .join()
                        .map_err(|_| Failure::Engine)
                }
            }
        }
    }

    pub fn recognize(
        image: &CapturedImage,
        options: &RecognizeOptions,
    ) -> Result<OcrResult, Failure> {
        let bitmap = software_bitmap(image)?;
        // Prefer the requested language; only fall back to user-profile
        // languages when empty or default "en-US" so an explicit uninstalled
        // non-default language fails loudly with Failure::Engine.
        let engine = resolve_winrt_engine(
            &options.language,
            |tag| {
                Language::CreateLanguage(&tag.into())
                    .ok()
                    .and_then(|lang| OcrEngine::TryCreateFromLanguage(&lang).ok())
            },
            || OcrEngine::TryCreateFromUserProfileLanguages().ok(),
        )?;
        let result = engine
            .RecognizeAsync(&bitmap)
            .map_err(|_| Failure::Engine)?
            .join()
            .map_err(|_| Failure::Engine)?;
        let lines = result.Lines().map_err(|_| Failure::Engine)?;
        let mut text = Vec::new();
        for i in 0..lines.Size().map_err(|_| Failure::Engine)? {
            let line = lines.GetAt(i).map_err(|_| Failure::Engine)?;
            if let Ok(t) = line.Text() {
                let t = t.to_string();
                if !t.trim().is_empty() {
                    text.push(t);
                }
            }
        }
        Ok(OcrResult {
            text: text.join("\n"),
            confidence: None,
        })
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    #[test]
    fn vision_enumerates_runtime_languages_and_recognizes_in_memory_blank_png() {
        let langs = languages().unwrap();
        assert!(langs.iter().any(|s| s == "en-US"));
        let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            500,
            120,
            image::Rgb([255, 255, 255]),
        ));
        let mut buffer = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut buffer, image::ImageFormat::Png)
            .unwrap();
        let engine = create(EngineId::MacVision).unwrap();
        let result = engine
            .recognize(
                &CapturedImage::from_png(buffer.into_inner()),
                &RecognizeOptions::new("en-US"),
            )
            .unwrap();
        assert!(result.text.is_empty());
        assert!(result.confidence.is_none());
    }
    #[test]
    fn vision_recognizes_synthetic_text_without_a_helper_or_capture_file() {
        // Tiny public-domain-style bitmap glyphs, expanded into a synthetic PNG.
        // Only synthetic pixels are used; never inspect a real desktop in tests.
        let glyphs: [[u8; 7]; 5] = [
            [17, 17, 17, 31, 17, 17, 17], // H
            [31, 16, 16, 30, 16, 16, 31], // E
            [16, 16, 16, 16, 16, 16, 31], // L
            [16, 16, 16, 16, 16, 16, 31], // L
            [14, 17, 17, 17, 17, 17, 14], // O
        ];
        let mut image = image::RgbImage::from_pixel(400, 120, image::Rgb([255, 255, 255]));
        for (g, glyph) in glyphs.iter().enumerate() {
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..5 {
                    if bits & (1 << (4 - col)) != 0 {
                        for dy in 0..8 {
                            for dx in 0..8 {
                                image.put_pixel(
                                    (40 + g * 56 + col * 8 + dx) as u32,
                                    (30 + row * 8 + dy) as u32,
                                    image::Rgb([0, 0, 0]),
                                );
                            }
                        }
                    }
                }
            }
        }
        let mut buffer = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut buffer, image::ImageFormat::Png)
            .unwrap();
        let result = create(EngineId::MacVision)
            .unwrap()
            .recognize(
                &CapturedImage::from_png(buffer.into_inner()),
                &RecognizeOptions::new("en-US"),
            )
            .unwrap();
        assert!(
            result.text.to_uppercase().contains("HELLO"),
            "synthetic text recognition failed (content deliberately omitted)"
        );
        assert!(result.confidence.is_some_and(|v| (0.0..=1.0).contains(&v)));
    }
    #[test]
    fn non_shipped_allowlisted_engines_fail_explicitly() {
        assert!(matches!(
            create(EngineId::Tesseract),
            Err(Failure::Unsupported)
        ));
        assert!(matches!(create(EngineId::WinRt), Err(Failure::Unsupported)));
    }
}

#[cfg(test)]
mod common_tests {
    use super::*;

    #[test]
    fn fit_max_dimension_downscales_proportionally_and_clamps_to_at_least_one() {
        assert_eq!(fit_max_dimension(1920, 1080, 2600), None);
        assert_eq!(fit_max_dimension(2600, 2600, 2600), None);
        assert_eq!(fit_max_dimension(3840, 2160, 0), None);
        assert_eq!(fit_max_dimension(3840, 2160, 2600), Some((2600, 1463)));
        assert_eq!(fit_max_dimension(1080, 3840, 2600), Some((731, 2600)));
        assert_eq!(fit_max_dimension(5000, 5000, 2600), Some((2600, 2600)));
        assert_eq!(fit_max_dimension(16_384, 1, 2600), Some((2600, 1)));
        assert_eq!(fit_max_dimension(1, 16_384, 2600), Some((1, 2600)));
    }

    #[test]
    fn fit_winrt_dimensions_upscales_tiny_crops_and_bounds_by_max_dim() {
        assert_eq!(fit_winrt_dimensions(800, 200, 2600), None);
        assert_eq!(fit_winrt_dimensions(3840, 2160, 2600), Some((2600, 1463)));
        // 100x24 -> 3x -> 300x72 (>= 64px tall).
        assert_eq!(fit_winrt_dimensions(100, 24, 2600), Some((300, 72)));
        // 200x40 -> 2x -> 400x80.
        assert_eq!(fit_winrt_dimensions(200, 40, 2600), Some((400, 80)));
        // Very wide tiny strip capped by max_dim.
        let wide = fit_winrt_dimensions(2000, 24, 2600).unwrap();
        assert!(wide.0 <= 2600 && wide.1 > 24);
    }

    #[test]
    fn prepare_winrt_rgba_converts_bgra_and_pads_tiny_crops() {
        let rgba = vec![10, 20, 30, 255, 200, 100, 50, 128];
        assert_eq!(
            rgba_to_bgra_premultiplied(&rgba),
            vec![30, 20, 10, 255, 25, 50, 100, 128]
        );
        // Normal crop: zero resize, direct BGRA conversion.
        let normal = [10, 20, 30, 255].repeat(100 * 80);
        let (w, h, bgra) = prepare_winrt_rgba(100, 80, &normal, 2600).unwrap();
        assert_eq!((w, h), (100, 80));
        assert_eq!(&bgra[..4], &[30, 20, 10, 255]);
        // Tiny crop: upscaled + 12px border on each side.
        let tiny = [240, 240, 240, 255].repeat(80 * 24);
        let (tw, th, _) = prepare_winrt_rgba(80, 24, &tiny, 2600).unwrap();
        assert_eq!((tw, th), (80 * 3 + 24, 24 * 3 + 24));
    }

    #[test]
    fn preprocess_for_tesseract_upscales_pads_and_inverts_dark_mode() {
        // Dark terminal crop (100x30): black background (16) with white stroke (240).
        let mut dark = image::RgbaImage::from_pixel(100, 30, image::Rgba([16, 16, 16, 255]));
        for y in 14..16 {
            for x in 20..80 {
                dark.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
            }
        }
        let (w, h, pixels) = preprocess_for_tesseract(&image::DynamicImage::ImageRgba8(dark));
        // 3x upscale (< 48px tall) + 16px border on each side.
        assert_eq!((w, h), (100 * 3 + 32, 30 * 3 + 32));
        assert_eq!(pixels.len(), (w * h) as usize);
        // Dark background was inverted to bright (>= 230) so border is light.
        assert!(
            pixels[0] >= 230,
            "expected inverted light border, got {}",
            pixels[0]
        );
        // Center stroke was inverted to dark (<= 40).
        let center_min = ((h / 2).saturating_sub(2)..=(h / 2 + 2))
            .map(|y| pixels[(y * w + (w / 2)) as usize])
            .min()
            .unwrap();
        assert!(
            center_min <= 40,
            "expected dark text after inversion, got {center_min}"
        );

        // Light background large crop (300x200): not inverted, not upscaled, only padded.
        let light = image::RgbaImage::from_pixel(300, 200, image::Rgba([250, 250, 250, 255]));
        let (lw, lh, lpx) = preprocess_for_tesseract(&image::DynamicImage::ImageRgba8(light));
        assert_eq!((lw, lh), (332, 232));
        assert_eq!(lpx[0], 255);
    }

    #[test]
    fn join_tesseract_languages_dedupes_and_filters_unresolved_secondary() {
        let joined = join_tesseract_languages(
            "eng",
            &[
                "eng".to_owned(),
                "de".to_owned(),
                "deu".to_owned(),
                "missing".to_owned(),
                "jpn".to_owned(),
            ],
            |raw| match raw {
                "de" | "deu" => Some("deu".to_owned()),
                "jpn" => Some("jpn".to_owned()),
                "eng" => Some("eng".to_owned()),
                _ => None,
            },
        );
        assert_eq!(joined, "eng+deu+jpn");
    }

    #[test]
    fn decode_captured_image_handles_rgba_directly() {
        let img = CapturedImage::from_rgba(4, 3, vec![255; 4 * 3 * 4]);
        let decoded = decode_captured_image(&img).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (4, 3));
    }

    #[test]
    fn tesseract_spec_skips_empty_secondary_and_validates_unpacked_tokens() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("tessdata");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("fra.traineddata"), b"synthetic").unwrap();
        std::fs::write(dir.join("eng.traineddata"), b"synthetic").unwrap();

        // Empty / whitespace-only secondary languages must NOT normalize to "eng".
        let opts = RecognizeOptions {
            language: "fra".into(),
            secondary_languages: vec!["".into(), "   ".into(), "\t\n".into()],
            min_confidence: crate::core::DEFAULT_MIN_CONFIDENCE,
        };
        let (lang, datapath) = resolve_tesseract_spec(&opts, std::slice::from_ref(&dir)).unwrap();
        assert_eq!(lang, "fra");
        assert_eq!(datapath.as_deref(), dir.to_str());

        // With no discovered tessdata (datapath == None), empty/whitespace secondaries
        // are still skipped, while valid plain tokens pass through normalized.
        let opts_unpacked = RecognizeOptions {
            language: "fr-CA".into(),
            secondary_languages: vec!["".into(), "  ".into(), "de-DE".into(), "deu".into()],
            min_confidence: crate::core::DEFAULT_MIN_CONFIDENCE,
        };
        let (lang, datapath) = resolve_tesseract_spec(&opts_unpacked, &[]).unwrap();
        assert_eq!(lang, "fra+deu");
        assert_eq!(datapath, None);

        // Leading-hyphen tags must NOT normalize to "eng" or bypass validation.
        for bad in ["-bad", "---", "-../../etc", " -foo"] {
            assert_eq!(
                normalize_linux_tag(bad),
                "",
                "leading-hyphen tag {bad:?} must not fall back to eng"
            );
            assert_eq!(
                resolve_tesseract_spec(&RecognizeOptions::new(bad), std::slice::from_ref(&dir)),
                Err(Failure::Engine),
                "leading-hyphen primary {bad:?} must fail even when eng is installed"
            );
            assert_eq!(
                resolve_tesseract_spec(&RecognizeOptions::new(bad), &[]),
                Err(Failure::Engine),
                "leading-hyphen primary {bad:?} must fail when datapath is None"
            );
            let bad_sec_with_dir = RecognizeOptions {
                language: "fra".into(),
                secondary_languages: vec![bad.into()],
                min_confidence: crate::core::DEFAULT_MIN_CONFIDENCE,
            };
            let (lang, resolved_dp) =
                resolve_tesseract_spec(&bad_sec_with_dir, std::slice::from_ref(&dir)).unwrap();
            assert_eq!(
                lang, "fra",
                "leading-hyphen secondary {bad:?} must not inject eng"
            );
            assert_eq!(resolved_dp.as_deref(), dir.to_str());

            let bad_sec_unpacked = RecognizeOptions {
                language: "fra".into(),
                secondary_languages: vec![bad.into()],
                min_confidence: crate::core::DEFAULT_MIN_CONFIDENCE,
            };
            assert_eq!(
                resolve_tesseract_spec(&bad_sec_unpacked, &[]),
                Err(Failure::Engine),
                "leading-hyphen secondary {bad:?} must fail when datapath is None"
            );
        }

        // When datapath is None, non-plain primary or secondary tokens (path traversal
        // or `+` injection) must be rejected before reaching Tesseract::new.
        for bad in ["../eng", "eng/../../etc", "eng+deu", ".hidden", "a b"] {
            let bad_primary = RecognizeOptions::new(bad);
            assert_eq!(
                resolve_tesseract_spec(&bad_primary, &[]),
                Err(Failure::Engine),
                "bad primary {bad:?} must fail"
            );
            let bad_secondary = RecognizeOptions {
                language: "eng".into(),
                secondary_languages: vec![bad.into()],
                min_confidence: crate::core::DEFAULT_MIN_CONFIDENCE,
            };
            assert_eq!(
                resolve_tesseract_spec(&bad_secondary, &[]),
                Err(Failure::Engine),
                "bad secondary {bad:?} must fail"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn datapath_rejects_non_utf8_paths_without_lossy_replacement() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let non_utf8 = std::path::Path::new(OsStr::from_bytes(b"/tmp/tessdata-\xff"));
        assert_eq!(path_to_utf8(non_utf8), None);
        let valid = std::path::Path::new("/tmp/tessdata-valid");
        assert_eq!(path_to_utf8(valid).as_deref(), Some("/tmp/tessdata-valid"));

        // On filesystems that allow non-UTF-8 directory names (e.g. Linux
        // ext4/tmpfs), verify datapath_for skips a non-UTF-8 matching dir and
        // falls through to a subsequent valid UTF-8 directory.
        let t = tempfile::tempdir().unwrap();
        let fallback = t.path().join("utf8-tessdata");
        std::fs::create_dir(&fallback).unwrap();
        std::fs::write(fallback.join("eng.traineddata"), b"synthetic").unwrap();
        let mut raw_bytes = t.path().as_os_str().as_bytes().to_vec();
        raw_bytes.extend_from_slice(b"/tessdata-\xff");
        let non_utf8_dir = std::path::PathBuf::from(OsStr::from_bytes(&raw_bytes));
        if std::fs::create_dir(&non_utf8_dir).is_ok() {
            std::fs::write(non_utf8_dir.join("eng.traineddata"), b"synthetic").unwrap();
            assert_eq!(
                datapath_for(&[non_utf8_dir, fallback.clone()], "eng").as_deref(),
                fallback.to_str()
            );
        }
    }

    #[test]
    fn winrt_engine_resolution_restricts_profile_fallback_to_empty_and_default() {
        // Explicit language succeeds directly without calling profile fallback.
        let mut profile_called = false;
        let resolved = resolve_winrt_engine(
            "ja-JP",
            |tag| Some(format!("lang:{tag}")),
            || {
                profile_called = true;
                Some("profile".to_owned())
            },
        );
        assert_eq!(resolved, Ok("lang:ja-JP".to_owned()));
        assert!(!profile_called);

        // Explicit non-default language that fails TryCreateFromLanguage MUST fail
        // with Failure::Engine instead of silently falling back to OS profile.
        let mut profile_called = false;
        let failed = resolve_winrt_engine(
            "ja-JP",
            |_| None::<String>,
            || {
                profile_called = true;
                Some("profile".to_owned())
            },
        );
        assert_eq!(failed, Err(Failure::Engine));
        assert!(!profile_called);

        // Default "en-US" falls back to profile languages when unavailable.
        let fallback_default =
            resolve_winrt_engine("en-US", |_| None, || Some("profile".to_owned()));
        assert_eq!(fallback_default, Ok("profile".to_owned()));

        // Empty / whitespace language uses profile languages directly.
        let mut lang_called = false;
        let fallback_empty = resolve_winrt_engine(
            "   ",
            |_| {
                lang_called = true;
                Some("lang".to_owned())
            },
            || Some("profile".to_owned()),
        );
        assert_eq!(fallback_empty, Ok("profile".to_owned()));
        assert!(!lang_called);
    }

    #[test]
    fn winrt_resize_filter_uses_triangle_for_downscale_including_wide_tiny_strips() {
        // Wide tiny strip: height < 64, width > max_dim -> downscales with Triangle.
        assert_eq!(fit_winrt_dimensions(3000, 40, 2600), Some((2600, 35)));
        assert!(matches!(
            winrt_resize_filter(3000, 40, 2600, 35),
            image::imageops::FilterType::Triangle
        ));
        // Normal downscale -> Triangle.
        assert!(matches!(
            winrt_resize_filter(3840, 2160, 2600, 1463),
            image::imageops::FilterType::Triangle
        ));
        // Tiny upscale -> CatmullRom.
        assert!(matches!(
            winrt_resize_filter(100, 24, 300, 72),
            image::imageops::FilterType::CatmullRom
        ));
        // End-to-end prepare_winrt_rgba on wide tiny strip stays within max_dim (no padding).
        let strip = [10, 20, 30, 255].repeat(3000 * 40);
        let (w, h, bgra) = prepare_winrt_rgba(3000, 40, &strip, 2600).unwrap();
        assert_eq!((w, h), (2600, 35));
        assert_eq!(bgra.len(), (w * h * 4) as usize);
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "engine_linux_tests.rs"]
mod linux_tests;
