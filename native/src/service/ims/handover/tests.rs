use super::*;

fn target() -> Target {
    ("wlan0".to_owned(), Ipv4Addr::new(192, 0, 2, 42))
}
fn owner(phase: Phase) -> Result<(tempfile::TempDir, Service)> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mut service = Service::new(
        Board::system(root.to_owned()),
        root.join("run"),
        root.join("config"),
        0,
        true,
    )?;
    service.ims.policy.lte.enabled = true;
    service.ims.policy.wifi.enabled = true;
    service.ims.access = Some(Access::Lte);
    service.ims.link = Some(target());
    service.ims.online = Some(boot_time());
    service.state["ims"] = json!("volte");
    service.ims_event("dialing", "+12025550123", "outgoing")?;
    service.ims_event("active", "", "")?;
    service.ims.returning = Some(Returning {
        id: 17,
        started: boot_time(),
        phase,
        target: target(),
    });
    service.ims.return_tried = true;
    service.ims.transfer = json!({"target":"wificalling","result":"requesting"});
    service.state["ims_pending"] = json!("wificalling");
    Ok((dir, service))
}
fn counts(tx: u32, rx: u32) -> Value {
    json!({"kind":"progress","result":"media","codec":"AMR-WB","tx":tx,"rx":rx,"mic":tx,"ear":rx,
        "exit":0,"response":200,"reverse":0,"lost":0})
}
#[test]
fn queued_start_keeps_the_original_deadline_and_checks_the_link() -> Result<()> {
    let packet = start_data(100., &target());
    for t in [100., 101.2, 141.999] {
        assert_eq!(read_start(&packet, t)?, (142., target()));
    }
    for t in [99., 142., 143.] {
        assert!(read_start(&packet, t).is_err());
    }
    for n in 0..=12 {
        assert!(read_start(&packet[..n], 110.).is_err());
    }
    for name in ["", "a/b", "wlan0\n", "0123456789abcdef"] {
        let bad = (name.to_owned(), target().1);
        assert!(read_start(&start_data(100., &bad), 110.).is_err());
    }
    for addr in [Ipv4Addr::UNSPECIFIED, Ipv4Addr::new(169, 254, 1, 2)] {
        assert!(read_start(&start_data(100., &(target().0, addr)), 110.).is_err());
    }
    Ok(())
}
#[test]
fn interrupted_lte_handover_keeps_the_first_failure_after_recovery() -> Result<()> {
    for (detail, expected) in [
        ("handover-prefix", "handover-prefix"),
        ("handover-address", "handover-address"),
        ("handover-route", "handover-route"),
        ("sip-identity", "sip-identity"),
        ("private operator text or a network address", "worker-error"),
    ] {
        let (_dir, mut s) = owner(Phase::Committing)?;
        s.ims.returning = None;
        s.ims.transfer_at = Some(boot_time());
        s.ims.transfer = json!({"target":"volte","result":"routing","activation_ms":242});
        s.ims_message(json!({"kind":"closing","reason":detail}))?;
        s.ims_message(json!({"kind":"closing","reason":"ims-connection"}))?;
        s.cleanup_ims("registered-tcp-esp-in-tcp-ready");
        let expected = json!({"target":"volte","result":"interrupted",
            "phase":"routing","reason":expected,"activation_ms":242});
        assert_eq!(s.ims.transfer, expected);
        s.ims.access = Some(Access::Wifi);
        s.cleanup_ims("sip-200-unexpected");
        assert_eq!(s.ims.transfer, expected);
    }
    Ok(())
}

#[test]
fn an_unrelated_close_preserves_the_last_confirmed_handover() -> Result<()> {
    let (_dir, mut s) = owner(Phase::Committing)?;
    s.ims.returning = None;
    let done = json!({"target":"volte","result":"same-address","media":"two-way"});
    s.ims.transfer = done.clone();
    s.ims_message(json!({"kind":"closing","reason":"bad address"}))?;
    s.cleanup_ims("registered-released-tcp-ready");
    assert_eq!(s.ims.transfer, done);
    Ok(())
}

#[test]
fn older_workers_can_still_close_a_pending_transfer() -> Result<()> {
    let (_dir, mut s) = owner(Phase::Committing)?;
    s.ims.returning = None;
    s.ims.transfer_at = Some(boot_time());
    s.ims.transfer = json!({"target":"volte","result":"requesting"});
    s.ims_message(json!({"kind":"closing"}))?;
    s.cleanup_ims("worker-timeout");
    assert_eq!(
        s.ims.transfer,
        json!({"target":"volte","result":"interrupted",
        "phase":"requesting","reason":"worker-timeout"})
    );
    Ok(())
}

#[test]
fn a_new_lte_leg_on_the_same_dialog_can_move_again() -> Result<()> {
    let (_dir, mut s) = owner(Phase::Committing)?;
    s.ims_message(json!({"kind":"wifi","stage":"switched","attempt":17}))?;
    assert!(s.active_ims(Access::Wifi));
    assert!(s.ims.return_tried);
    let dialog = s.calls[&CALL_ID].clone();
    s.ims.access = Some(Access::Lte);
    s.ims.transfer_at = Some(boot_time());
    s.ims.transfer = json!({"target":"volte","result":"routing"});
    s.state["ims_pending"] = json!("volte");
    s.ims_message(json!({"kind":"handover","result":"same-prefix"}))?;
    assert!(s.active_ims(Access::Lte));
    assert!(!s.ims.return_tried);
    assert_eq!(s.ims.bound, None);
    assert_eq!(s.state["ims_pending"], "");
    assert_eq!(s.calls[&CALL_ID], dialog);
    s.ims_message(json!({"kind":"wifi","stage":"switched","attempt":17}))?;
    assert!(s.active_ims(Access::Lte));
    assert_eq!(s.ims.transfer["target"], "volte");
    Ok(())
}
#[test]
fn committing_waits_for_ack_but_not_forever() -> Result<()> {
    let (_dir, mut s) = owner(Phase::Committing)?;
    let t = s.ims.returning.as_ref().unwrap().started;
    s.reconcile_return(t + PREPARE + 1.);
    assert!(s.ims.moving());
    s.reconcile_return(t + PREPARE + COMMIT_GRACE + 1.);
    assert!(!s.ims.moving());
    assert_eq!(s.ims.transfer["result"], "wifi-timeout");
    s.ims_message(json!({"kind":"wifi","stage":"switched","attempt":17}))?;
    assert!(s.active_ims(Access::Lte));
    Ok(())
}
#[test]
fn stable_link_and_both_preferences_required() -> Result<()> {
    let (_root, mut s) = owner(Phase::Challenge)?;
    let i = &mut s.ims;
    i.link_since = 8.;
    assert!(!i.target_ready(12.99));
    assert!(i.target_ready(13.));
    i.policy.wifi.enabled = false;
    assert!(!i.target_ready(14.));
    i.policy.wifi.enabled = true;
    i.policy.lte.enabled = false;
    assert!(!i.target_ready(14.));
    i.policy.lte.enabled = true;
    i.policy.wifi.hold = true;
    assert!(!i.target_ready(14.));
    i.policy.wifi.reset();
    i.transfer_at = Some(13.);
    assert!(!i.target_ready(14.));
    i.transfer_at = None;
    i.link = None;
    assert!(!i.target_ready(14.));
    Ok(())
}
#[test]
fn transfer_needs_matching_ack_and_new_audio_in_both_directions() -> Result<()> {
    let (_root, mut s) = owner(Phase::Committing)?;
    let call = s.calls[&CALL_ID].clone();
    assert_eq!(s.ims.transport(), "volte");
    s.ims_message(json!({"kind":"wifi","stage":"switched","attempt":16}))?;
    assert!(s.active_ims(Access::Lte));
    assert_eq!(s.state["ims_pending"], "wificalling");
    s.ims_message(json!({"kind":"wifi","stage":"switched","attempt":17}))?;
    assert_eq!(s.state["ims_pending"], "");
    assert_eq!(s.ims.bound, Some(target()));
    assert_eq!(s.calls[&CALL_ID], call);
    assert!(s.active_ims(Access::Wifi));
    assert!(!s.ims.moving());
    s.ims_message(counts(20, 30))?;
    s.ims_message(counts(35, 30))?;
    assert!(s.ims.transfer["media"].is_null());
    s.ims_message(counts(40, 40))?;
    assert_eq!(s.ims.transfer["media"], "two-way");
    s.ims_event("ended", "", "")?;
    s.ims_event("incoming", "", "incoming")?;
    assert!(s.ims.transfer.as_object().unwrap().is_empty());
    assert!(!s.ims.return_tried && s.ims.stats.is_none());
    Ok(())
}
#[test]
fn cancelled_or_failed_worker_preserves_lte_and_filters_text() -> Result<()> {
    for phase in [Phase::Challenge, Phase::Negotiating] {
        let (_dir, mut s) = owner(phase)?;
        s.ims_message(json!({"kind":"wifi","stage":"switched","attempt":17}))?;
        assert!(s.active_ims(Access::Lte));
        s.ims_message(
            json!({"kind":"wifi","stage":"failed","reason":"private detail","attempt":17}),
        )?;
        assert_eq!(s.ims.transfer["result"], "worker-error");
        assert!(s.active_ims(Access::Lte));
        assert!(!s.ims.moving());
        assert_eq!(s.state["ims_pending"], "");
        s.ims_message(json!({"kind":"wifi","stage":"switched","attempt":17}))?;
        assert!(s.active_ims(Access::Lte));
    }
    Ok(())
}
#[test]
fn expiry_and_hangup_discard_late_results() -> Result<()> {
    let (_dir, mut s) = owner(Phase::Challenge)?;
    s.return_challenge(&record(&[], 16, &[1; 32]))?;
    assert!(s.ims.returning(17, Phase::Challenge));
    s.reconcile_return(boot_time() + PREPARE + 1.);
    assert!(s.active_ims(Access::Lte));
    assert_eq!(s.ims.transfer["result"], "wifi-timeout");
    let (_dir, mut s) = owner(Phase::Committing)?;
    s.ims_event("ended", "", "")?;
    s.ims_event("incoming", "", "incoming")?;
    s.ims_message(json!({"kind":"wifi","stage":"switched","attempt":17}))?;
    assert!(!s.ims.moving());
    assert_eq!(s.ims.transport(), "volte");
    assert_eq!(s.state["call"], "incoming");
    Ok(())
}
