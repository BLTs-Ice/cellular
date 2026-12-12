"""Cold-start policy tests with a simulated radio, clock and subprocess."""
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480"))
import cellulard as h


class ColdStartTests(unittest.TestCase):
    def setUp(self):
        self.prefs = self.enterContext(patch.object(h, "PREFS"))
        self.enterContext(patch.object(h.cc, "owned_json", side_effect=FileNotFoundError()))
        self.enterContext(patch.object(h.Service, "publish", lambda _: None))
        self.enterContext(patch.object(h.Service, "save_prefs", lambda _: None))
        self.hardware = self.enterContext(patch.object(h.Service, "hardware", return_value=True))
        self.busy = self.enterContext(patch.object(h.Service, "launcher_busy", return_value=False))
        self.node = self.enterContext(patch.object(h.os.path, "exists", return_value=False))
        self.record = self.enterContext(patch.object(h.cc, "STATE"))
        self.record.exists.return_value = False
        self.pending = self.enterContext(patch.object(h.cc, "PENDING"))
        self.pending.exists.return_value = False
        self.clock = self.enterContext(patch.object(h.time, "monotonic", return_value=100))
        self.launch = self.enterContext(patch.object(h.subprocess, "Popen"))
        self.launch.return_value.poll.return_value = None

    def service(self, prefs):
        self.prefs.read_text.return_value = json.dumps(prefs)
        return h.Service()

    def test_only_explicit_preference_on_idle_d211_launches(self):
        for prefs in ({}, {"data": False}, {"data": 1}):
            self.service(prefs).cold_start()
        svc = self.service({"data": True})
        for guard, default in ((self.busy, False), (self.node, False), (self.hardware, True),
                               (self.record.exists, False), (self.pending.exists, False)):
            guard.return_value = not default
            svc.cold_start()
            guard.return_value = default
        svc.stop_book = {"pending": {"cid": 37}}
        svc.cold_start()
        self.launch.assert_not_called()
        svc.stop_book = {}
        svc.cold_start()
        svc.cold_start()
        svc.command(["on"])
        self.launch.assert_called_once()
        self.assertEqual(self.launch.call_args.args[0][-2:], [str(h.LAUNCHER), "--prepare-only"])

    def test_off_during_preparation_keeps_data_off(self):
        svc = self.service({"data": True})
        svc.cold_start()
        self.node.return_value = True  # ARI is still owned by our preparation process.
        with patch.object(h.os, "open", side_effect=AssertionError("early ARI open")):
            svc.attach()
        svc.command(["status"])
        svc.command(["off"])
        self.assertFalse(svc.state["data_wanted"])
        self.launch.return_value.poll.return_value = 0
        svc.cold_start()
        self.assertIsNone(svc.boot_process)
        svc.port, svc.ps_home = Mock(), True
        with patch.object(svc, "data_on") as start:
            svc.retry_data()
            start.assert_not_called()

    def test_backoff_after_failure(self):
        svc = self.service({"data": True})
        self.launch.return_value.poll.return_value = 1
        svc.cold_start()
        svc.cold_start()
        self.assertEqual(svc.boot_retry_at, 160)
        self.clock.return_value = 159
        svc.cold_start()
        self.assertEqual(self.launch.call_count, 1)
        self.clock.return_value = 160
        svc.cold_start()
        svc.cold_start()
        self.assertEqual((self.launch.call_count, svc.boot_retry_at), (2, 280))

    def test_success_hands_data_start_to_the_registered_service(self):
        svc = self.service({"data": True})
        svc.cold_start()
        self.launch.return_value.poll.return_value = 0
        self.node.return_value = True
        svc.cold_start()
        svc.port, svc.ps_home = Mock(), True
        with patch.object(svc, "data_on") as start:
            svc.retry_data()
            start.assert_called_once()
        self.launch.assert_called_once()


if __name__ == "__main__":
    unittest.main()
