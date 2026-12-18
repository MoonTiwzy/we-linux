//! Low-level Linux syscalls, signal flags, child death-signal setup, and the
//! daemon's single-instance lock file.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::ipc::runtime_dir;

#[repr(C)]
pub(super) struct PollFd {
    pub(super) fd: i32,
    pub(super) events: i16,
    pub(super) revents: i16,
}

#[repr(C)]
pub(super) struct InotifyEvent {
    pub(super) wd: i32,
    pub(super) mask: u32,
    pub(super) cookie: u32,
    pub(super) len: u32,
}

unsafe extern "C" {
    pub(super) fn prctl(option: i32, ...) -> i32;
    /// `handler`: a function, or [`SIG_DFL`].
    pub(super) fn signal(signum: i32, handler: Option<extern "C" fn(i32)>) -> usize;
    pub(super) fn kill(pid: i32, signal: i32) -> i32;
    pub(super) fn getuid() -> u32;
    pub(super) fn getppid() -> i32;
    pub(super) fn getsockopt(
        fd: i32,
        level: i32,
        name: i32,
        value: *mut std::ffi::c_void,
        length: *mut u32,
    ) -> i32;
    pub(super) fn pipe2(fds: *mut i32, flags: i32) -> i32;
    pub(super) fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    pub(super) fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
    pub(super) fn close(fd: i32) -> i32;
    pub(super) fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    pub(super) fn inotify_init1(flags: i32) -> i32;
    pub(super) fn inotify_add_watch(fd: i32, pathname: *const std::ffi::c_char, mask: u32) -> i32;
}

pub(super) const PR_SET_PDEATHSIG: i32 = 1;
pub(super) const SIGINT: i32 = 2;
pub(super) const SIGKILL: i32 = 9;
pub(super) const SIGTERM: i32 = 15;
pub(super) const ESRCH: i32 = 3;
/// What the system does with a signal unless told otherwise (SIGTERM: the process ends).
pub(super) const SIG_DFL: Option<extern "C" fn(i32)> = None;
pub(super) const SOL_SOCKET: i32 = 1;
/// Linux's number on x86 and ARM, which is where the renderer runs.
pub(super) const SO_PEERCRED: i32 = 17;
pub(super) const POLLIN: i16 = 1;
pub(super) const POLLERR: i16 = 0x0008;
pub(super) const POLLHUP: i16 = 0x0010;
pub(super) const POLLNVAL: i16 = 0x0020;
pub(super) const O_NONBLOCK: i32 = 0o4000;
pub(super) const O_CLOEXEC: i32 = 0o200_0000;
pub(super) const IN_CLOEXEC: i32 = 0o200_0000;
pub(super) const IN_CLOSE_WRITE: u32 = 0x0000_0008;
pub(super) const IN_MOVED_FROM: u32 = 0x0000_0040;
pub(super) const IN_MOVED_TO: u32 = 0x0000_0080;
pub(super) const IN_CREATE: u32 = 0x0000_0100;
pub(super) const IN_DELETE: u32 = 0x0000_0200;
pub(super) const IN_DELETE_SELF: u32 = 0x0000_0400;
pub(super) const IN_MOVE_SELF: u32 = 0x0000_0800;
pub(super) const IN_Q_OVERFLOW: u32 = 0x0000_4000;
pub(super) const IN_IGNORED: u32 = 0x0000_8000;

/// The daemon was asked to go (SIGTERM, SIGINT).
pub(super) static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The daemon's compositor went, and the daemon leaves: see [`super::watch::leave_when_gone`].
pub(super) static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Write end of the self-pipe that wakes [`super::watch::watch_stop`] without polling.
pub(super) static STOP_WAKE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// What the daemon exits with when it leaves because its compositor went (it
/// is EX_TEMPFAIL): not 0, so that a systemd service with Restart=on-failure
/// is started again, for the compositor that comes next.
pub(super) const GONE_STATUS: i32 = 75;

pub(super) fn notify_stop() {
    let fd = STOP_WAKE_FD.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        // SAFETY: `write` on a non-blocking pipe fd is async-signal-safe.
        unsafe {
            let _ = write(fd, (&raw const byte).cast(), 1);
        }
    }
}

pub(super) extern "C" fn on_stop(_: i32) {
    STOP.store(true, std::sync::atomic::Ordering::Relaxed);
    notify_stop();
}

/// Have the process of `command` go when its parent, this process of pid
/// `parent`, does, however that ends (SIGTERM). The kernel tells a child of
/// its parent going only when the child asked before: a parent gone sooner
/// (the daemon leaves from another thread while its loop starts a renderer)
/// leaves the child with another parent by then, and it does not start. Until
/// it runs its program, the child has the daemon's own handler of SIGTERM,
/// which would take the signal and let it run on: SIGTERM ends it from the
/// first.
pub(super) fn die_with(command: &mut Command, parent: i32) {
    unsafe {
        command.pre_exec(move || {
            signal(SIGTERM, SIG_DFL);
            prctl(PR_SET_PDEATHSIG, SIGTERM);
            if getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(ESRCH));
            }
            Ok(())
        });
    }
}

fn lock_path() -> PathBuf {
    runtime_dir().join("daemon.lock")
}

pub(super) fn lock_file() -> Option<std::fs::File> {
    std::fs::create_dir_all(runtime_dir()).ok()?;
    std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(lock_path()).ok()
}

/// Take the daemon's lock when it is free: whether it was (it is held then
/// while `lock` is open), or why it cannot be taken at all (a filesystem
/// without locks).
pub(super) fn take(lock: &std::fs::File) -> Result<bool, String> {
    match lock.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(format!("the daemon's lock ({}) cannot be taken: {e}", lock_path().display()))
        }
    }
}

/// The processes the kernel's table of locks (/proc/locks) says hold a lock
/// of the whole file (flock, which [`take`] takes) on the file of `inode`. A
/// process waiting for the lock is not among them, though it has the file
/// open too.
pub(super) fn flock_holders(locks: &str, inode: u64) -> Vec<i32> {
    locks
        .lines()
        .filter_map(|line| {
            // "1: FLOCK  ADVISORY  WRITE 2967 00:1a:4513 0 EOF": a process blocked
            // on a lock has its line with "->" before the kind.
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [_, "FLOCK", _, _, pid, file, ..] = fields.as_slice() else {
                return None;
            };
            let pid: i32 = pid.parse().ok().filter(|pid| *pid > 0)?;
            (file.rsplit(':').next()?.parse::<u64>().ok()? == inode).then_some(pid)
        })
        .collect()
}

/// The process that holds this runtime directory's daemon lock: of those the
/// kernel names for the lock file's inode, the one that has the very file
/// open (the same number may be another filesystem's inode).
pub(super) fn lock_holder() -> Option<i32> {
    use std::os::unix::fs::MetadataExt;
    let lock = lock_path().canonicalize().ok()?;
    let inode = std::fs::metadata(&lock).ok()?.ino();
    let locks = std::fs::read_to_string("/proc/locks").ok()?;
    flock_holders(&locks, inode).into_iter().find(|pid| {
        std::fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten()
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|file| file == lock))
    })
}

/// The program of the process `pid` when it is a `we-linux daemon`, as the
/// system has it (a program replaced on the disk reads "... (deleted)").
pub(super) fn daemon_program(pid: i32) -> Option<PathBuf> {
    let line = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut words = line.split(|byte| *byte == 0);
    let program = String::from_utf8_lossy(words.next()?).into_owned();
    let is_daemon =
        Path::new(&program).file_name().is_some_and(|name| name.to_string_lossy().contains("we-linux"))
            && words.next() == Some(b"daemon".as_slice());
    // Another user's process does not show its program: not ours either.
    is_daemon.then(|| std::fs::read_link(format!("/proc/{pid}/exe")).ok()).flatten()
}

/// Whether the daemon that runs is to make way for this program: it is another
/// file, or the same file as it was before it was replaced. After an update the
/// window is the new program and the daemon, with the renderer it started,
/// still the old one: what was fixed stays broken until a reboot, and nothing
/// says why.
pub(super) fn outdated(running: &Path, own: &Path) -> bool {
    running != own
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::engine::scratch;

    #[test]
    fn a_daemon_of_another_program_makes_way_and_one_of_this_program_stays() {
        let own = Path::new("/nix/store/new-we-linux/bin/.we-linux-wrapped");
        assert!(outdated(Path::new("/nix/store/old-we-linux/bin/.we-linux-wrapped"), own));
        // Installed over: the running one is the file that was there before.
        assert!(outdated(
            Path::new("/home/u/.local/bin/we-linux (deleted)"),
            Path::new("/home/u/.local/bin/we-linux")
        ));
        assert!(!outdated(own, own));
    }

    #[test]
    fn the_kernel_names_who_holds_a_lock_and_not_who_waits() {
        let locks = "1: FLOCK  ADVISORY  WRITE 2967 00:1a:4513 0 EOF\n\
                     1: -> FLOCK  ADVISORY  WRITE 3001 00:1a:4513 0 EOF\n\
                     2: POSIX  ADVISORY  WRITE 812 00:1a:4513 0 EOF\n\
                     3: OFDLCK ADVISORY  READ  -1 00:05:4513 0 EOF\n\
                     4: FLOCK  ADVISORY  WRITE 777 fd:01:99 0 EOF\n";
        assert_eq!(flock_holders(locks, 4513), vec![2967]);
        assert_eq!(flock_holders(locks, 99), vec![777]);
        assert!(flock_holders(locks, 1).is_empty());
    }

    #[test]
    fn a_lock_this_process_holds_is_its_own_in_the_kernels_table() {
        use std::os::unix::fs::MetadataExt;
        let path = scratch("flock").join("daemon.lock");
        let lock = std::fs::File::create(&path).unwrap();
        // Waiting for it: the file is open, nothing is held.
        let waiting = std::fs::File::open(&path).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        let table = || std::fs::read_to_string("/proc/locks").unwrap();
        assert!(flock_holders(&table(), inode).is_empty());
        assert_eq!(take(&lock), Ok(true));
        assert_eq!(take(&waiting), Ok(false));
        assert_eq!(flock_holders(&table(), inode), vec![std::process::id() as i32]);
        drop(lock);
        // A child another test is starting has the file open too (and so the
        // lock), from its fork until it runs its program.
        let since = Instant::now();
        while !flock_holders(&table(), inode).is_empty() {
            assert!(since.elapsed() < Duration::from_secs(2), "the lock is still held");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_child_whose_parent_went_before_it_asked_to_go_with_it_does_not_start() {
        let mut command = Command::new("true");
        die_with(&mut command, std::process::id() as i32);
        assert!(command.status().unwrap().success());
        // As a child sees it when its parent went: another process is its parent now.
        let mut orphan = Command::new("true");
        die_with(&mut orphan, std::process::id() as i32 + 1);
        assert_eq!(orphan.status().map_err(|e| e.raw_os_error()).unwrap_err(), Some(ESRCH));
    }

    #[test]
    fn a_child_told_its_parent_went_after_it_looked_ends_before_its_program_runs() {
        extern "C" fn caught(_: i32) {}
        let mut command = Command::new("true");
        unsafe {
            // The daemon's handler of SIGTERM, as the child has it from the fork.
            command.pre_exec(|| {
                signal(SIGTERM, Some(caught));
                Ok(())
            });
        }
        die_with(&mut command, std::process::id() as i32);
        unsafe {
            // The parent goes after the child looked whether it is there: the
            // kernel sends it SIGTERM.
            command.pre_exec(|| {
                kill(std::process::id() as i32, SIGTERM);
                Ok(())
            });
        }
        let status = command.status().unwrap();
        assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(SIGTERM));
    }
}
