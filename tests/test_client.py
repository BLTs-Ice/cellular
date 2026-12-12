"""The installed client and service must agree on the line protocol."""
import base64
from contextlib import redirect_stdout
import io
from pathlib import Path
import runpy
import socket
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

CLIENT = runpy.run_path(str(Path(__file__).resolve().parents[1] / "tools/cellular"))


class ClientTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.output = self.enterContext(redirect_stdout(io.StringIO()))
        self.socket = self.enterContext(patch.object(socket, "socket"))
        self.peer = self.socket.return_value.__enter__.return_value
        self.peer.recv.side_effect = [b"o", b"k ", b"result\n"]

    def run_client(self, *args):
        return CLIENT["main"](list(args), self.root)

    def test_help_and_status_do_not_send_commands(self):
        self.assertEqual(self.run_client("--help"), 0)
        self.assertIn("cellular ims", self.output.getvalue())
        with self.assertRaisesRegex(SystemExit, "unavailable"):
            self.run_client("status")
        (self.root / "status.json").write_text('{"data": false}')
        self.assertEqual(self.run_client("status"), 0)
        self.assertIn('"data": false', self.output.getvalue())
        self.socket.assert_not_called()

    def test_single_line_and_fragmented_reply(self):
        self.assertEqual(self.run_client("max", "3g"), 0)
        self.peer.connect.assert_called_once_with(str(self.root / "control.sock"))
        self.peer.sendall.assert_called_once_with(b"max 3g\n")
        self.assertEqual(self.output.getvalue(), "ok result\n")

    def test_sms_preserves_newlines_in_text(self):
        self.assertEqual(self.run_client("sms-send", "+12025550100", "Good\nmorning", "Alex"), 0)
        text = base64.b64encode(b"Good\nmorning Alex")
        self.peer.sendall.assert_called_once_with(b"sms-send +12025550100 " + text + b"\n")

    def test_reject_newlines_or_oversize_before_connecting(self):
        for args in (("dial", "+12025550100\nanswer"), ("sms-send", "555\r", "Hi"),
                     ("sms-send", "555", "a" * 50000), ("",)):
            with self.subTest(command=args[0]), self.assertRaises(SystemExit):
                self.run_client(*args)
        self.socket.assert_not_called()

    def test_unknown_outcome_is_never_retried(self):
        self.peer.recv.side_effect = [b"ok", b""]
        with self.assertRaisesRegex(SystemExit, "before the result"):
            self.run_client("dial", "+12025550100")
        self.peer.sendall.assert_called_once_with(b"dial +12025550100\n")

    def test_unexpected_reply_is_not_success(self):
        self.peer.recv.side_effect = [b"okay\n"]
        self.assertEqual(self.run_client("calls"), 1)
