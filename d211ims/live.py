"""Long-lived variant, only for the explicitly enabled IMS boot entry."""
from ipaddress import IPv6Address
import socket
import time
from . import link
from .call import CallWindow, RTP_PORT
from .media import Media
from .pdn import Bearer, PDNError
from .registration import headers, lifetime, match


def boot_time():
    return time.clock_gettime(time.CLOCK_BOOTTIME)


def refresh_after(valid):
    # Do not roll registration over in a tight loop on an ambiguous reply.
    if not 60 <= valid <= 864000:
        raise PDNError("ims-expiry")
    return min(1800,valid//2)


MOVE = b"eps "
MOVE_OK = {"same-prefix", "same-address"}
MOVE_ERRORS = {"handover-address", "handover-prefix", "handover-route",
               "namespace-busy", "namespace-required", "invalid-link-parameters",
               "invalid-mux", "create-link", "open-mux", "link-local", "read-ipv6",
               "no-ipv6-tx", "no-ipv6-rx", "no-ipv6-prefix", "handover-failed"}


def move_command(bearer):
    # A fixed binary message on the private SOCK_SEQPACKET, never the phone API.
    return MOVE + bearer.link_local.packed + b"".join(p.packed for p in bearer.pcscf)


class LiveWindow(CallWindow):
    closing = False
    renew_request = None
    renew_at = 0
    renew_timeout = 0
    incoming_age = 0
    # Wi-Fi only. The owner lives through the final protected de-registration.
    routes = None
    relay = None

    def move(self, data):
        if (self.cellular or self.routes is None or self.relay is None or
                len(data) not in (32,48) or self.closing or self.hanging or self.done):
            raise PDNError("ims-state")
        client = self.dialog.client
        bearer = Bearer(0, IPv6Address(data[:16]),
                        tuple(IPv6Address(data[i:i+16]) for i in range(16,len(data),16)))
        try:
            _, status = self.routes.enter_context(link.open_link(
                bearer, wait=4, existing=(client.local,client.peer,self.leg.peer if self.leg else None)))
        except (OSError, RuntimeError, ValueError) as exc:
            reason = str(exc)
            self.tell("handover",result=reason if reason in MOVE_ERRORS else "handover-failed")
            raise PDNError("ims-state") from None
        self.relay.stop.set()
        self.cellular = True
        self.tell("handover",result=status)

    def control(self):
        try:
            packet=self.channel.recv(128,socket.MSG_PEEK)
        except BlockingIOError:
            return
        if packet.startswith(MOVE):
            self.move(self.channel.recv(128)[len(MOVE):])
            return
        if not packet or packet==b"close":
            if packet:
                self.channel.recv(128)
            self.closing=True
            if self.started and not self.done:
                self.stop()
            return
        super().control()

    def new_call(self):
        # Replacing the socket also drops buffered UDP from the previous call.
        self.media.stop()
        self.rtp.close()
        self.dialog.clear_call()
        self.media=Media()
        self.rtp=socket.socket(socket.AF_INET6,socket.SOCK_DGRAM)
        self.rtp.setsockopt(socket.IPPROTO_IPV6,socket.IPV6_V6ONLY,1)
        self.rtp.bind((str(self.dialog.client.local), RTP_PORT))
        self.leg=self.reply_to=None
        self.active_once=self.started=self.done=self.hanging=False
        self.timer=0
        self.result="waiting"
        self.status()
        self.tell("ready")

    def refresh(self):
        self.renew_request=self.dialog.client.build("renew")
        self.renew_timeout=boot_time()+10
        self.sock.send(self.renew_request)

    def incoming(self,packet):
        if self.renew_request is not None and packet.startswith(b"SIP/2.0 "):
            reply=match(headers(self.renew_request)[1],packet)
            if reply:
                status,fields=reply
                if status<200:
                    return
                if status!=200:
                    raise PDNError("ims-refresh")
                life=lifetime(fields,self.renew_request)
                self.renew_at=boot_time()+refresh_after(life)
                self.renew_request=None
                self.tell("renewed")
                return
        self.perform("receive",packet)

    def run(self):
        self.perform("subscribe")
        self.renew_at=boot_time()+refresh_after(self.dialog.client.valid_seconds)
        self.tell("ready")
        report=boot_time()+1
        try:
            while not self.closing:
                self.control()
                if self.closing:
                    break
                if self.done:
                    self.new_call()
                    continue
                now=time.monotonic()
                if self.timer and now>=self.timer:
                    self.timer=0
                    self.perform("timeout")
                    continue
                if self.started and now>=self.deadline:
                    if self.hanging:
                        break
                    if not self.dialog.answered:
                        self.stop()
                        continue
                if self.media.child and not self.media.running():
                    self.result="ims-worker"
                    self.stop()
                    break
                age=boot_time()
                if self.renew_request is not None and age>=self.renew_timeout:
                    raise PDNError("ims-refresh")
                if not self.started and age>=self.renew_at and self.renew_request is None:
                    self.refresh()
                if age>=report:
                    self.status()
                    report=age+(2 if self.started else 20)
                try:
                    packet=self.sock.receive(now+(.18 if self.started else 3),wake=self.channel)
                except TimeoutError:
                    continue
                self.incoming(packet)
        finally:
            if self.rtp is not None:
                self.rtp.close()
