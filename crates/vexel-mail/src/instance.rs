//! One window per database, and telling the background daemon that it is open.
//!
//! The window holds an exclusive `flock` on `<database>.gui.lock` while it runs; the daemon
//! then leaves notifications, reminders and the outbox to it, so nothing is shown or sent
//! twice. The lock goes away with the process, also when it crashes.
//!
//! A second start for the same database (the launcher, a `mailto:` link in the browser, the
//! "Open" button of a notification) does not open another window working on the same cache:
//! it hands its request to the running one over `<database>.gui.sock` and exits.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use crate::waker::Waker;

/// A request is one short line of JSON; anything longer is not ours.
const MAX_REQUEST_BYTES: u64 = 64 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a second start keeps trying to reach (or replace) a window that is just starting
/// or just closing.
const HANDOFF_PATIENCE: Duration = Duration::from_secs(2);

fn sibling(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn lock_path(db_path: &Path) -> PathBuf {
    sibling(db_path, ".gui.lock")
}

fn socket_path(db_path: &Path) -> PathBuf {
    sibling(db_path, ".gui.sock")
}

/// Keep the original filesystem inode alive even if the name is replaced.
/// The listener descriptor itself refers to a different kernel socket inode.
struct SocketFile {
    path: PathBuf,
    node: File,
}

impl SocketFile {
    fn at(path: &Path) -> Option<Self> {
        let node = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
            .open(path)
            .ok()?;
        let meta = node.metadata().ok()?;
        (meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() }).then(|| Self {
            path: path.to_owned(),
            node,
        })
    }

    fn remove_if_unchanged(self) {
        let (Ok(original), Ok(current)) = (self.node.metadata(), self.path.symlink_metadata())
        else {
            return;
        };
        if original.dev() == current.dev() && original.ino() == current.ino() {
            let _ = std::fs::remove_file(self.path);
        }
    }

    fn reclaim_if_stale(path: &Path, probe: impl FnOnce(&Path) -> std::io::Result<()>) {
        let Some(old) = Self::at(path) else {
            return;
        };
        if probe(path).is_err_and(|e| e.kind() == ErrorKind::ConnectionRefused) {
            old.remove_if_unchanged();
        }
    }
}

/// What a second start passes on to the running window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Handoff {
    /// The `mailto:` URI it was started with.
    pub mailto: Option<String>,
    /// The launcher's xdg-activation token (`$XDG_ACTIVATION_TOKEN`): lets the running window
    /// come to the front.
    pub activation_token: Option<String>,
}

impl Handoff {
    /// The request of this process: its `mailto:` argument and the launcher's token.
    pub fn from_start(mailto: Option<&str>) -> Self {
        Self {
            mailto: mailto.map(str::to_string),
            activation_token: std::env::var("XDG_ACTIVATION_TOKEN")
                .ok()
                .filter(|t| !t.is_empty()),
        }
    }

    fn to_line(&self) -> String {
        let mut line = serde_json::json!({
            "mailto": self.mailto,
            "activation_token": self.activation_token,
        })
        .to_string();
        line.push('\n');
        line
    }

    fn from_line(line: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        let obj = value.as_object()?;
        let text = |key: &str| {
            obj.get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Some(Self {
            mailto: text("mailto"),
            activation_token: text("activation_token"),
        })
    }
}

/// Held by the window while it runs. Dropping it releases the lock and stops taking
/// requests of later starts.
pub struct GuiLock {
    _file: File,
    socket: Option<SocketFile>,
}

impl GuiLock {
    /// Starts taking the requests of later starts; each one wakes the event loop. `None` if
    /// the socket cannot be created (then a second start opens its own window, as before).
    pub fn listen(&mut self, db_path: &Path, waker: Option<Waker>) -> Option<Receiver<Handoff>> {
        if self.socket.is_some() {
            return None;
        }
        let path = socket_path(db_path);
        // A crash leaves a socket behind. A live listener or an unrelated file
        // at the same name must survive, even when we own the database lock.
        SocketFile::reclaim_if_stale(&path, |p| UnixStream::connect(p).map(drop));
        let listener = UnixListener::bind(&path)
            .map_err(|err| tracing::warn!(error = %err, "single-instance socket unavailable"))
            .ok()?;
        self.socket = Some(SocketFile::at(&path)?);
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("instance".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else {
                        continue;
                    };
                    let Some(request) = read_request(&stream) else {
                        continue;
                    };
                    if tx.send(request).is_err() {
                        // The window is gone: no answer, so the caller opens its own.
                        return;
                    }
                    if let Some(w) = &waker {
                        w.wake();
                    }
                    let _ = stream.write_all(b"ok\n");
                }
            })
            .ok()?;
        Some(rx)
    }
}

impl Drop for GuiLock {
    fn drop(&mut self) {
        if let Some(socket) = self.socket.take() {
            socket.remove_if_unchanged();
        }
    }
}

fn read_request(stream: &UnixStream) -> Option<Handoff> {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let mut line = String::new();
    stream
        .take(MAX_REQUEST_BYTES)
        .read_to_string(&mut line)
        .ok()?;
    Handoff::from_line(&line)
}

fn open_lock(db_path: &Path, create: bool) -> Option<File> {
    let file = OpenOptions::new()
        .create(create)
        .truncate(false)
        .write(create)
        .read(!create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(lock_path(db_path))
        .ok()?;
    let meta = file.metadata().ok()?;
    (meta.is_file() && meta.uid() == unsafe { libc::geteuid() }).then_some(file)
}

/// Takes the window lock for `db_path`; `None` if another window holds it or the file cannot
/// be opened.
pub fn acquire_gui_lock(db_path: &Path) -> Option<GuiLock> {
    let file = open_lock(db_path, true)?;
    // SAFETY: plain flock on a descriptor this function owns.
    let ok = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    ok.then_some(GuiLock {
        _file: file,
        socket: None,
    })
}

/// True while a window holds the lock for `db_path`.
pub fn gui_running(db_path: &Path) -> bool {
    let Some(file) = open_lock(db_path, false) else {
        return false;
    };
    // SAFETY: as above; a shared lock we get is released when `file` is dropped.
    let free = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0;
    !free
}

/// Sends `request` to the window running for `db_path`; true once it has taken it.
pub fn hand_off(db_path: &Path, request: &Handoff) -> bool {
    let path = socket_path(db_path);
    if SocketFile::at(&path).is_none() {
        return false;
    }
    let Ok(mut stream) = UnixStream::connect(path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    if stream.write_all(request.to_line().as_bytes()).is_err()
        || stream.shutdown(std::net::Shutdown::Write).is_err()
    {
        return false;
    }
    let mut answer = String::new();
    let _ = stream.take(16).read_to_string(&mut answer);
    answer.trim() == "ok"
}

/// How this start goes on.
pub enum Start {
    /// This is the window for `db_path`.
    Window(GuiLock),
    /// A window is already running and has taken the request: nothing left to do.
    HandedOff,
    /// A window holds the lock but does not answer (hung, or an older version): open a
    /// second one rather than nothing.
    Unreachable,
}

/// Becomes the window for `db_path`, or passes `request` to the one that already is. A
/// window that is just starting (lock taken, not listening yet) or just closing is waited
/// for briefly.
pub fn start(db_path: &Path, request: &Handoff) -> Start {
    let deadline = Instant::now() + HANDOFF_PATIENCE;
    loop {
        if let Some(lock) = acquire_gui_lock(db_path) {
            return Start::Window(lock);
        }
        // The lock file cannot even be opened: no window can hold it either.
        if !gui_running(db_path) && !lock_path(db_path).exists() {
            return Start::Unreachable;
        }
        if hand_off(db_path, request) {
            return Start::HandedOff;
        }
        if Instant::now() >= deadline {
            return Start::Unreachable;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("vexel-{tag}-{}.db", uuid::Uuid::new_v4().simple()))
    }

    fn cleanup(db: &Path) {
        let _ = std::fs::remove_file(lock_path(db));
        let _ = std::fs::remove_file(socket_path(db));
    }

    #[test]
    fn listen_preserves_regular_files_and_links_at_the_socket_path() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("notes");
        std::fs::write(&target, b"private").unwrap();
        for link in [false, true] {
            let db = dir.path().join(if link { "link" } else { "file" });
            let path = socket_path(&db);
            if link {
                std::os::unix::fs::symlink(&target, &path).unwrap();
            } else {
                std::fs::write(&path, b"private").unwrap();
            }
            let mut lock = acquire_gui_lock(&db).unwrap();
            assert!(lock.listen(&db, None).is_none());
            drop(lock);
            assert_eq!(std::fs::read(&path).unwrap(), b"private");
            assert_eq!(path.is_symlink(), link);
        }
    }

    // A socket inode without a listening service, like the remnant of a crash.
    fn socket_node(path: &Path) {
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: name is a NUL-terminated path in this test's private directory.
        assert_eq!(
            unsafe { libc::mknod(name.as_ptr(), libc::S_IFSOCK | 0o600, 0) },
            0
        );
    }

    #[test]
    fn only_a_refused_unchanged_socket_is_reclaimed_after_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        socket_node(&path);
        SocketFile::reclaim_if_stale(&path, |_| Ok(()));
        assert!(path.exists());
        SocketFile::reclaim_if_stale(&path, |_| Err(ErrorKind::PermissionDenied.into()));
        assert!(path.exists());
        SocketFile::reclaim_if_stale(&path, |p| {
            std::fs::remove_file(p)?;
            std::fs::write(p, b"replacement")?;
            Err(ErrorKind::ConnectionRefused.into())
        });
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        std::fs::remove_file(&path).unwrap();
        socket_node(&path);
        SocketFile::reclaim_if_stale(&path, |_| Err(ErrorKind::ConnectionRefused.into()));
        assert!(!path.exists());
    }

    #[test]
    fn dropping_the_lock_preserves_replacements_at_the_socket_path() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("drop");
        let path = socket_path(&db);
        for replacement in ["file", "link", "socket", "original"] {
            socket_node(&path);
            let mut lock = acquire_gui_lock(&db).unwrap();
            lock.socket = Some(SocketFile::at(&path).unwrap());
            if replacement == "original" {
                drop(lock);
                assert!(!path.exists());
                continue;
            }
            std::fs::remove_file(&path).unwrap();
            match replacement {
                "file" => std::fs::write(&path, b"replacement").unwrap(),
                "link" => std::os::unix::fs::symlink(&db, &path).unwrap(),
                _ => socket_node(&path),
            }
            let inode = path.symlink_metadata().unwrap().ino();
            drop(lock);
            assert_eq!(path.symlink_metadata().unwrap().ino(), inode);
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn a_link_at_the_lock_path_cannot_create_or_lock_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("lock");
        let target = dir.path().join("unrelated");
        std::os::unix::fs::symlink(&target, lock_path(&db)).unwrap();
        assert!(acquire_gui_lock(&db).is_none());
        assert!(!target.exists());
        assert!(!gui_running(&db));
    }

    #[test]
    fn the_daemon_sees_the_window_lock() {
        let db = temp_db("lock");
        assert!(!gui_running(&db));
        let lock = acquire_gui_lock(&db).expect("first window gets the lock");
        assert!(gui_running(&db));
        drop(lock);
        assert!(!gui_running(&db));
        cleanup(&db);
    }

    #[test]
    fn requests_survive_the_wire() {
        let full = Handoff {
            mailto: Some("mailto:a@example.org?subject=\"Hi\"\nthere&body=Gr\u{fc}\u{df}e".into()),
            activation_token: Some("tok-1".into()),
        };
        let line = full.to_line();
        assert_eq!(line.matches('\n').count(), 1, "one line: {line:?}");
        assert_eq!(Handoff::from_line(&line), Some(full));
        assert_eq!(
            Handoff::from_line(&Handoff::default().to_line()),
            Some(Handoff::default())
        );
        assert_eq!(Handoff::from_line("GET / HTTP/1.1"), None);
        assert_eq!(Handoff::from_line("[]"), None);
    }

    #[test]
    fn a_second_start_hands_its_mailto_to_the_window() {
        let db = temp_db("handoff");
        let Start::Window(mut lock) = start(&db, &Handoff::default()) else {
            panic!("the first start is the window");
        };
        let rx = lock.listen(&db, None).expect("socket in the temp dir");

        let request = Handoff {
            mailto: Some("mailto:anna@example.org?subject=Hallo".into()),
            activation_token: None,
        };
        assert!(matches!(start(&db, &request), Start::HandedOff));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).ok(), Some(request));

        // The window closed: the next start is the window again, and the socket is gone.
        drop(lock);
        assert!(!socket_path(&db).exists());
        assert!(matches!(start(&db, &Handoff::default()), Start::Window(_)));
        cleanup(&db);
    }

    #[test]
    fn a_window_that_does_not_answer_is_not_waited_for_forever() {
        let db = temp_db("mute");
        // A window of an older version: holds the lock, has no socket.
        let _lock = acquire_gui_lock(&db).expect("lock");
        let started = Instant::now();
        assert!(matches!(
            start(&db, &Handoff::default()),
            Start::Unreachable
        ));
        assert!(started.elapsed() < HANDOFF_PATIENCE + Duration::from_secs(2));
        cleanup(&db);
    }
}
