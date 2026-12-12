import ipaddress
from unittest import TestCase
from d211ims import registration as reg
from d211ims.dialog import Dialog, Leg, PDNError, destination, routing
from test_registration import LOCAL, PROXY, TEST_PROFILE, challenge

OTHER = ipaddress.IPv6Address("2001:db8::42")
PROFILE = {b"service-route": [b"<sip:proxy.test;lr>"],
           b"p-associated-uri": [b"<sip:+905000000000@test.invalid;user=phone>,<tel:+905000000000>"]}


def get(actions, kind, prefix=b""):
    rows = [value for k, value in actions if k == kind and (not prefix or value.startswith(prefix))]
    if len(rows) != 1:
        raise AssertionError(f"found {len(rows)} actions of requested kind")
    return rows[0]


class TestVoice(TestCase):
    def device(self, ip, profile=PROFILE):
        c = self.enterContext(reg.Client(ip, PROXY, TEST_PROFILE))
        c.build("initial")
        ch = c.challenge(challenge())
        c.build("setup2", ch.nonce, b"test", ch.quality, b"synthetic", 9, bytes(16), bytes(16))
        c.transport(True)
        c.build("protected", 0)
        return Dialog(c, profile)

    def test_public_identity_only(self):
        for item in ({}, {**PROFILE, b"service-route":[b"<sip:x>\r\nx: hi"]},
                     {**PROFILE, b"p-associated-uri":[b"<sip:001010123456789@test.invalid>"]}):
            with self.assertRaises(PDNError):
                routing(item)
        a = self.device(LOCAL)
        sub = get(a.actions("subscribe"), b"S")
        self.assertNotIn(TEST_PROFILE, sub)
        self.assertIn(b"Event: reg", sub)
        self.assertIn(b"SIP/2.0/TCP", sub)

    def test_number(self):
        self.assertEqual(destination("05000000000"), "+905000000000")
        for bad in ("", "112", "911", "+90112", "555", "0500000000a", "*123#", "001234567890"):
            with self.assertRaises(PDNError):
                destination(bad)

    def test_cancel_without_mic(self):
        a, b = self.device(LOCAL), self.device(OTHER)
        invite = get(a.actions("dial", b"05000000000"), b"S")
        incoming = b.actions("receive", invite)
        self.assertFalse(b.answered)
        ring = get(incoming, b"R", b"SIP/2.0 180")
        a.actions("receive", ring)
        cancel = get(a.actions("hangup"), b"S", b"CANCEL")
        b.actions("receive", cancel)
        self.assertFalse(b.answered)
        self.assertFalse(a.answered)

    def test_two_clients(self):
        a, b = self.device(LOCAL), self.device(OTHER)
        start = a.actions("dial", b"05000000000")
        invite = get(start, b"S")
        self.assertTrue(invite.startswith(b"INVITE sip:+905000000000@"))
        self.assertNotIn(TEST_PROFILE, invite)
        self.assertNotIn(b"urn:service:sos", invite)
        self.assertIn(b"AMR-WB", invite)
        self.assertFalse(a.answered)
        incoming = b.actions("receive", invite)
        self.assertEqual(get(incoming, b"E"), "incoming")
        self.assertFalse(b.answered)
        ring = get(incoming, b"R", b"SIP/2.0 180")
        alert = a.actions("receive", ring)
        self.assertEqual(get(alert, b"E"), "alerting")
        self.assertFalse(a.answered)
        for kind, msg in alert:
            if kind == b"S" and msg.startswith(b"PRACK "):
                a.actions("receive", get(b.actions("receive", msg), b"R"))
        accept = b.actions("answer")
        self.assertTrue(b.answered)
        left = get(accept, b"M")
        self.assertEqual(left.peer, LOCAL)
        established = a.actions("receive", get(accept, b"R"))
        self.assertTrue(a.answered)
        right = get(established, b"M")
        self.assertEqual(right.peer, OTHER)
        self.assertEqual(right.codec, "AMR-WB")
        self.assertEqual(right.pt, left.pt)
        b.actions("receive", get(established, b"S", b"ACK"))
        bye = get(a.actions("hangup"), b"S", b"BYE")
        self.assertFalse(a.answered)
        end = b.actions("receive", bye)
        self.assertEqual(get(end, b"E"), "ended")
        self.assertFalse(b.answered)
        self.assertTrue(get(end, b"R").startswith(b"SIP/2.0 200"))

    def test_invalid_media(self):
        for bad in (b"::1 8123 AMR 96 1 -1 -1", b"2001:db8::42 22 AMR 96 0 -1 -1",
                    b"fe80::1 12345 AMR 96 0 -1 -1", b"2001:db8::42 50000 XXX 4 2 2 2"):
            with self.assertRaises(PDNError):
                Leg.from_action(bad, LOCAL, PROXY)
