"""One user-controlled call over a registered, authenticated IMS connection."""
from dataclasses import dataclass
import ipaddress
import re

from .pdn import PDNError, allowed_host
from .registration import headers, single

OPERATIONS = dict(dial=1, receive=2, answer=3, hangup=4, timeout=5,
                  dtmf=6, media_failed=7, subscribe=8)
AUDIO = ("AMR-WB", "AMR", "PCMA", "PCMU")
TR = re.compile(r"(?:(?:\+|00)?90|0)?([2-5][0-9]{9})")
STATES = {"dialing": "dialing", "ringing": "alerting", "incoming": "incoming",
          "active": "active", "terminated": "ended"}


def destination(value):
    m = TR.fullmatch(value)
    if not m:
        raise PDNError("ims-number")
    return "+90" + m[1]


def routing(response):
    # Public identities MUST come from the protected registration response.
    # Never use the temporary identity from a REGISTER in the actual call.
    identities = b",".join(response.get(b"p-associated-uri", ()))
    tel = re.search(rb"(?i)(?:<|^|,)\s*tel:(\+[1-9][0-9]{6,14})(?=[;>,\s]|$)", identities)
    sip = re.search(rb"(?i)(?:<|^|,)\s*(sip:\+[1-9][0-9]{6,14}@[A-Za-z0-9.-]+"
                    rb"(?::\d{1,5})?(?:;user=phone)?)(?=[>,\s]|$)", identities)
    ppi = b"tel:" + tel[1] if tel else b""
    aor = sip[1] if sip else ppi
    if not aor:
        raise PDNError("ims-no-id")
    route = b", ".join(response.get(b"service-route", ()))
    if not (route and len(route) <= 4096 and re.fullmatch(rb"[\x20-\x7e]+", route)
            and re.match(rb"(?i)^\s*<?sips?:", route)):
        raise PDNError("ims-no-route")
    return aor, ppi, route


@dataclass(frozen=True, repr=False)
class Leg:
    peer: ipaddress.IPv6Address
    port: int
    codec: str
    pt: int
    octets: int
    tones: int
    rx_tones: int

    @classmethod
    def from_action(cls, data, local, proxy):
        try:
            addr, port, codec, *parts = data.decode("ascii").split()
            peer = ipaddress.IPv6Address(addr)
            port = int(port)
            pt, octets, tones, rx = map(int, parts)
        except (UnicodeError, ValueError):
            raise PDNError("ims-media-sdp") from None
        if (not allowed_host(peer) or peer.scope_id or peer == local or peer == proxy
                or not 1024 <= port <= 65535 or port in (5060, 5061)
                or codec not in AUDIO or not 0 <= pt <= 127 or octets not in (0, 1)
                or any(n < -1 or n > 127 or n == pt for n in (tones, rx))):
            raise PDNError("ims-media-sdp")
        return cls(peer, port, codec, pt, octets, tones, rx)


class Dialog:
    def __init__(self, client, response, port=50004):
        self.client = client
        if not client.ctx or client.lib.d211_profile(client.ctx, *routing(response), port):
            raise PDNError("ims-no-profile")
        self.port = port
        self.number = None
        self.direction = None
        self.call_id = None
        self.user_answer = False
        self.answered = False
        self.final = 0
        self.state = None

    def clear_call(self):
        c = self.client
        if not c.ctx or c.lib.d211_clear_call(c.ctx):
            raise PDNError("ims-state")
        self.number = self.direction = self.call_id = self.state = None
        self.user_answer = self.answered = False
        self.final = 0

    def actions(self, op, data=b""):
        if op == "dial":
            self.number = destination(data.decode("ascii"))
            data = self.number.encode()
            self.direction = "outgoing"
        elif op == "answer":
            if self.direction != "incoming" or self.state != "incoming":
                raise PDNError("ims-state")
            self.user_answer = True
        elif op == "receive":
            start, fields = headers(data)
            if b"\0" in data:
                raise PDNError("ims-invalid")
            if not all(len(fields.get(k, ())) == 1 for k in (b"cseq", b"call-id")):
                raise PDNError("ims-invalid")
            if start.startswith(b"SIP/2.0 "):
                m = re.fullmatch(rb"SIP/2\.0 ([1-6]\d{2})(?: .*)?", start)
                if m and single(fields,b"cseq").endswith(b" INVITE") and \
                        single(fields, b"call-id") == self.call_id:
                    self.final = int(m[1])
            elif not re.fullmatch(rb"[A-Z]+ [^\x00-\x20]+ SIP/2\.0", start):
                raise PDNError("ims-invalid")
        elif op == "dtmf" and not re.fullmatch(rb"[0-9*#ABCD]{1,32}", data):
            raise PDNError("ims-tones")
        c = self.client
        if not c.ctx:
            raise PDNError("ims-state")
        count = c.lib.d211_step(c.ctx, OPERATIONS[op], data, len(data))
        if not 0 <= count <= 32:
            raise PDNError("ims-step")
        actions = []
        for index in range(count):
            packed = c.build("action", index)
            kind, arg = packed[:1], packed[1:]
            if kind == b"-":
                continue
            if kind == b"S" and arg.startswith(b"INVITE "):
                if self.direction != "outgoing" or not self.number:
                    raise PDNError("ims-state")
                if not arg.startswith(b"INVITE sip:" + self.number.encode() + b"@"):
                    raise PDNError("ims-number")
                self.call_id = single(headers(arg)[1], b"call-id")
            if kind == b"E":
                state = STATES.get(arg.decode("ascii"))
                if state == "incoming" and self.direction is None:
                    self.direction = "incoming"
                    caller = c.build("action", -1)[1:]
                    self.number = (caller.decode("ascii") if re.fullmatch(rb"\+?[0-9]{3,20}", caller)
                                   else "")
                    self.call_id = single(fields, b"call-id")
                if state is None:
                    raise PDNError("ims-state")
                self.state = state
                if state == "active":
                    self.answered = (self.user_answer if self.direction == "incoming"
                                     else 200 <= self.final < 300)
                elif state == "ended":
                    self.answered = False
                arg = state
            elif kind == b"M":
                arg = Leg.from_action(arg, c.local, c.peer)
            elif kind == b"T":
                arg = int(arg)
            actions.append((kind, arg))
        if any(k == b"M" for k, _ in actions) and not self.answered:
            raise PDNError("ims-not-answered")
        return actions
