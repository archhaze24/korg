//! `korg fakes` checks up to a minute of decoded audio for a repeating codec frame
//! grid, a sharp treble cutoff or unused low bits. The spectrum alone cannot tell an
//! encoder's low-pass from a mastering filter. At CD rates, ignore cutoffs near the
//! converter's own filter and very dark recordings with little treble.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, ensure};
use rustfft::FftPlanner;
use rustfft::num_complex::Complex;
use serde::{Deserialize, Serialize};

use crate::grid;
pub use crate::grid::Codec;

/// Audio skipped at the start (intros are often quiet) and the amount analyzed after it.
const SKIP_SECONDS: u64 = 5;
const ANALYZE_SECONDS: u64 = 60;
/// Width of the frequency bands the cliff search works on.
const BAND_HZ: f64 = 200.0;
/// Required drop between the music below a cutoff and everything above it.
const CLIFF_DB: f64 = 30.0;
/// How much of the band below the cutoff is averaged as "the music".
const BELOW_HZ: f64 = 1500.0;
/// The gap above the cutoff where the slope of the low-pass may still be.
const SLOPE_HZ: f64 = 400.0;
/// A cutoff closer than this to the Nyquist frequency is the converter's own filter.
const NYQUIST_MARGIN_HZ: f64 = 1500.0;
/// A cutoff in this range is a weak sign of lossy encoding.
pub const LOSSY_ABOVE_HZ: f64 = 11_000.0;
pub const LOSSY_BELOW_HZ: f64 = 19_000.0;
/// Leave room for the transition band of the resampling filter.
pub const UPSAMPLED_BELOW_HZ: f64 = 30_000.0;

/// Bump whenever a change to [`analyze_flac`] changes its results, so the analyses cached by
/// earlier versions are redone. Thresholds in [`Analysis::verdict`] need no bump.
const ANALYSIS_VERSION: u32 = 5;

/// What the decoded audio looks like.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Analysis {
    pub sample_rate: u32,
    pub bits: u32,
    /// Bits that carry data: lower than `bits` when the low bits are always zero.
    pub used_bits: u32,
    /// Frequency (Hz) where the spectrum falls off a cliff, if it does.
    pub cutoff: Option<f64>,
    /// MD5 of the decoded audio from the FLAC header (hex), if the encoder stored one. It
    /// stays the same through retagging and renaming, so reviews are keyed by it.
    pub md5: Option<String>,
    /// The lossy codec whose frame grid the audio carries, if any.
    pub grid: Option<Codec>,
    /// How strongly each filterbank saw a grid (also when none counts), for `-v`.
    pub evidence: Option<grid::Scan>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Carries the frame grid of a lossy codec: decoded from it. `cutoff` is set when it lies
    /// where lower MP3 bitrates cut off.
    Decoded {
        codec: Codec,
        cutoff: Option<f64>,
    },
    /// Cut off like a lossy encoder does, without a frame grid: a transcode resampled or
    /// processed after decoding, or a genuine master low-passed that far. A weaker sign.
    CutoffOnly {
        cutoff: f64,
    },
    /// Hi-res sample rate, but nothing above the CD range.
    Upsampled {
        cutoff: f64,
    },
    /// More bits on paper than in the audio.
    Padded {
        used_bits: u32,
        bits: u32,
    },
    Clean,
}

impl Analysis {
    pub fn verdict(&self) -> Verdict {
        let lossy_cutoff = self.cutoff.filter(|c| (LOSSY_ABOVE_HZ..LOSSY_BELOW_HZ).contains(c));
        if let Some(codec) = self.grid {
            return Verdict::Decoded { codec, cutoff: lossy_cutoff };
        }
        match self.cutoff {
            Some(cutoff) if lossy_cutoff.is_some() => Verdict::CutoffOnly { cutoff },
            Some(cutoff) if self.sample_rate > 48_000 && (LOSSY_BELOW_HZ..UPSAMPLED_BELOW_HZ).contains(&cutoff) => {
                Verdict::Upsampled { cutoff }
            }
            _ if self.bits > 16 && self.used_bits <= 16 => {
                Verdict::Padded { used_bits: self.used_bits, bits: self.bits }
            }
            _ => Verdict::Clean,
        }
    }
}

/// Size and modification time of a file: while both stay the same, its cached analysis holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stamp {
    size: u64,
    secs: u64,
    nanos: u32,
}

impl Stamp {
    pub fn of(path: &Path) -> Result<Self> {
        let meta = std::fs::metadata(path).with_context(|| format!("read {}", path.display()))?;
        let modified = meta.modified()?.duration_since(UNIX_EPOCH).unwrap_or_default();
        Ok(Self { size: meta.len(), secs: modified.as_secs(), nanos: modified.subsec_nanos() })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    stamp: Stamp,
    analysis: Analysis,
}

/// Analyses of earlier runs, keyed by path, so a run analyzes only new and changed files.
/// Paths that are not valid UTF-8 are not cached.
#[derive(Debug, Serialize, Deserialize)]
pub struct Cache {
    version: u32,
    entries: BTreeMap<String, Entry>,
}

impl Default for Cache {
    fn default() -> Self {
        Self { version: ANALYSIS_VERSION, entries: BTreeMap::new() }
    }
}

impl Cache {
    /// Loads the cache from `path`. A missing or unreadable file, or one written by a version
    /// that analyzed differently, is an empty cache: losing it only costs time.
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|data| serde_json::from_slice::<Self>(&data).ok())
            .filter(|cache| cache.version == ANALYSIS_VERSION)
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        crate::fsutil::atomic_write(path, &serde_json::to_vec(self)?)
    }

    pub fn get(&self, track: &Path, stamp: &Stamp) -> Option<Analysis> {
        let entry = self.entries.get(track.to_str()?)?;
        (entry.stamp == *stamp).then(|| entry.analysis.clone())
    }

    pub fn insert(&mut self, track: &Path, stamp: Stamp, analysis: Analysis) {
        if let Some(key) = track.to_str() {
            self.entries.insert(key.to_string(), Entry { stamp, analysis });
        }
    }

    pub(crate) fn probe(&self, track: &Path) -> Result<(Analysis, Option<Stamp>)> {
        let stamp = Stamp::of(track)?;
        if let Some(analysis) = self.get(track, &stamp) {
            return Ok((analysis, None));
        }
        let analysis = analyze_flac(track)?;
        ensure!(stamp == Stamp::of(track)?, "File changed during analysis. Run the check again.");
        Ok((analysis, Some(stamp)))
    }

    /// Keep scans of other libraries that finished while this one was decoding.
    pub(crate) fn merge_updates(mut self, path: &Path, root: &Path, present: &[&PathBuf], updates: Self) -> Result<()> {
        if updates.entries.is_empty() {
            let before = self.entries.len();
            self.prune(root, present);
            if self.entries.len() == before {
                return Ok(());
            }
        }
        let _lock = crate::fsutil::lock_state(path)?;
        let mut latest = Self::load(path);
        latest.prune(root, present);
        latest.entries.extend(updates.entries);
        latest.save(path)
    }

    /// Drops the entries under `root` whose file is not in `present` (deleted or renamed), and
    /// keeps everything outside `root`, which this run did not look at.
    pub fn prune(&mut self, root: &Path, present: &[&PathBuf]) {
        let present: HashSet<&Path> = present.iter().map(|p| p.as_path()).collect();
        self.entries.retain(|key, _| {
            let path = Path::new(key);
            !path.starts_with(root) || present.contains(path)
        });
    }
}

/// A rough guess of the source bitrate from the cutoff of a LAME-encoded MP3.
pub fn bitrate_guess(cutoff: f64) -> &'static str {
    match cutoff {
        c if c < 15_500.0 => "a low-bitrate lossy file",
        c if c < 17_500.0 => "a 128 kbit/s MP3",
        _ => "a 160-192 kbit/s MP3",
    }
}

/// Decodes the part of a FLAC file that is analyzed and inspects it.
pub fn analyze_flac(path: &Path) -> Result<Analysis> {
    let options = claxon::FlacReaderOptions { metadata_only: false, read_vorbis_comment: false };
    let file = open_past_id3(path).with_context(|| format!("open {}", path.display()))?;
    let mut reader =
        claxon::FlacReader::new_ext(file, options).with_context(|| format!("decode {}", path.display()))?;
    let info = reader.streaminfo();
    let rate = u64::from(info.sample_rate);
    // Unknown duration can also mean a very short track.
    let skip = if info.samples.is_some_and(|n| n > rate * (SKIP_SECONDS + 20)) { rate * SKIP_SECONDS } else { 0 };
    let wanted = rate * ANALYZE_SECONDS;
    let scale = (1.0 / f64::from(1u32 << (info.bits_per_sample - 1))) as f32;
    let mut spectrum = Spectrum::new(info.sample_rate, info.channels as usize);
    // The filterbanks only run at up to 48 kHz. Keep no full-length signal for hi-res.
    let scan_grid = info.sample_rate <= 48_000;
    let capacity = if scan_grid { wanted.min(info.samples.unwrap_or(wanted)) as usize } else { 0 };
    let mut left = Vec::with_capacity(capacity);
    let mut side = Vec::with_capacity(if info.channels > 1 { capacity } else { 0 });
    let (mut seen, mut used) = (0u64, 0u64);
    let mut bits_or = 0i32;
    let mut blocks = reader.blocks();
    let mut buffer = Vec::new();
    while used < wanted {
        let Some(block) = blocks.read_next_or_eof(buffer).with_context(|| format!("decode {}", path.display()))? else {
            break;
        };
        ensure!(block.channels() == info.channels, "FLAC channel count changed");
        let duration = u64::from(block.duration());
        let start = skip.saturating_sub(seen).min(duration);
        let end = (start + wanted - used).min(duration);
        let range = start as usize..end as usize;
        seen += duration;
        used += end - start;
        for ch in 0..info.channels {
            let samples = &block.channel(ch)[range.clone()];
            bits_or |= samples.iter().fold(0, |bits, s| bits | s);
            spectrum.extend(ch as usize, samples.iter().map(|&s| s as f32 * scale));
        }
        if scan_grid {
            let first = &block.channel(0)[range.clone()];
            left.extend(first.iter().map(|&s| s as f32 * scale));
            if info.channels > 1 {
                let second = &block.channel(1)[range];
                side.extend(first.iter().zip(second).map(|(&l, &r)| (l as f32 - r as f32) * (scale * 0.5)));
            }
        }
        buffer = block.into_buffer();
    }
    ensure!(used > 0, "FLAC contains no audio samples");
    if let Some(total) = info.samples {
        ensure!(seen >= total.min(skip + wanted), "FLAC ended before the declared duration");
        ensure!(seen <= total, "FLAC exceeds the declared duration");
    }
    let padding = if bits_or == 0 { 0 } else { bits_or.trailing_zeros() };
    ensure!(padding < info.bits_per_sample, "FLAC samples exceed the declared bit depth");
    let used_bits = info.bits_per_sample - padding;
    let evidence = if scan_grid { grid::find(&left, &side) } else { None };
    let grid = evidence.and_then(|e| e.codec);
    Ok(Analysis {
        sample_rate: info.sample_rate,
        bits: info.bits_per_sample,
        used_bits,
        cutoff: cutoff_of(&spectrum.levels(), info.sample_rate),
        md5: md5_hex(&info.md5sum),
        grid,
        evidence,
    })
}

/// The audio MD5 of a FLAC file, read from its header without decoding.
pub fn audio_md5(path: &Path) -> Result<Option<String>> {
    let options = claxon::FlacReaderOptions { metadata_only: true, read_vorbis_comment: false };
    let file = open_past_id3(path).with_context(|| format!("open {}", path.display()))?;
    let reader = claxon::FlacReader::new_ext(file, options).with_context(|| format!("read {}", path.display()))?;
    Ok(md5_hex(&reader.streaminfo().md5sum))
}

/// Hex form of a FLAC audio MD5; all zeros means the encoder did not compute one.
pub(crate) fn md5_hex(sum: &[u8; 16]) -> Option<String> {
    (sum != &[0; 16]).then(|| sum.iter().map(|b| format!("{b:02x}")).collect())
}

/// Suspect tracks someone looked at and found real, so they are not reported again. Keyed by
/// audio MD5, so a mark survives retagging, renaming and moving, and ends when the audio is
/// replaced. The value is where the track was when it was marked, for people reading the file.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Reviews {
    real: BTreeMap<String, String>,
}

impl Reviews {
    /// Loads the marks from `path`; a missing file means none. Unlike the cache, a file that
    /// cannot be read is an error: going on would drop the marks at the next save.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(data) => serde_json::from_slice(&data).with_context(|| format!("read {}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        crate::fsutil::atomic_write(path, &serde_json::to_vec_pretty(self)?)
    }

    pub fn is_real(&self, md5: Option<&str>) -> bool {
        md5.is_some_and(|md5| self.real.contains_key(md5))
    }

    /// Marks the track as real, or removes the mark. Returns whether anything changed.
    pub fn set(&mut self, md5: &str, real: bool, path: &Path) -> bool {
        if real {
            self.real.insert(md5.to_string(), path.to_string_lossy().into_owned()).is_none()
        } else {
            self.real.remove(md5).is_some()
        }
    }
}

/// Opens a FLAC file positioned at its `fLaC` marker. Some taggers put an ID3v2 tag in front
/// of it; libFLAC (and so opusenc) skips it, claxon refuses it.
fn open_past_id3(path: &Path) -> std::io::Result<std::io::BufReader<std::fs::File>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let mut header = [0u8; 10];
    let start = match file.read_exact(&mut header) {
        Ok(()) if &header[..3] == b"ID3" => {
            // Size is "syncsafe": 7 bits per byte. Flag 0x10 means a 10-byte footer follows.
            let size = header[6..10].iter().fold(0u64, |size, byte| (size << 7) | u64::from(byte & 0x7f));
            10 + size + if header[5] & 0x10 != 0 { 10 } else { 0 }
        }
        _ => 0,
    };
    file.seek(SeekFrom::Start(start))?;
    Ok(std::io::BufReader::new(file))
}

/// Running average of the power spectrum, fed one block at a time. Summing
/// powers (instead of mixing to mono first) keeps treble that is out of phase between the
/// channels.
struct Spectrum {
    sample_rate: u32,
    fft: std::sync::Arc<dyn rustfft::Fft<f32>>,
    window: Vec<f32>,
    pending: Vec<Vec<f32>>,
    buffer: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    power: Vec<f64>,
    frames: usize,
}

impl Spectrum {
    fn new(sample_rate: u32, channels: usize) -> Self {
        // About 12 Hz per bin at any sample rate.
        let size = (sample_rate as usize / 12).max(2).next_power_of_two();
        let fft = FftPlanner::<f32>::new().plan_fft_forward(size);
        let window =
            (0..size).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / size as f32).cos()).collect();
        Self {
            sample_rate,
            scratch: vec![Complex::default(); fft.get_inplace_scratch_len()],
            fft,
            window,
            pending: vec![Vec::with_capacity(size); channels.max(1)],
            buffer: vec![Complex::new(0.0, 0.0); size],
            power: vec![0.0; size / 2],
            frames: 0,
        }
    }

    /// Keep a partial window per channel between FLAC blocks.
    fn extend(&mut self, channel: usize, samples: impl Iterator<Item = f32>) {
        let pending = &mut self.pending[channel];
        for sample in samples {
            pending.push(sample);
            if pending.len() < self.window.len() {
                continue;
            }
            for ((slot, sample), w) in self.buffer.iter_mut().zip(pending.iter()).zip(&self.window) {
                *slot = Complex::new(sample * w, 0.0);
            }
            self.fft.process_with_scratch(&mut self.buffer, &mut self.scratch);
            for (total, bin) in self.power.iter_mut().zip(&self.buffer) {
                *total += f64::from(bin.norm_sqr());
            }
            pending.clear();
            self.frames += 1;
        }
    }

    /// Average power in dB per [`BAND_HZ`] band, from 0 Hz up to Nyquist; empty when not
    /// even one window was filled.
    fn levels(&self) -> Vec<f64> {
        if self.frames == 0 {
            return Vec::new();
        }
        let bin_hz = f64::from(self.sample_rate) / self.window.len() as f64;
        // Round each boundary, not the width. Accumulated rounding error otherwise
        // moves a high-frequency cutoff by several hundred hertz at CD rates.
        let edge = |i: usize| ((i as f64 * BAND_HZ / bin_hz).ceil() as usize).min(self.power.len());
        let last_hz = (self.power.len() - 1) as f64 * bin_hz;
        let bands = (last_hz / BAND_HZ).floor() as usize + 1;
        (0..bands)
            .map(|i| {
                let band = &self.power[edge(i)..edge(i + 1)];
                let mean = band.iter().sum::<f64>() / (band.len() * self.frames) as f64;
                10.0 * (mean + 1e-30).log10()
            })
            .collect()
    }
}

/// The cutoff of mono `samples`, see [`cutoff_of`].
pub fn find_cutoff(samples: &[f32], sample_rate: u32) -> Option<f64> {
    let mut spectrum = Spectrum::new(sample_rate, 1);
    spectrum.extend(0, samples.iter().copied());
    cutoff_of(&spectrum.levels(), sample_rate)
}

/// The highest frequency below which the spectrum is music and above which there is a
/// drop of at least [`CLIFF_DB`] that never recovers. `None` for a natural spectrum.
fn cutoff_of(levels: &[f64], sample_rate: u32) -> Option<f64> {
    let nyquist = f64::from(sample_rate) / 2.0;
    let bands = |hz: f64| (hz / BAND_HZ).round() as usize;
    let (below, slope) = (bands(BELOW_HZ), bands(SLOPE_HZ));
    // The last band can hold converter artifacts right at Nyquist.
    let top = levels.len().saturating_sub(1);
    let highest = bands(nyquist - NYQUIST_MARGIN_HZ).min(top.saturating_sub(slope + 1));
    // Walk down from the highest possible edge. Each band joins the running
    // maximum once, even on a 192 kHz file with hundreds of bands.
    let mut above = f64::NEG_INFINITY;
    let mut previous = top;
    for cut in (below..=highest).rev() {
        above = levels[cut + slope..previous].iter().copied().fold(above, f64::max);
        previous = cut + slope;
        if levels[cut - 1] - above >= CLIFF_DB {
            let music = levels[cut - below..cut].iter().sum::<f64>() / below as f64;
            if music - above >= CLIFF_DB {
                return Some(cut as f64 * BAND_HZ);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic white noise, optionally with everything above `cutoff` removed through
    /// the FFT, then quantized to 16 bits like a decoded file.
    fn noise(seconds: usize, rate: u32, cutoff: Option<f64>) -> Vec<f32> {
        let size = 1 << 15;
        let total = seconds * rate as usize;
        let mut state = 0x1234_5678_u32;
        let mut out = Vec::with_capacity(total);
        let fft = FftPlanner::<f32>::new().plan_fft_forward(size);
        let ifft = FftPlanner::<f32>::new().plan_fft_inverse(size);
        while out.len() < total {
            let mut block: Vec<Complex<f32>> = (0..size)
                .map(|_| {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    Complex::new((state >> 8) as f32 / (1 << 24) as f32 - 0.5, 0.0)
                })
                .collect();
            if let Some(cutoff) = cutoff {
                fft.process(&mut block);
                let limit = (cutoff / f64::from(rate) * size as f64) as usize;
                for (i, bin) in block.iter_mut().enumerate() {
                    if i > limit && i < size - limit {
                        *bin = Complex::new(0.0, 0.0);
                    }
                }
                ifft.process(&mut block);
                for bin in &mut block {
                    *bin /= size as f32;
                }
            }
            out.extend(block.iter().map(|c| (c.re * 0.5 * 32768.0).round() / 32768.0));
        }
        out.truncate(total);
        out
    }

    #[test]
    fn cache_holds_while_the_file_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (lib, other) = (dir.path().join("lib"), dir.path().join("other"));
        std::fs::create_dir_all(&lib).unwrap();
        let (kept, gone, outside) = (lib.join("a.flac"), lib.join("b.flac"), other.join("c.flac"));
        std::fs::write(&kept, b"one").unwrap();
        let analysis = Analysis {
            sample_rate: 44_100,
            bits: 16,
            used_bits: 16,
            cutoff: Some(16_000.0),
            md5: None,
            grid: None,
            evidence: None,
        };
        let stamp = Stamp::of(&kept).unwrap();
        let mut cache = Cache::default();
        for path in [&kept, &gone, &outside] {
            cache.insert(path, stamp.clone(), analysis.clone());
        }
        cache.prune(&lib, &[&kept]);
        let file = dir.path().join("state/fakes-cache.json");
        cache.save(&file).unwrap();

        let cache = Cache::load(&file);
        assert_eq!(cache.get(&kept, &stamp), Some(analysis.clone()));
        assert_eq!(cache.get(&gone, &stamp), None, "pruned: no longer in the library");
        assert_eq!(cache.get(&outside, &stamp), Some(analysis.clone()), "outside the pruned folder");
        // A second library started with an empty snapshot before this scan saved.
        let mut updates = Cache::default();
        updates.insert(&outside, stamp.clone(), analysis.clone());
        Cache::default().merge_updates(&file, &other, &[&outside], updates).unwrap();
        assert_eq!(Cache::load(&file).get(&kept, &stamp), Some(analysis));
        std::fs::write(&kept, b"changed").unwrap();
        assert_eq!(cache.get(&kept, &Stamp::of(&kept).unwrap()), None, "the file changed");

        let other_version = Cache { version: ANALYSIS_VERSION + 1, entries: cache.entries };
        other_version.save(&file).unwrap();
        assert!(Cache::load(&file).entries.is_empty(), "analyzed by another version");
    }

    #[test]
    fn full_band_audio_has_no_cutoff() {
        assert_eq!(find_cutoff(&noise(4, 44_100, None), 44_100), None);
    }

    #[test]
    fn a_partial_band_above_the_last_bin_does_not_produce_nan() {
        let mut spectrum = Spectrum::new(44_001, 1);
        spectrum.extend(0, std::iter::repeat_n(0.0, spectrum.window.len()));
        assert!(spectrum.levels().iter().all(|level| level.is_finite()));
    }

    #[test]
    fn a_flac_header_without_audio_is_not_a_clean_track() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("truncated.flac");
        let mut header = [0u8; 42];
        header[..12].copy_from_slice(b"fLaC\x80\x00\x00\x22\x10\x00\x10\x00");
        for samples in [0u64, 4096] {
            let format = (44_100_u64 << 44) | (15 << 36) | samples;
            header[18..26].copy_from_slice(&format.to_be_bytes());
            std::fs::write(&path, header).unwrap();
            assert!(audio_md5(&path).is_ok());
            assert!(analyze_flac(&path).is_err());
        }
    }

    #[test]
    fn cutoff_is_the_highest_sustained_drop_and_ignores_the_nyquist_bin() {
        let mut bands = vec![-10.0; 480];
        bands[60..].fill(-50.0);
        bands[100..].fill(-90.0);
        bands[479] = 0.0;
        assert_eq!(cutoff_of(&bands, 192_000), Some(20_000.0));
        bands[478] = -12.0;
        assert_eq!(cutoff_of(&bands, 192_000), None);
        assert_eq!(cutoff_of(&[], 192_000), None);
    }

    #[test]
    fn the_cutoff_uses_the_actual_frequency_of_each_band() {
        for rate in [44_100, 48_000, 88_200, 96_000] {
            let wall = 18_000.0;
            let cutoff = find_cutoff(&noise(3, rate, Some(wall)), rate).expect("cutoff");
            assert!((cutoff - wall).abs() <= BAND_HZ, "{rate} Hz: {cutoff}");
        }
    }

    #[test]
    fn a_brick_wall_is_found_where_it_is() {
        for wall in [16_000.0, 19_000.0] {
            let cutoff = find_cutoff(&noise(4, 44_100, Some(wall)), 44_100).expect("cutoff");
            assert!((cutoff - wall).abs() <= 400.0, "{wall}: {cutoff}");
        }
    }

    #[test]
    fn treble_out_of_phase_between_channels_is_not_a_cutoff() {
        // Left: full band. Right: the same lows with inverted highs, so a mono mix would end at 10 kHz.
        let (full, low) = (noise(4, 44_100, None), noise(4, 44_100, Some(10_000.0)));
        let mut mono = Spectrum::new(44_100, 1);
        let mut stereo = Spectrum::new(44_100, 2);
        mono.extend(0, low.iter().copied());
        stereo.extend(0, full.iter().copied());
        stereo.extend(1, full.iter().zip(&low).map(|(l, low)| 2.0 * low - l));
        assert!(cutoff_of(&mono.levels(), 44_100).is_some());
        assert_eq!(cutoff_of(&stereo.levels(), 44_100), None);
    }

    #[test]
    fn upsampled_hi_res_is_found() {
        let cutoff = find_cutoff(&noise(3, 96_000, Some(22_050.0)), 96_000).expect("cutoff");
        let analysis = Analysis {
            sample_rate: 96_000,
            bits: 24,
            used_bits: 24,
            cutoff: Some(cutoff),
            md5: None,
            grid: None,
            evidence: None,
        };
        assert!(matches!(analysis.verdict(), Verdict::Upsampled { .. }), "{analysis:?}");
    }

    #[test]
    fn verdicts() {
        let base = Analysis {
            sample_rate: 44_100,
            bits: 16,
            used_bits: 16,
            cutoff: None,
            md5: None,
            grid: None,
            evidence: None,
        };
        assert_eq!(base.verdict(), Verdict::Clean);
        let lossy = Analysis { cutoff: Some(16_000.0), ..base.clone() };
        assert_eq!(lossy.verdict(), Verdict::CutoffOnly { cutoff: 16_000.0 });
        let decoded = Analysis { grid: Some(Codec::Mp3), ..lossy.clone() };
        assert_eq!(decoded.verdict(), Verdict::Decoded { codec: Codec::Mp3, cutoff: Some(16_000.0) });
        // A frame grid counts whatever the cutoff: MP3 at 320 kbit/s cuts at 20 kHz.
        let high = Analysis { grid: Some(Codec::Mp3), cutoff: Some(20_000.0), ..base.clone() };
        assert_eq!(high.verdict(), Verdict::Decoded { codec: Codec::Mp3, cutoff: None });
        // A mastering low-pass near 20 kHz, and a dark track without treble.
        for cutoff in [20_200.0, 2_000.0] {
            assert_eq!(Analysis { cutoff: Some(cutoff), ..base.clone() }.verdict(), Verdict::Clean, "{cutoff}");
        }
        let quiet_hi_res = Analysis {
            sample_rate: 96_000,
            bits: 24,
            used_bits: 24,
            cutoff: Some(2_000.0),
            md5: None,
            grid: None,
            evidence: None,
        };
        assert_eq!(quiet_hi_res.verdict(), Verdict::Clean);
        let padded = Analysis { bits: 24, used_bits: 16, ..base.clone() };
        assert_eq!(padded.verdict(), Verdict::Padded { used_bits: 16, bits: 24 });
        // 48 kHz with a cutoff at 22 kHz is a normal converter filter, not upsampling.
        let normal = Analysis { sample_rate: 48_000, cutoff: Some(22_000.0), ..base };
        assert_eq!(normal.verdict(), Verdict::Clean);
        assert_eq!(bitrate_guess(16_200.0), "a 128 kbit/s MP3");
    }
}
