"""Local IPv6 setup for MUX 1. Runs in a separate, anonymous network namespace."""
from contextlib import contextmanager
import ipaddress
import json
import os
from pathlib import Path
import resource
import socket
import subprocess
import sys
import time

if __name__ == "__main__" and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    __package__ = "d211ims"

from .pdn import Bearer, LL, MUX, PDNError, allowed_host

DEV = "d211ims1"
IP = "/usr/bin/ip"


def ip(*args, step, data=None):
    try:
        p = subprocess.run([IP, *args], input=data, capture_output=True, text=True,
                           timeout=5, env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"})
    except (OSError, subprocess.TimeoutExpired):
        raise PDNError(step) from None
    if p.returncode:
        raise PDNError(step)
    return p.stdout


def links():
    return json.loads(ip("-d", "-j", "link", "show", step="read-links"))


def path_id(link):
    info = link.get("linkinfo", {})
    if info.get("info_kind") != "wwan":
        return None
    return info.get("info_data", {}).get("linkid")


def check_parent():
    data = links()
    main = [i for i in data if path_id(i) == 0 and i.get("ifname") == "wwan0"]
    if len(main) != 1 or "UP" not in main[0].get("flags", []):
        raise PDNError("missing-main-link")
    if any(path_id(i) == MUX or i.get("ifname") == DEV for i in data):
        raise PDNError("mux-in-use")
    if not Path("/sys/class/wwan/wwan0").is_dir():
        raise PDNError("missing-parent")
    if Path("/sys/bus/pci/devices/0000:01:00.0/driver/module").resolve() != Path("/sys/module/iosm"):
        raise PDNError("unexpected-modem")


def local_address(ips, link_local):
    for interface in ips:
        if interface.get("ifname") != DEV:
            continue
        for addr in interface.get("addr_info", []):
            if (addr.get("family") != "inet6" or addr.get("scope") != "global"
                    or any(addr.get(k) for k in ("temporary", "tentative", "deprecated", "dadfailed"))):
                continue
            value = ipaddress.IPv6Address(addr["local"])
            if allowed_host(value) and value.packed[8:] == link_local.packed[8:]:
                return value
    return None


def empty_namespace(devices):
    # The D211 kernel has CONFIG_IPV6_SIT=y, which adds a dormant fallback
    # tunnel in every new namespace. Never allow another interface or an UP link.
    names = set()
    for device in devices:
        name = device.get("ifname")
        if name in names or "UP" in device.get("flags", ()):
            return False
        kind = device.get("linkinfo", {}).get("info_kind")
        if not ((name == "lo" and kind is None) or (name == "sit0" and kind == "sit")):
            return False
        names.add(name)
    return "lo" in names


def check_inner(devices, local):
    """Only the existing private IMS namespace may receive the new WWAN leg."""
    inner = [d for d in devices if d.get("ifname") == "d211inner"]
    rest = [d for d in devices if d.get("ifname") != "d211inner"]
    if (len(inner) != 1 or inner[0].get("linkinfo", {}).get("info_kind") != "tun"
            or "UP" not in inner[0].get("flags", ())
            or not empty_namespace([dict(d, flags=[]) if d.get("ifname") == "lo"
                                    else d for d in rest])):
        raise PDNError("namespace-busy")
    addrs = json.loads(ip("-j", "-6", "addr", "show", "dev", "d211inner", step="read-ipv6"))
    if (len(addrs) != 1 or not any(a.get("local") == str(local) and a.get("prefixlen") == 128
                                  for a in addrs[0].get("addr_info", []))):
        raise PDNError("handover-address")


def keep_address(local, offered, ips):
    # A mobile PDN owns its /64. Some gateways give EPS a new link-local IID.
    # Preserve the exact /128 bound to the live TCP, ESP and RTP sockets only
    # when this PDN actually advertised the old prefix.
    if local == offered:
        return "same-address"
    if (local.packed[:8] == offered.packed[:8] and
            any(a.get("local") == str(offered) and a.get("prefixlen") == 64
                for d in ips if d.get("ifname") == DEV for a in d.get("addr_info", []))):
        return "same-prefix"
    raise PDNError("handover-prefix")


def run_link(bearer, callback, *, wait=9):
    with open_link(bearer, wait=wait) as (local, _):
        return callback(local, bearer.pcscf)


@contextmanager
def open_link(bearer, *, wait=9, existing=None):
    if (bearer.link_local not in LL or bearer.link_local == LL.network_address
            or not 1 <= len(bearer.pcscf) <= 2
            or any(not allowed_host(v) or v.scope_id for v in bearer.pcscf)
            or bearer.link_local.scope_id):
        raise PDNError("invalid-link-parameters")
    # There is no route to the host, USB or default internet from here.
    if os.stat("/proc/self/ns/net").st_ino == os.stat("/proc/1/ns/net").st_ino:
        raise PDNError("namespace-required")
    if existing is not None:
        old, proxy, media = existing
        if any(not isinstance(a, ipaddress.IPv6Address) or a.scope_id or not allowed_host(a)
               for a in (old, proxy, media) if a is not None) or not old or not proxy or old == proxy:
            raise PDNError("invalid-link-parameters")
        check_inner(links(), old)
    elif not empty_namespace(links()):
        raise PDNError("namespace-busy")
    ip("link", "add", "dev", DEV, "parentdev", "wwan0", "type", "wwan",
       "linkid", str(MUX), step="create-link")
    try:
        ours = [l for l in links() if l.get("ifname") == DEV]
        if len(ours) != 1 or path_id(ours[0]) != MUX:
            raise PDNError("invalid-mux")
        # ARPHRD_NONE would choose a random IID. Preserve the IID assigned by
        # the cellular network and let the kernel solicit a /64 prefix.
        conf = Path("/proc/sys/net/ipv6/conf") / DEV
        for k, v in (("disable_ipv6", 0), ("accept_ra", 2), ("autoconf", 1),
                     ("use_tempaddr", 0), ("addr_gen_mode", 1), ("router_solicitations", 3)):
            (conf / k).write_text(str(v))
        if existing is not None:
            # Dedicated point-to-point PDN. Solicit its prefix immediately.
            for k in ("router_solicitation_delay", "accept_dad", "accept_ra_defrtr"):
                (conf / k).write_text("0")
        # Start with the cellular MTU. The network may advertise a smaller
        # IPv6 MTU via RA. ESP overhead is accounted for by Linux XFRM.
        ip("link", "set", "dev", DEV, "mtu", "1450", "up", step="open-mux")
        # Keep addresses out of the command line and out of process listings.
        ip("-batch", "-", step="link-local",
           data=f"address add {bearer.link_local}/64 dev {DEV} nodad\n")
        deadline = time.monotonic() + wait
        while True:
            values = json.loads(ip("-j", "-6", "addr", "show", "dev", DEV, step="read-ipv6"))
            local = local_address(values, bearer.link_local)
            if local:
                break
            if time.monotonic() >= deadline:
                info = json.loads(ip("-s", "-j", "link", "show", "dev", DEV, step="read-ipv6"))
                stats = info[0].get("stats64", {}) if info else {}
                if not stats.get("tx", {}).get("packets"):
                    raise PDNError("no-ipv6-tx")
                if not stats.get("rx", {}).get("packets"):
                    raise PDNError("no-ipv6-rx")
                raise PDNError("no-ipv6-prefix")
            time.sleep(.025 if existing is not None else .15)
        if existing is not None:
            match = keep_address(old, local, values)
            # Leave the original /128 on the up inner TUN. All established
            # sockets bind that address. Retire its route, not the address.
            # Only SIP and the media endpoint of this existing dialog move.
            peers = [proxy] + ([media] if media is not None else [])
            routes = "".join(f"route replace {p}/128 dev {DEV}\n" for p in peers)
            ip("-batch", "-", step="handover-route", data=routes +
               "route del ::/0 dev d211inner\n")
            yield old, match
            return
        routes = "".join(f"route add {peer}/128 dev {DEV} src {local}\n" for peer in bearer.pcscf)
        ip("-batch", "-", step="route-proxies", data=routes)
        yield local, "initial"
    finally:
        ip("link", "del", "dev", DEV, step="delete-link")


def worker():
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    if os.geteuid() != 0 or not hasattr(os, "unshare"):
        raise PDNError("unshare-unavailable")
    request = json.loads(sys.stdin.buffer.readline(512))
    ll = ipaddress.IPv6Address(request["ll"])
    pcscf = tuple(ipaddress.IPv6Address(p) for p in request["pcscf"])
    os.unshare(os.CLONE_NEWNET)
    def connected(local, peers):
        if "account" in request:
            from . import registration
            if "card" in request:
                with socket.socket(fileno=request["card"]) as channel:
                    if "voice" in request:
                        from .call import CallWindow
                        with socket.socket(fileno=request["voice"]) as control:
                            cls = CallWindow
                            if request.get("live"):
                                from .live import LiveWindow
                                cls = LiveWindow
                            return registration.register(local, peers, request["account"].encode("ascii"),
                                                         channel, cls(control).registered)
                    return registration.register(local, peers, request["account"].encode("ascii"),
                                                 channel)
            return registration.probe(local, peers, request["account"].encode("ascii"))
        return "ipv6-ready"
    return run_link(Bearer(0, ll, pcscf), connected)


def spawn(bearer, identity=None, card=None, voice=None, *, live=False):
    setup = {"ll": str(bearer.link_local), "pcscf": list(map(str, bearer.pcscf))}
    if identity is not None:
        setup["account"] = identity.decode("ascii")
    if card is not None:
        setup["card"] = card.fileno()
    if voice is not None:
        setup["voice"] = voice.fileno()
        setup["live"] = live
    data = json.dumps(setup)
    child = subprocess.Popen([sys.executable, "-I", "-S", "-B", str(Path(__file__).resolve()),
                              "--link-check"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.DEVNULL, text=True, env={"PATH": "/usr/bin:/bin"},
                             pass_fds=tuple(s.fileno() for s in (card, voice) if s is not None))
    try:
        child.stdin.write(data + "\n")
        child.stdin.close()
    except OSError:
        child.kill()
        child.wait(timeout=2)
        raise PDNError("worker-io") from None
    return child


def result(child):
    code = child.stdout.read(64).strip()
    child.stdout.close()
    if not child.returncode and code == "ipv6-ready":
        return code
    return safe_result(code)


def safe_result(code):
    if code.startswith("wifi-"):
        from .wifi import STEPS
        if code in STEPS:
            return code
    if code.startswith(("sip-", "challenge-", "protected-", "registered-", "usim-")):
        from .registration import PROBE_CODES
        from .card import DIAGNOSTICS
        if code in PROBE_CODES or code in DIAGNOSTICS or code in {
                f"{k}-{v}" for k in ("sip", "protected") for v in
                (401, 403, 404, 408, 420, 423, 480, 488, 494, 500, 503)}:
            return code
    if code in {"invalid-link-parameters", "namespace-required", "namespace-busy",
                "read-links", "create-link", "invalid-mux", "open-mux", "link-local",
                "read-ipv6", "no-ipv6-prefix", "no-ipv6-tx", "no-ipv6-rx",
                "route-proxies", "delete-link",
                "unshare-unavailable", "namespace-or-address-error"}:
        return code
    return "link-worker-failed"


if __name__ == "__main__":
    if sys.argv[1:] != ["--link-check"]:
        raise SystemExit(2)
    try:
        print(worker())
    except PDNError as error:
        print(error)
        raise SystemExit(1)
    except (OSError, ValueError, KeyError):
        print("namespace-or-address-error")
        raise SystemExit(1)
