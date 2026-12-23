//! Takes the phone's activation ticket out of a copy of iOS's CommCenter
//! preferences. iOS keeps them on its encrypted volume, so the owner copies
//! that file once, from iOS running on the same phone.
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{
    fs::{DirBuilder, File},
    io::{Cursor, Read, Write},
    os::unix::fs::DirBuilderExt,
    path::Path,
};

/// The service reads no larger ticket.
const TICKET: usize = 2048;
const PREFERENCES: usize = 1024 * 1024;

fn ticket(preferences: &[u8]) -> Result<Vec<u8>> {
    let list =
        plist::Value::from_reader(Cursor::new(preferences)).context("not a property list")?;
    let text = list
        .as_dictionary()
        .and_then(|d| d.get("kPostponementTicket"))
        .and_then(plist::Value::as_dictionary)
        .and_then(|d| d.get("ActivationTicket"))
        .and_then(plist::Value::as_string)
        .context("no activation ticket in this file")?;
    let ticket = STANDARD.decode(text).context("damaged activation ticket")?;
    // A DER sequence of a few hundred bytes, with nothing after it.
    let whole = match ticket.as_slice() {
        [0x30, 0x82, high, low, rest @ ..] => {
            rest.len() == usize::from(u16::from_be_bytes([*high, *low]))
        }
        _ => false,
    };
    ensure!(whole && ticket.len() <= TICKET, "damaged activation ticket");
    Ok(ticket)
}

pub fn run(file: &Path, state: &Path) -> Result<u8> {
    let mut preferences = Vec::new();
    File::open(file)
        .with_context(|| format!("cannot read {}", file.display()))?
        .take(PREFERENCES as u64 + 1)
        .read_to_end(&mut preferences)?;
    ensure!(preferences.len() <= PREFERENCES, "not a preferences file");
    let ticket = ticket(&preferences)?;
    let folder = DirBuilder::new().recursive(true).mode(0o711).create(state);
    // The new file is readable by root alone from the start.
    let mut out = folder
        .and_then(|()| tempfile::NamedTempFile::new_in(state))
        .with_context(|| format!("cannot write to {}, run this as root", state.display()))?;
    out.write_all(&ticket)?;
    out.as_file().sync_all()?;
    out.persist(state.join("activation-ticket.der"))?;
    println!("Activation ticket stored. Delete {} now.", file.display());
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use plist::{Dictionary, Value};
    use std::{fs, os::unix::fs::PermissionsExt};

    fn der(size: u16) -> Vec<u8> {
        let mut data = vec![0x30, 0x82];
        data.extend(size.to_be_bytes());
        data.resize(4 + usize::from(size), 7);
        data
    }

    fn preferences(ticket: Value) -> Value {
        let mut inner = Dictionary::new();
        inner.insert("ActivationTicket".into(), ticket);
        let mut outer = Dictionary::new();
        outer.insert("kPostponementTicket".into(), Value::Dictionary(inner));
        Value::Dictionary(outer)
    }

    #[test]
    fn ticket_is_stored_for_root_alone() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("lib/cellular");
        let file = tmp.path().join("commcenter.plist");
        let stored = state.join("activation-ticket.der");
        // iOS writes the binary form. A second, newer ticket takes its place.
        for (size, binary) in [(682, true), (700, false)] {
            let list = preferences(Value::String(STANDARD.encode(der(size))));
            if binary {
                list.to_file_binary(&file)?;
            } else {
                list.to_file_xml(&file)?;
            }
            assert_eq!(run(&file, &state)?, 0);
            assert_eq!(fs::read(&stored)?, der(size));
            assert_eq!(stored.metadata()?.permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(fs::read_dir(&state)?.count(), 1);
        Ok(())
    }

    #[test]
    fn other_files_store_nothing() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("cellular");
        let file = tmp.path().join("commcenter.plist");
        assert!(run(&file, &state).is_err());
        fs::write(&file, "no list")?;
        assert!(run(&file, &state).is_err());
        let short = &der(682)[..600];
        let long = [der(682), vec![0]].concat();
        for ticket in [
            Value::Integer(1.into()),
            Value::String("not base64!".into()),
            Value::String(STANDARD.encode(short)),
            Value::String(STANDARD.encode(long)),
            Value::String(STANDARD.encode(der(2045))),
        ] {
            preferences(ticket).to_file_binary(&file)?;
            assert!(run(&file, &state).is_err());
        }
        Value::Dictionary(Dictionary::new()).to_file_binary(&file)?;
        assert!(run(&file, &state).is_err());
        assert!(!state.exists());
        Ok(())
    }
}
