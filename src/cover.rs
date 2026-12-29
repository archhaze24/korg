//! Step 1: normalize album covers to a clean `cover.jpg`.
//!
//! Covers with a side over 2000 px, an EXIF rotation, or (when it clearly shrinks them) a
//! file size over 1.5 MiB are resized and re-encoded as a progressive JPEG at quality 90.
//! The rest only lose their metadata segments; their pixel data is never recompressed.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use image::imageops::{self, FilterType};
use image::metadata::Orientation;
use image::{ImageDecoder, ImageFormat, ImageReader};

use crate::fsutil::{regular_file, stage};

/// File names (compared case-insensitively) treated as an album cover.
pub const COVER_NAMES: [&str; 4] = ["cover.jpg", "cover.jpeg", "front.jpg", "folder.jpg"];
pub const TARGET_NAME: &str = "cover.jpg";

const MAX_SIDE: u32 = 2000;
const MAX_BYTES: usize = 3 * 1024 * 1024 / 2;
const QUALITY: u8 = 90;

pub fn is_cover_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    COVER_NAMES.contains(&lower.as_str())
}

/// Cover candidates inside `folder` (not recursive).
pub fn candidates(folder: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && is_cover_name(&entry.file_name().to_string_lossy()) {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

/// The candidate to use: the only one, or else the only one named `cover.*`, which wins over
/// a `front.jpg` or a `folder.jpg` that Windows Media Player and other tools leave behind.
/// `None` when the choice is ambiguous; the others are left alone either way.
pub fn pick(found: &[PathBuf]) -> Option<&PathBuf> {
    if let [only] = found {
        return Some(only);
    }
    let mut covers = found
        .iter()
        .filter(|path| path.file_stem().is_some_and(|stem| stem.to_string_lossy().eq_ignore_ascii_case("cover")));
    match (covers.next(), covers.next()) {
        (Some(cover), None) => Some(cover),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct CoverOutcome {
    pub target: PathBuf,
    pub before: usize,
    pub after: usize,
    /// True when the file on disk was (or, in a dry run, would be) rewritten or renamed.
    pub changed: bool,
}

/// Cleans one cover and stores it as `cover.jpg` next to the original.
pub fn process_cover(path: &Path, dry_run: bool) -> Result<CoverOutcome> {
    let target = path.with_file_name(TARGET_NAME);
    let renamed = path.file_name().is_none_or(|n| n != TARGET_NAME);
    let source = fs::symlink_metadata(path)?;
    ensure!(source.is_file(), "Expected a regular cover file at {}", path.display());
    let same_name = !renamed || regular_file(&target)?;
    if renamed && same_name {
        ensure!(
            same_file::is_same_file(path, &target)? && !entry_exists(&target)?,
            "Another cover already exists at {}",
            target.display()
        );
    }
    let raw = fs::read(path)?;
    let reader = ImageReader::new(std::io::Cursor::new(&raw)).with_guessed_format()?;
    // A PNG saved under a JPEG name (some downloaders do that) is converted.
    let png = match reader.format() {
        Some(ImageFormat::Jpeg) => false,
        Some(ImageFormat::Png) => true,
        _ => bail!("Expected JPEG: {}", path.display()),
    };
    let mut decoder = reader.into_decoder()?;
    let (width, height) = decoder.dimensions();
    let orientation = decoder.orientation()?;
    let oversized = width.max(height) > MAX_SIDE;
    // Stripping drops the EXIF orientation, so a rotated image must be re-encoded upright.
    let rotated = orientation != Orientation::NoTransforms;
    let cleaned = if png || oversized || rotated || raw.len() > MAX_BYTES {
        let recompressed = decode_cover(decoder, orientation, image::Limits::default())?;
        if png || oversized || rotated {
            recompressed
        } else {
            // Heavy but small-sided file: re-encoding only pays off when it clearly shrinks.
            // Without this a result that is still over the limit would be re-encoded
            // (and lose quality) on every run.
            let stripped = strip_jpeg_metadata(&raw)?;
            if recompressed.len() * 10 <= stripped.len() * 9 { recompressed } else { stripped }
        }
    } else {
        strip_jpeg_metadata(&raw)?
    };
    let changed = cleaned != raw || renamed;
    if changed && !dry_run {
        let staged = stage(&target, cleaned.as_slice())?;
        staged.as_file().set_permissions(source.permissions())?;
        if same_name {
            staged.persist(&target).map_err(|e| e.error)?;
            // Some case-insensitive filesystems keep the original spelling on replacement.
            if renamed && !entry_exists(&target)? {
                let staging = path.with_file_name(format!(".korg-case-{}", uuid::Uuid::new_v4().simple()));
                fs::rename(path, &staging)?;
                if let Err(err) = fs::rename(&staging, &target) {
                    fs::rename(&staging, path).with_context(|| format!("recover cover from {}", staging.display()))?;
                    return Err(err.into());
                }
            }
        } else {
            staged.persist_noclobber(&target).map_err(|e| e.error)?;
            fs::remove_file(path)?;
        }
    }
    Ok(CoverOutcome { target, before: raw.len(), after: cleaned.len(), changed })
}

/// Brings artwork embedded in a track to the rules for `cover.jpg`. A JPEG with a side over
/// 2000 px is resized, one over 1.5 MiB is re-encoded when that saves 10% or more. A PNG is
/// always turned into a JPEG (resized the same way), with any transparency on white. Returns
/// `None` when the picture should stay as it is, including formats other than JPEG and PNG.
pub fn shrink_picture(data: &[u8]) -> Result<Option<Vec<u8>>> {
    let reader = ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()?;
    let png = match reader.format() {
        Some(ImageFormat::Png) => true,
        Some(ImageFormat::Jpeg) => false,
        _ => return Ok(None),
    };
    let mut decoder = reader.into_decoder()?;
    let (width, height) = decoder.dimensions();
    let oversized = width.max(height) > MAX_SIDE;
    if !png && !oversized && data.len() <= MAX_BYTES {
        return Ok(None);
    }
    let orientation = decoder.orientation()?;
    let recompressed = decode_cover(decoder, orientation, image::Limits::default())?;
    Ok((png || oversized || recompressed.len() * 10 <= data.len() * 9).then_some(recompressed))
}

fn decode_cover(
    mut decoder: impl ImageDecoder,
    orientation: Orientation,
    mut limits: image::Limits,
) -> Result<Vec<u8>> {
    // Like ImageReader::decode, account for the decoded pixels before allocating them.
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let icc = rgb_profile(&mut decoder);
    let mut img = image::DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    let rgb = if img.color().has_alpha() { on_white(&img.into_rgba8()) } else { img.into_rgb8() };
    recompress(rgb, icc.as_deref())
}

/// Blends a picture with transparency onto a white background.
fn on_white(rgba: &image::RgbaImage) -> image::RgbImage {
    image::RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let blend = |c: u8| ((u16::from(c) * u16::from(a) + 255 * (255 - u16::from(a))) / 255) as u8;
        image::Rgb([blend(r), blend(g), blend(b)])
    })
}

/// True when the directory listing contains exactly this file name (case-sensitive check).
fn entry_exists(path: &Path) -> Result<bool> {
    let parent = path.parent().context("missing cover folder")?;
    let name = path.file_name().context("missing cover name")?;
    for entry in fs::read_dir(parent)? {
        if entry?.file_name() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Identifier at the start of an APP2 segment that holds (part of) an ICC profile.
const ICC_MARKER: &[u8] = b"ICC_PROFILE\0";

/// The source's color profile, if it describes RGB data: the re-encoded picture is always
/// RGB, so a CMYK or gray profile would be wrong for it.
fn rgb_profile(decoder: &mut impl ImageDecoder) -> Option<Vec<u8>> {
    decoder.icc_profile().ok().flatten().filter(|icc| icc.get(16..20) == Some(b"RGB "))
}

fn recompress(rgb: image::RgbImage, icc: Option<&[u8]>) -> Result<Vec<u8>> {
    let (width, height) = rgb.dimensions();
    let longest = width.max(height);
    let rgb = if longest > MAX_SIDE {
        let scale = f64::from(MAX_SIDE) / f64::from(longest);
        // Truncate like the original pipeline, but never go below one pixel.
        let new_w = ((f64::from(width) * scale) as u32).max(1);
        let new_h = ((f64::from(height) * scale) as u32).max(1);
        imageops::resize(&rgb, new_w, new_h, FilterType::Lanczos3)
    } else {
        rgb
    };
    let (width, height) = rgb.dimensions();
    let mut out = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, QUALITY);
    encoder.set_progressive(true);
    if let Some(icc) = icc {
        encoder.add_icc_profile(icc)?;
    }
    encoder.encode(rgb.as_raw(), u16::try_from(width)?, u16::try_from(height)?, jpeg_encoder::ColorType::Rgb)?;
    Ok(out)
}

/// Drops APP1..APP15 and COM segments without touching the coded image data.
///
/// APP0 (JFIF) stays, and so does Adobe APP14, which CMYK/YCCK images need to be
/// decoded correctly, and the ICC color profile (APP2 `ICC_PROFILE`): without it a cover
/// in Display P3 or Adobe RGB is shown with the wrong colors. Every scan is walked, so progressive files work too.
pub fn strip_jpeg_metadata(data: &[u8]) -> Result<Vec<u8>> {
    if data.get(..2) != Some(&[0xFF, 0xD8]) {
        bail!("Not a JPEG");
    }
    let mut out = data[..2].to_vec();
    let mut pos = 2;
    while pos < data.len() {
        let start = pos;
        if data[pos] != 0xFF {
            bail!("Invalid JPEG marker");
        }
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        let Some(&marker) = data.get(pos) else {
            bail!("Invalid JPEG marker");
        };
        pos += 1;
        if marker == 0xD9 {
            out.extend_from_slice(&data[start..pos]);
            return Ok(out);
        }
        let length = match data.get(pos..pos + 2) {
            Some(bytes) => usize::from(u16::from_be_bytes([bytes[0], bytes[1]])),
            None => 0,
        };
        if length < 2 || pos + length > data.len() {
            bail!("Invalid JPEG segment");
        }
        let end = pos + length;
        let icc = marker == 0xE2 && data[pos + 2..end].starts_with(ICC_MARKER);
        let metadata = ((0xE1..=0xEF).contains(&marker) || marker == 0xFE) && marker != 0xEE && !icc;
        if !metadata {
            out.extend_from_slice(&data[start..end]);
        }
        pos = end;
        if marker == 0xDA {
            // Entropy-coded data runs until the next real marker (not a stuffed
            // 0xFF00 or a restart marker).
            let scan_start = pos;
            while pos + 1 < data.len() {
                if data[pos] == 0xFF && data[pos + 1] != 0 && !(0xD0..=0xD7).contains(&data[pos + 1]) {
                    break;
                }
                pos += if data[pos] == 0xFF { 2 } else { 1 };
            }
            out.extend_from_slice(&data[scan_start..pos]);
        }
    }
    bail!("Missing JPEG end marker")
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let img = image::RgbImage::from_pixel(width, height, image::Rgb([50, 90, 170]));
        JpegEncoder::new_with_quality(&mut out, 85).encode_image(&img).unwrap();
        out
    }

    /// Inserts an APP1 (EXIF-like) and a COM segment right after SOI.
    fn with_metadata(data: &[u8]) -> Vec<u8> {
        let mut out = data[..2].to_vec();
        out.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x08, b'E', b'x', b'i', b'f', 0, 0]);
        out.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x05, b'h', b'i', b'!']);
        out.extend_from_slice(&data[2..]);
        out
    }

    #[test]
    fn strip_removes_metadata_and_is_idempotent() {
        let clean = jpeg(71, 43);
        let dirty = with_metadata(&clean);
        assert_ne!(clean, dirty);
        let stripped = strip_jpeg_metadata(&dirty).unwrap();
        assert_eq!(stripped, strip_jpeg_metadata(&clean).unwrap());
        assert_eq!(stripped, strip_jpeg_metadata(&stripped).unwrap());
        let before = image::load_from_memory(&dirty).unwrap();
        let after = image::load_from_memory(&stripped).unwrap();
        assert_eq!(before.as_bytes(), after.as_bytes());
    }

    /// A minimal ICC profile header for `space` ("RGB " or "CMYK"): enough to be told apart.
    fn profile(space: &[u8; 4]) -> Vec<u8> {
        let mut icc = vec![0u8; 128];
        icc[16..20].copy_from_slice(space);
        icc
    }

    /// Inserts an APP2 ICC segment right after SOI.
    fn with_icc(data: &[u8], icc: &[u8]) -> Vec<u8> {
        let mut payload = ICC_MARKER.to_vec();
        payload.extend_from_slice(&[1, 1]);
        payload.extend_from_slice(icc);
        let mut out = data[..2].to_vec();
        out.extend_from_slice(&[0xFF, 0xE2]);
        out.extend_from_slice(&u16::try_from(payload.len() + 2).unwrap().to_be_bytes());
        out.extend_from_slice(&payload);
        out.extend_from_slice(&data[2..]);
        out
    }

    fn icc_of(data: &[u8]) -> Option<Vec<u8>> {
        let mut decoder =
            ImageReader::new(std::io::Cursor::new(data)).with_guessed_format().ok()?.into_decoder().ok()?;
        decoder.icc_profile().ok().flatten()
    }

    #[test]
    fn color_profiles_survive_cleaning_and_resizing() {
        let rgb = profile(b"RGB ");
        let small = with_metadata(&with_icc(&jpeg(100, 100), &rgb));
        let stripped = strip_jpeg_metadata(&small).unwrap();
        assert!(stripped.len() < small.len());
        assert_eq!(icc_of(&stripped), Some(rgb.clone()));

        let big = with_icc(&jpeg(2400, 1000), &rgb);
        let resized = shrink_picture(&big).unwrap().expect("resized");
        assert_eq!(icc_of(&resized), Some(rgb));
        // A CMYK profile would be wrong for the RGB result, so it is left out.
        let cmyk = with_icc(&jpeg(2400, 1000), &profile(b"CMYK"));
        assert_eq!(icc_of(&shrink_picture(&cmyk).unwrap().expect("resized")), None);
    }

    #[test]
    fn strip_handles_progressive_scans() {
        let mut out = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut out, 80);
        encoder.set_progressive(true);
        let pixels: Vec<u8> = (0..64 * 48 * 3).map(|i| (i * 7 % 251) as u8).collect();
        encoder.encode(&pixels, 64, 48, jpeg_encoder::ColorType::Rgb).unwrap();
        let dirty = with_metadata(&out);
        let stripped = strip_jpeg_metadata(&dirty).unwrap();
        assert_eq!(stripped, out);
        assert!(image::load_from_memory(&stripped).is_ok());
    }

    #[test]
    fn strip_rejects_garbage() {
        assert!(strip_jpeg_metadata(b"nope").is_err());
        let mut truncated = jpeg(10, 10);
        truncated.truncate(truncated.len() - 2);
        assert!(strip_jpeg_metadata(&truncated).is_err());
    }

    #[test]
    fn large_cover_is_resized_and_second_pass_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.jpg");
        fs::write(&path, jpeg(3000, 1500)).unwrap();
        let first = process_cover(&path, false).unwrap();
        assert!(first.changed);
        let size = image::image_dimensions(&path).unwrap();
        assert_eq!(size, (2000, 1000));
        let bytes = fs::read(&path).unwrap();
        let second = process_cover(&path, false).unwrap();
        assert!(!second.changed);
        assert_eq!(bytes, fs::read(&path).unwrap());
    }

    /// Deterministic noise: compresses badly, so the file gets heavy without being large.
    fn noisy_jpeg(side: u32, quality: u8) -> Vec<u8> {
        let mut state = 0x2545_F491_u32;
        let img = image::RgbImage::from_fn(side, side, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [a, b, c, _] = state.to_be_bytes();
            image::Rgb([a, b, c])
        });
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, quality).encode_image(&img).unwrap();
        out
    }

    #[test]
    fn heavy_cover_is_reencoded_once_and_then_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.jpg");
        let heavy = noisy_jpeg(1200, 98);
        assert!(heavy.len() > MAX_BYTES, "fixture too light: {}", heavy.len());
        fs::write(&path, &heavy).unwrap();
        let first = process_cover(&path, false).unwrap();
        assert!(first.changed && first.after < first.before);
        let settled = fs::read(&path).unwrap();
        for _ in 0..2 {
            assert!(!process_cover(&path, false).unwrap().changed);
            assert_eq!(settled, fs::read(&path).unwrap());
        }
    }

    #[test]
    fn exif_rotation_is_applied_before_metadata_is_dropped() {
        // APP1 with a single IFD entry: Orientation = 6 (rotate 90 degrees clockwise).
        let exif: [u8; 36] = [
            0xFF, 0xE1, 0x00, 0x22, b'E', b'x', b'i', b'f', 0, 0, b'I', b'I', 0x2A, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3,
            0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
        ];
        let plain = jpeg(40, 20);
        let mut rotated = plain[..2].to_vec();
        rotated.extend_from_slice(&exif);
        rotated.extend_from_slice(&plain[2..]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.jpg");
        fs::write(&path, rotated).unwrap();
        assert!(process_cover(&path, false).unwrap().changed);
        assert_eq!(image::image_dimensions(&path).unwrap(), (20, 40));
        assert!(!process_cover(&path, false).unwrap().changed);
    }

    #[test]
    fn small_cover_keeps_pixels_and_loses_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.jpg");
        let clean = jpeg(200, 100);
        fs::write(&path, with_metadata(&clean)).unwrap();
        assert!(process_cover(&path, false).unwrap().changed);
        assert_eq!(fs::read(&path).unwrap(), strip_jpeg_metadata(&clean).unwrap());
    }

    #[test]
    fn decoded_pixels_count_towards_the_image_limit() {
        let reader = ImageReader::new(std::io::Cursor::new(jpeg(128, 128))).with_guessed_format().unwrap();
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(1024);
        let error = decode_cover(reader.into_decoder().unwrap(), Orientation::NoTransforms, limits).unwrap_err();
        assert!(matches!(error.downcast_ref::<image::ImageError>(), Some(image::ImageError::Limits(_))));
    }

    #[test]
    fn dry_run_touches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Front.jpg");
        fs::write(&path, jpeg(100, 100)).unwrap();
        let outcome = process_cover(&path, true).unwrap();
        assert!(outcome.changed);
        assert!(path.exists());
        assert!(!dir.path().join("cover.jpg").exists());
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_cover_preserves_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Front.jpg");
        fs::write(&path, with_metadata(&jpeg(80, 90))).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let result = process_cover(&path, false).unwrap();
        assert_eq!(fs::metadata(result.target).unwrap().permissions().mode() & 0o777, 0o640);
    }

    #[cfg(unix)]
    #[test]
    fn a_cover_must_not_replace_a_live_or_broken_link() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Front.jpg");
        let link = dir.path().join("cover.jpg");
        let other = dir.path().join("outside.jpg");
        fs::write(&path, jpeg(80, 90)).unwrap();
        symlink(&other, &link).unwrap();
        for dry_run in [true, false] {
            assert!(process_cover(&path, dry_run).is_err());
            assert!(link.is_symlink() && path.exists() && !other.exists());
        }
        fs::write(&other, "keep").unwrap();
        assert!(process_cover(&path, false).is_err());
        assert!(link.is_symlink() && path.exists());
        assert_eq!(fs::read(&other).unwrap(), b"keep");
    }

    #[test]
    fn renaming_leaves_no_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Cover.JPG");
        fs::write(&path, jpeg(100, 100)).unwrap();
        process_cover(&path, false).unwrap();
        let names: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("cover.jpg")]);
        assert_eq!(candidates(dir.path()).unwrap().len(), 1);
    }

    #[test]
    fn non_jpeg_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.jpg");
        fs::write(&path, b"\x89PNG\r\n\x1a\n not really a png").unwrap();
        assert!(process_cover(&path, false).is_err());
        fs::write(&path, b"GIF89a").unwrap();
        assert!(process_cover(&path, false).is_err());
    }

    #[test]
    fn a_png_named_cover_jpg_becomes_a_jpeg_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Folder.jpg");
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::from(image::RgbImage::from_pixel(300, 200, image::Rgb([200, 10, 10])))
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        fs::write(&path, png.into_inner()).unwrap();
        assert!(process_cover(&path, false).unwrap().changed);
        let target = dir.path().join(TARGET_NAME);
        assert_eq!(image::guess_format(&fs::read(&target).unwrap()).unwrap(), ImageFormat::Jpeg);
        assert_eq!(image::image_dimensions(&target).unwrap(), (300, 200));
        assert!(!path.exists());
        assert!(!process_cover(&target, false).unwrap().changed);
    }

    #[test]
    fn embedded_pictures_shrink_only_when_too_big() {
        let big = shrink_picture(&jpeg(3000, 1200)).unwrap().expect("resized");
        assert_eq!(image::load_from_memory(&big).unwrap().width(), 2000);
        assert!(shrink_picture(&jpeg(500, 500)).unwrap().is_none());
        let heavy = noisy_jpeg(1200, 98);
        let smaller = shrink_picture(&heavy).unwrap().expect("re-encoded");
        assert!(smaller.len() < heavy.len());
        assert!(shrink_picture(b"GIF89a not supported").unwrap().is_none());
        // Any PNG becomes a JPEG: a big one is resized, transparency ends up white.
        let png = |img: image::DynamicImage| {
            let mut out = std::io::Cursor::new(Vec::new());
            img.write_to(&mut out, ImageFormat::Png).unwrap();
            out.into_inner()
        };
        let big_png = png(image::RgbImage::from_pixel(2400, 1200, image::Rgb([9, 9, 9])).into());
        let converted = shrink_picture(&big_png).unwrap().expect("converted");
        assert_eq!(image::guess_format(&converted).unwrap(), ImageFormat::Jpeg);
        assert_eq!(image::load_from_memory(&converted).unwrap().width(), 2000);
        let small = png(image::RgbImage::from_pixel(300, 300, image::Rgb([9, 9, 9])).into());
        let converted = shrink_picture(&small).unwrap().expect("converted");
        assert_eq!(image::load_from_memory(&converted).unwrap().width(), 300);
        let clear = png(image::RgbaImage::from_pixel(64, 64, image::Rgba([9, 9, 9, 0])).into());
        let white = image::load_from_memory(&shrink_picture(&clear).unwrap().expect("converted")).unwrap().to_rgb8();
        assert!(white.get_pixel(10, 10).0.iter().all(|&c| c > 245), "{:?}", white.get_pixel(10, 10));
    }

    #[test]
    fn cover_wins_over_front_and_folder() {
        let paths = |names: &[&str]| names.iter().map(|n| PathBuf::from("a").join(n)).collect::<Vec<_>>();
        let found = paths(&["Cover.JPG", "Folder.jpg", "front.jpg"]);
        assert_eq!(pick(&found), Some(&found[0]));
        let found = paths(&["front.jpg"]);
        assert_eq!(pick(&found), Some(&found[0]));
        assert_eq!(pick(&paths(&["cover.jpeg", "cover.jpg"])), None);
        assert_eq!(pick(&paths(&["folder.jpg", "front.jpg"])), None);
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn name_matching_ignores_case() {
        for name in ["cover.jpg", "COVER.JPG", "Cover.jpeg", "Front.jpg", "folder.JPG"] {
            assert!(is_cover_name(name), "{name}");
        }
        assert!(!is_cover_name("back.jpg"));
        assert!(!is_cover_name("cover.png"));
    }
}
