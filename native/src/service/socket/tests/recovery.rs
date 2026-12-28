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
    rig.run(1.)?;
    assert!(rig.modem.cell().sessions.is_empty());
    Ok(())
}

#[test]
fn a_network_with_a_three_digit_code_carries_data() -> Result<()> {
    // It serves the card without roaming, but under another code than the
    // card has. That is enough for data and not for calls over LTE.
    let mut rig = Rig::new()?;
    let home = rig.modem.cell().serving;
    let serving = crate::carrier::Plmn {
        mcc: home.mcc,
        mnc: 410,
        width: 3,
    };
    rig.modem.cell().serving = serving;
    rig.attached()?;
    assert_eq!(rig.s.state["rat"], "4G");
    assert_eq!(request(&mut rig.s, b"data on\n")?, "ok\n");
    assert_eq!(rig.s.state["data"], true);
    assert!(rig.s.radio.permits_ims(serving, &[], true));
    assert!(!rig.s.radio.permits_ims(home, &[], true));
    Ok(())
}

#[test]
fn data_can_be_turned_off_and_on_at_once() -> Result<()> {
    let mut rig = Rig::new()?;
    connect(&mut rig)?;
    let starts = rig.modem.cell().count((3, 258));
    for n in 1..=4 {
        // The next session gets a new number, or that of the last one.
        rig.modem.cell().reuse = n > 2;
        assert_eq!(request(&mut rig.s, b"data off\n")?, "ok\n");
        let start = now();
        assert_eq!(request(&mut rig.s, b"data on\n")?, "ok\n");
        assert!(now() - start < 2.);
        assert_eq!(rig.s.state["data"], true);
        // The modem has not refused anything that could be taken for a
        // network without IPv6.
        assert_eq!(rig.modem.cell().count((3, 258)), starts + n);
        assert!(!rig.s.data.v4_only);
    }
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

/// A stopwatch far enough along, without waiting for it.
fn connect(rig: &mut Rig) -> Result<()> {
    rig.attached()?;
    let _ = request(&mut rig.s, b"data on\n")?;
    rig.until(30., |s| s.state["data"] == true).map(drop)
}

#[test]
fn a_lost_answer_to_a_stop_does_not_block_data_for_good() -> Result<()> {
    let mut rig = Rig::new()?;
    connect(&mut rig)?;
    // Neither the answer nor the report of the closed session arrives.
    rig.modem.cell().silent_stop = true;
    let reply = request(&mut rig.s, b"data off\n")?;
    eprintln!("{reply}");
    assert!(rig.s.data.closing());
    rig.modem.cell().silent_stop = false;
    assert!(request(&mut rig.s, b"data on\n").is_ok());
    let took = rig.until(60., |s| s.state["data"] == true)?;
    eprintln!("data after a lost STOP: {took:.1} s");
    assert_eq!(rig.s.state["error"], "");
    Ok(())
}

#[test]
fn a_lost_answer_to_a_start_does_not_block_data_for_good() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.cell().silent_start = true;
    let reply = request(&mut rig.s, b"data on\n")?;
    eprintln!("{reply}");
    assert!(rig.s.data.uncertain);
    rig.modem.cell().silent_start = false;
    let took = rig.until(60., |s| s.state["data"] == true)?;
    eprintln!("data after a lost START: {took:.1} s");
    Ok(())
}

#[test]
fn a_session_that_never_becomes_active_is_replaced() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    // Used up by an earlier attempt that no later probe has confirmed.
    rig.s.data.book["activation_recycled"] = json!(true);
    rig.modem.cell().unreachable = true;
    let _ = request(&mut rig.s, b"data on\n")?;
    rig.modem.cell().unreachable = false;
    let took = rig.until(150., |s| s.state["data"] == true)?;
    eprintln!("data after a dead session: {took:.1} s");
    assert!(took < 60.);
    Ok(())
}

#[test]
fn a_session_that_fails_is_replaced() -> Result<()> {
    // The modem gives no cause for one that was begun during a call on 2G.
    for cause in [0, 26, 38, 50] {
        let mut rig = Rig::new()?;
        rig.attached()?;
        rig.modem.cell().fails = Some(cause);
        let start = now();
        assert!(request(&mut rig.s, b"data on\n")?.starts_with("error: "));
        assert!(now() - start < 3., "{:.1} s", now() - start);
        assert_eq!(rig.s.state["error_code"], "activation_missing");
        rig.run(0.5)?;
        assert!(rig.modem.cell().sessions.is_empty(), "{cause}");
        rig.modem.cell().fails = None;
        let took = rig.until(60., |s| s.state["data"] == true)?;
        eprintln!("data after a failure with cause {cause}: {took:.1} s");
        assert!(took < 15., "{cause}: {took:.1} s");
    }
    Ok(())
}

#[test]
fn a_session_reported_for_something_else_is_given_up() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.cell().unreachable = true;
    let _ = request(&mut rig.s, b"data on\n")?;
    rig.modem.cell().unreachable = false;
    rig.modem.cell().sessions.insert(0, "other.example".into());
    rig.modem.tell((3, 769), active(0, "other.example"))?;
    let took = rig.until(60., |s| s.state["data"] == true)?;
    eprintln!("data after a session for something else: {took:.1} s");
    assert_eq!(rig.modem.phone().linked.as_ref().unwrap()["cid"], 1);
    // It was not ours to close.
    assert_eq!(rig.modem.cell().sessions[&0], "other.example");
    Ok(())
}

#[test]
fn a_late_activation_connects_at_once() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.cell().unreachable = true;
    let _ = request(&mut rig.s, b"data on\n")?;
    assert_eq!(rig.s.state["data"], false);
    // Several failures have stretched the delay in the meantime.
    rig.s.data.retry_at = now() + 100.;
    rig.modem.tell((3, 769), active(0, INTERNET))?;
    let took = rig.until(10., |s| s.state["data"] == true)?;
    assert!(took < 3., "{took:.1} s");
    Ok(())
}

#[test]
fn a_session_that_appears_after_all_is_used() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    // The answer to START was lost, and data turned off in the meantime.
    rig.s.data.apn = Some(crate::apn::Apn::parse(INTERNET)?);
    rig.modem.cell().sessions.insert(4, INTERNET.into());
    rig.modem.tell((3, 769), active(4, INTERNET))?;
    rig.run(0.3)?;
    assert_eq!(request(&mut rig.s, b"data on\n")?, "ok\n");
    assert_eq!(rig.s.state["data"], true);
    assert_eq!(rig.modem.phone().linked.as_ref().unwrap()["cid"], 4);
    assert_eq!(rig.modem.cell().count((3, 258)), 0);
    Ok(())
}

#[test]
fn a_session_the_modem_does_not_bind_is_replaced() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    // The report of its end got lost: the service still takes it for active.
    rig.s.data.apn = Some(crate::apn::Apn::parse(INTERNET)?);
    rig.modem.tell((3, 769), active(4, INTERNET))?;
    rig.run(0.3)?;
    let _ = request(&mut rig.s, b"data on\n")?;
    let took = rig.until(30., |s| s.state["data"] == true)?;
    assert!(took < 15., "{took:.1} s");
    assert_eq!(rig.modem.phone().linked.as_ref().unwrap()["cid"], 0);
    Ok(())
}

#[test]
fn a_port_that_returns_is_used_at_once() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.unplug();
    rig.until(2., |s| s.state["modem"] == false)?;
    rig.modem.plug()?;
    let took = rig.until(20., |s| s.state["registered"] == true)?;
    eprintln!("registered after the port returned: {took:.1} s");
    assert!(took < 1.5, "{took:.1} s");
    assert!(rig.modem.phone().helpers.is_empty());
    Ok(())
}

#[test]
fn a_port_that_fails_right_away_is_not_opened_in_a_loop() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.modem.cell().asked.clear();
    rig.modem.phone().hangs_up = true;
    rig.run(30.)?;
    let opened = rig.modem.phone().opened;
    assert!((5..=11).contains(&opened), "{opened}");
    Ok(())
}

/// Data is on, and its session has a number that was in use before.
fn used_number() -> Result<Rig> {
    let mut rig = Rig::new()?;
    rig.modem.cell().reuse = true;
    connect(&mut rig)?;
    rig.modem.hang_session(INTERNET)?;
    rig.until(5., |s| s.state["data"] == false)?;
    rig.until(30., |s| s.state["data"] == true)?;
    assert_eq!(rig.modem.phone().linked.as_ref().unwrap()["cid"], 0);
    Ok(rig)
}

#[test]
fn the_network_may_close_a_session_with_a_used_number() -> Result<()> {
    let mut rig = used_number()?;
    // At once, when the report could still be meant for the one before.
    rig.modem.hang_session(INTERNET)?;
    rig.modem.ring(3)?;
    let took = rig.until(20., |s| s.state["call"] == "incoming")?;
    assert!(took < 1., "{took:.1} s");
    assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=3\n");
    rig.until(20., |s| s.state["data"] == false)?;
    let took = rig.until(30., |s| s.state["data"] == true)?;
    eprintln!("data after an early end: {took:.1} s");
    // And later, when there is no doubt.
    rig.run(70.)?;
    rig.modem.hang_session(INTERNET)?;
    let took = rig.until(20., |s| s.state["data"] == false)?;
    assert!(took < 1., "{took:.1} s");
    let took = rig.until(30., |s| s.state["data"] == true)?;
    eprintln!("data after a late end: {took:.1} s");
    Ok(())
}

#[test]
fn a_late_report_does_not_end_the_next_session() -> Result<()> {
    let mut rig = used_number()?;
    let starts = rig.modem.cell().count((3, 258));
    rig.modem.tell((3, 770), ints(&[(1, 0), (2, 0)]))?;
    rig.run(20.)?;
    assert_eq!(rig.s.state["data"], true);
    assert_eq!(rig.s.data.stop_pending, None);
    assert_eq!(rig.modem.cell().count((3, 258)), starts);
    Ok(())
}

#[test]
fn calls_work_while_no_file_can_be_written() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    // Whatever the reason, a full file system for example.
    let status = rig.s.run.join("status.json");
    fs::remove_file(&status)?;
    fs::create_dir(&status)?;
    fs::write(status.join("occupied"), "")?;
    let mut client = subscribe(&mut rig.s)?;
    rig.modem.ring(3)?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    assert_eq!(event(&mut client)?["state"], "incoming");
    assert_eq!(request(&mut rig.s, b"answer\n")?, "ok call=3\n");
    rig.until(2., |s| s.state["call"] == "active")?;
    assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=3\n");
    rig.until(2., |s| s.state["call"] == "idle")?;
    assert_eq!(request(&mut rig.s, b"data on\n")?, "ok\n");
    // It is written as soon as that is possible again.
    fs::remove_dir_all(&status)?;
    rig.run(1.)?;
    let written: Value = serde_json::from_slice(&fs::read(&status)?)?;
    assert_eq!(written["data"], true);
    Ok(())
}

#[test]
fn a_step_that_fails_is_repeated_on_the_same_port() -> Result<()> {
    for key in [(1, 18), (63, 263), (7, 283)] {
        let mut rig = Rig::new()?;
        rig.modem.cell().late = Some((key, 7.));
        // The first call can come before everything is set up.
        rig.run(1.)?;
        rig.modem.ring(3)?;
        rig.until(15., |s| s.state["call"] == "incoming")?;
        rig.modem.cell().late = None;
        rig.attached()?;
        rig.until(10., |s| s.radio.complete)?;
        assert_eq!(rig.s.state["call"], "incoming", "{key:?}");
        assert_eq!(rig.modem.phone().opened, 1, "{key:?}");
        assert_eq!(rig.s.state["error"], "", "{key:?}");
    }
    Ok(())
}

#[test]
fn a_silent_modem_is_restarted_while_no_file_can_be_written() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    let record = rig.s.run.join("modem-start.json");
    fs::create_dir(&record)?;
    fs::write(record.join("occupied"), "")?;
    rig.modem.phone().revive = true;
    rig.modem.cell().silent = true;
    rig.until(60., |s| s.state["registered"] == false)?;
    rig.until(60., |s| s.state["registered"] == true)?;
    assert_eq!(rig.modem.phone().helpers, ["--restart"]);
    Ok(())
}

/// An answered call on 2G, with a data session.
fn call_on_2g() -> Result<Rig> {
    let mut rig = Rig::new()?;
    rig.modem.cell().rat = 1;
    connect(&mut rig)?;
    ringing(&mut rig)?;
    assert_eq!(rig.s.state["rat"], "2G");
    assert_eq!(request(&mut rig.s, b"answer\n")?, "ok call=3\n");
    rig.until(2., |s| s.state["call"] == "active")?;
    Ok(rig)
}
/// Apps keep sending, and nothing comes back.
fn send_in_vain(rig: &mut Rig, seconds: u32) -> Result<()> {
    let sent = rig.modem.phone().statistics.join("tx_packets");
    for _ in 0..seconds {
        let n: u32 = fs::read_to_string(&sent)?.trim().parse()?;
        fs::write(&sent, format!("{}\n", n + 1))?;
        rig.run(1.)?;
    }
    Ok(())
}

#[test]
fn a_call_on_2g_does_not_end_the_data_session() -> Result<()> {
    let mut rig = call_on_2g()?;
    send_in_vain(&mut rig, 60)?;
    assert_eq!(rig.s.state["call"], "active");
    assert_eq!(rig.s.state["data"], true);
    assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=3\n");
    rig.until(2., |s| s.state["call"] == "idle")?;
    // It goes on by itself, and the next traffic shows that it works.
    send_in_vain(&mut rig, 30)?;
    assert_eq!(rig.s.state["data"], true);
    assert_eq!(rig.s.state["reachable"], true);
    let cell = rig.modem.cell();
    assert_eq!((cell.count((3, 258)), cell.count((3, 259))), (1, 0));
    Ok(())
}

#[test]
fn a_session_lost_during_a_call_on_2g_returns_after_it() -> Result<()> {
    let mut rig = call_on_2g()?;
    rig.modem.hang_session(INTERNET)?;
    rig.until(5., |s| s.state["data"] == false)?;
    rig.run(20.)?;
    assert_eq!(rig.s.state["call"], "active");
    assert_eq!(rig.modem.cell().count((3, 258)), 1);
    assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=3\n");
    let took = rig.until(20., |s| s.state["data"] == true)?;
    assert!(took < 3., "{took:.1} s");
    assert_eq!(rig.modem.cell().count((3, 258)), 2);
    Ok(())
}
