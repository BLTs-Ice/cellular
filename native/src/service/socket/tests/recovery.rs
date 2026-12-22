//! The user must not be left without service, whatever the port, the driver
//! or the modem does.
use super::{modem::*, *};

#[test]
fn attach_register_and_connect() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    assert_eq!(rig.s.state["rat"], "4G");
    assert_eq!(rig.s.state["data"], false);
    assert_eq!(request(&mut rig.s, b"data on\n")?, "ok\n");
    assert_eq!(rig.s.state["data"], true);
    assert_eq!(rig.modem.phone().linked.as_ref().unwrap()["cid"], 0);
    assert_eq!(request(&mut rig.s, b"data off\n")?, "ok\n");
    assert!(rig.modem.phone().linked.is_none());
    assert!(rig.modem.cell().sessions.is_empty());
    Ok(())
}

fn ringing(rig: &mut Rig) -> Result<BufReader<UnixStream>> {
    rig.attached()?;
    let client = subscribe(&mut rig.s)?;
    rig.modem.ring(3)?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    Ok(client)
}

#[test]
fn a_late_answer_does_not_drop_a_call() -> Result<()> {
    let mut rig = Rig::new()?;
    let mut client = ringing(&mut rig)?;
    assert_eq!(event(&mut client)?["state"], "incoming");
    // One answer takes longer than the service waits for it.
    rig.modem.cell().late = Some(((7, 283), 6.));
    rig.s.radio.poll = 0.;
    rig.run(5.5)?;
    rig.modem.cell().late = None;
    assert_eq!(rig.s.state["call"], "incoming");
    assert_eq!(rig.s.state["modem"], true);
    rig.run(1.)?;
    assert_eq!(request(&mut rig.s, b"answer\n")?, "ok call=3\n");
    rig.until(2., |s| s.state["call"] == "active")?;
    assert_eq!(rig.s.state["error"], "");
    Ok(())
}

#[test]
fn a_refused_poll_does_not_drop_a_call() -> Result<()> {
    let mut rig = Rig::new()?;
    ringing(&mut rig)?;
    for key in [(7, 283), (8, 259)] {
        rig.modem.cell().reject = [key].into();
        rig.s.radio.poll = 0.;
        rig.run(0.3)?;
        assert_eq!(rig.s.state["call"], "incoming", "{key:?}");
        assert_eq!(rig.s.state["modem"], true, "{key:?}");
    }
    Ok(())
}

#[test]
fn clients_learn_that_a_lost_port_ended_the_call() -> Result<()> {
    let mut rig = Rig::new()?;
    let mut client = ringing(&mut rig)?;
    assert_eq!(event(&mut client)?["state"], "incoming");
    rig.modem.unplug();
    rig.until(2., |s| s.state["modem"] == false)?;
    let ended = event(&mut client)?;
    assert_eq!(ended["event"], "call");
    assert_eq!(ended["id"], 3);
    assert_eq!(ended["state"], "ended");
    assert_eq!(ended["number"], "+15550100000");
    assert_eq!(rig.s.state["call"], "idle");
    assert_eq!(rig.s.state["error_code"], "modem_lost");
    Ok(())
}

/// The modem keeps the session of the old port and refuses a second one for
/// the same APN. It does so in one of two ways.
fn reload(strict: bool, ipv4_only: bool) -> Result<f64> {
    let mut rig = Rig::new()?;
    rig.modem.cell().ipv4_only = ipv4_only;
    rig.attached()?;
    let _ = request(&mut rig.s, b"data on\n")?;
    rig.until(30., |s| s.state["data"] == true)?;
    rig.modem.cell().strict = strict;
    rig.modem.unplug();
    rig.until(2., |s| s.state["modem"] == false)?;
    rig.modem.plug()?;
    let took = rig.until(90., |s| s.state["data"] == true)?;
    eprintln!("data after a reload: {took:.1} s (strict {strict}, IPv4 only {ipv4_only})");
    let mut cell = rig.modem.cell();
    cell.sessions.retain(|_, apn| apn == INTERNET);
    assert_eq!(cell.sessions.len(), 1);
    Ok(took)
}

#[test]
fn data_returns_soon_after_a_driver_reload() -> Result<()> {
    assert!(reload(false, false)? < 8.);
    Ok(())
}

#[test]
fn data_returns_soon_after_a_driver_reload_on_a_strict_modem() -> Result<()> {
    assert!(reload(true, false)? < 8.);
    Ok(())
}

#[test]
fn an_ipv4_only_network_is_remembered_across_a_driver_reload() -> Result<()> {
    assert!(reload(false, true)? < 8.);
    Ok(())
}

#[test]
fn a_restarted_service_keeps_the_session_and_knows_an_ipv4_only_network() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.modem.cell().ipv4_only = true;
    rig.attached()?;
    let _ = request(&mut rig.s, b"data on\n")?;
    rig.until(30., |s| s.state["data"] == true)?;
    let starts = rig.modem.cell().count((3, 258));
    rig.restart()?;
    rig.until(5., |s| s.state["data"] == true)?;
    assert_eq!(rig.modem.cell().count((3, 258)), starts);
    // The next session needs no second refusal to learn the same again.
    rig.modem.hang_session(INTERNET)?;
    rig.until(2., |s| s.state["error_code"] == "session_closed")?;
    let took = rig.until(30., |s| s.state["data"] == true)?;
    eprintln!("data after a restart and a closed session: {took:.1} s");
    assert!(took < 8., "{took:.1} s");
    assert_eq!(rig.modem.cell().count((3, 258)), starts + 1);
    Ok(())
}

#[test]
fn a_modem_back_in_its_boot_rom_is_started_again() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    assert_eq!(request(&mut rig.s, b"data on\n")?, "ok\n");
    rig.modem.reset();
    // Starting it is a helper's work. Nothing left from before may block it.
    let modem = rig.modem.clone();
    rig.until(6., |_| !modem.phone().helpers.is_empty())?;
    assert_eq!(modem.phone().helpers, ["--prepare"]);
    // The start went well and the port is there again.
    modem.plug()?;
    rig.until(20., |s| s.state["data"] == true)?;
    assert_eq!(rig.s.state["error"], "");
    Ok(())
}
