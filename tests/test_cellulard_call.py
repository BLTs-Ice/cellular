#!/usr/bin/env python3
"""Voice call signalling: state from indications, answer, hang up and dial.
Numbers never reach the journal or the world-readable status file."""
import contextlib
import io
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480"))
import cellulard as h  # noqa: E402
import telephony as t  # noqa: E402

NUMBER = "+15550100"  # a fictional number


def u32(value):
    return value.to_bytes(4, "little")


def number_field(number=NUMBER):
    return number.encode().ljust(t.CALL_NUMBER_BYTES, b"\0")


# The sequence D211 sent for an incoming call the caller ended after ringing
# (11 December 2026), with the number replaced.
def incoming_then_caller_hangs_up():
    status = lambda value, cause: (783, {1: u32(0), 2: b"\x01", 3: u32(value), 4: u32(0),
                                         5: number_field(), 6: u32(cause), 16: u32(0)})
    ring = (775, {1: u32(0), 2: b"\x01", 3: u32(0), 4: number_field(), 5: b"\x11", 6: b"\x80",
                  17: u32(0xFF), 18: u32(1), 19: u32(8)})
    return [status(5, 996), ring, ring, ring, status(20, 31), status(21, 31),
            (774, {1: u32(0), 2: b"\x01", 3: u32(31)})]


class TrackerTest(unittest.TestCase):
    def test_incoming_call_rings_then_ends(self):
        calls = t.Calls()
        changes = [c for m, f in incoming_then_caller_hangs_up() if (c := calls.update(m, f, 0))]
        self.assertEqual([(c["direction"], c["state"]) for c in changes],
                         [("incoming", "incoming"), ("incoming", "ending"), ("incoming", "ended")])
        self.assertEqual(changes[0]["number"], NUMBER)
        self.assertEqual(calls.calls, {})

    def test_outgoing_call_states(self):
        calls = t.Calls()
        for value, state in ((0, "dialing"), (1, "alerting"), (3, "active"), (12, "held"), (13, "active")):
            call = calls.update(783, {2: b"\x02", 3: u32(value), 5: number_field()}, 0)
            self.assertEqual((call["direction"], call["state"]), ("outgoing", state))

    def test_current_prefers_an_incoming_call(self):
        calls = t.Calls()
        calls.update(783, {2: b"\x01", 3: u32(3)}, 0)
        calls.update(775, {2: b"\x02", 4: number_field()}, 0)
        self.assertEqual(calls.current()["id"], 2)

    def test_dial_number_validation(self):
        self.assertEqual(t.dial_number("+1 (555) 010-0"), "+15550100")
        self.assertIsNone(t.dial_number("12+3"))
        self.assertIsNone(t.dial_number("call me"))
        self.assertIsNone(t.dial_number(""))
        for number in ("112", "+112", "911", "155"):
            self.assertTrue(t.is_emergency(number), number)
        self.assertFalse(t.is_emergency("+15550100"))

    def test_request_layouts(self):
        dial = dict((tag, value) for tag, value, _ in t.dial_request(NUMBER))
        self.assertEqual(dial[4], number_field())
        self.assertEqual(dial[3], u32(0))
        self.assertEqual(t.answer_request(1), [(1, u32(0), 1), (3, b"\x01", 1)])
        self.assertEqual(t.release_request(1)[2], (4, b"\x01", 1))


# The replies to the call audio setup (2-268 TTY off, 60-257 voice device)
AUDIO_OK = [{1: u32(0)}, {1: u32(0)}]
AUDIO_SENT = [(2, 268), (60, 257)]


class ServiceTest(unittest.TestCase):
    def service(self, replies=()):
        s = h.Service.__new__(h.Service)
        s.state = {"data_wanted": False, "call": "idle", "call_id": None}
        s.calls = t.Calls()
        replies = list(replies)

        class Port:
            sent = []

            def request(self, group, mid, tlvs=(), timeout=5):
                self.sent.append((group, mid, tlvs))
                return replies.pop(0)

            def wait_dtmf_ack(self, message, timeout):
                return 0
        s.port = Port()
        return s

    def run_quietly(self, action):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), patch.object(h.Service, "publish"):
            result = action()
        return result, out.getvalue()

    def test_indications_publish_state_without_number(self):
        s = self.service()
        published = []
        with patch.object(h.Service, "publish", lambda self: published.append(dict(self.state))), \
                contextlib.redirect_stdout(io.StringIO()) as out:
            for message, fields in incoming_then_caller_hangs_up()[:2]:
                s.call_indication(message, fields)
            self.assertEqual((s.state["call"], s.state["call_id"]), ("incoming", 1))
            for message, fields in incoming_then_caller_hangs_up()[2:]:
                s.call_indication(message, fields)
        self.assertEqual((s.state["call"], s.state["call_id"]), ("idle", None))
        self.assertNotIn(NUMBER, out.getvalue())
        self.assertNotIn(NUMBER.lstrip("+"), json.dumps(published))
        self.assertIn("cellular-call event=state id=1 direction=incoming state=incoming", out.getvalue())
        self.assertIn("cellular-call event=disconnected cause=31", out.getvalue())
        self.assertNotIn("disconnected id=", out.getvalue())

    def test_calls_command_lists_numbers_for_the_user(self):
        s = self.service()
        self.run_quietly(lambda: s.call_indication(775, {2: b"\x01", 4: number_field()}))
        listed = json.loads(self.run_quietly(lambda: s.command(["calls"]))[0])
        self.assertEqual((listed[0]["number"], listed[0]["state"]), (NUMBER, "incoming"))

    def test_answer_and_hang_up(self):
        s = self.service(AUDIO_OK + [{3: b"\x01", 4: u32(0), 5: u32(0)},
                                     {3: u32(0), 4: b"\x01", 5: u32(0), 6: u32(0)}])
        self.run_quietly(lambda: s.call_indication(775, {2: b"\x01", 4: number_field()}))
        self.assertEqual(self.run_quietly(lambda: s.command(["answer"]))[0], "call=1")
        self.assertEqual(self.run_quietly(lambda: s.command(["hang-up", "1"]))[0], "call=1")
        self.assertEqual([(g, m) for g, m, _ in s.port.sent], AUDIO_SENT + [(2, 259), (2, 258)])

    def test_answer_without_a_ringing_call(self):
        s = self.service()
        with self.assertRaises(ValueError) as caught:
            self.run_quietly(lambda: s.command(["answer"]))
        self.assertEqual(caught.exception.args[0].code, "no_call")
        self.assertEqual(s.port.sent, [])

    def test_failed_release_reports_result_and_cause(self):
        s = self.service([{3: u32(0), 4: b"\x01", 5: u32(98), 6: u32(21)}])
        self.run_quietly(lambda: s.call_indication(783, {2: b"\x01", 3: u32(3)}))
        with self.assertRaises(RuntimeError) as caught:
            self.run_quietly(lambda: s.command(["hang-up"]))
        self.assertEqual((caught.exception.args[0].code, caught.exception.args[0].params), ("hang_up_failed", ["98", "21"]))

    def test_dial_sends_the_number_and_never_logs_it(self):
        s = self.service(AUDIO_OK + [{3: b"\x02", 4: u32(0), 5: u32(0)}])
        answer, log = self.run_quietly(lambda: s.command(["dial", NUMBER]))
        self.assertEqual(answer, "call=2")
        self.assertEqual([(g, m) for g, m, _ in s.port.sent], AUDIO_SENT + [(2, 257)])
        self.assertIn((4, number_field(), 1), s.port.sent[2][2])
        self.assertNotIn(NUMBER.lstrip("+"), log)

    def test_dtmf_holds_each_digit_and_never_logs_them(self):
        ok_start = lambda digit: {3: b"\x01", 4: digit, 5: u32(0), 6: u32(0)}
        s = self.service([ok_start(b"1"), {3: b"\x01", 4: u32(0), 5: u32(0)},
                          ok_start(b"#"), {3: b"\x01", 4: u32(0), 5: u32(0)}])
        self.run_quietly(lambda: s.call_indication(783, {2: b"\x01", 3: u32(3)}))
        with patch.object(h.time, "sleep"):
            answer, log = self.run_quietly(lambda: s.command(["dtmf", "1#"]))
        self.assertEqual(answer, "call=1")
        self.assertEqual([(g, m) for g, m, _ in s.port.sent], [(2, 265), (2, 266), (2, 265), (2, 266)])
        self.assertEqual(s.port.sent[0][2][2], (4, b"1", 1))
        self.assertIn("count=2 result=0 network=0/0,0/0", log)
        self.assertNotIn("1#", log)

    def test_dtmf_needs_a_connected_call_and_valid_digits(self):
        s = self.service()
        self.run_quietly(lambda: s.call_indication(775, {2: b"\x01", 4: number_field()}))
        for digits, code in (("12", "no_active_call"), ("12x", "bad_dtmf"), ("1" * 33, "bad_dtmf")):
            with self.assertRaises(ValueError) as caught:
                self.run_quietly(lambda: s.command(["dtmf", digits]))
            self.assertEqual(caught.exception.args[0].code, code)
        self.assertEqual(s.port.sent, [])

    def test_failed_tone_stops_and_reports(self):
        s = self.service([{3: b"\x01", 4: b"5", 5: u32(98), 6: u32(0)}])
        self.run_quietly(lambda: s.call_indication(783, {2: b"\x01", 3: u32(3)}))
        with self.assertRaises(RuntimeError) as caught, patch.object(h.time, "sleep"):
            self.run_quietly(lambda: s.command(["dtmf", "55"]))
        self.assertEqual(caught.exception.args[0].code, "dtmf_failed")
        self.assertEqual([(g, m) for g, m, _ in s.port.sent], [(2, 265)])

    def test_call_audio_setup_matches_ios(self):
        s = self.service(AUDIO_OK + [{3: b"\x02", 4: u32(0), 5: u32(0)}])
        answer, log = self.run_quietly(lambda: s.command(["dial", NUMBER]))
        self.assertEqual(s.port.sent[0][2], [(1, u32(0), 1), (3, u32(0), 1)])
        self.assertEqual(s.port.sent[1][2], [(1, b"\0\0", 0), (2, b"\0\0", 0)])
        self.assertIn("event=audio-setup tty=0 device=0", log)

    def test_failed_audio_setup_still_dials(self):
        replies = [{3: b"\x02", 4: u32(0), 5: u32(0)}]
        s = self.service(replies)
        request = s.port.request

        def refuse_audio(group, mid, tlvs=(), timeout=5):
            if (group, mid) == (2, 268):
                raise TimeoutError("no reply")
            return request(group, mid, tlvs, timeout)
        s.port.request = refuse_audio
        answer, log = self.run_quietly(lambda: s.command(["dial", NUMBER]))
        self.assertEqual(answer, "call=2")
        self.assertIn("event=audio-setup error=TimeoutError", log)

    def test_audio_indications_are_subscribed_but_not_dtmf(self):
        for pair in ((60, 776), (60, 782)):
            self.assertIn(pair, h.INDICATIONS)
        self.assertNotIn((60, 785), h.INDICATIONS)

    def test_emergency_numbers_are_never_dialled(self):
        for number in ("112", "+112", "911"):
            s = self.service()
            with self.assertRaises(ValueError) as caught:
                self.run_quietly(lambda: s.command(["dial", number]))
            self.assertEqual(caught.exception.args[0].code, "emergency_unsupported")
            self.assertEqual(s.port.sent, [])

    def test_bad_number(self):
        s = self.service()
        with self.assertRaises(ValueError) as caught:
            self.run_quietly(lambda: s.command(["dial", "not-a-number"]))
        self.assertEqual(caught.exception.args[0].code, "bad_number")


if __name__ == "__main__":
    unittest.main()
