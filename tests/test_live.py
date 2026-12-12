from unittest import TestCase
from unittest.mock import Mock
from d211ims import registration as reg
from d211ims.live import LiveWindow, refresh_after
from d211ims.pdn import PDNError
from test_registration import LOCAL, response
import test_dialog

class LiveTests(TestCase):
    def test_expiry(self):
        self.assertEqual(refresh_after(3600),1800)
        self.assertEqual(refresh_after(600),300)
        self.assertEqual(refresh_after(7200),1800)
        for bad in (0,2,59,1000000):
            with self.assertRaises(PDNError):
                refresh_after(bad)

    def test_refresh_bound_to_own_contact(self):
        live=LiveWindow(Mock())
        live.dialog=test_dialog.TestVoice.device(self,LOCAL)
        live.sock=Mock()
        live.refresh()
        _,h=reg.headers(live.renew_request)
        self.assertEqual(reg.single(h,b"cseq"), b"3 REGISTER")
        contact=reg.single(h,b"contact").split(b";expires=")[0]
        reply=response(h,b"200 OK").replace(b"Content-Length:",
            b"Contact: <sip:unrelated@example.test>;expires=3300, "+contact+
            b";expires=1200\r\nContent-Length:")
        self.assertEqual(reg.lifetime(reg.headers(reply)[1],live.renew_request),1200)
        live.incoming(reply)
        self.assertIsNone(live.renew_request)
        self.assertGreater(live.renew_at,0)
        off=live.dialog.client.build("protected",1)
        self.assertEqual(reg.single(reg.headers(off)[1],b"cseq"),b"4 REGISTER")

    def test_fresh_auth_requires_new_flow(self):
        live=LiveWindow(Mock())
        live.dialog=test_dialog.TestVoice.device(self,LOCAL)
        live.sock=Mock()
        live.refresh()
        with self.assertRaisesRegex(PDNError,"ims-refresh"):
            live.incoming(response(reg.headers(live.renew_request)[1]))

    def test_provisional_and_foreign_contacts_cannot_count_as_renewal(self):
        live = LiveWindow(Mock())
        live.dialog = test_dialog.TestVoice.device(self, LOCAL)
        live.sock = Mock()
        live.refresh()
        req = live.renew_request
        h = reg.headers(req)[1]
        live.incoming(response(h, b"100 Trying"))
        self.assertEqual(live.renew_request, req)
        foreign = response(h, b"200 OK").replace(b"Content-Length:",
            b"Contact: <sip:unrelated@example.test>;expires=3600\r\nContent-Length:")
        with self.assertRaisesRegex(PDNError, "ims-expiry"):
            live.incoming(foreign)
        live.channel.sendall.assert_not_called()

    def test_alternating_calls_same_registration(self):
        a=test_dialog.TestVoice.device(self,LOCAL)
        b=test_dialog.TestVoice.device(self,test_dialog.OTHER)
        seen=set()
        for _ in range(4):
            actions=a.actions("dial",b"05000000000")
            invite=test_dialog.get(actions,b"S")
            self.assertNotIn(a.call_id,seen)
            seen.add(a.call_id)
            b.actions("receive",invite)
            with self.assertRaises(PDNError):
                b.clear_call()
            accept=b.actions("answer")
            answer=a.actions("receive",test_dialog.get(accept,b"R"))
            self.assertTrue(a.answered and b.answered)
            b.actions("receive",test_dialog.get(answer,b"S",b"ACK"))
            bye=test_dialog.get(a.actions("hangup"),b"S",b"BYE")
            b.actions("receive",bye)
            for d in (a,b):
                d.clear_call()
                self.assertIsNone(d.number)
                self.assertFalse(d.answered)
                self.assertIsNone(d.call_id)
            a,b=b,a
        self.assertEqual(len(seen),4)
