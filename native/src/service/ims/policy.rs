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
    failures: u8,
    transport_hold: bool,
}
impl Gate {
    pub fn ready(self, t: f64) -> bool {
        self.enabled && !self.hold && t >= self.after
    }
    pub fn reset(&mut self) {
        *self = Self {
            enabled: self.enabled,
            ..Self::default()
        };
    }
    pub fn failed(&mut self, reason: &str, release: &str, t: f64) {
        self.transport_hold |= matches!(reason, "cid-conflict" | "response-invalid" | "mux-in-use")
            || matches!(release, "unconfirmed" | "ownership-lost");
        self.hold |= self.transport_hold
            || matches!(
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
        let v = private_json(&storage.join("ims.json")).unwrap_or_default();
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
