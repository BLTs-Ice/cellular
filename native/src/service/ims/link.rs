//! Network namespaces isolate the private WWAN link, IKE and SIP policy.
//! Assign addresses through stdin so process listings never expose them.
use super::*;
use cellular::PACKAGE;
use socket2::{Domain, Socket, Type};
use std::{io, os::unix::fs::MetadataExt, process::Stdio};
pub(super) const DEV: &str = "ims1";
const IP: &str = "/usr/sbin/ip";
pub(super) fn batch(input: &str) -> Result<()> {
    ensure!(input.len() <= 4096, "ip-input");
    let mut p = command(&[IP, "-batch", "-"], 5)
        .stdin(Stdio::piped())
        .spawn()?;
    let result = p
        .stdin
        .take()
        .context("ip-input")?
        .write_all(input.as_bytes());
    let status = p.wait()?;
    ensure!(status.success() && result.is_ok(), "ip-failed");
    Ok(())
}
fn table(args: &[&str]) -> Result<Vec<Value>> {
    Ok(serde_json::from_str(&query(args, 5)?)?)
}
pub(super) fn links() -> Result<Vec<Value>> {
    table(&[IP, "-d", "-j", "link", "show"]).context("read-links")
}
fn addresses(dev: &str) -> Result<Vec<Value>> {
    table(&[IP, "-j", "-6", "addr", "show", "dev", dev]).context("read-ipv6")
}
fn up(l: &Value) -> bool {
    l["flags"]
        .as_array()
        .is_some_and(|v| v.iter().any(|s| s == "UP"))
}
fn mux(l: &Value, n: u32) -> bool {
    l["linkinfo"]["info_kind"] == "wwan" && l["linkinfo"]["info_data"]["linkid"] == n
}
pub(in crate::service) fn check_parent() -> Result<()> {
    let data = links()?;
    ensure!(
        data.iter()
            .filter(|l| mux(l, 0) && l["ifname"] == "wwan0" && up(l))
            .count()
            == 1
            && network::interface()? == "wwan0"
            && Path::new("/sys/class/wwan/wwan0").is_dir(),
        "missing-main-link"
    );
    ensure!(
        !data.iter().any(|l| mux(l, 1) || l["ifname"] == DEV),
        "mux-in-use"
    );
    ensure!(Board::system(PACKAGE.into()).bound(), "unexpected-modem");
    Ok(())
}
fn empty(data: &[Value], extra: Option<&str>) -> bool {
    let (mut lo, mut sit, mut added) = (false, false, false);
    for l in data {
        let kind = l["linkinfo"]["info_kind"].as_str();
        match l["ifname"].as_str() {
            Some("lo") if !lo && kind.is_none() && (!up(l) || extra.is_some()) => lo = true,
            Some("sit0") if !sit && kind == Some("sit") && !up(l) => sit = true,
            Some(n)
                if Some(n) == extra
                    && !added
                    && up(l)
                    && if n == DEV {
                        mux(l, 1)
                    } else {
                        kind == Some("tun")
                    } =>
            {
                added = true
            }
            _ => return false,
        }
    }
    lo && added == extra.is_some()
}
pub(super) fn private_link(name: &str) -> Result<()> {
    ensure!(empty(&links()?, Some(name)), "namespace-busy");
    Ok(())
}
fn namespace() -> Result<u64> {
    Ok(fs::metadata("/proc/thread-self/ns/net")?.ino())
}
pub(super) fn isolate() -> Result<()> {
    let old = namespace()?;
    // SAFETY: only the dedicated worker thread moves. No setns is performed.
    ensure!(
        unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0
            && old != namespace()?
            && namespace()? != fs::metadata("/proc/1/ns/net")?.ino(),
        "namespace-required"
    );
    ensure!(empty(&links()?, None), "namespace-busy");
    Ok(())
}
fn addresses_in<'a>(data: &'a [Value], name: &'a str) -> impl Iterator<Item = &'a Value> {
    data.iter()
        .filter(move |l| l["ifname"] == name)
        .flat_map(|l| l["addr_info"].as_array().into_iter().flatten())
}
fn local(data: &[Value], link: Ipv6Addr) -> Option<Ipv6Addr> {
    addresses_in(data, DEV)
        .filter(|a| {
            a["family"] == "inet6"
                && a["scope"] == "global"
                && !["temporary", "tentative", "deprecated", "dadfailed"]
                    .iter()
                    .any(|k| a[*k] == true)
        })
        .filter_map(|a| a["local"].as_str()?.parse::<Ipv6Addr>().ok())
        .find(|ip| unicast(*ip) && ip.octets()[8..] == link.octets()[8..])
}
fn keep(old: Ipv6Addr, new: Ipv6Addr, data: &[Value]) -> Result<&'static str> {
    if old == new {
        return Ok("same-address");
    }
    ensure!(
        old.octets()[..8] == new.octets()[..8]
            && addresses_in(data, DEV)
                .any(|a| a["local"] == new.to_string() && a["prefixlen"] == 64),
        "handover-prefix"
    );
    Ok("same-prefix")
}

pub(super) struct Mux {
    attached: bool,
}
impl Mux {
    #[cfg(test)]
    pub fn simulated() -> Self {
        Self { attached: true }
    }
    pub fn check(&self, ip: Ipv6Addr) -> Result<()> {
        ensure!(
            self.attached && namespace()? != fs::metadata("/proc/1/ns/net")?.ino(),
            "namespace-required"
        );
        private_link(DEV)?;
        ensure!(
            unicast(ip) && local(&addresses(DEV)?, ip) == Some(ip),
            "handover-address"
        );
        Ok(())
    }
    pub fn detach(&mut self) -> Result<()> {
        if self.attached {
            run(&[IP, "link", "del", "dev", DEV], 5).context("delete-link")?;
            self.attached = false;
        }
        Ok(())
    }
}
impl Drop for Mux {
    fn drop(&mut self) {
        let _ = self.detach();
    }
}
pub(super) struct Existing {
    pub local: Ipv6Addr,
    pub proxy: Ipv6Addr,
    pub media: Option<Ipv6Addr>,
}
impl Existing {
    pub fn resume_over_lte(&self, ip: Ipv6Addr, table: &[Value]) -> Result<&'static str> {
        let mode = keep(self.local, ip, table)?;
        let mut routes = String::new();
        if self.local != ip {
            // The original tunnel goes away after this switch. Keep
            // the socket's old address on the verified on-link prefix.
            routes.push_str(&format!("address add {}/128 dev {DEV} nodad\n", self.local));
        }
        for peer in std::iter::once(self.proxy).chain(self.media) {
            routes.push_str(&format!(
                "route replace {peer}/128 dev {DEV} src {}\n",
                self.local
            ));
        }
        routes.push_str("route del ::/0 dev ims-inner\n");
        batch(&routes).context("handover-route")?;
        Ok(mode)
    }
}
pub(super) fn open(
    bearer: &Bearer,
    existing: Option<Existing>,
) -> Result<(Mux, Ipv6Addr, &'static str)> {
    ensure!(
        namespace()? != fs::metadata("/proc/1/ns/net")?.ino(),
        "namespace-required"
    );
    if let Some(e) = &existing {
        ensure!(
            e.local != e.proxy
                && unicast(e.local)
                && unicast(e.proxy)
                && e.media.is_none_or(unicast),
            "invalid-link-parameters"
        );
        private_link("ims-inner")?;
        ensure!(
            addresses_in(&addresses("ims-inner")?, "ims-inner")
                .any(|a| a["local"] == e.local.to_string() && a["prefixlen"] == 128),
            "handover-address"
        );
    } else {
        ensure!(empty(&links()?, None), "namespace-busy");
    }
    let add = [
        IP,
        "link",
        "add",
        "dev",
        DEV,
        "parentdev",
        "wwan0",
        "type",
        "wwan",
        "linkid",
        "1",
    ];
    // The kernel takes a moment to remove what a worker left behind that
    // was stopped.
    let end = now() + 2.;
    let mut made = run(&add, 5);
    while made.is_err() && now() < end {
        nap(0.1);
        made = run(&add, 5);
    }
    made.context("create-link")?;
    let guard = Mux { attached: true };
    ensure!(
        links()?
            .iter()
            .filter(|v| v["ifname"] == DEV && mux(v, 1))
            .count()
            == 1,
        "invalid-mux"
    );
    let dir = Path::new("/proc/sys/net/ipv6/conf").join(DEV);
    for (name, v) in [
        ("disable_ipv6", "0"),
        ("accept_ra", "2"),
        ("autoconf", "1"),
        ("use_tempaddr", "0"),
        ("addr_gen_mode", "1"),
        ("router_solicitations", "3"),
    ] {
        fs::write(dir.join(name), v)?;
    }
    if existing.is_some() {
        for name in [
            "router_solicitation_delay",
            "accept_dad",
            "accept_ra_defrtr",
        ] {
            fs::write(dir.join(name), "0")?;
        }
    }
    run(&[IP, "link", "set", "dev", DEV, "mtu", "1450", "up"], 5).context("open-mux")?;
    batch(&format!("address add {}/64 dev {DEV} nodad\n", bearer.link)).context("link-local")?;
    let until = now() + if existing.is_some() { 4. } else { 9. };
    let (ip, table) = loop {
        let rows = addresses(DEV)?;
        if let Some(ip) = local(&rows, bearer.link) {
            break (ip, rows);
        }
        if now() >= until {
            let info = table(&[IP, "-s", "-j", "link", "show", "dev", DEV])?;
            let stats = &info.first().context("read-ipv6")?["stats64"];
            ensure!(
                stats["tx"]["packets"].as_u64().unwrap_or(0) > 0,
                "no-ipv6-tx"
            );
            ensure!(
                stats["rx"]["packets"].as_u64().unwrap_or(0) > 0,
                "no-ipv6-rx"
            );
            bail!("no-ipv6-prefix");
        }
        nap(if existing.is_some() { 0.025 } else { 0.15 });
    };
    if let Some(e) = existing {
        let mode = e.resume_over_lte(ip, &table)?;
        Ok((guard, e.local, mode))
    } else {
        batch(
            &bearer
                .peers
                .iter()
                .map(|p| format!("route add {p}/128 dev {DEV} src {ip}\n"))
                .collect::<String>(),
        )
        .context("route-proxies")?;
        Ok((guard, ip, "initial"))
    }
}

pub(super) fn wifi_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() < libc::IFNAMSIZ
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
pub(in crate::service) fn wifi_link() -> Result<(String, Ipv4Addr)> {
    let mut found = None;
    // Use the primary address exactly as the Wi-Fi socket will see it.
    let s = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    for d in fs::read_dir("/sys/class/net")?.flatten() {
        let p = d.path();
        let Some(name) = d.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !wifi_name(&name)
            || !(p.join("phy80211").exists() || p.join("wireless").exists())
            || fs::read_to_string(p.join("operstate"))
                .unwrap_or_default()
                .trim()
                != "up"
        {
            continue;
        }
        // SAFETY: zeroed ifreq with a bounded NUL-terminated interface name.
        // SIOCGIFADDR returns an IPv4 sockaddr_in in the address union.
        let ip = unsafe {
            let mut req: libc::ifreq = std::mem::zeroed();
            for (c, b) in req.ifr_name.iter_mut().zip(name.bytes()) {
                *c = b as _;
            }
            if libc::ioctl(s.as_raw_fd(), libc::SIOCGIFADDR as _, &mut req) != 0 {
                continue;
            }
            let a = req.ifr_ifru.ifru_addr;
            if a.sa_family != libc::AF_INET as libc::sa_family_t {
                continue;
            }
            Ipv4Addr::new(
                a.sa_data[2] as u8,
                a.sa_data[3] as u8,
                a.sa_data[4] as u8,
                a.sa_data[5] as u8,
            )
        };
        if !ip.is_unspecified() && !ip.is_link_local() {
            ensure!(found.is_none(), "wifi-no-link");
            found = Some((name, ip));
        }
    }
    found.context("wifi-no-link")
}
fn parse_wifi_bssid(output: &str) -> Option<String> {
    let line = output.lines().next()?;
    let rest = line.strip_prefix("Connected to ")?;
    let mac = rest.split_ascii_whitespace().next()?;
    bssid(mac)
}
fn bssid(mac: &str) -> Option<String> {
    let mut address = [0u8; 6];
    let mut parts = mac.split(':');
    for byte in &mut address {
        let part = parts.next()?;
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    // A locally administered unicast address is valid. Neither a group
    // address nor an all-zero placeholder identifies an associated AP.
    (parts.next().is_none() && address != [0; 6] && address[0] & 1 == 0)
        .then(|| hex::encode(address))
}
fn associated_bssid(output: &str) -> Option<String> {
    let mut active = output.lines().filter_map(|line| line.strip_prefix("*:"));
    let address = bssid(active.next()?)?;
    active.next().is_none().then_some(address)
}
fn access_info(link: Option<&str>, cached: impl FnOnce() -> Option<String>) -> Option<String> {
    // An explicit disconnection from iw takes precedence over cached state.
    let node = match link {
        Some(text) => parse_wifi_bssid(text),
        None => cached(),
    }?;
    Some(format!("IEEE-802.11;i-wlan-node-id={node}"))
}
pub(super) fn wifi_pani(dev: &str) -> Option<String> {
    let link = query(&["/usr/sbin/iw", "dev", dev, "link"], 2).ok();
    access_info(link.as_deref(), || {
        // NetworkManager is already needed for ePDG discovery. Never
        // trigger a scan, request SSIDs or pick an adjacent network.
        let out = query(
            &[
                "/usr/bin/nmcli",
                "-t",
                "-e",
                "no",
                "-f",
                "IN-USE,BSSID",
                "device",
                "wifi",
                "list",
                "ifname",
                dev,
                "--rescan",
                "no",
            ],
            2,
        )
        .ok()?;
        associated_bssid(&out)
    })
}
pub(super) fn watch() -> Result<Socket> {
    let s = Socket::new(
        Domain::from(libc::AF_NETLINK),
        Type::RAW,
        Some(socket2::Protocol::from(libc::NETLINK_ROUTE)),
    )?;
    // SAFETY: sockaddr_nl is a plain zero-initializable Linux struct.
    unsafe {
        let mut a: libc::sockaddr_nl = std::mem::zeroed();
        a.nl_family = libc::AF_NETLINK as _;
        a.nl_groups = libc::RTMGRP_LINK as u32 | libc::RTMGRP_IPV4_IFADDR as u32;
        if libc::bind(
            s.as_raw_fd(),
            (&a as *const libc::sockaddr_nl).cast(),
            size_of_val(&a) as _,
        ) != 0
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    s.set_nonblocking(true)?;
    Ok(s)
}
pub(super) fn changes(s: &Socket) -> Result<bool> {
    let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
    for i in 0..16 {
        match s.recv(&mut buf) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(i > 0),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_private_ims_mux_can_receive_a_tunnel() {
        let mut data = vec![
            json!({"ifname":"lo","flags":["UP"]}),
            json!({"ifname":DEV,"flags":["UP"],"linkinfo":{"info_kind":"wwan","info_data":{"linkid":1}}}),
        ];
        assert!(empty(&data, Some(DEV)));
        assert!(!empty(&data, Some("ims-inner")));
        data[1]["linkinfo"]["info_data"]["linkid"] = json!(0);
        assert!(!empty(&data, Some(DEV)));
        data[1]["linkinfo"]["info_data"]["linkid"] = json!(1);
        data.push(json!({"ifname":"wwan0","flags":["UP"]}));
        assert!(!empty(&data, Some(DEV)));
    }
    #[test]
    fn require_empty_namespace_and_advertised_prefix() {
        let mut data = vec![
            json!({"ifname":"lo","flags":[]}),
            json!({"ifname":"sit0","flags":[],"linkinfo":{"info_kind":"sit"}}),
        ];
        assert!(empty(&data, None));
        data[1]["flags"] = json!(["UP"]);
        assert!(!empty(&data, None));
        let a: Ipv6Addr = "2001:db8:1::1".parse().unwrap();
        let b: Ipv6Addr = "2001:db8:1::2".parse().unwrap();
        let rows = vec![
            json!({"ifname":DEV,"addr_info":[{"local":b.to_string(),"prefixlen":64,"scope":"global","family":"inet6"}]}),
        ];
        assert_eq!(local(&rows, "fe80::2".parse().unwrap()), Some(b));
        assert!(local(&rows, "fe80::1".parse().unwrap()).is_none());
        assert_eq!(keep(a, b, &rows).unwrap(), "same-prefix");
        assert!(keep(a, b, &[]).is_err());
        assert!(keep("2001:db8:2::1".parse().unwrap(), b, &rows).is_err());
    }
    #[test]
    fn parses_wifi_bssid_for_pani() {
        assert_eq!(
            parse_wifi_bssid("Connected to 02:AB:CD:ef:12:34 (on wld0)\n\tSSID: Test\n").as_deref(),
            Some("02abcdef1234")
        );
        assert!(parse_wifi_bssid("Not connected.\n").is_none());
        assert!(parse_wifi_bssid("Connected to bad:mac (on wld0)\n").is_none());
        for invalid in [
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
            "01:23:45:67:89:ab",
            "02:00:00:00:00",
            "02:00:00:00:00:01:02",
            "02:00:00:00:00:+1",
            "02:00:00:00:00:01;spoof",
        ] {
            assert!(bssid(invalid).is_none(), "{invalid}");
        }
    }
    #[test]
    fn wifi_access_info_uses_the_active_ap_or_omits_the_header() {
        let link = "Connected to 02:AB:CD:ef:12:34 (on wlan0)\n\tSSID: private\n";
        let expected = Some("IEEE-802.11;i-wlan-node-id=02abcdef1234");
        assert_eq!(
            access_info(Some(link), || unreachable!()).as_deref(),
            expected
        );
        assert_eq!(
            access_info(None, || associated_bssid("*:02:AB:CD:ef:12:34\n")).as_deref(),
            expected
        );
        for disconnected in [
            "Not connected.\n",
            "Connected to 00:00:00:00:00:00 (on wlan0)",
        ] {
            assert_eq!(access_info(Some(disconnected), || unreachable!()), None);
        }
        assert_eq!(access_info(None, || None), None);
    }
    #[test]
    fn networkmanager_requires_one_associated_access_point() {
        let other = ":02:00:00:00:00:02\n";
        let used = "*:02:ab:CD:00:00:01\n";
        assert_eq!(
            associated_bssid(&format!("{other}{used}")).as_deref(),
            Some("02abcd000001")
        );
        assert!(associated_bssid(other).is_none());
        assert!(associated_bssid(&used.repeat(2)).is_none());
        assert!(associated_bssid("*:00:00:00:00:00:00\n").is_none());
    }
}
