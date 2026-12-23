use super::*;

pub(super) struct Worker {
    pub subscriber: Subscription,
    child: Child,
    pub control: Channel,
    cards: [Option<Channel>; 2],
    pub deadline: f64,
    pub finished: bool,
}
pub(in crate::service) fn launch(channels: &[RawFd]) -> Result<Child> {
    let mut cmd = ipc::child_process("/usr/lib/cellular/cellulard");
    ipc::spawn(cmd.arg("--ims"), channels)
}
impl Worker {
    pub fn start(
        id: Subscription,
        pdn: Option<Bearer>,
        wifi: Option<&(String, Ipv4Addr)>,
        host: &dyn host::Host,
    ) -> Result<Self> {
        let (control, remote) = Channel::pair()?;
        let (card, sim) = Channel::pair()?;
        let (ike, eap) = Channel::pair()?;
        let mut hello = identity_header(&id);
        match (pdn, wifi) {
            (Some(b), None) => {
                hello.push(0);
                hello.extend(b.encode());
            }
            (None, Some((name, ip))) => {
                // The IKE adapter consumes this exact NAI once before asking
                // the owner to authenticate. No identity in argv or the environment.
                ike.send(id.nai().as_bytes())?;
                hello.push(1);
                hello.extend(ip.octets());
                hello.extend(name.as_bytes());
            }
            _ => bail!("invalid-link-parameters"),
        }
        control.send(&hello)?;
        let child = host.worker(&[remote.as_raw_fd(), sim.as_raw_fd(), eap.as_raw_fd()])?;
        Ok(Self {
            subscriber: id,
            child,
            control,
            cards: [wifi.map(|_| ike), Some(card)],
            deadline: now() + 100.,
            finished: false,
        })
    }
    pub fn waiters(&self, fds: &mut Vec<RawFd>) {
        fds.push(self.control.as_raw_fd());
        fds.extend(self.cards.iter().flatten().map(AsRawFd::as_raw_fd));
    }
    fn challenge(&mut self) -> Result<Option<(Channel, Vec<u8>)>> {
        for slot in &mut self.cards {
            if let Some(channel) = slot {
                if let Some(packet) = channel.read(33)? {
                    let channel = slot.take().unwrap();
                    if !packet.is_empty() {
                        return Ok(Some((channel, packet)));
                    }
                }
            }
        }
        Ok(None)
    }
    pub fn stop(&mut self) {
        // A result is the final record, after SIP, IKE and link cleanup.
        let end = now() + 0.35;
        while now() < end && matches!(self.child.try_wait(), Ok(None)) {
            nap(0.015);
        }
        ipc::terminate(&mut self.child, 2.);
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        ipc::terminate(&mut self.child, 0.1);
    }
}

impl Service {
    pub(super) fn tick_worker(&mut self) -> Result<Option<String>> {
        for _ in 0..32 {
            let w = self.ims.worker.as_mut().context("worker-ended")?;
            let Some(packet) = w.control.read(2048)? else {
                break;
            };
            ensure!(!packet.is_empty(), "worker-ended");
            if let Some(bytes) = packet.strip_prefix(b"wifi-aka ") {
                self.return_challenge(bytes)?;
                continue;
            }
            let v: Value = serde_json::from_slice(&packet)?;
            if v["kind"] == "result" {
                return Ok(Some(safe(v["result"].as_str().unwrap_or("")).to_string()));
            }
            if !self.ims.closing
                && !w.finished
                && (self.ims.online.is_some() || v["kind"] == "ready")
            {
                w.deadline = now() + 75.;
            }
            self.ims_message(v)?;
        }
        // A link-down notification may race the worker's commit reply.
        // Let reconcile run the existing Wi-Fi -> LTE transfer in that case.
        ensure!(
            self.access_ready()
                || (self.active_ims(Access::Wifi)
                    && self.have_modem()
                    && self.ims.link != self.ims.bound),
            "state-changed"
        );
        if let Some(t) = self.ims.transfer_at {
            ensure!(boot_time() - t < 22., "handover-failed");
        }
        let w = self.ims.worker.as_mut().context("worker-ended")?;
        ensure!(now() < w.deadline, "worker-timeout");
        if !self.ims.closing && !w.finished {
            if let Some((c, msg)) = w.challenge()? {
                self.accept_challenge(&c, &msg)?;
            }
            if self.ims.online.is_some_and(|t| boot_time() - t >= PROVEN) {
                self.ims.policy.gate(self.ims.access.unwrap()).reset();
            }
        }
        Ok(None)
    }
}

pub(super) fn problem(s: &str) -> bool {
    matches!(
        s,
        "ims-no-id"
            | "ims-no-route"
            | "ims-no-profile"
            | "ims-media-sdp"
            | "ims-number"
            | "ims-state"
            | "ims-invalid"
            | "ims-tones"
            | "ims-step"
            | "ims-not-answered"
            | "ims-flow"
            | "ims-route"
            | "ims-media-socket"
            | "ims-media-user"
            | "ims-worker"
            | "ims-connection"
            | "sip-client"
            | "sip-invalid"
            | "sip-incomplete"
            | "sip-transport"
            | "ims-expiry"
            | "ims-refresh"
            | "ims-expired"
            | "sip-empty"
            | "sip-truncated"
            | "ims-reset"
            | "ims-pipe"
            | "ims-refused"
            | "ims-timeout"
            | "ims-io"
    )
}
pub(super) fn safe(reason: &str) -> &str {
    if problem(reason)
        || wifi::diagnostic(reason)
        || sip::diagnostic(reason)
        || matches!(
            reason,
            "usim-denied"
                | "usim-rejected"
                | "usim-network-auth"
                | "usim-resync"
                | "usim-unsupported"
                | "usim-input"
                | "usim-bad-response"
                | "usim-timeout"
                | "usim-inactive"
                | "usim-unavailable"
                | "state-changed"
                | "start-refused"
                | "response-invalid"
                | "cid-conflict"
                | "invalid-activation"
                | "bind-refused"
                | "worker-ended"
                | "worker-timeout"
                | "handover-failed"
                | "missing-main-link"
                | "mux-in-use"
                | "unexpected-modem"
                | "invalid-link-parameters"
                | "namespace-required"
                | "namespace-busy"
                | "read-links"
                | "create-link"
                | "invalid-mux"
                | "open-mux"
                | "link-local"
                | "read-ipv6"
                | "no-ipv6-prefix"
                | "no-ipv6-tx"
                | "no-ipv6-rx"
                | "route-proxies"
                | "delete-link"
                | "handover-prefix"
                | "handover-address"
                | "handover-proxy"
                | "handover-route"
        )
    {
        reason
    } else {
        "worker-error"
    }
}
pub(super) fn reason(e: &anyhow::Error) -> String {
    if e.is::<Rejected>() {
        return "modem-refused".into();
    }
    if timed_out(e) {
        return "worker-timeout".into();
    }
    safe(&e.to_string()).into()
}
fn identity_header(id: &Subscription) -> Vec<u8> {
    let mut header = vec![id.home.width, id.digits().len() as u8];
    header.extend(id.digits());
    header
}

fn read_header(data: &[u8]) -> Result<(Subscription, u8, &[u8])> {
    let &[width, n, ref rest @ ..] = data else {
        bail!("sip-identity")
    };
    let (digits, message) = rest.split_at_checked(n as usize).context("sip-identity")?;
    let (&kind, payload) = message.split_first().context("invalid-link-parameters")?;
    Ok((Subscription::new(digits, width)?, kind, payload))
}

fn session(control: &Channel) -> Result<String> {
    let sim = Channel::inherit(4)?;
    let ike = Channel::inherit(5)?;
    let hello = control.receive(82, 3.)?;
    let (id, kind, payload) = read_header(&hello)?;
    // Keep an entry point in the physical Wi-Fi namespace before
    // creating the private networks. Its absence must not block LTE.
    let id = std::sync::Arc::new(id);
    let connector = wifi::Connector::new(id.clone()).ok();
    let mut tunnel = None;
    let mut mux = None;
    let (local, peers) = match kind {
        0 => {
            drop(ike);
            let b = Bearer::decode(payload)?;
            link::isolate()?;
            let (guard, local, _) = link::open(&b, None)?;
            mux = Some(guard);
            (local, b.peers)
        }
        1 if (5..=19).contains(&payload.len()) => {
            let ip = Ipv4Addr::from(<[u8; 4]>::try_from(&payload[..4])?);
            let name = std::str::from_utf8(&payload[4..])?;
            ensure!(link::wifi_link()? == (name.to_owned(), ip), "wifi-no-link");
            let t = wifi::Tunnel::connect(name, &id, &ike)?;
            let result = (t.local, t.peers.clone());
            tunnel = Some(t);
            result
        }
        _ => bail!("invalid-link-parameters"),
    };
    let mut access = sip::Route {
        local,
        mux,
        tunnel,
        connector,
    };
    sip::register(&mut access, &peers, &id, &sim, control)
}

pub(crate) fn run_worker() -> Result<()> {
    let control = Channel::inherit(3)?;
    let result = session(&control).unwrap_or_else(|e| reason(&e));
    control.tell(json!({"kind":"result","result":safe(&result)}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn header_preserves_sim_width_and_rejects_partial_identities() -> Result<()> {
        for width in [2, 3] {
            let source = Subscription::new(b"001070000000000", width)?;
            let mut hello = identity_header(&source);
            for size in 0..=hello.len() {
                assert!(read_header(&hello[..size]).is_err());
            }
            hello.extend([1, 5, 6]);
            let (decoded, kind, payload) = read_header(&hello)?;
            assert!(source == decoded);
            assert_eq!(kind, 1);
            assert_eq!(payload, [5, 6]);
            hello[0] = 4;
            assert!(read_header(&hello).is_err());
            hello[0] = width;
            hello[2] = 0xff;
            assert!(read_header(&hello).is_err());
            hello[1] = 255;
            assert!(read_header(&hello).is_err());
        }
        Ok(())
    }

    #[test]
    fn reports_never_relay_free_text() {
        for raw in [
            "sip-401-secret",
            "sip-403 peer",
            "ims-state: number",
            "registered-released-udp-secret",
            "wifi-no-link detail",
            "private",
            "usim-input\n",
        ] {
            assert_eq!(safe(raw), "worker-error");
        }
        for raw in [
            "usim-network-auth",
            "wifi-identity",
            "registered-released-udp-ready",
            "protected-403",
        ] {
            assert_eq!(safe(raw), raw);
        }
    }
}
