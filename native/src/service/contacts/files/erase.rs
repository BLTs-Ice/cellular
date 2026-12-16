//! Explicitly erase a single email tied to one primary entry. Never
//! overwrite a shared record or a pointer to another kind of information.
use super::*;
use sha2::{Digest, Sha256};

struct Item {
    file: Bank,
    index: usize,
    bytes: Zeroizing<Vec<u8>>,
}
impl Item {
    fn open(port: &mut impl Radio, file: Bank, index: usize) -> Result<Self> {
        let bytes = file.read(port, index)?;
        file.verify(port, index, &bytes)?;
        Ok(Self { file, index, bytes })
    }
    fn matches(&self, id: u16, index: usize, data: &[u8]) -> bool {
        self.file.id == id && self.index == index && self.bytes.as_slice() == data
    }
    fn clear(&self, s: &mut Service, serial: u64, card: Status) -> Result<()> {
        s.book_guard(serial, card)?;
        self.file.verify(s, self.index, &self.bytes)?;
        s.same_book(serial)?;
        let empty = vec![0xff; self.file.len];
        self.file.replace(s, self.index, &empty)?;
        s.same_book(serial)?;
        self.file.verify(s, self.index, &empty)?;
        ensure!(
            *self.file.read(s, self.index)? == empty,
            notice!("contacts_unknown")
        );
        s.same_book(serial)
    }
}
pub(in crate::service::contacts) struct LinkedEmail {
    mail: Item,
    pointer: Option<(Item, usize)>,
    text: Zeroizing<String>,
}

impl LinkedEmail {
    pub(in crate::service::contacts) fn inspect(
        s: &mut Service,
        book: &Book,
        slot: usize,
    ) -> Result<Self> {
        let (bank, index) = book.locate(slot)?;
        ensure!(
            book.0.len() == 1 && bank.visible(s, index)?,
            notice!("contacts_protected")
        );
        let links = &bank.links;
        let mut files = links.files().filter(|q| q.0 == 0xca);
        let &(_, id) = files.next().context(notice!("contacts_protected"))?;
        ensure!(files.next().is_none(), notice!("contacts_protected"));
        let file = Bank::load(s, id)?;
        let (mail, pointer) = if let Some(offset) = links.indirect.iter().position(|q| q.0 == 0xca)
        {
            let iap = links.direct(0xc1).context(notice!("contacts_layout"))?;
            let addr = Bank::load(s, iap)?;
            ensure!(
                addr.count == bank.count && addr.len == links.indirect.len(),
                notice!("contacts_layout")
            );
            let ptr = Item::open(s, addr, index)?;
            let target = usize::from(ptr.bytes[offset]);
            ensure!(
                (1..=file.count).contains(&target)
                    && ptr
                        .bytes
                        .iter()
                        .enumerate()
                        .all(|(i, b)| i == offset || *b == 0xff),
                notice!("contacts_protected")
            );
            (Item::open(s, file, target)?, Some((ptr, offset)))
        } else {
            ensure!(file.count == bank.count, notice!("contacts_layout"));
            (Item::open(s, file, index)?, None)
        };
        let bytes = if pointer.is_some() {
            email::backlink(&mail.bytes, links.sfi, index).context(notice!("contacts_protected"))?
        } else {
            mail.bytes.as_slice()
        };
        let text = Zeroizing::new(
            record::alpha(bytes)
                .filter(|x| !x.is_empty())
                .context(notice!("contacts_protected"))?,
        );
        Ok(Self {
            mail,
            pointer,
            text,
        })
    }
    pub(super) fn matches_link(
        &self,
        tag: u8,
        id: u16,
        index: usize,
        bytes: &[u8],
    ) -> Option<bool> {
        match (&self.pointer, tag) {
            (Some((ptr, _)), 0xc1) => Some(ptr.matches(id, index, bytes)),
            (None, 0xca) => Some(self.mail.matches(id, index, bytes)),
            _ => None,
        }
    }
    pub(in crate::service::contacts) fn digest(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        for v in std::iter::once(&self.mail).chain(self.pointer.iter().map(|(ptr, _)| ptr)) {
            hash.update(v.file.id.to_be_bytes());
            hash.update(v.file.len.to_be_bytes());
            hash.update(v.file.count.to_be_bytes());
            hash.update(v.index.to_be_bytes());
            hash.update(&*v.bytes);
        }
        hash.finalize().into()
    }
    pub(in crate::service::contacts) fn confirm(
        &self,
        s: &mut Service,
        serial: u64,
        address: &str,
    ) -> Result<()> {
        ensure!(address == self.text.as_str(), notice!("contacts_stale"));
        if let Some((ptr, offset)) = &self.pointer {
            // Direct records already have a unique owner. For the
            // indirect form also rule out a stray second pointer,
            // even in a slot whose primary contact is empty.
            let deadline = boot_time() + 15.;
            for i in 1..=ptr.file.count {
                if i == ptr.index {
                    continue;
                }
                s.same_book(serial)?;
                ensure!(boot_time() < deadline, notice!("contacts_stale"));
                let r = ptr.file.read(s, i)?;
                ensure!(
                    r[*offset] != ptr.bytes[*offset],
                    notice!("contacts_protected")
                );
            }
            ptr.file.verify(s, ptr.index, &ptr.bytes)?;
        }
        s.same_book(serial)
    }
    pub(in crate::service::contacts) fn erase(
        &self,
        s: &mut Service,
        serial: u64,
        card: Status,
    ) -> Result<()> {
        // Clear personal data first. Never free a pointer to a row
        // containing private data if the first update was inconclusive.
        self.mail.clear(s, serial, card)?;
        if let Some((pointer, _)) = &self.pointer {
            pointer.clear(s, serial, card)?;
        }
        Ok(())
    }
}
