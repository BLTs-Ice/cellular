//! The user audio worker receives one pre-connected RTP socket, no SIM
//! channel, home directory, direct network access or modem device.
use super::*;
use crate::service::voice::ATTEMPTS;
use std::{collections::BTreeMap, net::UdpSocket, os::unix::process::ExitStatusExt};

/// AMR mode sets a peer's SDP restricts each payload type to (RFC 4867, section 8.1).
pub(super) type ModeSets = BTreeMap<i16, String>;

pub(super) fn mode_sets(raw: &[u8]) -> ModeSets {
    let mut sets = ModeSets::new();
    let Some(end) = message::split(raw) else {
        return sets;
    };
    for line in String::from_utf8_lossy(&raw[end + 4..]).lines() {
        let Some((pt, params)) = line.strip_prefix("a=fmtp:").and_then(|l| l.split_once(' '))
        else {
            continue;
        };
        let set = params
            .split(';')
            .find_map(|p| p.trim().strip_prefix("mode-set="));
        if let (Ok(pt), Some(set)) = (pt.parse::<i16>(), set) {
            if set.len() <= 17
                && set
                    .split(',')
                    .all(|m| matches!(m.as_bytes(), [b'0'..=b'8']))
            {
                sets.insert(pt, set.to_owned());
            }
        }
    }
    sets
}

/// An answer must repeat the mode set the offer gave its payload type. Without
/// it the answer claims every mode, and the network ends the call as soon as it
/// is answered.
pub(super) fn restrict(reply: &[u8], sets: &ModeSets) -> Vec<u8> {
    restricted(reply, sets).unwrap_or_else(|| reply.to_vec())
}

fn restricted(reply: &[u8], sets: &ModeSets) -> Option<Vec<u8>> {
    let end = message::split(reply)?;
    let head = std::str::from_utf8(&reply[..end]).ok()?;
    let body = std::str::from_utf8(&reply[end + 4..]).ok()?;
    let pt = body
        .lines()
        .find_map(|l| l.strip_prefix("m=audio "))?
        .split(' ')
        .nth(2)?
        .parse::<i16>()
        .ok()?;
    let set = sets.get(&pt)?;
    let (map, fmtp) = (format!("a=rtpmap:{pt} AMR"), format!("a=fmtp:{pt} "));
    if !body.lines().any(|l| l.starts_with(&map)) || body.contains("mode-set=") {
        return None;
    }
    let listed = body.lines().any(|l| l.starts_with(&fmtp));
    let mut sdp = String::new();
    for line in body.split_inclusive("\r\n") {
        let text = line.trim_end();
        if listed && text.starts_with(&fmtp) {
            sdp += &format!("{text};mode-set={set}\r\n");
            continue;
        }
        sdp += line;
        if !listed && text.starts_with(&map) {
            sdp += &format!("{fmtp}mode-set={set}\r\n");
        }
    }
    let mut out = String::new();
    let mut sized = false;
    for line in head.split("\r\n") {
        let length = line
            .get(..15)
            .is_some_and(|k| k.eq_ignore_ascii_case("content-length:"));
        if length {
            out += &format!("Content-Length: {}", sdp.len());
            sized = true;
        } else {
            out += line;
        }
        out += "\r\n";
    }
    sized.then(|| format!("{out}\r\n{sdp}").into_bytes())
}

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
    "/usr/lib/cellular/out/voice/cellular-ims-media",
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
    mode: i16,
}
impl Leg {
    /// Keeps the encoder inside the peer's mode set: the usual mode when it is
    /// allowed, otherwise the nearest one below it, otherwise the lowest.
    pub fn limit(mut self, sets: &ModeSets) -> Self {
        let usual = if self.codec == "AMR-WB" { 2 } else { 7 };
        let top = if self.codec == "AMR-WB" { 8 } else { 7 };
        if let (true, Some(set)) = (self.codec.starts_with("AMR"), sets.get(&self.pt)) {
            let modes: Vec<i16> = set
                .split(',')
                .filter_map(|m| m.parse().ok())
                .filter(|m| *m <= top)
                .collect();
            let below = modes.iter().filter(|m| **m <= usual).max();
            self.mode = below.or(modes.iter().min()).copied().unwrap_or(-1);
        }
        self
    }
    fn config(&self, talk: bool) -> String {
        let (codec, talk) = (&self.codec, i32::from(talk));
        let (pt, octets, tones, mode) = (self.pt, self.octets, self.tones, self.mode);
        format!("{codec} {pt} {octets} {tones} {mode} {talk}")
    }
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
            mode: -1,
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
    talking: bool,
    failures: u8,
    again: Option<f64>,
    pub stats: [u32; 5],
    pub code: i32,
}
impl Media {
    /// The helper sends silence until it is told to talk.
    pub fn start(&mut self, rtp: &UdpSocket, leg: &Leg, talk: bool) -> Result<()> {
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
        pipe.send(leg.config(talk).as_bytes())?;
        self.talking = talk;
        Ok(())
    }
    /// A helper that has just ended gets its successor from `check`.
    pub fn talk(&mut self) {
        if let (false, Some((_, pipe))) = (self.talking, &self.worker) {
            self.talking = pipe.send(b"T").is_ok();
        }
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
    /// The helper ends when it loses the sound devices. That costs the sound,
    /// not the call, as with the calls over 2G and 3G. True once it is time to
    /// start it again: a sound server that restarts needs a moment.
    pub fn check(&mut self) -> Result<bool> {
        self.collect();
        if let Some((p, _)) = &mut self.worker {
            if let Some(st) = p.try_wait()? {
                self.code = st.code().unwrap_or_else(|| -st.signal().unwrap_or(1));
                self.worker = None;
                self.failures += 1;
                self.again = (self.failures < ATTEMPTS).then(|| now() + 1.);
            }
        }
        Ok(self.again.take_if(|t| now() >= *t).is_some())
    }
    pub fn stop(&mut self) {
        self.again = None;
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
    fn lost_sound_is_opened_again_but_not_forever() {
        pace::set(100.);
        let mut media = Media::default();
        let fail = |media: &mut Media| {
            let (pipe, other) = Channel::pair().unwrap();
            let child = ipc::child_process("/usr/bin/false")
                .stdin(other.input())
                .spawn();
            media.worker = Some((child.unwrap(), pipe));
            while media.active() {
                assert!(!media.check().unwrap());
            }
            assert_eq!(media.code, 1);
        };
        for again in [true, true, false] {
            fail(&mut media);
            nap(1.1);
            assert_eq!(media.check().unwrap(), again);
            assert!(!media.check().unwrap());
        }
        // The call has ended in the meantime.
        let mut media = Media::default();
        fail(&mut media);
        media.stop();
        nap(1.1);
        assert!(!media.check().unwrap());
    }
    #[test]
    fn nobody_hears_the_microphone_before_the_answer() {
        // The real helper, with a tone in place of the microphone.
        let socket = || UdpSocket::bind("[::1]:0").unwrap();
        let (network, phone) = (socket(), socket());
        phone.connect(network.local_addr().unwrap()).unwrap();
        network.connect(phone.local_addr().unwrap()).unwrap();
        network
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (pipe, other) = Channel::pair().unwrap();
        let helper = concat!(env!("CARGO_MANIFEST_DIR"), "/out/voice/cellular-ims-media");
        let mut helper = ipc::child_process(helper);
        helper.args(["--loopback", "3"]).stdin(other.input());
        let mut child = ipc::spawn(&mut helper, &[phone.as_raw_fd()]).unwrap();
        let leg = Leg::parse(
            b"2001:db8::3 32000 PCMU 0 0 -1 -1",
            "2001:db8::1".parse().unwrap(),
            "2001:db8::2".parse().unwrap(),
        );
        pipe.send(leg.unwrap().config(false).as_bytes()).unwrap();
        let loud = || {
            let mut packet = [0; 200];
            let n = network.recv(&mut packet).unwrap();
            assert_eq!(n, 172);
            packet[12..n].iter().any(|b| *b != 0xff)
        };
        assert!((0..60).all(|_| !loud()));
        pipe.send(b"T").unwrap();
        assert!((0..60).any(|_| loud()));
        assert!((0..10).all(|_| loud()));
        pipe.send(b"Q").unwrap();
        assert!(child.wait().unwrap().success());
        let mut last = [0; 5];
        while let Ok(Some(report)) = pipe.read(128) {
            let Some(counts) = counts(&report) else { break };
            last = counts;
        }
        // Sent all the time, but the microphone counts from the answer on.
        assert!(
            last[0] > 60 && last[2] > 0 && last[2] < last[0] - 50,
            "{last:?}"
        );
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
    #[test]
    fn answer_repeats_the_offered_mode_set() {
        let offer = b"INVITE sip:a SIP/2.0\r\nContent-Length: 0\r\n\r\nm=audio 4000 RTP/AVP 104 110 102\r\n\
a=fmtp:104 mode-set=0,1,2;mode-change-capability=2\r\n\
a=fmtp:110 octet-align=1;mode-set=0,1,2;mode-change-capability=2\r\n\
a=fmtp:102 mode-change-capability=2\r\na=fmtp:108 mode-set=0,9\r\n";
        let sets = mode_sets(offer);
        assert_eq!(sets.len(), 2);
        assert_eq!(sets[&110], "0,1,2");
        let body = "m=audio 50004 RTP/AVP 110 105\r\na=rtpmap:110 AMR-WB/16000/1\r\n\
a=fmtp:110 octet-align=1\r\na=rtpmap:105 telephone-event/16000\r\na=fmtp:105 0-15\r\n";
        let reply = format!(
            "SIP/2.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let out = restrict(reply.as_bytes(), &sets);
        let text = std::str::from_utf8(&out).unwrap();
        assert!(text.contains("a=fmtp:110 octet-align=1;mode-set=0,1,2\r\n"));
        assert!(text.contains("a=fmtp:105 0-15\r\n"));
        assert!(Message::parse(&out).is_ok());
        assert_eq!(restrict(&out, &sets), out);
        let plain = reply
            .replace("110", "104")
            .replace("a=fmtp:104 octet-align=1\r\n", "");
        let plain = plain.replace(
            &format!("Length: {}", body.len()),
            &format!("Length: {}", body.len() - 26),
        );
        let out = restrict(plain.as_bytes(), &sets);
        let text = std::str::from_utf8(&out).unwrap();
        assert!(text.contains("AMR-WB/16000/1\r\na=fmtp:104 mode-set=0,1,2\r\na=rtpmap:105"));
        assert!(Message::parse(&out).is_ok());
        assert_eq!(
            restrict(reply.as_bytes(), &ModeSets::new()),
            reply.as_bytes()
        );
        let error = b"SIP/2.0 486 Busy Here\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(restrict(error, &sets), error);
    }
    #[test]
    fn encoder_mode_stays_inside_the_mode_set() {
        let local = "2001:db8::1".parse().unwrap();
        let proxy = "2001:db8::2".parse().unwrap();
        let leg = |codec: &str, set: &str| {
            let raw = format!("2001:db8::3 32000 {codec} 99 1 100 101");
            let sets = ModeSets::from([(99, set.to_owned())]);
            Leg::parse(raw.as_bytes(), local, proxy)
                .unwrap()
                .limit(&sets)
                .mode
        };
        assert_eq!(leg("AMR-WB", "0,1,2"), 2);
        assert_eq!(leg("AMR-WB", "0,1"), 1);
        assert_eq!(leg("AMR-WB", "4,8"), 4);
        assert_eq!(leg("AMR", "0,2,4,7"), 7);
        assert_eq!(leg("AMR", "0,2,4"), 4);
        assert_eq!(leg("PCMA", "0,1"), -1);
        let none = ModeSets::new();
        let raw = b"2001:db8::3 32000 AMR-WB 99 1 100 101";
        assert_eq!(Leg::parse(raw, local, proxy).unwrap().limit(&none).mode, -1);
    }
}
