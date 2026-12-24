//! A prompt belongs to one card state and one action. Consume its nonce
//! before dispatch, even if the socket goes away or the response is lost.
use super::*;
use crate::sim_pin::{self, Lock, Status};
use cellular::pin::Operation;

struct Prompt {
    action: Operation,
    nonce: String,
    expires: f64,
    status: Status,
}

#[derive(Default)]
pub(super) struct Card {
    pub status: Status,
    pub waiting: bool,
    pub dirty: bool,
    pub(super) serial: u64,
    prompt: Option<Prompt>,
}

impl Card {
    #[cfg(test)]
    pub(super) fn expire_for_test(&mut self) {
        self.prompt.as_mut().unwrap().expires = 0.;
    }

    pub fn changed(&mut self) {
        self.serial = self.serial.wrapping_add(1);
        self.prompt = None;
        self.dirty = true;
    }

    fn begin(&mut self, action: Operation) -> Result<String> {
        let left = self.status.permit(action)?;
        let nonce = hex::encode(random::<16>()?);
        let answer = json!({"token":nonce,"attempts":left,"state":self.status.lock.label()});
        self.prompt = Some(Prompt {
            action,
            nonce,
            expires: boot_time() + 120.,
            status: self.status,
        });
        Ok(answer.to_string())
    }
}

impl Service {
    pub(super) fn sim_event(&mut self, f: &Frame) {
        if !f.instance() {
            return;
        }
        let kind = match (f.key.1, f.num(2)) {
            (778, Some(1)) => "edge-in",
            (778, Some(2)) => "edge-out",
            (778, Some(3)) => "debounce",
            (778, Some(4)) => "inserted",
            (778, Some(5)) => "removed",
            (776, Some(_)) => "refresh",
            _ => return,
        };
        // A tray edge need not mean that a readable card is present.
        // Retire the prompt immediately. Query the card outside dispatch.
        self.radio.sim.changed();
        self.radio.contacts = Default::default();
        self.radio.poll = 0.;
        // Only hardware and SIM indications produce these kinds. A
        // confirmed state change is published separately after a read.
        self.emit(&json!({"event":"sim","kind":kind}));
    }

    pub(super) fn track_sim(&mut self, status: Status) -> Result<()> {
        let sim = &mut self.radio.sim;
        let changed = sim.status.lock != status.lock || sim.status.enabled != status.enabled;
        if sim.status != status {
            sim.prompt = None;
            self.radio.contacts = Default::default();
        }
        sim.status = status;
        sim.dirty = false;
        if !sim.waiting
            && (status.lock.user_action()
                || matches!(status.lock, Lock::Absent | Lock::Initializing))
        {
            sim.waiting = true;
            self.observe_card(None)?;
            self.radio.ps_home = false;
            self.radio.serving = None;
            update(
                &mut self.state,
                json!({"registered":false,"rat":"","bars":0,"signal":0}),
            );
        }
        if changed {
            self.emit(&json!({"event":"sim","kind":"state",
                "state":status.lock.label(),"enabled":status.enabled}));
        }
        if status.lock == Lock::Absent && self.board.slot_power().is_some() {
            self.clear_link(true)?;
            self.detach();
            self.radio.sim.status = status;
            self.radio.sim.waiting = true;
            self.start.powered_off();
            let _ = self.host.power_slot(&self.board, false);
        }
        Ok(())
    }

    pub(super) fn probe_sim(&mut self) -> Result<Status> {
        let serial = self.radio.sim.serial;
        let status = sim_pin::read(self)?;
        ensure!(self.radio.sim.serial == serial, notice!("sim_pin_stale"));
        self.track_sim(status)?;
        Ok(status)
    }

    pub(super) fn poll_card(&mut self) -> Result<()> {
        if self.radio.sim.waiting || self.radio.sim.dirty {
            self.radio.poll = now() + 3.;
            let Ok(now_card) = self.probe_sim() else {
                return Ok(());
            };
            if self.radio.sim.waiting {
                if now_card.lock != Lock::Ready {
                    if now_card.lock != Lock::Initializing {
                        self.radio.poll = now() + 15.;
                    }
                    return Ok(());
                }
                self.radio.sim.waiting = false;
                self.radio.unlocked = true;
                return self.finish_attach();
            }
        }
        self.refresh()
    }

    pub(super) fn sim_idle(&self) -> Result<()> {
        ensure!(
            !self.occupied()
                && !self.start.running()
                && !self.ims.moving()
                && self.state["ims_stopping"] != true
                && !self.data.closing()
                && self.data.starting.is_none(),
            notice!("sim_busy")
        );
        Ok(())
    }

    pub(super) fn pin_command(&mut self, args: &[&str]) -> Result<String> {
        if args == ["status"] {
            return Ok(self.probe_sim()?.summary().to_string());
        }
        let Some((&verb, rest)) = args.split_first() else {
            bail!(notice!("sim_pin_input"))
        };
        let action = Operation::parse(verb).context(notice!("sim_pin_input"))?;
        if rest.is_empty() {
            self.sim_idle()?;
            self.probe_sim()?;
            self.sim_idle()?;
            return self.radio.sim.begin(action);
        }
        let (token, codes) = rest.split_first().unwrap();
        let prompt = self
            .radio
            .sim
            .prompt
            .take()
            .context(notice!("sim_pin_stale"))?;
        ensure!(
            prompt.action == action && &prompt.nonce == token && boot_time() < prompt.expires,
            notice!("sim_pin_stale")
        );
        ensure!(action.valid(codes), notice!("sim_pin_input"));
        self.sim_idle()?;
        let status = self.probe_sim()?;
        self.sim_idle()?;
        ensure!(
            status == prompt.status && boot_time() < prompt.expires,
            notice!("sim_pin_stale")
        );
        status.permit(action)?;
        // Never resubmit. Even an unsuccessful response can change counters.
        let sent = sim_pin::submit(self, action, codes);
        self.radio.sim.dirty = true;
        self.radio.poll = 0.;
        let readback = self.probe_sim();
        sent?;
        // The modem can report a refresh during the very first status read.
        // Keep the acknowledgement separate from the asynchronous state.
        // A subscriber can wait for the next state without a second submit.
        let observed = readback.unwrap_or_default();
        let mut result = observed.summary();
        result["accepted"] = json!(true);
        result["pending"] = json!(
            observed.lock != Lock::Ready
                || (action == Operation::Disable && observed.enabled != Some(false))
                || (action == Operation::Enable && observed.enabled != Some(true))
        );
        Ok(result.to_string())
    }
}
