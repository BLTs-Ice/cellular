"""Turk Telekom IMS ePDG IKEv2 client in its own network namespace.

The only identity used by the EAP-AKA peer comes from the serving SIM.
Send it over an inherited socket to the private daemon, never via argv,
the environment, or a settings file. No raw diagnostic log is enabled.
"""
from contextlib import contextmanager, ExitStack
import ipaddress
import os
from pathlib import Path
import re
import resource
import socket
import stat
import subprocess
import sys
import time

from .pdn import PDNError, allowed_host

OUT = Path(__file__).resolve().parents[1] / "out/ike"
PRIVATE = Path("/run/cellular/ims/ike")
VICI = PRIVATE / "client.vici"
GATEWAY = "epdg.epc.mnc003.mcc286.pub.3gppnetwork.org"
NAI = b"@nai.epc.mnc003.mcc286.3gppnetwork.org"
PROFILE = "d211-wifi"
CHILD = "ims-tunnel"
LOCAL = ipaddress.IPv4Address("192.0.2.2")
XFRM_ID = 211
CA_BUNDLE = Path("/etc/ssl/certs/ca-certificates.crt")
CONF = """
charon {
    threads = 8
    install_routes = no
    install_virtual_ip = no
    send_vendor_id = no
    multiple_authentication = no
    follow_redirects = no
    retransmit_tries = 2
    retransmit_timeout = 2.0
    retransmit_base = 1.5
    accept_unencrypted_mainmode_messages = no
    filelog {
        stderr {
            default = -1
        }
    }
    syslog {
        daemon {
            default = -1
        }
        auth {
            default = -1
        }
    }
    plugins {
        vici {
            socket = unix:///run/cellular/ims/ike/client.vici
        }
        p-cscf {
            enable {
                d211-wifi = yes
            }
        }
        kernel-netlink {
            install_routes_xfrmi = no
        }
    }
}
"""


def config(identity, gateway, *, mutual=False):
    if (not re.fullmatch(rb"28603[0-9]{10}",identity)
            or not isinstance(gateway, ipaddress.IPv4Address)
            or not gateway.is_global or gateway.is_multicast):
        raise PDNError("wifi-profile")
    nai = b"0"+identity+NAI
    # A private TUN link carries UDP 500 / NAT-T to this one Wi-Fi gateway.
    # IKE IDr asks for ims, distinct from the authenticated gateway ID.
    profile = dict(version=2, local_addrs=[str(LOCAL)], remote_addrs=[str(gateway)],
                   send_certreq="yes", encap="yes", mobike="no", fragmentation="yes",
                   keyingtries=1, unique="never", reauth_time=0, rekey_time=0, dpd_delay=25,
                   proposals=["aes256gcm16-aes128gcm16-prfsha384-prfsha256-ecp256-modp2048",
                              "aes256-aes128-sha256-sha384-sha1-prfsha256-prfsha384-prfsha1-ecp256-modp2048"],
                   vips=["::"],
                   local=dict(auth="eap-aka", id=nai, eap_id=nai),
                   remote=dict(auth="eap-aka" if mutual else "pubkey", id="@"+GATEWAY),
                   children={CHILD:dict(mode="tunnel",
                          local_ts=["dynamic"],remote_ts=["::/0"], reqid=XFRM_ID,
                          esp_proposals=["aes256gcm16-aes128gcm16","aes256-aes128-sha256-sha1"],
                          start_action="none", close_action="none", dpd_action="clear",
                          rekey_time=0, life_time=0)})
    return {PROFILE:profile}


def private_paths():
    parent = PRIVATE.parent
    for p in (parent, PRIVATE):
        p.mkdir(mode=0o700, exist_ok=True)
        st=p.lstat()
        if st.st_uid or st.st_mode & 0o077 or p.is_symlink() or not p.is_dir():
            raise PDNError("wifi-directory")
    if (PRIVATE/"charon.pid").exists():
        raise PDNError("wifi-busy")
    if VICI.exists():
        # charon closes the listener on exit but may leave its socket inode.
        # Only discard a refused, root-owned socket at our private path.
        old=VICI.lstat()
        if old.st_uid or not stat.S_ISSOCK(old.st_mode):
            raise PDNError("wifi-busy")
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(.4)
            try:
                sock.connect(str(VICI))
            except ConnectionRefusedError:
                if VICI.lstat().st_ino==old.st_ino and not (PRIVATE/"charon.pid").exists():
                    VICI.unlink()
            else:
                raise PDNError("wifi-busy")
        if VICI.exists():
            raise PDNError("wifi-busy")


def vici_api():
    sys.path.insert(0,str(OUT))
    try:
        from vici.session import Session
        from vici.exception import CommandException
        return Session, CommandException
    finally:
        sys.path.pop(0)


@contextmanager
def daemon(card, pcscf, netns):
    resource.setrlimit(resource.RLIMIT_CORE,(0,0))
    if os.geteuid() or os.stat("/proc/self/ns/net").st_ino == netns:
        raise PDNError("namespace-required")
    private_paths()
    Session, _ = vici_api()
    with ExitStack() as stack:
        conf = os.memfd_create("ike-settings",os.MFD_CLOEXEC)
        stack.callback(os.close,conf)
        os.write(conf, CONF.encode("ascii"))
        os.lseek(conf,0,0)
        env = {"PATH":"/usr/bin:/bin","LD_LIBRARY_PATH":str(OUT/"lib"),
               "STRONGSWAN_CONF":f"/proc/self/fd/{conf}",
               "D211_USIM_FD":str(card.fileno()), "D211_PROXY_FD":str(pcscf.fileno())}
        p = subprocess.Popen([str(OUT/"charon")],stdin=subprocess.DEVNULL,
                             stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,
                             pass_fds=(conf,card.fileno(),pcscf.fileno()),env=env,cwd=PRIVATE)
        inode=None
        try:
            conn=stack.enter_context(socket.socket(socket.AF_UNIX))
            conn.settimeout(4)
            for _ in range(60):
                if p.poll() is not None:
                    raise PDNError("wifi-start-failed")
                try:
                    conn.connect(str(VICI))
                    break
                except (FileNotFoundError, ConnectionRefusedError):
                    time.sleep(.05)
            else:
                raise PDNError("wifi-start-timeout")
            import struct
            if struct.unpack("3i",conn.getsockopt(socket.SOL_SOCKET,socket.SO_PEERCRED,12))[:2] != (p.pid,0):
                raise PDNError("wifi-wrong-owner")
            inode=VICI.lstat().st_ino
            api=Session(conn)
            if api.version()["version"] != b"6.2.0":
                raise PDNError("wifi-version")
            yield api
        finally:
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait(timeout=2)
            if inode is not None and VICI.exists() and VICI.lstat().st_ino==inode:
                VICI.unlink()


def trust(api):
    # Load only roots that are already trusted by this OS. Peer identity
    # matching and the public-key IKE_AUTH check stay mandatory.
    count = 0
    _, CommandException=vici_api()
    for block in re.findall(rb"-----BEGIN CERTIFICATE-----.*?-----END CERTIFICATE-----",
                            CA_BUNDLE.read_bytes(),re.S):
        try:
            api.load_cert({"type":"x509","flag":"ca","data":block+b"\n"})
            count+=1
        except CommandException:
            continue
    if not count:
        raise PDNError("wifi-no-trust")
    return count


def activated(sas):
    for report in sas:
        ike=report.get(PROFILE)
        if not ike or ike.get("state")!=b"ESTABLISHED":
            continue
        if ike.get("remote-id", b"").lower()!=GATEWAY.encode():
            raise PDNError("wifi-wrong-gateway")
        if not any(c.get("state")==b"INSTALLED" and c.get("name")==CHILD.encode()
                   and c.get("mode")==b"TUNNEL" for c in ike.get("child-sas",{}).values()):
            continue
        for raw in ike.get("local-vips",()):
            try:
                addr=ipaddress.IPv6Address(raw.decode("ascii"))
            except (UnicodeError,ValueError):
                continue
            if allowed_host(addr) and not addr.scope_id:
                return addr
        raise PDNError("wifi-no-address")
    raise PDNError("wifi-no-tunnel")


def collect(sock):
    peers=[]
    sock.setblocking(False)
    for _ in range(8):
        try:
            data=sock.recv(17)
        except BlockingIOError:
            break
        if not data:
            break
        if len(data)==16:
            addr=ipaddress.IPv6Address(data)
            if allowed_host(addr) and addr not in peers:
                peers.append(addr)
    if not peers:
        raise PDNError("wifi-no-proxy")
    return tuple(peers[:2])
