#!/usr/bin/env python3
"""The `events` stream the phone agent follows, and `sms-ack`, which removes a
spool record once the agent has stored it."""
import contextlib
import io
import json
from pathlib import Path
import socket
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480"))
import cellulard as h  # noqa: E402
import telephony as t  # noqa: E402

NUMBER = "+15550100"  # a fictional number


def u32(value):
    return value.to_bytes(4, "little")


class EventsTest(unittest.TestCase):
    def setUp(self):
        self.service = h.Service.__new__(h.Service)
        self.service.state = {"data_wanted": False, "call": "idle", "call_id": None, "error": ""}
        self.service.calls = t.Calls()
        self.service.subscribers = []
        self.service.boot_process = None
        self.service.port = None
        self.quiet = contextlib.ExitStack()
        self.quiet.enter_context(patch.object(h.Service, "publish"))
        self.quiet.enter_context(contextlib.redirect_stdout(io.StringIO()))

    def tearDown(self):
        self.quiet.close()
        for conn in self.service.subscribers:
            conn.close()

    def subscribe(self):
        ours, theirs = socket.socketpair()
        self.addCleanup(theirs.close)
        theirs.sendall(b"events\n")
        self.service.handle(ours)
        theirs.settimeout(1)
        self.assertEqual(theirs.recv(3), b"ok\n")
        return theirs

    def lines(self, conn):
        data = b""
        conn.settimeout(0.2)
        try:
            while True:
                chunk = conn.recv(4096)
                if not chunk:
                    break
                data += chunk
        except TimeoutError:
            pass
        return [json.loads(line) for line in data.decode().splitlines()]

    def test_call_states_reach_every_subscriber(self):
        first, second = self.subscribe(), self.subscribe()
        self.service.call_indication(775, {2: b"\x01", 4: NUMBER.encode().ljust(82, b"\0")})
        self.service.call_indication(783, {2: b"\x01", 3: u32(21)})
        for conn in (first, second):
            self.assertEqual([(e["event"], e["state"], e["number"]) for e in self.lines(conn)],
                             [("call", "incoming", NUMBER), ("call", "ended", NUMBER)])

    def test_a_new_subscriber_gets_the_current_call(self):
        self.service.call_indication(775, {2: b"\x01", 4: NUMBER.encode().ljust(82, b"\0")})
        events = self.lines(self.subscribe())
        self.assertEqual([(e["id"], e["state"]) for e in events], [(1, "incoming")])

    def test_audio_reconnect_does_not_replay_a_call_to_the_phone_agent(self):
        agent = self.subscribe()
        self.service.call_indication(775, {2: b"\x01", 4: NUMBER.encode().ljust(82, b"\0")})
        worker = self.subscribe()
        self.service.call_indication(783, {2: b"\x01", 3: u32(21)})
        for peer in (agent, worker):
            self.assertEqual([item["state"] for item in self.lines(peer)], ["incoming", "ended"])

    def test_ims_subscription_includes_the_active_bearer_only_for_ims(self):
        self.service.state.update(ims_call="wificalling", call_id=256)
        self.service.calls.calls[256] = dict(id=256, direction="outgoing", state="active",
                                             number=NUMBER, cause=None)
        event, = self.lines(self.subscribe())
        self.assertEqual(event["bearer"], "wificalling")
        self.assertEqual(event["id"], 256)

    def test_fragments_form_one_command_even_when_an_early_fragment_is_dialable(self):
        for fragments, expected in (([b"dial +1555", b"0100", b"\n"], ["dial", NUMBER]),
                                    ([b"sms-", b"send +15550100 ", b"SGk=\n"],
                                     ["sms-send", NUMBER, "SGk="])):
            conn = Mock()
            conn.recv.side_effect = fragments
            with patch.object(self.service, "command", return_value=None) as command:
                self.service.handle(conn)
                command.assert_called_once_with(expected)
            conn.sendall.assert_called_once_with(b"ok\n")
            conn.close.assert_called_once()

    def test_incomplete_or_invalid_lines_never_execute(self):
        for data in (b"dial +155501", b"dial +15550100\nhang-up\n", b"events\n\n",
                     b"\n", b"\x80\n", b"data\x00on\n", b"dial " + b"2" * 65536 + b"\n"):
            conn = Mock()
            conn.recv.side_effect = [data, b""]
            with patch.object(self.service, "command", return_value=None) as command:
                self.service.handle(conn)
                command.assert_not_called()
            self.assertTrue(conn.sendall.call_args.args[0].startswith(b"error: "))
            self.assertEqual(self.service.subscribers, [])
            conn.close.assert_called_once()

    def test_empty_disconnect_keeps_registration_and_error_state_untouched(self):
        conn = Mock()
        conn.recv.return_value = b""
        before = self.service.state.copy()
        with patch.object(self.service, "command") as command:
            self.service.handle(conn)
            command.assert_not_called()
        self.assertEqual(before, self.service.state)
        conn.sendall.assert_not_called()
        conn.close.assert_called_once()

    def test_closed_subscriber_is_dropped(self):
        conn = self.subscribe()
        conn.close()
        for _ in range(3):
            self.service.emit(event="sms", record="1.json")
        self.assertEqual(self.service.subscribers, [])

    def test_incoming_sms_announces_its_record(self):
        conn = self.subscribe()
        with tempfile.TemporaryDirectory() as spool, patch.object(h, "SMS_SPOOL", Path(spool)), \
                patch.object(h.pwd, "getpwnam", side_effect=KeyError):
            self.service.sms_acks = []
            self.service.sms_incoming({2: b"\0", 5: b"\0" * 8})
            names = [p.name for p in Path(spool).iterdir()]
        self.assertEqual(self.lines(conn), [{"event": "sms", "record": names[0]}])

    def test_sms_ack_removes_only_record_names(self):
        with tempfile.TemporaryDirectory() as spool, patch.object(h, "SMS_SPOOL", Path(spool)):
            record = Path(spool) / "1796979545863236466.json"
            record.write_text("{}")
            self.assertEqual(self.service.command(["sms-ack", record.name]), record.name)
            self.assertFalse(record.exists())
            # Removing it twice is not an error: the agent may retry after a crash.
            self.service.command(["sms-ack", record.name])
            for bad in ("../settings.json", ".x.json", "1.json.tmp", "a.json"):
                with self.assertRaises(ValueError):
                    self.service.command(["sms-ack", bad])


if __name__ == "__main__":
    unittest.main()
