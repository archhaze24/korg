//! Tag and duration access for the formats the pipeline touches.

use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::flac::FlacFile;
use lofty::mpeg::MpegFile;
use lofty::ogg::{OggPictureStorage, OpusFile, tag::VorbisComments};
use lofty::picture::{MimeType, Picture, PictureInformation};
use lofty::tag::Accessor;

/// Basic facts about a track used for the LRCLIB lookup.
#[derive(Debug, Clone, Default)]
pub struct TrackInfo {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub length: f64,
}

/// ReplayGain / R128 keys, in any letter case.
pub fn is_gain_tag(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.starts_with("replaygain_") || lower.starts_with("r128_")
}

/// Keys opusenc adds that are dropped from the result, plus gain tags.
fn is_encoder_tag(key: &str) -> bool {
    key.eq_ignore_ascii_case("encoder") || key.eq_ignore_ascii_case("encoder_options") || is_gain_tag(key)
}

pub fn read_info(path: &Path) -> Result<TrackInfo> {
    let file = lofty::read_from_path(path).with_context(|| format!("read tags of {}", path.display()))?;
    let tag = file.primary_tag().or_else(|| file.first_tag()).ok_or_else(|| anyhow!("no tags: {}", path.display()))?;
    Ok(TrackInfo {
        title: tag.title().map(|v| v.into_owned()).unwrap_or_default(),
        artist: tag.artist().map(|v| v.into_owned()).unwrap_or_default(),
        album: tag.album().map(|v| v.into_owned()).unwrap_or_default(),
        length: file.properties().duration().as_secs_f64(),
    })
}

/// Duration in seconds as the container reports it.
pub fn duration(path: &Path) -> Result<f64> {
    let file = lofty::read_from_path(path).with_context(|| format!("read {}", path.display()))?;
    Ok(file.properties().duration().as_secs_f64())
}

/// Removes matching comments while keeping the order and case of everything else.
fn remove_comments(tag: &mut VorbisComments, remove: impl Fn(&str) -> bool) -> bool {
    if !tag.items().any(|(key, _)| remove(key)) {
        return false;
    }
    let items: Vec<_> = tag.take_items().collect();
    for (key, value) in items {
        if !remove(&key) {
            tag.push(key, value);
        }
    }
    true
}

pub fn flac_has_gain_tags(path: &Path) -> Result<bool> {
    let mut file = File::open(path)?;
    let flac =
        FlacFile::read_from(&mut file, ParseOptions::new()).with_context(|| format!("read {}", path.display()))?;
    Ok(flac.vorbis_comments().is_some_and(|tag| tag.items().any(|(key, _)| is_gain_tag(key))))
}

/// Deletes ReplayGain tags from a FLAC file in place.
pub fn strip_flac_gain_tags(path: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    let mut flac = FlacFile::read_from(&mut file, ParseOptions::new())?;
    drop(file);
    if let Some(tag) = flac.vorbis_comments_mut()
        && remove_comments(tag, is_gain_tag)
    {
        flac.save_to_path(path, WriteOptions::default())?;
    }
    Ok(())
}

/// Pictures stored as comments by some taggers. In an Opus file they are read as pictures,
/// not comments, so they are neither compared nor copied.
fn is_picture_comment(key: &str) -> bool {
    key.eq_ignore_ascii_case("metadata_block_picture") || key.eq_ignore_ascii_case("coverart")
}

/// Comments as they should match between a FLAC and its Opus file: no gain, encoder or
/// picture tags, keys in upper case, sorted.
fn comparable(tag: Option<&VorbisComments>) -> Vec<(String, String)> {
    let mut items: Vec<(String, String)> = tag
        .into_iter()
        .flat_map(|tag| tag.items())
        .filter(|(key, _)| !is_encoder_tag(key) && !is_picture_comment(key))
        .map(|(key, value)| (key.to_ascii_uppercase(), value.to_string()))
        .collect();
    items.sort();
    items
}

/// The parts of an encoded track that must follow its FLAC.
#[derive(Debug, PartialEq)]
pub struct Fingerprint {
    pub comments: Vec<(String, String)>,
    pub duration: f64,
}

pub fn flac_fingerprint(path: &Path) -> Result<Fingerprint> {
    let mut file = File::open(path)?;
    let flac =
        FlacFile::read_from(&mut file, ParseOptions::new()).with_context(|| format!("read {}", path.display()))?;
    Ok(Fingerprint {
        comments: comparable(flac.vorbis_comments()),
        duration: flac.properties().duration().as_secs_f64(),
    })
}

pub fn opus_fingerprint(path: &Path) -> Result<Fingerprint> {
    let mut file = File::open(path)?;
    let opus =
        OpusFile::read_from(&mut file, ParseOptions::new()).with_context(|| format!("read {}", path.display()))?;
    Ok(Fingerprint {
        comments: comparable(Some(opus.vorbis_comments())),
        duration: opus.properties().duration().as_secs_f64(),
    })
}

/// Gives the Opus file at `opus` the comments of `flac`, keeping its own gain tags and
/// pictures. Rewrites `opus` in place.
pub fn sync_opus_tags(flac: &Path, opus: &Path) -> Result<()> {
    let mut file = File::open(flac)?;
    let source = FlacFile::read_from(&mut file, ParseOptions::new())?;
    let mut file = File::open(opus)?;
    let mut target = OpusFile::read_from(&mut file, ParseOptions::new())?;
    drop(file);
    let tag = target.vorbis_comments_mut();
    let gain: Vec<(String, String)> = tag.take_items().filter(|(key, _)| is_gain_tag(key)).collect();
    if let Some(comments) = source.vorbis_comments() {
        for (key, value) in comments.items().filter(|(key, _)| !is_encoder_tag(key) && !is_picture_comment(key)) {
            tag.push(key.to_string(), value.to_string());
        }
    }
    for (key, value) in gain {
        tag.push(key, value);
    }
    target.save_to_path(opus, WriteOptions::default())?;
    Ok(())
}

/// Deletes ReplayGain TXXX frames from an MP3 file in place, so the next scan recomputes them.
pub fn strip_mp3_gain_tags(path: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    let mut mp3 = MpegFile::read_from(&mut file, ParseOptions::new())?;
    drop(file);
    if let Some(tag) = mp3.id3v2_mut() {
        for description in
            ["REPLAYGAIN_TRACK_GAIN", "REPLAYGAIN_TRACK_PEAK", "REPLAYGAIN_ALBUM_GAIN", "REPLAYGAIN_ALBUM_PEAK"]
        {
            tag.remove_user_text(description);
        }
        mp3.save_to_path(path, WriteOptions::default())?;
    }
    Ok(())
}

/// Turns picture data into smaller JPEG data, or `None` to keep the picture.
pub type Shrink = dyn Fn(&[u8]) -> Result<Option<Vec<u8>>>;

/// Replaces each embedded picture `shrink` returns new (JPEG) data for. A picture `shrink`
/// fails on stays as it is. Returns true when anything changed.
fn shrink_pictures(tag: &mut VorbisComments, shrink: &Shrink) -> Result<bool> {
    let mut changed = false;
    for index in 0..tag.pictures().len() {
        let (old, _) = &tag.pictures()[index];
        // A type 1 file icon must stay a 32x32 PNG.
        if old.pic_type() == lofty::picture::PictureType::Icon {
            continue;
        }
        let Ok(Some(data)) = shrink(old.data()) else { continue };
        let mut builder = Picture::unchecked(data).pic_type(old.pic_type()).mime_type(MimeType::Jpeg);
        if let Some(description) = old.description() {
            builder = builder.description(description.to_string());
        }
        let picture = builder.build();
        let info = PictureInformation::from_picture(&picture)?;
        tag.set_picture(index, picture, info);
        changed = true;
    }
    Ok(changed)
}

/// Deletes encoder and gain tags from a freshly encoded Opus file and lets `shrink` replace
/// oversized embedded pictures.
pub fn clean_opus_tags(path: &Path, shrink: &Shrink) -> Result<()> {
    let mut file = File::open(path)?;
    let mut opus = OpusFile::read_from(&mut file, ParseOptions::new())?;
    drop(file);
    let removed = remove_comments(opus.vorbis_comments_mut(), is_encoder_tag);
    let shrunk = shrink_pictures(opus.vorbis_comments_mut(), shrink)?;
    if removed || shrunk {
        opus.save_to_path(path, WriteOptions::default())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_tag_matching_ignores_case() {
        assert!(is_gain_tag("REPLAYGAIN_TRACK_GAIN"));
        assert!(is_gain_tag("replaygain_album_peak"));
        assert!(is_gain_tag("R128_TRACK_GAIN"));
        assert!(!is_gain_tag("ARTIST"));
        assert!(!is_gain_tag("MY_REPLAYGAIN_NOTE"));
    }

    #[test]
    fn comparison_ignores_gain_encoder_and_picture_comments() {
        let mut flac = VorbisComments::new();
        let mut opus = VorbisComments::new();
        for (k, v) in [("title", "A"), ("REPLAYGAIN_TRACK_GAIN", "1"), ("METADATA_BLOCK_PICTURE", "AAAA")] {
            flac.push(k.to_string(), v.to_string());
        }
        for (k, v) in [("TITLE", "A"), ("R128_TRACK_GAIN", "2"), ("ENCODER", "x")] {
            opus.push(k.to_string(), v.to_string());
        }
        assert_eq!(comparable(Some(&flac)), comparable(Some(&opus)));
        opus.push("ARTIST".to_string(), "B".to_string());
        assert_ne!(comparable(Some(&flac)), comparable(Some(&opus)));
    }

    #[test]
    fn only_pictures_with_new_data_are_replaced() {
        let mut tag = VorbisComments::new();
        for (data, description) in [(b"big".to_vec(), "front"), (b"small".to_vec(), "back")] {
            let picture = Picture::unchecked(data)
                .pic_type(lofty::picture::PictureType::CoverFront)
                .mime_type(MimeType::Jpeg)
                .description(description)
                .build();
            let info = PictureInformation { width: 1, height: 1, color_depth: 24, num_colors: 0 };
            tag.insert_picture(picture, Some(info)).unwrap();
        }
        let shrink = |data: &[u8]| -> Result<Option<Vec<u8>>> { Ok((data == b"big").then(tiny_jpeg)) };
        assert!(shrink_pictures(&mut tag, &shrink).unwrap());
        let pictures = tag.pictures();
        assert_eq!(pictures[0].0.data(), tiny_jpeg());
        assert_eq!(pictures[0].0.description(), Some("front"));
        assert_eq!(pictures[0].1.width, 8);
        assert_eq!(pictures[1].0.data(), b"small");
        // A failing shrink keeps the picture.
        let failing = |_: &[u8]| -> Result<Option<Vec<u8>>> { Err(anyhow!("broken")) };
        assert!(!shrink_pictures(&mut tag, &failing).unwrap());
    }

    fn tiny_jpeg() -> Vec<u8> {
        let mut out = Vec::new();
        let img = image::RgbImage::from_pixel(8, 4, image::Rgb([1, 2, 3]));
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80).encode_image(&img).unwrap();
        out
    }

    #[test]
    fn a_png_file_icon_stays_png_while_the_cover_becomes_jpeg() {
        use lofty::picture::PictureType;
        let mut tag = VorbisComments::new();
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(32, 32).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let data = png.into_inner();
        for kind in [PictureType::Icon, PictureType::CoverFront] {
            let picture = Picture::unchecked(data.clone()).pic_type(kind).mime_type(MimeType::Png).build();
            tag.insert_picture(picture, None).unwrap();
        }
        assert!(shrink_pictures(&mut tag, &crate::cover::shrink_picture).unwrap());
        assert_eq!(tag.pictures()[0].0.data(), data);
        assert_eq!(image::guess_format(tag.pictures()[1].0.data()).unwrap(), image::ImageFormat::Jpeg);
    }

    #[test]
    fn remove_comments_keeps_order_and_duplicates() {
        let mut tag = VorbisComments::new();
        for (k, v) in
            [("TITLE", "A"), ("artist", "X"), ("ENCODER", "libopus"), ("ARTIST", "Y"), ("R128_TRACK_GAIN", "1")]
        {
            tag.push(k.to_string(), v.to_string());
        }
        assert!(remove_comments(&mut tag, is_encoder_tag));
        let left: Vec<_> = tag.items().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert_eq!(
            left,
            vec![("TITLE".into(), "A".into()), ("artist".into(), "X".into()), ("ARTIST".into(), "Y".into())]
        );
        assert!(!remove_comments(&mut tag, is_encoder_tag));
    }
}
