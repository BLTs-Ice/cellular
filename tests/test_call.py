import json
from pathlib import Path
from types import SimpleNamespace
from unittest import TestCase
import sys
import socket
from d211ims.call import CallWindow
from d211ims.control import Control, CALL_ID
from d211ims.dialog import Dialog
from d211ims.media import Stats
from d211ims.owner import ready
from test_registration import LOCAL
import test_dialog
sys.path[:0] = [str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480" / part)
                for part in ("", "boot")]
import telephony

class FakeAudio:
    def __init__(self):
        self.stats = Stats()
        self.child = self.code = None
        self.opened = 0
    def start(self, rtp, leg):
        self.child = True
        self.opened += 1
    def stop(self):
        if self.child:
            self.stats = Stats(500, 480, 480, 470, 3)
            self.child = None

class Handset:
    Message = str
    def __init__(self):
        self.calls = telephony.Calls()
        self.state = dict(call="idle", rat="4G", activation="active", data=True,
                          data_wanted=True, registered=True)
        self.public = []
        self.ps_home = self.ims_home = True
        self.port = SimpleNamespace(ipv4_retry_at=None)
        self.closing = self.start_uncertain = False
        self.starting_cid = self.recovery_since = self.stop_pending = None
        self.stop_book = {}
    def set(self, **kw):
        self.state.update(kw)
        self.public.append(json.dumps(self.state))
    def emit(self, **kw):
        self.events.append(kw)

class FakeFlow:
    def __init__(self, remote):
        self.remote = remote
        self.messages = []
        self.reply = object()
    def send(self, data):
        if not data.startswith(b"SUBSCRIBE "):
            self.messages.append(data)
    def respond(self, data, channel):
        assert channel == self.reply
        self.send(data)
    def take(self, prefix):
        return next(x for x in self.messages if x.startswith(prefix))


class TrialTest(TestCase):
    def setUp(self):
        self.service = Handset()
        self.service.events = []
        self.cell = SimpleNamespace(telephony=telephony, Message=str)
        left, right = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        self.addCleanup(left.close)
        self.addCleanup(right.close)
        self.api = self.service.voice = Control(left)
        self.sm = CallWindow(right,cellular=False,media_factory=FakeAudio)
        self.sm.rtp = SimpleNamespace(connect=lambda dest: None)
        self.sm.dialog = test_dialog.TestVoice.device(self, LOCAL)
        self.peer = test_dialog.TestVoice.device(self, test_dialog.OTHER)
        self.sm.sock = FakeFlow(self.peer)
        self.sm.tell("ready")
        self.drain()

    def drain(self):
        self.api.drain(self.service)
        self.assertTrue(ready(self.service,self.service.port))

    def command(self, *words):
        self.api.command(self.cell,self.service,list(words))
        self.sm.control()
        self.drain()

    def test_dial_hangup(self):
        import time
        self.sm.deadline=time.monotonic()+.1
        self.command("dial", "05000000000")
        self.assertGreater(self.sm.deadline-time.monotonic(),70)
        with self.assertRaises(ValueError):
            self.command("dial","05000000000")
        self.assertGreater(self.service.state["call_id"],255)
        self.assertEqual(self.service.state["call"],"dialing")
        actions = self.peer.actions("receive",self.sm.sock.take(b"INVITE "))
        self.sm.perform("receive",test_dialog.get(actions,b"R",b"SIP/2.0 180"))
        self.drain()
        self.assertEqual(self.sm.media.opened,0)
        self.assertEqual(self.service.state["call"],"alerting")
        self.sm.perform("receive",test_dialog.get(self.peer.actions("answer"),b"R"))
        self.drain()
        self.assertEqual(self.sm.media.opened,1)
        self.assertEqual(self.service.state["call"],"active")
        self.assertTrue(self.sm.media.child)
        self.command("hang-up", str(CALL_ID))
        self.assertFalse(self.sm.media.child)
        self.assertTrue(self.sm.sock.take(b"BYE "))
        self.assertEqual(self.service.state["call"],"idle")
        self.assertFalse(self.service.calls.calls)
        self.assertNotIn("05000000000",str(self.service.public))
        self.assertNotIn("05000000000",str(self.api.last))

    def incoming(self):
        invite = test_dialog.get(self.peer.actions("dial",b"+905000000000"),b"S")
        self.sm.perform("receive",invite)
        self.drain()
        self.assertEqual(self.service.state["call"],"incoming")
        self.assertFalse(self.sm.media.child)

    def test_incoming(self):
        self.incoming()
        self.command("answer")
        self.assertEqual(self.service.state["call"],"active")
        self.assertTrue(self.sm.media.child)
        self.peer.actions("receive", self.sm.sock.take(b"SIP/2.0 200"))
        bye = test_dialog.get(self.peer.actions("hangup"),b"S")
        self.sm.perform("receive",bye)
        self.drain()
        self.assertEqual(self.service.state["call"],"idle")
        self.assertFalse(self.sm.media.child)

    def test_decline(self):
        self.incoming()
        self.command("hang-up")
        self.assertEqual(self.sm.media.opened,0)
        self.assertEqual(self.service.state["call"],"idle")

    def test_emergency_and_short_rejected(self):
        for s in ("112","911","118","*101#","+911"):
            with self.assertRaises(ValueError):
                self.command("dial",s)
        self.assertFalse(self.api.reserved)

    def test_worker_lost_resets_state(self):
        self.incoming()
        self.sm.channel.close()
        self.drain()
        self.assertFalse(self.api.enabled)
        self.assertEqual(self.service.state["call"],"idle")
