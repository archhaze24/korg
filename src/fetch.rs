//! Fetch lyrics for a selected file or locate the playing track by its tags.
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::audio::{TrackInfo, read_info};
use crate::lyrics::{LyricsApi, find_record};
use crate::{fsutil, gain, pipeline, ui::Ui};
use anyhow::{Result, ensure};

#[derive(clap::Args)]
pub struct Fetch {
    /// Library to search for FLAC, MP3 and Opus files
    #[arg(long)]
    root: PathBuf,
    /// Check one visible file directly inside --root. Use its canonical path without symlinks.
    /// Cannot be combined with --whole-album.
    #[arg(long, conflicts_with = "whole_album")]
    file: Option<PathBuf>,
    /// Exact track title
    #[arg(long)]
    title: String,
    /// Exact track artist
    #[arg(long)]
    artist: String,
    /// Exact album title
    #[arg(long)]
    album: String,
    /// Track length in milliseconds (one second tolerance)
    #[arg(long)]
    duration_ms: u64,
    /// Include tracks with the same album title in the matched folder
    #[arg(long)]
    whole_album: bool,
}

impl Fetch {
    fn matches(&self, info: &TrackInfo) -> bool {
        info.title == self.title
            && info.artist == self.artist
            && info.album == self.album
            && (info.length * 1000.0 - self.duration_ms as f64).abs() <= 1000.0
    }
}

pub fn run(args: Fetch, ui: &Ui, api: &dyn LyricsApi) -> Result<ExitCode> {
    ensure!(
        !args.artist.is_empty() && !args.title.is_empty() && !args.album.is_empty() && args.duration_ms > 0,
        "Expected title, artist, album and duration"
    );
    let root = args.root.canonicalize()?;
    ensure!(root.is_dir(), "Expected a library directory");
    let journal = gain::journal_path();
    let _lock = fsutil::lock_libraries(&journal.with_file_name("locks"), &[&root])?;
    ensure!(!journal.exists(), "Run korg restore-names first");
    if let Some(path) = &args.file {
        ui.step(1, 2, "Checking selected file");
        ensure!(
            path.parent() == Some(root.as_path())
                && !path.file_name().unwrap_or_default().to_string_lossy().starts_with('.')
                && supported(path),
            "Expected a visible FLAC, MP3 or Opus file directly inside --root"
        );
        let original = identity(path)?;
        let info = read_info(path)?;
        ensure!(args.matches(&info), "Selected track tags or duration changed");
        return download(&[(path, info)], path, ui, api, Some(original));
    }
    ui.step(1, 2, "Matching tags");
    let files = pipeline::list_files(&root)?;
    let mut tracks = Vec::new();
    for (i, path) in files.iter().enumerate() {
        if ui.cancelled() {
            return Ok(ExitCode::from(130));
        }
        if i % 100 == 0 {
            ui.event("progress", format!("Scanning {}/{}", i + 1, files.len()));
        }
        if supported(path)
            && let Ok(info) = read_info(path)
            && info.album == args.album
        {
            tracks.push((path, info));
        }
    }
    let mut matches = tracks.iter().filter(|(_, info)| args.matches(info));
    let Some((anchor, _)) = matches.next() else {
        ui.error("No matching track in this library");
        return Ok(ExitCode::FAILURE);
    };
    if matches.next().is_some() {
        ui.error("Ambiguous track tags and duration");
        return Ok(ExitCode::FAILURE);
    }
    let anchor = *anchor;
    tracks.retain(|(path, _)| *path == anchor || args.whole_album && path.parent() == anchor.parent());
    download(&tracks, anchor, ui, api, None)
}

fn supported(path: &Path) -> bool {
    pipeline::is_track(path) || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("opus"))
}

#[derive(PartialEq)]
struct Identity {
    modified: std::time::SystemTime,
    size: u64,
    #[cfg(unix)]
    inode: (u64, u64),
}

fn identity(path: &Path) -> Result<Identity> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let meta = path.symlink_metadata()?;
    ensure!(meta.is_file() && path.canonicalize()? == path, "Expected a regular file at its canonical path");
    Ok(Identity {
        modified: meta.modified()?,
        size: meta.len(),
        #[cfg(unix)]
        inode: (meta.dev(), meta.ino()),
    })
}

fn download(
    tracks: &[(&PathBuf, TrackInfo)],
    anchor: &Path,
    ui: &Ui,
    api: &dyn LyricsApi,
    original: Option<Identity>,
) -> Result<ExitCode> {
    ui.step(2, 2, "Missing synced lyrics (LRCLIB)");
    let (mut saved, mut existing, mut missing) = (0, 0, 0);
    let mut outcome = "kept";
    for (i, (path, info)) in tracks.iter().enumerate() {
        if ui.cancelled() {
            return Ok(ExitCode::from(130));
        }
        ui.event("progress", format!("Lyrics {}/{}", i + 1, tracks.len()));
        let sidecar = path.with_extension("lrc");
        if sidecar.symlink_metadata().is_ok() {
            existing += 1;
            continue;
        }
        ensure!(!info.title.is_empty() && !info.artist.is_empty(), "Missing track tags");
        let lyrics = find_record(info, api)?;
        if ui.cancelled() {
            return Ok(ExitCode::from(130));
        }
        if let Some(text) = lyrics {
            if let Some(before) = &original {
                ensure!(&identity(path)? == before, "Selected file changed during lookup");
            }
            save_new(&sidecar, &text)?;
            if *path == anchor {
                outcome = "saved";
            }
            saved += 1;
        } else {
            if *path == anchor {
                outcome = "unavailable";
            }
            missing += 1;
        }
    }
    if let Some(job) = &ui.job {
        job.fetched(crate::machine::FetchResult {
            track: anchor.into(),
            outcome,
            saved,
            kept: existing,
            unavailable: missing,
        });
    }
    ui.ok(format!("Lyrics: {saved} saved, {existing} kept, {missing} unavailable"));
    Ok(ExitCode::SUCCESS)
}

fn save_new(path: &Path, text: &str) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    writeln!(temp, "{}", text.trim())?;
    temp.persist_noclobber(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture;
    impl LyricsApi for Fixture {
        fn get(&self, track: &TrackInfo) -> Result<Option<serde_json::Value>> {
            Ok(Some(serde_json::json!({"artistName":track.artist,"albumName":track.album,
                "trackName":track.title,"duration":track.length,"syncedLyrics":"[00:02]Example"})))
        }
        fn search(&self, _: &TrackInfo) -> Result<Option<serde_json::Value>> {
            unreachable!()
        }
    }

    #[test]
    fn saves_synced_results_only_for_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.opus");
        let second = dir.path().join("second.mp3");
        let info = TrackInfo { artist: "A".into(), title: "T".into(), album: "B".into(), length: 5.0 };
        save_new(&first.with_extension("lrc"), "notes").unwrap();
        let code =
            download(&[(&first, info.clone()), (&second, info)], &second, &Ui::new(false), &Fixture, None).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(std::fs::read_to_string(first.with_extension("lrc")).unwrap(), "notes\n");
        assert_eq!(std::fs::read_to_string(second.with_extension("lrc")).unwrap(), "[00:02]Example\n");
    }

    #[test]
    fn refuses_to_write_beside_a_replaced_selection() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().canonicalize().unwrap().join("song.opus");
        std::fs::write(&file, "original").unwrap();
        let original = identity(&file).unwrap();
        std::fs::write(&file, "replacement").unwrap();
        let info = TrackInfo { artist: "A".into(), title: "T".into(), album: "B".into(), length: 5.0 };
        let result = download(&[(&file, info)], &file, &Ui::new(false), &Fixture, Some(original));
        assert!(result.unwrap_err().to_string().contains("changed"));
        assert!(!file.with_extension("lrc").exists());
    }

    #[test]
    fn keeps_even_an_untimed_file_created_during_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("song.lrc");
        save_new(&path, "notes").unwrap();
        assert!(save_new(&path, "[00:01]a").is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "notes\n");
    }
}
