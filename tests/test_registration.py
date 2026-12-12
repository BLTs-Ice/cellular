import base64
from ipaddress import IPv6Address
from unittest import TestCase
from unittest.mock import patch

from d211ims import registration as reg
from d211ims.pdn import PDNError, u32

LOCAL = IPv6Address("2001:db8::40")
PROXY = IPv6Address("2001:db8::41")
TEST_PROFILE = b"001010123456789"
EXAMPLE = (b"ipsec-3gpp; q=0.9; alg=hmac-sha-1-96; ealg=aes-cbc; prot=esp; mod=trans; "
           b"spi-c=18342; spi-s=22167; port-c=15122; port-s=15124")


def challenge(nonce=bytes(range(32)), realm=reg.HOME, security=EXAMPLE):
    value = (b'Digest realm="' + realm + b'", nonce="' + base64.b64encode(nonce) +
             b'", algorithm=AKAv1-MD5, qop="auth,auth-int"')
    return {b"www-authenticate": [value], b"security-server": [security]}


def response(request, code=b"401 Unauthorized"):
    return (b"SIP/2.0 " + code + b"\r\nVia: " + reg.single(request, b"via")
            + b"\r\nCall-ID: " + reg.single(request, b"call-id")
            + b"\r\nCSeq: " + reg.single(request, b"cseq") + b"\r\nContent-Length: 0\r\n\r\n")


class RegistrationTest(TestCase):
    def setUp(self):
        self.client = self.enterContext(reg.Client(LOCAL, PROXY, TEST_PROFILE))
        self.packet = self.client.build("initial")
        self.request = reg.headers(self.packet)[1]

    def test_mmtel_only_and_one_attempt(self):
        self.assertLessEqual(len(self.packet)+48, 1280)
        self.assertIn(b"mmtel", self.packet.lower())
        self.assertNotIn(b"smsip", self.packet.lower())
        self.assertNotIn(TEST_PROFILE, self.request[b"contact"][0])
        with self.assertRaises(PDNError):
            self.client.build("initial")

    def test_transaction_matching(self):
        reply = response(self.request)
        self.assertEqual(reg.match(self.request, reply)[0], 401)
        for original in (b"branch=", b"Call-ID: ", b"1 REGISTER"):
            altered = reply.replace(original, original + b"bad")
            self.assertIsNone(reg.match(self.request, altered))

    def test_ambiguous(self):
        reply = response(self.request)
        for bad in (reply[:-2], reply+b"x", reply.replace(b"Via:", b"Via: duplicate\r\nVia:")):
            with self.assertRaises(PDNError):
                reg.match(self.request, bad)

    def test_no_network_for_test_profile(self):
        with patch.object(reg, "connection") as connect, self.assertRaises(PDNError):
            reg.probe(LOCAL, [PROXY], TEST_PROFILE)
        connect.assert_not_called()

    def test_malformed_identity(self):
        for bad in (b"", bytes(9), bytes([8, 0x29, 0x68, 0x30, 0xff, 0, 0, 0, 0])):
            with self.assertRaises(PDNError):
                reg.subscription({3: u32(5), 15: bad})

    def test_unsuitable_challenge(self):
        for msg in (challenge(realm=b"example.invalid"), challenge(b"short"),
                    challenge(security=b""), challenge(security=b"tls"),
                    challenge(security=EXAMPLE.replace(b"aes-cbc", b"unknown")),
                    challenge(security=EXAMPLE.replace(b"prot=esp", b"prot=ah")),
                    challenge(security=EXAMPLE.replace(b"15122", b"22")),
                    challenge(security=EXAMPLE + b"\r\nMore: unsafe")):
            with self.assertRaises(PDNError):
                self.client.challenge(msg)

    def test_duplicate_realm(self):
        msg = challenge()
        msg[b"www-authenticate"][0] += b', realm="example.invalid"'
        with self.assertRaises(PDNError):
            self.client.challenge(msg)

    def test_lifecycle(self):
        result = self.client.challenge(challenge())
        self.assertEqual(result.protection, "aes")
        self.assertNotIn("nonce", repr(result))
        self.assertEqual(self.client.port(0), 15124)
        self.assertEqual(self.client.port(1), 15122)
        with self.assertRaises(PDNError):
            self.client.build("protected", 0)
        batch = self.client.build("setup2", result.nonce, b"selftest", result.quality,
                                  b"testdata", 8, bytes(16), bytes(16))
        self.assertEqual(batch.count(b"xfrm state add "), 4)
        self.assertEqual(batch.count(b"xfrm policy add "), 4)
        self.assertNotIn(b"flush", batch)
        protected = self.client.build("protected", 0)
        bye = self.client.build("protected", 1)
        self.assertIn(b"Security-Verify:", protected)
        self.assertEqual(reg.single(reg.headers(protected)[1], b"cseq"), b"2 REGISTER")
        self.assertEqual(reg.single(reg.headers(bye)[1], b"cseq"), b"3 REGISTER")
        self.assertIn(b"Expires: 0\r\n", bye)
        self.assertIn(b";expires=0", bye)
        self.assertNotIn(b"Contact: *", bye)
        self.assertEqual(reg.single(reg.headers(bye)[1], b"call-id"), self.request[b"call-id"][0])

    def test_must_match_mechanism(self):
        res = self.client.challenge(challenge(security=EXAMPLE.replace(b"aes-cbc", b"null")))
        self.assertEqual(res.protection, "integrity")

    def test_replay_rejected(self):
        self.client.challenge(challenge())
        with self.assertRaises(PDNError):
            self.client.challenge(challenge())
