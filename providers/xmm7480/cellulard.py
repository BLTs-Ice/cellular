#!/usr/bin/env python3
"""D211 mobile data status and control service for the Omarchy A shell.

The service is the only user of the ARI port while it holds it. It publishes
the modem state to /run/d211-cellular/status.json for the shell and takes
commands ("data on", "data off", "lte on", "3g off", ...) on a Unix socket
that only root and the desktop user's group can open.
"""
import base64
import fcntl
import grp
import importlib
import json
import os
from pathlib import Path
import plistlib
import re
import pwd
import select
import socket
import struct
import subprocess
import sys
import tempfile
import time

BOOT = (Path(__file__).resolve().parent / "boot").resolve()
WORK = BOOT
LAUNCHER = BOOT / "cellular-start"
LAUNCH_LOCK = Path("/run/d211-cellular-start.lock")
sys.path.insert(0, str(WORK))
import ari  # noqa: E402
import cellular_connect as cc  # noqa: E402
# -I leaves the script's own directory off sys.path; telephony.py sits beside it.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import telephony  # noqa: E402
import board  # noqa: E402

RUN = Path("/run/d211-cellular")
STATUS = RUN / "status.json"
SOCKET = RUN / "control.sock"
STOP_STATE = RUN / "pdp-stop.json"
STOP_WAIT = "waiting_previous_close"
PREFS = Path("/var/lib/d211-cellular/settings.json")
# This phone's stored baseband activation ticket (iOS CommCenter
# kPostponementTicket/ActivationTicket, DER). Device specific; root only.
PRI_DIR = Path("/var/lib/d211-cellular/default-bundle")
# IBIPriGriWriteResp: 7 written, 14/15/16 written (variants), 0 accepted.
PRI_OK = (0, 7, 14, 15, 16)
PRI = (board.detect() or {}).get("pri", "overrides_D201_D211")
PRI_FILES = {"pri": (PRI + ".der.pri", PRI + ".plist"),
             "gri": ("global_setting_B.gri", "common.plist")}
TICKET = Path("/var/lib/d211-cellular/activation-ticket.der")
# Incoming SMS land here before the modem is acknowledged; the user's agent imports them.
SMS_SPOOL = Path("/var/lib/d211-cellular/incoming-sms")
# IBISmsData kind byte for an outgoing SMS-SUBMIT; incoming SMS-DELIVERs carry 3.
# Found by trial (11 Dec 2026): kinds 0-4 are refused locally (97, or 525 without
# an SMSC); kind 5 reached the recipient and a delivery report came back.
SMS_SUBMIT_KIND = 5
# IBISmsSendResult values that mean the network accepted the message. 541 came
# back for the first SMS that was delivered.
SMS_SENT = (0, 541)
ACTIVATION_STATES = {0: "active", 1: "restricted", 2: "not-ready"}
# Settings iOS CommCenter sends at every baseband boot before network attach,
# replayed byte for byte from this phone's iOS 16.7 boot log. None carries a
# device identifier. (group, request, reply, [(tag, hex payload)]).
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
    (3, 307, 563, [(1, "00000000"), (3, "00"), (5, "00"), (6, "000000000000")]),  # Wi-Fi association
    (15, 257, 513, [(1, "00000000"), (3, "01000000"), (4, "0500")]),  # power report config
    # Voice domain preference on E-UTRAN (home and roaming) and the IMS
    # registration status. A voice-centric UE without either may disable LTE.
    (10, 260, 516, [(1, "00000000"), (3, "00000000"), (5, "01000000"), (6, "03000000"),
                    (7, "00000000"), (9, "01000000"), (10, "03000000")]),
    (10, 257, 513, [(1, "00000000"), (3, "01000000"), (4, "01000000")]),
    (61, 277, 533, [(1, "01000000")]),                            # query: RX diversity
    (61, 276, 532, []),                                           # query: carrier aggregation
    (61, 278, 534, []),                                           # query: ARFCN lock
    (61, 281, 537, [(1, "01000000")]),                            # query: ARTD setting
]
PCI = board.PCI
USER = "tablet"
IFACE_LABEL = ":pdp"

# Indications this service listens to: packet registration, data activation
# and stop, radio signal and RAT mode changes.
# 63-775 reports the baseband activation state (0 activated, 1 provisioned).
INDICATIONS = [(7, 769), (3, 769), (3, 770), (9, 772), (8, 770), (63, 775), (33, 769), (33, 771),
               # SMS: incoming, SMSC address, service state.
               (4, 769), (4, 770), (4, 771),
               # Voice calls: incoming, status, connected, disconnected; the network's
               # DTMF start and stop acknowledgements.
               (2, 775), (2, 783), (2, 772), (2, 774), (2, 786), (2, 787),
               # Call audio (CsiIceAud): vocoder, device, tone end, I2S interface state,
               # statistics and distortion. Not 60-785: it carries DTMF digits.
               (60, 776), (60, 777), (60, 779), (60, 782), (60, 783), (60, 784)]
cc.REPLIES.update({(8, 259): 515, (8, 258): 514, (9, 258): 514, (63, 263): 519, (63, 264): 520,
                   (7, 258): 514, (2, 257): 513, (2, 258): 514, (2, 259): 515,
                   (2, 265): 521, (2, 266): 522, (2, 268): 524, (60, 257): 513})
# 9-772 scell_rat and 8-515 pref_rat_list use the same numbering.
RAT_NAMES = {1: "2G", 2: "3G", 3: "4G"}
TT_UMTS = struct.pack("<HHII", 286, 3, 0, 2)  # MCC, MNC, three-digit MNC flag, RAT
RAT_LIMITS = {"2g": (False, False), "3g": (True, False), "4g": (True, True)}



# Every text the service shows to people is English and carries a code, so the
# panels translate it from their own i18n catalogs ("busy.<code>", "error.<code>").
MESSAGES = {
    "preparing": "Preparing the modem",
    "starting": "Starting the modem",
    "connecting": "Connecting",
    "closing": "Turning off",
    "applying_rat": "Applying the network type",
    "loading_region": "Loading the LTE region table",
    "waiting_previous_close": "Waiting for the previous session to close",
    "ipv4_retry_wait": "Waiting to retry over IPv4 after the session closes",
    "stop_incomplete": "The modem stop request was incomplete",
    "stop_refused": "The modem refused to close the session",
    "prepare_failed_retry": "Modem preparation failed (exit %1); retrying in %2 s",
    "prepare_error_retry": "Modem preparation could not start; retrying in %1 s",
    "modem_not_ready": "The modem is not ready",
    "modem_not_connected": "The modem is not connected",
    "rat_refused": "The modem refused the network type",
    "rat_unconfirmed": "The modem did not confirm the network type",
    "activation_missing": "Closed a data call that never reported activation",
    "no_modem": "Compatible modem unavailable on this boot",
    "busy_elsewhere": "Another mobile data operation is running",
    "control_busy": "The modem control channel is not ready or busy",
    "start_failed": "The modem could not be started",
    "previous_unknown": "The previous data call's outcome is unknown",
    "closed_while_connecting": "The data session closed while connecting",
    "ip_failed": "Could not configure the IP address",
    "not_responding": "Mobile data is not responding; reconnecting",
    "session_closed": "The data session closed",
    "bad_text": "The text must be base64-encoded UTF-8",
    "empty_message": "The message is empty",
    "sms_failed": "SMS not sent (part %1 of %2, result %3)",
    "smsc_unreadable": "Could not read the SMS centre address from the SIM",
    "no_call": "There is no call to answer or end",
    "bad_number": "Not a phone number that can be dialled",
    "emergency_unsupported": "Emergency calls are not supported yet; use another phone",
    "answer_failed": "Could not answer the call (result %1, cause %2)",
    "hang_up_failed": "Could not end the call (result %1, cause %2)",
    "dial_failed": "Could not place the call (result %1, cause %2)",
    "bad_dtmf": "Tones must be 1 to 32 of 0-9, *, #, A-D",
    "no_active_call": "There is no connected call to send tones to",
    "dtmf_failed": "Could not send the tone (result %1)",
    "bad_record": "Not a message record name",
    "unknown_command": "Unknown command",
    "unexpected": "%1",
}


class Message(str):
    """English text that remembers its catalog code and parameters."""

    def __new__(cls, code, *params):
        text = MESSAGES[code]
        for i, param in enumerate(params, 1):
            text = text.replace(f"%{i}", str(param))
        self = super().__new__(cls, text)
        self.code = code
        self.params = [str(p) for p in params]
        return self


def describe(exc):
    """The Message an exception carries, or its own text as an uncoded one."""
    if exc.args and isinstance(exc.args[0], Message):
        return exc.args[0]
    return Message("unexpected", str(exc)[:160])


def rat_limit(umts, lte):
    return next((key for key, flags in RAT_LIMITS.items() if flags == (umts, lte)), "custom")


def registration_request(seq, trx, **_):
    params = bytearray(2016)
    struct.pack_into("<II", params, 0, 1, 2)
    for i, (group, mid) in enumerate(INDICATIONS):
        struct.pack_into("<I", params, 8 + 4 * i, (group << 26) | (mid << 15))
    struct.pack_into("<H2xI", params, 2008, len(INDICATIONS), 0x7fffffff)
    return ari.pack(1, 18, [(1, bytes(params), 0)], seq=seq, trx=trx)


# ready() subscribes through cellular_connect; keep all indications above.
cc.registration_request = registration_request


def write_json(path, obj, mode):
    with tempfile.NamedTemporaryFile("w", dir=path.parent, delete=False) as f:
        json.dump(obj, f)
        f.flush()
        os.fchmod(f.fileno(), mode)
    os.replace(f.name, path)


def run(*args, timeout=30):
    return subprocess.run(args, capture_output=True, text=True, timeout=timeout)


def read_request(conn):
    """One bounded UTF-8 line. A stream read can end in the middle of a number."""
    deadline = time.monotonic() + 2
    request = bytearray()
    limit = 65536
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError
        conn.settimeout(remaining)
        chunk = conn.recv(min(4096, limit + 1 - len(request)))
        if not chunk:
            if not request:
                return None
            raise ValueError
        request.extend(chunk)
        if len(request) > limit:
            raise ValueError
        if b"\n" in chunk:
            break
    if request.find(b"\n") != len(request) - 1 or b"\0" in request or b"\r" in request:
        raise ValueError
    words = request.decode("utf-8").split()
    if not words:
        raise ValueError
    return words


def event_line(event):
    return (json.dumps(event, ensure_ascii=False, sort_keys=True) + "\n").encode()


class Port(cc.Control):
    def __init__(self, fd, service):
        super().__init__(fd)
        self.service = service
        node = os.fstat(fd)
        self.generation = (node.st_dev, node.st_ino, node.st_ctime_ns)
        self.accepted_cid = None
        self.activation_timeout = False
        self.other_apns = set()
        self.tt_umts_home = False
        self.activation_state = None
        self.pri_loaded = None
        self.pri_probed = False
        self.pri_status = None
        self.dtmf_acks = []
        self.last_nack = {}
        self.cancel_ipv4_retry()

    def wait_dtmf_ack(self, message, timeout):
        """The network's result for a DTMF start (786) or stop (787), or None."""
        deadline = time.monotonic() + timeout
        while True:
            for i, (got, result) in enumerate(self.dtmf_acks):
                if got == message:
                    del self.dtmf_acks[:i + 1]
                    return result
            try:
                self.receive(deadline)
            except TimeoutError:
                return None

    def wait_activation_state(self, want, timeout):
        deadline = time.monotonic() + timeout
        while self.activation_state not in want:
            try:
                self.receive(deadline)
            except TimeoutError:
                return

    def activate(self):
        """Replay iOS CommCenter's boot order: register for activation, then
        issue the stored ticket. Without it the modem stays provisioned and
        its network police drops data once a byte budget is used up."""
        try:
            ticket = cc.firmware.read_activation(TICKET)
        except OSError:
            return "no-ticket"
        except ValueError:
            return "invalid-ticket"
        result = cc.number(self.request(63, 263, [(1, b"\x01", 0)]), 1)
        self.wait_activation_state((0, 1), 3)
        print(f"cellular-activation event=register result={result} status={self.activation_state}", flush=True)
        if self.activation_state != 0:
            manifest = struct.pack("<H", len(ticket)) + ticket
            manifest += bytes(2050 - len(manifest))
            result = cc.number(self.request(63, 264, [(1, manifest, 0)], timeout=10), 1)
            self.wait_activation_state((0,), 5)
            print(f"cellular-activation event=ticket result={result} status={self.activation_state}", flush=True)
        return ACTIVATION_STATES.get(self.activation_state, f"unknown-{self.activation_state}")

    def ios_settings(self):
        sent = 0
        for group, mid, reply, tlvs in IOS_SETTINGS:
            cc.REPLIES[group, mid] = reply
            try:
                # iOS sends the IBI groups' fields as TLV version 1, the Csi ones as 0.
                version = 0 if group in (18, 61) else 1
                fields = self.request(group, mid, [(t, bytes.fromhex(v), version) for t, v in tlvs],
                                      timeout=3)
            except (cc.Rejected, RuntimeError, TimeoutError) as exc:
                print(f"cellular-ios-settings {group}-{mid} error={str(exc)[:60]}", flush=True)
                continue
            sent += 1
        return sent

    def cancel_ipv4_retry(self):
        self.ipv4_phase = None
        self.ipv4_retry_at = None

    def request(self, group, mid, tlvs=(), timeout=5):
        if (group, mid) == (3, 258):
            ipv4_only = self.ipv4_retry_at is not None
            if ipv4_only and time.monotonic() < self.ipv4_retry_at:
                raise cc.Rejected(Message("ipv4_retry_wait"))
            self.cancel_ipv4_retry()
            if ipv4_only:
                # Keep the installed helper's APN, requested options and response validation.
                tlvs = [(tag, struct.pack("<I", 1) if tag == 5 else value, version)
                        for tag, value, version in tlvs if tag != 12]
                print("cellular-recovery event=ipv4-start-attempt", flush=True)
            elif self.tt_umts_home:
                self.ipv4_phase = "dual"
        return super().request(group, mid, tlvs, timeout)

    def stop(self, cid, trx):
        # The transport packet sequence advances normally. STOP's separate
        # transaction identifier can skip an old, still outstanding reply.
        self.seq = self.seq % 2047 + 1
        packet = ari.pack(3, 259, cc.integers((1, 0), (3, cid), (5, 0), (6, 255)),
                          seq=self.seq, trx=trx)
        if os.write(self.fd, packet) != len(packet):
            raise RuntimeError(Message("stop_incomplete"))
        deadline = time.monotonic() + 15
        while not self.service.closing["confirmed"]:
            frame, _ = self.receive(deadline)
            if frame["trx"] == trx and (frame["group"], frame["id"]) == (1, 15):
                raise cc.Rejected(Message("stop_refused"))

    def receive(self, deadline):
        frame, fields = super().receive(deadline)
        pair = frame["group"], frame["id"]
        if pair in ((2, 786), (2, 787)):
            result = fields.get(4 if pair[1] == 786 else 3, b"")
            self.dtmf_acks.append((pair[1], int.from_bytes(result, "little") if len(result) == 4 else None))
        if pair == (1, 15):
            # A NACK: its status TLV ends with the reason (-71 not present,
            # -81 a mandatory TLV missing, -88 not authorised).
            self.last_nack = fields
        if pair in ((7, 539), (7, 769)):
            # The response and indication carry the same PS/PLMN/roaming fields one tag apart.
            ps, plmn, roaming = (6, 11, 13) if pair == (7, 539) else (5, 10, 12)
            self.tt_umts_home = (fields.get(1) == bytes(4) and fields.get(ps) == bytes(4)
                                 and fields.get(plmn) == TT_UMTS and fields.get(roaming) == bytes(4))
            if not self.tt_umts_home:
                self.cancel_ipv4_retry()
        if pair == (3, 769) and len(fields.get(2, b"")) == 4:
            cid = cc.number(fields, 2)
            # D211 reported this exact status after acknowledging our internet
            # START. It provided neither an APN nor an assigned IP address.
            owned_empty_failure = (
                cc.valid_cid(cid) and cid == self.accepted_cid == self.service.starting_cid
                and len(fields) == len(frame["tlvs"]) and all(v == 1 for _, _, v in frame["tlvs"])
                and fields.get(1) == bytes(4) and fields.get(4) == struct.pack("<I", 1)
                and fields.get(5) == bytes(24) and fields.get(6) == bytes(101)
                and fields.get(16) == struct.pack("<II", 50, 1) and fields.get(17) == b"\xff" * 4
            )
            if owned_empty_failure:
                if self.ipv4_phase == "dual":
                    self.ipv4_phase = "rejected"
            else:
                if not cc.is_internet_apn(fields.get(6, b"")):
                    self.other_apns.add(cid)
                if cid == self.accepted_cid:
                    self.cancel_ipv4_retry()
        if pair == (7, 769):
            # Registration report: CS/PS status and reject causes, RAT, band.
            def num(tag):
                v = fields.get(tag, b"")
                return int.from_bytes(v, "little") if len(v) == 4 else "-"
            plmn = fields.get(10, b"")
            rat = struct.unpack_from("<I", plmn, 8)[0] if len(plmn) == 12 else "-"
            print(f"cellular-registration-report cs={num(2)} cs_cause={num(3)} ps={num(5)} ps_cause={num(6)} "
                  f"ps_error={num(7)} rat={rat} band={num(11)} ps_cause_current={num(17)} "
                  f"ps_internal={num(26)} ims_ps={num(29)}", flush=True)
        if pair[0] == 33 and pair[1] in (769, 771):
            if len(fields.get(2, b"")) == 4:
                self.pri_status = cc.number(fields, 2)
        if pair == (63, 775) and len(fields.get(1, b"")) == 1:
            self.activation_state = fields[1][0]
            if len(fields.get(8, b"")) >= 8:
                self.pri_loaded = fields[8][4:8] != bytes(4)
        if pair == (4, 769):
            self.service.sms_incoming(fields)
        elif pair[0] == 2 and pair[1] in (772, 774, 775, 783):
            self.service.call_indication(pair[1], fields)
        self.service.observe_stop(self, frame, fields)
        self.service.indication(frame, fields)
        return frame, fields


class Service:
    def __init__(self):
        self.port = None
        self.fd = None
        self.retry = 0.0
        self.poll = 0.0
        self.signal_time = 0.0
        self.data_retry_at = 0.0
        self.data_retry_delay = 5
        self.connected_at = 0.0
        self.boot_process = None
        self.boot_retry_at = 0.0
        self.boot_retry_delay = 60
        self.ps_home = False
        self.waiting_for_serving_rat = False
        self.generation = None
        self.seen_cids = set()
        self.reused_cid = False
        self.stop_pending = None
        self.stop_owner = None
        try:
            self.stop_book = cc.owned_json(STOP_STATE)
        except FileNotFoundError:
            self.stop_book = {}
        self.starting_cid = None
        self.start_uncertain = False
        self.health_probe = None
        self.recovery_since = None
        self.recovery_attempts = 0
        self.reset_health()
        prefs = {}
        try:
            prefs = json.loads(PREFS.read_text())
            if not isinstance(prefs, dict):
                prefs = {}
        except (OSError, ValueError):
            pass
        self.state = {
            "hardware": False, "modem": False, "registered": False, "data": False,
            "data_wanted": prefs.get("data") is True, "reachable": None,
            "busy": "", "error": "", "rat": "", "bars": 0, "signal": 0,
            "lte": prefs.get("lte", True) is not False,
            "umts": prefs.get("umts", True) is not False,
            "lte_active": None, "umts_active": None, "gsm_active": None,
            "max_active": None, "radio_error": "", "activation": "",
            "busy_code": "", "busy_arg": [], "error_code": "", "error_arg": [],
            "radio_error_code": "", "radio_error_arg": [],
            # The current voice call without its number: this file is world-readable.
            "call": "idle", "call_id": None,
        }
        self.calls = telephony.Calls()
        self.state["max"] = rat_limit(self.state["umts"], self.state["lte"])
        self.adopt_existing = "data" not in prefs
        self.region_tried = 0
        self.region_at = 0.0
        self.sms_acks = []
        # Open `events` connections; each gets one JSON line per event.
        self.subscribers = []
        self.written = None

    # ------------------------------------------------------------ status
    def publish(self):
        profile = board.detect()
        self.state["hardware"] = profile is not None
        self.state["capabilities"] = board.capabilities(
            profile, bool(self.state.get("ims_supported")) and not getattr(self, "saw_roaming", False))
        if self.state != self.written:
            write_json(STATUS, self.state, 0o644)
            self.written = dict(self.state)

    def set(self, **values):
        for key in ("busy", "error", "radio_error"):
            if key in values:
                value = values[key]
                values[key] = str(value)
                values[key + "_code"] = getattr(value, "code", "")
                values[key + "_arg"] = list(getattr(value, "params", []))
        self.state.update(values)
        self.publish()

    @staticmethod
    def hardware():
        return board.detect() is not None

    @staticmethod
    def launcher_busy():
        try:
            with LAUNCH_LOCK.open("rb") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except FileNotFoundError:
            return False
        except OSError:
            return True
        return False

    def cold_start(self):
        if self.boot_process is not None:
            result = self.boot_process.poll()
            if result is None:
                return
            self.boot_process = None
            self.retry = 0.0
            if result == 0 and os.path.exists(cc.DEVICE):
                self.boot_retry_delay = 60
                self.set(busy="", error="")
                return
            error = ("prepare_failed_retry", result)
        elif (self.port or self.adopt_existing or not self.state["data_wanted"] or
              self.closing or self.start_uncertain or self.starting_cid is not None or
              time.monotonic() < self.boot_retry_at or os.path.exists(cc.DEVICE) or
              cc.STATE.exists() or cc.PENDING.exists() or not self.hardware() or self.launcher_busy()):
            return
        else:
            try:
                # The helper owns its flock and only prepares the radio. The
                # service checks the latest preference before creating a PDP.
                self.boot_process = subprocess.Popen(["timeout", "-k", "5", "420",
                                                     str(LAUNCHER), "--prepare-only"])
            except OSError as exc:
                print(f"cellular-prepare event=not-started cause={exc}", flush=True)
                error = ("prepare_error_retry",)
            else:
                self.set(busy=Message("preparing"), error="")
                return
        self.boot_retry_at = time.monotonic() + self.boot_retry_delay
        if self.state["data_wanted"]:
            self.set(busy="", error=Message(*error, self.boot_retry_delay))
        else:
            self.set(busy="")
        self.boot_retry_delay = min(1800, self.boot_retry_delay * 2)

    def indication(self, frame, fields):
        pair = frame["group"], frame["id"]
        if pair == (9, 772):
            strength = fields.get(2, b"\0")[0]
            top = int.from_bytes(fields.get(4, b"\0\0\0\0")[:4], "little") or 96
            share = min(1.0, strength / top) if strength != 0xff else 0.0
            bars = 4 if share >= .55 else 3 if share >= .35 else 2 if share >= .2 else 1 if share > 0 else 0
            self.signal_time = time.monotonic()
            # A serving-cell signal report can lag a packet registration
            # change. It supplies the bars; 7-539 supplies the data RAT.
            self.set(signal=round(share * 100), bars=bars)
        elif pair == (8, 770):
            self.rat_mode(fields.get(2, b""))
        elif pair in ((3, 769), (3, 770)) and fields.get(1) == bytes(4) and len(fields.get(2, b"")) == 4:
            if not all(v == 1 for _, _, v in frame["tlvs"]):
                return
            cid = cc.number(fields, 2)
            if pair == (3, 770):
                if cid == self.starting_cid:
                    self.starting_cid = None
                if cid == self.saved_cid():
                    self.stop_pending = cid
            elif (cid == self.stop_pending and cc.is_internet_apn(fields.get(6, b""))
                  and fields.get(4) == bytes(4)):
                self.stop_pending = None
        elif pair == (7, 769):
            self.poll = 0.0

    def rat_mode(self, data):
        if len(data) >= 12:
            gsm, umts, lte = struct.unpack_from("<3I", data)
            if self.state["rat"] and not dict(zip(RAT_NAMES.values(), (gsm, umts, lte))).get(self.state["rat"]):
                self.set(rat="")
                self.poll = 0.0
            self.set(gsm_active=bool(gsm), umts_active=bool(umts), lte_active=bool(lte),
                     max_active=rat_limit(bool(umts), bool(lte)) if gsm else "custom")

    # ----------------------------------------------------------- the port
    @property
    def closing(self):
        return self.stop_book.get("pending")

    def save_stop(self, **changes):
        book = dict(self.stop_book, **changes)
        write_json(STOP_STATE, book, 0o600)
        self.stop_book = book

    def observe_stop(self, port, frame, fields):
        pair = frame["group"], frame["id"]
        if pair not in ((3, 515), (3, 770)):
            return
        closing = self.closing
        if (list(port.generation) != self.stop_book.get("generation") or
                fields.get(1) != bytes(4) or not all(v == 1 for _, _, v in frame["tlvs"])):
            return
        changes = {}
        if pair == (3, 515) and len(fields.get(5, b"")) == 4 and len(fields.get(3, b"")) == 4:
            key = str(frame["trx"])
            unanswered = self.stop_book["unanswered"]
            if unanswered.get(key) == cc.number(fields, 5):
                # This transaction's reply has been consumed. Reclaim its
                # number even if a 770 confirmed that STOP earlier.
                changes["unanswered"] = dict(unanswered)
                del changes["unanswered"][key]
                if (closing and port is self.stop_owner and frame["trx"] == closing["trx"] and
                        cc.number(fields, 5) == closing["cid"] and fields[3] == bytes(4)):
                    changes["pending"] = dict(closing, confirmed=True)
        elif (closing and not closing["confirmed"] and pair == (3, 770) and
              fields.get(2) == struct.pack("<I", closing["cid"])):
            changes["pending"] = dict(closing, confirmed=True)
        if changes:
            self.save_stop(**changes)
        if self.closing and self.closing["confirmed"]:
            self.stop_owner = None

    def finish_stop(self):
        # Repeat cleanup on attach: a previous process may have been killed
        # after sending STOP or recording its confirmation, before removing IP.
        self.clear_link()
        self.stop_pending = None
        self.set(data=False)
        if self.closing["confirmed"]:
            if (self.port and self.port.ipv4_phase == "rejected" and self.stop_book.get("activation_recycled")
                    and self.closing["cid"] == self.port.accepted_cid and self.state["data_wanted"]):
                self.port.ipv4_phase = None
                self.port.ipv4_retry_at = time.monotonic() + 12
            self.save_stop(pending=None)
            self.set(error="")
        else:
            self.set(error=Message(STOP_WAIT))

    def attach(self):
        if self.port or self.boot_process is not None or time.monotonic() < self.retry:
            return
        if not os.path.exists(cc.DEVICE):
            self.calls = telephony.Calls()
            self.set(modem=False, registered=False, data=False, bars=0, signal=0, rat="", call="idle", call_id=None)
            self.retry = time.monotonic() + 3
            return
        if self.launcher_busy():
            self.retry = time.monotonic() + 3
            return
        try:
            fd = board.open_port(cc.DEVICE)
        except OSError:
            self.retry = time.monotonic() + 5
            return
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            port = Port(fd, self)
            if list(port.generation) != self.stop_book.get("generation"):
                self.stop_book = {"generation": list(port.generation), "unanswered": {}, "pending": None}
                self.stop_owner = None
                self.end_recovery("modem-renewed")
            if cc.number(port.request(1, 269), 1) != 4:
                raise RuntimeError(Message("modem_not_ready"))
            port.request(1, 18)
            try:
                activation = port.activate()
            except (cc.Rejected, RuntimeError, TimeoutError) as exc:
                activation = "error"
                print(f"cellular-activation event=error cause={str(exc)[:120]}", flush=True)
            self.state["activation"] = activation
            if activation not in ("no-ticket", "invalid-ticket"):
                print(f"cellular-ios-settings total={port.ios_settings()}/{len(IOS_SETTINGS)}", flush=True)
            # Ask for signal reports; the modem answers with indications.
            port.seq = port.seq % 2047 + 1
            os.write(fd, ari.pack(9, 258, cc.integers((1, 0), (2, 1)), seq=port.seq, trx=port.seq))
        except (OSError, RuntimeError):
            os.close(fd)
            self.retry = time.monotonic() + 5
            return
        self.port, self.fd = port, fd
        generation = port.generation
        if generation != self.generation:
            self.generation = generation
            self.waiting_for_serving_rat = False
            self.seen_cids.clear()
            self.reused_cid = False
            self.starting_cid = None
            self.start_uncertain = False
            self.stop_pending = None
        active = not self.closing and STATE_OK(fd)
        if active:
            if not self.connected_at:
                self.connected_at = time.monotonic()
            self.seen_cids.add(self.saved_cid())
            if self.adopt_existing:
                self.set_wanted(True)
        self.set(modem=True, data=active, error="")
        try:
            if self.closing:
                self.seen_cids.add(self.closing["cid"])
                self.finish_stop()
            elif active and not self.state["data_wanted"] and not self.adopt_existing:
                # An off request while the port was disconnected retained
                # the owned PDP record so this attachment can stop it.
                self.data_off()
            self.refresh()
            self.apply_rat()
        except cc.Rejected as exc:
            self.set(radio_error=describe(exc))
        except (OSError, RuntimeError, TimeoutError) as exc:
            self.detach(describe(exc))

    def detach(self, reason=""):
        if self.fd is not None:
            os.close(self.fd)
        self.port = self.fd = None
        self.stop_owner = None
        self.ps_home = False
        self.reset_health()
        self.retry = time.monotonic() + 3
        self.calls = telephony.Calls()
        self.set(modem=False, registered=False, data=False, reachable=None, bars=0, signal=0, rat="",
                 call="idle", call_id=None,
                 gsm_active=None, lte_active=None, umts_active=None, max_active=None,
                 error=reason)

    def refresh(self):
        self.poll = time.monotonic() + 15
        reg = self.port.request(7, 283, cc.integers((1, 0)))
        self.ps_home = cc.number(reg, 6) == 0 and reg.get(13) == bytes(4)
        self.set(registered=cc.number(reg, 6) == 0 or cc.number(reg, 3) == 0)
        status = self.port.request(8, 259, cc.integers((1, 0)))
        self.rat_mode(status.get(3, b""))
        plmn = reg.get(11, b"")
        rat = struct.unpack_from("<I", plmn, 8)[0] if len(plmn) == 12 else 0
        enabled = {1: self.state["gsm_active"], 2: self.state["umts_active"], 3: self.state["lte_active"]}
        self.set(rat=RAT_NAMES[rat] if self.ps_home and enabled.get(rat) else "")
        if self.waiting_for_serving_rat and self.state["rat"]:
            allowed = {1: True, 2: self.state["umts"], 3: self.state["lte"]}
            self.waiting_for_serving_rat = not allowed[rat]
        if time.monotonic() - self.signal_time > 60:
            self.set(bars=0, signal=0)

    def drain(self):
        deadline = time.monotonic() + 0.3
        while True:
            try:
                self.port.receive(deadline)
            except TimeoutError:
                return

    # ------------------------------------------------------------ actions
    def apply_rat(self):
        if not self.port:
            return
        want = (self.state["umts"], self.state["lte"])
        if self.state["gsm_active"] and (self.state["umts_active"], self.state["lte_active"]) == want:
            return
        setting = struct.pack("<5I", 1, 1, int(want[0]), int(want[1]), 0)
        self.set(rat="")
        self.poll = 0.0
        reply = self.port.request(8, 258, cc.integers((1, 0)) + [(3, setting, 1)], timeout=10)
        if cc.number(reply, 3) != 1:
            raise cc.Rejected(Message("rat_refused"))
        status = self.port.request(8, 259, cc.integers((1, 0)))
        actual = status.get(3, b"")
        self.rat_mode(actual)
        if len(actual) < 12 or struct.unpack_from("<3I", actual) != (1, *want):
            raise cc.Rejected(Message("rat_unconfirmed"))
        # The previous serving-cell registration belongs to the old mode.
        # refresh() will confirm the new serving RAT, including a fallback.
        self.ps_home = False
        self.waiting_for_serving_rat = True
        self.end_recovery("rat-changed")
        self.reset_health()
        self.set(reachable=None)

    def rat(self, umts, lte):
        self.state.update(umts=umts, lte=lte, max=rat_limit(umts, lte), radio_error="")
        self.save_prefs()
        self.publish()
        if self.port:
            self.set(busy=Message("applying_rat"))
            try:
                self.apply_rat()
            except (OSError, RuntimeError) as exc:
                self.set(radio_error=describe(exc))
                raise

    def save_prefs(self):
        PREFS.parent.mkdir(parents=True, exist_ok=True)
        prefs = {"lte": self.state["lte"], "umts": self.state["umts"]}
        if not self.adopt_existing:
            prefs["data"] = self.state["data_wanted"]
        write_json(PREFS, prefs, 0o644)

    def set_wanted(self, on):
        self.adopt_existing = False
        if not on:
            self.end_recovery("user-turned-off")
        self.set(data_wanted=on)
        self.save_prefs()

    def saved_cid(self):
        try:
            record = cc.owned_json(cc.STATE)
            return record["cid"] if cc.valid_cid(record.get("cid")) else None
        except (OSError, ValueError, RuntimeError):
            return None

    def wait_for_activation(self, cid, previous_timeout):
        port = self.port
        try:
            return port.internet_ipv4(cid)
        except TimeoutError:
            # Only this call waits for an internet activation. START, bind,
            # registration and IP configuration failures never enter here.
            if previous_timeout:
                self.drain()
                if cid in port.activations:
                    return port.internet_ipv4(cid)
            unanswered = self.stop_book["unanswered"].values()
            if (cid != port.accepted_cid or cid != self.starting_cid or cid in port.other_apns
                    or cid in port.stopped or cid == self.stop_pending or cid in unanswered or None in unanswered
                    or self.closing or self.stop_book.get("activation_recycled") or STATE_OK(self.fd)
                    or not self.state["data_wanted"] or not self.ps_home):
                raise
            if not previous_timeout:
                port.activation_timeout = True
                raise
            self.start_recovery("no-activation-report")
            print("cellular-recovery event=closing-unactivated-call", flush=True)
            self.data_off(activation_recovery=True)
            raise RuntimeError(Message("activation_missing")) from None

    def data_on(self):
        if self.boot_process is not None or (self.port and self.waiting_for_serving_rat):
            return
        if self.closing:
            # Even the no-port bootstrap helper can start a PDP. Give attach
            # a chance to recognize a new device generation before using it.
            if not self.port:
                self.attach()
            if self.closing:
                raise RuntimeError(Message(STOP_WAIT))
        if self.state["data"]:
            return
        if not self.port:
            if not self.hardware():
                raise RuntimeError(Message("no_modem"))
            if self.launcher_busy():
                raise RuntimeError(Message("busy_elsewhere"))
            if os.path.exists(cc.DEVICE):
                self.retry = 0.0
                self.attach()
                if not self.port:
                    raise RuntimeError(Message("control_busy"))
                return self.data_on()
            self.set(busy=Message("starting"))
            # cellular-start boots the modem and starts the session itself.
            result = run(str(LAUNCHER), timeout=420)
            if result.returncode:
                lines = (result.stderr or result.stdout).strip().splitlines()
                # The helper's own words stay in the journal; people see a coded message.
                print(f"cellular-start event=failed output={(lines[-1] if lines else '')[:160]}", flush=True)
                raise RuntimeError(Message("start_failed"))
            self.retry = 0.0
            self.attach()
            return
        if self.port.ipv4_retry_at is not None and time.monotonic() < self.port.ipv4_retry_at:
            self.data_retry_at = max(self.data_retry_at, self.port.ipv4_retry_at)
            return
        self.set(busy=Message("connecting"))
        if not STATE_OK(self.fd):
            self.port.watch_stop = True
            cc.ready(self.port)
            # A failed readiness check did not start another activation wait.
            previous_timeout, self.port.activation_timeout = self.port.activation_timeout, False
            if self.start_uncertain:
                # Only this service could have started a call on this port.
                # A later successful activation for the requested APN can
                # resolve a lost start reply without creating a second PDP.
                active = [cid for cid, (status, addr, _) in self.port.activations.items()
                          if cc.valid_cid(cid) and status == 0 and addr]
                if len(active) != 1:
                    raise RuntimeError(Message("previous_unknown"))
                self.starting_cid = active[0]
                self.start_uncertain = False
            if self.starting_cid is None:
                self.port.accepted_cid = None
                previous_timeout = False
                self.port.other_apns.clear()
                self.port.activations.clear()
                self.port.stopped.clear()
                try:
                    self.starting_cid = cc.start_context(self.port)
                    self.port.accepted_cid = self.starting_cid
                except cc.Rejected:
                    raise
                except (OSError, RuntimeError):
                    self.start_uncertain = True
                    raise
            cid = self.starting_cid
            if cid in self.port.stopped and cid not in self.port.activations:
                self.starting_cid = None
                raise RuntimeError(Message("closed_while_connecting"))
            state = cc.bind_context(self.port, cid, *self.wait_for_activation(cid, previous_timeout))
            if cid not in self.port.activations:
                self.starting_cid = None
                raise RuntimeError(Message("closed_while_connecting"))
            cc.save(cc.STATE, state)
            self.reused_cid = cid in self.seen_cids
            self.seen_cids.add(cid)
            self.starting_cid = None
        result = run(sys.executable, str(WORK / "pdp-ip.py"), "--configure-only", timeout=60)
        if result.returncode:
            print(f"cellular-ip event=failed output={(result.stderr or '').strip()[-160:]}", flush=True)
            raise RuntimeError(Message("ip_failed"))
        self.connected_at = time.monotonic()
        self.reset_health()
        self.set(data=True, reachable=None, error="")

    def reset_health(self):
        # A completed probe from the previous session must not affect a
        # newly active CID, even when the modem assigned the same number.
        self.health_epoch = object()
        self.health_stats = None
        self.health_counts = None
        self.last_rx_change = time.monotonic()
        self.tx_without_rx = False
        self.stall_checks = 0
        self.verified_at = 0.0
        self.sample_at = 0.0
        self.probe_at = 0.0
        self.socket_check_at = 0.0

    def start_recovery(self, reason):
        if self.state["data_wanted"] and self.recovery_since is None:
            self.recovery_since = time.monotonic()
            self.recovery_attempts = 0
            print(f"cellular-recovery event=start cause={reason}", flush=True)

    def end_recovery(self, result):
        if self.port:
            self.port.activation_timeout = False
            self.port.cancel_ipv4_retry()
        if self.stop_book.get("health_recycled") or self.stop_book.get("activation_recycled"):
            self.save_stop(health_recycled=False, activation_recycled=False)
        if self.recovery_since is not None:
            elapsed = round(time.monotonic() - self.recovery_since)
            print(f"cellular-recovery event={result} attempt={self.recovery_attempts} elapsed_s={elapsed}", flush=True)
            self.recovery_since = None

    @staticmethod
    def pending_mobile_tcp():
        # A stuck TX queue may stop incrementing the interface TX counter.
        # Check for real application demand on the PDP address before any
        # active probe. IPv4 sockets can also be represented as IPv4-mapped v6.
        try:
            addr = cc.owned_json(cc.STATE)["addresses"][0]["address"]
            src4 = f"{struct.unpack('=I', socket.inet_aton(addr))[0]:08X}"
            words = struct.unpack("=4I", socket.inet_pton(socket.AF_INET6, "::ffff:" + addr))
            src6 = "".join(f"{word:08X}" for word in words)
        except (OSError, RuntimeError, KeyError, IndexError, TypeError, ValueError):
            return False
        for table, src in (("tcp", src4), ("tcp6", src6)):
            try:
                with (Path("/proc/net") / table).open() as rows:
                    for line in rows:
                        fields = line.split()
                        if len(fields) >= 5 and fields[1].partition(":")[0] == src:
                            if fields[3] == "02" or (fields[3] == "01" and int(fields[4].partition(":")[0], 16)):
                                return True
            except OSError:
                continue
        return False

    def monitor_data(self):
        now = time.monotonic()
        probe = self.health_probe
        result = probe[0].poll() if probe else None
        if result is not None:
            self.health_probe = None
        if not self.state["data"] or not self.port or (now < self.sample_at and result is None):
            return
        self.sample_at = now + 3
        try:
            if self.health_stats is None:
                dev = importlib.import_module("pdp-ip").cellular_interface()
                self.health_stats = Path("/sys/class/net") / dev / "statistics"
            rx, tx = [int((self.health_stats / name).read_text())
                      for name in ("rx_packets", "tx_packets")]
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError):
            self.health_stats = None
            self.set(reachable=None)
            return
        tx_changed = self.health_counts is not None and self.health_counts[1] != tx
        if self.health_counts is None or self.health_counts[0] != rx:
            self.last_rx_change = now
            self.tx_without_rx = False
            self.stall_checks = 0
        elif tx_changed:
            self.tx_without_rx = True
        self.health_counts = rx, tx

        if result is not None and probe[1] is self.health_epoch:
            start_rx, start_tx = probe[2]
            frozen = rx == start_rx and (tx > start_tx or result == 75)
            if result == 0:
                self.verified_at = now
                self.stall_checks = 0
                self.set(reachable=True)
                self.end_recovery("https-verified")
            else:
                self.stall_checks = self.stall_checks + 1 if frozen else 0
                self.set(reachable=False if result == 75 or frozen else None)
            # A failed TLS service with RX still advancing does not justify
            # tearing down a carrier session. Require two frozen probes.
            recycled = self.stop_book.get("health_recycled", False)
            delay = 120 if recycled else 30
            self.probe_at = now + (10 if self.stall_checks == 1 else delay)
            self.tx_without_rx = False
            if self.stall_checks == 2 and recycled:
                print("cellular-recovery event=pdp-kept cause=reconnect-did-not-restore-access", flush=True)
            if self.stall_checks >= 2 and not recycled and self.state["data_wanted"] and self.ps_home:
                self.start_recovery("rx-frozen-in-two-probes")
                try:
                    self.data_off(health_recovery=True)
                except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                    self.set(error=describe(exc))
                else:
                    self.set(error=Message("not_responding"))
                self.schedule_data_retry()
                return

        # Small incoming packets may keep arriving even when HTTPS is broken.
        # Only a successful HTTPS request can renew the access indicator.
        if self.state["reachable"] is True and now - self.verified_at >= 120:
            self.set(reachable=None)
        quiet = now - self.last_rx_change >= 10
        needs_check = self.state["reachable"] is not True
        demand = needs_check and tx_changed
        if ((quiet or needs_check) and not (demand or self.tx_without_rx) and self.health_probe is None
                and now >= max(self.probe_at, self.socket_check_at)):
            self.socket_check_at = now + 10
            pending = self.pending_mobile_tcp()
            demand = needs_check and pending
            self.tx_without_rx = quiet and pending
        suspect = self.tx_without_rx and quiet
        if (self.health_probe is None and now >= self.probe_at and
                (self.probe_at == 0 or self.stall_checks == 1 or suspect or demand or
                 self.stop_book.get("health_recycled"))):
            # Keep checking a replacement PDP until HTTPS works. A verified
            # idle link needs no more probes until there is demand.
            try:
                child = subprocess.Popen([sys.executable, str(WORK / "pdp-ip.py"), "--probe-link"],
                                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            except OSError:
                self.probe_at = now + 30
                self.set(reachable=None)
                return
            self.health_probe = child, self.health_epoch, (rx, tx)

    def schedule_data_retry(self):
        if self.connected_at and time.monotonic() - self.connected_at >= 120:
            self.data_retry_delay = 5
        self.connected_at = 0.0
        self.data_retry_at = time.monotonic() + self.data_retry_delay
        self.data_retry_delay = min(120, 2 * self.data_retry_delay)

    def check_stopped(self):
        if self.closing:
            if self.port and self.closing["confirmed"]:
                try:
                    self.finish_stop()
                except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                    self.set(error=describe(exc))
            return
        cid, self.stop_pending = self.stop_pending, None
        if cid is None or not self.port or not STATE_OK(self.fd) or self.saved_cid() != cid:
            return
        # STOP has no transaction or session generation. When a CID has been
        # reused, a response through its actual cellular address proves that
        # the new session still carries traffic.
        if self.reused_cid and self.state["data"] and self.state["data_wanted"]:
            try:
                if run(sys.executable, str(WORK / "pdp-ip.py"), "--probe-link", timeout=12).returncode == 0:
                    return
            except (OSError, subprocess.TimeoutExpired):
                self.stop_pending = cid
                return
        self.start_recovery("active-pdp-closed")
        self.clear_link()
        self.schedule_data_retry()
        self.set(data=False, error=Message("session_closed"))

    def retry_data(self):
        if (not self.port or self.closing or not self.ps_home or self.waiting_for_serving_rat or
                self.state["data"] or not self.state["data_wanted"] or time.monotonic() < self.data_retry_at or
                (self.start_uncertain and not self.port.activations)):
            return
        if self.recovery_since is not None:
            self.recovery_attempts += 1
        try:
            self.data_on()
        except (OSError, RuntimeError, subprocess.TimeoutExpired) as exc:
            self.schedule_data_retry()
            self.set(error=describe(exc))
            if self.recovery_since is not None:
                wait = round(self.data_retry_at - time.monotonic())
                print(f"cellular-recovery event=attempt-failed attempt={self.recovery_attempts} wait_s={wait}",
                      flush=True)
        else:
            if self.recovery_since is not None and self.state["data"]:
                print(f"cellular-recovery event=pdp-up attempt={self.recovery_attempts}", flush=True)
        finally:
            self.set(busy="")

    def data_off(self, *, health_recovery=False, activation_recovery=False):
        if self.port and not activation_recovery:
            self.port.cancel_ipv4_retry()
        if self.boot_process is not None:
            self.set(data=False, reachable=None)
            return
        if not self.port:
            self.clear_link(forget_pdp=False)
            self.set(data=False)
            return
        if self.closing:
            self.finish_stop()
            return
        cid = self.saved_cid()
        if self.starting_cid is not None:
            cid = self.starting_cid
        elif not STATE_OK(self.fd):
            cid = None
        if cid is None:
            self.clear_link()
            self.set(data=False)
            return

        unanswered = dict(self.stop_book["unanswered"])
        trx = self.port.seq % 2047 + 1
        for _ in range(2047):
            if str(trx) not in unanswered:
                break
            trx = trx % 2047 + 1
        unique = str(trx) not in unanswered
        unanswered[str(trx)] = cid if unique else None
        # Only outstanding replies occupy this bounded 11-bit number space.
        # If all are outstanding, a 770 can still confirm this CID.
        # Journal the one automatic recycle with its STOP intent. A service
        # restart on the same modem must retain the replacement bearer too.
        self.save_stop(pending={"cid": cid, "trx": trx, "confirmed": False}, unanswered=unanswered,
                       health_recycled=health_recovery or self.stop_book.get("health_recycled", False),
                       activation_recycled=activation_recovery or self.stop_book.get("activation_recycled", False))
        self.stop_owner = self.port if unique else None
        self.starting_cid = None
        self.port.activations.pop(cid, None)
        self.set(busy=Message("closing"))
        try:
            self.port.stop(cid, trx)
        except (OSError, RuntimeError) as exc:
            if not self.closing["confirmed"]:
                raise RuntimeError(Message(STOP_WAIT)) from exc
        finally:
            self.finish_stop()
        if self.closing:
            raise RuntimeError(Message(STOP_WAIT))

    def clear_link(self, forget_pdp=True):
        self.reset_health()
        self.set(reachable=None)
        if forget_pdp:
            cc.STATE.unlink(missing_ok=True)
        run(sys.executable, str(WORK / "pdp-ip.py"), "--remove-dns")
        try:
            for link in json.loads(run("ip", "-j", "-4", "addr", "show").stdout or "[]"):
                for addr in link.get("addr_info", []):
                    if addr.get("label", "").endswith(IFACE_LABEL):
                        run("ip", "route", "del", "default", "dev", link["ifname"])
                        run("ip", "-4", "addr", "del", f'{addr["local"]}/{addr["prefixlen"]}',
                            "dev", link["ifname"])
        except ValueError:
            pass

    def command(self, words):
        # Commands are case-insensitive; an SMS's base64 text is not.
        sms = words[:1] and words[0].lower() == "sms-send"
        words = [w.lower() for w in words[:2]] + (words[2:] if sms else [w.lower() for w in words[2:]])
        if words in (["data", "toggle"], ["toggle"]):
            words = ["data", "off" if self.state["data_wanted"] else "on"]
        enable = words in (["data", "on"], ["on"])
        # While data is wanted, retry_data() owns registration, pending
        # calls and backoff. A repeated ON must not start another attempt.
        if enable and self.state["data_wanted"]:
            return
        self.set(error="")
        if enable:
            self.set_wanted(True)
            self.data_retry_delay = 5
            try:
                self.data_on()
            except (OSError, RuntimeError, subprocess.TimeoutExpired):
                self.schedule_data_retry()
                raise
        elif words in (["data", "off"], ["off"]):
            self.set_wanted(False)
            self.data_off()
        elif len(words) == 2 and words[0] in ("lte", "3g") and words[1] in ("on", "off"):
            on = words[1] == "on"
            self.rat(on if words[0] == "3g" else self.state["umts"],
                     on if words[0] == "lte" else self.state["lte"])
        elif len(words) == 2 and words[0] == "max" and words[1] in RAT_LIMITS:
            self.rat(*RAT_LIMITS[words[1]])
        elif len(words) == 3 and words[0] == "sms-send":
            try:
                text = base64.b64decode(words[2], validate=True).decode("utf-8")
            except (ValueError, UnicodeDecodeError):
                raise ValueError(Message("bad_text")) from None
            return self.send_sms(words[1], text)
        elif words == ["sim"]:
            # Diagnostic: SIM, PIN and operator state; never the ICCID or the full IMSI.
            if not self.port:
                raise RuntimeError(Message("modem_not_connected"))
            return self.sim_info()
        elif words[:1] == ["sms-ack"] and len(words) == 2:
            return self.sms_ack(words[1])
        elif words == ["calls"]:
            # The calls with their numbers; the socket is only open to root and the user.
            return json.dumps(sorted(self.calls.calls.values(), key=lambda c: c["id"]))
        elif words[:1] == ["answer"] and len(words) <= 2:
            return self.call_action("answer", words[1:])
        elif words[:1] == ["hang-up"] and len(words) <= 2:
            return self.call_action("hang-up", words[1:])
        elif words[:1] == ["dtmf"] and len(words) == 2:
            return self.dtmf(words[1])
        elif words[:1] == ["dial"] and len(words) == 2:
            return self.dial(words[1])
        elif words == ["status"]:
            pass
        else:
            raise ValueError(Message("unknown_command"))

    def radio_cycle(self):
        """Radio off/on (CsiModeSet AIRPLANE→NORMAL) with activation and the
        iOS settings sent while the radio is off, then attach."""
        if not self.port:
            raise RuntimeError(Message("modem_not_connected"))
        cc.REPLIES[1, 268] = 524
        self.port.request(1, 268, [(1, struct.pack("<I", 2), 0)], timeout=15)
        time.sleep(2)
        activation = self.port.activate()
        sent = self.port.ios_settings()
        self.port.request(1, 268, [(1, struct.pack("<I", 1), 0)], timeout=15)
        time.sleep(2)
        reply = self.port.request(7, 280, cc.integers((1, 0), (3, 0)), timeout=15)
        print(f"cellular-registration event=airplane-cycle activation={activation} settings={sent} "
              f"attach={cc.number(reply, 3)}", flush=True)
        self.poll = 0.0

    def load_region(self):
        """Give the modem the iOS PRI and GRI so it finds Turkey's LTE bands.

        bbboot leaves PRI/GRI unloaded on Linux (63-775 t8 reads 0.0.0), and
        the modem then refuses every LTE band. Returns a short result word."""
        self.region_tried += 1
        self.region_at = time.monotonic() + 1800
        if not (PRI_DIR / PRI_FILES["gri"][0]).exists():
            return "missing-files"
        self.set(busy=Message("loading_region"))
        try:
            pri = self.push_bundle("pri", "2")
            gri = self.push_bundle("gri", "2") if pri in PRI_OK else None
            if gri not in PRI_OK:
                return f"failed pri={pri} gri={gri}"
            self.radio_cycle()
            return "ok"
        finally:
            self.set(busy="")

    def sms_incoming(self, fields):
        """Store an incoming SMS, then queue the modem's acknowledgement.

        The spool write comes first and is synced, so a crash between the
        two leaves the network to resend rather than the message lost."""
        sms_data = fields.get(5, b"")
        record = telephony.raw_record("sms", fields)
        summary = f"size={len(sms_data)}"
        try:
            msg = telephony.decode_tpdu(telephony.tpdu_from_sms_data(sms_data))
        except telephony.PduError:
            summary += " decoded=error"
        else:
            if isinstance(msg, telephony.Deliver):
                record["sms"] = {"sender": msg.sender, "text": msg.text,
                                 "time": msg.time.isoformat(), "alphabet": msg.alphabet,
                                 "part": list(msg.concat) if msg.concat else None}
                summary += f" decoded=deliver alphabet={msg.alphabet} length={len(msg.text)} " \
                           f"part={'/'.join(map(str, msg.concat[1:])) if msg.concat else '1/1'}"
            else:
                record["report"] = {"reference": msg.reference, "status": msg.status,
                                   "delivered": msg.delivered, "final": msg.final,
                                   "time": msg.discharge.isoformat()}
                summary += f" decoded=report status={msg.status}"
        try:
            gid = pwd.getpwnam(USER).pw_gid
        except KeyError:
            gid = None
        try:
            path = telephony.spool_write(SMS_SPOOL, record, gid)
        except OSError as exc:
            # Unacknowledged, the network keeps the message and retries later.
            print(f"cellular-sms event=incoming store=error:{exc}", flush=True)
            return
        tipd = fields.get(2, b"\0")[:1]
        mode = fields.get(8, bytes(4))[:4]
        self.sms_acks.append((tipd, mode))
        print(f"cellular-sms event=incoming {summary}", flush=True)
        self.emit(event="sms", record=Path(path).name)

    def send_sms(self, number, text):
        """Send text to number as one or more SMS-SUBMITs; returns the references."""
        if not self.port:
            raise RuntimeError(Message("modem_not_connected"))
        if not text:
            raise ValueError(Message("empty_message"))
        cc.REPLIES[4, 262] = 518
        self.sms_reference = (getattr(self, "sms_reference", 0) + 1) & 0xFF
        if not getattr(self, "smsc", b"").strip(b"\0"):
            cc.REPLIES[4, 266] = 522
            reply = self.port.request(4, 266, [(1, telephony.u32(0), 1), (3, b"\x01", 1)])
            if cc.number(reply, 3) != 0:
                raise RuntimeError(Message("smsc_unreadable"))
            self.smsc = reply.get(5, b"")
        smsc = telephony.encode_smsc(self.smsc)
        pdus = telephony.encode_submit(number, text, reference=0, report=True,
                                     concat_ref=self.sms_reference)
        references = []
        for i, pdu in enumerate(pdus, 1):
            reply = self.port.request(4, 262, [
                (1, telephony.u32(0), 1),
                (3, telephony.sms_data_for_submit(pdu, SMS_SUBMIT_KIND, smsc), 1),
                (4, telephony.u32(0), 1), (5, telephony.u32(0), 1), (6, b"\0", 1),
                (7, telephony.u32(0), 1), (8, telephony.u32(0), 1),
                (9, struct.pack("<H", self.sms_reference << 8 | i), 1)], timeout=60)
            result = cc.number(reply, 3)
            mr = reply.get(4, b"\0")[0]
            cause = cc.number(reply, 17) if len(reply.get(17, b"")) == 4 else "-"
            print(f"cellular-sms event=send part={i}/{len(pdus)} length={len(text)} "
                  f"result={result} reference={mr} cause={cause}", flush=True)
            if result not in SMS_SENT:
                raise RuntimeError(Message("sms_failed", i, len(pdus), result))
            references.append(str(mr))
        return "reference=" + ",".join(references)

    # ------------------------------------------------------------ events
    def emit(self, **event):
        """Send one event to every `events` connection. The socket is open
        only to root and the user, so events may carry numbers and text; the
        journal never does."""
        line = event_line(event)
        for conn in list(getattr(self, "subscribers", ())):
            try:
                conn.sendall(line)
            except OSError:
                # A full or closed connection is dropped; the agent reconnects
                # and rescans the spool, so nothing depends on this delivery.
                self.subscribers.remove(conn)
                conn.close()

    def sms_ack(self, name):
        """Remove a spool record the user's store has taken."""
        if not re.fullmatch(r"[0-9]{1,24}\.json", name):
            raise ValueError(Message("bad_record"))
        try:
            (SMS_SPOOL / name).unlink()
        except FileNotFoundError:
            pass
        return name

    # ------------------------------------------------------------ calls
    def call_indication(self, message, fields):
        if message == 774:
            # The network's release cause; 2-783 may already have cleared the call.
            cause = fields.get(3, b"")
            print("cellular-call event=disconnected "
                  f"cause={int.from_bytes(cause, 'little') if len(cause) == 4 else None}", flush=True)
        call = self.calls.update(message, fields)
        if call is None:
            return
        # Never the number: only the call's id, direction, state and causes.
        print(f"cellular-call event=state id={call['id']} direction={call['direction']} "
              f"state={call['state']} status={call['status']} cause={call['cause']}", flush=True)
        current = self.calls.current()
        self.set(call=current["state"] if current else "idle", call_id=current["id"] if current else None)
        self.emit(event="call", **{k: call[k] for k in ("id", "direction", "state", "number", "cause")})

    def prepare_call_audio(self):
        """Before a circuit-switched call, as iOS does: TTY off (2-268), then the
        modem's default voice device (60-257 CsiIceAudSetDeviceReq). The modem then
        runs the call's voice on its I2S port (MCA cluster 3) with its own clocks.
        A failure is logged; the call goes ahead without audio."""
        try:
            tty = self.port.request(2, 268, cc.integers((1, 0), (3, 0)))
            device = self.port.request(60, 257, [(1, struct.pack("<H", 0), 0),
                                                 (2, struct.pack("<H", 0), 0)])
        except Exception as error:
            print(f"cellular-call event=audio-setup error={type(error).__name__}", flush=True)
            return
        results = [int.from_bytes(reply.get(1, b""), "little") if len(reply.get(1, b"")) == 4
                   else None for reply in (tty, device)]
        print(f"cellular-call event=audio-setup tty={results[0]} device={results[1]}", flush=True)

    def call_action(self, action, words):
        if not self.port:
            raise RuntimeError(Message("modem_not_connected"))
        states = ("incoming",) if action == "answer" else telephony.CALL_PRIORITY
        if words:
            if not words[0].isdigit() or int(words[0]) not in self.calls.calls:
                raise ValueError(Message("no_call"))
            call = self.calls.calls[int(words[0])]
        else:
            call = self.calls.find(states)
        if call is None:
            raise ValueError(Message("no_call"))
        if action == "answer":
            self.prepare_call_audio()
            reply = self.port.request(2, 259, telephony.answer_request(call["id"]))
            result, cause = reply.get(4, b""), reply.get(5, b"")
        else:
            reply = self.port.request(2, 258, telephony.release_request(call["id"]))
            result, cause = reply.get(5, b""), reply.get(6, b"")
        result = int.from_bytes(result, "little") if len(result) == 4 else None
        cause = int.from_bytes(cause, "little") if len(cause) == 4 else None
        print(f"cellular-call event={action} id={call['id']} result={result} cause={cause}", flush=True)
        if result != 0:
            raise RuntimeError(Message(action.replace("-", "_") + "_failed", result, cause))
        return f"call={call['id']}"

    def dtmf(self, digits):
        """Send tones on the active call. Each digit is held 250 ms after the
        network acknowledges its start, then released, with 100 ms between digits."""
        if not self.port:
            raise RuntimeError(Message("modem_not_connected"))
        digits = digits.upper()
        if not 1 <= len(digits) <= 32 or any(c not in telephony.DTMF_DIGITS for c in digits):
            raise ValueError(Message("bad_dtmf"))
        call = self.calls.find(("active",))
        if call is None:
            raise ValueError(Message("no_active_call"))
        self.port.dtmf_acks = []
        acks = []
        for digit in digits:
            reply = self.port.request(2, 265, telephony.dtmf_start_request(call["id"], digit))
            result = reply.get(5, b"")
            result = int.from_bytes(result, "little") if len(result) == 4 else None
            if result == 0:
                started = self.port.wait_dtmf_ack(786, 2)
                time.sleep(0.25)
                reply = self.port.request(2, 266, telephony.dtmf_stop_request(call["id"]))
                stop = reply.get(4, b"")
                result = int.from_bytes(stop, "little") if len(stop) == 4 else None
                acks.append(f"{started}/{self.port.wait_dtmf_ack(787, 2) if result == 0 else '-'}")
            if result != 0:
                print(f"cellular-call event=dtmf id={call['id']} result={result}", flush=True)
                raise RuntimeError(Message("dtmf_failed", result))
            time.sleep(0.1)
        # The count and the network's start/stop results only: never the digits.
        print(f"cellular-call event=dtmf id={call['id']} count={len(digits)} result=0 "
              f"network={','.join(acks)}", flush=True)
        return f"call={call['id']}"

    def dial(self, text):
        if not self.port:
            raise RuntimeError(Message("modem_not_connected"))
        number = telephony.dial_number(text)
        if number is None:
            raise ValueError(Message("bad_number"))
        if telephony.is_emergency(number):
            print("cellular-call event=dial refused=emergency", flush=True)
            raise ValueError(Message("emergency_unsupported"))
        self.prepare_call_audio()
        reply = self.port.request(2, 257, telephony.dial_request(number), timeout=15)
        call_id, result, cause = reply.get(3, b""), reply.get(4, b""), reply.get(5, b"")
        call_id = call_id[0] if len(call_id) == 1 else None
        result = int.from_bytes(result, "little") if len(result) == 4 else None
        cause = int.from_bytes(cause, "little") if len(cause) == 4 else None
        print(f"cellular-call event=dial id={call_id} result={result} cause={cause}", flush=True)
        if result != 0:
            raise RuntimeError(Message("dial_failed", result, cause))
        return f"call={call_id}"

    def sim_info(self):
        cc.REPLIES[11, 274] = 530
        status = self.port.request(11, 258, cc.integers((1, 0)), timeout=12)

        def read(file_id):
            # IBISimReadFile from the MF (0x7FFF) path; a missing file is not an error.
            path = struct.pack("<H", 0x7FFF).ljust(10, b"\0")
            try:
                reply = self.port.request(11, 274, [(1, bytes(4), 1), (4, b"\0", 1),
                                                    (5, struct.pack("<H", file_id), 1),
                                                    (6, path, 1), (7, bytes(4), 1)])
            except (cc.Rejected, TimeoutError):
                return None
            return telephony.sim_file(reply)
        return telephony.sim_summary(status, read(telephony.EF_AD), read(telephony.EF_SPN))

    def ack_sms(self):
        while self.port and self.sms_acks:
            tipd, mode = self.sms_acks.pop(0)
            port = self.port
            port.seq = port.seq % 2047 + 1
            packet = ari.pack(4, 260, [(1, telephony.u32(0), 1), (3, tipd, 1), (4, telephony.u32(0), 1),
                                       (5, bytes(177), 1), (6, mode, 1)], seq=port.seq, trx=port.seq)
            if os.write(port.fd, packet) != len(packet):
                raise RuntimeError("incomplete SMS acknowledgement")
            print("cellular-sms event=ack", flush=True)

    def maybe_load_region(self):
        if (not self.port or self.region_tried >= 3 or time.monotonic() < self.region_at
                or self.starting_cid is not None or self.closing):
            return
        if self.port.pri_loaded is None and not self.port.pri_probed:
            # Registering for activation makes the modem report 63-775,
            # whose t8 carries the loaded PRI version.
            self.port.pri_probed = True
            self.port.request(63, 263, [(1, b"\x01", 0)])
            self.port.wait_activation_state((0, 1), 3)
        if self.port.pri_loaded is False:
            print(f"cellular-region event=auto result={self.load_region()}", flush=True)

    def push_bundle(self, kind, sig_no):
        """Load a signed Default.bundle PRI or GRI into the modem.

        IBIPriWriteReq_V2 announces size, signature and bundle name; the bytes
        then follow as CsiIceFilerWriteReq chunks on the same TRX, as libARI
        does on iOS. Returns the IBIPriGriWriteResp status, or None."""
        if not self.port:
            raise RuntimeError(Message("modem_not_connected"))
        name, sigs = PRI_FILES[kind]
        data = (PRI_DIR / name).read_bytes()
        with (PRI_DIR / "signatures" / sigs).open("rb") as f:
            sig = plistlib.load(f)[name + sig_no]
        cc.REPLIES[33, 258] = 514
        cc.REPLIES[62, 261] = 517

        def filer_write(chunk, trx):
            # libARI streams a PRI/GRI file as a filer transfer bound to the
            # IBIPriWriteReq_V2 context: every chunk reuses that request's TRX.
            port = self.port
            port.seq = port.seq % 2047 + 1
            packet = ari.pack(62, 261, [(1, struct.pack("<I", len(chunk)), 0),
                                        (2, chunk.ljust(3072, b"\0"), 0)], seq=port.seq, trx=trx)
            if os.write(port.fd, packet) != len(packet):
                raise RuntimeError("incomplete ARI request write")
            deadline = time.monotonic() + 60
            while True:
                frame, fields = port.receive(deadline)
                if frame["trx"] != trx:
                    continue
                if (frame["group"], frame["id"]) == (1, 15):
                    raise cc.Rejected("modem rejected 62-261")
                if (frame["group"], frame["id"]) == (62, 517):
                    return fields

        def stream_unacked(trx):
            # Multi-chunk transfers: the modem acknowledges only at the end,
            # so chunks go back to back on the request's TRX.
            port = self.port
            sent = 0
            for off in range(0, len(data), 3072):
                chunk = data[off:off + 3072]
                port.seq = port.seq % 2047 + 1
                packet = ari.pack(62, 261, [(1, struct.pack("<I", len(chunk)), 0),
                                            (2, chunk.ljust(3072, b"\0"), 0)], seq=port.seq, trx=trx)
                view = memoryview(packet)
                while view:
                    try:
                        view = view[os.write(port.fd, view):]
                    except BlockingIOError:
                        select.select([], [port.fd], [], 1)
                sent += len(chunk)
                if off // 3072 % 16 == 0:
                    print(f"cellular-pri event=progress offset={off}", flush=True)
                time.sleep(0.02)
            print(f"cellular-pri event=transfer sent={sent}", flush=True)
            deadline = time.monotonic() + 120
            codes = []
            while time.monotonic() < deadline:
                try:
                    frame, fields = port.receive(deadline)
                except TimeoutError:
                    break
                pair = (frame["group"], frame["id"])
                if frame["trx"] == trx and pair in ((62, 517), (1, 15)):
                    codes.append(cc.number(fields, 1) if pair == (62, 517) else "nack")
                if pair == (33, 769) or pair == (33, 771):
                    break
            print(f"cellular-pri event=replies count={len(codes)} codes={sorted(set(map(str, codes)))}",
                  flush=True)

        def stream(trx):
            if len(data) > 3072:
                return stream_unacked(trx)
            sent = 0
            for off in range(0, len(data), 3072):
                chunk = data[off:off + 3072]
                started = time.monotonic()
                r = filer_write(chunk, trx)
                code = cc.number(r, 1)
                took = time.monotonic() - started
                if off // 3072 % 16 == 0 or took > 2:
                    print(f"cellular-pri event=progress offset={off} elapsed_s={took:.2f}", flush=True)
                time.sleep(0.05)
                if code:
                    print(f"cellular-pri event=part offset={off} result={code}", flush=True)
                    break
                sent += len(chunk)
            print(f"cellular-pri event=transfer sent={sent}", flush=True)
        reply = self.port.request(33, 258, [
            (1, struct.pack("<I", 0), 1), (3, struct.pack("<I", len(data)), 1),
            (4, struct.pack("<H", len(sig)), 1), (5, sig, 1),
            (6, b"Default\0", 1), (7, struct.pack("<I", 0), 1)], timeout=15)
        pri_trx = self.port.seq
        result = cc.number(reply, 3)
        print(f"cellular-pri event=request file={kind} signature={sig_no} size={len(data)} "
              f"result={result}", flush=True)
        if result not in (0, 7):
            return result
        self.port.pri_status = None
        stream(pri_trx)
        # The outcome arrives as IBIPriWriteStatusInd (33-769 t2).
        deadline = time.monotonic() + 30
        while self.port.pri_status is None and time.monotonic() < deadline:
            try:
                self.port.receive(deadline)
            except TimeoutError:
                break
        self.poll = 0.0
        return self.port.pri_status

    def handle(self, conn):
        try:
            try:
                words = read_request(conn)
            except ValueError:
                conn.sendall(b"error: Invalid command line\n")
                return
            if words is None:
                return
            conn.settimeout(2)
            if words == ["events"]:
                # Replay only to the joining client. The Phone agent and the
                # audio worker can reconnect independently during a call.
                conn.setblocking(False)
                conn.sendall(b"ok\n")
                for call in sorted(self.calls.calls.values(), key=lambda c: c["id"]):
                    event = {k: call[k] for k in ("id", "direction", "state", "number", "cause")}
                    event["event"] = "call"
                    if self.state.get("ims_call") and self.state.get("call_id") == call["id"]:
                        event["bearer"] = self.state["ims_call"]
                    conn.sendall(event_line(event))
                self.subscribers.append(conn)
                conn = None
                return
            try:
                answer = self.command(words)
                reply = f"ok {answer}\n" if answer else "ok\n"
            except (OSError, RuntimeError, ValueError, subprocess.TimeoutExpired) as exc:
                self.set(error=describe(exc))
                reply = f"error: {exc}\n"
                if isinstance(exc, (OSError, TimeoutError)) and self.port and not os.path.exists(cc.DEVICE):
                    self.detach(describe(exc))
            finally:
                self.set(busy=Message("preparing") if self.boot_process is not None
                         and self.state["data_wanted"] else "")
            conn.sendall(reply.encode())
        except OSError:
            pass
        finally:
            if conn is not None:
                conn.close()

    # --------------------------------------------------------------- loop
    def serve(self):
        RUN.mkdir(mode=0o755, exist_ok=True)
        SOCKET.unlink(missing_ok=True)
        server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        server.bind(str(SOCKET))
        os.chown(SOCKET, 0, grp.getgrgid(pwd.getpwnam(USER).pw_gid).gr_gid)
        os.chmod(SOCKET, 0o660)
        server.listen(4)
        self.publish()
        while True:
            self.attach()
            ready = select.select([server] + ([self.fd] if self.port else []), [], [], 3)[0]
            try:
                if self.port and self.fd in ready:
                    self.drain()
                if self.port and time.monotonic() >= self.poll:
                    self.refresh()
                self.maybe_load_region()
                self.ack_sms()
            except (OSError, RuntimeError, TimeoutError) as exc:
                self.detach(describe(exc) if os.path.exists(cc.DEVICE) else "")
            if server in ready:
                conn, _ = server.accept()
                self.handle(conn)
            self.check_stopped()
            self.cold_start()
            self.retry_data()
            self.monitor_data()
            self.publish()


def STATE_OK(fd):
    """True when the saved PDP record is from this modem instance."""
    try:
        record = cc.owned_json(cc.STATE)
        return (record.get("if_id") == 0 and cc.valid_cid(record.get("cid")) and
                cc.STATE.stat().st_mtime_ns >= os.fstat(fd).st_ctime_ns)
    except (OSError, ValueError, RuntimeError):
        return False


if __name__ == "__main__":
    Service().serve()
