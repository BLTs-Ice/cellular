#!/usr/bin/env python3
"""Activation ticket replay: message layout and state handling."""
import os
from pathlib import Path
import struct
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480"))
import cellulard as h  # noqa: E402


class FakePort(h.Port):
    def __init__(self, states_after):
        self.sent = []
        self.activation_state = None
        self.states_after = states_after

    def request(self, group, mid, tlvs=(), timeout=5):
        self.sent.append((group, mid, tlvs))
        state = self.states_after.get((group, mid))
        if state is not None:
            self.activation_state = state
        return {1: struct.pack("<I", 0)}

    def receive(self, deadline):
        raise TimeoutError


class ActivationTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.ticket = Path(self.dir.name) / "ticket.der"
        self.uid = 0
        real_stat = os.fstat

        def file_meta(fd):
            info = real_stat(fd)
            return SimpleNamespace(st_uid=self.uid, st_size=info.st_size, st_mode=info.st_mode)

        # Model the owner in a user build without requiring real root access.
        stat_mock = patch.object(h.cc.firmware.os, "fstat", side_effect=file_meta)
        self.addCleanup(self.dir.cleanup)
        stat_mock.start()
        self.addCleanup(stat_mock.stop)
        patcher = patch.object(h, "TICKET", self.ticket)
        patcher.start()
        self.addCleanup(patcher.stop)

    def write_ticket(self, data):
        self.ticket.write_bytes(data)
        self.ticket.chmod(0o600)

    def test_invalid_files_do_not_reach_the_modem(self):
        self.write_ticket(b"fixture")
        port = FakePort({})
        with patch.object(h.cc, "TICKET", self.ticket):
            for uid, mode in ((0, 0o640), (1000, 0o600)):
                self.uid = uid
                self.ticket.chmod(mode)
                self.assertEqual(port.activate(), "invalid-ticket")
                with self.assertRaises(RuntimeError):
                    h.cc.activate(port)
            self.uid = 0
            self.ticket.rename(self.ticket.with_suffix(".original"))
            self.ticket.symlink_to(self.ticket.with_suffix(".original"))
            self.assertEqual(port.activate(), "no-ticket")
            self.assertFalse(h.cc.activate(port))
            self.ticket.unlink()
            os.mkfifo(self.ticket, mode=0o600)
            self.assertEqual(port.activate(), "invalid-ticket")
            self.assertEqual(port.sent, [])

    def test_no_ticket_sends_nothing(self):
        port = FakePort({})
        self.assertEqual(port.activate(), "no-ticket")
        self.assertEqual(port.sent, [])

    def test_ticket_is_length_prefixed_and_padded_like_ios(self):
        ticket = b"\x30\x82\x02\xaa" + bytes(range(256)) * 2 + b"\x01\x02"
        self.write_ticket(ticket)
        port = FakePort({(63, 263): 1, (63, 264): 0})
        self.assertEqual(port.activate(), "active")
        self.assertEqual([(g, m) for g, m, _ in port.sent], [(63, 263), (63, 264)])
        self.assertEqual(port.sent[0][2], [(1, b"\x01", 0)])
        tag, manifest, version = port.sent[1][2][0]
        self.assertEqual((tag, version, len(manifest)), (1, 0, 2050))
        self.assertEqual(struct.unpack_from("<H", manifest)[0], len(ticket))
        self.assertEqual(manifest[2:2 + len(ticket)], ticket)
        self.assertEqual(manifest[2 + len(ticket):], bytes(2050 - 2 - len(ticket)))

    def test_already_activated_skips_ticket(self):
        self.write_ticket(b"\x30\x00")
        port = FakePort({(63, 263): 0})
        self.assertEqual(port.activate(), "active")
        self.assertEqual([(g, m) for g, m, _ in port.sent], [(63, 263)])

    def test_rejected_ticket_reports_restricted(self):
        self.write_ticket(b"\x30\x00")
        port = FakePort({(63, 263): 1})
        self.assertEqual(port.activate(), "restricted")

    def test_oversized_ticket_is_not_sent(self):
        self.write_ticket(bytes(2049))
        port = FakePort({})
        self.assertEqual(port.activate(), "invalid-ticket")
        self.assertEqual(port.sent, [])

    def test_indication_is_subscribed(self):
        self.assertIn((63, 775), h.INDICATIONS)
        self.assertEqual(h.cc.REPLIES[63, 264], 520)


if __name__ == "__main__":
    unittest.main()
