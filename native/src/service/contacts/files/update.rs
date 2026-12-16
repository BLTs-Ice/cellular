//! One primary ADN row per change. Only an explicit linked deletion
//! can also clear an email and its pointer. No general file interface.
//! Verify the complete preimage through both SIM transports. No data is
//! sent after a rejected, missing or ambiguous update response.
use super::*;

impl Book {
    /// TS 31.102 §4.4.2. For a synchronised phonebook a direct ADN
    /// update would leave the card's UID and change counter out of step.
    /// Use the card-managed mapping only when there is one public bank,
    /// a PBC file and the same geometry and contents at the GSM alias.
    /// A card without that mapping must refuse the edit.
    pub(in crate::service::contacts) fn update_target(
        &self,
        port: &mut impl Radio,
        slot: usize,
        original: &[u8],
        email: Option<&LinkedEmail>,
    ) -> Result<Bank> {
        let (bank, index) = self.locate(slot)?;
        ensure!(bank.id != LEGACY, notice!("contacts_protected"));
        bank.check_links(port, index, email)?;
        if bank.links.direct(0xc9).is_none() {
            return Ok(bank.clone());
        }
        ensure!(
            self.0.len() == 1 && bank.links.direct(0xc5).is_some(),
            notice!("contacts_protected")
        );
        let mapped = Bank::load(port, LEGACY).context(notice!("contacts_protected"))?;
        ensure!(
            mapped.len == bank.len && mapped.count == bank.count,
            notice!("contacts_protected")
        );
        ensure!(
            mapped.read(port, index)?.as_slice() == original,
            notice!("contacts_verify")
        );
        Ok(mapped)
    }
}

impl Bank {
    /// Never overwrite secondary contacts or links. A stale IAP could
    /// attach someone else's number or email to a newly created record.
    fn check_links(
        &self,
        port: &mut impl Radio,
        index: usize,
        email: Option<&LinkedEmail>,
    ) -> Result<()> {
        ensure!(self.visible(port, index)?, notice!("contacts_protected"));
        for &(tag, id) in &self.links.direct {
            match tag {
                // Visibility was checked above. UID selects the mapped path.
                0xc5 | 0xc9 => continue,
                0xc1 | 0xc3 | 0xc4 | 0xc6 | 0xca | 0xcc => {
                    let r = self.linked(port, id, index)?;
                    if tag == 0xc1 {
                        ensure!(
                            r.len() == self.links.indirect.len(),
                            notice!("contacts_protected")
                        );
                    }
                    ensure!(
                        email
                            .and_then(|v| v.matches_link(tag, id, index, &r))
                            .unwrap_or_else(
                                || record::empty(&r) || (tag == 0xc6 && r.iter().all(|&c| c == 0))
                            ),
                        notice!("contacts_protected")
                    );
                }
                _ => bail!(notice!("contacts_protected")),
            }
        }
        Ok(())
    }

    fn transfer(
        &self,
        port: &mut impl Radio,
        index: usize,
        update: Option<&[u8]>,
    ) -> Result<Zeroizing<Vec<u8>>> {
        ensure!(
            (1..=self.count).contains(&index)
                && (1..=255).contains(&self.len)
                && (self.id == LEGACY || (0x4f01..=0x4ffe).contains(&self.id))
                && self.links.direct(0xc9).is_none()
                && !matches!(self.id, PBR | 0x4f22..=0x4f24),
            notice!("contacts_layout")
        );
        let mut cmd = Zeroizing::new([0; 272]);
        let mut args = file(self.id);
        args.insert(1, int(3, 0));
        cmd[8..13].copy_from_slice(&[0, 0xb2, index as u8, 4, self.len as u8]);
        let n = if let Some(row) = update {
            ensure!(row.len() == self.len, notice!("contacts_layout"));
            cmd[9] = 0xdc;
            cmd[13..13 + row.len()].copy_from_slice(row);
            row.len() + 5
        } else {
            5
        };
        cmd[4..8].copy_from_slice(&(n as u32).to_le_bytes());
        args.push(field(7, &cmd[..]));
        let reply = port.request((11, 257), args, 8.)?;
        let data = payload(&reply, (11, 513), 788)?;
        let length = word(data, 0x208)? as usize;
        let expected = if update.is_some() { 2 } else { 2 + self.len };
        ensure!(
            reply.num(8) == Some(0) && length == expected,
            notice!("contacts_verify")
        );
        let (bytes, sw) = data[0x20c..0x20c + length].split_at(length - 2);
        ensure!(
            matches!(sw, [0x90, 0] | [0x91, _])
                && reply.get(6) == &sw[..1]
                && reply.get(7) == &sw[1..],
            notice!("contacts_verify")
        );
        Ok(Zeroizing::new(bytes.to_vec()))
    }
    pub(in crate::service::contacts) fn verify(
        &self,
        port: &mut impl Radio,
        index: usize,
        expected: &[u8],
    ) -> Result<()> {
        let check = self
            .transfer(port, index, None)
            .context(notice!("contacts_verify"))?;
        ensure!(&check[..] == expected, notice!("contacts_verify"));
        Ok(())
    }
    pub(in crate::service::contacts) fn replace(
        &self,
        port: &mut impl Radio,
        index: usize,
        row: &[u8],
    ) -> Result<()> {
        self.transfer(port, index, Some(row)).map(|_| ())
    }
}
