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
