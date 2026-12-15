use super::*;

pub(super) struct Worker {
    child: Child,
    pub control: Channel,
    cards: [Option<Channel>; 2],
    pub deadline: f64,
    pub finished: bool,
}
impl Worker {
    pub fn start(
        id: [u8; 15],
        pdn: Option<Bearer>,
        wifi: Option<&(String, Ipv4Addr)>,
    ) -> Result<Self> {
        let (control, remote) = Channel::pair()?;
        let (card, sim) = Channel::pair()?;
        let (ike, eap) = Channel::pair()?;
        let mut hello = id.to_vec();
        match (pdn, wifi) {
            (Some(b), None) => {
                hello.push(0);
                hello.extend(b.encode());
            }
            (None, Some((name, ip))) => {
                hello.push(1);
                hello.extend(ip.octets());
                hello.extend(name.as_bytes());
            }
            _ => bail!("invalid-link-parameters"),
        }
        control.send(&hello)?;
        let mut cmd = ipc::child_process("/usr/lib/cellular/cellulard");
        let child = ipc::spawn(
            cmd.arg("--ims"),
            &[remote.as_raw_fd(), sim.as_raw_fd(), eap.as_raw_fd()],
        )?;
        Ok(Self {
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
        ensure!(self.access_ready(), "state-changed");
        if let Some(t) = self.ims.transfer_at {
            ensure!(boot_time() - t < 22., "handover-failed");
        }
        let w = self.ims.worker.as_mut().context("worker-ended")?;
        ensure!(now() < w.deadline, "worker-timeout");
        if !self.ims.closing && !w.finished {
            if let Some((c, msg)) = w.challenge()? {
                self.accept_challenge(&c, &msg)?;
            }
            if self.ims.online.is_some_and(|t| boot_time() - t >= 120.) {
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
            | "sip-empty"
            | "sip-truncated"
            | "ims-reset"
            | "ims-pipe"
            | "ims-refused"
            | "ims-timeout"
            | "ims-io"
    )
}
fn safe(reason: &str) -> &str {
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
fn session(control: &Channel) -> Result<String> {
    let sim = Channel::inherit(4)?;
    let ike = Channel::inherit(5)?;
    let hello = control.receive(80, 3.)?;
    ensure!(
        hello.len() >= 16
            && hello.starts_with(b"28603")
            && hello[..15].iter().all(u8::is_ascii_digit),
        "sip-identity"
    );
    let id = <&[u8; 15]>::try_from(&hello[..15])?;
    let mut tunnel = None;
    let mut mux = None;
    let (local, peers) = match hello[15] {
        0 => {
            drop(ike);
            let b = Bearer::decode(&hello[16..])?;
            link::isolate()?;
            let (guard, local, _) = link::open(&b, None)?;
            mux = Some(guard);
            (local, b.peers)
        }
        1 if (21..=35).contains(&hello.len()) => {
            let ip = Ipv4Addr::from(<[u8; 4]>::try_from(&hello[16..20])?);
            let name = std::str::from_utf8(&hello[20..])?;
            ensure!(link::wifi_link()? == (name.to_owned(), ip), "wifi-no-link");
            let t = wifi::Tunnel::connect(name, id, &ike)?;
            let result = (t.local, t.peers.clone());
            tunnel = Some(t);
            result
        }
        _ => bail!("invalid-link-parameters"),
    };
    let mut access = sip::Route { local, mux, tunnel };
    sip::register(&mut access, &peers, id, &sim, control)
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
