#!/usr/bin/env python3
"""SMS PDU coding (3GPP TS 23.040 / 23.038)."""
import datetime as dt
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480"))
import telephony as t


def deliver(sender, dcs, udl, ud, udhi=False):
    first = 0x04 | (0x40 if udhi else 0)
    ts = bytes.fromhex("62211131040340")  # 2026-12-11 13:40:30 +01:00 (4 quarters)
    return bytes([first]) + t.encode_address(sender) + bytes([0, dcs]) + ts + bytes([udl]) + ud


class PduTest(unittest.TestCase):
    def test_reference_deliver(self):
        tpdu = bytes.fromhex("040B911346610089F60000208062917314080CC8F71D14969741F977FD07")
        msg = t.decode_tpdu(tpdu)
        self.assertEqual(msg.sender, "+31641600986")
        self.assertEqual(msg.text, "How are you?")
        # This widely quoted sample's zone byte (0x08) is "-00" under TS 23.040 9.2.3.11.
        self.assertEqual(msg.time, dt.datetime(2002, 8, 26, 19, 37, 41, tzinfo=dt.timezone.utc))
        self.assertEqual(msg.alphabet, "gsm7")

    def test_reference_pack(self):
        septets = t.gsm7_septets("hellohello")
        self.assertEqual(t.pack7(septets).hex().upper(), "E8329BFD4697D9EC37")
        self.assertEqual(t.septets_to_text(t.unpack7(bytes.fromhex("E8329BFD4697D9EC37"), 10)),
                         "hellohello")

    def test_reference_submit(self):
        (pdu,) = t.encode_submit("+46708251358", "hellohello", report=False)
        self.assertEqual(pdu.hex().upper(), "1100" + "0B916407281553F8" + "0000A70A" + "E8329BFD4697D9EC37")

    def test_report_request_sets_srr(self):
        (pdu,) = t.encode_submit("12025550102", "a")
        self.assertEqual(pdu[0], 0x31)
        self.assertEqual(pdu[2:4], bytes([11, 0x81]))

    def test_non_gsm_goes_ucs2(self):
        alphabet, parts = t.split_text("Hello \u2605")
        self.assertEqual((alphabet, len(parts)), ("ucs2", 1))
        (pdu,) = t.encode_submit("+12025550101", "Hello \u2605", report=False)
        self.assertEqual(pdu[pdu.index(0xA7) - 1], 0x08)

    def test_gsm7_extension_counts_double(self):
        self.assertEqual(t.segment_info("\u20ac" * 80), ("gsm7", 1, 160, 160))
        self.assertEqual(t.segment_info("\u20ac" * 81)[1], 2)

    def test_long_gsm7_splits_153(self):
        alphabet, parts = t.split_text("x" * 161)
        self.assertEqual([len(p) for p in parts], [153, 8])
        self.assertEqual(t.segment_info("x" * 161), ("gsm7", 2, 8, 153))

    def test_extension_never_split(self):
        _, parts = t.split_text("x" * 152 + "\u20ac" + "y" * 10)
        self.assertEqual(parts[0], "x" * 152)

    def test_long_ucs2_splits_67(self):
        _, parts = t.split_text("\u015f" * 140)
        self.assertEqual([len(p) for p in parts], [67, 67, 6])

    def test_surrogate_pair_not_split(self):
        _, parts = t.split_text("\u015f" * 66 + "\U0001f600" + "\u015f" * 10)
        self.assertEqual(parts[0], "\u015f" * 66)

    def test_concatenated_round_trip(self):
        text = "Hello world " * 20
        pdus = t.encode_submit("+12025550101", text, concat_ref=7, report=False)
        self.assertEqual(len(pdus), 2)
        asm = t.Assembler()
        done = None
        for pdu in reversed(pdus):
            # Turn the SUBMIT's user data into a DELIVER from the same number.
            vp = pdu.index(0xA7)
            msg = t.decode_tpdu(deliver("+12025550101", pdu[vp - 1], pdu[vp + 1], pdu[vp + 2:], True))
            self.assertEqual(msg.concat[0], 7)
            done = asm.add(msg) or done
        self.assertEqual(done.text, text)
        self.assertEqual(asm.parts, {})

    def test_concatenated_ucs2_round_trip(self):
        text = "See you soon! \u2605 " * 6
        pdus = t.encode_submit("+12025550101", text, concat_ref=9, report=False)
        asm = t.Assembler()
        out = [asm.add(t.decode_tpdu(deliver("+12025550101", 0x08, p[p.index(0xA7) + 1],
                                             p[p.index(0xA7) + 2:], True))) for p in pdus]
        self.assertEqual(out[-1].text, text)
        self.assertTrue(all(o is None for o in out[:-1]))

    def test_turkish_single_shift(self):
        udh = bytes([3, 0x24, 1, 1])  # UDHL 3, IE 0x24 len 1 value Turkish
        septets = [0x1B, 0x67, 0x1B, 0x73, 0x1B, 0x49]
        header = (len(udh) * 8 + 6) // 7
        ud = udh + t.pack7(septets, header * 7 - len(udh) * 8)
        msg = t.decode_tpdu(deliver("+12025550101", 0x00, header + len(septets), ud, True))
        self.assertEqual(msg.text, "\u011f\u015f\u0130")

    def test_turkish_locking_shift(self):
        udh = bytes([3, 0x25, 1, 1])
        septets = [0x07, 0x0C, 0x1D, 0x60, 0x40]
        header = (len(udh) * 8 + 6) // 7
        ud = udh + t.pack7(septets, header * 7 - len(udh) * 8)
        msg = t.decode_tpdu(deliver("+12025550101", 0x00, header + len(septets), ud, True))
        self.assertEqual(msg.text, "\u0131\u011f\u015f\xe7\u0130")

    def test_alphanumeric_sender(self):
        name = t.pack7(t.gsm7_septets("Supsis"))
        tpdu = bytes([0x04, 12, 0xD0]) + name + bytes([0, 0]) + bytes.fromhex("62211131040340") \
            + bytes([2]) + t.pack7(t.gsm7_septets("ok"))
        msg = t.decode_tpdu(tpdu)
        self.assertEqual((msg.sender, msg.text), ("Supsis", "ok"))

    def test_status_report(self):
        ts = bytes.fromhex("62211131040340")
        tpdu = bytes([0x06, 0x2A]) + t.encode_address("+12025550101") + ts + ts + bytes([0x00])
        rep = t.decode_tpdu(tpdu)
        self.assertEqual((rep.reference, rep.recipient, rep.delivered, rep.final),
                         (0x2A, "+12025550101", True, True))
        pending = t.decode_tpdu(tpdu[:-1] + bytes([0x21]))
        self.assertFalse(pending.final)

    def test_turkey_time_zone(self):
        msg = t.decode_tpdu(deliver("+12025550101", 0, 1, b"\x31")[:-9] + bytes.fromhex("62211131040321")
                            + bytes([1]) + t.pack7([0x31]))
        self.assertEqual(msg.time.utcoffset(), dt.timedelta(hours=3))

    def test_truncated_raises(self):
        with self.assertRaises(t.PduError):
            t.decode_tpdu(bytes.fromhex("040B9113466100"))

    def test_invalid_number(self):
        with self.assertRaises(t.PduError):
            t.encode_submit("05abc", "x")

    def test_tpdu_in_sms_data_follows_smsc(self):
        # Layout from a real incoming SMS: 7-octet SMSC, 27-octet TPDU.
        smsc = bytes.fromhex("0791") + bytes(6)
        tpdu = b"\x04" + bytes(26)
        data = (bytes([3, 0, 0, 0, len(smsc) + len(tpdu)]) + smsc + tpdu).ljust(184, b"\0")
        self.assertEqual(t.tpdu_from_sms_data(data), tpdu)
        short_smsc = (bytes([3, 0, 0, 0, 1 + 5, 0]) + b"\x04abcd").ljust(184, b"\0")
        self.assertEqual(t.tpdu_from_sms_data(short_smsc), b"\x04abcd")

    def test_smsc_encoding_matches_incoming(self):
        smsc = t.encode_smsc(b"+12025550100".ljust(23, b"\0"))
        self.assertEqual(smsc.hex(), "07912120550501f0")
        (pdu,) = t.encode_submit("+12025550101", "hi")
        data = t.sms_data_for_submit(pdu, 3, smsc)
        self.assertEqual(data[4:6], bytes([len(smsc) + len(pdu), 7]))
        self.assertEqual(t.tpdu_from_sms_data(data), pdu)

    def test_bad_sms_data_lengths(self):
        with self.assertRaises(t.PduError):
            t.tpdu_from_sms_data(bytes([3, 0, 0, 0, 200, 7]) + bytes(178))

    def test_submit_container_round_trip(self):
        (pdu,) = t.encode_submit("+12025550101", "hi")
        data = t.sms_data_for_submit(pdu, 3)
        self.assertEqual(len(data), 184)
        self.assertEqual(t.tpdu_from_sms_data(data), pdu)


class SpoolTest(unittest.TestCase):
    def test_atomic_json_file(self):
        with tempfile.TemporaryDirectory() as d:
            path = t.spool_write(os.path.join(d, "incoming"), t.raw_record("sms", {5: b"\x01\x02"}))
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            self.assertEqual(path.parent.stat().st_mode & 0o777, 0o700)
            record = json.loads(path.read_text())
            self.assertEqual(record["fields"], {"5": "AQI="})
            self.assertEqual([p.name for p in path.parent.iterdir()], [path.name])

    def test_agent_can_read_records_under_service_umask(self):
        with tempfile.TemporaryDirectory() as d:
            spool = Path(d) / "incoming"
            mask = os.umask(0o077)
            try:
                for kind in ("sms", "report"):
                    with self.subTest(kind=kind):
                        if spool.exists():
                            spool.chmod(0o700)
                        with patch.object(t.os, "fchown") as fchown:
                            path = t.spool_write(spool, {kind: {}}, Path(d).stat().st_gid)
                        fchown.assert_called_once()
                        self.assertEqual(path.stat().st_mode & 0o777, 0o640)
                        self.assertEqual(spool.stat().st_mode & 0o777, 0o750)
                        self.assertEqual(json.loads(path.read_text()), {kind: {}})
            finally:
                os.umask(mask)

    def test_permission_failure_never_publishes_a_record(self):
        with tempfile.TemporaryDirectory() as d:
            spool = Path(d) / "incoming"
            with patch.object(t.os, "fchown"), patch.object(t.os, "fchmod", side_effect=PermissionError):
                with self.assertRaises(PermissionError):
                    t.spool_write(spool, {"sms": {}}, Path(d).stat().st_gid)
            self.assertEqual(list(spool.iterdir()), [])

    def test_existing_directory_gets_the_user_group(self):
        # A directory created by an earlier version was root:root 0750; the
        # user's agent could not list it.
        with tempfile.TemporaryDirectory() as d:
            spool = os.path.join(d, "incoming")
            os.mkdir(spool, 0o700)
            group = os.stat(spool).st_gid + 1
            with patch.object(t.os, "chown") as chown, patch.object(t.os, "fchown") as fchown:
                t.spool_write(spool, t.raw_record("sms", {}), group)
            chown.assert_called_once_with(Path(spool), -1, group)
            self.assertEqual(fchown.call_args.args[1:], (0, group))
            self.assertEqual(os.stat(spool).st_mode & 0o777, 0o750)


if __name__ == "__main__":
    unittest.main()
