//! Run the FLAC analyses in parallel and report the evidence album by album.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use rayon::prelude::*;

use super::{Options, Pipeline, is_mp3, rel, rel_or_root};
use crate::fakes::{Analysis, Cache, Codec, Reviews, Verdict, bitrate_guess};
use crate::grid::{Scan, Strength};

impl Pipeline<'_> {
    pub(super) fn fakes(&self, source: &Path, tracks: &[PathBuf], opts: &Options) -> Result<()> {
        let flacs: Vec<_> = tracks.iter().filter(|t| !is_mp3(t)).collect();
        let reviews = Reviews::load(&self.journal.with_file_name("fakes-ok.json"))?;
        let path = self.journal.with_file_name("fakes-cache.json");
        let cache = Cache::load(&path);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(opts.jobs.min(flacs.len().max(1))).build()?;
        let bar = self.ui.bar(flacs.len() as u64, "fakes");
        let results = pool.install(|| {
            flacs
                .par_iter()
                .map(|track| {
                    if self.cancelled() {
                        return None;
                    }
                    let result = cache.probe(track);
                    bar.inc(1);
                    Some(result)
                })
                .collect::<Vec<_>>()
        });
        bar.finish_and_clear();

        let mut albums = BTreeMap::<&Path, Album>::new();
        let mut updated = Cache::default();
        let (mut checked, mut checked_albums, mut reused, mut hidden) = (0, 0, 0, 0);
        for (&track, result) in flacs.iter().zip(results) {
            let folder = track.parent().unwrap_or(source);
            let album = albums.entry(folder).or_default();
            album.total += 1;
            let (analysis, stamp) = match result {
                Some(Ok(probe)) => probe,
                Some(Err(err)) => {
                    self.fail("Fakes", track, format!("{err:#}"));
                    continue;
                }
                None => continue,
            };
            checked += 1;
            if !album.has_results {
                checked_albums += 1;
                album.has_results = true;
            }
            if self.ui.verbose() {
                self.ui.detail(format!("{}: {}", rel(source, track), detail(&analysis)));
            }
            let verdict = analysis.verdict();
            if verdict != Verdict::Clean && reviews.is_real(analysis.md5.as_deref()) {
                hidden += 1;
            } else {
                album.record(track, analysis.sample_rate, verdict, analysis.evidence);
            }
            if let Some(stamp) = stamp {
                updated.insert(track, stamp, analysis);
            } else {
                reused += 1;
            }
        }
        if !opts.dry_run
            && let Err(err) = cache.merge_updates(&path, source, &flacs, updated)
        {
            self.ui.warn(format!("Could not save the analyses for the next run: {err:#}"));
        }
        let mut suspects = 0;
        for (folder, album) in &albums {
            if album.flagged.is_empty() {
                continue;
            }
            let label = rel_or_root(folder.strip_prefix(source)?);
            let notes = album.notes();
            // A single verdict for an entire album needs no list of repeated track names.
            let show_tracks = album.flagged.len() != album.total || notes.len() > 1;
            self.ui.warn_tree(&label, &notes, if show_tracks { &album.flagged } else { &[] });
            suspects += 1;
        }
        let mut summary =
            format!("fakes: {} in {} checked", count(checked, "FLAC track"), count(checked_albums, "album"));
        if reused > 0 {
            summary += &format!(" ({reused} unchanged since an earlier check, not decoded again)");
        }
        summary += &format!(", {} suspect", count(suspects, "album"));
        if hidden > 0 {
            summary += &format!(", {} hidden by --mark-ok", count(hidden, "track"));
        }
        if suspects > 0 {
            self.ui.plain("");
        }
        self.ui.info(summary);
        if suspects > 0 {
            self.ui.info("Check the source before replacing a track. These signs alone cannot prove its origin.");
        }
        Ok(())
    }
}

fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

fn detail(analysis: &Analysis) -> String {
    let cutoff = analysis.cutoff.map_or_else(|| "none".into(), |c| format!("{:.1} kHz", c / 1000.0));
    let mut grid = match analysis.evidence {
        Some(_) => analysis.grid.map_or("none", |c| c.name()).to_owned(),
        None => "not tested".to_owned(),
    };
    if let Some(e) = analysis.evidence {
        if let Some(other) = e.matches().1 {
            grid += &format!(" and {}", other.name());
        }
        // Dip in dB, regions agreeing with it, regions with a clear dip of their own.
        let strength = |name: &str, s: Strength| format!("{name} {:.2} {}/{}", s.iso, s.agree, s.strong);
        grid += &format!(
            " [{}; {}; {}; {}]",
            strength("mp3", e.mp3),
            strength("kbd", e.kbd),
            strength("sine", e.sine),
            strength("vorbis", e.vorbis)
        );
    }
    format!(
        "{} Hz, {} of {} bits used, cutoff {cutoff}, frame grid {grid}",
        analysis.sample_rate, analysis.used_bits, analysis.bits
    )
}

#[derive(Default)]
struct Album {
    total: usize,
    has_results: bool,
    decoded: BTreeMap<(Codec, Option<Codec>), (usize, Vec<f64>)>,
    cutoff_only: Vec<f64>,
    upsampled: BTreeMap<u32, Vec<f64>>,
    padded: BTreeMap<(u32, u32), usize>,
    flagged: Vec<(String, String)>,
}

impl Album {
    fn record(&mut self, track: &Path, rate: u32, verdict: Verdict, evidence: Option<Scan>) {
        let what = match verdict {
            Verdict::Decoded { codec, cutoff } => {
                let second = evidence.and_then(|scan| scan.matches().1);
                let (tracks, cutoffs) = self.decoded.entry((codec, second)).or_default();
                *tracks += 1;
                cutoffs.extend(cutoff);
                if let Some(other) = second {
                    format!("{} and {} frame grids", codec.name(), other.name())
                } else {
                    match cutoff {
                        Some(c) => format!("{} frame grid, cut off at {:.1} kHz", codec.name(), c / 1000.0),
                        None => format!("{} frame grid", codec.name()),
                    }
                }
            }
            Verdict::CutoffOnly { cutoff } => {
                self.cutoff_only.push(cutoff);
                let grid = if evidence.is_some() { "no frame grid" } else { "grid not tested" };
                format!("cut off at {:.1} kHz, {grid}", cutoff / 1000.0)
            }
            Verdict::Upsampled { cutoff } => {
                self.upsampled.entry(rate).or_default().push(cutoff);
                format!("{} kHz, nothing above {:.1} kHz", rate as f64 / 1000.0, cutoff / 1000.0)
            }
            Verdict::Padded { used_bits, bits } => {
                *self.padded.entry((bits, used_bits)).or_default() += 1;
                format!("{used_bits} of {bits} bits used")
            }
            Verdict::Clean => return,
        };
        let name = track.file_name().unwrap_or_default().to_string_lossy().into_owned();
        self.flagged.push((name, what));
    }

    fn notes(&self) -> Vec<String> {
        let tracks = |n: usize| {
            if self.total == 1 { "1 track".to_owned() } else { format!("{n} of {} tracks", self.total) }
        };
        let mut notes = Vec::new();
        for (&(codec, second), (n, cutoffs)) in &self.decoded {
            if let Some(other) = second {
                notes.push(format!("{} with {} and {} frame grids", tracks(*n), codec.name(), other.name()));
                continue;
            }
            let article = if codec == Codec::Vorbis { "a" } else { "an" };
            let mut note = format!("{} with {article} {} frame grid", tracks(*n), codec.name());
            if codec == Codec::Mp3 && cutoffs.len() * 2 > *n {
                note += &format!(" (cut off at {})", cutoff_hint(cutoffs));
            }
            notes.push(note);
        }
        if !self.cutoff_only.is_empty() {
            notes.push(format!(
                "{} cut off at {}. A mastering filter can do this too.",
                tracks(self.cutoff_only.len()),
                khz(&self.cutoff_only)
            ));
        }
        for (&rate, cutoffs) in &self.upsampled {
            notes.push(format!(
                "{} at {} kHz with nothing above {}. Possible upsampling.",
                tracks(cutoffs.len()),
                rate as f64 / 1000.0,
                khz(cutoffs)
            ));
        }
        for ((bits, used), &n) in &self.padded {
            notes.push(format!("{} with only {used} of {bits} bits used", tracks(n)));
        }
        notes
    }
}

fn khz(values: &[f64]) -> String {
    let (low, high) = values.iter().fold((f64::MAX, f64::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
    if (high - low).abs() < 50.0 {
        format!("{:.1} kHz", low / 1000.0)
    } else {
        format!("{:.1}-{:.1} kHz", low / 1000.0, high / 1000.0)
    }
}

fn cutoff_hint(values: &[f64]) -> String {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    format!("{}, like {}", khz(values), bitrate_guess(sorted[sorted.len() / 2]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_distinguish_skipped_tests_and_multiple_matches() {
        let mut analysis = Analysis {
            sample_rate: 96_000,
            bits: 24,
            used_bits: 24,
            cutoff: Some(16_000.0),
            md5: None,
            grid: None,
            evidence: None,
        };
        assert!(detail(&analysis).contains("frame grid not tested"));
        analysis.sample_rate = 48_000;
        analysis.evidence = Some(Scan::default());
        assert!(detail(&analysis).contains("frame grid none"));
        let strong = |iso| Strength { iso, agree: 4, strong: 3 };
        analysis.grid = Some(Codec::Aac);
        analysis.evidence = Some(Scan { codec: analysis.grid, kbd: strong(4.0), mp3: strong(0.9), ..Scan::default() });
        let mut album = Album { total: 1, ..Album::default() };
        album.record(Path::new("one.flac"), analysis.sample_rate, analysis.verdict(), analysis.evidence);
        assert_eq!(album.notes(), ["1 track with AAC and MP3 frame grids"]);
        assert!(detail(&analysis).contains("frame grid AAC and MP3"));
    }

    #[test]
    fn mixed_formats_are_not_all_reported_as_the_first_tracks_format() {
        let mut album = Album { total: 4, ..Album::default() };
        for rate in [88_200, 96_000] {
            album.record(Path::new("one.flac"), rate, Verdict::Upsampled { cutoff: 21_000.0 }, None);
        }
        for used_bits in [12, 16] {
            album.record(Path::new("two.flac"), 44_100, Verdict::Padded { used_bits, bits: 24 }, None);
        }
        let notes = album.notes();
        assert_eq!(notes.len(), 4);
        assert!(notes.iter().all(|note| note.starts_with("1 of 4 tracks")));
        assert!(notes[0].contains("88.2 kHz"));
        assert!(notes[1].contains("96 kHz"));
        assert!(notes[2].contains("12 of 24"));
        assert!(notes[3].contains("16 of 24"));
    }
}
