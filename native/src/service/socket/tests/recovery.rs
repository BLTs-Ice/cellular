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
