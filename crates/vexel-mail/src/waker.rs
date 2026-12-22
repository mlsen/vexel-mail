use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;

/// Non-blocking self-pipe waker so background sync/IDLE threads can wake the Wayland `poll()` loop immediately.
#[derive(Clone)]
pub struct Waker {
    read_fd: Arc<OwnedFd>,
    write_fd: Arc<OwnedFd>,
}

impl Waker {
    pub fn new() -> Option<Self> {
        let mut fds = [0 as libc::c_int; 2];
        let ret = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if ret != 0 {
            return None;
        }
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        Some(Self {
            read_fd: Arc::new(read_fd),
            write_fd: Arc::new(write_fd),
        })
    }

    pub fn fd(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }

    pub fn wake(&self) {
        let byte: u8 = 1;
        unsafe {
            let _ = libc::write(self.write_fd.as_raw_fd(), (&byte as *const u8).cast(), 1);
        }
    }

    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n =
                unsafe { libc::read(self.read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

/// Wakes the `poll()` loop at a wall-clock time, also when the machine slept through it. (A
/// `poll()` timeout counts on the monotonic clock, which stands still during suspend: a
/// reminder "in three hours" would come late by however long the lid was closed.)
pub struct WallTimer {
    fd: OwnedFd,
}

impl WallTimer {
    pub fn new() -> Option<Self> {
        // SAFETY: plain syscall; the descriptor is owned right away.
        let fd = unsafe {
            libc::timerfd_create(libc::CLOCK_REALTIME, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC)
        };
        (fd >= 0).then(|| Self {
            // SAFETY: `fd` is a fresh descriptor nobody else owns.
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    pub fn fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Becomes readable once at `unix_secs` (right away if that has passed), or when the
    /// system clock is set; `None` disarms it.
    pub fn set(&self, unix_secs: Option<i64>) {
        // SAFETY: an all-zero itimerspec is valid and means "disarmed".
        let mut spec: libc::itimerspec = unsafe { std::mem::zeroed() };
        if let Some(secs) = unix_secs {
            // A zero value would disarm: the epoch itself is as good as one second later.
            spec.it_value.tv_sec = secs.max(1) as libc::time_t;
        }
        let flags = if unix_secs.is_some() {
            libc::TFD_TIMER_ABSTIME | libc::TFD_TIMER_CANCEL_ON_SET
        } else {
            0
        };
        // SAFETY: `spec` outlives the call; no old value is asked for.
        unsafe {
            libc::timerfd_settime(self.fd.as_raw_fd(), flags, &spec, std::ptr::null_mut());
        }
    }

    /// Clears the readable state after it fired.
    pub fn drain(&self) {
        let mut buf = [0u8; 8];
        // SAFETY: reads at most `buf.len()` bytes into `buf`.
        unsafe {
            let _ = libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readable(fd: RawFd, timeout_ms: i32) -> bool {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut pfd, 1, timeout_ms) > 0 }
    }

    fn now_secs() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    #[test]
    fn wall_timer_fires_at_its_time_and_not_before() {
        let timer = WallTimer::new().expect("timerfd");
        assert!(!readable(timer.fd(), 0), "not armed yet");
        // A time that has passed (a reminder that came due while suspended) fires at once.
        timer.set(Some(now_secs() - 60));
        assert!(readable(timer.fd(), 1000));
        timer.drain();
        assert!(!readable(timer.fd(), 0), "fires once");
        timer.set(Some(now_secs() + 3600));
        assert!(!readable(timer.fd(), 50));
        timer.set(Some(now_secs() - 1));
        timer.set(None);
        assert!(!readable(timer.fd(), 50), "disarmed");
    }

    #[test]
    fn waker_wakes_and_drains() {
        let waker = Waker::new().expect("pipe");
        assert!(!readable(waker.fd(), 0));
        waker.wake();
        waker.wake();
        assert!(readable(waker.fd(), 1000));
        waker.drain();
        assert!(!readable(waker.fd(), 0));
    }
}
