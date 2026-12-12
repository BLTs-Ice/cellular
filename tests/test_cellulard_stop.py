"""Run with python -m unittest discover -s cellular -p test_cellulard_stop.py."""
import copy
from pathlib import Path
from types import SimpleNamespace
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480"))
import cellulard as h

CID = 37
ZERO = bytes(4)


def frame(mid, cid=CID, trx=0, result=0, version=1):
    fields = ([(1, 0), (2, cid)] if mid == 770 else [(1, 0), (3, result), (5, cid)])
    wire = h.ari.pack(3, mid, [(k, v.to_bytes(4, "little"), version) for k, v in fields], trx=trx)
    return h.ari.unpack(wire)


class StopTests(unittest.TestCase):
    def setUp(self):
        self.record = {"cid": CID}
        self.cid = CID
        self.ack_stop = False
        self.activation_apn = b"internet"
        self.journal = None
        self.sent = []
        self.starts = []
        self.events = []
        self.node = SimpleNamespace(st_dev=1, st_ino=2, st_ctime_ns=3)
        self.fs = Mock()
        self.fs.unlink.side_effect = lambda **_: setattr(self, "record", None)
        self.enterContext(patch.object(h.cc, "STATE", self.fs))
        self.enterContext(patch.object(h.cc, "owned_json", self.read_json))
        self.enterContext(patch.object(h, "write_json", self.write_json))
        self.enterContext(patch.object(h.Service, "publish", lambda _: None))
        self.enterContext(patch.object(h, "STATE_OK", lambda _: self.record is not None))
        self.enterContext(patch.object(h, "run", return_value=SimpleNamespace(returncode=0, stdout="[]")))
        self.enterContext(patch.object(h.os, "fstat", return_value=self.node))
        self.enterContext(patch.object(h.os, "write", self.send))
        self.enterContext(patch.object(h.Port, "read", self.read_frame))
        self.enterContext(patch.object(h.cc, "ready", lambda _: None))
        self.enterContext(patch.object(h.cc, "save", lambda _, rec: setattr(self, "record", rec)))
        self.refresh = h.Service.refresh
        self.enterContext(patch.object(h.Service, "refresh", lambda _: None))
        self.apply_rat = h.Service.apply_rat
        self.enterContext(patch.object(h.Service, "apply_rat", lambda _: None))
        self.service = self.new_service()
        self.service.port.activations[CID] = (0, "10.0.0.4", [])

    def read_json(self, path):
        obj = self.journal if path == h.STOP_STATE else self.record
        if obj is None:
            raise FileNotFoundError()
        return copy.deepcopy(obj)

    def write_json(self, path, obj, mode):
        self.assertEqual((path, mode), (h.STOP_STATE, 0o600))
        self.journal = copy.deepcopy(obj)

    def read_frame(self, deadline):
        if not self.events:
            raise TimeoutError()
        return self.events.pop(0)

    def send(self, fd, packet):
        msg = h.ari.unpack(packet)
        group, mid, trx = msg["group"], msg["id"], msg["trx"]
        if group == 3:
            self.sent.append((mid, trx))
        if (group, mid) == (1, 269):
            self.events.append(h.ari.unpack(h.ari.pack(1, 525, [(1, (4).to_bytes(4, "little"), 0)], trx=trx)))
        if (group, mid) == (1, 18):
            ack = ((1 << 26) | (18 << 15)).to_bytes(4, "little") + ZERO
            self.events.append(h.ari.unpack(h.ari.pack(1, 10, [(1, ack, 0)], trx=trx)))
        if (group, mid) == (3, 259):
            self.assertEqual(self.journal["pending"]["trx"], trx)
            self.assertEqual(self.journal["pending"]["cid"], self.cid)
            self.assertEqual(dict((k, d) for k, d, _ in msg["tlvs"])[3], self.cid.to_bytes(4, "little"))
            if self.ack_stop:
                self.events.append(frame(515, self.cid, trx))
        if (group, mid) == (3, 258):
            self.starts.append(msg["tlvs"])
            self.events.append(frame(514, self.cid, trx))
            if self.activation_apn is not None:
                self.events.append(self.activation(self.activation_apn))
        if (group, mid) == (3, 264):
            self.events.append(frame(520, trx=trx))
        return len(packet)

    def activation(self, apn):
        fields = [(1, ZERO, 1), (2, self.cid.to_bytes(4, "little"), 1), (4, ZERO, 1),
                  (5, bytes.fromhex("010000000a000005") + bytes(16), 1), (6, apn.ljust(101, b"\0"), 1)]
        return h.ari.unpack(h.ari.pack(3, 769, fields))

    def failed_activation(self, overrides=None, version=1):
        fields = {1: ZERO, 2: self.cid.to_bytes(4, "little"), 4: (1).to_bytes(4, "little"),
                  5: bytes(24), 6: bytes(101), 16: h.struct.pack("<II", 50, 1), 17: bytes([255]) * 4}
        fields.update(overrides or {})
        tlvs = [(tag, value, version) for tag, value in fields.items() if value is not None]
        return h.ari.unpack(h.ari.pack(3, 769, tlvs))

    def new_service(self):
        svc = h.Service()
        svc.adopt_existing = False
        svc.state["data_wanted"] = True
        with patch.object(h.os.path, "exists", return_value=True), patch.object(h.board, "open_port", return_value=9), \
             patch.object(h.fcntl, "flock"):
            svc.attach()
        svc.ps_home = True
        return svc

    def receive(self, msg):
        self.events.append(msg)
        self.service.port.receive(h.time.monotonic() + 1)
        self.service.check_stopped()

    def test_only_internet_activation_completes_start_and_clears_pending_stop(self):
        svc = self.service
        for apn in (b"internet", b"InTeRnEt", b"ims", b"", b"internet.example", b"internet\0ims"):
            with self.subTest(apn=apn):
                self.activation_apn = apn
                self.sent.clear()
                self.record = None
                svc.state["data"] = False
                svc.starting_cid = None
                svc.stop_pending = CID
                if apn in (b"internet", b"InTeRnEt"):
                    svc.data_on()
                    self.assertEqual([mid for mid, _ in self.sent], [258, 264])
                    self.assertEqual(self.record["addresses"][0]["address"], "10.0.0.5")
                    self.assertIsNone(svc.stop_pending)
                else:
                    with self.assertRaisesRegex(TimeoutError, "activation indication missing"):
                        svc.data_on()
                    self.assertEqual([mid for mid, _ in self.sent], [258])
                    self.assertIsNone(self.record)
                    self.assertEqual(svc.stop_pending, CID)

    def test_lost_stop_and_late_ack(self):
        svc = self.service
        with self.assertRaisesRegex(RuntimeError, h.MESSAGES[h.STOP_WAIT]):
            svc.data_off()
        trx = self.sent[-1][1]
        for bad in (frame(515, trx=trx+1), frame(515, cid=31, trx=trx), frame(515, trx=trx, version=0)):
            self.receive(bad)
            svc.retry_data()
        self.assertEqual([mid for mid, _ in self.sent], [259])
        self.assertNotIn(CID, svc.port.activations)
        self.receive(frame(515, trx=trx))
        svc.retry_data()
        self.assertEqual([mid for mid, _ in self.sent], [259, 258, 264])
        self.assertEqual(self.record["addresses"][0]["address"], "10.0.0.5")

    def test_restart_cleans_old_record_and_requires_a_cid_indication(self):
        with self.assertRaises(RuntimeError):
            self.service.data_off()
        self.record = {"cid": CID}  # crash after durable STOP intent, before link cleanup
        self.service = self.new_service()
        self.assertIsNone(self.record)
        self.assertFalse(self.service.state["data"])
        self.receive(frame(515, trx=self.sent[0][1]))
        self.receive(frame(770, cid=31))
        self.service.retry_data()
        self.assertEqual(len(self.sent), 1)
        self.service.state["data_wanted"] = False
        self.receive(frame(770))
        self.service.retry_data()
        self.assertIsNone(self.service.closing)
        self.assertEqual(len(self.sent), 1)

    def test_skips_outstanding_reply_after_cid_reuse(self):
        svc = self.service
        self.events.append(frame(770))
        svc.data_off()
        first = self.sent[-1][1]
        svc.retry_data()
        svc.port.seq = first - 1  # force the normal transaction counter to wrap
        self.events.extend([frame(515, trx=first), frame(515, trx=first+1)])
        svc.data_off()
        self.assertEqual(self.sent[-1], (259, first+1))
        self.assertIsNone(svc.closing)
        self.assertEqual(self.journal["unanswered"], {})

    def test_stalled_replacement_survives_restart_until_verified(self):
        clock = self.enterContext(patch.object(h.time, "monotonic", return_value=100))
        spawn = self.enterContext(patch.object(h.subprocess, "Popen"))
        self.enterContext(patch.object(h.Service, "pending_mobile_tcp", return_value=False))
        spawn.return_value.poll.return_value = 75  # both interface-bound HTTPS endpoints timed out
        stats = Path("/fake/statistics")
        counts = {"rx_packets": "2", "tx_packets": "5"}

        def sample(seconds):
            clock.return_value += seconds
            self.service.health_stats = stats
            with patch.object(Path, "read_text", lambda path: counts[path.name]):
                self.service.monitor_data()

        sample(0)
        sample(3)
        sample(10)
        self.events.append(frame(770))
        sample(3)
        self.assertEqual([mid for mid, _ in self.sent], [259])
        self.assertTrue(self.journal["health_recycled"])
        self.assertIsNone(self.record)
        clock.return_value += 5
        self.service.retry_data()
        replacement = copy.deepcopy(self.record)
        self.assertEqual(replacement["addresses"][0]["address"], "10.0.0.5")
        self.assertIsNone(self.service.state["reachable"])

        # The same live bearer is adopted even if systemd restarts the service.
        self.service = self.new_service()
        sample(0)
        sample(3)
        sample(10)
        sample(3)
        probes = spawn.call_count
        sample(90)
        self.assertEqual(spawn.call_count, probes)
        sample(30)
        self.assertEqual(spawn.call_count, probes + 1)
        sample(3)
        self.assertEqual([mid for mid, _ in self.sent], [259, 258, 264])
        self.assertEqual(self.record, replacement)
        self.assertTrue(self.service.state["data"])
        self.assertIs(self.service.state["reachable"], False)

        sample(120)
        spawn.return_value.poll.return_value = 0
        counts["rx_packets"] = "12"
        sample(3)
        self.assertTrue(self.service.state["reachable"])
        self.assertFalse(self.journal["health_recycled"])
        probes = spawn.call_count
        sample(200)
        sample(200)
        self.assertEqual(spawn.call_count, probes)

    def test_small_incoming_packets_do_not_extend_https_verification(self):
        svc = self.service
        clock = self.enterContext(patch.object(h.time, "monotonic", return_value=100))
        spawn = self.enterContext(patch.object(h.subprocess, "Popen"))
        pending = self.enterContext(patch.object(h.Service, "pending_mobile_tcp", return_value=False))
        counts = {"rx_packets": 4, "tx_packets": 7}
        svc.health_stats = Path("/fake/statistics")
        self.enterContext(patch.object(Path, "read_text", lambda path: str(counts[path.name])))

        def sample(seconds, rx=0, tx=0):
            clock.return_value += seconds
            counts["rx_packets"] += rx
            counts["tx_packets"] += tx
            svc.monitor_data()

        sample(0)
        spawn.return_value.poll.return_value = 0
        sample(3, rx=2)
        self.assertIs(svc.state["reachable"], True)
        for _ in range(41):
            sample(3, rx=1)
        # Unsolicited RX does not prove HTTPS or cause idle network probes.
        self.assertIsNone(svc.state["reachable"])
        self.assertEqual(spawn.call_count, 1)

        pending.return_value = True
        sample(12, rx=1)
        self.assertEqual(spawn.call_count, 2)
        pending.return_value = False
        spawn.return_value.poll.return_value = 75  # two timed-out HTTPS endpoints
        sample(9, rx=1)
        self.assertIs(svc.state["reachable"], False)
        self.assertEqual(svc.stall_checks, 0)
        self.assertTrue(svc.state["data"])

        for _ in range(9):
            sample(3, rx=1, tx=1)
        self.assertEqual(spawn.call_count, 2)
        sample(3, rx=1, tx=1)
        self.assertEqual(spawn.call_count, 3)
        spawn.return_value.poll.return_value = 0
        sample(3, rx=1)
        self.assertIs(svc.state["reachable"], True)
        self.assertEqual(self.sent, [])
        self.assertEqual(self.record, {"cid": CID})

    def test_recycle_marker_preserves_real_stop_and_manual_controls(self):
        svc = self.service
        svc.save_stop(health_recycled=True)
        self.receive(frame(770))
        self.assertFalse(svc.state["data"])
        self.assertIsNone(self.record)
        svc.data_retry_at = 0
        svc.retry_data()
        self.assertTrue(svc.state["data"])
        self.assertTrue(self.journal["health_recycled"])
        with patch.object(svc, "save_prefs"):
            self.events.append(frame(770))
            svc.command(["data", "off"])
            self.assertFalse(svc.state["data_wanted"])
            self.assertFalse(self.journal["health_recycled"])
            svc.command(["data", "on"])
        self.assertTrue(svc.state["data"])
        self.assertEqual([mid for mid, _ in self.sent], [258, 264, 259, 258, 264])

    def test_confirmed_radio_change_and_new_port_rearm_recovery(self):
        svc = self.service
        svc.save_stop(health_recycled=True)
        svc.set(gsm_active=True, umts_active=True, lte_active=True, umts=True, lte=True)
        self.apply_rat(svc)
        self.assertTrue(self.journal["health_recycled"])
        svc.set(lte=False)
        actual = h.struct.pack("<3I", 1, 1, 0)
        with patch.object(svc.port, "request", side_effect=[{3: (1).to_bytes(4, "little")}, {3: actual}]):
            self.apply_rat(svc)
        self.assertFalse(self.journal["health_recycled"])
        svc.save_stop(health_recycled=True)
        self.node.st_ino += 1
        next_generation = self.new_service()
        self.assertFalse(next_generation.stop_book.get("health_recycled"))

    def test_duplicate_on_during_3g_to_4g_keeps_registration_and_retry_guards(self):
        svc = self.service
        svc.set(rat="3G", gsm_active=True, umts_active=True, lte_active=False, umts=True, lte=True)
        mode = h.struct.pack("<3I", 1, 1, 1)
        clock = self.enterContext(patch.object(h.time, "monotonic", return_value=100))
        with patch.object(svc.port, "request", side_effect=[{3: (1).to_bytes(4, "little")}, {3: mode}]):
            self.apply_rat(svc)
        self.assertFalse(svc.ps_home)
        self.assertTrue(svc.state["data"])  # The existing bearer survived the mode command.
        self.receive(frame(770))
        self.assertFalse(svc.state["data"])
        due = svc.data_retry_at
        delay = svc.data_retry_delay

        # The UI can repeat ON while the old bearer has closed and the modem
        # still reports its earlier registration. Reconnect stays scheduled.
        conn = Mock()
        conn.recv.return_value = b"data on\n"
        with patch.object(svc, "save_prefs") as save:
            svc.handle(conn)
            save.assert_not_called()
        conn.sendall.assert_called_once_with(b"ok\n")
        self.assertEqual(svc.state["error"], "The data session closed")
        self.assertEqual((svc.data_retry_at, svc.data_retry_delay), (due, delay))
        self.assertEqual(self.sent, [])
        clock.return_value = due
        svc.retry_data()
        self.assertEqual(self.sent, [])

        # 3G remains a valid serving RAT if LTE is unavailable. A fresh
        # home registration is enough to start a single PDP on this fallback.
        reg = {6: ZERO, 13: ZERO, 11: h.struct.pack("<3I", 286, 3, 2)}
        with patch.object(svc.port, "request", side_effect=[reg, {3: mode}]):
            self.refresh(svc)
        self.assertEqual(svc.state["rat"], "3G")
        svc.command(["on"])
        self.assertEqual(self.sent, [])
        svc.retry_data()
        svc.command(["on"])
        self.assertTrue(svc.state["data"])
        self.assertEqual([mid for mid, _ in self.sent], [258, 264])

    def test_home_registration_waits_for_allowed_serving_rat_after_cap_change(self):
        svc = self.service
        self.record = None
        svc.set(data=False, data_wanted=False, rat="4G", gsm_active=True, umts_active=True,
                lte_active=True, umts=True, lte=False)
        cap = h.struct.pack("<3I", 1, 1, 0)
        previous_cap = h.struct.pack("<3I", 1, 1, 1)
        with patch.object(svc.port, "request", side_effect=[{3: (1).to_bytes(4, "little")}, {3: cap}]):
            self.apply_rat(svc)
        with patch.object(svc, "save_prefs"):
            svc.command(["on"])  # A fresh ON is remembered during this transition too.
        self.assertTrue(svc.state["data_wanted"])
        self.assertEqual(self.sent, [])

        for serving_cell, reported_cap in ((b"", cap), (h.struct.pack("<3I", 286, 3, 3), cap),
                                           (h.struct.pack("<3I", 286, 3, 3), previous_cap)):
            reg = {6: ZERO, 13: ZERO, 11: serving_cell}
            with patch.object(svc.port, "request", side_effect=[reg, {3: reported_cap}]):
                self.refresh(svc)
            self.assertTrue(svc.ps_home)
            svc.retry_data()
            self.assertEqual(self.sent, [])

        reg[11] = h.struct.pack("<3I", 286, 3, 1)  # Allowed 2G fallback.
        with patch.object(svc.port, "request", side_effect=[reg, {3: cap}]):
            self.refresh(svc)
        svc.retry_data()
        self.assertEqual(svc.state["rat"], "2G")
        self.assertTrue(svc.state["data"])
        self.assertEqual([mid for mid, _ in self.sent], [258, 264])

    def test_two_missing_activations_recycle_confirmed_reused_cid_zero_once(self):
        svc = self.service
        self.cid = 0
        self.record = {"cid": 0}
        svc.seen_cids.add(0)
        self.ack_stop = True
        svc.data_off()
        self.assertEqual(self.journal["unanswered"], {})
        svc.save_stop(health_recycled=True)
        self.sent.clear()
        self.activation_apn = None
        self.register_ps(svc)

        svc.retry_data()
        self.assertEqual([mid for mid, _ in self.sent], [258])
        self.ack_stop = False
        svc.data_retry_at = 0
        svc.retry_data()
        self.assertEqual([mid for mid, _ in self.sent], [258, 259])
        self.assertIsNotNone(svc.closing)
        self.assertTrue(self.journal["activation_recycled"])
        self.assertTrue(self.journal["health_recycled"])
        svc.data_retry_at = 0
        svc.retry_data()
        self.assertEqual(len(self.sent), 2)
        self.receive(frame(515, 0, self.sent[-1][1]))
        for _ in range(3):
            svc.data_retry_at = 0
            svc.retry_data()
        self.assertEqual([mid for mid, _ in self.sent], [258, 259, 258])
        self.assertIsNone(self.record)

        self.events.append(self.activation(b"InTeRnEt"))
        svc.data_retry_at = 0
        svc.retry_data()
        self.assertTrue(svc.state["data"])
        self.assertIsNone(svc.state["reachable"])
        self.assertEqual(self.record["cid"], 0)
        self.assertEqual([mid for mid, _ in self.sent], [258, 259, 258, 264])
        self.assertEqual(self.starts[0], self.starts[1])  # A missing indication cannot select IPv4.

    def test_other_timeout_and_late_activation_preserve_accepted_call(self):
        svc = self.service
        self.record = self.activation_apn = None
        svc.set(data=False)
        with self.assertRaises(TimeoutError):
            svc.data_on()
        with patch.object(h.cc, "ready", side_effect=TimeoutError("registration timed out")):
            with self.assertRaisesRegex(TimeoutError, "registration"):
                svc.data_on()
        self.assertEqual([mid for mid, _ in self.sent], [258])
        drain = svc.drain

        def queued_activation():
            self.events.append(self.activation(b"internet"))
            drain()

        with patch.object(svc, "drain", queued_activation):
            svc.data_on()
        self.assertTrue(svc.state["data"])
        self.assertEqual([mid for mid, _ in self.sent], [258, 264])

    def test_registration_failure_between_activation_waits_preserves_first_timeout(self):
        svc = self.service
        self.record = self.activation_apn = None
        self.ack_stop = True
        svc.set(data=False)

        with self.assertRaisesRegex(TimeoutError, "activation indication missing"):
            svc.data_on()
        with patch.object(h.cc, "ready", side_effect=TimeoutError("registration timed out")):
            with self.assertRaisesRegex(TimeoutError, "registration"):
                svc.data_on()
        self.assertEqual([mid for mid, _ in self.sent], [258])

        svc.retry_data()
        self.assertEqual([mid for mid, _ in self.sent], [258, 259])
        self.assertTrue(self.journal["activation_recycled"])

    def test_confirmed_start_then_empty_status_one_recycles_only_once(self):
        svc = self.service
        self.record = None
        self.cid = 0
        self.ack_stop = True
        svc.set(data=False)
        with patch.object(self, "activation", return_value=self.failed_activation()):
            svc.retry_data()
            self.assertEqual([mid for mid, _ in self.sent], [258])
            self.assertNotIn(0, svc.port.other_apns)
            self.assertNotIn(0, svc.port.activations)
            for _ in range(4):
                svc.data_retry_at = 0
                svc.retry_data()
        self.assertTrue(self.journal["activation_recycled"])
        self.assertEqual([mid for mid, _ in self.sent], [258, 259, 258])
        self.assertIsNone(self.record)
        self.assertEqual(self.starts[0], self.starts[1])  # Network identity was not verified.

    def register_ps(self, svc, rat=2, mnc=3, mid=539, roaming=0):
        ps_tag, plmn_tag, roam_tag = (6, 11, 13) if mid == 539 else (5, 10, 12)
        tlvs = h.cc.integers((1, 0), (ps_tag, 0), (roam_tag, roaming))
        tlvs.append((plmn_tag, h.struct.pack("<HHII", 286, mnc, 0, rat), 1))
        self.events.append(h.ari.unpack(h.ari.pack(7, mid, tlvs)))
        svc.port.receive(h.time.monotonic() + 1)

    def start_then_reject_on_umts(self, svc, clock):
        self.record, self.cid = None, 0
        svc.set(data=False)
        self.register_ps(svc)
        with patch.object(self, "activation", return_value=self.failed_activation()):
            svc.retry_data()
            self.assertEqual([mid for mid, _ in self.sent], [258])
            clock.return_value = svc.data_retry_at
            svc.retry_data()
        self.assertEqual([mid for mid, _ in self.sent], [258, 259])

    def test_umts_ipv4_retry_waits_for_confirmed_stop_then_sends_verified_wire_once(self):
        svc = self.service
        clock = self.enterContext(patch.object(h.time, "monotonic", return_value=100))
        self.start_then_reject_on_umts(svc, clock)
        self.assertIsNotNone(svc.closing)
        clock.return_value += 40
        svc.retry_data()
        self.assertEqual(len(self.starts), 1)
        self.receive(frame(515, 0, self.sent[-1][1]))  # 12 seconds starts at this confirmation.
        clock.return_value += 11.99
        svc.data_retry_at = 0
        svc.retry_data()
        self.assertEqual(len(self.starts), 1)
        clock.return_value += 0.02
        with patch("builtins.print") as logs:
            svc.retry_data()
        logs.assert_any_call("cellular-recovery event=ipv4-start-attempt", flush=True)
        default = h.cc.integers((1, 0)) + [(4, b"internet\0", 1)] + h.cc.integers(
            (5, 3), (8, 1), (12, 1), (20, 1), (23, 1), (31, 0))
        ipv4 = h.cc.integers((1, 0)) + [(4, b"internet\0", 1)] + h.cc.integers(
            (5, 1), (8, 1), (20, 1), (23, 1), (31, 0))
        self.assertEqual(self.starts, [default, ipv4])
        self.assertTrue(svc.state["data"])
        self.assertIsNone(svc.state["reachable"])
        self.assertEqual(self.record["addresses"][0]["address"], "10.0.0.5")
        self.ack_stop = True
        with patch.object(svc, "save_prefs"):
            svc.command(["off"])
            svc.command(["on"])
        self.assertEqual(self.starts, [default, ipv4, default])

    def test_one_ipv4_start_with_only_ims_has_no_ip_and_cannot_recycle_again(self):
        svc = self.service
        self.ack_stop = True
        clock = self.enterContext(patch.object(h.time, "monotonic", return_value=100))
        self.start_then_reject_on_umts(svc, clock)
        self.activation_apn = b"ims"
        clock.return_value = svc.port.ipv4_retry_at
        for _ in range(4):
            svc.data_retry_at = 0
            svc.retry_data()
        self.assertEqual([mid for mid, _ in self.sent], [258, 259, 258])
        self.assertFalse(svc.state["data"])
        self.assertIsNone(self.record)
        self.assertTrue(self.journal["activation_recycled"])

    def test_armed_ipv4_retry_does_not_cross_user_network_or_port_changes(self):
        clock = self.enterContext(patch.object(h.time, "monotonic", return_value=100))
        for change in ("off", "different-rat", "different-plmn", "roaming", "restart", "new-modem", "late-ims"):
            with self.subTest(change=change):
                self.record = self.journal = None
                self.ack_stop = True
                self.sent.clear()
                self.starts.clear()
                svc = self.new_service()
                self.start_then_reject_on_umts(svc, clock)
                self.assertIsNotNone(svc.port.ipv4_retry_at)
                if change == "off":
                    with patch.object(svc, "save_prefs"):
                        svc.command(["off"])
                        svc.retry_data()
                        self.assertEqual(len(self.starts), 1)
                        svc.command(["on"])
                elif change in ("restart", "new-modem"):
                    if change == "new-modem":
                        self.node.st_ino += 1
                    svc = self.new_service()
                    self.register_ps(svc)
                elif change == "late-ims":
                    self.events.append(self.activation(b"ims"))
                    svc.port.receive(clock.return_value + 1)
                else:
                    self.register_ps(svc, rat=3 if change == "different-rat" else 2,
                                     mnc=1 if change == "different-plmn" else 3,
                                     mid=769, roaming=int(change == "roaming"))
                    self.register_ps(svc)  # Returning to the previous network cannot rearm it.
                clock.return_value += 30
                svc.retry_data()
                self.assertEqual(self.starts, [self.starts[0], self.starts[0]])

    def test_empty_status_one_keeps_late_ims_and_accepts_late_internet(self):
        self.cid = 0
        for apn in (b"ims", b"InTeRnEt"):
            with self.subTest(apn=apn):
                self.record = self.journal = None
                self.sent.clear()
                svc = self.new_service()
                with patch.object(self, "activation", return_value=self.failed_activation()):
                    with self.assertRaises(TimeoutError):
                        svc.data_on()
                self.assertTrue(svc.port.activation_timeout)
                self.events.append(self.activation(apn))
                if apn == b"ims":
                    self.events.append(self.failed_activation())  # Cannot erase IMS evidence.
                    for _ in range(2):
                        with self.assertRaises(TimeoutError):
                            svc.data_on()
                    self.assertEqual([mid for mid, _ in self.sent], [258])
                    self.assertIn(0, svc.port.other_apns)
                else:
                    svc.data_on()
                    self.assertTrue(svc.state["data"])
                    self.assertEqual([mid for mid, _ in self.sent], [258, 264])

    def test_empty_activation_guard_requires_accepted_owner_and_exact_wire_fields(self):
        self.cid = 0
        svc = self.service
        self.record = self.activation_apn = None
        svc.set(data=False)
        self.events.append(self.failed_activation())  # Queued before the START acknowledgement.
        with self.assertRaises(TimeoutError):
            svc.data_on()
        self.assertIn(0, svc.port.other_apns)
        cases = (({1: (1).to_bytes(4, "little")}, 1), ({4: ZERO}, 1),
                 ({5: None}, 1), ({5: bytes(23)}, 1), ({5: bytes.fromhex("010000000a000005") + bytes(16)}, 1),
                 ({6: None}, 1), ({6: b"ims" + bytes(98)}, 1),
                 ({16: h.struct.pack("<II", 50, 2)}, 1), ({17: ZERO}, 1), ({}, 0))
        for overrides, version in cases:
            with self.subTest(tags=list(overrides), version=version):
                svc.port.other_apns.clear()
                self.events.append(self.failed_activation(overrides, version))
                with self.assertRaises(TimeoutError):
                    svc.data_on()
                self.assertIn(0, svc.port.other_apns)
        self.assertEqual([mid for mid, _ in self.sent], [258])

    def test_ambiguous_or_unowned_missing_activation_never_sends_stop(self):
        for reason in ("foreign-apn", "unanswered-stop", "reattached-port", "lost-start-reply"):
            with self.subTest(reason=reason):
                self.record = self.journal = self.activation_apn = None
                self.sent.clear()
                svc = self.new_service()
                if reason == "lost-start-reply":
                    with patch.object(h.cc, "start_context", side_effect=TimeoutError("no start reply")):
                        with self.assertRaises(TimeoutError):
                            svc.data_on()
                    svc.retry_data()
                    self.assertTrue(svc.start_uncertain)
                    self.assertEqual(self.sent, [])
                    continue
                with self.assertRaises(TimeoutError):
                    svc.data_on()
                if reason == "foreign-apn":
                    self.events.append(self.activation(b"ims"))
                elif reason == "unanswered-stop":
                    svc.save_stop(unanswered={"781": self.cid})
                else:
                    # The device node survives, but another ARI owner could
                    # have acted between closing and reacquiring the lock.
                    svc.port = h.Port(svc.fd, svc)
                for _ in range(3):
                    with self.assertRaises(TimeoutError):
                        svc.data_on()
                self.assertEqual([mid for mid, _ in self.sent], [258])


if __name__ == "__main__":
    unittest.main()
