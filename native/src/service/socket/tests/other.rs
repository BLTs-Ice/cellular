//! A synthetic XMM7560, the modem of the iPhone XR. It knows the requests
//! that a working start-up on that phone used, as written down for
//! OrchardLinux/packages#97, and refuses all others. It does not say who the
//! subscriber is, which the first run of this service on such a phone showed.
use super::{modem::*, *};
use std::collections::BTreeSet;

/// The reports that the start-up on the phone asked for.
const REPORTS: &[(u8, &[u16])] = &[
    (1, &[781, 783, 784]),
    (
        3,
        &[
            769, 770, 771, 772, 773, 774, 778, 779, 780, 781, 782, 783, 784, 785, 786, 787, 788,
        ],
    ),
    (4, &[769, 770, 771, 772, 773]),
    (7, &[769, 770, 772, 773, 774, 776, 778, 779, 780, 781, 801]),
    (8, &[769, 770]),
    (9, &[769, 770, 772, 775, 776, 777, 784]),
    (10, &[770]),
    (11, &[771, 774, 776]),
    (15, &[769, 770, 771]),
    (61, &[775, 779, 780]),
    (62, &[791, 792, 793]),
];
/// Not in those notes, but the service cannot do without them. The phone has
/// answered all of them since.
const CONFIRMED: &[Key] = &[
    (1, 269),  // the state of the firmware
    (1, 271),  // its mode
    (4, 260),  // a message has been stored
    (4, 266),  // the card's service centre
    (8, 259),  // the network types in use
    (9, 263),  // serving cell information
    (9, 265),  // serving cell information (v1)
    (11, 274), // a file of the card
];

/// What this modem has been told since it started.
#[derive(Default)]
pub(super) struct Known {
    clock: bool,
    apn: bool,
    ticket: bool,
    pub refused: BTreeSet<Key>,
}

impl Cell {
    pub fn knows(&mut self, f: &Frame) -> bool {
        let Some(mut other) = self.other.take() else {
            return true;
        };
        let good = other.takes(f);
        if !good {
            other.refused.insert(f.key);
        }
        // It looks for a network only when told to.
        if f.key == (7, 280) && good {
            self.registered = true;
        }
        self.other = Some(other);
        good
    }
}

impl Known {
    fn takes(&mut self, f: &Frame) -> bool {
        let zero = |tag| f.num(tag) == Some(0);
        match f.key {
            (1, 18) => {
                let list = f.get(1);
                let count = u16::from_le_bytes([list[2008], list[2009]]) as usize;
                (0..count).all(|i| {
                    let id = word(list, 8 + 4 * i).unwrap();
                    let (group, message) = ((id >> 26) as u8, (id >> 15 & 0x3ff) as u16);
                    let known = REPORTS.iter().find(|r| r.0 == group);
                    known.is_some_and(|r| r.1.contains(&message))
                })
            }
            (7, 279) => {
                let time = <[u8; 8]>::try_from(f.get(1)).map(u64::from_le_bytes);
                self.clock = time.is_ok_and(|t| t.abs_diff((wall_time() * 1000.) as u64) < 60_000);
                self.clock
            }
            (3, 257) => {
                let name = f.get(4);
                self.apn = zero(1)
                    && f.get(3) == [1]
                    && name.len() == 101
                    && name.starts_with(format!("{INTERNET}\0").as_bytes())
                    && (f.get(5).len(), f.num(23)) == (24, Some(1));
                self.apn
            }
            (63, 264) => {
                self.ticket = self.clock && f.get(1).len() == 2050;
                self.ticket
            }
            (7, 280) => self.apn && zero(1) && zero(3),
            // Every field has to be there.
            (3, 258) => {
                let ims = f.get(4).starts_with(b"ims\0");
                let flag = u32::from(ims);
                [1, 31, 36].into_iter().all(zero)
                    && [10, 19].into_iter().all(|tag| f.num(tag) == Some(flag))
                    && [12, 20, 23].into_iter().all(|tag| f.num(tag) == Some(1))
                    && f.num(8).is_some_and(|v| v == 1 || (ims && v == 2))
                    && [29, 30].into_iter().all(|tag| f.get(tag) == [0])
                    && f.num(5) == Some(3)
            }
            // Messages need the ticket, and the number of the service centre.
            (4, 262) => self.ticket && f.get(3).get(5).is_some_and(|&length| length > 1),
            (3, 259 | 264) | (7, 278 | 283) | (8, 258) | (9, 258) | (10, 260) | (11, 258) => true,
            key => CONFIRMED.contains(&key),
        }
    }
}

/// An iPhone XR whose modem has just started.
fn phone() -> Result<Rig> {
    let mut rig = Rig::new()?;
    let root = rig.dir.path().join("root");
    for (file, text) in [
        ("proc/device-tree/compatible", "apple,n841\0apple,t8020\0"),
        ("sys/bus/pci/devices/0000:02:00.0/vendor", "0x8086\n"),
        ("sys/bus/pci/devices/0000:02:00.0/device", "0x7560\n"),
    ] {
        let file = root.join(file);
        fs::create_dir_all(file.parent().unwrap())?;
        fs::write(file, text)?;
    }
    rig.modem.cell().registered = false;
    rig.modem.cell().other = Some(Known::default());
    rig.restart()?;
    let profile = rig.s.board.detect().context("no profile")?;
    assert_eq!(profile.compatible, "apple,n841");
    Ok(rig)
}
/// The start of the modem ends with the search for a network.
fn prepare(rig: &Rig) -> Result<()> {
    let mut port = Port::new(rig.s.host.open(&rig.s.board)?)?;
    let extras = &rig.s.board.profile().unwrap().extras;
    let host = &rig.s.host;
    crate::prepare::ready(&mut port, extras, || host.ticket(), |home| host.apn(home))
}
fn message(rig: &mut Rig) -> Result<String> {
    let line = format!("sms-send +15550100000 {}\n", STANDARD.encode("test"));
    let sent = rig.client(0., line.as_bytes());
    rig.until(20., |_| sent.is_finished())?;
    Ok(sent.join().unwrap().0)
}

#[test]
fn it_registers_and_carries_data_and_messages() -> Result<()> {
    let mut rig = phone()?;
    prepare(&rig)?;
    rig.attached()?;
    // It has no report about its activation. Its answer to the ticket counts.
    assert_eq!(rig.s.state["activation"], "active");
    assert_eq!(message(&mut rig)?, "ok reference=1\n");
    assert!(request(&mut rig.s, b"data on\n")?.starts_with("ok"));
    rig.until(60., |s| s.state["data"] == true)?;
    let cell = rig.modem.cell();
    let first = |key| cell.asked.iter().position(|&k| k == key);
    // The clock, the ticket, the access point, and only then the network.
    let order = [(7, 279), (63, 264), (3, 257), (7, 280), (4, 262), (3, 258)].map(first);
    assert!(order.is_sorted() && order[0].is_some(), "{order:?}");
    // None of these may keep the phone from working.
    let refused = &cell.other.as_ref().unwrap().refused;
    let settings = [3, 7, 10, 15, 18, 61];
    let expected = |key: &Key| matches!(key, (1, 18) | (63, 263)) || settings.contains(&key.0);
    assert!(refused.iter().all(expected), "{refused:?}");
    assert!(!refused.contains(&(3, 258)) && !refused.contains(&(3, 257)));
    Ok(())
}

/// With mobile data on.
fn online() -> Result<Rig> {
    let mut rig = phone()?;
    prepare(&rig)?;
    rig.attached()?;
    assert!(request(&mut rig.s, b"data on\n")?.starts_with("ok"));
    rig.until(60., |s| s.state["data"] == true)?;
    Ok(rig)
}

#[test]
fn another_card_ends_the_session_of_the_first() -> Result<()> {
    let mut rig = online()?;
    rig.modem.cell().identity[8] = 0x10;
    rig.until(60., |s| s.state["data"] == false).map(drop)
}

#[test]
fn a_card_that_cannot_be_read_for_a_while_is_not_another_one() -> Result<()> {
    let mut rig = online()?;
    let before = rig.modem.cell().count((11, 274));
    rig.modem.cell().reject.insert((11, 274));
    rig.run(60.)?;
    assert!(rig.modem.cell().count((11, 274)) > before + 2);
    assert_eq!(rig.s.state["data"], true);
    Ok(())
}

#[test]
fn without_a_ticket_it_sends_no_message() -> Result<()> {
    let mut rig = phone()?;
    rig.modem.phone().no_ticket = true;
    rig.until(10., |s| s.state["activation"] == "no-ticket")?;
    assert!(message(&mut rig)?.starts_with("error: "));
    Ok(())
}

#[test]
fn it_is_told_to_look_for_a_network_again() -> Result<()> {
    // The card was locked during the start, or the network is gone.
    let mut rig = phone()?;
    rig.until(10., |s| s.state["activation"] == "active")?;
    assert_eq!(rig.modem.cell().count((7, 280)), 0);
    assert!(request(&mut rig.s, b"data on\n")?.starts_with("ok"));
    rig.until(60., |s| s.state["data"] == true)?;
    assert_eq!(rig.modem.cell().count((3, 257)), 1);
    // It stays registered, so nothing is repeated.
    prepare(&rig)?;
    assert_eq!(rig.modem.cell().count((7, 280)), 1);
    Ok(())
}

#[test]
fn an_unknown_access_point_is_left_to_the_modem() -> Result<()> {
    let rig = phone()?;
    let mut port = Port::new(rig.s.host.open(&rig.s.board)?)?;
    let extras = &rig.s.board.profile().unwrap().extras;
    let unknown = |_| anyhow::bail!("unknown");
    // The synthetic modem has none of its own.
    let result = crate::prepare::ready(&mut port, extras, || Ok(vec![0; 2050]), unknown);
    assert!(result.unwrap_err().is::<Rejected>());
    assert_eq!(rig.modem.cell().count((3, 257)), 0);
    assert_eq!(rig.modem.cell().count((7, 280)), 1);
    Ok(())
}

#[test]
fn ims_session_sends_defaults_and_accepts_three_proxies() -> Result<()> {
    let mut rig = online()?;
    rig.modem.cell().ims_proxies = vec!["2001:db8::4", "fd00::3", "2001:db8::5"];
    rig.s.ims.supported = true;
    let bearer = rig.s.start_pdn(false)?;
    assert_eq!(
        bearer.peers,
        vec![
            "2001:db8::4".parse::<std::net::Ipv6Addr>()?,
            "fd00::3".parse::<std::net::Ipv6Addr>()?,
        ]
    );
    let cell = rig.modem.cell();
    assert!(!cell.other.as_ref().unwrap().refused.contains(&(3, 258)));
    Ok(())
}

#[test]
fn lte_pani_reads_serving_cell_and_ignores_unsupported_modem() -> Result<()> {
    let make_cell = |mcc: u16, mnc: u16, band: u16, tac: u32, eci: u32, len: usize| {
        let mut raw = vec![0u8; len];
        raw[2..4].copy_from_slice(&mcc.to_le_bytes());
        raw[4..6].copy_from_slice(&mnc.to_le_bytes());
        raw[6..8].copy_from_slice(&band.to_le_bytes());
        raw[8..12].copy_from_slice(&tac.to_le_bytes());
        raw[12..16].copy_from_slice(&eci.to_le_bytes());
        raw
    };
    let mut rig = online()?;
    assert_eq!(
        rig.s.lte_pani().as_deref(),
        Some("3GPP-E-UTRAN-FDD;utran-cell-id-3gpp=0010712340ABCDEF")
    );

    // Mixed (9, 519): wrong-network cell in tag 50 is skipped for matching tag 16.
    rig.modem.cell().cell_info.insert(
        (9, 263),
        vec![
            field(50, make_cell(1, 8, 2, 0x9999, 0x0999_9999, 24)),
            field(16, make_cell(1, 7, 2, 0x1234, 0x00ab_cdef, 20)),
        ],
    );
    assert_eq!(
        rig.s.lte_pani().as_deref(),
        Some("3GPP-E-UTRAN-FDD;utran-cell-id-3gpp=0010712340ABCDEF")
    );

    // Unmatched (9, 519) falls back to (9, 521) and picks the matching serving cell.
    rig.modem.cell().cell_info.insert(
        (9, 263),
        vec![field(50, make_cell(1, 8, 2, 0x9999, 0x0999_9999, 24))],
    );
    rig.modem.cell().cell_info.insert(
        (9, 265),
        vec![
            field(28, make_cell(1, 8, 41, 0x8888, 0x0888_8888, 24)),
            field(11, make_cell(1, 7, 41, 0x0042, 0x0123_4567, 20)),
        ],
    );
    assert_eq!(
        rig.s.lte_pani().as_deref(),
        Some("3GPP-E-UTRAN-TDD;utran-cell-id-3gpp=0010700421234567")
    );

    // Unmatched in both (9, 519) and (9, 521) omits P-Access-Network-Info.
    rig.modem.cell().cell_info.insert(
        (9, 265),
        vec![field(28, make_cell(1, 8, 41, 0x8888, 0x0888_8888, 24))],
    );
    assert!(rig.s.lte_pani().is_none());

    rig.modem.cell().cell_info.clear();
    rig.modem.cell().reject.insert((9, 263));
    rig.modem.cell().reject.insert((9, 265));
    assert!(rig.s.lte_pani().is_none());
    Ok(())
}

#[test]
fn lte_pani_discards_the_cell_on_registration_loss() -> Result<()> {
    let mut rig = online()?;
    assert!(rig.s.lte_pani().is_some());
    rig.modem
        .cell()
        .registration_before
        .insert((9, 263), ints(&[(1, 0), (2, 10), (5, 10), (12, 0)]));
    let pani = rig.s.lte_pani();
    assert!(!rig.s.radio.lte());
    assert!(pani.is_none());
    Ok(())
}

#[test]
fn lte_pani_discards_the_cell_on_network_change() -> Result<()> {
    let mut rig = online()?;
    // The reply describes 001-07, but the modem has already moved to 001-08.
    let mut update = ints(&[(1, 0), (2, 0), (5, 0), (12, 0)]);
    update.push(field(10, [1, 0, 8, 0, 0, 0, 0, 0, 3, 0, 0, 0]));
    rig.modem
        .cell()
        .registration_before
        .insert((9, 263), update);
    let pani = rig.s.lte_pani();
    assert!(rig.s.radio.lte());
    assert!(pani.is_none());
    assert_eq!(rig.modem.cell().count((9, 265)), 0);
    Ok(())
}
