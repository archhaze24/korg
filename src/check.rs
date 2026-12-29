//! `korg check`: compare the encoded library with the source and, with `--fix`, bring it up
//! to date without re-encoding what did not change.
//!
//! For every album already in the destination it finds tracks that are missing there, Opus
//! files whose FLAC got new tags or new audio, MP3 copies older than their source, and
//! destination tracks without a source track (a track renamed in Picard shows up as one
//! missing and one extra track). Destination folders without a source album are reported
//! but never deleted: with a source folder that is emptied after each run, that would be the
//! whole library.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use walkdir::WalkDir;

use crate::audio;
use crate::encode::MAX_DURATION_DRIFT;
use crate::fsutil::{TEMP_PREFIX, atomic_write, copy_file, library_folder, regular_file};
use crate::pipeline::{INCOMPLETE_MARKER, MARKER_TEXT, is_mp3, is_track, target_for};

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
    library_folder(dest, relative)?;
    let mut found = AlbumCheck { relative: relative.to_path_buf(), ..AlbumCheck::default() };
    let mut targets = BTreeSet::new();
    for track in tracks {
        let target = target_for(source, dest, track);
        ensure!(targets.insert(target.clone()), "Multiple sources for {}", target.display());
        if !regular_file(&target)? {
            found.missing.push(track.to_path_buf());
            continue;
        }
        if is_mp3(track) {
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
    for track in &found.missing {
        targets.remove(&target_for(source, dest, track));
    }
    let folder = dest.join(relative);
    let original = source.join(relative);
    for entry in fs::read_dir(&original).with_context(|| format!("read {}", original.display()))? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        // The source walk intentionally skips links. Their outputs are not safe to delete.
        let kind = entry.file_type()?;
        if kind.is_symlink() && (is_track(&path) || is_lyrics(&path)) {
            anyhow::bail!("Cannot check for extra files while {} is a link", path.display());
        }
        if kind.is_file() && is_lyrics(&path) {
            let target = folder.join(entry.file_name());
            if regular_file(&target)? {
                targets.insert(target);
            }
        }
    }
    (found.stale_lyrics, found.extra) = unmatched_outputs(&folder, targets)?.into_iter().partition(|p| is_lyrics(p));
    Ok(found)
}

/// Match each expected file that resolved on disk to a distinct directory entry.
pub(crate) fn unmatched_outputs(folder: &Path, mut targets: BTreeSet<PathBuf>) -> Result<Vec<PathBuf>> {
    let mut extras = Vec::new();
    for entry in fs::read_dir(folder).with_context(|| format!("read {}", folder.display()))? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_file() && (is_encoded_audio(&path) || is_lyrics(&path)) && !targets.remove(&path) {
            extras.push(path);
        }
    }
    // A name can resolve on disk even when the directory lists it with different
    // case or Unicode normalization. Never delete that entry as an extra.
    if !targets.is_empty() {
        let mut candidates = BTreeMap::new();
        for (index, extra) in extras.iter().enumerate() {
            // Two hard links are indistinguishable by ID. Stop before deleting either.
            candidates.entry(file_id(extra)?).and_modify(|slot| *slot = None).or_insert(Some(index));
        }
        let mut matched = Vec::with_capacity(targets.len());
        for target in targets {
            let index = candidates
                .remove(&file_id(&target)?)
                .flatten()
                .with_context(|| format!("Cannot match {} to a unique file", target.display()))?;
            matched.push(index);
        }
        matched.sort_unstable();
        for index in matched.into_iter().rev() {
            extras.swap_remove(index);
        }
    }
    extras.sort();
    Ok(extras)
}

/// How much newer a source MP3 must be than its copy to count as changed.
const MTIME_SLACK: std::time::Duration = std::time::Duration::from_secs(2);

fn modified(path: &Path) -> Result<std::time::SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).with_context(|| format!("read {}", path.display()))
}

pub(crate) fn is_encoded_audio(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    !name.starts_with('.') && (name.ends_with(".opus") || name.ends_with(".mp3"))
}

fn is_lyrics(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    !name.starts_with('.') && name.ends_with(".lrc")
}

// Compare the actual paths even if a drive normalizes case or Unicode names.
// Keep file IDs rather than an open directory handle for every album.
#[cfg(unix)]
fn file_id(path: &Path) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(path)?;
    Ok((m.dev(), m.ino()))
}

#[cfg(windows)]
fn file_id(path: &Path) -> Result<(u64, u64)> {
    let m = winapi_util::file::information(winapi_util::Handle::from_path_any(path)?)?;
    Ok((m.volume_serial_number(), m.file_index()))
}

#[cfg(not(any(unix, windows)))]
fn file_id(path: &Path) -> Result<PathBuf> {
    Ok(fs::canonicalize(path)?)
}

/// Check the one-to-one album mapping before a repair. Two source albums
/// sharing a destination would each mark the other's tracks for deletion.
/// Return folders with encoded audio that have no source album.
pub fn orphans(dest: &Path, albums: &BTreeSet<PathBuf>) -> Result<Vec<PathBuf>> {
    orphans_until(dest, albums, || false)
}

pub(crate) fn orphans_until(
    dest: &Path,
    albums: &BTreeSet<PathBuf>,
    cancelled: impl Fn() -> bool,
) -> Result<Vec<PathBuf>> {
    if !dest.try_exists()? {
        return Ok(Vec::new());
    }
    let mut known = BTreeMap::new();
    for (i, relative) in albums.iter().enumerate() {
        if i % 128 == 0 && cancelled() {
            return Ok(Vec::new());
        }
        if library_folder(dest, relative)?
            && let Some(other) = known.insert(file_id(&dest.join(relative))?, relative)
        {
            anyhow::bail!("Albums {} and {} share one destination folder", other.display(), relative.display());
        }
    }
    let visible = |e: &walkdir::DirEntry| e.depth() == 0 || !e.file_name().to_string_lossy().starts_with('.');
    let mut found = BTreeSet::new();
    for (i, entry) in WalkDir::new(dest).into_iter().filter_entry(visible).enumerate() {
        if i % 128 == 0 && cancelled() {
            return Ok(Vec::new());
        }
        let entry = entry?;
        if !entry.file_type().is_file() || !is_encoded_audio(entry.path()) {
            continue;
        }
        let relative = entry.path().parent().context("missing album folder")?.strip_prefix(dest)?;
        if !albums.contains(relative) {
            found.insert(relative.to_path_buf());
        }
    }
    let mut orphans = Vec::new();
    for (i, relative) in found.into_iter().enumerate() {
        if i % 128 == 0 && cancelled() {
            return Ok(Vec::new());
        }
        if !known.contains_key(&file_id(&dest.join(&relative))?) {
            orphans.push(relative);
        }
    }
    Ok(orphans)
}

/// What `fix` did to one album.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Fixed {
    pub retagged: usize,
    pub removed: usize,
    pub marked: bool,
}

/// Brings one album up to date: copies tags, deletes extra tracks and stale lyrics, and
/// marks the album unfinished when tracks are missing or have new audio, so the next encode
/// run encodes just those. Errors stop at the first failing file; the rest stays as it was.
pub fn fix(source: &Path, dest: &Path, album: &AlbumCheck) -> Result<Fixed> {
    library_folder(dest, &album.relative)?;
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
    // A replacement in another format can still use the same lyrics.
    for path in album.extra.iter().chain(&album.stale_lyrics) {
        fs::remove_file(path).with_context(|| format!("delete {}", path.display()))?;
        done.removed += 1;
    }
    Ok(done)
}

/// Builds a new version of `path` in a temporary file next to it and replaces `path` with it
/// in one step, so a crash never leaves a half-written track.
fn rewrite(path: &Path, build: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let parent = path.parent().context("no parent folder")?;
    let suffix = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let staged = tempfile::Builder::new().prefix(TEMP_PREFIX).suffix(&suffix).tempfile_in(parent)?.into_temp_path();
    build(&staged)?;
    staged.persist(path).map_err(|e| e.error).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_missing_tracks_with_one_target_block_repairs() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let dest = dir.path().join("dest");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&dest).unwrap();
        let tracks = [&source.join("new.flac"), &source.join("new.FLAC")];
        let err = check_album(&source, &dest, Path::new(""), &tracks).unwrap_err();
        assert!(err.to_string().contains("Multiple sources"));
    }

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
        assert_eq!(done, Fixed { retagged: 0, removed: 2, marked: true });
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
    fn an_extra_track_does_not_own_the_lyrics_of_its_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let (source, dest) = (dir.path().join("src"), dir.path().join("dst"));
        for root in [&source, &dest] {
            fs::create_dir_all(root.join("a")).unwrap();
            fs::write(root.join("a/01.mp3"), "current").unwrap();
            fs::write(root.join("a/01.lrc"), "[00:01.00] current").unwrap();
        }
        fs::write(dest.join("a/01.opus"), "old").unwrap();
        let track = source.join("a/01.mp3");
        let result = check_album(&source, &dest, Path::new("a"), &[&track]).unwrap();
        assert!(result.stale_lyrics.is_empty());
        fix(&source, &dest, &result).unwrap();
        assert!(!dest.join("a/01.opus").exists());
        assert_eq!(fs::read_to_string(dest.join("a/01.lrc")).unwrap(), "[00:01.00] current");
    }

    #[test]
    fn ambiguous_hard_links_do_not_pick_an_arbitrary_track_to_delete() {
        let dir = tempfile::tempdir().unwrap();
        let album = dir.path().join("album");
        fs::create_dir(&album).unwrap();
        let alias = dir.path().join("alias.mp3");
        fs::write(&alias, "music").unwrap();
        fs::hard_link(&alias, album.join("one.mp3")).unwrap();
        let targets = BTreeSet::from([alias.clone()]);
        assert!(unmatched_outputs(&album, targets.clone()).unwrap().is_empty());
        fs::hard_link(&alias, album.join("two.mp3")).unwrap();
        assert!(unmatched_outputs(&album, targets).is_err());
    }

    #[test]
    fn case_only_album_renames_and_collisions_respect_the_volume() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path();
        fs::create_dir(dest.join("Old")).unwrap();
        fs::write(dest.join("Old/a.opus"), "keep").unwrap();
        let alternate = PathBuf::from("old");
        let same = dest.join(&alternate).exists();
        let mut albums = BTreeSet::from([alternate]);
        assert_eq!(orphans(dest, &albums).unwrap().is_empty(), same);
        albums.insert(PathBuf::from("Old"));
        assert_eq!(orphans(dest, &albums).is_err(), same);
    }

    #[test]
    fn case_only_renames_respect_the_destination_file_system() {
        let dir = tempfile::tempdir().unwrap();
        let (source, dest) = (dir.path().join("src"), dir.path().join("dst"));
        for root in [&source, &dest] {
            fs::create_dir_all(root).unwrap();
        }
        let track = source.join("Song.mp3");
        let current = dest.join("Song.mp3");
        let old = dest.join("song.mp3");
        fs::write(&track, "current").unwrap();
        fs::write(&old, "current").unwrap();
        let case_sensitive = !current.exists();
        if case_sensitive {
            fs::write(&current, "current").unwrap();
        }
        let result = check_album(&source, &dest, Path::new(""), &[&track]).unwrap();
        assert_eq!(result.extra.len(), usize::from(case_sensitive));
        fix(&source, &dest, &result).unwrap();
        assert!(current.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_skipped_by_the_source_walk_does_not_make_its_output_extra() {
        let dir = tempfile::tempdir().unwrap();
        let (source, dest) = (dir.path().join("src"), dir.path().join("dst"));
        fs::create_dir(&source).unwrap();
        fs::create_dir(&dest).unwrap();
        let kept = source.join("01.mp3");
        fs::write(&kept, "audio").unwrap();
        fs::write(dest.join("01.mp3"), "audio").unwrap();
        fs::write(dest.join("02.opus"), "copy").unwrap();
        std::os::unix::fs::symlink("missing.flac", source.join("02.flac")).unwrap();
        assert!(check_album(&source, &dest, Path::new(""), &[&kept]).is_err());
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
        for path in ["01.mp3", "kept/a/01.opus", "gone/b/01.opus", "gone/cover-only/cover.jpg", ".hidden/x/01.opus"] {
            let path = dest.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x").unwrap();
        }
        let albums = BTreeSet::from([PathBuf::from("kept/a")]);
        assert_eq!(orphans(dest, &albums).unwrap(), [PathBuf::new(), PathBuf::from("gone/b")]);
        assert!(orphans_until(dest, &albums, || true).unwrap().is_empty());
    }
}
