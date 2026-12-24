//! A TUN device stands in for the modem's data link, and a small router
//! behind it announces an IPv6 prefix as a mobile network does. No modem,
//! SIM or outer network. Run with tools/check-handover.
use super::*;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    sync::{
        atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering::SeqCst},
        Arc,
    },
    thread,
};

const DEV: &str = "testwwan";
const ROUTER: &str = "fe80::ffff";

fn tun() -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/net/tun")?;
    // SAFETY: ifreq is a plain C struct, and all zeroes is a valid value.
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in req.ifr_name.iter_mut().zip(DEV.bytes()) {
        *to = from as _;
    }
    req.ifr_ifru.ifru_flags = (libc::IFF_TUN | libc::IFF_NO_PI) as _;
    // SAFETY: the descriptor is open and the request outlives the call.
    ensure!(
        unsafe { libc::ioctl(f.as_raw_fd(), libc::TUNSETIFF as _, &req) } == 0,
        "TUNSETIFF"
    );
    Ok(f)
}

/// The prefix 2001:db8:0:N::/64, announced as mobile networks do it.
fn advertisement(net: u16) -> Vec<u8> {
    let router: Ipv6Addr = ROUTER.parse().unwrap();
    let mut icmp = vec![134, 0, 0, 0, 64, 0, 0x23, 0x28, 0, 0, 0, 0, 0, 0, 0, 0];
    icmp.extend([3, 4, 64, 0x40]);
    icmp.extend([0xff; 8]);
    icmp.extend([0; 4]);
    icmp.extend(Ipv6Addr::new(0x2001, 0xdb8, 0, net, 0, 0, 0, 0).octets());
    let mut p = vec![0x60, 0, 0, 0, 0, icmp.len() as u8, 58, 255];
    p.extend(router.octets());
    p.extend("ff02::1".parse::<Ipv6Addr>().unwrap().octets());
    let sum = p[8..40]
        .chunks(2)
        .chain(icmp.chunks(2))
        .map(|w| u32::from(u16::from_be_bytes([w[0], w[1]])))
        .sum::<u32>()
        + icmp.len() as u32
        + 58;
    let sum = (sum & 0xffff) + (sum >> 16);
    let sum = !((sum & 0xffff) + (sum >> 16)) as u16;
    icmp[2..4].copy_from_slice(&sum.to_be_bytes());
    p.extend(icmp);
    p
}

struct Network {
    /// Which prefix the network announces. Zero for none.
    prefix: Arc<AtomicU16>,
    asked: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Network {
    fn new() -> Result<Self> {
        let mut dev = tun()?;
        let (prefix, asked, stop) = (
            Arc::new(AtomicU16::new(0)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let (p, a, s) = (prefix.clone(), asked.clone(), stop.clone());
        let thread = thread::spawn(move || {
            let mut b = [0; 2048];
            while !s.load(SeqCst) {
                if poll(&[dev.as_raw_fd()], 0.05).is_ok_and(|v| v.is_empty()) {
                    continue;
                }
                let n = dev.read(&mut b).unwrap_or(0);
                if n > 40 && b[0] >> 4 == 6 && b[6] == 58 && b[40] == 133 {
                    a.fetch_add(1, SeqCst);
                    let net = p.load(SeqCst);
                    if net != 0 {
                        dev.write_all(&advertisement(net)).expect("answer");
                    }
                }
            }
        });
        Ok(Self {
            prefix,
            asked,
            stop,
            thread: Some(thread),
        })
    }
}
impl Drop for Network {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
        let _ = self.thread.take().expect("router").join();
    }
}

/// A network namespace of its own for the calling test and its commands.
fn network(prefix: u16) -> Result<Network> {
    let host = fs::metadata("/proc/1/ns/net")?;
    // SAFETY: only the thread of this test moves. It never goes back.
    ensure!(
        unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0,
        "namespace"
    );
    let own = fs::metadata("/proc/thread-self/ns/net")?;
    ensure!(own.ino() != host.ino(), "namespace");
    run(&["ip", "link", "set", "lo", "up"], 5)?;
    let net = Network::new()?;
    net.prefix.store(prefix, SeqCst);
    Ok(net)
}
/// Every address on the link, and where its default routes come from.
fn state() -> Result<(Vec<String>, Vec<String>)> {
    let mut found = (vec![], vec![]);
    for family in ["-4", "-6"] {
        for link in list(&["ip", "-j", family, "addr", "show", "dev", DEV])? {
            for a in link["addr_info"].as_array().into_iter().flatten() {
                found.0.push(a["local"].as_str().context("address")?.into());
            }
        }
        for r in list(&["ip", "-j", family, "route", "show", "dev", DEV])? {
            if r["dst"] == "default" {
                found.1.push(format!("{family} {}", r["metric"]));
            }
        }
    }
    Ok(found)
}
fn expect(addresses: &[&str], routes: &[&str]) -> Result<()> {
    let (mut a, r) = state()?;
    let mut wanted = addresses.to_vec();
    a.sort();
    wanted.sort();
    assert_eq!(
        (a, r),
        (
            wanted.iter().map(|s| s.to_string()).collect(),
            routes.iter().map(|s| s.to_string()).collect()
        )
    );
    Ok(())
}
const RA: &str = "-6 1024";

#[test]
#[ignore = "Run tools/check-handover in a new unprivileged namespace"]
fn ipv4_ignores_the_prefix_of_a_dual_stack_network() -> Result<()> {
    let net = network(1)?;
    for ip in ["10.0.0.1", "10.0.0.2"] {
        configure_link(DEV, ip)?;
        nap(1.2);
        expect(&[ip], &["-4 700"])?;
        clear_link(DEV);
        expect(&[], &[])?;
    }
    assert_eq!(net.asked.load(SeqCst), 0);
    Ok(())
}

#[test]
#[ignore = "Run tools/check-handover in a new unprivileged namespace"]
fn ipv6_only_from_connect_to_reconnect() -> Result<()> {
    let net = network(1)?;
    // As with a hotspot or a container runtime on the phone.
    fs::write("/proc/sys/net/ipv6/conf/all/forwarding", "1")?;
    let dns = ["2001:db8:ffff::53".to_owned()];
    configure_link_v6(DEV, "fe80::a:1")?;
    dns_routes(DEV, &dns, true)?;
    expect(&["fe80::a:1", "2001:db8:0:1::a:1"], &[RA])?;
    // The service restarts and finds the same session.
    configure_link_v6(DEV, "fe80::a:1")?;
    dns_routes(DEV, &dns, true)?;
    expect(&["fe80::a:1", "2001:db8:0:1::a:1"], &[RA])?;
    assert_eq!(net.asked.load(SeqCst), 1);
    clear_link(DEV);
    expect(&[], &[])?;
    let routes = list(&["ip", "-j", "-6", "route", "show", "dev", DEV])?;
    assert!(routes.is_empty());
    // The next session has another address and another prefix.
    net.prefix.store(2, SeqCst);
    configure_link_v6(DEV, "fe80::b:2")?;
    expect(&["fe80::b:2", "2001:db8:0:2::b:2"], &[RA])?;
    // The same without the cleanup in between.
    net.prefix.store(3, SeqCst);
    configure_link_v6(DEV, "fe80::c:3")?;
    expect(&["fe80::c:3", "2001:db8:0:3::c:3"], &[RA])?;
    // On 3G the modem may report the complete address.
    configure_link_v6(DEV, "2001:db8:0:4::d")?;
    expect(&["2001:db8:0:4::d"], &["-6 700"])
}

#[test]
#[ignore = "Run tools/check-handover in a new unprivileged namespace"]
fn sessions_of_both_families_in_turn() -> Result<()> {
    let _net = network(1)?;
    for _ in 0..2 {
        configure_link(DEV, "10.0.0.1")?;
        expect(&["10.0.0.1"], &["-4 700"])?;
        clear_link(DEV);
        configure_link_v6(DEV, "fe80::a:1")?;
        expect(&["fe80::a:1", "2001:db8:0:1::a:1"], &[RA])?;
        clear_link(DEV);
        expect(&[], &[])?;
    }
    Ok(())
}

#[test]
#[ignore = "Run tools/check-handover in a new unprivileged namespace"]
fn a_network_without_a_prefix_is_an_error_and_can_recover() -> Result<()> {
    let net = network(0)?;
    pace::set(10.);
    assert!(configure_link_v6(DEV, "fe80::a:1").is_err());
    pace::set(1.);
    net.prefix.store(1, SeqCst);
    configure_link_v6(DEV, "fe80::a:1")?;
    expect(&["fe80::a:1", "2001:db8:0:1::a:1"], &[RA])
}
