//! EF_ADN. Alpha identifiers are unpacked GSM, or UCS-2 as specified in
//! TS 31.101 annex A. The last 14 bytes belong to the number and links.
use super::*;
use crate::alphabet::{GSM7, GSM7_EXT};

fn text_char(c: char) -> bool {
    !c.is_control()
        && (c as u32) < 0xfffe
        && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
}
fn unpack(bytes: &[u8], base: Option<u16>) -> Option<String> {
    let mut out = String::new();
    let mut it = bytes.iter().copied();
    while let Some(v) = it.next() {
        let c = match v {
            0x1b => {
                let b = it.next()?;
                GSM7_EXT.iter().find(|e| e.0 == b)?.1
            }
            0x00..=0x7f => GSM7.chars().nth(v as usize)?,
            _ => char::from_u32(base?.checked_add(u16::from(v & 127))? as u32)?,
        };
        if !text_char(c) {
            return None;
        }
        out.push(c)
    }
    Some(out)
}
pub(super) fn alpha(b: &[u8]) -> Option<String> {
    fn compact(bytes: &[u8], len: u8, page: u16) -> Option<String> {
        let (text, pad) = bytes.split_at_checked(len as usize)?;
        if !pad.iter().all(|&c| c == 0xff) {
            return None;
        }
        unpack(text, Some(page))
    }
    match b {
        [0x80, tail @ ..] => {
            let mut out = String::new();
            let (pairs, remainder) = tail.as_chunks::<2>();
            if remainder.iter().any(|&b| b != 255) {
                return None;
            }
            let mut it = pairs.iter().copied();
            for pair in it.by_ref() {
                if pair == [255, 255] {
                    return it.flatten().all(|v| v == 255).then_some(out);
                }
                let c = char::from_u32(u16::from_be_bytes([pair[0], pair[1]]) as u32)?;
                if !text_char(c) {
                    return None;
                }
                out.push(c);
            }
            Some(out)
        }
        [0x81, n, hi, data @ ..] => compact(data, *n, u16::from(*hi) << 7),
        [0x82, n, hi, lo, data @ ..] => compact(data, *n, u16::from_be_bytes([*hi, *lo])),
        _ => {
            let (text, pad) = b.split_at(b.iter().position(|&q| q == 0xff).unwrap_or(b.len()));
            if !pad.iter().all(|&c| c == 0xff) {
                return None;
            }
            unpack(text, None)
        }
    }
}
fn digit(n: u8) -> Option<char> {
    // The other extended BCD values are control codes, not digits.
    b"0123456789*#".get(n as usize).copied().map(char::from)
}
fn number(body: &[u8]) -> Option<String> {
    let (&n, rest) = body.split_first()?;
    if matches!(n, 0 | 255) {
        return rest[1..11].iter().all(|&x| x == 0xff).then(String::new);
    }
    if !(2..=11).contains(&n) || rest[0] == 0xff || !rest[n as usize..11].iter().all(|&x| x == 0xff)
    {
        return None;
    }
    let mut out = String::new();
    if rest[0] & 0x70 == 0x10 {
        out.push('+')
    }
    for (i, &v) in rest[1..n as usize].iter().enumerate() {
        out.push(digit(v & 15)?);
        if (v >> 4) != 15 || i + 2 != n as usize {
            out.push(digit(v >> 4)?)
        }
    }
    Some(out)
}
pub(super) fn empty(row: &[u8]) -> bool {
    !row.is_empty() && row.iter().all(|&b| b == 255)
}

pub(super) fn entry(slot: usize, row: &[u8]) -> Value {
    if empty(row) {
        return json!({"slot":slot,"empty":true});
    }
    let (name, body) = row.split_at(row.len() - 14);
    let name = alpha(name);
    let extension = body[13] != 0xff;
    let digits = (!extension).then(|| number(body)).flatten();
    let complete =
        matches!((&name,&digits),(Some(label),Some(dial)) if !label.is_empty()|| !dial.is_empty());
    // Never turn an unsupported/extended or malformed record into a free
    // slot, or pass a partial dialling string off as a full number.
    json!({"slot":slot,"empty":false,"name":name,"number":digits,
      "complete":complete,"extension":extension})
}

fn gsm(c: char) -> Option<u8> {
    GSM7.chars()
        .position(|v| v == c)
        .and_then(|n| u8::try_from(n).ok())
}
fn packed_name(name: &str, base: Option<u16>) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for c in name.chars() {
        if let Some(x) = gsm(c) {
            out.push(x);
        } else if let Some(diff) = base
            .and_then(|n| (c as u16).checked_sub(n))
            .filter(|&v| v < 128)
        {
            out.push(128 | diff as u8);
        } else {
            out.extend([0x1b, GSM7_EXT.iter().find(|q| q.1 == c)?.0])
        }
    }
    Some(out)
}
fn encode_alpha(name: &str, max: usize) -> Result<Vec<u8>> {
    ensure!(
        name.trim() == name && name.chars().all(text_char) && name.chars().count() <= max,
        notice!("contacts_name")
    );
    if let Some(v) = packed_name(name, None).filter(|v| v.len() <= max) {
        return Ok(v);
    }
    let mut out = vec![0x80];
    for u in name.encode_utf16() {
        out.extend(u.to_be_bytes());
    }
    if out.len() <= max {
        return Ok(out);
    }
    // Use a compact UCS-2 page when the direct form would not fit.
    let low = name
        .chars()
        .filter(|&c| gsm(c).is_none() && !GSM7_EXT.iter().any(|p| p.1 == c))
        .map(|c| c as u16)
        .min();
    if let Some(first) = low {
        let half = first & !127;
        if half < 32768 {
            if let Some(body) = packed_name(name, Some(half)).filter(|v| v.len() + 3 <= max) {
                let mut p = vec![0x81, body.len() as u8, (half >> 7) as u8];
                p.extend(body);
                return Ok(p);
            }
        }
        if let Some(body) = packed_name(name, Some(first)).filter(|v| v.len() + 4 <= max) {
            let [hi, lo] = first.to_be_bytes();
            let mut p = vec![0x82, body.len() as u8, hi, lo];
            p.extend(body);
            return Ok(p);
        }
    }
    bail!(notice!("contacts_name"))
}

pub(super) fn encode(name: &str, dial: &str, len: usize) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    ensure!((14..=255).contains(&len), notice!("contacts_layout"));
    let mut row = zeroize::Zeroizing::new(vec![0xff; len]);
    let bytes = encode_alpha(name, len - 14)?;
    row[..bytes.len()].copy_from_slice(&bytes);
    let tail = &mut row[len - 14..];
    let (toa, number) = dial.strip_prefix('+').map_or((0x81, dial), |n| (0x91, n));
    ensure!(
        (1..=20).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit()),
        notice!("contacts_number")
    );
    tail[0] = 1 + number.len().div_ceil(2) as u8;
    tail[1] = toa;
    for (i, chunk) in number.as_bytes().chunks(2).enumerate() {
        let high = chunk.get(1).map_or(15, |q| q - b'0');
        tail[2 + i] = (chunk[0] - b'0') | (high << 4);
    }
    let back = entry(1, &row);
    ensure!(
        back["name"] == name && back["number"] == dial,
        notice!("contacts_input")
    );
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encodes_without_truncation() {
        for (name, number, len) in [
            ("Çağrı", "+12025550147", 30),
            ("İzmir", "0001234", 30),
            ("İletişim", "123", 30),
            ("Kış ğİŞ", "12345678901234567890", 30),
            ("A €", "9", 18),
            ("", "567", 14),
            ("Å£^ß", "1234", 19),
        ] {
            let r = encode(name, number, len).unwrap();
            let v = entry(1, &r);
            assert_eq!(v["number"], number);
            assert_eq!(v["name"], name);
            assert_eq!(r.len(), len);
            assert_eq!(&r[len - 2..], [255, 255]);
        }
        for (name, num) in [
            ("𐐀", "1"),
            ("too long for this card", "1"),
            ("x", ""),
            ("x", "+"),
            ("x", "123456789012345678901"),
            ("x", "00-456"),
            ("x", "*120#"),
            ("a\nb", "3"),
        ] {
            assert!(encode(name, num, 30).is_err());
        }
        assert!(encode("A €", "9", 17).is_err());
    }
    #[test]
    fn variants() {
        assert_eq!(
            alpha(&[0x81, 3, 0x02, 0x9e, 0x41, 0xb1, 0xff]).as_deref(),
            Some("ĞAı")
        );
        assert_eq!(
            alpha(&[0x82, 3, 0x01, 0x1e, 0x80, 0x41, 0x93]).as_deref(),
            Some("ĞAı")
        );
        assert_eq!(
            alpha(&[0x80, 1, 0x30, 0, 0xdf, 0xff, 0xff, 0xff]).as_deref(),
            Some("İß")
        );
        assert_eq!(alpha(&[0, 0x1b, 0x65, 0xff]).as_deref(), Some("@€"));
        assert!(alpha(&[0x81, 3, 0x02, 0x9e]).is_none());
        assert!(alpha(&[0x82, 1, 255, 255, 0x81]).is_none());
        assert!(alpha(&[0x80, 0xd8, 0]).is_none());
        assert!(alpha(&[0x1b, 0xff]).is_none());
    }
    #[test]
    fn raw() {
        let mut bytes = [255; 30];
        assert!(empty(&bytes));
        bytes[0] = 65;
        bytes[16..21].copy_from_slice(&[4, 0x91, 0x21, 0x03, 0xf4]);
        let r = entry(7, &bytes);
        assert_eq!(r["number"], "+12304");
        assert_eq!(r["name"], "A");
        bytes[29] = 4;
        assert!(entry(7, &bytes)["number"].is_null());
        bytes[29] = 255;
        bytes[19] = 0xf1;
        assert!(!empty(&bytes));
        assert_eq!(entry(7, &bytes)["complete"], false);
    }

    #[test]
    fn reject_truncated_names_and_unsupported_dial_controls() {
        for b in [
            &[65, 255, 66][..],
            &[0x81, 1, 0, 65, 66],
            &[0x82, 1, 0, 0, 65, 66],
        ] {
            assert!(alpha(b).is_none());
        }
        let original = encode("Test", "123", 30).unwrap();
        for (i, x) in [
            (18, 0xc1),
            (18, 0x1d),
            (19, 0xfe),
            (17, 0xff),
            (20, 0x01),
            (16, 0),
        ] {
            let mut row = original.clone();
            row[i] = x;
            assert!(!empty(&row));
            assert_eq!(entry(1, &row)["complete"], false);
        }
        let mut corrupt = [255; 30];
        corrupt[16] = 0;
        assert!(!empty(&corrupt));
        assert_eq!(entry(1, &corrupt)["complete"], false);
    }
}
