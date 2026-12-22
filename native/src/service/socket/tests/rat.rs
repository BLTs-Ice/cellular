use super::*;
use std::os::fd::OwnedFd;

// Reply to one network type change, and to its read-back when it is accepted.
fn change(p: &mut Port, umts: u32, lte: u32, accepted: bool) -> Result<()> {
    let set = p.read(now() + 2.)?;
    assert_eq!(set.key, (8, 258));
    let flags = [1, 1, umts, lte, 0].map(u32::to_le_bytes).concat();
    assert_eq!(set.get(3), flags);
    p.send(
        (8, 514),
        vec![int(1, 0), int(3, u32::from(accepted))],
        Some(set.trx),
    )?;
    if accepted {
        let read = p.read(now() + 2.)?;
        assert_eq!(read.key, (8, 259));
        let active = [1, umts, lte].map(u32::to_le_bytes).concat();
        p.send((8, 515), vec![int(1, 0), field(3, active)], Some(read.trx))?;
    }
    Ok(())
}

#[test]
fn changing_the_network_type_does_not_delay_data() -> Result<()> {
    let (_dir, mut s) = owner()?;
    let (a, b) = UnixStream::pair()?;
    s.port = Some(Port::new(File::from(OwnedFd::from(a)))?);
    let mut peer = Port::new(File::from(OwnedFd::from(b)))?;
    let modem = std::thread::spawn(move || -> Result<()> {
        change(&mut peer, 0, 0, true)?;
        change(&mut peer, 1, 0, false)
    });
    // Several short sessions in a row have reached the longest delay.
    s.data.retry_delay = 120;
    s.data.connected = now();
    assert_eq!(request(&mut s, b"max 2g\n")?, "ok\n");
    assert_eq!(s.state["max_active"], "2g");
    // The session closed by the change comes back soon. Real failures after
    // it still back off.
    for expected in [5., 10., 20.] {
        s.data.retry();
        let wait = s.data.retry_at - now();
        assert!(wait > expected - 1. && wait <= expected, "{wait}");
    }
    // A refused change closes nothing.
    s.data.retry_delay = 120;
    assert!(request(&mut s, b"max 3g\n")?.starts_with("error:"));
    assert_eq!(s.state["error_code"], "rat_refused");
    assert_eq!(s.data.retry_delay, 120);
    modem.join().unwrap()
}
