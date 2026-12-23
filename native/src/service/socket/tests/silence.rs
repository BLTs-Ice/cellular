//! A modem that says nothing any more. The packaged driver keeps its port
//! open and accepts every write. A newer one refuses to open the port of
//! such a modem and removes it.
use super::{modem::*, *};

const RESTART: &str = "--restart";

fn restarts(modem: &Modem) -> usize {
    let phone = modem.phone();
    phone.helpers.iter().filter(|m| *m == RESTART).count()
}
/// The modem dies. The next poll is due right away.
fn die(rig: &mut Rig) {
    rig.modem.cell().silent = true;
    rig.s.radio.poll = 0.;
}

#[test]
fn a_dead_modem_behind_an_open_port_is_restarted() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    let _ = request(&mut rig.s, b"data on\n")?;
    rig.modem.phone().revive = true;
    die(&mut rig);
    let modem = rig.modem.clone();
    let took = rig.until(60., |_| restarts(&modem) == 1)?;
    eprintln!("dead modem restarted after {took:.1} s");
    assert!((11. ..20.).contains(&took), "{took:.1} s");
    let took = rig.until(20., |s| s.state["data"] == true)?;
    eprintln!("data after the restart: {took:.1} s");
    assert_eq!(rig.s.state["error"], "");
    assert_eq!(restarts(&modem), 1);
    Ok(())
}

#[test]
fn a_driver_that_reports_the_loss_saves_time() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.phone().revive = true;
    rig.modem.phone().tells = true;
    die(&mut rig);
    let modem = rig.modem.clone();
    let took = rig.until(60., |_| restarts(&modem) == 1)?;
    eprintln!("restarted after {took:.1} s with a driver that reports");
    assert!(took < 11., "{took:.1} s");
    rig.until(20., |s| s.state["modem"] == true)?;
    Ok(())
}

#[test]
fn a_port_that_does_not_come_back_is_restarted() -> Result<()> {
    // The driver removed it: the modem was lost in its sleep.
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.phone().revive = true;
    rig.modem.cell().silent = true;
    rig.modem.unplug();
    let modem = rig.modem.clone();
    let took = rig.until(60., |_| restarts(&modem) == 1)?;
    assert!((2. ..8.).contains(&took), "{took:.1} s");
    rig.until(20., |s| s.state["modem"] == true)?;
    // Someone else reloads the driver. The port returns by itself.
    rig.modem.unplug();
    rig.run(1.)?;
    rig.modem.plug()?;
    rig.until(20., |s| s.state["modem"] == true)?;
    assert_eq!(restarts(&modem), 1);
    Ok(())
}

#[test]
fn one_late_answer_restarts_nothing() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.cell().late = Some(((7, 283), 7.));
    rig.s.radio.poll = 0.;
    rig.run(20.)?;
    rig.modem.cell().late = None;
    rig.run(20.)?;
    assert_eq!(rig.s.state["modem"], true);
    assert!(rig.modem.phone().helpers.is_empty());
    Ok(())
}

fn calling(rig: &mut Rig, state: &'static str) -> Result<()> {
    rig.attached()?;
    rig.modem.ring(3)?;
    rig.until(5., |s| s.state["call"] == "incoming")?;
    if state == "active" {
        request(&mut rig.s, b"answer\n")?;
        rig.until(5., |s| s.state["call"] == "active")?;
    }
    Ok(())
}

#[test]
fn a_call_is_never_cut_by_a_restart() -> Result<()> {
    let mut rig = Rig::new()?;
    calling(&mut rig, "active")?;
    let mut client = subscribe(&mut rig.s)?;
    assert_eq!(event(&mut client)?["state"], "active");
    die(&mut rig);
    rig.until(30., |s| s.state["error_code"] == "modem_silent")?;
    rig.run(120.)?;
    // The control channel is dead. The voice may not be.
    assert_eq!(rig.s.state["call"], "active");
    assert_eq!(rig.s.state["modem_state"], "silent");
    assert!(rig.modem.phone().helpers.is_empty());
    assert!(request(&mut rig.s, b"modem restart\n")?.starts_with("error: "));
    // Hanging up works without the modem, and lets the restart begin.
    let start = now();
    assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=3\n");
    assert!(now() - start < 1.);
    assert_eq!(event(&mut client)?["state"], "ended");
    let modem = rig.modem.clone();
    rig.until(5., |_| restarts(&modem) == 1)?;
    Ok(())
}

#[test]
fn calls_of_a_dead_modem_end_after_a_while() -> Result<()> {
    for (state, least, most) in [("incoming", 25., 40.), ("active", 290., 310.)] {
        let mut rig = Rig::paced(40.)?;
        calling(&mut rig, state)?;
        die(&mut rig);
        let modem = rig.modem.clone();
        let took = rig.until(400., |s| s.state["call"] == "idle")?;
        assert!((least..most).contains(&took), "{state}: {took:.1} s");
        rig.until(5., |_| restarts(&modem) == 1)?;
    }
    Ok(())
}

#[test]
fn a_modem_that_wakes_up_during_a_call_keeps_it() -> Result<()> {
    let mut rig = Rig::new()?;
    calling(&mut rig, "active")?;
    die(&mut rig);
    rig.until(30., |s| s.state["error_code"] == "modem_silent")?;
    rig.modem.cell().silent = false;
    rig.until(10., |s| s.state["modem_state"] == "ready")?;
    assert_eq!(rig.s.state["call"], "active");
    rig.until(20., |s| s.state["error"] == "")?;
    assert!(rig.modem.phone().helpers.is_empty());
    assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=3\n");
    rig.until(5., |s| s.state["call"] == "idle")?;
    Ok(())
}

#[test]
fn a_wifi_call_is_never_cut_by_a_restart() -> Result<()> {
    let mut rig = Rig::paced(40.)?;
    rig.attached()?;
    // It runs beside the modem, and may take hours.
    rig.s.calls.insert(256, json!({"id":256,"state":"active"}));
    rig.s.call_state();
    die(&mut rig);
    rig.run(400.)?;
    assert!(rig.modem.phone().helpers.is_empty());
    assert_eq!(rig.s.state["call"], "active");
    rig.s.calls.clear();
    rig.s.call_state();
    let modem = rig.modem.clone();
    rig.until(5., |_| restarts(&modem) == 1)?;
    Ok(())
}

#[test]
fn restarts_in_vain_become_rare_and_the_user_is_told() -> Result<()> {
    for tells in [false, true] {
        let mut rig = Rig::paced(24.)?;
        rig.attached()?;
        rig.modem.phone().tells = tells;
        die(&mut rig);
        let modem = rig.modem.clone();
        for (n, pause) in (1..).zip([60., 120., 240., 480., 960., 1800., 1800.]) {
            let start = boot_time();
            rig.until(40., |_| restarts(&modem) == n)?;
            rig.until(5., |s| !s.start.running())?;
            // It counts from some moment in between, however slow this machine is.
            let expected = start + pause..=boot_time() + pause;
            assert!(expected.contains(&rig.s.start.next), "{n}");
            if n == 7 {
                break;
            }
            // Nothing happens before the pause is over. Skip the rest of it.
            rig.run(if n < 3 { 30. } else { 1. })?;
            assert_eq!(restarts(&modem), n);
            rig.s.start.next = boot_time();
        }
        rig.until(40., |s| s.state["modem_state"] == "dead")?;
        rig.until(40., |s| s.state["error_code"] == "modem_dead")?;
        // A crash of the service does not start the count anew.
        rig.restart()?;
        rig.run(60.)?;
        assert_eq!(restarts(&modem), 7);
        // The user can always ask for one more.
        rig.modem.phone().revive = true;
        assert_eq!(request(&mut rig.s, b"modem restart\n")?, "ok\n");
        rig.until(20., |s| s.state["modem_state"] == "ready")?;
        assert_eq!(rig.s.state["error"], "");
        assert_eq!(restarts(&modem), 8);
    }
    Ok(())
}

#[test]
fn trouble_long_ago_does_not_delay_a_restart() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.phone().revive = true;
    let modem = rig.modem.clone();
    for (n, ago, pause) in [(1, 0., 60), (2, 30., 120), (3, 700., 60)] {
        rig.s.start.next = rig.s.start.next.min(boot_time() - ago);
        die(&mut rig);
        rig.until(40., |_| restarts(&modem) == n)?;
        rig.until(20., |s| s.state["modem_state"] == "ready")?;
        let next = (rig.s.start.next - boot_time()).ceil() as u32;
        assert!((pause - 10..=pause).contains(&next), "{n}: {next}");
    }
    Ok(())
}

#[test]
fn commands_do_not_wait_for_a_dead_modem() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.s.start.next = boot_time() + 900.;
    die(&mut rig);
    rig.until(30., |s| s.state["error_code"] == "modem_silent")?;
    let start = now();
    for command in [
        "sim",
        "dial +15550100000",
        "max 3g",
        "data on",
        "ims status",
    ] {
        let reply = request(&mut rig.s, format!("{command}\n").as_bytes())?;
        if command != "ims status" {
            assert_eq!(reply, "error: The modem does not answer\n", "{command}");
        }
    }
    assert!(now() - start < 2., "{:.1} s", now() - start);
    // The wishes are kept for the time after the restart.
    assert_eq!(rig.s.state["max"], "3g");
    assert_eq!(rig.s.state["data_wanted"], true);
    rig.modem.phone().revive = true;
    rig.s.start.next = boot_time();
    rig.until(30., |s| s.state["data"] == true)?;
    Ok(())
}

#[test]
fn the_phone_stays_awake_to_find_out_and_not_for_long() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    assert!(!rig.s.start.awake());
    // Waking up is noticed by the clocks, and the modem asked at once.
    rig.modem.cell().silent = true;
    rig.s.radio.poll = now() + 15.;
    pace::sleep(30.);
    rig.until(6., |s| s.start.awake())?;
    let modem = rig.modem.clone();
    rig.until(20., |_| restarts(&modem) == 1)?;
    rig.run(30.)?;
    // The next attempt is a minute away. Nobody waits for it awake.
    assert!(!rig.s.start.awake());
    Ok(())
}
