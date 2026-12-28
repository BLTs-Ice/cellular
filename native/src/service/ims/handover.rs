//! LTE to Wi-Fi on an answered dialog. The old bearer and its routes stay
//! authoritative until the worker acknowledges the switch. Every private
//! message belongs to one attempt, even when CALL_ID is reused.
use super::*;

const SETTLE: f64 = 5.;
pub(super) const PREPARE: f64 = 42.;
const COMMIT_GRACE: f64 = 12.;
#[cfg(test)]
mod tests;
type Target = (String, Ipv4Addr);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Challenge,
    Negotiating,
    Committing,
}

pub(super) struct Returning {
    id: u64,
    target: Target,
    started: f64,
    phase: Phase,
}

pub(super) fn record(op: &[u8], id: u64, data: &[u8]) -> Vec<u8> {
    [op, &id.to_be_bytes(), data].concat()
}
pub(super) fn split(data: &[u8]) -> Result<(u64, &[u8])> {
    let (token, body) = data.split_at_checked(8).context("ims-state")?;
    let id = u64::from_be_bytes(token.try_into()?);
    ensure!(id != 0, "ims-state");
    Ok((id, body))
}

// Both ends use the same CLOCK_BOOTTIME deadline. A slow SIM read,
// suspend or queued start must not give a late worker a fresh timeout.
fn start_data(started: f64, target: &Target) -> Vec<u8> {
    let expires = (((started + PREPARE) * 1000.) as u64).to_be_bytes();
    [&expires[..], &target.1.octets()[..], target.0.as_bytes()].concat()
}
pub(super) fn read_start(data: &[u8], t: f64) -> Result<(f64, Target)> {
    let (ms, bytes) = split(data)?;
    let expires = ms as f64 / 1000.;
    ensure!(expires > t && expires <= t + PREPARE, "wifi-timeout");
    let (raw, name) = bytes.split_at_checked(4).context("wifi-no-link")?;
    let ip = Ipv4Addr::from(<[u8; 4]>::try_from(raw)?);
    let dev = std::str::from_utf8(name).context("wifi-no-link")?;
    ensure!(
        link::wifi_name(dev) && !ip.is_unspecified() && !ip.is_link_local(),
        "wifi-no-link"
    );
    Ok((expires, (dev.to_owned(), ip)))
}

impl Ims {
    fn target_ready(&self, t: f64) -> bool {
        self.policy.lte.ready(t)
            && self.policy.wifi.ready(t)
            && self.link.is_some()
            && t - self.link_since >= SETTLE
            && self.transfer_at.is_none()
    }
    fn returning(&self, id: u64, phase: Phase) -> bool {
        self.returning
            .as_ref()
            .is_some_and(|r| r.id == id && r.phase == phase)
    }
}

impl Service {
    // Some networks release the old dedicated IMS context as soon as
    // the ePDG accepts the handover. Never generalize that to a new SIM,
    // a recycled CID, the internet PDN, or an unrelated LTE loss.
    pub(super) fn returning_after_release(&self) -> bool {
        self.ims.returning.as_ref().is_some_and(|r| {
            r.phase != Phase::Challenge && boot_time() - r.started < PREPARE + COMMIT_GRACE
        }) && self
            .ims
            .pdn
            .as_ref()
            .is_some_and(|p| p.closed_by_network(self.saved_cid(), &self.data))
    }
    fn can_return(&self, t: f64) -> bool {
        self.active_ims(Access::Lte)
            && self.ims.media["result"] == "media"
            && self.ims.target_ready(t)
            && self.ims.worker.as_ref().is_some_and(|w| {
                !w.finished
                    && self
                        .radio
                        .permits_ims(w.subscriber.home, &w.subscriber.equivalent, false)
            })
            && self.state["busy"] == ""
            && self.lte_available()
            && (self.owns_ims() || self.returning_after_release())
            && RUNNING.load(Ordering::Relaxed)
    }
    fn still_here(&self, t: f64) -> bool {
        self.can_return(t)
            && self.ims.returning.as_ref().is_some_and(|r| {
                t - r.started < PREPARE && self.ims.link.as_ref() == Some(&r.target)
            })
    }
    fn recheck(&mut self) -> Result<()> {
        self.ims.probe_at = 0.;
        let t = boot_time();
        self.sample_wifi(t);
        ensure!(self.still_here(t), "state-changed");
        Ok(())
    }
    fn start_return(&mut self, t: f64) -> Result<()> {
        let target = self.ims.link.clone().context("wifi-no-link")?;
        self.ims.return_tried = true;
        self.ims.return_id = self.ims.return_id.checked_add(1).context("ims-state")?;
        let id = self.ims.return_id;
        self.ims.returning = Some(Returning {
            id,
            target: target.clone(),
            started: t,
            phase: Phase::Challenge,
        });
        self.ims.stats = None;
        self.ims.transfer = json!({"target":"wificalling","result":"requesting"});
        self.confirm_ims_card()?;
        self.recheck()?;
        let data = start_data(t, &target);
        self.ims
            .channel()?
            .send(&record(b"wifi-start ", id, &data))?;
        self.state["ims_pending"] = json!(Access::Wifi.name());
        Ok(())
    }
    pub(super) fn cancel_return(&mut self, why: &str) {
        let Some(r) = self.ims.returning.take() else {
            return;
        };
        if let Ok(c) = self.ims.channel() {
            let _ = c.send(&record(b"wifi-cancel ", r.id, &[]));
        }
        let reason = worker::safe(why);
        if reason != "state-changed" {
            self.ims.policy.wifi.failed(reason, "none", boot_time());
            self.state["ims_blocked"] = self.ims.policy.blocked();
        }
        self.state["ims_pending"] = json!("");
        self.ims.transfer = json!({"target":"wificalling","result":reason});
    }
    pub(super) fn reconcile_return(&mut self, t: f64) {
        if let Some(r) = &self.ims.returning {
            if r.phase == Phase::Committing {
                // The worker may have already switched. Resolve its
                // acknowledgment before acting on a second link change.
                if t - r.started >= PREPARE + COMMIT_GRACE {
                    self.cancel_return("wifi-timeout");
                }
            } else if !self.still_here(t) {
                let reason = if t - r.started >= PREPARE {
                    "wifi-timeout"
                } else {
                    "state-changed"
                };
                self.cancel_return(reason);
            }
        } else if !self.ims.return_tried && self.can_return(t) {
            if let Err(e) = self.start_return(t) {
                self.cancel_return(&worker::reason(&e));
            }
        }
    }
    pub(super) fn return_challenge(&mut self, bytes: &[u8]) -> Result<()> {
        let (id, challenge) = split(bytes)?;
        if !self.ims.returning(id, Phase::Challenge) {
            return Ok(());
        }
        let answer = (|| -> Result<()> {
            self.recheck()?;
            let mut response = self.challenge_response(challenge)?;
            self.recheck()?;
            ensure!(self.ims.returning(id, Phase::Challenge), "state-changed");
            self.ims.returning.as_mut().unwrap().phase = Phase::Negotiating;
            let mut packet = record(b"wifi-reply ", id, &response);
            response.fill(0);
            let sent = self.ims.channel()?.send(&packet);
            packet.fill(0);
            sent
        })();
        if let Err(e) = answer {
            self.cancel_return(&worker::reason(&e));
        }
        Ok(())
    }
    pub(super) fn return_event(&mut self, v: &Value) -> Result<()> {
        let id = v["attempt"].as_u64().context("ims-state")?;
        if !self.ims.returning.as_ref().is_some_and(|r| r.id == id) {
            return Ok(());
        }
        match v["stage"].as_str() {
            Some("ready") if self.ims.returning(id, Phase::Negotiating) => {
                let commit = (|| -> Result<()> {
                    self.confirm_ims_card()?;
                    self.recheck()?;
                    ensure!(self.ims.returning(id, Phase::Negotiating), "state-changed");
                    self.ims
                        .channel()?
                        .send(&record(b"wifi-commit ", id, &[]))?;
                    self.ims.returning.as_mut().unwrap().phase = Phase::Committing;
                    self.ims.transfer["result"] = json!("routing");
                    Ok(())
                })();
                if let Err(e) = commit {
                    self.cancel_return(&worker::reason(&e));
                }
            }
            Some("switched") if self.ims.returning(id, Phase::Committing) => {
                let r = self.ims.returning.take().unwrap();
                self.ims.access = Some(Access::Wifi);
                self.ims.bound = Some(r.target);
                self.ims.stats = None;
                self.ims.transfer = json!({"target":"wificalling","result":"same-address",
                    "route_ms":((boot_time()-r.started)*1000.) as u64});
                self.state["ims"] = json!(Access::Wifi.name());
                self.state["ims_pending"] = json!("");
                if self.calls.contains_key(&CALL_ID) {
                    self.state["ims_call"] = self.state["ims"].clone();
                }
                let release = self.release_pdn();
                self.ims.transfer["release"] = json!(release);
                if release == "unconfirmed" {
                    self.ims
                        .policy
                        .lte
                        .failed("handover-failed", release, boot_time());
                    self.state["ims_blocked"] = self.ims.policy.blocked();
                }
                self.ims.probe_at = 0.;
            }
            Some("failed") => self.cancel_return(v["reason"].as_str().unwrap_or("handover-failed")),
            _ => {}
        }
        Ok(())
    }
}
