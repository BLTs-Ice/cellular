//! Stay awake for the length of a call, or while the modem is being brought
//! up, and let the modem wake the phone for the next call. Both end with
//! the service.
use super::*;
use std::os::unix::process::CommandExt;

const HOLD: &[&str] = &[
    "/usr/bin/systemd-inhibit",
    "--no-ask-password",
    "--what=sleep",
    "--mode=block",
    "--who=cellular",
    "--why=Phone call or modem start",
    "/usr/bin/sleep",
    "infinity",
];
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
    // timeout, the inhibitor and its sleep together.
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: signals only the group this process created and still owns.
        unsafe { libc::kill(-pid, libc::SIGTERM) };
    }
    let _ = child.wait();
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
                    .process_group(0)
                    .spawn()
                    .ok();
            }
            (false, true) => stop(self.held.take().expect("held")),
            _ => {}
        }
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
