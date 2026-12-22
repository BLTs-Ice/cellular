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
fn answered(rig: &mut Rig, worker: &Worker) -> Result<()> {
    worker.call("incoming")?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    assert_eq!(request(&mut rig.s, b"answer\n")?, "ok call=256\n");
    assert_eq!(worker.told(), ["answer"]);
    worker.call("active")?;
    rig.until(2., |s| s.state["call"] == "active")?;
    Ok(())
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
    Ok(())
}
