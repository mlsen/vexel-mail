//! Tells the background daemon whether the window is open for the same database.
//!
//! The window holds an exclusive `flock` on `<database>.gui.lock` while it runs; the daemon
//! then leaves syncing notifications, reminders and the outbox to it, so nothing is shown or
//! sent twice. The lock goes away with the process, also when it crashes.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

fn lock_path(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_owned();
    name.push(".gui.lock");
    PathBuf::from(name)
}

/// Held by the window for its lifetime.
pub struct GuiLock(#[allow(dead_code)] File);

/// Takes the window lock for `db_path`; `None` if another window holds it or the file cannot
/// be opened.
pub fn acquire_gui_lock(db_path: &Path) -> Option<GuiLock> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(db_path))
        .ok()?;
    // SAFETY: plain flock on a descriptor this function owns.
    let ok = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    ok.then_some(GuiLock(file))
}

/// True while a window holds the lock for `db_path`.
pub fn gui_running(db_path: &Path) -> bool {
    let Ok(file) = File::open(lock_path(db_path)) else {
        return false;
    };
    // SAFETY: as above; a shared lock we get is released when `file` is dropped.
    let free = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0;
    !free
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_daemon_sees_the_window_lock() {
        let db = std::env::temp_dir().join(format!("vexel-lock-{}.db", uuid::Uuid::new_v4()));
        assert!(!gui_running(&db));
        let lock = acquire_gui_lock(&db).expect("first window gets the lock");
        assert!(gui_running(&db));
        drop(lock);
        assert!(!gui_running(&db));
        let _ = std::fs::remove_file(lock_path(&db));
    }
}
