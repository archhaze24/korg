//! Replace one source only after a complete decode of its staged replacement.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Command;

use crate::fakes::Stamp;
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

    pub fn save(&mut self, path: &Path, root: &Path, tracks: &[std::path::PathBuf]) -> Result<()> {
        let live: std::collections::HashSet<_> = tracks.iter().map(|p| p.as_path()).collect();
        let old_len = self.entries.len();
        self.entries.retain(|key, _| !Path::new(key).starts_with(root) || live.contains(Path::new(key)));
        if self.dirty || old_len != self.entries.len() {
            crate::fsutil::atomic_write(path, &serde_json::to_vec(&self.entries)?)?;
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
    let s = info(path)?;
    Ok(s.sample_rate >= RATE && s.bits_per_sample >= 16 && (s.sample_rate > RATE || s.bits_per_sample > 16))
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
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-nostdin", "-v", "error", "-xerror", "-err_detect", "crccheck+explode", "-f", "flac", "-i"])
        .arg(path)
        .args(["-map", "0:a:0", "-map_metadata", "-1"]);
    cmd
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
    let input = info(path)?;
    ensure!(candidate(path)?, "source format changed");
    let samples = input.samples.context("unknown source duration")?;
    let temp = || tempfile::Builder::new().prefix(".korg-").tempfile_in(parent);
    let encoded = temp()?;
    let output = decoder(ffmpeg, path)
        .args([
            "-af",
            "aresample=44100:osf=s16:filter_size=128:dither_method=triangular",
            "-c:a",
            "flac",
            "-f",
            "flac",
            "-y",
        ])
        .arg(encoded.path())
        .output()?;
    ensure!(output.status.success(), "ffmpeg failed: {}", String::from_utf8_lossy(&output.stderr));
    if cancelled() {
        return Ok(());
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
    let verified = decoder(ffmpeg, staged.path()).args(["-c:a", "pcm_s16le", "-f", "md5", "-"]).output()?;
    let digest = crate::fakes::audio_md5(staged.path())?.context("missing output checksum")?;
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
}
