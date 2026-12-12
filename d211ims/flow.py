"""Private IMS SIP transport. Peer addresses and packets never go to logs."""
from contextlib import ExitStack
from pathlib import Path
import errno
import re
import select
import socket
import subprocess
import time

from .pdn import PDNError

FAILURES = ("empty", "truncated", "reset", "size", "rejected", "bad-reply",
            "policy", "bad-esp", "no-state", "send-failed", "esp-in", "no-esp",
            "fragmented", "sent-only", "no-answer", "timeout", "io")
SAFE_RESULTS = frozenset("sip-" + mode + "-" + flag for mode in ("tcp", "udp")
                         for flag in FAILURES)


class Framer:
    """Bounded TCP framing including compact SIP Content-Length and CRLFs."""
    def __init__(self):
        self.data = b""

    def append(self, chunk):
        if len(self.data) + len(chunk) > 131072:
            raise PDNError("sip-invalid")
        self.data += chunk

    def take(self):
        while self.data.startswith(b"\r\n"):
            self.data = self.data[2:]
        at = self.data.find(b"\r\n\r\n")
        if at < 0 and len(self.data) <= 16384:
            return None
        if not 0 <= at <= 16384:
            raise PDNError("sip-invalid")
        fields = re.findall(rb"(?im)^(?:content-length|l)[ \t]*:([^\r\n]*)", self.data[:at])
        if len(fields) != 1 or not re.fullmatch(rb"[ \t]*[0-9]{1,5}[ \t]*", fields[0]):
            raise PDNError("sip-invalid")
        end = at + 4 + int(fields[0])
        if end > 65507:
            raise PDNError("sip-invalid")
        if len(self.data) < end:
            return None
        packet, self.data = self.data[:end], self.data[end:]
        return packet


class Protected:
    """Outgoing TCP if possible. Preserve BOTH negotiated ESP pairs for UDP."""
    def __init__(self, client):
        self.client = client
        self.stack = ExitStack()
        self.tcp = None
        self.framer = Framer()
        self.incoming = None
        self.in_framer = Framer()
        self.listener = None
        self.reply = None
        self.reverse_closures = 0

    def open(self, stack, kind, local_port, remote_port, timeout):
        sock = stack.enter_context(socket.socket(socket.AF_INET6, kind))
        sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
        sock.settimeout(timeout)
        sock.bind((str(self.client.local), local_port))
        sock.connect((str(self.client.peer), remote_port))
        return sock

    def __enter__(self):
        try:
            u_c, u_s, p_c, p_s = [self.client.port(i) for i in (2, 3, 1, 0)]
            if u_c == u_s or {p_s, p_c, u_s, u_c} & {5060, 5061}:
                raise PDNError("sip-security")
            # TS 33.203, 7.1. UDP *responses* can arrive at port_us via
            # SPI_us from port_pc, even though the request used uc -> ps.
            self.client_udp = self.open(self.stack, socket.SOCK_DGRAM, u_c, p_s, 4)
            self.server_udp = self.open(self.stack, socket.SOCK_DGRAM, u_s, p_c, 4)
            try:
                # RFC 3261 18.1.1: the protected REGISTER is near/above the
                # MTU. Choose a reliable stream before sending a SIP request.
                with ExitStack() as temp:
                    self.tcp = self.open(temp, socket.SOCK_STREAM, u_c, p_s, 4)
                    self.stack.enter_context(temp.pop_all())
                    self.tcp.setsockopt(socket.SOL_SOCKET, socket.SO_KEEPALIVE, 1)
                    self.tcp.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPIDLE, 75)
                    self.tcp.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPINTVL, 12)
                    self.tcp.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPCNT, 3)
            except (TimeoutError, ConnectionRefusedError, ConnectionResetError):
                # TCP refused or timed out before transmitting any SIP.
                self.tcp = None
            self.client.transport(bool(self.tcp))
            return self
        except BaseException:
            self.stack.close()
            raise

    def __exit__(self, *exc):
        self.drop_reverse()
        self.stack.close()

    def listen(self):
        # The client TCP connection may also deliver requests. A distinct
        # incoming TCP flow must originate from the other negotiated port.
        if self.listener is not None:
            return
        s = self.stack.enter_context(socket.socket(socket.AF_INET6, socket.SOCK_STREAM))
        s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind((str(self.client.local), self.client.port(3)))
        s.listen(3)
        s.settimeout(.1)
        self.listener = s

    def accept(self):
        try:
            conn, src = self.listener.accept()
        except (ConnectionAbortedError,ConnectionResetError,TimeoutError):
            return
        if src[:2] != (str(self.client.peer), self.client.port(1)) or self.incoming:
            conn.close()
            return
        conn.settimeout(3)
        self.incoming = conn
        self.in_framer = Framer()

    def drop_reverse(self):
        # A NOTIFY can arrive over its own short-lived TCP connection.
        # Idle FIN or RST there must not take the REGISTER flow down.
        if self.incoming is not None:
            self.reverse_closures += 1
            self.incoming.close()
            self.incoming = None
            self.in_framer = Framer()

    def respond(self, data, channel):
        if channel is not None and channel is self.incoming:
            channel.sendall(data)
        elif channel is self.server_udp or channel is self.client_udp:
            if self.client_udp.send(data) != len(data):
                raise PDNError("sip-transport")
        elif channel is not None and channel is self.tcp:
            self.send(data)
        else:
            raise PDNError("sip-transport")

    def send(self, data):
        if self.tcp is not None:
            self.tcp.settimeout(4)
            self.tcp.sendall(data)
        elif self.client_udp.send(data) != len(data):
            raise PDNError("sip-transport")

    def receive(self, deadline, wake=None):
        while True:
            for channel, framer in ((self.tcp, self.framer), (self.incoming, self.in_framer)):
                if channel is not None:
                    frame = framer.take()
                    if frame:
                        self.reply = channel
                        return frame
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError()
            inputs = [self.server_udp, self.client_udp]
            inputs.extend(s for s in (self.listener, self.tcp, self.incoming) if s is not None)
            if wake is not None:
                inputs.append(wake)
            ready, _, _ = select.select(inputs, [], [], remaining)
            if not ready:
                raise TimeoutError()
            conn = ready[0]
            if conn is wake:
                raise TimeoutError()
            if conn is self.listener:
                self.accept()
                continue
            try:
                packet = conn.recv(65535)
            except (ConnectionResetError,ConnectionAbortedError):
                if conn is self.incoming:
                    self.drop_reverse()
                    continue
                raise
            if conn is self.tcp:
                if not packet:
                    raise PDNError("sip-truncated" if self.framer.data else "sip-empty")
                self.framer.append(packet)
            elif conn is self.incoming:
                if not packet:
                    self.drop_reverse()
                    continue
                self.in_framer.append(packet)
            elif packet.strip():
                self.reply = conn
                return packet

    def failure(self, exc):
        # Only an allow-listed protocol outcome can cross the namespace.
        prefix = "sip-tcp-" if self.tcp is not None else "sip-udp-"
        if isinstance(exc, TimeoutError) or str(exc) == "sip-no-reply":
            return prefix + esp_status(self.client.local)
        if isinstance(exc, PDNError):
            return prefix + {"sip-empty":"empty", "sip-truncated":"truncated",
                             "sip-transport":"send-failed"}.get(str(exc), "bad-reply")
        return prefix + {errno.EMSGSIZE:"size", errno.EACCES:"policy",
                         errno.ECONNREFUSED:"rejected", errno.ECONNRESET:"reset",
                         errno.EPIPE:"reset"}.get(getattr(exc, "errno", None), "io")


def esp_status(local):
    # The IMS namespace starts empty. Take counts, never request keys.
    try:
        def counters(path):
            return {row.split()[0]: int(row.split()[1])
                    for row in Path(path).read_text().splitlines() if len(row.split()) == 2}
        values = counters("/proc/net/xfrm_stat")
        if values.get("XfrmInNoStates"):
            return "no-state"
        if values.get("XfrmInStateProtoError") or values.get("XfrmInStateSeqError"):
            return "bad-esp"
        if any(n for k, n in values.items() if k.startswith("Xfrm")):
            return "policy"
        p = subprocess.run(["/usr/bin/ip", "-s", "xfrm", "state", "list", "nokeys"],
                           timeout=2, check=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        inbound = outbound = 0
        for block in re.split(rb"(?m)(?=^src )", p.stdout):
            n = re.search(rb"(\d+)\(packets\)", block)
            if not n:
                continue
            if block.startswith(b"src " + str(local).encode() + b" "):
                outbound += int(n[1])
            elif block.startswith(b"src "):
                inbound += int(n[1])
        if inbound:
            return "esp-in"
        if not outbound:
            return "no-esp"
        if counters("/proc/net/snmp6").get("Ip6FragCreates", 0):
            return "fragmented"
        return "sent-only"
    except (OSError, ValueError, subprocess.SubprocessError):
        return "timeout"
