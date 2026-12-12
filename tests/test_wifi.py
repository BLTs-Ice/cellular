import ipaddress
import struct
from unittest import TestCase
from types import SimpleNamespace
from d211ims import airlink as al, epdg as ike, wifi
from d211ims.pdn import PDNError
from d211ims.link import safe_result

PEER = ipaddress.IPv4Address("192.0.2.1")


class TestWifi(TestCase):
    def test_dns(self):
        q = al.query(100)
        def res(a):
            return (q[:2]+b"\x81\x80\0\1\0\1"+q[8:]+b"\xc0\x0c\0\1\0\1\0\0\0\1\0\4"+a)
        self.assertEqual(al.answers(res(b"\1\1\1\1"),100),[ipaddress.IPv4Address("1.1.1.1")])
        for a in (b"\x7f\0\0\1", b"\xc0\xa8\0\1",b"\0"*4):
            self.assertFalse(al.answers(res(a),100))
        for bad in (b"",q,res(b"\1"),res(b"\1"*4).replace(b"epdg",b"epdb")):
            with self.assertRaises(PDNError):
                al.answers(bad,100)
        with self.assertRaises(PDNError):
            al.name_at(b"\xc0\0",0)

    def test_only_negotiation_and_nat_t(self):
        for port in al.PORTS:
            datagram=al.frame(PEER,port,b"synthetic")
            self.assertIsNone(al.outgoing(PEER,datagram))
            out=datagram[:12]+datagram[16:20]+datagram[12:16]+datagram[20:]
            self.assertEqual(al.outgoing(PEER,out),(port,b"synthetic"))
            self.assertIsNone(al.outgoing(PEER,out[:-1]))
            self.assertIsNone(al.outgoing(PEER,out[:20]+b"\0\53"*2+out[24:]))
            self.assertIsNone(al.outgoing(PEER,out[:6]+b"\x20"+out[7:]))
        with self.assertRaises(PDNError):
            al.frame(PEER,53,b"test")

    def test_ims_link_is_limited_to_virtual_ip(self):
        user=ipaddress.IPv6Address("2001:db8::40")
        proxy=ipaddress.IPv6Address("2001:db8::41")
        pkt=struct.pack("!IHBB",6<<28,8,50,64)+user.packed+proxy.packed+bytes(8)
        self.assertTrue(al.valid_ipv6(pkt,user,True))
        self.assertTrue(al.valid_ipv6(pkt,proxy,False))
        self.assertFalse(al.valid_ipv6(pkt,proxy,True))
        self.assertFalse(al.valid_ipv6(pkt,user,False))
        large=struct.pack("!IHBB",6<<28,1300,50,64)+user.packed+proxy.packed+bytes(1300)
        self.assertTrue(al.valid_ipv6(large,proxy,False))
        self.assertFalse(al.valid_ipv6(large,user,True))
        for bad in (b"",pkt[:-1],b"\x45"+pkt[1:],pkt+bytes(1500)):
            self.assertFalse(al.valid_ipv6(bad,user,True))

    def test_authentication_gate(self):
        user=b"28603"+b"0"*10
        cfg=ike.config(user,ipaddress.IPv4Address("1.1.1.1"))[ike.PROFILE]
        self.assertEqual(cfg["remote"],dict(auth="pubkey",id="@"+ike.GATEWAY))
        self.assertEqual(cfg["local"]["auth"],"eap-aka")
        mutual=ike.config(user,ipaddress.IPv4Address("1.1.1.1"),mutual=True)[ike.PROFILE]
        self.assertEqual(mutual["remote"],dict(auth="eap-aka",id="@"+ike.GATEWAY))
        self.assertEqual(mutual["local"],cfg["local"])
        self.assertEqual(mutual["keyingtries"],1)
        self.assertNotIn(user.decode(),ike.CONF)
        for bad in (b"",b"00101"+b"1"*10,b"x"*15):
            with self.assertRaises(PDNError):
                ike.config(bad, PEER)
        with self.assertRaises(PDNError):
            ike.config(user,ipaddress.IPv4Address("127.0.0.1"))

    def test_live_child_and_peer_required(self):
        entry={"state":b"ESTABLISHED","remote-id":ike.GATEWAY.encode(),
               "child-sas":{"abc":{"name":ike.CHILD.encode(),"state":b"INSTALLED","mode":b"TUNNEL"}},
               "local-vips":[b"2001:db8::2"]}
        self.assertEqual(str(ike.activated([{ike.PROFILE:entry}])),"2001:db8::2")
        for edit in ({"state":b"CONNECTING"},{"child-sas":{}},{"remote-id":b"other.invalid"},
                     {"local-vips":[b"fe80::1"]}):
            with self.assertRaises(PDNError):
                ike.activated([{ike.PROFILE:{**entry,**edit}}])

    def test_no_private_text_in_outcome(self):
        for bad in ("wifi-secret","wifi-gateway-error more", "sip-200 token"):
            self.assertEqual(safe_result(bad),"link-worker-failed")
        for valid in wifi.STEPS:
            self.assertEqual(safe_result(valid),valid)

    def diagnose(self,*messages):
        def response(args):
            for line in messages:
                yield {"msg":line}
            raise RuntimeError("untrusted error text")
        with self.assertRaises(PDNError) as ctx:
            wifi.connect(SimpleNamespace(initiate=response),SimpleNamespace(error=False,tx=2,rx=2))
        return str(ctx.exception)

    def test_peer_and_user_equipment_failures_are_distinct(self):
        self.assertEqual(self.diagnose(b"parsed IKE_AUTH response 1 [ N(AUTH_FAILED) ]",
                                       b"received AUTHENTICATION_FAILED notify error"),
                         "wifi-peer-reject-first")
        self.assertEqual(self.diagnose(b"parsed IKE_AUTH response 1 [ IDr CERT AUTH EAP/REQ/AKA ]",
                                       b"parsed IKE_AUTH response 2 [ N(AUTH_FAILED) ]"),
                         "wifi-peer-reject-later")
        self.assertEqual(self.diagnose(b"responder omitted AUTH payload without configured EAP-only authentication",
                                       b"generating INFORMATIONAL request 2 [ N(AUTH_FAILED) ]"),
                         "wifi-peer-no-proof")
        self.assertEqual(self.diagnose(b"no trusted RSA public key found for 'test.invalid'",
                                       b"generating INFORMATIONAL request 2 [ N(AUTH_FAILED) ]"),
                         "wifi-certificate")
        self.assertEqual(self.diagnose(b"generating INFORMATIONAL request 2 [ N(AUTH_FAILED) ]"),
                         "wifi-local-auth")
