use super::*;

/// The caller supplies an international number. A subscriber's home
/// network does not determine the destination's country code.
pub(super) fn subscriber_number(value: &[u8]) -> bool {
    value.strip_prefix(b"+").is_some_and(|digits| {
        (7..=15).contains(&digits.len())
            && digits[0] != b'0'
            && digits.iter().all(u8::is_ascii_digit)
    })
}

/// A national number written with a trunk zero. The IMS worker completes it
/// with the subscriber's own country code.
pub(super) fn national_number(value: &[u8]) -> bool {
    matches!(value, [b'0', b'1'..=b'9', rest @ ..]
        if (7..=12).contains(&rest.len()) && rest.iter().all(u8::is_ascii_digit))
}

/// A North American Numbering Plan number (10-digit NXX-NXX-XXXX or 11-digit
/// 1-NXX-NXX-XXXX), completed with +1 for country code 1 subscribers.
fn nanp_number(value: &[u8]) -> bool {
    let local = value.strip_prefix(b"1").unwrap_or(value);
    local.len() == 10
        && matches!(local[0], b'2'..=b'9')
        && matches!(local[3], b'2'..=b'9')
        && local.iter().all(u8::is_ascii_digit)
}

/// The country calling code an international number starts with (ITU-T E.164).
pub(super) fn country_code(digits: &str) -> Option<&str> {
    const TWO: &str = "20 27 30 31 32 33 34 36 39 40 41 43 44 45 46 47 48 49 51 52 53 54 55 56 \
        57 58 60 61 62 63 64 65 66 81 82 84 86 90 91 92 93 94 95 98";
    let size = match digits.as_bytes().first()? {
        b'1' | b'7' => 1,
        b'2'..=b'9' if TWO.split_ascii_whitespace().any(|c| digits.starts_with(c)) => 2,
        b'2'..=b'9' => 3,
        _ => return None,
    };
    digits.get(..size)
}

/// The number as the network addresses it. A national number drops its trunk
/// zero and takes the subscriber's country code. Italy and San Marino keep
/// the zero in the international form, so their national numbers are refused.
pub(super) fn international(number: &str, country: &str) -> Option<String> {
    if subscriber_number(number.as_bytes()) {
        return Some(number.to_owned());
    }
    if country == "1" && nanp_number(number.as_bytes()) {
        let full = if number.len() == 10 {
            format!("+1{number}")
        } else {
            format!("+{number}")
        };
        return subscriber_number(full.as_bytes()).then_some(full);
    }
    let known = !country.is_empty() && !matches!(country, "39" | "378");
    let full = format!("+{country}{}", number.get(1..)?);
    (national_number(number.as_bytes()) && known && subscriber_number(full.as_bytes()))
        .then_some(full)
}

fn destination(raw: &str, nanp: bool) -> Result<String> {
    let n = telephony::dial_number(raw)?;
    ensure!(
        subscriber_number(n.as_bytes())
            || national_number(n.as_bytes())
            || (nanp && nanp_number(n.as_bytes())),
        notice!("bad_number")
    );
    Ok(n)
}

fn progress(v: &Value) -> Result<Value> {
    let result = v["result"].as_str().context("ims-state")?;
    let mut out = json!({});
    ensure!(
        matches!(
            result,
            "waiting"
                | "dialing"
                | "incoming"
                | "alerting"
                | "media"
                | "duplex"
                | "media-incomplete"
                | "no-answer"
                | "unused"
        ) || worker::problem(result),
        "ims-state"
    );
    ensure!(
        matches!(
            v["codec"].as_str(),
            Some("" | "AMR-WB" | "AMR" | "PCMA" | "PCMU")
        ) && v["exit"]
            .as_i64()
            .is_some_and(|n| (-127..=255).contains(&n))
            && v["response"].as_u64().is_some_and(|n| n <= 699),
        "ims-state"
    );
    for k in ["result", "codec", "exit", "response"] {
        out[k] = v[k].clone();
    }
    for k in ["tx", "rx", "mic", "ear", "lost", "reverse"] {
        ensure!(
            v[k].as_u64().is_some_and(|n| n <= u64::from(u32::MAX)),
            "ims-state"
        );
        out[k] = v[k].clone();
    }
    out["ring"] = json!(v["ring"] == true);
    Ok(out)
}

impl Service {
    pub(super) fn ims_event(&mut self, state: &str, number: &str, direction: &str) -> Result<()> {
        let old = self.calls.get(&CALL_ID);
        if state == "ended" && old.is_none() {
            return Ok(());
        }
        if old.is_some_and(|o| o["state"] == state) {
            return Ok(());
        }
        let n = number.strip_prefix('+').unwrap_or(number);
        ensure!(
            matches!(
                state,
                "dialing" | "incoming" | "alerting" | "connecting" | "active" | "ending" | "ended"
            ) && n.len() <= 20
                && n.bytes().all(|b| b.is_ascii_digit()),
            "ims-state"
        );
        let number = old
            .and_then(|o| o["number"].as_str())
            .unwrap_or(number)
            .to_owned();
        let direction = old
            .and_then(|o| o["direction"].as_str())
            .unwrap_or(direction)
            .to_owned();
        ensure!(
            matches!(direction.as_str(), "incoming" | "outgoing"),
            "ims-state"
        );
        let since = old
            .and_then(|o| o["since"].as_f64())
            .unwrap_or_else(wall_time);
        if state == "ended" {
            self.calls.remove(&CALL_ID);
            self.ims.stats = None;
            self.cancel_return("state-changed");
        } else {
            if old.is_none() {
                // CALL_ID is reused. A previous call's routing time and
                // media counters are not evidence of another transfer.
                self.ims.transfer = json!({});
                self.ims.stats = None;
                self.ims.media = json!({});
                self.ims.return_tried = false;
            }
            self.ims.reserved = true;
            self.calls.insert(
                CALL_ID,
                json!({"id":CALL_ID,"number":number,"direction":direction,
              "state":state,"status":null,"cause":null,"since":since}),
            );
        }
        self.call_state();
        let access = self.ims.transport();
        self.state["ims_call"] = json!(if self.state["call_id"] == CALL_ID {
            access
        } else {
            ""
        });
        self.emit(
            &json!({"event":"call","id":CALL_ID,"number":number,"direction":direction,"state":state,
            "cause":null,"bearer":access}),
        );
        Ok(())
    }
    pub(super) fn ims_message(&mut self, v: Value) -> Result<()> {
        match v["kind"].as_str() {
            Some("ready") => {
                self.ims.nanp = v["nanp"] == true;
                self.ims.granted = v["seconds"].as_u64().unwrap_or(0);
                if self.ims.online.is_none() {
                    self.ims.online = Some(boot_time());
                    let (access, granted) = (self.ims.transport(), self.ims.granted);
                    eprintln!("cellular: calls over {access}, registered for {granted} s");
                }
                self.ims.reserved = false;
                if let Some(path) = self.ims.access {
                    self.ims.policy.gate(path).accepted();
                    self.state["ims_blocked"] = self.ims.policy.blocked();
                }
                self.state["ims"] = json!(self.ims.transport());
                self.state["ims_pending"] = json!("");
            }
            Some("renewed") => {
                self.ims.granted = v["seconds"].as_u64().unwrap_or(0);
                self.ims.renewals += 1;
            }
            Some("call") if self.ims.online.is_some() => {
                self.ims_event(
                    v["state"].as_str().context("ims-state")?,
                    v["number"].as_str().context("ims-state")?,
                    v["direction"].as_str().context("ims-state")?,
                )?;
            }
            Some("wifi") => self.return_event(&v)?,
            Some("handover") => {
                let t = self.ims.transfer_at.context("ims-state")?;
                ensure!(
                    matches!(v["result"].as_str(), Some("same-prefix" | "same-address")),
                    "handover-failed"
                );
                self.ims.transfer["result"] = v["result"].clone();
                self.ims.transfer["route_ms"] = json!(((boot_time() - t) * 1000.) as u64);
                self.ims.transfer_at = None;
                self.ims.return_tried = false;
                self.ims.bound = None;
                self.state["ims"] = json!("volte");
                self.state["ims_pending"] = json!("");
                if self.calls.contains_key(&CALL_ID) {
                    self.state["ims_call"] = json!("volte");
                }
                self.ims.stats = None;
            }
            Some("progress") => {
                let media = progress(&v)?;
                let code = &media["exit"];
                if *code != 0 && *code != self.ims.media["exit"] {
                    eprintln!("cellular: a call lost its sound, code {code}");
                }
                self.ims.media = media;
                if v["result"] == "media"
                    && self.state["call"] == "active"
                    && self.ims.transfer["media"].is_null()
                    && matches!(
                        self.ims.transfer["result"].as_str(),
                        Some("same-prefix" | "same-address")
                    )
                {
                    let stats =
                        ["tx", "rx", "mic", "ear"].map(|key| v[key].as_u64().unwrap() as u32);
                    if let Some(old) = self.ims.stats {
                        if old.iter().zip(stats).all(|(&a, b)| b > a) {
                            self.ims.transfer["media"] = json!("two-way");
                        }
                    } else {
                        self.ims.stats = Some(stats);
                    }
                }
            }
            Some("closing") => {
                self.ims_event("ended", "", "")?;
                self.state["ims"] = json!("");
                self.state["ims_pending"] = json!("");
                self.ims.reserved = false;
                if let Some(w) = &mut self.ims.worker {
                    w.finished = true;
                    w.deadline = w.deadline.min(now() + 22.);
                }
            }
            _ => bail!("ims-state"),
        }
        Ok(())
    }
    fn ims_status(&self) -> String {
        let i = &self.ims;
        json!({"volte":i.policy.lte.enabled,"wifi":i.policy.wifi.enabled,
            "registered":self.state["ims"],"pending":self.state["ims_pending"],
            "stopping":i.closing,"blocked":i.policy.blocked(),"last":i.last,"renewals":i.renewals,
            "lifetime":i.granted,"transfer":i.transfer,"uptime":i.online.map_or(0,|t|(boot_time()-t) as u64),
            "media":if self.calls.contains_key(&CALL_ID){i.media.clone()}else{json!({})}})
        .to_string()
    }
    /// Nothing is in the way of a command. A registration that is just
    /// ending gets this long.
    fn signed_off(&mut self, seconds: f64) -> Result<()> {
        if self.ims.closing && !self.occupied() {
            self.sign_off(seconds);
        }
        ensure!(!self.occupied(), notice!("control_busy"));
        Ok(())
    }
    fn preference(&mut self, key: &str, on: bool) -> Result<()> {
        ensure!(self.ims.supported, notice!("no_modem"));
        let path = if key == "wifi" {
            Access::Wifi
        } else {
            Access::Lte
        };
        if self.ims.policy.gate(path).enabled == on {
            return Ok(());
        }
        self.signed_off(24.)?;
        let mut prefs =
            json!({"volte":self.ims.policy.lte.enabled,"wifi":self.ims.policy.wifi.enabled});
        prefs[key] = json!(on);
        write_json(&self.storage.join("ims.json"), &prefs, 0o600)?;
        let gate = self.ims.policy.gate(path);
        gate.enabled = on;
        if on {
            gate.reset();
        }
        self.ims.probe_at = 0.;
        self.state[format!("ims_{key}")] = json!(on);
        self.state["ims_blocked"] = self.ims.policy.blocked();
        self.reconcile()
    }
    fn voice_command(&mut self, w: &[&str]) -> Result<String> {
        ensure!(
            self.ims.online.is_some()
                && !self.ims.closing
                && self.ims.worker.as_ref().is_some_and(|w| !w.finished),
            notice!("no_call")
        );
        let call = self.calls.get(&CALL_ID);
        match w {
            ["dial", number] => {
                ensure!(!self.occupied(), notice!("control_busy"));
                let number = destination(number, self.ims.nanp)?;
                self.confirm_ims_card().context(notice!("sim_network"))?;
                ensure!(self.access_ready(), notice!("no_call"));
                self.ims
                    .channel()?
                    .send(format!("dial {number}").as_bytes())?;
                self.ims_event("dialing", &number, "outgoing")?;
            }
            [op @ ("answer" | "hang-up"), rest @ ..]
                if call.is_some() && (rest.is_empty() || rest == ["256"]) =>
            {
                let answer = *op == "answer";
                ensure!(
                    !answer || call.unwrap()["state"] == "incoming",
                    notice!("no_call")
                );
                if answer {
                    // Without a modem nobody can be asked about the SIM, and
                    // the call is still the one that this SIM registered for.
                    if self.port.is_some() && !self.start.doubtful() {
                        self.confirm_ims_card().context(notice!("sim_network"))?;
                    }
                    ensure!(self.access_ready(), notice!("no_call"));
                }
                self.ims.channel()?.send(op.as_bytes())?;
                self.ims_event(if answer { "connecting" } else { "ending" }, "", "")?;
            }
            ["dtmf", digits] if call.is_some_and(|v| v["state"] == "active") => {
                self.ims
                    .channel()?
                    .send(format!("dtmf {}", telephony::tones(digits)?).as_bytes())?;
            }
            _ => bail!(notice!("no_call")),
        }
        Ok(format!("call={CALL_ID}"))
    }
    pub(in crate::service) fn ims_command(&mut self, w: &[&str]) -> Result<Option<String>> {
        match w {
            ["ims", "status"] => return Ok(Some(self.ims_status())),
            ["ims", key @ ("volte" | "wifi"), val @ ("on" | "off")] => {
                self.preference(key, *val == "on")?;
                return Ok(Some(String::new()));
            }
            ["dial", rest @ ..] => {
                // Between two registrations the modem places the call. That
                // does not wait long for the network to confirm the end of
                // the first one.
                self.signed_off(2.)?;
                // IMS takes international numbers, national numbers with a
                // trunk zero and bare NANP numbers on a +1 line. Leave all
                // other forms to the modem's circuit-switched call control.
                let subscriber =
                    matches!(rest, [number] if destination(number, self.ims.nanp).is_ok());
                if self.ims.online.is_some() && subscriber {
                    return self.voice_command(w).map(Some);
                }
            }
            [op @ ("dtmf" | "answer" | "hang-up"), rest @ ..]
                if self.calls.contains_key(&CALL_ID) =>
            {
                // A call through the modem may ring at the same time.
                let current = telephony::current(&self.calls).map(|c| &c["id"]);
                let other = *op != "dtmf"
                    && match rest {
                        [] => current != Some(&json!(CALL_ID)),
                        [id] => *id != "256",
                        _ => false,
                    };
                // There is only one microphone.
                ensure!(
                    *op != "answer" || self.modem_calls() == 0,
                    notice!("sim_busy")
                );
                if !other {
                    return self.voice_command(w).map(Some);
                }
            }
            ["answer" | "hang-up", "256"] => bail!(notice!("no_call")),
            [op @ ("data" | "on" | "off" | "toggle" | "max" | "lte" | "3g"), ..] => {
                self.signed_off(24.)?;
                if self.ims.access.is_some()
                    && !(self.ims.access == Some(Access::Wifi)
                        && matches!(*op, "data" | "on" | "off" | "toggle"))
                {
                    self.close_ims();
                    ensure!(!self.occupied(), notice!("control_busy"));
                }
            }
            _ => {}
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_nanp_lines_accept_bare_nanp_numbers_over_ims() {
        for number in ["2025550123", "12025550123"] {
            assert!(destination(number, false).is_err());
            assert!(destination(number, true).is_ok());
            assert_eq!(international(number, "1").as_deref(), Some("+12025550123"));
            for cc in ["", "90", "44"] {
                assert!(international(number, cc).is_none());
            }
        }
        for number in [
            "2020550123",
            "2021550123",
            "12020550123",
            "12021550123",
            "11155501234",
            "202555012",
            "20255501234",
        ] {
            assert!(destination(number, true).is_err());
            assert!(international(number, "1").is_none());
        }
        for nanp in [false, true] {
            for number in ["+12025550123", "+905015550123", "05015550123"] {
                assert_eq!(destination(number, nanp).unwrap(), number);
            }
            for number in ["112", "911", "*123#", "5550123"] {
                assert!(destination(number, nanp).is_err());
            }
        }
    }
    #[test]
    fn dial_plan_and_safe_stats() {
        assert_eq!(
            destination("+1 (202) 555-0123", false).unwrap(),
            "+12025550123"
        );
        assert_eq!(destination("0501 555 01 23", false).unwrap(), "05015550123");
        assert!(destination("00905015550123", false).is_err());
        assert_eq!(destination("5015550123", true).unwrap(), "5015550123");
        assert_eq!(
            destination("1 (202) 555-0123", true).unwrap(),
            "12025550123"
        );
        assert!(destination("1015550123", true).is_err());
        assert_eq!(
            international("5015550123", "1").as_deref(),
            Some("+15015550123")
        );
        assert_eq!(
            international("12025550123", "1").as_deref(),
            Some("+12025550123")
        );
        assert!(international("5015550123", "90").is_none());
        assert!(international("5015550123", "").is_none());
        for (number, code) in [
            ("12025550123", "1"),
            ("79161234567", "7"),
            ("905015550123", "90"),
            ("442079460123", "44"),
            ("3531234567", "353"),
            ("9981234567", "998"),
        ] {
            assert_eq!(country_code(number), Some(code));
        }
        assert_eq!(country_code("0123"), None);
        assert_eq!(
            international("05015550123", "90").as_deref(),
            Some("+905015550123")
        );
        assert_eq!(
            international("+905015550123", "").as_deref(),
            Some("+905015550123")
        );
        for (number, country) in [
            ("05015550123", ""),
            ("0612345678", "39"),
            ("155", "90"),
            ("*100#", "90"),
        ] {
            assert!(international(number, country).is_none());
        }
        assert_eq!(
            destination("+44 20 7946 0123", false).unwrap(),
            "+442079460123"
        );
        assert_eq!(destination("020 7946 0100", false).unwrap(), "02079460100");
        for s in [
            "112",
            "911",
            "00",
            "5551234",
            "+112",
            "+0123456789",
            "+1234567#",
            "+1234567890123456",
        ] {
            assert!(destination(s, false).is_err());
        }
        let mut stats = json!({"codec":"AMR","result":"media","tx":1,"rx":2,"mic":3,"ear":4,
            "reverse":0,"lost":0,"exit":0,"response":200,"extra":"private"});
        assert!(progress(&stats).unwrap().get("extra").is_none());
        stats["rx"] = json!(-1);
        assert!(progress(&stats).is_err());
    }
}
