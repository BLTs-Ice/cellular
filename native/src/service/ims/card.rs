//! Only the owner has an ARI port. Each private channel permits exactly one
//! network challenge. No APDU interface, identities or credentials in status.
use super::*;

pub(super) fn subscription(port: &mut impl Radio) -> Result<Subscription> {
    let f = port.request((11, 258), vec![int(1, 0)], 8.)?;
    // No IMS attempt was made. A locked or temporarily unreadable SIM
    // should not latch a permanent rejection for a later valid card.
    telephony::subscription(port, &f).context("usim-unavailable")
}

fn answer(f: &Frame) -> Result<Vec<u8>> {
    ensure!(f.instance() && f.num(3) == Some(1), "usim-bad-response");
    match f.num(4) {
        Some(0) => {}
        Some(1) => bail!("usim-resync"),
        Some(2) => bail!("usim-network-auth"),
        Some(3) => bail!("usim-denied"),
        Some(4) => bail!("usim-unsupported"),
        Some(5) => bail!("usim-input"),
        None => bail!("usim-bad-response"),
        _ => bail!("usim-rejected"),
    }
    let mut result = Vec::with_capacity(48);
    for tag in [9, 11, 13] {
        let b = f.get(tag);
        ensure!(
            f.num(tag - 1) == Some(1)
                && b.len() == 17
                && (if tag == 9 { 4..=16 } else { 16..=16 }).contains(&b[0]),
            "usim-bad-response"
        );
        result.extend_from_slice(&b[1..=usize::from(b[0])]);
    }
    Ok(result)
}

pub(super) fn exchange(socket: &Channel, challenge: &[u8]) -> Result<Vec<u8>> {
    ensure!(challenge.len() == 32, "usim-input");
    socket.send(challenge)?;
    let reply = socket.receive(49, 14.)?;
    ensure!((36..=48).contains(&reply.len()), "usim-unavailable");
    Ok(reply)
}

impl Service {
    pub(super) fn accept_challenge(&mut self, channel: &Channel, msg: &[u8]) -> Result<()> {
        let output = (|| {
            ensure!(msg.len() == 32 && self.access_ready(), "usim-inactive");
            self.confirm_ims_card()?;
            ensure!(self.access_ready(), "usim-inactive");
            let fields = vec![
                int(1, 0),
                int(3, 1),
                field(4, [&[16u8][..], &msg[..16]].concat()),
                field(5, [&[16u8][..], &msg[16..]].concat()),
            ];
            let f = self.request((12, 263), fields, 8.).map_err(|e| {
                if e.is::<Rejected>() {
                    anyhow::anyhow!("usim-rejected")
                } else {
                    anyhow::anyhow!("usim-timeout")
                }
            })?;
            ensure!(self.access_ready(), "usim-inactive");
            answer(&f)
        })();
        match output {
            Ok(data) => channel.send(&data),
            Err(e) => {
                let _ = channel.send(&[0]);
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identity_and_aka_lengths() {
        let mut f = Frame {
            key: (11, 514),
            seq: 0,
            trx: 0,
            fields: vec![int(3, 5), field(15, [8, 0x09, 0x10, 0x70, 0, 0, 0, 0, 0])],
        };
        assert_eq!(
            Subscription::from_sim(&f, &[0, 0, 0, 2]).unwrap().digits(),
            b"001070000000000"
        );
        f.fields[1].data[1] = 0xf9;
        assert!(Subscription::from_sim(&f, &[0, 0, 0, 2]).is_err());
        f.fields = ints(&[(1, 0), (3, 1), (4, 0), (8, 1), (10, 1), (12, 1)]);
        for t in [9, 11, 13] {
            f.fields.push(field(t, [16; 17]));
        }
        f.fields[6].data[0] = 5;
        assert_eq!(answer(&f).unwrap().len(), 37);
        f.fields[7].data[0] = 15;
        assert!(answer(&f).is_err());
        f.fields[2] = int(4, 2);
        assert_eq!(answer(&f).unwrap_err().to_string(), "usim-network-auth");
    }
}
