//! The private control channel may return numbers. The world-readable
//! status file only receives a call ID and its state.
use crate::{
    ari::*,
    carrier::{IsimIdentity, Plmn, Subscription},
    notice::notice,
    sms,
    sys::{now, wall_time},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const PRIORITY: &[&str] = &[
    "incoming",
    "active",
    "alerting",
    "dialing",
    "connecting",
    "held",
    "ending",
];
pub type Calls = BTreeMap<u16, Value>;

pub fn current(calls: &Calls) -> Option<&Value> {
    PRIORITY
        .iter()
        .find_map(|&state| calls.values().find(|call| call["state"] == state))
}

pub fn update(calls: &mut Calls, f: &Frame) -> Option<Value> {
    let &[id] = f.get(2) else { return None };
    let key = id as u16;
    let prev = calls.get(&key);
    let mut call = prev.cloned().unwrap_or_else(|| {
        json!({"id":id,"direction":null,"state":null,"number":"",
        "status":null,"cause":null,"since":wall_time()})
    });
    let mut number = &[][..];
    match f.key.1 {
        775 => {
            call["direction"] = json!("incoming");
            if call["state"].is_null() {
                call["state"] = json!("incoming");
            }
            number = f.get(4);
        }
        783 => {
            let status = f.num(3)?;
            call["status"] = json!(status);
            let (direction, state) = match status {
                0 | 2 | 9 => ("outgoing", "dialing"),
                1 => ("outgoing", "alerting"),
                3 => ("outgoing", "active"),
                4..=6 | 10 => ("incoming", "incoming"),
                7 => ("incoming", "connecting"),
                8 => ("incoming", "active"),
                11 | 21 => ("", "ended"),
                12 => ("", "held"),
                13 => ("", "active"),
                19 | 20 => ("", "ending"),
                _ => ("", ""),
            };
            if !direction.is_empty() && call["direction"].is_null() {
                call["direction"] = json!(direction);
            }
            if !state.is_empty() {
                call["state"] = json!(state);
            }
            number = f.get(5);
        }
        772 => call["state"] = json!("active"),
        774 => {
            call["state"] = json!("ended");
            call["cause"] = json!(f.num(3));
        }
        _ => return None,
    }
    if call["number"] == "" {
        call["number"] = json!(String::from_utf8_lossy(
            number.split(|&b| b == 0).next().unwrap_or_default()
        ));
    }
    if prev.is_none() && matches!(call["state"].as_str(), Some("ending" | "ended")) {
        return None;
    }
    let changed =
        prev.is_none_or(|p| p["direction"] != call["direction"] || p["state"] != call["state"]);
    if call["state"] == "ended" {
        calls.remove(&key);
    } else {
        calls.insert(key, call.clone());
    }
    changed.then(|| {
        json!({"event":"call","id":id,"direction":call["direction"],
        "state":call["state"],"number":call["number"],"cause":call["cause"]})
    })
}

pub fn dial_number(raw: &str) -> Result<String> {
    let digits = raw.replace([' ', '-', '(', ')', '.'], "");
    ensure!(
        (1..=40).contains(&digits.len())
            && digits != "+"
            && digits.bytes().enumerate().all(|(i, b)| b.is_ascii_digit()
                || matches!(b, b'*' | b'#')
                || (b == b'+' && i == 0)),
        notice!("bad_number")
    );
    ensure!(
        !matches!(
            digits.trim_start_matches('+'),
            "112"
                | "911"
                | "999"
                | "000"
                | "08"
                | "110"
                | "118"
                | "119"
                | "122"
                | "155"
                | "156"
                | "177"
        ),
        notice!("emergency_unsupported")
    );
    Ok(digits)
}

pub fn tones(text: &str) -> Result<String> {
    let digits = text.to_ascii_uppercase();
    ensure!(
        (1..=32).contains(&digits.len())
            && digits.bytes().all(|b| b"0123456789*#ABCD".contains(&b)),
        notice!("bad_dtmf")
    );
    Ok(digits)
}

fn audio(port: &mut impl Radio) {
    // TTY off, then select the baseband's default I2S voice device.
    if port
        .ask((2, 268), ints(&[(1, 0), (3, 0)]))
        .and_then(|_| port.ask((60, 257), vec![tv(1, [0; 2], 0), tv(2, [0; 2], 0)]))
        .is_err()
    {
        eprintln!("cellular voice device unavailable");
    }
}
fn result(reply: &Frame, tag: u16, code: &'static str) -> Result<()> {
    if reply.num(tag) != Some(0) {
        let show = |i| {
            reply
                .num(i)
                .map_or_else(|| "-".to_string(), |v| v.to_string())
        };
        bail!(notice!(code, show(tag), show(tag + 1)));
    }
    Ok(())
}
pub fn dial(port: &mut impl Radio, raw: &str) -> Result<String> {
    let mut number = dial_number(raw)?.into_bytes();
    number.resize(82, 0);
    audio(port);
    let reply = port.request(
        (2, 257),
        vec![int(1, 0), int(3, 0), field(4, number), int(6, 0)],
        15.0,
    )?;
    result(&reply, 4, "dial_failed")?;
    let &[id] = reply.get(3) else {
        bail!("invalid call ID")
    };
    Ok(format!("call={id}"))
}
pub fn action(port: &mut impl Radio, answer: bool, id: u8) -> Result<String> {
    if answer {
        audio(port);
        result(
            &port.ask((2, 259), vec![int(1, 0), field(3, [id])])?,
            4,
            "answer_failed",
        )?;
    } else {
        result(
            &port.ask((2, 258), vec![int(1, 0), int(3, 0), field(4, [id])])?,
            5,
            "hang_up_failed",
        )?;
    }
    Ok(format!("call={id}"))
}

pub const SEND: Key = (4, 262);
/// A message in the parts that the network takes one by one.
pub struct Message {
    parts: Vec<Vec<u8>>,
    reference: u8,
    refs: Vec<String>,
}
impl Message {
    pub fn new(port: &mut impl Radio, reference: u8, number: &str, text: &str) -> Result<Self> {
        ensure!(!text.is_empty(), notice!("empty_message"));
        // Always obtain the current card's service centre. No cached SIM data
        // can leak across a modem detach or a SIM replacement.
        let reply = port.ask((4, 266), vec![int(1, 0), field(3, [1])])?;
        ensure!(reply.require(3)? == 0, notice!("smsc_unreadable"));
        let smsc = sms::centre(reply.get(5))?;
        Ok(Self {
            parts: sms::containers(number, text, reference, &smsc)?,
            reference,
            refs: Vec::new(),
        })
    }
    /// The request for the next part, if there is one left.
    pub fn part(&self) -> Option<Vec<Field>> {
        let i = self.refs.len();
        Some(vec![
            int(1, 0),
            field(3, self.parts.get(i)?.clone()),
            int(4, 0),
            int(5, 0),
            field(6, [0]),
            int(7, 0),
            int(8, 0),
            field(9, [i as u8 + 1, self.reference]),
        ])
    }
    pub fn sent(&mut self, reply: &Frame) -> Result<()> {
        let rc = reply.require(3)?;
        ensure!(
            matches!(rc, 0 | 541),
            notice!("sms_failed", self.refs.len() + 1, self.parts.len(), rc)
        );
        let number = reply.get(4).first().copied().unwrap_or(0);
        self.refs.push(number.to_string());
        Ok(())
    }
    pub fn result(&self) -> String {
        format!("reference={}", self.refs.join(","))
    }
}

fn read_sim(port: &mut impl Radio, id: u16) -> Option<Vec<u8>> {
    let mut path = [0; 10];
    path[..2].copy_from_slice(&0x7fffu16.to_le_bytes());
    let reply = port
        .ask(
            (11, 274),
            vec![
                int(1, 0),
                field(4, [0]),
                field(5, id.to_le_bytes()),
                field(6, path),
                int(7, 0),
            ],
        )
        .ok()?;
    if !reply.distinct() || word(reply.get(3), 0).ok()? != 0 {
        return None;
    }
    let data = reply.get(4);
    let len = u16::from_le_bytes(data.get(..2)?.try_into().ok()?) as usize;
    Some(data.get(4..4 + len)?.to_vec())
}

/// What the modem says about the SIM, with the identity of the subscriber. The
/// XMM7560 leaves that out, so it comes from the card then. The file (EF_IMSI,
/// TS 31.102) and the field have the same layout.
pub fn card(port: &mut impl Radio, seconds: f64) -> Result<Frame> {
    let mut f = port.request((11, 258), vec![int(1, 0)], seconds)?;
    if f.num(3) == Some(5) && !f.fields.iter().any(|v| v.tag == 15) {
        if let Some(id) = read_sim(port, 0x6f07) {
            f.fields.push(field(15, id));
        }
    }
    Ok(f)
}

pub(crate) fn apdu_channel(
    port: &mut impl Radio,
    ch: u32,
    apdu: &[u8],
) -> Option<(Vec<u8>, [u8; 2])> {
    if apdu.len() > 264 {
        return None;
    }
    let mut cmd = [0u8; 272];
    cmd[4..8].copy_from_slice(&(apdu.len() as u32).to_le_bytes());
    cmd[8..8 + apdu.len()].copy_from_slice(apdu);
    let args = vec![
        int(1, 0),
        int(3, ch),
        field(4, [0]),
        field(5, 0u16.to_le_bytes()),
        field(6, [0u8; 10]),
        field(7, &cmd[..]),
    ];
    let reply = port.request((11, 257), args, 5.).ok()?;
    let data = reply.get(9);
    if data.len() < 0x20c {
        return None;
    }
    let length = word(data, 0x208).ok()? as usize;
    if length < 2 || 0x20c + length > data.len() {
        return None;
    }
    let body = &data[0x20c..0x20c + length - 2];
    let sw = [data[0x20c + length - 2], data[0x20c + length - 1]];
    Some((body.to_vec(), sw))
}

// ETSI TS 102 221, table 13.2. Read the AID inside the application template.
fn isim_aid(row: &[u8]) -> Option<&[u8]> {
    let (len, tail) = match row {
        [0x61, len @ 0..=127, tail @ ..] | [0x61, 0x81, len @ 128..=255, tail @ ..] => (*len, tail),
        _ => return None,
    };
    let template = tail.get(..usize::from(len))?;
    let [0x4f, size @ 7..=16, body @ ..] = template else {
        return None;
    };
    let aid = body.get(..usize::from(*size))?;
    aid.starts_with(&[0xa0, 0, 0, 0, 0x87, 0x10, 0x04])
        .then_some(aid)
}

fn directory_payload(reply: &Frame) -> Option<&[u8]> {
    // The modem can return stale bytes alongside a failed file operation.
    (reply.distinct() && reply.num(3) == Some(0)).then(|| reply.get(9))
}

fn directory_layout(reply: &Frame) -> Option<(u8, usize)> {
    let data = directory_payload(reply)?;
    let [1, 0, 0, 0, kind, _, lo, hi, count @ 1..=254, ..] = data else {
        return None;
    };
    let size = usize::from(u16::from_le_bytes([*lo, *hi]));
    // EF_DIR is a linear fixed file. Each record has the same length.
    (kind & 0x3f == 2 && (1..=255).contains(&size)).then_some((*count, size))
}

/// Locate the 3GPP ISIM application AID (A0 00 00 00 87 10 04 ...) in EF_DIR (3F00/2F00).
pub(crate) fn find_isim_aid(port: &mut impl Radio) -> Option<Vec<u8>> {
    let mut path_mf = [0u8; 10];
    path_mf[..2].copy_from_slice(&0x3f00u16.to_le_bytes());
    let file = vec![
        int(1, 0),
        field(4, [0]),
        field(5, 0x2f00u16.to_le_bytes()),
        field(6, path_mf),
    ];
    // Share one request budget across the directory. Keep the original
    // six-record probe for modems that cannot report the file layout.
    let deadline = now() + 5.;
    let layout = port
        .request((11, 262), file.clone(), 1.)
        .ok()
        .and_then(|reply| directory_layout(&reply));
    for rec in 1..=layout.map_or(6, |(count, _)| count) {
        let remaining = deadline - now();
        if remaining <= 0. {
            break;
        }
        let mut mode = [0u8; 12];
        mode[0] = rec;
        mode[4] = 4;
        let mut args = file.clone();
        args.push(field(7, mode));
        let reply = port.request((11, 272), args, remaining).ok()?;
        let Some([_, _, _, _, lo, hi, data @ ..]) = directory_payload(&reply) else {
            continue;
        };
        let n = usize::from(u16::from_le_bytes([*lo, *hi]));
        if n > 255 || layout.is_some_and(|(_, size)| n != size) {
            continue;
        }
        if let Some(aid) = data.get(..n).and_then(isim_aid) {
            return Some(aid.to_vec());
        }
    }
    None
}

/// Open an ISO-7816 logical channel, select the ISIM application, run `f`, and
/// always close the opened channel afterwards.
pub(crate) fn with_isim_channel<P: Radio, T, E>(
    port: &mut P,
    aid: &[u8],
    unavailable: E,
    unsupported: E,
    f: impl FnOnce(&mut P, u8, u8) -> std::result::Result<T, E>,
) -> std::result::Result<T, E> {
    let Some((ch_body, ch_sw)) = apdu_channel(port, 0, &[0x00, 0x70, 0x00, 0x00, 0x01]) else {
        return Err(unavailable);
    };
    if !matches!(ch_sw[0], 0x90 | 0x91) || ch_body.len() != 1 || !(1..=19).contains(&ch_body[0]) {
        return Err(unavailable);
    }
    let ch = ch_body[0];
    // ETSI TS 102 221 section 10.1.1 logical-channel class byte.
    let cla = if ch < 4 { ch } else { 0x40 | (ch - 4) };
    let result = (|| {
        let mut sel = vec![cla, 0xa4, 0x04, 0x04, aid.len() as u8];
        sel.extend_from_slice(aid);
        let Some((_, sw)) = apdu_channel(port, u32::from(ch), &sel) else {
            return Err(unavailable);
        };
        if !matches!(sw[0], 0x90 | 0x91 | 0x61) {
            return Err(unsupported);
        }
        f(port, ch, cla)
    })();
    let _ = apdu_channel(port, 0, &[0x00, 0x70, 0x80, ch, 0x00]);
    result
}

fn parse_isim_tlv80(raw: &[u8]) -> Option<String> {
    if raw.len() < 2 || raw[0] != 0x80 {
        return None;
    }
    let n = usize::from(raw[1]);
    let s = std::str::from_utf8(raw.get(2..2 + n)?).ok()?.trim();
    if s.is_empty() || s.len() > 255 || !s.is_ascii() {
        return None;
    }
    if s.bytes().any(|b| b < 0x21 || b >= 0x7f || b == b'"') {
        return None;
    }
    Some(s.to_owned())
}

/// Read EF_DOMAIN (6F03), EF_IMPI (6F02), and EF_IMPU[1] (6F04) from the card's
/// ISIM application, if one is present.
pub(crate) fn read_isim(port: &mut impl Radio) -> Option<IsimIdentity> {
    let aid = find_isim_aid(port)?;
    with_isim_channel(port, &aid, (), (), |port, ch, cla| {
        let read_apdu = |port: &mut _, mut apdu: Vec<u8>| -> Option<Vec<u8>> {
            let (mut body, mut sw) = apdu_channel(port, u32::from(ch), &apdu)?;
            if sw[0] == 0x6c {
                *apdu.last_mut().unwrap() = sw[1];
                (body, sw) = apdu_channel(port, u32::from(ch), &apdu)?;
            }
            if sw[0] == 0x61 {
                (body, sw) = apdu_channel(port, u32::from(ch), &[cla, 0xc0, 0x00, 0x00, sw[1]])?;
            }
            matches!(sw[0], 0x90 | 0x91).then_some(body)
        };
        let (_, sw) = apdu_channel(
            port,
            u32::from(ch),
            &[cla, 0xa4, 0x00, 0x04, 0x02, 0x6f, 0x03],
        )
        .ok_or(())?;
        if !matches!(sw[0], 0x90 | 0x91 | 0x61) {
            return Err(());
        }
        let domain =
            parse_isim_tlv80(&read_apdu(port, vec![cla, 0xb0, 0x00, 0x00, 0x00]).ok_or(())?)
                .ok_or(())?;

        let (_, sw) = apdu_channel(
            port,
            u32::from(ch),
            &[cla, 0xa4, 0x00, 0x04, 0x02, 0x6f, 0x02],
        )
        .ok_or(())?;
        if !matches!(sw[0], 0x90 | 0x91 | 0x61) {
            return Err(());
        }
        let impi = parse_isim_tlv80(&read_apdu(port, vec![cla, 0xb0, 0x00, 0x00, 0x00]).ok_or(())?)
            .ok_or(())?;

        let (_, sw) = apdu_channel(
            port,
            u32::from(ch),
            &[cla, 0xa4, 0x00, 0x04, 0x02, 0x6f, 0x04],
        )
        .ok_or(())?;
        if !matches!(sw[0], 0x90 | 0x91 | 0x61) {
            return Err(());
        }
        let impu = parse_isim_tlv80(&read_apdu(port, vec![cla, 0xb2, 0x01, 0x04, 0x00]).ok_or(())?)
            .ok_or(())?;

        if !impi.contains('@') || !impu.starts_with("sip:") {
            return Err(());
        }
        Ok(IsimIdentity { domain, impi, impu })
    })
    .ok()
}

pub(crate) fn read_ehplmn(port: &mut impl Radio) -> Vec<Plmn> {
    read_sim(port, 0x6fd9)
        .map(|raw| Plmn::parse_ehplmn(&raw))
        .unwrap_or_default()
}

pub fn subscription(port: &mut impl Radio, f: &Frame) -> Result<Subscription> {
    ensure!(f.distinct() && f.num(3) == Some(5), "usim-unavailable");
    let admin = read_sim(port, 0x6fad).context("sip-identity")?;
    Subscription::from_sim(f, &admin)
}

pub fn sim(port: &mut impl Radio) -> Result<String> {
    let f = card(port, 12.)?;
    let ready = f.distinct() && f.num(3) == Some(5);
    let home = subscription(port, &f).ok().map(|s| s.home.key());
    let spn = if ready {
        read_sim(port, 0x6f46).unwrap_or_default()
    } else {
        Vec::new()
    };
    let show = |tag| word(f.get(tag), 0).map_or_else(|_| "-".to_owned(), |n| n.to_string());
    let mut out = format!(
        "sim_state={} card_type={} sim_indicator={} pin1_state={}",
        show(3),
        show(4),
        show(17),
        show(19)
    );
    if let [a, b, c, d, ..] = f.get(21) {
        out.push_str(&format!(" retries=pin1:{a},pin2:{b},puk1:{c},puk2:{d}"));
    }
    out.push_str(&format!(
        " init_cause={} sim_cause={} operator={}",
        show(27),
        show(28),
        home.as_deref().unwrap_or("-")
    ));
    let name: String = spn
        .iter()
        .skip(1)
        .filter(|&&b| b != 255)
        .map(|&b| b as char)
        .filter(|c| !c.is_control())
        .collect();
    if !name.trim().is_empty() {
        out.push_str(&format!(" spn={}", name.trim().replace(' ', "_")));
    }
    Ok(out)
}

/// The call with this ID, or the first one in the order of `states`.
pub fn select(calls: &Calls, id: Option<&str>, states: &[&str]) -> Result<u8> {
    let id = match id {
        Some(s) => s.parse::<u16>().ok().filter(|id| {
            calls
                .get(id)
                .is_some_and(|c| states.iter().any(|&s| c["state"] == s))
        }),
        None => states
            .iter()
            .find_map(|&s| calls.iter().find(|(_, c)| c["state"] == s))
            .map(|(&id, _)| id),
    };
    id.and_then(|n| u8::try_from(n).ok())
        .context(notice!("no_call"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numbers_and_tones() {
        for invalid in ["+1+2", "X", "911", "1-1-2", "+112", "(155)", ""] {
            assert!(dial_number(invalid).is_err());
        }
        assert_eq!(dial_number("(555) 0123").unwrap(), "5550123");
        assert_eq!(tones("1a#").unwrap(), "1A#");
        assert!(tones(&"1".repeat(33)).is_err());
    }
    #[test]
    fn call_tracking() {
        let mut calls = Calls::new();
        let frame = |m, id, status| Frame {
            key: (2, m),
            seq: 0,
            trx: 0,
            fields: vec![field(2, [id]), int(3, status), field(4, b"555\0".to_vec())],
        };
        assert_eq!(
            update(&mut calls, &frame(775, 4, 0)).unwrap()["number"],
            "555"
        );
        assert!(update(&mut calls, &frame(775, 4, 0)).is_none());
        update(&mut calls, &frame(783, 2, 3));
        assert_eq!(current(&calls).unwrap()["id"], 4);
        update(&mut calls, &frame(783, 4, 11));
        assert!(update(&mut calls, &frame(774, 4, 0)).is_none());
        assert_eq!(current(&calls).unwrap()["id"], 2);
        assert_eq!(select(&calls, None, &["active"]).unwrap(), 2);
        assert!(select(&calls, Some("256"), PRIORITY).is_err());
    }
}

#[cfg(test)]
mod service_tests {
    use super::*;
    #[test]
    fn answer_only_that_ringing_call() {
        let calls = Calls::from([
            (1, json!({"state":"active"})),
            (2, json!({"state":"incoming"})),
        ]);
        assert!(select(&calls, Some("1"), &["incoming"]).is_err());
        assert_eq!(select(&calls, None, &["incoming"]).unwrap(), 2);
        assert_eq!(select(&calls, None, PRIORITY).unwrap(), 2);
        assert_eq!(select(&calls, Some("1"), PRIORITY).unwrap(), 1);
        assert!(select(&calls, Some("3"), PRIORITY).is_err());
        assert!(dial_number("+").is_err());
    }
    /// The service does the same, but goes on with its work in between.
    fn send(port: &mut impl Radio, reference: u8, number: &str, text: &str) -> Result<String> {
        let mut message = Message::new(port, reference, number, text)?;
        while let Some(fields) = message.part() {
            message.sent(&port.request(SEND, fields, 60.)?)?;
        }
        Ok(message.result())
    }
    struct Fake {
        asked: Vec<(Key, Vec<Field>)>,
        responses: std::collections::VecDeque<Vec<Field>>,
    }
    impl Radio for Fake {
        fn port(&mut self) -> Result<&mut Port> {
            bail!("unexpected device request")
        }
        fn request(&mut self, key: Key, fields: Vec<Field>, _: f64) -> Result<Frame> {
            self.asked.push((key, fields));
            Ok(Frame {
                key: (key.0, key.1 + 256),
                seq: 0,
                trx: 0,
                fields: self
                    .responses
                    .pop_front()
                    .expect("unexpected extra request"),
            })
        }
    }
    #[test]
    fn outbound_messages_stop_on_first_refusal() -> Result<()> {
        let mut fake = Fake {
            asked: vec![],
            responses: [
                vec![int(3, 0), field(5, b"+15550100000\0")],
                vec![int(3, 541), field(4, [5])],
                vec![int(3, 42)],
            ]
            .into(),
        };
        let error = send(&mut fake, 7, "123", &"a".repeat(310)).unwrap_err();
        assert_eq!(
            error.downcast_ref::<crate::notice::Notice>().unwrap().code,
            "sms_failed"
        );
        assert_eq!(fake.asked.len(), 3);
        for (i, (key, fields)) in fake.asked.iter().skip(1).enumerate() {
            assert_eq!(*key, (4, 262));
            assert_eq!(fields[1].data.len(), 184);
            assert_eq!(fields.last().unwrap().data, [i as u8 + 1, 7]);
        }
        assert!(fake.responses.is_empty());
        Ok(())
    }
    #[test]
    fn emergency_numbers_never_reach_audio_or_radio() {
        let mut fake = Fake {
            asked: vec![],
            responses: Default::default(),
        };
        for n in [
            "112", "911", "999", "000", "08", "110", "118", "119", "122", "155", "156", "177",
        ] {
            for text in [n.to_string(), format!("+{n}")] {
                assert!(dial(&mut fake, &text).is_err());
            }
        }
        assert!(fake.asked.is_empty());
    }
    #[test]
    fn call_sequence_and_response_layout() -> Result<()> {
        let mut fake = Fake {
            asked: vec![],
            responses: [
                vec![],
                vec![],
                vec![int(4, 0), field(3, [9])],
                vec![int(5, 1), int(6, 39)],
            ]
            .into(),
        };
        assert_eq!(dial(&mut fake, "(555) 010-0000")?, "call=9");
        let e = action(&mut fake, false, 9).unwrap_err();
        assert_eq!(
            e.downcast_ref::<crate::notice::Notice>().unwrap().args,
            ["1", "39"]
        );
        assert_eq!(
            fake.asked.iter().map(|v| v.0).collect::<Vec<_>>(),
            [(2, 268), (60, 257), (2, 257), (2, 258)]
        );
        assert!(fake.asked[1].1.iter().all(|v| v.version == 0));
        assert_eq!(fake.asked[2].1[2].data.len(), 82);
        Ok(())
    }
    #[test]
    fn the_card_names_the_subscriber_if_the_modem_does_not() -> Result<()> {
        let state = |n| vec![int(3, n), int(4, 2)];
        let id = [8, 0x09, 0x10, 0x70, 0x11, 0x11, 0x11, 0x11, 0x11];
        let file = [&[9, 0, 0, 0][..], &id].concat();
        let mut fake = Fake {
            asked: vec![],
            responses: [
                state(5),
                vec![int(3, 0), field(4, file)],
                vec![int(3, 0), field(4, [4, 0, 0, 0, 0, 0, 0, 2])],
                // The card refuses.
                state(5),
                vec![int(3, 1)],
                // It waits for its PIN.
                state(2),
            ]
            .into(),
        };
        let f = card(&mut fake, 1.)?;
        assert_eq!(fake.asked[1].1[2].data, 0x6f07u16.to_le_bytes());
        assert_eq!(subscription(&mut fake, &f)?.home.key(), "001-07");
        for _ in 0..2 {
            assert!(card(&mut fake, 1.)?.get(15).is_empty());
        }
        assert_eq!(fake.asked.len(), 6);
        Ok(())
    }
    #[test]
    fn sim_metadata_contains_no_subscriber_identity() -> Result<()> {
        let mut fake = Fake {
            asked: vec![],
            responses: [
                vec![
                    int(3, 5),
                    int(4, 3),
                    field(15, [8, 0x09, 0x10, 0x70, 0x11, 0x11, 0x11, 0x11, 0x11]),
                    field(21, [3, 3, 10, 10]),
                ],
                vec![int(3, 0), field(4, [4, 0, 0, 0, 0, 0, 0, 2])],
                vec![int(3, 0), field(4, [5, 0, 0, 0, 0, 84, 101, 115, 116])],
            ]
            .into(),
        };
        let report = sim(&mut fake)?;
        assert!(
            report.contains("operator=001-07")
                && !report.contains("11111")
                && report.contains("spn=Test")
        );
        assert_eq!(fake.asked[1].1[2].data, 0x6fadu16.to_le_bytes());
        assert_eq!(fake.asked[2].1[2].data, 0x6f46u16.to_le_bytes());
        Ok(())
    }

    fn apdu_reply(body: &[u8], sw: [u8; 2]) -> Vec<Field> {
        let mut raw = vec![0u8; 0x20c + body.len() + 2];
        raw[0x208..0x20c].copy_from_slice(&((body.len() + 2) as u32).to_le_bytes());
        raw[0x20c..0x20c + body.len()].copy_from_slice(body);
        raw[0x20c + body.len()..0x20c + body.len() + 2].copy_from_slice(&sw);
        vec![field(9, raw)]
    }

    fn tlv80(text: &str) -> Vec<u8> {
        let mut out = vec![0x80, text.len() as u8];
        out.extend_from_slice(text.as_bytes());
        out
    }

    #[test]
    fn reads_isim_identity_over_logical_channel_and_always_closes_it() -> Result<()> {
        let aid = [
            0xa0, 0x00, 0x00, 0x00, 0x87, 0x10, 0x04, 0xff, 0x86, 0xff, 0x00, 0x89,
        ];
        let mut dir = vec![0x61, (aid.len() + 2) as u8, 0x4f, aid.len() as u8];
        dir.extend_from_slice(&aid);
        let mut rec = vec![0u8; 6 + dir.len()];
        rec[4..6].copy_from_slice(&(dir.len() as u16).to_le_bytes());
        rec[6..].copy_from_slice(&dir);

        let domain = tlv80("ims.example.net");
        let impi = tlv80("001070000000000@private.example.net");
        let impu = tlv80("sip:001070000000000@ims.example.net");

        let mut fake = Fake {
            asked: vec![],
            responses: [
                vec![int(3, 1)],                             // No file layout
                vec![int(3, 0), field(9, rec)],              // EF_DIR rec 1
                apdu_reply(&[2], [0x90, 0x00]),              // MANAGE CHANNEL OPEN -> ch 2
                apdu_reply(&[], [0x61, 0x10]),               // SELECT ISIM AID
                apdu_reply(&[], [0x90, 0x00]),               // SELECT EF_DOMAIN
                apdu_reply(&[], [0x6c, domain.len() as u8]), // READ BINARY -> wrong Le
                apdu_reply(&domain, [0x90, 0x00]),           // READ BINARY retry
                apdu_reply(&[], [0x90, 0x00]),               // SELECT EF_IMPI
                apdu_reply(&[], [0x61, impi.len() as u8]),   // READ BINARY -> GET RESPONSE
                apdu_reply(&impi, [0x91, 0x00]),             // GET RESPONSE (SW1=0x91 ok)
                apdu_reply(&[], [0x90, 0x00]),               // SELECT EF_IMPU
                apdu_reply(&impu, [0x90, 0x00]),             // READ RECORD 1
                apdu_reply(&[], [0x90, 0x00]),               // MANAGE CHANNEL CLOSE ch 2
            ]
            .into(),
        };
        let isim = read_isim(&mut fake).expect("expected ISIM identity");
        assert_eq!(isim.domain, "ims.example.net");
        assert_eq!(isim.impi, "001070000000000@private.example.net");
        assert_eq!(isim.impu, "sip:001070000000000@ims.example.net");
        // Verify the last APDU closed channel 2.
        let last = &fake.asked.last().unwrap().1[5].data;
        assert_eq!(&last[8..13], &[0x00, 0x70, 0x80, 2, 0x00]);
        assert!(fake.responses.is_empty());

        // Cards without an ISIM entry in EF_DIR return None cleanly.
        let mut no_isim = Fake {
            asked: vec![],
            responses: std::iter::once(vec![int(3, 1)])
                .chain((0..6).map(|_| vec![int(3, 0), field(9, vec![0; 6])]))
                .collect(),
        };
        assert!(read_isim(&mut no_isim).is_none());
        Ok(())
    }

    const ISIM_TEST_PREFIX: &[u8] = &[0xa0, 0, 0, 0, 0x87, 0x10, 0x04];
    const OTHER_TEST_AID: &[u8] = &[0xa0, 0, 0, 0, 0x87, 0x10, 0x02];

    fn object(tag: u8, value: &[u8]) -> Vec<u8> {
        let mut v = vec![tag, u8::try_from(value.len()).unwrap()];
        v.extend_from_slice(value);
        v
    }

    fn directory_header(count: u8, size: u8) -> Vec<Field> {
        vec![int(3, 0), field(9, [1, 0, 0, 0, 2, 0, size, 0, count])]
    }

    fn directory_record(row: &[u8]) -> Vec<Field> {
        let mut data = vec![0u8; 6];
        data[4..6].copy_from_slice(&(row.len() as u16).to_le_bytes());
        data.extend_from_slice(row);
        vec![int(3, 0), field(9, data)]
    }

    fn directory_lookup(rows: &[Vec<u8>]) -> Option<Vec<u8>> {
        let width = rows.iter().map(Vec::len).max().unwrap();
        let mut fake = Fake {
            asked: vec![],
            responses: std::iter::once(directory_header(rows.len() as u8, width as u8))
                .chain(rows.iter().cloned().map(|mut row| {
                    row.resize(width, 0xff);
                    directory_record(&row)
                }))
                .collect(),
        };
        let found = find_isim_aid(&mut fake);
        assert_eq!(fake.asked[0].0, (11, 262));
        for (index, (key, fields)) in fake.asked.iter().enumerate().skip(1) {
            assert_eq!(*key, (11, 272));
            assert_eq!(fields[4].data[0], index as u8);
        }
        found
    }

    #[test]
    fn isim_respects_the_reported_directory_size_past_record_six() {
        let mut rows = vec![object(0x61, &object(0x4f, OTHER_TEST_AID)); 6];
        rows.push(object(0x61, &object(0x4f, ISIM_TEST_PREFIX)));
        assert_eq!(directory_lookup(&rows), Some(ISIM_TEST_PREFIX.to_vec()));
    }

    #[test]
    fn isim_skips_failed_ambiguous_and_short_directory_replies() {
        let row = object(0x61, &object(0x4f, ISIM_TEST_PREFIX));
        let mut failed = directory_record(&row);
        failed[0] = int(3, 1);
        let mut duplicate = directory_record(&row);
        duplicate.push(int(3, 0));
        let mut card = Fake {
            asked: vec![],
            responses: [
                directory_header(3, row.len() as u8),
                failed,
                duplicate,
                directory_record(&row[..row.len() - 1]),
            ]
            .into(),
        };
        assert_eq!(find_isim_aid(&mut card), None);
        assert!(card.responses.is_empty());
    }

    #[test]
    fn isim_honours_the_record_length_even_when_a_complete_aid_fits() {
        let row = object(0x61, &object(0x4f, ISIM_TEST_PREFIX));
        let mut card = Fake {
            asked: vec![],
            responses: [directory_header(1, 32), directory_record(&row)].into(),
        };
        assert_eq!(find_isim_aid(&mut card), None);
    }

    #[test]
    fn isim_accepts_a_long_template_and_rejects_truncation() {
        let mut row = vec![0x61, 0x81, 128];
        row.extend(object(0x4f, ISIM_TEST_PREFIX));
        row.extend(object(0x73, &[0x37; 117]));
        assert_eq!(isim_aid(&row), Some(ISIM_TEST_PREFIX));
        assert_eq!(isim_aid(&row[..row.len() - 1]), None);
    }

    #[test]
    fn isim_rejects_a_prefix_inside_another_applications_aid() {
        let aid = [OTHER_TEST_AID, &[7], ISIM_TEST_PREFIX].concat();
        let row = object(0x61, &object(0x4f, &aid));
        assert_eq!(directory_lookup(&[row]), None);
    }

    #[test]
    fn isim_ignores_the_same_bytes_in_an_unrelated_field() {
        let mut data = object(0x4f, OTHER_TEST_AID);
        data.extend(object(0x73, &object(0x53, ISIM_TEST_PREFIX)));
        assert_eq!(directory_lookup(&[object(0x61, &data)]), None);
    }

    #[test]
    fn isim_rejects_an_identifier_outside_the_declared_template() {
        let mut row = object(0x61, &object(0x4f, ISIM_TEST_PREFIX));
        row[1] = 4;
        assert_eq!(directory_lookup(&[row]), None);
    }

    #[test]
    fn isim_rejects_a_truncated_template() {
        let mut row = object(0x61, &object(0x4f, ISIM_TEST_PREFIX));
        row[1] += 1;
        assert_eq!(directory_lookup(&[row]), None);
    }

    #[test]
    fn isim_requires_an_application_template() {
        let row = object(0x62, &object(0x4f, ISIM_TEST_PREFIX));
        assert_eq!(directory_lookup(&[row]), None);
    }

    #[test]
    fn isim_skips_a_false_match_and_reads_the_next_record() {
        let mut first = object(0x4f, OTHER_TEST_AID);
        first.extend(object(0x73, &object(0x53, ISIM_TEST_PREFIX)));
        let real = [ISIM_TEST_PREFIX, &[0x02, 0x22]].concat();
        let second = object(0x61, &object(0x4f, &real));
        assert_eq!(
            directory_lookup(&[object(0x61, &first), second]),
            Some(real)
        );
    }

    #[test]
    fn isim_allows_a_valid_identifier_with_a_label_and_padding() {
        let full = [ISIM_TEST_PREFIX, &[0xff; 9]].concat();
        let mut data = object(0x4f, &full);
        data.extend(object(0x50, b"Test"));
        let mut row = object(0x61, &data);
        row.extend([0xff; 8]);
        assert_eq!(directory_lookup(&[row]), Some(full));
    }
}
