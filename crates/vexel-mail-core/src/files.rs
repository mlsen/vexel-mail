//! Local files used by the mail client and the background worker.

use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

/// Users may choose a symlink to a file. Check its open target before
/// reading anything, including when a path changed since the picker closed.
pub fn open_regular(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

/// Enforce the caller's existing size limit before allocating and while
/// reading. A file can grow while a draft is being assembled.
pub(crate) fn read_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = open_regular(path)?;
    let len = file.metadata()?.len();
    if len > limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut bytes = Vec::new();
    let capacity = usize::try_from(len).map_err(|_| io::ErrorKind::FileTooLarge)?;
    bytes
        .try_reserve_exact(capacity)
        .map_err(io::Error::other)?;
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(bytes)
}

/// Publish one cached attachment, preserving its filename but never importing
/// permissions from the original. Each numbered folder belongs to a single
/// attachment. A failed transfer leaves the previous copy intact.
pub fn cache_attachment(
    dir: &Path,
    index: usize,
    name: &str,
    mut source: impl Read,
) -> io::Result<std::path::PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    if Path::new(name).file_name().is_none_or(|file| file != name) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let slot = dir.join(index.to_string());
    for parent in [dir, slot.as_path()] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        if !parent.symlink_metadata()?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
    }
    let path = slot.join(name);
    let mut tmp = tempfile::NamedTempFile::new_in(&slot)?;
    io::copy(&mut source, &mut tmp)?;
    tmp.persist(&path)?;
    Ok(path)
}

/// Replace a private file only once all data has been written and synced.
/// GUI, daemon and parallel threads must never share a staging file.
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_regular_files_up_to_the_limit_without_waiting_on_pipes() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("item");
        let alias = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        fs::write(&path, b"abcd").unwrap();
        assert_eq!(read_file(&alias, 4).unwrap(), b"abcd");
        assert_eq!(
            read_file(&path, 3).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(
            read_file(&alias, 4).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(read_file(dir.path(), 42).is_err());
    }

    #[test]
    fn interrupted_cache_writes_keep_the_old_file_and_never_follow_links() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("transfer interrupted"))
            }
        }
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("outbox-1");
        let target = cache_attachment(&dir, 0, "plan", &b"original"[..]).unwrap();
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o077, 0);
        let partial = b"partial".as_slice().chain(Broken);
        assert!(cache_attachment(&dir, 0, "plan", partial).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(fs::read_dir(dir.join("0")).unwrap().count(), 1);
        let unrelated = dir.join("notes");
        fs::rename(&target, &unrelated).unwrap();
        symlink(&unrelated, &target).unwrap();
        cache_attachment(&dir, 0, "plan", &b"new"[..]).unwrap();
        assert_eq!(fs::read(&unrelated).unwrap(), b"original");
        assert_eq!(fs::read(&target).unwrap(), b"new");
        symlink(base.path(), dir.join("1")).unwrap();
        assert!(cache_attachment(&dir, 1, "other", &b"data"[..]).is_err());
        assert!(cache_attachment(&dir, 0, "../other", &b"data"[..]).is_err());
        assert!(!base.path().join("other").exists());
    }

    #[test]
    fn concurrent_updates_do_not_share_temporary_files_or_follow_links() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("draft.json");
        let other = dir.path().join("other");
        fs::write(&other, "preserve").unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let (path, start) = (&path, &start);
                scope.spawn(move || {
                    start.wait();
                    write_private(path, &[i; 4096]).unwrap();
                });
            }
        });
        let result = fs::read(&path).unwrap();
        assert_eq!(result, vec![result[0]; 4096]);
        assert_eq!(fs::read_to_string(other).unwrap(), "preserve");
        let directory = dir.path().join("not-a-file");
        fs::create_dir(&directory).unwrap();
        assert!(write_private(&directory, b"cannot replace this").is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn write_atomic_replaces_content_with_private_mode() {
        let dir = std::env::temp_dir().join(format!("vexel-mail-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("secrets.toml");
        write_private(&path, b"a = 1\n").unwrap();
        write_private(&path, b"a = 2\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "a = 2\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // No temp files left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
