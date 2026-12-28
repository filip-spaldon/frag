//! The pseudo-terminal a hosted program runs in, and plain reads and writes of terminals.

use anyhow::{Context, Result};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::ptr;
#[cfg(test)]
use std::time::Duration;

/// A PTY of this size: the master, which does not block, and the slave. No child inherits them.
pub(super) fn open_pty(rows: u16, cols: u16) -> Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    let mut size = winsize(rows, cols);
    // SAFETY: `openpty` fills `master` and `slave` on success; the other pointers are valid or null.
    let rc = unsafe { libc::openpty(&mut master, &mut slave, ptr::null_mut(), ptr::null_mut(), &raw mut size) };
    if rc != 0 {
        return Err(io::Error::last_os_error()).context("openpty failed");
    }
    // SAFETY: `openpty` returned fresh owned descriptors.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    add_flag(&master, libc::F_GETFD, libc::F_SETFD, libc::FD_CLOEXEC)?;
    add_flag(&slave, libc::F_GETFD, libc::F_SETFD, libc::FD_CLOEXEC)?;
    add_flag(&master, libc::F_GETFL, libc::F_SETFL, libc::O_NONBLOCK)?;
    Ok((master, slave))
}

fn add_flag(fd: &OwnedFd, get: libc::c_int, set: libc::c_int, flag: libc::c_int) -> Result<()> {
    // SAFETY: `fcntl` on a valid descriptor.
    let rc = unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), get);
        if flags < 0 { flags } else { libc::fcntl(fd.as_raw_fd(), set, flags | flag) }
    };
    if rc < 0 { Err(io::Error::last_os_error()).context("setting up the PTY") } else { Ok(()) }
}

/// Makes the PTY slave the controlling terminal and stdio of the child `cmd` spawns: a new
/// session (so the child leads its own process group), `TIOCSCTTY`, then `dup2` onto 0, 1, 2.
pub(super) fn attach_slave(cmd: &mut Command, slave_fd: RawFd) {
    // SAFETY: only async-signal-safe syscalls are called inside `pre_exec`.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            for target in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                if slave_fd == target {
                    let flags = libc::fcntl(target, libc::F_GETFD);
                    if flags >= 0 {
                        let _ = libc::fcntl(target, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                    }
                } else if libc::dup2(slave_fd, target) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if slave_fd > libc::STDERR_FILENO {
                let _ = libc::close(slave_fd);
            }
            Ok(())
        });
    }
}

fn winsize(rows: u16, cols: u16) -> libc::winsize {
    libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 }
}

/// Sets the PTY size; the kernel sends `SIGWINCH` to the program when it changed.
pub(super) fn set_size(master: &OwnedFd, rows: u16, cols: u16) {
    let size = winsize(rows, cols);
    // SAFETY: `TIOCSWINSZ` reads `size`.
    unsafe {
        libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &raw const size);
    }
}

/// Rows and columns of a terminal, 0 when it does not tell.
pub(super) fn size(fd: RawFd) -> (u16, u16) {
    let mut size = winsize(0, 0);
    // SAFETY: `TIOCGWINSZ` writes a `winsize`; on an error it stays as it is.
    unsafe {
        libc::ioctl(fd, libc::TIOCGWINSZ as _, &raw mut size);
    }
    (size.ws_row, size.ws_col)
}

/// Sends `SIGWINCH` to the program in the foreground so it paints itself again.
pub(super) fn nudge(master: &OwnedFd) {
    // SAFETY: plain syscalls on a valid PTY master.
    unsafe {
        let group = libc::tcgetpgrp(master.as_raw_fd());
        if group > 0 {
            libc::kill(-group, libc::SIGWINCH);
        }
    }
}

pub(super) enum ReadOnce {
    Data(usize),
    Again,
    Closed,
}

pub(super) fn read_once(fd: RawFd, buf: &mut [u8]) -> io::Result<ReadOnce> {
    // SAFETY: `buf` is valid for `buf.len()` bytes.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n >= 0 {
        return Ok(if n == 0 { ReadOnce::Closed } else { ReadOnce::Data(n as usize) });
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EINTR | libc::EAGAIN) => Ok(ReadOnce::Again),
        // Linux returns EIO on the PTY master once all slave descriptors have closed.
        Some(libc::EIO | libc::ECONNRESET) => Ok(ReadOnce::Closed),
        _ => Err(err),
    }
}

/// Writes everything to a test terminal, also to one that is set not to block.
#[cfg(test)]
pub(super) fn write_all(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is valid for `bytes.len()` bytes.
        let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if n > 0 {
            bytes = &bytes[n as usize..];
            continue;
        }
        match io::Error::last_os_error() {
            _ if n == 0 => return Err(io::ErrorKind::WriteZero.into()),
            e if e.kind() == io::ErrorKind::Interrupted => {}
            e if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(1)),
            e => return Err(e),
        }
    }
    Ok(())
}
