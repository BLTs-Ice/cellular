//! Outgoing messages. The network can take its time for each part.
use super::{modem::*, *};
use base64::Engine;

fn text(length: usize) -> String {
    STANDARD.encode("a".repeat(length))
}

#[test]
fn a_message_in_parts_is_sent_in_order() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    let line = format!("sms-send +15550100000 {}\n", text(310));
    let sent = rig.client(0., line.as_bytes());
    rig.until(10., |_| sent.is_finished())?;
    assert_eq!(sent.join().unwrap().0, "ok reference=1,2,3\n");
    assert_eq!(rig.modem.cell().count((4, 262)), 3);
    Ok(())
}

#[test]
fn a_call_can_be_answered_while_a_message_is_on_its_way() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    rig.modem.cell().late = Some(((4, 262), 20.));
    let line = format!("sms-send +15550100000 {}\n", text(10));
    let sent = rig.client(0., line.as_bytes());
    let modem = rig.modem.clone();
    let caller = std::thread::spawn(move || {
        pace::set(PACE);
        nap(3.);
        modem.ring(3)
    });
    let answer = rig.client(5., b"answer\n");
    rig.until(60., |_| answer.is_finished())?;
    caller.join().unwrap()?;
    let (reply, took) = answer.join().unwrap();
    eprintln!("answered while a message is sent: {took:.1} s");
    assert_eq!(reply, "ok call=3\n");
    assert!(took < 2., "{took:.1} s");
    assert!(!sent.is_finished());
    rig.until(30., |_| sent.is_finished())?;
    assert_eq!(sent.join().unwrap().0, "ok reference=1\n");
    Ok(())
}

#[test]
fn a_refusal_or_a_lost_modem_ends_a_message() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    let line = format!("sms-send +15550100000 {}\n", text(310));
    rig.modem.cell().reject.insert((4, 262));
    let sent = rig.client(0., line.as_bytes());
    rig.until(5., |_| sent.is_finished())?;
    assert!(sent.join().unwrap().0.starts_with("error: "));
    assert_eq!(rig.modem.cell().count((4, 262)), 1);
    rig.modem.cell().reject.clear();
    rig.modem.cell().late = Some(((4, 262), 20.));
    let sent = rig.client(0., line.as_bytes());
    let modem = rig.modem.clone();
    rig.until(5., |_| modem.cell().count((4, 262)) == 2)?;
    rig.modem.unplug();
    rig.until(5., |_| sent.is_finished())?;
    assert!(sent.join().unwrap().0.starts_with("error: "));
    Ok(())
}
