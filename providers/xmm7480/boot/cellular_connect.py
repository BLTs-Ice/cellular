#!/usr/bin/env python3
"""Bring up the observed D211 Turk Telekom internet PDP and save its IPv4 assignment."""
import argparse
import fcntl
import ipaddress
import json
import os
from pathlib import Path
import select
import stat
import struct
import sys
import tempfile
import time

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import ari
import board
import firmware
from netreg_attrib import registration_request

DEVICE = str(board.RPC)
STATE = Path("/run/d211-pdp.json")
PENDING = Path("/run/d211-pdp-reconnect.json")
APN = b"internet\0"
REPLIES = {(1, 269): 525, (1, 271): 527, (11, 258): 514, (1, 18): 10,
           (7, 283): 539, (7, 280): 536, (3, 258): 514, (3, 259): 515, (3, 264): 520,
           (63, 263): 519, (63, 264): 520}
# This phone's stored baseband activation ticket (iOS CommCenter
# kPostponementTicket/ActivationTicket, DER). Device specific; root only.
TICKET = Path("/var/lib/d211-cellular/activation-ticket.der")
# Settings iOS CommCenter sends at every baseband boot before network attach,
# replayed byte for byte from this phone's iOS 16.7 boot log. None carries a
# device identifier. (group, request, reply, [(tag, hex payload)]). IBI groups
# (3, 7, 10, 15) take TLV version 1, the Csi groups (18, 61) version 0.
IOS_SETTINGS = [
    (18, 264, 520, [(1, "00000000"), (2, "01000000")]),           # IDC control event
    (61, 259, 515, [(1, "02040080")]),                            # accessory state
    (61, 282, 538, [(1, "02040080")]),                            # accessory state (ARTD)
    (61, 262, 518, [(1, "b80b0000")]),                            # SAR wait time 3000 ms
    (61, 260, 516, [(1, "e8030000"), (2, "e8030000"), (3, "ff7f0000")]),  # CLTM
    (61, 266, 522, [(1, "01000000")]),                            # SAR enable
    (61, 268, 524, [(1, "01000000")]),                            # TX state indications
    (7, 264, 520, [(1, "00000000")]),                             # fast dormancy status
    (7, 278, 534, [(2, "00000000")]),                             # AP status
    (7, 275, 531, [(1, "00000000"), (5, "00000000")]),            # cellular switch status
    (7, 274, 530, [(1, "00000000"), (2, "02000000")]),            # APACS data status
    (15, 257, 513, [(1, "00000000"), (3, "01000000"), (4, "0500")]),  # power report config
    # Voice domain preference on E-UTRAN (home and roaming) and IMS status.
    (10, 260, 516, [(1, "00000000"), (3, "00000000"), (5, "01000000"), (6, "03000000"),
                    (7, "00000000"), (9, "01000000"), (10, "03000000")]),
    (10, 257, 513, [(1, "00000000"), (3, "01000000"), (4, "01000000")]),
]


def activate(ctrl, log=print):
    """iOS order: register for activation, issue the stored ticket. Without
    it the modem stays provisioned and its network police drops data once a
    byte budget is used up. Returns False when no ticket is installed."""
    try:
        ticket = firmware.read_activation(TICKET)
    except OSError:
        return False
    except ValueError as error:
        raise RuntimeError("invalid activation ticket") from error
    ctrl.request(63, 263, [(1, b"\x01", 0)])
    manifest = struct.pack("<H", len(ticket)) + ticket
    reply = ctrl.request(63, 264, [(1, manifest + bytes(2050 - len(manifest)), 0)], timeout=10)
    log(f"activation ticket result {number(reply, 1)}")
    return True


def ios_settings(ctrl, log=print):
    sent = 0
    for group, mid, response, tlvs in IOS_SETTINGS:
        REPLIES[group, mid] = response
        version = 0 if group in (18, 61) else 1
        try:
            ctrl.request(group, mid, [(t, bytes.fromhex(v), version) for t, v in tlvs], timeout=3)
            sent += 1
        except (Rejected, RuntimeError, TimeoutError) as exc:
            log(f"iOS setting {group}-{mid}: {exc}")
    return sent


class Rejected(RuntimeError):
    """A request for which the modem returned a negative response."""


def valid_cid(value):
    # IBICallPsPdpContextId is four bytes; all ones denotes no context.
    return type(value) is int and 0 <= value < 0xffffffff


def number(fields, key):
    data = fields.get(key, b"")
    if len(data) != 4:
        raise RuntimeError(f"missing or invalid required TLV {key}")
    return int.from_bytes(data, "little")


def integers(*items):
    return [(key, struct.pack("<I", value), 1) for key, value in items]


def is_internet_apn(value):
    # The LTE activation can return the requested APN with different case.
    return value.rstrip(b"\0").lower() == APN[:-1]


def ipv4_record(record):
    if len(record) != 24 or record[:4] != b"\x01\0\0\0":
        return None
    ip = ipaddress.IPv4Address(record[4:8])
    if ip.is_unspecified or ip.is_multicast or ip.is_loopback or ip.is_reserved:
        return None
    return str(ip)


def activation_dns(fields):
    pco = fields.get(22, b"")
    if fields.get(21) != b"\x01\0\0\0" or len(pco) != 1152:
        return []
    count = struct.unpack_from("<I", pco, 356)[0]
    if count > 2:
        return []
    records = [ipv4_record(pco[360 + i*24:384 + i*24]) for i in range(count)]
    return records if all(records) else []


class Control:
    def __init__(self, fd):
        self.fd = fd
        self.buffer = bytearray()
        self.seq = 0
        self.activations = {}
        self.stopped = set()
        self.watch_stop = False

    def read(self, deadline):
        while True:
            if len(self.buffer) >= 12:
                if self.buffer[:4] != b"\xde\xc0\x7e\xab":
                    raise RuntimeError("invalid ARI stream header")
                length = 12 + (self.buffer[6] >> 1) + (self.buffer[7] << 7)
                if len(self.buffer) >= length:
                    wire = bytes(self.buffer[:length])
                    del self.buffer[:length]
                    pos = 12
                    while pos + 4 <= length:
                        pos += 4 + (wire[pos+2] >> 2) + (wire[pos+3] << 6)
                    if pos != length:
                        raise RuntimeError("invalid ARI TLV bounds")
                    return ari.unpack(wire)
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([self.fd], [], [], remaining)[0]:
                raise TimeoutError("ARI response timed out")
            data = os.read(self.fd, 65536)
            if not data:
                raise RuntimeError("ARI channel disconnected")
            self.buffer.extend(data)

    def receive(self, deadline):
        if time.monotonic() >= deadline:
            raise TimeoutError("ARI transaction timed out")
        frame = self.read(deadline)
        fields = {i: d for i, d, _ in frame["tlvs"]}
        if ((frame["group"], frame["id"]) == (3, 770) and
                all(v == 1 for _, _, v in frame["tlvs"]) and fields.get(1) == bytes(4)):
            cid = number(fields, 2)
            self.stopped.add(cid)
            self.activations.pop(cid, None)
        if (frame["group"], frame["id"]) == (3, 769):
            if all(v == 1 for _, _, v in frame["tlvs"]) and is_internet_apn(fields.get(6, b"")):
                cid = number(fields, 2)
                self.activations[cid] = (number(fields, 4), ipv4_record(fields.get(5, b"")),
                                         activation_dns(fields))
        return frame, fields

    def request(self, group, mid, tlvs=(), timeout=5):
        response = REPLIES[group, mid]
        self.seq = self.seq % 2047 + 1
        if (group, mid) == (1, 18):
            packet = registration_request(self.seq, self.seq, data_activation=True,
                                          data_stopped=self.watch_stop)
        else:
            packet = ari.pack(group, mid, tlvs, seq=self.seq, trx=self.seq)
        if os.write(self.fd, packet) != len(packet):
            raise RuntimeError("incomplete ARI request write")
        deadline = time.monotonic() + timeout
        while True:
            try:
                frame, fields = self.receive(deadline)
            except TimeoutError as exc:
                raise TimeoutError(f"no reply to {group}-{mid} within {timeout}s") from exc
            if frame["trx"] != self.seq:
                continue
            pair = frame["group"], frame["id"]
            if pair == (1, 15):
                raise Rejected(f"modem rejected {group}-{mid}")
            if pair == (group, response):
                if pair == (1, 10):
                    status = fields.get(1, b"")
                    if status != struct.pack("<II", (1 << 26) | (18 << 15), 0):
                        raise RuntimeError("subscription acknowledgement mismatch")
                return fields

    def internet_ipv4(self, cid):
        deadline = time.monotonic() + 20
        while cid not in self.activations:
            try:
                self.receive(deadline)
            except TimeoutError as exc:
                raise TimeoutError("data call accepted, internet activation indication missing") from exc
        status, address, dns = self.activations[cid]
        if status != 0 or address is None:
            raise RuntimeError("expected active IPv4 internet context was not confirmed")
        return address, dns


def ready(ctrl):
    if number(ctrl.request(1, 269), 1) != 4:
        raise RuntimeError("boot state is not ready")
    mode = ctrl.request(1, 271).get(1, b"")
    if len(mode) != 24 or struct.unpack_from("<I", mode, 8)[0] != 1:
        raise RuntimeError("modem is not in NORMAL mode")
    instance = integers((1, 0))
    if number(ctrl.request(11, 258, instance, timeout=12), 3) != 5:
        raise RuntimeError("SIM is not ready")
    ctrl.request(1, 18)
    # iOS activates the baseband and sends its settings before attaching.
    try:
        if activate(ctrl):
            print(f"iOS settings accepted: {ios_settings(ctrl)}/{len(IOS_SETTINGS)}")
    except (Rejected, RuntimeError, TimeoutError) as exc:
        print(f"activation failed: {exc}")

    # The phone's working boot showed 3 before automatic attach, 10 while
    # searching, then 0 on its home network before the internet call.
    reg = ctrl.request(7, 283, instance)
    if number(reg, 6) == 3:
        reply = ctrl.request(7, 280, integers((1, 0), (3, 0)))
        if number(reply, 3) != 0:
            raise RuntimeError("automatic attach rejected")
    deadline = time.monotonic() + 55
    while number(reg, 6) != 0:
        if number(reg, 6) not in (3, 10) or time.monotonic() >= deadline:
            raise RuntimeError("packet registration did not reach the observed home state")
        time.sleep(1)
        reg = ctrl.request(7, 283, instance)
    if number(reg, 13) != 0:
        raise RuntimeError("home-network registration was not confirmed")

def start_context(ctrl):
    # These eight v1 fields match the successful internet request on this
    # phone. The separate IMS call uses other fields and is not requested.
    start = integers((1, 0)) + [(4, APN, 1)] + integers((5, 3), (8, 1), (12, 1),
                                               (20, 1), (23, 1), (31, 0))
    reply = ctrl.request(3, 258, start, timeout=25)
    if number(reply, 3) != 0:
        raise Rejected("internet data call rejected")
    cid = number(reply, 5)
    if not valid_cid(cid):
        raise RuntimeError("invalid internet CID in start reply")
    return cid


def bind_context(ctrl, cid, address, dns):
    reply = ctrl.request(3, 264, integers((1, 0), (3, cid), (4, 0)))
    if number(reply, 3) != 0:
        raise RuntimeError("internet data path setup rejected")
    # /32 describes the local endpoint of a point-to-point link.
    return {"if_id": 0, "cid": cid, "addresses": [{"family": 4, "address": address,
                                                    "prefix": 32}], "dns": dns, "gateway": None}


def establish(ctrl):
    ready(ctrl)
    cid = start_context(ctrl)
    return bind_context(ctrl, cid, *ctrl.internet_ipv4(cid))


def save(path, obj):
    with tempfile.NamedTemporaryFile(dir=path.parent, mode="w", delete=False) as f:
        try:
            json.dump(obj, f)
            f.flush()
            os.replace(f.name, path)
        finally:
            Path(f.name).unlink(missing_ok=True)


def owned_json(path):
    st = path.lstat()
    if not stat.S_ISREG(st.st_mode) or st.st_uid != 0 or st.st_mode & 0o077:
        raise RuntimeError("PDP record does not have the expected private ownership")
    return json.loads(path.read_text())


def reconnect(ctrl):
    # The device-node generation changes when the module is reprobed. A CID
    # from before that point is unsafe to stop as it can now belong to IMS.
    node = os.fstat(ctrl.fd)
    generation = [node.st_dev, node.st_ino, node.st_ctime_ns]
    pending = owned_json(PENDING) if PENDING.exists() else None
    if pending is None:
        old = owned_json(STATE)
        if (STATE.stat().st_mtime_ns < node.st_ctime_ns or old.get("if_id") != 0 or
                not valid_cid(old.get("cid"))):
            raise RuntimeError("stale or invalid internet PDP record")
        pending = {"generation": generation, "phase": "stop", "cid": old["cid"]}
    elif pending["generation"] != generation:
        raise RuntimeError("reconnect checkpoint belongs to a previous modem instance")
    if not valid_cid(pending.get("cid")):
        raise RuntimeError("invalid internet CID in reconnect checkpoint")
    ctrl.watch_stop = True
    ready(ctrl)
    save(PENDING, pending)
    STATE.unlink(missing_ok=True)

    if pending["phase"] == "stop":
        cid = pending["cid"]
        ctrl.stopped.discard(cid)
        reply = ctrl.request(3, 259, integers((1, 0), (3, cid), (5, 0), (6, 255)), timeout=15)
        if number(reply, 3) != 0 or number(reply, 5) != cid:
            raise RuntimeError("stop of saved internet CID was not acknowledged")
        pending.update(phase="stopped")
        save(PENDING, pending)
        deadline = time.monotonic() + 8
        while cid not in ctrl.stopped:
            try:
                ctrl.receive(deadline)
            except TimeoutError:
                # 3-515 already confirmed result=0 for the requested CID.
                print("Internet stop confirmed; unsolicited stop indication not observed.", file=sys.stderr)
                break
    if pending["phase"] == "stopped":
        pending.update(phase="await_start")
        save(PENDING, pending)
        ctrl.activations.clear()
        try:
            cid = start_context(ctrl)
        except Rejected:
            pending.update(phase="stopped")
            save(PENDING, pending)
            raise
        pending.update(phase="activation", cid=cid)
        save(PENDING, pending)
    if pending["phase"] == "await_start":
        raise RuntimeError("previous internet start has unknown result; fresh modem startup required")
    if pending["phase"] == "activation":
        # When activation was lost after a confirmed start, the new CID is
        # known to be ours. A later explicit reconnect can safely stop it.
        try:
            address, dns = ctrl.internet_ipv4(pending["cid"])
        except (OSError, RuntimeError):
            pending.update(phase="stop")
            save(PENDING, pending)
            raise
        pending.update(phase="bind", address=address, dns=dns)
        save(PENDING, pending)
    if pending["phase"] != "bind":
        raise RuntimeError("invalid reconnect checkpoint")
    state = bind_context(ctrl, pending["cid"], pending["address"], pending["dns"])
    save(STATE, state)
    PENDING.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reconnect", action="store_true", help="replace the saved internet PDP")
    args = parser.parse_args()
    if args.reconnect:
        wrapper_lock = os.open("/run/d211-cellular-start.lock", os.O_CREAT | os.O_WRONLY, 0o600)
        fcntl.flock(wrapper_lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    fd = board.open_port(DEVICE)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if args.reconnect:
            reconnect(Control(fd))
            print("Internet PDP reconnected and data path confirmed.")
            return
        if PENDING.exists():
            raise RuntimeError("incomplete reconnect; run cellular_connect.py --reconnect")
        if STATE.exists():
            raise RuntimeError("PDP state already exists for the network configuration step")
        # Reserve a private writable file before starting the transaction.
        with tempfile.NamedTemporaryFile(dir=STATE.parent, mode="w") as f:
            state = establish(Control(fd))
            json.dump(state, f)
            f.flush()
            os.link(f.name, STATE)
        print("Home packet registration, internet PDP and data path confirmed.")
    finally:
        os.close(fd)
        if args.reconnect:
            os.close(wrapper_lock)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError) as exc:
        raise SystemExit(str(exc))
