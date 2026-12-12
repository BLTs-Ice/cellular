"""Control a D211 earpiece worker without handing it IMS credentials."""
from dataclasses import dataclass
import os
from pathlib import Path
import pwd
import re
import socket
import subprocess

from .pdn import PDNError

BINARY = Path(__file__).resolve().parents[1] / "out/voice/d211-ims-media"


def media_unit(simulated):
    if os.geteuid() or pwd.getpwnam("tablet").pw_uid != 1000:
        raise PDNError("ims-media-user")
    # AF_UNIX only. No independent dial, data, home or device access.
    # Rebind these two sockets at call time, not at boot before login.
    return [
        "/usr/bin/systemd-inhibit", "--no-ask-password", "--what=sleep", "--mode=block",
        "--who=phone-ims", "--why=Active IMS call",
        "/usr/bin/systemd-run", "--quiet", "--wait", "--pipe", "--collect",
        "--service-type=exec", "--uid=tablet",
        "--property=ProtectHome=tmpfs", "--property=ProtectSystem=strict",
        "--property=PrivateTmp=yes", "--property=PrivateDevices=yes",
        "--property=PrivateNetwork=yes", "--property=NoNewPrivileges=yes",
        "--property=RestrictAddressFamilies=AF_UNIX", "--property=LimitCORE=0",
        "--property=BindReadOnlyPaths=/run/user/1000/pulse/native /run/user/1000/bus",
        "--setenv=HOME=/tmp", "--setenv=XDG_CONFIG_HOME=/tmp/phone",
        "--setenv=PULSE_SERVER=unix:/run/user/1000/pulse/native",
        "--setenv=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus",
        str(BINARY), "--handoff-loopback" if simulated else "--handoff",
    ]


@dataclass
class Stats:
    tx: int = 0
    rx: int = 0
    mic: int = 0
    ear: int = 0
    lost: int = 0

    def good(self):
        return min(self.tx, self.rx, self.mic, self.ear) >= 10


class Media:
    def __init__(self):
        self.child = self.pipe = None
        self.stats = Stats()
        self.code = None

    def start(self, rtp, leg, *, simulated=False, manager=False):
        if self.child or rtp.getpeername()[:2] != (str(leg.peer), leg.port):
            raise PDNError("ims-media-socket")
        env = {"PATH":"/usr/bin:/bin"}
        if bool(leg.peer.is_loopback) != simulated:
            raise PDNError("ims-media-socket")
        managed = not simulated or manager
        args = (media_unit(simulated) if managed else
                [str(BINARY), "--loopback", str(rtp.fileno())])
        self.pipe, other = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        self.pipe.settimeout(1)
        try:
            with other:
                self.child = subprocess.Popen(args, cwd="/", stdin=other,
                                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                              env=env, pass_fds=() if managed else (rtp.fileno(),))
            if managed and socket.send_fds(self.pipe, [b"R"], [rtp.fileno()]) != 1:
                raise PDNError("ims-media-socket")
            self.pipe.sendall(f"{leg.codec} {leg.pt} {leg.octets} {leg.tones}".encode())
        except Exception:
            self.stop()
            raise

    def digits(self, tones):
        if self.pipe and re.fullmatch(rb"[0-9*#ABCD]{1,32}", tones):
            self.pipe.sendall(b"K"+tones)

    def collect(self):
        if not self.pipe:
            return
        # Socket is non-blocking for reads independent of Popen state.
        self.pipe.setblocking(False)
        try:
            for _ in range(16):
                msg = self.pipe.recv(128)
                if not msg:
                    break
                if re.fullmatch(rb"[0-9]{1,9}(?: [0-9]{1,9}){4}", msg):
                    self.stats = Stats(*map(int, msg.split()))
        except (BlockingIOError, ConnectionResetError):
            pass
        finally:
            self.pipe.settimeout(1)

    def running(self):
        self.collect()
        if self.child:
            self.code = self.child.poll()
            return self.code is None
        return False

    def stop(self):
        if self.child is not None:
            try:
                self.pipe.sendall(b"Q")
            except OSError:
                pass
            try:
                self.code = self.child.wait(timeout=.65)
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.code = self.child.wait(timeout=1)
            self.collect()
            self.child = None
        if self.pipe:
            self.pipe.close()
            self.pipe = None
