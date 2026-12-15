//! Step 4: ReplayGain through `rsgain`, plus the temporary path shortening some albums need.
//!
//! Long album paths that only encoded through a short-path retry would trip `rsgain` too.
//! Those albums are renamed to short names for the scan and renamed back afterwards. Every
//! rename is journaled first, so an interrupted run can be undone with `korg restore-names`.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use uuid::Uuid;

use crate::fsutil::atomic_write;

const AUDIO_EXTENSIONS: [&str; 3] = ["flac", "mp3", "opus"];

/// Location of the rename journal: one fixed file per user, so `restore-names` needs no arguments.
pub fn journal_path() -> PathBuf {
    crate::fsutil::state_file("renames.json")
}

/// The journal is one file for all libraries, so only one korg may shorten names, restore
/// them, or tell the user to restore them at a time. `None` when another korg holds it:
/// that run restores its own renames when it ends.
pub fn lock_journal(journal: &Path) -> Result<Option<crate::fsutil::LibraryLock>> {
    crate::fsutil::try_lock(&journal.with_file_name("locks"), journal)
}

type Operations = Vec<[String; 2]>;

fn save(journal: &Path, operations: &Operations) -> Result<()> {
    atomic_write(journal, &serde_json::to_vec_pretty(operations)?)
}

fn short_name() -> String {
    Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// Gives the affected albums short directory and file names in both libraries.
///
/// `affected` holds album paths relative to the library roots. Albums stay together
/// (including MP3s and sidecars) so album gain is still computed across the whole album.
pub fn shorten_for_replaygain(source: &Path, dest: &Path, affected: &BTreeSet<PathBuf>, journal: &Path) -> Result<()> {
    let mut operations = Operations::new();
    save(journal, &operations)?;
    let mut movement = |old: &Path, new: &Path| -> Result<()> {
        if occupied(new)? {
            bail!("{} already exists", new.display());
        }
        let record = |path: &Path| {
            path.to_str()
                .map(String::from)
                .with_context(|| format!("Cannot record a non-UTF-8 path: {}", path.display()))
        };
        operations.push([record(old)?, record(new)?]);
        save(journal, &operations)?;
        fs::rename(old, new).with_context(|| format!("rename {} -> {}", old.display(), new.display()))
    };
    // Deepest first, in case folders with tracks are nested.
    let mut albums: Vec<&PathBuf> = affected.iter().collect();
    albums.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for relative in albums {
        for root in [source, dest] {
            let album = root.join(relative);
            if !album.is_dir() {
                continue;
            }
            let short_album = if album == root {
                album
            } else {
                let short = root.join(format!(".rg-{}", short_name()));
                movement(&album, &short)?;
                short
            };
            let mut files: Vec<PathBuf> = fs::read_dir(&short_album)?
                .collect::<std::io::Result<Vec<_>>>()?
                .into_iter()
                .map(|e| e.path())
                .collect();
            files.sort();
            for track in files {
                let extension = track.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
                if track.is_file() && AUDIO_EXTENSIONS.contains(&extension.as_str()) {
                    movement(&track, &short_album.join(format!("{}.{extension}", short_name())))?;
                }
            }
        }
    }
    Ok(())
}

// A dangling symlink also occupies a name. Never treat an I/O error as absence.
fn occupied(path: &Path) -> std::io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Undoes the journaled renames in reverse order and removes the journal.
/// A collision stops the process and keeps the journal; foreign files are never overwritten.
pub fn restore_names(journal: &Path) -> Result<()> {
    let mut operations: Operations =
        serde_json::from_slice(&fs::read(journal)?).with_context(|| format!("parse {}", journal.display()))?;
    while let Some([old, new]) = operations.last().cloned() {
        let (old_path, new_path) = (Path::new(&old), Path::new(&new));
        if occupied(new_path)? {
            if occupied(old_path)? {
                bail!("Restore collision: {old}; journal: {}", journal.display());
            }
            fs::rename(new_path, old_path).with_context(|| format!("restore {old}"))?;
        } else if !occupied(old_path)? {
            bail!("Cannot restore missing path: {new}; journal: {}", journal.display());
        }
        operations.pop();
        save(journal, &operations)?;
    }
    fs::remove_file(journal)?;
    Ok(())
}

/// Arguments for the two ReplayGain scans: the source library, then the Opus library.
///
/// Unless `rescan` is set, `-S` skips folders whose tracks all have gain tags already, so only
/// new or unfinished albums are scanned. rsgain still rescans a whole folder when any one of
/// its tracks lacks tags, so album gain stays correct.
pub fn rsgain_commands(source: &Path, dest: &Path, rescan: bool) -> [Vec<String>; 2] {
    let skip: &[&str] = if rescan { &[] } else { &["-S"] };
    let base = |extra: &[&str], root: &Path| -> Vec<String> {
        // The parallel scheduler in rsgain 3.8 can hang even on a second, empty scan.
        ["easy"]
            .into_iter()
            .chain(skip.iter().copied())
            .chain(extra.iter().copied())
            .map(String::from)
            .chain([root.display().to_string()])
            .collect()
    };
    [base(&[], source), base(&["-p", "opus"], dest)]
}

/// Runs one `rsgain` scan with its output going straight to the terminal.
pub fn run_rsgain(rsgain: &Path, args: &[String]) -> Result<()> {
    run_scan(rsgain, args, false, || false)
}

pub(crate) fn run_scan(rsgain: &Path, args: &[String], machine: bool, cancelled: impl Fn() -> bool) -> Result<()> {
    let mut command = Command::new(rsgain);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A wrapper may start another process that inherits both pipes.
        command.process_group(0);
    }
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("start {}", rsgain.display()))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let activity = Mutex::new(Instant::now());
    std::thread::scope(|scope| {
        scope.spawn(|| relay(stdout, (!machine).then(std::io::stdout), &activity));
        scope.spawn(|| relay(stderr, Some(std::io::stderr()), &activity));
        monitor(&mut child, &activity, Duration::from_secs(600), cancelled)
    })
}

fn relay(mut input: impl Read, mut output: Option<impl Write>, activity: &Mutex<Instant>) {
    let mut bytes = [0; 8192];
    while let Ok(n) = input.read(&mut bytes) {
        if n == 0 {
            break;
        }
        *activity.lock().unwrap() = Instant::now();
        if let Some(out) = &mut output {
            let _ = out.write_all(&bytes[..n]).and_then(|_| out.flush());
        }
    }
}

fn monitor(
    child: &mut Child,
    activity: &Mutex<Instant>,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> Result<()> {
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let stop = cancelled();
        if stop || activity.lock().unwrap().elapsed() >= timeout {
            // Give the scanner a chance to finish writing tags before forcing exit.
            #[cfg(unix)]
            {
                use nix::sys::signal::{Signal, killpg};
                let _ = killpg(nix::unistd::Pid::from_raw(child.id() as i32), Signal::SIGINT);
            }
            let grace = Instant::now();
            while child.try_wait()?.is_none() {
                if grace.elapsed() >= Duration::from_secs(2) {
                    #[cfg(unix)]
                    {
                        use nix::sys::signal::{Signal, killpg};
                        let _ = killpg(nix::unistd::Pid::from_raw(child.id() as i32), Signal::SIGKILL);
                    }
                    let _ = child.kill();
                    child.wait()?;
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if stop {
                bail!("ReplayGain cancelled");
            }
            bail!("No output from rsgain for {} seconds. Wait for korg to finish, then retry.", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if !status.success() {
        bail!("rsgain exited with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_restore_without_changing_album_members() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (src, dst) = (root.join("src"), root.join("dst"));
        let relative = PathBuf::from("artist/album");
        let mut expected = Vec::new();
        for library in [&src, &dst] {
            let album = library.join(&relative);
            fs::create_dir_all(&album).unwrap();
            for name in ["long track.flac", "another.mp3", "cover.jpg", "long track.lrc"] {
                let path = album.join(name);
                fs::write(&path, name).unwrap();
                expected.push((path, name));
            }
        }
        let journal = root.join("renames.json");
        shorten_for_replaygain(&src, &dst, &BTreeSet::from([relative.clone()]), &journal).unwrap();
        for library in [&src, &dst] {
            assert!(!library.join(&relative).exists());
            let staged: Vec<_> = fs::read_dir(library)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(".rg-"))
                .collect();
            assert_eq!(staged.len(), 1);
            let count = |ext: &str| {
                fs::read_dir(&staged[0])
                    .unwrap()
                    .filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == ext))
                    .count()
            };
            assert_eq!((count("flac"), count("mp3"), count("jpg"), count("lrc")), (1, 1, 1, 1));
        }
        restore_names(&journal).unwrap();
        assert!(!journal.exists());
        for (path, content) in expected {
            assert_eq!(fs::read_to_string(path).unwrap(), content);
        }
    }

    #[test]
    fn restore_stops_on_collision_and_keeps_journal() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("renames.json");
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        fs::write(&old, "foreign").unwrap();
        fs::write(&new, "ours").unwrap();
        save(&journal, &vec![[old.display().to_string(), new.display().to_string()]]).unwrap();
        assert!(restore_names(&journal).is_err());
        assert!(journal.exists());
        assert_eq!(fs::read_to_string(&old).unwrap(), "foreign");
        assert_eq!(fs::read_to_string(&new).unwrap(), "ours");
    }

    #[test]
    fn root_level_album_is_not_moved() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        for library in [&src, &dst] {
            fs::create_dir_all(library).unwrap();
            fs::write(library.join("a.flac"), "x").unwrap();
        }
        let journal = dir.path().join("j.json");
        shorten_for_replaygain(&src, &dst, &BTreeSet::from([PathBuf::new()]), &journal).unwrap();
        assert!(src.is_dir() && dst.is_dir());
        assert!(!src.join("a.flac").exists());
        restore_names(&journal).unwrap();
        assert!(src.join("a.flac").exists() && dst.join("a.flac").exists());
    }

    #[test]
    fn only_one_korg_holds_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("korg").join("renames.json");
        let held = lock_journal(&journal).unwrap().expect("free");
        assert!(lock_journal(&journal).unwrap().is_none());
        drop(held);
        assert!(lock_journal(&journal).unwrap().is_some());
    }

    #[test]
    fn rsgain_arguments_match_the_two_scans() {
        let [first, second] = rsgain_commands(Path::new("/s"), Path::new("/d"), false);
        assert_eq!(first, ["easy", "-S", "/s"]);
        assert_eq!(second, ["easy", "-S", "-p", "opus", "/d"]);
        let [first, second] = rsgain_commands(Path::new("/s"), Path::new("/d"), true);
        assert_eq!(first, ["easy", "/s"]);
        assert_eq!(second, ["easy", "-p", "opus", "/d"]);
    }

    #[cfg(unix)]
    #[test]
    fn silent_scanner_that_ignores_interrupt_is_reaped() {
        use std::os::unix::process::CommandExt;
        let mut child = Command::new("sh").args(["-c", "trap '' INT; exec sleep 30"]).process_group(0).spawn().unwrap();
        let start = Instant::now();
        let err = monitor(&mut child, &Mutex::new(start), Duration::from_millis(200), || false).unwrap_err();
        assert!(err.to_string().contains("No output"));
        assert!(child.try_wait().unwrap().is_some());
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn dangling_link_blocks_restore_until_collision_is_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("renames.json");
        let old = dir.path().join("old");
        let new = dir.path().join("new");
        std::os::unix::fs::symlink("missing", &old).unwrap();
        fs::write(&new, "audio").unwrap();
        save(&journal, &vec![[old.display().to_string(), new.display().to_string()]]).unwrap();
        assert!(restore_names(&journal).is_err());
        assert!(old.is_symlink() && journal.exists());
        fs::remove_file(&old).unwrap();
        restore_names(&journal).unwrap();
        assert_eq!(fs::read_to_string(old).unwrap(), "audio");
        assert!(!journal.exists());
    }
}
