use super::*;
use phonenumbers_rs::{
    engine::fullmatch_static,
    format::{format_number, PhoneNumberFormat},
    parse,
    region_meta::{is_valid_region_code, metadata_for_region, region_codes_for_country_code},
    short_number::{is_emergency_number, is_valid_short_number_for_region},
    validation::{is_valid_number, region_code_for_number},
    CountryCodeSource,
};

/// Explicit international numbers bypass the subscriber's dialling plan.
pub(super) fn subscriber_number(value: &[u8]) -> bool {
    value.strip_prefix(b"+").is_some_and(|digits| {
        (7..=15).contains(&digits.len())
            && digits[0] != b'0'
            && digits.iter().all(u8::is_ascii_digit)
    })
}

/// Use the public address selected from the protected registration reply.
/// The visited network and the user interface language may differ from home.
pub(super) fn home_region(identity: &str) -> Option<&'static str> {
    let (scheme, address) = identity.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("sip") && !scheme.eq_ignore_ascii_case("tel") {
        return None;
    }
    let number = address.split(['@', ';']).next()?;
    if !subscriber_number(number.as_bytes()) {
        return None;
    }
    // Most calling codes identify one region. Only shared codes need
    // the full parser and its caches in the registration worker.
    let mut code = 0;
    for digit in number[1..].bytes().take(3) {
        code = code * 10 + u32::from(digit - b'0');
        let region = match region_codes_for_country_code(code) {
            [] => continue,
            [one] => one.region,
            _ => region_code_for_number(&parse(number, None, false).ok()?)?,
        };
        return is_valid_region_code(region).then_some(region);
    }
    None
}

/// Some networks put an optional carrier selection code after the access
/// prefix. Keep the original dial string when more than one split fits.
fn unique_international_target(digits: &str, region: &str, full: &str) -> bool {
    let Some(prefix) = metadata_for_region(region).and_then(|m| m.international_prefix) else {
        return false;
    };
    let mut targets = (1..digits.len()).filter_map(|i| {
        let (access, target) = digits.split_at(i);
        (!target.starts_with('0') && fullmatch_static(prefix, access)).then_some(target)
    });
    targets.next() == full.strip_prefix('+') && targets.next().is_none()
}

fn destination(raw: &str, region: &str) -> Result<String> {
    let number = telephony::dial_number(raw)?;
    if subscriber_number(number.as_bytes()) {
        return Ok(number);
    }
    ensure!(
        is_valid_region_code(region)
            && number.bytes().all(|b| b.is_ascii_digit())
            && !is_emergency_number(&number, region),
        notice!("bad_number")
    );
    let parsed = parse(&number, Some(region), true)
        .ok()
        .context(notice!("bad_number"))?;
    ensure!(
        is_valid_number(&parsed) && !is_valid_short_number_for_region(&parsed, region),
        notice!("bad_number")
    );
    let full = format_number(&parsed, PhoneNumberFormat::E164);
    ensure!(subscriber_number(full.as_bytes()), notice!("bad_number"));
    if parsed.country_code_source == CountryCodeSource::FromNumberWithIdd {
        ensure!(
            unique_international_target(&number, region, &full),
            notice!("bad_number")
        );
    }
    Ok(full)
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
                self.ims.region = v["region"]
                    .as_str()
                    .filter(|s| is_valid_region_code(s))
                    .unwrap_or("")
                    .to_owned();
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
                if self.ims.worker.is_some() && self.ims.access == Some(Access::Lte) {
                    // The worker is carrying audio on LTE already. An
                    // unknown cell is an empty update, never the old BSSID.
                    let cell = self.lte_pani().unwrap_or_default();
                    self.ims
                        .channel()?
                        .send(&[&b"lte-pani "[..], cell.as_bytes()].concat())?;
                }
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
                if self.ims.transfer_at.is_some() && self.ims.transfer["reason"].is_null() {
                    if let Some(reason) = v["reason"].as_str() {
                        self.ims.transfer["reason"] = json!(worker::safe(reason));
                    }
                }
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
            ["dial", number] if subscriber_number(number.as_bytes()) => {
                ensure!(!self.occupied(), notice!("control_busy"));
                self.confirm_ims_card().context(notice!("sim_network"))?;
                ensure!(self.access_ready(), notice!("no_call"));
                self.ims
                    .channel()?
                    .send(format!("dial {number}").as_bytes())?;
                self.ims_event("dialing", number, "outgoing")?;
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
                // Resolve once, before committing to an IMS call. The modem
                // keeps the original input when the destination is uncertain.
                let target = match rest {
                    [number] if self.ims.online.is_some() => {
                        destination(number, &self.ims.region).ok()
                    }
                    _ => None,
                };
                if let Some(number) = target {
                    return self.voice_command(&["dial", &number]).map(Some);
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
    fn the_registered_public_identity_selects_the_home_plan() {
        for (identity, expected) in [
            ("sip:+33123456789@ims.example;user=phone", Some("FR")),
            ("tel:+33612345678", Some("FR")),
            ("SIP:+905012345678@ims.example", Some("TR")),
            ("TEL:+12025550123", Some("US")),
            ("tel:+442079460123", Some("GB")),
            ("tel:+35312345678", Some("IE")),
            ("tel:+79123456789", Some("RU")),
            ("tel:+998901234567", Some("UZ")),
            ("tel:+80012345678", None),
            ("sip:private@ims.example", None),
            ("mailto:+33123456789", None),
            ("tel:0612345678", None),
            ("", None),
        ] {
            assert_eq!(home_region(identity), expected, "{identity}");
        }
    }

    #[test]
    fn national_dialling_follows_the_registered_region() {
        for (region, raw, expected) in [
            ("FR", "01 23 45 67 89", "+33123456789"),
            ("FR", "06 12 34 56 78", "+33612345678"),
            ("FR", "+33 6 12 34 56 78", "+33612345678"),
            ("FR", "+1 (202) 555-0123", "+12025550123"),
            ("FR", "00 1 202 555 0123", "+12025550123"),
            ("US", "011 33 6 12 34 56 78", "+33612345678"),
            ("BO", "+1 649 712 1234", "+16497121234"),
            ("HK", "+93 23 456 7890", "+93234567890"),
            ("US", "5015550123", "+15015550123"),
            ("US", "2025550123", "+12025550123"),
            ("US", "1 (202) 555-0123", "+12025550123"),
            ("CA", "1 (202) 555-0123", "+12025550123"),
            ("TR", "0501 555 01 23", "+905015550123"),
            ("TR", "5015550123", "+905015550123"),
            ("TR", "00905015550123", "+905015550123"),
            ("GB", "020 7946 0100", "+442079460100"),
            ("IT", "02 1234 5678", "+390212345678"),
            ("SM", "0549886377", "+3780549886377"),
            ("HU", "06 20 123 4567", "+36201234567"),
            ("BJ", "0195123456", "+2290195123456"),
            ("AR", "011 15 2345 6789", "+5491123456789"),
            ("RU", "89123456789", "+79123456789"),
            ("TK", "3101", "+6903101"),
            ("", "+44 20 7946 0123", "+442079460123"),
            ("ZZ", "+905015550123", "+905015550123"),
        ] {
            assert_eq!(
                destination(raw, region).as_deref().ok(),
                Some(expected),
                "{region} {raw}"
            );
        }
        for (region, raw) in [
            ("", "5015550123"),
            ("", "05015550123"),
            ("ZZ", "0612345678"),
            ("US", "2021550123"),
            ("US", "12020550123"),
            ("US", "1015550123"),
            ("US", "0033612345678"),
            ("BO", "0016497121234"),
            ("HK", "0093234567890"),
            ("FR", "*100#"),
            ("TR", "155"),
        ] {
            assert!(destination(raw, region).is_err(), "{region} {raw}");
        }
    }

    #[test]
    fn dial_plan_and_safe_stats() {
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
            assert!(destination(s, "US").is_err(), "{s}");
        }
        let mut stats = json!({"codec":"AMR","result":"media","tx":1,"rx":2,"mic":3,"ear":4,
            "reverse":0,"lost":0,"exit":0,"response":200,"extra":"private"});
        assert!(progress(&stats).unwrap().get("extra").is_none());
        stats["rx"] = json!(-1);
        assert!(progress(&stats).is_err());
    }
}
