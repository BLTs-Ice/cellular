"""An issue report may identify a board but must not expose subscriber data."""
import json
from pathlib import Path
import socket
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "providers/xmm7480"))
import board
import diagnostics


class DiagnosticsTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.run_dir = self.root / "run/d211-cellular"
        self.run_dir.mkdir(parents=True)
        self.snapshot = self.run_dir / "status.json"
        self.peer = self.enterContext(socket.socket(socket.AF_UNIX, socket.SOCK_STREAM))
        self.peer.bind(str(self.run_dir / "control.sock"))
        self.profile = {"compatible": "apple,d211", "networks": ["2g", "3g", "4g"]}
        self.detect = self.enterContext(patch.object(board, "detect", return_value=self.profile))
        self.bound = self.enterContext(patch.object(board, "driver_bound", return_value=True))
        self.node = self.enterContext(patch.object(board, "port_present", side_effect=lambda p: p == board.ROM))

    def test_rom_and_pcm_with_no_network_or_modem_access(self):
        pcm = self.root / "proc/asound/pcm"
        pcm.parent.mkdir(parents=True)
        pcm.write_text("00-04: Baseband (*) :  : playback 1 : capture 1\n")
        with patch.object(board, "open_port", side_effect=AssertionError), \
             patch.object(socket, "socket", side_effect=AssertionError):
            data = diagnostics.report(self.root)
        self.assertEqual(data["port"], "rom")
        self.assertTrue(data["duplex_baseband_pcm"])
        self.assertFalse(data["enabled_marker"])

    def test_runtime_and_strict_output_fields(self):
        self.node.side_effect = lambda p: p == board.RPC
        self.snapshot.write_text(json.dumps({
            "registered": True, "modem": True, "error": "private", "rat": "4G",
            "call_id": 13, "number": "+12025550100", "ims": "wificalling",
            "imsi": "private", "data": "private", "ims_wifi": ["private"]}))
        data = diagnostics.report(self.root)
        self.assertEqual(data["port"], "runtime")
        self.assertEqual(data["service"], {"registered": True, "modem": True,
                                          "rat": "4G", "ims": "wificalling"})
        self.assertNotIn("private", json.dumps(data))

    def test_missing_board_does_not_claim_a_port(self):
        self.detect.return_value = None
        report = diagnostics.report(self.root)
        self.assertEqual(report["networks"], [])
        self.assertEqual(report["port"], "unavailable")
        self.node.assert_not_called()

    def test_stale_or_invalid_status_cannot_look_registered(self):
        for text in ("null", "[]", "{", '{"ims":"private","rat":"private"}', "0" * 70000):
            self.snapshot.write_text(text)
            self.assertEqual(diagnostics.report(self.root)["service"], {})
        (self.run_dir / "control.sock").unlink()
        self.snapshot.write_text('{"registered":true}')
        self.assertFalse(diagnostics.report(self.root)["control_socket"])
        self.assertEqual(diagnostics.report(self.root)["service"], {})
