//! Audio for a circuit-switched call. The modem carries speech on its own
//! PCM link, and a worker in the user's sound session joins that link to the
//! microphone and speakers while the call is connected. IMS calls bring
//! their own media worker.
use super::*;
use std::{os::unix::process::CommandExt, process::Stdio, thread, time::Duration};

const UNIT: &[&str] = &[
    "/usr/bin/systemd-run",
    "--quiet",
    "--wait",
    "--pipe",
    "--collect",
    "--service-type=exec",
    "--uid=tablet",
    "--property=ProtectHome=tmpfs",
    "--property=ProtectSystem=strict",
    "--property=PrivateTmp=yes",
    "--property=PrivateNetwork=yes",
    "--property=NoNewPrivileges=yes",
    "--property=RestrictAddressFamilies=AF_UNIX",
    "--property=LimitCORE=0",
    "--property=DevicePolicy=closed",
    "--property=DeviceAllow=char-alsa rw",
    "--property=BindReadOnlyPaths=/run/user/1000/pulse/native /run/user/1000/bus",
    "--setenv=HOME=/tmp",
    "--setenv=XDG_CONFIG_HOME=/tmp/phone",
    "--setenv=PULSE_SERVER=unix:/run/user/1000/pulse/native",
    "--setenv=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus",
    "/usr/lib/cellular/out/voice/d211-voice",
    "--call",
];
// Long enough for any call. A longer one gets a new worker on the next tick.
const SECONDS: u32 = 6 * 3600;
// A worker that ends early has given up on the sound devices. Starting it
// over on every tick would only repeat that.
pub(super) const ATTEMPTS: u8 = 3;

pub(super) struct Voice {
    helper: &'static [&'static str],
    worker: Option<Child>,
    call: Option<u64>,
    attempts: u8,
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            helper: UNIT,
            worker: None,
            call: None,
            attempts: 0,
        }
    }
}

fn stop(mut child: Child) {
    // A closed input asks the worker to end. The signal covers one that is
    // stuck: the helper leads its own process group.
    drop(child.stdin.take());
    for _ in 0..20 {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: signals only the group this process created and still owns.
        unsafe { libc::kill(-pid, libc::SIGTERM) };
    }
    let _ = child.wait();
}

impl Voice {
    /// `call` is the connected circuit-switched call, if there is one.
    pub(super) fn call(&mut self, call: Option<u64>) {
        if self.call != call {
            if let Some(child) = self.worker.take() {
                stop(child);
            }
            self.call = call;
            self.attempts = 0;
        }
        if let Some(child) = &mut self.worker {
            if !matches!(child.try_wait(), Ok(None)) {
                self.worker = None;
            }
        }
        if let (Some(id), None, true) = (call, &self.worker, self.attempts < ATTEMPTS) {
            self.attempts += 1;
            // A failed worker only loses the audio. The call itself stays up
            // and the user can still end it.
            self.worker = command(self.helper, SECONDS)
                .arg(id.to_string())
                .stdin(Stdio::piped())
                .process_group(0)
                .spawn()
                .ok();
        }
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        if let Some(child) = self.worker.take() {
            stop(child);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_follows_the_connected_call() {
        let mut voice = Voice::default();
        voice.helper = &["/usr/bin/cat"];
        voice.call(None);
        assert!(voice.worker.is_none());
        voice.call(Some(1));
        let first = voice.worker.as_ref().map(Child::id);
        assert!(first.is_some());
        voice.call(Some(1));
        assert_eq!(voice.worker.as_ref().map(Child::id), first);
        // Another call never inherits the first one's worker.
        voice.call(Some(2));
        assert!(voice.worker.is_some());
        assert_ne!(voice.worker.as_ref().map(Child::id), first);
        let started = now();
        voice.call(None);
        assert!(voice.worker.is_none() && now() - started < 2.);
    }

    #[test]
    fn a_worker_that_gives_up_is_not_restarted_forever() {
        let mut voice = Voice::default();
        voice.helper = &["/usr/bin/true"];
        for _ in 0..40 {
            voice.call(Some(1));
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(voice.attempts, ATTEMPTS);
        assert!(voice.worker.is_none());
        // The next call starts with a full allowance.
        voice.call(None);
        voice.call(Some(1));
        assert_eq!(voice.attempts, 1);
    }
}
