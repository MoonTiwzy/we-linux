//! Event-driven daemon watchers: signal self-pipe, compositor events,
//! compositor departure, and Linux `inotify` config watching.

use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use super::daemon::{GRACE, RENDERER, device_shows, exit_daemon, put_down_renderer};
use super::sys::{
    GONE, IN_CLOEXEC, IN_CLOSE_WRITE, IN_CREATE, IN_DELETE, IN_DELETE_SELF, IN_IGNORED, IN_MOVE_SELF,
    IN_MOVED_FROM, IN_MOVED_TO, IN_Q_OVERFLOW, InotifyEvent, POLLERR, POLLHUP, POLLIN, POLLNVAL, PollFd,
    SIGKILL, STOP, close, inotify_add_watch, inotify_init1, kill, notify_stop, poll, read,
};
use crate::compositor::{self, Change};
use crate::desktop;
use crate::log;

/// Why the daemon's main loop woke up.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Wake {
    /// `desktop.json` or `settings.json` changed on disk.
    Files,
    /// Compositor event (window coverage, monitor hotplug, or layer rule).
    Compositor,
    /// Internal reconcile request (e.g. restack or devices registered).
    Reconcile,
    /// Daemon shutdown (SIGTERM/SIGINT or compositor went).
    Stop,
}

/// The renderer is to make its surfaces anew: see [`restack`].
pub(super) static RESTACK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// What wakes the daemon's loop.
pub(super) static WAKE: std::sync::OnceLock<Sender<Wake>> = std::sync::OnceLock::new();

/// Have the daemon's renderer make its surfaces anew, which puts them over
/// every other program's layer.
pub(super) fn restack() {
    RESTACK.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(wake) = WAKE.get() {
        let _ = wake.send(Wake::Reconcile);
    }
}

/// The daemon's loop sees that it was told to go (or that its compositor
/// went) between two requests to the renderer, and a request may take long.
/// This thread blocks on a self-pipe (0 wakeups while running), wakes the loop
/// at once on signal/gone, kills the renderer if the loop is not done after
/// [`GRACE`], and leaves after another.
pub(super) fn watch_stop(wake: Sender<Wake>, read_fd: Option<i32>) {
    std::thread::spawn(move || {
        let mut fd = read_fd;
        while !STOP.load(std::sync::atomic::Ordering::Relaxed)
            && !GONE.load(std::sync::atomic::Ordering::Relaxed)
        {
            if let Some(raw) = fd {
                let mut pfd = PollFd { fd: raw, events: POLLIN, revents: 0 };
                let ready = unsafe { poll(&raw mut pfd, 1, -1) };
                if ready < 0 {
                    if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                        unsafe {
                            close(raw);
                        }
                        fd = None;
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    continue;
                }
                if pfd.revents & (POLLERR | POLLHUP | POLLNVAL) != 0 {
                    unsafe {
                        close(raw);
                    }
                    fd = None;
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                let mut drain = [0u8; 64];
                while unsafe { read(raw, drain.as_mut_ptr().cast(), drain.len()) } > 0 {}
            } else {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        if let Some(raw) = fd {
            unsafe {
                close(raw);
            }
        }
        let _ = wake.send(Wake::Stop);
        std::thread::sleep(GRACE);
        let pid = RENDERER.load(std::sync::atomic::Ordering::Relaxed);
        if pid > 0 {
            unsafe {
                kill(pid, SIGKILL);
            }
        }
        std::thread::sleep(GRACE);
        put_down_renderer();
        exit_daemon();
    });
}

/// The compositor went, and the monitors with it: the daemon leaves, and the
/// daemon of the compositor that comes next takes over (a systemd service is
/// started again: see [`super::sys::GONE_STATUS`]). A device is no monitor of
/// the compositor: while one is on with a wallpaper, the daemon stays for it,
/// and leaves once a compositor answers again, in good time for that
/// compositor's daemon, which waits 5 s for the lock. A compositor that
/// answered as this one went is none that came after it, unless it answers
/// on the session's display, which was `ours` while this one was there.
pub(super) fn leave_when_gone(wake: Sender<Wake>, ours: Option<compositor::Socket>) {
    std::thread::spawn(move || {
        let mut before = compositor::Answering::now(ours.as_ref());
        let mut said = false;
        loop {
            let answers = before.one_came();
            if answers || !device_shows() {
                log::info(if answers && said {
                    "a compositor answers again: the daemon leaves for its daemon"
                } else {
                    "the compositor went: the renderer stops, and the daemon leaves for the next compositor's"
                });
                GONE.store(true, std::sync::atomic::Ordering::Relaxed);
                notify_stop();
                let _ = wake.send(Wake::Stop);
                return;
            }
            if !said {
                log::info("the compositor went: the daemon stays for the devices until a compositor answers");
                said = true;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

/// What the compositor says: the loop wakes, the renderer makes its surfaces
/// anew when another layer may now be over them, and the daemon leaves when
/// the compositor went. `display` is the session's display as the compositor
/// answers on it now.
pub(super) fn watch_compositor(wake: Sender<Wake>, display: Option<compositor::Socket>) {
    let (changes, heard) = channel();
    compositor::current().watch(changes);
    std::thread::spawn(move || {
        for change in heard {
            let kind = match change {
                Change::Layers => {
                    RESTACK.store(true, std::sync::atomic::Ordering::Relaxed);
                    Wake::Reconcile
                }
                Change::Gone => {
                    leave_when_gone(wake.clone(), display.clone());
                    Wake::Stop
                }
                Change::Covers => Wake::Compositor,
            };
            if wake.send(kind).is_err() {
                return;
            }
        }
    });
}

/// Parse a raw `inotify` read buffer into `(config_changed, playlist_changed, rewatch)`.
fn classify_inotify_events(buf: &[u8]) -> (bool, bool, bool) {
    let header_size = std::mem::size_of::<InotifyEvent>();
    let mut offset = 0usize;
    let mut config = false;
    let mut playlist = false;
    let mut rewatch = false;
    while offset + header_size <= buf.len() {
        // SAFETY: `buf[offset..offset + header_size]` holds a kernel `inotify_event`.
        let ev: InotifyEvent =
            unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast::<InotifyEvent>()) };
        let name_end = (offset + header_size).saturating_add(ev.len as usize).min(buf.len());
        let name_bytes = &buf[offset + header_size..name_end];
        let nul = name_bytes.iter().position(|b| *b == 0).unwrap_or(name_bytes.len());
        let name = &name_bytes[..nul];
        if ev.mask & (IN_DELETE_SELF | IN_MOVE_SELF | IN_IGNORED) != 0 {
            rewatch = true;
            config = true;
            playlist = true;
        } else if ev.mask & IN_Q_OVERFLOW != 0 {
            config = true;
            playlist = true;
        } else if name == b"desktop.json" || name == b"settings.json" {
            config = true;
        } else if name == b"playlist.json" {
            playlist = true;
        }
        offset = name_end;
        if offset == 0 {
            break;
        }
    }
    (config, playlist, rewatch)
}

/// Add an inotify watch on `dir`; returns the watch descriptor or `-1`.
fn add_dir_watch(fd: i32, dir: &Path) -> i32 {
    let _ = std::fs::create_dir_all(dir);
    let Ok(cpath) = CString::new(dir.as_os_str().as_encoded_bytes()) else {
        return -1;
    };
    let mask =
        IN_CLOSE_WRITE | IN_MOVED_FROM | IN_MOVED_TO | IN_CREATE | IN_DELETE | IN_DELETE_SELF | IN_MOVE_SELF;
    unsafe { inotify_add_watch(fd, cpath.as_ptr(), mask) }
}

/// Watch `desktop.json`, `settings.json`, and `playlist.json` via Linux
/// `inotify` (0 wakeups when idle, instant wakeup on atomic rename or edit).
/// Falls back to a 1 s stamp poll if `inotify` cannot be opened or fails.
pub(super) fn watch_files(wake: Sender<Wake>, playlist_wake: Sender<()>) {
    std::thread::spawn(move || {
        let dir = desktop::config_dir().join("we-linux");
        let fd = unsafe { inotify_init1(IN_CLOEXEC) };
        if fd >= 0 && add_dir_watch(fd, &dir) >= 0 {
            let mut buf = [0u8; 4096];
            let mut receiver_gone = false;
            loop {
                let n = unsafe { read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                let (config, playlist, rewatch) = classify_inotify_events(&buf[..n as usize]);
                if config && wake.send(Wake::Files).is_err() {
                    receiver_gone = true;
                    break;
                }
                if playlist {
                    let _ = playlist_wake.send(());
                }
                if rewatch && add_dir_watch(fd, &dir) < 0 {
                    break;
                }
            }
            unsafe {
                close(fd);
            }
            if receiver_gone {
                return;
            }
            // Fall through to the 1 s stamp poll after an inotify error or failed rewatch.
            if wake.send(Wake::Files).is_err() {
                return;
            }
            let _ = playlist_wake.send(());
        } else if fd >= 0 {
            unsafe {
                close(fd);
            }
        }
        let stamp = |path: PathBuf| desktop::file_stamp(&path);
        let mut seen = [stamp(desktop::desktop_file()), stamp(desktop::settings_file())];
        let mut seen_playlist = stamp(dir.join("playlist.json"));
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let now = [stamp(desktop::desktop_file()), stamp(desktop::settings_file())];
            if now != seen {
                seen = now;
                if wake.send(Wake::Files).is_err() {
                    return;
                }
            }
            let now_playlist = stamp(dir.join("playlist.json"));
            if now_playlist != seen_playlist {
                seen_playlist = now_playlist;
                let _ = playlist_wake.send(());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_inotify_events_routes_config_playlist_and_ignores_temp_files() {
        let make = |mask: u32, name: &[u8]| -> Vec<u8> {
            let mut out = Vec::new();
            let ev = InotifyEvent { wd: 1, mask, cookie: 0, len: name.len() as u32 };
            let bytes = unsafe {
                std::slice::from_raw_parts((&raw const ev).cast::<u8>(), std::mem::size_of::<InotifyEvent>())
            };
            out.extend_from_slice(bytes);
            out.extend_from_slice(name);
            out
        };
        assert_eq!(classify_inotify_events(&make(IN_MOVED_TO, b"settings.json\0\0\0")), (true, false, false));
        assert_eq!(
            classify_inotify_events(&make(IN_CLOSE_WRITE, b"playlist.json\0\0\0")),
            (false, true, false)
        );
        assert_eq!(
            classify_inotify_events(&make(IN_CLOSE_WRITE, b"settings.part\0\0\0")),
            (false, false, false)
        );
        assert_eq!(classify_inotify_events(&make(IN_DELETE_SELF, b"")), (true, true, true));
        assert_eq!(classify_inotify_events(&make(IN_Q_OVERFLOW, b"")), (true, true, false));
    }
}
