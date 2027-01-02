//! Connected, anonymous Linux record sockets. Neither the privileged RPC fd
//! nor credentials go to a helper's command line or environment.
use super::*;
use socket2::{Domain, Socket, Type};
use std::{
    io,
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::{Command, Stdio},
};

pub(super) struct Channel(OwnedFd);
impl AsRawFd for Channel {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}
impl Channel {
    pub fn input(self) -> Stdio {
        self.0.into()
    }
    pub fn send_rtp(&self, rtp: &std::net::UdpSocket) -> Result<()> {
        let mut tag = b'R';
        let mut data = libc::iovec {
            iov_base: (&mut tag as *mut u8).cast(),
            iov_len: 1,
        };
        // SAFETY: storage is aligned for cmsghdr and sized for one descriptor.
        // sendmsg synchronously duplicates the fd in the child's socket.
        unsafe {
            let mut control = [0usize; 8];
            let size = size_of::<RawFd>() as u32;
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut data;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            let space = libc::CMSG_SPACE(size) as usize;
            ensure!(space <= size_of_val(&control), "ims-media-socket");
            // usize in glibc, u32 in musl.
            msg.msg_controllen = space as _;
            let h = libc::CMSG_FIRSTHDR(&msg);
            ensure!(!h.is_null(), "ims-media-socket");
            (*h).cmsg_level = libc::SOL_SOCKET;
            (*h).cmsg_type = libc::SCM_RIGHTS;
            (*h).cmsg_len = libc::CMSG_LEN(size) as _;
            libc::CMSG_DATA(h)
                .cast::<RawFd>()
                .write_unaligned(rtp.as_raw_fd());
            ensure!(
                libc::sendmsg(
                    self.as_raw_fd(),
                    &msg,
                    libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT
                ) == 1,
                "ims-media-socket"
            );
        }
        Ok(())
    }
    pub fn pair() -> Result<(Self, Self)> {
        let (a, b) = Socket::pair(Domain::UNIX, Type::SEQPACKET, None)?;
        Ok((Self(a.into()), Self(b.into())))
    }
    pub fn send(&self, bytes: &[u8]) -> Result<()> {
        ensure!(!bytes.is_empty() && bytes.len() <= 4096, "invalid-record");
        // SAFETY: the kernel reads only the supplied bytes, synchronously.
        let n = unsafe {
            libc::send(
                self.as_raw_fd(),
                bytes.as_ptr().cast(),
                bytes.len(),
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error().into());
        }
        ensure!(n as usize == bytes.len(), "short-record");
        Ok(())
    }
    pub fn tell(&self, v: Value) -> Result<()> {
        self.send(&serde_json::to_vec(&v)?)
    }
    pub fn read(&self, limit: usize) -> Result<Option<Vec<u8>>> {
        let mut data = vec![0; limit];
        // SAFETY: MSG_TRUNC reports the full datagram length but writes
        // at most limit bytes. Discard truncated messages in their entirety.
        let n = unsafe {
            libc::recv(
                self.as_raw_fd(),
                data.as_mut_ptr().cast(),
                data.len(),
                libc::MSG_DONTWAIT | libc::MSG_TRUNC,
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(e.into());
        }
        ensure!(n as usize <= limit, "long-record");
        data.truncate(n as usize);
        Ok(Some(data))
    }
    pub fn receive(&self, limit: usize, secs: f64) -> Result<Vec<u8>> {
        wait(self.as_raw_fd(), now() + secs)?;
        let data = self.read(limit)?.context("worker-ended")?;
        ensure!(!data.is_empty(), "worker-ended");
        Ok(data)
    }
    pub fn inherit(raw: RawFd) -> Result<Self> {
        // The parent's descriptors have fixed slots. Never take ownership of
        // argv-supplied descriptors. Require a private connection to the owner.
        ensure!(matches!(raw, 3..=5), "worker-channel");
        let mut cred = libc::ucred {
            pid: 0,
            uid: u32::MAX,
            gid: 0,
        };
        let mut size = size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: valid mutable output and size. On success fd 3..5 was
        // duplicated exclusively for this worker, consumed once at startup.
        unsafe {
            ensure!(
                libc::getsockopt(
                    raw,
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut cred as *mut libc::ucred).cast(),
                    &mut size
                ) == 0
                    && cred.uid == 0
                    && cred.pid == libc::getppid()
                    && libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) == 0,
                "worker-owner"
            );
            Ok(Self(OwnedFd::from_raw_fd(raw)))
        }
    }
}

pub(super) fn child_process(file: &str) -> Command {
    let mut p = Command::new(file);
    p.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
    p
}
pub(super) fn spawn(cmd: &mut Command, sources: &[RawFd]) -> Result<Child> {
    ensure!(sources.len() <= 3, "invalid-fds");
    let parent = std::process::id();
    let mut high = Vec::new();
    for &fd in sources {
        // SAFETY: F_DUPFD_CLOEXEC creates a new owned fd outside target slots.
        let f = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10) };
        if f < 0 {
            return Err(io::Error::last_os_error().into());
        }
        high.push(unsafe { OwnedFd::from_raw_fd(f) });
    }
    // SAFETY: only async-signal-safe syscalls between fork and exec. The
    // arrays already exist and are alive until Command::spawn returns.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::ECHILD));
            }
            for (index, fd) in high.iter().enumerate() {
                if libc::dup2(fd.as_raw_fd(), index as i32 + 3) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(cmd.spawn()?)
}

pub(super) fn terminate(p: &mut Child, grace: f64) {
    if !matches!(p.try_wait(), Ok(None)) {
        return;
    }
    // SAFETY: the child has not yet been reaped, so its PID is not reusable.
    unsafe {
        libc::kill(p.id() as i32, libc::SIGTERM);
    }
    let until = now() + grace;
    while now() < until {
        if !matches!(p.try_wait(), Ok(None)) {
            return;
        }
        nap(0.05);
    }
    let _ = p.kill();
    let _ = p.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_records_and_truncation() {
        let (a, b) = Channel::pair().unwrap();
        assert!(b.read(8).unwrap().is_none());
        a.send(&[1; 33]).unwrap();
        a.send(&[2; 32]).unwrap();
        assert!(b.read(32).is_err());
        assert_eq!(b.receive(32, 1.).unwrap(), vec![2; 32]);
        drop(a);
        assert!(b.receive(32, 0.2).is_err());
    }
}
