//! Built-in PTY allocation: one fresh pseudo-terminal per Launch.

use std::fs::File;
use std::io;

use rustix::pty::{OpenptFlags, grantpt, ioctl_tiocgptpeer, openpt, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};

/// A PTY pair. Both ends are close-on-exec; the slave reaches the Launch only
/// as its stdio, and `NOCTTY` keeps it from becoming the daemon's terminal.
pub(crate) struct Pty {
    pub master: File,
    pub slave: File,
}

pub(crate) fn open() -> io::Result<Pty> {
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    let master = openpt(flags)?;
    grantpt(&master)?;
    unlockpt(&master)?;
    // Opened from the master, not by path: no race on /dev/pts/N.
    let slave = ioctl_tiocgptpeer(&master, flags)?;
    tcsetwinsize(
        &slave,
        Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )?;
    Ok(Pty {
        master: File::from(master),
        slave: File::from(slave),
    })
}
