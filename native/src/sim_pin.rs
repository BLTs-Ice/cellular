//! Intel SIM access on the default channel. PIN1 only. No PIN values in
//! status, events, retries, files or error strings.
use crate::{ari::*, notice::notice};
use anyhow::{bail, ensure, Result};
use cellular::pin::Operation;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Lock {
    #[default]
    Unknown,
    Absent,
    Initializing,
    Pin,
    Puk,
    Blocked,
    Other,
    Ready,
}
impl Lock {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Absent => "absent",
            Self::Initializing => "initializing",
            Self::Pin => "pin",
            Self::Puk => "puk",
            Self::Blocked => "blocked",
            Self::Other => "other",
            Self::Ready => "ready",
        }
    }

    pub fn user_action(self) -> bool {
        matches!(self, Self::Pin | Self::Puk | Self::Blocked | Self::Other)
    }

    pub fn check(self) -> Result<()> {
        match self {
            Self::Pin => bail!(notice!("sim_pin_required")),
            Self::Puk => bail!(notice!("sim_puk_required")),
            Self::Blocked => bail!(notice!("sim_blocked")),
            Self::Ready => Ok(()),
            _ => bail!(notice!("sim_not_ready")),
        }
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub struct Status {
    pub lock: Lock,
    pub usim: bool,
    pub enabled: Option<bool>,
    pub pin_left: Option<u8>,
    pub puk_left: Option<u8>,
    // Extra swap guard when the modem exposes card identity. Locked
    // SIMs can omit it. Never serialize, log or require it to be present.
    card: Option<[u8; 32]>,
    subscriber: bool,
}

impl Status {
    pub fn identified(self) -> bool {
        self.card.is_some() && self.subscriber
    }

    /// IBISimAccessGetSimDataRspCb. CHV1 and the card state must agree.
    /// A network personalization lock is not a request for the SIM PIN.
    pub fn decode(f: &Frame) -> Self {
        if f.key != (11, 514) || !f.instance() {
            return Self::default();
        }
        let state = f.num(3);
        let indicator = f.num(17);
        let chv = f.num(19);
        let mut out = Self::default();
        if state == Some(0) || indicator == Some(2) {
            out.lock = Lock::Absent;
            return out;
        }
        if matches!(state, Some(1 | 4)) {
            out.lock = Lock::Initializing;
            return out;
        }
        if !matches!(indicator, Some(3 | 4)) || !matches!(f.num(4), Some(1 | 2)) {
            return out;
        }
        out.usim = f.num(4) == Some(2);
        // A shared application descriptor alone cannot distinguish two
        // cards. Keep the weaker fingerprint for PIN state transitions.
        out.subscriber = crate::carrier::Subscription::has_subscriber(f);
        if !f.get(13).is_empty() || !f.get(15).is_empty() {
            let mut digest = Sha256::new();
            for tag in [13, 15] {
                digest.update(f.get(tag).len().to_le_bytes());
                digest.update(f.get(tag));
            }
            out.card = Some(digest.finalize().into());
        }
        if let &[pin, _, puk, _] = f.get(21) {
            out.pin_left = (pin <= 3).then_some(pin);
            out.puk_left = (puk <= 10).then_some(puk);
        }
        out.lock = match (state, chv) {
            (Some(3), _) => Lock::Other,
            (_, Some(4)) => Lock::Blocked,
            (Some(2), Some(3)) if out.puk_left == Some(0) => Lock::Blocked,
            (Some(2), Some(3)) => Lock::Puk,
            (Some(2), Some(1)) => Lock::Pin,
            (Some(5), Some(2 | 5)) => Lock::Ready,
            _ => Lock::Unknown,
        };
        out.enabled = match out.lock {
            Lock::Ready => Some(chv == Some(5)),
            Lock::Pin | Lock::Puk | Lock::Blocked => Some(true),
            _ => None,
        };
        out
    }

    pub fn summary(self) -> Value {
        json!({"state":self.lock.label(),"enabled":self.enabled,
               "pin_attempts":self.pin_left,"puk_attempts":self.puk_left})
    }

    pub fn permit(self, op: Operation) -> Result<u8> {
        let allowed = match op {
            Operation::Unlock if self.lock == Lock::Pin => self.pin_left,
            Operation::Enable if self.lock == Lock::Ready && self.enabled == Some(false) => {
                self.pin_left
            }
            Operation::Disable | Operation::Change
                if self.lock == Lock::Ready && self.enabled == Some(true) =>
            {
                self.pin_left
            }
            Operation::Unblock if self.lock == Lock::Puk && self.pin_left == Some(0) => {
                self.puk_left
            }
            _ => None,
        };
        allowed
            .filter(|&n| n > 0)
            .ok_or_else(|| notice!("sim_pin_state").into())
    }
}

pub fn read(port: &mut impl Radio) -> Result<Status> {
    let frame = port.request((11, 258), vec![int(1, 0)], 12.)?;
    Ok(Status::decode(&frame))
}

/// Exactly one IBISimGenPinReq. The old PIN (or PUK) occupies the first
/// eight bytes, with FF padding, then any new PIN and the PIN1 selector.
/// The repeated new code is for local confirmation only.
pub fn submit(port: &mut impl Radio, op: Operation, codes: &[&str]) -> Result<()> {
    ensure!(op.valid(codes), notice!("sim_pin_input"));
    let (activity, tag) = match op {
        Operation::Unlock => (0, 10),
        Operation::Unblock => (1, 5),
        Operation::Disable => (2, 9),
        Operation::Enable => (3, 8),
        Operation::Change => (4, 6),
    };
    let length = if op.new_pin() { 16 } else { 8 };
    let mut value = vec![0xff; length + 4];
    for (slot, code) in value[..length].chunks_mut(8).zip(codes) {
        slot[..code.len()].copy_from_slice(code.as_bytes());
    }
    value[length..].copy_from_slice(&1u32.to_le_bytes());
    let fields = vec![
        int(1, 0),
        field(3, [0]),
        int(4, activity),
        field(tag, value),
    ];
    let reply = port
        .request(PIN_REQUEST, fields, 20.)
        .map_err(|_| notice!("sim_pin_unknown"))?;
    ensure!(
        reply.key == (12, 513)
            && reply.instance()
            && reply.get(3) == [0]
            && reply.num(4) == Some(activity),
        notice!("sim_pin_unknown")
    );
    match reply.num(11) {
        Some(0) => Ok(()),
        Some(1) => match op {
            Operation::Unblock => match reply.get(10) {
                [n] if *n <= 10 => bail!(notice!("sim_puk_rejected", n)),
                _ => bail!(notice!("sim_pin_unknown")),
            },
            _ => match reply.get(9) {
                [n] if *n <= 3 => bail!(notice!("sim_pin_rejected", n)),
                _ => bail!(notice!("sim_pin_unknown")),
            },
        },
        _ => bail!(notice!("sim_pin_unknown")),
    }
}
