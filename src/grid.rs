//! Frame-grid test for audio decoded from MP3, AAC or Vorbis.
//!
//! A lossy encoder splits the audio into frames on a fixed grid (576 samples per MP3 granule,
//! 1024 per AAC or Vorbis long block), transforms each frame and quantizes the lines, setting
//! many of them to zero. The decoded and re-encoded FLAC keeps that trace: running the same
//! analysis filterbank over it, at the one frame offset that matches the encoder's grid, those
//! lines can fall to the level of 16-bit rounding noise. A mastering low-pass alone does
//! not create a frame grid. This test can also find MP3 V0 and AAC at 256 kbit/s even
//! when there is no clear cutoff.
//!
//! The method follows Herre and Schug (AES 2000) and the Lossless Audio Checker (Lacroix and
//! Derrien, AES 2015). It does not find Opus (which fills empty bands instead of zeroing them,
//! and runs at 48 kHz), audio resampled after decoding, or high-bitrate transcodes that were
//! clipped or heavily limited afterwards.
//!
//! For each form of the signal (left channel, then side) four short regions with the most
//! treble are scanned at every offset of the frame period. A grid is reported when the regions
//! agree on the offset where the mean log power of the lines dips.

use std::f64::consts::PI;
use std::sync::{Arc, OnceLock};

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};
use serde::{Deserialize, Serialize};

/// The codec whose frame grid was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    Mp3,
    Aac,
    Vorbis,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::Mp3 => "MP3",
            Codec::Aac => "AAC",
            Codec::Vorbis => "Vorbis",
        }
    }
}

const REGIONS: usize = 4;
/// Extra length per region, so that each region starts at its own odd shift: curves drift
/// slowly with the offset, and regions starting at multiples of the period would drift alike
/// and agree by chance.
const STAGGER: usize = 257;
/// MP3 subbands used, 2.8 to 20.7 kHz at 44.1 kHz.
const SB_LO: usize = 4;
const SB_HI: usize = 30;
const MP3_GRANULES: usize = 6;
const MP3_PERIOD: usize = 576;
const MP3_NEED: usize = (MP3_GRANULES + 3) * MP3_PERIOD + 512;
const MDCT_FRAMES: usize = 4;
const MDCT_PERIOD: usize = 1024;
const MDCT_SIZE: usize = 2048;
const MDCT_NEED: usize = MDCT_FRAMES * MDCT_PERIOD + MDCT_SIZE;
/// Vorbis long blocks may shift by multiples of 128 samples, so its offsets are compared modulo 128.
const VORBIS_MODULO: usize = 128;
/// How far (dB of power) the dip of the combined curve must stand out from every offset more
/// than two samples away, when at least three regions agree on it.
const ISO_COMBINED: f64 = 0.1;
/// How far a single region's dip must stand out to count on its own (two such regions must agree).
const ISO_REGION: f64 = 1.0;

/// How clearly one filterbank found a grid in a track: the dip of the combined curve (dB), how
/// many of the four regions agree with it, and the largest number of regions that each show a
/// clear dip (`ISO_REGION`) at the same offset. Kept for every track, so thresholds can be
/// checked against a real library.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Strength {
    pub iso: f32,
    pub agree: u8,
    pub strong: u8,
}

impl Strength {
    fn of(found: &Found, modulo: usize) -> Self {
        let strong = strong_agreeing(found, modulo);
        Self { iso: found.iso as f32, agree: found.agree as u8, strong: strong as u8 }
    }

    /// Three of four regions agree with the combined dip and it stands out, or two regions each
    /// show a clear dip at the same offset.
    fn is_grid(&self) -> bool {
        (self.agree >= 3 && f64::from(self.iso) >= ISO_COMBINED) || self.strong >= 2
    }

    fn stronger(self, other: Self) -> Self {
        match (self.is_grid(), other.is_grid()) {
            (true, false) => self,
            (false, true) => other,
            _ if other.iso > self.iso => other,
            _ => self,
        }
    }
}

/// What the scans found in a track: the codec whose grid it carries, and the strength each
/// filterbank saw (the stronger of the left and side signals).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Scan {
    pub codec: Option<Codec>,
    pub mp3: Strength,
    pub kbd: Strength,
    pub sine: Strength,
    pub vorbis: Strength,
}

impl Scan {
    /// AAC and Vorbis windows respond to the same grid. Keep the strongest
    /// window. An independent MP3 grid can survive another encode, so report
    /// both matches in order of dip strength without inferring their history.
    pub(crate) fn matches(&self) -> (Option<Codec>, Option<Codec>) {
        let mdct = [(self.kbd, Codec::Aac), (self.sine, Codec::Aac), (self.vorbis, Codec::Vorbis)]
            .into_iter()
            .filter(|(s, _)| s.is_grid())
            .max_by(|a, b| a.0.iso.total_cmp(&b.0.iso));
        match (self.mp3.is_grid(), mdct) {
            (true, Some((s, codec))) if s.iso > self.mp3.iso => (Some(codec), Some(Codec::Mp3)),
            (true, other) => (Some(Codec::Mp3), other.map(|(_, codec)| codec)),
            (false, other) => (other.map(|(_, codec)| codec), None),
        }
    }
}

/// Looks for the frame grid of a lossy codec in 44.1 or 48 kHz audio: `left` is the left (or
/// only) channel, `side` is (left - right) / 2, empty for mono. Both should hold the same tens
/// of seconds of music; too little audio gives `None`.
pub fn find(left: &[f32], side: &[f32]) -> Option<Scan> {
    if left.len() < (MDCT_NEED + STAGGER * REGIONS) * REGIONS {
        return None;
    }
    let scanners = Scanners::get();
    let side_silent = side.iter().all(|s| s.abs() < 0.5 / 32768.0);
    let forms: &[&[f32]] = if side_silent { &[left] } else { &[left, side] };
    let mut result = Scan::default();
    for form in forms {
        let mp3_starts = regions(form, MP3_NEED);
        let mp3 = scan(form, &mp3_starts, MP3_NEED, MP3_PERIOD, |seg| scanners.mp3.curve(seg));
        result.mp3 = result.mp3.stronger(Strength::of(&mp3, MP3_PERIOD));
        // All three long windows score exactly the same samples.
        let starts = regions(form, MDCT_NEED);
        for (mdct, slot, modulo) in [
            (&scanners.kbd, &mut result.kbd, MDCT_PERIOD),
            (&scanners.sine, &mut result.sine, MDCT_PERIOD),
            (&scanners.vorbis, &mut result.vorbis, VORBIS_MODULO),
        ] {
            let found = scan(form, &starts, MDCT_NEED, MDCT_PERIOD, |seg| mdct.curve(seg));
            *slot = slot.stronger(Strength::of(&found, modulo));
        }
    }
    result.codec = result.matches().0;
    Some(result)
}

/// The filterbanks, built once: their noise floors are measured at startup.
struct Scanners {
    mp3: Mp3,
    kbd: Mdct,
    sine: Mdct,
    vorbis: Mdct,
}

impl Scanners {
    fn get() -> &'static Self {
        static SCANNERS: OnceLock<Scanners> = OnceLock::new();
        SCANNERS.get_or_init(|| {
            let sine: Vec<f64> = (0..MDCT_SIZE).map(|i| (PI * (i as f64 + 0.5) / MDCT_SIZE as f64).sin()).collect();
            let vorbis: Vec<f64> = sine.iter().map(|s| (PI / 2.0 * s * s).sin()).collect();
            Scanners {
                mp3: Mp3::new(),
                kbd: Mdct::new(&kbd(MDCT_SIZE, 4.0)),
                sine: Mdct::new(&sine),
                vorbis: Mdct::new(&vorbis),
            }
        })
    }
}

/// log10 of a positive f32, good to about 0.01: enough for a mean over thousands of lines.
#[inline]
fn fast_log10(v: f32) -> f32 {
    let bits = v.to_bits();
    let exponent = ((bits >> 23) & 0xff) as i32 - 127;
    let m = f32::from_bits((bits & 0x007f_ffff) | 0x3f80_0000) - 1.0;
    // log2(1 + m) is close to m + 0.346 m (1 - m) on [0, 1).
    (exponent as f32 + m + 0.346 * m * (1.0 - m)) * std::f32::consts::LOG10_2
}

/// Uniform noise of ±0.5 LSB at 16 bits: what rounding alone leaves in a line.
fn rounding_noise(n: usize) -> Vec<f32> {
    let mut state = 0x1234_5678u32;
    (0..n)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((state >> 8) as f32 / (1 << 24) as f32 - 0.5) / 32768.0
        })
        .collect()
}

/// The MP3 encoder's analysis: the 32-band polyphase filterbank, an 18-line MDCT per band and
/// the alias-reduction butterflies (ISO/IEC 11172-3). Without the exact window and the
/// butterflies, 320 kbit/s files do not separate from genuine ones.
struct Mp3 {
    window: Vec<f32>,
    /// Polyphase matrixing: row k is cos((2k + 1)(i - 16)π / 64).
    matrix: Vec<[f32; 64]>,
    /// The sine window of the 36-sample MDCT, for even and odd bands (odd bands have every
    /// other input negated).
    mdct_window: [[f32; 36]; 2],
    /// DCT-IV of 18 after folding: row n is cos(π/18 (n + ½)(m + ½)) over m.
    dct: [[f32; 18]; 18],
    cs: [f32; 8],
    ca: [f32; 8],
    /// Four times the mean line power of rounding noise: the floor zeroed lines come back at.
    floor: f32,
}

impl Mp3 {
    fn new() -> Self {
        let matrix = (0..32)
            .map(|k| {
                let mut row = [0f32; 64];
                for (i, v) in row.iter_mut().enumerate() {
                    *v = ((2 * k + 1) as f64 * (i as f64 - 16.0) * PI / 64.0).cos() as f32;
                }
                row
            })
            .collect();
        let mdct_window = |odd: bool| {
            let mut w = [0f32; 36];
            for (j, v) in w.iter_mut().enumerate() {
                let sign = if odd && j % 2 == 1 { -1.0 } else { 1.0 };
                *v = ((PI / 36.0 * (j as f64 + 0.5)).sin() * sign) as f32;
            }
            w
        };
        let mut dct = [[0f32; 18]; 18];
        for (n, row) in dct.iter_mut().enumerate() {
            for (m, v) in row.iter_mut().enumerate() {
                *v = (PI / 18.0 * (n as f64 + 0.5) * (m as f64 + 0.5)).cos() as f32;
            }
        }
        let coefficients = [-0.6f64, -0.535, -0.33, -0.185, -0.095, -0.041, -0.0142, -0.0037];
        let (mut cs, mut ca) = ([0f32; 8], [0f32; 8]);
        for (i, c) in coefficients.iter().enumerate() {
            cs[i] = (1.0 / (1.0 + c * c).sqrt()) as f32;
            ca[i] = (c / (1.0 + c * c).sqrt()) as f32;
        }
        // The analysis window is the synthesis window divided by 32; the scale does not matter
        // here, since the noise floor is measured through the same filterbank.
        let window = SYNTHESIS_WINDOW.to_vec();
        let mut this =
            Self { window, matrix, mdct_window: [mdct_window(false), mdct_window(true)], dct, cs, ca, floor: 0.0 };
        let (mut sum, mut count) = (0f64, 0usize);
        this.lines(&rounding_noise(MP3_NEED), |_, lines| {
            for band in &lines[SB_LO..SB_HI] {
                sum += band.iter().map(|v| f64::from(v * v)).sum::<f64>();
                count += 18;
            }
        });
        this.floor = (4.0 * sum / count as f64) as f32;
        this
    }

    /// Calls `f(offset, lines)` for every granule position in `seg`: `offset` is the alignment
    /// modulo 576 relative to `seg[0]`, `lines` the 18 MDCT lines of each band after the
    /// butterflies (bands SB_LO..SB_HI are valid).
    fn lines(&self, seg: &[f32], mut f: impl FnMut(usize, &[[f32; 18]; 32])) {
        let frames = (seg.len() - 32 - 512) / 32 + 1;
        let mut sub = vec![[0f32; 32]; frames];
        for phase in 0..32 {
            for (t, out) in sub.iter_mut().enumerate() {
                let x = &seg[phase + 32 * t..phase + 32 * t + 512];
                let mut y = [0f32; 64];
                for j in 0..8 {
                    for (i, yi) in y.iter_mut().enumerate() {
                        *yi += self.window[i + 64 * j] * x[511 - i - 64 * j];
                    }
                }
                for k in SB_LO - 1..=SB_HI {
                    out[k] = self.matrix[k].iter().zip(&y).map(|(a, b)| a * b).sum();
                }
            }
            for r in 0..frames - 35 {
                let mut lines = [[0f32; 18]; 32];
                let mut input = [0f32; 36];
                for band in SB_LO - 1..=SB_HI {
                    for (j, v) in input.iter_mut().enumerate() {
                        *v = sub[r + j][band];
                    }
                    lines[band] = self.band_mdct(&input, band % 2 == 1);
                }
                for band in SB_LO - 1..SB_HI {
                    for k in 0..8 {
                        let (up, down) = (lines[band][17 - k], lines[band + 1][k]);
                        lines[band][17 - k] = up * self.cs[k] + down * self.ca[k];
                        lines[band + 1][k] = down * self.cs[k] - up * self.ca[k];
                    }
                }
                f((phase + 32 * r) % MP3_PERIOD, &lines);
            }
        }
    }

    /// The 18 lines of one band from 36 subband samples:
    /// X[m] = Σ s[j] w[j] cos(π/72 (2j + 19)(2m + 1)), with every other sample negated in odd bands.
    #[inline]
    fn band_mdct(&self, input: &[f32; 36], odd: bool) -> [f32; 18] {
        let mut windowed = [0f32; 36];
        for ((o, s), w) in windowed.iter_mut().zip(input).zip(&self.mdct_window[usize::from(odd)]) {
            *o = s * w;
        }
        let mut folded = [0f32; 18];
        fold(&windowed, &mut folded);
        let mut out = [0f32; 18];
        for (u, row) in folded.iter().zip(&self.dct) {
            for (o, c) in out.iter_mut().zip(row) {
                *o += u * c;
            }
        }
        out
    }

    /// Mean log power of the lines at each offset.
    fn curve(&self, seg: &[f32]) -> Vec<f64> {
        let (mut sums, mut counts) = (vec![0f64; MP3_PERIOD], vec![0u32; MP3_PERIOD]);
        let floor = self.floor;
        self.lines(seg, |offset, lines| {
            let mut s = 0f32;
            for band in &lines[SB_LO..SB_HI] {
                for v in band {
                    s += fast_log10(v * v + floor);
                }
            }
            sums[offset] += f64::from(s) / ((SB_HI - SB_LO) * 18) as f64;
            counts[offset] += 1;
        });
        sums.iter().zip(&counts).map(|(s, c)| s / f64::from((*c).max(1))).collect()
    }
}

/// Folds a windowed MDCT input of length 4q into the DCT-IV input of length 2q that gives the
/// same lines: with the input as quarters (a, b, c, d), it is (-c reversed - d, a - b reversed).
fn fold(x: &[f32], out: &mut [f32]) {
    let q = x.len() / 4;
    for n in 0..q {
        out[n] = -x[3 * q - 1 - n] - x[3 * q + n];
        out[q + n] = x[n] - x[2 * q - 1 - n];
    }
}

/// DCT-IV of size `m`, X[k] = Σ u[n] cos(π/m (n + ½)(k + ½)), through one complex FFT of
/// size m/2 with twiddles before and after.
struct DctIv {
    fft: Arc<dyn Fft<f32>>,
    pre: Vec<Complex<f32>>,
    post: Vec<Complex<f32>>,
}

impl DctIv {
    fn new(m: usize) -> Self {
        let twiddle = |a: f64| Complex::new(a.cos() as f32, a.sin() as f32);
        Self {
            fft: FftPlanner::<f32>::new().plan_fft_forward(m / 2),
            pre: (0..m / 2).map(|n| twiddle(-PI * (4 * n + 1) as f64 / (4 * m) as f64)).collect(),
            post: (0..m / 2).map(|k| twiddle(-PI * k as f64 / m as f64)).collect(),
        }
    }

    /// `buffer` holds m/2 values of scratch space.
    fn process(&self, u: &[f32], buffer: &mut [Complex<f32>], scratch: &mut [Complex<f32>], out: &mut [f32]) {
        let m = u.len();
        for (n, (b, p)) in buffer.iter_mut().zip(&self.pre).enumerate() {
            *b = Complex::new(u[2 * n], u[m - 1 - 2 * n]) * p;
        }
        self.fft.process_with_scratch(buffer, scratch);
        for (k, (b, p)) in buffer.iter().zip(&self.post).enumerate() {
            let y = b * p;
            out[2 * k] = y.re;
            out[m - 1 - 2 * k] = -y.im;
        }
    }
}

/// A 2048-sample MDCT with a given window, as AAC (KBD or sine window) and Vorbis long blocks
/// use: fold, then a DCT-IV of 1024.
struct Mdct {
    window: Vec<f32>,
    dct: DctIv,
    /// Lines used: 3 to 20.5 kHz at 44.1 kHz.
    lines: std::ops::Range<usize>,
    floor: f32,
}

/// Scratch space for [`Mdct::transform`].
struct MdctScratch {
    windowed: Vec<f32>,
    folded: Vec<f32>,
    buffer: Vec<Complex<f32>>,
    fft: Vec<Complex<f32>>,
    out: Vec<f32>,
}

impl MdctScratch {
    fn new(mdct: &Mdct) -> Self {
        Self {
            windowed: vec![0.0; MDCT_SIZE],
            folded: vec![0.0; MDCT_SIZE / 2],
            buffer: vec![Complex::new(0.0, 0.0); MDCT_SIZE / 4],
            fft: vec![Complex::default(); mdct.dct.fft.get_inplace_scratch_len()],
            out: vec![0.0; MDCT_SIZE / 2],
        }
    }
}

impl Mdct {
    fn new(window: &[f64]) -> Self {
        let line = |hz: f64| (hz / 22_050.0 * (MDCT_SIZE / 2) as f64) as usize;
        let mut this = Self {
            window: window.iter().map(|w| *w as f32).collect(),
            dct: DctIv::new(MDCT_SIZE / 2),
            lines: line(3_000.0)..line(20_500.0),
            floor: 0.0,
        };
        let noise = rounding_noise(MDCT_NEED);
        let mut scratch = MdctScratch::new(&this);
        let (mut sum, mut count) = (0f64, 0usize);
        for start in (0..MDCT_FRAMES * MDCT_PERIOD).step_by(97) {
            for v in &this.transform(&noise[start..start + MDCT_SIZE], &mut scratch)[this.lines.clone()] {
                sum += f64::from(v * v);
                count += 1;
            }
        }
        this.floor = (4.0 * sum / count as f64) as f32;
        this
    }

    /// The 1024 lines of the MDCT of `x` (2048 samples), X[k] = Σ w[n] x[n] cos(π/1024 (n + ½ + 512)(k + ½)).
    fn transform<'s>(&self, x: &[f32], scratch: &'s mut MdctScratch) -> &'s [f32] {
        for ((o, s), w) in scratch.windowed.iter_mut().zip(x).zip(&self.window) {
            *o = s * w;
        }
        fold(&scratch.windowed, &mut scratch.folded);
        self.dct.process(&scratch.folded, &mut scratch.buffer, &mut scratch.fft, &mut scratch.out);
        &scratch.out
    }

    /// Mean log power of the lines at each offset.
    fn curve(&self, seg: &[f32]) -> Vec<f64> {
        let mut sums = vec![0f64; MDCT_PERIOD];
        let mut scratch = MdctScratch::new(self);
        let floor = self.floor;
        let frames = (seg.len() - MDCT_SIZE) / MDCT_PERIOD;
        let norm = (self.lines.len() * frames) as f64;
        for start in 0..frames * MDCT_PERIOD {
            let lines = &self.transform(&seg[start..start + MDCT_SIZE], &mut scratch)[self.lines.clone()];
            let s: f32 = lines.iter().map(|v| fast_log10(v * v + floor)).sum();
            sums[start % MDCT_PERIOD] += f64::from(s) / norm;
        }
        sums
    }
}

/// Kaiser-Bessel-derived window of `size` samples (AAC long blocks use alpha 4).
fn kbd(size: usize, alpha: f64) -> Vec<f64> {
    let half = size / 2;
    let bessel_i0 = |x: f64| {
        let (mut sum, mut term) = (1.0, 1.0);
        for k in 1..60 {
            term *= (x / 2.0 / k as f64).powi(2);
            sum += term;
        }
        sum
    };
    let beta = PI * alpha;
    let kaiser: Vec<f64> =
        (0..=half).map(|i| bessel_i0(beta * (1.0 - (2.0 * i as f64 / half as f64 - 1.0).powi(2)).sqrt())).collect();
    let total: f64 = kaiser.iter().sum();
    let mut acc = 0.0;
    let rising: Vec<f64> = kaiser[..half]
        .iter()
        .map(|k| {
            acc += k;
            (acc / total).sqrt()
        })
        .collect();
    rising.iter().chain(rising.iter().rev()).copied().collect()
}

/// What the scan of one form of the signal found.
struct Found {
    /// How far (dB) the dip in the mean of the regions' curves lies below every offset more
    /// than two samples away.
    iso: f64,
    /// Regions whose own dip is within one sample of that dip.
    agree: usize,
    /// Each region's dip offset and how far it stands out.
    regions: Vec<(usize, f64)>,
}

/// Offset of the lowest point of a circular curve, and how far (dB of power) it lies below
/// every point more than two offsets away.
fn dip(curve: &[f64]) -> (usize, f64) {
    let n = curve.len();
    let best = (0..n).min_by(|a, b| curve[*a].total_cmp(&curve[*b])).unwrap_or(0);
    let rest = (0..n).filter(|i| distance(*i, best, n) > 2).map(|i| curve[i]).fold(f64::INFINITY, f64::min);
    (best, 10.0 * (rest - curve[best]))
}

fn distance(a: usize, b: usize, n: usize) -> usize {
    ((a + n - b) % n).min((b + n - a) % n)
}

/// Pick the staggered window with the most treble in each quarter. Ignore clipping
/// and silence so a flat window cannot vote for offset zero.
fn regions(signal: &[f32], need: usize) -> Vec<usize> {
    let step = need + STAGGER * REGIONS;
    let chunks = signal.len() / step;
    if chunks < REGIONS {
        return Vec::new();
    }
    (0..REGIONS)
        .filter_map(|i| {
            (i * chunks / REGIONS..(i + 1) * chunks / REGIONS)
                .filter_map(|c| {
                    let start = c * step + STAGGER * i;
                    let window = &signal[start..start + need];
                    let clipped = window.iter().filter(|s| s.abs() >= 0.999).count();
                    if clipped * 100 > need {
                        return None;
                    }
                    let score = window.windows(2).map(|w| f64::from(w[1] - w[0]).powi(2)).sum::<f64>();
                    (score > 0.0).then_some((start, score))
                })
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(start, _)| start)
        })
        .collect()
}

fn scan(signal: &[f32], starts: &[usize], need: usize, period: usize, curve: impl Fn(&[f32]) -> Vec<f64>) -> Found {
    let mut total = vec![0f64; period];
    let mut regions_found = Vec::new();
    for &start in starts {
        let mut local = curve(&signal[start..start + need]);
        if local.iter().all(|&x| x == local[0]) {
            continue;
        }
        // Offsets relative to the start of the signal, so that regions can be compared.
        local.rotate_right(start % period);
        regions_found.push(dip(&local));
        for (t, v) in total.iter_mut().zip(&local) {
            *t += v;
        }
    }
    if regions_found.is_empty() {
        return Found { iso: 0.0, agree: 0, regions: regions_found };
    }
    let (offset, sum) = dip(&total);
    let iso = sum / regions_found.len() as f64;
    let agree = regions_found.iter().filter(|(o, _)| distance(*o, offset, period) <= 1).count();
    Found { iso, agree, regions: regions_found }
}

/// The largest number of regions that each show a clear dip (`ISO_REGION`) within one sample of
/// the same offset modulo `modulo`.
fn strong_agreeing(found: &Found, modulo: usize) -> usize {
    let strong: Vec<usize> =
        found.regions.iter().filter(|(_, iso)| *iso >= ISO_REGION).map(|(o, _)| o % modulo).collect();
    strong.iter().map(|o| strong.iter().filter(|s| distance(**s, *o, modulo) <= 1).count()).max().unwrap_or(0)
}

/// Synthesis window D of the MPEG-1 Layer III filterbank (ISO/IEC 11172-3, table B.3); the
/// analysis window C of table C.1 is D / 32. Values as published in the puremp3 crate (CC0).
#[rustfmt::skip]
#[allow(clippy::excessive_precision)]
const SYNTHESIS_WINDOW: [f32; 512] = [
    0.000000000, -0.000015259, -0.000015259, -0.000015259, -0.000015259, -0.000015259, -0.000015259, -0.000030518,
    -0.000030518, -0.000030518, -0.000030518, -0.000045776, -0.000045776, -0.000061035, -0.000061035, -0.000076294,
    -0.000076294, -0.000091553, -0.000106812, -0.000106812, -0.000122070, -0.000137329, -0.000152588, -0.000167847,
    -0.000198364, -0.000213623, -0.000244141, -0.000259399, -0.000289917, -0.000320435, -0.000366211, -0.000396729,
    -0.000442505, -0.000473022, -0.000534058, -0.000579834, -0.000625610, -0.000686646, -0.000747681, -0.000808716,
    -0.000885010, -0.000961304, -0.001037598, -0.001113892, -0.001205444, -0.001296997, -0.001388550, -0.001480103,
    -0.001586914, -0.001693726, -0.001785278, -0.001907349, -0.002014160, -0.002120972, -0.002243042, -0.002349854,
    -0.002456665, -0.002578735, -0.002685547, -0.002792358, -0.002899170, -0.002990723, -0.003082275, -0.003173828,
    0.003250122, 0.003326416, 0.003387451, 0.003433228, 0.003463745, 0.003479004, 0.003479004, 0.003463745,
    0.003417969, 0.003372192, 0.003280640, 0.003173828, 0.003051758, 0.002883911, 0.002700806, 0.002487183,
    0.002227783, 0.001937866, 0.001617432, 0.001266479, 0.000869751, 0.000442505, -0.000030518, -0.000549316,
    -0.001098633, -0.001693726, -0.002334595, -0.003005981, -0.003723145, -0.004486084, -0.005294800, -0.006118774,
    -0.007003784, -0.007919312, -0.008865356, -0.009841919, -0.010848999, -0.011886597, -0.012939453, -0.014022827,
    -0.015121460, -0.016235352, -0.017349243, -0.018463135, -0.019577026, -0.020690918, -0.021789551, -0.022857666,
    -0.023910522, -0.024932861, -0.025909424, -0.026840210, -0.027725220, -0.028533936, -0.029281616, -0.029937744,
    -0.030532837, -0.031005859, -0.031387329, -0.031661987, -0.031814575, -0.031845093, -0.031738281, -0.031478882,
    0.031082153, 0.030517578, 0.029785156, 0.028884888, 0.027801514, 0.026535034, 0.025085449, 0.023422241,
    0.021575928, 0.019531250, 0.017257690, 0.014801025, 0.012115479, 0.009231567, 0.006134033, 0.002822876,
    -0.000686646, -0.004394531, -0.008316040, -0.012420654, -0.016708374, -0.021179199, -0.025817871, -0.030609131,
    -0.035552979, -0.040634155, -0.045837402, -0.051132202, -0.056533813, -0.061996460, -0.067520142, -0.073059082,
    -0.078628540, -0.084182739, -0.089706421, -0.095169067, -0.100540161, -0.105819702, -0.110946655, -0.115921021,
    -0.120697021, -0.125259399, -0.129562378, -0.133590698, -0.137298584, -0.140670776, -0.143676758, -0.146255493,
    -0.148422241, -0.150115967, -0.151306152, -0.151962280, -0.152069092, -0.151596069, -0.150497437, -0.148773193,
    -0.146362305, -0.143264771, -0.139450073, -0.134887695, -0.129577637, -0.123474121, -0.116577148, -0.108856201,
    0.100311279, 0.090927124, 0.080688477, 0.069595337, 0.057617188, 0.044784546, 0.031082153, 0.016510010,
    0.001068115, -0.015228271, -0.032379150, -0.050354004, -0.069168091, -0.088775635, -0.109161377, -0.130310059,
    -0.152206421, -0.174789429, -0.198059082, -0.221984863, -0.246505737, -0.271591187, -0.297210693, -0.323318481,
    -0.349868774, -0.376800537, -0.404083252, -0.431655884, -0.459472656, -0.487472534, -0.515609741, -0.543823242,
    -0.572036743, -0.600219727, -0.628295898, -0.656219482, -0.683914185, -0.711318970, -0.738372803, -0.765029907,
    -0.791213989, -0.816864014, -0.841949463, -0.866363525, -0.890090942, -0.913055420, -0.935195923, -0.956481934,
    -0.976852417, -0.996246338, -1.014617920, -1.031936646, -1.048156738, -1.063217163, -1.077117920, -1.089782715,
    -1.101211548, -1.111373901, -1.120223999, -1.127746582, -1.133926392, -1.138763428, -1.142211914, -1.144287109,
    1.144989014, 1.144287109, 1.142211914, 1.138763428, 1.133926392, 1.127746582, 1.120223999, 1.111373901,
    1.101211548, 1.089782715, 1.077117920, 1.063217163, 1.048156738, 1.031936646, 1.014617920, 0.996246338,
    0.976852417, 0.956481934, 0.935195923, 0.913055420, 0.890090942, 0.866363525, 0.841949463, 0.816864014,
    0.791213989, 0.765029907, 0.738372803, 0.711318970, 0.683914185, 0.656219482, 0.628295898, 0.600219727,
    0.572036743, 0.543823242, 0.515609741, 0.487472534, 0.459472656, 0.431655884, 0.404083252, 0.376800537,
    0.349868774, 0.323318481, 0.297210693, 0.271591187, 0.246505737, 0.221984863, 0.198059082, 0.174789429,
    0.152206421, 0.130310059, 0.109161377, 0.088775635, 0.069168091, 0.050354004, 0.032379150, 0.015228271,
    -0.001068115, -0.016510010, -0.031082153, -0.044784546, -0.057617188, -0.069595337, -0.080688477, -0.090927124,
    0.100311279, 0.108856201, 0.116577148, 0.123474121, 0.129577637, 0.134887695, 0.139450073, 0.143264771,
    0.146362305, 0.148773193, 0.150497437, 0.151596069, 0.152069092, 0.151962280, 0.151306152, 0.150115967,
    0.148422241, 0.146255493, 0.143676758, 0.140670776, 0.137298584, 0.133590698, 0.129562378, 0.125259399,
    0.120697021, 0.115921021, 0.110946655, 0.105819702, 0.100540161, 0.095169067, 0.089706421, 0.084182739,
    0.078628540, 0.073059082, 0.067520142, 0.061996460, 0.056533813, 0.051132202, 0.045837402, 0.040634155,
    0.035552979, 0.030609131, 0.025817871, 0.021179199, 0.016708374, 0.012420654, 0.008316040, 0.004394531,
    0.000686646, -0.002822876, -0.006134033, -0.009231567, -0.012115479, -0.014801025, -0.017257690, -0.019531250,
    -0.021575928, -0.023422241, -0.025085449, -0.026535034, -0.027801514, -0.028884888, -0.029785156, -0.030517578,
    0.031082153, 0.031478882, 0.031738281, 0.031845093, 0.031814575, 0.031661987, 0.031387329, 0.031005859,
    0.030532837, 0.029937744, 0.029281616, 0.028533936, 0.027725220, 0.026840210, 0.025909424, 0.024932861,
    0.023910522, 0.022857666, 0.021789551, 0.020690918, 0.019577026, 0.018463135, 0.017349243, 0.016235352,
    0.015121460, 0.014022827, 0.012939453, 0.011886597, 0.010848999, 0.009841919, 0.008865356, 0.007919312,
    0.007003784, 0.006118774, 0.005294800, 0.004486084, 0.003723145, 0.003005981, 0.002334595, 0.001693726,
    0.001098633, 0.000549316, 0.000030518, -0.000442505, -0.000869751, -0.001266479, -0.001617432, -0.001937866,
    -0.002227783, -0.002487183, -0.002700806, -0.002883911, -0.003051758, -0.003173828, -0.003280640, -0.003372192,
    -0.003417969, -0.003463745, -0.003479004, -0.003479004, -0.003463745, -0.003433228, -0.003387451, -0.003326416,
    0.003250122, 0.003173828, 0.003082275, 0.002990723, 0.002899170, 0.002792358, 0.002685547, 0.002578735,
    0.002456665, 0.002349854, 0.002243042, 0.002120972, 0.002014160, 0.001907349, 0.001785278, 0.001693726,
    0.001586914, 0.001480103, 0.001388550, 0.001296997, 0.001205444, 0.001113892, 0.001037598, 0.000961304,
    0.000885010, 0.000808716, 0.000747681, 0.000686646, 0.000625610, 0.000579834, 0.000534058, 0.000473022,
    0.000442505, 0.000396729, 0.000366211, 0.000320435, 0.000289917, 0.000259399, 0.000244141, 0.000213623,
    0.000198364, 0.000167847, 0.000152588, 0.000137329, 0.000122070, 0.000106812, 0.000106812, 0.000091553,
    0.000076294, 0.000076294, 0.000061035, 0.000061035, 0.000045776, 0.000045776, 0.000030518, 0.000030518,
    0.000030518, 0.000030518, 0.000015259, 0.000015259, 0.000015259, 0.000015259, 0.000015259, 0.000015259,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kbd_window_is_power_complementary() {
        let w = kbd(MDCT_SIZE, 4.0);
        for i in 0..MDCT_SIZE / 2 {
            let sum = w[i] * w[i] + w[i + MDCT_SIZE / 2] * w[i + MDCT_SIZE / 2];
            assert!((sum - 1.0).abs() < 1e-9, "{i}: {sum}");
        }
    }

    fn pseudo_random(n: usize, seed: u32) -> Vec<f32> {
        let mut state = seed;
        (0..n)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 8) as f32 / (1 << 24) as f32 - 0.5
            })
            .collect()
    }

    /// The fast MDCT (fold, then a DCT-IV through an FFT) matches the defining sum.
    #[test]
    fn fast_mdct_matches_the_definition() {
        let window = kbd(MDCT_SIZE, 4.0);
        let mdct = Mdct::new(&window);
        let x = pseudo_random(MDCT_SIZE, 7);
        let mut scratch = MdctScratch::new(&mdct);
        let fast = mdct.transform(&x, &mut scratch).to_vec();
        for k in [0, 1, 2, 100, 511, 512, 700, 1022, 1023] {
            let direct: f64 = (0..MDCT_SIZE)
                .map(|n| {
                    let angle = PI / 1024.0 * (n as f64 + 0.5 + 512.0) * (k as f64 + 0.5);
                    window[n] * f64::from(x[n]) * angle.cos()
                })
                .sum();
            assert!((f64::from(fast[k]) - direct).abs() < 1e-3, "line {k}: {} vs {direct}", fast[k]);
        }
    }

    #[test]
    fn mp3_band_mdct_matches_the_definition() {
        let mp3 = Mp3::new();
        let input: [f32; 36] = pseudo_random(36, 11).try_into().unwrap();
        for odd in [false, true] {
            let fast = mp3.band_mdct(&input, odd);
            for (m, value) in fast.iter().enumerate() {
                let direct: f64 = (0..36)
                    .map(|j| {
                        let sign = if odd && j % 2 == 1 { -1.0 } else { 1.0 };
                        let window = (PI / 36.0 * (j as f64 + 0.5)).sin() * sign;
                        let angle = PI / 72.0 * (2 * j + 19) as f64 * (2 * m + 1) as f64;
                        f64::from(input[j]) * window * angle.cos()
                    })
                    .sum();
                assert!((f64::from(*value) - direct).abs() < 1e-5, "odd {odd}, line {m}: {value} vs {direct}");
            }
        }
    }

    #[test]
    fn two_independent_grids_are_ranked_by_their_dips() {
        let grid = |iso| Strength { iso, agree: 3, strong: 0 };
        let mut scan = Scan { mp3: grid(0.8), kbd: grid(4.0), vorbis: grid(2.0), ..Scan::default() };
        assert_eq!(scan.matches(), (Some(Codec::Aac), Some(Codec::Mp3)));
        scan.mp3 = grid(5.0);
        assert_eq!(scan.matches(), (Some(Codec::Mp3), Some(Codec::Aac)));
        scan.mp3 = Strength::default();
        assert_eq!(scan.matches(), (Some(Codec::Aac), None));
    }

    #[test]
    fn too_little_audio_is_no_grid() {
        assert_eq!(find(&vec![0.1; 10_000], &[]), None);
    }

    #[test]
    fn silent_quarters_do_not_vote_for_offset_zero() {
        let mut silent = vec![0.0; 44_100];
        let scan = find(&silent, &[]).unwrap();
        assert_eq!(scan, Scan::default());
        silent[10] = 0.1;
        assert_eq!(regions(&silent, MP3_NEED), [0]);
        assert_eq!(regions(&silent, MDCT_NEED), [0]);
    }

    #[test]
    fn region_selection_scores_only_the_analyzed_samples_including_the_last_chunk() {
        let step = MDCT_NEED + STAGGER * REGIONS;
        let mut signal = vec![0.0; 4 * step];
        for i in 1..4 {
            signal[i * step] = 0.1;
        }
        assert!(regions(&signal, MDCT_NEED).is_empty());
        let mut signal = vec![0.0; 7 * step];
        signal[6 * step + 3 * STAGGER] = 0.1;
        assert_eq!(regions(&signal, MDCT_NEED), [6 * step + 3 * STAGGER]);
    }

    #[test]
    fn a_flat_curve_neither_votes_nor_dilutes_the_other_dips() {
        let mut signal = [0.0; 32];
        signal[24] = 1.0;
        let found = scan(&signal, &[0, 8, 16, 24], 8, 8, |segment| {
            let mut curve = vec![0.012; 8];
            if segment[0] == 0.0 {
                curve[0] = 0.0;
            }
            curve
        });
        assert_eq!(found.agree, 3);
        assert!((found.iso - 0.12).abs() < 1e-8);
        assert!(Strength::of(&found, 8).is_grid());
    }

    /// A brick-wall low-pass, as steep as any mastering filter, leaves no grid: only an
    /// encoder's frames do. (Transcodes are tested end to end with lame.)
    #[test]
    fn a_steep_low_pass_is_no_grid() {
        let len = 441_000;
        let mut state = 0x2468_ace1_u32;
        let mut spectrum: Vec<Complex<f32>> = (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                Complex::new((state >> 8) as f32 / (1 << 24) as f32 - 0.5, 0.0)
            })
            .collect();
        let mut planner = FftPlanner::<f32>::new();
        planner.plan_fft_forward(len).process(&mut spectrum);
        let limit = len * 16_000 / 44_100;
        for (i, bin) in spectrum.iter_mut().enumerate() {
            if i > limit && i < len - limit {
                *bin = Complex::new(0.0, 0.0);
            }
        }
        planner.plan_fft_inverse(len).process(&mut spectrum);
        let peak = spectrum.iter().map(|c| c.re.abs()).fold(0.0, f32::max);
        let audio: Vec<f32> = spectrum.iter().map(|c| (c.re / peak * 0.5 * 32768.0).round() / 32768.0).collect();
        let scan = find(&audio, &[]).expect("long enough");
        assert_eq!(scan.codec, None, "{scan:?}");
    }
}
