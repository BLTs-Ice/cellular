"""Manage an IMS bearer alongside the existing ARI owner."""
import hashlib
import json
from pathlib import Path
import socket
import struct
import subprocess
import sys
import time

if __name__ == "__main__" and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    __package__ = "d211ims"

from . import link
from .pdn import Session, PDNError

PACKAGE = Path(__file__).resolve().parents[1]
BASE = PACKAGE / "providers/xmm7480"
TT_LTE = struct.pack("<HHII", 286, 3, 0, 3)
CHECK = ["ims-link-check"]
STATUS = ["ims-link-status"]


def check_owner():
    """Reject incomplete installs and writable provider code before touching the SIM."""
    import stat
    import re

    def secure(path, directory=False):
        st = path.lstat()
        kind = stat.S_ISDIR if directory else stat.S_ISREG
        if st.st_uid or st.st_mode & 0o022 or not kind(st.st_mode):
            raise PDNError("unsafe-owner-build")

    secure(PACKAGE, True)
    manifest = PACKAGE / "SHA256SUMS"
    secure(manifest)
    verified = set()
    for line in manifest.read_text().splitlines():
        digest, _, name = line.partition("  ")
        if not re.fullmatch(r"[0-9a-f]{64}", digest) or name in verified:
            raise PDNError("invalid-owner-manifest")
        path = PACKAGE / name
        if not path.is_relative_to(PACKAGE) or ".." in path.parts or Path(name).is_absolute():
            raise PDNError("invalid-owner-path")
        secure(path)
        for parent in path.parents:
            if parent == PACKAGE:
                break
            secure(parent, True)
        if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            raise PDNError("different-owner-build")
        verified.add(name)
    actual = {str(p.relative_to(PACKAGE)) for p in PACKAGE.rglob("*")
              if not p.is_dir() and p != manifest and "__pycache__" not in p.parts}
    if actual != verified or not {"providers/xmm7480/cellulard.py",
                                 "providers/xmm7480/boot/cellular-start",
                                 "providers/xmm7480/boot/firmware.py",
                                 "d211ims/runtime.py"} <= verified:
        raise PDNError("incomplete-owner-build")


def ready(svc, port):
    if getattr(svc, "continuous", False):
        return svc.access_ready(port)
    state = svc.state
    our_call = (getattr(svc, "voice", None) is not None and
                state.get("call_id") == 256 and set(svc.calls.calls) == {256})
    return (port is not None and port is svc.port and svc.ps_home and svc.ims_home
            and state.get("rat") == "4G" and state.get("registered") is True
            and state.get("data") is True and state.get("data_wanted") is True
            and (our_call or (state.get("call") == "idle" and not svc.calls.calls))
            and not state.get("busy")
            and not svc.closing and svc.stop_pending is None and svc.starting_cid is None
            and not svc.start_uncertain and svc.recovery_since is None
            and not svc.stop_book.get("unanswered") and port.ipv4_retry_at is None
            and state.get("activation") == "active" and state.get("reachable") is not False)


def extend(cell):
    class RadioOwner(cell.Service):
        ims = None
        ims_home = False
        ims_root = False
        ims_done = False
        ims_worker = None
        wifi_guard = None
        ims_mode = "link"
        ims_card = None
        ike_card = None
        auth_progress = None
        voice = None
        continuous = False
        mutual = False
        ims_deadline = 0.0
        ims_result = "idle"
        ims_release = "none"
        ims_peers = 0

        def handle(self, conn):
            try:
                peer = conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
                self.ims_root = struct.unpack("3i", peer)[1] == 0
                super().handle(conn)
            finally:
                self.ims_root = False

        def indication(self, frame, fields):
            super().indication(frame, fields)
            pair = frame["group"], frame["id"]
            if pair in ((7, 539), (7, 769)):
                self.ims_home = fields.get(11 if pair[1] == 539 else 10) == TT_LTE
            if self.ims is not None:
                self.ims.observe(frame, fields)

        def summary(self):
            obj = dict(result=self.ims_result, release=self.ims_release,
                       proxies=self.ims_peers, running=self.ims is not None)
            if self.voice:
                obj.update(ready=self.voice.enabled, voice=self.voice.last)
            if self.auth_progress is not None:
                obj.update(auth=self.auth_progress)
            return json.dumps(obj, separators=(",", ":"))

        def command(self, words):
            if words not in (CHECK, STATUS):
                if self.ims_mode in ("call", "wifi-call") and words:
                    from .control import VOICE_COMMANDS
                    if words[0].lower() in VOICE_COMMANDS:
                        self.tick()
                        if self.voice and (self.voice.enabled or self.voice.reserved):
                            return self.voice.command(cell, self, words)
                        if words[0].lower() == "dial":
                            # Never silently turn a trial into a CS call.
                            raise RuntimeError(cell.Message("no_call"))
                return super().command(words)
            if not self.ims_root:
                raise PDNError("root-required")
            self.tick()
            if words == CHECK and not self.ims_done:
                self.start_check()
            return self.summary()

        def start_wifi(self, port, identity):
            from contextlib import ExitStack
            from .card import Once
            from . import wifi
            self.ims = wifi.Guard(port, lambda: ready(self,port), self.saved_cid,
                                  standalone=self.continuous)
            self.wifi_guard = self.ims
            with ExitStack() as stack:
                def pair():
                    left,right=socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
                    return left, stack.enter_context(right)
                left, ike = pair()
                self.ike_card=Once(left)
                peer=control=None
                if self.ims_mode in ("wifi-register","wifi-call"):
                    left,peer=pair()
                    self.ims_card=Once(left)
                if self.ims_mode=="wifi-call":
                    from .control import Control
                    left,control=pair()
                    self.voice=Control(left,"wificalling")
                self.ims_worker=wifi.launch(identity,ike,peer,control,live=self.continuous,
                                            mutual=self.mutual)
            self.ims_deadline=time.monotonic()+(530 if self.voice else 104)
            self.ims_result="checking-wifi"

        def start_check(self):
            port = self.port
            wifi_only = self.continuous and self.ims_mode == "wifi-call"
            if not ready(self, port) or (not wifi_only and not cell.STATE_OK(self.fd)):
                self.ims_result = "not-ready"
                return
            try:
                if not wifi_only:
                    link.check_parent()
                self.ims_done = True
                identity = None
                if self.ims_mode != "link":
                    from .registration import subscription, load_library
                    load_library()
                    identity = subscription(port.request(11, 258, cell.cc.integers((1, 0)), 8))
                if self.ims_mode.startswith("wifi-"):
                    self.start_wifi(port,identity)
                    return
                self.ims = Session(port, self.saved_cid, lambda: ready(self, port),
                                   cell.cc.Control.request)
                bearer = self.ims.start()
                self.ims_peers = len(bearer.pcscf)
                if self.ims_mode in ("register", "call"):
                    from .card import Once
                    endpoint, peer = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
                    self.ims_card = Once(endpoint)
                    with peer:
                        if self.ims_mode == "call":
                            from .control import Control
                            left, right = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
                            self.voice = Control(left)
                            with right:
                                self.ims_worker = link.spawn(bearer, identity, peer, right,
                                                             live=self.continuous)
                        else:
                            self.ims_worker = link.spawn(bearer, identity, peer)
                else:
                    self.ims_worker = link.spawn(bearer, identity)
                self.ims_deadline = time.monotonic() + (510 if self.voice else
                                                        60 if self.ims_card else 27)
                self.ims_result = "checking-ipv6"
                return
            except PDNError as exc:
                self.ims_result = str(exc)
            except cell.cc.Rejected:
                self.ims_result = "modem-refused"
            except (RuntimeError, OSError, ValueError, subprocess.SubprocessError):
                self.ims_result = "setup-interrupted"
            self.cleanup()

        def tick(self):
            if not self.ims_worker:
                return
            if self.voice:
                try:
                    self.voice.drain(self)
                except (ValueError, TypeError, KeyError, OSError, RuntimeError):
                    self.ims_result = "worker-error"
                    self.cleanup()
                    return
            if (not ready(self, self.ims.port) or self.ims.closed
                    or not self.ims.exclusive(self.ims.owned)):
                self.ims_result = "state-changed"
            elif self.ims_worker.poll() is None:
                try:
                    if self.ike_card is not None:
                        self.ike_card.poll(self, cell)
                    if self.ims_card is not None:
                        self.ims_card.poll(self, cell)
                except OSError:
                    self.ims_result = "worker-error"
                    self.cleanup()
                    return
                if time.monotonic() < self.ims_deadline:
                    return
                self.ims_result = "worker-timeout"
            else:
                try:
                    if self.ike_card:
                        # The Wi-Fi process can now own a transferred LTE dialog.
                        # Its stdout always uses the Wi-Fi worker framing.
                        self.ims_result,self.ims_peers = self.wifi_guard.result(self.ims_worker)
                    else:
                        self.ims_result = link.result(self.ims_worker)
                except (OSError, ValueError, subprocess.SubprocessError):
                    self.ims_result = "worker-error"
            self.cleanup()

        def cleanup(self):
            if self.voice:
                self.voice.close(self)
            if self.ike_card is not None:
                self.auth_progress = ["accepted" if item.accepted else "requested"
                                      if item.attempted else "none"
                                      for item in (self.ike_card,self.ims_card) if item]
                if self.ike_card.code:
                    self.ims_result = self.ike_card.code
                self.ike_card.close()
                self.ike_card = None
            if self.ims_card is not None:
                if self.ims_card.code:
                    self.ims_result = self.ims_card.code
                self.ims_card.close()
                self.ims_card = None
            worker, self.ims_worker = self.ims_worker, None
            if worker is not None and worker.poll() is None:
                try:
                    worker.terminate()
                    worker.wait(timeout=12 if self.continuous else 2)
                except (OSError, subprocess.TimeoutExpired):
                    worker.kill()
                    worker.wait(timeout=2)
            if worker is not None and worker.stdout:
                worker.stdout.close()
            if worker is not None and worker.stdin:
                worker.stdin.close()
            if self.wifi_guard is not None:
                if self.wifi_guard is not self.ims:
                    self.wifi_guard.finish()
                self.wifi_guard = None
            if self.ims is not None:
                try:
                    if self.ims.port is self.port:
                        self.ims_release = self.ims.finish()
                        if (self.ims_release == "released" and isinstance(self.ims, Session)
                                and self.ims.owned is not None and not self.ims.conflict
                                and self.ims.owned != self.saved_cid()):
                            self.port.other_apns.discard(self.ims.owned)
                    else:
                        self.ims_release = "disconnected"
                except (OSError, RuntimeError, ValueError):
                    self.ims_release = "unconfirmed"
                self.ims = None

        def check_stopped(self):
            self.tick()
            super().check_stopped()

        def detach(self, reason=""):
            self.ims_home = False
            super().detach(reason)
            self.tick()

    return RadioOwner
