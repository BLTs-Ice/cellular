#!/usr/bin/env python3
"""Incoming SMS: stored before the modem is acknowledged, never logged in clear."""
import contextlib
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480"))
import cellulard as h  # noqa: E402
import telephony as t  # noqa: E402

NUMBER = "+12025550101"
TEXT = "Secret code 482913"


def incoming_fields():
    tpdu = bytes([0x04]) + t.encode_address(NUMBER) + bytes([0, 0]) \
        + bytes.fromhex("62211131040321") + bytes([len(TEXT)]) + t.pack7(t.gsm7_septets(TEXT))
    smsc = bytes.fromhex("0791") + bytes(6)
    sms_data = (bytes([3, 0, 0, 0, len(smsc) + len(tpdu)]) + smsc + tpdu).ljust(t.SMS_DATA_LEN, b"\0")
    return {1: bytes(4), 2: b"\x07", 3: bytes(4), 5: sms_data, 8: bytes(4)}


class SmsTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.spool = Path(self.dir.name) / "incoming"
        patcher = patch.object(h, "SMS_SPOOL", self.spool)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.service = h.Service.__new__(h.Service)
        self.service.sms_acks = []

    def receive(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), patch.object(h.pwd, "getpwnam", side_effect=KeyError):
            self.service.sms_incoming(incoming_fields())
        return out.getvalue()

    def test_spooled_and_ack_queued(self):
        log = self.receive()
        (path,) = self.spool.iterdir()
        record = json.loads(path.read_text())
        self.assertEqual(record["sms"]["sender"], NUMBER)
        self.assertEqual(record["sms"]["text"], TEXT)
        self.assertEqual(self.service.sms_acks, [(b"\x07", bytes(4))])
        self.assertIn("decoded=deliver", log)

    def test_log_has_no_number_or_text(self):
        log = self.receive()
        self.assertNotIn("2025550101", log)
        self.assertNotIn("482913", log)

    def test_spool_failure_leaves_message_unacknowledged(self):
        self.spool.parent.chmod(0o500)
        self.addCleanup(self.spool.parent.chmod, 0o700)
        log = self.receive()
        self.assertEqual(self.service.sms_acks, [])
        self.assertIn("store=error", log)

    def test_failed_group_access_leaves_message_unacknowledged(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), patch.object(h.pwd, "getpwnam") as user, \
                patch.object(t.os, "fchown"), patch.object(t.os, "fchmod", side_effect=PermissionError), \
                patch.object(self.service, "emit") as emit:
            user.return_value.pw_gid = self.spool.parent.stat().st_gid
            self.service.sms_incoming(incoming_fields())
        emit.assert_not_called()
        self.assertEqual(self.service.sms_acks, [])
        self.assertEqual(list(self.spool.iterdir()), [])
        self.assertIn("store=error", out.getvalue())
        self.assertNotIn(TEXT, out.getvalue())


if __name__ == "__main__":
    unittest.main()


class SendTest(unittest.TestCase):
    class Port:
        def __init__(self, results):
            self.sent = []
            self.results = list(results)

        def request(self, group, mid, tlvs=(), timeout=5):
            self.sent.append((group, mid, dict((tag, value) for tag, value, _ in tlvs)))
            return {3: t.u32(self.results.pop(0)), 4: bytes([len(self.sent), 0])}

    def service(self, results):
        s = h.Service.__new__(h.Service)
        s.port = self.Port(results)
        s.smsc = b"+12025550100".ljust(23, b"\0")
        return s

    def send(self, s, number, text):
        with contextlib.redirect_stdout(io.StringIO()) as out:
            answer = s.send_sms(number, text)
        return answer, out.getvalue()

    def test_single_part(self):
        s = self.service([0])
        answer, log = self.send(s, NUMBER, TEXT)
        ((group, mid, fields),) = s.port.sent
        self.assertEqual((group, mid), (4, 262))
        self.assertEqual(t.tpdu_from_sms_data(fields[3]), t.encode_submit(NUMBER, TEXT)[0])
        self.assertEqual(fields[3][5:13].hex(), "07912120550501f0")
        self.assertEqual(answer, "reference=1")
        self.assertNotIn("482913", log)
        self.assertNotIn("2025550101", log)

    def test_long_message_sends_each_part(self):
        s = self.service([0, 0])
        answer, _ = self.send(s, NUMBER, "x" * 200)
        self.assertEqual(len(s.port.sent), 2)
        self.assertEqual(answer, "reference=1,2")

    def test_command_keeps_base64_case(self):
        s = self.service([0])
        s.state = {"data_wanted": False}
        import base64
        encoded = base64.b64encode(b"Omarchy iPhone test").decode()
        with contextlib.redirect_stdout(io.StringIO()), patch.object(h.Service, "publish"):
            s.command(["SMS-SEND", NUMBER, encoded])
        fields = s.port.sent[0][2]
        self.assertEqual(t.tpdu_from_sms_data(fields[3]),
                         t.encode_submit(NUMBER, "Omarchy iPhone test")[0])

    def test_541_counts_as_sent(self):
        s = self.service([541])
        answer, _ = self.send(s, NUMBER, TEXT)
        self.assertEqual(answer, "reference=1")
        self.assertEqual(s.port.sent[0][2][3][0], 5)

    def test_failure_stops_and_raises(self):
        s = self.service([5, 0])
        with self.assertRaises(RuntimeError), contextlib.redirect_stdout(io.StringIO()):
            s.send_sms(NUMBER, "x" * 200)
        self.assertEqual(len(s.port.sent), 1)
