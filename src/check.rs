//! `korg check`: compare the encoded library with the source and, with `--fix`, bring it up
//! to date without re-encoding what did not change.
//!
//! For every album already in the destination it finds tracks that are missing there, Opus
//! files whose FLAC got new tags or new audio, MP3 copies older than their source, and
//! destination tracks without a source track (a track renamed in Picard shows up as one
//! missing and one extra track). Destination folders without a source album are reported
//! but never deleted: with a source folder that is emptied after each run, that would be the
//! whole library.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use walkdir::WalkDir;

use crate::audio;
use crate::encode::MAX_DURATION_DRIFT;
use crate::fsutil::{atomic_write, copy_file};
use crate::pipeline::{INCOMPLETE_MARKER, MARKER_TEXT, is_mp3, target_for};

/// What differs in one album that is already in the destination. Paths are absolute.
#[derive(Debug, Default, PartialEq)]
pub struct AlbumCheck {
    /// Album folder relative to the library roots.
    pub relative: PathBuf,
    /// Source tracks without a destination file.
    pub missing: Vec<PathBuf>,
    /// Source tracks whose tags differ from the destination file (FLAC), or whose source is
    /// newer than the copy (MP3).
    pub retagged: Vec<PathBuf>,
    /// FLAC tracks whose duration no longer matches the Opus file: new audio.
    pub changed: Vec<PathBuf>,
    /// Destination tracks without a source track.
    pub extra: Vec<PathBuf>,
    /// Destination `.lrc` files whose source `.lrc` is gone (deleted, or dropped by korg for
    /// having no timestamps).
    pub stale_lyrics: Vec<PathBuf>,
}

impl AlbumCheck {
    pub fn is_clean(&self) -> bool {
        self.missing.is_empty()
            && self.retagged.is_empty()
            && self.changed.is_empty()
            && self.extra.is_empty()
            && self.stale_lyrics.is_empty()
    }

    /// Needs encoding again, which the next encode run does once the album is marked.
    pub fn needs_encode(&self) -> bool {
        !self.missing.is_empty() || !self.changed.is_empty()
    }
}

/// Compares one encoded album. `tracks` are its source tracks.
pub fn check_album(source: &Path, dest: &Path, relative: &Path, tracks: &[&PathBuf]) -> Result<AlbumCheck> {
    let mut found = AlbumCheck { relative: relative.to_path_buf(), ..AlbumCheck::default() };
    let mut targets = BTreeSet::new();
    for track in tracks {
        let target = target_for(source, dest, track);
        targets.insert(target.clone());
        if !target.is_file() {
            found.missing.push(track.to_path_buf());
        } else if is_mp3(track) {
            // FAT and exFAT, common on phones and SD cards, store times in 2 s steps.
            if modified(track)? > modified(&target)? + MTIME_SLACK {
                found.retagged.push(track.to_path_buf());
            }
        } else {
            let (flac, opus) = (audio::flac_fingerprint(track)?, audio::opus_fingerprint(&target)?);
            if (flac.duration - opus.duration).abs() > MAX_DURATION_DRIFT {
                found.changed.push(track.to_path_buf());
            } else if flac.comments != opus.comments {
                found.retagged.push(track.to_path_buf());
            }
        }
    }
    let folder = dest.join(relative);
    for entry in fs::read_dir(&folder).with_context(|| format!("read {}", folder.display()))? {
        let entry = entry?;
        let path = entry.path();
        if is_encoded_audio(&path) && !targets.contains(&path) {
            found.extra.push(path);
        } else if is_lyrics(&path) && !source.join(relative).join(entry.file_name()).is_file() {
            found.stale_lyrics.push(path);
        }
    }
    found.extra.sort();
    found.stale_lyrics.sort();
    Ok(found)
}

/// How much newer a source MP3 must be than its copy to count as changed.
const MTIME_SLACK: std::time::Duration = std::time::Duration::from_secs(2);

fn modified(path: &Path) -> Result<std::time::SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).with_context(|| format!("read {}", path.display()))
}

fn is_encoded_audio(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    !name.starts_with('.') && (name.ends_with(".opus") || name.ends_with(".mp3")) && path.is_file()
}

fn is_lyrics(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    !name.starts_with('.') && name.ends_with(".lrc") && path.is_file()
}

/// Destination folders holding encoded audio for which the source has no album.
pub fn orphans(dest: &Path, albums: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let visible = |e: &walkdir::DirEntry| e.depth() == 0 || !e.file_name().to_string_lossy().starts_with('.');
    let mut found = Vec::new();
    for entry in WalkDir::new(dest).min_depth(1).sort_by_file_name().into_iter().filter_entry(visible).flatten() {
        if !entry.file_type().is_dir() {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(dest) else { continue };
        if albums.contains(relative) {
            continue;
        }
        let has_audio =
            fs::read_dir(entry.path()).is_ok_and(|entries| entries.flatten().any(|e| is_encoded_audio(&e.path())));
        if has_audio {
            found.push(relative.to_path_buf());
        }
    }
    found
}

/// What `fix` did to one album.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Fixed {
    pub retagged: usize,
    pub removed: usize,
    pub marked: bool,
}

/// Brings one album up to date: copies tags, deletes extra tracks (and their `.lrc`), and
/// marks the album unfinished when tracks are missing or have new audio, so the next encode
/// run encodes just those. Errors stop at the first failing file; the rest stays as it was.
pub fn fix(source: &Path, dest: &Path, album: &AlbumCheck) -> Result<Fixed> {
    let mut done = Fixed::default();
    let folder = dest.join(&album.relative);
    if album.needs_encode() {
        // The marker goes first: if anything below fails, the next run still finishes the album.
        atomic_write(&folder.join(INCOMPLETE_MARKER), MARKER_TEXT.as_bytes())?;
        for track in &album.changed {
            let target = target_for(source, dest, track);
            fs::remove_file(&target).with_context(|| format!("delete {}", target.display()))?;
        }
        done.marked = true;
    }
    for track in &album.retagged {
        let target = target_for(source, dest, track);
        if is_mp3(track) {
            // The copy gets the source's tags and loses its gain tags, so the next gain run
            // rescans this album in the destination.
            rewrite(&target, |staged| {
                copy_file(track, staged)?;
                audio::strip_mp3_gain_tags(staged)
            })?;
        } else {
            rewrite(&target, |staged| {
                copy_file(&target, staged)?;
                audio::sync_opus_tags(track, staged)
            })?;
        }
        done.retagged += 1;
    }
    for extra in &album.extra {
        fs::remove_file(extra).with_context(|| format!("delete {}", extra.display()))?;
        let lrc = extra.with_extension("lrc");
        if lrc.is_file() {
            fs::remove_file(&lrc).with_context(|| format!("delete {}", lrc.display()))?;
        }
        done.removed += 1;
    }
    for lrc in &album.stale_lyrics {
        // An extra track's sidecar may already be gone with it.
        if lrc.is_file() {
            fs::remove_file(lrc).with_context(|| format!("delete {}", lrc.display()))?;
            done.removed += 1;
        }
    }
    Ok(done)
}

/// Builds a new version of `path` in a temporary file next to it and replaces `path` with it
/// in one step, so a crash never leaves a half-written track.
fn rewrite(path: &Path, build: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let parent = path.parent().context("no parent folder")?;
    let suffix = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let staged = tempfile::Builder::new().prefix(".korg-").suffix(&suffix).tempfile_in(parent)?.into_temp_path();
    build(&staged)?;
    staged.persist(path).map_err(|e| e.error).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_extra_tracks_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let (source, dest) = (dir.path().join("src"), dir.path().join("dst"));
        let album = source.join("a");
        fs::create_dir_all(&album).unwrap();
        fs::create_dir_all(dest.join("a")).unwrap();
        let (one, two) = (album.join("01 One.mp3"), album.join("02 Two.mp3"));
        fs::write(&one, "1").unwrap();
        fs::write(&two, "2").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(dest.join("a/01 One.mp3"), "1").unwrap();
        fs::write(dest.join("a/02 Old name.mp3"), "2").unwrap();
        fs::write(dest.join("a/02 Old name.lrc"), "[00:01.00] x").unwrap();
        fs::write(dest.join("a/cover.jpg"), "x").unwrap();
        let found = check_album(&source, &dest, Path::new("a"), &[&one, &two]).unwrap();
        assert_eq!(found.missing, std::slice::from_ref(&two));
        assert_eq!(found.extra, [dest.join("a/02 Old name.mp3")]);
        assert!(found.retagged.is_empty() && found.changed.is_empty());

        let done = fix(&source, &dest, &found).unwrap();
        assert_eq!(done, Fixed { retagged: 0, removed: 1, marked: true });
        assert!(dest.join("a").join(INCOMPLETE_MARKER).is_file());
        assert!(!dest.join("a/02 Old name.mp3").exists() && !dest.join("a/02 Old name.lrc").exists());
        assert!(dest.join("a/cover.jpg").exists());
    }

    #[test]
    fn lyrics_gone_from_the_source_are_found_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let (source, dest) = (dir.path().join("src"), dir.path().join("dst"));
        fs::create_dir_all(source.join("a")).unwrap();
        fs::create_dir_all(dest.join("a")).unwrap();
        let (one, two) = (source.join("a/01.mp3"), source.join("a/02.mp3"));
        for track in [&one, &two] {
            fs::write(track, "x").unwrap();
            fs::write(dest.join("a").join(track.file_name().unwrap()), "x").unwrap();
        }
        fs::write(source.join("a/01.lrc"), "[00:01.00] kept").unwrap();
        fs::write(dest.join("a/01.lrc"), "[00:01.00] kept").unwrap();
        fs::write(dest.join("a/02.lrc"), "plain text the source dropped").unwrap();
        let found = check_album(&source, &dest, Path::new("a"), &[&one, &two]).unwrap();
        assert_eq!(found.stale_lyrics, [dest.join("a/02.lrc")]);
        assert!(!found.is_clean() && !found.needs_encode());
        assert_eq!(fix(&source, &dest, &found).unwrap(), Fixed { retagged: 0, removed: 1, marked: false });
        assert!(!dest.join("a/02.lrc").exists() && dest.join("a/01.lrc").exists());
    }

    #[test]
    fn a_newer_mp3_source_counts_as_retagged() {
        let dir = tempfile::tempdir().unwrap();
        let (source, dest) = (dir.path().join("src"), dir.path().join("dst"));
        fs::create_dir_all(source.join("a")).unwrap();
        fs::create_dir_all(dest.join("a")).unwrap();
        let track = source.join("a/01.mp3");
        let copy = dest.join("a/01.mp3");
        fs::write(&copy, "old").unwrap();
        fs::write(&track, "new").unwrap();
        let set = |path: &Path, ago: u64| {
            let when = std::time::SystemTime::now() - std::time::Duration::from_secs(ago);
            fs::File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
        };
        // Within the 2 s a FAT file system may round to: unchanged.
        set(&copy, 11);
        set(&track, 10);
        assert!(check_album(&source, &dest, Path::new("a"), &[&track]).unwrap().retagged.is_empty());
        set(&copy, 60);
        let found = check_album(&source, &dest, Path::new("a"), &[&track]).unwrap();
        assert_eq!(found.retagged, [track]);
    }

    #[test]
    fn orphans_are_folders_with_audio_but_no_source_album() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path();
        for path in ["kept/a/01.opus", "gone/b/01.opus", "gone/cover-only/cover.jpg", ".hidden/x/01.opus"] {
            let path = dest.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x").unwrap();
        }
        let albums = BTreeSet::from([PathBuf::from("kept/a")]);
        assert_eq!(orphans(dest, &albums), [PathBuf::from("gone/b")]);
    }
}
