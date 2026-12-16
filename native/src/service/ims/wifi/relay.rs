//! Two narrow point-to-point relays. Only IKE and NAT-T connected UDP
//! sockets leave the phone namespace. No route or sysctl on the phone changes.
use super::*;
use std::{
    io::{self, Read},
    net::UdpSocket,
    os::unix::fs::OpenOptionsExt,
    sync::{atomic::AtomicU64, Arc},
    thread::{self, JoinHandle},
};

const PORTS: [u16; 2] = [500, 4500];
#[cfg(test)]
mod roundtrip;
fn tun(name: &str) -> Result<File> {
    ensure!(name.len() < libc::IFNAMSIZ, "wifi-tun");
    let file = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open("/dev/net/tun")?;
    // SAFETY: the name is bounded, NUL-padded, and ifr_flags is the member
    // expected by TUNSETIFF. File closes the transient interface on drop.
    unsafe {
        let mut req: libc::ifreq = std::mem::zeroed();
        for (d, v) in req.ifr_name.iter_mut().zip(name.bytes()) {
            *d = v as _;
        }
        req.ifr_ifru.ifru_flags = (libc::IFF_TUN | libc::IFF_NO_PI) as _;
        ensure!(
            libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF, &mut req) == 0,
            "wifi-tun"
        );
    }
    Ok(file)
}

fn frame(peer: Ipv4Addr, port: u16, payload: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        PORTS.contains(&port) && (1..=65507).contains(&payload.len()),
        "wifi-envelope"
    );
    let mut frame = Vec::with_capacity(28 + payload.len());
    frame.extend([0x45, 0]);
    frame.extend(((28 + payload.len()) as u16).to_be_bytes());
    frame.extend([0, 0, 0, 0, 64, 17, 0, 0]);
    frame.extend(peer.octets());
    frame.extend(LOCAL.octets());
    let mut sum = frame
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_be_bytes(*pair) as u32)
        .sum::<u32>();
    while sum > 0xffff {
        sum = (sum >> 16) + (sum & 0xffff);
    }
    frame[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    for n in [port, port, (payload.len() + 8) as u16, 0] {
        frame.extend(n.to_be_bytes());
    }
    frame.extend(payload);
    Ok(frame)
}
fn outgoing(peer: Ipv4Addr, data: &[u8]) -> Option<(usize, &[u8])> {
    if data.len() < 29
        || data[0] != 0x45
        || data[9] != 17
        || data[12..16] != LOCAL.octets()
        || data[16..20] != peer.octets()
    {
        return None;
    }
    let word = |i: usize| u16::from_be_bytes([data[i], data[i + 1]]);
    if word(2) as usize != data.len()
        || word(6) & 0x3fff != 0
        || word(20) != word(22)
        || word(24) as usize != data.len() - 20
    {
        return None;
    }
    Some((PORTS.iter().position(|&p| p == word(22))?, &data[28..]))
}
fn valid_ipv6(pkt: &[u8], local: Ipv6Addr, outgoing: bool) -> bool {
    let start = if outgoing { 8 } else { 24 };
    (40..=if outgoing { 1280 } else { 4096 }).contains(&pkt.len())
        && pkt[0] >> 4 == 6
        && usize::from(u16::from_be_bytes([pkt[4], pkt[5]])) == pkt.len() - 40
        && pkt[start..start + 16] == local.octets()
}
#[derive(Default)]
struct State {
    stop: AtomicBool,
    failed: AtomicBool,
    sent: AtomicU64,
    received: AtomicU64,
}
pub(super) struct Relay {
    state: Arc<State>,
    thread: Option<JoinHandle<()>>,
}
impl Relay {
    fn start(
        fds: [RawFd; 3],
        mut handle: impl FnMut(usize) -> Result<Option<bool>> + Send + 'static,
    ) -> Result<Self> {
        let state = Arc::new(State::default());
        let child = state.clone();
        let thread = thread::Builder::new()
            .name("ims-relay".into())
            .spawn(move || {
                let fds = if fds[2] == -1 { &fds[..2] } else { &fds[..] };
                while !child.stop.load(Ordering::Relaxed) {
                    let Ok(ready) = poll(fds, 0.15) else {
                        break;
                    };
                    for (pos, fd) in fds.iter().enumerate() {
                        if !ready.contains(fd) {
                            continue;
                        }
                        match handle(pos) {
                            Ok(Some(direction)) => {
                                let counter = if direction {
                                    &child.sent
                                } else {
                                    &child.received
                                };
                                counter.fetch_add(1, Ordering::Relaxed);
                            }
                            Ok(None) => {}
                            Err(e)
                                if e.downcast_ref::<io::Error>().is_some_and(|e| {
                                    matches!(
                                        e.kind(),
                                        io::ErrorKind::WouldBlock
                                            | io::ErrorKind::ConnectionRefused
                                            | io::ErrorKind::Interrupted
                                    )
                                }) => {}
                            Err(_) => {
                                child.failed.store(true, Ordering::Relaxed);
                                return;
                            }
                        }
                    }
                }
                if !child.stop.load(Ordering::Relaxed) {
                    child.failed.store(true, Ordering::Relaxed);
                }
            })?;
        Ok(Self {
            state,
            thread: Some(thread),
        })
    }
    pub fn failed(&self) -> bool {
        self.state.failed.load(Ordering::Relaxed)
            || self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
    pub fn issue(&self) -> Option<&'static str> {
        if self.failed() {
            Some("wifi-transport")
        } else if self.state.sent.load(Ordering::Relaxed) == 0 {
            Some("wifi-no-packets")
        } else if self.state.received.load(Ordering::Relaxed) == 0 {
            Some("wifi-no-response")
        } else {
            None
        }
    }
}
impl Drop for Relay {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub(super) fn air(dev: &str, peer: Ipv4Addr) -> Result<Relay> {
    let udp: [UdpSocket; 2] = [dns::bound(dev, peer, 500)?, dns::bound(dev, peer, 4500)?];
    for s in &udp {
        s.set_nonblocking(true)?;
    }
    link::isolate()?;
    let mut tun = tun("d211air")?;
    link::batch(&format!("link set lo up\nlink set d211air mtu 1420 up\naddr add {LOCAL}/32 dev d211air\nroute add {peer}/32 dev d211air src {LOCAL}\n"))?;
    let mut buf = vec![0; 65536];
    Relay::start(
        [tun.as_raw_fd(), udp[0].as_raw_fd(), udp[1].as_raw_fd()],
        move |i| {
            if i == 0 {
                let n = tun.read(&mut buf)?;
                if let Some((k, raw)) = outgoing(peer, &buf[..n]) {
                    ensure!(udp[k].send(raw)? == raw.len(), "wifi-transport");
                    return Ok(Some(true));
                }
            } else {
                let n = udp[i - 1].recv(&mut buf)?;
                if n > 0 {
                    let data = frame(peer, PORTS[i - 1], &buf[..n])?;
                    ensure!(tun.write(&data)? == data.len(), "wifi-transport");
                    return Ok(Some(false));
                }
            }
            Ok(None)
        },
    )
}

pub(super) fn outer(ip: Ipv6Addr) -> Result<File> {
    // XFRM transport policies for IMS must be separate from IKE tunnel
    // policies. Cross the boundary only for the negotiated IPv6 /128.
    link::private_link("d211air")?;
    let outer = tun("d211outer")?;
    link::batch(&format!("link set d211outer mtu 4096 up\nroute add {ip}/128 dev d211outer\nroute add ::/0 dev d211air\n"))?;
    fs::write("/proc/sys/net/ipv6/conf/all/forwarding", "1\n")?;
    Ok(outer)
}

pub(super) fn attach(ip: Ipv6Addr, outer: File, moving: bool) -> Result<Relay> {
    let inner = tun("d211inner")?;
    // While an LTE call is active its /128 proxy and media routes win.
    // Closing this transient TUN rolls back every addition on failure.
    let metric = if moving { " metric 4096" } else { "" };
    link::batch(&format!("link set lo up\nlink set d211inner mtu 1280 up\naddress add {ip}/128 dev d211inner nodad\nroute add ::/0 dev d211inner src {ip} advmss 1000{metric}\n"))?;
    let mut buf = vec![0; 65536];
    let mut ends = [inner, outer];
    Relay::start([ends[0].as_raw_fd(), ends[1].as_raw_fd(), -1], move |i| {
        let n = ends[i].read(&mut buf)?;
        if !valid_ipv6(&buf[..n], ip, i == 0) {
            return Ok(None);
        }
        ensure!(ends[1 - i].write(&buf[..n])? == n, "wifi-transport");
        Ok(Some(i == 0))
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn allows_only_bound_nat_ports_and_negotiated_ip() {
        let peer = Ipv4Addr::new(1, 2, 3, 4);
        let mut packet = frame(peer, 4500, b"raw").unwrap();
        assert!(outgoing(peer, &packet).is_none());
        packet[12..16].copy_from_slice(&LOCAL.octets());
        packet[16..20].copy_from_slice(&peer.octets());
        assert_eq!(outgoing(peer, &packet), Some((1, b"raw".as_slice())));
        for i in [0, 2, 6, 9, 13, 17, 20, 22, 24] {
            let mut bad = packet.clone();
            bad[i] ^= 1;
            assert!(outgoing(peer, &bad).is_none());
        }
        let ip = "2001:db8::1".parse::<Ipv6Addr>().unwrap();
        let mut v6 = [0; 40];
        v6[0] = 0x60;
        v6[8..24].copy_from_slice(&ip.octets());
        assert!(valid_ipv6(&v6, ip, true));
        assert!(!valid_ipv6(&v6, ip, false));
        v6[5] = 1;
        assert!(!valid_ipv6(&v6, ip, true));
    }
}
