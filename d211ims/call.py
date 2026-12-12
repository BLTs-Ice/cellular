"""A single, foreground IMS call window on the private APN."""
import json
import socket
import time

from .dialog import Dialog
from .media import Media
from .pdn import PDNError
from .registration import headers
from .link import ip, DEV

DIAL_WINDOW = 150
RING_WINDOW = 75
CALL_WINDOW = 180
RTP_PORT = 50004


class CallWindow:
    def __init__(self, channel, *, cellular=True, media_factory=Media):
        self.channel = channel
        self.cellular = cellular
        self.channel.setblocking(False)
        self.media = media_factory()
        self.rtp = self.reply_to = self.dialog = self.leg = None
        self.deadline = self.timer = self.close_at = 0
        self.started = self.done = self.hanging = False
        self.result = "waiting"
        self.active_once = False

    def tell(self, kind, **values):
        packet = json.dumps(dict(kind=kind, **values), separators=(",", ":")).encode("ascii")
        self.channel.sendall(packet)

    def status(self):
        s = self.media.stats
        self.tell("progress", result=self.result, codec=self.leg.codec if self.leg else "",
                  response=self.dialog.final if self.dialog else 0,
                  tx=s.tx, rx=s.rx, mic=s.mic, ear=s.ear, lost=s.lost,
                  exit=self.media.code or 0,reverse=getattr(getattr(self,"sock",None),"reverse_closures",0))

    def event(self, state):
        d = self.dialog
        if not d.direction:
            return
        self.tell("call", state=state, direction=d.direction, number=d.number or "")

    def give_media(self, leg):
        if not self.dialog.answered or self.hanging:
            return
        if self.leg == leg and self.media.child:
            return
        if self.media.child:
            self.media.stop()
        self.leg = leg
        if self.cellular:
            # IMS APN only. The address is from SDP on the authenticated flow.
            ip("-batch", "-", step="ims-route",
               data=f"route replace {leg.peer}/128 dev {DEV} src {self.dialog.client.local}\n")
        self.rtp.connect((str(leg.peer),leg.port))
        self.media.start(self.rtp,leg)
        self.active_once = True
        self.result = "media"

    def perform(self, op, data=b""):
        if op == "receive":
            start, hdr = headers(data)
            if not start.startswith(b"SIP/2.0 "):
                if (start.startswith(b"INVITE ") and not self.started or
                        hdr.get(b"call-id", [None])[0] == self.dialog.call_id):
                    self.reply_to = self.sock.reply
        actions = self.dialog.actions(op, data)
        if op == "dial":
            self.started = True
            self.deadline = time.monotonic() + RING_WINDOW
            self.result = "dialing"
            self.event("dialing")
        for kind, arg in actions:
            if kind == b"S":
                self.sock.send(arg)
            elif kind == b"R":
                self.sock.respond(arg, self.sock.reply if op == "receive" else self.reply_to)
            elif kind == b"T":
                self.timer = time.monotonic()+min(95, max(1, arg))
            elif kind == b"M":
                self.give_media(arg)
            elif kind == b"F":
                self.media.stop()
            elif kind == b"K":
                self.media.digits(arg)
            elif kind == b"E":
                if arg == "active":
                    self.timer = 0
                    self.deadline = time.monotonic() + CALL_WINDOW
                elif arg == "incoming":
                    self.started = True
                    self.deadline = time.monotonic() + RING_WINDOW
                    self.result = "incoming"
                elif arg == "alerting":
                    self.result = "alerting"
                elif arg == "ended":
                    self.media.stop()
                self.event(arg)
            elif kind == b"D":
                self.done = True
        if op != "receive" or actions:
            self.status()

    def stop(self):
        if self.hanging:
            return
        self.hanging = True
        self.media.stop()
        if self.started and not self.done:
            self.event("ending")
            self.perform("hangup")
        self.deadline = time.monotonic()+11

    def control(self):
        try:
            cmd = self.channel.recv(128)
        except BlockingIOError:
            return
        op, _, arg = cmd.partition(b" ")
        if not cmd or op == b"close":
            self.stop()
            self.done = True
        elif op == b"dial" and not self.started:
            self.perform("dial", arg)
        elif op == b"answer" and self.dialog.state == "incoming":
            self.perform("answer")
        elif op == b"hang-up" and self.started:
            self.stop()
        elif op == b"dtmf" and self.dialog.answered:
            self.perform("dtmf", arg)

    def registered(self, client, sock, response):
        self.sock = sock
        try:
            if not sock.tcp:
                raise PDNError("ims-flow")
            sock.listen()
            self.dialog = Dialog(client, response, RTP_PORT)
            with socket.socket(socket.AF_INET6,socket.SOCK_DGRAM) as rtp:
                self.rtp = rtp
                rtp.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
                rtp.bind((str(client.local), RTP_PORT))
                self.run()
        except (OSError, ValueError, KeyError, RuntimeError) as exc:
            code = str(exc)
            if code in PROBLEMS:
                self.result=code
            elif isinstance(exc,ConnectionResetError):
                self.result="ims-reset"
            elif isinstance(exc,BrokenPipeError):
                self.result="ims-pipe"
            elif isinstance(exc,ConnectionRefusedError):
                self.result="ims-refused"
            elif isinstance(exc,TimeoutError):
                self.result="ims-timeout"
            else:
                self.result="ims-io" if isinstance(exc,OSError) else "ims-connection"
            if self.started and not self.done and not self.hanging:
                try:
                    self.stop()
                except (OSError, ValueError, RuntimeError):
                    pass
        finally:
            self.media.stop()
            try:
                if self.started:
                    self.event("ended")
                self.status()
                self.tell("closing")
            except OSError:
                pass

    def run(self):
        self.perform("subscribe")
        self.deadline = time.monotonic()+DIAL_WINDOW
        self.tell("ready")
        report = time.monotonic()+1
        while not self.done:
            self.control()
            if self.done:
                break
            now = time.monotonic()
            if self.timer and now >= self.timer:
                self.timer = 0
                self.perform("timeout")
            if now >= self.deadline:
                if self.hanging or not self.started:
                    break
                self.stop()
            if self.done:
                break
            if self.media.child and not self.media.running():
                self.result = "ims-worker"
                self.stop()
                break
            if now >= report:
                self.status()
                report = now+1
            try:
                packet = self.sock.receive(now+.06)
            except TimeoutError:
                continue
            self.perform("receive", packet)
        # Allow the peer's BYE response time to arrive before deregistration.
        if self.done and self.started and self.hanging:
            end = time.monotonic()+.8
            while time.monotonic() < end:
                try:
                    msg = self.sock.receive(end)
                except TimeoutError:
                    break
                if b" BYE" in msg.split(b"\r\n\r\n",1)[0]:
                    break
        if self.result != "ims-worker":
            if self.active_once:
                self.result = "duplex" if self.media.stats.good() else "media-incomplete"
            else:
                self.result = "no-answer" if self.started else "unused"


PROBLEMS = frozenset({"ims-no-id","ims-no-route","ims-no-profile","ims-media-sdp",
    "ims-number","ims-state","ims-invalid","ims-tones","ims-step","ims-not-answered",
    "ims-flow","ims-route","ims-media-socket","ims-media-user","ims-worker","ims-connection",
    "sip-client","sip-invalid","sip-incomplete","sip-transport","ims-expiry","ims-refresh",
    "sip-empty","sip-truncated","ims-reset","ims-pipe","ims-refused","ims-timeout","ims-io"})
PROGRESS = PROBLEMS | {"waiting", "dialing", "incoming", "alerting", "media",
                       "duplex", "media-incomplete", "no-answer", "unused"}
