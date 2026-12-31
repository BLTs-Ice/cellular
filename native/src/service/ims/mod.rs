//! Long-lived IMS registration using the enabled transports.
//! One owner thread serializes all modem requests, including the optional
//! handovers. Workers have their own anonymous namespaces.
use super::*;
use crate::carrier::Subscription;
use std::net::{Ipv4Addr, Ipv6Addr};
mod card;
mod control;
mod handover;
mod ipc;
mod link;
mod pdn;
mod policy;
mod sip;
mod wifi;
mod worker;
use ipc::Channel;
pub(super) use link::{check_parent, wifi_link};
use pdn::{unicast, Bearer};
pub(crate) use policy::Access;
use policy::Policy;
pub(crate) use sip::check_library;
pub(super) use worker::launch;
pub(crate) use worker::run_worker;
const CALL_ID: u16 = 256;
/// How long the screen has to be on before calls go back to Wi-Fi. A look at
/// the clock is no reason to register twice, and whoever wants to make a call
/// has usually dialed by then.
const IN_USE: f64 = 60.;
/// How long a change from one registration to the next may keep the phone
/// awake.
const CHANGE: f64 = 20.;
/// A registration that has lasted this long was no mistake.
const PROVEN: f64 = 120.;

#[derive(Default)]
pub(super) struct Ims {
    pub(super) supported: bool,
    pub(super) access: Option<Access>,
    pub(super) prevent_dial: f64,
    policy: Policy,
    link: Option<(String, Ipv4Addr)>,
    bound: Option<(String, Ipv4Addr)>,
    link_since: f64,
    probe_at: f64,
    /// From when on calls may go over Wi-Fi although VoLTE is there. Not
    /// while the screen is dark.
    wifi_from: f64,
    /// Until then the phone stays awake for the next registration.
    change_until: f64,
    watcher: Option<socket2::Socket>,
    pdn: Option<pdn::Pdn>,
    leftover: pdn::Leftover,
    worker: Option<worker::Worker>,
    closing: bool,
    online: Option<f64>,
    transfer_at: Option<f64>,
    returning: Option<handover::Returning>,
    return_id: u64,
    return_tried: bool,
    transfer: Value,
    stats: Option<[u32; 4]>,
    last: Value,
    media: Value,
    renewals: u64,
    /// For how many seconds the network has registered the phone.
    granted: u64,
    /// Home dialling region for this registration. Empty if unknown.
    region: String,
    reserved: bool,
}
impl Ims {
    pub(super) fn new(supported: bool, run: &Path, storage: &Path, state: &mut Value) -> Self {
        let policy = if supported {
            Policy::read(storage)
        } else {
            Policy::default()
        };
        update(
            state,
            json!({"ims_supported":supported,"ims":"","ims_call":"","ims_pending":"",
            "ims_volte":policy.lte.enabled,"ims_wifi":policy.wifi.enabled,"ims_stopping":false,"ims_blocked":[]}),
        );
        Self {
            supported,
            policy,
            transfer: json!({}),
            last: json!({}),
            media: json!({}),
            leftover: pdn::Leftover::load(run),
            ..Self::default()
        }
    }
    pub(super) fn observe(&mut self, f: &Frame) {
        if let Some(p) = &mut self.pdn {
            p.observe(f);
        } else if self.supported {
            self.leftover.observe(f);
        }
    }
    /// Another SIM. Whatever was open belonged to the old one.
    pub(super) fn forget_pdn(&mut self) {
        self.pdn = None;
        self.leftover = pdn::Leftover::default();
    }
    pub(super) fn moving(&self) -> bool {
        self.transfer_at.is_some() || self.returning.is_some()
    }
    pub(super) fn waiters(&self) -> Vec<RawFd> {
        let mut fds = Vec::new();
        if let Some(w) = &self.worker {
            w.waiters(&mut fds);
        }
        if let Some(s) = &self.watcher {
            fds.push(s.as_raw_fd());
        }
        fds
    }
    fn channel(&self) -> Result<&Channel> {
        Ok(&self.worker.as_ref().context(notice!("no_call"))?.control)
    }
    fn transport(&self) -> &'static str {
        if self.transfer_at.is_some() {
            Access::Wifi.name()
        } else {
            self.access.map_or("", Access::name)
        }
    }
    /// It rings at the other end, and the network lets nobody hear it.
    pub(super) fn rings(&self) -> bool {
        self.media["ring"] == true
    }
}

impl Service {
    /// Only a call over IMS has a bearer.
    pub(super) fn with_bearer(&self, mut call: Value) -> Value {
        if call["id"] == CALL_ID {
            call["bearer"] = json!(self.ims.transport());
        }
        call
    }
    pub(super) fn occupied(&self) -> bool {
        !self.calls.is_empty()
            || self.state["call"] != "idle"
            || self.ims.reserved
            || boot_time() < self.ims.prevent_dial
    }
    fn have_modem(&self) -> bool {
        self.ims.supported
            && !self.radio.sim.waiting
            && self.port.is_some()
            && self.state["modem"] == true
            && self.state["activation"] == "active"
            && !self.radio.roaming
            && self.ims.worker.as_ref().is_none_or(|w| {
                self.radio.permits_ims(
                    w.subscriber.home,
                    &w.subscriber.equivalent,
                    self.ims.access == Some(Access::Lte),
                )
            })
            && self.radio.activation.unwrap_or(0) == 0
    }
    fn lte_available(&self) -> bool {
        let s = &self.state;
        let d = &self.data;
        self.have_modem()
            && self.radio.ps_home
            && self.radio.lte()
            && s["lte"] == true
            && s["rat"] == "4G"
            && s["registered"] == true
            && s["data"] == true
            && s["data_wanted"] == true
            && !d.closing()
            && d.stop_pending.is_none()
            && d.starting.is_none()
            && !d.uncertain
            && d.book["unanswered"]
                .as_object()
                .is_none_or(|v| v.is_empty())
            && d.retry_v4.is_none()
            && (self.ims.access == Some(Access::Lte) || (!d.recovering && s["reachable"] != false))
    }
    /// The link under a call is as it was. A call needs nothing else. What
    /// the registration depends on besides can wait until it has ended.
    fn call_carried(&self) -> bool {
        self.ims.worker.is_some()
            && self.calls.contains_key(&CALL_ID)
            && match self.ims.access {
                Some(Access::Wifi) => self.ims.bound.is_some() && self.ims.link == self.ims.bound,
                Some(Access::Lte) => {
                    self.port.is_some() && !self.radio.roaming && self.ims_intact()
                }
                None => false,
            }
    }
    fn access_ready(&self) -> bool {
        self.call_carried() || self.registration_ready()
    }
    fn registration_ready(&self) -> bool {
        self.have_modem()
            && match self.ims.access {
                Some(Access::Wifi) => self.ims.bound.is_some() && self.ims.link == self.ims.bound,
                Some(Access::Lte) => {
                    (self.owns_ims() || self.returning_after_release())
                        && ((self.ims.worker.is_some() && (self.ims.closing || self.occupied()))
                            || self.lte_available())
                }
                None => false,
            }
    }
    fn active_ims(&self, path: Access) -> bool {
        self.ims.access == Some(path)
            && self.ims.online.is_some()
            && !self.ims.closing
            && self.state["ims_call"] == path.name()
            && self.state["call"] == "active"
            && self.calls.len() == 1
            && self.calls.contains_key(&CALL_ID)
    }
    fn sample_wifi(&mut self, t: f64) {
        let answered = self.active_ims(Access::Wifi)
            || (self.ims.policy.wifi.enabled && self.active_ims(Access::Lte));
        let host = &self.host;
        let ims = &mut self.ims;
        if answered {
            if ims.watcher.is_none() {
                ims.watcher = link::watch().ok();
                ims.probe_at = 0.;
            }
            if let Some(s) = &ims.watcher {
                match link::changes(s) {
                    Ok(true) => ims.probe_at = 0.,
                    Err(_) => {
                        ims.watcher = None;
                        ims.probe_at = 0.;
                    }
                    _ => {}
                }
            }
        } else {
            ims.watcher = None;
        }
        if t < ims.probe_at {
            return;
        }
        let dark = host.dark();
        if dark != ims.wifi_from.is_infinite() {
            ims.wifi_from = if dark { f64::INFINITY } else { t + IN_USE };
        }
        ims.probe_at = t + if answered && ims.watcher.is_none() {
            0.25
        } else {
            2.
        };
        let current = if ims.policy.wifi.enabled || ims.access == Some(Access::Wifi) {
            host.wifi()
        } else {
            None
        };
        if current != ims.link {
            ims.link = current;
            ims.link_since = t;
        }
    }
    /// VoLTE is there for the taking.
    fn volte_ready(&self, t: f64) -> bool {
        self.ims.policy.lte.ready(t) && self.lte_available()
    }
    /// Wi-Fi goes off when the phone falls asleep, and the network would go
    /// on sending calls there. The modem wakes the phone for a call. So it
    /// takes over as soon as the screen is dark, if it can. VoLTE keeps the
    /// calls until the phone has been in use for a while. The older networks
    /// are not as good as Wi-Fi.
    fn modem_first(&self, t: f64) -> bool {
        let dark = self.ims.wifi_from.is_infinite();
        (dark && self.radio.cs_home) || (t < self.ims.wifi_from && self.volte_ready(t))
    }
    /// Nobody can reach the phone between two registrations. That is no
    /// time to fall asleep.
    pub(super) fn changing_over(&self) -> bool {
        let t = boot_time();
        t < self.ims.change_until
            && (self.ims.closing
                || (self.ims.access != Some(Access::Wifi)
                    && self.ims.online.is_none()
                    && self.volte_ready(t)))
    }
    pub(super) fn retire_ims_card(&mut self) {
        // The identifiers of the old SIM may already have been reused.
        // Discard the association locally, without a STOP on the new SIM.
        self.ims.forget_pdn();
        let _ = self.journal_ims();
        self.cleanup_ims("state-changed");
        self.ims.policy.change_sim();
        self.state["ims_blocked"] = self.ims.policy.blocked();
        self.ims.probe_at = 0.;
    }
    fn confirm_ims_card(&mut self) -> Result<()> {
        let current = card::subscription(self)?;
        self.bind_card(&current)?;
        ensure!(
            self.ims
                .worker
                .as_ref()
                .is_some_and(|w| w.subscriber == current),
            "sip-identity"
        );
        Ok(())
    }
    fn begin_ims(&mut self, path: Access) -> Result<()> {
        if path == Access::Lte {
            self.host.room_for_ims()?;
        }
        let mut id = card::subscription(self)?;
        self.bind_card(&id)?;
        id.isim = telephony::read_isim(self);
        id.equivalent = telephony::read_ehplmn(self);
        ensure!(
            self.radio
                .permits_ims(id.home, &id.equivalent, path == Access::Lte),
            "state-changed"
        );
        let pdn = if path == Access::Lte {
            Some(self.start_pdn(false)?)
        } else {
            None
        };
        if pdn.is_some() {
            // An EPS attach can take long enough for the SIM to change.
            self.bind_card_after_attach()?;
        }
        let ready = |s: &Self| {
            s.access_ready()
                && s.radio
                    .permits_ims(id.home, &id.equivalent, path == Access::Lte)
        };
        ensure!(ready(self), "state-changed");
        let pani = if path == Access::Lte {
            let pani = self.lte_pani();
            // A cell query can invalidate the registration needed by the worker.
            ensure!(ready(self), "state-changed");
            pani
        } else {
            None
        };
        let wifi = self.ims.bound.as_ref();
        self.ims.worker = Some(worker::Worker::start(
            id,
            pdn,
            wifi,
            pani.as_deref(),
            &*self.host,
        )?);
        Ok(())
    }
    fn begin_transfer(&mut self) -> Result<()> {
        ensure!(
            self.ims.policy.wifi.enabled
                && self.ims.policy.lte.ready(boot_time())
                && self.lte_available()
                && self.state["busy"] == ""
                && RUNNING.load(Ordering::Relaxed),
            "state-changed"
        );
        self.confirm_ims_card()?;
        self.host.room_for_ims()?;
        self.ims.watcher = None;
        self.ims.channel()?.send(b"pause")?;
        let started = boot_time();
        self.ims.transfer_at = Some(started);
        self.ims.transfer = json!({"target":"volte","result":"requesting"});
        self.ims.access = Some(Access::Lte);
        self.state["ims_pending"] = json!("volte");
        self.publish()?;
        let bearer = self.start_pdn(true)?;
        self.confirm_ims_card()?;
        self.ims
            .channel()?
            .send(&[&b"eps "[..], &bearer.encode()].concat())?;
        self.ims.transfer = json!({"target":"volte","result":"routing","activation_ms":((boot_time()-started)*1000.) as u64});
        Ok(())
    }
    pub(super) fn reconcile(&mut self) -> Result<()> {
        if !self.ims.supported || !RUNNING.load(Ordering::Relaxed) {
            return Ok(());
        }
        let t = boot_time();
        self.sample_wifi(t);
        if self.active_ims(Access::Wifi) && self.ims.link != self.ims.bound {
            if let Err(e) = self.begin_transfer() {
                self.ims.transfer = json!({"result":worker::reason(&e)});
                self.cleanup_ims("state-changed");
            }
            return Ok(());
        }
        self.reconcile_return(t);
        if self.occupied()
            || self.ims.closing
            || self.state["busy"] != ""
            || self.ims.moving()
            || self.start.doubtful()
        {
            return Ok(());
        }
        if self.ims.access.is_none() {
            self.close_leftover_ims();
            if !self.ims.leftover.blocks() {
                self.ims.policy.lte.lift();
                self.state["ims_blocked"] = self.ims.policy.blocked();
            }
        }
        let settling = self.ims.link.is_some() && t - self.ims.link_since < 5.;
        let modem_first = self.modem_first(t);
        let policy = &self.ims.policy;
        let want = policy.choose(
            t,
            self.ims.link.is_some() && !settling && !modem_first && self.have_modem(),
            self.lte_available(),
        );
        if self.ims.access.is_some() {
            if self.ims.access != want {
                if modem_first && self.ims.access == Some(Access::Wifi) {
                    self.ims.change_until = t + CHANGE;
                }
                self.request_close();
            }
            return Ok(());
        }
        let Some(path) = want else { return Ok(()) };
        let wait = settling && !modem_first;
        if path == Access::Lte && policy.wifi.enabled && wait && !policy.wifi.hold {
            return Ok(());
        }
        if path == Access::Lte && self.ims.leftover.closing(t) {
            self.ims.change_until = t + CHANGE;
            return Ok(());
        }
        self.ims.access = Some(path);
        if path == Access::Wifi {
            self.ims.bound = self.ims.link.clone();
        }
        self.state["ims_pending"] = json!(path.name());
        self.publish()?;
        if let Err(e) = self.begin_ims(path) {
            self.cleanup_ims(&worker::reason(&e));
        }
        Ok(())
    }
    fn request_close(&mut self) {
        if self.ims.closing || self.ims.access.is_none() {
            return;
        }
        self.ims.closing = true;
        self.ims.watcher = None;
        self.state["ims_stopping"] = json!(true);
        if let Some(w) = &mut self.ims.worker {
            let _ = w.control.send(b"close");
            w.deadline = now() + 22.;
        }
    }
    /// The worker gets time to sign off with the network. Until then a call
    /// may come in through the modem. It matters more.
    pub(super) fn close_ims(&mut self) {
        self.sign_off(24.);
    }
    fn sign_off(&mut self, seconds: f64) {
        self.request_close();
        let mut until = now() + seconds;
        let mut listen = true;
        while self.ims.worker.is_some() && now() < until {
            if self.tick_ims().is_err() {
                break;
            }
            if self.ims.worker.is_none() {
                break;
            }
            let port = self.port.as_ref().filter(|_| listen);
            let mut fds = self.ims.waiters();
            fds.extend(port.map(|p| p.file.as_raw_fd()));
            let ready = if port.is_some_and(Port::buffered) {
                Ok(fds)
            } else {
                poll(&fds, 0.2)
            };
            let port = port.map(|p| p.file.as_raw_fd());
            if port.is_some_and(|fd| ready.is_ok_and(|r| r.contains(&fd))) {
                // The event loop finds out what is wrong with a lost port.
                listen = match self.receive(now() + 0.1) {
                    Err(e) => timed_out(&e),
                    Ok(_) => true,
                };
            }
            if self.modem_calls() > 0 {
                until = until.min(now() + 1.);
            }
        }
        if self.ims.access.is_some() {
            self.cleanup_ims("worker-timeout");
        }
    }
    /// The modem goes away under it.
    pub(super) fn drop_ims(&mut self) {
        self.cleanup_ims("state-changed");
    }
    fn cleanup_ims(&mut self, outcome: &str) {
        let Some(path) = self.ims.access else {
            return;
        };
        let _ = self.ims_event("ended", "", "");
        if let Some(mut w) = self.ims.worker.take() {
            w.stop();
        }
        let release = if self.port.is_none() {
            // Its number stays in the journal and is closed on the next port.
            if let Some(p) = self.ims.pdn.take() {
                self.ims.leftover.adopt(&p);
            }
            "disconnected"
        } else {
            self.release_pdn()
        };
        eprintln!(
            "cellular: {} ended, {outcome} (network {}, data {}, reachable {})",
            path.name(),
            self.state["rat"].as_str().unwrap_or("none"),
            self.state["data"],
            self.state["reachable"]
        );
        let ims = &mut self.ims;
        if ims.moving()
            && matches!(
                ims.transfer["result"].as_str(),
                Some("requesting" | "routing")
            )
        {
            // Keep the original failure across any subsequent registration.
            // Only the owner's state and allow-listed reasons are public.
            let phase = ims.transfer["result"].take();
            ims.transfer["phase"] = phase;
            if ims.transfer["reason"].is_null() {
                ims.transfer["reason"] = json!(worker::safe(outcome));
            }
            ims.transfer["result"] = json!("interrupted");
        }
        let voice = ims.media["result"].as_str().unwrap_or("");
        ims.last = json!({"access":path.name(),"result":outcome,"release":release,"voice":voice,
            "media_exit":ims.media["exit"].as_i64().unwrap_or(0),"renewals":ims.renewals});
        let t = boot_time();
        let gate = ims.policy.gate(path);
        let released = outcome.starts_with("registered-released-");
        // It ran out while the phone was asleep. Nobody has refused anything.
        let expired = outcome.starts_with("registered-expired-");
        let proven = ims.online.is_some_and(|since| t - since >= PROVEN);
        if release == "unconfirmed" {
            gate.failed(outcome, release, t);
        } else if ims.closing && (ims.online.is_none() || released) {
            gate.reset();
        } else if ims.online.is_some() && voice == "ims-refresh" && released {
            gate.after = t + 2.;
        } else if ims.online.is_some() && outcome == "state-changed" {
            gate.after = t + 5.;
        } else if expired || proven {
            // Try again at once, and before the phone falls asleep. Should
            // that fail, there is something wrong and time to wait.
            gate.reset();
            ims.change_until = t + CHANGE;
        } else {
            gate.failed(outcome, release, t);
        }
        ims.access = None;
        ims.watcher = None;
        ims.closing = false;
        ims.bound = None;
        ims.online = None;
        ims.reserved = false;
        ims.transfer_at = None;
        ims.returning = None;
        ims.return_tried = false;
        ims.renewals = 0;
        ims.granted = 0;
        ims.region.clear();
        ims.media = json!({});
        ims.stats = None;
        update(
            &mut self.state,
            json!({"ims":"","ims_call":"","ims_stopping":false,
            "ims_pending":"","ims_blocked":ims.policy.blocked()}),
        );
    }
    pub(super) fn tick_ims(&mut self) -> Result<()> {
        if self.ims.access.is_none() {
            return Ok(());
        }
        match self.tick_worker() {
            Ok(None) => {}
            Ok(Some(reason)) => self.cleanup_ims(&reason),
            Err(e) => self.cleanup_ims(&worker::reason(&e)),
        }
        Ok(())
    }
}
