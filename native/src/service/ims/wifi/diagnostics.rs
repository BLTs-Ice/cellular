//! Reduce private IKE logs to fixed, non-identifying status codes.
pub(super) const LABELS: &[(&str, &str)] = &[
    ("ims peer has no eap request", "wifi-peer-no-request"),
    ("ims peer returned apn identity", "wifi-peer-id-apn"),
    ("ims peer returned gateway address", "wifi-peer-id-ip"),
    ("ims peer has another identity", "wifi-identity"),
    ("ims peer returned zero ipv4 identity", "wifi-identity"),
    (
        "verification of auth payload with eap msk failed",
        "wifi-peer-bad-msk",
    ),
    ("responder omitted auth payload", "wifi-peer-no-proof"),
    ("idr payload missing", "wifi-peer-no-id"),
    ("no proposal chosen", "wifi-no-proposal"),
    ("no_prop", "wifi-no-proposal"),
    ("no trusted", "wifi-certificate"),
    ("no issuer", "wifi-certificate"),
    ("certificate verification failed", "wifi-certificate"),
    ("certificate expired", "wifi-certificate"),
    ("certificate is not valid", "wifi-certificate"),
    ("identity mismatch", "wifi-identity"),
    ("constraint check failed", "wifi-identity"),
    ("ts_unaccept", "wifi-traffic-selectors"),
    ("ts unacceptable", "wifi-traffic-selectors"),
    ("eap-failure", "wifi-peer-eap-failure"),
    ("eap/fail", "wifi-peer-eap-failure"),
    ("generating informational request", "wifi-local-auth"),
    ("authentication_failed", "wifi-auth-refused"),
    ("auth_failed", "wifi-auth-refused"),
    ("authentication failed", "wifi-auth-refused"),
    ("eap method failed", "wifi-eap"),
    ("received eap request", "wifi-eap"),
    ("installing ipsec sa failed", "wifi-policy"),
    ("failed to establish child_sa", "wifi-policy"),
    ("no config", "wifi-config"),
    ("failed to establish", "wifi-sa-failed"),
];
pub(in crate::service::ims) fn diagnostic(s: &str) -> bool {
    matches!(
        s,
        "wifi-aka"
            | "wifi-auth-refused"
            | "wifi-busy"
            | "wifi-certificate"
            | "wifi-config"
            | "wifi-directory"
            | "wifi-dns-format"
            | "wifi-dns-invalid"
            | "wifi-eap"
            | "wifi-gateway-error"
            | "wifi-identity"
            | "wifi-inner"
            | "wifi-ipv6"
            | "wifi-link"
            | "wifi-local-auth"
            | "wifi-namespace"
            | "wifi-no-address"
            | "wifi-no-gateway"
            | "wifi-no-link"
            | "wifi-no-packets"
            | "wifi-no-proposal"
            | "wifi-no-proxy"
            | "wifi-no-response"
            | "wifi-no-route"
            | "wifi-no-trust"
            | "wifi-no-tunnel"
            | "wifi-peer-bad-msk"
            | "wifi-peer-eap-failure"
            | "wifi-peer-id-apn"
            | "wifi-peer-id-ip"
            | "wifi-peer-no-id"
            | "wifi-peer-no-proof"
            | "wifi-peer-no-request"
            | "wifi-peer-reject-first"
            | "wifi-peer-reject-later"
            | "wifi-policy"
            | "wifi-profile"
            | "wifi-sa-failed"
            | "wifi-service"
            | "wifi-session"
            | "wifi-sip"
            | "wifi-start-failed"
            | "wifi-start-timeout"
            | "wifi-stopped"
            | "wifi-timeout"
            | "wifi-traffic-selectors"
            | "wifi-transport"
            | "wifi-tun"
            | "wifi-tunnel-ready"
            | "wifi-unavailable"
            | "wifi-unsupported"
            | "wifi-version"
            | "wifi-worker-exit"
            | "wifi-wrong-gateway"
            | "wifi-wrong-owner"
            | "wifi-xfrm-interface"
            | "wifi-xfrm-move"
    )
}

#[derive(Default)]
pub(super) struct Diagnosis {
    rank: Option<usize>,
    zero_ipv4: bool,
    conflicting_identity: bool,
    first: bool,
    refusal: bool,
    eap: bool,
}
impl Diagnosis {
    pub fn observe(&mut self, msg: &str) {
        let info = msg.to_ascii_lowercase();
        // Only the private adapter can distinguish a four-byte ID_IPV4_ADDR
        // from a textual ID or a generic identity/constraint failure.
        let zero = msg == "IMS peer returned zero IPv4 identity";
        self.zero_ipv4 |= zero;
        if info.contains("parsed ike_auth response ") {
            self.eap |= info.contains("eap/") || info.contains(" eap ");
            if info.contains("n(auth_failed)") || info.contains("n(authentication_failed)") {
                self.refusal = true;
                self.first |= info.contains("response 1 [") && !self.eap;
            }
        }
        self.refusal |= info.contains("received authentication_failed notify error")
            || info.contains("received auth_failed notify error");
        for (i, (keyword, _)) in LABELS.iter().enumerate() {
            if info.contains(keyword) {
                self.conflicting_identity |= !zero
                    && matches!(
                        LABELS[i].1,
                        "wifi-identity"
                            | "wifi-certificate"
                            | "wifi-peer-bad-msk"
                            | "wifi-peer-no-proof"
                            | "wifi-peer-no-id"
                            | "wifi-peer-eap-failure"
                    );
                self.rank = Some(i.min(self.rank.unwrap_or(usize::MAX)));
                break;
            }
        }
    }
    pub fn zero_ipv4_only(&self) -> bool {
        self.zero_ipv4 && !self.conflicting_identity && self.reason() == "wifi-identity"
    }
    pub fn reason(&self) -> &'static str {
        if self.first {
            "wifi-peer-reject-first"
        } else if self.refusal {
            if self.eap {
                "wifi-peer-reject-later"
            } else {
                "wifi-auth-refused"
            }
        } else {
            self.rank.map_or("wifi-gateway-error", |i| LABELS[i].1)
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zero_ipv4_requires_a_specific_adapter_event_and_no_other_identity_error() {
        const ZERO: &str = "IMS peer returned zero IPv4 identity";
        let mut d = Diagnosis::default();
        d.observe(ZERO);
        d.observe("generating INFORMATIONAL request AUTH_FAILED");
        assert_eq!(d.reason(), "wifi-identity");
        assert!(d.zero_ipv4_only());
        for message in [
            "IMS peer has another identity",
            "identity mismatch",
            "constraint check failed",
            "IMS peer returned APN identity",
            "IMS peer returned gateway address",
            "IMS peer has no EAP request",
            "IDr payload missing",
            "certificate verification failed",
            "responder omitted AUTH payload",
            "verification of AUTH payload with EAP MSK failed",
            "received AUTH_FAILED notify error",
            "EAP-Failure",
            "ignored: IMS peer returned zero IPv4 identity",
        ] {
            let mut d = Diagnosis::default();
            d.observe(message);
            assert!(!d.zero_ipv4_only(), "{message}");
            d.observe(ZERO);
            assert!(!d.zero_ipv4_only(), "{message}");
        }
    }
    #[test]
    fn local_and_remote_refusal_differ() {
        let mut d = Diagnosis::default();
        d.observe("generating INFORMATIONAL request AUTH_FAILED");
        assert_eq!(d.reason(), "wifi-local-auth");
        d.observe("parsed IKE_AUTH response 1 [ N(AUTH_FAILED) ]");
        assert_eq!(d.reason(), "wifi-peer-reject-first");
        let mut d = Diagnosis::default();
        d.observe("parsed IKE_AUTH response 1 [ EAP/REQ ]");
        d.observe("received AUTH_FAILED notify error");
        assert_eq!(d.reason(), "wifi-peer-reject-later");
        for (_, status) in LABELS {
            assert!(diagnostic(status));
        }
    }
}
