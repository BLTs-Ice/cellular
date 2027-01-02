//! MBIM 1.0 control messages: the subset the responder reads and writes.

pub const OPEN: u32 = 1;
pub const CLOSE: u32 = 2;
pub const COMMAND: u32 = 3;
const OPEN_DONE: u32 = 0x8000_0001;
const CLOSE_DONE: u32 = 0x8000_0002;
const COMMAND_DONE: u32 = 0x8000_0003;
const FUNCTION_ERROR: u32 = 0x8000_0004;
const INDICATE_STATUS: u32 = 0x8000_0007;

/// The Basic Connect service, a289cc33-bcbb-8b4f-b6b0-133ec2aae6df.
pub const BASIC_CONNECT: [u8; 16] = [
    0xa2, 0x89, 0xcc, 0x33, 0xbc, 0xbb, 0x8b, 0x4f, 0xb6, 0xb0, 0x13, 0x3e, 0xc2, 0xaa, 0xe6, 0xdf,
];
/// Context type Internet, 7e5e2a7e-4e6f-7272-736b-656e7e5e2a7e.
pub const CONTEXT_INTERNET: [u8; 16] = [
    0x7e, 0x5e, 0x2a, 0x7e, 0x4e, 0x6f, 0x72, 0x72, 0x73, 0x6b, 0x65, 0x6e, 0x7e, 0x5e, 0x2a, 0x7e,
];

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_FAILURE: u32 = 2;
pub const STATUS_NO_DEVICE_SUPPORT: u32 = 9;
pub const STATUS_INVALID_PARAMETERS: u32 = 21;
const ERROR_FRAGMENT_OUT_OF_SEQUENCE: u32 = 2;
const ERROR_NOT_OPENED: u32 = 5;

#[derive(Debug, PartialEq)]
pub struct Command<'a> {
    pub txn: u32,
    pub service: [u8; 16],
    pub cid: u32,
    pub set: bool,
    pub data: &'a [u8],
}

#[derive(Debug, PartialEq)]
pub enum Message<'a> {
    Open {
        txn: u32,
    },
    Close {
        txn: u32,
    },
    Command(Command<'a>),
    /// Anything else the host sends, or a command split into fragments.
    Unsupported {
        txn: u32,
    },
}

pub fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

/// The UTF-16LE string behind the offset and size pair at `at`.
pub fn string_at(buf: &[u8], at: usize) -> Option<String> {
    let (off, len) = (u32_at(buf, at)? as usize, u32_at(buf, at + 4)? as usize);
    let raw = buf.get(off..off.checked_add(len)?)?;
    let units: Vec<u16> = raw
        .as_chunks()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16(&units).ok()
}

pub fn parse(buf: &[u8]) -> Option<Message<'_>> {
    let (kind, len, txn) = (u32_at(buf, 0)?, u32_at(buf, 4)? as usize, u32_at(buf, 8)?);
    let buf = buf.get(..len)?;
    Some(match kind {
        OPEN => Message::Open { txn },
        CLOSE => Message::Close { txn },
        // shortcut: no fragment reassembly, hosts send commands of a few
        // hundred bytes in one piece; add it if a host ever splits one.
        COMMAND if u32_at(buf, 12)? == 1 => {
            let size = u32_at(buf, 44)? as usize;
            Command {
                txn,
                service: buf.get(20..36)?.try_into().ok()?,
                cid: u32_at(buf, 36)?,
                set: u32_at(buf, 40)? == 1,
                data: buf.get(48..48usize.checked_add(size)?)?,
            }
            .into()
        }
        _ => Message::Unsupported { txn },
    })
}

impl<'a> From<Command<'a>> for Message<'a> {
    fn from(c: Command<'a>) -> Self {
        Message::Command(c)
    }
}

fn frame(kind: u32, txn: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + body.len());
    out.extend(kind.to_le_bytes());
    out.extend((12 + body.len() as u32).to_le_bytes());
    out.extend(txn.to_le_bytes());
    out.extend(body);
    out
}

pub fn open_done(txn: u32) -> Vec<u8> {
    frame(OPEN_DONE, txn, &STATUS_SUCCESS.to_le_bytes())
}

pub fn close_done(txn: u32) -> Vec<u8> {
    frame(CLOSE_DONE, txn, &STATUS_SUCCESS.to_le_bytes())
}

pub fn not_opened(txn: u32) -> Vec<u8> {
    frame(FUNCTION_ERROR, txn, &ERROR_NOT_OPENED.to_le_bytes())
}

pub fn unsupported(txn: u32) -> Vec<u8> {
    frame(
        FUNCTION_ERROR,
        txn,
        &ERROR_FRAGMENT_OUT_OF_SEQUENCE.to_le_bytes(),
    )
}

fn service_body(service: &[u8; 16], cid: u32, status: Option<u32>, info: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(36 + info.len());
    body.extend(1u32.to_le_bytes()); // one fragment
    body.extend(0u32.to_le_bytes()); // this is fragment 0
    body.extend(service);
    body.extend(cid.to_le_bytes());
    if let Some(status) = status {
        body.extend(status.to_le_bytes());
    }
    body.extend((info.len() as u32).to_le_bytes());
    body.extend(info);
    body
}

pub fn done(c: &Command, status: u32, info: &[u8]) -> Vec<u8> {
    frame(
        COMMAND_DONE,
        c.txn,
        &service_body(&c.service, c.cid, Some(status), info),
    )
}

pub fn indicate(cid: u32, info: &[u8]) -> Vec<u8> {
    frame(
        INDICATE_STATUS,
        0,
        &service_body(&BASIC_CONNECT, cid, None, info),
    )
}

/// An information buffer: a fixed part of `size` bytes, then the strings and
/// arrays it points to, each 4-byte aligned. Offsets count from its start.
pub struct Info {
    fixed: Vec<u8>,
    data: Vec<u8>,
    size: usize,
}

impl Info {
    pub fn new(size: usize) -> Self {
        Info {
            fixed: Vec::with_capacity(size),
            data: Vec::new(),
            size,
        }
    }

    pub fn u32(mut self, v: u32) -> Self {
        self.fixed.extend(v.to_le_bytes());
        self
    }

    pub fn u64(mut self, v: u64) -> Self {
        self.fixed.extend(v.to_le_bytes());
        self
    }

    pub fn uuid(mut self, v: &[u8; 16]) -> Self {
        self.fixed.extend(v);
        self
    }

    fn blob(&mut self, raw: &[u8]) -> u32 {
        if raw.is_empty() {
            return 0;
        }
        let at = self.size + self.data.len();
        self.data.extend(raw);
        self.data.resize(self.data.len().next_multiple_of(4), 0);
        at as u32
    }

    /// An offset and size pair; empty is 0, 0.
    pub fn pair(mut self, raw: &[u8]) -> Self {
        let at = self.blob(raw);
        self.u32(at).u32(raw.len() as u32)
    }

    /// A pair for a UTF-16LE string.
    pub fn string(self, s: &str) -> Self {
        let raw: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        self.pair(&raw)
    }

    /// A bare offset to `raw`, as IP_CONFIGURATION uses for its arrays.
    pub fn offset(mut self, raw: &[u8]) -> Self {
        let at = self.blob(raw);
        self.u32(at)
    }

    pub fn finish(mut self) -> Vec<u8> {
        assert_eq!(self.fixed.len(), self.size, "MBIM fixed part size");
        self.fixed.append(&mut self.data);
        self.fixed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(cid: u32, set: bool, info: &[u8]) -> Vec<u8> {
        // a command has its type where a reply has its status
        let body = service_body(&BASIC_CONNECT, cid, Some(u32::from(set)), info);
        frame(COMMAND, 7, &body)
    }

    #[test]
    fn parses_a_command() {
        let msg = command(9, true, &[1, 2, 3, 4]);
        assert_eq!(
            parse(&msg),
            Some(Message::Command(Command {
                txn: 7,
                service: BASIC_CONNECT,
                cid: 9,
                set: true,
                data: &[1, 2, 3, 4],
            }))
        );
        assert_eq!(parse(&msg[..msg.len() - 1]), None);
        assert_eq!(
            parse(&frame(OPEN, 1, &4096u32.to_le_bytes())),
            Some(Message::Open { txn: 1 })
        );
    }

    #[test]
    fn strings_round_trip() {
        let info = Info::new(12).u32(5).string("310260").finish();
        assert_eq!(u32_at(&info, 0), Some(5));
        assert_eq!(u32_at(&info, 4), Some(12));
        assert_eq!(u32_at(&info, 8), Some(12));
        assert_eq!(info.len(), 24);
        assert_eq!(&info[12..16], b"3\x001\x00");
        assert_eq!(Info::new(8).string("").finish(), [0; 8]);
    }

    #[test]
    fn done_matches_libmbim_layout() {
        let c = Command {
            txn: 3,
            service: BASIC_CONNECT,
            cid: 11,
            set: false,
            data: &[],
        };
        let msg = done(&c, STATUS_SUCCESS, &[9, 9, 9, 9]);
        assert_eq!(u32_at(&msg, 0), Some(COMMAND_DONE));
        assert_eq!(u32_at(&msg, 4), Some(msg.len() as u32));
        assert_eq!(u32_at(&msg, 8), Some(3));
        assert_eq!(&msg[20..36], &BASIC_CONNECT);
        assert_eq!(u32_at(&msg, 36), Some(11));
        assert_eq!(u32_at(&msg, 40), Some(STATUS_SUCCESS));
        assert_eq!(u32_at(&msg, 44), Some(4));
        assert_eq!(msg.len(), 52);
    }
}
