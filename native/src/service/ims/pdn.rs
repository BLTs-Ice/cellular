//! IMS is a separate default bearer on MUX 1. A START acknowledgement
//! alone never grants ownership. An activation may arrive before the reply.
use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv6Addr,
};

#[derive(Clone, PartialEq, Eq)]
pub struct Bearer {
    pub link: Ipv6Addr,
    pub peers: Vec<Ipv6Addr>,
}
impl Bearer {
    pub fn encode(&self) -> Vec<u8> {
        std::iter::once(&self.link)
            .chain(&self.peers)
            .flat_map(|ip| ip.octets())
            .collect()
    }
    pub fn decode(data: &[u8]) -> Result<Self> {
        ensure!(matches!(data.len(), 32 | 48), "invalid-link-parameters");
        let mut addresses = data.as_chunks::<16>().0.iter().map(|b| Ipv6Addr::from(*b));
        let link = addresses.next().unwrap();
        let peers: Vec<_> = addresses.collect();
        ensure!(
            u128::from(link) >> 64 == 0xfe80000000000000
                && u128::from(link) as u64 != 0
                && peers.iter().all(|&a| unicast(a))
                && (peers.len() == 1 || peers[0] != peers[1]),
            "invalid-link-parameters"
        );
        Ok(Self { link, peers })
    }
}
pub fn unicast(ip: Ipv6Addr) -> bool {
    let b = ip.octets()[0];
    b >> 5 == 1 || b & 0xfe == 0xfc
}

fn address(data: &[u8]) -> Result<Ipv6Addr> {
    ensure!(
        data.len() == 24 && word(data, 0)? == 2 && word(data, 20)? == 0,
        "invalid-ipv6-record"
    );
    Ok(Ipv6Addr::from(<[u8; 16]>::try_from(&data[4..20])?))
}

fn bearer(f: &Frame) -> Result<Bearer> {
    let link = address(f.get(5))?;
    ensure!(
        u128::from(link) >> 64 == 0xfe80000000000000 && u128::from(link) as u64 != 0,
        "missing-link-local"
    );
    let pco = f.get(22);
    ensure!(f.num(21) == Some(1) && pco.len() == 1152, "missing-pco");
    let n = word(pco, 232)? as usize;
    ensure!((1..=2).contains(&n), "unexpected-proxy-count");
    let mut peers = Vec::new();
    for i in 0..n {
        let ip = address(&pco[236 + i * 24..260 + i * 24])?;
        ensure!(unicast(ip) && !peers.contains(&ip), "invalid-proxies");
        peers.push(ip);
    }
    Ok(Bearer { link, peers })
}

#[derive(Default)]
pub struct Pdn {
    internet: u32,
    generation: Value,
    known: BTreeSet<u32>,
    observed: BTreeMap<u32, Option<Bearer>>,
    conflicts: BTreeSet<u32>,
    stopped: BTreeSet<u32>,
    accepted: Option<u32>,
    owned: Option<u32>,
    closed: bool,
    refused: bool,
}
impl Pdn {
    /// The session is as it was. That is enough for a call on it, whatever
    /// becomes of the one for data in the meantime.
    fn intact(&self, s: &Session) -> bool {
        self.generation == s.generation
            && self.owned.is_some_and(|id| {
                !self.stopped.contains(&id)
                    && !self.conflicts.contains(&id)
                    && !s.active.contains_key(&id)
                    && s.accepted != Some(id)
            })
    }
    pub fn observe(&mut self, f: &Frame) {
        if !matches!(f.key, (3, 769 | 770)) {
            return;
        }
        let Some(id) = f.num(2).filter(|&n| n != u32::MAX) else {
            return;
        };
        let apn = f.get(6);
        if !f.instance() {
            self.conflicts.insert(id);
        } else if f.key.1 == 770 {
            self.stopped.insert(id);
            if self.owned == Some(id) {
                self.closed = true;
            }
        } else if self.stopped.contains(&id)
            || apn.len() != 101
            || !apn[..3].eq_ignore_ascii_case(b"ims")
            || apn[3..].iter().any(|&b| b != 0)
            || f.num(3) != Some(u32::MAX)
            || f.num(4) != Some(0)
            || f.num(15) != Some(1)
        {
            self.conflicts.insert(id);
        } else {
            let b = bearer(f).ok();
            if self.observed.get(&id).is_some_and(|prev| prev != &b) {
                self.conflicts.insert(id);
            }
            self.observed.insert(id, b);
        }
    }
    fn same_context(&self, id: u32, saved: Option<u32>, s: &Session) -> bool {
        self.generation == s.generation
            && saved == Some(self.internet)
            && Some(id) == self.accepted
            && id != u32::MAX
            && id != self.internet
            && !self.stopped.contains(&self.internet)
            && !s.stopped.contains(&self.internet)
            && !self.known.contains(&id)
            && !self.conflicts.contains(&id)
            && !s.active.contains_key(&id)
            && s.accepted != Some(id)
    }
    fn exclusive(&self, id: u32, saved: Option<u32>, s: &Session) -> bool {
        self.same_context(id, saved, s) && !self.stopped.contains(&id)
    }
    pub(super) fn closed_by_network(&self, saved: Option<u32>, s: &Session) -> bool {
        self.closed
            && self
                .owned
                .is_some_and(|id| self.stopped.contains(&id) && self.same_context(id, saved, s))
    }
}
fn start_fields(transfer: bool) -> Vec<Field> {
    let mut fields = vec![int(1, 0), field(4, b"ims\0".to_vec())];
    fields.extend(ints(&[
        (5, 3),
        (8, if transfer { 2 } else { 1 }),
        (10, 1),
        (12, 1),
        (19, 1),
        (20, 1),
        (23, 1),
        (31, 0),
    ]));
    fields
}
impl Service {
    pub(super) fn owns_ims(&self) -> bool {
        self.ims.pdn.as_ref().is_some_and(|p| {
            p.owned
                .is_some_and(|id| p.exclusive(id, self.saved_cid(), &self.data))
        })
    }
    pub(super) fn ims_intact(&self) -> bool {
        self.ims.pdn.as_ref().is_some_and(|p| p.intact(&self.data))
    }
    pub(super) fn start_pdn(&mut self, transfer: bool) -> Result<Bearer> {
        ensure!(self.ims.pdn.is_none() && self.lte_available(), "not-ready");
        let internet = self.saved_cid().context("missing-internet")?;
        let known = self
            .data
            .other
            .iter()
            .chain(self.data.active.keys())
            .chain(self.data.accepted.iter())
            .copied()
            .collect();
        self.ims.pdn = Some(Pdn {
            internet,
            generation: self.data.generation.clone(),
            known,
            ..Pdn::default()
        });
        let reply = self.request(
            (3, 258),
            start_fields(transfer),
            if transfer { 6. } else { 20. },
        )?;
        ensure!(reply.instance(), "response-invalid");
        let p = self.ims.pdn.as_mut().unwrap();
        if reply.require(3)? != 0 {
            p.refused = transfer && p.observed.is_empty() && p.conflicts.is_empty();
            bail!("start-refused");
        }
        let id = reply.require(5)?;
        p.accepted = Some(id);
        let end = now() + if transfer { 5. } else { 12. };
        let bearer = loop {
            let p = self.ims.pdn.as_ref().unwrap();
            ensure!(
                p.exclusive(id, self.saved_cid(), &self.data),
                "cid-conflict"
            );
            if let Some(b) = p.observed.get(&id) {
                break b.clone();
            }
            self.receive(end)?;
        };
        self.ims.pdn.as_mut().unwrap().owned = Some(id);
        let bearer = bearer.context("invalid-activation")?;
        ensure!(self.lte_available(), "state-changed");
        let bound = self.request(
            (3, 264),
            ints(&[(1, 0), (3, id), (4, 1)]),
            if transfer { 3. } else { 5. },
        )?;
        ensure!(bound.instance() && bound.num(3) == Some(0), "bind-refused");
        ensure!(self.owns_ims() && self.lte_available(), "state-changed");
        Ok(bearer)
    }

    pub(super) fn release_pdn(&mut self) -> &'static str {
        let Some(p) = self.ims.pdn.as_ref() else {
            return "none";
        };
        let result = if p.closed {
            if p.closed_by_network(self.saved_cid(), &self.data) {
                "released"
            } else {
                "ownership-lost"
            }
        } else if p.refused {
            "none"
        } else if let Some(id) = p.owned {
            if !self.owns_ims() {
                "ownership-lost"
            } else {
                let response =
                    self.request((3, 259), ints(&[(1, 0), (3, id), (5, 0), (6, 255)]), 8.);
                // A link event during STOP can invalidate the context
                // before its response. Never credit a recycled identifier.
                if !self
                    .ims
                    .pdn
                    .as_ref()
                    .is_some_and(|p| p.same_context(id, self.saved_cid(), &self.data))
                {
                    "ownership-lost"
                } else if self.ims.pdn.as_ref().is_some_and(|p| p.closed)
                    || response
                        .is_ok_and(|f| f.instance() && f.num(3) == Some(0) && f.num(5) == Some(id))
                {
                    "released"
                } else {
                    "unconfirmed"
                }
            }
        } else {
            "unconfirmed"
        };
        if let Some(p) = self.ims.pdn.take() {
            if let Some(id) = p.owned.filter(|id| {
                result == "released" && p.same_context(*id, self.saved_cid(), &self.data)
            }) {
                self.data.other.remove(&id);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address_record(ip: &str) -> Vec<u8> {
        let mut data = 2u32.to_le_bytes().to_vec();
        data.extend(ip.parse::<Ipv6Addr>().unwrap().octets());
        data.extend([0; 4]);
        data
    }
    fn activated(ips: &[&str]) -> Frame {
        let mut fields = ints(&[(1, 0), (2, 7), (3, u32::MAX), (4, 0), (15, 1), (21, 1)]);
        let mut apn = vec![0; 101];
        apn[..3].copy_from_slice(b"iMs");
        let mut pco = vec![0; 1152];
        pco[232..236].copy_from_slice(&(ips.len() as u32).to_le_bytes());
        for (i, ip) in ips.iter().enumerate() {
            let start = 236 + 24 * i;
            pco[start..start + 24].copy_from_slice(&address_record(ip));
        }
        fields.extend([
            field(5, address_record("fe80::7")),
            field(6, apn),
            field(22, pco),
        ]);
        Frame {
            key: (3, 769),
            seq: 1,
            trx: 0,
            fields,
        }
    }
    #[test]
    fn modem_and_worker_agree_on_link_and_proxy_format() -> Result<()> {
        for peers in [&["2001:db8::4"][..], &["2001:db8::4", "fd00::3"][..]] {
            let info = bearer(&activated(peers))?;
            assert_eq!(info.link, "fe80::7".parse::<Ipv6Addr>()?);
            let bytes = info.encode();
            assert_eq!(bytes.len(), (peers.len() + 1) * 16);
            assert!(Bearer::decode(&bytes)? == info);
            for end in [0, 15, 16, 31, bytes.len() - 1] {
                assert!(Bearer::decode(&bytes[..end]).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn reject_truncated_and_non_unicast_ims_records() {
        for peers in [
            vec![],
            vec!["::"],
            vec!["fe80::1"],
            vec!["ff02::1"],
            vec!["::ffff:192.0.2.1"],
            vec!["fd00::2"; 2],
            vec!["fd00::2"; 3],
        ] {
            assert!(bearer(&activated(&peers)).is_err());
        }
        for tag in [5, 21, 22] {
            let mut f = activated(&["fd00::2"]);
            f.fields
                .iter_mut()
                .find(|a| a.tag == tag)
                .unwrap()
                .data
                .pop();
            assert!(bearer(&f).is_err());
        }
        for ip in ["fe80::", "fe80:1::1", "fd00::4"] {
            let mut f = activated(&["fd00::2"]);
            f.fields.iter_mut().find(|a| a.tag == 5).unwrap().data = address_record(ip);
            assert!(bearer(&f).is_err());
        }
    }

    #[test]
    fn early_activation_needs_acceptance_and_exclusive_ownership() {
        let mut s = Session::default();
        let mut p = Pdn {
            internet: 2,
            ..Pdn::default()
        };
        let f = activated(&["fd00::2"]);
        p.observe(&f);
        assert!(p.observed[&7].is_some());
        assert!(!p.exclusive(7, Some(2), &s));
        p.accepted = Some(7);
        p.observe(&f);
        assert!(p.exclusive(7, Some(2), &s));
        assert!(!p.exclusive(7, Some(5), &s));
        assert!(!p.exclusive(7, None, &s));
        p.known.insert(7);
        assert!(!p.exclusive(7, Some(2), &s));
        p.known.clear();
        s.active.insert(7, Value::Null);
        assert!(!p.exclusive(7, Some(2), &s));
        s.active.clear();
        s.stopped.insert(2);
        assert!(!p.exclusive(7, Some(2), &s));
        s.stopped.clear();
        assert!(p.exclusive(7, Some(2), &s));
        s.generation = json!([1, 2, 3]);
        assert!(!p.exclusive(7, Some(2), &s));
    }

    #[test]
    fn early_network_release_does_not_relax_ownership_checks() {
        let mut s = Session::default();
        let mut p = Pdn {
            internet: 2,
            owned: Some(7),
            accepted: Some(7),
            ..Pdn::default()
        };
        p.observe(&activated(&["2001:db8::2"]));
        assert!(!p.closed_by_network(Some(2), &s));
        p.observe(&Frame {
            key: (3, 770),
            seq: 2,
            trx: 0,
            fields: ints(&[(1, 0), (2, 7)]),
        });
        assert!(p.closed_by_network(Some(2), &s));
        assert!(!p.exclusive(7, Some(2), &s));
        assert!(!p.closed_by_network(Some(7), &s));
        s.active.insert(7, Value::Null);
        assert!(!p.closed_by_network(Some(2), &s));
        s.active.clear();
        p.observe(&activated(&["2001:db8::2"]));
        assert!(!p.closed_by_network(Some(2), &s));
        assert!(p.conflicts.contains(&7));
        p.conflicts.clear();
        s.generation = json!([1, 2, 3]);
        assert!(!p.closed_by_network(Some(2), &s));
    }
    #[test]
    fn conflicting_or_stopped_activations_cannot_be_reclaimed() {
        let s = Session::default();
        let good = activated(&["2001:db8::2"]);
        let mut duplicate = good.clone();
        duplicate.fields.push(int(4, 0));
        let mut apn = good.clone();
        apn.fields.iter_mut().find(|a| a.tag == 6).unwrap().data[3] = b'1';
        let stop = Frame {
            key: (3, 770),
            seq: 2,
            trx: 0,
            fields: ints(&[(1, 0), (2, 7)]),
        };
        for bad in [activated(&["2001:db8::3"]), duplicate, apn, stop] {
            let mut p = Pdn {
                internet: 2,
                owned: Some(7),
                accepted: Some(7),
                ..Pdn::default()
            };
            p.observe(&good);
            assert!(p.exclusive(7, Some(2), &s));
            p.observe(&bad);
            p.observe(&good);
            assert!(!p.exclusive(7, Some(2), &s));
            assert_eq!(p.closed, bad.key.1 == 770);
        }
    }
}
