//! Register a single contact with the proxy of this private bearer. Always
//! attempt a scoped deregistration, even when a protected reply is lost, but
//! not once the registration has run out.
use super::*;
use std::{os::unix::fs::MetadataExt, time::Duration};
mod call;
mod client;
mod flow;
mod media;
mod message;
pub(crate) use client::check_library;
use client::Client;
use flow::Flow;
use message::{Challenge, Message};
const RTP_PORT: u16 = 50004;
const REPLY_CODES: &[u16] = &[401, 403, 404, 408, 420, 423, 480, 488, 494, 500, 503];
const RELEASE_CODES: &[u16] = &[
    400, 401, 403, 404, 406, 407, 408, 420, 423, 480, 481, 488, 491, 494, 500, 501, 502, 503, 504,
    600, 603,
];

pub(super) struct Route {
    pub local: Ipv6Addr,
    pub mux: Option<link::Mux>,
    pub tunnel: Option<wifi::Tunnel>,
    pub connector: Option<wifi::Connector>,
}

fn fail_mode(s: &str) -> bool {
    matches!(
        s.split_once('-'),
        Some((
            "tcp" | "udp",
            "empty"
                | "truncated"
                | "reset"
                | "size"
                | "rejected"
                | "bad-reply"
                | "policy"
                | "bad-esp"
                | "no-state"
                | "send-failed"
                | "esp-in"
                | "no-esp"
                | "fragmented"
                | "sent-only"
                | "no-answer"
                | "timeout"
                | "io"
        ))
    )
}
pub(super) fn diagnostic(s: &str) -> bool {
    let code =
        |n: &str, list: &[u16]| n.len() == 3 && n.parse::<u16>().is_ok_and(|v| list.contains(&v));
    if let Some(status) = s.strip_prefix("registered-") {
        let Some((data, route)) = status.rsplit_once('-') else {
            return false;
        };
        let Some((outcome, mode)) = data.rsplit_once('-') else {
            return false;
        };
        matches!(route, "ready" | "noroute" | "noid" | "unknown")
            && matches!(mode, "tcp" | "udp")
            && (matches!(
                outcome,
                "still-bound" | "released" | "expired" | "unconfirmed" | "refused"
            ) || code(outcome, RELEASE_CODES)
                || fail_mode(outcome))
    } else if let Some(v) = s.strip_prefix("protected-") {
        code(v, REPLY_CODES)
    } else if let Some(v) = s.strip_prefix("sip-") {
        matches!(
            v,
            "no-reply"
                | "transport"
                | "invalid"
                | "unexpected"
                | "rejected"
                | "throttle"
                | "security"
                | "auth-method"
                | "realm"
                | "no-ipsec"
                | "unsupported"
                | "client"
                | "identity"
                | "incomplete"
                | "401-missing"
                | "200-unexpected"
                | "aka-algorithm"
                | "qop"
                | "opaque"
                | "protected-timeout"
                | "refused"
                | "ipsec-failed"
                | "ipsec-busy"
                | "ipsec-unavailable"
                | "unconfirmed"
                | "no-binding"
        ) || code(v, REPLY_CODES)
            || fail_mode(v)
    } else {
        false
    }
}

fn xfrm_ready() -> Result<()> {
    ensure!(
        fs::metadata("/proc/thread-self/ns/net")?.ino() != fs::metadata("/proc/1/ns/net")?.ino(),
        "namespace-required"
    );
    ensure!(
        Path::new("/proc/thread-self/net/xfrm_stat").is_file(),
        "sip-ipsec-unavailable"
    );
    for args in [
        &["/usr/sbin/ip", "xfrm", "state", "list", "nokeys"][..],
        &["/usr/sbin/ip", "xfrm", "policy"],
    ] {
        ensure!(
            query(args, 3)
                .context("sip-ipsec-unavailable")?
                .trim()
                .is_empty(),
            "sip-ipsec-busy"
        );
    }
    Ok(())
}
fn initial(c: &mut Client) -> Result<Challenge> {
    let bytes = c.initial()?;
    let req = Message::parse(&bytes)?;
    let udp = flow::udp(c, 5060, 5060)?;
    ensure!(udp.send(&bytes)? == bytes.len(), "sip-transport");
    let end = now() + 8.;
    let mut buffer = [0u8; 65535];
    while now() < end {
        udp.set_read_timeout(Some(Duration::from_secs_f64((end - now()).max(0.001))))?;
        let n = match udp.recv(&mut buffer) {
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break
            }
            Err(e) => return Err(e.into()),
        };
        if buffer[..n].iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let reply = Message::parse(&buffer[..n])?;
        if let Some(code) = reply.matches(&req)?.filter(|&c| c >= 200) {
            match code {
                401 => return reply.challenge(c),
                200 => bail!("sip-200-unexpected"),
                other if REPLY_CODES.contains(&other) => bail!("sip-{other}"),
                _ => bail!("sip-rejected"),
            }
        }
    }
    bail!("sip-no-reply")
}

fn release(c: &mut Client, flow: &mut Flow, req: &Message) -> String {
    let result = (|| {
        let (code, reply) = flow.exchange(&c.register(true)?)?;
        Ok(if code == 200 {
            if reply.lifetime(req)? > 0 {
                "still-bound".into()
            } else {
                "released".into()
            }
        } else if RELEASE_CODES.contains(&code) {
            code.to_string()
        } else {
            "refused".into()
        })
    })();
    result
        .unwrap_or_else(|e: anyhow::Error| flow.failure(&e).trim_start_matches("sip-").to_string())
}

fn protected(
    c: &mut Client,
    flow: &mut Flow,
    route: &mut Route,
    control: &Channel,
) -> Result<String> {
    let bytes = c.register(false)?;
    let req = Message::parse(&bytes)?;
    let sent = boot_time();
    let response = flow.exchange(&bytes);
    if let Ok((code, _)) = &response {
        if *code != 200 {
            if REPLY_CODES.contains(code) {
                bail!("protected-{code}");
            }
            bail!("sip-refused");
        }
    }
    let mut expired = false;
    let result = (|| {
        let (_, reply) = response.map_err(|e| anyhow::anyhow!("{}", flow.failure(&e)))?;
        let valid = reply.lifetime(&req)?;
        ensure!(valid > 0, "sip-no-binding");
        let routing = if !reply.has("p-associated-uri") {
            "noid"
        } else if !reply.has("service-route") {
            "noroute"
        } else {
            "ready"
        };
        let mut closing = json!({"kind":"closing"});
        let grant = call::Grant::new(sent, valid);
        if let Err(e) = grant.and_then(|g| call::serve(c, flow, route, control, &reply, g)) {
            let issue = worker::reason(&e);
            // A subsequent deregistration result describes cleanup. The
            // owner needs the earlier error if a handover was in progress.
            closing["reason"] = json!(&issue);
            expired = issue == "ims-expired";
            let result = if worker::problem(&issue) {
                &issue
            } else {
                "ims-connection"
            };
            let _ = control.tell(
                json!({"kind":"progress","result":result,"codec":"","response":0,
                "tx":0,"rx":0,"mic":0,"ear":0,"lost":0,"exit":0,"reverse":flow.closures}),
            );
        }
        let _ = control.tell(closing);
        Ok::<_, anyhow::Error>(routing)
    })();
    let outcome = if expired {
        "expired".into()
    } else {
        release(c, flow, &req)
    };
    let mode = if flow.tcp() { "tcp" } else { "udp" };
    Ok(format!("registered-{outcome}-{mode}-{}", result?))
}

pub(super) fn register(
    route: &mut Route,
    peers: &[Ipv6Addr],
    id: &Subscription,
    pani: Option<&str>,
    card: &Channel,
    control: &Channel,
) -> Result<String> {
    ensure!((1..=2).contains(&peers.len()), "sip-identity");
    xfrm_ready()?;
    let mut client = Client::new(
        Path::new("/usr/lib/cellular"),
        route.local,
        peers[0],
        id,
        pani,
    )?;
    let c = initial(&mut client)?;
    xfrm_ready()?;
    let mut answer = card::exchange(card, &c.auth)?;
    let setup = client.setup(&c, &answer);
    answer.fill(0);
    let mut commands = setup?.into_bytes();
    let result = link::batch(std::str::from_utf8(&commands)?).context("sip-ipsec-failed");
    commands.fill(0);
    result?;
    let mut flow = Flow::new(&mut client)?;
    protected(&mut client, &mut flow, route, control)
}
#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    // Built by tools/build-voice. These tests never open any network socket.
    fn client() -> Client {
        Client::new(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            "2001:db8::40".parse().unwrap(),
            "2001:db8::41".parse().unwrap(),
            &Subscription::new(b"001070000000000", 2).unwrap(),
            None,
        )
        .unwrap()
    }
    pub(super) fn challenge() -> String {
        format!("SIP/2.0 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"ims.mnc007.mcc001.3gppnetwork.org\", nonce=\"{}\", algorithm=AKAv1-MD5, qop=\"auth,auth-int\"\r\nSecurity-Server: ipsec-3gpp; q=0.9; alg=hmac-sha-1-96; ealg=aes-cbc; prot=esp; mod=trans; spi-c=18342; spi-s=22167; port-c=15122; port-s=15124\r\n\r\n",STANDARD.encode([1;32]))
    }
    #[test]
    fn native_registration_binds_the_selected_home_network() -> Result<()> {
        let fixture = "ims.mnc007.mcc001.3gppnetwork.org";
        for (digits, width, realm) in [
            ("001420000000000", 2, "ims.mnc042.mcc001.3gppnetwork.org"),
            ("001420000000000", 3, "ims.mnc420.mcc001.3gppnetwork.org"),
            ("999432000000000", 3, "ims.mnc432.mcc999.3gppnetwork.org"),
            ("00101000000000", 2, "ims.mnc001.mcc001.3gppnetwork.org"),
        ] {
            let id = Subscription::new(digits.as_bytes(), width)?;
            let mut c = Client::new(
                Path::new(env!("CARGO_MANIFEST_DIR")),
                "2001:db8::40".parse()?,
                "2001:db8::41".parse()?,
                &id,
                None,
            )?;
            let initial = c.initial()?;
            assert_eq!(c.realm, realm);
            let wire = std::str::from_utf8(&initial)?;
            assert!(wire.contains(&format!("{digits}@{realm}")));
            assert!(!wire.contains(fixture));
            assert!(Message::parse(challenge().as_bytes())?
                .challenge(&mut c)
                .is_err());
            let expected = challenge().replace(fixture, realm);
            Message::parse(expected.as_bytes())?.challenge(&mut c)?;
        }
        Ok(())
    }

    #[test]
    fn native_one_attempt_and_registration_lifecycle() {
        let mut c = client();
        let initial = c.initial().unwrap();
        assert!(initial.len() + 48 <= 1280);
        let request = Message::parse(&initial).unwrap();
        assert!(request.one("contact").unwrap().contains("mmtel"));
        assert!(!request.one("contact").unwrap().contains("001070000000000"));
        assert!(c.initial().is_err());
        let ch = Message::parse(challenge().as_bytes())
            .unwrap()
            .challenge(&mut c)
            .unwrap();
        assert_eq!(ch.quality, 1);
        assert_eq!(ch.auth, [1; 32]);
        assert!(c.setup(&ch, &[0; 40]).is_ok());
        assert!(c.setup(&ch, &[0; 40]).is_err());
        c.transport(true).unwrap();
        let register = Message::parse(&c.register(false).unwrap()).unwrap();
        assert!(register.one("via").unwrap().contains("TCP"));
        // TS 24.229, 5.1.1.2.1 and 5.1.1.4.1. The network may grant less.
        for request in [&request, &register] {
            assert_eq!(request.one("expires").unwrap(), "600000");
            assert!(request.one("contact").unwrap().ends_with(";expires=600000"));
        }
        c.profile([
            "tel:+15550100000".into(),
            "tel:+15550100000".into(),
            "<sip:proxy.invalid;lr>".into(),
        ])
        .unwrap();
        assert_eq!(
            Message::parse(&c.renew().unwrap())
                .unwrap()
                .one("expires")
                .unwrap(),
            "600000"
        );
        assert_eq!(
            Message::parse(&c.register(true).unwrap())
                .unwrap()
                .one("expires")
                .unwrap(),
            "0"
        );
    }
    #[test]
    fn native_rejects_wrong_realm_unsupported_method_or_invalid_security() {
        for (key, replacement) in [
            ("mcc001", "mcc999"),
            ("AKAv1-MD5", "other"),
            ("aes-cbc", "unknown"),
            ("15122", "22"),
            ("auth,auth-int", "none"),
            ("qop=", "realm="),
            ("ipsec-3gpp", "tcp"),
            ("prot=esp", "prot=ah"),
        ] {
            let mut c = client();
            let _ = c.initial().unwrap();
            let h = Message::parse(challenge().replace(key, replacement).as_bytes()).unwrap();
            assert!(
                h.challenge(&mut c).is_err(),
                "unexpected acceptance of {key}"
            );
        }
    }

    #[test]
    fn native_echoes_challenge_opaque_across_qop_modes_and_rejects_invalid_values() -> Result<()> {
        let token = "5ccc069c403ebaf9f0171e9517f40e41";
        for qop in [r#", qop="auth,auth-int""#, r#", qop="auth-int""#, ""] {
            let mut c = client();
            let _ = c.initial()?;
            let raw = challenge().replace(
                r#", qop="auth,auth-int""#,
                &format!(r#"{qop}, opaque="{token}""#),
            );
            let ch = Message::parse(raw.as_bytes())?.challenge(&mut c)?;
            assert_eq!(ch.opaque, token);
            c.setup(&ch, &[0; 40])?;
            c.transport(true)?;
            let reg = Message::parse(&c.register(false)?)?;
            assert!(
                reg.one("authorization")?
                    .contains(&format!(r#", opaque="{token}""#)),
                "missing opaque for qop={qop}"
            );
        }
        // Without opaque in the challenge, Authorization omits it.
        let mut c = client();
        let _ = c.initial()?;
        let ch = Message::parse(challenge().as_bytes())?.challenge(&mut c)?;
        assert!(ch.opaque.is_empty());
        c.setup(&ch, &[0; 40])?;
        c.transport(true)?;
        let reg = Message::parse(&c.register(false)?)?;
        assert!(!reg.one("authorization")?.contains("opaque="));

        // Oversize or unsafe opaque values are rejected.
        for bad in ["a".repeat(513), r"bad\value".into(), "bad\x7fvalue".into()] {
            let mut c = client();
            let _ = c.initial()?;
            let raw = challenge().replace(
                r#", qop="auth,auth-int""#,
                &format!(r#", qop="auth", opaque="{bad}""#),
            );
            let Err(err) = Message::parse(raw.as_bytes())?.challenge(&mut c) else {
                anyhow::bail!("unexpected acceptance of opaque");
            };
            assert_eq!(err.to_string(), "sip-opaque");
        }
        Ok(())
    }

    #[test]
    fn native_registration_uses_isim_identity_and_domain_when_present() -> Result<()> {
        let mut id = Subscription::new(b"001070000000000", 2)?;
        id.isim = Some(crate::carrier::IsimIdentity {
            domain: "ims.example.net".into(),
            impi: "001070000000000@private.example.net".into(),
            impu: "sip:001070000000000@ims.example.net".into(),
        });
        let mut c = Client::new(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            "2001:db8::40".parse()?,
            "2001:db8::41".parse()?,
            &id,
            None,
        )?;
        assert_eq!(c.realm, "ims.example.net");
        let initial = c.initial()?;
        let wire = std::str::from_utf8(&initial)?;
        assert!(wire.starts_with("REGISTER sip:ims.example.net SIP/2.0\r\n"));
        assert!(wire.contains("sip:001070000000000@ims.example.net"));
        assert!(wire.contains("001070000000000@private.example.net"));
        assert!(!wire.contains("3gppnetwork.org"));
        // Rejects derived 3GPP realm when ISIM domain is active.
        assert!(Message::parse(challenge().as_bytes())?
            .challenge(&mut c)
            .is_err());
        // Accepts ISIM domain challenge and builds protected REGISTER with ISIM IMPI.
        let isim_challenge =
            challenge().replace("ims.mnc007.mcc001.3gppnetwork.org", "ims.example.net");
        let ch = Message::parse(isim_challenge.as_bytes())?.challenge(&mut c)?;
        c.setup(&ch, &[0; 40])?;
        c.transport(true)?;
        let reg = Message::parse(&c.register(false)?)?;
        let auth = reg.one("authorization")?;
        assert!(auth.contains(r#"username="001070000000000@private.example.net""#));
        assert!(auth.contains(r#"realm="ims.example.net""#));
        Ok(())
    }
}
