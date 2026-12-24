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
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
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
    socket: Option<PathBuf>,
}

impl GuiLock {
    /// Starts taking the requests of later starts; each one wakes the event loop. `None` if
    /// the socket cannot be created (then a second start opens its own window, as before).
    pub fn listen(&mut self, db_path: &Path, waker: Option<Waker>) -> Option<Receiver<Handoff>> {
        let path = socket_path(db_path);
        // We hold the lock, so a socket file still lying there belongs to a dead window.
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)
            .map_err(|err| tracing::warn!(error = %err, "single-instance socket unavailable"))
            .ok()?;
        self.socket = Some(path);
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
        if let Some(path) = self.socket.take() {
            let _ = std::fs::remove_file(path);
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
    ok.then_some(GuiLock {
        _file: file,
        socket: None,
    })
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

/// Sends `request` to the window running for `db_path`; true once it has taken it.
pub fn hand_off(db_path: &Path, request: &Handoff) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket_path(db_path)) else {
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
