use super::*;
use crate::apn::Apn;

/// A report about an earlier session with the same number comes within this
/// time, if at all.
const LATE: f64 = 60.;

impl Service {
    pub(super) fn saved(&self) -> Option<Value> {
        self.port.as_ref()?;
        packet::saved(&self.run.join("pdp.json"), &self.data.generation)
    }
    pub(super) fn saved_cid(&self) -> Option<u32> {
        packet::cid(&self.saved()?["cid"])
    }

    /// The driver was reloaded, but the modem kept its session. Close it by
    /// its recorded number before a new one is refused because of it.
    pub(super) fn close_leftover(&mut self) -> Result<()> {
        let Some(record) = packet::leftover(&self.run.join("pdp.json")) else {
            return Ok(());
        };
        let id = packet::cid(&record["cid"]).context("missing context")?;
        self.data.v4_only = record["ipv4_only"] == true;
        match self.ask((3, 259), ints(&[(1, 0), (3, id), (5, 0), (6, 255)])) {
            Err(e) if e.is::<Lost>() => return Err(e),
            // Unknown to the modem, or no answer: there is no more to do.
            _ => {}
        }
        self.clear_link(true)
    }
    /// The next session may use the access point of one that was just closed.
    pub(super) fn vacate(&mut self) -> Result<()> {
        self.until(packet::CLOSING, |s| s.data.vacated())
    }

    pub(super) fn end_recovery(&mut self) -> Result<()> {
        self.data.timed_out = false;
        self.data.cancel_v4();
        if self.data.book["health_recycled"] == true
            || self.data.book["activation_recycled"] == true
        {
            let mut b = self.data.book.clone();
            b["health_recycled"] = json!(false);
            b["activation_recycled"] = json!(false);
            self.data.journal(&self.run.join("pdp-stop.json"), b)?;
        }
        self.data.recovering = false;
        Ok(())
    }

    pub(super) fn clear_link(&mut self, forget: bool) -> Result<()> {
        self.health.reset();
        self.state["reachable"] = Value::Null;
        if forget {
            unlink(self.run.join("pdp.json"))?;
        }
        self.host.clear(&self.board);
        self.state["data"] = json!(false);
        Ok(())
    }
    pub(super) fn finish_stop(&mut self) -> Result<()> {
        self.clear_link(true)?;
        self.data.stop_pending = None;
        if self.data.confirmed() || self.data.refused() {
            if self.data.rejected
                && self.data.book["activation_recycled"] == true
                && packet::cid(&self.data.book["pending"]["cid"]) == self.data.accepted
                && self.state["data_wanted"] == true
            {
                self.data.cancel_v4();
                self.data.retry_v4 = Some(now() + 12.);
            }
            let mut b = self.data.book.clone();
            b["pending"] = Value::Null;
            self.data.journal(&self.run.join("pdp-stop.json"), b)?;
            self.message("error", notice!(""));
        } else {
            self.message("error", notice!("waiting_previous_close"));
        }
        Ok(())
    }
    pub(super) fn data_off(&mut self, why: Stop) -> Result<()> {
        if why != Stop::Activation {
            // An attempt that failed leaves a call on the IMS session alone.
            if self.ims.access == Some(ims::Access::Lte) {
                self.close_ims();
            }
            self.data.cancel_v4();
        }
        if self.start.running() {
            update(&mut self.state, json!({"data":false,"reachable":null}));
            return Ok(());
        }
        if self.port.is_none() {
            return self.clear_link(false);
        }
        if self.data.closing() {
            return self.finish_stop();
        }
        let Some(id) = self.data.starting.or_else(|| self.saved_cid()) else {
            return self.clear_link(true);
        };
        let seq = self.port()?.seq;
        let trx = self
            .data
            .intent(&self.run.join("pdp-stop.json"), seq, id, why)?;
        self.busy("closing")?;
        let result = self.stop_packet(id, trx);
        self.finish_stop()?;
        if self.data.closing() {
            bail!(notice!("waiting_previous_close"));
        }
        result
    }
    fn send_stop(&mut self, id: u32, trx: u16) -> Result<()> {
        self.port()?.send(
            (3, 259),
            ints(&[(1, 0), (3, id), (5, 0), (6, 255)]),
            Some(trx),
        )?;
        Ok(())
    }
    fn stop_packet(&mut self, id: u32, trx: u16) -> Result<()> {
        self.send_stop(id, trx)?;
        let end = now() + 15.;
        while !self.data.confirmed() && !self.data.refused() {
            let f = self.receive(end)?;
            ensure!(f.trx != trx || f.key != (1, 15), notice!("stop_refused"));
        }
        Ok(())
    }
    /// The answer about a session got lost. Ask again, and in the end assume
    /// that the modem has settled it. If it has not, it refuses the next
    /// START, which has its own way out. Waiting for good has none.
    fn settle(&mut self) -> Result<()> {
        if !self.radio.complete || !(self.data.closing() || self.data.uncertain) {
            self.data.doubt = None;
            return Ok(());
        }
        let (since, tries) = *self.data.doubt.get_or_insert((now(), 0));
        if now() - since < 10. {
            return Ok(());
        }
        let journal = self.run.join("pdp-stop.json");
        if self.data.closing() && tries < 2 {
            let id = packet::cid(&self.data.book["pending"]["cid"]).context("missing context")?;
            let seq = self.port()?.seq;
            let trx = self.data.intent(&journal, seq, id, Stop::User)?;
            self.data.doubt = Some((now(), tries + 1));
            self.send_stop(id, trx)?;
        } else if self.data.closing() {
            let mut b = self.data.book.clone();
            b["pending"] = Value::Null;
            self.data.journal(&journal, b)?;
            self.message("error", notice!(""));
        } else if now() - since >= 30. {
            self.data.uncertain = false;
        }
        Ok(())
    }
    pub(super) fn check_stopped(&mut self) -> Result<()> {
        if self.data.closing() && (self.data.confirmed() || self.data.refused()) {
            if self.port.is_some() {
                self.finish_stop()?;
            }
            return Ok(());
        }
        self.settle()?;
        if self.data.closing() {
            return Ok(());
        }
        let Some(id) = self.data.stop_pending else {
            return Ok(());
        };
        let mut over = self.saved_cid() == Some(id);
        // An old unsolicited stop for a reused CID is ambiguous for a while.
        // Do not tear down a bearer carrying traffic for a new session.
        if over
            && self.data.reused
            && now() - self.data.connected < LATE
            && self.state["data"] == true
            && self.state["data_wanted"] == true
        {
            match self.health.alive(&*self.host) {
                Ok(None) => return Ok(()),
                Ok(Some(alive)) => over = !alive,
                Err(_) => {}
            }
        }
        self.data.stop_pending = None;
        if !over {
            return Ok(());
        }
        self.data.recovering = self.state["data_wanted"] == true;
        self.clear_link(true)?;
        self.data.retry();
        self.message("error", notice!("session_closed"));
        Ok(())
    }

    fn request_context(&mut self) -> Result<u32> {
        let mut fields = self.data.start_fields()?;
        if self.wants(Extra::SessionDefaults) {
            // No IMS session, no name, no password, no tethering.
            fields.extend(ints(&[(10, 0), (19, 0), (36, 0)]));
            fields.extend([field(29, [0]), field(30, [0])]);
            fields.sort_by_key(|f| f.tag);
        }
        // The modem answers at once. Its answer may get lost, and then the
        // report about the session settles the question.
        let reply = self.request((3, 258), fields, 10.)?;
        if reply.require(3)? != 0 {
            bail!(Rejected((3, 258)));
        }
        let id = reply.require(5)?;
        ensure!(id != u32::MAX, "invalid context");
        Ok(id)
    }

    fn internet_ready(&mut self) -> Result<()> {
        ensure!(
            self.ask((1, 269), vec![])?.require(1)? == 4,
            notice!("modem_not_ready")
        );
        let mode = self.ask((1, 271), vec![])?;
        ensure!(
            mode.get(1).len() == 24 && word(mode.get(1), 8)? == 1,
            "not in normal mode"
        );
        let sim = telephony::card(self, 12.)?;
        ensure!(sim.require(3)? == 5, "SIM not ready");
        let card = telephony::subscription(self, &sim).context(notice!("sim_network"))?;
        self.bind_card(&card)?;
        self.follow_reports()?;
        self.ensure_active()?;
        let mut reg = self.ask((7, 283), vec![int(1, 0)])?;
        let state = Some(reg.require(6)?);
        ensure!(self.look_for_network(state)?, "attach refused");
        let end = now() + 55.;
        while reg.require(6)? != 0 {
            ensure!(
                matches!(reg.require(6)?, 3 | 10) && now() < end,
                "not registered"
            );
            self.patiently(now() + 1., |_| false)?;
            reg = self.ask((7, 283), vec![int(1, 0)])?;
        }
        ensure!(reg.require(13)? == 0, "home network required");
        self.bind_card_after_attach()?;
        ensure!(
            self.radio.ps_home && !self.radio.roaming,
            "home network required"
        );
        let apn = self.host.apn(card.home).map_err(|e| {
            if self.data.no_apn.replace(card.home) != Some(card.home) {
                Apn::missing(card.home, &e);
            }
            notice!("data_apn")
        })?;
        if self.data.uncertain || self.data.starting.is_some() {
            ensure!(
                self.data.apn.as_ref() == Some(&apn),
                notice!("previous_unknown")
            );
        } else {
            if self.data.apn.as_ref() != Some(&apn) {
                self.data.cancel_v4();
            }
            self.data.apn = Some(apn);
        }
        Ok(())
    }

    fn establish(&mut self) -> Result<Value> {
        let waiting = self.data.waiting.take();
        let waiting = waiting.filter(|&(id, _)| Some(id) == self.data.starting);
        if waiting.is_none() {
            self.internet_ready()?;
        }
        let mut previous = std::mem::take(&mut self.data.timed_out);
        if self.data.uncertain || (self.data.starting.is_none() && self.data.active.len() == 1) {
            // Only a single unambiguous Internet activation can resolve a
            // lost START response. Do not send a duplicate on timeout.
            ensure!(self.data.active.len() == 1, notice!("previous_unknown"));
            self.data.starting = self.data.active.keys().next().copied();
            self.data.uncertain = false;
        }
        if self.data.starting.is_none() {
            // The modem may give the next session the number of the last
            // one. So its end has to be dealt with before what is known
            // about ended sessions is cleared.
            self.vacate()?;
            self.data.accepted = None;
            self.data.other.clear();
            self.data.active.clear();
            self.data.stopped.clear();
            previous = false;
            match self.request_context() {
                Ok(id) => {
                    self.data.starting = Some(id);
                    self.data.accepted = Some(id);
                }
                Err(e) => {
                    self.data.uncertain = !e.is::<Rejected>();
                    return Err(e);
                }
            }
        }
        let id = self.data.starting.context("missing context")?;
        let end = waiting.map_or_else(|| now() + 20., |(_, end)| end);
        if let Err(e) = self.patiently(end, |s| {
            let d = &s.data;
            d.active.contains_key(&id) || d.stopped.contains(&id) || d.rejected || d.failed
        }) {
            self.data.waiting = Some((id, end));
            self.data.timed_out = previous;
            return Err(e);
        }
        if previous && !self.data.active.contains_key(&id) {
            self.until(0.3, |_| false)?;
        }
        if self.data.stopped.contains(&id) && !self.data.active.contains_key(&id) {
            self.data.starting = None;
            bail!(notice!("closed_while_connecting"));
        }
        if !self.data.active.contains_key(&id) {
            let wanted =
                self.saved().is_none() && self.radio.ps_home && self.state["data_wanted"] == true;
            if wanted
                && self.data.rejected
                && !self.data.may_recycle(id)
                && !self.data.swept
                && self.ims.access != Some(ims::Access::Lte)
            {
                // The refusal survived closing our own context: a session
                // whose record was lost still holds the APN. Close every
                // earlier context that is not known to belong to IMS, once.
                self.data.swept = true;
                for old in (0..id).rev().take(64) {
                    if !self.data.other.contains(&old) {
                        let _ = self.ask((3, 259), ints(&[(1, 0), (3, old), (5, 0), (6, 255)]));
                    }
                }
                self.data.recovering = true;
                self.data.starting = None;
                bail!(notice!("activation_missing"));
            }
            if wanted && self.data.owns(id) {
                // A failure needs no second wait: close the context now. If
                // it was a recognized rejection, retry with IPv4 only. After
                // two waits in vain, begin with a new context.
                if previous || self.data.rejected || self.data.failed {
                    self.data.recovering = true;
                    self.data_off(Stop::Activation)?;
                    bail!(notice!("activation_missing"));
                }
                self.data.timed_out = true;
            } else if wanted {
                // It may belong to someone else, so do not close it. Do not
                // wait for it for good either.
                if previous || self.data.other.contains(&id) {
                    self.data.starting = None;
                } else {
                    self.data.timed_out = true;
                }
            }
            bail!("activation not confirmed");
        }
        self.bind_card_after_attach()?;
        ensure!(
            self.radio.ps_home && !self.radio.roaming,
            "home network required"
        );
        let bound = self
            .ask((3, 264), ints(&[(1, 0), (3, id), (4, 0)]))?
            .require(3)?;
        if self.data.other.contains(&id) {
            // Reported for another APN as well. Leave it alone from now on.
            self.data.starting = None;
            bail!("bearer ownership conflict");
        }
        if bound != 0 {
            // The modem does not know it any more. Never bind it again.
            self.data_off(Stop::User)?;
            bail!(notice!("closed_while_connecting"));
        }
        let mut record = self
            .data
            .active
            .get(&id)
            .context(notice!("closed_while_connecting"))?
            .clone();
        // The modem refuses dual-stack until it restarts, whoever asks.
        record["ipv4_only"] = json!(self.data.v4_only);
        write_json(&self.run.join("pdp.json"), &record, 0o600)?;
        self.data.reused = !self.data.seen.insert(id);
        self.data.starting = None;
        Ok(record)
    }

    pub(super) fn data_on(&mut self) -> Result<()> {
        if self.start.running() || self.data.waiting_rat || self.state["data"] == true {
            return Ok(());
        }
        ensure!(!self.start.silent(), notice!("modem_silent"));
        if self.port.is_none() {
            ensure!(self.host.known(&self.board), notice!("no_modem"));
            ensure!(!self.host.busy(), notice!("busy_elsewhere"));
            if self.host.present(&self.board, RPC) {
                self.retry = 0.;
                self.attach()?;
            } else {
                return self.start_modem();
            }
            ensure!(self.port.is_some(), notice!("control_busy"));
            if self.data.waiting_rat || self.state["data"] == true {
                return Ok(());
            }
        }
        ensure!(!self.data.closing(), notice!("waiting_previous_close"));
        if self.radio.sim.waiting {
            self.radio.sim.status.lock.check()?;
            bail!(notice!("sim_not_ready"));
        }
        if let Some(time) = self.data.retry_v4.filter(|&v| v > now()) {
            self.data.retry_at = self.data.retry_at.max(time);
            return Ok(());
        }
        self.busy("connecting")?;
        let record = match self.saved() {
            Some(v) => v,
            None => self.establish()?,
        };
        self.host.configure(&record).context(notice!("ip_failed"))?;
        self.data.connected = now();
        self.health.reset();
        self.state["data"] = json!(true);
        self.state["reachable"] = Value::Null;
        self.message("error", notice!(""));
        Ok(())
    }
    pub(super) fn retry_data(&mut self) -> Result<()> {
        if !self.radio.complete
            || self.radio.sim.waiting
            || self.start.doubtful()
            || self.data.closing()
            || !self.radio.ps_home
            || self.data.waiting_rat
            || self.data_suspended()
            || self.state["data"] == true
            || self.state["data_wanted"] != true
            || now() < self.data.retry_at
            || (self.data.uncertain && self.data.active.is_empty())
            // Someone is about to answer it, or waits for the other end.
            || !matches!(self.state["call"].as_str(), Some("idle" | "active" | "held"))
        {
            return Ok(());
        }
        match self.data_on() {
            Err(e) if !e.is::<radio::Interrupted>() => {
                self.data.retry();
                let before = self.state["error_code"].take();
                self.error(&e);
                if self.state["error_code"] != before {
                    eprintln!("cellular: no mobile data: {}", describe(&e));
                }
            }
            _ => {}
        }
        self.busy("")
    }
}
