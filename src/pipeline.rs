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
use crate::fsutil::{
    TEMP_PREFIX, atomic_write, copy_new, library_folder, lock_libraries, overlaps, regular_file, resolve_path,
    sync_asset,
};
use crate::gain;
use crate::lyrics::{self, LrcState, LyricsApi, MissCache, Status};
use crate::tools;
use crate::ui::Ui;

mod scan;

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
        if self.cancel.load(Ordering::SeqCst) {
            return true;
        }
        if self.ui.cancelled() {
            // Once a job has stopped a scan, never resume it with a partial file list.
            self.cancel.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }

    fn fail(&self, stage: &str, path: &Path, err: impl std::fmt::Display) {
        let message = format!("{stage}: {}: {err}", path.display());
        self.ui.error(&message);
        self.errors.lock().expect("errors lock").push(message);
    }

    pub fn run(&self, opts: &Options) -> Result<Outcome> {
        let steps = opts.steps;
        let source = resolve_path(&opts.source)?;
        let dest = if steps.uses_dest() { resolve_path(&opts.dest)? } else { opts.dest.clone() };
        if !source.is_dir() {
            bail!("Source folder does not exist: {}", source.display());
        }
        if steps.uses_dest() {
            if dest.try_exists()? && !dest.is_dir() {
                bail!("Expected a destination folder at {}", dest.display());
            }
            if overlaps(&source, &dest) {
                bail!("Source and destination must not overlap: {} / {}", source.display(), dest.display());
            }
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

        let Some(files) = list_files_until(&source, || self.cancelled())? else {
            return Ok(Outcome::Cancelled);
        };
        let tracks: Vec<PathBuf> = files.iter().filter(|p| is_track(p)).cloned().collect();
        if tracks.is_empty() {
            if steps.cd_quality {
                self.ui.event("cd_flacs", "0");
            }
            self.ui.info("No FLAC or MP3 files found.");
            if steps.check {
                self.report_orphans(&dest, &BTreeSet::new())?;
            }
            return Ok(if self.cancelled() { Outcome::Cancelled } else { Outcome::Clean });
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
            if let Err(err) = self.fakes(&source, &tracks, opts) {
                self.fail("Fakes", &source, format!("{err:#}"));
            }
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
            if !errors.is_empty() {
                atomic_write(&report, &serde_json::to_vec_pretty(&serde_json::json!({ "errors": errors }))?)?;
            } else if !self.cancelled() {
                let _ = fs::remove_file(&report);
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
                match lyrics::lrc_state(&track.with_extension("lrc")) {
                    Err(err) => self.fail("Lyrics", track, format!("{err:#}")),
                    Ok(LrcState::Valid) => existing += 1,
                    Ok(LrcState::Missing | LrcState::Untimed) => {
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

    fn check(&self, source: &Path, dest: &Path, tracks: &[PathBuf], opts: &Options) {
        let fix = opts.fix && !opts.dry_run;
        let albums = group_albums(tracks);
        let relatives: BTreeSet<PathBuf> =
            albums.keys().map(|album| album.strip_prefix(source).unwrap_or(album).to_path_buf()).collect();
        if let Err(err) = self.report_orphans(dest, &relatives) {
            self.fail("Check", dest, format!("{err:#}"));
            return;
        }
        let (mut compared, mut differ, mut not_encoded, mut unfinished, mut marked) = (0, 0, 0, 0, 0);
        let bar = self.ui.bar(albums.len() as u64, "check");
        for (album, members) in &albums {
            if self.cancelled() {
                break;
            }
            bar.inc(1);
            let relative = album.strip_prefix(source).unwrap_or(album);
            let label = rel_or_root(relative);
            match album_state(dest, relative) {
                Err(err) => {
                    self.fail("Check", album, format!("{err:#}"));
                    continue;
                }
                Ok(AlbumState::New) => {
                    not_encoded += 1;
                    self.ui.detail(format!("not encoded yet: {label}"));
                    continue;
                }
                Ok(AlbumState::Incomplete) => {
                    unfinished += 1;
                    self.ui.detail(format!("unfinished, the next run finishes it: {label}"));
                    continue;
                }
                Ok(AlbumState::Done) => {}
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
            if self.cancelled() {
                break;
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

    fn report_orphans(&self, dest: &Path, albums: &BTreeSet<PathBuf>) -> Result<()> {
        for orphan in check::orphans_until(dest, albums, || self.cancelled())? {
            if self.cancelled() {
                break;
            }
            self.ui.warn(format!("{}: no source album (left unchanged)", rel_or_root(&orphan)));
        }
        Ok(())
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
            if self.cancelled() {
                return affected;
            }
            let relative = album.strip_prefix(source).unwrap_or(album).to_path_buf();
            let state = match album_state(dest, &relative) {
                Ok(state) => state,
                Err(err) => {
                    self.fail("Encode", album, format!("{err:#}"));
                    continue;
                }
            };
            if state == AlbumState::Done {
                counts.skipped_albums += 1;
                self.ui.detail(format!("skip {} (already encoded)", rel_or_root(&relative)));
                continue;
            }
            // Tracks an earlier, unfinished run already put in place are kept.
            let size = members.len();
            let pending = match pending_tracks(source, dest, &relative, members) {
                Ok(pending) => pending,
                Err(err) => {
                    self.fail("Encode", album, format!("{err:#}"));
                    continue;
                }
            };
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
            self.ui.info(format!("{} albums skipped: already encoded", counts.skipped_albums));
        }
        let total: usize = todo.iter().map(|(_, _, pending, _)| pending.len()).sum();
        self.ui.event("plan", format!("Albums: {} · Tracks: {total}", todo.len()));
        if opts.dry_run || todo.is_empty() {
            return affected;
        }
        let Some(encoder) = encoder else { return affected };
        let max_tracks = todo.iter().map(|(_, _, pending, _)| pending.len()).max().unwrap_or(0).max(1);
        let pool = match rayon::ThreadPoolBuilder::new().num_threads(opts.jobs.min(max_tracks)).build() {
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
            // A long import can leave a gap between planning and writing this album.
            if let Err(err) = library_folder(dest, &relative) {
                self.fail("Encode", &dest.join(&relative), format!("{err:#}"));
                bar.inc(pending.len() as u64);
                continue;
            }
            let folder = dest.join(&relative);
            let marker = folder.join(INCOMPLETE_MARKER);
            if state == AlbumState::Incomplete
                && let Err(err) = remove_leftovers(&folder)
            {
                self.fail("Encode", &folder, format!("remove temporary files: {err:#}"));
                bar.inc(pending.len() as u64);
                continue;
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
                match copy_new(track, &target) {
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
                        let result = encoder.encode_cancellable(track, &target, || self.cancelled());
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
                    // A cancelled track can be retried on the next import.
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
        let files = match list_files_until(source, || self.cancelled()) {
            Ok(Some(files)) => files,
            Ok(None) => return,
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
            let outcome = (|| -> Result<bool> {
                let relative = asset.strip_prefix(source)?;
                library_folder(dest, relative.parent().context("missing asset folder")?)?;
                let target = dest.join(relative);
                let changed = sync_asset(asset, &target, dry_run)?;
                if changed && !dry_run && asset.file_name().is_some_and(|n| n.eq_ignore_ascii_case(cover::TARGET_NAME))
                {
                    remove_old_cover(&target, asset)?;
                }
                Ok(changed)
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
        for root in [source, dest] {
            if let Err(err) = gain::check_library(root, || self.cancelled()) {
                self.fail("ReplayGain", root, format!("{err:#}"));
                return;
            }
            if self.cancelled() {
                return;
            }
        }
        let commands = gain::rsgain_commands(source, dest, opts.rescan_gain);
        let display = |args: &[std::ffi::OsString]| args.join(std::ffi::OsStr::new(" ")).to_string_lossy().into_owned();
        if opts.dry_run {
            for args in &commands {
                self.ui.info(format!("would run: rsgain {}", display(args)));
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
            self.ui.info(format!("rsgain {}", display(args)));
            match self.ui.suspend(|| gain::run_scan(rsgain, args, self.ui.job.is_some(), || self.cancelled())) {
                Ok(()) => self.ui.ok(format!("ReplayGain done: {}", root.display())),
                // Ctrl+C reaches rsgain too: a scan it stopped is not a failure.
                Err(_) if self.cancelled() => {}
                Err(err) => self.fail("ReplayGain", root, format!("{err:#}")),
            }
        }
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

fn album_state(dest: &Path, relative: &Path) -> Result<AlbumState> {
    if !library_folder(dest, relative)? {
        return Ok(AlbumState::New);
    }
    let target = dest.join(relative);
    if regular_file(&target.join(INCOMPLETE_MARKER))? {
        return Ok(AlbumState::Incomplete);
    }
    // A previous run with --skip encode may have copied only the cover and lyrics.
    for entry in fs::read_dir(&target).with_context(|| format!("read {}", target.display()))? {
        let entry = entry?;
        if entry.file_type()?.is_file() && check::is_encoded_audio(&entry.path()) {
            return Ok(AlbumState::Done);
        }
    }
    Ok(AlbumState::New)
}

/// Only remove known work files. Older encoders used the broader ".korg-" prefix,
/// which can also match unrelated files and folders in a library.
fn remove_leftovers(album: &Path) -> Result<()> {
    for entry in fs::read_dir(album)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(suffix) = name.strip_prefix(TEMP_PREFIX).or_else(|| name.strip_prefix(".korg-")) else {
            continue;
        };
        let (id, ext) = suffix.split_once('.').unwrap_or((suffix, ""));
        if id.len() != 6 || !id.bytes().all(|c| c.is_ascii_alphanumeric()) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_file() && name.starts_with(TEMP_PREFIX) && matches!(ext, "" | "opus" | "mp3") {
            fs::remove_file(entry.path())?;
        } else if kind.is_dir() && ext.is_empty() {
            let files = fs::read_dir(entry.path())?.collect::<std::io::Result<Vec<_>>>()?;
            if files.iter().all(|file| {
                file.file_type().is_ok_and(|kind| kind.is_file())
                    && matches!(file.file_name().to_str(), Some("input.flac" | "output.opus" | "ready.opus"))
            }) && (!files.is_empty() || name.starts_with(TEMP_PREFIX))
            {
                for file in files {
                    fs::remove_file(file.path())?;
                }
                fs::remove_dir(entry.path())?;
            }
        }
    }
    Ok(())
}

/// Only normalized covers can leave an obsolete spelling. Keep destination
/// lyrics and booklets until the user explicitly reviews them.
fn remove_old_cover(target: &Path, asset: &Path) -> Result<()> {
    let (Some(folder), Some(name), Some(origin)) = (target.parent(), target.file_name(), asset.parent()) else {
        return Ok(());
    };
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let other = entry.file_name();
        if other != name
            && other.eq_ignore_ascii_case(cover::TARGET_NAME)
            && entry.file_type()?.is_file()
            && !regular_file(&origin.join(&other))?
            && !same_file::is_same_file(entry.path(), target)?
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

fn pending_tracks<'a>(
    source: &Path,
    dest: &Path,
    relative: &Path,
    tracks: Vec<&'a PathBuf>,
) -> Result<Vec<&'a PathBuf>> {
    let mut pending = Vec::new();
    let mut targets = BTreeSet::new();
    for track in tracks {
        let target = target_for(source, dest, track);
        if !targets.insert(target.clone()) {
            bail!("Multiple sources for {}", target.display());
        }
        if !regular_file(&target)? {
            pending.push(track);
        }
    }
    // On a case-insensitive disk, two different source names can resolve to one
    // existing file. Never clear the marker until each track has its own output.
    if targets.len() > pending.len() + 1 {
        for track in &pending {
            targets.remove(&target_for(source, dest, track));
        }
        check::unmatched_outputs(&dest.join(relative), targets)?;
    }
    Ok(pending)
}

/// `korg fakes --mark-ok/--unmark`: marks every FLAC in each target (a track or a folder,
/// relative to the source or to the current folder) as real, or removes the mark.
pub fn mark_fakes(ui: &Ui, source: &Path, targets: &[PathBuf], real: bool, reviews_path: &Path) -> Result<()> {
    update_marks(ui, source, targets, real, reviews_path, false).map(|_| ())
}

pub(crate) fn update_marks(
    ui: &Ui,
    source: &Path,
    targets: &[PathBuf],
    real: bool,
    reviews_path: &Path,
    dry_run: bool,
) -> Result<Outcome> {
    let source = resolve_path(source)?;
    let _lock = if dry_run { None } else { Some(crate::fsutil::lock_state(reviews_path)?) };
    let mut reviews = fakes::Reviews::load(reviews_path)?;
    let mut updates = Vec::new();
    for target in targets {
        let mut path = source.join(target);
        if !path.try_exists()? {
            path = resolve_path(target)?;
            if !path.try_exists()? {
                bail!("{} not found in {} or the current folder", target.display(), source.display());
            }
        }
        let flacs: Vec<PathBuf> = if path.is_dir() {
            let Some(files) = list_files_until(&path, || ui.cancelled())? else {
                return Ok(Outcome::Cancelled);
            };
            files.into_iter().filter(|p| is_track(p) && !is_mp3(p)).collect()
        } else {
            vec![path.clone()]
        };
        if flacs.is_empty() {
            bail!("No FLAC files in {}", path.display());
        }
        let mut changed = 0;
        for flac in &flacs {
            if ui.cancelled() {
                return Ok(Outcome::Cancelled);
            }
            match fakes::audio_md5(flac)? {
                Some(md5) => changed += usize::from(reviews.set(&md5, real, flac)),
                None => ui.warn(format!(
                    "{}: no audio checksum in the FLAC header, so it cannot be marked (re-encode it with flac to add one)",
                    rel(&source, flac)
                )),
            }
        }
        updates.push((rel_or_root(path.strip_prefix(&source).unwrap_or(&path)), changed, flacs.len()));
    }
    // Validate the entire list before publishing any changes.
    if ui.cancelled() {
        return Ok(Outcome::Cancelled);
    }
    if !dry_run && updates.iter().any(|(_, changed, _)| *changed > 0) {
        reviews.save(reviews_path)?;
    }
    for (label, changed, count) in updates {
        let what = if real { "newly marked as real" } else { "unmarked" };
        if dry_run {
            ui.info(format!("{label}: {changed} of {count} tracks would be {what}"));
        } else {
            ui.ok(format!("{label}: {changed} of {count} tracks {what}"));
        }
    }
    Ok(Outcome::Clean)
}

/// Every file below `root`, sorted, without hidden files and folders: those are never music
/// but can look like it (macOS `._01.flac` resource forks, old versions in Syncthing's
/// `.stversions`), and they include korg's own temporary files.
pub fn list_files(root: &Path) -> Result<Vec<PathBuf>> {
    list_files_until(root, || false)?.context("File scan cancelled")
}

/// A partial walk must never be treated as evidence that a source file was deleted.
pub(crate) fn list_files_until(root: &Path, cancelled: impl Fn() -> bool) -> Result<Option<Vec<PathBuf>>> {
    let mut files = Vec::new();
    let visible =
        |entry: &walkdir::DirEntry| entry.depth() == 0 || !entry.file_name().to_string_lossy().starts_with('.');
    for (i, entry) in WalkDir::new(root).sort_by_file_name().into_iter().filter_entry(visible).enumerate() {
        if i % 128 == 0 && cancelled() {
            return Ok(None);
        }
        let entry = entry?;
        if entry.file_type().is_file() {
            files.push(entry.into_path());
        }
    }
    Ok((!cancelled()).then_some(files))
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
    fn only_albums_with_encoded_audio_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path();
        for relative in [Path::new(""), Path::new("artist/album")] {
            let folder = dest.join(relative);
            assert_eq!(album_state(dest, relative).unwrap(), AlbumState::New);
            fs::create_dir_all(folder.join("folder.mp3")).unwrap();
            fs::write(folder.join("cover.jpg"), "x").unwrap();
            fs::write(folder.join("._01.opus"), "x").unwrap();
            assert_eq!(album_state(dest, relative).unwrap(), AlbumState::New);
            fs::write(folder.join("a.opus"), "x").unwrap();
            assert_eq!(album_state(dest, relative).unwrap(), AlbumState::Done);
        }
    }

    #[test]
    fn unfinished_albums_are_not_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path();
        for relative in [Path::new(""), Path::new("album")] {
            let folder = dest.join(relative);
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("a.opus"), "x").unwrap();
            fs::write(folder.join(INCOMPLETE_MARKER), "").unwrap();
            assert_eq!(album_state(dest, relative).unwrap(), AlbumState::Incomplete);
        }
    }

    #[test]
    fn leftovers_of_a_killed_run_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let album = dir.path();
        fs::create_dir_all(album.join(".korg-AbC123")).unwrap();
        fs::write(album.join(".korg-AbC123/output.opus"), "x").unwrap();
        fs::create_dir(album.join(".korg-backup")).unwrap();
        fs::write(album.join(".korg-backup/keep.flac"), "keep").unwrap();
        for name in
            [".korg-tmp-XyZ123", ".korg-tmp-XyZ345.opus", ".korg-notes", INCOMPLETE_MARKER, "01.opus", ".hidden"]
        {
            fs::write(album.join(name), "x").unwrap();
        }
        remove_leftovers(album).unwrap();
        let mut left: Vec<_> = fs::read_dir(album).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, [".hidden", ".korg-backup", INCOMPLETE_MARKER, ".korg-notes", "01.opus"]);
        assert_eq!(fs::read(album.join(".korg-backup/keep.flac")).unwrap(), b"keep");
    }

    #[test]
    fn a_cancelled_review_batch_never_publishes_any_marks() {
        let dir = tempfile::tempdir().unwrap();
        let ui = Ui::with_job(false, Some(dir.path())).unwrap();
        let status: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("status.json")).unwrap()).unwrap();
        fs::write(dir.path().join("cancel"), status["id"].as_str().unwrap()).unwrap();
        let marks = dir.path().join("fakes-ok.json");
        let outcome = update_marks(&ui, dir.path(), &[PathBuf::from(".")], true, &marks, false).unwrap();
        assert_eq!(outcome, Outcome::Cancelled);
        assert!(!marks.exists());
    }

    #[test]
    fn cancelled_walk_does_not_expose_a_partial_library() {
        let dir = tempfile::tempdir().unwrap();
        let first = std::cell::Cell::new(true);
        for i in 0..150 {
            fs::write(dir.path().join(format!("{i}.mp3")), "audio").unwrap();
        }
        assert!(list_files_until(dir.path(), || !first.replace(false)).unwrap().is_none());
        assert_eq!(list_files(dir.path()).unwrap().len(), 150);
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
