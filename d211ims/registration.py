"""D211 IMS registration. Only the in-network proxy of this bearer is used."""
from base64 import b64decode
from contextlib import contextmanager
import ctypes as c
from dataclasses import dataclass
import os
from pathlib import Path
import re
import secrets
import socket
import subprocess
import time

from .pdn import PDNError, allowed_host
from .flow import SAFE_RESULTS, Protected

LIBRARY = Path(__file__).resolve().parents[1] / "out/voice/libd211ims.so"
HOME = b"ims.mnc003.mcc286.3gppnetwork.org"
UNPROTECTED = 5060
ALGORITHM = {1: "aes", 2: "integrity"}
RELEASE_CODES = (400, 401, 403, 404, 406, 407, 408, 420, 423, 480, 481, 488,
                 491, 494, 500, 501, 502, 503, 504, 600, 603)
RELEASE_RESULTS = {"released", "still-bound", "refused", "unconfirmed"}
RELEASE_RESULTS.update(str(x) for x in RELEASE_CODES)
RELEASE_RESULTS.update(s.removeprefix("sip-") for s in SAFE_RESULTS)
REGISTERED_SIGNALS = frozenset(f"registered-{status}-{mode}-{routing}"
                               for status in RELEASE_RESULTS
                               for mode in ("tcp", "udp")
                               for routing in ("ready", "noroute", "noid", "unknown"))
PROBE_CODES = ("challenge-aes", "challenge-integrity", "sip-no-reply", "sip-transport",
               "sip-invalid", "sip-unexpected", "sip-rejected", "sip-throttle",
               "sip-security", "sip-auth-method", "sip-realm", "sip-no-ipsec",
               "sip-unsupported", "sip-client", "sip-identity", "sip-incomplete",
               "sip-401-missing", "sip-200-unexpected", "sip-aka-algorithm",
               "sip-qop", "sip-opaque", "sip-protected-timeout", "sip-refused",
               "sip-ipsec-failed", "sip-ipsec-busy", "sip-ipsec-unavailable",
               "sip-unconfirmed", "registered-released", "registered-release-unconfirmed",
               "sip-no-binding") + tuple(SAFE_RESULTS | REGISTERED_SIGNALS)


def subscription(status):
    # The modem supplies EF_IMSI with a leading record length, low nibble first.
    # Never convert the entire SIM response to text, write it or pass it by argv.
    value = status.get(15, b"")
    if status.get(3) != b"\x05\0\0\0" or len(value) < 9 or value[0] != 8:
        raise PDNError("sip-identity")
    nibbles = [n for byte in value[1:9] for n in (byte & 15, byte >> 4)]
    if nibbles[0] != 9 or any(n > 9 for n in nibbles[1:]):
        raise PDNError("sip-identity")
    result = bytes(n + 48 for n in nibbles[1:])
    if not result.startswith(b"28603"):
        raise PDNError("sip-identity")
    return result


def load_library():
    lib = c.CDLL(str(LIBRARY))
    ptr, text, num, size = c.c_void_p, c.c_char_p, c.c_int, c.c_size_t
    for fn, restype, args in (
        ("new", ptr, [text, text, text]), ("free", None, [ptr]),
        ("initial", num, [ptr, ptr, size]), ("security", num, [ptr, text]),
        ("port", num, [ptr, num]), ("protected", num, [ptr, num, ptr, size]),
        ("transport", num, [ptr, num]),
        ("profile", num, [ptr, text, text, text, num]),
        ("step", num, [ptr, num, text, size]),
        ("action", num, [ptr, num, ptr, size]),
        ("renew", num, [ptr, ptr, size]),
        ("clear_call", num, [ptr]),
        ("setup2", num, [ptr, text, text, num, text, size, text, text, ptr, size]),
    ):
        func = getattr(lib, "d211_" + fn)
        func.argtypes, func.restype = args, restype
    return lib


@dataclass(repr=False)
class Challenge:
    nonce: bytes
    auth: bytes
    protection: str
    quality: int


class Client:
    def __init__(self, local, peer, identity):
        if (not allowed_host(local) or not allowed_host(peer) or local == peer
                or local.scope_id or peer.scope_id or not re.fullmatch(rb"\d{15}", identity)):
            raise PDNError("sip-identity")
        self.lib = load_library()
        self.ctx = self.lib.d211_new(str(peer).encode(), str(local).encode(), identity)
        if not self.ctx:
            raise PDNError("sip-identity")
        self.local = local
        self.peer = peer

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.lib.d211_free(self.ctx)
        self.ctx = None

    def build(self, op, *args):
        buf = c.create_string_buffer(65536 if op == "action" else 16384)
        if not self.ctx:
            raise PDNError("sip-client")
        n = getattr(self.lib, "d211_" + op)(self.ctx, *args, buf, len(buf))
        if n <= 0 or n >= len(buf):
            raise PDNError("sip-client")
        result = buf[:n]
        c.memset(buf, 0, len(buf))
        return result

    def port(self, n):
        if self.ctx:
            port = self.lib.d211_port(self.ctx, n)
            if 1024 <= port <= 65535:
                return port
        raise PDNError("sip-security")

    def transport(self, tcp):
        if not self.ctx or self.lib.d211_transport(self.ctx, int(tcp)):
            raise PDNError("sip-client")

    def challenge(self, reply):
        auth = single(reply, b"www-authenticate")
        if not auth.lower().startswith(b"digest "):
            raise PDNError("sip-auth-method")
        params = digest_fields(auth[7:])
        if params.get(b"realm", b"").lower() != HOME:
            raise PDNError("sip-realm")
        qop = [v.strip().lower() for v in params.get(b"qop", b"").split(b",")]
        if params.get(b"algorithm", b"").lower() != b"akav1-md5":
            raise PDNError("sip-aka-algorithm")
        if params.get(b"opaque"):
            raise PDNError("sip-opaque")
        if b"auth" in qop:
            quality = 1
        elif b"auth-int" in qop:
            quality = 2
        elif b"qop" not in params:
            # Older TS 24.229 networks use RFC 2617 without a qop directive.
            quality = 0
        else:
            raise PDNError("sip-qop")
        nonce = params.get(b"nonce", b"")
        try:
            raw = b64decode(nonce, validate=True)
        except ValueError:
            raise PDNError("sip-invalid") from None
        if not 32 <= len(raw) <= 256:
            raise PDNError("sip-invalid")
        server = b",".join(reply.get(b"security-server", []))
        if not server:
            raise PDNError("sip-no-ipsec")
        if not self.ctx or b"\0" in server or len(server) > 4096:
            raise PDNError("sip-security")
        selected = self.lib.d211_security(self.ctx, server)
        if selected not in ALGORITHM:
            raise PDNError("sip-unsupported")
        return Challenge(nonce, raw[:32], ALGORITHM[selected], quality)


def digest_fields(data):
    result = {}
    while data:
        m = re.match(rb'\s*([a-zA-Z0-9_-]+)\s*=\s*(?:"([^"\r\n]*)"|([!#$%&\x27*+.^_a-zA-Z0-9~-]+))\s*(?:,|$)', data)
        if not m or m[1].lower() in result:
            raise PDNError("sip-invalid")
        result[m[1].lower()] = m[2] if m[2] is not None else m[3]
        data = data[m.end():]
    return result


def single(headers, name):
    values = headers.get(name, ())
    if len(values) != 1:
        raise PDNError("sip-invalid")
    return values[0]


def headers(message):
    if len(message) > 65507 or b"\r\n\r\n" not in message:
        raise PDNError("sip-incomplete")
    head, body = message.split(b"\r\n\r\n", 1)
    if b"\0" in head or len(head) > 16384:
        raise PDNError("sip-invalid")
    lines = re.sub(rb"\r\n[ \t]+", b" ", head).split(b"\r\n")
    result = {}
    for line in lines[1:]:
        name, sep, value = line.partition(b":")
        name = name.strip().lower()
        if not sep or not name or b"\r" in value or b"\n" in value:
            raise PDNError("sip-invalid")
        name = {b"i": b"call-id", b"v": b"via", b"l": b"content-length",
                b"m": b"contact"}.get(name, name)
        result.setdefault(name, []).append(value.strip())
    if b"content-length" in result:
        length = single(result, b"content-length")
        if not re.fullmatch(rb"\d{1,5}", length) or int(length) != len(body):
            raise PDNError("sip-incomplete")
    return lines[0], result


def branch(h):
    value = single(h, b"via")
    m = re.search(rb"(?:^|;)\s*branch=([a-zA-Z0-9._~+-]+)(?:;|\s|$)", value, re.I)
    if not m:
        raise PDNError("sip-invalid")
    return m[1]


def match(req, datagram):
    start, hdr = headers(datagram)
    status = re.fullmatch(rb"SIP/2\.0 ([1-6][0-9][0-9])(?: .*)?", start)
    if not status:
        return None
    if (single(hdr, b"call-id") != single(req, b"call-id")
            or single(hdr, b"cseq").split() != single(req, b"cseq").split()
            or branch(hdr) != branch(req)):
        return None
    return int(status[1]), hdr


@contextmanager
def connection(local, port, peer, dest):
    with socket.socket(socket.AF_INET6, socket.SOCK_DGRAM) as sock:
        sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
        sock.bind((str(local), port))
        # UDP connect fixes BOTH the expected source address and the source port.
        sock.connect((str(peer), dest))
        yield sock


def exchange(sock, packet, limit=8):
    _, req = headers(packet)
    deadline = time.monotonic() + limit
    protected_io = isinstance(sock, Protected)
    if protected_io:
        sock.send(packet)
    elif sock.send(packet) != len(packet):
        raise PDNError("sip-transport")
    while (left := deadline - time.monotonic()) > 0:
        try:
            if protected_io:
                data = sock.receive(deadline)
            else:
                sock.settimeout(left)
                data = sock.recv(65535)
        except TimeoutError:
            break
        if not data.strip():
            continue
        result = match(req, data)
        if result and result[0] >= 200:
            return result
    raise PDNError("sip-no-reply")


def initial(client):
    request = client.build("initial")
    with connection(client.local, UNPROTECTED, client.peer, UNPROTECTED) as sock:
        code, reply = exchange(sock, request)
    if code == 401:
        return client.challenge(reply)
    if code == 200:
        raise PDNError("sip-200-unexpected")
    if code in (403, 404, 408, 420, 423, 480, 488, 494, 500, 503):
        raise PDNError(f"sip-{code}")
    raise PDNError("sip-rejected")


def probe(local, peers, identity):
    if not re.fullmatch(rb"28603\d{10}", identity):
        raise PDNError("sip-identity")
    try:
        with Client(local, peers[0], identity) as client:
            challenge = initial(client)
            return "challenge-" + challenge.protection
    except OSError:
        raise PDNError("sip-transport") from None


def xfrm_ready():
    if os.stat("/proc/self/ns/net").st_ino == os.stat("/proc/1/ns/net").st_ino:
        raise PDNError("namespace-required")
    if not Path("/proc/net/xfrm_stat").exists():
        raise PDNError("sip-ipsec-unavailable")
    for kind in ("state", "policy"):
        args = ["/usr/bin/ip", "xfrm", kind]
        if kind == "state":
            args += ["list", "nokeys"]
        r = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=3)
        if r.returncode:
            raise PDNError("sip-ipsec-unavailable")
        if r.stdout.strip():
            raise PDNError("sip-ipsec-busy")


def install(client, challenge, card):
    from .card import exchange as authenticate
    xfrm_ready()
    response, ck, ik = authenticate(card, challenge.auth)
    batch = client.build("setup2", challenge.nonce, secrets.token_hex(16).encode(),
                         challenge.quality, response, len(response), ck, ik)
    if batch.count(b"xfrm state add ") != 4 or batch.count(b"xfrm policy add ") != 4:
        raise PDNError("sip-ipsec-failed")
    # Receive the network settings via a pipe. No secret is a command-line
    # argument. The anonymous namespace owns every SA until process exit.
    try:
        p = subprocess.run(["/usr/bin/ip", "-batch", "-"], input=batch, timeout=5,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    except (OSError, subprocess.TimeoutExpired):
        raise PDNError("sip-ipsec-failed") from None
    if p.returncode:
        raise PDNError("sip-ipsec-failed")


def lifetime(reply, request):
    sent = single(headers(request)[1], b"contact")
    user = re.search(rb"sip:([a-f0-9-]+)@", sent)
    if user is None:
        return 0
    for line in reply.get(b"contact", ()):
        # Another address may still be registered for this subscription.
        # Only accept the exact user-part we randomly minted for this dialog.
        for contact in re.split(rb",\s*(?=<|sips?:)",line,flags=re.I):
            if b"sip:"+user[1]+b"@" not in contact:
                continue
            expiry = re.search(rb";\s*expires\s*=\s*(\d+)(?:[;, \t]|$)", contact, re.I)
            exp = expiry[1] if expiry else reply.get(b"expires", [b""])[0]
            return int(exp) if re.fullmatch(rb"\d{1,9}", exp) else 0
    return 0


def binding(reply, request):
    return lifetime(reply, request) > 0


def protected(client, sock, on_registered=None):
    request = client.build("protected", 0)
    failure = "sip-protected-timeout"
    try:
        code, reply = exchange(sock, request)
    except (OSError, PDNError) as exc:
        # A lost 200 could leave a binding. Always send a scoped removal.
        code, reply = 0, {}
        if isinstance(sock, Protected):
            failure = sock.failure(exc)
    if code not in (0, 200):
        if code in (401, 403, 404, 408, 420, 423, 480, 488, 494, 500, 503):
            return f"protected-{code}"
        return "sip-refused"
    routing = "unknown"
    try:
        valid = code == 200 and binding(reply, request)
        if valid:
            client.valid_seconds = lifetime(reply,request)
            routing = ("noid" if not reply.get(b"p-associated-uri") else
                       "noroute" if not reply.get(b"service-route") else "ready")
        if valid and on_registered is not None:
            on_registered(client, sock, reply)
    finally:
        try:
            off, end = exchange(sock, client.build("protected", 1), 8)
            if off == 200:
                outcome = "still-bound" if binding(end, request) else "released"
            else:
                outcome = str(off) if off in RELEASE_CODES else "refused"
        except (OSError, PDNError) as exc:
            outcome = (sock.failure(exc).removeprefix("sip-")
                       if isinstance(sock, Protected) else "unconfirmed")
    if not code:
        return failure
    if not valid:
        return "sip-no-binding"
    mode = "tcp" if getattr(sock, "tcp", None) is not None else "udp"
    return f"registered-{outcome}-{mode}-{routing}"


def register(local, peers, identity, card, on_registered=None):
    if not re.fullmatch(rb"28603\d{10}", identity):
        raise PDNError("sip-identity")
    xfrm_ready()
    with Client(local, peers[0], identity) as client:
        challenge = initial(client)
        install(client, challenge, card)
        try:
            with Protected(client) as sock:
                return protected(client, sock, on_registered)
        except OSError:
            raise PDNError("sip-transport") from None
