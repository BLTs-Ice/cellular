//! Stand-in LTE TUN, real inner relay and persistent TCP and UDP sockets.
//! No modem, outer network, SIM or SIP peer. Run with tools/check-handover.
use super::*;
use std::{
    net::{SocketAddr, TcpListener, TcpStream},
    os::{fd::OwnedFd, unix::net::UnixDatagram},
    time::Duration,
};
const LIMIT: Duration = Duration::from_secs(2);

fn lte(addr: Ipv6Addr) -> Result<File> {
    let fd = tun(link::DEV)?;
    link::batch(&format!(
        "link set {} mtu 1450 up\naddress add {addr}/64 dev {} nodad\n",
        link::DEV,
        link::DEV
    ))?;
    Ok(fd)
}
fn candidate(addr: Ipv6Addr) -> Result<(Relay, File)> {
    let (outside, wire) = UnixDatagram::pair()?;
    outside.set_nonblocking(true)?;
    wire.set_nonblocking(true)?;
    Ok((
        attach(addr, File::from(OwnedFd::from(outside)), true)?,
        File::from(OwnedFd::from(wire)),
    ))
}
fn flow(local: Ipv6Addr, peer: Ipv6Addr, port: u16) -> Result<UdpSocket> {
    let s = UdpSocket::bind((local, port))?;
    s.connect((peer, port + 2))?;
    s.set_read_timeout(Some(LIMIT))?;
    Ok(s)
}
fn exchange(s: &UdpSocket, path: &mut File, label: &[u8]) -> Result<()> {
    let SocketAddr::V6(addr) = s.local_addr()? else {
        bail!("test IPv6")
    };
    ensure!(s.send(label)? == label.len(), "test send");
    let end = now() + 1.;
    let mut b = [0; 1500];
    loop {
        wait(path.as_raw_fd(), end).context("expected route had no packet")?;
        let n = path.read(&mut b)?;
        if n != 48 + label.len() || b[6] != 17 || b[48..n] != *label {
            continue;
        }
        ensure!(
            valid_ipv6(&b[..n], *addr.ip(), true) && b[40..42] == addr.port().to_be_bytes(),
            "test source"
        );
        // Reflect the datagram. The sum of the IPv6 pseudo-header
        // and UDP words is preserved when both endpoints swap.
        for i in 8..24 {
            b.swap(i, i + 16)
        }
        b.swap(40, 42);
        b.swap(41, 43);
        ensure!(path.write(&b[..n])? == n, "test write");
        break;
    }
    let n = s.recv(&mut b).context("test receive")?;
    ensure!(&b[..n] == label, "test reply");
    Ok(())
}

// A separate kernel TCP stack stands in for the proxy. Only bridge the
// interface under test. A cached route to the other path must time out.
struct Peer {
    wire: File,
    listener: TcpListener,
}
impl Peer {
    fn new(local: Ipv6Addr, remote: Ipv6Addr) -> Result<Self> {
        thread::spawn(move || {
            link::isolate()?;
            let wire = tun("testpeer")?;
            link::batch(&format!(
                "link set testpeer mtu 1280 up\naddress add {remote}/128 dev testpeer nodad\nroute add {local}/128 dev testpeer src {remote}\n"
            ))?;
            let listener = TcpListener::bind((remote, 5062))?;
            listener.set_nonblocking(true)?;
            Ok(Self { wire, listener })
        })
        .join()
        .map_err(|_| anyhow::anyhow!("peer setup failed"))?
    }
    fn bridge(&self, path: &File) -> Result<Relay> {
        let mut ends = [path.try_clone()?, self.wire.try_clone()?];
        let mut packet = [0; 4096];
        Relay::start([ends[0].as_raw_fd(), ends[1].as_raw_fd(), -1], move |i| {
            let n = ends[i].read(&mut packet)?;
            if n < 60 || packet[0] >> 4 != 6 || packet[6] != 6 {
                return Ok(None);
            }
            ensure!(ends[1 - i].write(&packet[..n])? == n, "short TCP relay");
            Ok(Some(i == 0))
        })
    }
    fn connect(&self, path: &File, ip: Ipv6Addr) -> Result<(TcpStream, TcpStream)> {
        let _route = self.bridge(path)?;
        let tx = TcpStream::connect_timeout(&self.listener.local_addr()?, LIMIT)?;
        wait(self.listener.as_raw_fd(), now() + LIMIT.as_secs_f64())?;
        let (rx, src) = self.listener.accept()?;
        ensure!(src == tx.local_addr()? && src.ip() == ip, "TCP source");
        for s in [&tx, &rx] {
            s.set_nodelay(true)?;
            s.set_read_timeout(Some(LIMIT))?;
            s.set_write_timeout(Some(LIMIT))?;
        }
        Ok((tx, rx))
    }
}

#[test]
#[ignore = "Run tools/check-handover in a new unprivileged namespace"]
fn continuity() -> Result<()> {
    link::isolate().context("isolate fixture")?;
    link::batch("link set lo up\n").context("loopback")?;
    let ip = "2001:db8:1::a".parse()?;
    let peer = "2001:db8:2::c".parse()?;
    let voice = "2001:db8:3::d".parse()?;
    let dialog = link::Existing {
        local: ip,
        proxy: peer,
        media: Some(voice),
    };
    let mut old = lte(ip).context("LTE fixture")?;
    link::batch(&format!(
        "route add {peer}/128 dev {} src {ip}\nroute add {voice}/128 dev {} src {ip}\n",
        link::DEV,
        link::DEV
    ))?;
    let control = flow(ip, peer, 5060)?;
    let audio = flow(ip, voice, 50004)?;
    let server = Peer::new(ip, peer)?;
    let (mut tx, mut rx) = server.connect(&old, ip)?;
    let mut pair = |path: &mut File, stage: &str| -> Result<()> {
        for (index, s) in [&control, &audio].into_iter().enumerate() {
            exchange(s, path, format!("fixture-{index}-{stage}").as_bytes())
                .with_context(|| format!("{index} at {stage}"))?;
        }
        let route = server.bridge(path)?;
        let mut buf = vec![0; stage.len()];
        tx.write_all(stage.as_bytes())?;
        rx.read_exact(&mut buf)
            .with_context(|| format!("TCP out at {stage}"))?;
        assert_eq!(buf, stage.as_bytes());
        rx.write_all(&buf)?;
        buf.fill(0);
        tx.read_exact(&mut buf)
            .with_context(|| format!("TCP in at {stage}"))?;
        assert_eq!(buf, stage.as_bytes());
        // The socket read can finish before the bridge thread increments
        // its counters after a successful TUN write.
        let deadline = now() + 0.5;
        while let Some(issue) = route.issue() {
            ensure!(!route.failed() && now() < deadline, "{issue} at {stage}");
            nap(0.002);
        }
        eprintln!("{stage}: TCP and both UDP flows passed in both directions");
        Ok(())
    };
    pair(&mut old, "lte")?;
    // The live driver must reject a TUN impersonating a WWAN interface.
    let mut mux = link::Mux::simulated();
    assert!(mux.check(ip).is_err());
    let (pending, _wire) = candidate(ip)?;
    pair(&mut old, "preparing")?;
    drop(pending);
    pair(&mut old, "rollback")?;
    for (n, addr) in [ip, "2001:db8:1::b".parse()?].into_iter().enumerate() {
        let (relay, mut wireless) = candidate(ip)?;
        pair(&mut old, "before-commit")?;
        mux.detach()?;
        drop(old);
        pair(&mut wireless, "on-wifi")?;
        old = lte(addr)?;
        mux = link::Mux::simulated();
        let rows = vec![
            json!({"ifname":link::DEV,"addr_info":[{"local":addr.to_string(),"prefixlen":64}]}),
        ];
        let mode = dialog.resume_over_lte(addr, &rows)?;
        assert_eq!(mode, ["same-address", "same-prefix"][n]);
        drop(relay);
        pair(&mut old, "back-on-lte")?;
    }
    mux.detach()?;
    drop(old);
    assert!(!link::links()?
        .iter()
        .any(|d| d["ifname"] == link::DEV || d["ifname"] == "ims-inner"));
    Ok(())
}
