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
    prepare::ready(&mut port, || Ok(vec![0; 2050]))?;
    let took = now() - start;
    eprintln!("prepared without a network in {took:.1} s");
    assert!(took < 5., "{took:.1} s");
    Ok(())
}
