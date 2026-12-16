//! Bind each explicit write to a slot, a card, a layout and a snapshot.
//! The prompt stores only a digest of the previous contact.
use super::*;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub(super) struct Change {
    token: String,
    expires: f64,
    serial: u64,
    card: Status,
    layout: Book,
    slot: usize,
    op: String,
    before: [u8; 32],
    email: Option<[u8; 32]>,
}
fn expected(op: &str, slot: usize, row: &[u8]) -> Result<()> {
    if matches!(op, "write" | "check") {
        ensure!(record::empty(row), notice!("contacts_full"))
    } else {
        ensure!(
            !record::empty(row)
                && row.ends_with(&[255, 255])
                && record::entry(slot, row)["complete"] == true,
            notice!("contacts_protected")
        )
    }
    Ok(())
}

fn text(input: &str) -> Result<Zeroizing<String>> {
    if input == "-" {
        return Ok(Zeroizing::new(String::new()));
    }
    ensure!(
        !input.is_empty() && input.len() <= 1536,
        notice!("contacts_input")
    );
    let bytes = hex::decode(input).ok().context(notice!("contacts_input"))?;
    let text = String::from_utf8(bytes)
        .ok()
        .context(notice!("contacts_input"))?;
    Ok(Zeroizing::new(text))
}
fn replacement(
    op: &str,
    fields: &[&str],
    slot: usize,
    before: &[u8],
) -> Result<Zeroizing<Vec<u8>>> {
    let mut remaining = fields;
    if op != "write" {
        let [name, number, rest @ ..] = remaining else {
            bail!(notice!("contacts_input"))
        };
        let old = record::entry(slot, before);
        ensure!(
            old["name"] == text(name)?.as_str() && old["number"] == text(number)?.as_str(),
            notice!("contacts_stale")
        );
        remaining = rest;
    }
    match (op, remaining) {
        ("remove", []) | ("remove-with-email", [_]) => Ok(Zeroizing::new(vec![255; before.len()])),
        ("write" | "replace", [name, number]) => {
            let next = record::encode(&text(name)?, &text(number)?, before.len())?;
            ensure!(next.as_slice() != before, notice!("contacts_input"));
            Ok(next)
        }
        _ => bail!(notice!("contacts_input")),
    }
}

impl Service {
    pub(super) fn edit_contact(&mut self, op: &str, slot: usize, tail: &[&str]) -> Result<String> {
        let with_email = op == "remove-with-email";
        let Some((token, fields)) = tail.split_first() else {
            if op != "check" {
                self.radio.contacts.change = None;
            }
            let (serial, card) = self.book_card()?;
            ensure!(
                card.identified() && card.usim,
                notice!("contacts_protected")
            );
            let layout = Book::open(self, true)?;
            let (bank, index) = layout.locate(slot)?;
            self.same_book(serial)?;
            let before = bank.read(self, index)?;
            expected(op, slot, &before)?;
            let email = with_email
                .then(|| files::LinkedEmail::inspect(self, &layout, slot))
                .transpose()?;
            let target = layout.update_target(self, slot, &before, email.as_ref())?;
            target.verify(self, index, &before)?;
            self.book_guard(serial, card)?;
            if op == "check" {
                // Only read both copies of the empty record. No prompt,
                // reservation or claim about the card's write permissions.
                return Ok(json!({"slot":slot,"empty":true,"checked":true,
                    "name_bytes":bank.len-14,"max_digits":20})
                .to_string());
            }
            let token = hex::encode(random::<16>()?);
            let reply = json!({"slot":slot,"token":token,"name_bytes":bank.len-14,"max_digits":20});
            self.radio.contacts.change = Some(Change {
                token,
                expires: boot_time() + 120.,
                serial,
                card,
                layout,
                slot,
                op: op.to_owned(),
                before: Sha256::digest(&before).into(),
                email: email.as_ref().map(files::LinkedEmail::digest),
            });
            return Ok(reply.to_string());
        };
        let p = self
            .radio
            .contacts
            .change
            .take()
            .context(notice!("contacts_stale"))?;
        ensure!(
            p.slot == slot && p.op == op && p.token == *token && boot_time() < p.expires,
            notice!("contacts_stale")
        );
        self.book_guard(p.serial, p.card)?;
        let layout = Book::open(self, true)?;
        ensure!(layout == p.layout, notice!("contacts_stale"));
        let (bank, index) = layout.locate(slot)?;
        let before = bank.read(self, index)?;
        ensure!(
            Sha256::digest(&before)[..] == p.before,
            notice!("contacts_stale")
        );
        expected(op, slot, &before)?;
        let row = replacement(op, fields, slot, &before)?;
        let email = with_email
            .then(|| files::LinkedEmail::inspect(self, &layout, slot))
            .transpose()?;
        ensure!(
            email.as_ref().map(files::LinkedEmail::digest) == p.email,
            notice!("contacts_stale")
        );
        if let Some(mail) = &email {
            mail.confirm(self, p.serial, &text(fields[2])?)?;
        }
        let target = layout.update_target(self, slot, &before, email.as_ref())?;
        self.book_guard(p.serial, p.card)?;
        target.verify(self, index, &before)?;
        self.same_book(p.serial)?;
        ensure!(boot_time() < p.expires, notice!("contacts_stale"));
        self.radio.contacts.scan = None;
        // From this point there must be no automatic retry, even if the
        // client disconnects, the card changes or readback fails.
        let mut once = || -> Result<()> {
            if let Some(mail) = &email {
                mail.erase(self, p.serial, p.card)?;
                self.book_guard(p.serial, p.card)?;
                ensure!(
                    bank.read(self, index)? == before,
                    notice!("contacts_unknown")
                );
                ensure!(
                    layout.update_target(self, slot, &before, None)? == target,
                    notice!("contacts_unknown")
                );
                target.verify(self, index, &before)?;
                self.same_book(p.serial)?;
            }
            target.replace(self, index, &row)?;
            self.same_book(p.serial)?;
            target.verify(self, index, &row)?;
            ensure!(bank.read(self, index)? == row, notice!("contacts_unknown"));
            ensure!(bank.visible(self, index)?, notice!("contacts_unknown"));
            self.book_guard(p.serial, p.card)
        };
        once().context(notice!("contacts_unknown"))?;
        let mut outcome = json!({"slot":slot,"verified":true,"empty":op=="remove" || with_email});
        if with_email {
            outcome["email_removed"] = json!(true);
        }
        Ok(outcome.to_string())
    }
}
