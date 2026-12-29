//! Small filesystem helpers shared by every step.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};

pub(crate) const TEMP_PREFIX: &str = ".korg-tmp-";

/// Writes `data` to `path` through a temporary file in the same directory, so readers
/// never see a half-written file and an existing file is replaced in one step.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    stage(path, data)?.persist(path).map_err(|e| e.error).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

/// Stage a write beside its target so callers can also set permissions or refuse overwrites.
pub(crate) fn stage(path: &Path, mut data: impl Read) -> Result<tempfile::NamedTempFile> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempfile_in(parent)
        .with_context(|| format!("create temp file in {}", parent.display()))?;
    io::copy(&mut data, &mut tmp)?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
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
    files: Vec<fs::File>,
}

impl Drop for LibraryLock {
    fn drop(&mut self) {
        // Between fork and exec, a child can still hold a copy of the descriptor.
        // Closing our copy alone would leave the next run briefly locked out.
        for file in &self.files {
            let _ = file.unlock();
        }
    }
}

/// Stable 64-bit FNV-1a hash, used to name lock files after the folder they guard.
fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3))
}

/// Locks each of `folders` (resolved paths) through a lock file in `lock_dir`, so a second
/// korg working on the same library stops instead of racing the first one.
pub fn lock_libraries(lock_dir: &Path, folders: &[&Path]) -> Result<LibraryLock> {
    // A fetch scoped to one album must conflict with an import of its parent library.
    // Shared locks on ancestors still let two independent libraries run side by side.
    let mut keys = BTreeMap::new();
    for &folder in folders {
        keys.insert(folder, true);
        for parent in folder.ancestors().skip(1) {
            keys.entry(parent).or_insert(false);
        }
    }
    let mut locked = LibraryLock { files: Vec::new() };
    for (folder, exclusive) in keys {
        match lock_file(lock_dir, folder, exclusive)? {
            Some(file) => locked.files.push(file),
            None => anyhow::bail!("another korg is already working on {}", folder.display()),
        }
    }
    Ok(locked)
}

/// Takes the lock named after `key`, or returns `None` when another process holds it.
pub fn try_lock(lock_dir: &Path, key: &Path) -> Result<Option<LibraryLock>> {
    Ok(lock_file(lock_dir, key, true)?.map(|file| LibraryLock { files: vec![file] }))
}

/// Writers in independent libraries still share per-user state.
pub(crate) fn lock_state(path: &Path) -> Result<LibraryLock> {
    try_lock(&path.with_file_name("locks"), path)?
        .with_context(|| format!("Another korg is updating {}", path.display()))
}

fn lock_file(lock_dir: &Path, key: &Path, exclusive: bool) -> Result<Option<fs::File>> {
    fs::create_dir_all(lock_dir).with_context(|| format!("create {}", lock_dir.display()))?;
    let name = format!("{:016x}.lock", fnv1a(key.as_os_str().as_encoded_bytes()));
    let path = lock_dir.join(name);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let result = if exclusive { file.try_lock() } else { file.try_lock_shared() };
    match result {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(fs::TryLockError::Error(err)) => return Err(err).with_context(|| format!("lock {}", path.display())),
    }
    if exclusive {
        file.set_len(0)?;
        file.write_all(key.display().to_string().as_bytes())?;
    }
    Ok(Some(file))
}

/// Copies a file, creating missing parent directories of the destination.
pub fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    fs::copy(src, dst).with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;
    Ok(())
}

/// Copy a new track without buffering the whole file or replacing an existing track.
pub(crate) fn copy_new(src: &Path, dst: &Path) -> Result<()> {
    let staged = stage(dst, fs::File::open(src)?)?;
    staged.persist_noclobber(dst).map_err(|e| e.error).with_context(|| format!("save {}", dst.display()))?;
    Ok(())
}

/// Compare and copy in chunks. A PDF booklet can be larger than the entire album.
pub(crate) fn sync_asset(src: &Path, dst: &Path, dry_run: bool) -> Result<bool> {
    let mut source = fs::File::open(src)?;
    let present = regular_file(dst)?;
    if present && same_contents(&mut source, fs::File::open(dst)?)? {
        return Ok(false);
    }
    if !dry_run {
        source.rewind()?;
        let staged = stage(dst, source)?;
        let saved = if present { staged.persist(dst) } else { staged.persist_noclobber(dst) };
        saved.map_err(|e| e.error).with_context(|| format!("save {}", dst.display()))?;
    }
    Ok(true)
}

fn same_contents(a: &mut fs::File, mut b: fs::File) -> io::Result<bool> {
    let mut remaining = a.metadata()?.len();
    if remaining != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut left, mut right) = ([0; 32 * 1024], [0; 32 * 1024]);
    while remaining > 0 {
        let n = remaining.min(left.len() as u64) as usize;
        a.read_exact(&mut left[..n])?;
        b.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
        remaining -= n as u64;
    }
    Ok(true)
}

/// Absolute, symlink-free path that also works for locations that do not exist yet:
/// the nearest existing ancestor is canonicalized and the remaining parts appended.
/// On Windows `dunce` avoids the `\\?\` prefix that external tools may reject.
pub fn resolve_path(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
    // Let the OS resolve a symlink before the ".." that follows it.
    match dunce::canonicalize(&absolute) {
        Ok(path) => return Ok(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("resolve {}", absolute.display())),
    }
    let mut resolved = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            Component::Normal(name) => {
                resolved.push(name);
                if entry_type(&resolved)?.is_some() {
                    resolved =
                        dunce::canonicalize(&resolved).with_context(|| format!("resolve {}", resolved.display()))?;
                }
            }
            other => resolved.push(other),
        }
    }
    Ok(resolved)
}

/// A link, even a dangling one, occupies its name. Only a missing entry means absence.
fn entry_type(path: &Path) -> Result<Option<fs::FileType>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta.file_type())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("inspect {}", path.display())),
    }
}

/// Never follow a link when looking for an output to update or remove.
pub(crate) fn regular_file(path: &Path) -> Result<bool> {
    let Some(kind) = entry_type(path)? else { return Ok(false) };
    ensure!(kind.is_file(), "Expected a regular file at {}", path.display());
    Ok(true)
}

/// A resolved library root may be an explicit link. Paths *inside* the library must
/// stay there, including intermediate directories such as an artist's folder.
pub(crate) fn library_folder(root: &Path, relative: &Path) -> Result<bool> {
    if relative.as_os_str().is_empty() {
        return Ok(root.try_exists()?);
    }
    ensure!(
        relative.components().all(|part| matches!(part, Component::Normal(_))),
        "Invalid album path: {}",
        relative.display()
    );
    let mut path = root.to_path_buf();
    for part in relative.components() {
        path.push(part);
        let Some(kind) = entry_type(&path)? else { return Ok(false) };
        ensure!(kind.is_dir(), "Expected a directory without links at {}", path.display());
    }
    Ok(true)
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

    #[cfg(unix)]
    #[test]
    fn resolve_follows_links_before_parent_components_and_rejects_broken_links() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(root.join("real/sub")).unwrap();
        symlink(root.join("real/sub"), root.join("alias")).unwrap();
        assert_eq!(resolve_path(&root.join("alias/..")).unwrap(), root.join("real"));
        assert_eq!(resolve_path(&root.join("alias/../new")).unwrap(), root.join("real/new"));
        symlink(root.join("absent"), root.join("broken")).unwrap();
        assert!(resolve_path(&root.join("broken/new")).is_err());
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

    #[cfg(unix)]
    #[test]
    fn releasing_a_lock_does_not_wait_for_inherited_descriptors() {
        let dir = tempfile::tempdir().unwrap();
        let key = Path::new("renames.json");
        let lock = try_lock(dir.path(), key).unwrap().unwrap();
        let _inherited = lock.files[0].try_clone().unwrap();
        drop(lock);
        assert!(try_lock(dir.path(), key).unwrap().is_some());
    }

    #[test]
    fn library_and_album_writers_conflict_in_either_order_but_siblings_can_run() {
        let dir = tempfile::tempdir().unwrap();
        let locks = dir.path().join("locks");
        let library = dir.path().join("music");
        let album = library.join("artist/album");
        let other = library.join("artist/other");
        let held = lock_libraries(&locks, &[&album]).unwrap();
        assert!(lock_libraries(&locks, &[&library]).is_err());
        lock_libraries(&locks, &[&other]).unwrap();
        drop(held);
        let _held = lock_libraries(&locks, &[&library]).unwrap();
        assert!(lock_libraries(&locks, &[&album]).is_err());
        lock_libraries(&locks, &[&dir.path().join("different")]).unwrap();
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

    #[test]
    fn asset_writes_are_incremental_even_when_only_the_last_byte_changed() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("booklet.pdf");
        let dst = dir.path().join("album/booklet.pdf");
        let mut bytes = vec![3; 128 * 1024 + 1];
        fs::write(&src, &bytes).unwrap();
        assert!(sync_asset(&src, &dst, true).unwrap());
        assert!(!dst.parent().unwrap().exists());
        assert!(sync_asset(&src, &dst, false).unwrap());
        assert!(!sync_asset(&src, &dst, false).unwrap());
        *bytes.last_mut().unwrap() = 4;
        fs::write(&src, &bytes).unwrap();
        assert!(sync_asset(&src, &dst, true).unwrap());
        assert_ne!(fs::read(&dst).unwrap().last(), Some(&4));
        assert!(sync_asset(&src, &dst, false).unwrap());
        assert!(fs::read(&dst).unwrap() == bytes);
        fs::write(&src, []).unwrap();
        assert!(sync_asset(&src, &dst, false).unwrap());
        assert!(!sync_asset(&src, &dst, false).unwrap());
    }

    #[test]
    fn copying_a_new_track_never_overwrites_a_file_that_appeared_mid_run() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("input"), dir.path().join("output"));
        fs::write(&src, "original").unwrap();
        copy_new(&src, &dst).unwrap();
        fs::write(&src, "second").unwrap();
        assert!(copy_new(&src, &dst).is_err());
        assert_eq!(fs::read(&dst).unwrap(), b"original");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
