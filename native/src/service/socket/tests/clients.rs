//! Several programs share the service. None of them may hold it up.
use super::{modem::*, *};

#[test]
fn a_client_that_says_nothing_does_not_hold_up_the_others() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    let mut silent = Vec::new();
    for _ in 0..3 {
        silent.push(rig.connect()?);
    }
    let mut slow = rig.connect()?;
    slow.write_all(b"cal")?;
    rig.modem.ring(3)?;
    let answer = rig.client(0.2, b"answer\n");
    rig.until(20., |_| answer.is_finished())?;
    let (reply, took) = answer.join().unwrap();
    eprintln!("answered next to silent clients: {took:.1} s");
    assert_eq!(reply, "ok call=3\n");
    assert!(took < 1., "{took:.1} s");
    // The rest of a line may come later.
    slow.write_all(b"ls\n")?;
    rig.run(0.5)?;
    let mut line = String::new();
    BufReader::new(slow).read_line(&mut line)?;
    assert!(line.starts_with("ok [{"), "{line}");
    // The others are told in the end.
    rig.run(3.)?;
    for client in silent {
        let mut line = String::new();
        BufReader::new(client).read_line(&mut line)?;
        assert_eq!(line, "error: Invalid command line\n");
    }
    Ok(())
}

#[test]
fn a_crowd_of_clients_is_served_in_turn() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    let clients: Vec<_> = (0..20).map(|_| rig.client(0., b"calls\n")).collect();
    rig.until(5., |_| clients.iter().all(|c| c.is_finished()))?;
    for client in clients {
        assert_eq!(client.join().unwrap().0, "ok []\n");
    }
    Ok(())
}
