from unittest import TestCase
from unittest.mock import Mock, patch
from d211ims import flow, registration as reg
from d211ims.pdn import PDNError
from test_registration import LOCAL, PROXY, TEST_PROFILE, challenge


class IMSTransportTest(TestCase):
    def test_split_crlf_and_concatenated(self):
        f = flow.Framer()
        msg = b"SIP/2.0 200 OK\r\nL: 4\r\n\r\nabcd"
        f.append(b"\r\n\r\n"+msg[:-1])
        self.assertIsNone(f.take())
        f.append(msg[-1:]+msg)
        self.assertEqual([f.take(), f.take(), f.take()], [msg, msg, None])

    def test_bad_length(self):
        for bad in (b"", b"l: 0\r\nContent-Length: 0", b"l: 0x0",
                    b"l: 6 5", b"l: 65535", b"l: -2"):
            f = flow.Framer()
            f.append(b"SIP/2.0 200 OK\r\n" + bad + b"\r\n\r\n")
            with self.assertRaises(PDNError):
                f.take()

    def test_bounded(self):
        f = flow.Framer()
        f.append(b"a"*16385)
        with self.assertRaises(PDNError):
            f.take()
        with self.assertRaises(PDNError):
            f.append(b"b"*131072)

    def test_transport_locked_after_protected_request(self):
        c = self.enterContext(reg.Client(LOCAL, PROXY, TEST_PROFILE))
        c.build("initial")
        ch = c.challenge(challenge())
        c.build("setup2", ch.nonce, b"selftest", ch.quality,
                b"testdata", 8, bytes(16), bytes(16))
        c.transport(True)
        req = c.build("protected", 0)
        self.assertIn(b"SIP/2.0/TCP", req)
        self.assertNotIn(b"SIP/2.0/UDP", req)
        with self.assertRaises(PDNError):
            c.transport(False)

    def test_no_free_form_error(self):
        client = Mock(local=LOCAL)
        sock = flow.Protected(client)
        for exc in (OSError("private"), PDNError("private"), ConnectionResetError(),
                    BrokenPipeError(), ConnectionRefusedError(), PDNError("sip-empty")):
            self.assertIn(sock.failure(exc), flow.SAFE_RESULTS)
            self.assertNotIn("private", sock.failure(exc))

    def test_reverse_connection_is_disposable(self):
        sock=flow.Protected(Mock(local=LOCAL))
        sock.tcp=Mock()
        sock.server_udp=sock.client_udp=Mock()
        for cause in (b"",ConnectionResetError(),ConnectionAbortedError()):
            reverse=sock.incoming=Mock()
            if cause:
                reverse.recv.side_effect=cause
            else:
                reverse.recv.return_value=b""
            frame=b"SIP/2.0 200 OK\r\nContent-Length: 0\r\n\r\n"
            sock.tcp.recv.return_value=frame
            with patch.object(flow.select,"select",side_effect=[([reverse],[],[]),([sock.tcp],[],[])]):
                self.assertEqual(sock.receive(flow.time.monotonic()+2),frame)
            reverse.close.assert_called_once()
            self.assertIsNone(sock.incoming)
            self.assertIs(sock.reply,sock.tcp)
        self.assertEqual(sock.reverse_closures,3)
        sock.tcp.recv.side_effect=ConnectionResetError()
        with patch.object(flow.select,"select",return_value=([sock.tcp],[],[])):
            with self.assertRaises(ConnectionResetError):
                sock.receive(flow.time.monotonic()+2)

    def test_lost_ok_still_releases_only_our_binding(self):
        client = Mock(local=LOCAL)
        client.build.return_value = (b"REGISTER sip:test SIP/2.0\r\n"
                                     b"Contact: <sip:ab@[2001:db8::1]>\r\n\r\n")
        sock = flow.Protected(client)
        with patch.object(reg, "exchange", side_effect=[TimeoutError(), (200, {})]) as tx, \
                patch.object(flow, "esp_status", return_value="sent-only"):
            self.assertEqual(reg.protected(client, sock), "sip-udp-sent-only")
            self.assertEqual(tx.call_count, 2)
            client.build.assert_called_with("protected", 1)

    def test_off_response_checks_binding_and_reason(self):
        client = Mock(local=LOCAL)
        client.build.return_value = (b"REGISTER sip:test SIP/2.0\r\n"
                                     b"Contact: <sip:ab@[2001:db8::1]>\r\n\r\n")
        reply = {b"contact": [b"<sip:ab@[2001:db8::1]>;expires=60"]}
        for off, status in (((200, {}), "released"), ((200, reply), "still-bound"),
                            ((401, {}), "401"), ((403, {}), "403")):
            with patch.object(reg, "exchange", side_effect=[(200, reply), off]):
                code = reg.protected(client, flow.Protected(client))
                self.assertEqual(code, f"registered-{status}-udp-noid")
                self.assertIn(code, reg.PROBE_CODES)
