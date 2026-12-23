//! The service may crash or be stopped during a call. The call goes on in
//! the modem, and somebody must be able to answer and to end it.
use super::{modem::*, *};

/// The next event about a call.
fn call(client: &mut BufReader<UnixStream>) -> Result<Value> {
    loop {
        let v = event(client)?;
        if v["event"] == "call" {
            return Ok(v);
        }
    }
}

/// A connected call with the number that the modem has given it.
fn talking() -> Result<Rig> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.ring(3)?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    assert_eq!(request(&mut rig.s, b"answer\n")?, "ok call=3\n");
    rig.until(2., |s| s.state["call"] == "active")?;
    Ok(rig)
}

#[test]
fn a_connected_call_goes_on_after_a_crash() -> Result<()> {
    let mut rig = talking()?;
    rig.restart()?;
    let mut client = subscribe(&mut rig.s)?;
    let took = rig.until(5., |s| s.state["call"] == "active")?;
    eprintln!("call is back {took:.1} s after the start");
    let back = call(&mut client)?;
    assert_eq!(back["id"], 3);
    assert_eq!(back["direction"], "incoming");
    assert_eq!(back["state"], "active");
    assert_eq!(back["number"], "+15550100000");
    assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=3\n");
    rig.until(2., |s| s.state["call"] == "idle")?;
    assert!(rig.modem.cell().calls.is_empty());
    assert_eq!(call(&mut client)?["state"], "ended");
    // The next instance starts with nothing.
    rig.restart()?;
    rig.run(3.)?;
    assert_eq!(rig.s.state["call"], "idle");
    Ok(())
}

#[test]
fn a_ringing_call_can_be_answered_after_a_crash() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.ring(3)?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    rig.restart()?;
    rig.until(5., |s| s.state["call"] == "incoming")?;
    assert_eq!(request(&mut rig.s, b"answer\n")?, "ok call=3\n");
    rig.until(2., |s| s.state["call"] == "active")?;
    Ok(())
}

#[test]
fn a_call_that_the_modem_has_forgotten_can_be_ended() -> Result<()> {
    let mut rig = talking()?;
    rig.modem.cell().calls.clear();
    rig.restart()?;
    rig.until(5., |s| s.state["call"] == "active")?;
    assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=3\n");
    assert_eq!(rig.s.state["call"], "idle");
    // One that rang is given up when nothing more comes from the modem.
    rig.modem.ring(4)?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    rig.modem.cell().calls.clear();
    rig.restart()?;
    rig.until(5., |s| s.state["call"] == "incoming")?;
    let took = rig.until(90., |s| s.state["call"] == "idle")?;
    eprintln!("no longer ringing after {took:.0} s");
    Ok(())
}

#[test]
fn a_new_call_rings_whatever_was_left_of_an_old_one() -> Result<()> {
    let mut rig = talking()?;
    rig.modem.cell().calls.clear();
    rig.restart()?;
    rig.until(5., |s| s.state["call"] == "active")?;
    let mut client = subscribe(&mut rig.s)?;
    assert_eq!(call(&mut client)?["state"], "active");
    rig.modem.ring(3)?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    assert_eq!(call(&mut client)?["state"], "ended");
    assert_eq!(call(&mut client)?["state"], "incoming");
    // This one is real, and it may ring for as long as it likes.
    rig.run(70.)?;
    assert_eq!(rig.s.state["call"], "incoming");
    Ok(())
}

#[test]
fn a_ringing_call_that_is_still_reported_goes_on_ringing() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.ring(3)?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    rig.restart()?;
    rig.until(5., |s| s.state["call"] == "incoming")?;
    rig.modem.tell((2, 783), vec![field(2, [3]), int(3, 4)])?;
    rig.run(70.)?;
    assert_eq!(rig.s.state["call"], "incoming");
    Ok(())
}

#[test]
fn a_call_that_ended_with_its_port_is_ended_in_the_modem_too() -> Result<()> {
    let mut rig = talking()?;
    rig.modem.unplug();
    rig.until(2., |s| s.state["modem"] == false)?;
    assert_eq!(rig.s.state["call"], "idle");
    rig.modem.plug()?;
    rig.attached()?;
    rig.run(1.)?;
    assert!(rig.modem.cell().calls.is_empty());
    assert_eq!(rig.s.state["call"], "idle");
    Ok(())
}

#[test]
fn a_crash_and_a_driver_reload_leave_no_open_line() -> Result<()> {
    let mut rig = talking()?;
    rig.modem.unplug();
    rig.modem.plug()?;
    rig.restart()?;
    rig.attached()?;
    rig.run(1.)?;
    assert!(rig.modem.cell().calls.is_empty());
    assert_eq!(rig.s.state["call"], "idle");
    Ok(())
}

#[test]
fn a_call_is_adopted_only_once() -> Result<()> {
    // Perhaps it was this very call that has brought the service down.
    let mut rig = talking()?;
    rig.restart()?;
    rig.until(5., |s| s.state["call"] == "active")?;
    rig.restart()?;
    rig.attached()?;
    rig.run(1.)?;
    assert_eq!(rig.s.state["call"], "idle");
    assert!(rig.modem.cell().calls.is_empty());
    Ok(())
}

#[test]
fn a_regular_stop_ends_a_connected_call_and_lets_a_new_one_ring() -> Result<()> {
    let mut rig = talking()?;
    rig.s.leave_calls();
    assert!(rig.modem.cell().calls.is_empty());
    rig.restart()?;
    rig.attached()?;
    assert_eq!(rig.s.state["call"], "idle");
    rig.modem.ring(4)?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    rig.s.leave_calls();
    assert_eq!(rig.modem.cell().calls.len(), 1);
    rig.restart()?;
    rig.until(5., |s| s.state["call"] == "incoming")?;
    Ok(())
}

#[test]
fn declining_a_second_call_keeps_the_first() -> Result<()> {
    let mut rig = talking()?;
    rig.modem.ring(4)?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=4\n");
    rig.until(2., |s| s.state["call"] == "active")?;
    assert_eq!(rig.modem.cell().calls.iter().collect::<Vec<_>>(), [&3]);
    assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=3\n");
    rig.until(2., |s| s.state["call"] == "idle")?;
    Ok(())
}
