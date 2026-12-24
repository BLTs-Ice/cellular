//! Configure only the confirmed internet bearer on WWAN MUX 0. Leave USB
//! SSH and Wi-Fi routes alone, and remember which DNS entries we added.
use crate::{
    apn::Apn,
    ari::{word, Frame},
    prepare::PDP,
    sys::*,
};
use anyhow::{ensure, Context, Result};
use cellular::board::PCI;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs,
    net::{Ipv4Addr, Ipv6Addr},
    path::Path,
};

const DNS: &str = "/run/cellular/pdp-dns.json";
const DNS6: &str = "/run/cellular/pdp-dns6.json";
/// The C library asks for the IPv4 and the IPv6 address at once and from one
/// port. Some mobile networks close that port after the first answer. The
/// first lookup of every program then takes five seconds.
const ONE_BY_ONE: &str = "single-request-reopen";
fn usable(a: Ipv4Addr) -> bool {
    !a.is_unspecified()
        && !a.is_loopback()
        && !a.is_multicast()
        && !a.is_link_local()
        && a.octets()[0] < 240
}
fn usable_v6(a: Ipv6Addr) -> bool {
    !a.is_unspecified() && !a.is_loopback() && !a.is_multicast()
}
fn usable_dns_v6(a: Ipv6Addr) -> bool {
    usable_v6(a) && !a.is_unicast_link_local()
}
fn ipv4(record: &[u8]) -> Option<Ipv4Addr> {
    if record.len() != 24 || record[..4] != [1, 0, 0, 0] {
        return None;
    }
    let ip = Ipv4Addr::from(<[u8; 4]>::try_from(&record[4..8]).ok()?);
    usable(ip).then_some(ip)
}
fn ipv4_pdp(record: &[u8]) -> Option<Ipv4Addr> {
    if record.len() != 24 || !matches!(record[..4], [1 | 3, 0, 0, 0]) {
        return None;
    }
    let ip = Ipv4Addr::from(<[u8; 4]>::try_from(&record[4..8]).ok()?);
    usable(ip).then_some(ip)
}
fn ipv6(record: &[u8]) -> Option<Ipv6Addr> {
    let raw = match record {
        r if r.len() == 24 && r[..4] == [2, 0, 0, 0] => &r[4..20],
        r if r.len() == 24 && r[..4] == [3, 0, 0, 0] => &r[8..24],
        _ => return None,
    };
    let ip = Ipv6Addr::from(<[u8; 16]>::try_from(raw).ok()?);
    usable_v6(ip).then_some(ip)
}
fn push_unique<T: PartialEq>(out: &mut Vec<T>, ip: T) {
    if !out.contains(&ip) && out.len() < 2 {
        out.push(ip);
    }
}
fn servers(f: &Frame) -> Option<Vec<Ipv4Addr>> {
    let pco = f.get(22);
    if f.num(21) != Some(1) || pco.len() != 1152 {
        return None;
    }
    let n = word(pco, 356).ok()? as usize;
    if n > 2 {
        return None;
    }
    let mut out = Vec::new();
    // A dual-stack network may name an IPv6 server next to the IPv4 one.
    for ip in (0..n).filter_map(|i| ipv4(&pco[360 + i * 24..384 + i * 24])) {
        push_unique(&mut out, ip);
    }
    Some(out)
}
// Parse structured PCO IPv6 DNS slots first, then raw 3GPP TS 24.008 PCO TLVs at offset 648.
fn servers_v6(f: &Frame) -> Vec<Ipv6Addr> {
    let mut out = Vec::new();
    let pco = f.get(22);
    if f.num(21) != Some(1) || pco.len() != 1152 {
        return out;
    }
    if let Ok(n) = word(pco, 356).map(|v| v as usize) {
        if n <= 2 {
            for i in 0..n {
                if let Some(ip) =
                    ipv6(&pco[360 + i * 24..384 + i * 24]).filter(|&ip| usable_dns_v6(ip))
                {
                    push_unique(&mut out, ip);
                }
            }
        }
    }
    let total = pco[648] as usize;
    let end = (649 + total).min(pco.len());
    let mut pos = 649;
    while pos + 3 <= end {
        let id = u16::from_be_bytes([pco[pos], pco[pos + 1]]);
        let clen = pco[pos + 2] as usize;
        pos += 3;
        if pos + clen > end {
            break;
        }
        if id == 0x0003 && clen == 16 {
            if let Ok(bytes) = <[u8; 16]>::try_from(&pco[pos..pos + 16]) {
                let ip = Ipv6Addr::from(bytes);
                if usable_dns_v6(ip) {
                    push_unique(&mut out, ip);
                }
            }
        }
        pos += clen;
    }
    out
}
pub fn activation(f: &Frame, apn: &Apn) -> Option<Value> {
    if f.key != (3, 769) || !f.instance() || !apn.matches(f.get(6)) || f.num(4) != Some(0) {
        return None;
    }
    let cid = f.num(2).filter(|&v| v != u32::MAX)?;
    if let Some(ip) = ipv4_pdp(f.get(5)) {
        Some(
            json!({"if_id":0,"cid":cid,"addresses":[{"family":4,"address":ip.to_string(),"prefix":32}],
          "dns":servers(f).unwrap_or_default().iter().map(ToString::to_string).collect::<Vec<_>>(),"gateway":null}),
        )
    } else if let Some(ip) = ipv6(f.get(5)) {
        Some(
            json!({"if_id":0,"cid":cid,"addresses":[{"family":6,"address":ip.to_string(),"prefix":64}],
          "dns":servers_v6(f).iter().map(ToString::to_string).collect::<Vec<_>>(),"gateway":null}),
        )
    } else {
        None
    }
}
fn addr(v: &Value) -> Result<String> {
    let ip = v.as_str().context("missing IP")?.parse::<Ipv4Addr>()?;
    ensure!(usable(ip), "invalid IP");
    Ok(ip.to_string())
}
fn addr_v6(v: &Value, dns: bool) -> Result<String> {
    let ip = v.as_str().context("missing IP")?.parse::<Ipv6Addr>()?;
    ensure!(
        if dns {
            usable_dns_v6(ip)
        } else {
            usable_v6(ip)
        },
        "invalid IP"
    );
    Ok(ip.to_string())
}
fn config(v: &Value) -> Result<(u8, String, Vec<String>)> {
    let a = &v["addresses"][0];
    ensure!(
        v["if_id"] == 0
            && v["addresses"]
                .as_array()
                .is_some_and(|list| list.len() == 1)
            && v["gateway"].is_null(),
        "invalid PDP configuration"
    );
    let dns = v["dns"].as_array().context("invalid DNS data")?;
    ensure!(dns.len() <= 2, "invalid DNS count");
    if a["family"] == 4 && a["prefix"] == 32 {
        Ok((
            4,
            addr(&a["address"])?,
            dns.iter().map(addr).collect::<Result<_>>()?,
        ))
    } else if a["family"] == 6 && a["prefix"] == 64 {
        Ok((
            6,
            addr_v6(&a["address"], false)?,
            dns.iter()
                .map(|d| addr_v6(d, true))
                .collect::<Result<_>>()?,
        ))
    } else {
        anyhow::bail!("invalid PDP configuration")
    }
}
fn list(args: &[&str]) -> Result<Vec<Value>> {
    Ok(serde_json::from_str(&query(args, 15)?)?)
}
pub fn interface() -> Result<String> {
    let pci = Path::new(PCI).canonicalize()?;
    for link in list(&["ip", "-j", "-d", "link", "show", "type", "wwan"])? {
        if link["linkinfo"]["info_data"]["linkid"] != 0 {
            continue;
        }
        let name = link["ifname"].as_str().context("missing interface")?;
        if name.contains('/') || name.is_empty() {
            continue;
        }
        let sys = Path::new("/sys/class/net").join(name).canonicalize()?;
        if sys.starts_with(&pci)
            && fs::read_to_string(pci.join("vendor"))?.trim() == "0x8086"
            && fs::read_to_string(pci.join("device"))?.trim() == "0x7480"
        {
            return Ok(name.to_owned());
        }
    }
    anyhow::bail!("XMM7480 MUX 0 missing")
}

fn metric(routes: &[Value]) -> String {
    let mut n = 700;
    while routes.iter().any(|v| v["metric"] == n) {
        n += 1;
    }
    n.to_string()
}
fn verify_route(dev: &str, local: &str, remote: &str) -> Result<()> {
    let routes = list(&["ip", "-j", "-4", "route", "get", remote, "oif", dev])?;
    ensure!(
        routes
            .first()
            .is_some_and(|r| r["dev"] == dev && r["prefsrc"] == local),
        "PDP route mismatch"
    );
    Ok(())
}
fn global_v6_addrs(dev: &str) -> Result<Vec<Ipv6Addr>> {
    let links = list(&["ip", "-j", "-6", "addr", "show", "dev", dev])?;
    let info = links
        .first()
        .and_then(|v| v["addr_info"].as_array())
        .map_or(&[][..], Vec::as_slice);
    Ok(info
        .iter()
        .filter(|v| {
            v["scope"] == "global"
                && !["temporary", "tentative", "deprecated", "dadfailed"]
                    .iter()
                    .any(|k| v[*k] == true)
        })
        .filter_map(|v| v["local"].as_str()?.parse::<Ipv6Addr>().ok())
        .filter(|&ip| usable_dns_v6(ip))
        .collect())
}
fn stale_v6_addrs(info: &[Value], ip: &str) -> Result<Vec<String>> {
    let target: Ipv6Addr = ip.parse()?;
    let has_ip = info
        .iter()
        .any(|v| v["local"] == ip && v["prefixlen"] == 64);
    let mut out = Vec::new();
    for old in info {
        if old["local"] == ip && old["prefixlen"] == 64 {
            continue;
        }
        let scope = old["scope"].as_str();
        if !has_ip
            || scope == Some("link")
            || (!target.is_unicast_link_local() && scope == Some("global"))
        {
            out.push(format!(
                "{}/{}",
                addr_v6(&old["local"], false)?,
                old["prefixlen"]
            ));
        }
    }
    Ok(out)
}
fn verify_route_v6(dev: &str, remote: &str) -> Result<()> {
    let routes = list(&["ip", "-j", "-6", "route", "get", remote, "oif", dev])?;
    ensure!(
        routes.first().is_some_and(|r| r["dev"] == dev),
        "PDP route mismatch"
    );
    Ok(())
}
fn configure_link_v6(dev: &str, ip: &str) -> Result<()> {
    let links = list(&["ip", "-j", "-6", "addr", "show", "dev", dev])?;
    let info = links
        .first()
        .and_then(|v| v["addr_info"].as_array())
        .map_or(&[][..], Vec::as_slice);
    let has_ip = info
        .iter()
        .any(|v| v["local"] == ip && v["prefixlen"] == 64);
    let dir = Path::new("/proc/sys/net/ipv6/conf").join(dev);
    if !has_ip || global_v6_addrs(dev)?.is_empty() {
        fs::write(dir.join("disable_ipv6"), "1")?;
    }
    for (name, v) in [
        ("accept_ra", "2"),
        ("autoconf", "1"),
        ("use_tempaddr", "0"),
        ("addr_gen_mode", "1"),
        ("router_solicitations", "3"),
        ("disable_ipv6", "0"),
    ] {
        fs::write(dir.join(name), v)?;
    }
    run(&["ip", "link", "set", "dev", dev, "mtu", "1450", "up"], 15)?;
    let links = list(&["ip", "-j", "-6", "addr", "show", "dev", dev])?;
    let info = links
        .first()
        .and_then(|v| v["addr_info"].as_array())
        .map_or(&[][..], Vec::as_slice);
    if !info
        .iter()
        .any(|v| v["local"] == ip && v["prefixlen"] == 64)
    {
        run(
            &[
                "ip",
                "-6",
                "addr",
                "add",
                &format!("{ip}/64"),
                "dev",
                dev,
                "nodad",
            ],
            15,
        )?;
    }
    for old in stale_v6_addrs(info, ip)? {
        run(&["ip", "-6", "addr", "del", &old, "dev", dev], 15)?;
    }
    let end = now() + 6.0;
    while global_v6_addrs(dev)?.is_empty() && now() < end {
        nap(0.3);
    }
    ensure!(
        !global_v6_addrs(dev)?.is_empty(),
        "missing global IPv6 address"
    );
    let routes = list(&["ip", "-j", "-6", "route", "show", "default"])?;
    if !routes.iter().any(|r| r["dev"] == dev) {
        run(
            &[
                "ip",
                "-6",
                "route",
                "add",
                "default",
                "dev",
                dev,
                "metric",
                &metric(&routes),
            ],
            15,
        )?;
    }
    verify_route_v6(dev, "2606:4700:4700::1111")
}
fn configure_link(dev: &str, ip: &str) -> Result<()> {
    // A dual-stack network announces an IPv6 prefix here as well. The kernel
    // would take it and send IPv6 traffic this way even while Wi-Fi is on.
    let v6 = Path::new("/proc/sys/net/ipv6/conf")
        .join(dev)
        .join("disable_ipv6");
    if v6.exists() {
        fs::write(v6, "1")?;
    }
    run(&["ip", "link", "set", "dev", dev, "mtu", "1450", "up"], 15)?;
    let links = list(&["ip", "-j", "-4", "addr", "show", "dev", dev])?;
    let info = links
        .first()
        .and_then(|v| v["addr_info"].as_array())
        .map_or(&[][..], Vec::as_slice);
    let label = format!("{dev}:pdp");
    if !info
        .iter()
        .any(|v| v["local"] == ip && v["prefixlen"] == 32)
    {
        run(
            &[
                "ip",
                "-4",
                "addr",
                "add",
                &format!("{ip}/32"),
                "dev",
                dev,
                "label",
                &label,
            ],
            15,
        )?;
    }
    for old in info {
        if old["label"] == label && old["local"] != ip {
            run(
                &[
                    "ip",
                    "-4",
                    "addr",
                    "del",
                    &format!("{}/{}", addr(&old["local"])?, old["prefixlen"]),
                    "dev",
                    dev,
                ],
                15,
            )?;
        }
    }
    let routes = list(&["ip", "-j", "-4", "route", "show", "default"])?;
    if !routes
        .iter()
        .any(|r| r["dev"] == dev && r["gateway"].is_null())
    {
        run(
            &[
                "ip",
                "-4",
                "route",
                "add",
                "default",
                "dev",
                dev,
                "src",
                ip,
                "metric",
                &metric(&routes),
            ],
            15,
        )?;
    }
    verify_route(dev, ip, "1.1.1.1")
}

fn dns_routes(dev: &str, servers: &[String], v6: bool) -> Result<()> {
    let flag = if v6 { "-6" } else { "-4" };
    let cidr = if v6 { 128 } else { 32 };
    let suffix = format!("/{cidr}");
    let installed = list(&[
        "ip", "-j", flag, "route", "show", "dev", dev, "proto", "211",
    ])?;
    for server in servers {
        let prefix = format!("{server}{suffix}");
        let routes = list(&["ip", "-j", flag, "route", "show", "exact", &prefix])?;
        if !routes
            .iter()
            .any(|r| r["dev"] == dev && r["gateway"].is_null())
        {
            run(
                &[
                    "ip",
                    flag,
                    "route",
                    "add",
                    &prefix,
                    "dev",
                    dev,
                    "proto",
                    "211",
                    "metric",
                    &metric(&routes),
                ],
                15,
            )?;
        }
    }
    for r in installed {
        let ip = r["dst"].as_str().unwrap_or("").trim_end_matches(&suffix);
        let is_ip = if v6 {
            ip.parse::<Ipv6Addr>().is_ok()
        } else {
            ip.parse::<Ipv4Addr>().is_ok()
        };
        if is_ip && !servers.iter().any(|s| s == ip) {
            run(
                &[
                    "ip",
                    flag,
                    "route",
                    "del",
                    &format!("{ip}{suffix}"),
                    "dev",
                    dev,
                    "proto",
                    "211",
                    "metric",
                    &r["metric"].to_string(),
                ],
                15,
            )?;
        }
    }
    Ok(())
}

fn nm_dns(servers: &[String], v6: bool) -> Result<()> {
    let (field, path) = if v6 {
        ("IP6.DNS", Path::new(DNS6))
    } else {
        ("IP4.DNS", Path::new(DNS))
    };
    let set = |sign: &str, name: &str| format!("{sign}ipv{}.{name}", if v6 { 6 } else { 4 });
    let (prop_del, prop_add) = (set("-", "dns"), set("+", "dns"));
    let (opt_del, opt_add) = (set("-", "dns-options"), set("+", "dns-options"));
    let prop_prio = set("", "dns-priority");
    let current: BTreeSet<String> = query(&["nmcli", "-g", field, "device", "show", "lo"], 15)?
        .replace("\\:", ":")
        .replace(['|', ','], " ")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let previous: BTreeSet<String> = if path.exists() {
        serde_json::from_value(private_json(path)?)?
    } else {
        BTreeSet::new()
    };
    let owned = &previous & &current;
    let wanted: BTreeSet<String> = servers.iter().cloned().collect();
    let new = &wanted - &current;
    let removed = &owned - &wanted;
    let join = |s: &BTreeSet<String>| s.iter().cloned().collect::<Vec<_>>().join(",");
    let (add, drop) = (join(&new), join(&removed));
    let mut args = vec!["nmcli", "device", "modify", "lo"];
    if !drop.is_empty() {
        args.extend([prop_del.as_str(), &drop]);
        if wanted.is_empty() {
            args.extend([opt_del.as_str(), ONE_BY_ONE]);
        }
    }
    if !add.is_empty() {
        args.extend([prop_add.as_str(), &add]);
        args.extend([opt_add.as_str(), ONE_BY_ONE]);
        if current == owned {
            args.extend([prop_prio.as_str(), "700"]);
        }
    }
    if args.len() > 4 {
        run(&args, 15)?;
    }
    write_json(path, &json!(&(&owned & &wanted) | &new), 0o600)
}

pub fn configure(record: &Value) -> Result<()> {
    let (family, local, servers) = config(record)?;
    let dev = interface()?;
    let v6 = family == 6;
    if v6 {
        configure_link_v6(&dev, &local)?;
    } else {
        configure_link(&dev, &local)?;
    }
    if !servers.is_empty() && run(&["resolvectl", "status", &dev], 5).is_ok() {
        let mut args = vec!["resolvectl", "dns", &dev];
        args.extend(servers.iter().map(String::as_str));
        run(&args, 15)?;
        run(&["resolvectl", "default-route", &dev, "yes"], 15)?;
    } else if !servers.is_empty() || Path::new(if v6 { DNS6 } else { DNS }).exists() {
        dns_routes(&dev, &servers, v6)?;
        nm_dns(&servers, v6)?;
    }
    Ok(())
}
pub fn clear() {
    for (path, v6) in [(DNS, false), (DNS6, true)] {
        if Path::new(path).exists() && nm_dns(&[], v6).is_ok() {
            let _ = unlink(path);
        }
    }
    if let Ok(dev) = interface() {
        clear_link(&dev);
    }
}
fn clear_link(dev: &str) {
    let _ = dns_routes(dev, &[], false);
    let _ = dns_routes(dev, &[], true);
    for link in list(&["ip", "-j", "-4", "addr", "show", "dev", dev]).unwrap_or_default() {
        for item in link["addr_info"].as_array().into_iter().flatten() {
            if item["label"] == format!("{dev}:pdp") && item["prefixlen"] == 32 {
                if let Ok(ip) = addr(&item["local"]) {
                    let _ = run(
                        &[
                            "ip", "-4", "route", "del", "default", "dev", dev, "src", &ip,
                        ],
                        15,
                    );
                    let _ = run(
                        &["ip", "-4", "addr", "del", &format!("{ip}/32"), "dev", dev],
                        15,
                    );
                }
            }
        }
    }
    let _ = run(&["ip", "-6", "addr", "flush", "dev", dev], 15);
    let _ = run(&["ip", "-6", "route", "flush", "dev", dev], 15);
}

/// Before the driver goes away.
pub fn down() {
    if let Ok(dev) = interface() {
        let _ = run(&["ip", "link", "set", "dev", &dev, "down"], 15);
    }
}

// Called by a separate, bounded process. Distinguish a pair of actual
// timeouts from TLS, source selection and configuration failures.
pub fn probe() -> Result<u8> {
    let (family, local, _) = config(&private_json(Path::new(PDP))?)?;
    let dev = interface()?;
    let mut timeouts = 0;
    let v6 = family == 6;
    let targets = if v6 {
        [
            ("one.one.one.one", "2606:4700:4700::1111", "/cdn-cgi/trace"),
            (
                "dns.google",
                "2001:4860:4860::8888",
                "/resolve?name=example.com&type=A",
            ),
        ]
    } else {
        [
            ("one.one.one.one", "1.1.1.1", "/cdn-cgi/trace"),
            ("dns.google", "8.8.8.8", "/resolve?name=example.com&type=A"),
        ]
    };
    let ip_flag = if v6 { "--ipv6" } else { "--ipv4" };
    for (host, ip, path) in targets {
        if v6 {
            verify_route_v6(&dev, ip)?;
        } else {
            verify_route(&dev, &local, ip)?;
        }
        let resolve_arg = if v6 {
            format!("{host}:443:[{ip}]")
        } else {
            format!("{host}:443:{ip}")
        };
        let result = output(
            &[
                "curl",
                "--disable",
                "--silent",
                "--fail",
                ip_flag,
                "--noproxy",
                "*",
                "--max-time",
                "4",
                "--interface",
                &format!("if!{dev}"),
                "--resolve",
                &resolve_arg,
                "-o",
                "/dev/null",
                "-w",
                "%{local_ip} %{http_code} %{size_download}",
                &format!("https://{host}{path}"),
            ],
            7,
        )?;
        let text = String::from_utf8_lossy(&result.stdout);
        let fields: Vec<_> = text.split_whitespace().collect();
        let src_ok = if v6 {
            fields
                .first()
                .and_then(|s| s.parse::<Ipv6Addr>().ok())
                .is_some_and(|ip| global_v6_addrs(&dev).is_ok_and(|addrs| addrs.contains(&ip)))
        } else {
            fields.first().is_some_and(|&s| s == local)
        };
        if result.status.success()
            && fields.len() == 3
            && src_ok
            && fields[1] == "200"
            && fields[2].parse::<f64>().is_ok_and(|n| n > 0.0)
        {
            return Ok(0);
        }
        if result.status.code() == Some(28) {
            timeouts += 1;
        }
    }
    Ok(if timeouts == 2 { 75 } else { 1 })
}

#[cfg(test)]
mod bearer;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ari::{field, int};
    #[test]
    fn primary_internet_only() -> Result<()> {
        let mut v = vec![0u8; 24];
        v[0] = 1;
        v[4..8].copy_from_slice(&[10, 0, 0, 1]);
        let mut pco = vec![0; 1152];
        pco[356] = 1;
        pco[360..384].copy_from_slice(&v);
        let mut f = Frame {
            key: (3, 769),
            seq: 0,
            trx: 0,
            fields: vec![
                int(1, 0),
                int(2, 9),
                int(4, 0),
                field(5, v),
                field(6, b"Internet\0".to_vec()),
                int(21, 1),
                field(22, pco),
            ],
        };
        let apn = Apn::parse("internet")?;
        let mut record = activation(&f, &apn).unwrap();
        let alt = Apn::parse("example.data")?;
        assert!(activation(&f, &alt).is_none());
        f.fields[4] = field(6, b"example.data\0".to_vec());
        assert!(activation(&f, &alt).is_some());
        assert!(activation(&f, &apn).is_none());
        assert_eq!(
            config(&record)?,
            (4, "10.0.0.1".to_owned(), vec!["10.0.0.1".to_owned()])
        );
        record["if_id"] = json!(1);
        assert!(config(&record).is_err());
        f.fields[4] = field(6, b"ims\0".to_vec());
        assert!(activation(&f, &apn).is_none());
        Ok(())
    }

    #[test]
    fn dual_stack_umts_activation() -> Result<()> {
        let tag5 = [
            0x03, 0x00, 0x00, 0x00, 0x0a, 0x80, 0x95, 0x8b, 0x2a, 0x01, 0xcb, 0x01, 0x10, 0x78,
            0x39, 0xc0, 0x00, 0x00, 0x00, 0x67, 0x12, 0x2c, 0x0f, 0x01,
        ];
        let mut dns = [0u8; 24];
        dns[0] = 1;
        dns[4..8].copy_from_slice(&[192, 168, 10, 110]);
        let mut pco = vec![0u8; 1152];
        pco[356] = 2;
        pco[360..384].copy_from_slice(&dns);
        pco[384..408].copy_from_slice(&dns);
        let mut f = Frame {
            key: (3, 769),
            seq: 0,
            trx: 0,
            fields: vec![
                int(1, 0),
                int(2, 32),
                int(4, 0),
                field(5, tag5),
                field(6, b"orange\0".to_vec()),
                int(21, 1),
                field(22, pco),
            ],
        };
        let apn = Apn::parse("orange")?;
        let record = activation(&f, &apn).unwrap();
        assert_eq!(
            config(&record)?,
            (
                4,
                "10.128.149.139".to_owned(),
                vec!["192.168.10.110".to_owned()],
            )
        );
        // An IPv6 server in the first place does not hide the IPv4 one.
        let pco = &mut f.fields.last_mut().unwrap().data;
        pco[360..384].fill(0);
        pco[360] = 2;
        pco[364..380].copy_from_slice(&"2001:db8::53".parse::<Ipv6Addr>()?.octets());
        assert_eq!(activation(&f, &apn).unwrap(), record);
        Ok(())
    }

    #[test]
    fn ipv6_only_and_raw_pco_dns() -> Result<()> {
        let mut v = vec![0u8; 24];
        v[0] = 2;
        v[4..20].copy_from_slice(&[
            0xfe, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1d, 0xa6, 0x39,
            0x7a, 0x01,
        ]);
        let mut pco = vec![0u8; 1152];
        let tlv = [
            0x2c, 0x00, 0x03, 0x10, 0xfe, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x03, 0x10, 0x2a, 0x01, 0xcd, 0x00, 0x7f,
            0xff, 0x00, 0x00, 0x01, 0x92, 0x01, 0x68, 0x00, 0x10, 0x01, 0x10, 0x00, 0x10, 0x02,
            0x05, 0xdc,
        ];
        pco[648..648 + tlv.len()].copy_from_slice(&tlv);
        let mut f = Frame {
            key: (3, 769),
            seq: 0,
            trx: 0,
            fields: vec![
                int(1, 0),
                int(2, 0),
                int(4, 0),
                field(5, v),
                field(6, b"orange.mnc001.mcc208.gprs\0".to_vec()),
                int(21, 1),
                field(22, pco),
            ],
        };
        let home = crate::carrier::Subscription::new(b"208010000000000", 2)?.home;
        let db = br#"<apns version="8"><apn mcc="208" mnc="01" apn="orange" type="default,supl"/></apns>"#;
        let apn = Apn::from_database(home, db)?;
        let record = activation(&f, &apn).unwrap();
        assert_eq!(
            config(&record)?,
            (
                6,
                "fe80::1d:a639:7a01".to_owned(),
                vec!["2a01:cd00:7fff:0:192:168:10:110".to_owned()],
            )
        );
        f.fields[4] = field(6, b"orange.mnc002.mcc208.gprs\0".to_vec());
        assert!(activation(&f, &apn).is_none());
        Ok(())
    }

    #[test]
    fn dual_stack_falls_back_to_ipv6_when_ipv4_unspecified() -> Result<()> {
        let tag5 = [
            0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2a, 0x01, 0xcb, 0x01, 0x10, 0x78,
            0x39, 0xc0, 0x00, 0x00, 0x00, 0x67, 0x12, 0x2c, 0x0f, 0x01,
        ];
        let f = Frame {
            key: (3, 769),
            seq: 0,
            trx: 0,
            fields: vec![
                int(1, 0),
                int(2, 1),
                int(4, 0),
                field(5, tag5),
                field(6, b"orange\0".to_vec()),
                int(21, 0),
                field(22, vec![0; 1152]),
            ],
        };
        let apn = Apn::parse("orange")?;
        let record = activation(&f, &apn).unwrap();
        assert_eq!(
            config(&record)?,
            (
                6,
                "2a01:cb01:1078:39c0:0:67:122c:f01".to_owned(),
                Vec::<String>::new(),
            )
        );
        Ok(())
    }

    #[test]
    fn stale_v6_addrs_replaces_old_link_local_and_global() -> Result<()> {
        let info = vec![
            json!({"local": "fe80::1", "prefixlen": 64, "scope": "link"}),
            json!({"local": "2a01:db8::10", "prefixlen": 64, "scope": "global"}),
        ];
        // New link-local bearer removes both old link-local and old global.
        assert_eq!(
            stale_v6_addrs(&info, "fe80::2")?,
            vec!["fe80::1/64", "2a01:db8::10/64"]
        );

        // Same link-local bearer keeps SLAAC global but removes any extra link-local.
        let dup_ll = vec![
            json!({"local": "fe80::1", "prefixlen": 64, "scope": "link"}),
            json!({"local": "fe80::2", "prefixlen": 64, "scope": "link"}),
            json!({"local": "2a01:db8::10", "prefixlen": 64, "scope": "global"}),
        ];
        assert_eq!(stale_v6_addrs(&dup_ll, "fe80::2")?, vec!["fe80::1/64"]);

        // Global target removes stale link-local and stale global.
        let with_target_global = vec![
            json!({"local": "fe80::1", "prefixlen": 64, "scope": "link"}),
            json!({"local": "2a01:db8::10", "prefixlen": 64, "scope": "global"}),
            json!({"local": "2a01:db8::20", "prefixlen": 64, "scope": "global"}),
        ];
        assert_eq!(
            stale_v6_addrs(&with_target_global, "2a01:db8::20")?,
            vec!["fe80::1/64", "2a01:db8::10/64"]
        );
        Ok(())
    }
}
