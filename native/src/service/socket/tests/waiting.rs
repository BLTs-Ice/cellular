//! The service waits for the network again and again. A call or a client
//! must not have to wait with it.
use super::{modem::*, *};
use std::thread;

#[test]
fn a_call_can_be_answered_while_data_connects() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    // Data is wanted, but no session becomes active.
    rig.modem.cell().unreachable = true;
    rig.s.wanted(true)?;
    let modem = rig.modem.clone();
    let caller = thread::spawn(move || {
        pace::set(PACE);
        nap(3.);
        modem.ring(3)
    });
    let answer = rig.client(5., b"answer\n");
    rig.until(60., |_| answer.is_finished())?;
    caller.join().unwrap()?;
    let (reply, took) = answer.join().unwrap();
    eprintln!("answered while data connects: {took:.1} s");
    assert_eq!(reply, "ok call=3\n");
    assert!(took < 2., "{took:.1} s");
    // The attempt goes on during the call, and so does the call.
    rig.run(5.)?;
    assert_eq!(rig.s.state["call"], "active");
    let end = rig.client(0., b"hang-up\n");
    rig.until(60., |_| end.is_finished())?;
    let (reply, took) = end.join().unwrap();
    assert_eq!(reply, "ok call=3\n");
    assert!(took < 2., "{took:.1} s");
    rig.modem.cell().unreachable = false;
    rig.until(90., |s| s.state["data"] == true)?;
    Ok(())
}

#[test]
fn a_call_can_be_answered_while_the_user_turns_data_on() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    // The packet service is not registered, calls work.
    rig.modem.cell().registered = false;
    let modem = rig.modem.clone();
    let caller = thread::spawn(move || {
        pace::set(PACE);
        nap(3.);
        modem.ring(3)
    });
    let data = rig.client(0.5, b"data on\n");
    let answer = rig.client(5., b"answer\n");
    rig.until(90., |_| answer.is_finished())?;
    caller.join().unwrap()?;
    let (reply, took) = answer.join().unwrap();
    assert_eq!(reply, "ok call=3\n");
    assert!(took < 2., "{took:.1} s");
    // The wish is kept. The rest goes on after the call.
    assert_eq!(data.join().unwrap().0, "ok\n");
    assert_eq!(rig.s.state["data_wanted"], true);
    Ok(())
}

#[test]
fn a_client_does_not_wait_for_the_network() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.cell().unreachable = true;
    rig.s.wanted(true)?;
    let calls = rig.client(5., b"calls\n");
    rig.until(60., |_| calls.is_finished())?;
    let (reply, took) = calls.join().unwrap();
    eprintln!("a client during a connection attempt: {took:.1} s");
    assert_eq!(reply, "ok []\n");
    assert!(took < 2., "{took:.1} s");
    // Clients that ask all the time do not keep data away.
    rig.modem.cell().unreachable = false;
    let mut last = rig.client(0., b"calls\n");
    let end = now() + 90.;
    while rig.s.state["data"] != true && now() < end {
        rig.turn()?;
        if last.is_finished() {
            last = rig.client(0.2, b"calls\n");
        }
    }
    assert_eq!(rig.s.state["data"], true);
    Ok(())
}

#[test]
fn a_ringing_call_blocks_sleep_at_once() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.ring(3)?;
    // Whatever the service is waiting for, the phone may be on its way back
    // to sleep in the meantime.
    let start = now();
    rig.s.until(20., |s| s.power.holding())?;
    assert!(now() - start < 1., "{:.1} s", now() - start);
    Ok(())
}

#[test]
fn a_call_is_not_held_up_by_the_end_of_volte() -> Result<()> {
    // This worker does not get its farewell through to the network.
    let (mut rig, _worker) = super::ims::volte()?;
    let modem = rig.modem.clone();
    let caller = thread::spawn(move || {
        pace::set(PACE);
        nap(3.);
        modem.ring(3)
    });
    let off = rig.client(0., b"data off\n");
    let answer = rig.client(6., b"answer\n");
    rig.until(60., |_| answer.is_finished())?;
    caller.join().unwrap()?;
    let (reply, took) = answer.join().unwrap();
    eprintln!("answered while VoLTE ends: {took:.1} s");
    assert_eq!(reply, "ok call=3\n");
    assert!(took < 2., "{took:.1} s");
    assert!(off.join().unwrap().0.starts_with("error: "));
    Ok(())
}
