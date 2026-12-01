//! Bounded runs of host tools (`bwrap`, `systemd-run`, `systemctl`, `git`).

use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, PoisonError};

use rustix::io::{FdFlags, fcntl_setfd};

/// Serializes spawns so a descriptor made inheritable for one child is never
/// inherited by a concurrent spawn from another thread.
static SPAWN: Mutex<()> = Mutex::new(());

/// Spawns `cmd` under the spawn lock.
pub(crate) fn spawn(cmd: &mut Command) -> io::Result<Child> {
    let _guard = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    cmd.spawn()
}

/// Spawns `cmd` with each of `inherit` passed down at its current number. The
/// descriptor is inheritable only inside the spawn lock and is closed in
/// this process before the lock is released.
pub(crate) fn spawn_inheriting<const N: usize>(
    cmd: &mut Command,
    inherit: [OwnedFd; N],
) -> io::Result<Child> {
    let _guard = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    for fd in &inherit {
        fcntl_setfd(fd, FdFlags::empty())?;
    }
    let child = cmd.spawn();
    drop(inherit);
    child
}
use std::thread;
use std::time::{Duration, Instant};

/// A finished tool run.
#[derive(Debug)]
pub(crate) struct Ran {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

impl Ran {
    /// A one-line description for error reports.
    pub fn describe(&self) -> String {
        let stderr = self.stderr.trim();
        if stderr.is_empty() {
            format!("{}", self.status)
        } else {
            format!("{}: {stderr}", self.status)
        }
    }
}

/// Runs `cmd` with no stdin, capturing output, and kills it after `timeout`.
/// A timeout is an error: a hung capability check is not a passed one.
pub(crate) fn run(cmd: &mut Command, timeout: Duration) -> io::Result<Ran> {
    let mut child = spawn(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out = thread::spawn(move || read_all(stdout.as_mut()));
    let err = thread::spawn(move || read_all(stderr.as_mut()));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out after {timeout:?}"),
            ));
        }
        thread::sleep(Duration::from_millis(10));
    };
    Ok(Ran {
        status,
        stdout: String::from_utf8(
            out.join()
                .map_err(|_| io::Error::other("stdout reader stopped"))??,
        )
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        stderr: String::from_utf8_lossy(
            &err.join()
                .map_err(|_| io::Error::other("stderr reader stopped"))??,
        )
        .into_owned(),
    })
}

fn read_all(pipe: Option<&mut impl Read>) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    pipe.ok_or_else(|| io::Error::other("missing command pipe"))?
        .read_to_end(&mut buf)?;
    Ok(buf)
}

/// Clears `cmd`'s environment down to what `systemd-run --user` and
/// `systemctl --user` need to reach the user manager.
pub(crate) fn user_manager(cmd: &mut Command) -> &mut Command {
    cmd.env_clear().env("PATH", "/usr/bin");
    for key in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd
}
