"""Synthetic events on a local socket with the installed owner's Python API."""
import io
import json
from pathlib import Path
import socket
import sys
from tempfile import TemporaryDirectory
import time
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import patch, Mock
from d211ims import runtime as rt, owner, wifi
from d211ims.policy import Preference, Access, WIFI, LTE
from d211ims.control import Control, CALL_ID
from d211ims.live import LiveWindow
from d211ims import media

sys.path[:0] = [str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480" / part)
                for part in ("", "boot")]
import cellulard as cell

class PolicyTests(TestCase):
    def test_provider_paths_match_the_service_directories(self):
        from d211ims import policy, epdg
        run = Path("/run/cellular")
        state = Path("/var/lib/cellular")
        self.assertEqual(cell.SOCKET, run / "control.sock")
        self.assertEqual(cell.STATUS, run / "status.json")
        self.assertEqual(cell.LAUNCH_LOCK, run / "start.lock")
        self.assertEqual(cell.cc.STATE, run / "pdp.json")
        self.assertEqual(cell.cc.PENDING, run / "pdp-reconnect.json")
        self.assertEqual(cell.PREFS, state / "settings.json")
        self.assertEqual(policy.SETTINGS, state / "ims.json")
        self.assertEqual(cell.SMS_SPOOL, state / "incoming-sms")
        self.assertEqual(cell.cc.TICKET, cell.TICKET)
        self.assertEqual(cell.TICKET, state / "activation-ticket.der")
        self.assertEqual(cell.cc.firmware.DIRECTORY, state / "firmware")
        self.assertEqual(epdg.PRIVATE, run / "ims/ike")
        self.assertIn("unix://" + str(epdg.VICI), epdg.CONF)

    def test_production_worker_runs_unprivileged_with_session_sockets_only(self):
        with patch.object(media.os,"geteuid",return_value=0), \
                patch.object(media.pwd,"getpwnam",return_value=SimpleNamespace(pw_uid=1000)):
            cmd=media.media_unit(False)
        self.assertIn("--uid=tablet",cmd)
        self.assertIn("--property=ProtectHome=tmpfs",cmd)
        self.assertIn("--property=PrivateNetwork=yes",cmd)
        self.assertIn("--property=RestrictAddressFamilies=AF_UNIX",cmd)
        self.assertEqual([c for c in cmd if "Bind" in c],
                         ["--property=BindReadOnlyPaths=/run/user/1000/pulse/native /run/user/1000/bus"])
        self.assertEqual(cmd[-1],"--handoff")

    def test_read_settings_requires_opt_in(self):
        with TemporaryDirectory() as d:
            p=Path(d)/"ims.json"
            for content in (None,"", "[]", "{", '{"volte": 1,"wifi":"on"}',
                            '{"volte":true,"other":true}'):
                if content is not None:
                    p.write_text(content)
                self.assertEqual(Preference.read(p), Preference())
            for edit in (("wifi","ON"),("volte","true"),("ims","off")):
                with self.assertRaises(ValueError):
                    Preference().change(*edit)

    def test_access_and_backoff(self):
        a=Access()
        p=Preference(True,True)
        self.assertEqual(a.choose(p,10,True,True), WIFI)
        self.assertEqual(a.choose(p,10,True,True,LTE,True), LTE)
        self.assertEqual(a.choose(p,10,False,True,WIFI,True), WIFI)
        self.assertEqual(a.choose(p,10,False,False),"")
        a.failed(WIFI,10,"wifi-no-gateway","released")
        self.assertEqual(a.choose(p,39,True,True), LTE)
        self.assertEqual(a.choose(p,40,True,True), WIFI)
        a.failed(WIFI,40,"wifi-no-response","none")
        self.assertEqual(a.after[WIFI],100)
        a.failed(WIFI,110,"usim-network-auth","released")
        self.assertEqual(a.choose(p,100000,True,True),LTE)
        a.failed(LTE,220,"setup-interrupted","unconfirmed")
        self.assertEqual(a.choose(p,100000,True,True),"")
        a.reset(WIFI)
        self.assertEqual(a.choose(p,100000,True,True),WIFI)

    def test_no_ims_without_xfrm(self):
        with patch.object(rt, "XFRM") as probe, patch.object(rt, "load_library") as load:
            probe.is_file.return_value = False
            self.assertFalse(rt.supported())
            load.assert_not_called()

    def test_wifi_never_claims_a_mobile_bearer(self):
        saved=Mock(side_effect=AssertionError)
        guard=wifi.Guard(object(),lambda:True,saved,standalone=True)
        self.assertTrue(guard.exclusive(None))
        self.assertFalse(guard.exclusive(2))
        guard.finish()
        self.assertFalse(guard.exclusive(None))

class RuntimeTests(TestCase):
    def switched(self,p):
        self.addCleanup(p.stop)
        return p.start()

    def setUp(self):
        temp=TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.settings=Path(temp.name)/"ims.json"
        cell.write_json(self.settings,dict(volte=True,wifi=True),0o600)
        self.switched(patch.object(cell,"STOP_STATE",Path(temp.name)/"missing"))
        self.switched(patch.object(cell,"PREFS",Path(temp.name)/"missing"))
        self.switched(patch.object(cell.Service,"publish"))
        self.clock=self.switched(patch.object(rt,"boot_time",return_value=100))
        self.wlan=self.switched(patch.object(rt,"wifi_link",return_value=None))
        self.s=s=rt.extend(cell)(self.settings)
        s.port=SimpleNamespace(ipv4_retry_at=None,activation_state=0)
        s.ps_home=s.ims_home=True
        s.state.update(data=True,data_wanted=True,activation="active",rat="4G",
                       registered=True,modem=True)
        s.start_check=Mock(side_effect=self.launch)
        s.emit=Mock()
        s.dial=Mock(return_value="call=1")

    def launch(self):
        s=self.s
        self.assertTrue(owner.ready(s,s.port))
        a,b=socket.socketpair(socket.AF_UNIX,socket.SOCK_SEQPACKET)
        self.addCleanup(a.close)
        self.addCleanup(b.close)
        self.control=b
        b.settimeout(.1)
        s.voice=Control(a,s.path)
        s.ims=SimpleNamespace(port=s.port,closed=False,owned=None,
                              observe=Mock(),exclusive=lambda _:True,finish=lambda:"released")
        s.ims_worker=Mock(stdout=io.StringIO("registered-released-tcp-ready"))
        s.ims_worker.poll.return_value=None
        s.ims_worker.returncode=0
        self.window=LiveWindow(b)
        self.window.tell("ready")

    def step(self,t):
        self.clock.return_value=t
        self.s.tick()
        self.s.reconcile()
        self.s.tick()

    def open(self,path):
        if path==WIFI:
            self.wlan.return_value="private-test-link"
            self.step(100)
            self.assertFalse(self.s.path)
        self.step(108)
        self.assertEqual(self.s.state["ims"],path)
        self.assertFalse(self.s.state["ims_pending"])

    def finish(self):
        self.window.control()
        self.assertTrue(self.window.closing)
        self.window.tell("closing")
        self.s.ims_worker.poll.return_value=0
        self.s.tick()
        self.assertFalse(self.s.path)
        self.assertFalse(self.s.voice)

    def test_idle_handover_and_loss(self):
        self.open(LTE)
        self.wlan.return_value="private-test-link"
        self.step(110)
        self.assertEqual(self.s.path,LTE)
        self.step(116)
        self.assertTrue(self.s.draining)
        with self.assertRaises(ValueError):
            self.s.command(["dial","05000000000"])
        self.finish()
        self.step(118)
        self.assertEqual(self.s.state["ims"],WIFI)
        self.wlan.return_value=None
        self.step(120)
        self.step(122)
        self.assertEqual(self.s.state["ims"],LTE)
        self.s.dial.assert_not_called()
        self.assertEqual(self.s.start_check.call_count,3)

    def test_wifi_without_internet_or_mobile_coverage(self):
        self.s.state.update(data=False, data_wanted=False,rat="",registered=False)
        self.s.ps_home=self.s.ims_home=False
        self.open(WIFI)
        self.assertEqual(self.s.state["ims"],WIFI)
        self.s.indication({"group":7,"id":769},{5:bytes(4),10:bytes(12),12:bytes(4)})
        self.step(114)
        self.assertFalse(self.s.path)

    def test_brief_wifi_loss_recovers_after_a_clean_lte_release(self):
        # Drop the address for one 2s sample, then regain the same address.
        # A previous registration must not survive just because the IP matches.
        s = self.s
        self.open(WIFI)
        previous = s.voice
        self.step(700)
        self.wlan.return_value = None
        self.step(702)
        self.step(703)
        self.assertTrue(previous.finished)
        self.assertEqual(s.state["ims"], LTE)
        self.wlan.return_value = "private-test-link"
        self.step(704)
        self.step(710)
        self.assertEqual(s.state["ims"], LTE)
        self.assertFalse(s.draining)
        self.step(735)
        self.assertTrue(s.draining)
        self.finish()
        self.step(737)
        self.assertEqual(s.state["ims"], WIFI)
        self.assertIsNot(s.voice, previous)
        self.assertEqual((s.last["access"], s.last["release"]), (LTE, "released"))
        self.assertEqual(s.state["ims_blocked"], [])
        self.assertEqual(Preference.read(self.settings), Preference(True, True))
        self.assertEqual(s.start_check.call_count, 3)
        self.assertFalse(s.calls.calls)
        s.dial.assert_not_called()

    def test_refresh_requiring_auth_replaces_only_the_expired_binding(self):
        s = self.s
        self.open(LTE)
        previous = s.voice
        self.window.tell("renewed")
        self.step(1908)
        self.assertEqual(json.loads(s.info())["renewals"], 1)
        self.window.result = "ims-refresh"
        self.window.status()
        self.window.tell("closing")
        s.ims_worker.poll.return_value = 0
        self.step(3708)
        self.assertFalse(s.state["ims"])
        self.assertTrue(previous.finished)
        self.assertEqual(s.last["renewals"], 1)
        self.assertEqual(s.last["voice"], "ims-refresh")
        self.step(3709)
        self.assertFalse(s.path)
        self.step(3710)
        self.assertEqual(s.state["ims"], LTE)
        self.assertIsNot(s.voice, previous)
        self.assertEqual(json.loads(s.info())["renewals"], 0)
        self.assertEqual(s.start_check.call_count, 2)
        self.assertFalse(s.calls.calls)
        s.dial.assert_not_called()

    def test_service_construction_reloads_options_but_no_prior_call_or_binding(self):
        s = self.s
        self.open(WIFI)
        s.command(["ims", "volte", "off"])
        self.window.tell("renewed")
        self.step(200)
        self.assertEqual(json.loads(s.info())["renewals"], 1)
        # A new instance must prove registration with the new live session.
        fresh = rt.extend(cell)(self.settings)
        view = json.loads(fresh.info())
        self.assertEqual((view["volte"], view["wifi"]), (False, True))
        self.assertEqual((view["registered"], view["renewals"], view["uptime"]), ("", 0, 0))
        self.assertEqual((fresh.state["call"], fresh.state["ims_call"]), ("idle", ""))
        self.assertFalse(fresh.calls.calls)
        self.assertIsNone(fresh.voice)

    def test_no_media_or_personal_data_in_status(self):
        s=self.s
        self.open(WIFI)
        self.assertEqual(s.command(["dial","05000000000"]),"call=256")
        self.assertEqual(self.control.recv(128),b"dial +905000000000")
        with self.assertRaises(ValueError):
            s.command(["dial","05000000000"])
        self.assertNotIn("5000000000",json.dumps(s.state))
        self.assertNotIn("5000000000",s.command(["ims","status"]))
        for cmd in (["ims","wifi","off"],["max","3g"],["data","off"]):
            with self.assertRaises(RuntimeError):
                s.command(cmd)
        s.dial.assert_not_called()
        self.assertTrue(s.prefs.wifi)

    def test_do_not_move_live_call(self):
        s=self.s
        self.open(LTE)
        s.voice.event(s,"incoming","","incoming")
        s.command(["answer","256"])
        self.assertEqual(self.control.recv(128),b"answer")
        s.voice.event(s,"active")
        self.wlan.return_value="a"
        self.step(110)
        self.step(220)
        self.assertTrue(s.voice.enabled)
        self.assertFalse(s.draining)
        self.assertEqual(s.path,LTE)
        s.voice.event(s,"ended")
        self.window.tell("ready")
        self.step(230)
        self.assertTrue(s.draining)
        self.finish()
        self.step(240)
        self.assertEqual(s.state["ims"],WIFI)
        s.dial.assert_not_called()

    def test_ims_settings_file_and_stable_replay(self):
        self.open(WIFI)
        self.s.command(["ims","wifi","off"])
        self.assertTrue(self.s.draining)
        self.assertEqual(Preference.read(self.settings),Preference(True,False))
        self.assertEqual(self.settings.stat().st_mode & 0o777,0o600)
        self.finish()
        self.step(113)
        self.assertEqual(self.s.path,LTE)
        self.assertNotIn("private-test-link", self.s.info())
        self.assertEqual(json.loads(self.s.info())["last"]["release"],"released")
        self.s.command(["ims","volte","off"])
        self.finish()
        self.step(130)
        self.assertFalse(self.s.path)
        self.assertFalse(self.s.state["ims_wifi"])
        self.assertFalse(self.s.state["ims_volte"])
        self.assertEqual(self.s.command(["dial","05000000000"]),"call=1")
        with self.assertRaises(ValueError):
            self.s.command(["dial","05000000000"])
        self.s.dial.assert_called_once()

    def test_failed_authentication_and_settings_reset(self):
        self.open(WIFI)
        s=self.s
        s.ims_worker.stdout=io.StringIO("wifi-identity")
        s.ims_worker.poll.return_value=1
        self.step(110)
        self.assertEqual(s.state["ims_blocked"],[WIFI])
        self.assertEqual(s.state["ims"],LTE)
        self.step(12000)
        self.assertFalse(s.draining)
        s.command(["ims","wifi","off"])
        self.step(12004)
        s.command(["ims","wifi","on"])
        self.step(12011)
        self.assertEqual(s.state["ims_blocked"],[])
        self.assertTrue(s.draining)
        s.dial.assert_not_called()

    def test_card_and_window_logging_constraints(self):
        self.s.state.update(data=False,data_wanted=False)
        self.step(115)
        self.assertFalse(self.s.path)
        self.s.state.update(data=True,data_wanted=True)
        self.step(120)
        c=self.s.voice
        self.assertIn(c.sock,self.s.waiters())
        self.window.tell("renewed")
        self.s.tick()
        self.assertEqual(json.loads(self.s.info())["renewals"],1)
        self.window.tell("closing")
        self.s.tick()
        self.assertNotIn(c.sock,self.s.waiters())
        self.assertFalse(self.s.state["ims"])
        self.s.dial.assert_not_called()

    def test_rejected_dial_is_never_retried(self):
        self.open(WIFI)
        for num in ("112","911","5555","123a","*123#"):
            with self.assertRaises(ValueError):
                self.s.command(["dial",num])
        self.assertFalse(self.s.voice.reserved)
        with patch.object(self.s.voice,"command",side_effect=BrokenPipeError()):
            with self.assertRaises(BrokenPipeError):
                self.s.command(["dial","05000000000"])
        self.s.dial.assert_not_called()

    def test_exit_reason_only_survives_with_an_integer_code(self):
        self.open(WIFI)
        self.window.media.code=42
        self.window.result="ims-worker"
        self.window.status()
        self.window.tell("closing")
        self.s.ims_worker.poll.return_value=0
        self.s.tick()
        self.assertEqual(self.s.last["media_exit"],42)
        self.assertEqual(self.s.last["voice"],"ims-worker")
        self.assertFalse(self.s.path)

    def test_bad_ui_request_does_not_change_state(self):
        for rest in (["volte","true"],["wifi","toggle"],["all","on"],[],["wifi","off","on"]):
            with self.assertRaises(ValueError):
                self.s.command(["ims"]+rest)
        self.assertEqual(Preference.read(self.settings),Preference(True,True))

    def test_disconnection_clears_active_call_and_cannot_route_id_to_modem(self):
        s=self.s
        self.open(LTE)
        s.voice.event(s,"incoming","","incoming")
        self.assertIn(CALL_ID,s.calls.calls)
        self.control.close()
        s.tick()
        self.assertFalse(s.calls.calls)
        with self.assertRaises(ValueError):
            s.command(["answer",str(CALL_ID)])
        self.assertEqual(s.state["call"],"idle")
        self.assertFalse(s.state["ims_call"])
        self.assertFalse(s.state["ims"])

    def test_malformed_voice_reply_never_becomes_a_status_field(self):
        self.open(WIFI)
        self.window.tell("progress",result="bad secret value",codec="AMR")
        self.s.tick()
        self.assertNotIn("bad secret value",self.s.info())
        self.assertFalse(self.s.path)
        self.s.dial.assert_not_called()

    def test_error_sets_a_retry_delay(self):
        s=self.s
        s.start_check=Mock()
        self.step(108)
        self.assertFalse(s.path)
        self.step(112)
        s.start_check.assert_called_once()
        self.step(139)
        self.assertEqual(s.start_check.call_count,2)

    def test_unsupported_carrier_no_link(self):
        s=self.s
        s.indication({"group":7,"id":769},{5:bytes(4),10:b"\x01"*12,12:bytes(4)})
        self.wlan.return_value="a"
        self.step(100)
        self.step(115)
        s.start_check.assert_not_called()
