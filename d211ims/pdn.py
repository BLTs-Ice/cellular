"""IMS packet data for the D211 ARI owner. This module never opens the modem."""
from dataclasses import dataclass, field
from ipaddress import IPv6Address, IPv6Network
from struct import pack, unpack_from
from time import monotonic

INVALID = 0xffffffff
APN = b"ims\0"
MUX = 1
UNSPEC = bytes(4)
LL = IPv6Network("fe80::/64")
UNICAST = IPv6Network("2000::/3")
ULA = IPv6Network("fc00::/7")


class PDNError(RuntimeError):
    """Constant diagnostic labels only. Never interpolate addresses or SIM data."""


def valid_cid(cid):
    return type(cid) is int and 0 <= cid < INVALID


def u32(value):
    return pack("<I", value)


def number(fields, key):
    data = fields.get(key, b"")
    if len(data) != 4:
        raise PDNError("invalid-field")
    return unpack_from("<I", data)[0]


def integers(*args):
    return [(k, u32(x), 1) for k, x in args]


def start_fields(*, handover=False):
    # These are the ten v1 fields observed together on the IMS bearer. The
    # internet request omits 10 and 19 and uses a different APN.
    # IBICallPsStartDataCallReq.8 = IBICallPsPDPReqType, INITIAL(1) or
    # HANDOVER(2). Never fall back to INITIAL inside an active dialog.
    return (integers((1, 0)) + [(4, APN, 1)] + integers(
        (5, 3), (8, 2 if handover else 1), (10, 1), (12, 1), (19, 1), (20, 1), (23, 1), (31, 0)))


def bind_fields(cid):
    return integers((1, 0), (3, cid), (4, MUX))


def stop_fields(cid):
    return integers((1, 0), (3, cid), (5, 0), (6, 255))


def allowed_host(ip):
    return ip in UNICAST or ip in ULA


def address(record):
    if len(record) != 24 or record[:4] != u32(2) or record[20:] != UNSPEC:
        raise PDNError("invalid-ipv6-record")
    return IPv6Address(record[4:20])


def proxies(fields):
    # IBICallPsNwPcoParams has separate P-CSCF and DNS arrays. Only consume
    # observed v6 slots. Never use the DNS field or a previous network's proxy.
    data = fields.get(22, b"")
    if fields.get(21) != u32(1) or len(data) != 1152:
        raise PDNError("missing-pco")
    count = unpack_from("<I", data, 232)[0]
    if count not in (1, 2):
        raise PDNError("unexpected-proxy-count")
    peers = tuple(address(data[236+i*24:260+i*24]) for i in range(count))
    if not all(allowed_host(ip) for ip in peers) or len(set(peers)) != count:
        raise PDNError("invalid-proxies")
    return peers


def instance(frame, fields):
    return (bool(frame["tlvs"]) and len(fields) == len(frame["tlvs"])
            and fields.get(1) == UNSPEC and all(v == 1 for _, _, v in frame["tlvs"]))


def ims_apn(value):
    return len(value) == 101 and value.rstrip(b"\0").lower() == b"ims"


@dataclass(frozen=True)
class Bearer:
    cid: int = field(repr=False)
    link_local: IPv6Address = field(repr=False)
    pcscf: tuple[IPv6Address, ...] = field(repr=False)


def activation(frame, fields):
    if ((frame["group"], frame["id"]) != (3, 769) or not instance(frame, fields)
            or not ims_apn(fields.get(6, b"")) or number(fields, 4) != 0
            or number(fields, 3) != INVALID or number(fields, 15) != 1):
        raise PDNError("not-primary-ims")
    cid = number(fields, 2)
    if not valid_cid(cid):
        raise PDNError("invalid-cid")
    link = address(fields.get(5, b""))
    if link not in LL or int(link) & (2**64 - 1) == 0:
        raise PDNError("missing-link-local")
    return Bearer(cid, link, proxies(fields))


class Session:
    """Own exactly one extra context, scoped to a single connected ARI port.

    The original service continues to process asynchronous events. An indication
    can precede START's reply. Pair it using the CID and this attempt's epoch.
    Never bind, close or adopt the saved internet context, a dedicated bearer,
    or a context from a different modem generation.
    """
    def __init__(self, port, saved_cid, ready, transact):
        self.port = port
        self.saved_cid = saved_cid
        self.ready = ready
        self.transact = transact
        self.internet = saved_cid()
        self.observed = {}
        self.conflict = set()
        self.stopped = set()
        self.accepted = None
        self.owned = None
        self.bearer = None
        self.stage = "new"
        self.pending = None
        self.valid_reply = False
        self.closing = False
        self.closed = False
        self.known = (set(port.other_apns) | set(port.activations)
                      | {self.internet, port.accepted_cid})

    def observe(self, frame, fields):
        if frame["group"] != 3:
            return
        mid = frame["id"]
        valid = instance(frame, fields)
        if (mid, frame.get("trx")) == self.pending:
            self.valid_reply = valid
        if mid not in (769, 770) or len(fields.get(2, b"")) != 4:
            return
        cid = number(fields, 2)
        if not valid_cid(cid):
            return
        if not valid:
            self.conflict.add(cid)
        elif mid == 770:
            self.stopped.add(cid)
            if cid == self.owned:
                self.closed = True
                self.bearer = None
        elif (not ims_apn(fields.get(6, b"")) or fields.get(3) != u32(INVALID)
              or fields.get(4) != UNSPEC or fields.get(15) != u32(1)):
            self.conflict.add(cid)
        else:
            try:
                value = activation(frame, fields)
            except PDNError as exc:
                value = str(exc)
            if cid in self.observed and self.observed[cid] != value:
                self.conflict.add(cid)
            self.observed[cid] = value

    def current(self):
        return (valid_cid(self.internet) and self.saved_cid() == self.internet
                and self.internet not in self.stopped and self.internet not in self.port.stopped)

    def exclusive(self, cid):
        return (self.current() and valid_cid(cid) and cid == self.accepted
                and cid not in self.known and cid not in self.conflict
                and cid not in self.stopped and cid not in self.port.activations
                and cid != self.port.accepted_cid and cid != self.saved_cid())

    def request(self, mid, fields, timeout):
        self.pending = (mid + 256, self.port.seq % 2047 + 1)
        self.valid_reply = False
        try:
            reply = self.transact(self.port, 3, mid, fields, timeout)
            if not self.valid_reply:
                raise PDNError("response-invalid")
            if number(reply, 3):
                if mid == 258 and self.stage=="transferring" and not self.observed and not self.conflict:
                    # A definite refusal without activation left us no PDN
                    # to release. Ambiguous or missing replies still block.
                    self.stage = "refused"
                raise PDNError({258: "start-refused", 264: "bind-refused",
                                259: "stop-refused"}[mid])
            return reply
        finally:
            self.pending = None

    def start(self, *, handover=False):
        if self.stage != "new" or not self.ready() or not self.current():
            raise PDNError("not-ready")
        self.stage = "transferring" if handover else "starting"
        self.accepted = number(self.request(258, start_fields(handover=handover),
                                            6 if handover else 20), 5)
        cid = self.accepted
        self.stage = "accepted"
        deadline = monotonic() + (5 if handover else 12)
        while cid not in self.observed:
            if not self.exclusive(cid):
                raise PDNError("cid-conflict")
            self.port.receive(deadline)
        if not self.exclusive(cid):
            raise PDNError("cid-conflict")
        # We have both an ACK and the APN-specific default-bearer activation.
        # At this point a malformed PCO can also be cleaned up safely.
        self.owned = cid
        bearer = self.observed[cid]
        if not isinstance(bearer, Bearer):
            raise PDNError(bearer)
        if not self.ready():
            raise PDNError("state-changed")
        self.stage = "activated"
        self.request(264, bind_fields(cid), 3 if handover else 5)
        if not self.exclusive(cid) or not self.ready():
            raise PDNError("state-changed")
        self.bearer = bearer
        self.stage = "bound"
        return bearer

    def finish(self):
        if self.closed:
            return "released"
        if self.owned is None:
            return "unconfirmed" if self.stage in ("accepted", "starting", "transferring") else "none"
        if self.closing or not self.exclusive(self.owned):
            return "ownership-lost"
        self.closing = True
        try:
            reply = self.request(259, stop_fields(self.owned), 8)
            if number(reply, 5) != self.owned:
                raise PDNError("wrong-stop-reply")
        except (RuntimeError, OSError):
            if not self.closed:
                raise
        self.closed = True
        self.bearer = None
        return "released"
