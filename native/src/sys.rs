//! Linux primitives shared by the modem owner and the IMS workers.
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::RawFd,
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::Path,
    process::{Command, Output, Stdio},
    time::Duration,
};

/// Tests of long waits let time pass faster for their own thread. The
/// processes and threads around them keep the normal pace.
#[cfg(test)]
pub mod pace {
    thread_local!(static PACE: std::cell::Cell<f64> = const { std::cell::Cell::new(1.) });
    thread_local!(static SLEPT: std::cell::Cell<f64> = const { std::cell::Cell::new(0.) });
    pub fn set(times: f64) {
        PACE.set(times);
    }
    pub fn get() -> f64 {
        PACE.get()
    }
    /// The phone was asleep for so long. Only one of the clocks went on.
    pub fn sleep(seconds: f64) {
        SLEPT.set(SLEPT.get() + seconds);
    }
    pub fn slept() -> f64 {
        SLEPT.get()
    }
}
#[cfg(not(test))]
mod pace {
    pub const fn get() -> f64 {
        1.
    }
    pub const fn slept() -> f64 {
        0.
    }
}

pub fn clock(id: libc::clockid_t) -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: ts points to an initialized timespec for the duration of this call.
    assert_eq!(unsafe { libc::clock_gettime(id, &mut ts) }, 0);
    ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9
}

pub fn now() -> f64 {
    clock(libc::CLOCK_MONOTONIC) * pace::get()
}
pub fn boot_time() -> f64 {
    clock(libc::CLOCK_BOOTTIME) * pace::get() + pace::slept()
}
pub fn wall_time() -> f64 {
    clock(libc::CLOCK_REALTIME)
}
pub fn nap(seconds: f64) {
    std::thread::sleep(Duration::from_secs_f64(seconds.max(0.0) / pace::get()))
}

pub fn poll(fds: &[RawFd], timeout: f64) -> Result<Vec<RawFd>> {
    let mut items: Vec<_> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let end = now() + timeout;
    loop {
        let ms = ((end - now()).max(0.0) * 1000.0 / pace::get()).ceil() as i32;
        // SAFETY: items is valid for exactly len pollfd records. No FD is consumed.
        let rc = unsafe { libc::poll(items.as_mut_ptr(), items.len() as _, ms) };
        if rc >= 0 {
            return Ok(items
                .iter()
                .filter(|it| it.revents != 0)
                .map(|it| it.fd)
                .collect());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err.into());
        }
    }
}

pub fn wait(fd: RawFd, deadline: f64) -> Result<()> {
    let remaining = deadline - now();
    if remaining <= 0.0 || poll(&[fd], remaining)?.is_empty() {
        return Err(io::Error::from(io::ErrorKind::TimedOut).into());
    }
    Ok(())
}

pub fn timed_out(err: &anyhow::Error) -> bool {
    err.downcast_ref::<io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        )
    })
}

/// Root in the installed service, which refuses to run as anyone else.
fn own_uid() -> u32 {
    // SAFETY: geteuid cannot fail and touches no memory.
    unsafe { libc::geteuid() }
}

/// A file only the service's user may read or change.
pub fn private_file(path: &Path, limit: usize) -> Result<Vec<u8>> {
    owned_file(path, limit, 0o077)
}

/// A file anyone may read, but only the service's user may change.
pub fn public_file(path: &Path, limit: usize) -> Result<Vec<u8>> {
    owned_file(path, limit, 0o022)
}

fn owned_file(path: &Path, limit: usize, refused: u32) -> Result<Vec<u8>> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = f.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == own_uid() && meta.mode() & refused == 0,
        "unsafe-private-file"
    );
    ensure!(
        meta.len() > 0 && meta.len() <= limit as u64,
        "invalid-private-file-size"
    );
    let mut data = Vec::with_capacity(meta.len() as usize);
    f.take(meta.len() + 1).read_to_end(&mut data)?;
    ensure!(data.len() == meta.len() as usize, "private-file-changed");
    Ok(data)
}

pub fn private_dir(path: &Path) -> Result<()> {
    let m = path.symlink_metadata()?;
    ensure!(
        m.is_dir() && m.uid() == own_uid() && m.mode() & 0o077 == 0,
        "unsafe-private-directory"
    );
    Ok(())
}
pub fn private_json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&private_file(path, 65536)?)?)
}

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut data = [0; N];
    File::open("/dev/urandom")?.read_exact(&mut data)?;
    Ok(data)
}

// The temporary inode is private until its full contents and final mode are
// ready. The parent directory is never taken from a client command.
pub fn atomic(
    path: &Path,
    data: &[u8],
    mode: u32,
    group: Option<u32>,
    durable: bool,
) -> Result<()> {
    let dir = path.parent().context("missing directory")?;
    let tmp = dir.join(format!(".cellular-{}", hex::encode(random::<12>()?)));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<()> {
        f.write_all(data)?;
        if let Some(gid) = group {
            std::os::unix::fs::fchown(&f, None, Some(gid))?;
        }
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        if durable {
            f.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        if durable {
            File::open(dir)?.sync_all()?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
pub fn write_json(path: &Path, v: &Value, mode: u32) -> Result<()> {
    atomic(path, &serde_json::to_vec(v)?, mode, None, false)
}
pub fn unlink(path: impl AsRef<Path>) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn command(args: &[&str], seconds: u32) -> Command {
    let mut cmd = Command::new("/usr/bin/timeout");
    cmd.args(["-k", "3", &seconds.to_string()])
        .args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

pub fn run(args: &[&str], seconds: u32) -> Result<()> {
    ensure!(command(args, seconds).status()?.success(), "helper-failed");
    Ok(())
}
pub fn output(args: &[&str], seconds: u32) -> Result<Output> {
    Ok(command(args, seconds).stdout(Stdio::piped()).output()?)
}
pub fn query(args: &[&str], seconds: u32) -> Result<String> {
    let result = output(args, seconds)?;
    if !result.status.success() {
        bail!("helper-failed");
    }
    Ok(String::from_utf8(result.stdout)?)
}
