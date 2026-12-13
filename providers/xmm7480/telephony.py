"""SMS PDU coding and telephony helpers for the D211 (XMM7480) ARI modem.

The modem hands SMS over ARI as raw 3GPP TS 23.040 TPDUs wrapped in a fixed
184-byte IBISmsData field, so the encoding and decoding here is pure 3GPP:
SMS-DELIVER and SMS-STATUS-REPORT in, SMS-SUBMIT out, with the GSM 7-bit
alphabet (and the Turkish national shift tables for decoding) or UCS-2.
"""
from dataclasses import dataclass, field
import base64
import datetime as dt
import json
import os
from pathlib import Path
import struct
import time

# 3GPP TS 23.038 default alphabet, indexed by septet value.
GSM7 = ("@\xa3$\xa5\xe8\xe9\xf9\xec\xf2\xc7\n\xd8\xf8\r\xc5\xe5\u0394_\u03a6\u0393\u039b\u03a9\u03a0\u03a8\u03a3\u0398\u039e\x1b\xc6\xe6\xdf\xc9 !\"#\xa4%&'()*+,-./0123456789:;<=>?"
        "\xa1ABCDEFGHIJKLMNOPQRSTUVWXYZ\xc4\xd6\xd1\xdc\xa7\xbfabcdefghijklmnopqrstuvwxyz\xe4\xf6\xf1\xfc\xe0")
GSM7_EXT = {0x0A: "\f", 0x14: "^", 0x28: "{", 0x29: "}", 0x2F: "\\", 0x3C: "[",
            0x3D: "~", 0x3E: "]", 0x40: "|", 0x65: "\u20ac"}
# Turkish national language tables (TS 23.038 A.2.1 single shift, A.3.1 locking shift).
TURKISH_SINGLE = {**GSM7_EXT, 0x47: "\u011e", 0x49: "\u0130", 0x53: "\u015e", 0x63: "\xe7",
                  0x67: "\u011f", 0x69: "\u0131", 0x73: "\u015f"}
_tr = list(GSM7)
for _i, _c in {0x04: "\u20ac", 0x07: "\u0131", 0x0B: "\u011e", 0x0C: "\u011f", 0x1C: "\u015e", 0x1D: "\u015f",
               0x40: "\u0130", 0x60: "\xe7"}.items():
    _tr[_i] = _c
TURKISH_LOCKING = "".join(_tr)
LOCKING = {1: TURKISH_LOCKING}
SINGLE = {1: TURKISH_SINGLE}

GSM7_INDEX = {c: i for i, c in enumerate(GSM7) if i != 0x1B}
GSM7_EXT_INDEX = {c: i for i, c in GSM7_EXT.items()}

# ARI's IBISmsData, as seen on an incoming SMS (11 Dec 2026):
#   [0] kind (3 for an incoming SMS-DELIVER), [1:4] zero,
#   [4] length of what follows (SMSC address + TPDU),
#   [5] SMSC address length in octets, then the SMSC address, then the TPDU.
# seemoo ARIstoteles hard-codes 13, which only holds for a 7-octet SMSC.
SMS_DATA_LEN = 184
TPDU_OFFSET = 13


class PduError(ValueError):
    pass


# ------------------------------------------------------------ 7-bit packing
def pack7(septets, fill=0):
    """Pack septets LSB first, after `fill` zero bits (UDH alignment)."""
    bits = 0
    nbits = fill
    out = bytearray()
    for s in septets:
        bits |= (s & 0x7F) << nbits
        nbits += 7
        while nbits >= 8:
            out.append(bits & 0xFF)
            bits >>= 8
            nbits -= 8
    if nbits:
        out.append(bits & 0xFF)
    return bytes(out)


def unpack7(data, count, fill=0):
    septets = []
    bitpos = fill
    for _ in range(count):
        byte, bit = divmod(bitpos, 8)
        if byte >= len(data):
            raise PduError("7-bit data shorter than its length")
        value = data[byte] >> bit
        if bit > 1 and byte + 1 < len(data):
            value |= data[byte + 1] << (8 - bit)
        septets.append(value & 0x7F)
        bitpos += 7
    return septets


def septets_to_text(septets, locking=None, single=None):
    base = LOCKING.get(locking, GSM7)
    ext = SINGLE.get(single, GSM7_EXT)
    out = []
    escape = False
    for s in septets:
        if escape:
            out.append(ext.get(s, base[s]))
            escape = False
        elif s == 0x1B:
            escape = True
        else:
            out.append(base[s])
    return "".join(out)


def gsm7_septets(text):
    """Septets for text in the default alphabet, or None if it doesn't fit."""
    out = []
    for c in text:
        if c in GSM7_INDEX:
            out.append(GSM7_INDEX[c])
        elif c in GSM7_EXT_INDEX:
            out += [0x1B, GSM7_EXT_INDEX[c]]
        else:
            return None
    return out


# ------------------------------------------------------------ addresses
def bcd_digits(data, count):
    digits = []
    for b in data:
        for nibble in (b & 0x0F, b >> 4):
            if nibble == 0x0F:
                continue
            digits.append("0123456789*#abc"[nibble])
    return "".join(digits[:count])


def decode_address(data, offset):
    """Decode a TP address (length in semi-octets). Returns (text, next offset)."""
    count = data[offset]
    toa = data[offset + 1]
    size = (count + 1) // 2
    raw = data[offset + 2:offset + 2 + size]
    if len(raw) != size:
        raise PduError("address truncated")
    if (toa >> 4) & 0x07 == 0x05:  # alphanumeric sender ("Supsis", "TURKCELL")
        text = septets_to_text(unpack7(raw, count * 4 // 7))
    else:
        text = bcd_digits(raw, count)
        if (toa >> 4) & 0x07 == 0x01 and text:
            text = "+" + text
    return text, offset + 2 + size


def encode_address(number):
    number = number.strip().replace(" ", "")
    toa = 0x81
    if number.startswith("+"):
        toa, number = 0x91, number[1:]
    if not number or any(c not in "0123456789*#" for c in number):
        raise PduError("invalid number")
    nibbles = ["0123456789*#".index(c) for c in number]
    if len(nibbles) % 2:
        nibbles.append(0x0F)
    body = bytes(nibbles[i] | nibbles[i + 1] << 4 for i in range(0, len(nibbles), 2))
    return bytes([len(number), toa]) + body


def decode_timestamp(data):
    if len(data) != 7:
        raise PduError("timestamp truncated")
    swapped = [((b & 0x0F) * 10) + (b >> 4) if i < 6 else b for i, b in enumerate(data)]
    tz = data[6]
    quarters = (tz & 0x07) * 10 + (tz >> 4)
    offset = dt.timedelta(minutes=15 * quarters) * (-1 if tz & 0x08 else 1)
    try:
        return dt.datetime(2000 + swapped[0], swapped[1], swapped[2], swapped[3], swapped[4],
                           swapped[5], tzinfo=dt.timezone(offset))
    except ValueError as exc:
        raise PduError(f"bad timestamp: {exc}") from None


# ------------------------------------------------------------ user data
def parse_udh(udh):
    info = {}
    i = 0
    while i + 2 <= len(udh):
        iei, length = udh[i], udh[i + 1]
        value = udh[i + 2:i + 2 + length]
        if iei == 0x00 and length == 3:
            info["concat"] = (value[0], value[1], value[2])
        elif iei == 0x08 and length == 4:
            info["concat"] = (value[0] << 8 | value[1], value[2], value[3])
        elif iei == 0x24 and length == 1:
            info["single"] = value[0]
        elif iei == 0x25 and length == 1:
            info["locking"] = value[0]
        i += 2 + length
    return info


def coding(dcs):
    """Alphabet of a data coding scheme: 'gsm7', '8bit' or 'ucs2'."""
    group = dcs >> 4
    if group <= 0x3:
        if dcs & 0x20:
            return "8bit"  # compressed: not supported, keep bytes
        return ("gsm7", "8bit", "ucs2", "gsm7")[(dcs >> 2) & 0x03]
    if group == 0xF:
        return "8bit" if dcs & 0x04 else "gsm7"
    if group == 0xE:
        return "ucs2"
    if group in (0xC, 0xD):
        return "gsm7"
    return "8bit"


def decode_user_data(data, offset, dcs, udl, udhi):
    alphabet = coding(dcs)
    info = {}
    if alphabet == "gsm7":
        octets = (udl * 7 + 7) // 8
        ud = data[offset:offset + octets]
        header_septets = 0
        if udhi:
            udhl = ud[0]
            info = parse_udh(ud[1:1 + udhl])
            header_septets = ((udhl + 1) * 8 + 6) // 7
        septets = unpack7(ud, udl)[header_septets:]
        text = septets_to_text(septets, info.get("locking"), info.get("single"))
    else:
        ud = data[offset:offset + udl]
        if len(ud) != udl:
            raise PduError("user data truncated")
        if udhi:
            udhl = ud[0]
            info = parse_udh(ud[1:1 + udhl])
            ud = ud[1 + udhl:]
        if alphabet == "ucs2":
            text = ud[:len(ud) & ~1].decode("utf-16-be", errors="replace")
        else:
            text = ud.hex()
    return text, info, alphabet


# ------------------------------------------------------------ TPDUs
@dataclass
class Deliver:
    sender: str
    text: str
    time: dt.datetime
    alphabet: str
    concat: tuple | None = None  # (reference, total, sequence)
    report_requested: bool = False
    pid: int = 0
    dcs: int = 0


@dataclass
class StatusReport:
    reference: int
    recipient: str
    time: dt.datetime
    discharge: dt.datetime
    status: int

    @property
    def delivered(self):
        # TS 23.040 9.2.3.15: 0x00-0x02 means the recipient got it.
        return self.status <= 0x02

    @property
    def final(self):
        # 0x20-0x3F: the service centre is still trying.
        return not 0x20 <= self.status < 0x40


def decode_tpdu(tpdu):
    """Decode an SMS-DELIVER or SMS-STATUS-REPORT TPDU (network to phone)."""
    if not tpdu:
        raise PduError("empty TPDU")
    first = tpdu[0]
    mti = first & 0x03
    try:
        if mti == 0x00:
            sender, i = decode_address(tpdu, 1)
            pid, dcs = tpdu[i], tpdu[i + 1]
            when = decode_timestamp(tpdu[i + 2:i + 9])
            udl = tpdu[i + 9]
            text, info, alphabet = decode_user_data(tpdu, i + 10, dcs, udl, bool(first & 0x40))
            return Deliver(sender, text, when, alphabet, info.get("concat"),
                           bool(first & 0x20), pid, dcs)
        if mti == 0x02:
            reference = tpdu[1]
            recipient, i = decode_address(tpdu, 2)
            return StatusReport(reference, recipient, decode_timestamp(tpdu[i:i + 7]),
                                decode_timestamp(tpdu[i + 7:i + 14]), tpdu[i + 14])
    except IndexError:
        raise PduError("TPDU truncated") from None
    raise PduError(f"unsupported TP-MTI {mti}")


def _utf16_units(text):
    return len(text.encode("utf-16-be")) // 2


def split_text(text):
    """Split text into SMS parts. Returns (alphabet, [part texts])."""
    septets = gsm7_septets(text)
    if septets is not None:
        if len(septets) <= 160:
            return "gsm7", [text]
        parts, current, used = [], "", 0
        for c in text:
            cost = len(gsm7_septets(c))
            if used + cost > 153:
                parts.append(current)
                current, used = "", 0
            current += c
            used += cost
        return "gsm7", parts + [current]
    if _utf16_units(text) <= 70:
        return "ucs2", [text]
    parts, current, used = [], "", 0
    for c in text:
        cost = _utf16_units(c)
        if used + cost > 67:
            parts.append(current)
            current, used = "", 0
        current += c
        used += cost
    return "ucs2", parts + [current]


def segment_info(text):
    """What the compose field shows: (alphabet, parts, used in last part, part size)."""
    alphabet, parts = split_text(text)
    if alphabet == "gsm7":
        size = 160 if len(parts) == 1 else 153
        return alphabet, len(parts), len(gsm7_septets(parts[-1]) or []), size
    size = 70 if len(parts) == 1 else 67
    return alphabet, len(parts), _utf16_units(parts[-1]), size


def encode_submit(number, text, reference=0, report=True, concat_ref=None):
    """SMS-SUBMIT TPDUs for text to number (one per part)."""
    alphabet, parts = split_text(text)
    total = len(parts)
    if total > 255:
        raise PduError("message too long")
    if total > 1 and concat_ref is None:
        concat_ref = int(time.monotonic() * 1000) & 0xFF
    out = []
    for seq, part in enumerate(parts, 1):
        first = 0x01 | 0x10  # SMS-SUBMIT, relative validity period
        if report:
            first |= 0x20
        udh = b""
        if total > 1:
            first |= 0x40
            udh = bytes([5, 0x00, 3, concat_ref, total, seq])
        if alphabet == "gsm7":
            dcs = 0x00
            septets = gsm7_septets(part)
            fill = 0
            header_septets = 0
            if udh:
                header_septets = (len(udh) * 8 + 6) // 7
                fill = header_septets * 7 - len(udh) * 8
            ud = udh + pack7(septets, fill)
            udl = header_septets + len(septets)
        else:
            dcs = 0x08
            ud = udh + part.encode("utf-16-be")
            udl = len(ud)
        out.append(bytes([first, reference & 0xFF]) + encode_address(number)
                   + bytes([0x00, dcs, 0xA7, udl]) + ud)
    return out


# ------------------------------------------------------------ ARI containers
def tpdu_from_sms_data(sms_data):
    if len(sms_data) < 7:
        raise PduError("IBISmsData too short")
    total, smsc = sms_data[4], sms_data[5]
    start, end = 6 + smsc, 5 + total
    if not smsc < total <= len(sms_data) - 5:
        raise PduError("IBISmsData lengths out of range")
    return sms_data[start:end]


def encode_smsc(ascii_address):
    """RP address (length in octets, TOA, BCD) from the SIM's ASCII SMSC ("+90...")."""
    text = ascii_address.split(b"\0", 1)[0].decode("ascii", "replace").strip()
    if not text:
        return b"\0"
    address = encode_address(text)
    return bytes([len(address) - 1]) + address[1:]


def sms_data_for_submit(tpdu, kind, smsc=b"\0"):
    """IBISmsData for an outgoing TPDU; smsc is an encode_smsc() address.

    The modem rejects a submit without the SMSC (result 525), so callers pass
    the SIM's address as an incoming SMS carries it."""
    body = smsc + tpdu
    if len(body) > SMS_DATA_LEN - 5:
        raise PduError("TPDU too long")
    return (bytes([kind, 0, 0, 0, len(body)]) + body).ljust(SMS_DATA_LEN, b"\0")


@dataclass
class Assembler:
    """Joins concatenated SMS parts; each finished message is returned once."""
    parts: dict = field(default_factory=dict)

    def add(self, msg, received=None):
        if not msg.concat or msg.concat[1] <= 1:
            return msg
        ref, total, seq = msg.concat
        key = (msg.sender, ref, total)
        bucket = self.parts.setdefault(key, {})
        bucket[seq] = msg
        if len(bucket) < total:
            return None
        del self.parts[key]
        ordered = [bucket[i] for i in sorted(bucket)]
        first = ordered[0]
        return Deliver(first.sender, "".join(p.text for p in ordered), first.time,
                       first.alphabet, None, first.report_requested, first.pid, first.dcs)


# ------------------------------------------------------------ spool
def spool_write(directory, record, group_id=None):
    """Write record as JSON atomically; returns the file's path.

    The modem is only acknowledged after this returns, so a message is never
    lost between the network and the user's store."""
    directory = Path(directory)
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    if group_id is not None:
        # The service uses UMask=0077. Grant the phone agent read access
        # explicitly, even when the directory already has its group.
        if directory.stat().st_gid != group_id:
            os.chown(directory, -1, group_id)
        os.chmod(directory, 0o750)
    name = f"{time.time_ns()}.json"
    tmp = directory / f".{name}.tmp"
    data = json.dumps(record, ensure_ascii=False, sort_keys=True).encode()
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "wb") as output:
            output.write(data)
            output.flush()
            if group_id is not None:
                os.fchown(fd, 0, group_id)
                os.fchmod(fd, 0o640)
            os.fsync(fd)
        final = directory / name
        os.rename(tmp, final)
    except OSError:
        tmp.unlink(missing_ok=True)
        raise
    dfd = os.open(directory, os.O_RDONLY)
    try:
        os.fsync(dfd)
    finally:
        os.close(dfd)
    return final


def raw_record(kind, fields):
    return {"kind": kind, "time": time.time(),
            "fields": {str(t): base64.b64encode(v).decode() for t, v in sorted(fields.items())}}


def u32(value):
    return struct.pack("<I", value)


# SIM information (IBISimGetSimData 11-258 and IBISimReadFile 11-274). The
# summary never carries the ICCID or the full IMSI: only MCC and MNC.
EF_AD = 0x6FAD
EF_SPN = 0x6F46


def sim_file(fields):
    """The content of an IBISimReadFile response, or None when it failed."""
    result, data = fields.get(3, b""), fields.get(4, b"")
    if len(result) < 4 or int.from_bytes(result[:4], "little") != 0 or len(data) < 4:
        return None
    return data[4:4 + int.from_bytes(data[:2], "little")]


def operator_code(imsi_record, admin_data):
    """MCC and MNC from the IMSI record; EF_AD gives the MNC length."""
    mnc_length = 2
    if admin_data and len(admin_data) >= 4 and (admin_data[3] & 0x0F) in (2, 3):
        mnc_length = admin_data[3] & 0x0F
    if not imsi_record or len(imsi_record) < 4:
        return None
    digits = []
    for byte in imsi_record[1:]:
        digits += [byte & 0x0F, byte >> 4]
    # The first nibble is the identity type and parity.
    digits = [d for d in digits[1:] if d <= 9][:3 + mnc_length]
    if len(digits) != 3 + mnc_length:
        return None
    return "".join(map(str, digits[:3])), "".join(map(str, digits[3:]))


def sim_summary(status, admin_data=None, spn=None):
    """One line of key=value pairs from an IBISimGetSimData response."""
    def number(tag):
        value = status.get(tag, b"")
        return int.from_bytes(value[:4], "little") if len(value) >= 4 else "-"
    parts = [f"sim_state={number(3)}", f"card_type={number(4)}", f"sim_indicator={number(17)}",
             f"pin1_state={number(19)}"]
    retries = status.get(21, b"")
    if len(retries) >= 4:
        parts.append("retries=pin1:%d,pin2:%d,puk1:%d,puk2:%d" % tuple(retries[:4]))
    parts.append(f"init_cause={number(27)} sim_cause={number(28)}")
    code = operator_code(status.get(15), admin_data)
    parts.append(f"operator={code[0]}-{code[1]}" if code else "operator=-")
    if spn:
        name = bytes(b for b in spn[1:] if b != 0xFF).decode("latin-1", "replace").strip()
        if name:
            parts.append(f"spn={name.replace(' ', '_')}")
    return " ".join(parts)


# Voice calls (IBICallCs*, ARI group 2). Indications: 2-775 incoming call,
# 2-783 call status, 2-772 connected, 2-774 disconnected. Requests: 2-257
# set up, 2-258 release, 2-259 accept. Numbers are 82-byte NUL-terminated
# ASCII fields; they never go to the journal or the world-readable status.
CALL_NUMBER_BYTES = 82
# IBICallCsStatus \u2192 a simple state. MOC is the phone calling, MTC is the
# network calling the phone.
CALL_STATUS = {
    0: ("outgoing", "dialing"), 1: ("outgoing", "alerting"), 2: ("outgoing", "dialing"),
    3: ("outgoing", "active"), 4: ("incoming", "incoming"), 5: ("incoming", "incoming"),
    6: ("incoming", "incoming"), 7: ("incoming", "connecting"), 8: ("incoming", "active"),
    9: ("outgoing", "dialing"), 10: ("incoming", "incoming"), 11: (None, "ended"),
    12: (None, "held"), 13: (None, "active"), 19: (None, "ending"), 20: (None, "ending"),
    21: (None, "ended"),
}
# Ordered by what a person most needs to see when several calls exist.
CALL_PRIORITY = ("incoming", "active", "alerting", "dialing", "connecting", "held", "ending")
# Never dialled from this service: there is no call audio yet, so an
# emergency call would be silent. Turkey's 112 and the common international ones.
EMERGENCY_NUMBERS = {"112", "911", "999", "000", "08", "110", "118", "119", "122", "155", "156", "177"}


def call_number(raw):
    return raw.split(b"\0", 1)[0].decode("ascii", "replace")


def dial_number(text):
    """A number the modem can dial, or None. Spaces, dashes and brackets are dropped."""
    number = "".join(c for c in text if c not in " -().")
    if not 1 <= len(number) <= 40 or not all(c in "0123456789+*#" for c in number):
        return None
    if "+" in number[1:]:
        return None
    return number


def is_emergency(number):
    return number.lstrip("+") in EMERGENCY_NUMBERS


def dial_request(number):
    return [(1, u32(0), 1), (3, u32(0), 1),
            (4, number.encode("ascii").ljust(CALL_NUMBER_BYTES, b"\0"), 1), (6, u32(0), 1)]


def answer_request(call_id):
    return [(1, u32(0), 1), (3, bytes([call_id]), 1)]


DTMF_DIGITS = "0123456789*#ABCD"


def dtmf_start_request(call_id, digit):
    return [(1, u32(0), 1), (3, bytes([call_id]), 1), (4, digit.encode("ascii"), 1)]


def dtmf_stop_request(call_id):
    return [(1, u32(0), 1), (3, bytes([call_id]), 1)]


def release_request(call_id):
    # Group 0: the designated call. The release also rejects a ringing call.
    return [(1, u32(0), 1), (3, u32(0), 1), (4, bytes([call_id]), 1)]


class Calls:
    """The modem's voice calls by call id, from group 2 indications."""

    def __init__(self):
        self.calls = {}

    def update(self, message, fields, now=None):
        """Apply one indication; returns the call when its state changed."""
        call_id = fields.get(2, b"")
        if len(call_id) != 1:
            return None
        call_id = call_id[0]
        call = self.calls.get(call_id)
        before = dict(call) if call else None
        if call is None:
            call = {"id": call_id, "direction": None, "state": None, "number": "",
                    "status": None, "cause": None, "since": now if now is not None else time.time()}
        if message == 775:
            call["direction"] = "incoming"
            call["state"] = call["state"] or "incoming"
            call["number"] = call["number"] or call_number(fields.get(4, b""))
        elif message == 783:
            status = fields.get(3, b"")
            if len(status) != 4:
                return None
            call["status"] = int.from_bytes(status, "little")
            direction, state = CALL_STATUS.get(call["status"], (None, call["state"]))
            call["direction"] = call["direction"] or direction
            call["state"] = state
            call["number"] = call["number"] or call_number(fields.get(5, b""))
        elif message == 772:
            call["state"] = "active"
        elif message == 774:
            call["state"] = "ended"
            cause = fields.get(3, b"")
            call["cause"] = int.from_bytes(cause, "little") if len(cause) == 4 else None
        else:
            return None
        if before is None and call["state"] in ("ended", "ending"):
            # 2-774 also follows a call that 2-783 has already cleared.
            return None
        self.calls[call_id] = call
        if call["state"] == "ended":
            del self.calls[call_id]
        changed = before is None or any(before[k] != call[k] for k in ("state", "direction"))
        return dict(call) if changed else None

    def current(self):
        """The call a person most needs to see, or None."""
        calls = [c for c in self.calls.values() if c["state"] in CALL_PRIORITY]
        return min(calls, key=lambda c: (CALL_PRIORITY.index(c["state"]), c["id"]), default=None)

    def find(self, states):
        return next((c for c in sorted(self.calls.values(), key=lambda c: c["id"])
                     if c["state"] in states), None)
