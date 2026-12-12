"""One subscriber authentication per IMS registration, using the modem's USIM API.

No APDU passthrough. The only peer is an inherited, unnamed socket in the
isolated session process. No SIM values or response data go to status/journal.
"""
import socket
from .pdn import PDNError, number, u32

USIM_3G = 1
AUTH_REQUEST = 263
AUTH_REPLY = 519
DIAGNOSTICS = ("usim-denied", "usim-network-auth", "usim-resync", "usim-unsupported",
               "usim-input", "usim-bad-response", "usim-rejected", "usim-timeout",
               "usim-inactive", "usim-unavailable")


def _answer(fields):
    if fields.get(1) != u32(0) or fields.get(3) != u32(USIM_3G):
        raise PDNError("usim-bad-response")
    result = number(fields, 4)
    if result:
        raise PDNError({1: "usim-resync", 2: "usim-network-auth", 3: "usim-denied",
                        4: "usim-unsupported", 5: "usim-input"}.get(result, "usim-rejected"))
    if any(fields.get(t) != u32(1) for t in (8, 10, 12)):
        raise PDNError("usim-bad-response")
    parts = [fields.get(i, b"") for i in (9, 11, 13)]
    if any(len(part) != 17 for part in parts):
        raise PDNError("usim-bad-response")
    if not 4 <= parts[0][0] <= 16 or parts[1][0] != 16 or parts[2][0] != 16:
        raise PDNError("usim-bad-response")
    return parts[0][1:1+parts[0][0]] + parts[1][1:] + parts[2][1:]


class Once:
    def __init__(self, connection):
        self.connection = connection
        self.used = False
        self.attempted = False
        self.accepted = False
        self.code = None

    def close(self):
        self.connection.close()

    def poll(self, owner, cell):
        if self.used:
            return
        try:
            msg = self.connection.recv(33, socket.MSG_DONTWAIT)
        except BlockingIOError:
            return
        if not msg:
            self.used = True
            return
        self.used = True
        try:
            if len(msg) != 32 or owner.ims is None or owner.ims.closed or not owner.ims.bearer:
                raise PDNError("usim-inactive")
            if not owner.ims.ready() or not owner.ims.exclusive(owner.ims.owned):
                raise PDNError("usim-inactive")
            # Use the supported USIM 3G context, only with a fresh challenge
            # from this network. The permanent subscriber key stays on the SIM.
            cell.cc.REPLIES[12, AUTH_REQUEST] = AUTH_REPLY
            self.attempted = True
            fields = owner.port.request(12, AUTH_REQUEST, [
                (1, u32(0), 1), (3, u32(USIM_3G), 1),
                (4, b"\x10" + msg[:16], 1), (5, b"\x10" + msg[16:], 1),
            ], timeout=8)
            answer = _answer(fields)
            self.connection.sendall(answer)
            self.accepted = True
            return
        except PDNError as exc:
            self.code = str(exc) if str(exc) in DIAGNOSTICS else "usim-bad-response"
        except cell.cc.Rejected:
            self.code = "usim-rejected"
        except (OSError, RuntimeError):
            self.code = "usim-timeout"
        try:
            self.connection.sendall(b"\0")
        except OSError:
            pass


def exchange(connection, challenge):
    if len(challenge) != 32:
        raise PDNError("usim-input")
    connection.settimeout(14)
    try:
        connection.sendall(challenge)
        reply = connection.recv(49)
    except OSError:
        raise PDNError("usim-timeout") from None
    if not 36 <= len(reply) <= 48:
        raise PDNError("usim-unavailable")
    return reply[:-32], reply[-32:-16], reply[-16:]
