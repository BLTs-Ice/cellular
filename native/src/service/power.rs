//! Stay awake for the length of a call, or while the modem is being brought
//! up, and let the modem wake the phone for the next call. Both end with
//! the service.
//!
//! While the modem may wake the phone, everything it receives also stops a
//! sleep that is about to begin. Going to sleep causes such traffic: Wi-Fi
//! goes off, and programs look for the internet over the mobile network. So
//! packaging/sleep gives the permission only once everything is ready for
//! the sleep. Until then an `Attention` watches for messages about calls.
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

/// Keeps the system awake from the moment a message arrives until it is dealt
/// with, that is until the lock is held if it announces a call. A suspend
/// that has already begun is given up.
pub(in crate::service) struct Attention(OwnedFd);
impl Attention {
    pub(in crate::service) fn new() -> Option<Self> {
        // SAFETY: the new descriptor is owned here at once.
        unsafe {
            let raw = libc::epoll_create1(libc::EPOLL_CLOEXEC);
            (raw >= 0).then(|| Self(OwnedFd::from_raw_fd(raw)))
        }
    }
    /// Messages arrive here as well. Asking twice does no harm, and the
    /// kernel drops the entry when the descriptor is closed.
    pub(in crate::service) fn watch(&self, fd: RawFd) {
        let mut event = libc::epoll_event {
            events: (libc::EPOLLIN | libc::EPOLLWAKEUP) as u32,
            u64: 0,
        };
        // SAFETY: the event is only read during the call.
        unsafe { libc::epoll_ctl(self.0.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut event) };
    }
    /// What has arrived so far is dealt with. Never waits.
    pub(in crate::service) fn done(&self) {
        const ROOM: usize = 8;
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; ROOM];
        // SAFETY: there is room for as many entries as are asked for.
        unsafe { libc::epoll_wait(self.0.as_raw_fd(), events.as_mut_ptr(), ROOM as i32, 0) };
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

    /// Let the modem end s2idle, or not. The link tells packaging/sleep which
    /// file gives the permission. A kernel without the wake support has no
    /// such file, which is harmless.
    pub(super) fn wake(&mut self, link: &Path, file: &Path, on: bool) {
        if on == self.armed.is_some() {
            return;
        }
        if on {
            // One that a crashed service has left behind may be out of date.
            let _ = fs::remove_file(link);
            if fs::write(file, "disabled\n").is_ok()
                && std::os::unix::fs::symlink(file, link).is_ok()
            {
                self.armed = Some(link.to_path_buf());
            }
        } else {
            self.disarm();
        }
    }
    fn disarm(&mut self) {
        if let Some(link) = self.armed.take() {
            let _ = fs::write(&link, "disabled\n");
            let _ = fs::remove_file(link);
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
        self.disarm();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_modem_may_wake_a_sleeping_phone_while_the_service_runs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (file, link) = (tmp.path().join("wakeup"), tmp.path().join("link"));
        let hook = |when: &str| -> Result<String> {
            let script = concat!(env!("CARGO_MANIFEST_DIR"), "/packaging/sleep");
            let done = std::process::Command::new("/bin/sh")
                .args([script, when, "suspend"])
                .env("CELLULAR_WAKE", &link)
                .status()?;
            assert!(done.success());
            Ok(fs::read_to_string(&file)?)
        };
        fs::write(&file, "enabled\n")?;
        let mut power = Power::default();
        power.wake(&link, &file, false);
        // Without the service nobody could handle the call.
        assert_eq!(hook("post")?, "enabled\n");
        power.wake(&link, &file, true);
        // Awake: what the modem receives is no reason not to fall asleep.
        assert_eq!(fs::read_to_string(&file)?, "disabled\n");
        assert_eq!(hook("pre")?, "enabled\n");
        power.wake(&link, &file, true);
        assert_eq!(fs::read_to_string(&file)?, "enabled\n");
        assert_eq!(hook("post")?, "disabled\n");
        hook("pre")?;
        power.wake(&link, &file, false);
        assert_eq!(fs::read_to_string(&file)?, "disabled\n");
        assert_eq!(hook("pre")?, "disabled\n");
        // A link that was left behind is replaced.
        std::os::unix::fs::symlink(tmp.path().join("old"), &link)?;
        power.wake(&link, &file, true);
        assert_eq!(hook("pre")?, "enabled\n");
        drop(power);
        assert_eq!(hook("pre")?, "disabled\n");
        // A missing file never latches the armed state.
        let mut power = Power::default();
        power.wake(&link, &tmp.path().join("missing/wakeup"), true);
        assert!(power.armed.is_none() && !link.is_symlink());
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
        let attention = Attention::new().unwrap();
        attention.watch(port.as_raw_fd());
        attention.watch(port.as_raw_fd());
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
