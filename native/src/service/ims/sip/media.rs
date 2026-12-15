//! The user audio worker receives one pre-connected RTP socket, no SIM
//! channel, home directory, direct network access or modem device.
use super::*;
use std::{net::UdpSocket, os::unix::process::ExitStatusExt};

const UNIT: &[&str] = &[
    "/usr/bin/systemd-inhibit",
    "--no-ask-password",
    "--what=sleep",
    "--mode=block",
    "--who=phone-ims",
    "--why=Active IMS call",
    "/usr/bin/systemd-run",
    "--quiet",
    "--wait",
    "--pipe",
    "--collect",
    "--service-type=exec",
    "--uid=tablet",
    "--property=ProtectHome=tmpfs",
    "--property=ProtectSystem=strict",
    "--property=PrivateTmp=yes",
    "--property=PrivateDevices=yes",
    "--property=PrivateNetwork=yes",
    "--property=NoNewPrivileges=yes",
    "--property=RestrictAddressFamilies=AF_UNIX",
    "--property=LimitCORE=0",
    "--property=BindReadOnlyPaths=/run/user/1000/pulse/native /run/user/1000/bus",
    "--setenv=HOME=/tmp",
    "--setenv=XDG_CONFIG_HOME=/tmp/phone",
    "--setenv=PULSE_SERVER=unix:/run/user/1000/pulse/native",
    "--setenv=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus",
    "/usr/lib/cellular/out/voice/d211-ims-media",
    "--handoff",
];

#[derive(PartialEq, Eq)]
pub(super) struct Leg {
    pub peer: Ipv6Addr,
    pub port: u16,
    pub codec: String,
    pt: i16,
    octets: i16,
    tones: i16,
    receive: i16,
}
impl Leg {
    pub fn parse(raw: &[u8], local: Ipv6Addr, proxy: Ipv6Addr) -> Result<Self> {
        let cols: Vec<_> = std::str::from_utf8(raw)?.split_ascii_whitespace().collect();
        let [peer, port, codec, pt, octets, tones, rx] = cols.as_slice() else {
            bail!("ims-media-sdp")
        };
        let peer = peer.parse::<Ipv6Addr>()?;
        let port = port.parse::<u16>()?;
        let (pt, octets, tones, receive) = (
            pt.parse::<i16>()?,
            octets.parse::<i16>()?,
            tones.parse::<i16>()?,
            rx.parse::<i16>()?,
        );
        ensure!(
            unicast(peer)
                && peer != local
                && peer != proxy
                && port >= 1024
                && !matches!(port, 5060 | 5061)
                && matches!(*codec, "AMR-WB" | "AMR" | "PCMA" | "PCMU")
                && (0..=127).contains(&pt)
                && matches!(octets, 0 | 1)
                && [tones, receive]
                    .iter()
                    .all(|&t| (-1..=127).contains(&t) && t != pt),
            "ims-media-sdp"
        );
        Ok(Self {
            peer,
            port,
            codec: codec.to_string(),
            pt,
            octets,
            tones,
            receive,
        })
    }
}
fn counts(data: &[u8]) -> Option<[u32; 5]> {
    let mut values = [0; 5];
    let mut fields = std::str::from_utf8(data).ok()?.split(' ');
    for v in &mut values {
        let s = fields.next()?;
        if s.len() > 9 || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *v = s.parse().ok()?;
    }
    fields.next().is_none().then_some(values)
}
#[derive(Default)]
pub(super) struct Media {
    worker: Option<(Child, Channel)>,
    pub stats: [u32; 5],
    pub code: i32,
}
impl Media {
    pub fn start(&mut self, rtp: &UdpSocket, leg: &Leg) -> Result<()> {
        ensure!(
            self.worker.is_none()
                && unicast(leg.peer)
                && rtp.peer_addr()? == (leg.peer, leg.port).into(),
            "ims-media-socket"
        );
        ensure!(
            crate::service::socket::tablet_ids()?.0 == 1000,
            "ims-media-user"
        );
        let (pipe, other) = Channel::pair()?;
        let child = ipc::child_process(UNIT[0])
            .args(&UNIT[1..])
            .current_dir("/")
            .stdin(other.input())
            .spawn()?;
        self.worker = Some((child, pipe));
        let pipe = &self.worker.as_ref().unwrap().1;
        pipe.send_rtp(rtp)?;
        pipe.send(format!("{} {} {} {}", leg.codec, leg.pt, leg.octets, leg.tones).as_bytes())?;
        Ok(())
    }
    pub fn active(&self) -> bool {
        self.worker.is_some()
    }
    pub fn digits(&self, data: &[u8]) -> Result<()> {
        if let Some((_, c)) = &self.worker {
            ensure!(
                (1..=32).contains(&data.len())
                    && data.iter().all(|c| b"0123456789*#ABCD".contains(c)),
                "ims-tones"
            );
            c.send(&[&b"K"[..], data].concat())?;
        }
        Ok(())
    }
    fn collect(&mut self) {
        if let Some((_, pipe)) = &self.worker {
            for _ in 0..16 {
                let Ok(Some(msg)) = pipe.read(128) else { break };
                if msg.is_empty() {
                    break;
                }
                if let Some(values) = counts(&msg) {
                    self.stats = values;
                }
            }
        }
    }
    pub fn check(&mut self) -> Result<()> {
        self.collect();
        if let Some((p, _)) = &mut self.worker {
            if let Some(st) = p.try_wait()? {
                self.code = st.code().unwrap_or_else(|| -st.signal().unwrap_or(1));
                bail!("ims-worker");
            }
        }
        Ok(())
    }
    pub fn stop(&mut self) {
        if let Some((p, pipe)) = &mut self.worker {
            let _ = pipe.send(b"Q");
            let end = now() + 0.65;
            while now() < end && matches!(p.try_wait(), Ok(None)) {
                nap(0.015);
            }
            if matches!(p.try_wait(), Ok(None)) {
                let _ = p.kill();
            }
            if let Ok(status) = p.wait() {
                self.code = status
                    .code()
                    .unwrap_or_else(|| -status.signal().unwrap_or(1));
            }
            self.collect();
            self.worker = None;
        }
    }
}
impl Drop for Media {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_media_worker() {
        for item in [
            "--uid=tablet",
            "--property=PrivateNetwork=yes",
            "--property=RestrictAddressFamilies=AF_UNIX",
            "--property=ProtectHome=tmpfs",
            "--property=PrivateDevices=yes",
        ] {
            assert!(UNIT.contains(&item));
        }
        assert_eq!(UNIT.iter().filter(|s| s.contains("Bind")).count(), 1);
        assert_eq!(UNIT.last(), Some(&"--handoff"));
        assert_eq!(counts(b"1 2 3 4 5"), Some([1, 2, 3, 4, 5]));
        assert!(counts(b"1 2 3 4 5 6").is_none());
    }
    #[test]
    fn reject_bad_media_destinations() {
        let local = "2001:db8::1".parse().unwrap();
        let proxy = "2001:db8::2".parse().unwrap();
        let sample = "2001:db8::3 32000 AMR-WB 99 1 100 101";
        assert!(Leg::parse(sample.as_bytes(), local, proxy).is_ok());
        for (orig, bad) in [
            ("::3", "::1"),
            ("::3", "::2"),
            ("2001:db8::3", "::1"),
            ("32000", "5060"),
            ("AMR-WB", "other"),
            ("100", "99"),
            ("101", "128"),
        ] {
            assert!(Leg::parse(sample.replace(orig, bad).as_bytes(), local, proxy).is_err());
        }
    }
}
