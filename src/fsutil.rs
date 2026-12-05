//! Small filesystem helpers shared by every step.

use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

/// Writes `data` to `path` through a temporary file in the same directory, so readers
/// never see a half-written file and an existing file is replaced in one step.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".korg-")
        .tempfile_in(parent)
        .with_context(|| format!("create temp file in {}", parent.display()))?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

/// A file in korg's per-user state folder (`~/.local/state/korg` on Linux).
pub fn state_file(name: &str) -> PathBuf {
    let base = dirs::state_dir().or_else(dirs::data_local_dir).unwrap_or_else(std::env::temp_dir);
    base.join("korg").join(name)
}

/// Exclusive locks on library folders, held until dropped. The operating system releases
/// them when the process ends, so a crash leaves no stale lock behind.
#[derive(Debug)]
pub struct LibraryLock {
    _files: Vec<fs::File>,
}

/// Stable 64-bit FNV-1a hash, used to name lock files after the folder they guard.
fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3))
}

/// Locks each of `folders` (resolved paths) through a lock file in `lock_dir`, so a second
/// korg working on the same library stops instead of racing the first one.
pub fn lock_libraries(lock_dir: &Path, folders: &[&Path]) -> Result<LibraryLock> {
    let mut files = Vec::new();
    for folder in folders {
        match try_lock(lock_dir, folder)? {
            Some(lock) => files.extend(lock._files),
            None => anyhow::bail!("another korg is already working on {}", folder.display()),
        }
    }
    Ok(LibraryLock { _files: files })
}

/// Takes the lock named after `key`, or returns `None` when another process holds it.
pub fn try_lock(lock_dir: &Path, key: &Path) -> Result<Option<LibraryLock>> {
    fs::create_dir_all(lock_dir).with_context(|| format!("create {}", lock_dir.display()))?;
    let name = format!("{:016x}.lock", fnv1a(key.as_os_str().as_encoded_bytes()));
    let path = lock_dir.join(name);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(fs::TryLockError::Error(err)) => return Err(err).with_context(|| format!("lock {}", path.display())),
    }
    // For whoever looks at the folder: what this lock is about.
    file.set_len(0)?;
    file.write_all(key.display().to_string().as_bytes())?;
    Ok(Some(LibraryLock { _files: vec![file] }))
}

/// Copies a file, creating missing parent directories of the destination.
pub fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    fs::copy(src, dst).with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;
    Ok(())
}

/// Absolute, symlink-free path that also works for locations that do not exist yet:
/// the nearest existing ancestor is canonicalized and the remaining parts appended.
/// On Windows `dunce` avoids the `\\?\` prefix that external tools may reject.
pub fn resolve_path(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
    // Fold `.` and `..` lexically first so the existence walk below only sees plain names.
    let mut existing = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                existing.pop();
            }
            Component::CurDir => {}
            other => existing.push(other),
        }
    }
    let mut tail = Vec::new();
    while !existing.exists() {
        match existing.file_name() {
            Some(name) => tail.push(name.to_owned()),
            None => break,
        }
        existing.pop();
    }
    let mut resolved = dunce::canonicalize(&existing).with_context(|| format!("resolve {}", existing.display()))?;
    resolved.extend(tail.iter().rev());
    Ok(resolved)
}

/// True when one path is the other or lies inside it.
pub fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_handles_missing_tail() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let resolved = resolve_path(&root.join("a").join("b")).unwrap();
        assert_eq!(resolved, root.join("a").join("b"));
        let dotted = resolve_path(&root.join("a").join("..").join("c")).unwrap();
        assert_eq!(dotted, root.join("c"));
    }

    #[test]
    fn overlap_detects_nesting() {
        assert!(overlaps(Path::new("/a/b"), Path::new("/a")));
        assert!(overlaps(Path::new("/a"), Path::new("/a/b")));
        assert!(overlaps(Path::new("/a"), Path::new("/a")));
        assert!(!overlaps(Path::new("/a/b"), Path::new("/a/c")));
        assert!(!overlaps(Path::new("/ab"), Path::new("/a")));
    }

    #[test]
    fn a_locked_library_cannot_be_locked_twice() {
        let dir = tempfile::tempdir().unwrap();
        let locks = dir.path().join("locks");
        let (a, b) = (Path::new("/music/flac"), Path::new("/music/opus"));
        let held = lock_libraries(&locks, &[a, b]).unwrap();
        let err = lock_libraries(&locks, &[Path::new("/other"), b]).unwrap_err().to_string();
        assert!(err.contains("/music/opus"), "{err}");
        drop(held);
        lock_libraries(&locks, &[a, b]).unwrap();
    }

    #[test]
    fn atomic_write_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x/y.txt");
        atomic_write(&file, b"one").unwrap();
        atomic_write(&file, b"two").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"two");
        let leftovers: Vec<_> = fs::read_dir(file.parent().unwrap()).unwrap().collect();
        assert_eq!(leftovers.len(), 1);
    }
}
