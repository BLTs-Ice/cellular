#!/usr/bin/env python3
"""Apply the current D211 internet PDP configuration and test the cellular link."""
import argparse
import ipaddress
import json
import os
from pathlib import Path
import shutil
import socket
import struct
import subprocess
import sys
import tempfile


DNS_STATE = Path("/run/cellular/pdp-dns.json")
# CommCenter used this default for D211's internet PDP when the modem reported
# ipv4mtu=0 and the carrier bundle supplied no override.
INTERNET_MTU = 1450


def ipv4(value):
    addr = ipaddress.IPv4Address(value)
    if (addr.is_unspecified or addr.is_loopback or addr.is_multicast or
            addr.is_link_local or addr == ipaddress.IPv4Address("255.255.255.255")):
        raise ValueError("unusable IPv4 address")
    return str(addr)


def configuration(path):
    record = json.loads(path.read_text())
    if record["if_id"] != 0:
        raise ValueError("the internet session must use MUX link 0")
    addresses = record["addresses"]
    if (len(addresses) != 1 or addresses[0]["family"] != 4 or
            addresses[0]["prefix"] != 32 or record.get("gateway") is not None):
        raise ValueError("expected a point-to-point IPv4 /32 bearer configuration")
    return ipv4(addresses[0]["address"]), [ipv4(v) for v in record["dns"]]


def command(*args, timeout=15):
    # Keep addresses and DNS servers inside the local session.
    result = subprocess.run(args, capture_output=True, text=True, timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"{args[0]} {args[1]} failed (exit {result.returncode})")
    return result.stdout


def cellular_interface():
    for link in json.loads(command("ip", "-j", "-d", "link", "show", "type", "wwan")):
        info = link.get("linkinfo", {})
        if info.get("info_data", {}).get("linkid") != 0:
            continue
        dev = link["ifname"]
        for parent in (Path("/sys/class/net") / dev).resolve().parents:
            if (parent / "vendor").is_file() and (parent / "device").is_file():
                if ((parent / "vendor").read_text().strip() == "0x8086" and
                        (parent / "device").read_text().strip() == "0x7480"):
                    return dev
                break
    raise RuntimeError("no MUX 0 network interface found on the XMM7480")


def configure_link(dev, addr):
    label = dev + ":pdp"
    command("ip", "link", "set", "dev", dev, "mtu", str(INTERNET_MTU), "up")
    links = json.loads(command("ip", "-j", "-4", "addr", "show", "dev", dev))
    info = links[0].get("addr_info", []) if links else []
    if not any(v["local"] == addr and v["prefixlen"] == 32 for v in info):
        command("ip", "-4", "addr", "add", addr + "/32", "dev", dev, "label", label)
    for old in info:
        if old.get("label") == label and old["local"] != addr:
            command("ip", "-4", "addr", "del", f'{old["local"]}/{old["prefixlen"]}', "dev", dev)
    defaults = json.loads(command("ip", "-j", "-4", "route", "show", "default"))
    if not any(r.get("dev") == dev and not r.get("gateway") for r in defaults):
        # Leave existing routes in place. Plugging in USB must still permit SSH.
        metric = 700
        while any(r.get("metric", 0) == metric for r in defaults):
            metric += 1
        command("ip", "-4", "route", "add", "default", "dev", dev, "src", addr,
                "metric", str(metric))
    route = json.loads(command("ip", "-j", "-4", "route", "get", "1.1.1.1", "oif", dev))[0]
    if route.get("dev") != dev or route.get("prefsrc") != addr:
        raise RuntimeError("the route on the cellular interface does not match the assigned IPv4")


def route_dns(dev, servers):
    # The kernel removes these device routes when wwan0 goes away. Tag routes
    # created here so a later PDP can retire its predecessor's DNS routes.
    routes = json.loads(command("ip", "-j", "-4", "route", "show", "dev", dev, "proto", "211"))
    configured = {r["dst"].removesuffix("/32"): r for r in routes}
    for server in servers:
        if server in configured:
            continue
        prefix = server + "/32"
        existing = json.loads(command("ip", "-j", "-4", "route", "show", "exact", prefix))
        if any(r.get("dev") == dev and not r.get("gateway") for r in existing):
            continue
        metric = 700
        while any(r.get("metric", 0) == metric for r in existing):
            metric += 1
        command("ip", "-4", "route", "add", prefix, "dev", dev,
                "proto", "211", "metric", str(metric))
    for server, route in configured.items():
        if server not in servers:
            command("ip", "-4", "route", "del", server + "/32", "dev", dev,
                    "proto", "211", "metric", str(route["metric"]))


def configure_nm_dns(servers):
    # NetworkManager does not expose this ARI-managed WWAN device. Publish its
    # DNS through the active loopback profile. 'device modify' is runtime-only.
    current = set(command("nmcli", "-g", "IP4.DNS", "device", "show", "lo")
                  .strip().replace(",", " ").split())
    previous = json.loads(DNS_STATE.read_text()) if DNS_STATE.exists() else []
    owned = set(previous) & current
    wanted = set(servers)
    missing = [server for server in servers if server not in current]
    removed = sorted(owned - wanted)
    changes = []
    if removed:
        changes.extend(("-ipv4.dns", ",".join(removed)))
    if missing:
        changes.extend(("+ipv4.dns", ",".join(missing)))
    if changes:
        # A positive, larger value puts carrier DNS after ordinary Wi-Fi DNS.
        # Preserve the priority of any pre-existing loopback DNS configuration.
        if missing and not current - owned:
            changes.extend(("ipv4.dns-priority", "700"))
        command("nmcli", "device", "modify", "lo", *changes)
    with tempfile.NamedTemporaryFile("w", dir=DNS_STATE.parent, delete=False) as state:
        json.dump(sorted((owned & wanted) | set(missing)), state)
    os.replace(state.name, DNS_STATE)


def configure_dns(dev, servers):
    if not servers:
        return False
    if shutil.which("resolvectl") and subprocess.run(
            ["resolvectl", "status", dev], capture_output=True, timeout=5).returncode == 0:
        command("resolvectl", "dns", dev, *servers)
        command("resolvectl", "default-route", dev, "yes")
        return True
    if shutil.which("nmcli"):
        route_dns(dev, servers)
        configure_nm_dns(servers)
        return True
    return False


def test_carrier_dns(dev, servers):
    ident = os.urandom(2)
    header = ident + struct.pack("!HHHHH", 0x0100, 1, 0, 0, 0)
    question = b"\x07example\x03com\x00" + struct.pack("!HH", 1, 1)
    for server in servers:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, dev.encode() + b"\x00")
            sock.settimeout(3)
            try:
                sock.connect((server, 53))
                sock.send(header + question)
                response = sock.recv(4096)
            except OSError:
                continue
        if len(response) >= 12 and response[:2] == ident:
            flags, _, answers = struct.unpack_from("!HHH", response, 2)
            if flags & 0x8000 and not flags & 0x000f and answers:
                return
    raise RuntimeError("no valid answer from the carrier DNS servers on the cellular interface")


def test_https(dev, addr, timeout=12, classify_timeout=False):
    timed_out = 0
    for host, ip, path in (("one.one.one.one", "1.1.1.1", "/cdn-cgi/trace"),
                           ("dns.google", "8.8.8.8", "/resolve?name=example.com&type=A")):
        if classify_timeout:
            route = json.loads(command("ip", "-j", "-4", "route", "get", ip, "oif", dev))[0]
            if route.get("dev") != dev or route.get("prefsrc") != addr:
                raise RuntimeError("the cellular probe route or source address does not match")
        result = subprocess.run(
            ["curl", "--disable", "--silent", "--fail", "--ipv4", "--noproxy", "*",
             "--max-time", str(timeout), "--interface", "if!" + dev, "--resolve", f"{host}:443:{ip}",
             "-o", "/dev/null", "-w", "%{local_ip} %{http_code} %{size_download}",
             f"https://{host}{path}"], capture_output=True, text=True, timeout=timeout + 3)
        fields = result.stdout.split()
        if (result.returncode == 0 and len(fields) == 3 and fields[0] == addr
                and fields[1] == "200" and float(fields[2]) > 0):
            return
        if result.returncode == 28:
            timed_out += 1
    if classify_timeout and timed_out == 2:
        # Two real, interface-bound attempts timed out on verified routes.
        # Distinguish this from missing routes, TLS and configuration errors
        # if TX descriptors also stop completing on the modem.
        raise SystemExit(75)
    raise RuntimeError("interface-bound HTTPS data test to two servers failed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, default=Path("/run/cellular/pdp.json"))
    parser.add_argument("--check", action="store_true", help="only validate the PDP input")
    parser.add_argument("--probe-link", action="store_true",
                        help="check the existing cellular path without changing routes or DNS")
    parser.add_argument("--configure-only", action="store_true",
                        help="apply the live PDP configuration without probing internet endpoints")
    parser.add_argument("--remove-dns", action="store_true",
                        help="remove runtime carrier DNS when stopping the cellular session")
    args = parser.parse_args()
    if args.remove_dns:
        if DNS_STATE.exists():
            configure_nm_dns([])
            DNS_STATE.unlink(missing_ok=True)
        return
    addr, servers = configuration(args.config)
    if args.check:
        print(f"IPv4 /32, internet MUX 0, {len(servers)} DNS servers")
        return
    if os.geteuid():
        raise RuntimeError("configuring the network interface needs root")
    dev = cellular_interface()
    if args.probe_link:
        test_https(dev, addr, timeout=4, classify_timeout=True)
        return
    configure_link(dev, addr)
    dns_applied = configure_dns(dev, servers)
    if args.configure_only:
        print(f"Configured IPv4 for {dev} MUX 0. DNS configured: {dns_applied}.")
        return
    test_https(dev, addr)
    print(f"Verified HTTPS 200 with TLS and data received over {dev} MUX 0.")
    if dns_applied:
        test_carrier_dns(dev, servers)
        print(f"Carrier DNS query over {dev} succeeded.")
    else:
        print("No per-link DNS was configured.", file=sys.stderr)


if __name__ == "__main__":
    try:
        main()
    except (KeyError, IndexError, TypeError, ValueError):
        sys.exit("No valid internet PDP IPv4 configuration found.")
    except (FileNotFoundError, subprocess.TimeoutExpired):
        sys.exit("The PDP input or a network tool was unavailable or timed out.")
    except (OSError, RuntimeError) as error:
        sys.exit(str(error))
