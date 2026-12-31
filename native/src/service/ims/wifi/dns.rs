//! Discover just the carrier ePDG via the active Wi-Fi connection. Never
//! resolve it through default DNS, which can belong to a different bearer.
use super::*;
use socket2::{Domain, Socket, Type};
use std::net::UdpSocket;
use std::time::Duration;

pub(super) fn bound(dev: &str, dest: Ipv4Addr, port: u16) -> Result<UdpSocket> {
    ensure!(matches!(port, 500 | 4500 | 53), "wifi-destination");
    let s = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    s.bind_device(Some(dev.as_bytes()))?;
    s.set_write_timeout(Some(Duration::from_secs(3)))?;
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    let udp = UdpSocket::from(s);
    udp.connect((dest, port))?;
    Ok(udp)
}

pub(super) fn global(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a >= 224
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || (a == 100 && (64..=127).contains(&b))
        || (a == 198 && matches!(b, 18 | 19))
        || (a == 192 && b == 0 && c == 0 && !matches!(ip.octets()[3], 9 | 10))
        || (a == 192 && b == 88 && c == 99))
}
fn question(nonce: [u8; 2], gateway: &str) -> Vec<u8> {
    let mut q = nonce.to_vec();
    q.extend([1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for s in gateway.split('.') {
        q.push(s.len() as u8);
        q.extend(s.as_bytes());
    }
    q.extend([0, 0, 1, 0, 1]);
    q
}
fn name_at(data: &[u8], mut off: usize) -> Result<(String, usize)> {
    let mut labels = Vec::new();
    let mut end = None;
    let mut seen = std::collections::BTreeSet::new();
    while seen.len() < 70 && seen.insert(off) {
        let n = *data.get(off).context("wifi-dns-format")? as usize;
        off += 1;
        if n == 0 {
            return Ok((labels.join(".").to_ascii_lowercase(), end.unwrap_or(off)));
        }
        if n & 192 == 192 {
            end.get_or_insert(off + 1);
            off = ((n & 63) << 8) | usize::from(*data.get(off).context("wifi-dns-format")?);
            continue;
        }
        ensure!(n <= 63, "wifi-dns-format");
        let label = data.get(off..off + n).context("wifi-dns-format")?;
        ensure!(
            label
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "wifi-dns-format"
        );
        labels.push(std::str::from_utf8(label)?);
        off += n;
    }
    bail!("wifi-dns-format")
}
fn answers(data: &[u8], nonce: [u8; 2], gateway: &str) -> Result<Vec<Ipv4Addr>> {
    let word = |at: usize| -> Result<u16> {
        Ok(u16::from_be_bytes(
            data.get(at..at + 2)
                .context("wifi-dns-format")?
                .try_into()?,
        ))
    };
    let (question, mut i) = name_at(data, 12)?;
    let n = word(6)?;
    ensure!(
        data[..2] == nonce
            && word(2)? & 0xfa0f == 0x8000
            && word(4)? == 1
            && n <= 64
            && question == gateway
            && word(i)? == 1
            && word(i + 2)? == 1,
        "wifi-dns-invalid"
    );
    i += 4;
    let mut names = vec![question];
    let mut hosts = Vec::new();
    for _ in 0..n {
        let (name, next) = name_at(data, i)?;
        let (kind, class, len) = (word(next)?, word(next + 2)?, usize::from(word(next + 8)?));
        i = next + 10;
        let raw = data.get(i..i + len).context("wifi-dns-format")?;
        if class == 1 && names.contains(&name) {
            if kind == 5 {
                let (other, end) = name_at(data, i)?;
                ensure!(!other.is_empty() && end == i + len, "wifi-dns-format");
                names.push(other);
            } else if kind == 1 && len == 4 {
                let addr = Ipv4Addr::from(<[u8; 4]>::try_from(raw)?);
                if global(addr) && !hosts.contains(&addr) {
                    hosts.push(addr);
                }
            }
        }
        i += len;
    }
    Ok(hosts)
}
fn resolve(dev: &str, dns: Ipv4Addr, gateway: &str) -> Result<Ipv4Addr> {
    let s = bound(dev, dns, 53)?;
    // Split the existing three-second reply budget across two sends.
    s.set_read_timeout(Some(Duration::from_millis(1500)))?;
    lookup(&s, gateway)
}
fn lookup(s: &UdpSocket, gateway: &str) -> Result<Ipv4Addr> {
    let id = random::<2>()?;
    let packet = question(id, gateway);
    s.send(&packet)?;
    let mut buf = [0; 4096];
    let n = match s.recv(&mut buf) {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            // A newly associated link can lose the first packet. Keep the
            // same connected socket and ID so a late first reply still counts.
            s.send(&packet)?;
            s.recv(&mut buf)?
        }
        other => other?,
    };
    answers(&buf[..n], id, gateway)?
        .first()
        .copied()
        .context("wifi-no-gateway")
}
pub(super) fn gateway(dev: &str, target: &str) -> Result<Ipv4Addr> {
    for s in query(
        &["/usr/bin/nmcli", "-g", "IP4.DNS", "device", "show", dev],
        5,
    )?
    .lines()
    .take(3)
    {
        let Ok(ip) = s.parse::<Ipv4Addr>() else {
            continue;
        };
        if !(ip.is_unspecified() || ip.is_multicast() || ip.is_loopback()) {
            if let Ok(peer) = resolve(dev, ip, target) {
                return Ok(peer);
            }
        }
    }
    bail!("wifi-no-gateway")
}
#[cfg(test)]
mod tests {
    use super::*;
    fn sockets() -> Result<(UdpSocket, UdpSocket)> {
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        client.connect(server.local_addr()?)?;
        server.connect(client.local_addr()?)?;
        client.set_read_timeout(Some(Duration::from_millis(150)))?;
        server.set_read_timeout(Some(Duration::from_secs(2)))?;
        Ok((client, server))
    }

    #[test]
    fn a_lost_first_question_can_still_find_the_gateway() -> Result<()> {
        let (client, server) = sockets()?;
        let target = "epdg.example";
        let peer = std::thread::spawn(move || -> Result<()> {
            let mut first = [0; 512];
            let mut second = [0; 512];
            let n = server.recv(&mut first)?;
            let m = server.recv(&mut second)?;
            assert_eq!(&first[..n], &second[..m]);
            let mut response = second[..m].to_vec();
            response[2] = 0x81;
            response[7] = 1;
            response.extend([192, 12, 0, 1, 0, 1, 0, 0, 0, 1, 0, 4, 1, 2, 3, 4]);
            server.send(&response)?;
            Ok(())
        });
        let result = lookup(&client, target);
        peer.join().unwrap()?;
        assert_eq!(result?, Ipv4Addr::new(1, 2, 3, 4));
        Ok(())
    }

    #[test]
    fn silence_permits_only_one_dns_retransmission() -> Result<()> {
        let (client, server) = sockets()?;
        assert!(lookup(&client, "epdg.example").is_err());
        server.set_nonblocking(true)?;
        let mut buf = [0; 512];
        let mut count = 0;
        while server.recv(&mut buf).is_ok() {
            count += 1;
        }
        assert_eq!(count, 2);
        Ok(())
    }

    #[test]
    fn malformed_answers_do_not_trigger_a_retry() -> Result<()> {
        let (client, server) = sockets()?;
        server.send(&[0])?;
        let error = lookup(&client, "epdg.example").unwrap_err();
        assert_eq!(error.to_string(), "wifi-dns-format");
        server.set_nonblocking(true)?;
        let mut buf = [0; 512];
        server.recv(&mut buf)?;
        assert_eq!(
            server.recv(&mut buf).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        Ok(())
    }
    #[test]
    fn only_matching_public_epdg_records() {
        let nonce = [1, 2];
        let target = "epdg.epc.mnc001.mcc001.pub.3gppnetwork.org";
        let mut answer = question(nonce, target);
        answer[2] = 0x81;
        answer[7] = 2;
        for addr in [[127, 0, 0, 1], [1, 2, 3, 4]] {
            answer.extend([192, 12, 0, 1, 0, 1, 0, 0, 0, 1, 0, 4]);
            answer.extend(addr);
        }
        assert_eq!(
            answers(&answer, nonce, target).unwrap(),
            vec![Ipv4Addr::new(1, 2, 3, 4)]
        );
        for n in 0..answer.len() {
            assert!(answers(&answer[..n], nonce, target).is_err());
        }
        assert!(answers(&answer, [1, 3], target).is_err());
        assert!(answers(&answer, nonce, "epdg.epc.mnc007.mcc001.pub.3gppnetwork.org").is_err());
        answer[12] = 192;
        answer[13] = 12;
        assert!(answers(&answer, nonce, target).is_err());
    }
}
