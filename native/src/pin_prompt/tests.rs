use super::*;

#[test]
fn arguments_do_not_carry_codes() {
    for text in [
        "sim pin unlock 0123",
        "SIM PIN change 0123 9876",
        "sim\tpin status",
    ] {
        assert!(encode(&[text.to_owned()]).is_err());
    }
    assert!(run(&["unlock".into(), "0123".into()], Path::new("/nonexistent")).is_err());
}

#[test]
fn exact_digits_and_private_input() {
    let token = "a".repeat(32);
    let pipe = |name: &str, data: &str| {
        line(
            Operation::parse(name).unwrap(),
            name,
            &token,
            &mut data.as_bytes(),
            false,
        )
    };
    assert!(pipe("unlock", "0123\n").unwrap().ends_with(" 0123\n"));
    assert!(pipe("enable", "0123\n").unwrap().ends_with(" 0123\n"));
    assert!(pipe("change", "1234\n00880011\n00880011\n").is_ok());
    assert!(pipe("unblock", "00112233\n0456\n0456\n").is_ok());
    for (name, data) in [
        ("unlock", ""),
        ("unlock", "1234"),
        ("unlock", "1234\r\n"),
        ("unlock", "1234\n1234\n"),
        ("disable", "123\n"),
        ("enable", "123\n"),
        ("enable", "0123\n0123\n"),
        ("disable", "123456789\n"),
        ("unlock", "１２３４\n"),
        ("change", "1234\n1234\n1234\n"),
        ("change", "1234\n0012\n0013\n"),
        ("change", "1234\n5678\n"),
        ("unblock", "0123456\n0123\n0123\n"),
        ("unblock", "01234567\n0123\n123\n"),
        ("unlock", "123 45\n"),
    ] {
        let res = pipe(name, data);
        assert!(res.is_err());
        assert!(!res.err().unwrap().to_string().contains("1234"));
    }
    let code = digits(&mut b"0129\x7f3\n".as_slice(), true).unwrap();
    assert_eq!(code.as_str(), "0123");
    assert!(digits(&mut b"012\x03".as_slice(), true).is_err());
}
