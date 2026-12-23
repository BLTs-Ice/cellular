//! Cold preparation runs under its own lock. It never starts a data
//! session. The owner re-reads the user's latest data choice afterwards.
//! It also restarts a modem that no longer answers. The owner has closed
//! the port by then, and decides how often this may happen.
use crate::{
    ari::*,
    firmware, network,
    settings::settings,
    sim_pin::{Lock, Status},
    sys::*,
};
use anyhow::{ensure, Result};
use cellular::{
    board::{Board, PCI, ROM, RPC},
    RUN, STATE,
};
use std::{
    fs::{File, OpenOptions},
    path::Path,
};

pub const LOCK: &str = "/run/cellular/start.lock";
pub const PDP: &str = "/run/cellular/pdp.json";
const STOP: &str = "/run/cellular/pdp-stop.json";
const IMS: &str = "/run/cellular/ims-pdn.json";
const CALLS: &str = "/run/cellular/calls.json";

pub fn busy() -> bool {
    match File::open(LOCK) {
        Ok(f) => f.try_lock().is_err(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

pub fn ticket() -> Result<Vec<u8>> {
    let data = private_file(&Path::new(STATE).join("activation-ticket.der"), 2048)?;
    let mut manifest = (data.len() as u16).to_le_bytes().to_vec();
    manifest.extend_from_slice(&data);
    manifest.resize(2050, 0);
    Ok(manifest)
}

/// Shows in the journal where a slow start spends its time.
fn step(began: f64, what: &str) {
    eprintln!("cellular: {what} after {:.1} s", now() - began);
}

fn until(end: f64, mut condition: impl FnMut() -> Result<bool>) -> Result<()> {
    while !condition()? {
        ensure!(now() < end, "modem readiness timeout");
        nap(0.25);
    }
    Ok(())
}

pub fn ready(port: &mut impl Radio, ticket: impl FnOnce() -> Result<Vec<u8>>) -> Result<()> {
    ensure!(
        port.ask((1, 269), vec![])?.require(1)? == 4,
        "modem not ready"
    );
    let mode = port.ask((1, 271), vec![])?;
    ensure!(
        mode.get(1).len() == 24 && word(mode.get(1), 8)? == 1,
        "modem is not in normal mode"
    );
    let sim = port.request((11, 258), vec![int(1, 0)], 12.0)?;
    let lock = Status::decode(&sim).lock;
    if lock.user_action() || lock == Lock::Absent {
        return Ok(());
    }
    ensure!(sim.require(3)? == 5, "SIM not ready");
    port.ask((1, 18), subscription(&[(7, 769), (3, 769)]))?;
    let manifest = ticket()?;
    port.ask((63, 263), vec![tv(1, [1], 0)])?;
    port.request((63, 264), vec![tv(1, manifest, 0)], 10.0)?
        .require(1)?;
    settings(port, true);
    let reg = port.ask((7, 283), vec![int(1, 0)])?;
    if reg.require(6)? == 3 {
        ensure!(
            port.ask((7, 280), ints(&[(1, 0), (3, 0)]))?.require(3)? == 0,
            "automatic attach refused"
        );
    }
    // The modem goes on by itself. The owner follows the registration and
    // is already of use without one, for Wi-Fi Calling or the SIM.
    Ok(())
}

/// Bind the driver to the modem once more. A modem that still runs keeps its
/// firmware and its registration.
fn rebind(board: &Board) -> Result<()> {
    board.rebind(|| {
        // The driver may free what a link that is up still uses. The one for
        // IMS goes away with the network namespace of its worker.
        network::down();
        nap(0.5);
    })
}

pub fn prepare(board: &Board, restart: bool) -> Result<()> {
    let began = now();
    let lock = OpenOptions::new().append(true).create(true).open(LOCK)?;
    lock.try_lock()?;
    ensure!(
        Path::new(RUN).is_dir() && board.detect().is_some(),
        "unknown device"
    );
    let driver = Path::new(PCI).join("driver");
    let bound = |seconds| until(now() + seconds, || Ok(driver.exists()));
    let port = || {
        until(
            now() + 10.0,
            || Ok(board.present(ROM) || board.present(RPC)),
        )
    };
    let mut fresh = false;
    if !driver.exists() {
        run(&["/usr/bin/modprobe", "iosm"], 15)?;
        if bound(2.0).is_err() {
            // Loaded already. A restart did not get past taking it off.
            board.bind()?;
            bound(10.0)?;
        }
        fresh = true;
    }
    ensure!(board.bound(), "unexpected PCI driver");
    if restart && !fresh {
        rebind(board)?;
        step(began, "driver bound again");
        fresh = true;
    }
    if port().is_err() {
        // The driver has given the modem up, or never got an answer.
        ensure!(!fresh, "no modem port");
        rebind(board)?;
        step(began, "driver bound again");
        port()?;
    }
    if board.present(RPC) {
        return Ok(());
    }
    // A modem in its boot ROM has forgotten every session and call.
    for record in [PDP, STOP, IMS, CALLS] {
        unlink(record)?;
    }
    firmware::boot(board)?;
    step(began, "firmware sent");
    let end = now() + 145.0;
    until(end, || Ok(board.present(RPC)))?;
    step(began, "modem port present");
    let mut port = Port::new(board.open(RPC)?)?;
    until(end, || Ok(port.ask((1, 269), vec![])?.require(1)? == 4))?;
    step(began, "modem firmware ready");
    until(end, || {
        let sim = port.request((11, 258), vec![int(1, 0)], 12.0)?;
        // Release ownership to the interactive service while the card
        // waits for its owner. No credentials in the preparation helper.
        let lock = Status::decode(&sim).lock;
        Ok(sim.require(3)? == 5 || lock.user_action() || lock == Lock::Absent)
    })?;
    step(began, "SIM read");
    ready(&mut port, ticket)?;
    step(began, "modem prepared");
    Ok(())
}
