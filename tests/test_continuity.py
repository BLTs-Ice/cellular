"""Two calls, registration rollover, cleanup and long calls on one synthetic UE."""
from contextlib import ExitStack, nullcontext
from ipaddress import IPv6Address
from types import SimpleNamespace
import socket
import time
from unittest import TestCase
from unittest.mock import Mock, patch

from d211ims import live, registration as reg
from d211ims.control import Control
from d211ims.media import Stats
from d211ims.pdn import Bearer, PDNError
from test_registration import LOCAL, response
from test_call import Handset, FakeAudio
import test_dialog
import telephony


class Audio(FakeAudio):
    def running(self):
        return bool(self.child)


class Flow:
    def __init__(self):
        self.tx=[]
        self.reply=object()
        self.reverse_closures=0

    def send(self,packet):
        self.tx.append(packet)

    def respond(self,packet,reply):
        assert reply is self.reply
        self.send(packet)

    def take(self,prefix):
        for i,value in enumerate(self.tx):
            if value.startswith(prefix):
                return self.tx.pop(i)
        raise AssertionError("no such SIP event")


class LiveCalls(TestCase):
    def setUp(self):
        self.s=Handset()
        self.s.events=[]
        self.cell=SimpleNamespace(telephony=telephony,Message=str)
        a,b=socket.socketpair(socket.AF_UNIX,socket.SOCK_SEQPACKET)
        self.addCleanup(a.close)
        self.addCleanup(b.close)
        self.ctrl=Control(a,"wificalling")
        self.s.voice=self.ctrl
        self.live=live.LiveWindow(b,cellular=False,media_factory=Audio)
        self.live.dialog=test_dialog.TestVoice.device(self,LOCAL)
        self.live.dialog.client.valid_seconds=3600
        self.live.rtp=Mock()
        self.live.sock=self.flow=Flow()
        self.other=test_dialog.TestVoice.device(self,test_dialog.OTHER)
        self.enterContext(patch.object(live,"Media",Audio))
        # Mock socket creation *after* the anonymous owner channel was made.
        self.enterContext(patch.object(live,"socket",Mock(
            MSG_PEEK=socket.MSG_PEEK,AF_INET6=socket.AF_INET6,
            SOCK_DGRAM=socket.SOCK_DGRAM,IPPROTO_IPV6=socket.IPPROTO_IPV6,
            IPV6_V6ONLY=socket.IPV6_V6ONLY)))

    def command(self,*words):
        self.ctrl.command(self.cell,self.s,list(words))

    def step(self,deadline,wake):
        self.ctrl.drain(self.s)
        if self.iteration>30:
            raise AssertionError("unexpected extra receive")
        self.iteration+=1
        result=next(self.actions)
        if result is None:
            raise TimeoutError
        return result

    def switch_during_call(self):
        bearer=Bearer(9,IPv6Address("fe80::35"),(self.live.dialog.client.peer,))
        self.live.routes=self.enterContext(ExitStack())
        self.live.relay=Mock()
        dialog=self.live.dialog.call_id
        audio,rtp,leg=self.live.media,self.live.rtp,self.live.leg
        self.ctrl.transfer="pending"
        self.ctrl.sock.sendall(live.move_command(bearer))
        with patch.object(live.link,"open_link",return_value=nullcontext((LOCAL,"same-prefix"))) as opened:
            yield None
            opened.assert_called_once()
        self.assertEqual(self.ctrl.transfer,"same-prefix")
        self.ctrl.access="volte"
        self.assertEqual(self.live.dialog.call_id,dialog)
        self.assertIs(self.live.rtp,rtp)
        self.assertIs(self.live.media,audio)
        self.assertIs(self.live.leg,leg)
        self.assertTrue(audio.child)
        self.assertEqual(audio.opened,1)
        self.assertTrue(self.live.cellular)
        self.live.relay.stop.set.assert_called_once_with()
        self.assertEqual(self.s.state["call"],"active")
        self.assertFalse(any(p.startswith((b"INVITE ",b"BYE ",b"REGISTER ")) for p in self.flow.tx))

    def sequence(self,move_on=""):
        self.flow.take(b"SUBSCRIBE ")
        self.assertTrue(self.ctrl.enabled)
        self.command("dial","05000000000")
        yield None
        invite=self.flow.take(b"INVITE ")
        events=self.other.actions("receive",invite)
        self.assertFalse(self.live.media.opened)
        yield test_dialog.get(events,b"R",b"SIP/2.0 180")
        self.assertEqual(self.s.state["call"],"alerting")
        self.assertFalse(self.live.media.child)
        yield test_dialog.get(self.other.actions("answer"),b"R")
        self.other.actions("receive",self.flow.take(b"ACK "))
        self.assertTrue(self.live.media.child)
        self.assertEqual(self.s.state["call"],"active")
        first_audio=self.live.media
        if move_on=="outgoing":
            yield from self.switch_during_call()
        # The one-shot 180 second limit must never end a long live call.
        self.live.deadline=time.monotonic()-5
        self.live.renew_at=0
        yield None
        self.assertTrue(self.live.media.child)
        self.assertFalse(self.live.hanging)
        self.assertFalse(self.live.renew_request)
        self.command("hang-up","256")
        yield None
        bye=self.flow.take(b"BYE ")
        self.other.actions("receive",bye)
        self.other.clear_call()
        self.assertFalse(first_audio.child)
        self.assertIsNot(self.live.media,first_audio)
        self.assertEqual(self.s.state["call"],"idle")
        request=self.flow.take(b"REGISTER ")
        h=reg.headers(request)[1]
        reply=response(h,b"200 OK").replace(b"Content-Length:",
                b"Contact: "+reg.single(h,b"contact")+b"\r\nContent-Length:")
        yield reply
        self.assertEqual(self.ctrl.renewals,1)
        yield test_dialog.get(self.other.actions("dial",b"05000000000"),b"S")
        self.assertEqual(self.s.state["call"],"incoming")
        self.assertFalse(self.live.media.opened)
        self.command("answer","256")
        yield None
        accept=self.flow.take(b"SIP/2.0 200")
        ack=test_dialog.get(self.other.actions("receive",accept),b"S",b"ACK")
        yield ack
        self.assertTrue(self.live.media.child)
        self.assertEqual(self.s.state["call"],"active")
        if move_on=="incoming":
            yield from self.switch_during_call()
        yield test_dialog.get(self.other.actions("hangup"),b"S",b"BYE")
        self.assertEqual(self.s.state["call"],"idle")
        self.assertTrue(self.ctrl.enabled)
        self.assertFalse(self.ctrl.reserved)
        self.assertFalse(self.live.media.child)
        self.assertEqual(self.live.media.stats,Stats())
        self.ctrl.sock.sendall(b"close")
        yield None

    def run_sequence(self,move_on=""):
        self.actions=self.sequence(move_on)
        self.iteration=0
        self.flow.receive=self.step
        self.live.run()
        self.assertTrue(self.live.closing)
        self.assertFalse(self.live.started)
        self.assertFalse(self.s.calls.calls)
        self.assertFalse(any(p.startswith(b"INVITE ") for p in self.flow.tx))
        self.assertEqual([e["direction"] for e in self.s.events if e["state"]=="active"],
                         ["outgoing","incoming"])

    def test_bidirectional_calls_renew_and_close(self):
        self.run_sequence()

    def test_move_outgoing_then_answer_next_call_on_lte(self):
        with patch("d211ims.call.ip") as route:
            self.run_sequence("outgoing")
            route.assert_called_once()
            self.assertIn("dev d211ims1",route.call_args.kwargs["data"])

    def test_move_incoming_then_let_peer_end_same_dialog(self):
        with patch("d211ims.call.ip") as route:
            self.run_sequence("incoming")
            route.assert_not_called()

    def test_expired_renewal_without_answer_fails_closed(self):
        self.live.renew_request=b"pending"
        self.live.renew_timeout=live.boot_time()-1
        with self.assertRaisesRegex(PDNError,"ims-refresh"):
            self.live.run()
        self.assertFalse(self.live.media.child)
        self.assertFalse(self.s.calls.calls)

    def test_day_of_idle_renewals_uses_one_contact_and_never_opens_audio(self):
        # Advance only the simulated boottime. The real SIP engine generates
        # the requests. No packet leaves this in-memory transport.
        clock = self.enterContext(patch.object(live, "boot_time", return_value=0))
        first = None
        def receive(deadline, wake):
            nonlocal first
            self.ctrl.drain(self.s)
            count = self.ctrl.renewals
            self.assertEqual(self.live.media.opened, 0)
            self.assertFalse(self.s.events)
            if not clock.return_value:
                self.flow.take(b"SUBSCRIBE ")
            if count == 48:
                self.assertEqual(clock.return_value, 86400)
                self.ctrl.sock.sendall(b"close")
                raise TimeoutError
            if not self.flow.tx:
                self.assertLess(clock.return_value, (count + 1) * 1800)
                clock.return_value = (count + 1) * 1800
                raise TimeoutError
            h = reg.headers(self.flow.take(b"REGISTER "))[1]
            self.assertEqual(reg.single(h, b"cseq"), f"{count + 3} REGISTER".encode())
            contact = reg.single(h, b"contact")
            if first is None:
                first = contact
            self.assertEqual(first, contact)
            return response(h,b"200 OK").replace(b"Content-Length:",
                    b"Contact: " + contact + b"\r\nContent-Length:")
        self.flow.receive = receive
        self.live.run()
        self.assertTrue(self.live.closing)
        self.assertEqual(self.ctrl.renewals, 48)
        self.assertFalse(self.flow.tx)
        self.assertFalse(self.s.calls.calls)

    def test_reused_call_id_needs_new_answer(self):
        self.live.tell("ready")
        self.ctrl.drain(self.s)
        for _ in range(3):
            invite=test_dialog.get(self.other.actions("dial",b"05000000000"),b"S")
            self.live.incoming(invite)
            self.ctrl.drain(self.s)
            self.assertEqual(self.s.state["call"],"incoming")
            self.command("hang-up","256")
            self.live.control()
            self.assertFalse(self.live.media.opened)
            self.assertTrue(self.live.done)
            self.live.new_call()
            self.ctrl.drain(self.s)
            self.assertFalse(self.ctrl.reserved)
            self.other=test_dialog.TestVoice.device(self,test_dialog.OTHER)
