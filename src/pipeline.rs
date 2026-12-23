//! The four pipeline steps and the glue between them.
//!
//! 1. covers: clean `cover.jpg` files in the source library
//! 2. lyrics: fetch synced `.lrc` sidecars next to the source tracks
//! 3. encode: FLAC to Opus in the destination (MP3 is copied), then copy covers,
//!    sidecars and booklets
//! 4. gain: ReplayGain with `rsgain` for both libraries

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use walkdir::WalkDir;

use crate::audio;
use crate::check;
use crate::cover;
use crate::encode::Encoder;
use crate::fakes;
use crate::fsutil::{atomic_write, lock_libraries, overlaps, resolve_path};
use crate::gain;
use crate::grid;
use crate::lyrics::{self, LyricsApi, MissCache, Status};
use crate::tools;
use crate::ui::Ui;

pub const REPORT_NAME: &str = "korg-report.json";
const LYRICS_PAUSE: Duration = Duration::from_millis(200);
/// LRCLIB failures in a row after which the lyrics step gives up for this run.
const LYRICS_MAX_FAILURES: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Steps {
    pub cd_quality: bool,
    pub covers: bool,
    pub lyrics: bool,
    pub encode: bool,
    /// Copy covers, sidecars and booklets into the destination.
    pub assets: bool,
    pub gain: bool,
    /// Compare encoded albums with the source (`korg check`); not part of `run`.
    pub check: bool,
    /// Look for FLACs made from lossy audio (`korg fakes`); read-only, not part of `run`.
    pub fakes: bool,
}

impl Steps {
    pub fn all() -> Self {
        Self { covers: true, lyrics: true, encode: true, assets: true, gain: true, ..Self::none() }
    }

    pub fn none() -> Self {
        Self {
            cd_quality: false,
            covers: false,
            lyrics: false,
            encode: false,
            assets: false,
            gain: false,
            check: false,
            fakes: false,
        }
    }

    fn uses_dest(&self) -> bool {
        self.encode || self.assets || self.gain || self.check
    }

    /// Anything besides read-only analysis, so the libraries need the lock and the
    /// destination gets a report. `check` writes only with `--fix`.
    fn writes(&self, fix: bool) -> bool {
        self.cd_quality || self.covers || self.lyrics || self.encode || self.assets || self.gain || (self.check && fix)
    }

    fn count(&self) -> usize {
        [self.fakes, self.cd_quality, self.covers, self.lyrics, self.check, self.encode, self.assets, self.gain]
            .into_iter()
            .filter(|&s| s)
            .count()
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub source: PathBuf,
    pub dest: PathBuf,
    pub steps: Steps,
    pub jobs: usize,
    pub allow_duration_mismatch: bool,
    /// Recompute ReplayGain for albums that already have it.
    pub rescan_gain: bool,
    /// Days before a track LRCLIB had no lyrics for is looked up again (0: every run).
    pub lyrics_retry_days: u64,
    /// Opus target bitrate in kbit/s.
    pub bitrate: u32,
    /// Let the check step update the destination, not only report.
    pub fix: bool,
    pub dry_run: bool,
    pub opusenc: Option<PathBuf>,
    pub rsgain: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Clean,
    Errors,
    Cancelled,
}

#[derive(Default)]
struct Counts {
    encoded: usize,
    copied_mp3: usize,
    skipped_albums: usize,
}

pub struct Pipeline<'a> {
    pub ui: &'a Ui,
    pub cancel: &'a AtomicBool,
    pub api: &'a dyn LyricsApi,
    pub journal: PathBuf,
    /// Cache of tracks LRCLIB recently had no lyrics for.
    pub misses: PathBuf,
    errors: Mutex<Vec<String>>,
}

impl<'a> Pipeline<'a> {
    pub fn new(ui: &'a Ui, cancel: &'a AtomicBool, api: &'a dyn LyricsApi, journal: PathBuf) -> Self {
        Self { ui, cancel, api, journal, misses: lyrics::miss_cache_path(), errors: Mutex::new(Vec::new()) }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst) || self.ui.cancelled()
    }

    fn fail(&self, stage: &str, path: &Path, err: impl std::fmt::Display) {
        let message = format!("{stage}: {}: {err}", path.display());
        self.ui.error(&message);
        self.errors.lock().expect("errors lock").push(message);
    }

    pub fn run(&self, opts: &Options) -> Result<Outcome> {
        let steps = opts.steps;
        let source = resolve_path(&opts.source)?;
        let dest = resolve_path(&opts.dest)?;
        if !source.is_dir() {
            bail!("Source folder does not exist: {}", source.display());
        }
        if steps.uses_dest() && overlaps(&source, &dest) {
            bail!("Source and destination must not overlap: {} / {}", source.display(), dest.display());
        }
        // Held until the run ends. A dry run and read-only steps change nothing and may run
        // next to a real run.
        let writes = steps.writes(opts.fix) && !opts.dry_run;
        let _lock = if !writes {
            None
        } else {
            let folders: &[&Path] = if steps.uses_dest() { &[&source, &dest] } else { &[&source] };
            Some(lock_libraries(&self.journal.with_file_name("locks"), folders)?)
        };
        // The rename journal is shared by all libraries: a gain run on another library could
        // otherwise restore this run's renamed albums in the middle of its scan.
        let journal_lock = if steps.gain && !opts.dry_run {
            match gain::lock_journal(&self.journal)? {
                Some(lock) => Some(lock),
                None => bail!(
                    "Another korg is running its ReplayGain step, and two cannot run at once. Nothing was changed; run this again when it has finished"
                ),
            }
        } else {
            None
        };
        if writes && self.journal.exists() {
            bail!("Pending filename restoration ({}): run `korg restore-names` first", self.journal.display());
        }
        if opts.jobs < 1 {
            bail!("--jobs must be positive");
        }
        let encoder = if steps.encode && !opts.dry_run {
            let path = tools::locate("opusenc", opts.opusenc.as_deref())?;
            Some(Encoder {
                opusenc: path,
                bitrate: opts.bitrate,
                short_root: std::env::temp_dir(),
                allow_duration_mismatch: opts.allow_duration_mismatch,
            })
        } else {
            None
        };
        let rsgain =
            if steps.gain && !opts.dry_run { Some(tools::locate("rsgain", opts.rsgain.as_deref())?) } else { None };

        let files = list_files(&source)?;
        let tracks: Vec<PathBuf> = files.iter().filter(|p| is_track(p)).cloned().collect();
        if tracks.is_empty() {
            if steps.cd_quality {
                self.ui.event("cd_flacs", "0");
            }
            self.ui.info("No FLAC or MP3 files found.");
            return Ok(Outcome::Clean);
        }
        if opts.dry_run {
            self.ui.plain("Dry run: nothing will be changed.");
        }
        if steps.uses_dest() && writes {
            fs::create_dir_all(&dest).with_context(|| format!("create {}", dest.display()))?;
        }

        let total = steps.count();
        let mut number = 0;
        let mut next = |title: &str| {
            number += 1;
            self.ui.step(number, total, title);
        };
        let mut counts = Counts::default();
        let mut affected = BTreeSet::new();
        if steps.fakes {
            next("FLACs made from lossy or lower-resolution audio");
            self.fakes(&source, &tracks, opts);
        }
        if steps.cd_quality {
            next("Source FLACs to 16-bit/44.1 kHz");
            let cache_path = self.journal.with_file_name("cd-skip-v1.json");
            let mut cache = crate::cd::Cache::load(&cache_path);
            let mut pending = Vec::new();
            for path in tracks.iter().filter(|p| !is_mp3(p)) {
                if self.cancelled() {
                    return self.finish(opts, &dest, &counts);
                }
                match cache.inspect(path) {
                    Ok(true) => {
                        self.ui.detail(format!("Would replace: {}", path.display()));
                        pending.push(path);
                    }
                    Ok(false) => (),
                    Err(err) => self.fail("Inspect FLAC", path, err),
                }
            }
            self.ui.event("cd_flacs", pending.len().to_string());
            self.ui.info(format!("Unchanged FLACs skipped from cache: {}", cache.hits));
            self.ui.info(format!("Source FLACs to convert: {}", pending.len()));
            if !opts.dry_run && !pending.is_empty() && self.errors.lock().expect("errors lock").is_empty() {
                let ffmpeg = tools::locate("ffmpeg", None)?;
                for (i, path) in pending.iter().enumerate() {
                    if self.cancelled() {
                        break;
                    }
                    self.ui.info(format!("FLAC {}/{}: {}", i + 1, pending.len(), path.display()));
                    if let Err(err) = crate::cd::convert(path, &ffmpeg, || self.cancelled()) {
                        self.fail("Convert FLAC", path, format!("{err:#}"));
                        break;
                    } else if !self.cancelled()
                        && let Err(err) = cache.inspect(path)
                    {
                        self.ui.warn(format!("Cannot cache {}: {err}", path.display()));
                    }
                }
            }
            if !opts.dry_run
                && let Err(err) = cache.save(&cache_path, &source, &tracks)
            {
                self.ui.warn(format!("Cannot save FLAC cache: {err}"));
            }
            if self.cancelled() || !self.errors.lock().expect("errors lock").is_empty() {
                return self.finish(opts, &dest, &counts);
            }
        }
        if steps.covers {
            next("Covers");
            self.covers(&source, &files, opts.dry_run);
        }
        if steps.lyrics && !self.cancelled() {
            next("Synced lyrics (LRCLIB)");
            self.lyrics(&source, &tracks, opts);
        }
        if steps.check && !self.cancelled() {
            next("Compare the destination with the source");
            self.check(&source, &dest, &tracks, opts);
        }
        if steps.encode && !self.cancelled() {
            next(&format!("Audio: FLAC -> Opus {}k VBR, MP3 -> copy", opts.bitrate));
            affected = self.encode(&source, &dest, &tracks, opts, encoder.as_ref(), &mut counts);
        }
        if steps.assets && !self.cancelled() {
            next("Covers, lyrics and booklets");
            self.assets(&source, &dest, opts.dry_run);
        }
        if steps.gain && !self.cancelled() {
            next("ReplayGain");
            self.gain(&source, &dest, &affected, rsgain.as_deref(), opts);
        }
        // Runs on success, failure and Ctrl+C: never leave albums under their short names.
        if journal_lock.is_some()
            && self.journal.exists()
            && let Err(err) = gain::restore_names(&self.journal)
        {
            self.fail("Restore names", &self.journal, format!("{err:#}"));
        }
        self.finish(opts, &dest, &counts)
    }

    fn finish(&self, opts: &Options, dest: &Path, counts: &Counts) -> Result<Outcome> {
        let errors = self.errors.lock().expect("errors lock").clone();
        // A read-only check leaves the report of the last real run alone.
        let reports = opts.steps.uses_dest() && opts.steps.writes(opts.fix) && !opts.dry_run;
        if reports && dest.is_dir() {
            let report = dest.join(REPORT_NAME);
            if errors.is_empty() {
                let _ = fs::remove_file(&report);
            } else {
                atomic_write(&report, &serde_json::to_vec_pretty(&serde_json::json!({ "errors": errors }))?)?;
            }
        }
        self.ui.plain("");
        let mut summary = String::from("Done: ");
        if opts.steps.encode {
            summary.push_str(&format!("encoded={}, copied_mp3={}, ", counts.encoded, counts.copied_mp3));
        }
        summary.push_str(&format!("errors={}", errors.len()));
        if counts.skipped_albums > 0 {
            summary.push_str(&format!(", albums skipped={}", counts.skipped_albums));
        }
        if self.ui.job.is_some() && opts.steps.encode {
            let result = if opts.dry_run {
                "Preview only. Music unchanged.".to_owned()
            } else {
                format!(
                    "Encoded {}, copied {}, skipped albums {}",
                    counts.encoded, counts.copied_mp3, counts.skipped_albums
                )
            };
            self.ui.event("result", result);
            return Ok(if self.cancelled() {
                Outcome::Cancelled
            } else if errors.is_empty() {
                Outcome::Clean
            } else {
                Outcome::Errors
            });
        }
        if self.cancelled() {
            self.ui.warn(format!("Interrupted. {summary}"));
            return Ok(Outcome::Cancelled);
        }
        if errors.is_empty() {
            self.ui.ok(summary);
            return Ok(Outcome::Clean);
        }
        self.ui.error(summary);
        if reports {
            self.ui.plain(format!("  Report: {}", opts.dest.join(REPORT_NAME).display()));
        }
        Ok(Outcome::Errors)
    }

    fn covers(&self, source: &Path, files: &[PathBuf], dry_run: bool) {
        let mut folders: BTreeSet<&Path> = files.iter().filter_map(|f| f.parent()).collect();
        folders.insert(source);
        let bar = self.ui.bar(folders.len() as u64, "covers");
        let (mut updated, mut unchanged) = (0, 0);
        for folder in folders {
            if self.cancelled() {
                break;
            }
            bar.inc(1);
            let found = match cover::candidates(folder) {
                Ok(found) => found,
                Err(err) => {
                    self.fail("Cover", folder, err);
                    continue;
                }
            };
            if found.is_empty() {
                continue;
            }
            let Some(path) = cover::pick(&found) else {
                let names: Vec<String> =
                    found.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
                self.fail("Cover", folder, format!("several cover candidates, keep one: {}", names.join(", ")));
                continue;
            };
            bar.set_message(rel(source, folder));
            match cover::process_cover(path, dry_run) {
                Ok(outcome) if outcome.changed => {
                    updated += 1;
                    let verb = if dry_run { "would update" } else { "updated" };
                    self.ui.ok(format!(
                        "{verb} {} ({} -> {} bytes)",
                        rel(source, &outcome.target),
                        outcome.before,
                        outcome.after
                    ));
                }
                Ok(outcome) => {
                    unchanged += 1;
                    self.ui.detail(format!("clean {}", rel(source, &outcome.target)));
                }
                Err(err) => self.fail("Cover", path, format!("{err:#}")),
            }
        }
        bar.finish_and_clear();
        self.ui.info(format!("covers: {updated} updated, {unchanged} already clean"));
    }

    fn lyrics(&self, source: &Path, tracks: &[PathBuf], opts: &Options) {
        let dry_run = opts.dry_run;
        let max_age = Duration::from_secs(opts.lyrics_retry_days.saturating_mul(86_400));
        let mut misses = MissCache::load(&self.misses, max_age);
        let bar = self.ui.bar(tracks.len() as u64, "lyrics");
        let (mut existing, mut downloaded, mut missing, mut recent) = (0, 0, 0, 0);
        let mut failures_in_a_row = 0;
        for (index, track) in tracks.iter().enumerate() {
            if self.cancelled() {
                break;
            }
            if failures_in_a_row >= LYRICS_MAX_FAILURES {
                // Without network every track would fail after its own retries, for hours.
                self.fail(
                    "Lyrics",
                    source,
                    format!(
                        "LRCLIB failed {LYRICS_MAX_FAILURES} times in a row: skipped the remaining {} tracks, the next run looks them up",
                        tracks.len() - index
                    ),
                );
                break;
            }
            bar.inc(1);
            let key = rel(source, track);
            bar.set_message(key.clone());
            if dry_run {
                match lrc_state(track) {
                    LrcState::Valid => existing += 1,
                    LrcState::Missing | LrcState::Untimed => {
                        if audio::read_info(track).is_ok_and(|info| misses.recent(&info)) {
                            recent += 1;
                        } else {
                            missing += 1;
                            self.ui.info(format!("would look up {key}"));
                        }
                    }
                }
                continue;
            }
            let result = lyrics::fetch_lyrics(track, &audio::read_info, self.api, &mut misses);
            match &result {
                Err(err) if lyrics::is_service_error(err) => failures_in_a_row += 1,
                Ok(result) if result.status == Status::Downloaded || result.status == Status::NotFound => {
                    failures_in_a_row = 0;
                }
                _ => {}
            }
            match result {
                Ok(result) => {
                    if result.removed_untimed {
                        self.ui.warn(format!("removed LRC without timestamps: {key}"));
                    }
                    match result.status {
                        Status::Existing => {
                            existing += 1;
                            self.ui.detail(format!("existing {key}"));
                            continue;
                        }
                        Status::RecentlyNotFound => {
                            recent += 1;
                            self.ui.detail(format!("not looked up, no lyrics last time: {key}"));
                            continue;
                        }
                        Status::Downloaded => {
                            downloaded += 1;
                            self.ui.ok(format!("downloaded {key}"));
                        }
                        Status::NotFound => {
                            missing += 1;
                            self.ui.info(format!("no synced lyrics: {key}"));
                        }
                    }
                }
                Err(err) => self.fail("Lyrics", track, format!("{err:#}")),
            }
            std::thread::sleep(LYRICS_PAUSE);
        }
        bar.finish_and_clear();
        if !dry_run && let Err(err) = misses.save(&self.misses) {
            self.fail("Lyrics", &self.misses, format!("{err:#}"));
        }
        let missing_label = if dry_run { "to look up" } else { "not found" };
        let mut summary = format!("lyrics: {existing} existing, {downloaded} downloaded, {missing} {missing_label}");
        if recent > 0 {
            summary.push_str(&format!(", {recent} not looked up (no lyrics within {} days)", opts.lyrics_retry_days));
        }
        self.ui.info(summary);
    }

    fn fakes(&self, source: &Path, tracks: &[PathBuf], opts: &Options) {
        let flacs: Vec<&PathBuf> = tracks.iter().filter(|t| !is_mp3(t)).collect();
        let pool = match rayon::ThreadPoolBuilder::new().num_threads(opts.jobs).build() {
            Ok(pool) => pool,
            Err(err) => {
                self.fail("Fakes", source, err);
                return;
            }
        };
        let cache_path = self.journal.with_file_name("fakes-cache.json");
        let mut cache = fakes::Cache::load(&cache_path);
        let bar = self.ui.bar(flacs.len() as u64, "fakes");
        // A fresh analysis comes with the stamp to cache it under; a cached one without.
        type Probe = (Result<fakes::Analysis>, Option<fakes::Stamp>);
        let results: Vec<(&PathBuf, Option<Probe>)> = pool.install(|| {
            flacs
                .par_iter()
                .map(|track| {
                    if self.cancelled() {
                        return (*track, None);
                    }
                    let stamp = fakes::Stamp::of(track).ok();
                    let probe = match stamp.as_ref().and_then(|s| cache.get(track, s)) {
                        Some(analysis) => (Ok(analysis), None),
                        None => (fakes::analyze_flac(track), stamp),
                    };
                    bar.inc(1);
                    (*track, Some(probe))
                })
                .collect()
        });
        bar.finish_and_clear();
        let mut albums: BTreeMap<&Path, Vec<(&PathBuf, fakes::Analysis)>> = BTreeMap::new();
        let mut analyzed = 0;
        for (track, result) in results {
            match result {
                Some((Ok(analysis), stamp)) => {
                    if let Some(stamp) = stamp {
                        analyzed += 1;
                        cache.insert(track, stamp, analysis.clone());
                    }
                    let cutoff = analysis.cutoff.map_or("none".to_string(), |c| format!("{:.1} kHz", c / 1000.0));
                    let mut grid = analysis.grid.map_or("none", |c| c.name()).to_string();
                    if let Some(e) = analysis.evidence {
                        // Per filterbank: dip in dB, regions agreeing with it, regions with a clear dip of their own.
                        let s = |name: &str, s: grid::Strength| format!("{name} {:.2} {}/{}", s.iso, s.agree, s.strong);
                        grid += &format!(
                            " [{}; {}; {}; {}]",
                            s("mp3", e.mp3),
                            s("kbd", e.kbd),
                            s("sine", e.sine),
                            s("vorbis", e.vorbis)
                        );
                    }
                    self.ui.detail(format!(
                        "{}: {} Hz, {} of {} bits used, cutoff {cutoff}, frame grid {grid}",
                        rel(source, track),
                        analysis.sample_rate,
                        analysis.used_bits,
                        analysis.bits
                    ));
                    albums.entry(track.parent().unwrap_or(source)).or_default().push((track, analysis));
                }
                Some((Err(err), _)) => self.fail("Fakes", track, format!("{err:#}")),
                None => {}
            }
        }
        cache.prune(source, &flacs);
        if let Err(err) = cache.save(&cache_path) {
            self.ui.warn(format!("could not save the analyses for the next run: {err:#}"));
        }
        let khz = |values: &[f64]| {
            let (low, high) = values.iter().fold((f64::MAX, f64::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
            if (high - low).abs() < 50.0 {
                format!("{:.1} kHz", low / 1000.0)
            } else {
                format!("{:.1}-{:.1} kHz", low / 1000.0, high / 1000.0)
            }
        };
        let reviews_path = self.journal.with_file_name("fakes-ok.json");
        let reviews = match fakes::Reviews::load(&reviews_path) {
            Ok(reviews) => reviews,
            Err(err) => {
                self.fail("Fakes", &reviews_path, format!("{err:#}"));
                return;
            }
        };
        let (mut suspects, mut real) = (0, 0);
        for (album, analyses) in &albums {
            let label = rel_or_root(album.strip_prefix(source).unwrap_or(album));
            let total = analyses.len();
            let (mut lossy, mut upsampled, mut padded) = (Vec::new(), Vec::new(), Vec::new());
            // Per codec: the number of tracks and the cutoffs of those that have one.
            let mut decoded: BTreeMap<fakes::Codec, (usize, Vec<f64>)> = BTreeMap::new();
            let mut flagged = Vec::new();
            for (track, analysis) in analyses {
                let verdict = analysis.verdict();
                if verdict == fakes::Verdict::Clean {
                    continue;
                }
                if reviews.is_real(analysis.md5.as_deref()) {
                    real += 1;
                    continue;
                }
                let what = match verdict {
                    fakes::Verdict::Decoded { codec, cutoff } => {
                        let entry = decoded.entry(codec).or_default();
                        entry.0 += 1;
                        entry.1.extend(cutoff);
                        match cutoff {
                            Some(c) => format!("{} frame grid, cut off at {:.1} kHz", codec.name(), c / 1000.0),
                            None => format!("{} frame grid", codec.name()),
                        }
                    }
                    fakes::Verdict::CutoffOnly { cutoff } => {
                        lossy.push(cutoff);
                        format!("cut off at {:.1} kHz, no frame grid", cutoff / 1000.0)
                    }
                    fakes::Verdict::Upsampled { cutoff } => {
                        upsampled.push((cutoff, analysis.sample_rate));
                        format!("nothing above {:.1} kHz", cutoff / 1000.0)
                    }
                    fakes::Verdict::Padded { used_bits, bits } => {
                        padded.push((used_bits, bits));
                        format!("{used_bits} of {bits} bits used")
                    }
                    fakes::Verdict::Clean => unreachable!(),
                };
                flagged.push((rel(album, track), what));
            }
            if flagged.is_empty() {
                continue;
            }
            suspects += 1;
            let median = |values: &[f64]| {
                let mut sorted = values.to_vec();
                sorted.sort_by(f64::total_cmp);
                sorted[sorted.len() / 2]
            };
            let mut notes = Vec::new();
            for (codec, (count, cutoffs)) in &decoded {
                let detail = match codec {
                    fakes::Codec::Mp3 if cutoffs.len() * 2 > *count => {
                        format!(" (cut off at {}, like {})", khz(cutoffs), fakes::bitrate_guess(median(cutoffs)))
                    }
                    fakes::Codec::Mp3 => " (224 kbit/s or more, or VBR)".to_string(),
                    _ => String::new(),
                };
                notes.push(format!("{count} of {total} tracks decoded from {}{detail}", codec.name()));
            }
            if !lossy.is_empty() {
                notes.push(format!(
                    "{} of {total} tracks cut off at {} like {}, without a frame grid (a weaker sign: maybe a real low-passed master)",
                    lossy.len(),
                    khz(&lossy),
                    fakes::bitrate_guess(median(&lossy))
                ));
            }
            if !upsampled.is_empty() {
                let cutoffs: Vec<f64> = upsampled.iter().map(|(c, _)| *c).collect();
                notes.push(format!(
                    "{} of {total} tracks are {} kHz with nothing above {}: upsampled from 44.1 or 48 kHz",
                    upsampled.len(),
                    upsampled[0].1 / 1000,
                    khz(&cutoffs)
                ));
            }
            if let Some((used, bits)) = padded.first() {
                notes.push(format!("{} of {total} tracks are {bits}-bit with only {used} bits used", padded.len()));
            }
            // Name the tracks unless the whole album is suspect.
            if flagged.len() == total {
                flagged.clear();
            }
            self.ui.warn_tree(&label, &notes, &flagged);
        }
        let checked: usize = albums.values().map(Vec::len).sum();
        let reused = checked - analyzed;
        let note = if reused > 0 {
            format!(" ({reused} unchanged since an earlier check, not decoded again)")
        } else {
            String::new()
        };
        let real = if real > 0 { format!(", {real} tracks hidden by --mark-ok") } else { String::new() };
        if suspects > 0 {
            self.ui.plain("");
        }
        self.ui.info(format!(
            "fakes: {checked} FLAC tracks in {} albums checked{note}, {suspects} albums suspect{real}",
            albums.len()
        ));
        if suspects > 0 {
            self.ui.info(
                "a frame grid is near proof; check the rest in a spectrogram, and hide real ones with `korg fakes --mark-ok ALBUM-OR-TRACK`",
            );
        }
    }

    fn check(&self, source: &Path, dest: &Path, tracks: &[PathBuf], opts: &Options) {
        let fix = opts.fix && !opts.dry_run;
        let albums = group_albums(tracks);
        let relatives: BTreeSet<PathBuf> =
            albums.keys().map(|album| album.strip_prefix(source).unwrap_or(album).to_path_buf()).collect();
        let (mut compared, mut differ, mut not_encoded, mut unfinished, mut marked) = (0, 0, 0, 0, 0);
        let bar = self.ui.bar(albums.len() as u64, "check");
        for (album, members) in &albums {
            if self.cancelled() {
                break;
            }
            bar.inc(1);
            let relative = album.strip_prefix(source).unwrap_or(album);
            let label = rel_or_root(relative);
            match album_state(source, dest, album) {
                AlbumState::New => {
                    not_encoded += 1;
                    self.ui.detail(format!("not encoded yet: {label}"));
                    continue;
                }
                AlbumState::Incomplete => {
                    unfinished += 1;
                    self.ui.detail(format!("unfinished, the next run finishes it: {label}"));
                    continue;
                }
                AlbumState::Done => {}
            }
            bar.set_message(label.clone());
            compared += 1;
            let found = match check::check_album(source, dest, relative, members) {
                Ok(found) => found,
                Err(err) => {
                    self.fail("Check", album, format!("{err:#}"));
                    continue;
                }
            };
            if found.is_clean() {
                continue;
            }
            differ += 1;
            let mut parts = Vec::new();
            for (count, what) in [
                (found.missing.len(), "missing"),
                (found.changed.len(), "with new audio"),
                (found.retagged.len(), "retagged"),
                (found.extra.len(), "without a source track"),
                (found.stale_lyrics.len(), ".lrc without a source .lrc"),
            ] {
                if count > 0 {
                    parts.push(format!("{count} {what}"));
                }
            }
            self.ui.warn(format!("{label}: {}", parts.join(", ")));
            for (what, paths) in
                [("missing", &found.missing), ("new audio", &found.changed), ("retagged", &found.retagged)]
            {
                for path in paths {
                    self.ui.detail(format!("{what}: {}", rel(source, path)));
                }
            }
            for path in &found.extra {
                self.ui.detail(format!("no source track: {}", rel(dest, path)));
            }
            for path in &found.stale_lyrics {
                self.ui.detail(format!("no source .lrc: {}", rel(dest, path)));
            }
            if !fix {
                continue;
            }
            match check::fix(source, dest, &found) {
                Ok(done) => {
                    marked += usize::from(done.marked);
                    self.ui.ok(format!(
                        "{label}: tags updated on {}, {} extra files removed{}",
                        done.retagged,
                        done.removed,
                        if done.marked { ", marked for encoding" } else { "" }
                    ));
                }
                Err(err) => self.fail("Check", album, format!("{err:#}")),
            }
        }
        bar.finish_and_clear();
        for orphan in check::orphans(dest, &relatives) {
            self.ui.warn(format!("{}: no source album (delete it by hand if it is stale)", orphan.display()));
        }
        self.ui.info(format!(
            "check: {compared} albums compared, {differ} differ, {not_encoded} not encoded yet, {unfinished} unfinished"
        ));
        if differ > 0 && !fix {
            self.ui.info("run `korg check --fix` to update the destination");
        }
        if marked > 0 {
            self.ui
                .info(format!("{marked} albums marked: the next `korg run` or `korg encode` encodes what is missing"));
        }
    }

    fn encode(
        &self,
        source: &Path,
        dest: &Path,
        tracks: &[PathBuf],
        opts: &Options,
        encoder: Option<&Encoder>,
        counts: &mut Counts,
    ) -> BTreeSet<PathBuf> {
        let mut affected = BTreeSet::new();
        let albums = group_albums(tracks);
        let mut todo = Vec::new();
        for (album, members) in albums {
            let relative = album.strip_prefix(source).unwrap_or(album).to_path_buf();
            let state = album_state(source, dest, album);
            if state == AlbumState::Done {
                counts.skipped_albums += 1;
                self.ui.detail(format!("skip {} (destination folder exists)", rel_or_root(&relative)));
                continue;
            }
            // Tracks an earlier, unfinished run already put in place are kept.
            let size = members.len();
            let pending: Vec<&PathBuf> =
                members.into_iter().filter(|track| !target_for(source, dest, track).exists()).collect();
            if state == AlbumState::Incomplete {
                let verb = if opts.dry_run { "would resume" } else { "resume" };
                self.ui.info(format!(
                    "{verb} {} ({} of {size} tracks left from an unfinished run)",
                    rel_or_root(&relative),
                    pending.len()
                ));
            } else if opts.dry_run {
                self.ui.info(format!("would encode {} ({size} tracks)", rel_or_root(&relative)));
            }
            todo.push((relative, size, pending, state));
        }
        if counts.skipped_albums > 0 {
            self.ui.info(format!("{} albums skipped: destination folder exists", counts.skipped_albums));
        }
        let total: usize = todo.iter().map(|(_, _, pending, _)| pending.len()).sum();
        self.ui.event("plan", format!("Albums: {} · Tracks: {total}", todo.len()));
        if opts.dry_run {
            return affected;
        }
        let Some(encoder) = encoder else { return affected };
        let pool = match rayon::ThreadPoolBuilder::new().num_threads(opts.jobs).build() {
            Ok(pool) => pool,
            Err(err) => {
                self.fail("Encode", source, err);
                return affected;
            }
        };
        let bar = self.ui.bar(total as u64, "encode");
        for (relative, size, pending, state) in todo {
            if self.cancelled() {
                break;
            }
            let label = rel_or_root(&relative);
            self.ui.event("album", &label);
            bar.set_message(label.clone());
            let marker = dest.join(&relative).join(INCOMPLETE_MARKER);
            if state == AlbumState::Incomplete
                && let Err(err) = remove_leftovers(&dest.join(&relative))
            {
                self.fail("Encode", &dest.join(&relative), format!("remove temporary files: {err:#}"));
            }
            if let Err(err) = atomic_write(&marker, MARKER_TEXT.as_bytes()) {
                self.fail("Encode", &marker, format!("{err:#}"));
                bar.inc(pending.len() as u64);
                continue;
            }
            let mut complete = true;
            let flacs: Vec<&PathBuf> = pending.iter().copied().filter(|t| !is_mp3(t)).collect();
            for track in pending.iter().copied().filter(|t| is_mp3(t)) {
                if self.cancelled() {
                    complete = false;
                    break;
                }
                let target = target_for(source, dest, track);
                match fs::read(track).map_err(anyhow::Error::from).and_then(|data| atomic_write(&target, &data)) {
                    Ok(()) => counts.copied_mp3 += 1,
                    Err(err) => {
                        complete = false;
                        self.fail("Copy MP3", track, format!("{err:#}"));
                    }
                }
                bar.inc(1);
                self.ui.event("progress", format!("Copying {}/{total}", bar.position()));
            }
            let results: Vec<Option<Result<crate::encode::Encoded>>> = pool.install(|| {
                flacs
                    .par_iter()
                    .map(|track| {
                        if self.cancelled() {
                            return None;
                        }
                        let target = target_for(source, dest, track);
                        let result = encoder.encode(track, &target);
                        bar.inc(1);
                        self.ui.event("progress", format!("Encoding {}/{total}", bar.position()));
                        Some(result)
                    })
                    .collect()
            });
            for (track, result) in flacs.iter().zip(results) {
                match result {
                    Some(Ok(done)) => {
                        counts.encoded += 1;
                        if done.used_short_path {
                            self.ui.detail(format!("encoded via short path: {}", rel(source, track)));
                            affected.insert(relative.clone());
                        }
                        if let Some(warning) = done.warning {
                            self.ui.warn(warning);
                        }
                    }
                    // Ctrl+C reaches opusenc too: tracks it killed are unfinished, not broken.
                    Some(Err(_)) if self.cancelled() => complete = false,
                    Some(Err(err)) => {
                        complete = false;
                        self.fail("Encode", track, format!("{err:#}"));
                    }
                    None => complete = false,
                }
            }
            if complete {
                match fs::remove_file(&marker) {
                    Ok(()) => self.ui.ok(format!("{label} ({size} tracks)")),
                    Err(err) => self.fail("Encode", &marker, err),
                }
            } else if !self.cancelled() {
                self.ui.warn(format!("{label}: unfinished, the next run retries the missing tracks"));
            }
        }
        bar.finish_and_clear();
        self.ui.info(format!("encoded {}, copied {} MP3", counts.encoded, counts.copied_mp3));
        affected
    }

    /// Copies covers, sidecar lyrics and booklets next to the destination tracks.
    fn assets(&self, source: &Path, dest: &Path, dry_run: bool) {
        // Listed again on purpose: the covers step renames files and the lyrics step adds
        // new sidecars, and both must be picked up here.
        let files = match list_files(source) {
            Ok(files) => files,
            Err(err) => {
                self.fail("Copy", source, format!("{err:#}"));
                return;
            }
        };
        let (mut copied, mut unchanged) = (0, 0);
        for asset in files.iter().filter(|f| is_asset(f)) {
            if self.cancelled() {
                break;
            }
            let target = dest.join(asset.strip_prefix(source).unwrap_or(asset));
            let outcome = (|| -> Result<bool> {
                let data = fs::read(asset)?;
                if fs::read(&target).is_ok_and(|existing| existing == data) {
                    return Ok(false);
                }
                if !dry_run {
                    atomic_write(&target, &data)?;
                    remove_case_duplicates(&target, asset)?;
                }
                Ok(true)
            })();
            match outcome {
                Ok(true) => {
                    copied += 1;
                    self.ui.detail(format!("copy {}", rel(source, asset)));
                }
                Ok(false) => unchanged += 1,
                Err(err) => self.fail("Copy", asset, format!("{err:#}")),
            }
        }
        let verb = if dry_run { "to copy" } else { "copied" };
        self.ui.info(format!("assets: {copied} {verb}, {unchanged} up to date"));
    }

    fn gain(&self, source: &Path, dest: &Path, affected: &BTreeSet<PathBuf>, rsgain: Option<&Path>, opts: &Options) {
        let dry_run = opts.dry_run;
        let commands = gain::rsgain_commands(source, dest, opts.rescan_gain);
        if dry_run {
            for args in &commands {
                self.ui.info(format!("would run: rsgain {}", args.join(" ")));
            }
            return;
        }
        let Some(rsgain) = rsgain else { return };
        if !affected.is_empty() {
            self.ui.info("Temporarily shortening affected album paths");
            if let Err(err) = gain::shorten_for_replaygain(source, dest, affected, &self.journal) {
                self.fail("Shorten paths", source, format!("{err:#}"));
                return;
            }
        }
        // Both scans always run, even when the first fails, but Ctrl+C stops them.
        for (args, root) in commands.iter().zip([source, dest]) {
            if self.cancelled() {
                break;
            }
            self.ui.info(format!("rsgain {}", args.join(" ")));
            match self.ui.suspend(|| gain::run_scan(rsgain, args, self.ui.job.is_some(), || self.cancelled())) {
                Ok(()) => self.ui.ok(format!("ReplayGain done: {}", root.display())),
                // Ctrl+C reaches rsgain too: a scan it stopped is not a failure.
                Err(_) if self.cancelled() => {}
                Err(err) => self.fail("ReplayGain", root, format!("{err:#}")),
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LrcState {
    Missing,
    Untimed,
    Valid,
}

fn lrc_state(track: &Path) -> LrcState {
    match fs::read(track.with_extension("lrc")) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes)).into_owned();
            if lyrics::has_timestamps(&text) { LrcState::Valid } else { LrcState::Untimed }
        }
        Err(_) => LrcState::Missing,
    }
}

/// Written into a destination album before its first track and removed once every track is
/// in place. An album interrupted by Ctrl+C, a crash or a failed track keeps it, so the next
/// run finishes that album instead of skipping it.
pub const INCOMPLETE_MARKER: &str = ".korg-incomplete";
pub(crate) const MARKER_TEXT: &str =
    "This album was not fully encoded. The next `korg run` or `korg encode` finishes it.\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlbumState {
    /// Not encoded yet.
    New,
    /// Started by an earlier run that did not finish it.
    Incomplete,
    /// Already in the destination: skipped.
    Done,
}

pub(crate) fn album_state(source: &Path, dest: &Path, album: &Path) -> AlbumState {
    let target = dest.join(album.strip_prefix(source).unwrap_or(album));
    if target.join(INCOMPLETE_MARKER).is_file() {
        AlbumState::Incomplete
    } else if destination_exists(source, dest, album) {
        AlbumState::Done
    } else {
        AlbumState::New
    }
}

/// Deletes temporary files and folders (`.korg-*`) a killed run left in an unfinished album.
/// Safe because the library lock keeps any other korg out of this folder.
fn remove_leftovers(album: &Path) -> Result<()> {
    for entry in fs::read_dir(album)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(".korg-") || name == INCOMPLETE_MARKER {
            continue;
        }
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Deletes files next to `target` whose names differ from it only in letter case, such as a
/// `Cover.JPG` copied before the covers step renamed the source to `cover.jpg`. On a
/// case-insensitive file system those are the same file and stay, and so does a name that
/// the source folder of `asset` has too.
fn remove_case_duplicates(target: &Path, asset: &Path) -> Result<()> {
    let (Some(folder), Some(name), Some(origin)) = (target.parent(), target.file_name(), asset.parent()) else {
        return Ok(());
    };
    let lower = name.to_string_lossy().to_lowercase();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let other = entry.file_name();
        if other != name
            && other.to_string_lossy().to_lowercase() == lower
            && !origin.join(&other).exists()
            && !same_file::is_same_file(entry.path(), target).unwrap_or(true)
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Tracks grouped by the folder they sit in: korg's unit of an album.
fn group_albums(tracks: &[PathBuf]) -> BTreeMap<&Path, Vec<&PathBuf>> {
    let mut albums: BTreeMap<&Path, Vec<&PathBuf>> = BTreeMap::new();
    for track in tracks {
        if let Some(parent) = track.parent() {
            albums.entry(parent).or_default().push(track);
        }
    }
    albums
}

/// Where a source track ends up: FLAC becomes `.opus`, MP3 keeps its name.
pub(crate) fn target_for(source: &Path, dest: &Path, track: &Path) -> PathBuf {
    let target = dest.join(track.strip_prefix(source).unwrap_or(track));
    if is_mp3(track) { target } else { target.with_extension("opus") }
}

/// An album is skipped when its destination folder already exists. Tracks that sit directly in
/// the source root share the destination root, which always exists, so for them the
/// presence of encoded audio there is the signal instead.
fn destination_exists(source: &Path, dest: &Path, album: &Path) -> bool {
    let target = dest.join(album.strip_prefix(source).unwrap_or(album));
    if album != source {
        return target.is_dir();
    }
    fs::read_dir(&target).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().to_lowercase();
            name.ends_with(".opus") || name.ends_with(".mp3")
        })
    })
}

/// `korg fakes --mark-ok/--unmark`: marks every FLAC in each target (a track or a folder,
/// relative to the source or to the current folder) as real, or removes the mark.
pub fn mark_fakes(ui: &Ui, source: &Path, targets: &[PathBuf], real: bool, reviews_path: &Path) -> Result<()> {
    let source = resolve_path(source)?;
    let mut reviews = fakes::Reviews::load(reviews_path)?;
    for target in targets {
        let path = [source.join(target), resolve_path(target)?]
            .into_iter()
            .find(|p| p.exists())
            .with_context(|| format!("{} not found in {} or the current folder", target.display(), source.display()))?;
        let flacs: Vec<PathBuf> = if path.is_dir() {
            list_files(&path)?.into_iter().filter(|p| is_track(p) && !is_mp3(p)).collect()
        } else {
            vec![path.clone()]
        };
        if flacs.is_empty() {
            bail!("No FLAC files in {}", path.display());
        }
        let mut changed = 0;
        for flac in &flacs {
            match fakes::audio_md5(flac)? {
                Some(md5) => changed += usize::from(reviews.set(&md5, real, flac)),
                None => ui.warn(format!(
                    "{}: no audio checksum in the FLAC header, so it cannot be marked (re-encode it with flac to add one)",
                    rel(&source, flac)
                )),
            }
        }
        reviews.save(reviews_path)?;
        let what = if real { "newly marked as real" } else { "unmarked" };
        ui.ok(format!(
            "{}: {changed} of {} tracks {what}",
            rel_or_root(path.strip_prefix(&source).unwrap_or(&path)),
            flacs.len()
        ));
    }
    Ok(())
}

/// Every file below `root`, sorted, without hidden files and folders: those are never music
/// but can look like it (macOS `._01.flac` resource forks, old versions in Syncthing's
/// `.stversions`), and they include korg's own temporary files.
pub fn list_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let visible =
        |entry: &walkdir::DirEntry| entry.depth() == 0 || !entry.file_name().to_string_lossy().starts_with('.');
    for entry in WalkDir::new(root).sort_by_file_name().into_iter().filter_entry(visible) {
        let entry = entry?;
        if entry.file_type().is_file() {
            files.push(entry.into_path());
        }
    }
    Ok(files)
}

fn extension(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

pub fn is_track(path: &Path) -> bool {
    matches!(extension(path).as_str(), "flac" | "mp3")
}

pub(crate) fn is_mp3(path: &Path) -> bool {
    extension(path) == "mp3"
}

fn is_asset(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    name == "cover.jpg" || name == "booklet.pdf" || extension(path) == "lrc"
}

fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).display().to_string()
}

fn rel_or_root(relative: &Path) -> String {
    if relative.as_os_str().is_empty() { ".".to_string() } else { relative.display().to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_files() {
        assert!(is_track(Path::new("a/B.FLAC")));
        assert!(is_track(Path::new("a/b.mp3")));
        assert!(!is_track(Path::new("a/b.opus")));
        assert!(is_asset(Path::new("a/Cover.JPG")));
        assert!(is_asset(Path::new("a/Booklet.pdf")));
        assert!(is_asset(Path::new("a/song.LRC")));
        assert!(!is_asset(Path::new("a/front.jpg")));
    }

    #[test]
    fn root_level_albums_are_skipped_only_when_encoded_audio_exists() {
        let dir = tempfile::tempdir().unwrap();
        let (source, dest) = (dir.path().join("src"), dir.path().join("dst"));
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&dest).unwrap();
        assert!(!destination_exists(&source, &dest, &source));
        fs::write(dest.join("a.opus"), "x").unwrap();
        assert!(destination_exists(&source, &dest, &source));
        assert!(!destination_exists(&source, &dest, &source.join("album")));
        fs::create_dir_all(dest.join("album")).unwrap();
        assert!(destination_exists(&source, &dest, &source.join("album")));
    }

    #[test]
    fn unfinished_albums_are_not_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let (source, dest) = (dir.path().join("src"), dir.path().join("dst"));
        let album = source.join("album");
        fs::create_dir_all(dest.join("album")).unwrap();
        assert_eq!(album_state(&source, &dest, &album), AlbumState::Done);
        fs::write(dest.join("album").join(INCOMPLETE_MARKER), "").unwrap();
        assert_eq!(album_state(&source, &dest, &album), AlbumState::Incomplete);
        assert_eq!(album_state(&source, &dest, &source.join("other")), AlbumState::New);
        // Root-level tracks: the marker wins over encoded audio already in the destination root.
        fs::write(dest.join("a.opus"), "x").unwrap();
        assert_eq!(album_state(&source, &dest, &source), AlbumState::Done);
        fs::write(dest.join(INCOMPLETE_MARKER), "").unwrap();
        assert_eq!(album_state(&source, &dest, &source), AlbumState::Incomplete);
    }

    #[test]
    fn leftovers_of_a_killed_run_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let album = dir.path();
        fs::create_dir_all(album.join(".korg-AbC123")).unwrap();
        fs::write(album.join(".korg-AbC123/output.opus"), "x").unwrap();
        for name in [".korg-XyZ", INCOMPLETE_MARKER, "01.opus", ".hidden"] {
            fs::write(album.join(name), "x").unwrap();
        }
        remove_leftovers(album).unwrap();
        let mut left: Vec<_> = fs::read_dir(album).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, [".hidden", INCOMPLETE_MARKER, "01.opus"]);
    }

    #[test]
    fn hidden_files_and_folders_are_not_listed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".library");
        for path in ["a/01.flac", "a/._01.flac", ".stversions/a/01~20261201-101010.flac", "a/.korg-x/o.opus"] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x").unwrap();
        }
        assert_eq!(list_files(&root).unwrap(), vec![root.join("a/01.flac")]);
    }

    #[test]
    fn targets_keep_mp3_and_rename_flac() {
        let (source, dest) = (Path::new("/s"), Path::new("/d"));
        assert_eq!(target_for(source, dest, Path::new("/s/a/01.FLAC")), Path::new("/d/a/01.opus"));
        assert_eq!(target_for(source, dest, Path::new("/s/a/02.mp3")), Path::new("/d/a/02.mp3"));
    }
}
