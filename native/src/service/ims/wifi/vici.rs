//! Minimal strongSwan VICI client. This private socket speaks only to
//! our child. Bound frame length, nesting, event count and total duration.
use super::*;
use std::{io::Read, time::Duration};

const MAX: usize = 512 * 1024;
fn name(out: &mut Vec<u8>, tag: u8, key: &str) -> Result<()> {
    ensure!(!key.is_empty() && key.is_ascii(), "wifi-config");
    out.extend([tag, u8::try_from(key.len())?]);
    out.extend(key.as_bytes());
    Ok(())
}
fn scalar(out: &mut Vec<u8>, v: &Value) -> Result<()> {
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => bail!("wifi-config"),
    };
    out.extend(u16::try_from(s.len())?.to_be_bytes());
    out.extend(s.as_bytes());
    Ok(())
}
fn encode(out: &mut Vec<u8>, v: &Value) -> Result<()> {
    for (k, item) in v.as_object().context("wifi-config")? {
        match item {
            Value::Object(_) => {
                name(out, 1, k)?;
                encode(out, item)?;
                out.push(2);
            }
            Value::Array(xs) => {
                name(out, 4, k)?;
                for x in xs {
                    out.push(5);
                    scalar(out, x)?;
                }
                out.push(6);
            }
            _ => {
                name(out, 3, k)?;
                scalar(out, item)?;
            }
        }
        ensure!(out.len() <= MAX, "wifi-config");
    }
    Ok(())
}
fn byte(buf: &mut &[u8]) -> Result<u8> {
    let (b, rest) = buf.split_first().context("wifi-service")?;
    *buf = rest;
    Ok(*b)
}
fn string(buf: &mut &[u8], long: bool) -> Result<String> {
    let n = if long {
        u16::from_be_bytes([byte(buf)?, byte(buf)?]) as usize
    } else {
        byte(buf)? as usize
    };
    let (data, rest) = buf.split_at_checked(n).context("wifi-service")?;
    *buf = rest;
    Ok(String::from_utf8_lossy(data).into_owned())
}
fn decode(buf: &mut &[u8], depth: usize) -> Result<Value> {
    ensure!(depth <= 12, "wifi-service");
    let mut value = json!({});
    while !buf.is_empty() {
        let tag = byte(buf)?;
        if tag == 2 && depth > 0 {
            return Ok(value);
        }
        let key = string(buf, false)?;
        ensure!(!key.is_empty() && value.get(&key).is_none(), "wifi-service");
        value[key] = match tag {
            1 => decode(buf, depth + 1)?,
            3 => Value::String(string(buf, true)?),
            4 => {
                let mut items = Vec::new();
                loop {
                    match byte(buf)? {
                        5 => items.push(Value::String(string(buf, true)?)),
                        6 => break,
                        _ => bail!("wifi-service"),
                    }
                }
                Value::Array(items)
            }
            _ => bail!("wifi-service"),
        };
    }
    ensure!(depth == 0, "wifi-service");
    Ok(value)
}

pub(super) struct Api(pub UnixStream);
impl Api {
    fn send(&mut self, tag: u8, label: &str, request: &Value) -> Result<()> {
        let mut data = Vec::new();
        name(&mut data, tag, label)?;
        encode(&mut data, request)?;
        self.0.set_write_timeout(Some(Duration::from_secs(3)))?;
        self.0.write_all(&(data.len() as u32).to_be_bytes())?;
        self.0.write_all(&data)?;
        data.fill(0);
        Ok(())
    }
    fn read(&mut self, mut target: &mut [u8], until: f64) -> Result<()> {
        while !target.is_empty() {
            let left = until - now();
            ensure!(left > 0., "wifi-timeout");
            self.0
                .set_read_timeout(Some(Duration::from_secs_f64(left.max(0.001))))?;
            let n = self.0.read(target)?;
            ensure!(n > 0, "wifi-service");
            target = &mut target[n..];
        }
        Ok(())
    }
    fn next(&mut self, end: f64) -> Result<Vec<u8>> {
        let mut header = [0; 4];
        self.read(&mut header, end)?;
        let n = u32::from_be_bytes(header) as usize;
        ensure!((1..=MAX).contains(&n), "wifi-service");
        let mut bytes = vec![0; n];
        self.read(&mut bytes, end)?;
        Ok(bytes)
    }
    pub fn request(&mut self, op: &str, data: &Value) -> Result<Value> {
        self.send(0, op, data)?;
        let bytes = self.next(now() + 4.)?;
        ensure!(bytes[0] == 1, "wifi-service");
        let mut body = &bytes[1..];
        decode(&mut body, 0)
    }
    fn subscribe(&mut self, tag: u8, event: &str, end: f64) -> Result<()> {
        self.send(tag, event, &json!({}))?;
        ensure!(self.next(end)? == [5], "wifi-service");
        Ok(())
    }
    pub fn stream(
        &mut self,
        op: &str,
        event: &str,
        data: &Value,
        timeout: f64,
        mut consume: impl FnMut(Value),
    ) -> Result<()> {
        let end = now() + timeout;
        self.subscribe(3, event, end)?;
        self.send(0, op, data)?;
        for _ in 0..2048 {
            let data = self.next(end)?;
            let mut body = &data[1..];
            match data[0] {
                7 => {
                    ensure!(string(&mut body, false)? == event, "wifi-service");
                    consume(decode(&mut body, 0)?);
                }
                1 => {
                    let result = decode(&mut body, 0)?;
                    self.subscribe(4, event, end)?;
                    ensure!(
                        result.get("success").is_none_or(|v| v == "yes"),
                        "wifi-sa-failed"
                    );
                    return Ok(());
                }
                _ => bail!("wifi-service"),
            }
        }
        bail!("wifi-service")
    }
    pub fn sas(&mut self) -> Result<Vec<Value>> {
        let mut entries = Vec::new();
        self.stream("list-sas", "list-sa", &json!({}), 4., |v| {
            if entries.len() < 16 {
                entries.push(v);
            }
        })?;
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packets_round_trip_and_reject_malformed() {
        let v = json!({"section":{"key":"a","list":["1","2"]}});
        let mut buf = Vec::new();
        encode(&mut buf, &v).unwrap();
        assert_eq!(decode(&mut buf.as_slice(), 0).unwrap(), v);
        for n in 1..buf.len() {
            assert!(decode(&mut &buf[..n], 0).is_err());
        }
        let mut nested = [1, 1, b'a'].repeat(14);
        nested.extend([2; 14]);
        assert!(decode(&mut nested.as_slice(), 0).is_err());
        assert!(decode(&mut &[3, 1, b'a', 0, 5, 1][..], 0).is_err());
    }
    #[test]
    fn subscribed_stream_consumed_before_follow_up() {
        let (a, b) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let mut peer = Api(b);
            let reply = |peer: &mut Api, b: &[u8]| {
                peer.0.write_all(&(b.len() as u32).to_be_bytes()).unwrap();
                peer.0.write_all(b).unwrap();
            };
            assert_eq!(peer.next(now() + 1.).unwrap()[0], 3);
            reply(&mut peer, &[5]);
            assert_eq!(peer.next(now() + 1.).unwrap()[0], 0);
            peer.send(7, "list-sa", &json!({"state":"ESTABLISHED"}))
                .unwrap();
            reply(&mut peer, &[1]);
            assert_eq!(peer.next(now() + 1.).unwrap()[0], 4);
            reply(&mut peer, &[5]);
            assert_eq!(peer.next(now() + 1.).unwrap()[0], 0);
            let mut buf = vec![1];
            encode(&mut buf, &json!({"version":"6.2.0"})).unwrap();
            reply(&mut peer, &buf);
        });
        let mut api = Api(a);
        assert_eq!(api.sas().unwrap(), vec![json!({"state":"ESTABLISHED"})]);
        assert_eq!(
            api.request("version", &json!({})).unwrap()["version"],
            "6.2.0"
        );
        t.join().unwrap();
    }
}
