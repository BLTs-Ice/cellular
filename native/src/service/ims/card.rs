//! Only the owner has an ARI port. Each private channel permits exactly one
//! network challenge. No APDU interface, identities or credentials in status.
use super::*;

pub(super) fn subscription(port: &mut impl Radio) -> Result<Subscription> {
    let f = telephony::card(port, 8.)?;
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

fn isim_authenticate(port: &mut impl Radio, msg: &[u8]) -> Result<Vec<u8>> {
    ensure!(msg.len() == 32, "usim-input");
    let aid = telephony::find_isim_aid(port).context("usim-network-auth")?;
    telephony::with_isim_channel(
        port,
        &aid,
        anyhow::anyhow!("usim-unavailable"),
        anyhow::anyhow!("usim-unsupported"),
        |port, ch, cla| {
            let mut apdu = Vec::with_capacity(40);
            apdu.extend_from_slice(&[cla, 0x88, 0x00, 0x81, 34, 16]);
            apdu.extend_from_slice(&msg[..16]);
            apdu.push(16);
            apdu.extend_from_slice(&msg[16..32]);
            let (mut body, mut sw) =
                telephony::apdu_channel(port, u32::from(ch), &apdu).context("usim-timeout")?;
            if sw[0] == 0x61 {
                (body, sw) =
                    telephony::apdu_channel(port, u32::from(ch), &[cla, 0xc0, 0x00, 0x00, sw[1]])
                        .context("usim-timeout")?;
            } else if sw[0] == 0x6c {
                apdu.push(sw[1]);
                (body, sw) =
                    telephony::apdu_channel(port, u32::from(ch), &apdu).context("usim-timeout")?;
            }
            ensure!(
                matches!(sw[0], 0x90 | 0x91) && !body.is_empty(),
                "usim-network-auth"
            );
            if body[0] == 0xdc {
                bail!("usim-resync");
            }
            ensure!(body[0] == 0xdb, "usim-bad-response");
            let mut i = 1usize;
            let mut take = |min: usize, max: usize| -> Result<&[u8]> {
                let n = usize::from(*body.get(i).context("usim-bad-response")?);
                i += 1;
                ensure!(
                    (min..=max).contains(&n) && i + n <= body.len(),
                    "usim-bad-response"
                );
                let slice = &body[i..i + n];
                i += n;
                Ok(slice)
            };
            let res_b = take(4, 16)?;
            let ck_b = take(16, 16)?;
            let ik_b = take(16, 16)?;
            let mut out = Vec::with_capacity(res_b.len() + 32);
            out.extend_from_slice(res_b);
            out.extend_from_slice(ck_b);
            out.extend_from_slice(ik_b);
            Ok(out)
        },
    )
}

impl Service {
    pub(super) fn accept_challenge(&mut self, channel: &Channel, msg: &[u8]) -> Result<()> {
        match self.challenge_response(msg) {
            Ok(data) => channel.send(&data),
            Err(e) => {
                let _ = channel.send(&[0]);
                Err(e)
            }
        }
    }
    pub(super) fn challenge_response(&mut self, msg: &[u8]) -> Result<Vec<u8>> {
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
        match answer(&f) {
            Ok(ok) => Ok(ok),
            Err(e) if e.to_string() == "usim-network-auth" => {
                let out = isim_authenticate(self, msg)?;
                ensure!(self.access_ready(), "usim-inactive");
                Ok(out)
            }
            Err(e) => Err(e),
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

    struct FakeCard {
        asked: Vec<(Key, Vec<Field>)>,
        replies: std::collections::VecDeque<Vec<Field>>,
    }
    impl Radio for FakeCard {
        fn port(&mut self) -> Result<&mut Port> {
            bail!("unexpected port")
        }
        fn request(&mut self, key: Key, fields: Vec<Field>, _: f64) -> Result<Frame> {
            self.asked.push((key, fields));
            Ok(Frame {
                key: (key.0, key.1 + 256),
                seq: 0,
                trx: 0,
                fields: self.replies.pop_front().expect("unexpected request"),
            })
        }
    }

    fn apdu_reply(body: &[u8], sw: [u8; 2]) -> Vec<Field> {
        let mut raw = vec![0u8; 0x20c + body.len() + 2];
        raw[0x208..0x20c].copy_from_slice(&((body.len() + 2) as u32).to_le_bytes());
        raw[0x20c..0x20c + body.len()].copy_from_slice(body);
        raw[0x20c + body.len()..0x20c + body.len() + 2].copy_from_slice(&sw);
        vec![field(9, raw)]
    }

    fn ef_dir_with_isim() -> Vec<Field> {
        let aid = [
            0xa0, 0x00, 0x00, 0x00, 0x87, 0x10, 0x04, 0xff, 0x86, 0xff, 0x00, 0x89,
        ];
        let mut dir = vec![0x61, (aid.len() + 2) as u8, 0x4f, aid.len() as u8];
        dir.extend_from_slice(&aid);
        let mut rec = vec![0u8; 6 + dir.len()];
        rec[4..6].copy_from_slice(&(dir.len() as u16).to_le_bytes());
        rec[6..].copy_from_slice(&dir);
        vec![int(3, 0), field(9, rec)]
    }

    #[test]
    fn isim_authenticate_parses_aka_success_and_resync_and_closes_channel() -> Result<()> {
        let mut aka = vec![0xdb, 8];
        aka.extend([0xaa; 8]);
        aka.push(16);
        aka.extend([0xbb; 16]);
        aka.push(16);
        aka.extend([0xcc; 16]);

        let mut card = FakeCard {
            asked: vec![],
            replies: [
                vec![int(3, 1)], // File layout unavailable
                ef_dir_with_isim(),
                apdu_reply(&[1], [0x90, 0x00]), // OPEN channel 1
                apdu_reply(&[], [0x90, 0x00]),  // SELECT ISIM
                apdu_reply(&[], [0x61, aka.len() as u8]), // AUTHENTICATE -> 61 xx
                apdu_reply(&aka, [0x90, 0x00]), // GET RESPONSE
                apdu_reply(&[], [0x90, 0x00]),  // CLOSE channel 1
            ]
            .into(),
        };
        let out = isim_authenticate(&mut card, &[0x11; 32])?;
        assert_eq!(out.len(), 40);
        assert_eq!(&out[..8], &[0xaa; 8]);
        assert_eq!(&out[8..24], &[0xbb; 16]);
        assert_eq!(&out[24..40], &[0xcc; 16]);
        let close = &card.asked.last().unwrap().1[5].data;
        assert_eq!(&close[8..13], &[0x00, 0x70, 0x80, 1, 0x00]);
        assert!(card.replies.is_empty());

        // 0xDC AUTS response maps to usim-resync and still closes the channel.
        let mut resync_body = vec![0xdc, 14];
        resync_body.extend([0x55; 14]);
        let mut resync = FakeCard {
            asked: vec![],
            replies: [
                vec![int(3, 1)],
                ef_dir_with_isim(),
                apdu_reply(&[3], [0x90, 0x00]),
                apdu_reply(&[], [0x90, 0x00]),
                apdu_reply(&resync_body, [0x90, 0x00]),
                apdu_reply(&[], [0x90, 0x00]),
            ]
            .into(),
        };
        assert_eq!(
            isim_authenticate(&mut resync, &[0x22; 32])
                .unwrap_err()
                .to_string(),
            "usim-resync"
        );
        let close = &resync.asked.last().unwrap().1[5].data;
        assert_eq!(&close[8..13], &[0x00, 0x70, 0x80, 3, 0x00]);
        assert!(resync.replies.is_empty());
        Ok(())
    }
}
