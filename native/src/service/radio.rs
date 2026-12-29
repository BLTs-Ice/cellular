use super::*;
use crate::carrier::{Plmn, Subscription};

// The registration record identifies the serving operator numerically, and
// says whether its MNC has three digits. That does not tell us how many
// digits the SIM uses.
#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) struct Serving {
    mcc: u16,
    mnc: u16,
    width: u8,
    rat: u32,
}
impl Serving {
    fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() != 12 {
            return None;
        }
        let width = match word(raw, 4).ok()? {
            0 => 2,
            1 => 3,
            _ => return None,
        };
        let mcc = u16::from_le_bytes([raw[0], raw[1]]);
        let mnc = u16::from_le_bytes([raw[2], raw[3]]);
        let rat = word(raw, 8).ok()?;
        ((1..=999).contains(&mcc) && mnc <= 999 && (1..=3).contains(&rat)).then_some(Self {
            mcc,
            mnc,
            width,
            rat,
        })
    }
}

fn u16le(data: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(i..i + 2)?.try_into().ok()?))
}

fn u32le(data: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(i..i + 4)?.try_into().ok()?))
}

fn format_lte_pani(raw: &[u8], extended: bool, serving: Serving) -> Option<String> {
    let min_len = if extended { 24 } else { 20 };
    if raw.len() < min_len {
        return None;
    }
    let mcc = u16le(raw, 2)?;
    let mnc = u16le(raw, 4)?;
    let band = u16le(raw, 6)?;
    let tac = u32le(raw, 8)?;
    let cell_id = u32le(raw, 12)?;
    if mcc != serving.mcc
        || mnc != serving.mnc
        || !(1..=999).contains(&mcc)
        || mnc > 999
        || tac == 0
        || tac > 0xffff
        || cell_id == 0
        || cell_id > 0x0fff_ffff
    {
        return None;
    }
    let width = serving.width as usize;
    // 3GPP TS 36.101 E-UTRA TDD bands are 33..=53; others are FDD.
    let access = if (33..=53).contains(&band) {
        "3GPP-E-UTRAN-TDD"
    } else {
        "3GPP-E-UTRAN-FDD"
    };
    Some(format!(
        "{access};utran-cell-id-3gpp={mcc:03}{mnc:0width$}{tac:04X}{cell_id:07X}"
    ))
}

fn decode_lte_pani(frame: &Frame, serving: Option<Serving>) -> Option<String> {
    let serving = serving.filter(|s| s.rat == 3)?;
    let (ext_tags, std_tag): (&[u16], u16) = if frame.key == (9, 521) {
        (&[28], 11)
    } else {
        (&[50, 52, 57], 16)
    };
    for &tag in ext_tags {
        for f in frame.fields.iter().filter(|f| f.tag == tag) {
            if let Some(pani) = format_lte_pani(&f.data, true, serving) {
                return Some(pani);
            }
        }
    }
    for f in frame.fields.iter().filter(|f| f.tag == std_tag) {
        if let Some(pani) = format_lte_pani(&f.data, false, serving) {
            return Some(pani);
        }
    }
    None
}
impl RadioState {
    pub(super) fn lte(&self) -> bool {
        self.ps_home && self.serving.is_some_and(|s| s.rat == 3)
    }
    pub(super) fn permits_ims(&self, home: Plmn, equivalent: &[Plmn], lte: bool) -> bool {
        if self.roaming || (lte && !self.lte()) {
            return false;
        }
        // Wi-Fi calling also works without a packet registration. While
        // registered, a different PLMN must never select an IMS identity
        // unless the card lists it in EF_EHPLMN.
        !self.ps_home
            || self.serving.is_some_and(|s| {
                std::iter::once(home)
                    .chain(equivalent.iter().copied())
                    .any(|p| s.mcc == p.mcc && s.mnc == p.mnc && s.width == p.width)
            })
    }

    fn registration(&mut self, f: &Frame) {
        let (cs, ps, plmn, roaming) = if f.key.1 == 539 {
            (3, 6, 11, 13)
        } else {
            (2, 5, 10, 12)
        };
        if f.num(1) != Some(0) || !f.distinct() || f.num(ps).is_none() {
            self.ps_home = false;
            self.cs_home = false;
            self.serving = None;
            self.roaming = true;
            return;
        }
        self.cs_home = f.num(cs) == Some(0);
        let registered = f.num(ps) == Some(0);
        let home = registered && f.num(roaming) == Some(0);
        self.serving = home.then(|| Serving::decode(f.get(plmn))).flatten();
        self.ps_home = home && self.serving.is_some();
        if registered {
            self.roaming = !self.ps_home;
        }
        if f.key.1 == 769 {
            self.poll = 0.;
        }
    }
}

fn activation(state: Option<u8>) -> &'static str {
    match state {
        Some(0) => "active",
        Some(1) => "restricted",
        Some(2) => "not-ready",
        _ => "unknown",
    }
}

impl Radio for Service {
    fn port(&mut self) -> Result<&mut Port> {
        self.port.as_mut().context(notice!("modem_not_connected"))
    }
    fn request(&mut self, key: Key, fields: Vec<Field>, seconds: f64) -> Result<Frame> {
        ensure!(!self.start.silent(), notice!("modem_silent"));
        let (began, heard) = (now(), self.start.count());
        let result = transact(self, key, fields, seconds);
        if result.as_ref().is_err_and(timed_out) && self.start.count() == heard {
            self.start.missed(began);
        }
        result
    }
    fn observe(&mut self, f: &Frame) -> Result<()> {
        self.start.heard();
        self.message_reply(f);
        match f.key {
            (11, 776 | 778) => self.sim_event(f),
            (2, 786 | 787) => {
                if self.radio.dtmf.len() == 64 {
                    self.radio.dtmf.pop_front();
                }
                self.radio.dtmf.push_back(f.key.1);
            }
            (2, 772 | 774 | 775 | 783) => {
                self.renumbered(f);
                if let Some(event) = telephony::update(&mut self.calls, f) {
                    self.call_state();
                    self.emit(&event);
                    self.settle_calls();
                    self.publish()?;
                }
            }
            (3, 515 | 769 | 770) => {
                self.data.observe_closing(f);
                self.data.observe_stop(&self.run.join("pdp-stop.json"), f)?;
                if f.key.1 != 515 {
                    self.data.observe_data(f, self.saved_cid());
                }
                if self.state["data"] != true && !self.data.active.is_empty() {
                    // Whatever the delay was for, the session is there.
                    self.data.retry_at = 0.;
                }
            }
            (4, 769) => {
                // Delivery is acknowledged only once the file AND directory
                // are on disk. The user agent can rescan after any disconnect.
                if let Ok(name) = sms::save(&self.storage.join("incoming-sms"), f, Some(self.gid)) {
                    let tipd = f.get(2).first().copied().unwrap_or(0);
                    let mode = f
                        .get(8)
                        .get(..4)
                        .and_then(|s| s.try_into().ok())
                        .unwrap_or_default();
                    self.radio.sms.push_back((tipd, mode));
                    self.emit(&json!({"event":"sms","record":name}));
                } else {
                    eprintln!("cellular inbox unavailable, delivery not acknowledged");
                }
            }
            (7, 539 | 769) => {
                self.radio.registration(f);
                self.data.home = self.radio.ps_home;
                if !self.data.home {
                    self.data.cancel_v4();
                }
            }
            (8, 770) => self.rat_mode(f.get(2))?,
            (9, 772) => {
                let strength = f.get(2).first().copied().unwrap_or(0);
                let top = word(f.get(4), 0).ok().filter(|&n| n != 0).unwrap_or(96);
                let share = if strength == 255 {
                    0.
                } else {
                    (f64::from(strength) / f64::from(top)).min(1.)
                };
                let bars = if share >= 0.55 {
                    4
                } else if share >= 0.35 {
                    3
                } else if share >= 0.2 {
                    2
                } else {
                    i32::from(share > 0.)
                };
                self.radio.signal_time = now();
                self.state["signal"] = json!((share * 100.).round_ties_even() as u32);
                self.state["bars"] = json!(bars);
            }
            (33, 769 | 771) => {
                if let Some(status) = f.num(2) {
                    self.radio.pri_status = Some(status);
                }
            }
            (63, 775) => {
                if let &[state] = f.get(1) {
                    self.radio.activation = Some(state);
                    if self.radio.complete {
                        self.state["activation"] = json!(activation(Some(state)));
                    }
                    if let Ok(v) = word(f.get(8), 4) {
                        self.radio.loaded = Some(v != 0);
                    }
                }
            }
            _ => {}
        }
        self.ims.observe(f);
        Ok(())
    }
}

/// A wait for the network ended early, because something else needs the
/// service. The work goes on with the next turn of the event loop.
#[derive(Debug)]
pub(super) struct Interrupted;
impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted")
    }
}
impl std::error::Error for Interrupted {}

impl Service {
    /// Wait for something that only the network can bring about. That can
    /// take long, so a call, a client or the IMS worker goes first.
    pub(super) fn patiently(&mut self, end: f64, done: impl Fn(&Service) -> bool) -> Result<()> {
        let call = self.state["call"].clone();
        while !done(self) && now() < end {
            ensure!(
                self.state["call"] == call && RUNNING.load(Ordering::Relaxed),
                Interrupted
            );
            let port = self.port()?;
            if !port.buffered() {
                let fd = port.file.as_raw_fd();
                let mut fds = vec![fd];
                fds.extend(self.server);
                fds.extend(self.clients.iter().map(|c| c.stream.as_raw_fd()));
                fds.extend(self.ims.waiters());
                // The network may take its time. The phone need not stay up.
                self.settled();
                let ready = poll(&fds, (end - now()).min(1.))?;
                ensure!(ready.iter().all(|&n| n == fd), Interrupted);
                if ready.is_empty() {
                    continue;
                }
            }
            match self.receive(end) {
                Err(e) if timed_out(&e) => break,
                other => {
                    other?;
                }
            }
        }
        Ok(())
    }
    pub(super) fn until(&mut self, seconds: f64, done: impl Fn(&Service) -> bool) -> Result<()> {
        let end = now() + seconds;
        while !done(self) {
            match self.receive(end) {
                Err(e) if timed_out(&e) => break,
                other => {
                    other?;
                }
            }
        }
        Ok(())
    }
    pub(super) fn activate(&mut self) -> Result<&'static str> {
        let ticket = match self.host.ticket() {
            Ok(v) => v,
            Err(e) if e.is::<std::io::Error>() => return Ok("no-ticket"),
            Err(_) => return Ok("invalid-ticket"),
        };
        if self.wants(Extra::Clock) {
            prepare::clock(self)?;
        }
        if prepare::known(self.ask((63, 263), vec![tv(1, [1], 0)]))? {
            self.until(3., |s| matches!(s.radio.activation, Some(0 | 1)))?;
        }
        if self.radio.activation != Some(0) {
            let reply = self.request((63, 264), vec![tv(1, ticket, 0)], 10.)?;
            let accepted = reply.require(1)? == 0;
            self.until(5., |s| s.radio.activation == Some(0))?;
            if accepted && self.radio.activation.is_none() {
                // This modem does not report its state. Its answer counts.
                self.radio.activation = Some(0);
            }
        }
        Ok(activation(self.radio.activation))
    }
    /// Without it there is no service, not even over Wi-Fi.
    pub(super) fn ensure_active(&mut self) -> Result<()> {
        self.radio.activate_at = now() + 60.;
        if self.radio.activation == Some(0) {
            return Ok(());
        }
        let began = now();
        let status = self.activate()?;
        self.state["activation"] = json!(status);
        if matches!(status, "invalid-ticket" | "no-ticket") {
            // Only the owner of the phone can change that.
            self.radio.activate_at = f64::INFINITY;
            return Ok(());
        }
        eprintln!("cellular: {status} after {:.1} s", now() - began);
        settings(self, false);
        Ok(())
    }

    fn rat_mode(&mut self, data: &[u8]) -> Result<()> {
        if data.len() < 12 {
            return Ok(());
        }
        let enabled = [
            word(data, 0)? != 0,
            word(data, 4)? != 0,
            word(data, 8)? != 0,
        ];
        let [gsm, umts, lte] = enabled;
        for (idx, name) in ["2G", "3G", "4G"].iter().enumerate() {
            if self.state["rat"] == *name && !enabled[idx] {
                self.state["rat"] = json!("");
                self.radio.poll = 0.;
            }
        }
        update(
            &mut self.state,
            json!({"gsm_active":gsm,"umts_active":umts,"lte_active":lte,
            "max_active":if gsm{rat_limit(umts,lte)}else{"custom"}}),
        );
        Ok(())
    }

    // Guard every long-running activation and SIM challenge. Only the
    // event loop may retire a worker, outside its own challenge handler.
    pub(super) fn bind_card(&mut self, sim: &Subscription) -> Result<()> {
        let key = sim.card_key();
        if self
            .subscriber
            .as_ref()
            .is_some_and(|previous| *previous != key)
        {
            self.radio.poll = 0.;
            self.radio.ps_home = false;
            self.radio.serving = None;
            self.radio.card_changed = true;
            self.ims.forget_pdn();
            bail!(notice!("sim_network"));
        }
        self.subscriber = Some(key);
        Ok(())
    }

    pub(super) fn bind_card_after_attach(&mut self) -> Result<()> {
        let frame = telephony::card(self, 8.)?;
        let current = telephony::subscription(self, &frame).context(notice!("sim_network"))?;
        self.bind_card(&current)
    }

    pub(super) fn observe_card(&mut self, current: Option<&Subscription>) -> Result<()> {
        let next = current.map(Subscription::card_key);
        if self.subscriber == next {
            return Ok(());
        }
        if self.subscriber.is_some() {
            self.retire_ims_card();
            // Never claim a late indication or send a STOP under a different SIM.
            self.data.discard_profile();
            self.clear_link(true)?;
            self.end_recovery()?;
            self.radio.ps_home = false;
            self.radio.serving = None;
            self.state["registered"] = json!(false);
            self.state["rat"] = json!("");
            self.radio.poll = now() + 1.;
        }
        self.subscriber = next;
        self.radio.card_changed = false;
        Ok(())
    }

    fn refresh_card(&mut self) -> Result<()> {
        if self.radio.card_changed {
            return self.observe_card(None);
        }
        // Some firmware reports only the resulting SIM state. Reuse the
        // registration poll even with data off, without reading extra EFs.
        let serial = self.radio.sim.serial;
        // A timed out SIM read alone is not evidence of a replacement.
        let Ok(frame) = telephony::card(self, 8.) else {
            return Ok(());
        };
        if frame.instance() && self.radio.sim.serial == serial {
            let status = crate::sim_pin::Status::decode(&frame);
            if status.lock == crate::sim_pin::Lock::Unknown {
                return Ok(());
            }
            self.track_sim(status)?;
            match frame.num(3) {
                Some(5) => {
                    if let Some(known) = &self.subscriber {
                        if matches!(known.same_subscriber(&frame), Ok(false)) {
                            // Retire even if the replacement SIM has no EF_AD.
                            self.observe_card(None)?;
                        }
                    } else if self.state["data"] == true || self.ims.access.is_some() {
                        if let Ok(card) = telephony::subscription(self, &frame) {
                            self.observe_card(Some(&card))?;
                        }
                    }
                }
                Some(_) => self.observe_card(None)?,
                None => {}
            }
        }
        Ok(())
    }

    pub(super) fn refresh(&mut self) -> Result<()> {
        self.radio.poll = now() + 15.;
        let reg = self.ask((7, 283), vec![int(1, 0)])?;
        // observe() processes both registration replies and indications.
        reg.require(6)?;
        self.state["registered"] = json!(reg.num(6) == Some(0) || reg.num(3) == Some(0));
        let mode = self.ask((8, 259), vec![int(1, 0)])?;
        self.rat_mode(mode.get(3))?;
        let plmn = reg.get(11);
        let rat = if plmn.len() == 12 && self.radio.ps_home {
            word(plmn, 8)?
        } else {
            0
        };
        let name = match rat {
            1 if self.state["gsm_active"] == true => "2G",
            2 if self.state["umts_active"] == true => "3G",
            3 if self.state["lte_active"] == true => "4G",
            _ => "",
        };
        self.state["rat"] = json!(name);
        if self.data.waiting_rat && !name.is_empty() {
            self.data.waiting_rat =
                (rat == 2 && self.state["umts"] != true) || (rat == 3 && self.state["lte"] != true);
        }
        self.refresh_card()?;
        if now() - self.radio.signal_time > 60. {
            update(&mut self.state, json!({"bars":0,"signal":0}));
        }
        Ok(())
    }

    pub(super) fn apply_rat(&mut self) -> Result<()> {
        let (umts, lte) = (self.state["umts"] == true, self.state["lte"] == true);
        if self.port.is_none()
            || (self.state["gsm_active"] == true
                && self.state["umts_active"] == umts
                && self.state["lte_active"] == lte)
        {
            return Ok(());
        }
        let flags = [1, 1, u32::from(umts), u32::from(lte), 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        self.state["rat"] = json!("");
        self.radio.poll = 0.;
        let reply = self.request((8, 258), vec![int(1, 0), field(3, flags)], 10.)?;
        ensure!(reply.require(3)? == 1, notice!("rat_refused"));
        let status = self.ask((8, 259), vec![int(1, 0)])?;
        let data = status.get(3);
        self.rat_mode(data)?;
        ensure!(
            data.len() >= 12
                && word(data, 0)? == 1
                && word(data, 4)? == u32::from(umts)
                && word(data, 8)? == u32::from(lte),
            notice!("rat_unconfirmed")
        );
        self.radio.ps_home = false;
        self.data.waiting_rat = true;
        // The modem drops the data session for this change. That is no
        // fault, so it must not add to the delay before reconnecting.
        self.data.retry_delay = 5;
        self.end_recovery()?;
        self.health.reset();
        self.state["reachable"] = Value::Null;
        Ok(())
    }
    pub(super) fn set_rat(&mut self, umts: bool, lte: bool) -> Result<()> {
        update(
            &mut self.state,
            json!({"umts":umts,"lte":lte,"max":rat_limit(umts,lte)}),
        );
        self.message("radio_error", notice!(""));
        self.save_prefs()?;
        self.radio.rat_again = None;
        if self.port.is_some() {
            self.busy("applying_rat")?;
            self.change_rat()?;
        }
        Ok(())
    }
    /// Bring the modem in line with the choice of the user. If its answer
    /// gets lost, try again later. A refusal is an answer.
    pub(super) fn change_rat(&mut self) -> Result<()> {
        let result = self.apply_rat();
        let again = self.radio.rat_again.take();
        match &result {
            Ok(()) => self.message("radio_error", notice!("")),
            Err(e) => {
                let notice = describe(e);
                if !e.is::<Rejected>() && notice.code != "rat_refused" {
                    let pause = again.map_or(30., |(_, pause)| (pause * 2.).min(600.));
                    self.radio.rat_again = Some((now() + pause, pause));
                }
                self.message("radio_error", notice);
            }
        }
        result
    }

    pub(super) fn ack_sms(&mut self) -> Result<()> {
        while let Some((tipd, mode)) = self.radio.sms.pop_front() {
            self.port()?.send(
                (4, 260),
                vec![
                    int(1, 0),
                    field(3, [tipd]),
                    int(4, 0),
                    field(5, vec![0; 177]),
                    field(6, mode),
                ],
                None,
            )?;
        }
        Ok(())
    }
    fn dtmf_ack(&mut self, mid: u16) -> Result<()> {
        self.until(2., |s| s.radio.dtmf.contains(&mid))?;
        if let Some(i) = self.radio.dtmf.iter().position(|&n| n == mid) {
            self.radio.dtmf.drain(..=i);
        }
        Ok(())
    }
    /// Query the serving LTE cell for SIP P-Access-Network-Info (TS 24.229).
    /// Returns None if the modem does not report a valid serving LTE cell.
    pub(in crate::service) fn lte_pani(&mut self) -> Option<String> {
        let serving = self.radio.serving.filter(|s| s.rat == 3)?;
        for key in [(9, 263), (9, 265)] {
            let reply = self.ask(key, vec![int(1, 0)]);
            // The modem can report a registration change while we wait.
            // Discard the old cell and leave a fresh lookup to the next registration.
            if self.radio.serving != Some(serving) {
                return None;
            }
            let frame = match reply {
                Ok(frame) => frame,
                Err(e) if e.is::<Rejected>() => continue,
                Err(_) => return None,
            };
            if let Some(pani) = decode_lte_pani(&frame, Some(serving)) {
                return Some(pani);
            }
        }
        None
    }

    pub(super) fn dtmf(&mut self, raw: &str) -> Result<String> {
        let digits = telephony::tones(raw)?;
        let id = telephony::select(&self.calls, None, &["active"])
            .map_err(|_| notice!("no_active_call"))?;
        self.radio.dtmf.clear();
        for digit in digits.bytes() {
            let result = self
                .ask((2, 265), vec![int(1, 0), field(3, [id]), field(4, [digit])])?
                .require(5)?;
            ensure!(result == 0, notice!("dtmf_failed", result));
            self.dtmf_ack(786)?;
            nap(0.25);
            let stop = self
                .ask((2, 266), vec![int(1, 0), field(3, [id])])?
                .require(4)?;
            ensure!(stop == 0, notice!("dtmf_failed", stop));
            self.dtmf_ack(787)?;
            nap(0.1);
        }
        Ok(format!("call={id}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(reply: bool, home: Plmn, rat: u32, roaming: u32) -> Frame {
        let mut network = home.mcc.to_le_bytes().to_vec();
        network.extend(home.mnc.to_le_bytes());
        network.extend(u32::from(home.width == 3).to_le_bytes());
        network.extend(rat.to_le_bytes());
        let k = u16::from(reply);
        Frame {
            key: (7, if reply { 539 } else { 769 }),
            seq: 0,
            trx: 0,
            fields: vec![
                int(1, 0),
                int(5 + k, 0),
                field(10 + k, network),
                int(12 + k, roaming),
            ],
        }
    }

    #[test]
    fn home_network_must_match_for_lte_and_registered_wifi() -> Result<()> {
        let a = Subscription::new(b"001070000000000", 2)?.home;
        let b = Subscription::new(b"999432000000000", 3)?.home;
        let mut radio = RadioState::default();
        assert!(radio.permits_ims(a, &[], false));
        assert!(!radio.permits_ims(a, &[], true));
        for (home, other) in [(a, b), (b, a)] {
            for reply in [false, true] {
                radio.registration(&record(reply, home, 3, 0));
                assert!(radio.ps_home && radio.lte());
                assert!(radio.permits_ims(home, &[], true));
                assert!(radio.permits_ims(home, &[], false));
                assert!(!radio.permits_ims(other, &[], true));
                assert!(!radio.permits_ims(other, &[], false));
                assert!(radio.permits_ims(other, &[home], true));
                assert!(radio.permits_ims(other, &[home], false));
                radio.registration(&record(reply, home, 2, 0));
                assert!(radio.ps_home && !radio.lte());
                assert!(!radio.permits_ims(home, &[], true));
                assert!(radio.permits_ims(home, &[], false));
                radio.registration(&record(reply, home, 2, 1));
                assert!(!radio.ps_home);
                assert!(!radio.permits_ims(home, &[], false));
                assert!(!radio.permits_ims(home, &[], true));
                assert!(!radio.permits_ims(other, &[home], true));
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_or_duplicate_registration_cannot_reuse_previous_lte() -> Result<()> {
        let home = Subscription::new(b"001070000000000", 2)?.home;
        let mut radio = RadioState::default();
        let valid = record(true, home, 3, 0);
        let mut malformed = vec![record(true, home, 4, 0)];
        let mut unknown = valid.clone();
        unknown.fields[2].data[4] = 2;
        malformed.push(unknown);
        for offset in [0, 2, 4, 8] {
            let mut bad = valid.clone();
            bad.fields[2].data[offset..offset + 2].fill(0xff);
            malformed.push(bad);
        }
        let mut duplicate = valid.clone();
        duplicate.fields.push(int(13, 0));
        malformed.push(duplicate);
        let mut wrong_sim = valid.clone();
        wrong_sim.fields[0] = int(1, 1);
        malformed.push(wrong_sim);
        let mut short = valid.clone();
        short.fields[2].data.pop();
        malformed.push(short);
        for bad in malformed {
            radio.registration(&valid);
            radio.registration(&bad);
            assert!(!radio.ps_home);
            assert!(!radio.lte());
            assert!(!radio.permits_ims(home, &[], true));
            assert!(!radio.permits_ims(home, &[], false));
        }
        Ok(())
    }

    fn network_code(mnc: u16, width: u8) -> Plmn {
        Plmn { mcc: 1, mnc, width }
    }

    #[test]
    fn mnc_width_home_rejects_007_for_07() {
        let mut radio = RadioState::default();
        for reply in [false, true] {
            radio.registration(&record(reply, network_code(7, 3), 3, 0));
            assert!(radio.lte());
            assert!(!radio.permits_ims(network_code(7, 2), &[], true));
        }
    }

    #[test]
    fn mnc_width_home_rejects_07_for_007() {
        let mut radio = RadioState::default();
        for reply in [false, true] {
            radio.registration(&record(reply, network_code(7, 2), 3, 0));
            assert!(radio.lte());
            assert!(!radio.permits_ims(network_code(7, 3), &[], true));
        }
    }

    #[test]
    fn mnc_width_home_keeps_exact_matches_on_both_paths() {
        let mut radio = RadioState::default();
        for width in [2, 3] {
            let plmn = network_code(7, width);
            for reply in [false, true] {
                radio.registration(&record(reply, plmn, 3, 0));
                assert!(radio.permits_ims(plmn, &[], true));
                assert!(radio.permits_ims(plmn, &[], false));
            }
        }
    }

    #[test]
    fn mnc_width_listed_07_does_not_cover_serving_007() {
        let listed = Plmn::parse_ehplmn(&[0x00, 0xf1, 0x70]);
        assert_eq!(listed, [network_code(7, 2)]);
        let mut radio = RadioState::default();
        radio.registration(&record(true, network_code(7, 3), 3, 0));
        assert!(radio.lte());
        assert!(!radio.permits_ims(network_code(8, 2), &listed, true));
    }

    #[test]
    fn mnc_width_listed_007_does_not_cover_serving_07() {
        let listed = Plmn::parse_ehplmn(&[0x00, 0x71, 0x00]);
        assert_eq!(listed, [network_code(7, 3)]);
        let mut radio = RadioState::default();
        radio.registration(&record(false, network_code(7, 2), 3, 0));
        assert!(radio.lte());
        assert!(!radio.permits_ims(network_code(8, 2), &listed, true));
    }

    #[test]
    fn mnc_width_registered_wifi_requires_an_exact_match() {
        let mut radio = RadioState::default();
        for (serving, other) in [
            (network_code(7, 3), network_code(7, 2)),
            (network_code(7, 2), network_code(7, 3)),
        ] {
            radio.registration(&record(true, serving, 3, 0));
            assert!(radio.lte());
            assert!(!radio.permits_ims(network_code(8, 2), &[other], false));
            assert!(!radio.permits_ims(other, &[], false));
        }
    }

    #[test]
    fn mnc_width_list_keeps_both_codes_and_respects_roaming() {
        let listed = Plmn::parse_ehplmn(&[0x00, 0xf1, 0x70, 0x00, 0x71, 0x00]);
        assert_eq!(listed, [network_code(7, 2), network_code(7, 3)]);
        let mut radio = RadioState::default();
        for &serving in &listed {
            let home = network_code(8, 2);
            for lte in [true, false] {
                radio.registration(&record(true, serving, 3, 0));
                assert!(radio.permits_ims(home, &[serving], lte));
                radio.registration(&record(true, serving, 3, 1));
                assert!(!radio.permits_ims(home, &listed, lte));
            }
        }
    }

    #[test]
    fn decodes_lte_cell_info_into_pani_and_rejects_invalid_cells() {
        let make_cell = |mcc: u16, mnc: u16, band: u16, tac: u32, eci: u32, len: usize| {
            let mut raw = vec![0u8; len];
            raw[2..4].copy_from_slice(&mcc.to_le_bytes());
            raw[4..6].copy_from_slice(&mnc.to_le_bytes());
            raw[6..8].copy_from_slice(&band.to_le_bytes());
            raw[8..12].copy_from_slice(&tac.to_le_bytes());
            raw[12..16].copy_from_slice(&eci.to_le_bytes());
            raw
        };
        let serving_3 = Some(Serving {
            mcc: 1,
            mnc: 410,
            width: 3,
            rat: 3,
        });
        let serving_2 = Some(Serving {
            mcc: 1,
            mnc: 7,
            width: 2,
            rat: 3,
        });
        let f_std = Frame {
            key: (9, 519),
            seq: 1,
            trx: 1,
            fields: vec![
                int(1, 0),
                field(16, make_cell(1, 410, 2, 0x1234, 0x00ab_cdef, 20)),
            ],
        };
        assert_eq!(
            decode_lte_pani(&f_std, serving_3).as_deref(),
            Some("3GPP-E-UTRAN-FDD;utran-cell-id-3gpp=00141012340ABCDEF")
        );

        let f_v1 = Frame {
            key: (9, 521),
            seq: 2,
            trx: 2,
            fields: vec![
                int(1, 0),
                field(28, make_cell(1, 7, 41, 0x0042, 0x0123_4567, 24)),
            ],
        };
        assert_eq!(
            decode_lte_pani(&f_v1, serving_2).as_deref(),
            Some("3GPP-E-UTRAN-TDD;utran-cell-id-3gpp=0010700421234567")
        );

        for (tac, eci) in [(0, 1), (1, 0), (0x1_0000, 1), (1, 0x1000_0000)] {
            let bad = Frame {
                key: (9, 519),
                seq: 3,
                trx: 3,
                fields: vec![int(1, 0), field(16, make_cell(1, 7, 2, tac, eci, 20))],
            };
            assert!(decode_lte_pani(&bad, serving_2).is_none());
        }
        assert!(decode_lte_pani(&f_std, None).is_none());
        let non_lte = Some(Serving {
            mcc: 1,
            mnc: 410,
            width: 3,
            rat: 2,
        });
        assert!(decode_lte_pani(&f_std, non_lte).is_none());
    }

    #[test]
    fn skips_non_serving_cells_in_both_reply_formats() {
        let make_cell = |mcc: u16, mnc: u16, band: u16, tac: u32, eci: u32, len: usize| {
            let mut raw = vec![0u8; len];
            raw[2..4].copy_from_slice(&mcc.to_le_bytes());
            raw[4..6].copy_from_slice(&mnc.to_le_bytes());
            raw[6..8].copy_from_slice(&band.to_le_bytes());
            raw[8..12].copy_from_slice(&tac.to_le_bytes());
            raw[12..16].copy_from_slice(&eci.to_le_bytes());
            raw
        };
        let serving = Some(Serving {
            mcc: 1,
            mnc: 7,
            width: 2,
            rat: 3,
        });

        // (9, 519): mismatched extended tag 50 must not win over matching tag 16.
        let mixed_519 = Frame {
            key: (9, 519),
            seq: 1,
            trx: 1,
            fields: vec![
                int(1, 0),
                field(50, make_cell(1, 8, 2, 0x9999, 0x0999_9999, 24)),
                field(52, make_cell(2, 7, 2, 0x8888, 0x0888_8888, 24)),
                field(16, make_cell(1, 7, 2, 0x1234, 0x00ab_cdef, 20)),
            ],
        };
        assert_eq!(
            decode_lte_pani(&mixed_519, serving).as_deref(),
            Some("3GPP-E-UTRAN-FDD;utran-cell-id-3gpp=0010712340ABCDEF")
        );

        // (9, 519): only mismatched cells -> omit PANI.
        let unmatched_519 = Frame {
            key: (9, 519),
            seq: 2,
            trx: 2,
            fields: vec![
                int(1, 0),
                field(50, make_cell(1, 8, 2, 0x9999, 0x0999_9999, 24)),
                field(16, make_cell(2, 7, 2, 0x8888, 0x0888_8888, 20)),
            ],
        };
        assert!(decode_lte_pani(&unmatched_519, serving).is_none());

        // (9, 521): mismatched extended tag 28 must not win over matching tag 11.
        let mixed_521 = Frame {
            key: (9, 521),
            seq: 3,
            trx: 3,
            fields: vec![
                int(1, 0),
                field(28, make_cell(1, 8, 41, 0x9999, 0x0999_9999, 24)),
                field(11, make_cell(1, 7, 41, 0x0042, 0x0123_4567, 20)),
            ],
        };
        assert_eq!(
            decode_lte_pani(&mixed_521, serving).as_deref(),
            Some("3GPP-E-UTRAN-TDD;utran-cell-id-3gpp=0010700421234567")
        );

        // (9, 521): only mismatched cells -> omit PANI.
        let unmatched_521 = Frame {
            key: (9, 521),
            seq: 4,
            trx: 4,
            fields: vec![
                int(1, 0),
                field(28, make_cell(1, 8, 41, 0x9999, 0x0999_9999, 24)),
                field(11, make_cell(2, 7, 41, 0x8888, 0x0888_8888, 20)),
            ],
        };
        assert!(decode_lte_pani(&unmatched_521, serving).is_none());
    }
}
