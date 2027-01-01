//! Ends the daemon when the app that started it is gone, or asks for it.
//!
//! Miri starts the engine as a child process and sets `PANERU_PARENT_PID`.
//! If Miri dies without stopping the engine (a crash, `kill`, or Force Quit),
//! the engine would otherwise keep managing windows that no app controls.

use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::thread;

use tracing::{error, info};

use crate::events::{Event, EventSender};

const PARENT_PID_VARIABLE: &str = "PANERU_PARENT_PID";

/// Whether an app, such as Miri, started this daemon and shows its own setup.
#[must_use]
pub fn started_by_app() -> bool {
    std::env::var_os(PARENT_PID_VARIABLE).is_some()
}

/// Sends `Event::Exit` when the process named by `PANERU_PARENT_PID` exits,
/// so the normal exit cleanup runs. Does nothing when the variable is unset.
pub fn exit_with_parent(sender: EventSender) {
    let Some(raw) = std::env::var_os(PARENT_PID_VARIABLE) else {
        return;
    };
    let Some(pid) = raw.to_str().and_then(|raw| raw.parse::<u32>().ok()) else {
        error!("{PARENT_PID_VARIABLE} is {raw:?}, which is not a process ID");
        return;
    };
    thread::spawn(move || match wait_for_exit(pid) {
        Ok(()) => {
            info!("parent process {pid} exited, stopping");
            let _ = sender.send(Event::Exit);
        }
        Err(err) => error!("cannot watch parent process {pid}: {err}"),
    });
}

/// Sends [`Event::Yield`] when the app sends `SIGUSR1`, because another window
/// manager has started. Later ones change nothing.
pub fn yield_on_request(sender: EventSender) {
    let asked = match Watch::new(libc::SIGUSR1 as libc::uintptr_t, libc::EVFILT_SIGNAL, 0) {
        Ok(asked) => asked,
        Err(err) => {
            error!("cannot watch for SIGUSR1: {err}");
            return;
        }
    };
    // SAFETY: `SIG_IGN` installs no handler. It keeps the signal from ending the
    // process, and the queue still reports it.
    unsafe { libc::signal(libc::SIGUSR1, libc::SIG_IGN) };
    thread::spawn(move || match asked.wait() {
        Ok(()) => {
            let _ = sender.send(Event::Yield);
        }
        Err(err) => error!("cannot wait for SIGUSR1: {err}"),
    });
}

/// Blocks until process `pid` exits. Returns at once when it is already gone.
fn wait_for_exit(pid: u32) -> io::Result<()> {
    match Watch::new(pid as libc::uintptr_t, libc::EVFILT_PROC, libc::NOTE_EXIT) {
        Ok(exit) => exit.wait(),
        Err(err) if err.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        Err(err) => Err(err),
    }
}

/// A kernel queue that reports one thing, once.
struct Watch(OwnedFd);

impl Watch {
    fn new(ident: libc::uintptr_t, filter: i16, fflags: u32) -> io::Result<Self> {
        // SAFETY: `kqueue()` takes no arguments and returns a new file descriptor or -1.
        let queue = unsafe { libc::kqueue() };
        if queue < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `queue` is an open file descriptor that nothing else owns.
        let queue = unsafe { OwnedFd::from_raw_fd(queue) };
        let change = libc::kevent {
            ident,
            filter,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: `queue` is a valid kqueue fd, `&raw const change` points to one initialized
        // `kevent`, and eventlist/timeout are null with `nevents == 0`.
        let registered = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &raw const change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if registered < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(queue))
    }

    fn wait(&self) -> io::Result<()> {
        // SAFETY: `libc::kevent` is a plain C struct of integer and pointer fields where
        // all-zeros is a valid representation.
        let mut event = unsafe { std::mem::zeroed::<libc::kevent>() };
        loop {
            // SAFETY: the queue is a valid kqueue fd, `&raw mut event` points to one writable
            // `kevent` slot, and changelist/timeout are null with `nchanges == 0`.
            let count = unsafe {
                libc::kevent(
                    self.0.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    &raw mut event,
                    1,
                    std::ptr::null(),
                )
            };
            if count > 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if count < 0 && err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{wait_for_exit, yield_on_request};
    use crate::events::{Event, EventSender};
    use std::process::Command;
    use std::time::{Duration, Instant};

    #[test]
    fn returns_when_the_watched_process_exits() {
        let mut child = Command::new("/bin/sleep").arg("0.3").spawn().unwrap();
        let pid = child.id();
        let reaper = std::thread::spawn(move || child.wait());
        let start = Instant::now();
        wait_for_exit(pid).unwrap();
        let waited = start.elapsed();
        reaper.join().unwrap().unwrap();
        assert!(
            waited >= Duration::from_millis(200),
            "returned after {waited:?}, before the exit"
        );
        assert!(waited < Duration::from_secs(5), "returned after {waited:?}");
    }

    #[test]
    fn returns_at_once_for_a_process_that_is_gone() {
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        wait_for_exit(pid).unwrap();
    }

    /// The engine does not die of the signal, and a second one changes nothing.
    #[test]
    fn a_request_to_yield_arrives_once() {
        let (sender, receiver) = EventSender::new();
        yield_on_request(sender);
        for _ in 0..2 {
            // SAFETY: `yield_on_request` keeps this signal from ending the process.
            unsafe { libc::kill(libc::getpid(), libc::SIGUSR1) };
        }
        let asked = receiver.recv_timeout(Duration::from_secs(5));
        assert!(matches!(asked, Ok(Event::Yield)), "{asked:?}");
        assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err());
    }
}
