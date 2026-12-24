//! Pure geometry ported from FerriScribe; platform capture lives separately.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

pub fn parse_slurp_geometry(s: &str) -> Option<CaptureRect> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // Comma-separated x,y,w,h (tolerates whitespace around commas).
    if !s.contains('x') && !s.contains('X') {
        let parts: Vec<&str> = s.split(',').collect();
        if parts.len() == 4 {
            return rect_from_parts(parts[0], parts[1], parts[2], parts[3]);
        }
        return None;
    }
    // Standard slurp format: "x,y WxH"
    if let Some((pos, size)) = s.split_once(char::is_whitespace) {
        let (x, y) = pos.split_once(',')?;
        let (w, h) = size.trim().split_once('x')?;
        return rect_from_parts(x, y, w, h);
    }
    // ImageMagick style: WxH[+-]X[+-]Y (also tolerates WxH+-X+-Y).
    if let Some((w, rest)) = s.split_once('x') {
        let offset_idx = rest.find(['+', '-'])?;
        let h = &rest[..offset_idx];
        let offsets = &rest[offset_idx..];
        let (x, y) = split_im_offsets(offsets)?;
        return rect_from_parts(x, y, w, h);
    }
    None
}

/// Parse an ImageMagick offset pair `[+-]X[+-]Y` (also tolerating `+-X+-Y`).
fn split_im_offsets(s: &str) -> Option<(&str, &str)> {
    fn take_signed(input: &str) -> Option<(&str, &str)> {
        let rest = input.strip_prefix('+').unwrap_or(input);
        let (sign_len, digits) = if let Some(after_minus) = rest.strip_prefix('-') {
            (1, after_minus)
        } else if input.starts_with('+') {
            (0, rest)
        } else {
            return None;
        };
        let digit_len = digits.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_len == 0 {
            return None;
        }
        let total = sign_len + digit_len;
        Some((&rest[..total], &rest[total..]))
    }
    let (x, tail) = take_signed(s)?;
    let (y, rem) = take_signed(tail)?;
    rem.is_empty().then_some((x, y))
}

/// Build a rect from string parts, rejecting negatives for width/height.
fn rect_from_parts(x: &str, y: &str, w: &str, h: &str) -> Option<CaptureRect> {
    let x: i32 = x.trim().parse().ok()?;
    let y: i32 = y.trim().parse().ok()?;
    let width: u32 = w.trim().parse().ok()?;
    let height: u32 = h.trim().parse().ok()?;
    // A zero-size selection is a cancel, not a capture.
    (width > 0 && height > 0).then_some(CaptureRect {
        x,
        y,
        width,
        height,
    })
}

/// Render a `CaptureRect` in the `x,y WxH` form that `slurp` prints and `grim`
/// accepts (`grim -g "x,y WxH"`). Round-trips through [`parse_slurp_geometry`].
pub fn slurp_geometry_string(rect: CaptureRect) -> String {
    format!("{},{} {}x{}", rect.x, rect.y, rect.width, rect.height)
}

/// Clamp `rect` to a `0..bounds_w` × `0..bounds_h` image, translating the
/// rect into image-local coordinates (subtracting nothing — the caller passes
/// image-relative input). Returns `None` when nothing of the rect survives
/// the intersection.
pub fn clamp_rect(rect: CaptureRect, bounds_w: i32, bounds_h: i32) -> Option<CaptureRect> {
    let left = rect.x.max(0);
    let top = rect.y.max(0);
    // Edge math in i64: a huge u32 extent cast to i32 wraps NEGATIVE (e.g.
    // u32::MAX as i32 == -1), which would make the intersection look empty.
    let right = (rect.x as i64)
        .saturating_add(rect.width as i64)
        .min(bounds_w as i64);
    let bottom = (rect.y as i64)
        .saturating_add(rect.height as i64)
        .min(bounds_h as i64);
    let width = right.saturating_sub(left as i64);
    let height = bottom.saturating_sub(top as i64);
    (width > 0 && height > 0).then_some(CaptureRect {
        x: left,
        y: top,
        width: width as u32,
        height: height as u32,
    })
}

pub fn is_png(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
}

pub const PROGRESS_WIDTH: f64 = 220.0;

pub fn indicator_position(mon_x: i32, mon_y: i32, mon_width: u32, scale: f64) -> (f64, f64) {
    let scale = if !scale.is_finite() {
        1.0
    } else if scale < 0.01 {
        0.01
    } else {
        scale
    };
    let phys_w = PROGRESS_WIDTH * scale;
    let logical_x = (mon_x as f64 + (mon_width as f64 - phys_w) / 2.0) / scale;
    let logical_y = mon_y as f64 / scale + 24.0;
    (logical_x, logical_y)
}

/// Union of monitor rectangles. Unlike the lineage's monitor enumeration this
/// pure helper uses i64 edges, and rejects unrepresentable desktop bounds.
pub fn monitor_union(monitors: &[CaptureRect]) -> Option<CaptureRect> {
    let first = monitors.first()?;
    let (mut left, mut top) = (i64::from(first.x), i64::from(first.y));
    let (mut right, mut bottom) = (left, top);
    for m in monitors {
        if m.width == 0 || m.height == 0 {
            return None;
        }
        left = left.min(i64::from(m.x));
        top = top.min(i64::from(m.y));
        right = right.max(i64::from(m.x) + i64::from(m.width));
        bottom = bottom.max(i64::from(m.y) + i64::from(m.height));
    }
    Some(CaptureRect {
        x: left.try_into().ok()?,
        y: top.try_into().ok()?,
        width: (right - left).try_into().ok()?,
        height: (bottom - top).try_into().ok()?,
    })
}

/// Future overlay implementations MUST visibly constrain the drag to the monitor
/// where it began. Map using THAT monitor's scale/origin, never a desktop-wide
/// overlay or selection-center monitor. Coordinates may arrive in either direction.
pub fn constrained_drag(
    monitor: CaptureRect,
    scale: f64,
    start: (f64, f64),
    end: (f64, f64),
) -> Option<CaptureRect> {
    if !scale.is_finite()
        || scale <= 0.0
        || [start.0, start.1, end.0, end.1]
            .iter()
            .any(|v| !v.is_finite())
    {
        return None;
    }
    let w = f64::from(monitor.width) / scale;
    let h = f64::from(monitor.height) / scale;
    let x1 = start.0.clamp(0.0, w);
    let x2 = end.0.clamp(0.0, w);
    let y1 = start.1.clamp(0.0, h);
    let y2 = end.1.clamp(0.0, h);
    let x = (x1.min(x2) * scale).round() as i64;
    let y = (y1.min(y2) * scale).round() as i64;
    let width = ((x1.max(x2) * scale).round() as i64 - x) as u32;
    let height = ((y1.max(y2) * scale).round() as i64 - y) as u32;
    if width == 0 || height == 0 {
        return None;
    }
    Some(CaptureRect {
        x: (i64::from(monitor.x) + x).try_into().ok()?,
        y: (i64::from(monitor.y) + y).try_into().ok()?,
        width,
        height,
    })
}

/// Whole-monitor frame ceiling (pre-crop stage). 8K is 7680×4320 = 33.2M
/// pixels — ABOVE `MAX_PIXELS` — so the whole-frame stage needs its own,
/// larger cap: dimensions at most 16384 and at most 64M pixels total. This
/// bounds the transient whole-frame allocation while keeping 8K monitors
/// capturable; the SELECTION is separately bounded by `MAX_PIXELS`.
pub const MAX_FRAME_DIM: u32 = 16_384;
pub const MAX_FRAME_PIXELS: u64 = 64_000_000;

/// Validate a whole-monitor frame size against a monitor-local selection
/// before any image is built. True iff: the frame is nonzero and within the
/// [`MAX_FRAME_DIM`]/[`MAX_FRAME_PIXELS`] whole-monitor ceiling (8K
/// compatible), the selection is nonzero and fully inside the frame, and
/// the SELECTION fits `MAX_PIXELS` (the crop is what OCR processes).
pub fn region_preflight(frame_w: u32, frame_h: u32, local: CaptureRect) -> bool {
    if frame_w == 0
        || frame_h == 0
        || frame_w > MAX_FRAME_DIM
        || frame_h > MAX_FRAME_DIM
        || u64::from(frame_w) * u64::from(frame_h) > MAX_FRAME_PIXELS
    {
        return false;
    }
    if local.width == 0 || local.height == 0 {
        return false;
    }
    let inside = local.x >= 0
        && local.y >= 0
        && i64::from(local.x) + i64::from(local.width) <= i64::from(frame_w)
        && i64::from(local.y) + i64::from(local.height) <= i64::from(frame_h);
    if !inside {
        return false;
    }
    u64::from(local.width) * u64::from(local.height) <= crate::core::MAX_PIXELS
}

/// Map a desktop-coordinate selection (physical pixels, e.g. from a Win32
/// overlay) to the monitor where it began, returning the monitor's index and
/// the selection translated into monitor-LOCAL pixels for cropping.
///
/// Doctrine (see [`constrained_drag`]): the drag is constrained to its origin
/// monitor, so a selection that is not FULLY inside a single monitor means a
/// clamp failed upstream — reject it rather than silently truncating a
/// cross-monitor crop. Zero-size selections are rejected the same way
/// (a click without a drag is a cancel, not a capture).
pub fn monitor_local_crop(
    monitors: &[CaptureRect],
    selection: CaptureRect,
) -> Option<(usize, CaptureRect)> {
    // Zero-size is a cancel (a click without a drag), not a capture.
    if selection.width == 0 || selection.height == 0 {
        return None;
    }
    let (idx, monitor) = monitors.iter().enumerate().find(|(_, m)| {
        // Origin monitor = the monitor containing the selection's origin.
        // Edge math in i64: casting u32 extent to i32 wraps negative above
        // i32::MAX, and i32::saturating_add clips valid origins at i32::MAX.
        i64::from(selection.x) >= i64::from(m.x)
            && i64::from(selection.y) >= i64::from(m.y)
            && i64::from(selection.x) < i64::from(m.x) + i64::from(m.width)
            && i64::from(selection.y) < i64::from(m.y) + i64::from(m.height)
    })?;
    let local = CaptureRect {
        x: selection.x.checked_sub(monitor.x)?,
        y: selection.y.checked_sub(monitor.y)?,
        width: selection.width,
        height: selection.height,
    };
    // Fully-inside check: any spill outside the origin monitor is a bug in
    // the overlay's clamp — reject rather than truncate (crop would fail
    // anyway; failing HERE keeps the error at the mapping seam with tests).
    let inside = local.x >= 0
        && local.y >= 0
        && i64::from(local.x) + i64::from(local.width) <= i64::from(monitor.width)
        && i64::from(local.y) + i64::from(local.height) <= i64::from(monitor.height);
    if !inside {
        return None;
    }
    Some((idx, local))
}

/// Crop `local` out of a tightly-packed RGBA8 `frame_w × frame_h` buffer in a
/// single pass, forcing alpha to 255. Returns `None` if `region_preflight`
/// rejects the frame/selection or `raw_rgba.len() != frame_w * frame_h * 4`.
pub fn crop_rgba_opaque(
    frame_w: u32,
    frame_h: u32,
    raw_rgba: &[u8],
    local: CaptureRect,
) -> Option<Vec<u8>> {
    if !region_preflight(frame_w, frame_h, local) {
        return None;
    }
    let expected = usize::try_from(u64::from(frame_w) * u64::from(frame_h) * 4).ok()?;
    if raw_rgba.len() != expected {
        return None;
    }
    let src_stride = (frame_w as usize) * 4;
    let dst_stride = (local.width as usize) * 4;
    let x_off = (local.x as usize) * 4;
    let y_start = local.y as usize;
    let rows = local.height as usize;
    let mut out = Vec::with_capacity(dst_stride * rows);
    for row in 0..rows {
        let start = (y_start + row) * src_stride + x_off;
        let dst_start = out.len();
        out.extend_from_slice(&raw_rgba[start..start + dst_stride]);
        for px in out[dst_start..].as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }
    Some(out)
}

fn encode_fast_rgba_png(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<Vec<u8>, crate::core::Failure> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::ImageEncoder;
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::NoFilter)
        .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|_| crate::core::Failure::Capture)?;
    Ok(png)
}

/// Crop `local` from `image`, force alpha to 255, and encode as a fast
/// in-memory PNG. Rejects partial crops rather than silently truncating.
pub fn capture_screen_region_png(
    image: &image::RgbaImage,
    local: CaptureRect,
) -> Result<Vec<u8>, crate::core::Failure> {
    let bounds_w = i32::try_from(image.width()).map_err(|_| crate::core::Failure::Capture)?;
    let bounds_h = i32::try_from(image.height()).map_err(|_| crate::core::Failure::Capture)?;
    if clamp_rect(local, bounds_w, bounds_h) != Some(local) {
        return Err(crate::core::Failure::Capture);
    }
    use image::GenericImageView;
    let mut cropped = image
        .view(local.x as u32, local.y as u32, local.width, local.height)
        .to_image();
    for pixel in cropped.pixels_mut() {
        pixel.0[3] = 255;
    }
    encode_fast_rgba_png(cropped.width(), cropped.height(), cropped.as_raw())
}

/// Encode a tightly-packed RGBA8 buffer as an opaque fast PNG. Rejects
/// zero/oversized dimensions (`MAX_DIMENSION` / `MAX_PIXELS`) or a byte count
/// that does not match `width * height * 4`, and forces alpha to 255.
pub fn rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, crate::core::Failure> {
    if width == 0
        || height == 0
        || width > crate::core::MAX_DIMENSION
        || height > crate::core::MAX_DIMENSION
        || u64::from(width) * u64::from(height) > crate::core::MAX_PIXELS
    {
        return Err(crate::core::Failure::Capture);
    }
    let expected = (u64::from(width) * u64::from(height) * 4) as usize;
    if rgba.len() != expected {
        return Err(crate::core::Failure::Capture);
    }
    let mut opaque = rgba.to_vec();
    for px in opaque.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    encode_fast_rgba_png(width, height, &opaque)
}

/// Translate an active drag `(start, cur)` by `(dx, dy)` in monitor-local
/// logical coordinates while clamping the resulting rectangle strictly inside
/// `[0.0, max_w] × [0.0, max_h]` and preserving exact width, height, and drag
/// direction. Used for Spacebar-reposition and Arrow-key nudging on overlays.
pub fn translate_drag_clamped(
    start: (f64, f64),
    cur: (f64, f64),
    dx: f64,
    dy: f64,
    max_w: f64,
    max_h: f64,
) -> ((f64, f64), (f64, f64)) {
    if ![start.0, start.1, cur.0, cur.1, dx, dy, max_w, max_h]
        .iter()
        .all(|v| v.is_finite())
        || max_w <= 0.0
        || max_h <= 0.0
    {
        return (start, cur);
    }
    let sx = start.0.clamp(0.0, max_w);
    let sy = start.1.clamp(0.0, max_h);
    let ex = cur.0.clamp(0.0, max_w);
    let ey = cur.1.clamp(0.0, max_h);
    let min_x = sx.min(ex);
    let max_x = sx.max(ex);
    let min_y = sy.min(ey);
    let max_y = sy.max(ey);
    let cdx = dx.clamp(-min_x, max_w - max_x);
    let cdy = dy.clamp(-min_y, max_h - max_y);
    ((sx + cdx, sy + cdy), (ex + cdx, ey + cdy))
}

/// Bright and dimmed opaque BGRA8 backing layers for frozen-screen overlays.
pub type FrozenBgraLayers = (Vec<[u8; 4]>, Vec<[u8; 4]>);

/// Convert a tightly-packed RGBA8 monitor frame into two opaque BGRA8 pixel
/// buffers for frozen-screen overlay rendering: `(bright_bgra, dimmed_bgra)`,
/// where `dimmed_bgra` blends black at `dim_alpha / 255` over the frame.
/// Returns `None` if `rgba.len() != width * height * 4` or bounds fail.
pub fn rgba_to_frozen_bgra_layers(
    width: u32,
    height: u32,
    rgba: &[u8],
    dim_alpha: u8,
) -> Option<FrozenBgraLayers> {
    if width == 0
        || height == 0
        || width > MAX_FRAME_DIM
        || height > MAX_FRAME_DIM
        || u64::from(width) * u64::from(height) > MAX_FRAME_PIXELS
    {
        return None;
    }
    let px_count = usize::try_from(u64::from(width) * u64::from(height)).ok()?;
    let expected = px_count.checked_mul(4)?;
    if rgba.len() != expected {
        return None;
    }
    let keep = u16::from(255u8.saturating_sub(dim_alpha));
    let mut bright = Vec::with_capacity(px_count);
    let mut dimmed = Vec::with_capacity(px_count);
    for px in rgba.as_chunks::<4>().0 {
        let b = px[2];
        let g = px[1];
        let r = px[0];
        bright.push([b, g, r, 255]);
        dimmed.push([
            ((u16::from(b) * keep + 127) / 255) as u8,
            ((u16::from(g) * keep + 127) / 255) as u8,
            ((u16::from(r) * keep + 127) / 255) as u8,
            255,
        ]);
    }
    Some((bright, dimmed))
}

/// Platform selector boundary for per-monitor region overlays (implemented by
/// `Win32RegionSelector` on Windows).
#[async_trait::async_trait]
pub trait OverlaySelector: Send + Sync {
    async fn select(
        &self,
        monitors: &[CaptureRect],
    ) -> Result<Option<CaptureRect>, crate::core::Failure>;
}

#[cfg(test)]
mod hardened_tests {
    use super::*;
    #[test]
    fn union_handles_negative_origins_and_huge_extents() {
        let left = CaptureRect {
            x: -2560,
            y: -200,
            width: 2560,
            height: 1440,
        };
        let right = CaptureRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(
            monitor_union(&[left, right]),
            Some(CaptureRect {
                x: -2560,
                y: -200,
                width: 4480,
                height: 1440
            })
        );
        assert_eq!(monitor_union(&[]), None);
        assert!(monitor_union(&[
            CaptureRect {
                x: i32::MIN,
                y: 0,
                width: 1,
                height: 1
            },
            CaptureRect {
                x: i32::MAX,
                y: 0,
                width: u32::MAX,
                height: 1
            }
        ])
        .is_none());
    }
    #[test]
    fn mixed_dpi_cross_monitor_drags_are_constrained_in_both_directions() {
        let left = CaptureRect {
            x: -2560,
            y: -200,
            width: 2560,
            height: 1440,
        };
        let expected = Some(CaptureRect {
            x: -2560,
            y: -180,
            width: 2560,
            height: 180,
        });
        assert_eq!(
            constrained_drag(left, 2.0, (-100.0, 10.0), (1400.0, 100.0)),
            expected
        );
        assert_eq!(
            constrained_drag(left, 2.0, (1400.0, 100.0), (-100.0, 10.0)),
            expected
        );
        let right = CaptureRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(
            constrained_drag(right, 1.0, (-500.0, 10.0), (500.0, 100.0)),
            Some(CaptureRect {
                x: 0,
                y: 10,
                width: 500,
                height: 90
            })
        );
        assert!(constrained_drag(right, f64::NAN, (0.0, 0.0), (1.0, 1.0)).is_none());
    }
    #[test]
    fn image_crop_forces_alpha_and_rejects_partial_capture() {
        let image = image::RgbaImage::from_pixel(10, 10, image::Rgba([12, 34, 56, 0]));
        let png = capture_screen_region_png(
            &image,
            CaptureRect {
                x: 1,
                y: 2,
                width: 3,
                height: 4,
            },
        )
        .unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (3, 4));
        assert!(decoded.pixels().all(|p| p.0 == [12, 34, 56, 255]));
        assert!(capture_screen_region_png(
            &image,
            CaptureRect {
                x: 9,
                y: 2,
                width: 3,
                height: 4
            }
        )
        .is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_slurp_default_geometry() {
        assert_eq!(
            parse_slurp_geometry("10,20 300x400"),
            Some(CaptureRect {
                x: 10,
                y: 20,
                width: 300,
                height: 400
            })
        );
        // Tolerate surrounding whitespace/newline.
        assert_eq!(
            parse_slurp_geometry("  0,0 1920x1080\n"),
            Some(CaptureRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            })
        );
    }

    #[test]
    fn parses_alternate_geometry_formats() {
        assert_eq!(
            parse_slurp_geometry("300x400+10+20"),
            Some(CaptureRect {
                x: 10,
                y: 20,
                width: 300,
                height: 400
            })
        );
        assert_eq!(
            parse_slurp_geometry("10,20,300,400"),
            Some(CaptureRect {
                x: 10,
                y: 20,
                width: 300,
                height: 400
            })
        );
        // Space-padded comma lists and negative ImageMagick offsets.
        assert_eq!(
            parse_slurp_geometry("10, 20, 300, 400"),
            Some(CaptureRect {
                x: 10,
                y: 20,
                width: 300,
                height: 400
            })
        );
        assert_eq!(
            parse_slurp_geometry("300x400-100+20"),
            Some(CaptureRect {
                x: -100,
                y: 20,
                width: 300,
                height: 400
            })
        );
        assert_eq!(
            parse_slurp_geometry("300x400+10-20"),
            Some(CaptureRect {
                x: 10,
                y: -20,
                width: 300,
                height: 400
            })
        );
        assert_eq!(
            parse_slurp_geometry("300x400-100-200"),
            Some(CaptureRect {
                x: -100,
                y: -200,
                width: 300,
                height: 400
            })
        );
        assert_eq!(
            parse_slurp_geometry("300x400+-10+-20"),
            Some(CaptureRect {
                x: -10,
                y: -20,
                width: 300,
                height: 400
            })
        );
    }

    #[test]
    fn rejects_malformed_or_degenerate_geometry() {
        // Empty output = user cancelled / garbage.
        for bad in [
            "",
            "   ",
            "10,20",
            "a,b 1x1",
            "10,20 0x400",
            "10,20 300x0",
            "10,20 -3x4",
        ] {
            assert_eq!(parse_slurp_geometry(bad), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn accepts_negative_origins() {
        // Monitors arranged left of the primary have negative coordinates.
        assert_eq!(
            parse_slurp_geometry("-1920,0 1920x1080"),
            Some(CaptureRect {
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080
            })
        );
    }

    #[test]
    fn clamp_rect_intersects_and_translates() {
        let full = CaptureRect {
            x: 10,
            y: 10,
            width: 100,
            height: 100,
        };
        // Fully inside → unchanged.
        assert_eq!(
            clamp_rect(full, 1920, 1080),
            Some(CaptureRect {
                x: 10,
                y: 10,
                width: 100,
                height: 100
            })
        );
        // Hanging off the right/bottom edge → truncated.
        assert_eq!(
            clamp_rect(
                CaptureRect {
                    x: 1900,
                    y: 1000,
                    width: 100,
                    height: 100
                },
                1920,
                1080
            ),
            Some(CaptureRect {
                x: 1900,
                y: 1000,
                width: 20,
                height: 80
            })
        );
        // Negative origin → clamped to 0 with size reduced accordingly.
        assert_eq!(
            clamp_rect(
                CaptureRect {
                    x: -10,
                    y: -10,
                    width: 100,
                    height: 100
                },
                1920,
                1080
            ),
            Some(CaptureRect {
                x: 0,
                y: 0,
                width: 90,
                height: 90
            })
        );
        // Completely outside → None (nothing to OCR).
        assert_eq!(
            clamp_rect(
                CaptureRect {
                    x: 2000,
                    y: 0,
                    width: 10,
                    height: 10
                },
                1920,
                1080
            ),
            None
        );
        // Zero-size after clamp → None.
        assert_eq!(
            clamp_rect(
                CaptureRect {
                    x: 1920,
                    y: 0,
                    width: 10,
                    height: 10
                },
                1920,
                1080
            ),
            None
        );
    }

    #[test]
    fn clamp_rect_saturates_on_huge_values() {
        // i32::MAX width must not overflow when added to x.
        let rect = CaptureRect {
            x: 0,
            y: 0,
            width: u32::MAX,
            height: u32::MAX,
        };
        assert_eq!(
            clamp_rect(rect, 100, 100),
            Some(CaptureRect {
                x: 0,
                y: 0,
                width: 100,
                height: 100
            })
        );
    }

    #[test]
    fn monitor_local_crop_translates_negative_origin_monitor() {
        // Monitor left of primary at negative origin, mixed-DPI arrangement.
        let monitors = [
            CaptureRect {
                x: -2560,
                y: -200,
                width: 2560,
                height: 1440,
            },
            CaptureRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        // Selection fully inside the left monitor → index + local coords.
        assert_eq!(
            monitor_local_crop(
                &monitors,
                CaptureRect {
                    x: -2560,
                    y: -180,
                    width: 2560,
                    height: 180,
                }
            ),
            Some((
                0,
                CaptureRect {
                    x: 0,
                    y: 20,
                    width: 2560,
                    height: 180,
                }
            ))
        );
        // Selection in the right monitor maps to index 1, origin-relative.
        assert_eq!(
            monitor_local_crop(
                &monitors,
                CaptureRect {
                    x: 10,
                    y: 10,
                    width: 500,
                    height: 90,
                }
            ),
            Some((
                1,
                CaptureRect {
                    x: 10,
                    y: 10,
                    width: 500,
                    height: 90,
                }
            ))
        );
    }

    #[test]
    fn monitor_local_crop_rejects_cross_monitor_spill() {
        // A selection that hangs off its origin monitor means the overlay's
        // clamp failed — reject, never truncate.
        let monitors = [CaptureRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }];
        assert_eq!(
            monitor_local_crop(
                &monitors,
                CaptureRect {
                    x: 1000,
                    y: 0,
                    width: 1000,
                    height: 100,
                }
            ),
            None
        );
        assert_eq!(
            monitor_local_crop(
                &monitors,
                CaptureRect {
                    x: 0,
                    y: 1000,
                    width: 100,
                    height: 200,
                }
            ),
            None
        );
        // Origin in the gap / outside every monitor → None.
        assert_eq!(
            monitor_local_crop(
                &monitors,
                CaptureRect {
                    x: 5000,
                    y: 5000,
                    width: 10,
                    height: 10,
                }
            ),
            None
        );
    }

    #[test]
    fn monitor_local_crop_rejects_zero_size_selection() {
        // A click without a drag: zero-size is a cancel, not a crop.
        let monitors = [CaptureRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }];
        assert_eq!(
            monitor_local_crop(
                &monitors,
                CaptureRect {
                    x: 100,
                    y: 100,
                    width: 0,
                    height: 50,
                }
            ),
            None
        );
        assert_eq!(
            monitor_local_crop(
                &monitors,
                CaptureRect {
                    x: 100,
                    y: 100,
                    width: 50,
                    height: 0,
                }
            ),
            None
        );
    }

    #[test]
    fn monitor_local_crop_handles_extreme_u32_and_i32_max_bounds() {
        // u32::MAX extent must not wrap negative when cast to i32.
        let huge = [CaptureRect {
            x: 0,
            y: 0,
            width: u32::MAX,
            height: u32::MAX,
        }];
        assert_eq!(
            monitor_local_crop(
                &huge,
                CaptureRect {
                    x: 100,
                    y: 200,
                    width: 50,
                    height: 60,
                }
            ),
            Some((
                0,
                CaptureRect {
                    x: 100,
                    y: 200,
                    width: 50,
                    height: 60,
                }
            ))
        );
        // Monitor spanning past i32::MAX must still match an origin at i32::MAX.
        let high_origin = [CaptureRect {
            x: i32::MAX - 10,
            y: i32::MAX - 10,
            width: 100,
            height: 100,
        }];
        assert_eq!(
            monitor_local_crop(
                &high_origin,
                CaptureRect {
                    x: i32::MAX,
                    y: i32::MAX,
                    width: 10,
                    height: 10,
                }
            ),
            Some((
                0,
                CaptureRect {
                    x: 10,
                    y: 10,
                    width: 10,
                    height: 10,
                }
            ))
        );
    }

    #[test]
    fn drag_clamped_at_monitor_edge_crops_exactly_to_the_edge() {
        // End-to-end mapping: a drag that runs past the monitor edge is
        // clamped by constrained_drag, and the clamped selection maps to a
        // local crop that reaches exactly to the monitor edge.
        let monitor = CaptureRect {
            x: -2560,
            y: -200,
            width: 2560,
            height: 1440,
        };
        // Logical drag from inside to far past the right/bottom edge.
        let clamped = constrained_drag(monitor, 2.0, (10.0, 10.0), (2000.0, 1000.0))
            .expect("clamped drag survives");
        assert_eq!(
            clamped,
            CaptureRect {
                x: -2540,
                y: -180,
                width: 2540,
                height: 1440 - 20,
            }
        );
        let (idx, local) = monitor_local_crop(&[monitor], clamped).expect("maps cleanly");
        assert_eq!(idx, 0);
        assert_eq!(
            local,
            CaptureRect {
                x: 20,
                y: 20,
                width: 2540,
                height: 1420,
            }
        );
        // A drag entirely outside the monitor clamps to nothing (cancel).
        assert_eq!(
            constrained_drag(monitor, 2.0, (-5.0, -5.0), (-1.0, -1.0)),
            None
        );
    }

    #[test]
    fn region_preflight_allows_8k_monitor_with_small_selection() {
        // 7680x4320 = 33.2M px > MAX_PIXELS (32M): the old guard rejected
        // the WHOLE frame, so an 8K monitor could never capture even a
        // tiny region. The frame ceiling must cover 8K; the SELECTION is
        // what MAX_PIXELS bounds.
        let small = CaptureRect {
            x: 100,
            y: 100,
            width: 800,
            height: 600,
        };
        assert!(region_preflight(7680, 4320, small));
        // A 4K monitor obviously fine too.
        assert!(region_preflight(3840, 2160, small));
    }

    #[test]
    fn region_preflight_bounds_the_selection_by_max_pixels() {
        // A selection larger than MAX_PIXELS (what OCR processes) is out.
        let w = 8_000u32;
        let h = (crate::core::MAX_PIXELS / u64::from(w)) as u32 + 1; // > MAX_PIXELS
        assert!(u64::from(w) * u64::from(h) > crate::core::MAX_PIXELS);
        assert!(!region_preflight(
            16_384,
            16_384,
            CaptureRect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            }
        ));
    }

    #[test]
    fn region_preflight_rejects_oversize_frames_and_mismatched_selections() {
        let small = CaptureRect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        // Zero-size frame is invalid.
        assert!(!region_preflight(0, 4320, small));
        // Frame beyond the documented whole-monitor ceiling (>16384 dim or
        // >64M px) is invalid even for a tiny selection.
        assert!(!region_preflight(16_385, 4320, small));
        assert!(!region_preflight(16_384, 16_385, small));
        // Selection must fit the frame (bad mapping = reject).
        assert!(!region_preflight(
            100,
            100,
            CaptureRect {
                x: 90,
                y: 90,
                width: 20,
                height: 20,
            }
        ));
        // Zero-size selection is a cancel, not a frame.
        assert!(!region_preflight(
            3840,
            2160,
            CaptureRect {
                x: 0,
                y: 0,
                width: 0,
                height: 10,
            }
        ));
    }

    #[test]
    fn sniffs_png_signature() {
        assert!(is_png(&[
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0
        ]));
        assert!(!is_png(b"PNGPNGPNG"));
        assert!(!is_png(&[0x89, b'P', b'N', b'G']));
        assert!(!is_png(b""));
    }

    #[test]
    fn indicator_position_centers_on_monitor_top() {
        // 1920-wide monitor at origin, scale 1: pill centered, 24px down.
        let (x, y) = indicator_position(0, 0, 1920, 1.0);
        assert!((x - (1920.0 - PROGRESS_WIDTH) / 2.0).abs() < 0.01);
        assert!((y - 24.0).abs() < 0.01);
    }

    #[test]
    fn indicator_position_handles_scaled_secondary_monitor() {
        // Left-of-primary monitor at x=-2560, 2x scale (physical coords in,
        // logical position out).
        let (x, y) = indicator_position(-2560, 0, 2560, 2.0);
        // Physical pill width 440 → centered: (-2560 + (2560-440)/2)/2.
        assert!((x - (-2560.0 + (2560.0 - 440.0) / 2.0) / 2.0).abs() < 0.01);
        assert!((y - 24.0).abs() < 0.01);
    }

    #[test]
    fn indicator_position_never_divides_by_zero_or_returns_nan() {
        for bad_scale in [0.0, -2.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let (x, y) = indicator_position(0, 0, 1920, bad_scale);
            assert!(x.is_finite() && y.is_finite(), "scale {bad_scale:?}");
        }
    }

    #[test]
    fn slurp_geometry_string_roundtrips_through_parser() {
        for rect in [
            CaptureRect {
                x: 10,
                y: 20,
                width: 300,
                height: 400,
            },
            CaptureRect {
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ] {
            let s = slurp_geometry_string(rect);
            assert_eq!(parse_slurp_geometry(&s), Some(rect), "roundtrip {s:?}");
        }
    }

    #[test]
    fn rgba_to_png_forces_opaque_alpha_and_rejects_bad_sizes() {
        let data = vec![12u8, 34, 56, 0, 200, 201, 202, 0];
        let png = rgba_to_png(2, 1, &data).unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.pixels().collect::<Vec<_>>()[0].0, [12, 34, 56, 255]);
        assert_eq!(
            decoded.pixels().collect::<Vec<_>>()[1].0,
            [200, 201, 202, 255]
        );
        // Wrong byte count, zero dimensions, or exceeding MAX_DIMENSION are rejected.
        assert!(rgba_to_png(2, 1, &data[..4]).is_err());
        assert!(rgba_to_png(0, 1, &data).is_err());
        assert!(rgba_to_png(1, 0, &data).is_err());
        assert!(rgba_to_png(crate::core::MAX_DIMENSION + 1, 1, &[]).is_err());
        assert!(rgba_to_png(1, crate::core::MAX_DIMENSION + 1, &[]).is_err());
    }

    #[test]
    fn crop_rgba_opaque_extracts_subrect_and_forces_alpha() {
        // 4x3 frame where pixel (x, y) = [x, y, 42, 0].
        let mut frame = Vec::with_capacity(4 * 3 * 4);
        for y in 0..3u8 {
            for x in 0..4u8 {
                frame.extend_from_slice(&[x, y, 42, 0]);
            }
        }
        let cropped = crop_rgba_opaque(
            4,
            3,
            &frame,
            CaptureRect {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            },
        )
        .unwrap();
        assert_eq!(
            cropped,
            vec![
                1, 1, 42, 255, 2, 1, 42, 255, // row y=1
                1, 2, 42, 255, 2, 2, 42, 255, // row y=2
            ]
        );
        // Out-of-bounds crop or wrong buffer length returns None.
        assert!(crop_rgba_opaque(
            4,
            3,
            &frame,
            CaptureRect {
                x: 3,
                y: 0,
                width: 2,
                height: 1,
            }
        )
        .is_none());
        assert!(crop_rgba_opaque(
            4,
            3,
            &frame[..16],
            CaptureRect {
                x: 0,
                y: 0,
                width: 2,
                height: 1,
            }
        )
        .is_none());
    }

    #[test]
    fn translate_drag_clamped_preserves_size_and_clamps_to_monitor_edges() {
        // Normal shift inside bounds preserves exact size and direction.
        let (s, e) =
            translate_drag_clamped((10.0, 20.0), (110.0, 70.0), 50.0, -10.0, 1000.0, 500.0);
        assert_eq!(s, (60.0, 10.0));
        assert_eq!(e, (160.0, 60.0));

        // Shift past right/top edges clamps without shrinking the rectangle.
        let (s, e) =
            translate_drag_clamped((900.0, 50.0), (980.0, 10.0), 500.0, -500.0, 1000.0, 500.0);
        assert_eq!(s, (920.0, 40.0));
        assert_eq!(e, (1000.0, 0.0));
        assert!((e.0 - s.0 - 80.0).abs() < 1e-9);
        assert!((s.1 - e.1 - 40.0).abs() < 1e-9);

        // Non-finite input returns unchanged.
        assert_eq!(
            translate_drag_clamped((1.0, 2.0), (3.0, 4.0), f64::NAN, 0.0, 100.0, 100.0),
            ((1.0, 2.0), (3.0, 4.0))
        );
    }

    #[test]
    fn rgba_to_frozen_bgra_layers_converts_channels_and_dims_opaque() {
        let rgba = vec![200, 100, 50, 0, 255, 255, 255, 255];
        let (bright, dimmed) = rgba_to_frozen_bgra_layers(2, 1, &rgba, 120).unwrap();
        assert_eq!(bright, vec![[50, 100, 200, 255], [255, 255, 255, 255]]);
        // keep = 255 - 120 = 135; 255 * 135 / 255 = 135
        assert_eq!(dimmed[1], [135, 135, 135, 255]);
        assert_eq!(dimmed[0][3], 255);
        assert!(dimmed[0][0] < bright[0][0] && dimmed[0][2] < bright[0][2]);
        // Rejects mismatched byte counts or zero dimensions.
        assert!(rgba_to_frozen_bgra_layers(2, 1, &rgba[..4], 120).is_none());
        assert!(rgba_to_frozen_bgra_layers(0, 1, &[], 120).is_none());
    }
}
