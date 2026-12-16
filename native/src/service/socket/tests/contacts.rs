use super::*;
use std::os::fd::OwnedFd;

fn pair(s: &mut Service) -> Result<Port> {
    let (a, b) = UnixStream::pair()?;
    s.port = Some(Port::new(File::from(OwnedFd::from(a)))?);
    Port::new(File::from(OwnedFd::from(b)))
}
fn take(p: &mut Port, req: u16) -> Result<Frame> {
    let f = p.read(now() + 2.)?;
    assert_eq!(f.key, (11, req));
    assert!(f.instance());
    Ok(f)
}
fn sim(p: &mut Port) -> Result<()> {
    let q = take(p, 258)?;
    p.send(
        (11, 514),
        vec![
            int(1, 0),
            int(3, 5),
            int(4, 2),
            int(17, 3),
            int(19, 2),
            field(15, [8, 0x09, 0x10, 0x10, 0, 0, 0, 0, 0]),
            field(21, [3, 3, 10, 10]),
        ],
        Some(q.trx),
    )?;
    Ok(())
}
fn file(f: &Frame, fid: u16) {
    assert_eq!(f.get(4), [0]);
    assert_eq!(f.get(5), fid.to_le_bytes());
    if fid == 0x6f3a {
        assert_eq!(f.get(6), [0x10, 0x7f, 0, 0, 0, 0, 0, 0, 0, 0]);
    } else {
        assert_eq!(f.get(6), [0x10, 0x7f, 0x3a, 0x5f, 0, 0, 0, 0, 0, 0]);
    }
}
fn fcp(p: &mut Port, id: u16, n: u8, len: u8) -> Result<()> {
    let q = take(p, 262)?;
    file(&q, id);
    let mut header = [0; 1756];
    header[0] = 1;
    header[4] = 0x42;
    header[6] = len;
    header[8] = n;
    p.send(
        (11, 518),
        vec![
            int(1, 0),
            int(3, 0),
            field(4, [0]),
            int(5, 0),
            field(9, header),
        ],
        Some(q.trx),
    )?;
    Ok(())
}
fn row(p: &mut Port, id: u16, slot: u8, data: &[u8]) -> Result<()> {
    let q = take(p, 272)?;
    file(&q, id);
    assert_eq!(q.get(7), [slot, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0]);
    let mut body = [0; 262];
    body[4] = data.len() as u8;
    body[6..6 + data.len()].copy_from_slice(data);
    p.send(
        (11, 528),
        vec![
            int(1, 0),
            int(3, 0),
            field(4, [0]),
            int(5, 1),
            field(9, body),
        ],
        Some(q.trx),
    )?;
    Ok(())
}
fn layout(p: &mut Port, n: u8) -> Result<()> {
    fcp(p, 0x4f30, 2, 8)?;
    row(p, 0x4f30, 1, &[0xa8, 5, 0xc0, 3, 0x4f, 0x3a, 1, 255])?;
    fcp(p, 0x4f3a, n, 30)?;
    row(p, 0x4f30, 2, &[255; 8])?;
    Ok(())
}
fn named() -> [u8; 30] {
    let mut real = [255; 30];
    real[..4].copy_from_slice(b"Yild");
    real[16..21].copy_from_slice(&[4, 0x91, 0x21, 0x03, 0xf4]);
    real
}
#[test]
fn list_and_quota_are_consistent_but_only_list_returns_names() -> Result<()> {
    for list in [false, true] {
        let (_dir, mut s) = owner()?;
        let mut p = pair(&mut s)?;
        let task = std::thread::spawn(move || -> Result<()> {
            sim(&mut p)?;
            layout(&mut p, 3)?;
            row(&mut p, 0x4f3a, 1, &named())?;
            row(&mut p, 0x4f3a, 2, &[255; 30])?;
            row(&mut p, 0x4f3a, 3, &[0; 30])?;
            sim(&mut p)
        });
        let verb = if list { "list" } else { "capacity" };
        let r = request(&mut s, format!("sim contacts {verb}\n").as_bytes())?;
        let v: Value = serde_json::from_str(r.strip_prefix("ok ").expect("successful read"))?;
        assert_eq!(v["used"], 2);
        assert_eq!(v["free"], 1);
        assert_eq!(v["books"][0]["name_bytes"], 16);
        assert_eq!(v["first_free"], 2);
        assert_eq!(r.contains("Yild"), list);
        assert_eq!(r.contains("+12304"), list);
        assert_eq!(v.get("contacts").is_some(), list);
        assert!(!s.state.to_string().contains("Yild"));
        task.join().unwrap()?;
    }
    Ok(())
}
#[test]
fn interrupted_scan_never_reports_free_space() -> Result<()> {
    let (_dir, mut s) = owner()?;
    let mut p = pair(&mut s)?;
    let task = std::thread::spawn(move || -> Result<()> {
        sim(&mut p)?;
        layout(&mut p, 1)?;
        p.send((11, 778), ints(&[(1, 0), (2, 2)]), None)?;
        row(&mut p, 0x4f3a, 1, &[255; 30])
    });
    let v = request(&mut s, b"sim contacts capacity\n")?;
    assert!(v.starts_with("error: ") && !v.contains("free"));
    task.join().unwrap()?;
    Ok(())
}

fn transfer(p: &mut Port, index: u8, row: &[u8], write: bool, accept: bool) -> Result<()> {
    transfer_file(p, 0x4f3a, index, row, write, accept)
}
fn transfer_file(
    p: &mut Port,
    fid: u16,
    index: u8,
    row: &[u8],
    write: bool,
    accept: bool,
) -> Result<()> {
    let q = take(p, 257)?;
    file(&q, fid);
    assert_eq!(q.num(3), Some(0));
    let msg = q.get(7);
    assert_eq!(msg.len(), 272);
    assert_eq!(word(msg, 4)?, if write { 5 + row.len() as u32 } else { 5 });
    assert_eq!(
        msg[8..13],
        [
            0,
            if write { 0xdc } else { 0xb2 },
            index,
            4,
            row.len() as u8
        ]
    );
    if write {
        assert_eq!(&msg[13..13 + row.len()], row);
    }
    let response = if write { &[][..] } else { row };
    let mut b = [0; 788];
    b[0x208..0x20c].copy_from_slice(&(response.len() as u32 + 2).to_le_bytes());
    b[0x20c..0x20c + response.len()].copy_from_slice(response);
    let sw = if accept { 0x90 } else { 0x69 };
    b[0x20c + response.len()] = sw;
    p.send(
        (11, 513),
        vec![
            int(1, 0),
            int(3, 0),
            field(4, [0]),
            int(5, 0),
            field(6, [sw]),
            field(7, [0]),
            int(8, 0),
            field(9, b),
        ],
        Some(q.trx),
    )?;
    Ok(())
}
fn prepare(p: &mut Port, old: &[u8]) -> Result<()> {
    sim(p)?;
    layout(p, 1)?;
    row(p, 0x4f3a, 1, old)?;
    transfer(p, 1, old, false, true)?;
    sim(p)
}
#[test]
fn check_is_read_only_and_cannot_grant_a_write() -> Result<()> {
    let (_dir, mut s) = owner()?;
    let mut p = pair(&mut s)?;
    let task = std::thread::spawn(move || prepare(&mut p, &[255; 30]));
    let answer = request(&mut s, b"sim contacts check 1\n")?;
    let obj: Value = serde_json::from_str(answer.strip_prefix("ok ").expect("checked"))?;
    assert_eq!(obj["empty"], true);
    assert_eq!(obj["checked"], true);
    assert!(obj.get("token").is_none());
    assert!(request(&mut s, b"sim contacts check 1 0\n")?.starts_with("error: "));
    task.join().unwrap()?;
    Ok(())
}
fn send_contact(s: &mut Service, verb: &str, data: &[&str]) -> Result<(String, String)> {
    let r = request(s, format!("sim contacts {verb} 1\n").as_bytes())?;
    let ch: Value = serde_json::from_str(r.strip_prefix("ok ").expect("prompt"))?;
    let cmd = format!(
        "sim contacts {verb} 1 {} {}\n",
        ch["token"].as_str().unwrap(),
        data.iter().map(hex::encode).collect::<Vec<_>>().join(" ")
    );
    Ok((request(s, cmd.as_bytes())?, cmd))
}
#[test]
fn check_readback_and_reject_replays() -> Result<()> {
    for (verb, old, new) in [
        ("write", [255; 30], named()),
        ("remove", named(), [255; 30]),
    ] {
        let (_dir, mut s) = owner()?;
        let mut p = pair(&mut s)?;
        let task = std::thread::spawn(move || -> Result<()> {
            prepare(&mut p, &old)?;
            sim(&mut p)?;
            layout(&mut p, 1)?;
            row(&mut p, 0x4f3a, 1, &old)?;
            sim(&mut p)?;
            transfer(&mut p, 1, &old, false, true)?;
            transfer(&mut p, 1, &new, true, true)?;
            transfer(&mut p, 1, &new, false, true)?;
            row(&mut p, 0x4f3a, 1, &new)?;
            sim(&mut p)
        });
        let (answer, cmd) = send_contact(&mut s, verb, &["Yild", "+12304"])?;
        assert!(answer.contains("\"verified\":true") && !answer.contains("Yild"));
        assert!(request(&mut s, cmd.as_bytes())?.starts_with("error: "));
        task.join().unwrap()?;
    }
    Ok(())
}
#[test]
fn another_writer_filling_the_slot_cancels_the_prompt() -> Result<()> {
    let (_dir, mut s) = owner()?;
    let mut p = pair(&mut s)?;
    let task = std::thread::spawn(move || -> Result<()> {
        prepare(&mut p, &[255; 30])?;
        sim(&mut p)?;
        layout(&mut p, 1)?;
        row(&mut p, 0x4f3a, 1, &named())?;
        assert!(!p.buffered());
        Ok(())
    });
    let (out, _) = send_contact(&mut s, "write", &["Yild", "+12304"])?;
    assert!(out.starts_with("error: ") && !out.contains("Yild"));
    task.join().unwrap()?;
    Ok(())
}

fn linked_layout(p: &mut Port) -> Result<()> {
    // The first pointer belongs to ANR. Email is the second one, and
    // the email record can have a different index from the ADN record.
    let desc = [
        0xa8, 13, 0xc0, 3, 0x4f, 0x3a, 1, 0xc1, 2, 0x4f, 0x17, 0xc5, 2, 0x4f, 0x09, 0xa9, 8, 0xc4,
        2, 0x4f, 0x11, 0xca, 2, 0x4f, 0x50,
    ];
    fcp(p, 0x4f30, 1, desc.len() as u8)?;
    row(p, 0x4f30, 1, &desc)?;
    fcp(p, 0x4f3a, 2, 30)
}

#[test]
fn email_follows_the_right_pointer_and_checks_its_owner() -> Result<()> {
    for (back, hidden) in [(1, false), (2, false), (1, true)] {
        let (_dir, mut s) = owner()?;
        let mut p = pair(&mut s)?;
        let t = std::thread::spawn(move || -> Result<()> {
            sim(&mut p)?;
            linked_layout(&mut p)?;
            row(&mut p, 0x4f3a, 1, &named())?;
            fcp(&mut p, 0x4f09, 2, 2)?;
            row(&mut p, 0x4f09, 1, &[0, hidden as u8])?;
            if !hidden {
                fcp(&mut p, 0x4f17, 2, 2)?;
                row(&mut p, 0x4f17, 1, &[0xff, 2])?;
                fcp(&mut p, 0x4f50, 3, 20)?;
                let mut addr = [0xff; 20];
                addr[..14].copy_from_slice(b"b\0example.test");
                addr[18..].copy_from_slice(&[1, back]);
                row(&mut p, 0x4f50, 2, &addr)?;
            }
            sim(&mut p)
        });
        let r = request(&mut s, b"sim contacts get 1\n")?;
        let v: Value = serde_json::from_str(r.strip_prefix("ok ").expect("get"))?;
        if hidden {
            assert_eq!(
                v,
                json!({"slot":1,"empty":false,"complete":false,"hidden":true})
            );
        } else {
            assert_eq!(v["email_incomplete"], back != 1);
            assert_eq!(
                v["emails"],
                if back == 1 {
                    json!(["b@example.test"])
                } else {
                    json!([])
                }
            );
        }
        assert!(!s.state.to_string().contains("example"));
        t.join().unwrap()?;
    }
    Ok(())
}

#[test]
fn linked_slots_cannot_be_reused_or_erased() -> Result<()> {
    for verb in ["write", "check", "remove", "replace"] {
        let (_dir, mut s) = owner()?;
        let mut p = pair(&mut s)?;
        let t = std::thread::spawn(move || -> Result<()> {
            sim(&mut p)?;
            linked_layout(&mut p)?;
            let old = if matches!(verb, "write" | "check") {
                [255; 30]
            } else {
                named()
            };
            row(&mut p, 0x4f3a, 1, &old)?;
            fcp(&mut p, 0x4f09, 2, 2)?;
            row(&mut p, 0x4f09, 1, &[0, 0])?;
            fcp(&mut p, 0x4f17, 2, 2)?;
            row(&mut p, 0x4f17, 1, &[0xff, 2])
        });
        let r = request(&mut s, format!("sim contacts {verb} 1\n").as_bytes())?;
        assert!(r.starts_with("error: ") && !r.contains("token") && !r.contains("Yild"));
        t.join().unwrap()?;
    }
    Ok(())
}

#[test]
fn ambiguous_update_consumes_the_challenge_even_when_readback_fails() -> Result<()> {
    for accepted in [false, true] {
        let (_dir, mut s) = owner()?;
        let mut p = pair(&mut s)?;
        let t = std::thread::spawn(move || -> Result<()> {
            let old = [255; 30];
            prepare(&mut p, &old)?;
            sim(&mut p)?;
            layout(&mut p, 1)?;
            row(&mut p, 0x4f3a, 1, &old)?;
            sim(&mut p)?;
            transfer(&mut p, 1, &old, false, true)?;
            transfer(&mut p, 1, &named(), true, accepted)?;
            if accepted {
                transfer(&mut p, 1, &old, false, true)?;
            }
            Ok(())
        });
        let (answer, cmd) = send_contact(&mut s, "write", &["Yild", "+12304"])?;
        assert!(answer.starts_with("error: ") && !answer.contains("Yild"));
        assert_eq!(answer, format!("error: {}\n", notice!("contacts_unknown")));
        assert!(request(&mut s, cmd.as_bytes())?.starts_with("error: "));
        t.join().unwrap()?;
    }
    Ok(())
}

#[test]
fn a_stale_pair_cannot_authorise_removal_or_replace() -> Result<()> {
    for verb in ["replace", "remove"] {
        let (_dir, mut s) = owner()?;
        let mut p = pair(&mut s)?;
        let t = std::thread::spawn(move || -> Result<()> {
            prepare(&mut p, &named())?;
            sim(&mut p)?;
            layout(&mut p, 1)?;
            row(&mut p, 0x4f3a, 1, &named())
        });
        let fields = ["YILD", "+12304", "New", "123"];
        let n = if verb == "replace" { 4 } else { 2 };
        let (answer, cmd) = send_contact(&mut s, verb, &fields[..n])?;
        assert_eq!(answer, format!("error: {}\n", notice!("contacts_stale")));
        assert_eq!(request(&mut s, cmd.as_bytes())?, answer);
        t.join().unwrap()?;
    }
    Ok(())
}

#[test]
fn reading_multiple_pages_checks_each_boundary_and_rejects_reuse() -> Result<()> {
    let (_dir, mut s) = owner()?;
    let mut p = pair(&mut s)?;
    let t = std::thread::spawn(move || -> Result<()> {
        sim(&mut p)?;
        layout(&mut p, 17)?;
        for i in 1..=16 {
            row(&mut p, 0x4f3a, i, &[255; 30])?;
        }
        sim(&mut p)?;
        sim(&mut p)?;
        row(&mut p, 0x4f3a, 17, &named())?;
        sim(&mut p)
    });
    let start = request(&mut s, b"sim contacts list\n")?;
    let v: Value = serde_json::from_str(start.strip_prefix("ok ").expect("page"))?;
    assert_eq!(v["scanned"], 16);
    assert!(v.get("free").is_none() && v.get("used").is_none());
    let next = format!("sim contacts next {}\n", v["next"].as_str().unwrap());
    let last = request(&mut s, next.as_bytes())?;
    let v: Value = serde_json::from_str(last.strip_prefix("ok ").expect("page"))?;
    assert_eq!(v["contacts"][0]["slot"], 17);
    assert_eq!(v["free"], 16);
    assert_eq!(v["first_free"], 1);
    assert!(request(&mut s, next.as_bytes())?.starts_with("error: "));
    t.join().unwrap()?;
    Ok(())
}

fn synced_prefix(p: &mut Port, original: &[u8]) -> Result<()> {
    let pbr = [
        0xa8, 13, 0xc0, 3, 0x4f, 0x3a, 1, 0xc5, 2, 0x4f, 0x09, 0xc9, 2, 0x4f, 0x18,
    ];
    sim(p)?;
    fcp(p, 0x4f30, 1, pbr.len() as u8)?;
    row(p, 0x4f30, 1, &pbr)?;
    fcp(p, 0x4f3a, 2, 30)?;
    row(p, 0x4f3a, 1, original)?;
    fcp(p, 0x4f09, 2, 2)?;
    row(p, 0x4f09, 1, &[0, 0])
}

#[test]
fn synchronized_updates_use_the_card_managed_view_and_check_the_primary_file() -> Result<()> {
    for verb in ["write", "replace", "remove"] {
        let mut other = named();
        other[..4].copy_from_slice(b"Ayla");
        let old = if verb == "write" { [255; 30] } else { named() };
        let new = match verb {
            "write" => named(),
            "replace" => other,
            _ => [255; 30],
        };
        let (_dir, mut s) = owner()?;
        let mut p = pair(&mut s)?;
        let t = std::thread::spawn(move || -> Result<()> {
            for prompt in [true, false] {
                synced_prefix(&mut p, &old)?;
                fcp(&mut p, 0x6f3a, 2, 30)?;
                row(&mut p, 0x6f3a, 1, &old)?;
                if !prompt {
                    sim(&mut p)?;
                }
                transfer_file(&mut p, 0x6f3a, 1, &old, false, true)?;
                if prompt {
                    sim(&mut p)?;
                }
            }
            transfer_file(&mut p, 0x6f3a, 1, &new, true, true)?;
            transfer_file(&mut p, 0x6f3a, 1, &new, false, true)?;
            row(&mut p, 0x4f3a, 1, &new)?;
            fcp(&mut p, 0x4f09, 2, 2)?;
            row(&mut p, 0x4f09, 1, &[1, 0])?;
            sim(&mut p)
        });
        let data = ["Yild", "+12304", "Ayla", "+12304"];
        let n = if verb == "replace" { 4 } else { 2 };
        let (out, _) = send_contact(&mut s, verb, &data[..n])?;
        assert!(out.contains("\"verified\":true"));
        t.join().unwrap()?;
    }
    Ok(())
}

#[test]
fn reject_different_mapped_contents_or_geometry_before_prompt() -> Result<()> {
    for count in [1, 2] {
        let (_dir, mut s) = owner()?;
        let mut p = pair(&mut s)?;
        let t = std::thread::spawn(move || -> Result<()> {
            synced_prefix(&mut p, &[0xff; 30])?;
            fcp(&mut p, 0x6f3a, count, 30)?;
            if count == 2 {
                row(&mut p, 0x6f3a, 1, &named())?
            }
            Ok(())
        });
        let r = request(&mut s, b"sim contacts write 1\n")?;
        assert!(r.starts_with("error: ") && !r.contains("token"));
        t.join().unwrap()?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum RemovalCase {
    Match,
    WrongEmail,
    Shared,
    Changed,
    Refused,
    PointerRefused,
    Disconnected,
}
#[test]
fn email_capacity_counts_physical_slots_without_leaking_addresses() -> Result<()> {
    for supported in [true, false] {
        let (_dir, mut s) = owner()?;
        let mut p = pair(&mut s)?;
        let t = std::thread::spawn(move || -> Result<()> {
            sim(&mut p)?;
            if supported {
                linked_layout(&mut p)?;
                fcp(&mut p, 0x4f50, 3, 12)?;
                row(&mut p, 0x4f50, 1, &[255; 12])?;
                row(&mut p, 0x4f50, 2, b"n\0test.com\x01\x01")?;
                row(&mut p, 0x4f50, 3, &[255; 12])?;
            } else {
                layout(&mut p, 1)?;
            }
            sim(&mut p)
        });
        let r = request(&mut s, b"sim contacts email-capacity\n")?;
        let v: Value = serde_json::from_str(r.strip_prefix("ok ").expect("capacity"))?;
        let n = if supported { 1 } else { 0 };
        assert_eq!(v, json!({"total":n*3,"used":n,"free":n*2,"scanned":n*3}));
        t.join().unwrap()?;
    }
    Ok(())
}
fn pbc(p: &mut Port) -> Result<()> {
    fcp(p, 0x4f09, 2, 2)?;
    row(p, 0x4f09, 1, &[0, 0])
}
fn phonebook_pointers(p: &mut Port, ptr: &[u8]) -> Result<()> {
    pbc(p)?;
    fcp(p, 0x4f17, 2, 2)?;
    row(p, 0x4f17, 1, ptr)
}
fn removal_sequence(p: &mut Port, case: RemovalCase) -> Result<()> {
    let mut addr = [255; 20];
    addr[..14].copy_from_slice(b"b\0example.test");
    addr[18..].copy_from_slice(&[1, 1]);
    let ptr = [0xff, 2];
    for prompt in [true, false] {
        sim(p)?;
        linked_layout(p)?;
        row(p, 0x4f3a, 1, &named())?;
        pbc(p)?;
        fcp(p, 0x4f50, 3, 20)?;
        fcp(p, 0x4f17, 2, 2)?;
        row(p, 0x4f17, 1, &ptr)?;
        transfer_file(p, 0x4f17, 1, &ptr, false, true)?;
        if case == RemovalCase::Changed && !prompt {
            addr[0] = b'x';
        }
        row(p, 0x4f50, 2, &addr)?;
        transfer_file(p, 0x4f50, 2, &addr, false, true)?;
        if !prompt {
            if matches!(case, RemovalCase::WrongEmail | RemovalCase::Changed) {
                return Ok(());
            }
            if case == RemovalCase::Shared {
                return row(p, 0x4f17, 2, &ptr);
            }
            row(p, 0x4f17, 2, &[255; 2])?;
            transfer_file(p, 0x4f17, 1, &ptr, false, true)?;
        }
        phonebook_pointers(p, &ptr)?;
        if !prompt {
            sim(p)?;
        }
        transfer(p, 1, &named(), false, true)?;
        if prompt {
            sim(p)?;
        }
    }
    for (file, index, bytes) in [(0x4f50, 2, &addr[..]), (0x4f17, 1, &ptr[..])] {
        let blank = vec![255; bytes.len()];
        sim(p)?;
        transfer_file(p, file, index, bytes, false, true)?;
        if case == RemovalCase::Disconnected {
            let request = take(p, 257)?;
            assert_eq!(request.get(7)[9], 0xdc);
            assert_eq!(request.get(5), 0x4f50u16.to_le_bytes());
            return Ok(());
        }
        let refused =
            case == RemovalCase::Refused || (file == 0x4f17 && case == RemovalCase::PointerRefused);
        transfer_file(p, file, index, &blank, true, !refused)?;
        if refused {
            return Ok(());
        }
        transfer_file(p, file, index, &blank, false, true)?;
        row(p, file, index, &blank)?;
    }
    sim(p)?;
    row(p, 0x4f3a, 1, &named())?;
    phonebook_pointers(p, &[255; 2])?;
    transfer(p, 1, &named(), false, true)?;
    transfer(p, 1, &[255; 30], true, true)?;
    transfer(p, 1, &[255; 30], false, true)?;
    row(p, 0x4f3a, 1, &[255; 30])?;
    pbc(p)?;
    sim(p)
}
#[test]
fn linked_removal_requires_one_matching_owner_and_stops_on_first_error() -> Result<()> {
    use RemovalCase::*;
    for case in [
        Match,
        WrongEmail,
        Shared,
        Changed,
        Refused,
        PointerRefused,
        Disconnected,
    ] {
        let (_dir, mut s) = owner()?;
        let mut p = pair(&mut s)?;
        let t = std::thread::spawn(move || removal_sequence(&mut p, case));
        let email = if case == WrongEmail {
            "a@example.test"
        } else {
            "b@example.test"
        };
        let (r, cmd) = send_contact(&mut s, "remove-with-email", &["Yild", "+12304", email])?;
        t.join().unwrap()?;
        assert!(!s.state.to_string().contains("example"));
        assert!(!r.contains("example"));
        match case {
            Match => {
                let out: Value =
                    serde_json::from_str(r.strip_prefix("ok ").expect("confirmed removal"))?;
                assert_eq!(
                    out,
                    json!({"slot":1,"verified":true,"empty":true,"email_removed":true})
                );
            }
            WrongEmail | Changed => {
                assert_eq!(r, format!("error: {}\n", notice!("contacts_stale")))
            }
            Shared => assert_eq!(r, format!("error: {}\n", notice!("contacts_protected"))),
            Refused | PointerRefused | Disconnected => {
                assert_eq!(r, format!("error: {}\n", notice!("contacts_unknown")))
            }
        }
        assert!(request(&mut s, cmd.as_bytes())?.starts_with("error: "));
    }
    Ok(())
}
