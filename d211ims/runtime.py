"""IMS support for the XMM7480, within the phone's single ARI owner.

No call is originated by a timer, an access change, or a registration result.
Only 'dial NUMBER' from the existing, group-restricted phone socket can dial.
"""
import fcntl
import json
import os
from pathlib import Path
import re
import resource
import select
import signal
import socket
import struct
import subprocess
import sys
import time

if __name__ == "__main__" and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    __package__ = "d211ims"

from . import owner
from .control import CALL_ID, VOICE_COMMANDS
from .live import MOVE_OK, boot_time, move_command
from .pdn import PDNError
from .policy import Access, Preference, SETTINGS, LTE, WIFI
from .registration import load_library

XFRM = Path("/proc/net/xfrm_stat")
RADIO = ("data", "on", "off", "toggle", "max", "lte", "3g")


def wifi_link():
    """Return only an in-memory token for changes. Never read or log the SSID."""
    found = []
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            for dev in Path("/sys/class/net").iterdir():
                if (not re.fullmatch(r"[A-Za-z0-9_-]{1,15}", dev.name) or
                        not ((dev/"phy80211").exists() or (dev/"wireless").exists()) or
                        (dev/"operstate").read_text().strip() != "up"):
                    continue
                try:
                    req = struct.pack("256s",dev.name.encode("ascii"))
                    addr = fcntl.ioctl(sock, 0x8915, req)[20:24]  # SIOCGIFADDR
                    if addr[:2] != b"\xa9\xfe" and addr != bytes(4):
                        found.append((socket.if_nametoindex(dev.name), addr))
                except OSError:
                    continue
    except OSError:
        return None
    return found[0] if len(found) == 1 else None


def link_events():
    """Wake the existing owner on carrier or IPv4 loss during an answered call."""
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, socket.NETLINK_ROUTE) as events:
        events.bind((0, 1 | 0x10))  # RTMGRP_LINK | RTMGRP_IPV4_IFADDR
        events.setblocking(False)
        return events.dup()


def supported():
    if not XFRM.is_file():
        return False
    import board
    if not (board.detect() or {}).get("ims") or not board.PCM.is_dir():
        return False
    if not all((owner.PACKAGE / path).is_file() for path in (
            "out/voice/d211-ims-media", "out/voice/libvo-amrwbenc.so.0", "out/ike/charon")):
        return False
    try:
        load_library()
    except (OSError, PDNError, AttributeError):
        return False
    return True


def extend(cell):
    class Phone(owner.extend(cell)):
        continuous = True
        mutual = True

        def __init__(self, settings=SETTINGS):
            super().__init__()
            self.settings = settings
            self.prefs = Preference.read(settings)
            self.policy = Access()
            self.running = True
            self.draining = False
            self.path = ""
            self.began = self.online_at = self.next_probe = self.link_since = 0
            self.prevent_dial = 0
            self.link = self.bound_link = None
            self.saw_roaming = False
            self.watcher = None
            self.moving = None
            self.transfer = {}
            self.last = {}
            self.state.update(ims_supported=True, ims="", ims_call="", ims_pending="",
                              ims_volte=self.prefs.volte, ims_wifi=self.prefs.wifi,
                              ims_stopping=False, ims_blocked=[])

        @property
        def occupied(self):
            return (bool(self.calls.calls) or self.state["call"] != "idle" or
                    (self.voice is not None and self.voice.reserved and not self.voice.finished)
                    or boot_time() < self.prevent_dial)

        def indication(self, frame, fields):
            super().indication(frame, fields)
            if (frame["group"],frame["id"]) in ((7,539),(7,769)):
                ps, plmn, roaming = (6,11,13) if frame["id"] == 539 else (5,10,12)
                ident = fields.get(plmn,b"")
                if fields.get(ps) == bytes(4):
                    self.saw_roaming = (fields.get(roaming) != bytes(4)
                                        or ident[:4] != owner.TT_LTE[:4])

        def have_modem(self, port):
            return (port is not None and port is self.port and self.state["modem"]
                    and self.state["activation"] == "active" and not self.saw_roaming
                    and getattr(port, "activation_state", 0) in (0, None))

        def lte_available(self):
            s = self.state
            return (self.have_modem(self.port) and self.ps_home and self.ims_home
                    and s["lte"] and s["rat"] == "4G" and s["registered"]
                    and s["data"] and s["data_wanted"] and not self.closing
                    and self.stop_pending is None and self.starting_cid is None
                    and not self.start_uncertain and not self.stop_book.get("unanswered")
                    and self.port.ipv4_retry_at is None and
                    (self.path == LTE or
                     (self.recovery_since is None and s["reachable"] is not False)))

        def access_ready(self, port):
            if not self.have_modem(port):
                return False
            if self.path == WIFI:
                # The Wi-Fi session has no cellular PDP or MUX. Keep its
                # registration valid across a cellular data on/off operation.
                return bool(self.bound_link) and self.link == self.bound_link
            if self.path == LTE:
                if self.ims_worker and (self.draining or self.occupied):
                    return True  # The owner still checks the exact bearer/CID.
                return bool(self.lte_available())
            return False

        def wanted(self, now):
            wifi = (self.link and now - self.link_since >= 5 and self.have_modem(self.port))
            return self.policy.choose(self.prefs, now, wifi, self.lte_available(),
                                      self.path, self.occupied)

        def answered_wifi(self):
            return (self.path == WIFI and self.voice is not None and self.voice.enabled and
                    self.state.get("ims_call") == WIFI and self.state["call"] == "active"
                    and set(self.calls.calls) == {CALL_ID} and not self.draining)

        def watch_wifi(self):
            if not self.answered_wifi():
                self.unwatch()
                return
            if self.watcher is None:
                self.next_probe = 0
                try:
                    self.watcher = link_events()
                except OSError:
                    return
            for _ in range(16):
                try:
                    self.watcher.recv(65536)
                    self.next_probe = 0
                except BlockingIOError:
                    break
                except OSError:
                    self.next_probe = 0
                    self.unwatch()
                    break

        def unwatch(self):
            if self.watcher is not None:
                self.watcher.close()
                self.watcher = None

        def eligible(self):
            return (self.running and not self.draining and self.path == WIFI
                    and self.ims_worker is not None and self.voice is not None and self.voice.enabled
                    and self.prefs.wifi and self.prefs.volte and self.lte_available()
                    and not self.state["busy"] and LTE not in self.policy.hold
                    and boot_time() >= self.policy.after[LTE])

        def move_failed(self, reason):
            self.transfer = {"result":reason}
            self.ims_result = "state-changed"
            self.cleanup()

        def begin_transfer(self):
            # Only the private service loop calls this, never the socket API.
            if not self.eligible():
                return
            port = self.port
            try:
                if not cell.STATE_OK(self.fd):
                    return
                owner.link.check_parent()
                self.unwatch()
                self.ims_worker.stdin.write("P")
                self.ims_worker.stdin.flush()
                self.moving = boot_time()
                self.transfer = {"result":"requesting"}
                self.set(ims_pending=LTE)
                self.path = LTE
                self.ims = owner.Session(port, self.saved_cid,
                    lambda: self.port is port and self.lte_available() and self.running,
                    cell.cc.Control.request)
                bearer = self.ims.start(handover=True)
                self.ims_peers = len(bearer.pcscf)
                self.voice.transfer = "pending"
                self.voice.sock.sendall(move_command(bearer))
                self.transfer = {"result":"routing",
                                 "activation_ms":int(1000*(boot_time()-self.moving))}
            except PDNError as exc:
                self.move_failed(str(exc))
            except cell.cc.Rejected:
                self.move_failed("modem-refused")
            except (OSError, RuntimeError, ValueError, subprocess.SubprocessError):
                self.move_failed("setup-interrupted")

        def check_transfer(self):
            if self.moving is None:
                return
            elapsed = boot_time()-self.moving
            if self.voice and self.voice.transfer not in (MOVE_OK | {"pending", ""}):
                self.move_failed(self.voice.transfer)
            elif not self.voice or self.voice.finished:
                self.move_failed("worker-ended")
            elif self.voice.transfer in MOVE_OK:
                try:
                    self.ims_worker.stdin.write("M")
                    self.ims_worker.stdin.flush()
                except (ValueError,OSError):
                    self.move_failed("worker-ended")
                    return
                self.transfer.update(result=self.voice.transfer, route_ms=int(1000*elapsed))
                self.moving = self.bound_link = None
                self.voice.access = LTE
                self.set(ims=LTE, ims_pending="", ims_call=LTE if CALL_ID in self.calls.calls else "")
            elif self.voice.transfer != "pending" or elapsed >= 22:
                self.move_failed("timeout" if elapsed >= 22 else "worker-ended")

        def sample(self, now):
            self.watch_wifi()
            if now < self.next_probe:
                return
            self.next_probe = now + (.25 if self.answered_wifi() and self.watcher is None else 2)
            current = wifi_link() if self.prefs.wifi or self.path == WIFI else None
            if current != self.link:
                self.link, self.link_since = current, now

        def reconcile(self):
            now = boot_time()
            self.sample(now)
            if self.answered_wifi() and self.link != self.bound_link:
                self.begin_transfer()
                return
            if not self.running or self.occupied or self.draining or self.state["busy"] or self.moving is not None:
                return
            want = self.wanted(now)
            if self.path:
                if self.path != want:
                    self.request_close()
                return
            if not want:
                return
            # Avoid opening and closing LTE while a just-acquired Wi-Fi
            # address is settling. No gap if LTE was already working.
            if (want == LTE and self.prefs.wifi and self.link and
                    now-self.link_since < 5 and WIFI not in self.policy.hold):
                return
            self.path = want
            self.bound_link = self.link if want == WIFI else None
            self.ims_mode = "wifi-call" if want == WIFI else "call"
            self.ims_done = False
            self.auth_progress = None
            self.began, self.online_at = now, 0
            self.ims_result, self.ims_release = "starting", "none"
            self.set(ims_pending=want)
            self.start_check()
            if self.path and not self.ims_worker:
                self.cleanup()
            if self.ims_worker:
                self.ims_deadline = time.monotonic()+100

        def request_close(self):
            if self.draining or not self.path:
                return
            self.unwatch()
            self.draining = True
            self.set(ims_stopping=True)
            # Use the same SIP channel to remove only our Contact. The
            # outer Wi-Fi tunnel must outlive the protected response.
            if self.voice and not self.voice.finished:
                try:
                    self.voice.sock.sendall(b"close")
                except OSError:
                    pass
            self.ims_deadline = time.monotonic()+22

        def close_wait(self):
            self.request_close()
            end = time.monotonic()+23
            while self.ims_worker and time.monotonic()<end:
                self.tick()
                if self.ims_worker:
                    select.select(self.waiters(), [], [], .2)
            if self.path:
                self.cleanup()

        def tick(self):
            if not self.ims_worker:
                return
            if self.voice and self.voice.enabled and not self.draining:
                if boot_time()-self.voice.heartbeat < 70:
                    self.ims_deadline = time.monotonic()+75
            super().tick()
            self.check_transfer()
            if self.voice and self.voice.transfer_duplex and self.transfer.get("result") in MOVE_OK:
                self.transfer["media"]="two-way"
            if self.voice and self.voice.enabled and not self.draining:
                now = boot_time()
                if not self.online_at:
                    self.online_at = now
                    self.set(ims_pending="")
                if now-self.online_at >= 120:
                    self.policy.reset(self.path)
            elif (self.voice and self.voice.finished and not self.draining):
                self.ims_deadline = min(self.ims_deadline,time.monotonic()+22)
                if self.state["ims_pending"]:
                    self.set(ims_pending="")

        def cleanup(self):
            self.unwatch()
            if self.moving is not None:
                if self.transfer.get("result") in ("requesting", "routing"):
                    self.transfer = {"result":"interrupted"}
                self.moving = None
            path, control = self.path, self.voice
            requested, online = self.draining, bool(self.online_at)
            reason = control.last.get("result","") if control else ""
            super().cleanup()
            self.voice = None
            self.path = ""
            self.draining = False
            self.bound_link = None
            self.online_at = 0
            if not path:
                return
            now = boot_time()
            outcome, release = self.ims_result, self.ims_release
            self.last = dict(access=path, result=outcome, release=release, voice=reason,
                             media_exit=control.last.get("exit",0) if control else 0,
                             renewals=control.renewals if control else 0)
            if release in ("unconfirmed","ownership-lost") and path == LTE:
                self.policy.failed(path,now,outcome,release)
            elif requested:
                if not online or outcome.startswith("registered-released-"):
                    self.policy.reset(path)
                else:
                    self.policy.failed(path,now,outcome,release)
            elif online and reason == "ims-refresh" and outcome.startswith("registered-released-"):
                # A fresh 401 needs another single-use card and clean SAs.
                self.policy.after[path] = now+2
            elif online and outcome == "state-changed":
                self.policy.after[path] = now+5
            else:
                self.policy.failed(path,now,outcome,release)
            self.set(ims="", ims_call="", ims_stopping=False, ims_pending="",
                     ims_blocked=sorted(self.policy.hold))

        def info(self):
            c = self.voice
            return json.dumps({
                "volte":self.prefs.volte, "wifi":self.prefs.wifi,
                "registered":self.state.get("ims",""), "pending":self.state["ims_pending"],
                "stopping":self.draining, "blocked":sorted(self.policy.hold),
                "last":self.last, "renewals":c.renewals if c else 0,
                "transfer":self.transfer,
                "uptime":int(boot_time()-self.online_at) if self.online_at else 0,
                "media":c.last if c and CALL_ID in self.calls.calls else {},
            },separators=(",",":"))

        def preference(self, args):
            if args == ["status"]:
                return self.info()
            if len(args)!=2:
                raise ValueError(cell.Message("unknown_command"))
            try:
                new = self.prefs.change(*args)
            except ValueError:
                raise ValueError(cell.Message("unknown_command")) from None
            if new == self.prefs:
                return
            if self.occupied or self.draining:
                raise RuntimeError(cell.Message("control_busy"))
            cell.write_json(self.settings,vars(new),0o600)
            self.prefs = new
            if args[1] == "on":
                self.policy.reset(WIFI if args[0] == "wifi" else LTE)
            self.next_probe = 0
            self.set(ims_volte=new.volte,ims_wifi=new.wifi,
                     ims_blocked=sorted(self.policy.hold),error="")
            self.reconcile()

        def command(self, words):
            op = words[0].lower() if words else ""
            self.tick()
            if op=="ims":
                return self.preference([s.lower() for s in words[1:]])
            if op in VOICE_COMMANDS:
                if op=="dial":
                    if self.occupied or self.draining:
                        raise ValueError(cell.Message("control_busy"))
                    if self.voice and self.voice.enabled:
                        return self.voice.command(cell,self,words)
                    # No IMS binding. Use the original service exactly once,
                    # only on explicit dial. Never retry a failed IMS dial.
                    if len(words)==2:
                        answer = cell.Service.command(self,words)
                        self.prevent_dial = boot_time()+5
                        return answer
                elif CALL_ID in self.calls.calls:
                    if not self.voice or self.draining:
                        raise ValueError(cell.Message("no_call"))
                    return self.voice.command(cell,self,words)
                elif op in ("hang-up","answer") and len(words)==2 and words[1]==str(CALL_ID):
                    raise ValueError(cell.Message("no_call"))
            elif op in RADIO:
                if self.occupied or self.draining:
                    raise RuntimeError(cell.Message("control_busy"))
                if self.path and not (self.path == WIFI and op in ("data","toggle","on","off")):
                    self.close_wait()
                    if self.occupied:
                        raise RuntimeError(cell.Message("control_busy"))
            return cell.Service.command(self, words)

        def data_off(self, **kwargs):
            # Also covers the original service's automatic data recovery.
            if self.path == LTE:
                self.close_wait()
            return super().data_off(**kwargs)

        def monitor_data(self):
            if self.moving is not None or (self.path == LTE and self.occupied):
                return
            return super().monitor_data()

        def waiters(self):
            read = []
            if self.watcher is not None:
                read.append(self.watcher)
            for card in (self.ike_card,self.ims_card):
                if card and not card.used:
                    read.append(card.connection)
            if self.voice and not self.voice.finished:
                read.append(self.voice.sock)
            if self.ims_worker and self.ims_worker.stdout:
                read.append(self.ims_worker.stdout)
            return read

        def shutdown(self, *args):
            self.running = False

        def serve(self):
            # Preserve the pinned owner loop, adding control and one-shot
            # card sockets to its select set so incoming calls wake it.
            signal.signal(signal.SIGTERM,self.shutdown)
            signal.signal(signal.SIGINT,self.shutdown)
            cell.RUN.mkdir(mode=0o755,exist_ok=True)
            cell.SOCKET.unlink(missing_ok=True)
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as server:
                server.bind(str(cell.SOCKET))
                os.chown(cell.SOCKET,0,cell.pwd.getpwnam(cell.USER).pw_gid)
                os.chmod(cell.SOCKET,0o660)
                server.listen(4)
                self.publish()
                try:
                    while self.running:
                        self.attach()
                        inputs = [server] + self.waiters()
                        if self.port:
                            inputs.append(self.fd)
                        ready = select.select(inputs,[],[],2)[0]
                        if not self.running:
                            break
                        self.tick()
                        try:
                            if self.port and self.fd in ready:
                                self.drain()
                            if self.port and time.monotonic()>=self.poll:
                                self.refresh()
                            self.maybe_load_region()
                            self.ack_sms()
                        except (OSError,RuntimeError) as exc:
                            self.detach(cell.describe(exc) if os.path.exists(cell.cc.DEVICE) else "")
                        if server in ready:
                            conn, _ = server.accept()
                            self.handle(conn)
                        self.check_stopped()
                        self.cold_start()
                        self.retry_data()
                        self.monitor_data()
                        self.reconcile()
                        self.publish()
                finally:
                    self.running = False
                    self.close_wait()
                    cell.SOCKET.unlink(missing_ok=True)
    return Phone


def main():
    if os.geteuid() or sys.argv[1:] not in ([], ["--check"]):
        raise SystemExit(2)
    resource.setrlimit(resource.RLIMIT_CORE, (0,0))
    owner.check_owner()
    sys.path.insert(0, str(owner.BASE))
    import cellulard
    has_ims = supported()
    if sys.argv[1:]:
        print("Provider verified. IMS available:", has_ims)
        return
    cls = extend(cellulard) if has_ims else cellulard.Service
    cls().serve()


if __name__ == "__main__":
    main()
