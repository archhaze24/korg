//! End-to-end runs against real `opusenc`, `rsgain`, `flac` and `lame`.
//!
//! Skipped (with a note) when one of the tools is missing. They never touch the network:
//! every track already has a timestamped `.lrc` sidecar.
//!
//! rsgain has no bundled `opus` preset, so the tests install the one from the README into a
//! private `HOME`.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use lofty::config::ParseOptions;
use lofty::file::AudioFile;
use lofty::flac::FlacFile;
use lofty::ogg::{OggPictureStorage, OpusFile};

const LRC: &str = "[00:01.00] la la\n";

fn have(tool: &str) -> bool {
    which::which(tool).is_ok()
}

fn tools_available() -> bool {
    let missing: Vec<_> = ["opusenc", "rsgain", "flac", "lame"].into_iter().filter(|t| !have(t)).collect();
    if !missing.is_empty() {
        // CI sets this so a broken tool install fails the job instead of skipping silently.
        assert!(std::env::var_os("KORG_E2E_REQUIRE").is_none(), "e2e tools missing: {missing:?}");
        eprintln!("skipping e2e: missing {missing:?}");
    }
    missing.is_empty()
}

fn wav(path: &Path, seconds: f64, hz: f64) {
    let rate = 44_100u32;
    let frames = (f64::from(rate) * seconds) as u32;
    let mut data = Vec::new();
    for i in 0..frames {
        let t = f64::from(i) / f64::from(rate);
        let left = (12_000.0 * (2.0 * std::f64::consts::PI * hz * t).sin()) as i16;
        let right = (9_000.0 * (2.0 * std::f64::consts::PI * hz * 1.5 * t).sin()) as i16;
        data.extend_from_slice(&left.to_le_bytes());
        data.extend_from_slice(&right.to_le_bytes());
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    fs::write(path, out).unwrap();
}

fn jpeg(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let img = image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8])
    });
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95).encode_image(&img).unwrap();
    out
}

fn run_ok(command: &mut Command) {
    let out = command.output().unwrap();
    assert!(out.status.success(), "{command:?}\n{}", String::from_utf8_lossy(&out.stderr));
}

/// Tagged FLAC with an embedded picture and a stale ReplayGain tag.
fn flac(scratch: &Path, path: &Path, title: &str, seconds: f64, hz: f64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let input = scratch.join("in.wav");
    wav(&input, seconds, hz);
    let picture = scratch.join("pic.jpg");
    fs::write(&picture, jpeg(64, 64)).unwrap();
    run_ok(
        Command::new("flac")
            .args(["-s", "-f"])
            .arg(format!("--tag=TITLE={title}"))
            .args([
                "--tag=ARTIST=Test Artist",
                "--tag=ALBUM=Test Album",
                "--tag=REPLAYGAIN_TRACK_GAIN=-9.99 dB",
                "--tag=Custom_Field=keep me",
            ])
            .arg(format!("--picture={}", picture.display()))
            .arg("-o")
            .arg(path)
            .arg(&input),
    );
    fs::write(path.with_extension("lrc"), LRC).unwrap();
}

fn mp3(scratch: &Path, path: &Path) {
    let input = scratch.join("in.wav");
    wav(&input, 2.0, 523.0);
    run_ok(
        Command::new("lame")
            .args(["--quiet", "--tt", "Mp3 Song", "--ta", "Test Artist", "--tl", "Test Album"])
            .arg(&input)
            .arg(path),
    );
    fs::write(path.with_extension("lrc"), LRC).unwrap();
}

struct Fixture {
    root: tempfile::TempDir,
    source: PathBuf,
    dest: PathBuf,
}

#[test]
fn cd_quality_only_replaces_eligible_sources_on_request() {
    if !tools_available() || !have("ffmpeg") {
        return;
    }
    let f = Fixture::new();
    let dir = f.source.join("rates");
    fs::create_dir(&dir).unwrap();
    let cover = f.root.path().join("art.jpg");
    fs::write(&cover, jpeg(32, 32)).unwrap();
    let mut tags = BTreeMap::new();
    for (rate, format) in [(32000, "s16"), (44100, "s32"), (48000, "s16"), (96000, "s32"), (192000, "s32")] {
        let path = dir.join(format!("{rate}.flac"));
        run_ok(
            Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg(format!("sine=sample_rate={rate}:duration=0.37"))
                .args(["-sample_fmt", format, "-metadata", "title=Keep me"])
                .arg(&path),
        );
        run_ok(
            Command::new("metaflac")
                .args([
                    "--set-tag=ARTIST=One",
                    "--set-tag=ARTIST=Two",
                    "--set-tag=Custom_Field=Привет",
                    "--set-tag=REPLAYGAIN_TRACK_GAIN=-4.25 dB",
                ])
                .arg(&path),
        );
        run_ok(Command::new("metaflac").arg(format!("--import-picture-from={}", cover.display())).arg(&path));
        tags.insert(path.clone(), flac_comments(&path));
    }
    let skip = "covers,lyrics,gain,encode";
    let original = Fixture::snapshot(&f.source);
    f.korg_ok(&["run", "--skip", skip]);
    let preview = f.korg_ok(&["run", "--skip", skip, "--cd-quality", "--dry-run", "-v"]);
    assert!(preview.contains("Would replace:") && preview.contains("96000.flac"));
    assert!(preview.contains("Source FLACs to convert: 4"), "{preview}");
    assert_eq!(Fixture::snapshot(&f.source), original);
    let run = ["run", "--skip", skip, "--cd-quality"];
    f.korg_ok(&run);
    let after = Fixture::snapshot(&f.source);
    assert_eq!(original.len(), after.len());
    for (name, data) in original {
        if !name.starts_with("rates") || name.ends_with("32000.flac") {
            assert_eq!(after[&name], data);
            continue;
        }
        let path = f.source.join(name);
        let info = claxon::FlacReader::open(&path).unwrap().streaminfo();
        assert_eq!((info.sample_rate, info.bits_per_sample), (44100, 16));
        assert_eq!(flac_comments(&path), tags[&path]);
        let file = FlacFile::read_from(&mut fs::File::open(path).unwrap(), ParseOptions::new()).unwrap();
        assert_eq!(file.pictures()[0].0.data(), jpeg(32, 32));
    }
    let repeat = f.korg_ok(&run);
    assert!(repeat.contains("Source FLACs to convert: 0"));
    assert!(repeat.contains("Unchanged FLACs skipped from cache: 8"), "{repeat}");
    assert_eq!(Fixture::snapshot(&f.source), after);
    fs::write(dir.join("96000.flac"), b"broken").unwrap();
    let broken = Fixture::snapshot(&f.source);
    assert!(!f.korg(&run).status.success());
    assert_eq!(Fixture::snapshot(&f.source), broken);
}

#[test]
fn machine_preview_and_album_lookup_are_read_only_with_existing_lyrics() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new();
    let before = Fixture::snapshot(&f.source);
    let job = f.root.path().join("job");
    let output = f.korg(&["--machine-v1", job.to_str().unwrap(), "run", "--dry-run"]);
    assert!(output.status.success());
    let events: Vec<serde_json::Value> =
        String::from_utf8(output.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!(events.iter().any(|e| e["event"] == "plan" && e["version"] == 1));
    assert_eq!(events.last().unwrap()["status"], "done");
    assert_eq!(events.last().unwrap()["message"], "Preview only. Music unchanged.");
    assert_eq!(events.last().unwrap()["plan"], "Albums: 3 · Tracks: 4");
    let fetch = || {
        Command::new(env!("CARGO_BIN_EXE_korg"))
            .env("XDG_STATE_HOME", f.root.path().join("state"))
            .arg("--machine-v1")
            .arg(&job)
            .args(["fetch", "--root"])
            .arg(&f.source)
            .args([
                "--title",
                "First",
                "--artist",
                "Test Artist",
                "--album",
                "Test Album",
                "--duration-ms",
                "3000",
                "--whole-album",
            ])
            .output()
            .unwrap()
    };
    let out = fetch();
    assert!(out.status.success());
    let status: serde_json::Value = serde_json::from_slice(&fs::read(job.join("status.json")).unwrap()).unwrap();
    assert_eq!(status["fetch"]["kept"], 2);
    assert_eq!(status["fetch"]["outcome"], "kept");
    assert_eq!(Fixture::snapshot(&f.source), before);
    let track = f.source.join("Test Artist/2001 - Test Album/01. First.flac");
    fs::copy(&track, track.with_file_name("duplicate.flac")).unwrap();
    let out = fetch();
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stdout).unwrap().contains("Ambiguous"));

    let exact = |file: &Path, title: &str| {
        Command::new(env!("CARGO_BIN_EXE_korg"))
            .env("XDG_STATE_HOME", f.root.path().join("state"))
            .arg("--machine-v1")
            .arg(&job)
            .args(["fetch", "--root"])
            .arg(track.parent().unwrap().canonicalize().unwrap())
            .arg("--file")
            .arg(file)
            .args(["--title", title, "--artist", "Test Artist", "--album", "Test Album", "--duration-ms", "3000"])
            .output()
            .unwrap()
    };
    let selected = track.canonicalize().unwrap();
    assert!(exact(&selected, "First").status.success());
    let status: serde_json::Value = serde_json::from_slice(&fs::read(job.join("status.json")).unwrap()).unwrap();
    assert_eq!(status["fetch"]["track"], selected.to_str().unwrap());
    assert_eq!(status["fetch"]["kept"], 1);
    assert!(!exact(&selected, "Changed").status.success());
    let link = selected.with_file_name("link.flac");
    std::os::unix::fs::symlink(&selected, &link).unwrap();
    assert!(!exact(&link, "First").status.success());
    assert!(!exact(&f.root.path().join("missing.flac"), "First").status.success());
    assert!(!selected.with_file_name("duplicate.lrc").exists());
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("toencode");
        let dest = root.path().join("encoded");
        let scratch = root.path().join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        let album = source.join("Test Artist").join("2001 - Test Album");
        flac(&scratch, &album.join("01. First.flac"), "First", 3.0, 440.0);
        mp3(&scratch, &album.join("02. Second.mp3"));
        fs::write(album.join("Cover.JPG"), jpeg(2400, 1800)).unwrap();
        // Multi-disc release: cover and booklet live in the parent folder.
        let multi = source.join("Test Artist").join("2002 - Multi");
        flac(&scratch, &multi.join("CD1").join("01. One.flac"), "One", 2.5, 330.0);
        flac(&scratch, &multi.join("CD2").join("01. Two.flac"), "Two", 2.0, 220.0);
        fs::write(multi.join("cover.jpg"), jpeg(300, 300)).unwrap();
        fs::write(multi.join("booklet.pdf"), b"%PDF-1.4 fake").unwrap();
        fs::remove_dir_all(&scratch).unwrap();
        Self { root, source, dest }
    }

    fn korg(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        // rsgain's per-user preset folder: ~/Library/rsgain/presets on macOS, ~/.config/rsgain/presets elsewhere.
        let home = self.root.path().join("home");
        let presets = if cfg!(target_os = "macos") {
            home.join("Library").join("rsgain").join("presets")
        } else {
            home.join(".config").join("rsgain").join("presets")
        };
        fs::create_dir_all(&presets).unwrap();
        fs::write(presets.join("opus.ini"), "[Opus]\nOpusMode=s\n").unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_korg"));
        cmd.args(args)
            .arg("--source")
            .arg(&self.source)
            .arg("--dest")
            .arg(&self.dest)
            .env("HOME", &home)
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("NO_COLOR", "1");
        cmd
    }

    fn korg_ok(&self, args: &[&str]) -> String {
        let out = self.korg(args);
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "korg {args:?} failed:\n{text}");
        text
    }

    /// Relative path -> file content, for every file below `root`.
    /// Relative path -> (content, modification time). Hidden files included, so leftover
    /// temporary files show up too.
    fn snapshot(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)> {
        walkdir::WalkDir::new(root)
            .into_iter()
            .map(Result::unwrap)
            .filter(|e| e.file_type().is_file())
            .map(|e| {
                let state = (fs::read(e.path()).unwrap(), e.metadata().unwrap().modified().unwrap());
                (e.path().strip_prefix(root).unwrap().to_path_buf(), state)
            })
            .collect()
    }
}

fn opus_comments(path: &Path) -> (Vec<(String, String)>, usize) {
    let mut file = fs::File::open(path).unwrap();
    let opus = OpusFile::read_from(&mut file, ParseOptions::new()).unwrap();
    let tag = opus.vorbis_comments();
    (tag.items().map(|(k, v)| (k.to_string(), v.to_string())).collect(), tag.pictures().len())
}

fn flac_comments(path: &Path) -> Vec<(String, String)> {
    let mut file = fs::File::open(path).unwrap();
    let flac = FlacFile::read_from(&mut file, ParseOptions::new()).unwrap();
    flac.vorbis_comments().unwrap().items().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn has_key(items: &[(String, String)], key: &str) -> bool {
    items.iter().any(|(k, _)| k.eq_ignore_ascii_case(key))
}

#[test]
fn encode_strips_gain_tags_and_keeps_everything_else() {
    if !tools_available() {
        return;
    }
    let fx = Fixture::new();
    fx.korg_ok(&["encode"]);

    let encoded = fx.dest.join("Test Artist/2001 - Test Album/01. First.opus");
    let (tags, pictures) = opus_comments(&encoded);
    assert!(!tags.iter().any(|(k, _)| korg::audio::is_gain_tag(k)), "gain tags left: {tags:?}");
    assert!(!has_key(&tags, "encoder") && !has_key(&tags, "encoder_options"), "{tags:?}");
    assert!(tags.contains(&("TITLE".into(), "First".into())), "{tags:?}");
    assert!(
        tags.contains(&("Custom_Field".into(), "keep me".into()))
            || tags.iter().any(|(k, v)| k.eq_ignore_ascii_case("custom_field") && v == "keep me"),
        "{tags:?}"
    );
    assert_eq!(pictures, 1, "embedded picture lost");

    // The source keeps its own (stale) gain tag: only the encoder input was cleaned.
    assert!(has_key(
        &flac_comments(&fx.source.join("Test Artist/2001 - Test Album/01. First.flac")),
        "replaygain_track_gain"
    ));

    // The tag rewrite must leave a stream the reference decoder still accepts.
    if have("opusdec") {
        run_ok(Command::new("opusdec").arg("--quiet").arg(&encoded).arg("/dev/null"));
    }
    let duration = korg::audio::duration(&encoded).unwrap();
    assert!((duration - 3.0).abs() < 0.1, "{duration}");

    // MP3 is copied byte for byte, assets are copied, and the cover lands under its canonical name.
    let mp3_src = fs::read(fx.source.join("Test Artist/2001 - Test Album/02. Second.mp3")).unwrap();
    assert_eq!(mp3_src, fs::read(fx.dest.join("Test Artist/2001 - Test Album/02. Second.mp3")).unwrap());
    assert!(fx.dest.join("Test Artist/2002 - Multi/booklet.pdf").is_file());
    assert!(fx.dest.join("Test Artist/2002 - Multi/cover.jpg").is_file());
    assert!(fx.dest.join("Test Artist/2002 - Multi/CD2/01. Two.opus").is_file());
    assert!(fx.dest.join("Test Artist/2002 - Multi/CD1/01. One.lrc").is_file());
    assert!(!fx.dest.join("korg-report.json").exists());
    // Without the covers step nothing renames the source cover, so it is copied under its own name.
    assert!(fx.dest.join("Test Artist/2001 - Test Album/Cover.JPG").is_file());

    // Once the covers step has renamed it, the old spelling does not stay behind as a second cover.
    fx.korg_ok(&["covers"]);
    fx.korg_ok(&["encode"]);
    let covers: Vec<_> = fs::read_dir(fx.dest.join("Test Artist/2001 - Test Album"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.eq_ignore_ascii_case("cover.jpg"))
        .collect();
    assert_eq!(covers.len(), 1, "{covers:?}");
}

#[test]
fn full_run_writes_gain_and_second_run_changes_nothing() {
    if !tools_available() {
        return;
    }
    let fx = Fixture::new();
    fx.korg_ok(&["run", "--skip", "lyrics"]);

    // Cover step: the odd-cased cover was renamed, resized and left no duplicate behind.
    let album = fx.source.join("Test Artist/2001 - Test Album");
    let names: Vec<_> =
        fs::read_dir(&album).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert!(
        names.contains(&"cover.jpg".to_string())
            && !names.iter().any(|n| n.eq_ignore_ascii_case("cover.jpg") && n != "cover.jpg"),
        "{names:?}"
    );
    assert_eq!(image::image_dimensions(album.join("cover.jpg")).unwrap(), (2000, 1500));
    assert!(fx.dest.join("Test Artist/2001 - Test Album/cover.jpg").is_file());

    // Gain step: R128 tags in the Opus library, ReplayGain tags in the FLAC source.
    let (tags, pictures) = opus_comments(&fx.dest.join("Test Artist/2002 - Multi/CD1/01. One.opus"));
    assert!(has_key(&tags, "R128_TRACK_GAIN") && has_key(&tags, "R128_ALBUM_GAIN"), "{tags:?}");
    assert_eq!(pictures, 1);
    // rsgain ignores the `[Opus]` preset section in a folder that mixes Opus and MP3 and
    // writes standard ReplayGain tags there; either kind proves the folder was scanned.
    let (mixed, _) = opus_comments(&fx.dest.join("Test Artist/2001 - Test Album/01. First.opus"));
    assert!(mixed.iter().any(|(k, _)| korg::audio::is_gain_tag(k)), "{mixed:?}");
    // A folder where every track already has a (here stale) track gain is skipped; the mixed
    // folder above was scanned in full because its MP3 had no tags.
    let cd1 = fx.source.join("Test Artist/2002 - Multi/CD1/01. One.flac");
    assert!(!has_key(&flac_comments(&cd1), "replaygain_album_gain"));
    assert!(has_key(&flac_comments(&album.join("01. First.flac")), "replaygain_album_gain"));

    // ...and a second run leaves every file alone, not even rewriting it with the same bytes.
    let before = (Fixture::snapshot(&fx.source), Fixture::snapshot(&fx.dest));
    let second = fx.korg_ok(&["run"]);
    let after = (Fixture::snapshot(&fx.source), Fixture::snapshot(&fx.dest));
    for (name, (old, new)) in [("source", (&before.0, &after.0)), ("destination", (&before.1, &after.1))] {
        let changed: Vec<_> =
            old.iter().filter(|(path, data)| new.get(*path) != Some(*data)).map(|(path, _)| path).collect();
        assert!(
            changed.is_empty() && old.len() == new.len(),
            "{name} changed on the second run: {changed:?}\n{second}"
        );
    }
    assert!(second.contains("3 albums skipped"), "{second}");

    // `--rescan-gain` recomputes albums that already have tags.
    fx.korg_ok(&["gain", "--rescan-gain"]);
    let source_tags = flac_comments(&cd1);
    assert!(has_key(&source_tags, "replaygain_album_gain"), "{source_tags:?}");
    assert!(!source_tags.iter().any(|(_, v)| v == "-9.99 dB"), "{source_tags:?}");
}

#[test]
fn dry_run_changes_nothing() {
    if !tools_available() {
        return;
    }
    let fx = Fixture::new();
    let before = Fixture::snapshot(&fx.source);
    let text = fx.korg_ok(&["run", "--dry-run"]);
    assert_eq!(before, Fixture::snapshot(&fx.source));
    assert!(!fx.dest.exists());
    assert!(text.contains("would encode"), "{text}");
}

/// An LRCLIB that never answers.
struct Offline(std::sync::atomic::AtomicUsize);

impl korg::lyrics::LyricsApi for Offline {
    fn get(&self, _: &korg::audio::TrackInfo) -> anyhow::Result<Option<serde_json::Value>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        anyhow::bail!("LRCLIB get: connection refused")
    }
    fn search(&self, _: &korg::audio::TrackInfo) -> anyhow::Result<Option<serde_json::Value>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        anyhow::bail!("LRCLIB search: connection refused")
    }
}

/// Without network the lyrics step stops after a few failures instead of trying every track.
#[test]
fn lyrics_step_gives_up_when_lrclib_is_unreachable() {
    if !tools_available() {
        return;
    }
    let fx = Fixture::new();
    let one = fx.source.join("Test Artist/2002 - Multi/CD1/01. One.flac");
    let many = fx.source.join("Test Artist/Many");
    fs::create_dir_all(&many).unwrap();
    for i in 1..=9 {
        fs::copy(&one, many.join(format!("{i:02}.flac"))).unwrap();
    }
    let ui = korg::ui::Ui::new(false);
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let api = Offline(std::sync::atomic::AtomicUsize::new(0));
    let state = fx.root.path().join("state");
    let mut pipeline = korg::pipeline::Pipeline::new(&ui, &cancel, &api, state.join("renames.json"));
    pipeline.misses = state.join("misses.json");
    let mut steps = korg::pipeline::Steps::none();
    steps.lyrics = true;
    let options = korg::pipeline::Options {
        source: fx.source.clone(),
        dest: fx.dest.clone(),
        steps,
        jobs: 1,
        allow_duration_mismatch: false,
        rescan_gain: false,
        lyrics_retry_days: 7,
        bitrate: 160,
        fix: false,
        dry_run: false,
        opusenc: None,
        rsgain: None,
    };
    assert_eq!(pipeline.run(&options).unwrap(), korg::pipeline::Outcome::Errors);
    // Five tracks get one failed request each; the other four are not tried.
    assert_eq!(api.0.load(std::sync::atomic::Ordering::SeqCst), 5);
}

/// White noise, which has content up to the Nyquist frequency like a real recording.
fn noise_wav(path: &Path, seconds: f64) {
    let rate = 44_100u32;
    let frames = (f64::from(rate) * seconds) as u32;
    let mut state = 0x2468_ace1_u32;
    let mut data = Vec::new();
    for _ in 0..frames * 2 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        data.extend_from_slice(&(((state >> 16) as i16) / 3).to_le_bytes());
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    for value in [16u32.to_le_bytes(), [1, 0, 2, 0], rate.to_le_bytes(), (rate * 4).to_le_bytes(), [4, 0, 16, 0]] {
        out.extend_from_slice(&value);
    }
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    fs::write(path, out).unwrap();
}

/// A FLAC decoded from a 128 kbit/s MP3 is reported, a real one is not.
#[test]
fn fakes_finds_a_flac_made_from_mp3() {
    if !tools_available() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (source, scratch) = (root.path().join("lib"), root.path().join("scratch"));
    fs::create_dir_all(source.join("Real")).unwrap();
    fs::create_dir_all(source.join("Transcode")).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    let wav = scratch.join("noise.wav");
    noise_wav(&wav, 8.0);
    run_ok(Command::new("flac").args(["-s", "-f", "-o"]).arg(source.join("Real/01.flac")).arg(&wav));
    let (mp3, decoded) = (scratch.join("t.mp3"), scratch.join("t.wav"));
    run_ok(Command::new("lame").args(["--quiet", "-b", "128"]).arg(&wav).arg(&mp3));
    run_ok(Command::new("lame").args(["--quiet", "--decode"]).arg(&mp3).arg(&decoded));
    run_ok(Command::new("flac").args(["-s", "-f", "-o"]).arg(source.join("Transcode/01.flac")).arg(&decoded));
    // Some taggers put an ID3v2 tag (here 20 bytes of padding) in front of the FLAC stream.
    let transcode = source.join("Transcode/01.flac");
    let mut tagged = b"ID3\x03\x00\x00\x00\x00\x00\x14".to_vec();
    tagged.extend_from_slice(&[0; 20]);
    tagged.extend_from_slice(&fs::read(&transcode).unwrap());
    fs::write(&transcode, tagged).unwrap();

    // A real track next to the transcode, so the suspect one is named.
    fs::copy(source.join("Real/01.flac"), source.join("Transcode/02.flac")).unwrap();
    // MP3 at 320 kbit/s keeps the treble to 20 kHz, below which nothing counts as a cutoff;
    // only its frame grid gives it away.
    fs::create_dir_all(source.join("High")).unwrap();
    run_ok(Command::new("lame").args(["--quiet", "-b", "320"]).arg(&wav).arg(&mp3));
    run_ok(Command::new("lame").args(["--quiet", "--decode"]).arg(&mp3).arg(&decoded));
    run_ok(Command::new("flac").args(["-s", "-f", "-o"]).arg(source.join("High/01.flac")).arg(&decoded));

    let korg = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_korg"))
            .args(["fakes", "--source"])
            .arg(&source)
            .args(args)
            .env("XDG_STATE_HOME", root.path().join("state"))
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{text}");
        text
    };
    let fakes = || {
        let text = korg(&[]);
        assert!(text.contains("Transcode\n    1 of 2 tracks decoded from MP3 (cut off at 16."), "{text}");
        assert!(text.contains("like a 128 kbit/s MP3)"), "{text}");
        assert!(text.contains(" 01.flac  MP3 frame grid, cut off at 16."), "{text}");
        assert!(text.contains("High\n    1 of 1 tracks decoded from MP3 (224 kbit/s or more"), "{text}");
        assert!(!text.contains("02.flac") && !text.contains("Real:"), "{text}");
        text
    };
    let text = fakes();
    assert!(text.contains("4 FLAC tracks in 3 albums checked, 2 albums suspect"), "{text}");
    // Read-only: no destination folder appears.
    assert!(!root.path().join("encoded").exists());

    // The second run decodes only what changed since the first.
    let text = fakes();
    assert!(text.contains("4 FLAC tracks in 3 albums checked (4 unchanged since an earlier check"), "{text}");
    run_ok(Command::new("metaflac").arg("--set-tag=TITLE=Retagged").arg(source.join("Real/01.flac")));
    let text = fakes();
    assert!(text.contains("(3 unchanged since an earlier check"), "{text}");

    // A track marked as real is not reported, also after a retag; unmarking brings it back.
    let text = korg(&["--mark-ok", "Transcode"]);
    assert!(text.contains("Transcode: 2 of 2 tracks newly marked as real"), "{text}");
    run_ok(Command::new("metaflac").arg("--set-tag=TITLE=Retagged").arg(&transcode));
    let text = korg(&[]);
    assert!(text.contains("1 albums suspect, 1 tracks hidden by --mark-ok"), "{text}");
    korg(&["--unmark", "Transcode/01.flac"]);
    fakes();
}

/// `korg check` finds nothing after a full run, then follows a retag and a renamed track.
#[test]
fn check_follows_retagged_and_renamed_tracks() {
    if !tools_available() {
        return;
    }
    let fx = Fixture::new();
    fx.korg_ok(&["run", "--skip", "lyrics"]);
    // A read-only check leaves the report of the last real run alone.
    let report = fx.dest.join(korg::pipeline::REPORT_NAME);
    fs::write(&report, "{}").unwrap();
    let clean = fx.korg_ok(&["check"]);
    assert!(clean.contains("3 albums compared, 0 differ"), "{clean}");
    assert!(report.is_file());
    fs::remove_file(&report).unwrap();

    // Retag in the source: the Opus file gets the new title and keeps its gain tags.
    let multi = fx.source.join("Test Artist/2002 - Multi/CD1/01. One.flac");
    run_ok(Command::new("metaflac").arg("--remove-tag=TITLE").arg("--set-tag=TITLE=One (remastered)").arg(&multi));
    let report = fx.korg_ok(&["check"]);
    assert!(report.contains("CD1: 1 retagged"), "{report}");
    fx.korg_ok(&["check", "--fix"]);
    let (tags, pictures) = opus_comments(&fx.dest.join("Test Artist/2002 - Multi/CD1/01. One.opus"));
    assert!(tags.contains(&("TITLE".into(), "One (remastered)".into())), "{tags:?}");
    assert!(has_key(&tags, "R128_TRACK_GAIN"), "{tags:?}");
    assert_eq!(pictures, 1);

    // A track renamed in the source: the old Opus file goes, the new one is encoded next run.
    let album = fx.source.join("Test Artist/2001 - Test Album");
    fs::rename(album.join("01. First.flac"), album.join("01. First (edit).flac")).unwrap();
    fs::rename(album.join("01. First.lrc"), album.join("01. First (edit).lrc")).unwrap();
    // A destination album whose source is gone is reported, never deleted.
    let orphan = fx.dest.join("Gone/Album/01.opus");
    fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    fs::write(&orphan, "x").unwrap();
    let report = fx.korg_ok(&["check", "--fix"]);
    assert!(report.contains("1 missing") && report.contains("1 without a source track"), "{report}");
    assert!(report.contains("Gone/Album: no source album"), "{report}");
    let dest_album = fx.dest.join("Test Artist/2001 - Test Album");
    assert!(!dest_album.join("01. First.opus").exists() && !dest_album.join("01. First.lrc").exists());
    assert!(dest_album.join(korg::pipeline::INCOMPLETE_MARKER).is_file());
    fx.korg_ok(&["run", "--skip", "lyrics"]);
    assert!(dest_album.join("01. First (edit).opus").is_file());
    assert!(orphan.is_file());
    let after = fx.korg_ok(&["check"]);
    assert!(after.contains("3 albums compared, 0 differ"), "{after}");
}

/// Oversized embedded artwork is resized in the Opus file; the FLAC keeps its own.
#[test]
fn oversized_embedded_artwork_is_shrunk() {
    if !tools_available() {
        return;
    }
    let fx = Fixture::new();
    let scratch = fx.root.path().join("scratch-art");
    fs::create_dir_all(&scratch).unwrap();
    let big = scratch.join("big.jpg");
    fs::write(&big, jpeg(2400, 1800)).unwrap();
    let wav_path = scratch.join("in.wav");
    wav(&wav_path, 2.0, 600.0);
    let track = fx.source.join("Art/Album/01. Art.flac");
    fs::create_dir_all(track.parent().unwrap()).unwrap();
    run_ok(
        Command::new("flac")
            .args(["-s", "-f", "--tag=TITLE=Art", "--tag=ARTIST=A", "--tag=ALBUM=B"])
            .arg(format!("--picture={}", big.display()))
            .arg("-o")
            .arg(&track)
            .arg(&wav_path),
    );
    fs::write(track.with_extension("lrc"), LRC).unwrap();
    fx.korg_ok(&["encode"]);

    let mut file = fs::File::open(fx.dest.join("Art/Album/01. Art.opus")).unwrap();
    let opus = OpusFile::read_from(&mut file, ParseOptions::new()).unwrap();
    let pictures = opus.vorbis_comments().pictures();
    assert_eq!(pictures.len(), 1);
    let size = image::load_from_memory(pictures[0].0.data()).unwrap();
    assert_eq!((size.width(), size.height()), (2000, 1500));
    let mut file = fs::File::open(&track).unwrap();
    let flac = FlacFile::read_from(&mut file, ParseOptions::new()).unwrap();
    assert_eq!(flac.pictures()[0].1.width, 2400);
}

/// A track that fails leaves its album unfinished; the next run encodes only what is missing
/// instead of skipping the album because its folder exists.
#[cfg(unix)]
#[test]
fn failed_album_is_resumed_by_the_next_run() {
    use std::os::unix::fs::PermissionsExt;
    if !tools_available() {
        return;
    }
    let fx = Fixture::new();
    let wrapper = fx.root.path().join("opusenc-broken.sh");
    let real = which::which("opusenc").unwrap();
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \"$*\" in *'2001 - Test Album'*) echo 'Invalid FLAC stream' >&2; exit 1;; esac\nexec '{}' \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let out = fx.korg(&["encode", "--opusenc", wrapper.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let album = fx.dest.join("Test Artist/2001 - Test Album");
    assert!(album.join(korg::pipeline::INCOMPLETE_MARKER).is_file());
    assert!(album.join("02. Second.mp3").is_file() && !album.join("01. First.opus").exists());
    let mp3_before = fs::metadata(album.join("02. Second.mp3")).unwrap().modified().unwrap();

    let text = fx.korg_ok(&["encode"]);
    assert!(text.contains("resume Test Artist/2001 - Test Album (1 of 2 tracks left"), "{text}");
    assert!(text.contains("2 albums skipped"), "{text}");
    assert!(album.join("01. First.opus").is_file());
    assert!(!album.join(korg::pipeline::INCOMPLETE_MARKER).exists());
    assert_eq!(fs::metadata(album.join("02. Second.mp3")).unwrap().modified().unwrap(), mp3_before);
    assert!(!fx.dest.join("korg-report.json").exists());
}

/// A wrapper that pretends the path is too long for the first attempt, to exercise the
/// short-path retry and the temporary renaming around ReplayGain.
#[cfg(unix)]
#[test]
fn short_path_retry_renames_for_gain_and_restores() {
    short_path_scan(false);
}

#[cfg(unix)]
#[test]
fn preview_leaves_active_renames_alone_and_cancel_restores_them() {
    short_path_scan(true);
}

#[cfg(unix)]
fn short_path_scan(cancel: bool) {
    use std::os::unix::fs::PermissionsExt;
    if !tools_available() {
        return;
    }
    let fx = Fixture::new();
    let wrapper = fx.root.path().join("opusenc-wrapper.sh");
    let real = which::which("opusenc").unwrap();
    fs::write(
        &wrapper,
        format!("#!/bin/sh\ncase \"$*\" in *'2001 - Test Album'*) echo 'cannot open: No such file or directory' >&2; exit 1;; esac\nexec '{}' \"$@\"\n", real.display()),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let args = ["run", "--skip", "lyrics,covers", "--opusenc", wrapper.to_str().unwrap(), "-v"];
    if cancel {
        use std::time::{Duration, Instant};
        let scanner = fx.root.path().join("scanner");
        let job = fx.root.path().join("job");
        let log = job.join("calls");
        fs::write(&scanner, "#!/bin/sh\necho scan >> \"$CALLS\"\nexec sleep 30\n").unwrap();
        fs::set_permissions(&scanner, fs::Permissions::from_mode(0o755)).unwrap();
        let mut machine = vec!["--machine-v1", job.to_str().unwrap()];
        machine.extend(args);
        let mut child = fx
            .command(&machine)
            .arg("--rsgain")
            .arg(scanner)
            .env("CALLS", &log)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while !log.exists() {
            assert!(child.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(20));
        }
        fx.korg_ok(&["encode", "--dry-run"]);
        assert!(!fx.source.join("Test Artist/2001 - Test Album").exists());
        let status: serde_json::Value = serde_json::from_slice(&fs::read(job.join("status.json")).unwrap()).unwrap();
        let cancel_at = Instant::now();
        fs::write(job.join("cancel"), status["id"].as_str().unwrap()).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(130));
        assert!(cancel_at.elapsed() < Duration::from_secs(10));
        assert_eq!(fs::read_to_string(log).unwrap(), "scan\n");
        assert!(fx.source.join("Test Artist/2001 - Test Album/01. First.flac").is_file());
        assert!(fx.dest.join("Test Artist/2001 - Test Album/01. First.opus").is_file());
        fx.korg_ok(&["gain"]);
    } else {
        let text = fx.korg_ok(&args);
        assert!(text.contains("encoded via short path"), "{text}");
        assert!(text.contains("Temporarily shortening"), "{text}");
    }
    assert!(fx.dest.join("Test Artist/2001 - Test Album/01. First.opus").is_file());
    assert!(fx.source.join("Test Artist/2001 - Test Album/01. First.flac").is_file());
    let leftovers =
        |root: &Path| fs::read_dir(root).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".rg-"));
    assert!(!leftovers(&fx.source) && !leftovers(&fx.dest));
    let (tags, _) = opus_comments(&fx.dest.join("Test Artist/2001 - Test Album/01. First.opus"));
    assert!(tags.iter().any(|(k, _)| korg::audio::is_gain_tag(k)), "{tags:?}");
}
