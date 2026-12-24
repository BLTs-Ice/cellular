//! ARI wire format (see seemoo-lab/aristoteles). A single reader dispatches
//! indications even while another transaction is waiting for its reply.
use crate::sys::{now, wait};
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::HashSet,
    fs::File,
    io::{ErrorKind, Read, Write},
    os::fd::AsRawFd,
};
use zeroize::{Zeroize, Zeroizing};

pub type Key = (u8, u16);
pub const PIN_REQUEST: Key = (12, 257);
const CARD_COMMAND: Key = (11, 257);
const MAGIC: [u8; 4] = [0xde, 0xc0, 0x7e, 0xab];
pub const INDICATIONS: &[Key] = &[
    (7, 769),
    (3, 769),
    (3, 770),
    (9, 772),
    (11, 776),
    (11, 778),
    (8, 770),
    (63, 775),
    (33, 769),
    (33, 771),
    (4, 769),
    (4, 770),
    (4, 771),
    (2, 775),
    (2, 783),
    (2, 772),
    (2, 774),
    (2, 786),
    (2, 787),
    // Do not subscribe to 60-785, which carries the user's DTMF digits.
    (60, 776),
    (60, 777),
    (60, 779),
    (60, 782),
    (60, 783),
    (60, 784),
];

/// The reports that every modem of this family has, as far as we know. One
/// that refuses the whole list gets these.
pub fn basic_indications() -> Vec<Key> {
    let known = |key: &Key| matches!(key.0, 3 | 4 | 7 | 8 | 9) || *key == (11, 776);
    INDICATIONS.iter().copied().filter(known).collect()
}

#[derive(Clone, PartialEq, Eq)]
pub struct Field {
    pub tag: u16,
    pub data: Vec<u8>,
    pub version: u8,
}
impl std::fmt::Debug for Field {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Field")
            .field("tag", &self.tag)
            .field("len", &self.data.len())
            .field("version", &self.version)
            .finish()
    }
}
pub fn tv(tag: u16, data: impl Into<Vec<u8>>, version: u8) -> Field {
    Field {
        tag,
        data: data.into(),
        version,
    }
}
pub fn field(tag: u16, data: impl Into<Vec<u8>>) -> Field {
    tv(tag, data, 1)
}
pub fn int(tag: u16, n: u32) -> Field {
    field(tag, n.to_le_bytes())
}
pub fn ints(pairs: &[(u16, u32)]) -> Vec<Field> {
    pairs.iter().map(|&(k, n)| int(k, n)).collect()
}
pub fn u32le(data: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(data.try_into().ok()?))
}
pub fn word(data: &[u8], i: usize) -> Result<u32> {
    data.get(i..i + 4).and_then(u32le).context("truncated word")
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Frame {
    pub key: Key,
    pub seq: u16,
    pub trx: u16,
    pub fields: Vec<Field>,
}

impl Frame {
    pub fn get(&self, tag: u16) -> &[u8] {
        self.fields
            .iter()
            .rev()
            .find(|f| f.tag == tag)
            .map_or(&[], |f| &f.data)
    }
    pub fn num(&self, tag: u16) -> Option<u32> {
        u32le(self.get(tag))
    }
    pub fn require(&self, tag: u16) -> Result<u32> {
        self.num(tag).context("invalid ARI field")
    }
    pub fn v1(&self) -> bool {
        self.fields.iter().all(|f| f.version == 1)
    }
    pub fn distinct(&self) -> bool {
        let mut seen = HashSet::new();
        self.fields.iter().all(|f| seen.insert(f.tag))
    }
    pub fn instance(&self) -> bool {
        self.v1() && self.num(1) == Some(0) && self.distinct()
    }

    pub fn pack(&self) -> Result<Vec<u8>> {
        let (group, mid) = self.key;
        ensure!(
            group < 64 && mid < 1024 && self.seq < 2048 && self.trx < 32768,
            "invalid ARI header"
        );
        // Reserve the entire sensitive frame before copying user data.
        let mut data = Vec::with_capacity(match self.key {
            PIN_REQUEST => 64,
            CARD_COMMAND => 384,
            _ => 12,
        });
        data.resize(12, 0);
        data[..4].copy_from_slice(&MAGIC);
        for f in &self.fields {
            ensure!(
                f.tag < 4096 && f.version < 8 && f.data.len() < 16384,
                "invalid TLV"
            );
            let code = (f.tag << 1) | ((f.version as u16) << 13);
            data.extend_from_slice(&code.to_le_bytes());
            data.extend_from_slice(&((f.data.len() as u16) << 2).to_le_bytes());
            data.extend_from_slice(&f.data);
            ensure!(data.len() - 12 < 32768, "ARI packet too large");
        }
        let size = (data.len() - 12) as u16;
        data[4..6].copy_from_slice(&(((group as u16) << 3) | (self.seq << 9)).to_le_bytes());
        data[6..8].copy_from_slice(&(((self.seq >> 7) & 1) | (size << 1)).to_le_bytes());
        data[8..10].copy_from_slice(&((self.seq >> 8) | (mid << 6)).to_le_bytes());
        data[10..12].copy_from_slice(&(self.trx << 1).to_le_bytes());
        Ok(data)
    }
    fn length(d: &[u8]) -> Result<usize> {
        ensure!(
            d.len() >= 12 && d[..4] == MAGIC,
            "invalid ARI stream header"
        );
        Ok(12 + (u16::from_le_bytes([d[6], d[7]]) >> 1) as usize)
    }
    pub fn unpack(d: &[u8]) -> Result<Self> {
        ensure!(Self::length(d)? == d.len(), "invalid ARI length");
        let read = |i: usize| u16::from_le_bytes([d[i], d[i + 1]]);
        let key = (((read(4) >> 3) & 63) as u8, read(8) >> 6);
        let seq = (read(4) >> 9) | ((read(6) & 1) << 7) | ((read(8) & 7) << 8);
        let trx = read(10) >> 1;
        let mut fields = Vec::new();
        let mut pos = 12;
        while pos < d.len() {
            ensure!(pos + 4 <= d.len(), "truncated ARI field");
            let id = read(pos);
            let n = (read(pos + 2) >> 2) as usize;
            pos += 4;
            fields.push(tv(
                (id >> 1) & 4095,
                d.get(pos..pos + n).context("truncated ARI data")?,
                (id >> 13) as u8,
            ));
            pos += n;
        }
        Ok(Self {
            key,
            seq,
            trx,
            fields,
        })
    }
}

pub fn subscription(items: &[Key]) -> Vec<Field> {
    assert!(items.len() <= 500);
    let mut params = vec![0; 2016];
    params[0] = 1;
    params[4] = 2;
    for (i, &(g, m)) in items.iter().enumerate() {
        let id = ((g as u32) << 26) | ((m as u32) << 15);
        params[8 + 4 * i..12 + 4 * i].copy_from_slice(&id.to_le_bytes());
    }
    params[2008..2010].copy_from_slice(&(items.len() as u16).to_le_bytes());
    params[2012..].copy_from_slice(&0x7fffffff_u32.to_le_bytes());
    vec![tv(1, params, 0)]
}

pub struct Port {
    pub file: File,
    pub seq: u16,
    buffer: Vec<u8>,
}

#[derive(Debug)]
pub struct Rejected(pub Key);
impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "modem rejected request {}-{}", self.0 .0, self.0 .1)
    }
}
impl std::error::Error for Rejected {}

/// The port is gone, or its byte stream cannot be followed any more. Only
/// this is a reason to open it again. A late or refused answer is not.
#[derive(Debug)]
pub struct Lost;
impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("modem port lost")
    }
}
impl std::error::Error for Lost {}

impl Port {
    pub fn new(file: File) -> Result<Self> {
        file.try_lock()?;
        Ok(Self {
            file,
            seq: 0,
            buffer: Vec::new(),
        })
    }
    pub fn send(&mut self, key: Key, fields: Vec<Field>, trx: Option<u16>) -> Result<u16> {
        self.seq = self.seq % 2047 + 1;
        let trx = trx.unwrap_or(self.seq);
        let mut frame = Frame {
            key,
            seq: self.seq,
            trx,
            fields,
        };
        let packed = frame.pack();
        if matches!(key, PIN_REQUEST | CARD_COMMAND) {
            for f in &mut frame.fields {
                f.data.zeroize();
            }
        }
        let bytes = Zeroizing::new(packed?);
        match self.file.write(&bytes) {
            Ok(n) if n == bytes.len() => Ok(trx),
            Err(e) if e.kind() == ErrorKind::WouldBlock => Err(e.into()),
            _ => bail!(Lost),
        }
    }
    pub fn buffered(&self) -> bool {
        self.buffer.len() >= 12 && Frame::length(&self.buffer).is_ok_and(|n| n <= self.buffer.len())
            || (self.buffer.len() >= 4 && self.buffer[..4] != MAGIC)
    }
    pub fn read(&mut self, deadline: f64) -> Result<Frame> {
        loop {
            if self.buffered() {
                let n = Frame::length(&self.buffer).map_err(|_| Lost)?;
                let frame = Frame::unpack(&self.buffer[..n]);
                self.buffer.drain(..n);
                match frame {
                    Ok(frame) => return Ok(frame),
                    // The next message still starts where this one ends.
                    Err(_) => eprintln!("cellular: skipped a malformed modem message"),
                }
                continue;
            }
            wait(self.file.as_raw_fd(), deadline)?;
            let mut data = [0; 65536];
            match self.file.read(&mut data) {
                Ok(n) if n > 0 => self.buffer.extend_from_slice(&data[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                _ => bail!(Lost),
            }
        }
    }
}

pub fn matches_reply(f: &Frame, key: Key, trx: u16) -> Result<bool> {
    if f.trx != trx {
        return Ok(false);
    }
    if f.key == (1, 15) {
        bail!(Rejected(key));
    }
    let response = if key == (1, 18) { 10 } else { key.1 + 256 };
    if f.key != (key.0, response) {
        return Ok(false);
    }
    if f.key == (1, 10) {
        let mut ack = [0; 8];
        ack[..4].copy_from_slice(&((1u32 << 26) | (18 << 15)).to_le_bytes());
        ensure!(f.get(1) == ack, "subscription acknowledgement mismatch");
    }
    Ok(true)
}

pub trait Radio {
    fn port(&mut self) -> Result<&mut Port>;
    fn observe(&mut self, _: &Frame) -> Result<()> {
        Ok(())
    }
    fn receive(&mut self, deadline: f64) -> Result<Frame> {
        if now() >= deadline {
            return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
        }
        let f = self.port()?.read(deadline)?;
        self.observe(&f)?;
        Ok(f)
    }
    fn request(&mut self, key: Key, fields: Vec<Field>, seconds: f64) -> Result<Frame> {
        transact(self, key, fields, seconds)
    }
    fn ask(&mut self, key: Key, fields: Vec<Field>) -> Result<Frame> {
        self.request(key, fields, 5.0)
    }
}

/// Send a request and wait for its answer. Whatever else arrives in the
/// meantime is observed as usual.
pub fn transact<R: Radio + ?Sized>(
    radio: &mut R,
    key: Key,
    fields: Vec<Field>,
    seconds: f64,
) -> Result<Frame> {
    let trx = radio.port()?.send(key, fields, None)?;
    let deadline = now() + seconds;
    loop {
        let f = radio.receive(deadline)?;
        if matches_reply(&f, key, trx)? {
            return Ok(f);
        }
    }
}

impl Radio for Port {
    fn port(&mut self) -> Result<&mut Port> {
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::{fd::OwnedFd, unix::net::UnixStream};
    #[test]
    fn framing_boundaries() -> Result<()> {
        let f = Frame {
            key: (63, 1023),
            seq: 2047,
            trx: 32767,
            fields: vec![tv(4095, [0, 1], 7)],
        };
        let wire = f.pack()?;
        assert_eq!(hex::encode(&wire), "dec07eabf8ff0d00c7fffefffeff08000001");
        assert_eq!(Frame::unpack(&wire)?, f);
        for i in 0..wire.len() {
            assert!(Frame::unpack(&wire[..i]).is_err());
        }
        let mut bad = wire;
        bad[14] = 12;
        assert!(Frame::unpack(&bad).is_err());
        Ok(())
    }

    #[test]
    fn dispatch_before_matching_reply() -> Result<()> {
        let (a, mut b) = UnixStream::pair()?;
        let mut port = Port::new(File::from(OwnedFd::from(a)))?;
        let peer = std::thread::spawn(move || -> Result<()> {
            let mut req = [0u8; 12];
            b.read_exact(&mut req)?;
            let f = Frame::unpack(&req)?;
            assert_eq!(f.key, (1, 269));
            let wire = |key, trx| {
                Frame {
                    key,
                    trx,
                    seq: 8,
                    fields: vec![int(1, 4)],
                }
                .pack()
            };
            b.write_all(&wire((1, 15), 2)?)?;
            b.write_all(&wire((7, 769), 0)?)?;
            let resp = wire((1, 525), f.trx)?;
            b.write_all(&resp[..7])?;
            b.write_all(&resp[7..])?;
            Ok(())
        });
        assert_eq!(port.ask((1, 269), vec![])?.require(1)?, 4);
        peer.join().unwrap()?;
        Ok(())
    }

    #[test]
    fn only_a_broken_stream_or_a_closed_port_is_lost() -> Result<()> {
        let (a, mut b) = UnixStream::pair()?;
        let mut port = Port::new(File::from(OwnedFd::from(a)))?;
        let late = port.read(now() + 0.05).unwrap_err();
        assert!(crate::sys::timed_out(&late) && !late.is::<Lost>());
        // One bad message does not hide the next one.
        let good = Frame {
            key: (2, 775),
            seq: 1,
            trx: 0,
            fields: vec![field(2, [3])],
        };
        let mut bad = good.pack()?;
        bad[14] = 0xfc;
        b.write_all(&bad)?;
        b.write_all(&good.pack()?)?;
        assert_eq!(port.read(now() + 1.)?, good);
        b.write_all(b"not a modem message")?;
        assert!(port.read(now() + 1.).unwrap_err().is::<Lost>());
        let (a, b) = UnixStream::pair()?;
        let mut port = Port::new(File::from(OwnedFd::from(a)))?;
        drop(b);
        assert!(port.read(now() + 1.).unwrap_err().is::<Lost>());
        assert!(port.ask((1, 269), vec![]).unwrap_err().is::<Lost>());
        Ok(())
    }
}
