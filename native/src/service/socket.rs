use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{
    io::Read,
    os::unix::{
        fs::{chown, PermissionsExt},
        net::UnixListener,
    },
    time::Duration,
};
use zeroize::Zeroizing;

pub(super) fn tablet_ids() -> Result<(u32, u32)> {
    let mut user = std::mem::MaybeUninit::uninit();
    let mut buf = [0; 16384];
    let mut found = std::ptr::null_mut();
    // SAFETY: the output and storage are live and exclusively borrowed during
    // getpwnam_r. Only the numeric identifiers are retained.
    unsafe {
        let status = libc::getpwnam_r(
            c"tablet".as_ptr(),
            user.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &mut found,
        );
        ensure!(status == 0 && !found.is_null(), "tablet account missing");
        let user = user.assume_init();
        Ok((user.pw_uid, user.pw_gid))
    }
}
pub(super) fn listen(path: &Path, gid: u32) -> Result<UnixListener> {
    let server = UnixListener::bind(path)?;
    chown(path, Some(0), Some(gid))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
    server.set_nonblocking(true)?;
    Ok(server)
}

type Words = Zeroizing<Vec<String>>;

/// It has connected, and the rest of its line is on the way.
pub(super) struct Client {
    pub(super) stream: UnixStream,
    line: Zeroizing<Vec<u8>>,
    until: f64,
}
const CLIENTS: usize = 64;
impl Client {
    fn new(stream: UnixStream) -> Result<Self> {
        stream.set_nonblocking(true)?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        Ok(Self {
            stream,
            // All valid PIN lines fit the initial allocation. Wipe the socket
            // buffer and the parsed words even on errors or disconnects.
            line: Zeroizing::new(Vec::with_capacity(128)),
            until: now() + 2.,
        })
    }
    /// The request, once its line is complete. Never waits for it.
    fn read(&mut self) -> Result<Option<Words>> {
        let mut chunk = Zeroizing::new([0; 4096]);
        loop {
            let n = match self.stream.read(&mut *chunk) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    ensure!(now() < self.until, "timeout");
                    return Ok(None);
                }
                n => n?,
            };
            ensure!(
                n > 0 && self.line.len() + n <= cellular::LIMIT,
                "invalid line"
            );
            self.line.extend_from_slice(&chunk[..n]);
            if chunk[..n].contains(&b'\n') {
                return parse(&self.line).map(Some);
            }
        }
    }
}
fn parse(line: &[u8]) -> Result<Words> {
    let line = line.strip_suffix(b"\n").context("invalid line")?;
    ensure!(
        !line.iter().any(|&b| matches!(b, 0 | b'\r' | b'\n')),
        "invalid line"
    );
    let mut words = Zeroizing::new(
        std::str::from_utf8(line)?
            .split_whitespace()
            .map(str::to_string)
            .collect::<Vec<_>>(),
    );
    ensure!(!words.is_empty(), "empty line");
    let sms = words[0].eq_ignore_ascii_case("sms-send");
    for (i, w) in words.iter_mut().enumerate() {
        if i < 2 || !sms {
            w.make_ascii_lowercase();
        }
    }
    Ok(words)
}

impl Service {
    fn toggle(&mut self, on: bool) -> Result<()> {
        // A rejected request must never enable data on a later boot.
        if on && self.radio.sim.waiting {
            self.radio.sim.status.lock.check()?;
            bail!(notice!("sim_not_ready"));
        }
        if on && self.port.is_none() {
            ensure!(self.host.known(&self.board), notice!("no_modem"));
        }
        if on && self.state["data_wanted"] == true {
            return Ok(());
        }
        self.wanted(on)?;
        if on {
            self.data.retry_delay = 5;
            match self.data_on() {
                // The preference is saved, and the rest goes on by itself.
                Err(e) if !e.is::<radio::Interrupted>() => {
                    self.data.retry();
                    return Err(e);
                }
                _ => {}
            }
        } else {
            self.data_off(Stop::User)?;
        }
        Ok(())
    }
    fn command(&mut self, w: &[&str]) -> Result<String> {
        self.tick_ims()?;
        self.message("error", notice!(""));
        if let ["sim", "pin", args @ ..] = w {
            return self.pin_command(args);
        }
        if let ["sim", "contacts", args @ ..] = w {
            return self.contacts_command(args);
        }
        if self.radio.sim.waiting && matches!(w, ["dial" | "sms-send", ..] | ["ims", _, "on"]) {
            self.radio.sim.status.lock.check()?;
            bail!(notice!("sim_not_ready"));
        }
        if let Some(reply) = self.ims_command(w)? {
            return Ok(reply);
        }
        match w {
            ["data", "on"] | ["on"] => self.toggle(true)?,
            ["data", "off"] | ["off"] => self.toggle(false)?,
            ["data", "toggle"] | ["toggle"] => self.toggle(self.state["data_wanted"] != true)?,
            ["lte", v @ ("on" | "off")] => self.set_rat(self.state["umts"] == true, *v == "on")?,
            ["3g", v @ ("on" | "off")] => self.set_rat(*v == "on", self.state["lte"] == true)?,
            ["max", v @ ("2g" | "3g" | "4g")] => self.set_rat(*v != "2g", *v == "4g")?,
            ["sms-send", number, payload] => {
                let bytes = STANDARD.decode(payload).context(notice!("bad_text"))?;
                let text = std::str::from_utf8(&bytes).context(notice!("bad_text"))?;
                self.queue_message(number, text)?;
            }
            ["sms-ack", name] => {
                let stem = name.strip_suffix(".json").context(notice!("bad_record"))?;
                ensure!(
                    (1..=24).contains(&stem.len()) && stem.bytes().all(|b| b.is_ascii_digit()),
                    notice!("bad_record")
                );
                let spool = self.storage.join("incoming-sms");
                if let Ok(metadata) = spool.symlink_metadata() {
                    ensure!(metadata.is_dir(), notice!("bad_record"));
                }
                unlink(spool.join(name))?;
                return Ok(name.to_string());
            }
            ["sim"] => return telephony::sim(self),
            ["calls"] => {
                return Ok(serde_json::to_string(
                    &self.calls.values().collect::<Vec<_>>(),
                )?)
            }
            ["dial", number] => {
                let answer = telephony::dial(self, number)?;
                self.ims.prevent_dial = boot_time() + 5.;
                return Ok(answer);
            }
            ["dtmf", digits] => return self.dtmf(digits),
            [op @ ("answer" | "hang-up"), ..] if w.len() <= 2 => {
                let answer = *op == "answer";
                let id = telephony::select(
                    &self.calls,
                    w.get(1).copied(),
                    if answer {
                        &["incoming"]
                    } else {
                        telephony::PRIORITY
                    },
                )?;
                if !answer && self.start.silent() {
                    // Nothing is left that could confirm it.
                    self.drop_calls();
                    return Ok(format!("call={id}"));
                }
                return match telephony::action(self, answer, id) {
                    Err(e) if !answer && !timed_out(&e) && self.forgotten(id) => {
                        Ok(format!("call={id}"))
                    }
                    other => other,
                };
            }
            ["modem", "restart"] => self.restart_modem()?,
            ["status"] => {}
            _ => bail!(notice!("unknown_command")),
        }
        Ok(String::new())
    }
    /// Serve the first client that has sent its line. The others wait for
    /// their turn, which comes after a look at the modem.
    fn next_client(&mut self) {
        for i in 0..self.clients.len() {
            match self.clients[i].read() {
                Ok(None) => {}
                Ok(Some(words)) => {
                    let client = self.clients.remove(i);
                    let _ = self.serve(client.stream, &words);
                    return;
                }
                Err(_) => {
                    let mut client = self.clients.remove(i);
                    let _ = client.stream.write_all(b"error: Invalid command line\n");
                    return;
                }
            }
        }
    }
    fn serve(&mut self, mut stream: UnixStream, words: &Words) -> Result<()> {
        stream.set_nonblocking(false)?;
        let sim_only = words.as_slice() == ["sim", "events"];
        if sim_only || words.as_slice() == ["events"] {
            ensure!(self.subscribers.len() < 64, "subscriber limit");
            stream.set_nonblocking(true)?;
            stream.write_all(b"ok\n")?;
            if sim_only {
                let status = self.radio.sim.status;
                let initial = json!({"event":"sim","kind":"snapshot",
                    "state":status.lock.label(),"enabled":status.enabled});
                writeln!(stream, "{initial}")?;
            } else {
                for c in self.calls.values() {
                    let mut v = json!({"event":"call","id":c["id"],"direction":c["direction"],"state":c["state"],
                    "number":c["number"],"cause":c["cause"]});
                    if self.state["ims_call"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty())
                        && self.state["call_id"] == c["id"]
                    {
                        v["bearer"] = self.state["ims_call"].clone();
                    }
                    writeln!(stream, "{v}")?;
                }
            }
            self.subscribers.push(Subscriber { stream, sim_only });
            return Ok(());
        }
        let result = self.command(&words.iter().map(String::as_str).collect::<Vec<_>>());
        if let Some(m) = self.outbox.back_mut().filter(|m| m.client.is_none()) {
            // The reply follows when the message is sent.
            m.client = Some(stream);
            return Ok(());
        }
        let reply = match result {
            Ok(answer) if answer.is_empty() => "ok\n".to_owned(),
            Ok(answer) => format!("ok {answer}\n"),
            Err(e) => {
                self.error(&e);
                if self.port.is_some() && !self.host.present(&self.board, RPC) {
                    self.detach();
                }
                format!("error: {}\n", describe(&e))
            }
        };
        self.busy(self.start.busy())?;
        stream.write_all(reply.as_bytes())?;
        Ok(())
    }

    fn radio_events(&mut self, ready: &[i32]) -> Result<()> {
        if let Some(p) = &self.port {
            if p.buffered() || ready.contains(&p.file.as_raw_fd()) {
                self.until(0.3, |_| false)?;
            }
            if self.start.doubtful() {
                return self.check_modem();
            }
            if now() >= self.radio.poll && self.state["modem"] == true {
                self.poll_card()?;
            }
            if !self.radio.sim.waiting {
                self.check_region()?;
                if self.radio.complete && now() >= self.radio.activate_at && !self.occupied() {
                    self.ensure_active()?;
                }
                if self.radio.rat_again.is_some_and(|(at, _)| now() >= at) && !self.occupied() {
                    if self.ims.access.is_some() {
                        // The change would end its session.
                        self.close_ims();
                    }
                    self.change_rat()?;
                }
            }
            self.ack_sms()?;
        }
        Ok(())
    }

    pub(super) fn event_loop(&mut self, server: &UnixListener) -> Result<()> {
        self.publish()?;
        while RUNNING.load(Ordering::Relaxed) {
            self.turn(server, 2.)?;
        }
        self.health.reset();
        Ok(())
    }

    /// Wait up to `idle` seconds for input, then do everything that is due.
    fn turn(&mut self, server: &UnixListener, idle: f64) -> Result<()> {
        self.server = Some(server.as_raw_fd());
        let slept = boot_time() - now();
        if slept - self.slept > 1. {
            // Waking up is when a modem turns out to be lost.
            self.slept = slept;
            self.radio.poll = 0.;
        }
        if let Err(e) = self.attach() {
            if e.is::<Lost>() {
                self.detach();
            }
            self.error(&e);
        }
        let mut fds = vec![server.as_raw_fd()];
        if let Some(port) = &self.port {
            fds.push(port.file.as_raw_fd());
        }
        fds.extend(self.ims.waiters());
        fds.extend(self.clients.iter().map(|c| c.stream.as_raw_fd()));
        fds.extend(self.subscribers.iter().map(|s| s.stream.as_raw_fd()));
        let ready = poll(
            &fds,
            if self.port.as_ref().is_some_and(Port::buffered) {
                0.
            } else if self.start.urgent() || !self.clients.is_empty() {
                idle.min(0.3)
            } else {
                idle
            },
        )?;
        if !RUNNING.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.subscribers
            .retain(|c| !ready.contains(&c.stream.as_raw_fd()));
        if let Err(e) = self.tick_ims() {
            self.error(&e);
        }
        if let Err(e) = self.radio_events(&ready) {
            self.fault(&e);
        }
        self.settled();
        if ready.contains(&server.as_raw_fd()) {
            while let Ok((s, _)) = server.accept() {
                if self.clients.len() < CLIENTS {
                    self.clients.extend(Client::new(s).ok());
                }
            }
        }
        self.next_client();
        self.deliver();
        if let Err(e) = self.check_stopped() {
            self.error(&e);
        }
        self.expire_calls();
        self.stay_awake();
        self.bridge();
        self.start_modem()?;
        self.retry_data()?;
        if let Err(e) = self.monitor() {
            self.error(&e);
        }
        if let Err(e) = self.reconcile() {
            self.error(&e);
        }
        if let Some(port) = self.port.as_mut() {
            self.radio.reports.update(port, now());
        }
        self.publish()
    }
}

#[cfg(test)]
mod tests {
    mod clients;
    mod contacts;
    mod crash;
    mod ims;
    mod messages;
    mod modem;
    mod pin;
    mod rat;
    mod recovery;
    mod silence;
    mod start;
    mod waiting;
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::Shutdown;
    use std::os::unix::fs::{symlink, MetadataExt};
    use tempfile::{tempdir, TempDir};
    fn owner() -> Result<(TempDir, Service)> {
        let root = tempdir()?;
        let run = root.path().join("run");
        let state = root.path().join("state");
        fs::create_dir(&run)?;
        fs::create_dir(&state)?;
        let gid = state.metadata()?.gid();
        // No board data or endpoints. Only the fixture sockets can be used.
        let service = Service::new(Board::system(root.path().into()), run, state, gid, false)?;
        Ok((root, service))
    }
    fn read_request(s: &mut UnixStream) -> Result<Words> {
        let mut client = Client::new(s.try_clone()?)?;
        loop {
            if let Some(words) = client.read()? {
                return Ok(words);
            }
            poll(&[s.as_raw_fd()], 2.)?;
        }
    }
    impl Service {
        fn handle(&mut self, mut stream: UnixStream) -> Result<()> {
            match read_request(&mut stream) {
                Ok(words) => self.serve(stream, &words),
                Err(_) => Ok(stream.write_all(b"error: Invalid command line\n")?),
            }
        }
    }
    fn request(s: &mut Service, bytes: &[u8]) -> Result<String> {
        let (a, mut b) = UnixStream::pair()?;
        b.write_all(bytes)?;
        b.shutdown(Shutdown::Write)?;
        s.handle(a)?;
        let mut reply = String::new();
        b.read_to_string(&mut reply)?;
        Ok(reply)
    }
    fn subscribe(s: &mut Service) -> Result<BufReader<UnixStream>> {
        let (a, mut b) = UnixStream::pair()?;
        b.set_read_timeout(Some(Duration::from_secs(1)))?;
        b.write_all(b"events\n")?;
        s.handle(a)?;
        let mut reader = BufReader::new(b);
        let mut answer = String::new();
        reader.read_line(&mut answer)?;
        assert_eq!(answer, "ok\n");
        Ok(reader)
    }
    fn event(client: &mut BufReader<UnixStream>) -> Result<Value> {
        let mut line = String::new();
        client.read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    }
    #[test]
    fn sim_swap_drops_previous_bearer_even_with_the_same_apn_and_plmn() -> Result<()> {
        use crate::{apn::Apn, carrier::Subscription};
        let (_tmp, mut s) = owner()?;
        let first = Subscription::new(b"001070000000000", 2)?;
        let second = Subscription::new(b"001070000000001", 2)?;
        assert_eq!(first.home, second.home);
        s.bind_card(&first)?;
        s.data.apn = Some(Apn::parse("data.example")?);
        s.data.active.insert(1, json!({"cid":1}));
        s.data.starting = Some(1);
        s.data.retry_v4 = Some(30.);
        s.data.accepted = Some(1);
        s.state["data"] = json!(true);
        s.state["data_wanted"] = json!(true);
        s.observe_card(Some(&first))?;
        assert!(s.data.apn.is_some());
        assert!(s.bind_card(&second).is_err());
        assert!(!s.radio.ps_home);
        s.observe_card(Some(&second))?;
        assert!(s.data.apn.is_none());
        assert!(s.data.active.is_empty());
        assert!(s.data.retry_v4.is_none());
        assert!(s.data.starting.is_none() && s.data.accepted.is_none());
        assert_eq!(s.state["data"], false);
        assert_eq!(s.state["data_wanted"], true);
        s.bind_card(&second)?;
        assert!(s.bind_card(&first).is_err());
        s.data.uncertain = true;
        s.data.book = json!({"pending":{"cid":3, "confirmed":false}});
        s.observe_card(None)?;
        assert!(s.data.uncertain && s.data.closing());
        assert!(s.subscriber.is_none());
        s.publish()?;
        let status = fs::read_to_string(s.run.join("status.json"))?;
        assert!(!status.contains("00107") && !status.contains("data.example"));
        Ok(())
    }

    #[test]
    fn command_requires_one_complete_line() -> Result<()> {
        let (_tmp, mut s) = owner()?;
        for invalid in [
            b"data on".as_slice(),
            b"on\noff\n",
            b"max 3g\r\n",
            b"max 2g\0\n",
            b"\xff\n",
            b" \n",
            b"",
        ] {
            assert!(request(&mut s, invalid)?.starts_with("error:"));
            assert_eq!(s.state["max"], "4g");
            assert!(!s.storage.join("settings.json").exists());
        }
        let (mut a, mut b) = UnixStream::pair()?;
        let h = std::thread::spawn(move || {
            b.write_all(b"SMS-SEND +123").unwrap();
            nap(0.01);
            b.write_all(b"456 QmFzZTY0\n").unwrap();
        });
        assert_eq!(
            read_request(&mut a)?.as_slice(),
            ["sms-send", "+123456", "QmFzZTY0"]
        );
        h.join().unwrap();
        Ok(())
    }
    #[test]
    fn no_data_preference_when_hardware_is_missing() -> Result<()> {
        let (_tmp, mut s) = owner()?;
        for cmd in [
            b"on\n".as_slice(),
            b"data on\n",
            b"toggle\n",
            b"data toggle\n",
        ] {
            assert!(request(&mut s, cmd)?.starts_with("error:"));
            assert_eq!(s.state["error_code"], "no_modem");
            assert_eq!(s.state["data_wanted"], false);
            assert!(!s.storage.join("settings.json").exists());
        }
        Ok(())
    }
    #[test]
    fn new_supported_phone_prefers_4g_and_ims_without_enabling_data() -> Result<()> {
        let (root, baseline) = owner()?;
        let s = Service::new(
            Board::system(root.path().into()),
            baseline.run.clone(),
            baseline.storage.clone(),
            baseline.gid,
            true,
        )?;
        assert_eq!(s.state["max"], "4g");
        assert_eq!(s.state["lte"], true);
        assert_eq!(s.state["umts"], true);
        assert_eq!(s.state["ims_volte"], true);
        assert_eq!(s.state["ims_wifi"], true);
        assert_eq!(s.state["ims"], "");
        assert_eq!(s.state["ims_pending"], "");
        assert_eq!(s.state["data"], false);
        assert_eq!(s.state["data_wanted"], false);
        assert!(!s.storage.join("ims.json").exists());
        assert!(!s.storage.join("settings.json").exists());
        Ok(())
    }
    #[test]
    fn unsupported_ims_and_persistent_rat_preferences() -> Result<()> {
        let (_tmp, mut s) = owner()?;
        assert_eq!(s.state["ims_volte"], false);
        assert_eq!(s.state["ims_wifi"], false);
        assert!(request(&mut s, b"ims wifi on\n")?.starts_with("error:"));
        assert!(!s.storage.join("ims.json").exists());
        for (mode, umts, lte) in [
            ("2g", false, false),
            ("3g", true, false),
            ("4g", true, true),
        ] {
            assert_eq!(request(&mut s, format!("max {mode}\n").as_bytes())?, "ok\n");
            assert_eq!(s.state["max"], mode);
            assert_eq!(
                cellular::board::snapshot(&s.storage.join("settings.json"))?,
                json!({"lte":lte,"umts":umts})
            );
        }
        assert_eq!(request(&mut s, b"data off\n")?, "ok\n");
        assert_eq!(
            cellular::board::snapshot(&s.storage.join("settings.json"))?["data"],
            false
        );
        Ok(())
    }
    #[test]
    fn calls_and_subscriptions_keep_numbers_out_of_public_status() -> Result<()> {
        let (_tmp, mut s) = owner()?;
        let mut first = subscribe(&mut s)?;
        let mut second = subscribe(&mut s)?;
        let incoming = Frame {
            key: (2, 775),
            seq: 1,
            trx: 0,
            fields: vec![field(2, [3]), field(4, b"+15550100000\0")],
        };
        s.observe(&incoming)?;
        let ring = event(&mut first)?;
        assert_eq!(ring["number"], "+15550100000");
        assert_eq!(event(&mut second)?, ring);
        assert_eq!(s.state["call"], "incoming");
        assert!(!fs::read_to_string(s.run.join("status.json"))?.contains("155501"));
        let mut late = subscribe(&mut s)?;
        assert_eq!(event(&mut late)?, ring);
        assert!(poll(&[first.get_ref().as_raw_fd()], 0.)?.is_empty());
        let calls = request(&mut s, b"calls\n")?;
        assert!(calls.contains("155501"));
        s.observe(&Frame {
            key: (2, 774),
            seq: 2,
            trx: 0,
            fields: vec![field(2, [3]), int(3, 16)],
        })?;
        for mut reader in [first, second, late] {
            assert_eq!(event(&mut reader)?["state"], "ended");
        }
        assert_eq!(request(&mut s, b"calls\n")?, "ok []\n");
        assert_eq!(s.state["call"], "idle");
        Ok(())
    }
    #[test]
    fn inbox_must_be_durable_before_any_ack_or_event() -> Result<()> {
        let (tmp, mut s) = owner()?;
        let mut client = subscribe(&mut s)?;
        let inbox = s.storage.join("incoming-sms");
        let original = tmp.path().join("123.json");
        fs::write(&original, "fixture")?;
        symlink(tmp.path(), &inbox)?;
        let sms = Frame {
            key: (4, 769),
            seq: 0,
            trx: 0,
            fields: vec![field(2, [7]), field(5, b"fixture"), int(8, 1)],
        };
        s.observe(&sms)?;
        assert!(s.radio.sms.is_empty());
        assert!(request(&mut s, b"sms-ack 123.json\n")?.starts_with("error:"));
        assert!(original.is_file());
        fs::remove_file(&inbox)?;
        s.observe(&sms)?;
        assert_eq!(s.radio.sms.pop_front(), Some((7, [1, 0, 0, 0])));
        let v = event(&mut client)?;
        let name = v["record"].as_str().unwrap();
        assert_eq!(v["event"], "sms");
        assert_eq!(inbox.metadata()?.mode() & 0o777, 0o750);
        let record = inbox.join(name);
        assert_eq!(record.metadata()?.mode() & 0o777, 0o640);
        assert_eq!(record.metadata()?.gid(), s.gid);
        assert!(!s.state.to_string().contains("fixture"));
        for n in ["../123.json", "123", "foo.json", ".json", "123.json.json"] {
            assert!(request(&mut s, format!("sms-ack {n}\n").as_bytes())?.starts_with("error:"));
        }
        assert!(original.is_file() && record.is_file());
        assert_eq!(
            request(&mut s, format!("sms-ack {name}\n").as_bytes())?,
            format!("ok {name}\n")
        );
        assert!(!record.exists());
        Ok(())
    }
    #[test]
    fn fault_replies_expose_codes_without_backend_values() -> Result<()> {
        let (_tmp, mut s) = owner()?;
        s.message("busy", notice!("connecting"));
        s.error(&anyhow::anyhow!("not-for-output"));
        assert!(!s.state.to_string().contains("not-for-output"));
        assert_eq!(s.state["busy_code"], "connecting");
        assert_eq!(s.state["error_code"], "unexpected");
        assert!(request(&mut s, b"sms-send 123 ###\n")?.starts_with("error:"));
        assert_eq!(s.state["error_code"], "bad_text");
        Ok(())
    }
}
