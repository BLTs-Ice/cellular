//! The phone sleeps soon after its screen has gone dark. Wi-Fi goes off then,
//! and the modem stays. So that is where calls have to come in.
use super::{ims::answered, modem::*, *};
use std::sync::Arc;

/// Registered over Wi-Fi, with the screen on.
fn over_wifi(data: bool, setup: impl Fn(&Modem)) -> Result<(Rig, Arc<Worker>)> {
    let mut rig = Rig::with_ims(PACE)?;
    setup(&rig.modem);
    rig.modem.phone().wifi = true;
    if data {
        rig.attached()?;
        assert!(request(&mut rig.s, b"data on\n")?.starts_with("ok"));
        rig.until(20., |s| s.state["data"] == true)?;
    }
    let worker = rig.registered("wificalling")?;
    Ok((rig, worker))
}
/// The service has the worker sign off, and the network agrees.
fn signs_off(rig: &mut Rig, worker: &Worker, seconds: f64) -> Result<()> {
    rig.until(seconds, |s| s.state["ims_stopping"] == true)?;
    assert_eq!(worker.told(), ["close"]);
    rig.turn()?;
    // The phone must not fall asleep in between.
    assert_eq!(rig.s.power.holding(), rig.modem.phone().dark);
    worker.say(json!({"kind":"result","result":"registered-released-tcp-ready"}))
}

#[test]
fn volte_takes_over_from_wifi() -> Result<()> {
    let (mut rig, worker) = over_wifi(true, |_| {})?;
    rig.modem.phone().dark = true;
    let start = now();
    signs_off(&mut rig, &worker, 5.)?;
    let worker = rig.registered("volte")?;
    eprintln!("reachable through the modem after {:.1} s", now() - start);
    rig.run(1.)?;
    assert!(!rig.s.power.holding());
    // It stays that way, also during a short look at the phone.
    for (dark, seconds) in [(true, 60.), (false, 20.), (true, 20.)] {
        rig.modem.phone().dark = dark;
        worker.say(json!({"kind":"ready"}))?;
        rig.run(seconds)?;
        assert!(worker.told().is_empty());
        assert_eq!(rig.s.state["ims"], "volte");
    }
    // Somebody is using the phone, so Wi-Fi is preferred again.
    rig.modem.phone().dark = false;
    worker.say(json!({"kind":"ready"}))?;
    signs_off(&mut rig, &worker, 70.)?;
    rig.registered("wificalling").map(drop)
}

#[test]
fn the_older_networks_take_over_without_volte() -> Result<()> {
    let (mut rig, worker) = over_wifi(false, |_| {})?;
    rig.modem.phone().dark = true;
    signs_off(&mut rig, &worker, 5.)?;
    rig.run(60.)?;
    assert_eq!(rig.modem.phone().workers.len(), 1);
    assert_eq!(rig.s.state["ims"], "");
    assert!(!rig.s.power.holding());
    // They are not as good as Wi-Fi, so it returns at once.
    rig.modem.phone().dark = false;
    let start = now();
    rig.registered("wificalling")?;
    assert!(now() - start < 5.);
    Ok(())
}

#[test]
fn calls_stay_on_wifi_without_another_way() -> Result<()> {
    for packet_only in [false, true] {
        let (mut rig, worker) = over_wifi(false, |modem| {
            modem.cell().registered = packet_only;
            modem.cell().packet_only = packet_only;
        })?;
        rig.modem.phone().dark = true;
        rig.run(60.)?;
        assert!(worker.told().is_empty());
        assert_eq!(rig.s.state["ims"], "wificalling");
        assert!(!rig.s.power.holding());
    }
    Ok(())
}

#[test]
fn a_call_over_wifi_goes_on_in_the_dark() -> Result<()> {
    let (mut rig, worker) = over_wifi(true, |_| {})?;
    answered(&mut rig, &worker)?;
    rig.modem.phone().dark = true;
    rig.run(60.)?;
    assert!(worker.told().is_empty());
    assert_eq!(rig.s.state["call"], "active");
    worker.call("ended")?;
    worker.say(json!({"kind":"ready"}))?;
    signs_off(&mut rig, &worker, 5.)?;
    rig.registered("volte").map(drop)
}

#[test]
fn the_modem_rests_its_signal_reports_meanwhile() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    let count = |rig: &Rig| rig.modem.cell().count((9, 258));
    let mut asked = count(&rig);
    for (dark, more) in [(false, 0), (true, 1), (true, 0), (false, 1)] {
        rig.modem.phone().dark = dark;
        rig.run(5.)?;
        assert_eq!(count(&rig), asked + more);
        asked += more;
    }
    Ok(())
}
