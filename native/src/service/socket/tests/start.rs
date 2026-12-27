//! Bringing the modem up: at boot, and after it was lost.
use super::{modem::*, *};
use crate::prepare;

#[test]
fn the_modem_starts_with_mobile_data_off() -> Result<()> {
    // Calls and messages need the modem, whatever was chosen for data.
    for preference in [None, Some(false), Some(true)] {
        let mut rig = Rig::new()?;
        if let Some(on) = preference {
            let saved = json!({"umts":true,"lte":true,"data":on});
            fs::write(rig.s.storage.join("settings.json"), saved.to_string())?;
            rig.restart()?;
        }
        rig.modem.reset();
        rig.turn()?;
        assert_eq!(
            rig.modem.phone().helpers,
            ["--prepare"],
            "with data {preference:?}"
        );
        assert_eq!(rig.s.state["busy_code"], "preparing");
        rig.modem.plug()?;
        rig.attached()?;
        assert_eq!(rig.s.state["data_wanted"], preference == Some(true));
        assert_eq!(rig.s.state["busy"], "");
    }
    Ok(())
}

#[test]
fn preparing_does_not_wait_for_a_network() -> Result<()> {
    let rig = Rig::new()?;
    rig.modem.cell().registered = false;
    let mut port = Port::new(rig.s.host.open(&rig.s.board)?)?;
    let start = now();
    prepare::ready(
        &mut port,
        &[],
        || Ok(vec![0; 2050]),
        crate::apn::Apn::for_home,
    )?;
    let took = now() - start;
    eprintln!("prepared without a network in {took:.1} s");
    assert!(took < 5., "{took:.1} s");
    Ok(())
}

#[test]
fn a_late_activation_report_counts() -> Result<()> {
    let mut rig = Rig::new()?;
    // After a cold start the modem needs a while to check the ticket.
    rig.modem.cell().activation = 2;
    rig.attached()?;
    assert_eq!(rig.s.state["activation"], "not-ready");
    let mut table = vec![0; 8];
    table[4] = 1;
    rig.modem.cell().activation = 0;
    rig.modem
        .tell((63, 775), vec![field(1, [0]), field(8, table)])?;
    rig.until(2., |s| s.state["activation"] == "active")?;
    Ok(())
}

#[test]
fn an_activation_that_failed_is_repeated_without_mobile_data() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.modem.cell().activation = 1;
    rig.attached()?;
    assert_eq!(rig.s.state["activation"], "restricted");
    let tickets = rig.modem.cell().count((63, 264));
    rig.run(30.)?;
    assert_eq!(rig.modem.cell().count((63, 264)), tickets);
    rig.until(60., |s| s.state["activation"] == "active")?;
    assert_eq!(rig.modem.cell().count((63, 264)), tickets + 1);
    assert_eq!(rig.s.state["data_wanted"], false);
    Ok(())
}

fn hotplug_board(root: &Path) -> Result<Board> {
    for (name, value) in [
        ("proc/device-tree/compatible", "apple,d101\0"),
        ("sys/bus/pci/slots/3/address", "0000:00:03\n"),
        ("sys/bus/pci/slots/3/power", "0\n"),
    ] {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, value)?;
    }
    Ok(Board::under(root.into(), env!("CARGO_MANIFEST_DIR").into()))
}

#[test]
fn hotplug_restart_reports_a_failed_power_write() -> Result<()> {
    struct Failure;
    impl crate::service::host::Host for Failure {
        fn busy(&self) -> bool {
            false
        }
        fn power_slot(&self, _: &Board, _: bool) -> Result<bool> {
            Err(std::io::Error::from_raw_os_error(libc::EIO).into())
        }
    }
    let (root, mut service) = owner()?;
    service.board = hotplug_board(root.path())?;
    service.host = Box::new(Failure);
    service.radio.sim.waiting = true;
    let retry = boot_time() + 60.;
    service.start.next = retry;
    let reply = request(&mut service, b"modem restart\n")?;
    assert_eq!(reply, "error: The modem could not be started\n");
    assert_eq!(service.state["error_code"], "start_failed");
    assert!(service.radio.sim.waiting);
    assert_eq!(service.start.next, retry);
    Ok(())
}

#[test]
fn hotplug_sim_removal_keeps_the_slot_powered_for_reinsertion() -> Result<()> {
    use crate::sim_pin::{Lock, Status};
    let mut rig = Rig::new()?;
    rig.s.board = hotplug_board(rig.dir.path())?;
    let pci = rig.dir.path().join("sys/bus/pci/devices/0000:03:00.0");
    fs::create_dir_all(&pci)?;
    fs::write(pci.join("vendor"), "0x8086\n")?;
    fs::write(pci.join("device"), "0x7360\n")?;
    assert!(rig.s.board.detect().is_some());
    let power = rig.s.board.slot_power().unwrap();
    fs::write(&power, "1\n")?;
    rig.attached()?;
    let mut absent = Status::default();
    absent.lock = Lock::Absent;
    rig.s.track_sim(absent)?;
    assert!(rig.s.radio.sim.waiting);
    assert_eq!(fs::read_to_string(&power)?.trim(), "1");
    assert!(rig.s.port.is_some());
    rig.s.poll_card()?;
    assert_eq!(rig.s.radio.sim.status.lock, Lock::Ready);
    assert!(!rig.s.radio.sim.waiting);
    assert_eq!(fs::read_to_string(&power)?.trim(), "1");
    Ok(())
}
