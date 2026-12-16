use super::*;
use cellular::pin::Operation::*;

fn sim(state: u32, chv: u32, pin: u8, puk: u8) -> Frame {
    Frame {
        key: (11, 514),
        seq: 0,
        trx: 0,
        fields: vec![
            int(1, 0),
            int(3, state),
            int(4, 2),
            int(17, 3),
            int(19, chv),
            field(21, [pin, 3, puk, 10]),
            int(27, 0),
            int(28, 0),
        ],
    }
}

#[test]
fn contacts_need_a_valid_subscriber_even_if_the_application_is_present() {
    let mut f = sim(5, 2, 3, 10);
    f.fields.push(field(13, [1; 8]));
    assert!(!Status::decode(&f).identified());
    f.fields.push(field(15, [0xff; 9]));
    assert!(!Status::decode(&f).identified());
    f.fields.pop();
    f.fields
        .push(field(15, [8, 0x09, 0x10, 0x10, 0, 0, 0, 0, 0]));
    let old = Status::decode(&f);
    assert!(old.identified());
    f.fields.pop();
    f.fields
        .push(field(15, [8, 0x09, 0x10, 0x10, 0, 0, 0, 0, 1]));
    assert!(old != Status::decode(&f));
}

#[test]
fn only_the_relevant_pin_or_puk_is_allowed() {
    for (state, lock, actions) in [
        ((0, 0, 3, 10), Lock::Absent, vec![]),
        ((1, 0, 3, 10), Lock::Initializing, vec![]),
        ((2, 1, 3, 10), Lock::Pin, vec![Unlock]),
        ((2, 1, 0, 10), Lock::Pin, vec![]),
        ((2, 3, 0, 10), Lock::Puk, vec![Unblock]),
        ((2, 3, 0, 0), Lock::Blocked, vec![]),
        ((2, 4, 0, 0), Lock::Blocked, vec![]),
        ((3, 1, 3, 10), Lock::Other, vec![]),
        ((4, 1, 3, 10), Lock::Initializing, vec![]),
        ((5, 2, 3, 10), Lock::Ready, vec![Enable]),
        ((5, 2, 0, 10), Lock::Ready, vec![]),
        ((5, 2, 255, 10), Lock::Ready, vec![]),
        ((5, 5, 3, 10), Lock::Ready, vec![Disable, Change]),
        ((5, 1, 3, 10), Lock::Unknown, vec![]),
        ((2, 1, 255, 255), Lock::Pin, vec![]),
        ((2, 3, 3, 10), Lock::Puk, vec![]),
    ] {
        let s = Status::decode(&sim(state.0, state.1, state.2, state.3));
        assert_eq!(s.lock, lock);
        for op in [Unlock, Unblock, Change, Enable, Disable] {
            assert_eq!(s.permit(op).is_ok(), actions.contains(&op));
        }
    }
}

#[test]
fn malformed_or_missing_metadata_is_never_permission() {
    let f = sim(2, 1, 3, 10);
    for tag in [1, 3, 4, 17, 19, 21] {
        let mut bad = f.clone();
        bad.fields.retain(|v| v.tag != tag);
        assert!(Status::decode(&bad).permit(Unlock).is_err());
        bad.fields.push(field(tag, f.get(tag)));
        bad.fields.push(field(tag, f.get(tag)));
        assert!(Status::decode(&bad).permit(Unlock).is_err());
    }
    let mut bad = f;
    bad.fields[0] = int(1, 1);
    assert_eq!(Status::decode(&bad).lock, Lock::Unknown);
    bad.fields[0] = tv(1, [0; 4], 0);
    assert_eq!(Status::decode(&bad).lock, Lock::Unknown);
}

#[derive(Default)]
struct Fixture {
    sent: Vec<Vec<Field>>,
    reply: Option<Frame>,
}
impl Radio for Fixture {
    fn port(&mut self) -> Result<&mut Port> {
        unreachable!()
    }
    fn request(&mut self, key: Key, fields: Vec<Field>, _: f64) -> Result<Frame> {
        assert_eq!(key, (12, 257));
        self.sent.push(fields);
        self.reply
            .take()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::TimedOut).into())
    }
}
fn reply(activity: u32, rc: u32) -> Frame {
    Frame {
        key: (12, 513),
        seq: 0,
        trx: 0,
        fields: vec![
            int(1, 0),
            field(3, [0]),
            int(4, activity),
            int(6, 5),
            field(9, [2]),
            field(10, [8]),
            int(11, rc),
        ],
    }
}

#[test]
fn one_message_for_each_operation() -> Result<()> {
    for (op, codes, activity, tag, encoded) in [
        (Unlock, vec!["0123"], 0, 10, "30313233ffffffff01000000"),
        (Disable, vec!["00123456"], 2, 9, "303031323334353601000000"),
        (Enable, vec!["0456"], 3, 8, "30343536ffffffff01000000"),
        (
            Change,
            vec!["1234", "0099", "0099"],
            4,
            6,
            "31323334ffffffff30303939ffffffff01000000",
        ),
        (
            Unblock,
            vec!["12345678", "98765", "98765"],
            1,
            5,
            "31323334353637383938373635ffffff01000000",
        ),
    ] {
        let mut radio = Fixture {
            reply: Some(reply(activity, 0)),
            ..Fixture::default()
        };
        submit(&mut radio, op, &codes)?;
        assert_eq!(radio.sent.len(), 1);
        assert_eq!(
            radio.sent[0],
            vec![
                int(1, 0),
                field(3, [0]),
                int(4, activity),
                field(tag, hex::decode(encoded)?)
            ]
        );
        assert!(!format!("{:?}", radio.sent).contains("48, 49"));
    }
    Ok(())
}

#[test]
fn never_retry_or_expose_a_code() {
    let mut malformed = reply(0, 0);
    malformed.fields.push(int(11, 0));
    for response in [
        None,
        Some(reply(1, 0)),
        Some(reply(0, 2)),
        Some(malformed),
        Some(reply(0, 1)),
    ] {
        let mut radio = Fixture {
            reply: response,
            ..Fixture::default()
        };
        let result = submit(&mut radio, Unlock, &["0134"]).unwrap_err();
        assert!(!result.to_string().contains("0134"));
        assert_eq!(radio.sent.len(), 1);
    }
    let mut radio = Fixture {
        reply: Some(reply(1, 1)),
        ..Fixture::default()
    };
    let error = submit(&mut radio, Unblock, &["12345678", "4567", "4567"]).unwrap_err();
    assert!(error.to_string().ends_with('8'));
    let mut invalid = Fixture::default();
    assert!(submit(&mut invalid, Change, &["0134", "4567", "4568"]).is_err());
    assert!(invalid.sent.is_empty());
}
