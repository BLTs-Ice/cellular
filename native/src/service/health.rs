//! Low duty cycle, demand-driven reachability. Require two frozen probes
//! before recycling once. Never act on a probe from a previous generation.
use super::*;
use std::net::Ipv4Addr;

#[derive(Default)]
pub(super) struct Health {
    last: Option<(u64, u64)>,
    stats: Option<PathBuf>,
    rx_at: f64,
    tx_without_rx: bool,
    frozen: u8,
    verified: f64,
    sample: f64,
    probe_at: f64,
    check_at: f64,
    probe: Option<(Child, u64, u64)>,
    /// Finds out whether a session is really over.
    doubt: Option<Child>,
}
impl Health {
    pub(super) fn reset(&mut self) {
        let probe = self.probe.take().map(|(p, _, _)| p);
        for mut p in probe.into_iter().chain(self.doubt.take()) {
            let _ = p.kill();
            let _ = p.wait();
        }
        *self = Self::default();
    }
    /// Does the session carry traffic? The helper can take a while to tell.
    pub(super) fn alive(&mut self, host: &dyn host::Host) -> Result<Option<bool>> {
        if self.doubt.is_none() {
            self.doubt = Some(host.helper("--probe-link", 45)?);
        }
        let done = self.doubt.as_mut().expect("just set").try_wait()?;
        if done.is_some() {
            self.doubt = None;
        }
        Ok(done.map(|status| status.success()))
    }
    fn counts(&mut self, host: &dyn host::Host) -> Result<(u64, u64)> {
        if self.stats.is_none() {
            self.stats = Some(host.statistics()?);
        }
        let read = |key: &str| -> Result<u64> {
            Ok(fs::read_to_string(self.stats.as_ref().unwrap().join(key))?
                .trim()
                .parse()?)
        };
        Ok((read("rx_packets")?, read("tx_packets")?))
    }
    fn activity(&mut self, rx: u64, tx: u64, at: f64) -> bool {
        let changed = self.last.is_some_and(|(_, prev)| prev != tx);
        if self.last.is_none_or(|(prev, _)| prev != rx) {
            self.rx_at = at;
            self.tx_without_rx = false;
            self.frozen = 0;
        } else if changed {
            self.tx_without_rx = true;
        }
        self.last = Some((rx, tx));
        changed
    }
    fn classify(&mut self, rc: i32, stuck: bool, recycled: bool, at: f64) -> Value {
        self.frozen = if rc != 0 && stuck {
            self.frozen.saturating_add(1)
        } else {
            0
        };
        self.probe_at = at
            + if self.frozen == 1 {
                10.
            } else if recycled {
                120.
            } else {
                30.
            };
        self.tx_without_rx = false;
        if rc == 0 {
            self.verified = at;
            json!(true)
        } else if rc == 75 || stuck {
            json!(false)
        } else {
            Value::Null
        }
    }
}
fn pending(record: Option<Value>) -> bool {
    let Some(v) = record else { return false };
    let Some(ip) = v["addresses"][0]["address"]
        .as_str()
        .and_then(|s| s.parse::<Ipv4Addr>().ok())
    else {
        return false;
    };
    let v4 = format!("{:08X}", u32::from_ne_bytes(ip.octets()));
    let v6 = ip
        .to_ipv6_mapped()
        .octets()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|n| format!("{:08X}", u32::from_ne_bytes(*n)))
        .collect::<String>();
    for (table, src) in [("/proc/net/tcp", v4), ("/proc/net/tcp6", v6)] {
        for line in fs::read_to_string(table).unwrap_or_default().lines() {
            let c: Vec<_> = line.split_whitespace().take(5).collect();
            if c.len() == 5
                && c[1].split(':').next() == Some(&src)
                && (c[3] == "02"
                    || (c[3] == "01"
                        && u32::from_str_radix(c[4].split(':').next().unwrap_or(""), 16)
                            .is_ok_and(|n| n > 0)))
            {
                return true;
            }
        }
    }
    false
}
impl Service {
    pub(super) fn monitor(&mut self) -> Result<()> {
        if self.ims.moving() || (self.ims.access == Some(ims::Access::Lte) && self.occupied()) {
            return Ok(());
        }
        let at = now();
        if self.data_suspended() {
            // Silence is no fault now. The phone may also need a moment to
            // return to a faster network after the call.
            self.health.reset();
            self.health.probe_at = at + 20.;
            self.state["reachable"] = Value::Null;
            return Ok(());
        }
        let probe = if let Some((p, rx, tx)) = &mut self.health.probe {
            p.try_wait()?.map(|rc| (rc.code().unwrap_or(1), *rx, *tx))
        } else {
            None
        };
        if probe.is_some() {
            self.health.probe = None;
        }
        if self.state["data"] != true
            || self.port.is_none()
            || (at < self.health.sample && probe.is_none())
        {
            return Ok(());
        }
        self.health.sample = at + 3.;
        let Ok((rx, tx)) = self.health.counts(&*self.host) else {
            self.health.stats = None;
            self.state["reachable"] = Value::Null;
            return Ok(());
        };
        let changed = self.health.activity(rx, tx, at);
        if let Some((rc, r, t)) = probe {
            let recycled = self.data.book["health_recycled"] == true;
            let stuck = rx == r && (tx > t || rc == 75);
            self.state["reachable"] = self.health.classify(rc, stuck, recycled, at);
            if rc == 0 {
                self.end_recovery()?;
            }
            if self.health.frozen >= 2
                && !recycled
                && self.state["data_wanted"] == true
                && self.radio.ps_home
            {
                self.data.recovering = true;
                let result = self.data_off(Stop::Health);
                self.data.retry();
                result?;
                self.message("error", notice!("not_responding"));
                return Ok(());
            }
        }
        if self.state["reachable"] == true && at - self.health.verified >= 120. {
            self.state["reachable"] = Value::Null;
        }
        let quiet = at - self.health.rx_at >= 10.;
        let check = self.state["reachable"] != true;
        let mut demand = check && changed;
        if self.health.probe.is_some() || at < self.health.probe_at {
            return Ok(());
        }
        if (quiet || check) && !demand && !self.health.tx_without_rx && at >= self.health.check_at {
            self.health.check_at = at + 10.;
            let queued = pending(self.saved());
            demand = check && queued;
            self.health.tx_without_rx = quiet && queued;
        }
        if self.health.probe_at == 0.
            || self.health.frozen == 1
            || (self.health.tx_without_rx && quiet)
            || demand
            || self.data.book["health_recycled"] == true
        {
            self.health.probe_at = at + 30.;
            let p = self.host.helper("--probe-link", 45)?;
            self.health.probe = Some((p, rx, tx));
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn two_frozen_probes() {
        let mut h = Health::default();
        assert!(!h.activity(4, 0, 1.));
        assert!(h.activity(4, 5, 2.));
        assert_eq!(h.classify(75, true, false, 4.), false);
        assert_eq!(h.frozen, 1);
        h.activity(5, 6, 6.);
        assert_eq!(h.frozen, 0);
        assert_eq!(h.classify(1, false, false, 7.), Value::Null);
        h.classify(75, true, false, 8.);
        h.classify(75, true, false, 19.);
        assert_eq!(h.frozen, 2);
        h.reset();
        assert_eq!(h.frozen, 0);
    }
}
