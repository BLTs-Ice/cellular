//! IMS sessions as the owner of the modem sees them. Each worker is an idle
//! process, and the test speaks for it on its private channel.
use super::{modem::*, *};
use std::sync::Arc;

/// A phone with VoLTE registered. There is no Wi-Fi.
pub(super) fn volte() -> Result<(Rig, Arc<Worker>)> {
    volte_at(PACE)
}
fn volte_at(times: f64) -> Result<(Rig, Arc<Worker>)> {
    let mut rig = Rig::with_ims(times)?;
    rig.attached()?;
    let _ = request(&mut rig.s, b"data on\n")?;
    let worker = rig.registered("volte")?;
    Ok((rig, worker))
}
/// The same over Wi-Fi, without mobile data.
fn wifi() -> Result<(Rig, Arc<Worker>)> {
    let mut rig = Rig::with_ims(PACE)?;
    rig.modem.phone().wifi = true;
    let worker = rig.registered("wificalling")?;
    assert_eq!(worker.cards(), 2);
    Ok((rig, worker))
}
pub(super) fn answered(rig: &mut Rig, worker: &Worker) -> Result<()> {
    worker.call("incoming")?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    assert_eq!(request(&mut rig.s, b"answer\n")?, "ok call=256\n");
    assert_eq!(worker.told(), ["answer"]);
    worker.call("active")?;
    rig.until(2., |s| s.state["call"] == "active")?;
    Ok(())
}
fn sessions(rig: &Rig) -> Vec<String> {
    rig.modem.cell().sessions.values().cloned().collect()
}

#[test]
fn a_wifi_call_survives_the_loss_of_the_modem() -> Result<()> {
    let (mut rig, worker) = wifi()?;
    answered(&mut rig, &worker)?;
    rig.modem.unplug();
    rig.run(20.)?;
    assert_eq!(rig.s.state["call"], "active");
    // The modem is not restarted during a call, not even over Wi-Fi.
    assert!(rig.modem.phone().helpers.is_empty());
    rig.modem.plug()?;
    rig.until(20., |s| s.state["registered"] == true)?;
    assert_eq!(rig.s.state["call"], "active");
    assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=256\n");
    assert_eq!(worker.told(), ["hang-up"]);
    worker.call("ended")?;
    rig.until(2., |s| s.state["call"] == "idle")?;
    Ok(())
}

#[test]
fn a_wifi_call_can_be_answered_without_the_modem() -> Result<()> {
    let (mut rig, worker) = wifi()?;
    worker.call("incoming")?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    rig.modem.unplug();
    rig.until(2., |s| s.state["modem"] == false)?;
    assert_eq!(request(&mut rig.s, b"answer\n")?, "ok call=256\n");
    assert_eq!(worker.told(), ["answer"]);
    Ok(())
}

#[test]
fn a_volte_call_survives_the_end_of_the_data_session() -> Result<()> {
    let (mut rig, worker) = volte()?;
    answered(&mut rig, &worker)?;
    rig.modem.hang_session(INTERNET)?;
    rig.until(5., |s| s.state["data"] == false)?;
    rig.until(60., |s| s.state["data"] == true)?;
    assert_eq!(rig.s.state["call"], "active");
    assert_eq!(rig.s.state["ims"], "volte");
    worker.call("ended")?;
    rig.until(2., |s| s.state["call"] == "idle")?;
    // Nothing is left behind that would keep VoLTE from coming back.
    rig.run(20.)?;
    assert_eq!(rig.s.state["ims_blocked"], json!([]));
    assert_eq!(sessions(&rig).iter().filter(|s| *s == "ims").count(), 1);
    Ok(())
}

/// VoLTE comes back by itself, and nothing in the modem was left behind.
fn volte_returns(rig: &mut Rig, seconds: f64) -> Result<()> {
    let start = now();
    let workers = rig.modem.phone().workers.len();
    let modem = rig.modem.clone();
    rig.until(seconds, |_| modem.phone().workers.len() > workers)?;
    eprintln!("VoLTE again after {:.0} s", now() - start);
    let worker = rig.modem.phone().workers.last().unwrap().clone();
    worker.say(json!({"kind":"ready"}))?;
    rig.until(5., |s| s.state["ims"] == "volte")?;
    assert_eq!(rig.s.state["ims_blocked"], json!([]));
    assert_eq!(sessions(rig).iter().filter(|s| *s == "ims").count(), 1);
    Ok(())
}

#[test]
fn a_refused_volte_session_is_tried_again() -> Result<()> {
    let mut rig = Rig::with_ims(PACE)?;
    rig.modem.cell().no_ims = true;
    rig.attached()?;
    let _ = request(&mut rig.s, b"data on\n")?;
    rig.run(20.)?;
    assert!(rig.modem.phone().workers.is_empty());
    rig.modem.cell().no_ims = false;
    volte_returns(&mut rig, 90.)
}

#[test]
fn a_volte_session_that_never_became_active_is_closed() -> Result<()> {
    let mut rig = Rig::with_ims(PACE)?;
    rig.attached()?;
    let _ = request(&mut rig.s, b"data on\n")?;
    rig.until(20., |s| s.state["data"] == true)?;
    rig.modem.cell().unreachable = true;
    rig.run(30.)?;
    assert!(rig.modem.phone().workers.is_empty());
    rig.modem.cell().unreachable = false;
    volte_returns(&mut rig, 120.)
}

#[test]
fn a_lost_answer_about_volte_is_not_the_end_of_it() -> Result<()> {
    for start in [true, false] {
        let (mut rig, worker) = volte_at(24.)?;
        if start {
            // The next session starts, but nobody hears about it.
            rig.modem.cell().silent_start = true;
        } else {
            rig.modem.cell().silent_stop = true;
        }
        worker.say(json!({"kind":"result","result":"ims-timeout"}))?;
        rig.run(75.)?;
        assert_eq!(rig.s.state["ims"], "");
        let mut cell = rig.modem.cell();
        (cell.silent_start, cell.silent_stop) = (false, false);
        drop(cell);
        volte_returns(&mut rig, 300.)?;
    }
    Ok(())
}

#[test]
fn a_registration_that_has_proven_itself_is_replaced_at_once() -> Result<()> {
    let (mut rig, worker) = volte()?;
    rig.modem.phone().dark = true;
    for _ in 0..2 {
        rig.run(65.)?;
        worker.say(json!({"kind":"ready"}))?;
    }
    assert!(!rig.s.power.holding());
    let ended = json!({"kind":"result","result":"registered-tcp-empty-tcp-ready"});
    worker.say(ended.clone())?;
    let modem = rig.modem.clone();
    rig.until(5., |_| modem.phone().workers.len() == 2)?;
    rig.turn()?;
    // A phone that falls asleep now would stay without a registration.
    assert!(rig.s.power.holding());
    let worker = rig.modem.phone().workers.last().unwrap().clone();
    worker.say(json!({"kind":"ready"}))?;
    rig.until(5., |s| s.state["ims"] == "volte")?;
    rig.run(1.)?;
    assert!(!rig.s.power.holding());
    // One that ends again right away has to wait, and may sleep.
    let workers = rig.modem.phone().workers.len();
    worker.say(ended)?;
    rig.run(25.)?;
    assert!(!rig.s.power.holding());
    assert_eq!(rig.modem.phone().workers.len(), workers);
    volte_returns(&mut rig, 10.)
}

#[test]
fn a_crash_leaves_nothing_that_blocks_volte() -> Result<()> {
    let (mut rig, _worker) = volte()?;
    rig.restart()?;
    volte_returns(&mut rig, 8.)
}

#[test]
fn volte_returns_soon_after_a_driver_reload() -> Result<()> {
    let (mut rig, _worker) = volte()?;
    rig.modem.unplug();
    rig.until(5., |s| s.state["ims"] == "")?;
    rig.modem.plug()?;
    volte_returns(&mut rig, 30.)
}

#[test]
fn the_network_may_close_both_sessions() -> Result<()> {
    let (mut rig, _worker) = volte()?;
    // First the one for data, which takes the registration with it.
    rig.modem.hang_session(INTERNET)?;
    rig.modem.hang_session("ims")?;
    rig.until(5., |s| s.state["ims"] == "")?;
    volte_returns(&mut rig, 60.)
}

/// The network takes a call to 2G, and the modem keeps the old session
/// through it. Back on 4G it closes that at once or after some seconds. Until
/// then it refuses a new one.
#[test]
fn volte_waits_for_the_modem_after_a_call_on_2g() -> Result<()> {
    for slow in [0., 7.] {
        let (mut rig, _worker) = volte()?;
        let mut cell = rig.modem.cell();
        let started = cell.count((3, 258));
        (cell.rat, cell.slow_end) = (1, slow);
        drop(cell);
        rig.modem.ring(3)?;
        rig.s.radio.poll = 0.;
        rig.until(5., |s| {
            s.state["call"] == "incoming" && s.state["ims"] == ""
        })?;
        assert_eq!(request(&mut rig.s, b"answer\n")?, "ok call=3\n");
        rig.run(15.)?;
        assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=3\n");
        rig.until(2., |s| s.state["call"] == "idle")?;
        rig.modem.cell().rat = 3;
        rig.s.radio.poll = 0.;
        if slow > 0. {
            rig.run(3.)?;
            // The phone stays awake until VoLTE is back.
            assert!(rig.s.power.holding());
        }
        volte_returns(&mut rig, slow + 5.)?;
        assert_eq!(rig.modem.cell().count((3, 258)), started + 1);
    }
    Ok(())
}

#[test]
fn a_number_that_the_modem_uses_again_is_no_conflict() -> Result<()> {
    let (mut rig, _worker) = volte()?;
    rig.modem.cell().reuse = true;
    for _ in 0..2 {
        rig.modem.hang_session("ims")?;
        rig.until(5., |s| s.state["ims"] == "")?;
        volte_returns(&mut rig, 60.)?;
    }
    assert_eq!(rig.modem.cell().sessions.len(), 2);
    Ok(())
}

#[test]
fn a_call_through_the_modem_can_be_declined_during_one_over_wifi() -> Result<()> {
    let (mut rig, worker) = wifi()?;
    answered(&mut rig, &worker)?;
    for line in ["hang-up", "hang-up 3"] {
        rig.modem.ring(3)?;
        rig.until(2., |s| s.state["call"] == "incoming")?;
        // There is only one microphone.
        for line in ["answer", "answer 3"] {
            let reply = request(&mut rig.s, format!("{line}\n").as_bytes())?;
            assert!(
                reply.starts_with("error: Wait for the current call"),
                "{reply}"
            );
        }
        let reply = request(&mut rig.s, format!("{line}\n").as_bytes())?;
        assert_eq!(reply, "ok call=3\n", "{line}");
        rig.until(2., |s| s.state["call"] == "active")?;
    }
    assert!(worker.told().is_empty());
    assert_eq!(request(&mut rig.s, b"hang-up\n")?, "ok call=256\n");
    assert_eq!(worker.told(), ["hang-up"]);
    Ok(())
}

#[test]
fn only_a_call_over_ims_has_a_bearer() -> Result<()> {
    let (mut rig, worker) = wifi()?;
    answered(&mut rig, &worker)?;
    // A second call comes through the modem and is now the one to answer.
    rig.modem.ring(3)?;
    rig.until(2., |s| s.state["call_id"] == 3)?;
    let calls = request(&mut rig.s, b"calls\n")?;
    let calls: Value = serde_json::from_str(calls.strip_prefix("ok ").context("ok")?)?;
    let mut client = subscribe(&mut rig.s)?;
    for call in calls.as_array().context("list")? {
        let bearer = (call["id"] == 256).then(|| json!("wificalling"));
        assert_eq!(call.get("bearer"), bearer.as_ref());
        assert_eq!(event(&mut client)?.get("bearer"), bearer.as_ref());
    }
    assert_eq!(calls.as_array().map(Vec::len), Some(2));
    Ok(())
}

#[test]
fn a_number_is_called_while_the_phone_signs_off() -> Result<()> {
    for answers in [true, false] {
        let (mut rig, worker) = wifi()?;
        let _ = request(&mut rig.s, b"ims wifi off\n")?;
        assert_eq!(rig.s.state["ims_stopping"], true);
        if answers {
            worker.say(json!({"kind":"result","result":"registered-released-tcp-ready"}))?;
        }
        let client = rig.client(0., b"dial 05550100000\n");
        rig.until(10., |s| s.state["call"] == "dialing")?;
        let (reply, took) = client.join().unwrap();
        assert_eq!(reply, "ok call=1\n");
        eprintln!("the call went out after {took:.1} s, network answers: {answers}");
        assert!(took < 3., "{took}");
    }
    Ok(())
}

#[test]
fn a_command_waits_until_the_phone_has_signed_off() -> Result<()> {
    for line in ["ims wifi on", "ims volte off", "data on", "max 3g"] {
        let (mut rig, worker) = wifi()?;
        let _ = request(&mut rig.s, b"ims wifi off\n")?;
        assert_eq!(rig.s.state["ims_stopping"], true);
        let network = std::thread::spawn(move || {
            pace::set(PACE);
            nap(1.);
            worker.say(json!({"kind":"result","result":"registered-released-tcp-ready"}))
        });
        let reply = request(&mut rig.s, format!("{line}\n").as_bytes())?;
        assert!(reply.starts_with("ok"), "{line}: {reply}");
        network.join().unwrap()?;
    }
    Ok(())
}

#[test]
fn a_registration_that_ran_out_in_sleep_is_made_again_at_once() -> Result<()> {
    for start in [volte, wifi] {
        let (mut rig, worker) = start()?;
        let access = rig.s.state["ims"].as_str().unwrap().to_owned();
        pace::sleep(4000.);
        worker.say(json!({"kind":"closing"}))?;
        worker.say(json!({"kind":"result","result":"registered-expired-tcp-ready"}))?;
        let awake = now();
        rig.registered(&access)?;
        eprintln!("{access} again after {:.1} s", now() - awake);
        // The phone falls asleep again ten seconds after a wake.
        assert!(now() - awake < 5.);
    }
    Ok(())
}

#[test]
fn the_state_tells_how_long_a_registration_is_good_for() -> Result<()> {
    let (mut rig, worker) = volte()?;
    for (kind, seconds) in [("ready", 7200), ("renewed", 3600)] {
        worker.say(json!({"kind":kind,"seconds":seconds}))?;
        rig.run(0.5)?;
        let reply = request(&mut rig.s, b"ims status\n")?;
        let state: Value = serde_json::from_str(reply.strip_prefix("ok ").unwrap())?;
        assert_eq!(state["lifetime"], seconds);
    }
    assert_eq!(rig.s.state["ims"], "volte");
    Ok(())
}

#[test]
fn volte_registers_on_serving_network_listed_in_ehplmn() -> Result<()> {
    let serving = crate::carrier::Plmn {
        mcc: 1,
        mnc: 410,
        width: 3,
    };
    // Without EF_EHPLMN, a non-roaming serving network with another code carries
    // data but does not start VoLTE.
    let mut rig = Rig::with_ims(PACE)?;
    rig.modem.cell().serving = serving;
    rig.attached()?;
    let _ = request(&mut rig.s, b"data on\n")?;
    rig.run(20.)?;
    assert_eq!(rig.s.state["data"], true);
    assert!(rig.modem.phone().workers.is_empty());

    // Listing 001-410 in EF_EHPLMN (0x6fd9) permits VoLTE on that network.
    rig.modem.cell().ehplmn = vec![0x00, 0x01, 0x14, 0xff, 0xff, 0xff];
    volte_returns(&mut rig, 90.)?;
    Ok(())
}

#[test]
fn mnc_width_data_works_without_starting_volte_on_an_unlisted_network() -> Result<()> {
    let mut rig = Rig::with_ims(PACE)?;
    // The SIM is 001-07. It lists 001-08, while the modem reports 001-008.
    rig.modem.cell().serving = crate::carrier::Plmn {
        mcc: 1,
        mnc: 8,
        width: 3,
    };
    rig.modem.cell().ehplmn = vec![0x00, 0xf1, 0x80];
    rig.attached()?;
    let _ = request(&mut rig.s, b"data on\n")?;
    rig.run(20.)?;
    assert_eq!(rig.s.state["data"], true);
    assert!(rig.modem.phone().workers.is_empty());

    // Now explicitly list 001-008 and allow a registration.
    rig.modem.cell().ehplmn = vec![0x00, 0x81, 0x00];
    volte_returns(&mut rig, 90.)?;
    Ok(())
}

#[test]
fn volte_rechecks_registration_after_the_fallback_cell_query() -> Result<()> {
    let mut rig = Rig::with_ims(PACE)?;
    rig.attached()?;
    let modem = rig.modem.clone();
    modem.cell().reject.insert((9, 263));
    modem
        .cell()
        .registration_before
        .insert((9, 265), ints(&[(1, 0), (2, 10), (5, 10), (12, 0)]));
    let _ = request(&mut rig.s, b"data on\n")?;
    rig.until(60., |_| modem.cell().count((9, 265)) > 0)?;
    assert!(modem.phone().workers.is_empty());
    // The next poll restores LTE. VoLTE can then start without cell data.
    rig.registered("volte")?;
    Ok(())
}

#[test]
fn a_national_number_is_resolved_before_the_worker_accepts_the_call() -> Result<()> {
    for setup in [volte, wifi] {
        for (region, digits, target) in [
            ("FR", "06.12.34.56.78", "+33612345678"),
            ("US", "2025550123", "+12025550123"),
            ("US", "12025550123", "+12025550123"),
            ("TR", "5015550123", "+905015550123"),
            ("IT", "0212345678", "+390212345678"),
            ("", "+33123456789", "+33123456789"),
        ] {
            let (mut rig, worker) = setup()?;
            worker.say(json!({"kind":"ready", "region":region}))?;
            rig.turn()?;
            let reply = request(&mut rig.s, format!("dial {digits}\n").as_bytes())?;
            assert_eq!(reply, "ok call=256\n", "{region} {digits}");
            assert_eq!(worker.told(), [format!("dial {target}")]);
            assert_eq!(rig.modem.cell().count((2, 257)), 0);
        }
    }
    Ok(())
}

#[test]
fn an_unknown_plan_does_not_inherit_the_last_registration() -> Result<()> {
    for report in [
        json!({"kind":"ready"}),
        json!({"kind":"ready","region":"ZZ"}),
    ] {
        let (mut rig, worker) = volte()?;
        worker.say(json!({"kind":"ready","region":"US"}))?;
        rig.turn()?;
        worker.say(report)?;
        rig.turn()?;
        assert_eq!(request(&mut rig.s, b"dial 2025550123\n")?, "ok call=1\n");
        assert!(worker.told().is_empty());
        assert_eq!(rig.modem.cell().count((2, 257)), 1);
    }
    Ok(())
}
