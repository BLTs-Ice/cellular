//! Personal SIM contacts only. Read in short pages so calls and SIM
//! events can be handled between them. Store no contact list in the owner.
use super::*;
use crate::sim_pin::Status;
use files::Book;
mod changes;
mod files;
mod record;

#[derive(Default)]
pub(super) struct Session {
    scan: Option<Scan>,
    change: Option<changes::Change>,
}
struct Scan {
    layout: Book,
    card: Status,
    serial: u64,
    mode: ScanMode,
    seen: usize,
    used: usize,
    first_free: Option<usize>,
    token: String,
    expires: f64,
}

#[derive(PartialEq)]
enum ScanMode {
    Contacts,
    Capacity,
    EmailCapacity,
}

fn slot(raw: &str) -> Result<usize> {
    ensure!(
        !raw.is_empty() && raw.bytes().all(|q| q.is_ascii_digit()),
        notice!("contacts_index")
    );
    let value = raw
        .parse()
        .ok()
        .filter(|&v| v > 0)
        .context(notice!("contacts_index"))?;
    Ok(value)
}
impl Service {
    fn same_book(&self, serial: u64) -> Result<()> {
        ensure!(self.radio.sim.serial == serial, notice!("contacts_stale"));
        self.sim_idle()
    }
    fn book_card(&mut self) -> Result<(u64, Status)> {
        self.sim_idle()?;
        let serial = self.radio.sim.serial;
        let card = self.probe_sim()?;
        card.lock.check()?;
        self.same_book(serial)?;
        Ok((serial, card))
    }
    fn book_guard(&mut self, serial: u64, card: Status) -> Result<()> {
        self.same_book(serial)?;
        ensure!(self.probe_sim()? == card, notice!("contacts_stale"));
        self.same_book(serial)
    }
    fn contacts_page(&mut self, mut scan: Scan) -> Result<String> {
        let mut records = vec![];
        let total = scan.layout.total();
        let until = now() + 0.25;
        for _ in 0..(total - scan.seen).min(16) {
            self.same_book(scan.serial)?;
            let slot = scan.seen + 1;
            let (bank, index) = scan.layout.locate(slot)?;
            let row = bank.read(self, index)?;
            self.same_book(scan.serial)?;
            if record::empty(&row) {
                scan.first_free.get_or_insert(slot);
            } else {
                scan.used += 1;
                if scan.mode == ScanMode::Contacts {
                    records.push(bank.entry(self, index, slot, &row)?);
                }
            }
            scan.seen += 1;
            if scan.seen == total || now() >= until {
                break;
            }
        }
        self.book_guard(scan.serial, scan.card)?;
        let mut res = json!({"total":total,"scanned":scan.seen});
        if scan.mode == ScanMode::Contacts {
            res["contacts"] = json!(records);
        }
        if scan.seen == total {
            res["used"] = json!(scan.used);
            res["free"] = json!(total - scan.used);
            if scan.mode == ScanMode::EmailCapacity {
                return Ok(res.to_string());
            }
            let mut offset = 1;
            let books = scan
                .layout
                .0
                .iter()
                .map(|b| {
                    let v = json!({"first":offset,"count":b.count,"name_bytes":b.len-14});
                    offset += b.count;
                    v
                })
                .collect::<Vec<_>>();
            res["first_free"] = json!(scan.first_free);
            res["books"] = json!(books);
            res["max_digits"] = json!(20);
        } else {
            scan.expires = boot_time() + 30.;
            scan.token = hex::encode(random::<16>()?);
            res["next"] = json!(scan.token);
            self.radio.contacts.scan = Some(scan);
        }
        Ok(res.to_string())
    }
    pub(super) fn contacts_command(&mut self, args: &[&str]) -> Result<String> {
        match args {
            ["check", index] => self.edit_contact("check", slot(index)?, &[]),
            [op @ ("write" | "replace" | "remove" | "remove-with-email"), index, tail @ ..] => {
                self.edit_contact(op, slot(index)?, tail)
            }
            [kind @ ("capacity" | "list" | "email-capacity")] => {
                self.radio.contacts.scan = None;
                let (serial, card) = self.book_card()?;
                let mut layout = Book::open(self, card.usim)?;
                let mode = match *kind {
                    "email-capacity" => {
                        layout = layout.email_files(self)?;
                        ScanMode::EmailCapacity
                    }
                    "list" => ScanMode::Contacts,
                    _ => ScanMode::Capacity,
                };
                self.contacts_page(Scan {
                    layout,
                    card,
                    serial,
                    mode,
                    seen: 0,
                    used: 0,
                    first_free: None,
                    token: String::new(),
                    expires: 0.,
                })
            }
            ["next", token] => {
                let scan = self
                    .radio
                    .contacts
                    .scan
                    .take()
                    .context(notice!("contacts_stale"))?;
                ensure!(
                    scan.token == *token && boot_time() < scan.expires,
                    notice!("contacts_stale")
                );
                self.book_guard(scan.serial, scan.card)?;
                self.contacts_page(scan)
            }
            ["get", s] => {
                let slot = slot(s)?;
                let (serial, card) = self.book_card()?;
                let layout = Book::open(self, card.usim)?;
                let (bank, index) = layout.locate(slot)?;
                self.same_book(serial)?;
                let row = bank.read(self, index)?;
                let entry = bank.entry(self, index, slot, &row)?;
                self.book_guard(serial, card)?;
                Ok(entry.to_string())
            }
            _ => bail!(notice!("contacts_input")),
        }
    }
}
