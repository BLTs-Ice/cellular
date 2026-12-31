//! Per-dialog state. A successful outbound INVITE response or an explicit
//! local answer is required before handing any media to the audio helper.
use super::*;
use media::{Leg, Media};
use std::net::UdpSocket;
#[cfg(test)]
mod registrar;
mod returning;

#[repr(i32)]
#[derive(PartialEq, Eq, Clone, Copy)]
enum Op {
    Dial = 1,
    Receive,
    Answer,
    Hangup,
    Timeout,
    Tone,
    Subscribe = 8,
    Refresh,
}
enum Action {
    Send(Vec<u8>),
    Reply(Vec<u8>),
    State(&'static str),
    Deadline(u32),
    /// What the network plays before the answer, to listen to.
    Listen(Leg),
    Audio(Leg),
    StopAudio,
    Digit(Vec<u8>),
    Deleted,
}
/// The network ends a call that nobody refreshes (RFC 4028). This is about
/// the calls where we have promised to do it.
struct Session {
    seconds: u32,
    end: f64,
    due: f64,
}
#[derive(Default)]
struct Dialog {
    direction: &'static str,
    number: String,
    id: String,
    state: &'static str,
    code: u16,
    accepted: bool,
    answered: bool,
    modes: media::ModeSets,
    session: Option<Session>,
}
impl Dialog {
    fn refresh_due(&self, t: f64) -> bool {
        let due = |s: &Session| (s.due..s.end).contains(&t);
        self.answered && self.session.as_ref().is_some_and(due)
    }
    /// An answer to an INVITE or UPDATE settles who refreshes the call, and
    /// how often. If it does not say, everything stays as it was.
    fn settle(&mut self, answer: &Message, sent: bool) {
        let get = |name| answer.one(name).unwrap_or("");
        if !matches!(answer.status(), Some(200..=299))
            || !(get("cseq").ends_with(" INVITE") || get("cseq").ends_with(" UPDATE"))
            || get("call-id") != self.id
        {
            return;
        }
        let Some((seconds, server)) = answer.session() else {
            return;
        };
        let t = now();
        self.session = (sent == server).then(|| Session {
            seconds,
            end: t + f64::from(seconds),
            due: t + f64::from(seconds) / 2.,
        });
    }
    fn actions(&mut self, c: &mut Client, op: Op, data: &[u8]) -> Result<Vec<Action>> {
        let mut received = None;
        match op {
            Op::Dial => {
                ensure!(super::super::control::subscriber_number(data), "ims-number");
                self.number = std::str::from_utf8(data)?.to_owned();
                self.direction = "outgoing";
            }
            Op::Answer => {
                ensure!(
                    self.direction == "incoming" && self.state == "incoming",
                    "ims-state"
                );
                self.accepted = true;
            }
            Op::Receive => {
                let msg = Message::parse(data)?;
                let id = msg.one("call-id")?;
                let seq = msg.one("cseq")?;
                if let Some(code) = msg.status() {
                    if seq.ends_with(" INVITE") && self.id == id {
                        self.code = code;
                    }
                    self.settle(&msg, false);
                } else {
                    let words: Vec<_> = msg.start.split(' ').collect();
                    ensure!(
                        matches!(words.as_slice(),[method,target,"SIP/2.0"] if !method.is_empty()
                        && method.bytes().all(|b|b.is_ascii_uppercase()) && !target.is_empty()
                        && target.bytes().all(|b|b>32)),
                        "ims-invalid"
                    );
                }
                if data.windows(8).any(|w| w == b"m=audio ") {
                    self.modes = media::mode_sets(data);
                }
                received = Some(msg);
            }
            Op::Tone => ensure!(
                (1..=32).contains(&data.len())
                    && data.iter().all(|b| b"0123456789*#ABCD".contains(b)),
                "ims-tones"
            ),
            _ => {}
        }
        let mut actions = Vec::new();
        let text = match (op, &mut self.session) {
            (Op::Dial, _) => self.number.clone(),
            (Op::Refresh, Some(s)) => {
                // The answer says when the next one is due. If there is none,
                // half of the time left is enough for another try.
                let t = now();
                s.due = t + ((s.end - t) / 2.).max(30.);
                s.seconds.to_string()
            }
            _ => String::new(),
        };
        let data = if text.is_empty() {
            data
        } else {
            text.as_bytes()
        };
        for n in 0..c.step(op as i32, data)? {
            let bytes = c.action(n)?;
            let arg = &bytes[1..];
            let operation = match bytes[0] {
                b'S' => {
                    if arg.starts_with(b"INVITE ") {
                        ensure!(
                            self.direction == "outgoing"
                                && !self.number.is_empty()
                                && arg
                                    .starts_with(format!("INVITE sip:{}@", self.number).as_bytes()),
                            "ims-number"
                        );
                        self.id = Message::parse(arg)?.one("call-id")?.to_owned();
                    }
                    Action::Send(arg.to_vec())
                }
                b'R' => {
                    let reply = media::restrict(arg, &self.modes);
                    if let Ok(reply) = Message::parse(&reply) {
                        self.settle(&reply, true);
                    }
                    Action::Reply(reply)
                }
                b'E' => {
                    let state = match arg {
                        b"dialing" => "dialing",
                        b"ringing" => "alerting",
                        b"incoming" => "incoming",
                        b"active" => "active",
                        b"terminated" => "ended",
                        _ => bail!("ims-state"),
                    };
                    if state == "incoming" && self.direction.is_empty() {
                        self.direction = "incoming";
                        let caller = c.action(-1)?;
                        let raw = std::str::from_utf8(&caller[1..]).unwrap_or("");
                        let d = raw.strip_prefix('+').unwrap_or(raw);
                        if (3..=20).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit()) {
                            self.number = raw.to_string();
                        }
                        self.id = received
                            .as_ref()
                            .context("ims-state")?
                            .one("call-id")?
                            .to_owned();
                    }
                    if state == "active" {
                        self.answered = match self.direction {
                            "incoming" => self.accepted,
                            "outgoing" => (200..300).contains(&self.code),
                            _ => false,
                        };
                    } else if state == "ended" {
                        self.answered = false;
                    }
                    self.state = state;
                    Action::State(state)
                }
                b'M' => {
                    let leg = Leg::parse(arg, c.local, c.peer).context("ims-media-sdp")?;
                    Action::Audio(leg.limit(&self.modes))
                }
                b'L' => match Leg::parse(arg, c.local, c.peer) {
                    Ok(leg) if self.direction == "outgoing" && !self.answered => {
                        Action::Listen(leg.limit(&self.modes))
                    }
                    _ => continue,
                },
                b'T' => Action::Deadline(std::str::from_utf8(arg)?.parse::<u32>()?.clamp(1, 95)),
                b'F' => Action::StopAudio,
                b'K' => Action::Digit(arg.to_vec()),
                b'D' => Action::Deleted,
                b'-' => continue,
                _ => bail!("ims-media-sdp"),
            };
            actions.push(operation);
        }
        ensure!(
            self.answered || !actions.iter().any(|a| matches!(a, Action::Audio(_))),
            "ims-not-answered"
        );
        Ok(actions)
    }
}
/// A request to renew the registration, and until when to wait for an
/// answer. The time asleep does not count, nobody could read it then.
struct Renewal {
    request: Message,
    sent: f64,
    end: f64,
}
impl Renewal {
    fn new(request: Message) -> Self {
        Self {
            request,
            sent: boot_time(),
            end: now() + 10.,
        }
    }
    fn overdue(&self) -> bool {
        now() >= self.end
    }
}
fn renew_after(seconds: u32) -> Result<f64> {
    ensure!((60..=864000).contains(&seconds), "ims-expiry");
    Ok(f64::from((seconds / 2).min(1800)))
}
/// What the network has granted. Its time began with the request at the
/// latest, the answer may have waited for the phone to wake up.
pub(super) struct Grant {
    seconds: u32,
    sent: f64,
    renew: f64,
    end: f64,
}
impl Grant {
    pub fn new(sent: f64, seconds: u32) -> Result<Self> {
        Ok(Self {
            seconds,
            sent,
            renew: sent + renew_after(seconds)?,
            end: sent + f64::from(seconds),
        })
    }
}
fn rtp(local: Ipv6Addr) -> Result<UdpSocket> {
    Ok(flow::bound(local, RTP_PORT, socket2::Type::DGRAM)?.into())
}
#[derive(Default)]
struct Current {
    dialog: Dialog,
    media: Media,
    leg: Option<Leg>,
    rtp: Option<UdpSocket>,
    reply: Option<flow::Source>,
    timer: f64,
    deadline: f64,
    started: bool,
    done: bool,
    hanging: bool,
    /// The other phone has begun to ring.
    rang: bool,
    /// The network says that it plays something before the answer (RFC 5009).
    inband: bool,
    ring: bool,
    returning: Option<returning::Attempt>,
}
impl Current {
    /// Whether the caller needs a ringing tone made on this phone (TS 24.628,
    /// section 4.7.2.1). What comes from the network always goes first.
    fn rings(&self) -> bool {
        let received = self.media.stats[1];
        let over = self.dialog.answered || self.hanging;
        self.rang && !self.inband && received == 0 && !over
    }
}
struct Live<'a> {
    c: &'a mut Client,
    flow: &'a mut Flow,
    route: &'a mut Route,
    control: &'a Channel,
    call: Current,
    grant: Grant,
    renewal: Option<Renewal>,
    access_changed: bool,
    /// Not before this another try to renew.
    retry: f64,
    /// When the last closed connection was followed by a renewal.
    checked: f64,
    result: &'static str,
}
/// A connection that the network closes sooner has not been idle.
const IDLE: f64 = 60.;
impl Live<'_> {
    fn status(&self) -> Result<()> {
        let call = &self.call;
        let [tx, rx, mic, ear, lost] = call.media.stats;
        self.control.tell(json!({"kind":"progress","result":self.result,
            "codec":call.leg.as_ref().map_or("",|l|l.codec.as_str()),"response":call.dialog.code,
            "tx":tx,"rx":rx,"mic":mic,"ear":ear,"lost":lost,"exit":call.media.code,"reverse":self.flow.closures,"ring":call.ring}))
    }
    fn event(&self, state: &str) -> Result<()> {
        let d = &self.call.dialog;
        if d.direction.is_empty() {
            return Ok(());
        }
        self.control
            .tell(json!({"kind":"call","state":state,"direction":d.direction,"number":d.number}))
    }
    /// The microphone is heard only in a call that has been answered.
    fn audio(&mut self, leg: Leg) -> Result<()> {
        let call = &mut self.call;
        let talk = call.dialog.answered;
        if talk {
            self.result = "media";
        }
        if call.media.active() && call.leg.as_ref() == Some(&leg) {
            return Ok(());
        }
        call.media.stop();
        if self.route.mux.is_some() {
            link::batch(&format!(
                "route replace {}/128 dev {} src {}\n",
                leg.peer,
                link::DEV,
                self.c.local
            ))
            .context("ims-route")?;
        }
        let sock = call.rtp.as_ref().context("ims-media-socket")?;
        sock.connect((leg.peer, leg.port))?;
        call.media.start(sock, &leg, talk)?;
        call.leg = Some(leg);
        Ok(())
    }
    fn perform(&mut self, op: Op, bytes: &[u8]) -> Result<()> {
        let actions = self.call.dialog.actions(self.c, op, bytes)?;
        if op == Op::Dial {
            self.call.started = true;
            self.call.deadline = now() + 75.;
            self.result = "dialing";
            self.event("dialing")?;
        }
        let changed = !actions.is_empty() || op != Op::Receive;
        for a in actions {
            match a {
                Action::Send(msg) => self.flow.send(&msg)?,
                Action::Reply(msg) => self.flow.respond(
                    &msg,
                    if op == Op::Receive {
                        self.flow.source
                    } else {
                        self.call.reply
                    },
                )?,
                Action::Deadline(t) => self.call.timer = now() + f64::from(t),
                Action::Audio(l) => {
                    let call = &self.call;
                    ensure!(call.dialog.answered && !call.hanging, "ims-not-answered");
                    self.audio(l)?;
                }
                // The call goes on if there is nothing to hear yet.
                Action::Listen(l) if !self.call.hanging => drop(self.audio(l)),
                Action::Listen(_) => {}
                Action::StopAudio => self.call.media.stop(),
                Action::Digit(v) => self.call.media.digits(&v)?,
                Action::State(s) => {
                    match s {
                        "active" => {
                            self.call.timer = 0.;
                            self.call.deadline = 0.;
                        }
                        "incoming" => {
                            self.call.started = true;
                            self.call.deadline = now() + 75.;
                            self.result = s;
                        }
                        "alerting" => self.result = s,
                        "ended" => self.call.media.stop(),
                        _ => {}
                    }
                    self.event(s)?;
                }
                Action::Deleted => self.call.done = true,
            }
        }
        if changed {
            self.status()?;
        }
        Ok(())
    }
    fn hangup(&mut self) -> Result<()> {
        if self.call.hanging {
            return Ok(());
        }
        self.call.hanging = true;
        self.call.media.stop();
        if self.call.started && !self.call.done {
            self.event("ending")?;
            self.perform(Op::Hangup, b"")?;
        }
        self.call.deadline = now() + 11.;
        Ok(())
    }
    fn change_access(&mut self, pani: Option<&str>) -> Result<()> {
        self.c.set_pani(pani)?;
        // IR.51 section 2.2.1. A reply to a renewal already in flight
        // belongs to the previous bearer. It must not cancel this update.
        self.access_changed = true;
        Ok(())
    }
    fn handover(&mut self, raw: &[u8]) -> Result<()> {
        ensure!(
            self.route.tunnel.is_some()
                && self.route.mux.is_none()
                && self.call.dialog.answered
                && !self.call.hanging
                && !self.call.done,
            "ims-state"
        );
        let bearer = Bearer::decode(raw)?;
        let leg = link::Existing {
            local: self.c.local,
            proxy: self.c.peer,
            media: self.call.leg.as_ref().map(|l| l.peer),
        };
        let (guard, _, mode) = link::open(&bearer, Some(leg))?;
        self.route.mux = Some(guard);
        // Clear the AP immediately. The owner looks up the serving cell
        // after the media route is up, without delaying the switch.
        self.c.set_pani(None)?;
        self.control
            .tell(json!({"kind":"handover","result":mode}))?;
        self.route.tunnel = None;
        Ok(())
    }
    fn control(&mut self) -> Result<bool> {
        let Some(mut b) = self.control.read(128)? else {
            return Ok(true);
        };
        if b.starts_with(b"wifi-") {
            let result = self.wifi_command(&b);
            b.fill(0);
            result?;
            return Ok(true);
        }
        match b.as_slice() {
            b"" | b"close" => {
                self.hangup()?;
                return Ok(false);
            }
            b"pause" => self.route.tunnel.as_mut().context("ims-state")?.pause(),
            b"answer" if self.call.dialog.state == "incoming" => self.perform(Op::Answer, b"")?,
            b"hang-up" if self.call.started => self.hangup()?,
            v if v.starts_with(b"eps ") => self.handover(&v[4..])?,
            v if v.starts_with(b"lte-pani ") && self.route.mux.is_some() => {
                let value = std::str::from_utf8(&v[9..])?;
                self.change_access((!value.is_empty()).then_some(value))?;
            }
            v if !self.call.started && v.starts_with(b"dial ") => {
                self.perform(Op::Dial, &v[5..])?
            }
            v if self.call.dialog.answered && v.starts_with(b"dtmf ") => {
                self.perform(Op::Tone, &v[5..])?
            }
            _ => {}
        }
        Ok(true)
    }
    fn incoming(&mut self, packet: &[u8]) -> Result<()> {
        let msg = Message::parse(packet)?;
        if let Some(Renewal { request, sent, .. }) = &self.renewal {
            if let Some(code) = msg.matches(request)? {
                if code < 200 {
                    return Ok(());
                }
                let result = if code == 200 {
                    Grant::new(*sent, msg.lifetime(request)?)
                } else {
                    Err(anyhow::anyhow!("ims-refresh"))
                };
                self.renewal = None;
                return match result {
                    Ok(grant) => {
                        self.grant = grant;
                        self.retry = 0.;
                        self.report("renewed")
                    }
                    // The registration from before is still there.
                    Err(_) if self.call.started => Ok(()),
                    Err(e) => Err(e),
                };
            }
        }
        if msg.status().is_none()
            && ((msg.start.starts_with("INVITE ") && !self.call.started)
                || msg.one("call-id")? == self.call.dialog.id)
        {
            self.call.reply = self.flow.source;
        }
        if msg.one("call-id").is_ok_and(|id| id == self.call.dialog.id) {
            self.call.rang |= msg.status() == Some(180);
            if let Ok(v) = msg.one("p-early-media") {
                self.call.inband = v.contains("sendrecv") || v.contains("sendonly");
            }
        }
        self.perform(Op::Receive, packet)
    }
    fn report(&self, kind: &str) -> Result<()> {
        let mut report = json!({"kind":kind,"seconds":self.grant.seconds});
        if kind == "ready" {
            // The service selects the call path. Keep the identity in this worker.
            report["region"] = json!(self.c.region);
        }
        self.control.tell(report)
    }
    /// The network ends a call whose registration has run out (TS 24.229,
    /// 5.4.5.1.2A). So a call does not put off a renewal, and it goes on if
    /// there is no answer.
    fn stay_registered(&mut self) -> Result<()> {
        let t = boot_time();
        if let Some(renewal) = &self.renewal {
            if !renewal.overdue() {
                return Ok(());
            }
        }
        if !self.call.started {
            // It ran out while the phone was asleep. Nothing is left to renew.
            ensure!(t < self.grant.end, "ims-expired");
            ensure!(self.renewal.is_none(), "ims-refresh");
        }
        if self.access_changed || t >= self.grant.renew.max(self.retry) {
            let data = self.c.renew()?;
            self.renewal = Some(Renewal::new(Message::parse(&data)?));
            self.access_changed = false;
            self.retry = t + ((self.grant.end - t) / 2.).max(60.);
            let sent = self.flow.send(&data);
            if !self.call.started {
                sent?;
            }
        }
        Ok(())
    }
    /// The network closes a connection that has been idle for long, but also
    /// one that it no longer knows. A renewal at once, over a new one, tells
    /// whether the phone is still registered. Some networks hang up after
    /// each answer. One such renewal is enough for them.
    fn hung_up(&mut self) -> Result<()> {
        let t = boot_time();
        let unanswered = self.renewal.take().is_some();
        if !unanswered && t - self.grant.sent < IDLE && self.checked.is_finite() {
            return Ok(());
        }
        if t - self.checked >= IDLE {
            self.checked = t;
            (self.grant.renew, self.retry) = (t, 0.);
        } else {
            ensure!(self.call.started, "sip-empty");
        }
        Ok(())
    }
    fn run(&mut self) -> Result<()> {
        self.perform(Op::Subscribe, b"")?;
        self.report("ready")?;
        let mut report = boot_time() + 1.;
        while self.control()? {
            self.poll_wifi()?;
            if let Some(t) = &mut self.route.tunnel {
                t.monitor()?;
            }
            if self.call.done {
                self.call = Current::default();
                // What got no answer during the call is tried again at once.
                self.renewal.take_if(|r| r.overdue());
                self.retry = 0.;
                self.c.reset()?;
                self.call.rtp = Some(rtp(self.c.local)?);
                self.result = "waiting";
                self.status()?;
                self.report("ready")?;
                continue;
            }
            if self.call.timer > 0. && now() >= self.call.timer {
                self.call.timer = 0.;
                self.perform(Op::Timeout, b"")?;
                continue;
            }
            if self.call.started && self.call.deadline > 0. && now() >= self.call.deadline {
                if self.call.hanging {
                    break;
                }
                if !self.call.dialog.answered {
                    self.hangup()?;
                    continue;
                }
            }
            if self.call.media.check()? {
                let leg = self.call.leg.take().context("ims-state")?;
                self.audio(leg)?;
            }
            if self.call.dialog.answered {
                self.call.media.talk();
            }
            let ring = self.call.rings();
            if ring != self.call.ring {
                self.call.ring = ring;
                self.status()?;
            }
            self.stay_registered()?;
            if self.call.dialog.refresh_due(now()) {
                self.perform(Op::Refresh, b"")?;
            }
            let t = boot_time();
            if t >= report {
                self.status()?;
                report = t + if self.call.started { 2. } else { 20. };
            }
            let end = now() + if self.call.started { 0.18 } else { 3. };
            if let Some(msg) = self.flow.receive(end, Some(self.control.as_raw_fd()))? {
                self.incoming(&msg)?;
            }
            if self.flow.hung_up() {
                self.hung_up()?;
            }
        }
        Ok(())
    }
}
pub(super) fn serve(
    c: &mut Client,
    flow: &mut Flow,
    route: &mut Route,
    control: &Channel,
    reply: &Message,
    grant: Grant,
) -> Result<()> {
    flow.listen(c)?;
    let fallback = format!("<sip:[{}]:{};lr>", c.peer, c.port(0)?);
    c.profile(reply.profile(Some(&fallback))?)?;
    let call = Current {
        rtp: Some(rtp(c.local)?),
        ..Current::default()
    };
    let mut live = Live {
        c,
        flow,
        route,
        control,
        call,
        grant,
        renewal: None,
        access_changed: false,
        retry: 0.,
        checked: f64::NEG_INFINITY,
        result: "waiting",
    };
    let result = live.run();
    if result.is_err() {
        let _ = live.hangup();
    }
    live.call.media.stop();
    if live.call.started {
        let _ = live.event("ended");
    }
    let _ = live.status();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(super) fn client(ip: &str) -> Client {
        client_with_pani(ip, None)
    }
    fn client_with_pani(ip: &str, pani: Option<&str>) -> Client {
        let mut c = Client::new(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            ip.parse().unwrap(),
            "2001:db8::41".parse().unwrap(),
            &Subscription::new(b"001070000000000", 2).unwrap(),
            pani,
        )
        .unwrap();
        c.initial().unwrap();
        let challenge = Message::parse(super::super::tests::challenge().as_bytes())
            .unwrap()
            .challenge(&mut c)
            .unwrap();
        c.setup(&challenge, &[0; 41]).unwrap();
        c.transport(true).unwrap();
        c.register(false).unwrap();
        c.profile([
            "sip:+12025550123@test.invalid;user=phone".into(),
            "tel:+12025550123".into(),
            "<sip:proxy.test;lr>".into(),
        ])
        .unwrap();
        c
    }
    pub(super) fn packet(actions: &[Action], prefix: &[u8]) -> Vec<u8> {
        actions
            .iter()
            .find_map(|a| match a {
                Action::Send(b) | Action::Reply(b) if b.starts_with(prefix) => Some(b.clone()),
                _ => None,
            })
            .expect("expected SIP packet")
    }
    fn has_media(a: &[Action]) -> bool {
        a.iter().any(|v| matches!(v, Action::Audio(_)))
    }
    #[test]
    fn two_offline_endpoints_no_audio_before_answer() {
        for accept in [false, true] {
            let (mut a, mut b) = (client("2001:db8::40"), client("2001:db8::42"));
            let (mut left, mut right) = (Dialog::default(), Dialog::default());
            assert!(left.actions(&mut a, Op::Dial, b"112").is_err());
            let start = left.actions(&mut a, Op::Dial, b"+12025550123").unwrap();
            let invite = packet(&start, b"INVITE sip:+12025550123@");
            assert!(!String::from_utf8_lossy(&invite).contains("001070000000000"));
            let incoming = right.actions(&mut b, Op::Receive, &invite).unwrap();
            assert_eq!(right.state, "incoming");
            let ring = packet(&incoming, b"SIP/2.0 180");
            let alert = left.actions(&mut a, Op::Receive, &ring).unwrap();
            assert_eq!(left.state, "alerting");
            assert!(
                !left.answered
                    && !right.answered
                    && !has_media(&start)
                    && !has_media(&incoming)
                    && !has_media(&alert)
            );
            if !accept {
                let cancel = packet(&left.actions(&mut a, Op::Hangup, b"").unwrap(), b"CANCEL");
                assert!(!has_media(
                    &right.actions(&mut b, Op::Receive, &cancel).unwrap()
                ));
                assert!(!left.answered && !right.answered);
                continue;
            }
            for action in alert {
                if let Action::Send(v) = action {
                    if v.starts_with(b"PRACK ") {
                        let ok = packet(
                            &right.actions(&mut b, Op::Receive, &v).unwrap(),
                            b"SIP/2.0 200",
                        );
                        left.actions(&mut a, Op::Receive, &ok).unwrap();
                    }
                }
            }
            let accept = right.actions(&mut b, Op::Answer, b"").unwrap();
            let ok = packet(&accept, b"SIP/2.0 200");
            let connected = left.actions(&mut a, Op::Receive, &ok).unwrap();
            assert!(left.answered && right.answered && has_media(&accept) && has_media(&connected));
            assert!(connected
                .iter()
                .any(|v| matches!(v,Action::Audio(l) if l.codec=="AMR-WB" && l.peer==b.local)));
            right
                .actions(&mut b, Op::Receive, &packet(&connected, b"ACK "))
                .unwrap();
            let bye = packet(&left.actions(&mut a, Op::Hangup, b"").unwrap(), b"BYE ");
            let end = right.actions(&mut b, Op::Receive, &bye).unwrap();
            assert_eq!(right.state, "ended");
            assert!(!right.answered && !left.answered);
            assert!(!packet(&end, b"SIP/2.0 200").is_empty());
        }
    }
    #[test]
    fn the_network_goes_first_with_a_ringing_tone() {
        assert!(!Current::default().rings());
        let changes: [fn(&mut Current); 5] = [
            |_| (),
            |c| c.inband = true,
            |c| c.media.stats[1] = 1,
            |c| c.dialog.answered = true,
            |c| c.hanging = true,
        ];
        for (n, change) in changes.into_iter().enumerate() {
            let mut call = Current::default();
            call.rang = true;
            change(&mut call);
            assert_eq!(call.rings(), n == 0, "{n}");
        }
    }
    fn sdp(port: u16, payloads: &str, lines: &str) -> String {
        format!(
            "v=0\r\no=- 1 1 IN IP6 2001:db8::42\r\ns=-\r\nc=IN IP6 2001:db8::42\r\nt=0 0\r\n\
             m=audio {port} RTP/AVP {payloads}\r\n{lines}"
        )
    }
    const EFFICIENT: &str = "a=rtpmap:104 AMR-WB/16000\r\n\
                             a=fmtp:104 mode-set=0,1,2,8;max-red=0\r\n\
                             a=rtpmap:98 telephone-event/16000\r\n";
    /// `ring` with another status and a description of the sound.
    fn response(ring: &[u8], status: &str, sdp: &str) -> Vec<u8> {
        let text = std::str::from_utf8(ring).unwrap();
        let length = format!(
            "Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
            sdp.len()
        );
        assert!(text.starts_with("SIP/2.0 180 Ringing\r\n"));
        text.replace("180 Ringing", status)
            .replace("Content-Length: 0\r\n\r\n", &length)
            .into_bytes()
    }
    /// What the far side asks for, in the dialog that `reply` belongs to.
    fn request(reply: &[u8], method: &str, sdp: &str) -> Vec<u8> {
        let reply = Message::parse(reply).unwrap();
        let get = |name| reply.one(name).unwrap();
        format!(
            "{method} sip:phone SIP/2.0\r\nVia: SIP/2.0/TCP [2001:db8::41]:5060;branch=z9hG4bK1\r\n\
             From: {}\r\nTo: {}\r\nCall-ID: {}\r\nCSeq: 9 {method}\r\n\
             Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
            get("to"),
            get("from"),
            get("call-id"),
            sdp.len()
        )
        .into_bytes()
    }
    /// How the sound of a call is opened, if it is, and whether that is `raw`.
    fn opened(actions: &[Action], modes: &media::ModeSets, raw: &str) -> Vec<(&'static str, bool)> {
        let local = "2001:db8::40".parse().unwrap();
        let leg = Leg::parse(raw.as_bytes(), local, "2001:db8::41".parse().unwrap());
        let leg = leg.unwrap().limit(modes);
        let kind = |a: &Action| match a {
            Action::Listen(l) => Some(("listen", *l == leg)),
            Action::Audio(l) => Some(("talk", *l == leg)),
            _ => None,
        };
        actions.iter().filter_map(kind).collect()
    }
    /// A call that rings at the other end, with the 180 it got.
    fn ringing() -> (Client, Dialog, Vec<u8>, Vec<u8>) {
        let (mut a, mut b) = (client("2001:db8::40"), client("2001:db8::42"));
        let mut left = Dialog::default();
        let start = left.actions(&mut a, Op::Dial, b"+12025550123").unwrap();
        let invite = packet(&start, b"INVITE ");
        let incoming = Dialog::default().actions(&mut b, Op::Receive, &invite);
        let ring = packet(&incoming.unwrap(), b"SIP/2.0 180");
        (a, left, invite, ring)
    }
    #[test]
    fn both_packings_are_offered() {
        // Gateways to 2G and 3G know only the bandwidth-efficient one.
        let (mut a, mut left, invite, ring) = ringing();
        let text = String::from_utf8(invite).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        assert!(head.ends_with(&format!("\r\nContent-Length: {}", body.len())));
        assert!(head.contains("\r\nP-Early-Media: supported\r\n"));
        for line in [
            "m=audio 50004 RTP/AVP 104 97 102 99 98 100",
            "a=rtpmap:104 AMR-WB/16000/1\r\na=fmtp:104 mode-change-capability=2;max-red=0",
            "a=fmtp:97 octet-align=1;mode-change-capability=2;max-red=0",
            "a=rtpmap:102 AMR/8000/1\r\na=fmtp:102 mode-change-capability=2;max-red=0",
            "a=fmtp:99 octet-align=1;mode-change-capability=2;max-red=0",
        ] {
            assert!(body.contains(&format!("\r\n{line}\r\n")), "{line}");
        }
        let early = sdp(40284, "104 98", EFFICIENT);
        let early = response(&ring, "183 Session Progress", &early);
        let early = left.actions(&mut a, Op::Receive, &early).unwrap();
        // The network's own ringing tone, for example. We only listen to it.
        let leg = "2001:db8::42 40284 AMR-WB 104 0 98 98";
        assert_eq!(opened(&early, &left.modes, leg), [("listen", true)]);
        assert!(!left.answered && left.state == "alerting");
        let ok = response(&ring, "200 OK", "");
        let connected = left.actions(&mut a, Op::Receive, &ok).unwrap();
        assert_eq!(opened(&connected, &left.modes, leg), [("talk", true)]);
    }
    #[test]
    fn the_network_may_change_the_sound_before_the_answer() {
        let (mut a, mut left, _, ring) = ringing();
        let first = sdp(40284, "104 98", EFFICIENT);
        let early = response(&ring, "183 Session Progress", &first);
        left.actions(&mut a, Op::Receive, &early).unwrap();
        // An announcement server takes over, and it speaks other codecs.
        let other = sdp(
            40286,
            "8 101 102 110 96 98",
            "a=rtpmap:8 PCMA/8000\r\na=rtpmap:101 AMR/8000\r\na=rtpmap:102 AMR-WB/16000\r\n\
             a=rtpmap:110 EVS/16000\r\na=rtpmap:96 telephone-event/8000\r\n\
             a=rtpmap:98 telephone-event/16000\r\n",
        );
        let update = request(&ring, "UPDATE", &other);
        let answer = left.actions(&mut a, Op::Receive, &update).unwrap();
        let leg = "2001:db8::42 40286 AMR-WB 102 0 98 98";
        assert_eq!(opened(&answer, &left.modes, leg), [("listen", true)]);
        assert!(!left.answered && left.state == "alerting");
        let reply = String::from_utf8(packet(&answer, b"SIP/2.0 200 OK")).unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        assert!(head.ends_with(&format!("\r\nContent-Length: {}", body.len())));
        assert!(body.contains("\r\nm=audio 50004 RTP/AVP 102 98\r\n"));
        assert!(body.contains("\r\na=rtpmap:102 AMR-WB/16000/1\r\n"));
        assert!(!body.contains("octet-align"));
        // The answer to the call repeats what was agreed on in the beginning.
        let ok = response(&ring, "200 OK", &first);
        let connected = left.actions(&mut a, Op::Receive, &ok).unwrap();
        assert_eq!(
            opened(&connected, &media::ModeSets::new(), leg),
            [("talk", true)]
        );
    }
    #[test]
    fn the_network_may_change_the_sound_during_a_call() {
        let (mut a, mut left, _, ring) = ringing();
        let ok = response(&ring, "200 OK", &sdp(40284, "104 98", EFFICIENT));
        left.actions(&mut a, Op::Receive, &ok).unwrap();
        let pcma = "a=rtpmap:8 PCMA/8000\r\n";
        for (method, payloads, lines, direction) in [
            ("INVITE", "8", pcma, "a=sendrecv"),
            ("UPDATE", "8", pcma, "a=sendrecv"),
            ("INVITE", "8", "a=sendonly\r\n", "a=recvonly"),
            ("INVITE", "8", "a=inactive\r\n", "a=inactive"),
        ] {
            let change = request(&ring, method, &sdp(40290, payloads, lines));
            let answer = left.actions(&mut a, Op::Receive, &change).unwrap();
            let reply = String::from_utf8(packet(&answer, b"SIP/2.0 200 OK")).unwrap();
            assert!(
                reply.contains("\r\nm=audio 50004 RTP/AVP 8\r\n"),
                "{method}"
            );
            assert!(
                reply.contains(&format!("\r\n{direction}\r\n")),
                "{direction}"
            );
            let leg = "2001:db8::42 40290 PCMA 8 0 -1 -1";
            assert_eq!(opened(&answer, &left.modes, leg), [("talk", true)]);
        }
        // Only a question whether we are still there.
        for (method, sound) in [("UPDATE", None), ("INVITE", Some("8"))] {
            let answer = left.actions(&mut a, Op::Receive, &request(&ring, method, ""));
            let answer = answer.unwrap();
            let reply = String::from_utf8(packet(&answer, b"SIP/2.0 200 OK")).unwrap();
            let named = reply
                .split_once("\r\nm=audio 50004 RTP/AVP ")
                .map(|(_, l)| &l[..1]);
            assert_eq!(named, sound, "{method}");
            assert!(!has_media(&answer));
        }
        // Nothing that we know. The call goes on as it was.
        let change = request(&ring, "INVITE", &sdp(40292, "18", ""));
        let answer = left.actions(&mut a, Op::Receive, &change).unwrap();
        packet(&answer, b"SIP/2.0 488 ");
        assert!(!has_media(&answer) && left.answered && left.state == "active");
        // On hold, in the old way.
        let hold = sdp(40290, "8", pcma).replace("c=IN IP6 2001:db8::42", "c=IN IP6 ::");
        let answer = left.actions(&mut a, Op::Receive, &request(&ring, "INVITE", &hold));
        let answer = answer.unwrap();
        packet(&answer, b"SIP/2.0 200 OK");
        assert!(!has_media(&answer) && left.state == "active");
    }
    /// Two phones in a call, first the one that has to refresh the session.
    fn talking(refresher: &str) -> [(Client, Dialog); 2] {
        let (mut a, mut b) = (client("2001:db8::40"), client("2001:db8::42"));
        let (mut left, mut right) = (Dialog::default(), Dialog::default());
        let start = left.actions(&mut a, Op::Dial, b"+12025550123").unwrap();
        let invite = String::from_utf8(packet(&start, b"INVITE ")).unwrap();
        assert!(invite.contains("\r\nSession-Expires: 1800;refresher=uac\r\n"));
        let invite = invite.replace("refresher=uac", &format!("refresher={refresher}"));
        right
            .actions(&mut b, Op::Receive, invite.as_bytes())
            .unwrap();
        let accept = right.actions(&mut b, Op::Answer, b"").unwrap();
        let ok = packet(&accept, b"SIP/2.0 200");
        let connected = left.actions(&mut a, Op::Receive, &ok).unwrap();
        right
            .actions(&mut b, Op::Receive, &packet(&connected, b"ACK "))
            .unwrap();
        assert!(left.answered && right.answered);
        let mut sides = [(a, left), (b, right)];
        if refresher == "uas" {
            sides.reverse();
        }
        sides
    }
    fn number(packet: &[u8]) -> u32 {
        let msg = Message::parse(packet).unwrap();
        let (n, _) = msg.one("cseq").unwrap().split_once(' ').unwrap();
        n.parse().unwrap()
    }
    #[test]
    fn a_long_call_is_refreshed_by_the_side_that_promised_it() {
        // The network ends it after 30 minutes otherwise (RFC 4028).
        for refresher in ["uac", "uas"] {
            let [(mut c, mut d), (mut far, mut other)] = talking(refresher);
            let mut last = 0;
            for _ in 0..3 {
                let t = now();
                assert!(!d.refresh_due(t + 890.) && d.refresh_due(t + 901.));
                assert!(!other.refresh_due(t + 1e6));
                let update = d.actions(&mut c, Op::Refresh, b"").unwrap();
                let update = packet(&update, b"UPDATE ");
                let text = String::from_utf8_lossy(&update);
                for line in [
                    "Contact: <sip:",
                    "Supported: 100rel, timer\r\n",
                    "Session-Expires: 1800;refresher=uac\r\n",
                ] {
                    assert!(text.contains(&format!("\r\n{line}")), "{line}");
                }
                let answer = other.actions(&mut far, Op::Receive, &update).unwrap();
                let ok = packet(&answer, b"SIP/2.0 200");
                assert!(d.actions(&mut c, Op::Receive, &ok).unwrap().is_empty());
                assert!(number(&update) > last);
                last = number(&update);
            }
            // The far side ignores a request with an older number.
            let bye = packet(&d.actions(&mut c, Op::Hangup, b"").unwrap(), b"BYE ");
            assert!(number(&bye) > last);
            other.actions(&mut far, Op::Receive, &bye).unwrap();
            assert_eq!(other.state, "ended");
            assert!(!d.refresh_due(now() + 1e6));
        }
    }
    #[test]
    fn a_refresh_that_got_lost_is_repeated() {
        pace::set(500.);
        let [(mut c, mut d), _] = talking("uac");
        let end = now() + 1800.;
        for (after, next) in [(900., 450.), (450., 225.)] {
            nap(after);
            let t = now();
            assert!(d.refresh_due(t));
            d.actions(&mut c, Op::Refresh, b"").unwrap();
            assert!(!d.refresh_due(t + next - 50.) && d.refresh_due(t + next + 50.));
        }
        // The call has outlived its time. So nobody is counting.
        assert!(!d.refresh_due(end + 50.));
    }
    #[test]
    fn the_far_side_may_take_over_the_refresh() {
        for (line, ours) in [
            ("Session-Expires: 600\r\n", false),
            ("Session-Expires: 600;refresher=uas\r\n", true),
            ("", true),
        ] {
            let [(mut c, mut d), (mut far, mut other)] = talking("uac");
            let update = other.actions(&mut far, Op::Hangup, b"").unwrap();
            let update = String::from_utf8(packet(&update, b"BYE ")).unwrap();
            let update = update
                .replace("BYE", "UPDATE")
                .replace("Content-Length", &format!("{line}Content-Length"));
            let answer = d.actions(&mut c, Op::Receive, update.as_bytes()).unwrap();
            packet(&answer, b"SIP/2.0 200");
            assert_eq!(d.refresh_due(now() + 590.), ours && !line.is_empty());
            assert_eq!(d.refresh_due(now() + 1790.), line.is_empty());
        }
    }
    #[test]
    fn a_renewal_may_be_answered_after_sleep() {
        let mut c = client("2001:db8::40");
        let renewal = Renewal::new(Message::parse(&c.renew().unwrap()).unwrap());
        // The answer waits in the socket until the phone is awake again.
        pace::sleep(600.);
        assert!(!renewal.overdue());
        pace::set(1000.);
        nap(11.);
        assert!(renewal.overdue());
    }
    #[test]
    fn bounded_renewal() {
        assert!(renew_after(59).is_err());
        assert!(renew_after(864001).is_err());
        assert_eq!(renew_after(60).unwrap(), 30.);
        assert_eq!(renew_after(86400).unwrap(), 1800.);
    }

    #[test]
    fn missing_service_route_falls_back_to_pcscf_peer() -> Result<()> {
        let mut c = Client::new(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            "2001:db8::40".parse()?,
            "2001:db8::41".parse()?,
            &Subscription::new(b"001070000000000", 2)?,
            None,
        )?;
        c.initial()?;
        let challenge =
            Message::parse(super::super::tests::challenge().as_bytes())?.challenge(&mut c)?;
        c.setup(&challenge, &[0; 41])?;
        c.transport(true)?;
        c.register(false)?;
        let reply = Message::parse(
            b"SIP/2.0 200 OK\r\nP-Associated-URI: <sip:+12025550123@test.invalid;user=phone>, <tel:+12025550123>\r\n\r\n",
        )?;
        let fallback = format!("<sip:[{}]:{};lr>", c.peer, c.port(0)?);
        c.profile(reply.profile(Some(&fallback))?)?;
        let mut dialog = Dialog::default();
        let actions = dialog.actions(&mut c, Op::Dial, b"+12025550199")?;
        let invite = String::from_utf8(packet(&actions, b"INVITE "))?;
        assert!(invite.contains(&format!("\r\nRoute: {fallback}\r\n")));
        Ok(())
    }

    #[test]
    fn replacing_or_clearing_pani_removes_the_previous_network() -> Result<()> {
        let wifi = "IEEE-802.11;i-wlan-node-id=02abcdef1234";
        let lte = "3GPP-E-UTRAN-FDD;utran-cell-id-3gpp=0010712340ABCDEF";
        let mut c = client_with_pani("2001:db8::40", Some(wifi));
        for current in [Some(wifi), None, Some(lte), Some(wifi), None] {
            c.set_pani(current)?;
            let request = Message::parse(&c.renew()?)?;
            match current {
                Some(expected) => assert_eq!(request.one("p-access-network-info")?, expected),
                None => assert!(!request.has("p-access-network-info")),
            }
        }
        assert!(c.set_pani(Some("bad\r\nheader")).is_err());
        assert!(c.set_pani(Some("bad\0header")).is_err());
        assert!(c.set_pani(Some(&"x".repeat(256))).is_err());
        assert!(!Message::parse(&c.renew()?)?.has("p-access-network-info"));
        Ok(())
    }
    #[test]
    fn an_existing_call_uses_the_updated_access_network() -> Result<()> {
        let wifi = "IEEE-802.11;i-wlan-node-id=02abcdef1234";
        let lte = "3GPP-E-UTRAN-FDD;utran-cell-id-3gpp=0010712340ABCDEF";
        let mut caller = client_with_pani("2001:db8::40", Some(wifi));
        let invite = packet(
            &Dialog::default().actions(&mut caller, Op::Dial, b"+12025550123")?,
            b"INVITE ",
        );
        assert_eq!(Message::parse(&invite)?.one("p-access-network-info")?, wifi);
        let mut callee = client_with_pani("2001:db8::42", Some(lte));
        let mut dialog = Dialog::default();
        let ringing = packet(
            &dialog.actions(&mut callee, Op::Receive, &invite)?,
            b"SIP/2.0 180",
        );
        assert_eq!(Message::parse(&ringing)?.one("p-access-network-info")?, lte);
        callee.set_pani(Some(wifi))?;
        let answer = packet(
            &dialog.actions(&mut callee, Op::Answer, b"")?,
            b"SIP/2.0 200",
        );
        assert_eq!(Message::parse(&answer)?.one("p-access-network-info")?, wifi);
        Ok(())
    }
    #[test]
    fn pani_is_sent_on_register_and_incoming_call_responses() -> Result<()> {
        let pani = "3GPP-E-UTRAN-FDD;utran-cell-id-3gpp=0010712340ABCDEF";
        let mut reg_client = Client::new(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            "2001:db8::40".parse()?,
            "2001:db8::41".parse()?,
            &Subscription::new(b"001070000000000", 2)?,
            Some(pani),
        )?;
        let initial = Message::parse(&reg_client.initial()?)?;
        assert_eq!(initial.one("p-access-network-info")?, pani);
        let ch = Message::parse(super::super::tests::challenge().as_bytes())?
            .challenge(&mut reg_client)?;
        reg_client.setup(&ch, &[0; 41])?;
        reg_client.transport(true)?;
        let protected = Message::parse(&reg_client.register(false)?)?;
        assert_eq!(protected.one("p-access-network-info")?, pani);

        // Incoming INVITE responses (180 Ringing and 200 OK) carry PANI when set
        // and omit it when absent.
        let mut caller = client("2001:db8::40");
        let invite = packet(
            &Dialog::default().actions(&mut caller, Op::Dial, b"+12025550123")?,
            b"INVITE ",
        );
        for expected in [Some(pani), None] {
            let mut callee = client_with_pani("2001:db8::42", expected);
            let mut right = Dialog::default();
            let incoming = right.actions(&mut callee, Op::Receive, &invite)?;
            let ring = Message::parse(&packet(&incoming, b"SIP/2.0 180"))?;
            let answer = right.actions(&mut callee, Op::Answer, b"")?;
            let ok = Message::parse(&packet(&answer, b"SIP/2.0 200"))?;
            for msg in [ring, ok] {
                match expected {
                    Some(v) => assert_eq!(msg.one("p-access-network-info")?, v),
                    None => assert!(!msg.has("p-access-network-info")),
                }
            }
        }
        Ok(())
    }
}
