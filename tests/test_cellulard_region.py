#!/usr/bin/env python3
"""Automatic PRI/GRI load when the modem reports no PRI."""
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480"))
import cellulard as h  # noqa: E402


class FakePort:
    def __init__(self, pri_loaded):
        self.pri_loaded = pri_loaded
        self.pri_probed = False
        self.sent = []

    def request(self, group, mid, tlvs=(), timeout=5):
        self.sent.append((group, mid))
        return {}

    def wait_activation_state(self, want, timeout):
        pass


class RegionTest(unittest.TestCase):
    def service(self, port):
        with patch.object(h.Service, "publish"):
            s = h.Service.__new__(h.Service)
        s.port = port
        s.region_tried = 0
        s.region_at = 0.0
        s.starting_cid = None
        s.calls = []
        s.load_region = lambda: s.calls.append("yukle") or "ok"
        return s

    def run_once(self, s):
        with patch.object(h.Service, "closing", new=False):
            s.maybe_load_region()

    def test_loads_when_pri_missing(self):
        s = self.service(FakePort(False))
        self.run_once(s)
        self.assertEqual(s.calls, ["yukle"])

    def test_skips_when_pri_present(self):
        s = self.service(FakePort(True))
        self.run_once(s)
        self.assertEqual(s.calls, [])

    def test_unknown_state_probes_once(self):
        port = FakePort(None)
        s = self.service(port)
        self.run_once(s)
        self.run_once(s)
        self.assertEqual(port.sent, [(63, 263)])
        self.assertEqual(s.calls, [])

    def test_gives_up_after_three_attempts(self):
        s = self.service(FakePort(False))
        s.region_tried = 3
        self.run_once(s)
        self.assertEqual(s.calls, [])

    def test_waits_while_data_is_starting(self):
        s = self.service(FakePort(False))
        s.starting_cid = 1
        self.run_once(s)
        self.assertEqual(s.calls, [])


if __name__ == "__main__":
    unittest.main()
