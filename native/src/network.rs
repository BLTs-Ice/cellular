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
use std::{collections::BTreeSet, fs, net::Ipv4Addr, path::Path};

const DNS: &str = "/run/cellular/pdp-dns.json";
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
fn ipv4(record: &[u8]) -> Option<Ipv4Addr> {
    if record.len() != 24 || record[..4] != [1, 0, 0, 0] {
        return None;
    }
    let ip = Ipv4Addr::from(<[u8; 4]>::try_from(&record[4..8]).ok()?);
    usable(ip).then_some(ip)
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
    (0..n)
        .map(|i| ipv4(&pco[360 + i * 24..384 + i * 24]))
        .collect()
}
pub fn activation(f: &Frame, apn: &Apn) -> Option<Value> {
    if f.key != (3, 769) || !f.instance() || !apn.matches(f.get(6)) || f.num(4) != Some(0) {
        return None;
    }
    let cid = f.num(2).filter(|&v| v != u32::MAX)?;
    let ip = ipv4(f.get(5))?;
    Some(
        json!({"if_id":0,"cid":cid,"addresses":[{"family":4,"address":ip.to_string(),"prefix":32}],
      "dns":servers(f).unwrap_or_default().iter().map(ToString::to_string).collect::<Vec<_>>(),"gateway":null}),
    )
}
fn addr(v: &Value) -> Result<String> {
    let ip = v.as_str().context("missing IP")?.parse::<Ipv4Addr>()?;
    ensure!(usable(ip), "invalid IP");
    Ok(ip.to_string())
}
fn config(v: &Value) -> Result<(String, Vec<String>)> {
    let a = &v["addresses"][0];
    ensure!(
        v["if_id"] == 0
            && v["addresses"]
                .as_array()
                .is_some_and(|list| list.len() == 1)
            && a["family"] == 4
            && a["prefix"] == 32
            && v["gateway"].is_null(),
        "invalid PDP configuration"
    );
    let dns = v["dns"].as_array().context("invalid DNS data")?;
    ensure!(dns.len() <= 2, "invalid DNS count");
    Ok((
        addr(&a["address"])?,
        dns.iter().map(addr).collect::<Result<_>>()?,
    ))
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
fn configure_link(dev: &str, ip: &str) -> Result<()> {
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

fn dns_routes(dev: &str, servers: &[String]) -> Result<()> {
    let installed = list(&[
        "ip", "-j", "-4", "route", "show", "dev", dev, "proto", "211",
    ])?;
    for server in servers {
        let prefix = format!("{server}/32");
        let routes = list(&["ip", "-j", "-4", "route", "show", "exact", &prefix])?;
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
        let ip = r["dst"].as_str().unwrap_or("").trim_end_matches("/32");
        if ip.parse::<Ipv4Addr>().is_ok() && !servers.iter().any(|s| s == ip) {
            run(
                &[
                    "ip",
                    "-4",
                    "route",
                    "del",
                    &format!("{ip}/32"),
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

fn nm_dns(servers: &[String]) -> Result<()> {
    let current: BTreeSet<String> = query(&["nmcli", "-g", "IP4.DNS", "device", "show", "lo"], 15)?
        .replace(',', " ")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let path = Path::new(DNS);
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
        args.extend(["-ipv4.dns", &drop]);
        if wanted.is_empty() {
            args.extend(["-ipv4.dns-options", ONE_BY_ONE]);
        }
    }
    if !add.is_empty() {
        args.extend(["+ipv4.dns", &add]);
        args.extend(["+ipv4.dns-options", ONE_BY_ONE]);
        if current == owned {
            args.extend(["ipv4.dns-priority", "700"]);
        }
    }
    if args.len() > 4 {
        run(&args, 15)?;
    }
    write_json(path, &json!(&(&owned & &wanted) | &new), 0o600)
}

pub fn configure(record: &Value) -> Result<()> {
    let (local, servers) = config(record)?;
    let dev = interface()?;
    configure_link(&dev, &local)?;
    if !servers.is_empty() && run(&["resolvectl", "status", &dev], 5).is_ok() {
        let mut args = vec!["resolvectl", "dns", &dev];
        args.extend(servers.iter().map(String::as_str));
        run(&args, 15)?;
        run(&["resolvectl", "default-route", &dev, "yes"], 15)?;
    } else if !servers.is_empty() || Path::new(DNS).exists() {
        dns_routes(&dev, &servers)?;
        nm_dns(&servers)?;
    }
    Ok(())
}
pub fn clear() {
    if Path::new(DNS).exists() && nm_dns(&[]).is_ok() {
        let _ = unlink(DNS);
    }
    if let Ok(dev) = interface() {
        let _ = dns_routes(&dev, &[]);
        for link in list(&["ip", "-j", "-4", "addr", "show", "dev", &dev]).unwrap_or_default() {
            for item in link["addr_info"].as_array().into_iter().flatten() {
                if item["label"] == format!("{dev}:pdp") && item["prefixlen"] == 32 {
                    if let Ok(ip) = addr(&item["local"]) {
                        let _ = run(
                            &[
                                "ip", "-4", "route", "del", "default", "dev", &dev, "src", &ip,
                            ],
                            15,
                        );
                        let _ = run(
                            &["ip", "-4", "addr", "del", &format!("{ip}/32"), "dev", &dev],
                            15,
                        );
                    }
                }
            }
        }
    }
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
    let (local, _) = config(&private_json(Path::new(PDP))?)?;
    let dev = interface()?;
    let mut timeouts = 0;
    for (host, ip, path) in [
        ("one.one.one.one", "1.1.1.1", "/cdn-cgi/trace"),
        ("dns.google", "8.8.8.8", "/resolve?name=example.com&type=A"),
    ] {
        verify_route(&dev, &local, ip)?;
        let result = output(
            &[
                "curl",
                "--disable",
                "--silent",
                "--fail",
                "--ipv4",
                "--noproxy",
                "*",
                "--max-time",
                "4",
                "--interface",
                &format!("if!{dev}"),
                "--resolve",
                &format!("{host}:443:{ip}"),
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
        if result.status.success()
            && fields.len() == 3
            && fields[0] == local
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
            ("10.0.0.1".to_owned(), vec!["10.0.0.1".to_owned()])
        );
        record["if_id"] = json!(1);
        assert!(config(&record).is_err());
        f.fields[4] = field(6, b"ims\0".to_vec());
        assert!(activation(&f, &apn).is_none());
        Ok(())
    }
}
