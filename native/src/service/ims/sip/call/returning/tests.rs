use super::*;
use handover::PREPARE;
use std::sync::mpsc;

#[test]
fn fresh_aka_channel_allows_exactly_one_response() -> Result<()> {
    let (card, ike) = Channel::pair()?;
    let (control, owner) = Channel::pair()?;
    let (_tx, result) = mpsc::channel();
    let mut p = Attempt {
        id: 71,
        expires: boot_time() + PREPARE,
        card: Some(card),
        challenged: false,
        result,
        ready: None,
    };
    assert!(p.authenticate(&[2; 36]).is_err());
    ike.send(&[1; 32])?;
    p.progress(&control)?;
    let msg = owner.receive(64, 0.15)?;
    let (id, challenge) = split(msg.strip_prefix(b"wifi-aka ").unwrap())?;
    assert_eq!((id, challenge), (71, &[1_u8; 32][..]));
    p.progress(&control)?;
    assert!(owner.read(64)?.is_none());
    for n in [0, 1, 35, 49] {
        assert!(p.authenticate(&vec![2; n]).is_err());
    }
    p.authenticate(&[2; 48])?;
    assert_eq!(ike.receive(49, 0.15)?, vec![2; 48]);
    assert!(p.authenticate(&[2; 48]).is_err());
    Ok(())
}

#[test]
fn queued_second_challenge_rejects_the_exchange() -> Result<()> {
    let (card, ike) = Channel::pair()?;
    let (control, owner) = Channel::pair()?;
    let (_tx, result) = mpsc::channel();
    let mut p = Attempt {
        id: 11,
        expires: boot_time() + PREPARE,
        card: Some(card),
        challenged: false,
        result,
        ready: None,
    };
    ike.send(&[7; 32])?;
    ike.send(&[8; 32])?;
    p.progress(&control)?;
    p.progress(&control)?;
    assert_eq!(owner.receive(64, 0.15)?, record(b"wifi-aka ", 11, &[7; 32]));
    assert!(owner.read(64)?.is_none());
    assert_eq!(
        p.authenticate(&[1; 36]).unwrap_err().to_string(),
        "usim-input"
    );
    assert!(p.card.is_none());
    Ok(())
}
#[test]
fn bad_challenges_never_reach_the_owner() -> Result<()> {
    for length in [1, 31, 33, 34] {
        let (card, ike) = Channel::pair()?;
        let (control, owner) = Channel::pair()?;
        let (_tx, result) = mpsc::channel();
        let mut p = Attempt {
            id: 3,
            expires: boot_time() + PREPARE,
            card: Some(card),
            challenged: false,
            result,
            ready: None,
        };
        ike.send(&vec![0; length])?;
        assert!(p.progress(&control).is_err());
        assert!(owner.read(128)?.is_none());
    }
    assert!(split(&[0; 8]).is_err());
    assert!(split(&[1; 7]).is_err());
    Ok(())
}
