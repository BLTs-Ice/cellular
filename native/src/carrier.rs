//! A home network comes from the current SIM, never from a visited network,
//! a dialled number or the name displayed in the status bar.
use crate::ari::Frame;
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

/// MCC and MNC are decimal. Keep the MNC width: 01 and 001 are different
/// network codes even though their 3GPP DNS labels both use three digits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Plmn {
    pub mcc: u16,
    pub mnc: u16,
    pub width: u8,
}

impl Plmn {
    pub fn key(self) -> String {
        format!(
            "{:03}-{:0width$}",
            self.mcc,
            self.mnc,
            width = self.width as usize
        )
    }

    // 3GPP TS 23.003. Pad the DNS representation, never the IMSI.
    pub(crate) fn suffix(self) -> String {
        format!("mnc{:03}.mcc{:03}", self.mnc, self.mcc)
    }

    pub fn realm(self) -> String {
        format!("ims.{}.3gppnetwork.org", self.suffix())
    }

    pub fn gateway(self) -> String {
        format!("epdg.epc.{}.pub.3gppnetwork.org", self.suffix())
    }

    /// Parse EF_EHPLMN (TS 31.102 section 4.2.84): 3-byte BCD PLMN entries
    /// (TS 24.008 section 10.5.1.3), with 0xFF 0xFF 0xFF marking unused slots.
    pub fn parse_ehplmn(raw: &[u8]) -> Vec<Self> {
        let mut out = Vec::new();
        for entry in raw.chunks_exact(3) {
            if entry == [0xff, 0xff, 0xff] {
                continue;
            }
            let mcc1 = entry[0] & 0x0f;
            let mcc2 = entry[0] >> 4;
            let mcc3 = entry[1] & 0x0f;
            let mnc3 = entry[1] >> 4;
            let mnc1 = entry[2] & 0x0f;
            let mnc2 = entry[2] >> 4;
            if [mcc1, mcc2, mcc3, mnc1, mnc2].iter().any(|&d| d > 9) {
                continue;
            }
            let (mnc, width) = if mnc3 == 0x0f {
                (u16::from(mnc1) * 10 + u16::from(mnc2), 2)
            } else if mnc3 <= 9 {
                (
                    u16::from(mnc1) * 100 + u16::from(mnc2) * 10 + u16::from(mnc3),
                    3,
                )
            } else {
                continue;
            };
            let mcc = u16::from(mcc1) * 100 + u16::from(mcc2) * 10 + u16::from(mcc3);
            if mcc == 0 {
                continue;
            }
            let plmn = Self { mcc, mnc, width };
            if !out.contains(&plmn) {
                out.push(plmn);
            }
        }
        out
    }
}

/// Process-local comparison only, never written to settings or public status.
#[derive(PartialEq, Eq)]
pub struct CardKey {
    digits: [u8; 32],
    width: u8,
}

impl CardKey {
    // Comparing the already reported identity needs no periodic EF_AD reads.
    // A new session still requires a fresh, verified MNC length.
    pub fn same_subscriber(&self, frame: &Frame) -> Result<bool> {
        let (bytes, n) = Subscription::sim_digits(frame)?;
        Ok(self.digits == <[u8; 32]>::from(Sha256::digest(&bytes[..n])))
    }
}

// Never derive Debug or Serialize: IMPI and IMPU carry subscriber identity.
#[derive(Clone)]
pub struct IsimIdentity {
    pub domain: String,
    pub impi: String,
    pub impu: String,
}

// Never derive Debug or Serialize. Only the PLMN may be returned to the CLI.
pub struct Subscription {
    pub home: Plmn,
    digits: String,
    pub isim: Option<IsimIdentity>,
    pub equivalent: Vec<Plmn>,
}
impl PartialEq for Subscription {
    fn eq(&self, other: &Self) -> bool {
        self.home == other.home && self.digits == other.digits
    }
}
impl Eq for Subscription {}

impl Subscription {
    pub fn new(id: &[u8], width: u8) -> Result<Self> {
        ensure!(
            matches!(width, 2 | 3)
                && (4 + width as usize..=15).contains(&id.len())
                && id.iter().all(u8::is_ascii_digit),
            "sip-identity"
        );
        let digits = std::str::from_utf8(id)?.to_owned();
        let mcc = digits[..3].parse::<u16>()?;
        ensure!(mcc != 0, "sip-identity");
        let mnc = digits[3..3 + width as usize].parse::<u16>()?;
        Ok(Self {
            home: Plmn { mcc, mnc, width },
            digits,
            isim: None,
            equivalent: Vec::new(),
        })
    }

    /// EF_AD byte 4 carries the MNC length in its low nibble (TS 31.102).
    /// Refuse to guess the width from a subscriber prefix.
    pub fn from_sim(f: &Frame, admin: &[u8]) -> Result<Self> {
        let width = admin.get(3).context("sip-identity")? & 15;
        let (id, len) = Self::sim_digits(f)?;
        Self::new(&id[..len], width)
    }

    pub(crate) fn has_subscriber(f: &Frame) -> bool {
        Self::sim_digits(f).is_ok()
    }

    fn sim_digits(f: &Frame) -> Result<([u8; 15], usize)> {
        ensure!(f.distinct() && f.num(3) == Some(5), "sip-identity");
        let raw = f.get(15);
        let n = usize::from(*raw.first().context("sip-identity")?);
        ensure!((4..=8).contains(&n) && raw.len() > n, "sip-identity");
        let value = &raw[1..=n];
        let odd = match value[0] & 15 {
            1 => false,
            9 => true,
            _ => anyhow::bail!("sip-identity"),
        };
        let mut id = [0u8; 15];
        let len = 2 * n - if odd { 1 } else { 2 };
        if !odd {
            ensure!(value[n - 1] >> 4 == 15, "sip-identity");
        }
        for (i, digit) in value
            .iter()
            .flat_map(|b| [b & 15, b >> 4])
            .skip(1)
            .take(len)
            .enumerate()
        {
            ensure!(digit < 10, "sip-identity");
            id[i] = b'0' + digit;
        }
        Ok((id, len))
    }

    pub fn card_key(&self) -> CardKey {
        CardKey {
            digits: Sha256::digest(self.digits()).into(),
            width: self.home.width,
        }
    }

    pub fn digits(&self) -> &[u8] {
        self.digits.as_bytes()
    }

    pub fn nai(&self) -> String {
        format!(
            "0{}@nai.epc.{}.3gppnetwork.org",
            self.digits,
            self.home.suffix()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ari::{field, int};

    fn sim(raw: Vec<u8>) -> Frame {
        Frame {
            key: (11, 514),
            seq: 0,
            trx: 0,
            fields: vec![int(3, 5), field(15, raw)],
        }
    }

    #[test]
    fn derive_home_from_the_card_including_leading_zeroes() -> Result<()> {
        for (bcd, code, mnc) in [
            (0x10, "001-01", "001"),
            (0x20, "001-02", "002"),
            (0x30, "001-03", "003"),
        ] {
            let s = Subscription::from_sim(
                &sim(vec![8, 0x09, 0x10, bcd, 0, 0, 0, 0, 0]),
                &[0, 0, 0, 0xf2],
            )?;
            assert_eq!(s.home.key(), code);
            let sample = sim(vec![8, 0x09, 0x10, bcd, 0, 0, 0, 0, 0]);
            assert!(s.card_key().same_subscriber(&sample)?);
            assert!(!s
                .card_key()
                .same_subscriber(&sim(vec![8, 0x09, 0x10, bcd, 1, 0, 0, 0, 0]))?);
            assert_eq!(
                s.home.realm(),
                format!("ims.mnc{mnc}.mcc001.3gppnetwork.org")
            );
            assert_eq!(
                s.home.gateway(),
                format!("epdg.epc.mnc{mnc}.mcc001.pub.3gppnetwork.org")
            );
            assert!(s
                .nai()
                .ends_with(&format!("@nai.epc.mnc{mnc}.mcc001.3gppnetwork.org")));
        }
        let raw = sim(vec![8, 0x99, 0x99, 0x34, 0x02, 0, 0, 0, 0]);
        let three = Subscription::from_sim(&raw, &[0, 0, 0, 3])?;
        assert_eq!(three.home.key(), "999-432");
        assert_eq!(three.home.realm(), "ims.mnc432.mcc999.3gppnetwork.org");
        let short = Subscription::from_sim(
            &sim(vec![8, 0x01, 0x10, 0x10, 0, 0, 0, 0, 0xf0]),
            &[0, 0, 0, 2],
        )?;
        assert_eq!(short.digits(), b"00101000000000");
        assert_eq!(
            Subscription::new(b"001010000000000", 2)?.home.key(),
            "001-01"
        );
        assert_eq!(
            Subscription::new(b"001010000000000", 3)?.home.key(),
            "001-010"
        );
        Ok(())
    }

    #[test]
    fn no_guessing_or_skipping_corrupt_digits() {
        let mut f = sim(vec![8, 0x09, 0x10, 0x10, 0, 0, 0, 0, 0]);
        for ad in [
            &[][..],
            &[0, 0, 0],
            &[0, 0, 0, 0xff],
            &[0, 0, 0, 1],
            &[0, 0, 0, 4],
        ] {
            assert!(Subscription::from_sim(&f, ad).is_err());
        }
        for raw in [
            vec![],
            vec![8, 0x29],
            vec![8, 0x21, 0x68, 0x30, 0, 0, 0, 0, 0],
            vec![8, 0x09, 0x10, 0xf0, 0, 0, 0, 0, 0],
            vec![8, 0x09, 0, 0, 0, 0, 0, 0, 0],
        ] {
            f.fields[1].data = raw;
            assert!(Subscription::from_sim(&f, &[0, 0, 0, 2]).is_err());
        }
        assert!(Subscription::new(b"00107x000000000", 2).is_err());
        assert!(Subscription::new(b"0010", 2).is_err());
        assert!(Subscription::new(b"0010300000000000", 2).is_err());
    }

    #[test]
    fn parse_ehplmn_handles_two_and_three_digit_mncs_and_padding() {
        let raw = [
            0x00, 0xf1, 0x70, // 001-07 (2-digit MNC)
            0x00, 0x01, 0x14, // 001-410 (3-digit MNC)
            0x00, 0x01, 0x14, // duplicate 001-410
            0xff, 0xff, 0xff, // unused slot
            0x00, 0xf0, 0x10, // invalid MCC 000
            0xab, 0xcd, 0xef, // corrupt BCD
            0x99, 0x29, 0x34, // 999-432 (3-digit MNC)
            0x00, // trailing truncated byte
        ];
        assert_eq!(
            Plmn::parse_ehplmn(&raw),
            vec![
                Plmn {
                    mcc: 1,
                    mnc: 7,
                    width: 2
                },
                Plmn {
                    mcc: 1,
                    mnc: 410,
                    width: 3
                },
                Plmn {
                    mcc: 999,
                    mnc: 432,
                    width: 3
                },
            ]
        );
    }
}
