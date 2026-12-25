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
