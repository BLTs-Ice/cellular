//! What the service does to the phone itself: open the modem's port,
//! configure the network and run its helper processes. The tests put a
//! scripted modem here, so they never touch the computer they run on.
use super::*;
use crate::{apn::Apn, carrier::Plmn};
use std::net::Ipv4Addr;

pub(super) trait Host {
    fn known(&self, board: &Board) -> bool {
        board.detect().is_some()
    }
    fn power_slot(&self, board: &Board, on: bool) -> Result<bool> {
        board.power_slot(on)
    }
    fn present(&self, board: &Board, port: &str) -> bool {
        board.present(port)
    }
    fn open(&self, board: &Board) -> Result<File> {
        board.open(RPC)
    }
    /// Tells one port node from the next: a driver reload makes a new one.
    fn generation(&self, port: &Port) -> Result<Value> {
        packet::generation(&port.file)
    }
    /// Another process is working on the modem.
    fn busy(&self) -> bool {
        prepare::busy()
    }
    fn ticket(&self) -> Result<Vec<u8>> {
        prepare::ticket()
    }
    fn apn(&self, home: Plmn) -> Result<Apn> {
        Apn::for_home(home)
    }
    fn configure(&self, record: &Value) -> Result<()> {
        network::configure(record)
    }
    fn clear(&self, board: &Board) {
        if board.detect().is_some() {
            network::clear();
        }
    }
    /// Where the kernel counts the packets of the data link.
    fn statistics(&self) -> Result<PathBuf> {
        let name = network::interface()?;
        Ok(Path::new("/sys/class/net").join(name).join("statistics"))
    }
    /// The Wi-Fi interface and its address.
    fn wifi(&self) -> Option<(String, Ipv4Addr)> {
        ims::wifi_link().ok()
    }
    /// The screen is off. The phone may go to sleep at any time.
    fn dark(&self) -> bool {
        power::dark(Path::new("/sys/class/backlight"))
    }
    /// The data link is up, and the place next to it is free.
    fn room_for_ims(&self) -> Result<()> {
        ims::check_parent()
    }
    /// Run an IMS worker that owns the far end of these channels.
    fn worker(&self, channels: &[RawFd]) -> Result<Child> {
        ims::launch(channels)
    }
    /// Run this program again in one of its own modes.
    fn helper(&self, mode: &str, seconds: u32) -> std::io::Result<Child> {
        let mut cmd = command(&["/usr/lib/cellular/cellulard", mode], seconds);
        if matches!(mode, "--prepare" | "--restart") {
            // Its steps and its reason to give up belong in the journal.
            cmd.stderr(std::process::Stdio::inherit());
        }
        cmd.spawn()
    }
}

pub(super) struct Phone;
impl Host for Phone {}
