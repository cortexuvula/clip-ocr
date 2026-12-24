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
/// Bounding-box annotated text fragment in top-down coordinates (`y = 0` at top),
/// used to reconstruct multi-column/table layouts across Apple Vision, WinRT,
/// and Tesseract.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TextBox {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub text: String,
}

/// Group bounding-boxed text fragments into visual rows and tab-separated
/// columns. Scale-invariant (works for normalized 0..1 Vision boxes as well as
/// pixel boxes from WinRT `OcrWord` and Tesseract TSV).
pub(crate) fn reconstruct_table_rows(items: &[TextBox]) -> String {
    let mut valid: Vec<&TextBox> = items
        .iter()
        .filter(|b| {
            !b.text.trim().is_empty()
                && b.x.is_finite()
                && b.y.is_finite()
                && b.w.is_finite()
                && b.h.is_finite()
                && b.w >= 0.0
                && b.h > 0.0
        })
        .collect();
    if valid.is_empty() {
        return String::new();
    }

    // Estimate typical single-character width across all boxes (scale-invariant).
    let mut char_widths: Vec<f64> = valid
        .iter()
        .filter_map(|b| {
            let chars = b.text.trim().chars().count();
            (chars > 0 && b.w > 0.0).then_some(b.w / chars as f64)
        })
        .collect();
    char_widths.sort_by(|a, b| a.total_cmp(b));
    let median_char_w = if char_widths.is_empty() {
        None
    } else {
        Some(char_widths[char_widths.len() / 2])
    };

    // Sort top-to-bottom by vertical center, tie-breaking left-to-right.
    valid.sort_by(|a, b| {
        let ca = a.y + a.h * 0.5;
        let cb = b.y + b.h * 0.5;
        ca.total_cmp(&cb).then_with(|| a.x.total_cmp(&b.x))
    });

    // Cluster into visual rows using vertical center proximity / overlap.
    struct Row<'a> {
        items: Vec<&'a TextBox>,
        center_sum: f64,
        height_sum: f64,
        min_y: f64,
        max_y: f64,
    }
    let mut rows: Vec<Row<'_>> = Vec::new();
    for item in valid {
        let cy = item.y + item.h * 0.5;
        let bottom = item.y + item.h;
        let fits_last = rows.last().is_some_and(|row| {
            let n = row.items.len() as f64;
            let avg_cy = row.center_sum / n;
            let avg_h = row.height_sum / n;
            let center_close = (cy - avg_cy).abs() <= avg_h.max(item.h) * 0.55;
            let overlap = bottom.min(row.max_y) - item.y.max(row.min_y);
            let min_h = avg_h.min(item.h);
            let vertical_overlap = min_h > 0.0 && overlap >= min_h * 0.4;
            center_close || vertical_overlap
        });
        if fits_last {
            let row = rows.last_mut().expect("checked is_some");
            row.items.push(item);
            row.center_sum += cy;
            row.height_sum += item.h;
            row.min_y = row.min_y.min(item.y);
            row.max_y = row.max_y.max(bottom);
        } else {
            rows.push(Row {
                items: vec![item],
                center_sum: cy,
                height_sum: item.h,
                min_y: item.y,
                max_y: bottom,
            });
        }
    }

    let mut output_lines = Vec::with_capacity(rows.len());
    for mut row in rows {
        row.items.sort_by(|a, b| a.x.total_cmp(&b.x));
        let avg_h = row.height_sum / row.items.len() as f64;
        let char_w = median_char_w.unwrap_or(avg_h * 0.5);
        let tab_gap = (char_w * 2.0).max(avg_h * 0.75);

        let mut line = String::new();
        let mut prev_right: Option<f64> = None;
        for item in row.items {
            let text = item.text.trim();
            if text.is_empty() {
                continue;
            }
            if let Some(right) = prev_right {
                let gap = item.x - right;
                if gap >= tab_gap {
                    line.push('\t');
                } else {
                    line.push(' ');
                }
            }
            line.push_str(text);
            prev_right = Some(item.x + item.w);
        }
        if !line.is_empty() {
            output_lines.push(line);
        }
    }
    output_lines.join("\n")
}

/// Parse Tesseract's 12-column TSV output (`get_tsv_text`) into word-level
/// [`TextBox`] entries (`level == 5`, columns 6..=9 and 11).
#[cfg(any(target_os = "linux", test))]
fn parse_tesseract_tsv(tsv: &str) -> Vec<TextBox> {
    let mut boxes = Vec::new();
    for line in tsv.lines().skip(1) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 || cols[0].trim() != "5" {
            continue;
        }
        let text = cols[11].trim();
        if text.is_empty() {
            continue;
        }
        let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
            cols[6].trim().parse::<f64>(),
            cols[7].trim().parse::<f64>(),
            cols[8].trim().parse::<f64>(),
            cols[9].trim().parse::<f64>(),
        ) else {
            continue;
        };
        if w > 0.0 && h > 0.0 {
            boxes.push(TextBox {
                x,
                y,
                w,
                h,
                text: text.to_owned(),
            });
        }
    }
    boxes
}

/// Decode any QR codes in a grayscale image using pure-Rust `rqrr`, returning
/// deduplicated non-empty payloads joined by newlines.
fn decode_qr_from_gray(gray: image::GrayImage) -> Option<String> {
    let mut prepared = rqrr::PreparedImage::prepare(gray);
    let grids = prepared.detect_grids();
    let mut payloads: Vec<String> = Vec::new();
    for grid in grids {
        if let Ok((_meta, content)) = grid.decode() {
            let trimmed = content.trim();
            if !trimmed.is_empty() && !payloads.iter().any(|p| p == trimmed) {
                payloads.push(trimmed.to_owned());
            }
        }
    }
    (!payloads.is_empty()).then(|| payloads.join("\n"))
}

fn decode_qr_from_dynamic(img: &image::DynamicImage) -> Option<String> {
    decode_qr_from_gray(img.to_luma8())
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn decode_qr_from_captured(image: &CapturedImage) -> Option<String> {
    let decoded = decode_captured_image(image).ok()?;
    decode_qr_from_dynamic(&decoded)
}

/// Upscale tiny crops (`< 64px` tall or `< 120px` wide) 2× with CatmullRom
/// before Apple Vision recognition, bounded by `MAX_DIMENSION` / `MAX_PIXELS`.
/// Returns `Ok(Some(png_bytes))` when upscaled, or `Ok(None)` when the input
/// is already large enough and can be passed directly without re-encoding.
#[cfg(any(target_os = "macos", test))]
fn preprocess_tiny_for_vision(image: &CapturedImage) -> Result<Option<Vec<u8>>, Failure> {
    let (w, h) = match image {
        CapturedImage::Rgba { width, height, .. } => (*width, *height),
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
            reader.into_dimensions().map_err(|_| Failure::InvalidPng)?
        }
    };
    if w == 0 || h == 0 || (h >= 64 && w >= 120) {
        return Ok(None);
    }
    let sw = u64::from(w) * 2;
    let sh = u64::from(h) * 2;
    if sw > u64::from(crate::core::MAX_DIMENSION)
        || sh > u64::from(crate::core::MAX_DIMENSION)
        || sw * sh > crate::core::MAX_PIXELS
    {
        return Ok(None);
    }
    let decoded = decode_captured_image(image)?;
    let resized = image::imageops::resize(
        &decoded.to_rgba8(),
        sw as u32,
        sh as u32,
        image::imageops::FilterType::CatmullRom,
    );
    let png = crate::geometry::rgba_to_png(resized.width(), resized.height(), resized.as_raw())?;
    Ok(Some(png))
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
        VNDetectBarcodesRequest, VNImageRequestHandler, VNRecognizeTextRequest, VNRequest,
        VNRequestTextRecognitionLevel,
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
            request.setUsesLanguageCorrection(!options.code_mode);
            let mut langs = vec![options.language.as_str()];
            for sec in &options.secondary_languages {
                if !sec.is_empty() && !langs.contains(&sec.as_str()) {
                    langs.push(sec.as_str());
                }
            }
            let ns_langs: Vec<_> = langs.into_iter().map(NSString::from_str).collect();
            request.setRecognitionLanguages(&NSArray::from_retained_slice(&ns_langs));
            // automaticallyDetectsLanguage requires macOS 13+; Info.plist
            // targets macOS 12.0, so gate at runtime via NSProcessInfo and
            // honor the explicit `options.auto_detect_language` setting.
            let macos_13_or_newer = NSProcessInfo::processInfo()
                .operatingSystemVersion()
                .majorVersion
                >= 13;
            if macos_13_or_newer {
                request.setAutomaticallyDetectsLanguage(options.auto_detect_language);
            }
            // SAFETY: freshly allocated thread-local Vision barcode request.
            let barcode_request = unsafe { VNDetectBarcodesRequest::new() };
            let owned_png;
            let png_bytes: &[u8] = if let Some(upscaled) = preprocess_tiny_for_vision(image)? {
                owned_png = upscaled;
                &owned_png
            } else {
                match image {
                    CapturedImage::Png(bytes) => bytes.as_slice(),
                    CapturedImage::Rgba { .. } => {
                        owned_png = image.to_png()?;
                        &owned_png
                    }
                }
            };
            let data = NSData::with_bytes(png_bytes);
            let handler = VNImageRequestHandler::initWithData_options(
                VNImageRequestHandler::alloc(),
                &data,
                &NSDictionary::new(),
            );
            // Synchronous: perform both text and barcode requests in one pass,
            // THEN inspect results. Caller is spawn_blocking.
            // Drop NSError without formatting it: it may contain image information.
            handler
                .performRequests_error(&NSArray::<VNRequest>::from_slice(&[
                    request.as_super(),
                    barcode_request.as_super(),
                ]))
                .map_err(|_| Failure::Engine)?;
            let observations = request.results().ok_or(Failure::Engine)?;
            let mut lines = Vec::new();
            let mut boxes = Vec::new();
            let mut confidences = Vec::new();
            for observation in observations.iter() {
                if let Some(candidate) = observation.topCandidates(1).firstObject() {
                    let s = candidate.string().to_string();
                    if options.table_mode {
                        // SAFETY: Vision observation is valid on this thread.
                        // Vision boundingBox uses bottom-left normalized origin;
                        // invert Y to top-down for `reconstruct_table_rows`.
                        let bb = unsafe { observation.boundingBox() };
                        boxes.push(TextBox {
                            x: bb.origin.x,
                            y: 1.0 - (bb.origin.y + bb.size.height),
                            w: bb.size.width,
                            h: bb.size.height,
                            text: s.clone(),
                        });
                    }
                    lines.push(s);
                    confidences.push(f64::from(candidate.confidence()));
                }
            }
            let text = if options.table_mode && !boxes.is_empty() {
                reconstruct_table_rows(&boxes)
            } else {
                lines.join("\n")
            };
            if !text.trim().is_empty() {
                let confidence = (!confidences.is_empty())
                    .then(|| confidences.iter().sum::<f64>() / confidences.len() as f64);
                return Ok(OcrResult { text, confidence });
            }
            // No text recognized: surface any detected barcode / QR payload.
            // SAFETY: barcode_request completed synchronously above.
            if let Some(barcodes) = unsafe { barcode_request.results() } {
                let mut payloads: Vec<String> = Vec::new();
                for barcode in barcodes.iter() {
                    // SAFETY: barcode observation belongs to this thread's request.
                    if let Some(payload) = unsafe { barcode.payloadStringValue() } {
                        let s = payload.to_string();
                        let trimmed = s.trim();
                        if !trimmed.is_empty() && !payloads.iter().any(|p| p == trimmed) {
                            payloads.push(trimmed.to_owned());
                        }
                    }
                }
                if !payloads.is_empty() {
                    return Ok(OcrResult {
                        text: payloads.join("\n"),
                        confidence: None,
                    });
                }
            }
            if let Some(qr) = decode_qr_from_captured(image) {
                return Ok(OcrResult {
                    text: qr,
                    confidence: None,
                });
            }
            Ok(OcrResult {
                text: String::new(),
                confidence: None,
            })
        })
    }
}
/// Decode a `CapturedImage` once (zero PNG decoding for `Rgba`) for engines
/// that consume raw pixel frames.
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
#[cfg(any(target_os = "linux", target_os = "windows", test))]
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
    let mut parts = trimmed.split('-');
    let primary = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    if primary == "zh" {
        for subtag in parts {
            match subtag.trim().to_ascii_lowercase().as_str() {
                "hans" | "cn" | "sg" => return "chi_sim".to_owned(),
                "hant" | "tw" | "hk" | "mo" => return "chi_tra".to_owned(),
                _ => {}
            }
        }
        return "zh".to_owned();
    }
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
        if options.code_mode {
            tess = tess
                .set_variable("load_system_dawg", "0")
                .map_err(|_| Failure::Engine)?
                .set_variable("load_freq_dawg", "0")
                .map_err(|_| Failure::Engine)?;
        }
        if options.table_mode {
            tess = tess
                .set_variable("preserve_interword_spaces", "1")
                .map_err(|_| Failure::Engine)?;
        }
        let mut text = if options.table_mode {
            tess = tess.recognize().map_err(|_| Failure::Engine)?;
            match tess.get_tsv_text(0) {
                Ok(tsv) => {
                    let boxes = parse_tesseract_tsv(&tsv);
                    if boxes.is_empty() {
                        tess.get_text().map_err(|_| Failure::Engine)?
                    } else {
                        reconstruct_table_rows(&boxes)
                    }
                }
                Err(_) => tess.get_text().map_err(|_| Failure::Engine)?,
            }
        } else {
            tess.get_text().map_err(|_| Failure::Engine)?
        };
        if text.trim().is_empty() {
            if let Some(qr) = decode_qr_from_dynamic(&decoded) {
                text = qr;
            }
        }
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

/// Mean opaque RGBA color along the 1-pixel perimeter of an RGBA image,
/// used to pad tiny crops without sampling a stray corner glyph/border pixel.
#[cfg(any(target_os = "windows", test))]
fn border_mean_rgba(img: &image::RgbaImage) -> image::Rgba<u8> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return image::Rgba([255, 255, 255, 255]);
    }
    let mut r_sum: u64 = 0;
    let mut g_sum: u64 = 0;
    let mut b_sum: u64 = 0;
    let mut count: u64 = 0;
    let mut add = |p: &image::Rgba<u8>| {
        r_sum += u64::from(p.0[0]);
        g_sum += u64::from(p.0[1]);
        b_sum += u64::from(p.0[2]);
        count += 1;
    };
    for x in 0..w {
        add(img.get_pixel(x, 0));
        if h > 1 {
            add(img.get_pixel(x, h - 1));
        }
    }
    for y in 1..h.saturating_sub(1) {
        add(img.get_pixel(0, y));
        if w > 1 {
            add(img.get_pixel(w - 1, y));
        }
    }
    let (Some(r), Some(g), Some(b)) = (
        r_sum.checked_div(count),
        g_sum.checked_div(count),
        b_sum.checked_div(count),
    ) else {
        return image::Rgba([255, 255, 255, 255]);
    };
    image::Rgba([r as u8, g as u8, b as u8, 255])
}

/// Invert dark-mode UI crops (dark perimeter + dark mean luminance + visible
/// foreground stroke contrast) and gently stretch muted low-contrast crops so
/// WinRT OCR sees crisp dark ink on a light background. Uniform/blank crops
/// are left untouched.
#[cfg(any(target_os = "windows", test))]
fn preprocess_winrt_contrast(img: &mut image::RgbaImage) {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return;
    }
    let gray = image::DynamicImage::ImageRgba8(img.clone()).to_luma8();
    let border_luma = border_mean_luma(&gray);
    let mut sum: u64 = 0;
    let mut min_luma = 255u8;
    let mut max_luma = 0u8;
    for &v in gray.as_raw() {
        sum += u64::from(v);
        if v < min_luma {
            min_luma = v;
        }
        if v > max_luma {
            max_luma = v;
        }
    }
    let span = max_luma.saturating_sub(min_luma);
    if span < 24 {
        // Uniform / blank surface: leave untouched.
        return;
    }
    let mean_luma = (sum / (u64::from(w) * u64::from(h))) as u8;
    let invert = border_luma < 128 && mean_luma < 128;
    let stretch = span < 140;
    if !invert && !stretch {
        return;
    }
    for px in img.pixels_mut() {
        for channel in px.0.iter_mut().take(3) {
            let mut v = if invert { 255 - *channel } else { *channel };
            if stretch {
                let lo = if invert { 255 - max_luma } else { min_luma };
                let shifted = v.saturating_sub(lo);
                v = ((u16::from(shifted) * 255) / u16::from(span)).min(255) as u8;
            }
            *channel = v;
        }
    }
}

/// Run WinRT recognition across the primary language and, if the primary
/// yields empty text, try each unique non-empty secondary language in order.
#[cfg(any(target_os = "windows", test))]
fn recognize_winrt_with_fallback(
    primary: &str,
    secondaries: &[String],
    mut run_primary: impl FnMut() -> Result<String, Failure>,
    mut run_secondary: impl FnMut(&str) -> Option<String>,
) -> Result<String, Failure> {
    let first = run_primary()?;
    if !first.trim().is_empty() || secondaries.is_empty() {
        return Ok(first);
    }
    let primary_trimmed = primary.trim();
    let mut tried: Vec<&str> = Vec::with_capacity(secondaries.len() + 1);
    if !primary_trimmed.is_empty() {
        tried.push(primary_trimmed);
    }
    for raw in secondaries {
        let tag = raw.trim();
        if tag.is_empty() || tried.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
            continue;
        }
        tried.push(tag);
        if let Some(text) = run_secondary(tag) {
            if !text.trim().is_empty() {
                return Ok(text);
            }
        }
    }
    Ok(first)
}

/// Prepare a raw RGBA8 region directly for WinRT `SoftwareBitmap` without any
/// PNG encode/decode: apply dark-mode/low-contrast normalization, scale down
/// above `max_dim`, upscale+perimeter-pad tiny crops (< 64 px tall), and
/// convert RGBA8 -> BGRA8 premultiplied.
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
    let mut img =
        image::RgbaImage::from_raw(width, height, rgba.to_vec()).ok_or(Failure::InvalidPng)?;
    preprocess_winrt_contrast(&mut img);
    let tiny = height < 64;
    if let Some((sw, sh)) = fit_winrt_dimensions(width, height, max_dim) {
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
                let fill = border_mean_rgba(&resized);
                let mut padded = image::RgbaImage::from_pixel(pw as u32, ph as u32, fill);
                image::imageops::overlay(&mut padded, &resized, i64::from(PAD), i64::from(PAD));
                let bgra = rgba_to_bgra_premultiplied(padded.as_raw());
                return Ok((padded.width(), padded.height(), bgra));
            }
        }
        let bgra = rgba_to_bgra_premultiplied(resized.as_raw());
        Ok((resized.width(), resized.height(), bgra))
    } else {
        Ok((width, height, rgba_to_bgra_premultiplied(img.as_raw())))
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
        Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap},
        Media::Ocr::OcrEngine,
        Storage::Streams::DataWriter,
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

    /// Build a WinRT `SoftwareBitmap` from raw RGBA8 pixels (zero PNG
    /// encode/decode) or from PNG bytes via bounded decode, applying dark-mode
    /// contrast normalization, `OcrEngine::MaxImageDimension` bounds, and
    /// tiny-crop upscaling + perimeter-mean padding uniformly.
    fn software_bitmap(image: &CapturedImage) -> Result<SoftwareBitmap, Failure> {
        let max_dim = OcrEngine::MaxImageDimension().map_err(|_| Failure::Engine)?;
        let (out_w, out_h, bgra) = match image {
            CapturedImage::Rgba {
                width,
                height,
                pixels,
            } => prepare_winrt_rgba(*width, *height, pixels, max_dim)?,
            CapturedImage::Png(_) => {
                let decoded = decode_captured_image(image)?.to_rgba8();
                prepare_winrt_rgba(decoded.width(), decoded.height(), decoded.as_raw(), max_dim)?
            }
        };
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

    fn extract_winrt_text(
        result: &windows::Media::Ocr::OcrResult,
        table_mode: bool,
    ) -> Result<String, Failure> {
        let lines = result.Lines().map_err(|_| Failure::Engine)?;
        let line_count = lines.Size().map_err(|_| Failure::Engine)?;
        if table_mode {
            let mut boxes = Vec::new();
            for i in 0..line_count {
                let line = lines.GetAt(i).map_err(|_| Failure::Engine)?;
                if let Ok(words) = line.Words() {
                    if let Ok(word_count) = words.Size() {
                        for j in 0..word_count {
                            if let Ok(word) = words.GetAt(j) {
                                if let (Ok(rect), Ok(t)) = (word.BoundingRect(), word.Text()) {
                                    let s = t.to_string();
                                    if !s.trim().is_empty() {
                                        boxes.push(TextBox {
                                            x: f64::from(rect.X),
                                            y: f64::from(rect.Y),
                                            w: f64::from(rect.Width),
                                            h: f64::from(rect.Height),
                                            text: s,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !boxes.is_empty() {
                return Ok(reconstruct_table_rows(&boxes));
            }
        }
        let mut text = Vec::new();
        for i in 0..line_count {
            let line = lines.GetAt(i).map_err(|_| Failure::Engine)?;
            if let Ok(t) = line.Text() {
                let t = t.to_string();
                if !t.trim().is_empty() {
                    text.push(t);
                }
            }
        }
        Ok(text.join("\n"))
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
        let table_mode = options.table_mode;
        let mut text = recognize_winrt_with_fallback(
            &options.language,
            &options.secondary_languages,
            || {
                let result = engine
                    .RecognizeAsync(&bitmap)
                    .map_err(|_| Failure::Engine)?
                    .join()
                    .map_err(|_| Failure::Engine)?;
                extract_winrt_text(&result, table_mode)
            },
            |tag| {
                let lang = Language::CreateLanguage(&tag.into()).ok()?;
                let sec_engine = OcrEngine::TryCreateFromLanguage(&lang).ok()?;
                let result = sec_engine.RecognizeAsync(&bitmap).ok()?.join().ok()?;
                extract_winrt_text(&result, table_mode).ok()
            },
        )?;
        if text.trim().is_empty() {
            if let Some(qr) = decode_qr_from_captured(image) {
                text = qr;
            }
        }
        Ok(OcrResult {
            text,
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
    fn vision_decodes_synthetic_qr_code_and_supports_code_and_table_mode() {
        #[rustfmt::skip]
        const MATRIX: [&str; 21] = [
            "#######...#.#.#######",
            "#.....#.....#.#.....#",
            "#.###.#.#.#...#.###.#",
            "#.###.#.....#.#.###.#",
            "#.###.#..#.##.#.###.#",
            "#.....#..###..#.....#",
            "#######.#.#.#.#######",
            "........#.#..........",
            "###.#####.#.###...#..",
            "#......#...#.#.#.....",
            ".##...#.####.###....#",
            "...###.##..###.####.#",
            ".##..###..##.###..#.#",
            ".........#....#....##",
            "#######.##..#...##...",
            "#.....#.#.#...#..#..#",
            "#.###.#.##..#.#.###.#",
            "#.###.#....#.#.#.#.#.",
            "#.###.#.##.#.##.###.#",
            "#.....#.#..###..##.##",
            "#######.#..#.##..##.#",
        ];
        let scale = 8u32;
        let quiet = 4u32;
        let dim = (21 + quiet * 2) * scale;
        let mut qr = image::RgbImage::from_pixel(dim, dim, image::Rgb([255, 255, 255]));
        for (r, row) in MATRIX.iter().enumerate() {
            for (c, ch) in row.chars().enumerate() {
                if ch == '#' {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            qr.put_pixel(
                                (quiet + c as u32) * scale + dx,
                                (quiet + r as u32) * scale + dy,
                                image::Rgb([0, 0, 0]),
                            );
                        }
                    }
                }
            }
        }
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(qr)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let qr_opts = RecognizeOptions {
            language: "en-US".into(),
            code_mode: true,
            table_mode: true,
            auto_detect_language: false,
            ..RecognizeOptions::default()
        };
        let result = create(EngineId::MacVision)
            .unwrap()
            .recognize(&CapturedImage::from_png(buf.into_inner()), &qr_opts)
            .unwrap();
        assert_eq!(result.text, "CLIPOCR");
        assert_eq!(result.confidence, None);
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
            ..RecognizeOptions::default()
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
            ..RecognizeOptions::default()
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
                ..RecognizeOptions::default()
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
                ..RecognizeOptions::default()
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
                ..RecognizeOptions::default()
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

    #[test]
    fn reconstruct_table_rows_groups_lines_and_separates_columns_with_tabs() {
        let boxes = vec![
            // Intentionally unsorted to verify top-down & left-to-right sorting.
            TextBox {
                x: 220.0,
                y: 52.0,
                w: 40.0,
                h: 16.0,
                text: "42".into(),
            },
            TextBox {
                x: 10.0,
                y: 10.0,
                w: 40.0,
                h: 16.0,
                text: "Item".into(),
            },
            TextBox {
                x: 56.0,
                y: 11.0,
                w: 44.0,
                h: 16.0,
                text: "Name".into(),
            },
            TextBox {
                x: 220.0,
                y: 10.0,
                w: 50.0,
                h: 16.0,
                text: "Count".into(),
            },
            TextBox {
                x: 10.0,
                y: 50.0,
                w: 60.0,
                h: 16.0,
                text: "Apples".into(),
            },
        ];
        assert_eq!(
            reconstruct_table_rows(&boxes),
            "Item Name\tCount\nApples\t42"
        );
        assert_eq!(reconstruct_table_rows(&[]), "");
    }

    #[test]
    fn parse_tesseract_tsv_extracts_word_boxes_for_table_reconstruction() {
        let tsv = "\
level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext
4\t1\t1\t1\t1\t0\t10\t10\t260\t18\t-1\t
5\t1\t1\t1\t1\t1\t10\t10\t40\t16\t95\tColA
5\t1\t1\t1\t1\t2\t200\t11\t40\t16\t96\tColB
5\t1\t1\t1\t2\t1\t10\t45\t30\t16\t94\t100
5\t1\t1\t1\t2\t2\t200\t46\t30\t16\t94\t200
";
        let boxes = parse_tesseract_tsv(tsv);
        assert_eq!(boxes.len(), 4);
        assert_eq!(reconstruct_table_rows(&boxes), "ColA\tColB\n100\t200");
    }

    #[test]
    fn normalize_linux_tag_maps_chinese_script_and_region_subtags() {
        for (tag, expected) in [
            ("zh-Hans", "chi_sim"),
            ("zh-Hans-CN", "chi_sim"),
            ("zh-CN", "chi_sim"),
            ("zh-SG", "chi_sim"),
            ("zh-Hant", "chi_tra"),
            ("zh-Hant-TW", "chi_tra"),
            ("zh-TW", "chi_tra"),
            ("zh-HK", "chi_tra"),
            ("zh-MO", "chi_tra"),
            ("zh", "zh"),
        ] {
            assert_eq!(normalize_linux_tag(tag), expected, "tag {tag:?}");
        }
    }

    #[test]
    fn preprocess_tiny_for_vision_upscales_small_crops_and_skips_large() {
        // Tiny 80x24 crop -> upscaled 2x to 160x48 PNG.
        let tiny = CapturedImage::from_rgba(80, 24, vec![255; 80 * 24 * 4]);
        let upscaled_png = preprocess_tiny_for_vision(&tiny)
            .unwrap()
            .expect("tiny crop should be upscaled");
        let dims = image::ImageReader::with_format(
            std::io::Cursor::new(&upscaled_png),
            image::ImageFormat::Png,
        )
        .into_dimensions()
        .unwrap();
        assert_eq!(dims, (160, 48));

        // Large 300x120 crop -> no re-encode needed.
        let large = CapturedImage::from_rgba(300, 120, vec![255; 300 * 120 * 4]);
        assert!(preprocess_tiny_for_vision(&large).unwrap().is_none());
    }

    #[test]
    fn winrt_border_mean_contrast_and_secondary_fallback_behave_accurately() {
        // Perimeter mean ignores a single stray dark pixel at (0,0).
        let mut tiny = image::RgbaImage::from_pixel(40, 20, image::Rgba([250, 250, 250, 255]));
        tiny.put_pixel(0, 0, image::Rgba([0, 0, 0, 255]));
        let mean = border_mean_rgba(&tiny);
        assert!(mean.0[0] >= 245 && mean.0[1] >= 245 && mean.0[2] >= 245);

        // Dark-mode crop with light stroke inverts to dark ink on light background.
        let mut dark = image::RgbaImage::from_pixel(60, 30, image::Rgba([20, 20, 20, 255]));
        for x in 15..45 {
            dark.put_pixel(x, 15, image::Rgba([230, 230, 230, 255]));
        }
        preprocess_winrt_contrast(&mut dark);
        assert!(dark.get_pixel(0, 0).0[0] >= 225);
        assert!(dark.get_pixel(30, 15).0[0] <= 35);

        // Secondary fallback tries unique languages in order only when primary is empty.
        let mut tried = Vec::new();
        let text = recognize_winrt_with_fallback(
            "en-US",
            &[
                "en-US".into(),
                " ".into(),
                "de-DE".into(),
                "ja-JP".into(),
                "de-DE".into(),
            ],
            || Ok("   ".into()),
            |tag| {
                tried.push(tag.to_owned());
                (tag == "ja-JP").then(|| "こんにちは".into())
            },
        )
        .unwrap();
        assert_eq!(text, "こんにちは");
        assert_eq!(tried, vec!["de-DE".to_owned(), "ja-JP".to_owned()]);

        // Non-empty primary short-circuits without invoking secondaries.
        let mut sec_called = false;
        let primary_ok = recognize_winrt_with_fallback(
            "en-US",
            &["ja-JP".into()],
            || Ok("hello".into()),
            |_| {
                sec_called = true;
                Some("ignored".into())
            },
        )
        .unwrap();
        assert_eq!(primary_ok, "hello");
        assert!(!sec_called);
    }

    #[test]
    fn decode_qr_from_gray_decodes_synthetic_version1_qr_code() {
        // Valid ISO/IEC 18004 Version 1-L QR code matrix (21x21, mask 0) encoding "CLIPOCR".
        #[rustfmt::skip]
        const MATRIX: [&str; 21] = [
            "#######...#.#.#######",
            "#.....#.....#.#.....#",
            "#.###.#.#.#...#.###.#",
            "#.###.#.....#.#.###.#",
            "#.###.#..#.##.#.###.#",
            "#.....#..###..#.....#",
            "#######.#.#.#.#######",
            "........#.#..........",
            "###.#####.#.###...#..",
            "#......#...#.#.#.....",
            ".##...#.####.###....#",
            "...###.##..###.####.#",
            ".##..###..##.###..#.#",
            ".........#....#....##",
            "#######.##..#...##...",
            "#.....#.#.#...#..#..#",
            "#.###.#.##..#.#.###.#",
            "#.###.#....#.#.#.#.#.",
            "#.###.#.##.#.##.###.#",
            "#.....#.#..###..##.##",
            "#######.#..#.##..##.#",
        ];
        // Blank image returns None.
        let blank = image::GrayImage::from_pixel(64, 64, image::Luma([255]));
        assert_eq!(decode_qr_from_gray(blank), None);
        // Scale MATRIX with 4-module quiet zone and verify exact decoded payload.
        let scale = 6u32;
        let quiet = 4u32;
        let dim = (21 + quiet * 2) * scale;
        let mut qr = image::GrayImage::from_pixel(dim, dim, image::Luma([255]));
        for (r, row) in MATRIX.iter().enumerate() {
            for (c, ch) in row.chars().enumerate() {
                if ch == '#' {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            qr.put_pixel(
                                (quiet + c as u32) * scale + dx,
                                (quiet + r as u32) * scale + dy,
                                image::Luma([0]),
                            );
                        }
                    }
                }
            }
        }
        assert_eq!(decode_qr_from_gray(qr).as_deref(), Some("CLIPOCR"));
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "engine_linux_tests.rs"]
mod linux_tests;
