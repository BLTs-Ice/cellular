//! Real control socket and ARI transport, with a synthetic peer at each end.
use super::*;
use std::os::fd::OwnedFd;

// The fixture has no physical RPC node. The production error path closes
// its synthetic port, so EOF is expected. No additional request is allowed.
fn expect_eof(peer: &mut Port) -> Result<()> {
    assert!(!peer.buffered());
    assert!(!poll(&[peer.file.as_raw_fd()], 2.)?.is_empty());
    assert_eq!(peer.file.read(&mut [0; 1])?, 0);
    Ok(())
}

fn pair(s: &mut Service) -> Result<Port> {
    let (a, b) = UnixStream::pair()?;
    s.port = Some(Port::new(File::from(OwnedFd::from(a)))?);
    Port::new(File::from(OwnedFd::from(b)))
}
fn lock(state: u32, chv: u32, left: u8) -> Vec<Field> {
    vec![
        int(1, 0),
        int(3, state),
        int(4, 2),
        int(17, 3),
        int(19, chv),
        field(21, [left, 3, 10, 10]),
        field(15, b"not-a-real-subscriber".to_vec()),
    ]
}
fn info(port: &mut Port, fields: Vec<Field>) -> Result<()> {
    let q = port.read(now() + 2.)?;
    assert_eq!(q.key, (11, 258));
    assert_eq!(q.fields, vec![int(1, 0)]);
    port.send((11, 514), fields, Some(q.trx))?;
    Ok(())
}
fn begin(s: &mut Service, verb: &str) -> Result<String> {
    let reply = request(s, format!("sim pin {verb}\n").as_bytes())?;
    let msg: Value = serde_json::from_str(reply.strip_prefix("ok ").expect("prompt"))?;
    let token = msg["token"].as_str().unwrap().to_owned();
    assert_eq!(token.len(), 32);
    Ok(token)
}

#[test]
fn disable_enable_change_and_restore_are_distinct_one_shot_actions() -> Result<()> {
    let (_dir, mut s) = owner()?;
    let mut peer = pair(&mut s)?;
    let modem = std::thread::spawn(move || -> Result<()> {
        for (before, after, action, tag, old, new) in [
            (5, 2, 2, 9, "0421", ""),
            (2, 5, 3, 8, "0421", ""),
            (5, 5, 4, 6, "0421", "000523"),
            (5, 5, 4, 6, "000523", "0421"),
            (5, 2, 2, 9, "0421", ""),
        ] {
            info(&mut peer, lock(5, before, 3))?;
            info(&mut peer, lock(5, before, 3))?;
            let q = peer.read(now() + 2.)?;
            assert_eq!(q.key, (12, 257));
            assert_eq!(q.num(4), Some(action));
            let mut bytes = old.as_bytes().to_vec();
            bytes.resize(8, 255);
            if !new.is_empty() {
                bytes.extend_from_slice(new.as_bytes());
                bytes.resize(16, 255);
            }
            bytes.extend_from_slice(&1u32.to_le_bytes());
            assert_eq!(q.get(tag), bytes.as_slice());
            peer.send(
                (12, 513),
                vec![int(1, 0), field(3, [0]), int(4, action), int(11, 0)],
                Some(q.trx),
            )?;
            info(&mut peer, lock(5, after, 3))?;
        }
        Ok(())
    });
    for (op, args, enabled) in [
        ("disable", "0421", false),
        ("enable", "0421", true),
        ("change", "0421 000523 000523", true),
        ("change", "000523 0421 0421", true),
        ("disable", "0421", false),
    ] {
        let nonce = begin(&mut s, op)?;
        let cmd = format!("sim pin {op} {nonce} {args}\n");
        let reply = request(&mut s, cmd.as_bytes())?;
        let res: Value = serde_json::from_str(reply.strip_prefix("ok ").expect("accepted"))?;
        assert_eq!(res["accepted"], true);
        assert_eq!(res["pending"], false);
        assert_eq!(res["enabled"], enabled);
        assert_eq!(res["pin_attempts"], 3);
        assert_eq!(s.state["sim_pin_enabled"], enabled);
        assert_eq!(s.state["data_wanted"], false);
        assert!(!reply.contains("0421") && !reply.contains("000523"));
    }
    modem.join().unwrap()
}

#[test]
fn unlock_then_recheck_once_and_reject_replay() -> Result<()> {
    let (_dir, mut s) = owner()?;
    let mut sub = subscribe(&mut s)?;
    let mut peer = pair(&mut s)?;
    let modem = std::thread::spawn(move || -> Result<()> {
        info(&mut peer, lock(2, 1, 3))?;
        info(&mut peer, lock(2, 1, 3))?;
        let pin = peer.read(now() + 2.)?;
        assert_eq!(pin.key, (12, 257));
        assert_eq!(pin.get(10), b"0421\xff\xff\xff\xff\x01\0\0\0");
        peer.send(
            (12, 513),
            vec![int(1, 0), field(3, [0]), int(4, 0), int(6, 5), int(11, 0)],
            Some(pin.trx),
        )?;
        info(&mut peer, lock(5, 5, 3))?;
        expect_eof(&mut peer)
    });
    let nonce = begin(&mut s, "unlock")?;
    assert_eq!(event(&mut sub)?["state"], "pin");
    assert_eq!(s.state["sim_lock"], "pin");
    assert_eq!(s.state["data_wanted"], false);
    let input = format!("sim pin unlock {nonce} 0421\n");
    let response = request(&mut s, input.as_bytes())?;
    assert!(response.starts_with("ok ") && response.contains("\"accepted\":true"));
    assert!(response.contains("\"pending\":false"));
    assert_eq!(s.state["sim_lock"], "ready");
    let change = event(&mut sub)?;
    assert_eq!(
        change,
        json!({"event":"sim","kind":"state","state":"ready","enabled":true})
    );
    let replay = request(&mut s, input.as_bytes())?;
    assert!(replay.starts_with("error:"));
    let snapshot = fs::read_to_string(s.run.join("status.json"))?;
    for text in [&snapshot, &response, &replay] {
        assert!(!text.contains("0421") && !text.contains("subscriber") && !text.contains(&nonce))
    }
    assert!(!s.storage.join("settings.json").exists());
    modem.join().unwrap()
}

#[test]
fn hotplug_cancels_prompt_and_emits_only_the_event() -> Result<()> {
    let (_dir, mut s) = owner()?;
    let mut peer = pair(&mut s)?;
    let mut sub = subscribe(&mut s)?;
    let modem = std::thread::spawn(move || -> Result<()> {
        info(&mut peer, lock(5, 5, 3))?;
        expect_eof(&mut peer)
    });
    let token = begin(&mut s, "change")?;
    assert_eq!(event(&mut sub)?["state"], "ready");
    for (code, name) in [
        (2, "edge-out"),
        (5, "removed"),
        (1, "edge-in"),
        (3, "debounce"),
        (4, "inserted"),
    ] {
        s.observe(&Frame {
            key: (11, 778),
            seq: 0,
            trx: 0,
            fields: vec![int(1, 0), int(2, code)],
        })?;
        assert_eq!(event(&mut sub)?, json!({"event":"sim","kind":name}));
    }
    assert!(s.radio.sim.dirty);
    assert_eq!(s.radio.poll, 0.);
    let code = format!("sim pin change {token} 0123 4567 4567\n");
    assert!(request(&mut s, code.as_bytes())?.starts_with("error:"));
    modem.join().unwrap()
}

#[test]
fn changed_attempts_cancel_without_sending_a_pin() -> Result<()> {
    let (_dir, mut s) = owner()?;
    let mut peer = pair(&mut s)?;
    let modem = std::thread::spawn(move || -> Result<()> {
        info(&mut peer, lock(2, 1, 3))?;
        info(&mut peer, lock(2, 1, 2))?;
        assert!(poll(&[peer.file.as_raw_fd()], 0.1)?.is_empty());
        Ok(())
    });
    let nonce = begin(&mut s, "unlock")?;
    assert!(s
        .command(&["sim", "pin", "unlock", &nonce, "0123"])
        .is_err());
    assert!(s.command(&["data", "on"]).is_err());
    assert!(s.command(&["toggle"]).is_err());
    assert!(s.command(&["data", "toggle"]).is_err());
    assert!(s.command(&["ims", "volte", "on"]).is_err());
    assert!(!s.storage.join("settings.json").exists());
    assert_eq!(s.state["data_wanted"], false);
    assert!(s.radio.sim.waiting);
    modem.join().unwrap()
}

#[test]
fn same_state_replacement_or_expired_prompt_does_not_submit() -> Result<()> {
    for expired in [false, true] {
        let (_dir, mut s) = owner()?;
        let mut peer = pair(&mut s)?;
        let modem = std::thread::spawn(move || -> Result<()> {
            info(&mut peer, lock(5, 5, 3))?;
            if !expired {
                let mut different = lock(5, 5, 3);
                different.retain(|v| v.tag != 15);
                different.push(field(15, b"other-synthetic-subscriber".to_vec()));
                info(&mut peer, different)?;
            }
            expect_eof(&mut peer)
        });
        let nonce = begin(&mut s, "disable")?;
        if expired {
            s.radio.sim.expire_for_test();
        }
        let cmd = format!("sim pin disable {nonce} 0123\n");
        assert!(request(&mut s, cmd.as_bytes())?.starts_with("error:"));
        modem.join().unwrap()?;
    }
    Ok(())
}

#[test]
fn sim_refresh_in_flight_cancels_submission() -> Result<()> {
    let (_dir, mut s) = owner()?;
    let mut sub = subscribe(&mut s)?;
    let mut peer = pair(&mut s)?;
    let modem = std::thread::spawn(move || -> Result<()> {
        info(&mut peer, lock(2, 1, 3))?;
        let q = peer.read(now() + 2.)?;
        assert_eq!(q.key, (11, 258));
        peer.send((11, 776), vec![int(1, 0), int(2, 2)], Some(0))?;
        peer.send((11, 514), lock(2, 1, 3), Some(q.trx))?;
        expect_eof(&mut peer)
    });
    let token = begin(&mut s, "unlock")?;
    assert_eq!(event(&mut sub)?["state"], "pin");
    let code = format!("sim pin unlock {token} 0123\n");
    assert!(request(&mut s, code.as_bytes())?.starts_with("error:"));
    assert_eq!(event(&mut sub)?, json!({"event":"sim","kind":"refresh"}));
    modem.join().unwrap()
}

#[test]
fn accepted_unlock_can_precede_ready_during_a_sim_refresh() -> Result<()> {
    let (_dir, mut s) = owner()?;
    let mut sub = subscribe(&mut s)?;
    let mut peer = pair(&mut s)?;
    let modem = std::thread::spawn(move || -> Result<()> {
        info(&mut peer, lock(2, 1, 3))?;
        info(&mut peer, lock(2, 1, 3))?;
        let pin = peer.read(now() + 2.)?;
        assert_eq!(pin.key, (12, 257));
        peer.send(
            (12, 513),
            vec![int(1, 0), field(3, [0]), int(4, 0), int(11, 0)],
            Some(pin.trx),
        )?;
        let read = peer.read(now() + 2.)?;
        assert_eq!(read.key, (11, 258));
        peer.send((11, 776), vec![int(1, 0), int(2, 4)], Some(0))?;
        peer.send((11, 514), lock(4, 0, 3), Some(read.trx))?;
        // The next request may only read the updated state.
        info(&mut peer, lock(5, 5, 3))?;
        Ok(())
    });
    let nonce = begin(&mut s, "unlock")?;
    assert_eq!(event(&mut sub)?["state"], "pin");
    let cmd = format!("sim pin unlock {nonce} 0421\n");
    let reply = request(&mut s, cmd.as_bytes())?;
    let res: Value = serde_json::from_str(reply.strip_prefix("ok ").unwrap())?;
    assert_eq!(res["accepted"], true);
    assert_eq!(res["pending"], true);
    assert!(res["pin_attempts"].is_null());
    assert_eq!(event(&mut sub)?["kind"], "refresh");
    assert_eq!(s.radio.poll, 0.);
    assert_eq!(s.probe_sim()?.lock, crate::sim_pin::Lock::Ready);
    assert_eq!(event(&mut sub)?["state"], "ready");
    assert_eq!(s.state["data_wanted"], false);
    modem.join().unwrap()
}

#[test]
fn sim_only_subscription_excludes_calls_messages_and_counters() -> Result<()> {
    let (_dir, mut s) = owner()?;
    let (a, mut b) = UnixStream::pair()?;
    b.set_read_timeout(Some(Duration::from_secs(1)))?;
    s.track_sim(crate::sim_pin::Status::decode(&Frame {
        key: (11, 514),
        seq: 0,
        trx: 0,
        fields: lock(2, 1, 3),
    }))?;
    b.write_all(b"sim events\n")?;
    s.handle(a)?;
    let mut reader = BufReader::new(b);
    let mut start = String::new();
    reader.read_line(&mut start)?;
    assert_eq!(start, "ok\n");
    assert_eq!(
        event(&mut reader)?,
        json!({"event":"sim","kind":"snapshot","state":"pin","enabled":true})
    );
    s.emit(&json!({"event":"call","state":"incoming","number":"synthetic"}));
    s.emit(&json!({"event":"sms","record":"sample.json"}));
    s.emit(&json!({"event":"sim","kind":"edge-out"}));
    assert_eq!(
        event(&mut reader)?,
        json!({"event":"sim","kind":"edge-out"})
    );
    Ok(())
}
