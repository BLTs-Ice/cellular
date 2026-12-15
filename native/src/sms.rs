//! SMS-SUBMIT, DELIVER and STATUS-REPORT (3GPP TS 23.040). The ARI
//! container carries a variable-length service centre address.
use crate::{
    alphabet::*,
    ari::*,
    notice::notice,
    sys::{atomic, wall_time},
};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

fn gsm(c: char) -> Option<Vec<u8>> {
    if let Some(i) = GSM7.chars().position(|x| x == c && c != '\x1b') {
        Some(vec![i as u8])
    } else {
        GSM7_EXT
            .iter()
            .find(|t| t.1 == c)
            .map(|&(i, _)| vec![27, i])
    }
}

fn pack(septets: &[u8], fill: usize) -> Vec<u8> {
    let mut bits = 0u16;
    let mut n = fill;
    let mut out = Vec::new();
    for &s in septets {
        bits |= (s as u16) << n;
        n += 7;
        if n >= 8 {
            out.push(bits as u8);
            bits >>= 8;
            n -= 8;
        }
    }
    if n > 0 {
        out.push(bits as u8);
    }
    out
}

fn unpack(data: &[u8], count: usize, skip: usize, locking: bool, single: bool) -> Result<String> {
    ensure!(
        skip <= count && count * 7 <= data.len() * 8,
        "truncated septets"
    );
    let alphabet = if locking { TURKISH_LOCKING } else { GSM7 };
    let extension = if single { TURKISH_SINGLE } else { GSM7_EXT };
    let mut escape = false;
    let mut text = String::new();
    for i in skip..count {
        let at = i * 7 / 8;
        let word = u16::from_le_bytes([data[at], data.get(at + 1).copied().unwrap_or_default()]);
        let s = ((word >> (i * 7 % 8)) & 127) as u8;
        let c = alphabet
            .chars()
            .nth(s as usize)
            .context("invalid alphabet")?;
        if escape {
            text.push(extension.iter().find(|t| t.0 == s).map_or(c, |t| t.1));
            escape = false;
        } else if s == 27 {
            escape = true
        } else {
            text.push(c)
        }
    }
    Ok(text)
}

fn address(number: &str) -> Result<Vec<u8>> {
    let compact = number.trim().replace(' ', "");
    let (toa, digits) = match compact.strip_prefix('+') {
        Some(s) => (0x91, s),
        None => (0x81, compact.as_str()),
    };
    ensure!((1..=255).contains(&digits.len()), notice!("bad_number"));
    let mut raw = vec![digits.len() as u8, toa];
    let mut nibbles = Vec::new();
    for c in digits.chars() {
        nibbles.push("0123456789*#".find(c).context(notice!("bad_number"))? as u8);
    }
    if nibbles.len() % 2 == 1 {
        nibbles.push(15);
    }
    raw.extend(nibbles.as_chunks::<2>().0.iter().map(|p| p[0] | p[1] << 4));
    Ok(raw)
}
pub fn centre(raw: &[u8]) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(raw.split(|&b| b == 0).next().unwrap_or_default())?.trim();
    if text.is_empty() {
        return Ok(vec![0]);
    }
    let mut a = address(text)?;
    a[0] = (a.len() - 1) as u8;
    Ok(a)
}

fn submit(number: &str, text: &str, reference: u8) -> Result<Vec<Vec<u8>>> {
    ensure!(!text.is_empty(), notice!("empty_message"));
    let addr = address(number)?;
    let gsm7 = text.chars().all(|c| gsm(c).is_some());
    let chars: Vec<_> = text
        .chars()
        .map(|c| {
            if gsm7 {
                gsm(c).unwrap()
            } else {
                c.encode_utf16(&mut [0; 2])
                    .iter()
                    .flat_map(|x| x.to_be_bytes())
                    .collect()
            }
        })
        .collect();
    let size: usize = chars.iter().map(Vec::len).sum();
    let multipart = size > if gsm7 { 160 } else { 140 };
    // Keep an escape and its extension or a UTF-16 surrogate pair together.
    let limit = match (gsm7, multipart) {
        (true, true) => 153,
        (true, false) => 160,
        (false, true) => 134,
        (false, false) => 140,
    };
    let mut parts = vec![Vec::new()];
    for c in chars {
        if parts.last().unwrap().len() + c.len() > limit {
            parts.push(Vec::new());
        }
        parts.last_mut().unwrap().extend(c);
    }
    ensure!(parts.len() <= 255, "message too long");
    let total = parts.len() as u8;
    let mut pdus = Vec::new();
    for (i, part) in parts.into_iter().enumerate() {
        let mut tp = vec![if multipart { 0x71 } else { 0x31 }, 0];
        tp.extend_from_slice(&addr);
        let mut ud = if multipart {
            vec![5, 0, 3, reference, total, i as u8 + 1]
        } else {
            vec![]
        };
        let length = if gsm7 {
            let header = (ud.len() * 8).div_ceil(7);
            ud.extend(pack(&part, header * 7 - ud.len() * 8));
            header + part.len()
        } else {
            ud.extend(part);
            ud.len()
        };
        tp.extend([0, if gsm7 { 0 } else { 8 }, 0xa7, length as u8]);
        tp.extend(ud);
        pdus.push(tp);
    }
    Ok(pdus)
}

pub fn containers(number: &str, text: &str, reference: u8, smsc: &[u8]) -> Result<Vec<Vec<u8>>> {
    submit(number, text, reference)?
        .into_iter()
        .map(|tp| {
            let n = smsc.len() + tp.len();
            ensure!(n <= 179, "TPDU too long");
            let mut data = vec![5, 0, 0, 0, n as u8];
            data.extend_from_slice(smsc);
            data.extend(tp);
            data.resize(184, 0);
            Ok(data)
        })
        .collect()
}

fn take<'a>(buf: &mut &'a [u8], size: usize) -> Result<&'a [u8]> {
    let (front, rest) = buf.split_at_checked(size).context("truncated SMS")?;
    *buf = rest;
    Ok(front)
}
fn byte(buf: &mut &[u8]) -> Result<u8> {
    Ok(take(buf, 1)?[0])
}

fn sender(buf: &mut &[u8]) -> Result<String> {
    let count = byte(buf)? as usize;
    let kind = (byte(buf)? >> 4) & 7;
    let raw = take(buf, count.div_ceil(2))?;
    if kind == 5 {
        return unpack(raw, count * 4 / 7, 0, false, false);
    }
    let mut s: String = raw
        .iter()
        .flat_map(|n| [n & 15, n >> 4])
        .filter(|n| *n != 15)
        .take(count)
        .map(|n| b"0123456789*#abc"[n as usize] as char)
        .collect();
    if kind == 1 && !s.is_empty() {
        s.insert(0, '+');
    }
    Ok(s)
}

fn timestamp(buf: &mut &[u8]) -> Result<String> {
    let raw = take(buf, 7)?;
    let mut n = [0u8; 6];
    for (d, b) in n.iter_mut().zip(raw) {
        ensure!(b & 15 < 10 && b >> 4 < 10, "invalid BCD");
        *d = (b & 15) * 10 + (b >> 4);
    }
    let [year, month, day, h, m, s] = n;
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 => 29,
        2 => 28,
        _ => 0,
    };
    let tz = raw[6];
    let offset = ((tz & 7) as u16 * 10 + (tz >> 4) as u16) * 15;
    ensure!(
        day > 0 && day <= days && h < 24 && m < 60 && s < 60 && offset < 1440,
        "invalid SMS timestamp"
    );
    Ok(format!(
        "20{year:02}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}{}{:02}:{:02}",
        if tz & 8 != 0 && offset > 0 { '-' } else { '+' },
        offset / 60,
        offset % 60
    ))
}

fn coding(dcs: u8) -> &'static str {
    match dcs >> 4 {
        0 | 1 => ["gsm7", "8bit", "ucs2", "gsm7"][((dcs >> 2) & 3) as usize],
        12 | 13 => "gsm7",
        14 => "ucs2",
        15 if dcs & 4 == 0 => "gsm7",
        _ => "8bit",
    }
}
fn decode(data: &[u8]) -> Result<(&'static str, Value)> {
    ensure!(data.len() >= 7, "truncated SMS");
    let mut buf = data
        .get(6 + data[5] as usize..5 + data[4] as usize)
        .context("invalid SMS lengths")?;
    let first = byte(&mut buf)?;
    match first & 3 {
        2 => {
            let reference = byte(&mut buf)?;
            sender(&mut buf)?;
            timestamp(&mut buf)?;
            let time = timestamp(&mut buf)?;
            let status = byte(&mut buf)?;
            Ok((
                "report",
                json!({"reference":reference,"time":time,"status":status,
                "delivered":status<=2,"final":!(32..64).contains(&status)}),
            ))
        }
        0 => {
            let number = sender(&mut buf)?;
            let alphabet = coding(take(&mut buf, 2)?[1]);
            let time = timestamp(&mut buf)?;
            let n = byte(&mut buf)? as usize;
            let raw = take(
                &mut buf,
                if alphabet == "gsm7" {
                    (n * 7).div_ceil(8)
                } else {
                    n
                },
            )?;
            let mut ud = raw;
            let mut part = Value::Null;
            let (mut single, mut locking) = (false, false);
            if first & 64 != 0 {
                let len = byte(&mut ud)? as usize;
                let mut header = take(&mut ud, len)?;
                while !header.is_empty() {
                    let ie = byte(&mut header)?;
                    let size = byte(&mut header)? as usize;
                    match (ie, take(&mut header, size)?) {
                        (0, [id, all, index]) => part = json!([id, all, index]),
                        (8, [a, b, all, index]) => {
                            part = json!([u16::from_be_bytes([*a, *b]), all, index])
                        }
                        (0x24, [table]) => single = *table == 1,
                        (0x25, [table]) => locking = *table == 1,
                        _ => {}
                    }
                }
            }
            let text = match alphabet {
                "gsm7" => unpack(
                    raw,
                    n,
                    ((raw.len() - ud.len()) * 8).div_ceil(7),
                    locking,
                    single,
                )?,
                "ucs2" => String::from_utf16_lossy(
                    &ud.as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_be_bytes(*c))
                        .collect::<Vec<_>>(),
                ),
                _ => hex::encode(ud),
            };
            Ok((
                "sms",
                json!({"sender":number,"time":time,"text":text,"alphabet":alphabet,"part":part}),
            ))
        }
        _ => bail!("unsupported SMS"),
    }
}

pub fn save(dir: &Path, f: &Frame, gid: Option<u32>) -> Result<String> {
    let mut record = json!({"kind":"sms","time":wall_time(),"fields":{}});
    for t in &f.fields {
        record["fields"][t.tag.to_string()] = json!(STANDARD.encode(&t.data));
    }
    // Retain undecodable records for the phone agent as well.
    if let Ok((key, v)) = decode(f.get(5)) {
        record[key] = v;
    }
    if let Err(e) = fs::create_dir(dir) {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(e.into());
        }
    }
    let folder = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    if let Some(gid) = gid {
        std::os::unix::fs::fchown(&folder, None, Some(gid))?;
        folder.set_permissions(fs::Permissions::from_mode(0o750))?;
    } else {
        folder.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    let name = format!(
        "{}.json",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    atomic(
        &dir.join(&name),
        &serde_json::to_vec(&record)?,
        if gid.is_some() { 0o640 } else { 0o600 },
        gid,
        true,
    )?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    #[test]
    fn submit_vectors() -> Result<()> {
        // Hashes of complete multipart TPDUs from the previous provider.
        for (text, digest) in [
            (
                "hellohello".to_owned(),
                "dc201932953d4791a19345710527f3ba3da424b42e0c70d47d96abf93fbe30e2",
            ),
            (
                "ş".repeat(66) + "😀" + &"ş".repeat(10),
                "bb6c2aca0f77f641d048e2d520a420faafee2d1536745b064d5196f32c14984f",
            ),
            (
                "€".repeat(81),
                "8437a4401ca46a5ceaea065665a958c5911d0d77ab18ad61d7c188eec1112335",
            ),
            (
                "x".repeat(161),
                "654cad290d4ec71de9ad2c6fc070817887490d98fab1af318c037155a3044cbb",
            ),
            (
                "Türkçe ĞİŞÖ".to_owned(),
                "fb5846fe814feb3a026e0662d6c6b1d356cc8607188cb2e1789fb6f669dc815c",
            ),
        ] {
            assert_eq!(
                hex::encode(Sha256::digest(submit("+12025550101", &text, 7)?.concat())),
                digest
            );
        }
        assert!(submit("05abc", "x", 1).is_err());
        let smsc = centre(b"+12025550100\0")?;
        assert_eq!(hex::encode(&smsc), "07912120550501f0");
        assert_eq!(containers("123", "hi", 1, &smsc)?[0].len(), 184);
        Ok(())
    }

    fn wrap(tp: &[u8]) -> Vec<u8> {
        let mut v = vec![3, 0, 0, 0, (tp.len() + 1) as u8, 0];
        v.extend(tp);
        v
    }
    #[test]
    fn deliver_and_report() -> Result<()> {
        let data = wrap(&hex::decode(
            "040B911346610089F60000208062917314080CC8F71D14969741F977FD07",
        )?);
        let (_, v) = decode(&data)?;
        assert_eq!(v["text"], "How are you?");
        assert_eq!(v["time"], "2002-08-26T19:37:41+00:00");
        for i in 0..data.len() {
            assert!(decode(&data[..i]).is_err());
        }
        let mut rep = vec![2, 42];
        rep.extend(address("+12025550101")?);
        rep.extend(hex::decode("62211131040321")?.repeat(2));
        rep.push(0);
        let (kind, v) = decode(&wrap(&rep))?;
        assert_eq!(kind, "report");
        assert_eq!(v["delivered"], true);
        assert_eq!(v["time"], "2026-12-11T13:40:30+03:00");
        *rep.last_mut().unwrap() = 0x21;
        assert_eq!(decode(&wrap(&rep))?.1["final"], false);
        assert_eq!(
            unpack(&pack(&[27, 103, 27, 115, 27, 73], 0), 6, 0, false, true)?,
            "ğşİ"
        );
        assert_eq!(
            unpack(&pack(&[7, 12, 29, 96, 64], 0), 5, 0, true, false)?,
            "ığşçİ"
        );
        Ok(())
    }
    #[test]
    fn private_spool_permissions() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("incoming");
        let f = Frame {
            key: (4, 769),
            seq: 0,
            trx: 0,
            fields: vec![field(5, [1, 2])],
        };
        let gid = tmp.path().metadata()?.gid();
        for group in [None, Some(gid)] {
            let file = dir.join(save(&dir, &f, group)?);
            assert_eq!(
                file.metadata()?.mode() & 0o777,
                if group.is_some() { 0o640 } else { 0o600 }
            );
            assert_eq!(
                dir.metadata()?.mode() & 0o777,
                if group.is_some() { 0o750 } else { 0o700 }
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(file)?)?["fields"]["5"],
                "AQI="
            );
        }
        Ok(())
    }
}
