"""Offline handover tests. No modem device, user data, SIM or real addresses."""
from contextlib import ExitStack, nullcontext
from ipaddress import IPv6Address as V6
import io
import json
import os
import socket
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import Mock, patch

from d211ims import link, live, owner, pdn, runtime, wifi
from d211ims.control import CALL_ID
from d211ims.policy import LTE, WIFI
import test_runtime as harness
import test_pdn as aritest


LOCAL = V6("2001:db8:1::23")
PROXY = V6("2001:db8:7::41")
MEDIA = V6("2001:db8:8::12")
BEARER = pdn.Bearer(9, V6("fe80::35"), (PROXY,))


class Network(TestCase):
    def test_request_type_only(self):
        before = pdn.start_fields()
        after = pdn.start_fields(handover=True)
        self.assertEqual([(x,y) for x,y in zip(before,after) if x != y],
                         [((8,pdn.u32(1),1),(8,pdn.u32(2),1))])
        peer = aritest.Peer()
        with patch.object(aritest.cellulard.os, "write", peer.write):
            self.assertEqual(peer.s.start(handover=True).cid,9)
            self.assertEqual(peer.s.finish(),"released")
        self.assertEqual([m for m,_ in peer.calls],[258,264,259])
        self.assertEqual(peer.calls[0][1][8],pdn.u32(2))
        self.assertEqual(peer.calls[1][1][4],pdn.u32(1))
        self.assertEqual(peer.calls[2][1][3],pdn.u32(9))
        self.assertEqual(peer.port.accepted_cid,2)

    def test_no_initial_retry_on_refusal_or_internet_cid(self):
        for collision in (False,True):
            peer = aritest.Peer()
            if collision:
                peer.new = peer.active
            else:
                peer.start_rc = 1
            with patch.object(aritest.cellulard.os, "write", peer.write):
                with self.assertRaises(pdn.PDNError):
                    peer.s.start(handover=True)
                self.assertEqual(peer.s.finish(), "unconfirmed" if collision else "none")
            self.assertEqual([m for m,_ in peer.calls],[258])

    def test_same_pdn_only(self):
        other = V6("2001:db8:1::35")
        def ips(addr,prefix=64):
            return [{"ifname":link.DEV, "addr_info":[{"local":str(addr),"prefixlen":prefix}]}]
        self.assertEqual(link.keep_address(LOCAL,LOCAL,ips(LOCAL,128)),"same-address")
        self.assertEqual(link.keep_address(LOCAL,other,ips(other)),"same-prefix")
        for addr,rows in ((PROXY,ips(PROXY)),(other,ips(other,128)),(other,ips(PROXY))):
            with self.assertRaisesRegex(pdn.PDNError,"handover-prefix"):
                link.keep_address(LOCAL,addr,rows)

    def test_namespace_allowlist_and_bound_address(self):
        devices = [{"ifname":"lo","flags":["UP"]},
                   {"ifname":"d211inner","flags":["UP"],"linkinfo":{"info_kind":"tun"}}]
        addrs = [{"addr_info":[{"local":str(LOCAL),"prefixlen":128}]}]
        with patch.object(link,"ip",return_value=json.dumps(addrs)):
            link.check_inner(devices,LOCAL)
            for bad in [devices[:1],devices+[{"ifname":"wwan0"}],
                        devices+[devices[-1]],devices+[{"ifname":"usb0"}]]:
                with self.assertRaises(pdn.PDNError):
                    link.check_inner(bad,LOCAL)
            with self.assertRaises(pdn.PDNError):
                link.check_inner(devices,PROXY)

    def test_outer_waits_for_route_before_retiring(self):
        read, write = os.pipe()
        r = self.enterContext(os.fdopen(read,"rb"))
        w = self.enterContext(os.fdopen(write,"wb"))
        child = Mock()
        child.poll.return_value = None
        child.stdout = Mock()
        stop = Mock()
        w.write(b"PM")
        w.flush()
        with patch.object(wifi.select,"select",return_value=([read],[],[])):
            wifi.watch_link(child,r,Mock(),stop)
        stop.assert_called_once_with()
        child.wait.assert_called_once_with()
        w.write(b"M")
        w.flush()
        with patch.object(wifi.select,"select",return_value=([read],[],[])):
            with self.assertRaisesRegex(pdn.PDNError,"wifi-stopped"):
                wifi.watch_link(child,read,Mock(),stop)
        stop.assert_called_once()

    def test_move_keeps_media_socket_and_dialog(self):
        window = live.LiveWindow(Mock(),cellular=False,media_factory=Mock)
        window.dialog = dialog = SimpleNamespace(client=SimpleNamespace(local=LOCAL,peer=PROXY))
        window.leg = leg = SimpleNamespace(peer=MEDIA)
        window.rtp = rx = Mock()
        window.relay = Mock()
        window.routes = self.enterContext(ExitStack())
        with patch.object(link,"open_link",return_value=nullcontext((LOCAL,"same-prefix"))) as open_link:
            window.move(live.move_command(BEARER)[len(live.MOVE):])
            open_link.assert_called_once_with(pdn.Bearer(0,BEARER.link_local,BEARER.pcscf),
                                              wait=4,existing=(LOCAL,PROXY,MEDIA))
        window.relay.stop.set.assert_called_once_with()
        self.assertTrue(window.cellular)
        self.assertIs(dialog,window.dialog)
        self.assertIs(leg,window.leg)
        self.assertIs(rx,window.rtp)
        self.assertFalse(rx.mock_calls)
        self.assertFalse(window.media.mock_calls)
        with self.assertRaises(pdn.PDNError):
            window.move(live.move_command(BEARER)[len(live.MOVE):])

    def test_private_message_required(self):
        win = live.LiveWindow(Mock(),cellular=False)
        win.routes = Mock()
        win.relay = Mock()
        for bad in (b"",bytes(16),bytes(33),bytes(64)):
            with self.assertRaises(pdn.PDNError):
                win.move(bad)
        win.routes.enter_context.assert_not_called()
        self.assertFalse(win.cellular)


class ActiveCall(TestCase):
    switched = harness.RuntimeTests.switched
    step = harness.RuntimeTests.step
    launch = harness.RuntimeTests.launch
    open = harness.RuntimeTests.open

    def setUp(self):
        harness.RuntimeTests.setUp(self)
        self.open(WIFI)
        self.switched(patch.object(harness.cell,"STATE_OK",return_value=True))
        self.switched(patch.object(link,"check_parent"))
        self.s.ims_worker.stdin = self.pipe = io.StringIO()
        self.session = session = Mock()
        class Stub:
            def __new__(cls,*args):
                return session
        self.switched(patch.object(owner,"Session",Stub))
        self.session.start.return_value = BEARER
        self.session.closed = False
        self.session.owned = 9
        self.session.port = self.s.port
        self.session.finish.return_value = "none"
        self.session.exclusive.return_value = True
        self.s.voice.event(self.s,"incoming","","incoming")
        self.addCleanup(self.s.unwatch)

    def lost(self):
        self.wlan.return_value = None
        self.step(115)

    def test_same_call_after_wifi_disconnect(self):
        s = self.s
        s.voice.event(s,"active")
        since = s.calls.calls[CALL_ID]["since"]
        voice, worker = s.voice, s.ims_worker
        self.step(110)
        self.assertIsNotNone(s.watcher)
        self.lost()
        self.assertIsNone(s.watcher)
        self.assertEqual(self.pipe.getvalue(),"P")
        self.assertEqual(self.control.recv(128),live.move_command(BEARER))
        self.assertEqual(s.state["ims_pending"],LTE)
        self.assertEqual(s.state["ims_call"],WIFI)
        self.window.tell("handover",result="same-prefix")
        self.step(116)
        self.assertIs(s.voice,voice)
        self.assertIs(s.ims_worker,worker)
        self.assertEqual(self.pipe.getvalue(),"PM")
        self.assertEqual((s.path,s.state["ims_call"],s.state["call"]),(LTE,LTE,"active"))
        self.assertEqual(s.calls.calls[CALL_ID]["since"],since)
        self.assertEqual(s.state["ims_pending"],"")
        self.assertEqual(json.loads(s.info())["transfer"]["result"],"same-prefix")
        self.assertNotIn("db8",s.info())
        self.wlan.return_value = "other"
        self.step(120)
        self.step(127)
        self.assertFalse(s.draining)
        self.session.start.assert_called_once_with(handover=True)
        s.dial.assert_not_called()
        self.assertEqual(s.command(["hang-up","256"]),"call=256")
        self.assertEqual(self.control.recv(128),b"hang-up")

    def test_no_migration_during_ring(self):
        self.lost()
        self.session.start.assert_not_called()
        self.s.dial.assert_not_called()

    def test_user_dial_only_once_and_immediate_link_notification(self):
        s=self.s
        s.voice.event(s,"ended")
        self.window.tell("ready")
        self.step(109)
        self.assertEqual(s.command(["dial","05000000000"]), "call=256")
        self.assertEqual(self.control.recv(128),b"dial +905000000000")
        s.voice.event(s,"active")
        read,write=socket.socketpair(socket.AF_UNIX,socket.SOCK_DGRAM)
        self.addCleanup(read.close)
        self.addCleanup(write.close)
        read.setblocking(False)
        with patch.object(runtime,"link_events",return_value=read):
            self.step(110)
            self.assertIn(read,s.waiters())
            write.send(b"link unrelated")
            self.step(110.1)
            self.session.start.assert_not_called()
            self.wlan.return_value=None
            write.send(b"lost")
            self.step(110.2)
        self.assertEqual(self.control.recv(128),live.move_command(BEARER))
        self.window.tell("handover",result="same-address")
        self.step(111)
        self.assertEqual(self.s.state["ims_call"],LTE)
        self.assertEqual(self.s.calls.calls[CALL_ID]["direction"],"outgoing")
        with self.assertRaises(ValueError):
            s.command(["dial","05000000000"])
        self.assertFalse(runtime.select.select([self.control],[],[],0)[0])
        self.session.start.assert_called_once_with(handover=True)
        self.s.dial.assert_not_called()

    def test_no_preference_changes_and_no_implicit_move_from_api(self):
        self.s.voice.event(self.s,"active")
        before=self.settings.read_bytes()
        for cmd in (["ims","move"],["ims","transfer","on"],["ims","handover"]):
            with self.assertRaises(ValueError):
                self.s.command(cmd)
        self.assertEqual(before,self.settings.read_bytes())
        self.session.start.assert_not_called()

    def test_unconfirmed_ownership_does_not_retry_or_start_a_second_call(self):
        s=self.s
        s.voice.event(s,"active")
        self.session.start.side_effect = pdn.PDNError("cid-conflict")
        self.session.finish.return_value = "unconfirmed"
        self.lost()
        self.step(180)
        self.assertIn(LTE,s.policy.hold)
        self.assertEqual(s.transfer,{"result":"cid-conflict"})
        self.assertFalse(s.path)
        self.session.start.assert_called_once_with(handover=True)
        s.dial.assert_not_called()

    def test_transfer_reports_media_only_when_new_counters_advance(self):
        s=self.s
        s.voice.event(s,"active")
        self.lost()
        self.window.tell("handover",result="same-address")
        self.step(116)
        for n,rx in enumerate((115,115,118)):
            self.window.tell("progress",result="media",codec="AMR-WB",exit=0,tx=100+n,
                             rx=rx,ear=90+n,mic=100+n,response=200,lost=0,reverse=0)
            self.step(117+n)
            self.assertEqual(s.transfer.get("media"), "two-way" if n==2 else None)
        self.assertNotIn("115",json.dumps(s.transfer))
        s.dial.assert_not_called()

    def test_ended_call_cannot_supply_the_next_calls_counters(self):
        s=self.s
        s.voice.event(s,"active")
        self.lost()
        self.window.tell("handover",result="same-address")
        self.step(116)
        for i in range(3):
            if i==1:
                s.voice.event(s,"ended")
                s.voice.event(s,"incoming","","incoming")
                s.voice.event(s,"active")
            self.window.tell("progress",result="media",codec="AMR-WB",exit=0,tx=100+i,
                             rx=50+i,ear=90+i,mic=100+i,response=200,lost=0,reverse=0)
            self.step(117+i)
        self.assertNotIn("media",s.transfer)

    def test_data_disabled(self):
        self.s.voice.event(self.s,"active")
        self.s.state["data_wanted"] = False
        self.lost()
        self.session.start.assert_not_called()

    def test_not_volte_enabled(self):
        self.s.voice.event(self.s,"active")
        self.s.prefs = runtime.Preference(False,True)
        self.lost()
        self.session.start.assert_not_called()

    def test_4g_limit_does_not_supply_lte_when_the_serving_cell_is_3g(self):
        s=self.s
        s.state.update(max="4g", max_active="4g", lte=True, lte_active=True,
                       umts=True, umts_active=True, rat="3G", reachable=True)
        self.assertTrue(s.prefs.volte and s.prefs.wifi and s.state["data"])
        s.voice.event(s,"active")
        self.step(110)
        self.assertFalse(s.lte_available())
        self.lost()
        self.session.start.assert_not_called()
        self.assertNotEqual(s.state["ims_call"],LTE)
        s.dial.assert_not_called()

    def test_3g_limit_does_not_retry_the_wifi_call_as_a_new_call(self):
        s=self.s
        s.state.update(max="3g", max_active="3g", lte=False, lte_active=False,
                       umts=True, umts_active=True, rat="3G", reachable=True)
        s.voice.event(s,"active")
        self.lost()
        self.session.start.assert_not_called()
        s.dial.assert_not_called()

    def test_not_roaming(self):
        self.s.voice.event(self.s,"active")
        self.s.saw_roaming = True
        self.lost()
        self.session.start.assert_not_called()

    def test_registrar_notice_cannot_inject_transfer(self):
        self.window.tell("handover",result="same-prefix")
        self.s.tick()
        self.assertFalse(self.s.path)
        self.session.start.assert_not_called()
        self.s.dial.assert_not_called()

    def test_no_redial_on_prefix_mismatch(self):
        self.s.voice.event(self.s,"active")
        self.lost()
        self.window.tell("handover",result="handover-prefix")
        self.step(116)
        self.assertFalse(self.s.calls.calls)
        self.assertEqual(self.s.state["call"],"idle")
        self.assertEqual(self.s.transfer["result"],"handover-prefix")
        self.session.finish.assert_called_once()
        self.s.dial.assert_not_called()

    def test_transfer_timeout(self):
        self.s.voice.event(self.s,"active")
        self.lost()
        self.step(140)
        self.assertEqual(self.s.transfer["result"],"timeout")
        self.session.finish.assert_called_once()
        self.s.dial.assert_not_called()
