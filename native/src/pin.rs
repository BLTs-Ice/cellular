//! Shared grammar for local SIM PIN1 operations. Only the action is a CLI
//! argument. The caller supplies digits via a terminal or a private pipe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Unlock,
    Enable,
    Disable,
    Change,
    Unblock,
}

impl Operation {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "unlock" => Some(Self::Unlock),
            "enable" => Some(Self::Enable),
            "disable" => Some(Self::Disable),
            "change" => Some(Self::Change),
            "unblock" => Some(Self::Unblock),
            _ => None,
        }
    }

    pub fn new_pin(self) -> bool {
        matches!(self, Self::Change | Self::Unblock)
    }

    /// Validate on *both* sides of the socket. Preserve leading zeroes.
    pub fn valid(self, codes: &[&str]) -> bool {
        let pin = |v: &str| (4..=8).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_digit());
        match (self, codes) {
            (Self::Unlock | Self::Enable | Self::Disable, [old]) => pin(old),
            (Self::Change | Self::Unblock, [old, new, repeat]) => {
                pin(old)
                    && pin(new)
                    && new == repeat
                    && (self != Self::Change || old != new)
                    && (self != Self::Unblock || old.len() == 8)
            }
            _ => false,
        }
    }
}
