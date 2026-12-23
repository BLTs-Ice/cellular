//! Stay awake for the length of a call, or while the modem is being brought
//! up, and let the modem wake the phone for the next call. Both end with
//! the service.
use super::*;
use std::{
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::Stdio,
};

const HOLD: &[&str] = &[
    "/usr/bin/systemd-inhibit",
    "--no-ask-password",
    "--what=sleep",
    "--mode=block",
    "--who=cellular",
    "--why=Phone call or modem start",
    // Runs once the lock is held, and ends with its input.
    "/usr/bin/cat",
];
// The lock usually takes less than a tenth of this.
const CONFIRM: f64 = 1.;
// Long enough for any call. A longer one takes a new hold on the next tick.
const HOLD_SECONDS: u32 = 6 * 3600;

pub(super) struct Power {
    pub(super) helper: &'static [&'static str],
    held: Option<Child>,
    armed: Option<PathBuf>,
}

impl Default for Power {
    fn default() -> Self {
        Self {
            helper: HOLD,
            held: None,
            armed: None,
        }
    }
}

fn stop(mut child: Child) {
    // The helper leads its own process group, so one signal ends the
    // timeout, the inhibitor and its command together.
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: signals only the group this process created and still owns.
        unsafe { libc::kill(-pid, libc::SIGTERM) };
    }
    let _ = child.wait();
}

/// The phone may already be on its way back to sleep. Go on only when the
/// lock is held, which the helper tells by returning the line.
fn confirm(child: &mut Child) {
    if let (Some(input), Some(output)) = (&mut child.stdin, &child.stdout) {
        let _ = input.write_all(b"\n");
        let _ = poll(&[output.as_raw_fd()], CONFIRM);
    }
}

/// Keeps the system awake from the moment a message of the modem arrives
/// until it is dealt with, that is until the lock is held if it announces a
/// call. A suspend that has already begun is given up.
pub(super) struct Attention(OwnedFd);
impl Attention {
    pub(super) fn new(port: RawFd) -> Option<Self> {
        let mut event = libc::epoll_event {
            events: (libc::EPOLLIN | libc::EPOLLWAKEUP) as u32,
            u64: 0,
        };
        // SAFETY: the new descriptor is owned here at once, and the event is
        // only read during the call. The kernel drops the entry when the
        // port is closed.
        unsafe {
            let raw = libc::epoll_create1(libc::EPOLL_CLOEXEC);
            let epoll = (raw >= 0).then(|| OwnedFd::from_raw_fd(raw))?;
            let added = libc::epoll_ctl(raw, libc::EPOLL_CTL_ADD, port, &mut event);
            (added == 0).then_some(Self(epoll))
        }
    }
    /// What has arrived so far is dealt with. Never waits.
    pub(super) fn done(&self) {
        let mut event = libc::epoll_event { events: 0, u64: 0 };
        // SAFETY: event has room for the one entry that is asked for.
        unsafe { libc::epoll_wait(self.0.as_raw_fd(), &mut event, 1, 0) };
    }
}

impl Power {
    /// Block suspend while there is something to stay awake for.
    pub(super) fn hold(&mut self, busy: bool) {
        if let Some(child) = &mut self.held {
            if !matches!(child.try_wait(), Ok(None)) {
                self.held = None;
            }
        }
        match (busy, self.held.is_some()) {
            (true, false) => {
                // A failed helper only loses the hold. Calls still work
                // while the phone is otherwise kept awake.
                self.held = command(self.helper, HOLD_SECONDS)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .process_group(0)
                    .spawn()
                    .ok();
                self.held.as_mut().map(confirm);
            }
            (false, true) => stop(self.held.take().expect("held")),
            _ => {}
        }
    }

    #[cfg(test)]
    pub(super) fn holding(&self) -> bool {
        self.held.is_some()
    }

    /// Allow or forbid the modem to end s2idle. A kernel without the wake
    /// support has no such file or refuses the write. Both are harmless.
    pub(super) fn wake(&mut self, file: &Path, on: bool) {
        if on == self.armed.is_some() {
            return;
        }
        if on {
            if fs::write(file, "enabled\n").is_ok() {
                self.armed = Some(file.to_path_buf());
            }
        } else if let Some(file) = self.armed.take() {
            let _ = fs::write(file, "disabled\n");
        }
    }
}

/// Every backlight is switched off. A computer without one is never dark.
pub(super) fn dark(backlights: &Path) -> bool {
    let mut off = fs::read_dir(backlights)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|d| fs::read_to_string(d.path().join("bl_power")).ok())
        .map(|power| power.trim() != "0")
        .peekable();
    off.peek().is_some() && off.all(|off| off)
}

impl Drop for Power {
    fn drop(&mut self) {
        if let Some(child) = self.held.take() {
            stop(child);
        }
        if let Some(file) = self.armed.take() {
            let _ = fs::write(file, "disabled\n");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_follows_the_service_and_is_withdrawn_on_drop() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("wakeup");
        fs::write(&file, "disabled\n")?;
        let mut power = Power::default();
        power.wake(&file, false);
        assert_eq!(fs::read_to_string(&file)?, "disabled\n");
        power.wake(&file, true);
        power.wake(&file, true);
        assert_eq!(fs::read_to_string(&file)?, "enabled\n");
        power.wake(&file, false);
        assert_eq!(fs::read_to_string(&file)?, "disabled\n");
        power.wake(&file, true);
        drop(power);
        assert_eq!(fs::read_to_string(&file)?, "disabled\n");
        // A missing file never latches the armed state.
        let mut power = Power::default();
        power.wake(&tmp.path().join("missing/wakeup"), true);
        assert!(power.armed.is_none());
        Ok(())
    }

    #[test]
    fn dark_means_that_every_backlight_is_off() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        assert!(!dark(&tmp.path().join("missing")));
        assert!(!dark(tmp.path()));
        let set = |name: &str, power: &str| -> Result<bool> {
            fs::create_dir_all(tmp.path().join(name))?;
            fs::write(tmp.path().join(name).join("bl_power"), power)?;
            Ok(dark(tmp.path()))
        };
        assert!(!set("panel", "0\n")?);
        assert!(set("panel", "4\n")?);
        assert!(!set("second", "0\n")?);
        assert!(set("second", "1\n")?);
        Ok(())
    }

    #[test]
    fn a_hold_counts_once_the_lock_is_taken() {
        let mut power = Power::default();
        power.helper = &["/usr/bin/sh", "-c", "sleep 0.3; exec cat"];
        let started = now();
        power.hold(true);
        assert!((0.3..0.9).contains(&(now() - started)));
        power.hold(false);
        // Without an answer the call matters more than the lock.
        power.helper = &["/usr/bin/sleep", "30"];
        let started = now();
        power.hold(true);
        assert!((1. ..1.5).contains(&(now() - started)));
        assert!(power.holding());
    }

    #[test]
    fn attention_never_waits_and_leaves_the_message_alone() -> Result<()> {
        let (mut modem, port) = UnixStream::pair()?;
        let attention = Attention::new(port.as_raw_fd()).unwrap();
        attention.done();
        modem.write_all(b"ring")?;
        let started = now();
        attention.done();
        attention.done();
        assert!(now() - started < 0.1);
        assert_eq!(poll(&[port.as_raw_fd()], 0.)?, [port.as_raw_fd()]);
        drop(port);
        attention.done();
        Ok(())
    }

    #[test]
    fn hold_is_idempotent_and_released_when_calls_end() {
        let mut power = Power::default();
        power.helper = &["/usr/bin/sleep", "30"];
        power.hold(false);
        assert!(power.held.is_none());
        power.hold(true);
        let first = power.held.as_ref().map(Child::id);
        assert!(first.is_some());
        power.hold(true);
        assert_eq!(power.held.as_ref().map(Child::id), first);
        let started = now();
        power.hold(false);
        assert!(power.held.is_none() && now() - started < 5.);
        // A helper that ends by itself is replaced while the call lasts.
        power.helper = &["/usr/bin/true"];
        power.hold(true);
        nap(0.3);
        power.hold(true);
        assert!(power.held.is_some());
        power.hold(false);
    }
}
