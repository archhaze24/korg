//! `korg fakes`: FLAC files that were made from lossy audio or dressed up as hi-res.
//!
//! Lossy encoders cut the treble off with a brick-wall low-pass (MP3 at 128 kbit/s near
//! 16-17 kHz, 192 kbit/s near 19 kHz), while a real CD rip usually has content up to about
//! 20-22 kHz that fades out gradually. The analysis averages the spectrum of up to a minute
//! of audio and looks for a cliff: a drop of [`CLIFF_DB`] within a few hundred hertz, with
//! nothing but the noise floor above it. It also reports 24-bit files whose low 8 bits are
//! always zero (padded 16-bit audio) and hi-res files with nothing above the CD range
//! (upsampled). The result is a suspicion, not proof: check a spectrogram before deleting.
//!
//! Transcodes from high-bitrate files (MP3 V0 or 320 kbit/s, AAC 256 kbit/s) may keep content
//! above [`LOSSY_BELOW_HZ`] and are then not found; LAME at 320 kbit/s cuts at 20 kHz and is.

use std::path::Path;

use anyhow::{Context, Result};
use rustfft::FftPlanner;
use rustfft::num_complex::Complex;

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
/// Below this, a cutoff means a lossy source; above it in a hi-res file, upsampling. The
/// filter of a resampler leaves content a few kilohertz past the old Nyquist frequency
/// (25.8 kHz for 44.1 kHz upsampled to 96 kHz by ffmpeg), hence the margin.
pub const LOSSY_BELOW_HZ: f64 = 20_600.0;
pub const UPSAMPLED_BELOW_HZ: f64 = 30_000.0;

/// What the decoded audio looks like.
#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    pub sample_rate: u32,
    pub bits: u32,
    /// Bits that carry data: lower than `bits` when the low bits are always zero.
    pub used_bits: u32,
    /// Frequency (Hz) where the spectrum falls off a cliff, if it does.
    pub cutoff: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Cut off like a lossy encoder does.
    Lossy {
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
        match self.cutoff {
            Some(cutoff) if cutoff < LOSSY_BELOW_HZ => Verdict::Lossy { cutoff },
            Some(cutoff) if self.sample_rate > 48_000 && cutoff < UPSAMPLED_BELOW_HZ => Verdict::Upsampled { cutoff },
            _ if self.bits > 16 && self.used_bits <= 16 => {
                Verdict::Padded { used_bits: self.used_bits, bits: self.bits }
            }
            _ => Verdict::Clean,
        }
    }
}

/// A rough guess of the source bitrate from the cutoff of a LAME-encoded MP3.
pub fn bitrate_guess(cutoff: f64) -> &'static str {
    match cutoff {
        c if c < 15_500.0 => "a low-bitrate lossy file",
        c if c < 17_500.0 => "a 128 kbit/s MP3",
        c if c < 19_300.0 => "a 160-192 kbit/s MP3",
        _ => "a 224-320 kbit/s MP3 or AAC",
    }
}

/// Decodes the part of a FLAC file that is analyzed and inspects it.
pub fn analyze_flac(path: &Path) -> Result<Analysis> {
    let options = claxon::FlacReaderOptions { metadata_only: false, read_vorbis_comment: false };
    let mut reader =
        claxon::FlacReader::open_ext(path, options).with_context(|| format!("decode {}", path.display()))?;
    let info = reader.streaminfo();
    let rate = u64::from(info.sample_rate);
    let total = info.samples.unwrap_or(u64::MAX);
    // Short tracks: analyze all of them.
    let skip = if total > rate * (SKIP_SECONDS + 20) { rate * SKIP_SECONDS } else { 0 };
    let wanted = rate * ANALYZE_SECONDS;
    let scale = 1.0 / f64::from(1u32 << (info.bits_per_sample - 1));
    let mut mono = Vec::with_capacity(usize::try_from(wanted).unwrap_or(0));
    let mut seen = 0u64;
    let mut bits_or = 0i32;
    let mut blocks = reader.blocks();
    let mut buffer = Vec::new();
    while (mono.len() as u64) < wanted {
        let Some(block) = blocks.read_next_or_eof(buffer).with_context(|| format!("decode {}", path.display()))? else {
            break;
        };
        let channels = block.channels();
        for i in 0..block.duration() as usize {
            seen += 1;
            if seen <= skip {
                continue;
            }
            let mut sum = 0i64;
            for ch in 0..channels {
                let sample = block.channel(ch)[i];
                bits_or |= sample;
                sum += i64::from(sample);
            }
            mono.push((sum as f64 / f64::from(channels) * scale) as f32);
        }
        buffer = block.into_buffer();
    }
    let used_bits = if bits_or == 0 { info.bits_per_sample } else { info.bits_per_sample - bits_or.trailing_zeros() };
    Ok(Analysis {
        sample_rate: info.sample_rate,
        bits: info.bits_per_sample,
        used_bits,
        cutoff: find_cutoff(&mono, info.sample_rate),
    })
}

/// Average power spectrum in dB per [`BAND_HZ`] band, from 0 Hz up to Nyquist.
fn band_levels(samples: &[f32], sample_rate: u32) -> Vec<f64> {
    let size = (sample_rate as usize / 12).next_power_of_two();
    if samples.len() < size {
        return Vec::new();
    }
    let fft = FftPlanner::<f32>::new().plan_fft_forward(size);
    let window: Vec<f32> =
        (0..size).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / size as f32).cos()).collect();
    let mut power = vec![0.0f64; size / 2];
    let mut buffer = vec![Complex::new(0.0f32, 0.0); size];
    let mut frames = 0usize;
    for chunk in samples.chunks_exact(size) {
        for ((slot, sample), w) in buffer.iter_mut().zip(chunk).zip(&window) {
            *slot = Complex::new(sample * w, 0.0);
        }
        fft.process(&mut buffer);
        for (total, bin) in power.iter_mut().zip(&buffer) {
            *total += f64::from(bin.norm_sqr());
        }
        frames += 1;
    }
    let bin_hz = f64::from(sample_rate) / size as f64;
    let per_band = ((BAND_HZ / bin_hz).round() as usize).max(1);
    power
        .chunks(per_band)
        .map(|band| {
            let mean = band.iter().sum::<f64>() / (band.len() * frames) as f64;
            10.0 * (mean + 1e-30).log10()
        })
        .collect()
}

/// The highest frequency below which the spectrum is music and above which there is a
/// drop of at least [`CLIFF_DB`] that never recovers. `None` for a natural spectrum.
pub fn find_cutoff(samples: &[f32], sample_rate: u32) -> Option<f64> {
    let levels = band_levels(samples, sample_rate);
    let nyquist = f64::from(sample_rate) / 2.0;
    let bands = |hz: f64| (hz / BAND_HZ).round() as usize;
    let (below, slope) = (bands(BELOW_HZ), bands(SLOPE_HZ));
    // The last band can hold converter artifacts right at Nyquist.
    let top = levels.len().saturating_sub(1);
    let highest = bands(nyquist - NYQUIST_MARGIN_HZ).min(top.saturating_sub(slope + 1));
    let mut found = None;
    let loudest = |range: &[f64]| range.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    for cut in below..=highest {
        // The edge: music must reach right up to the cutoff, not only somewhere below it.
        let edge = loudest(&levels[cut - 2..cut]);
        let music = levels[cut - below..cut].iter().sum::<f64>() / below as f64;
        let above = loudest(&levels[cut + slope..top]);
        if edge - above >= CLIFF_DB && music - above >= CLIFF_DB {
            found = Some(cut as f64 * BAND_HZ);
        }
    }
    found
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
    fn full_band_audio_has_no_cutoff() {
        assert_eq!(find_cutoff(&noise(4, 44_100, None), 44_100), None);
    }

    #[test]
    fn a_brick_wall_is_found_where_it_is() {
        for wall in [16_000.0, 19_000.0] {
            let cutoff = find_cutoff(&noise(4, 44_100, Some(wall)), 44_100).expect("cutoff");
            assert!((cutoff - wall).abs() <= 400.0, "{wall}: {cutoff}");
        }
    }

    #[test]
    fn upsampled_hi_res_is_found() {
        let cutoff = find_cutoff(&noise(3, 96_000, Some(22_050.0)), 96_000).expect("cutoff");
        let analysis = Analysis { sample_rate: 96_000, bits: 24, used_bits: 24, cutoff: Some(cutoff) };
        assert!(matches!(analysis.verdict(), Verdict::Upsampled { .. }), "{analysis:?}");
    }

    #[test]
    fn verdicts() {
        let base = Analysis { sample_rate: 44_100, bits: 16, used_bits: 16, cutoff: None };
        assert_eq!(base.verdict(), Verdict::Clean);
        let lossy = Analysis { cutoff: Some(16_000.0), ..base.clone() };
        assert_eq!(lossy.verdict(), Verdict::Lossy { cutoff: 16_000.0 });
        let padded = Analysis { bits: 24, used_bits: 16, ..base.clone() };
        assert_eq!(padded.verdict(), Verdict::Padded { used_bits: 16, bits: 24 });
        // 48 kHz with a cutoff at 22 kHz is a normal converter filter, not upsampling.
        let normal = Analysis { sample_rate: 48_000, cutoff: Some(22_000.0), ..base };
        assert_eq!(normal.verdict(), Verdict::Clean);
        assert_eq!(bitrate_guess(16_200.0), "a 128 kbit/s MP3");
    }
}
