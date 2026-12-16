//! Narrow file access for the normal user phonebook. Neither a path nor a
//! file number can be supplied by a socket client. Never probe FDN or MSISDN.
use super::*;
use zeroize::Zeroizing;
mod email;
mod erase;
mod update;
pub(super) use erase::LinkedEmail;

const PBR: u16 = 0x4f30;
const LEGACY: u16 = 0x6f3a;
const BANKS: usize = 16;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Bank {
    id: u16,
    pub len: usize,
    pub count: usize,
    links: Links,
}
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Book(pub Vec<Bank>);

fn file(id: u16) -> Vec<Field> {
    let mut path = [0; 10];
    path[..2].copy_from_slice(&0x7f10u16.to_le_bytes());
    if id != LEGACY {
        path[2..4].copy_from_slice(&0x5f3au16.to_le_bytes());
    }
    vec![
        int(1, 0),
        field(4, [0]),
        field(5, id.to_le_bytes()),
        field(6, path),
    ]
}

fn payload(f: &Frame, key: Key, len: usize) -> Result<&[u8]> {
    ensure!(
        f.key == key
            && f.instance()
            && f.num(3) == Some(0)
            && f.get(4) == [0]
            && matches!(f.num(5), Some(0 | 1))
            && f.get(9).len() == len,
        notice!("contacts_read")
    );
    Ok(f.get(9))
}

// An unused PBR slot is entirely FF. C0 under the Type 1 tag names
// the ADN file. C0 anywhere else cannot authorize a different file.
fn tlv<'s>(tail: &mut &'s [u8]) -> Result<Option<(u8, &'s [u8])>> {
    if tail.iter().all(|&v| v == 0xff) {
        return Ok(None);
    }
    let [tag, len, rest @ ..] = *tail else {
        bail!(notice!("contacts_layout"))
    };
    let (n, rest) = match (*len, rest) {
        (n @ 0..=127, v) => (n, v),
        (0x81, [n, rest @ ..]) if *n >= 128 => (*n, rest),
        _ => bail!(notice!("contacts_layout")),
    };
    let (item, rest) = rest
        .split_at_checked(n as usize)
        .context(notice!("contacts_layout"))?;
    *tail = rest;
    Ok(Some((*tag, item)))
}
#[derive(Clone, PartialEq, Eq, Default)]
struct Links {
    sfi: Option<u8>,
    direct: Vec<(u8, u16)>,
    indirect: Vec<(u8, u16)>,
    shared: Vec<(u8, u16)>,
}
impl Links {
    fn files(&self) -> impl Iterator<Item = &(u8, u16)> {
        self.direct.iter().chain(&self.indirect).chain(&self.shared)
    }
    fn direct(&self, tag: u8) -> Option<u16> {
        self.direct
            .iter()
            .find_map(|&(t, id)| (tag == t).then_some(id))
    }
}
fn reference(mut row: &[u8]) -> Result<Option<(u16, Links)>> {
    if row.iter().all(|&x| x == 0xff) {
        return Ok(None);
    }
    let mut found = None;
    let mut links = Links::default();
    let mut types = [false; 3];
    while let Some((kind, mut data)) = tlv(&mut row)? {
        ensure!(matches!(kind, 0xa8..=0xaa), notice!("contacts_layout"));
        let seen = &mut types[(kind - 0xa8) as usize];
        ensure!(!*seen && !data.is_empty(), notice!("contacts_layout"));
        *seen = true;
        while let Some((tag, body)) = tlv(&mut data)? {
            ensure!(matches!(body.len(), 2 | 3), notice!("contacts_layout"));
            // The master must be the first Type 1 object. File tags
            // determine which records carry private and linked data.
            let valid = match tag {
                0xc0 | 0xc1 | 0xc5 | 0xc6 | 0xc9 => kind == 0xa8,
                0xc3 | 0xc4 | 0xca | 0xcc => matches!(kind, 0xa8 | 0xa9),
                0xc2 | 0xc7 | 0xc8 | 0xcb => kind == 0xaa,
                _ => false,
            };
            ensure!(
                valid && (kind != 0xa8 || found.is_some() || tag == 0xc0),
                notice!("contacts_layout")
            );
            let id = u16::from_be_bytes([body[0], body[1]]);
            ensure!(
                (0x4f01..=0x4ffe).contains(&id) && !matches!(id, 0x4f22..=0x4f24 | PBR),
                notice!("contacts_layout")
            );
            if tag == 0xc0 {
                ensure!(found.is_none(), notice!("contacts_layout"));
                found = Some(id);
                links.sfi = match body.get(2) {
                    None | Some(0xff) => None,
                    Some(v @ 1..=30) => Some(*v),
                    _ => bail!(notice!("contacts_layout")),
                };
            } else {
                if matches!(tag, 0xc1 | 0xc5 | 0xc6 | 0xc9) {
                    ensure!(links.direct(tag).is_none(), notice!("contacts_layout"));
                }
                ensure!(
                    !links.files().any(|&(t, i)| i == id && t != tag),
                    notice!("contacts_layout")
                );
                match kind {
                    0xa8 => links.direct.push((tag, id)),
                    0xa9 => links.indirect.push((tag, id)),
                    _ => links.shared.push((tag, id)),
                };
            }
        }
    }
    ensure!(
        found.is_some_and(|v| !links.files().any(|q| q.1 == v))
            && (links.indirect.is_empty() || links.direct(0xc1).is_some()),
        notice!("contacts_layout")
    );
    Ok(found.map(|id| (id, links)))
}
impl Bank {
    fn load(port: &mut impl Radio, id: u16) -> Result<Self> {
        let f = port
            .ask((11, 262), file(id))
            .context(notice!("contacts_read"))?;
        let h = payload(&f, (11, 518), 1756)?;
        let len = u16::from_le_bytes([h[6], h[7]]) as usize;
        let count = h[8] as usize;
        // Elementary, linear fixed. Check the full row before using it.
        ensure!(
            h[..4] == [1, 0, 0, 0]
                && h[4] & 0x3f == 2
                && count > 0
                && count <= 254
                && (1..=255).contains(&len),
            notice!("contacts_layout")
        );
        if id == PBR {
            ensure!(count <= BANKS, notice!("contacts_layout"));
        }
        Ok(Self {
            id,
            len,
            count,
            links: Links::default(),
        })
    }

    pub fn read(&self, port: &mut impl Radio, index: usize) -> Result<Zeroizing<Vec<u8>>> {
        ensure!((1..=self.count).contains(&index), notice!("contacts_index"));
        let mut args = file(self.id);
        // IBISimAccessReadRecReqData, absolute record number. Zero Le
        // asks the modem for the complete linear fixed record.
        let mut mode = [0; 12];
        mode[0] = index as u8;
        mode[4] = 4;
        args.push(field(7, mode));
        let f = port
            .ask((11, 272), args)
            .context(notice!("contacts_read"))?;
        let b = payload(&f, (11, 528), 262)?;
        let n = u16::from_le_bytes([b[4], b[5]]) as usize;
        ensure!(n == self.len, notice!("contacts_read"));
        Ok(Zeroizing::new(b[6..6 + n].to_vec()))
    }
    fn linked(&self, port: &mut impl Radio, id: u16, index: usize) -> Result<Zeroizing<Vec<u8>>> {
        let bank = Self::load(port, id)?;
        ensure!(bank.count == self.count, notice!("contacts_layout"));
        bank.read(port, index)
    }
    pub(super) fn visible(&self, port: &mut impl Radio, index: usize) -> Result<bool> {
        let Some(control) = self.links.direct(0xc5) else {
            return Ok(true);
        };
        let pbc = self.linked(port, control, index)?;
        // TS 31.102 4.4.2.5. No hidden-code verification is provided.
        Ok(pbc.len() == 2 && pbc[1] == 0)
    }
    pub fn entry(
        &self,
        port: &mut impl Radio,
        index: usize,
        slot: usize,
        row: &[u8],
    ) -> Result<Value> {
        if !record::empty(row) && !self.visible(port, index)? {
            return Ok(json!({"slot":slot,"empty":false,"complete":false,"hidden":true}));
        }
        let mut item = record::entry(slot, row);
        if !record::empty(row) {
            let (emails, incomplete) = self.emails(port, index)?;
            item["emails"] = json!(emails);
            item["email_incomplete"] = json!(incomplete);
        }
        Ok(item)
    }
}

impl Book {
    pub fn open(port: &mut impl Radio, usim: bool) -> Result<Self> {
        // USIM may contain multiple phonebook sets. Its 2G compatibility
        // alias can hide all but the first. No fallback on a failed query.
        if !usim {
            let b = Bank::load(port, LEGACY)?;
            ensure!(b.len >= 14, notice!("contacts_layout"));
            return Ok(Self(vec![b]));
        }
        let pbr = Bank::load(port, PBR)?;
        let mut banks: Vec<Bank> = vec![];
        for i in 1..=pbr.count {
            let Some((id, links)) = reference(&pbr.read(port, i)?)? else {
                continue;
            };
            ensure!(
                !banks
                    .iter()
                    .any(|v| v.id == id || (links.sfi.is_some() && v.links.sfi == links.sfi)),
                notice!("contacts_layout")
            );
            let mut bank = Bank::load(port, id)?;
            ensure!(bank.len >= 14, notice!("contacts_layout"));
            bank.links = links;
            banks.push(bank);
        }
        ensure!(!banks.is_empty(), notice!("contacts_layout"));
        ensure!(
            banks.iter().all(|b| b
                .links
                .files()
                .all(|(_, id)| !banks.iter().any(|q| q.id == *id))),
            notice!("contacts_layout")
        );
        Ok(Self(banks))
    }
    pub fn total(&self) -> usize {
        self.0.iter().map(|b| b.count).sum()
    }
    pub fn locate(&self, mut slot: usize) -> Result<(&Bank, usize)> {
        ensure!(slot > 0, notice!("contacts_index"));
        for bank in &self.0 {
            if slot <= bank.count {
                return Ok((bank, slot));
            }
            slot -= bank.count;
        }
        bail!(notice!("contacts_index"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn never_derive_an_arbitrary_write_target_from_a_corrupt_reference() {
        assert!(reference(&[255; 4]).unwrap().is_none());
        let good = [0xa8, 5, 0xc0, 3, 0x4f, 0x3a, 1];
        let (fid, r) = reference(&good).unwrap().unwrap();
        assert_eq!(fid, 0x4f3a);
        assert_eq!(r.sfi, Some(1));
        for prefix in 1..good.len() {
            assert!(reference(&good[..prefix]).is_err())
        }
        for (i, b) in [
            (0, 0xa9),
            (1, 6),
            (2, 0xc1),
            (3, 4),
            (4, 0x6f),
            (5, 0x30),
            (5, 0x23),
            (6, 31),
        ] {
            let mut row = good;
            row[i] = b;
            assert!(reference(&row).is_err());
        }
        for r in [
            &[0xa8, 8, 0xc1, 2, 0x4f, 0x17, 0xc0, 2, 0x4f, 0x3a][..],
            &[0xa8, 8, 0xc0, 2, 0x4f, 0x3a, 0xc1, 2, 0x4f, 0x3a],
            &[0xa8, 8, 0xc0, 2, 0x4f, 0x3a, 0xc0, 2, 0x4f, 0x3b],
            &[0xa8, 4, 0xc0, 2, 0x4f, 0x3a, 0xa9, 4, 0xca, 2, 0x4f, 0x50],
            &[0xa8, 4, 0xc0, 2, 0x4f, 0x3a, 0xaa, 4, 0xc5, 2, 0x4f, 0x0a],
            &[0xa8, 4, 0xc0, 2, 0x4f, 0x3a, 0xa8, 4, 0xc5, 2, 0x4f, 0x0a],
        ] {
            assert!(reference(r).is_err());
        }
    }
    #[test]
    fn global_slot_is_relative_to_each_bank() {
        let bank = |id, count| Bank {
            id,
            count,
            len: 30,
            links: Links::default(),
        };
        let b = Book(vec![bank(0x4f3a, 254), bank(0x4f3b, 17)]);
        assert_eq!(b.total(), 271);
        assert!(b.locate(0).is_err());
        assert_eq!(b.locate(254).unwrap().1, 254);
        let (second, pos) = b.locate(255).unwrap();
        assert_eq!((second.id, pos), (0x4f3b, 1));
        assert_eq!(b.locate(271).unwrap().1, 17);
        assert!(b.locate(272).is_err());
    }
}
