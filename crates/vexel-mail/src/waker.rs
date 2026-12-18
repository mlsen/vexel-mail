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
