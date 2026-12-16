//! TS 31.102 4.4.2.2 and 4.4.2.13. Type 2 pointer offsets count all
//! Type 2 descriptors, not just the ones carrying email.
use super::*;
impl Book {
    /// Count physical rows, including orphans. A file referenced by
    /// multiple banks is counted just once. Never emit address data.
    pub(in crate::service::contacts) fn email_files(&self, p: &mut impl Radio) -> Result<Book> {
        let mut files: Vec<Bank> = Vec::new();
        for &(_, id) in self
            .0
            .iter()
            .flat_map(|b| b.links.files())
            .filter(|q| q.0 == 0xca)
        {
            if files.iter().any(|v| v.id == id) {
                continue;
            }
            ensure!(
                files.len() < BANKS
                    && !self
                        .0
                        .iter()
                        .any(|b| b.links.files().any(|q| q.1 == id && q.0 != 0xca)),
                notice!("contacts_layout")
            );
            files.push(Bank::load(p, id)?);
        }
        Ok(Book(files))
    }
}
impl Bank {
    pub(super) fn emails(&self, p: &mut impl Radio, index: usize) -> Result<(Vec<String>, bool)> {
        let mut emails = vec![];
        let mut incomplete = false;
        for &(_, id) in self.links.direct.iter().filter(|q| q.0 == 0xca) {
            let bytes = self.linked(p, id, index)?;
            if !record::empty(&bytes) {
                append(&mut emails, &mut incomplete, &bytes);
            }
        }
        if self.links.indirect.iter().any(|q| q.0 == 0xca) {
            let iap = self
                .links
                .direct(0xc1)
                .context(notice!("contacts_layout"))?;
            let refs = self.linked(p, iap, index)?;
            if refs.len() != self.links.indirect.len() {
                return Ok((emails, true));
            }
            for (&ptr, &(kind, id)) in refs.iter().zip(&self.links.indirect) {
                if kind != 0xca || ptr == 0xff {
                    continue;
                }
                let f = Self::load(p, id)?;
                if ptr == 0 || usize::from(ptr) > f.count || f.len < 3 {
                    incomplete = true;
                    continue;
                }
                let row = f.read(p, ptr as usize)?;
                let Some(text) = backlink(&row, self.links.sfi, index) else {
                    incomplete = true;
                    continue;
                };
                append(&mut emails, &mut incomplete, text);
            }
        }
        Ok((emails, incomplete))
    }
}
pub(super) fn backlink(row: &[u8], sfi: Option<u8>, index: usize) -> Option<&[u8]> {
    let [text @ .., file, slot] = row else {
        return None;
    };
    if usize::from(*slot) != index || *file != sfi.unwrap_or(255) {
        return None;
    }
    Some(text)
}
fn append(list: &mut Vec<String>, incomplete: &mut bool, data: &[u8]) {
    if let Some(v) = record::alpha(data).filter(|s| !s.is_empty()) {
        list.push(v);
    } else {
        *incomplete = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrong_backlink_never_leaks_another_records_email() {
        let mut row = b"a\0example.test".to_vec();
        row.extend([0xff, 1, 3]);
        assert!(backlink(&row, Some(2), 3).is_none());
        assert!(backlink(&row, Some(1), 2).is_none());
        assert_eq!(
            record::alpha(backlink(&row, Some(1), 3).unwrap()).as_deref(),
            Some("a@example.test")
        );
        assert!(backlink(&[], None, 3).is_none());
    }
}
