use super::*;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Access {
    Lte,
    Wifi,
}
impl Access {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Lte => "volte",
            Self::Wifi => "wificalling",
        }
    }
}

#[derive(Default, Copy, Clone)]
pub(super) struct Gate {
    pub enabled: bool,
    pub hold: bool,
    pub after: f64,
    /// Even the network's final word is asked for again then. It may have
    /// been wrong, or the subscription has changed.
    until: f64,
    failures: u8,
    transport_hold: bool,
    denied: bool,
}
const HOLD: f64 = 6. * 3600.;
impl Gate {
    pub fn ready(self, t: f64) -> bool {
        self.enabled && (!self.hold || (self.denied && t >= self.until)) && t >= self.after
    }
    /// The network has let us in.
    pub fn accepted(&mut self) {
        (self.hold, self.denied, self.transport_hold) = (false, false, false);
    }
    /// Nothing is left in the modem that would be in the way.
    pub fn lift(&mut self) {
        self.transport_hold = false;
        self.hold = self.denied;
    }
    pub fn reset(&mut self) {
        *self = Self {
            enabled: self.enabled,
            ..Self::default()
        };
    }
    pub fn failed(&mut self, reason: &str, release: &str, t: f64) {
        self.transport_hold |= matches!(release, "unconfirmed" | "ownership-lost");
        self.until = t + HOLD;
        self.denied = matches!(
            reason,
            "usim-denied"
                | "usim-network-auth"
                | "usim-unsupported"
                | "usim-input"
                | "usim-rejected"
                | "usim-bad-response"
                | "sip-identity"
                | "sip-realm"
                | "sip-403"
                | "protected-403"
                | "protected-401"
                | "sip-security"
                | "sip-auth-method"
                | "wifi-certificate"
                | "wifi-identity"
                | "wifi-wrong-gateway"
                | "wifi-peer-bad-msk"
                | "wifi-peer-eap-failure"
                | "wifi-peer-reject-first"
                | "wifi-peer-reject-later"
                | "wifi-auth-refused"
                | "wifi-no-trust"
                | "wifi-peer-no-proof"
                | "wifi-peer-no-id"
                | "wifi-profile"
        );
        self.hold = self.transport_hold || self.denied;
        self.failures = (self.failures + 1).min(8);
        let floor = if matches!(reason, "sip-throttle" | "sip-503" | "protected-503") {
            600
        } else {
            30
        };
        self.after = t + f64::from((30u32 << (self.failures - 1)).clamp(floor, 1800));
    }
}

#[derive(Default)]
pub(super) struct Policy {
    pub lte: Gate,
    pub wifi: Gate,
}
impl Policy {
    pub fn read(storage: &Path) -> Self {
        let path = storage.join("ims.json");
        // Ims::new only reads preferences on an IMS-capable board. A broken
        // link, an unsafe file or a missing state directory is not first use.
        if path
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            && storage.symlink_metadata().is_ok_and(|m| m.is_dir())
        {
            let mut p = Self::default();
            p.lte.enabled = true;
            p.wifi.enabled = true;
            return p;
        }
        Self::saved(&private_json(&path).unwrap_or_default())
    }
    fn saved(v: &Value) -> Self {
        let mut p = Self::default();
        if v.as_object()
            .is_some_and(|m| m.len() == 2 && v["volte"].is_boolean() && v["wifi"].is_boolean())
        {
            p.lte.enabled = v["volte"] == true;
            p.wifi.enabled = v["wifi"] == true;
        }
        p
    }
    pub fn gate(&mut self, access: Access) -> &mut Gate {
        match access {
            Access::Lte => &mut self.lte,
            Access::Wifi => &mut self.wifi,
        }
    }
    pub fn change_sim(&mut self) {
        // A new SIM has its own provisioning, but cannot restore ownership
        // of a modem context whose release was never confirmed.
        for gate in [&mut self.lte, &mut self.wifi] {
            if !gate.transport_hold {
                gate.reset();
            }
        }
    }
    pub fn blocked(&self) -> Value {
        json!([(Access::Lte, self.lte), (Access::Wifi, self.wifi)]
            .iter()
            .filter_map(|(a, g)| g.hold.then_some(a.name()))
            .collect::<Vec<_>>())
    }
    pub fn choose(&self, t: f64, wifi: bool, lte: bool) -> Option<Access> {
        if wifi && self.wifi.ready(t) {
            Some(Access::Wifi)
        } else if lte && self.lte.ready(t) {
            Some(Access::Lte)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_absent_preferences_enable_automatic_registration() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("ims.json");
        let read = || Policy::read(dir.path());
        let p = read();
        assert_eq!(p.choose(0., true, true), Some(Access::Wifi));
        assert_eq!(p.choose(0., false, true), Some(Access::Lte));
        assert_eq!(p.choose(0., true, false), Some(Access::Wifi));
        assert_eq!(p.choose(0., false, false), None);
        assert!(!path.exists());
        fs::write(&path, b"{")?;
        assert_eq!(read().choose(0., true, true), None);
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink("missing", &path)?;
        assert_eq!(read().choose(0., true, true), None);
        let missing = Policy::read(&dir.path().join("missing"));
        assert_eq!(missing.choose(0., true, true), None);
        Ok(())
    }
    #[test]
    fn saved_preferences_override_defaults_and_invalid_records_stay_off() {
        for lte in [false, true] {
            for wifi in [false, true] {
                let p = Policy::saved(&json!({"volte":lte, "wifi":wifi}));
                assert_eq!((p.lte.enabled, p.wifi.enabled), (lte, wifi));
            }
        }
        for v in [
            Value::Null,
            json!({}),
            json!({"volte":true}),
            json!({"wifi":true, "volte":1}),
            json!({"wifi":true, "volte":true, "other":false}),
        ] {
            assert_eq!(Policy::saved(&v).choose(0., true, true), None);
        }
    }
    #[test]
    fn no_hold_lasts_until_a_restart() {
        let mut p = Policy::default();
        p.lte.enabled = true;
        // A session that may still be open in the modem.
        p.lte.failed("worker-timeout", "unconfirmed", 0.);
        assert_eq!(p.blocked(), json!(["volte"]));
        assert_eq!(p.choose(40., false, true), None);
        p.lte.lift();
        assert_eq!(p.blocked(), json!([]));
        assert_eq!(p.choose(29., false, true), None);
        assert_eq!(p.choose(30., false, true), Some(Access::Lte));
        // The network said no. Nothing but time can change that.
        p.lte.failed("sip-403", "released", 100.);
        p.lte.lift();
        assert_eq!(p.blocked(), json!(["volte"]));
        assert_eq!(p.choose(99. + HOLD, false, true), None);
        assert_eq!(p.choose(100. + HOLD, false, true), Some(Access::Lte));
        p.lte.accepted();
        assert_eq!(p.blocked(), json!([]));
    }
    #[test]
    fn defaults_priority_and_backoff() {
        let mut p = Policy::default();
        assert_eq!(p.choose(1., true, true), None);
        p.wifi.enabled = true;
        p.lte.enabled = true;
        assert_eq!(p.choose(2., true, true), Some(Access::Wifi));
        p.wifi.failed("sip-503", "none", 2.);
        assert_eq!(p.choose(601., true, true), Some(Access::Lte));
        assert_eq!(p.choose(602., true, true), Some(Access::Wifi));
        p.wifi.failed("usim-denied", "none", 604.);
        p.lte.failed("state-changed", "ownership-lost", 604.);
        assert_eq!(p.blocked(), json!(["volte", "wificalling"]));
        assert_eq!(p.choose(20000., true, true), None);
        p.change_sim();
        assert_eq!(p.blocked(), json!(["volte"]));
        assert_eq!(p.choose(20001., true, true), Some(Access::Wifi));
        p.lte.reset();
        assert_eq!(p.choose(20002., false, true), Some(Access::Lte));
    }
}
