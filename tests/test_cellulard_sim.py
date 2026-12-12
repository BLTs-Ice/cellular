#!/usr/bin/env python3
"""SIM diagnostics: state, PIN and operator, never the ICCID or the full IMSI."""
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480"))
import cellulard as h  # noqa: E402
import telephony as t  # noqa: E402

# A made-up IMSI 001 01 0123456789 (MCC 001, MNC 01), as EF_IMSI stores it:
# length, then type/parity nibble 9 and the digits in swapped nibbles.
IMSI = bytes([8, 0x09, 0x10, 0x10, 0x10, 0x32, 0x54, 0x76, 0x98])
FAKE_DIGITS = "0123456789"


def u32(value):
    return value.to_bytes(4, "little")


def status(imsi=IMSI):
    return {3: u32(5), 4: u32(2), 15: imsi, 17: u32(1), 19: u32(0),
            21: bytes([3, 3, 10, 10]), 27: u32(0), 28: u32(0), 2: b"ICCID-MUST-NOT-LEAK"}


def read_reply(content):
    return {3: u32(0), 4: len(content).to_bytes(2, "little") + b"\0\0" + content}


class HelperTest(unittest.TestCase):
    def test_operator_code_follows_ef_ad_mnc_length(self):
        self.assertEqual(t.operator_code(IMSI, None), ("001", "01"))
        self.assertEqual(t.operator_code(IMSI, bytes([0, 0, 0, 3])), ("001", "010"))
        self.assertIsNone(t.operator_code(b"\x01", None))

    def test_sim_file(self):
        self.assertEqual(t.sim_file(read_reply(b"\x00Test Net\xff")), b"\x00Test Net\xff")
        self.assertIsNone(t.sim_file({3: u32(1), 4: b"\x01\0\0\0x"}))
        self.assertIsNone(t.sim_file({}))

    def test_summary_has_no_identifiers(self):
        line = t.sim_summary(status(), None, b"\x00Test Net\xff\xff")
        self.assertIn("sim_state=5", line)
        self.assertIn("retries=pin1:3,pin2:3,puk1:10,puk2:10", line)
        self.assertIn("operator=001-01", line)
        self.assertIn("spn=Test_Net", line)
        self.assertNotIn(FAKE_DIGITS, line)
        self.assertNotIn("ICCID", line)


class CommandTest(unittest.TestCase):
    def service(self, replies):
        s = h.Service.__new__(h.Service)
        s.state = {"data_wanted": False}

        class Port:
            sent = []

            def request(self, group, mid, tlvs=(), timeout=5):
                self.sent.append((group, mid, tlvs))
                reply = replies.pop(0)
                if isinstance(reply, Exception):
                    raise reply
                return reply
        s.port = Port()
        return s

    def test_sim_command_reads_status_ad_and_spn(self):
        s = self.service([status(), read_reply(bytes([0, 0, 0, 2])), read_reply(b"\x00Test Net")])
        with patch.object(h.Service, "publish"):
            answer = s.command(["SIM"])
        self.assertEqual([(g, m) for g, m, _ in s.port.sent], [(11, 258), (11, 274), (11, 274)])
        self.assertEqual(s.port.sent[1][2][2][1], h.struct.pack("<H", t.EF_AD))
        self.assertIn("operator=001-01", answer)
        self.assertNotIn(FAKE_DIGITS, answer)

    def test_missing_files_do_not_fail_the_command(self):
        s = self.service([status(), h.cc.Rejected("no file"), TimeoutError()])
        with patch.object(h.Service, "publish"):
            answer = s.command(["sim"])
        self.assertIn("operator=001-01", answer)
        self.assertNotIn("spn=", answer)

    def test_needs_a_modem(self):
        s = self.service([])
        s.port = None
        with patch.object(h.Service, "publish"), self.assertRaises(RuntimeError):
            s.command(["sim"])


if __name__ == "__main__":
    unittest.main()
