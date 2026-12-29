//! Replace one source only after a complete decode of its staged replacement.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Command;

use crate::fakes::{Stamp, md5_hex};
use anyhow::{Context, Result, ensure};

// Only cache skips. A stale or damaged entry can never authorize a replacement.
#[derive(Default)]
pub struct Cache {
    entries: BTreeMap<String, Stamp>,
    dirty: bool,
    pub hits: usize,
}

impl Cache {
    pub fn load(path: &Path) -> Self {
        let entries = fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Self { entries, ..Self::default() }
    }

    pub fn inspect(&mut self, path: &Path) -> Result<bool> {
        let Some(key) = path.to_str() else { return candidate(path) };
        let stamp = Stamp::of(path)?;
        if self.entries.get(key) == Some(&stamp) {
            self.hits += 1;
            return Ok(false);
        }
        self.dirty = true;
        self.entries.remove(key);
        if candidate(path)? {
            return Ok(true);
        }
        self.entries.insert(key.to_owned(), stamp);
        Ok(false)
    }

    pub fn save(mut self, path: &Path, root: &Path, tracks: &[std::path::PathBuf]) -> Result<()> {
        let live: std::collections::HashSet<_> = tracks.iter().map(|p| p.as_path()).collect();
        let old_len = self.entries.len();
        self.entries.retain(|key, _| !Path::new(key).starts_with(root) || live.contains(Path::new(key)));
        if self.dirty || old_len != self.entries.len() {
            let _lock = crate::fsutil::lock_state(path)?;
            let mut latest = Self::load(path);
            latest.entries.retain(|key, _| !Path::new(key).starts_with(root));
            latest.entries.extend(self.entries.into_iter().filter(|(key, _)| live.contains(Path::new(key))));
            crate::fsutil::atomic_write(path, &serde_json::to_vec(&latest.entries)?)?;
        }
        Ok(())
    }
}

const RATE: u32 = 44_100;

fn info(path: &Path) -> Result<claxon::metadata::StreamInfo> {
    let options = claxon::FlacReaderOptions { metadata_only: true, read_vorbis_comment: false };
    Ok(claxon::FlacReader::new_ext(File::open(path)?, options)?.streaminfo())
}

fn candidate(path: &Path) -> Result<bool> {
    Ok(eligible(&info(path)?))
}

fn eligible(s: &claxon::metadata::StreamInfo) -> bool {
    s.sample_rate >= RATE && s.bits_per_sample >= 16 && (s.sample_rate > RATE || s.bits_per_sample > 16)
}

// Keep the new STREAMINFO and audio frames. Copy comments and pictures byte for byte,
// never the source seek table, whose offsets and sample numbers are now invalid.
fn assemble(source: &mut File, encoded: &mut File, out: &mut File) -> Result<()> {
    let mut header = [0; 42];
    encoded.read_exact(&mut header)?;
    ensure!(&header[..8] == b"fLaC\x00\x00\x00\x22", "unexpected encoder header");
    out.write_all(&header)?;
    blocks(encoded, None)?;
    source.seek(SeekFrom::Start(4))?;
    blocks(source, Some(out))?;
    out.write_all(&[0x81, 0, 0, 0])?; // final empty padding block
    io::copy(encoded, out)?;
    Ok(())
}

fn blocks(file: &mut File, mut dest: Option<&mut File>) -> Result<()> {
    loop {
        let mut h = [0; 4];
        file.read_exact(&mut h)?;
        let last = h[0] & 128 != 0;
        h[0] &= 127;
        let len = u32::from_be_bytes([0, h[1], h[2], h[3]]) as u64;
        match (h[0], dest.as_deref_mut()) {
            (4 | 6, Some(out)) => {
                out.write_all(&h)?;
                ensure!(io::copy(&mut file.take(len), out)? == len, "truncated metadata");
            }
            (0 | 1 | 3, _) | (_, None) => file.seek_relative(len as i64)?,
            (kind, _) => anyhow::bail!("cannot safely transfer FLAC metadata block {kind}"),
        }
        if last {
            return Ok(());
        }
    }
}

fn decoder(ffmpeg: &Path, path: &Path) -> Command {
    let mut cmd = crate::tools::command(ffmpeg);
    cmd.args(["-nostdin", "-v", "error", "-xerror", "-err_detect", "crccheck+explode", "-f", "flac", "-i"])
        .arg(path)
        .args(["-map", "0:a:0", "-map_metadata", "-1"]);
    cmd
}

// FLAC hashes interleaved samples as signed little-endian whole bytes (RFC 9639, 8.2).
// FFmpeg left-aligns non-byte-sized samples. Undo that shift on the checksum output only.
fn source_checksum(cmd: &mut Command, bits: u32) {
    let width = bits.next_multiple_of(8);
    cmd.args(["-map", "0:a:0"]);
    if width != bits {
        cmd.arg("-af").arg(format!("volume=1/{}:precision=fixed", 1 << (width - bits)));
    }
    cmd.arg("-c:a").arg(format!("pcm_s{width}le")).args(["-f", "md5", "-"]);
}

pub fn convert(path: &Path, ffmpeg: &Path, cancelled: impl Fn() -> bool) -> Result<()> {
    let parent = path.parent().context("missing parent")?;
    let mut source = File::open(path)?;
    let before = source.metadata()?;
    ensure!(!before.permissions().readonly(), "read-only source");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(before.nlink() == 1, "refusing to replace hard-linked audio");
    }
    #[cfg(windows)]
    ensure!(winapi_util::file::information(&source)?.number_of_links() == 1, "refusing to replace hard-linked audio");
    let input = info(path)?;
    ensure!(eligible(&input), "source format changed");
    let samples = input.samples.context("unknown source duration")?;
    let temp = || tempfile::Builder::new().prefix(".korg-").tempfile_in(parent);
    let encoded = temp()?;
    let mut cmd = decoder(ffmpeg, path);
    cmd.args([
        "-af",
        "aresample=44100:osf=s16:filter_size=128:dither_method=triangular",
        "-c:a",
        "flac",
        "-f",
        "flac",
        "-y",
    ])
    .arg(encoded.path());
    let checksum = md5_hex(&input.md5sum);
    if checksum.is_some() {
        source_checksum(&mut cmd, input.bits_per_sample);
    }
    let Some(output) = crate::tools::capture(&mut cmd, &cancelled)? else { return Ok(()) };
    ensure!(output.status.success(), "ffmpeg failed: {}", String::from_utf8_lossy(&output.stderr));
    if let Some(expected) = checksum {
        ensure!(
            String::from_utf8_lossy(&output.stdout).trim() == format!("MD5={expected}"),
            "source checksum mismatch"
        );
    }
    let mut staged = temp()?;
    assemble(&mut source, &mut encoded.reopen()?, staged.as_file_mut())?;
    drop(encoded);
    staged.as_file().sync_all()?;
    let result = info(staged.path())?;
    let expected = (samples * u64::from(RATE)).div_ceil(input.sample_rate.into());
    ensure!(
        result.sample_rate == RATE
            && result.bits_per_sample == 16
            && result.channels == input.channels
            && result.samples.is_some_and(|n| n > 0 && n.abs_diff(expected) <= 1),
        "output format or duration mismatch"
    );
    let mut verify = decoder(ffmpeg, staged.path());
    verify.args(["-c:a", "pcm_s16le", "-f", "md5", "-"]);
    let Some(verified) = crate::tools::capture(&mut verify, &cancelled)? else { return Ok(()) };
    let digest = md5_hex(&result.md5sum).context("missing output checksum")?;
    ensure!(
        verified.status.success() && String::from_utf8_lossy(&verified.stdout).trim() == format!("MD5={digest}"),
        "output failed audio integrity check"
    );
    staged.as_file().set_permissions(before.permissions())?;
    let current = fs::symlink_metadata(path)?;
    ensure!(
        current.is_file()
            && current.len() == before.len()
            && current.modified()? == before.modified()?
            && same_file::Handle::from_file(source)? == same_file::Handle::from_path(path)?,
        "source changed during conversion"
    );
    if !cancelled() {
        staged.persist(path).map_err(|e| e.error).context("replace source FLAC")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_one_library_keeps_other_libraries_scanned_in_the_meantime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.json");
        let a = dir.path().join("a/track.flac");
        let b = dir.path().join("b/track.flac");
        let stamp = Stamp::of(dir.path()).unwrap();
        let save = |track: &Path| {
            let mut cache = Cache::default();
            cache.entries.insert(track.to_str().unwrap().into(), stamp.clone());
            cache.dirty = true;
            cache.save(&path, track.parent().unwrap(), &[track.to_owned()]).unwrap();
        };
        save(&a);
        save(&b);
        let merged = Cache::load(&path);
        assert_eq!(merged.entries.len(), 2);
        merged.save(&path, a.parent().unwrap(), &[]).unwrap();
        let pruned = Cache::load(&path);
        assert_eq!(pruned.entries.len(), 1);
        assert!(pruned.entries.contains_key(b.to_str().unwrap()));
    }

    #[test]
    fn source_checksum_handles_signed_twenty_bit_samples() {
        let (Ok(ffmpeg), Ok(flac)) = (which::which("ffmpeg"), which::which("flac")) else { return };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("20bit.flac");
        let wave = dir.path().join("input.wav");
        // WAVE_FORMAT_EXTENSIBLE, mono PCM at 96 kHz, 20 valid bits in 24.
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        bytes.extend(40u32.to_le_bytes());
        bytes.extend([0xfe, 0xff, 1, 0]);
        bytes.extend(96_000u32.to_le_bytes());
        bytes.extend(288_000u32.to_le_bytes());
        bytes.extend([3, 0, 24, 0, 22, 0, 20, 0, 4, 0, 0, 0]);
        bytes.extend([1, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]);
        bytes.extend(b"data");
        bytes.extend(60_000u32.to_le_bytes());
        for sample in [-524288i32, -1, 0, 1, 524287].into_iter().cycle().take(20_000) {
            bytes.extend_from_slice(&(sample << 4).to_le_bytes()[..3]);
        }
        let size = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&size.to_le_bytes());
        fs::write(&wave, bytes).unwrap();
        assert!(Command::new(flac).args(["-s", "-o"]).arg(&path).arg(wave).status().unwrap().success());
        let input = info(&path).unwrap();
        assert_eq!(input.bits_per_sample, 20);
        assert!(md5_hex(&input.md5sum).is_some());
        convert(&path, &ffmpeg, || false).unwrap();
        assert_eq!(info(&path).unwrap().bits_per_sample, 16);
    }

    #[test]
    fn cancellation_and_failed_conversion_preserve_original() {
        let Ok(ffmpeg) = which::which("ffmpeg") else { return };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audio.flac");
        assert!(
            Command::new(&ffmpeg)
                .args(["-v", "error", "-f", "lavfi", "-i", "sine=sample_rate=96000:duration=0.25"])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let bytes = fs::read(&path).unwrap();
        let checks = std::cell::Cell::new(0);
        convert(&path, &ffmpeg, || {
            checks.set(checks.get() + 1);
            checks.get() == 2
        })
        .unwrap();
        assert_eq!(checks.get(), 2);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::write(&path, &bytes[..bytes.len() - 1000]).unwrap();
        let damaged = fs::read(&path).unwrap();
        assert!(convert(&path, &ffmpeg, || false).is_err());
        assert_eq!(fs::read(&path).unwrap(), damaged);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_valid_stream_with_a_wrong_source_checksum_is_not_replaced() {
        let Ok(ffmpeg) = which::which("ffmpeg") else { return };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audio.flac");
        assert!(
            Command::new(&ffmpeg)
                .args(["-v", "error", "-f", "lavfi", "-i", "sine=sample_rate=96000:duration=0.25"])
                .args(["-sample_fmt", "s32", "-ac", "2"])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let mut bytes = fs::read(&path).unwrap();
        bytes[26] ^= 1;
        fs::write(&path, &bytes).unwrap();
        let error = convert(&path, &ffmpeg, || false).unwrap_err();
        assert!(error.to_string().contains("checksum"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        // All zeroes is a valid STREAMINFO field for an unknown checksum.
        bytes[26..42].fill(0);
        fs::write(&path, &bytes).unwrap();
        convert(&path, &ffmpeg, || false).unwrap();
        assert_eq!(info(&path).unwrap().sample_rate, RATE);
    }
}
