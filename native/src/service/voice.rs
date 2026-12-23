//! Audio for a circuit-switched call. The modem carries speech on its own
//! PCM link, and a worker in the user's sound session joins that link to the
//! microphone and speakers while the call is connected. IMS calls bring
//! their own media worker. Before the answer the worker plays a ringing tone
//! for calls of either kind.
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
    "/usr/lib/cellular/out/voice/cellular-voice",
];
// Long enough for any call. A longer one gets a new worker on the next tick.
const SECONDS: u32 = 6 * 3600;
// A worker that ends early has given up on the sound devices. Starting it
// over on every tick would only repeat that.
pub(super) const ATTEMPTS: u8 = 3;

/// What the worker has to do.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Task {
    /// It rings at the other end, and nobody else lets the caller hear it.
    Ring,
    /// This circuit-switched call is connected.
    Call(u64),
}
impl Task {
    /// The modem's PCM link is silent until a call is connected. An IMS call
    /// has its own media worker, and that one knows whether the network plays
    /// something before the answer. If not, `rings` is true.
    pub(super) fn of(state: &Value, rings: bool) -> Option<Self> {
        // The modem numbers its own calls in one byte.
        let own = state["call_id"]
            .as_u64()
            .filter(|id| *id <= u64::from(u8::MAX));
        match state["call"].as_str() {
            Some("alerting") if own.is_some() || rings => Some(Task::Ring),
            Some("active") => own.map(Task::Call),
            _ => None,
        }
    }
}

pub(super) struct Voice {
    helper: &'static [&'static str],
    worker: Option<Child>,
    task: Option<Task>,
    attempts: u8,
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            helper: UNIT,
            worker: None,
            task: None,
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
    pub(super) fn run(&mut self, task: Option<Task>) {
        if self.task != task {
            if let Some(child) = self.worker.take() {
                stop(child);
            }
            self.task = task;
            self.attempts = 0;
        }
        if let Some(child) = &mut self.worker {
            if !matches!(child.try_wait(), Ok(None)) {
                self.worker = None;
            }
        }
        if let (Some(task), None, true) = (task, &self.worker, self.attempts < ATTEMPTS) {
            let (mode, id) = match task {
                Task::Ring => ("--ring", None),
                Task::Call(id) => ("--call", Some(id.to_string())),
            };
            self.attempts += 1;
            // A failed worker only loses the audio. The call itself stays up
            // and the user can still end it.
            self.worker = command(self.helper, SECONDS)
                .arg(mode)
                .args(id)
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
    fn a_ringing_tone_is_made_only_if_nobody_else_does() {
        use Task::*;
        for (call, id, rings, task) in [
            ("alerting", 3, false, Some(Ring)),
            ("active", 3, false, Some(Call(3))),
            // The media worker of a call over IMS.
            ("alerting", 256, false, None),
            ("alerting", 256, true, Some(Ring)),
            ("active", 256, true, None),
            // The app makes this sound, and there is none yet for that one.
            ("incoming", 3, true, None),
            ("dialing", 3, true, None),
            ("ending", 3, true, None),
        ] {
            let state = json!({"call":call,"call_id":id});
            assert!(Task::of(&state, rings) == task, "{call} {id}");
        }
        assert!(Task::of(&json!({"call":"idle","call_id":null}), true).is_none());
    }

    #[test]
    fn worker_follows_the_connected_call() {
        let mut voice = Voice::default();
        voice.helper = &["/bin/sh", "-c", "exec cat", "worker"];
        voice.run(None);
        assert!(voice.worker.is_none());
        let mut seen = vec![];
        // Another call never inherits the first one's worker, nor the tone.
        for task in [Task::Ring, Task::Call(1), Task::Call(2)] {
            voice.run(Some(task));
            let id = voice.worker.as_ref().unwrap().id();
            voice.run(Some(task));
            assert_eq!(voice.worker.as_ref().map(Child::id), Some(id));
            assert!(!seen.contains(&id));
            seen.push(id);
        }
        let started = now();
        voice.run(None);
        assert!(voice.worker.is_none() && now() - started < 2.);
    }

    #[test]
    fn a_worker_that_gives_up_is_not_restarted_forever() {
        let mut voice = Voice::default();
        voice.helper = &["/usr/bin/true"];
        for _ in 0..40 {
            voice.run(Some(Task::Call(1)));
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(voice.attempts, ATTEMPTS);
        assert!(voice.worker.is_none());
        // The next call starts with a full allowance.
        voice.run(None);
        voice.run(Some(Task::Call(1)));
        assert_eq!(voice.attempts, 1);
    }
}
