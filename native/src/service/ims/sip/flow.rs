//! Negotiated protection has two UDP port pairs and a long-lived outbound
//! TCP connection. A short-lived reverse connection can close independently.
//! The network may close the outbound one as well when it has been idle. That
//! does not end the registration (TS 33.203, 7.1), and calls still come in
//! over a reverse connection. The next request opens it again.
use super::*;
use crate::service::power::Attention;
use socket2::{Domain, Socket, TcpKeepalive, Type};
use std::{
    io::{self, Read},
    net::{SocketAddrV6, TcpListener, TcpStream, UdpSocket},
    time::Duration,
};

pub(super) fn bound(ip: Ipv6Addr, port: u16, kind: Type) -> Result<Socket> {
    let s = Socket::new(Domain::IPV6, kind, None)?;
    s.set_only_v6(true)?;
    if kind == Type::STREAM {
        s.set_reuse_address(true)?;
        // The connection ends with the worker, however that ends. One that
        // still waits for the network to confirm its end would keep the
        // namespace, and with it the link that the next worker needs. The
        // connections a listener accepts inherit this.
        s.set_linger(Some(Duration::ZERO))?;
    }
    s.bind(&SocketAddrV6::new(ip, port, 0, 0).into())?;
    s.set_write_timeout(Some(Duration::from_secs(4)))?;
    s.set_read_timeout(Some(Duration::from_secs(4)))?;
    Ok(s)
}
pub(super) fn udp(c: &Client, from: u16, to: u16) -> Result<UdpSocket> {
    let s = bound(c.local, from, Type::DGRAM)?;
    s.connect(&SocketAddrV6::new(c.peer, to, 0, 0).into())?;
    Ok(s.into())
}

#[derive(Default)]
struct Framer(Vec<u8>);
impl Framer {
    fn take(&mut self) -> Result<Option<Vec<u8>>> {
        let skips = self
            .0
            .as_chunks::<2>()
            .0
            .iter()
            .take_while(|&b| b == b"\r\n")
            .count()
            * 2;
        self.0.drain(..skips);
        let Some(end) = message::split(&self.0) else {
            ensure!(self.0.len() <= 16384, "sip-invalid");
            return Ok(None);
        };
        let length = Message::head(&self.0[..end])?.length()? + end + 4;
        ensure!(length <= 65507, "sip-invalid");
        if length > self.0.len() {
            return Ok(None);
        }
        Ok(Some(self.0.drain(..length).collect()))
    }
    fn more(&mut self, bytes: &[u8]) -> Result<()> {
        ensure!(self.0.len() + bytes.len() <= 131072, "sip-invalid");
        self.0.extend_from_slice(bytes);
        Ok(())
    }
}
struct Stream {
    tcp: TcpStream,
    framer: Framer,
}
impl Stream {
    fn new(tcp: TcpStream) -> Self {
        Self {
            tcp,
            framer: Framer::default(),
        }
    }
    /// False: the connection has ended.
    fn read(&mut self, buf: &mut [u8]) -> Result<bool> {
        let n = match self.tcp.read(buf) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::TimedOut
                ) =>
            {
                0
            }
            other => other?,
        };
        self.framer.more(&buf[..n])?;
        Ok(n != 0)
    }
    /// The network has closed it, perhaps while the phone was asleep, and
    /// nobody has noticed yet. A request would get lost.
    fn ended(&self) -> bool {
        poll(&[self.tcp.as_raw_fd()], 0.).is_ok_and(|fds| !fds.is_empty())
            && !matches!(self.tcp.peek(&mut [0]), Ok(1))
    }
}

/// Opens the outbound connection.
type Dial = Box<dyn Fn() -> Result<TcpStream>>;
fn dial(local: Ipv6Addr, port: u16, to: SocketAddrV6) -> Result<TcpStream> {
    let s = bound(local, port, Type::STREAM)?;
    s.connect_timeout(&to.into(), Duration::from_secs(4))?;
    s.set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(Duration::from_secs(75))
            .with_interval(Duration::from_secs(12))
            .with_retries(3),
    )?;
    Ok(s.into())
}
fn failed_with(e: &anyhow::Error, kinds: &[io::ErrorKind]) -> bool {
    e.downcast_ref::<io::Error>()
        .is_some_and(|e| kinds.contains(&e.kind()))
}
/// The keys are for these two ports only, and both ends may still be busy
/// with the last connection between them.
fn dial_again(dial: &Dial) -> Result<TcpStream> {
    let end = now() + 4.;
    loop {
        match dial() {
            Err(e)
                if now() < end
                    && failed_with(
                        &e,
                        &[
                            io::ErrorKind::AddrInUse,
                            io::ErrorKind::AddrNotAvailable,
                            io::ErrorKind::ConnectionRefused,
                            io::ErrorKind::ConnectionReset,
                        ],
                    ) =>
            {
                nap(0.2)
            }
            other => return other,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Datagram,
    Main,
    Reverse(u32),
}
pub(super) struct Flow {
    tcp: bool,
    main: Option<Stream>,
    dial: Option<Dial>,
    hung_up: bool,
    other: Option<Stream>,
    listener: Option<TcpListener>,
    send_udp: UdpSocket,
    recv_udp: UdpSocket,
    remote: SocketAddrV6,
    pub source: Option<Source>,
    pub closures: u32,
    local: Ipv6Addr,
    /// A call may come in while the phone gets ready to sleep.
    attention: Option<Attention>,
}
impl Flow {
    pub fn new(c: &mut Client) -> Result<Self> {
        let (uc, us, pc, ps) = (c.port(2)?, c.port(3)?, c.port(1)?, c.port(0)?);
        ensure!(
            uc != us && ![uc, us, pc, ps].iter().any(|p| matches!(p, 5060 | 5061)),
            "sip-security"
        );
        let send_udp = udp(c, uc, ps)?;
        let recv_udp = udp(c, us, pc)?;
        let (local, to) = (c.local, SocketAddrV6::new(c.peer, ps, 0, 0));
        let dial: Dial = Box::new(move || dial(local, uc, to));
        let main = match dial() {
            Ok(tcp) => Some(Stream::new(tcp)),
            Err(e)
                if failed_with(
                    &e,
                    &[
                        io::ErrorKind::TimedOut,
                        io::ErrorKind::ConnectionRefused,
                        io::ErrorKind::ConnectionReset,
                    ],
                ) =>
            {
                None
            }
            Err(e) => return Err(e),
        };
        c.transport(main.is_some())?;
        Ok(Self {
            tcp: main.is_some(),
            dial: main.is_some().then_some(dial),
            main,
            hung_up: false,
            other: None,
            listener: None,
            send_udp,
            recv_udp,
            remote: SocketAddrV6::new(c.peer, pc, 0, 0),
            source: None,
            closures: 0,
            local: c.local,
            attention: Attention::new(),
        })
    }
    pub fn tcp(&self) -> bool {
        self.tcp
    }
    /// Whether the outbound connection has ended since the last time.
    pub fn hung_up(&mut self) -> bool {
        std::mem::take(&mut self.hung_up)
    }
    /// Uses a connection that is already there, and may open it again.
    #[cfg(test)]
    pub fn over(tcp: TcpStream, again: bool) -> Result<Self> {
        let udp = || UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0));
        let to = tcp.peer_addr()?;
        let dial: Dial = Box::new(move || Ok(TcpStream::connect(to)?));
        Ok(Self {
            tcp: true,
            main: Some(Stream::new(tcp)),
            dial: again.then_some(dial),
            hung_up: false,
            other: None,
            listener: None,
            send_udp: udp()?,
            recv_udp: udp()?,
            remote: SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
            source: None,
            closures: 0,
            local: Ipv6Addr::LOCALHOST,
            attention: Attention::new(),
        })
    }
    pub fn listen(&mut self, c: &Client) -> Result<()> {
        ensure!(self.tcp(), "ims-flow");
        let s = bound(c.local, c.port(3)?, Type::STREAM)?;
        s.listen(3)?;
        s.set_nonblocking(true)?;
        self.listener = Some(s.into());
        Ok(())
    }
    fn accept(&mut self) -> Result<()> {
        let (tcp, addr) = match self.listener.as_ref().unwrap().accept() {
            Ok(pair) => pair,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                return Ok(())
            }
            Err(e) => return Err(e.into()),
        };
        if self.other.is_none() && addr == self.remote.into() {
            tcp.set_write_timeout(Some(Duration::from_secs(3)))?;
            tcp.set_read_timeout(Some(Duration::from_secs(3)))?;
            self.other = Some(Stream::new(tcp));
        }
        Ok(())
    }
    pub fn send(&mut self, data: &[u8]) -> Result<()> {
        self.respond(
            data,
            Some(if self.tcp() {
                Source::Main
            } else {
                Source::Datagram
            }),
        )
    }
    pub fn respond(&mut self, data: &[u8], source: Option<Source>) -> Result<()> {
        match source {
            Some(Source::Main) => {
                self.main.take_if(|main| main.ended());
                if self.main.is_none() {
                    // If that fails, it would fail for the farewell as well.
                    let dial = self.dial.take().context("sip-transport")?;
                    self.main = Some(Stream::new(dial_again(&dial)?));
                    self.dial = Some(dial);
                }
                let main = self.main.as_mut().context("sip-transport")?;
                main.tcp.write_all(data)?;
            }
            Some(Source::Reverse(n)) if n == self.closures => self
                .other
                .as_mut()
                .context("sip-transport")?
                .tcp
                .write_all(data)?,
            Some(Source::Datagram) => {
                ensure!(self.send_udp.send(data)? == data.len(), "sip-transport")
            }
            _ => bail!("sip-transport"),
        }
        Ok(())
    }
    pub fn receive(&mut self, end: f64, wake: Option<RawFd>) -> Result<Option<Vec<u8>>> {
        let mut bytes = [0u8; 65535];
        while now() < end {
            let mut fds = Vec::from_iter(wake);
            for (stream, source) in [
                (&mut self.main, Source::Main),
                (&mut self.other, Source::Reverse(self.closures)),
            ] {
                if let Some(s) = stream {
                    if let Some(msg) = s.framer.take()? {
                        self.source = Some(source);
                        return Ok(Some(msg));
                    }
                    fds.push(s.tcp.as_raw_fd());
                }
            }
            if let Some(l) = &self.listener {
                fds.push(l.as_raw_fd());
            }
            fds.extend([self.send_udp.as_raw_fd(), self.recv_udp.as_raw_fd()]);
            if let Some(attention) = &self.attention {
                for &fd in fds.iter().filter(|&&fd| wake != Some(fd)) {
                    attention.watch(fd);
                }
                attention.done();
            }
            let Some(fd) = poll(&fds, (end - now()).max(0.))?.first().copied() else {
                return Ok(None);
            };
            if wake == Some(fd) {
                return Ok(None);
            }
            if self.listener.as_ref().is_some_and(|s| s.as_raw_fd() == fd) {
                self.accept()?;
                continue;
            }
            if let Some(main) = self.main.as_mut().filter(|s| s.tcp.as_raw_fd() == fd) {
                if main.read(&mut bytes)? {
                    continue;
                }
                ensure!(main.framer.0.is_empty(), "sip-truncated");
                ensure!(self.dial.is_some(), "sip-empty");
                self.main = None;
                self.hung_up = true;
                return Ok(None);
            }
            if let Some(rev) = self.other.as_mut().filter(|s| s.tcp.as_raw_fd() == fd) {
                if rev.read(&mut bytes)? {
                    continue;
                }
                self.other = None;
                self.closures = self.closures.saturating_add(1);
                continue;
            }
            let s = if fd == self.send_udp.as_raw_fd() {
                &self.send_udp
            } else {
                &self.recv_udp
            };
            let n = s.recv(&mut bytes)?;
            if !bytes[..n].iter().all(u8::is_ascii_whitespace) {
                self.source = Some(Source::Datagram);
                return Ok(Some(bytes[..n].to_vec()));
            }
        }
        Ok(None)
    }
    pub fn exchange(&mut self, data: &[u8]) -> Result<(u16, Message)> {
        let req = Message::parse(data)?;
        let end = now() + 8.;
        self.send(data)?;
        while let Some(raw) = self.receive(end, None)? {
            let reply = Message::parse(&raw)?;
            if let Some(code) = reply.matches(&req)?.filter(|&c| c >= 200) {
                return Ok((code, reply));
            }
        }
        ensure!(!self.hung_up(), "sip-empty");
        bail!("sip-no-reply")
    }
    pub fn failure(&self, e: &anyhow::Error) -> String {
        let desc = if timed_out(e) || e.to_string() == "sip-no-reply" {
            esp_status(self.local).unwrap_or("timeout")
        } else if let Some(io) = e.downcast_ref::<io::Error>() {
            match io.raw_os_error() {
                Some(libc::EMSGSIZE) => "size",
                Some(libc::EACCES) => "policy",
                Some(libc::ECONNREFUSED) => "rejected",
                Some(libc::ECONNRESET | libc::EPIPE) => "reset",
                _ => "io",
            }
        } else {
            match e.to_string().as_str() {
                "sip-empty" => "empty",
                "sip-truncated" => "truncated",
                "sip-transport" => "send-failed",
                _ => "bad-reply",
            }
        };
        format!("sip-{}-{desc}", if self.tcp() { "tcp" } else { "udp" })
    }
}
fn esp_status(local: Ipv6Addr) -> Result<&'static str> {
    let mut bad = "";
    let mut bad_esp = false;
    for line in fs::read_to_string("/proc/net/xfrm_stat")?.lines() {
        let mut values = line.split_whitespace();
        let key = values.next().context("counter")?;
        if values.next().context("counter")?.parse::<u64>()? > 0 {
            if key == "XfrmInNoStates" {
                return Ok("no-state");
            }
            if matches!(key, "XfrmInStateProtoError" | "XfrmInStateSeqError") {
                bad_esp = true;
            }
            if key.starts_with("Xfrm") {
                bad = "policy";
            }
        }
    }
    if bad_esp {
        return Ok("bad-esp");
    }
    if !bad.is_empty() {
        return Ok(bad);
    }
    let info = query(&["/usr/sbin/ip", "-s", "xfrm", "state", "list", "nokeys"], 2)?;
    let mut out = false;
    let mut ours = false;
    for line in info.lines() {
        if line.starts_with("src ") {
            ours = line.split_ascii_whitespace().nth(1) == Some(&local.to_string());
        }
        if let Some((s, _)) = line.split_once("(packets)") {
            if s.split_ascii_whitespace()
                .next_back()
                .is_some_and(|v| v.parse::<u64>().unwrap_or(0) > 0)
            {
                if !ours {
                    return Ok("esp-in");
                }
                out = true;
            }
        }
    }
    if !out {
        return Ok("no-esp");
    }
    if fs::read_to_string("/proc/net/snmp6")?
        .lines()
        .any(|l| l.starts_with("Ip6FragCreates ") && l.split_whitespace().nth(1) != Some("0"))
    {
        return Ok("fragmented");
    }
    Ok("sent-only")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    #[test]
    fn compact_tcp_records_and_size_limits() {
        let one = b"NOTIFY s SIP/2.0\r\nl: 3\r\n\r\n123";
        let mut f = Framer::default();
        f.more(b"\r\n").unwrap();
        f.more(&one[..20]).unwrap();
        assert!(f.take().unwrap().is_none());
        f.more(&one[20..]).unwrap();
        f.more(one).unwrap();
        assert_eq!(&f.take().unwrap().unwrap(), one);
        assert_eq!(&f.take().unwrap().unwrap(), one);
        assert!(f.take().unwrap().is_none());
        for bad in [
            b"x\r\nl: 0\r\nl: 0\r\n\r\n".as_slice(),
            b"x\r\n\r\n",
            b"x\r\nl: 65535\r\n\r\n",
        ] {
            assert!(Framer(bad.to_vec()).take().is_err());
        }
        assert!(f.more(&vec![0u8; 131073]).is_err());
    }
    #[test]
    fn nothing_is_left_of_a_connection_that_is_closed() -> Result<()> {
        let any = |s: &Socket| Ok::<_, anyhow::Error>(s.local_addr()?.as_socket_ipv6().unwrap());
        // The peer is told at once, instead of being asked to confirm it.
        let reset = |mut far: TcpStream| {
            far.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
            far.read(&mut [0]).unwrap_err().kind() == io::ErrorKind::ConnectionReset
        };
        let network = TcpListener::bind((Ipv6Addr::LOCALHOST, 0))?;
        let SocketAddr::V6(to) = network.local_addr()? else {
            unreachable!()
        };
        let ours = dial(Ipv6Addr::LOCALHOST, 0, to)?;
        let (far, _) = network.accept()?;
        drop(ours);
        assert!(reset(far));

        let listener = bound(Ipv6Addr::LOCALHOST, 0, Type::STREAM)?;
        listener.listen(1)?;
        let far = TcpStream::connect(any(&listener)?)?;
        drop(listener.accept()?);
        assert!(reset(far));
        Ok(())
    }
}
