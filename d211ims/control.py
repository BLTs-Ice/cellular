"""Transport-independent phone API shim. The modem keeps the byte IDs 0..255."""
import json
import re
import socket
import time
from .call import PROGRESS
from .dialog import AUDIO, destination
from .pdn import PDNError
from .live import MOVE_ERRORS, MOVE_OK

CALL_ID = 256
STATES = ("dialing", "incoming", "alerting", "connecting", "active", "ending", "ended")
VOICE_COMMANDS = ("dial", "dtmf", "answer", "hang-up")


class Control:
    def __init__(self, sock, access="volte"):
        self.sock = sock
        self.access = access
        sock.setblocking(False)
        self.enabled = self.finished = self.reserved = False
        self.last = {"result":"starting"}
        self.renewals = 0
        self.transfer = ""
        self.transfer_media = None
        self.transfer_duplex = False
        self.heartbeat = time.clock_gettime(time.CLOCK_BOOTTIME)

    def event(self, service, state, number="", direction=None):
        old = service.calls.calls.get(CALL_ID)
        if state == "ended" and old is None:
            return
        if (state not in STATES or not isinstance(number,str)
                or not re.fullmatch(r"\+?[0-9]{0,20}",number)):
            raise PDNError("ims-state")
        if old:
            number, direction = old["number"], old["direction"]
            if old["state"] == state:
                return
        if direction not in ("incoming","outgoing"):
            raise PDNError("ims-state")
        if state == "ended":
            self.transfer_media = None
            service.calls.calls.pop(CALL_ID, None)
        else:
            self.reserved = True
            service.calls.calls[CALL_ID] = dict(id=CALL_ID, number=number, direction=direction,
                                               state=state, status=None, cause=None,
                                               since=old["since"] if old else time.time())
        current = service.calls.current()
        service.set(call=current["state"] if current else "idle",
                    call_id=current["id"] if current else None,
                    ims_call=self.access if current and current["id"]==CALL_ID else "")
        service.emit(event="call", id=CALL_ID, number=number, direction=direction,
                     state=state, cause=None, bearer=self.access)

    def drain(self, service):
        if self.finished:
            return
        for _ in range(32):
            try:
                data = self.sock.recv(1024)
            except BlockingIOError:
                return
            except ConnectionResetError:
                data = b""
            if not data:
                self.close(service)
                return
            message = json.loads(data)
            self.heartbeat = time.clock_gettime(time.CLOCK_BOOTTIME)
            if message.get("kind") == "ready":
                self.enabled = True
                self.reserved = False
                service.set(ims=self.access)
            elif message.get("kind") == "renewed":
                self.renewals += 1
            elif message.get("kind") == "handover":
                if (self.transfer != "pending" or self.access != "wificalling"
                        or message.get("result") not in MOVE_OK | MOVE_ERRORS):
                    raise PDNError("ims-state")
                self.transfer = message["result"]
                if self.transfer in MOVE_OK and service.state["call"]=="active":
                    # The first progress sample can contain old-path packets.
                    # Wait for another sample of this call before reporting flow.
                    self.transfer_media = ()
            elif message.get("kind") == "progress":
                if (message["result"] not in PROGRESS or message["codec"] not in (*AUDIO,"")
                        or not all(type(message[k]) is int and 0<=message[k]<=4294967295 for k in
                                   ("tx","rx","mic","ear","lost","reverse"))
                        or type(message["exit"]) is not int or not -127<=message["exit"]<=255
                        or type(message["response"]) is not int or not 0<=message["response"]<=699):
                    raise PDNError("ims-state")
                self.last = {k:message[k] for k in ("result","codec","tx","rx","mic","ear",
                                                   "lost","response","exit","reverse")}
                if (self.transfer_media is not None and self.last["result"]=="media"
                        and service.state["call"]=="active"):
                    stats=tuple(self.last[k] for k in ("tx","rx","mic","ear"))
                    if not self.transfer_media:
                        self.transfer_media=stats
                    elif all(now > before for now,before in zip(stats,self.transfer_media)):
                        self.transfer_duplex=True
                        self.transfer_media=None
            elif message.get("kind") == "call" and self.enabled:
                self.event(service, message["state"], message["number"], message["direction"])
            elif message.get("kind") == "closing":
                self.close(service)
                return

    def close(self, service):
        if not self.finished:
            self.event(service, "ended")
            self.enabled = False
            self.finished = True
            self.sock.close()
            service.set(ims="", ims_call="")

    def command(self, cell, service, words):
        op = words[0].lower()
        call = service.calls.calls.get(CALL_ID)
        if not self.enabled or self.finished:
            raise RuntimeError(cell.Message("no_call"))
        if op == "dial" and len(words) == 2:
            if self.reserved or service.calls.calls:
                raise ValueError(cell.Message("no_call"))
            number = cell.telephony.dial_number(words[1])
            if not number:
                raise ValueError(cell.Message("bad_number"))
            if cell.telephony.is_emergency(number):
                raise ValueError(cell.Message("emergency_unsupported"))
            try:
                number = destination(number)
            except PDNError:
                raise ValueError(cell.Message("bad_number")) from None
            self.sock.sendall(b"dial "+number.encode())
            self.reserved = True
            self.event(service, "dialing", number,"outgoing")
        elif (op in ("answer", "hang-up") and call and
              (len(words)==1 or words[1:]==[str(CALL_ID)])):
            if op == "answer" and call["state"] != "incoming":
                raise ValueError(cell.Message("no_call"))
            self.sock.sendall(op.encode())
            self.event(service, "connecting" if op=="answer" else "ending")
        elif (op == "dtmf" and len(words)==2 and call and call["state"]=="active"
              and re.fullmatch(r"[0-9*#A-Da-d]{1,32}", words[1])):
            self.sock.sendall(b"dtmf "+words[1].upper().encode())
        else:
            raise ValueError(cell.Message("no_call"))
        return f"call={CALL_ID}"
