//! Step 2: synchronized lyrics from LRCLIB, stored as `.lrc` sidecars.
//!
//! Only lyrics with timestamps are kept. A record counts as a match when title and artist
//! agree (ignoring case, punctuation and Unicode variants; for the artist the first credited
//! name is enough, so "A feat. B" matches "A") and its duration is within two seconds of the
//! file. The album is only a tie-breaker, so a single released on a
//! compilation still finds its lyrics.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

use crate::audio::TrackInfo;
use crate::fsutil::{atomic_write, regular_file, stage};

pub const MAX_DURATION_DIFF: f64 = 2.0;

fn timestamp() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[\d+:\d{2}(?:[.:]\d{1,3})?\]").expect("valid regex"))
}

pub fn has_timestamps(text: &str) -> bool {
    timestamp().is_match(text)
}

/// NFKC + case folding, keeping only letters and digits.
pub fn normalize(value: &str) -> String {
    let folded = caseless::default_case_fold_str(&value.nfkc().collect::<String>());
    folded
        .chars()
        .filter(|c| matches!(c.general_category_group(), GeneralCategoryGroup::Letter | GeneralCategoryGroup::Number))
        .collect()
}

/// Access to the LRCLIB endpoints the pipeline uses; a trait so tests can fake it.
pub trait LyricsApi: Sync {
    /// `GET /api/get`; `None` on 404.
    fn get(&self, track: &TrackInfo) -> Result<Option<Value>>;
    /// `GET /api/search` by title and artist only; `None` on 404.
    fn search(&self, track: &TrackInfo) -> Result<Option<Value>>;
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Status {
    Existing,
    Downloaded,
    NotFound,
    /// Not looked up: LRCLIB had nothing for this track a short while ago.
    RecentlyNotFound,
}

/// Tracks LRCLIB had no synced lyrics for, with the time of the last lookup, so the next
/// runs do not ask again for every such track. An entry expires after `max_age`, and the
/// track is looked up again then, in case lyrics were added meanwhile.
///
/// Keyed by the tags and the duration, not the path: moving an album keeps its entries,
/// retagging a track drops them.
pub struct MissCache {
    entries: BTreeMap<String, u64>,
    changed: BTreeSet<String>,
    max_age: u64,
    now: u64,
}

impl MissCache {
    pub fn new(max_age: Duration, now: SystemTime) -> Self {
        let now = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        Self { entries: BTreeMap::new(), changed: BTreeSet::new(), max_age: max_age.as_secs(), now }
    }

    /// Loads the cache from `path`. A missing or unreadable file is an empty cache: losing it
    /// only costs extra lookups.
    pub fn load(path: &Path, max_age: Duration) -> Self {
        let mut cache = Self::new(max_age, SystemTime::now());
        if let Ok(entries) = std::fs::read(path)
            .map_err(anyhow::Error::from)
            .and_then(|data| serde_json::from_slice::<BTreeMap<String, u64>>(&data).map_err(anyhow::Error::from))
        {
            cache.entries = entries;
        }
        cache
    }

    /// Writes the entries that have not expired yet. With a zero `max_age` (look everything up
    /// this time) nothing is dropped, so one such run does not wipe the cache.
    pub fn save(&self, path: &Path) -> Result<()> {
        let keep = |at| self.max_age == 0 || self.fresh(at);
        if self.changed.is_empty() && self.entries.values().all(|&at| keep(at)) {
            return Ok(());
        }
        // A second library may have completed lookups while we waited for LRCLIB.
        let _lock = crate::fsutil::lock_state(path)?;
        let mut live = Self::load(path, Duration::from_secs(self.max_age)).entries;
        for key in &self.changed {
            if let Some(&at) = self.entries.get(key) {
                live.insert(key.clone(), at);
            } else {
                live.remove(key);
            }
        }
        live.retain(|_, at| keep(*at));
        atomic_write(path, &serde_json::to_vec_pretty(&live)?)
    }

    fn key(track: &TrackInfo) -> String {
        format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}",
            normalize(&track.artist),
            normalize(&track.title),
            normalize(&track.album),
            track.length.round() as i64
        )
    }

    fn fresh(&self, at: u64) -> bool {
        self.max_age > 0 && self.now.saturating_sub(at) < self.max_age
    }

    pub fn recent(&self, track: &TrackInfo) -> bool {
        self.entries.get(&Self::key(track)).is_some_and(|at| self.fresh(*at))
    }

    pub fn record(&mut self, track: &TrackInfo) {
        let key = Self::key(track);
        self.changed.insert(key.clone());
        self.entries.insert(key, self.now);
    }

    pub fn forget(&mut self, track: &TrackInfo) {
        let key = Self::key(track);
        if self.entries.remove(&key).is_some() {
            self.changed.insert(key);
        }
    }
}

/// Where the cache of LRCLIB misses lives.
pub fn miss_cache_path() -> PathBuf {
    crate::fsutil::state_file("lyrics-misses.json")
}

#[derive(Debug)]
pub struct LyricsResult {
    pub status: Status,
    /// An old sidecar without timestamps was deleted before the lookup.
    pub removed_untimed: bool,
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn field<'a>(item: &'a Value, key: &str) -> &'a str {
    item.get(key).and_then(Value::as_str).unwrap_or("")
}

fn matches(item: &Value, track: &TrackInfo, require_album: bool) -> bool {
    if !item.is_object() {
        return false;
    }
    let Some(duration) = item.get("duration").and_then(number) else {
        return false;
    };
    if !duration.is_finite() || duration <= 0.0 {
        return false;
    }
    let synced = field(item, "syncedLyrics");
    normalize(field(item, "trackName")) == normalize(&track.title)
        && same_artist(field(item, "artistName"), &track.artist)
        && (!require_album || normalize(field(item, "albumName")) == normalize(&track.album))
        && (duration - track.length).abs() <= MAX_DURATION_DIFF
        && has_timestamps(synced)
}

/// Picks the best synced lyrics for `track`, or `None`.
pub(crate) fn find_record(track: &TrackInfo, api: &dyn LyricsApi) -> Result<Option<String>> {
    let exact = api.get(track)?;
    if let Some(record) = exact.filter(|r| matches(r, track, true)) {
        return Ok(Some(field(&record, "syncedLyrics").to_string()));
    }
    if let Some(found) = best_of(&api.search(track)?, track) {
        return Ok(Some(found));
    }
    // LRCLIB often lists only the main artist of "A feat. B": search for that one too.
    let primary = primary_artist(&track.artist);
    if primary.len() < track.artist.len() {
        let narrowed = TrackInfo { artist: primary.to_string(), ..track.clone() };
        return Ok(best_of(&api.search(&narrowed)?, track));
    }
    Ok(None)
}

/// Separators between credited artists, compared in ASCII lower case.
const ARTIST_SEPARATORS: [&str; 11] =
    [" feat. ", " feat ", " ft. ", " ft ", " featuring ", " with ", " & ", ", ", " x ", "/", "; "];

/// The first credited artist: "A feat. B", "A & B" and "A, B" all give "A".
fn primary_artist(artist: &str) -> &str {
    // ASCII lower case keeps byte offsets, so they are valid in `artist` too.
    let lower = artist.to_ascii_lowercase();
    let end = ARTIST_SEPARATORS.iter().filter_map(|sep| lower.find(sep)).min().unwrap_or(artist.len());
    let primary = artist[..end].trim();
    if primary.is_empty() { artist } else { primary }
}

/// Same artist: the whole credit matches, or at least the first credited artist does.
fn same_artist(record: &str, track: &str) -> bool {
    normalize(record) == normalize(track) || normalize(primary_artist(record)) == normalize(primary_artist(track))
}

/// The best matching record of a search answer.
fn best_of(records: &Option<Value>, track: &TrackInfo) -> Option<String> {
    let candidates: Vec<&Value> = match records {
        Some(Value::Array(items)) => items.iter().filter(|item| matches(item, track, false)).collect(),
        _ => Vec::new(),
    };
    let album = normalize(&track.album);
    // Closest duration wins; the original album only breaks ties. `min_by` keeps the first
    // of equal candidates, which preserves LRCLIB's own ordering.
    let best = candidates.into_iter().min_by(|a, b| {
        let key = |item: &Value| {
            let diff = (item.get("duration").and_then(number).unwrap_or(0.0) - track.length).abs();
            (diff, normalize(field(item, "albumName")) != album)
        };
        let (da, aa) = key(a);
        let (db, ab) = key(b);
        da.total_cmp(&db).then(aa.cmp(&ab))
    });
    best.map(|item| field(item, "syncedLyrics").to_string())
}

/// Marks an error that came from talking to LRCLIB rather than from the local track, so the
/// caller can stop after several in a row (no network) instead of trying every track.
#[derive(Debug)]
pub struct ServiceError;

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("lookup failed")
    }
}

pub fn is_service_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ServiceError>().is_some()
}

pub(crate) enum LrcState {
    Missing,
    Untimed,
    Valid,
}

pub(crate) fn lrc_state(sidecar: &Path) -> Result<LrcState> {
    if !regular_file(sidecar)? {
        return Ok(LrcState::Missing);
    }
    let bytes = std::fs::read(sidecar).with_context(|| format!("read {}", sidecar.display()))?;
    let text = std::str::from_utf8(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes))
        .with_context(|| format!("{} is not valid UTF-8", sidecar.display()))?;
    Ok(if has_timestamps(text) { LrcState::Valid } else { LrcState::Untimed })
}

pub(crate) fn save_new(sidecar: &Path, text: &str) -> Result<()> {
    let staged = stage(sidecar, format!("{}\n", text.trim()).as_bytes())?;
    staged.persist_noclobber(sidecar).map_err(|e| e.error).with_context(|| format!("save {}", sidecar.display()))?;
    Ok(())
}

/// Looks up lyrics for one track and writes the `.lrc` sidecar next to it. Tracks `misses`
/// lists as recently not found are not looked up; new misses are added to it.
pub fn fetch_lyrics(
    path: &Path,
    load_info: &dyn Fn(&Path) -> Result<TrackInfo>,
    api: &dyn LyricsApi,
    misses: &mut MissCache,
) -> Result<LyricsResult> {
    let sidecar = path.with_extension("lrc");
    let removed_untimed = match lrc_state(&sidecar)? {
        LrcState::Valid => return Ok(LyricsResult { status: Status::Existing, removed_untimed: false }),
        LrcState::Missing => false,
        LrcState::Untimed => {
            std::fs::remove_file(&sidecar)?;
            true
        }
    };
    let track = load_info(path)?;
    if track.title.is_empty() || track.artist.is_empty() || track.album.is_empty() {
        bail!("Missing title/artist/album: {}", path.display());
    }
    if misses.recent(&track) {
        return Ok(LyricsResult { status: Status::RecentlyNotFound, removed_untimed });
    }
    let status = match find_record(&track, api).context(ServiceError)? {
        Some(lyrics) => {
            save_new(&sidecar, &lyrics)?;
            misses.forget(&track);
            Status::Downloaded
        }
        None => {
            misses.record(&track);
            Status::NotFound
        }
    };
    Ok(LyricsResult { status, removed_untimed })
}

/// Blocking LRCLIB client with the retry policy of the original pipeline.
pub struct Lrclib {
    agent: ureq::Agent,
    base: String,
    backoff: Duration,
    timeout: Duration,
}

/// Per-request limit. LRCLIB sometimes hangs on a lookup; waiting longer rarely helps.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(8);

impl Lrclib {
    pub fn new(timeout: Duration) -> Self {
        Self::with_base("https://lrclib.net/api", Duration::from_secs(1), timeout)
    }

    pub fn with_base(base: &str, backoff: Duration, timeout: Duration) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .user_agent(concat!("korg/", env!("CARGO_PKG_VERSION"), " (https://github.com/archhaze24/korg)"))
            .build()
            .into();
        Self { agent, base: base.trim_end_matches('/').to_string(), backoff, timeout }
    }

    /// Up to three attempts. 404 means "no record"; 429, 5xx and connection errors are retried
    /// with 1 s then 2 s pauses; any other client error fails at once. A timeout fails at
    /// once too (also while reading the body): a hung server will not recover in a second,
    /// and the next run looks the track up again.
    fn request(&self, endpoint: &str, params: &[(&str, String)]) -> Result<Option<Value>> {
        let url = format!("{}/{endpoint}", self.base);
        for attempt in 0..3u32 {
            let mut req = self.agent.get(&url).header("Accept", "application/json");
            for (key, value) in params {
                req = req.query(*key, value);
            }
            match req.call() {
                Ok(mut response) => {
                    let status = response.status().as_u16();
                    if status == 404 {
                        return Ok(None);
                    }
                    if (200..300).contains(&status) {
                        return match response.body_mut().read_json() {
                            Ok(value) => Ok(Some(value)),
                            Err(ureq::Error::Timeout(_)) => Err(self.timed_out(endpoint)),
                            Err(e) => Err(anyhow!("LRCLIB {endpoint}: bad response: {e}")),
                        };
                    }
                    if status != 429 && status < 500 {
                        bail!("LRCLIB {endpoint}: HTTP {status}");
                    }
                    if attempt == 2 {
                        bail!("LRCLIB {endpoint}: HTTP {status}");
                    }
                }
                Err(ureq::Error::Timeout(_)) => return Err(self.timed_out(endpoint)),
                Err(err) => {
                    if attempt == 2 {
                        return Err(anyhow!("LRCLIB {endpoint}: {err}"));
                    }
                }
            }
            std::thread::sleep(self.backoff * 2u32.pow(attempt));
        }
        unreachable!("the third attempt always returns")
    }
}

impl Lrclib {
    fn timed_out(&self, endpoint: &str) -> anyhow::Error {
        anyhow!("LRCLIB {endpoint}: no answer in {}s", self.timeout.as_secs())
    }
}

impl LyricsApi for Lrclib {
    fn get(&self, track: &TrackInfo) -> Result<Option<Value>> {
        self.request(
            "get",
            &[
                ("track_name", track.title.clone()),
                ("artist_name", track.artist.clone()),
                ("album_name", track.album.clone()),
                // Python-style rounding: halves go to the even number.
                ("duration", format!("{}", track.length.round_ties_even() as i64)),
            ],
        )
    }

    fn search(&self, track: &TrackInfo) -> Result<Option<Value>> {
        self.request("search", &[("track_name", track.title.clone()), ("artist_name", track.artist.clone())])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    struct Fake {
        get: Option<Value>,
        search: Option<Value>,
        calls: Mutex<Vec<&'static str>>,
    }

    impl Fake {
        fn new(get: Option<Value>, search: Option<Value>) -> Self {
            Self { get, search, calls: Mutex::new(Vec::new()) }
        }
    }

    impl LyricsApi for Fake {
        fn get(&self, _: &TrackInfo) -> Result<Option<Value>> {
            self.calls.lock().unwrap().push("get");
            Ok(self.get.clone())
        }
        fn search(&self, _: &TrackInfo) -> Result<Option<Value>> {
            self.calls.lock().unwrap().push("search");
            Ok(self.search.clone())
        }
    }

    fn info(album: &str) -> TrackInfo {
        TrackInfo { title: "Song".into(), artist: "Artist".into(), album: album.into(), length: 200.0 }
    }

    fn record(extra: Value) -> Value {
        let mut base = json!({"trackName": "Song", "artistName": "Artist", "albumName": "Album",
            "duration": 200, "syncedLyrics": "[00:10.00] test"});
        base.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        base
    }

    fn run(path: &Path, track: TrackInfo, api: &dyn LyricsApi) -> Result<LyricsResult> {
        fetch_lyrics(path, &move |_| Ok(track.clone()), api, &mut MissCache::new(Duration::ZERO, SystemTime::now()))
    }

    #[test]
    fn recent_misses_are_not_looked_up_again_until_they_expire() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Song.flac");
        let day = Duration::from_secs(86_400);
        let start = SystemTime::now();
        let load = |_: &Path| Ok(info("Album"));
        let mut misses = MissCache::new(7 * day, start);
        let empty = Fake::new(None, Some(json!([])));
        assert_eq!(fetch_lyrics(&path, &load, &empty, &mut misses).unwrap().status, Status::NotFound);
        let silent = Fake::new(None, None);
        assert_eq!(fetch_lyrics(&path, &load, &silent, &mut misses).unwrap().status, Status::RecentlyNotFound);
        assert!(silent.calls.lock().unwrap().is_empty());

        // Saved and loaded again: still known.
        let file = dir.path().join("state/misses.json");
        misses.save(&file).unwrap();
        assert!(MissCache::load(&file, 7 * day).recent(&info("Album")));
        // Other tags: a different track.
        assert!(!misses.recent(&info("Other album")));

        // Eight days later the entry has expired: looked up again, and found this time.
        let mut later = MissCache::load(&file, 7 * day);
        later.now += 8 * 86_400;
        let found = Fake::new(Some(record(json!({}))), None);
        assert_eq!(fetch_lyrics(&path, &load, &found, &mut later).unwrap().status, Status::Downloaded);
        assert!(!later.entries.contains_key(&MissCache::key(&info("Album"))));
        later.save(&file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), "{}");
    }

    #[test]
    fn primary_artist_is_the_first_credit() {
        assert_eq!(primary_artist("Artist feat. Guest"), "Artist");
        assert_eq!(primary_artist("Artist FT. Guest"), "Artist");
        assert_eq!(primary_artist("Ä & Ö"), "Ä");
        assert_eq!(primary_artist("Tyler, The Creator"), "Tyler");
        assert_eq!(primary_artist("Solo"), "Solo");
        assert_eq!(primary_artist("THE KID LAROI/JUSTIN BIEBER"), "THE KID LAROI");
        assert!(same_artist("AC/DC", "AC/DC"));
        assert_eq!(primary_artist(", odd"), ", odd");
        assert!(same_artist("Artist", "Artist feat. Guest"));
        assert!(same_artist("ARTIST & Other", "Artist feat. Guest"));
        assert!(!same_artist("Other", "Artist feat. Guest"));
    }

    /// Answers a search only for the artist it knows.
    struct ByArtist(&'static str, Value, Mutex<Vec<String>>);

    impl LyricsApi for ByArtist {
        fn get(&self, _: &TrackInfo) -> Result<Option<Value>> {
            Ok(None)
        }
        fn search(&self, track: &TrackInfo) -> Result<Option<Value>> {
            self.2.lock().unwrap().push(track.artist.clone());
            Ok(Some(if track.artist == self.0 { self.1.clone() } else { json!([]) }))
        }
    }

    #[test]
    fn featured_artists_fall_back_to_the_main_artist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Song.flac");
        let mut track = info("Album");
        track.artist = "Artist feat. Guest".into();
        let api = ByArtist("Artist", json!([record(json!({}))]), Mutex::new(Vec::new()));
        assert_eq!(run(&path, track.clone(), &api).unwrap().status, Status::Downloaded);
        assert_eq!(api.2.lock().unwrap().as_slice(), ["Artist feat. Guest", "Artist"]);

        // A single artist is searched once.
        std::fs::remove_file(path.with_extension("lrc")).unwrap();
        let api = ByArtist("Nobody", json!([]), Mutex::new(Vec::new()));
        assert_eq!(run(&path, info("Album"), &api).unwrap().status, Status::NotFound);
        assert_eq!(api.2.lock().unwrap().len(), 1);
    }

    #[test]
    fn overlapping_lookups_keep_new_misses_and_do_not_restore_forgotten_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("misses.json");
        let load = || MissCache::load(&path, Duration::from_secs(86_400));
        let mut initial = load();
        initial.save(&path).unwrap();
        assert!(!path.exists());
        initial.record(&info("old"));
        initial.save(&path).unwrap();
        let (mut first, mut second) = (load(), load());
        first.record(&info("one"));
        first.forget(&info("old"));
        second.record(&info("two"));
        first.save(&path).unwrap();
        second.save(&path).unwrap();
        let merged = load();
        assert!(merged.recent(&info("one")) && merged.recent(&info("two")));
        assert!(!merged.recent(&info("old")));
    }

    #[test]
    fn zero_max_age_disables_the_cache() {
        let mut misses = MissCache::new(Duration::ZERO, SystemTime::now());
        misses.record(&info("Album"));
        assert!(!misses.recent(&info("Album")));
        // ...but keeps what it knows for the runs with a normal limit.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("misses.json");
        misses.save(&file).unwrap();
        assert!(MissCache::load(&file, Duration::from_secs(86_400)).recent(&info("Album")));
    }

    #[test]
    fn plain_text_and_wrong_duration_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("01. Song.flac");
        std::fs::write(path.with_extension("lrc"), "Unsynchronized text").unwrap();
        let plain = record(json!({"syncedLyrics": null, "plainLyrics": "plain"}));
        let api = Fake::new(Some(plain), Some(json!([])));
        let result = run(&path, info("Album"), &api).unwrap();
        assert_eq!(result.status, Status::NotFound);
        assert!(result.removed_untimed);
        assert!(!path.with_extension("lrc").exists());

        let far = record(json!({"duration": 230}));
        let api = Fake::new(Some(far), Some(json!([])));
        assert_eq!(run(&path, info("Album"), &api).unwrap().status, Status::NotFound);
        assert!(!path.with_extension("lrc").exists());
    }

    #[test]
    fn exact_match_is_written_and_then_reused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("01. Song.flac");
        std::fs::write(path.with_extension("lrc"), "Unsynchronized text").unwrap();
        let api = Fake::new(Some(record(json!({}))), None);
        assert_eq!(run(&path, info("Album"), &api).unwrap().status, Status::Downloaded);
        assert_eq!(api.calls.lock().unwrap().as_slice(), ["get"]);
        assert_eq!(std::fs::read_to_string(path.with_extension("lrc")).unwrap(), "[00:10.00] test\n");

        let again = Fake::new(None, None);
        assert_eq!(run(&path, info("Album"), &again).unwrap().status, Status::Existing);
        assert!(again.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn search_accepts_other_album_but_checks_artist_and_duration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Song.flac");
        let good = record(json!({"albumName": "Original album", "syncedLyrics": "[00:10.00] Correct lyrics"}));
        let candidates = json!([
            record(json!({"artistName": "Other artist"})),
            record(json!({"duration": 210})),
            record(json!({"duration": 201, "syncedLyrics": "[00:10.00] Less close"})),
            good,
        ]);
        let api = Fake::new(None, Some(candidates));
        assert_eq!(run(&path, info("Compilation"), &api).unwrap().status, Status::Downloaded);
        assert_eq!(api.calls.lock().unwrap().as_slice(), ["get", "search"]);
        assert_eq!(std::fs::read_to_string(path.with_extension("lrc")).unwrap(), "[00:10.00] Correct lyrics\n");
    }

    #[test]
    fn album_breaks_ties_and_first_wins_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Song.flac");
        let candidates = json!([
            record(json!({"albumName": "Other", "syncedLyrics": "[00:01.00] first"})),
            record(json!({"albumName": "Album", "syncedLyrics": "[00:01.00] right album"})),
            record(json!({"albumName": "Third", "syncedLyrics": "[00:01.00] third"})),
        ]);
        let api = Fake::new(None, Some(candidates));
        run(&path, info("Album"), &api).unwrap();
        assert_eq!(std::fs::read_to_string(path.with_extension("lrc")).unwrap(), "[00:01.00] right album\n");

        std::fs::remove_file(path.with_extension("lrc")).unwrap();
        let candidates = json!([
            record(json!({"albumName": "A", "syncedLyrics": "[00:01.00] first"})),
            record(json!({"albumName": "B", "syncedLyrics": "[00:01.00] second"})),
        ]);
        run(&path, info("Nowhere"), &Fake::new(None, Some(candidates))).unwrap();
        assert_eq!(std::fs::read_to_string(path.with_extension("lrc")).unwrap(), "[00:01.00] first\n");
    }

    #[test]
    fn bad_durations_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Song.flac");
        let candidates = json!([
            record(json!({"duration": null})),
            record(json!({"duration": "abc"})),
            record(json!({"duration": 0})),
            record(json!({"duration": -3})),
            json!("not an object"),
            record(json!({"duration": "199.5", "syncedLyrics": "[01:02:03] ok"})),
        ]);
        let api = Fake::new(Some(json!({"trackName": "Song"})), Some(candidates));
        assert_eq!(run(&path, info("Album"), &api).unwrap().status, Status::Downloaded);
        assert_eq!(std::fs::read_to_string(path.with_extension("lrc")).unwrap(), "[01:02:03] ok\n");
    }

    #[test]
    fn sidecar_must_be_utf8_and_is_kept_when_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Song.flac");
        std::fs::write(path.with_extension("lrc"), [0xFF, 0xFE, 0x00, 0x41]).unwrap();
        let api = Fake::new(None, None);
        assert!(run(&path, info("Album"), &api).is_err());
        assert!(path.with_extension("lrc").exists());

        std::fs::write(path.with_extension("lrc"), b"\xEF\xBB\xBF[00:01.00] bom").unwrap();
        assert_eq!(run(&path, info("Album"), &api).unwrap().status, Status::Existing);
    }

    #[test]
    fn missing_tags_are_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Song.flac");
        let mut track = info("Album");
        track.artist.clear();
        assert!(run(&path, track, &Fake::new(None, None)).is_err());
    }

    #[test]
    fn normalization_ignores_case_punctuation_and_width() {
        assert_eq!(normalize("Ｓong  — Title!"), normalize("song title"));
        assert_eq!(normalize("Straße"), normalize("STRASSE"));
        assert_ne!(normalize("a b"), normalize("a c"));
    }

    #[test]
    fn timestamps_regex() {
        for ok in ["[00:10.00] x", "[1:05] x", "[12:34:567] x", "[00:10:5]"] {
            assert!(has_timestamps(ok), "{ok}");
        }
        for bad in ["plain", "[ar:Artist]", "[0:5]"] {
            assert!(!has_timestamps(bad), "{bad}");
        }
    }

    /// Serves canned HTTP responses, one per connection, and counts the requests.
    fn serve(statuses: Vec<&'static str>) -> (String, std::thread::JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/api", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut served = 0;
            for status in statuses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let body = if status.starts_with("200") { r#"{"ok":true}"# } else { "" };
                let reply =
                    format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                stream.write_all(reply.as_bytes()).unwrap();
                served += 1;
            }
            served
        });
        (base, handle)
    }

    #[test]
    fn http_404_is_none_and_not_retried() {
        let (base, server) = serve(vec!["404 Not Found"]);
        let client = Lrclib::with_base(&base, Duration::from_millis(1), Duration::from_secs(5));
        assert!(client.request("get", &[]).unwrap().is_none());
        assert_eq!(server.join().unwrap(), 1);
    }

    #[test]
    fn http_server_errors_are_retried_then_succeed() {
        let (base, server) = serve(vec!["500 Oops", "429 Slow down", "200 OK"]);
        let client = Lrclib::with_base(&base, Duration::from_millis(1), Duration::from_secs(5));
        assert_eq!(client.request("get", &[]).unwrap().unwrap()["ok"], true);
        assert_eq!(server.join().unwrap(), 3);
    }

    #[test]
    fn http_gives_up_after_three_attempts() {
        let (base, server) = serve(vec!["503 Down", "503 Down", "503 Down"]);
        let client = Lrclib::with_base(&base, Duration::from_millis(1), Duration::from_secs(5));
        assert!(client.request("get", &[]).is_err());
        assert_eq!(server.join().unwrap(), 3);
    }

    #[test]
    fn a_hung_server_fails_after_one_timeout_without_retries() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/api", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            // Promise a body and never send it.
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n").unwrap();
            std::thread::sleep(Duration::from_millis(1500));
        });
        let client = Lrclib::with_base(&base, Duration::from_millis(1), Duration::from_millis(400));
        let started = std::time::Instant::now();
        let err = client.request("get", &[]).unwrap_err().to_string();
        assert!(err.contains("no answer"), "{err}");
        assert!(started.elapsed() < Duration::from_millis(1200), "{:?}", started.elapsed());
        server.join().unwrap();
    }

    #[test]
    fn other_client_errors_fail_immediately() {
        let (base, server) = serve(vec!["400 Bad Request"]);
        let client = Lrclib::with_base(&base, Duration::from_millis(1), Duration::from_secs(5));
        assert!(client.request("get", &[]).is_err());
        assert_eq!(server.join().unwrap(), 1);
    }
}
