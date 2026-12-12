"""A single authorized ePDG and IMS session. Only the cellular owner talks to the SIM."""
from contextlib import ExitStack, contextmanager
import ipaddress
import json
import os
from pathlib import Path
import resource
import select
import signal
import socket
import subprocess
import sys
import time

if __name__ == "__main__" and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    __package__ = "d211ims"

from . import airlink, epdg, link, registration
from .card import Once
from .pdn import PDNError, allowed_host

STEPS = {"wifi-no-link", "wifi-no-route", "wifi-dns-format", "wifi-no-gateway",
         "wifi-profile","wifi-namespace","wifi-link","wifi-xfrm-interface","wifi-directory",
         "wifi-busy","wifi-start-failed","wifi-start-timeout","wifi-wrong-owner","wifi-version",
         "wifi-no-trust","wifi-wrong-gateway","wifi-no-address","wifi-no-proxy","wifi-no-tunnel",
         "wifi-config","wifi-service","wifi-tun","wifi-sip","wifi-ipv6","wifi-xfrm-move",
         "wifi-transport","wifi-timeout","wifi-no-packets","wifi-no-response","wifi-tunnel-ready",
         "wifi-no-proposal","wifi-certificate","wifi-identity","wifi-auth-refused","wifi-eap",
         "wifi-aka","wifi-traffic-selectors","wifi-policy","wifi-session","wifi-stopped",
         "wifi-gateway-error","wifi-worker-exit","wifi-unsupported","wifi-sa-failed",
         "wifi-dns-invalid","wifi-inner","wifi-unavailable",
         "wifi-peer-reject-first","wifi-peer-reject-later","wifi-peer-eap-failure",
         "wifi-peer-no-proof","wifi-peer-no-id","wifi-local-auth",
         "wifi-peer-no-request","wifi-peer-id-apn","wifi-peer-id-ip","wifi-peer-bad-msk"}

# Only these fixed labels can leave the worker. VICI and IP packets never
# leave the private process; discard even the short in-memory messages.
LABELS = (
    (b"d211 peer has no eap request","wifi-peer-no-request"),
    (b"d211 peer returned apn identity","wifi-peer-id-apn"),
    (b"d211 peer returned gateway address","wifi-peer-id-ip"),
    (b"d211 unexpected remote identity","wifi-identity"),
    (b"verification of auth payload with eap msk failed","wifi-peer-bad-msk"),
    (b"responder omitted auth payload","wifi-peer-no-proof"),
    (b"idr payload missing","wifi-peer-no-id"),
    (b"no proposal chosen","wifi-no-proposal"),(b"no_prop","wifi-no-proposal"),
    (b"no trusted","wifi-certificate"),(b"no issuer","wifi-certificate"),
    (b"certificate verification failed","wifi-certificate"),
    (b"certificate expired","wifi-certificate"), (b"certificate is not valid","wifi-certificate"),
    (b"identity mismatch","wifi-identity"),(b"constraint check failed","wifi-identity"),
    (b"ts_unaccept","wifi-traffic-selectors"),(b"ts unacceptable","wifi-traffic-selectors"),
    (b"eap-failure","wifi-peer-eap-failure"),(b"eap/fail","wifi-peer-eap-failure"),
    (b"generating informational request","wifi-local-auth"),
    (b"authentication_failed","wifi-auth-refused"),(b"auth_failed","wifi-auth-refused"),
    (b"authentication failed","wifi-auth-refused"),
    (b"eap method failed","wifi-eap"),(b"received eap request","wifi-eap"),
    (b"installing ipsec sa failed","wifi-policy"),(b"failed to establish child_sa","wifi-policy"),
    (b"no config","wifi-config"), (b"failed to establish","wifi-sa-failed"))


def connect(api, air):
    diagnosis = len(LABELS)
    first_refusal = peer_refusal = saw_eap = False
    try:
        with _bounded(31):
            for event in api.initiate(dict(child=epdg.CHILD,timeout=27500,loglevel=1)):
                info = event.get("msg",b"").lower()
                # A generated AUTH_FAILED may be our own rejection of a bad
                # certificate. Only classify an incoming notify as a peer error.
                if b"parsed ike_auth response " in info:
                    saw_eap |= b"eap/" in info or b" eap " in info
                    if b"n(auth_failed)" in info or b"n(authentication_failed)" in info:
                        peer_refusal = True
                        first_refusal |= b"response 1 [" in info and not saw_eap
                if (b"received authentication_failed notify error" in info or
                        b"received auth_failed notify error" in info):
                    peer_refusal = True
                for rank, pair in enumerate(LABELS):
                    if pair[0] in info and rank < diagnosis:
                        diagnosis = rank
                del event, info
    except Exception:
        if air.error:
            raise PDNError("wifi-transport") from None
        if not air.tx:
            raise PDNError("wifi-no-packets") from None
        if not air.rx:
            raise PDNError("wifi-no-response") from None
        if first_refusal:
            raise PDNError("wifi-peer-reject-first") from None
        if peer_refusal:
            raise PDNError("wifi-peer-reject-later" if saw_eap else "wifi-auth-refused") from None
        if diagnosis < len(LABELS):
            raise PDNError(LABELS[diagnosis][1]) from None
        raise PDNError("wifi-gateway-error") from None
    return epdg.activated(api.list_sas())


@contextmanager
def _bounded(seconds):
    def on_alarm(sig, frame):
        raise TimeoutError()
    old = signal.signal(signal.SIGALRM,on_alarm)
    signal.alarm(seconds)
    try:
        yield
    finally:
        signal.alarm(0)
        signal.signal(signal.SIGALRM,old)


def isolate():
    start=os.stat("/proc/self/ns/net").st_ino
    os.unshare(os.CLONE_NEWNET)
    if os.stat("/proc/self/ns/net").st_ino==start or not link.empty_namespace(link.links()):
        raise PDNError("wifi-namespace")


def inner_worker():
    print("ready",flush=True)
    req=json.loads(sys.stdin.buffer.readline(1024))
    local=ipaddress.IPv6Address(req["local"])
    if not allowed_host(local) or local.scope_id:
        raise PDNError("wifi-ipv6")
    relay=airlink.Handoff(local)
    with relay.stack:
        relay.prepare(os.stat("/proc/1/ns/net").st_ino)
        isolate()
        relay.start()
        registration.xfrm_ready()
        outcome=sip_worker(local,req,relay)
        if relay.failed and not relay.stop.is_set():
            raise PDNError("wifi-transport")
        return outcome


def sip_worker(local,req,relay=None):
    if req.get("test"):
        return "wifi-tunnel-ready"
    peers=tuple(ipaddress.IPv6Address(v) for v in req["pcscf"])
    if not 1<=len(peers)<=2 or any(not allowed_host(p) or p.scope_id for p in peers):
        raise PDNError("wifi-no-proxy")
    with ExitStack() as stack:
        card=stack.enter_context(socket.socket(fileno=req["card"]))
        callback=None
        if "voice" in req:
            from .call import CallWindow
            control=stack.enter_context(socket.socket(fileno=req["voice"]))
            cls=CallWindow
            if req.get("live"):
                from .live import LiveWindow
                cls=LiveWindow
            window=cls(control,cellular=False)
            if req.get("live"):
                window.routes,window.relay=stack,relay
            callback=window.registered
        return registration.register(local,peers,req["account"].encode("ascii"),card,callback)


def watch_link(child, source, monitor, retire):
    """Allow a bounded EPS setup. A vanished ePDG no longer owns SIP afterwards."""
    source = source if isinstance(source,int) else source.fileno()
    deadline = 0
    fault = None
    while child.poll() is None:
        wait = max(0, deadline - time.monotonic()) if deadline else 6
        read = select.select([child.stdout,source],[],[],wait)[0]
        if child.stdout in read:
            child.wait(timeout=3)
            return
        if source in read:
            op = os.read(source,1)
            if op==b"P" and not deadline:
                deadline = time.monotonic()+25
                continue
            if op==b"M" and deadline:
                retire()
                # Past the switch only the modem owner watches the LTE CID.
                # Closing its control socket also wakes the child on shutdown.
                child.wait()
                return
            raise PDNError("wifi-stopped")
        if deadline:
            raise PDNError("wifi-timeout")
        if fault:
            raise fault
        try:
            monitor()
        except (PDNError,TimeoutError) as exc:
            # A link-down indication can race the owner's netlink event.
            if not select.select([source,child.stdout],[],[],2.5)[0]:
                raise
            fault = exc


def move_and_run(local,peers=(),request=None, *, monitor=None,retire=None):
    payload={"local":str(local)}
    fds=()
    if request is None:
        payload["test"]=True
    else:
        payload["pcscf"]=list(map(str,peers))
        for k in ("account","card","voice","live"):
            if k in request:
                payload[k]=request[k]
        fds=tuple(request[k] for k in ("card","voice") if k in request)
    child=subprocess.Popen([sys.executable,"-IBS",str(Path(__file__).resolve()),"--inner"],
                           env={"PATH":"/usr/bin:/bin"},stdin=subprocess.PIPE,
                           stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,
                           text=True,pass_fds=fds)
    try:
        if not select.select([child.stdout],[],[],4)[0] or child.stdout.readline(65)!="ready\n":
            raise PDNError("wifi-inner")
        child.stdin.write(json.dumps(payload)+"\n")
        child.stdin.close()
        if payload.get("live"):
            watch_link(child,sys.stdin.buffer,monitor,retire)
        else:
            child.wait(timeout=470 if "voice" in payload else 48)
        return link.result(child)
    finally:
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=1)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait(timeout=1)
        child.stdout.close()
        child.stdin.close()


def test_device():
    # No outside sockets, Wi-Fi access, real identities or card in this test.
    origin=os.stat("/proc/self/ns/net").st_ino
    isolate()
    with ExitStack() as stack:
        air=airlink.AirLink()
        stack.callback(air.stack.close)
        air.peer=ipaddress.IPv4Address("192.0.2.1")
        air.udp={}
        air.setup()
        a,card,b,proxy=[stack.enter_context(s) for _ in range(2)
                        for s in socket.socketpair(socket.AF_UNIX,socket.SOCK_SEQPACKET)]
        with epdg.daemon(card,proxy,origin) as api:
            epdg.trust(api)
            cfg=epdg.config(b"28603"+b"0"*10,ipaddress.IPv4Address("1.1.1.1"))
            cfg[epdg.PROFILE]["remote_addrs"]=[str(air.peer)]
            api.load_conn(cfg)
            if list(api.list_sas()):
                raise PDNError("wifi-busy")
            assert move_and_run(ipaddress.IPv6Address("2001:db8::7"))=="wifi-tunnel-ready"
    print("Private ePDG daemon, CA, TUN handoff and isolated IMS IPsec ready")


def run():
    request=json.loads(sys.stdin.buffer.readline(512))
    outcome="wifi-service"
    count=0
    released="none"
    try:
        with ExitStack() as stack:
            air=stack.enter_context(airlink.AirLink())
            cred=stack.enter_context(socket.socket(fileno=request["ike"]))
            read,send=socket.socketpair(socket.AF_UNIX,socket.SOCK_SEQPACKET)
            stack.enter_context(read)
            stack.enter_context(send)
            api=stack.enter_context(epdg.daemon(cred,send,air.origin))
            epdg.trust(api)
            config=epdg.config(request["account"].encode("ascii"),air.peer,
                               mutual=request.get("mutual") is True)
            try:
                api.load_conn(config)
            except Exception:
                raise PDNError("wifi-config") from None
            def retire():
                nonlocal released
                if released!="none":
                    return
                try:
                    with _bounded(7):
                        if list(api.list_sas()):
                            for _ in api.terminate(dict(ike=epdg.PROFILE,timeout=4500,loglevel=-1)):
                                pass
                        released="unconfirmed" if list(api.list_sas()) else "released"
                except Exception:
                    released="unconfirmed"
                try:
                    stack.close()
                except (OSError,subprocess.SubprocessError):
                    # A stale Wi-Fi cleanup failure must not terminate the
                    # existing SIP child once its routes have moved to EPS.
                    released="unconfirmed"
            try:
                local=connect(api,air)
                peers=epdg.collect(read)
                count=len(peers)
                if "card" in request:
                    def monitor():
                        if air.error:
                            raise PDNError("wifi-transport")
                        # Fully consume the streamed VICI reply before the next query.
                        with _bounded(5):
                            if epdg.activated(list(api.list_sas())) != local:
                                raise PDNError("wifi-no-tunnel")
                    outcome=move_and_run(local,peers,request,monitor=monitor,retire=retire)
                else:
                    outcome="wifi-tunnel-ready"
            finally:
                retire()
    except PDNError as exc:
        outcome=str(exc)
    except (OSError,KeyError,ValueError,subprocess.SubprocessError):
        outcome="wifi-unavailable"
    except Exception:
        outcome="wifi-service"
    print(outcome+"!"+str(count)+"!"+released)


def launch(identity,ike,card=None,voice=None,*,live=False,mutual=False):
    args=dict(account=identity.decode("ascii"),live=live,mutual=mutual)
    for k,v in (("ike",ike),("card",card),("voice",voice)):
        if v is not None:
            args[k]=v.fileno()
    child=subprocess.Popen([sys.executable,"-IBS",str(Path(__file__).resolve()),"--client"],
                           stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,
                           text=True,env={"PATH":"/usr/bin:/bin"},
                           pass_fds=tuple(s.fileno() for s in (ike,card,voice) if s is not None))
    try:
        child.stdin.write(json.dumps(args)+"\n")
        if live:
            child.stdin.flush()
        else:
            child.stdin.close()
    except OSError:
        child.terminate()
        child.wait(timeout=3)
        raise PDNError("wifi-service") from None
    return child


class Guard:
    """Own no cellular data context. Check the modem generation for AKA only."""
    def __init__(self,port,ready,saved_cid, *, standalone=False):
        self.port=port
        self.ready=ready
        self.saved_cid=saved_cid
        self.standalone=standalone
        self.owned=None if standalone else saved_cid()
        self.bearer=True
        self.closed=False
        self.release="none"

    def observe(self,frame,fields):
        pass

    def exclusive(self,cid):
        if self.standalone:
            return cid is None and not self.closed
        return (cid is not None and cid==self.owned==self.saved_cid()
                and cid not in self.port.stopped and not self.closed)

    def finish(self):
        self.closed=True
        return self.release

    def result(self,worker):
        raw=worker.stdout.read(96).strip()
        worker.stdout.close()
        items=raw.split("!")
        if (len(items)!=3 or items[1] not in ("0","1","2")
                or items[2] not in ("none","released","unconfirmed")):
            return "wifi-worker-exit",0
        self.release=items[2]
        return link.safe_result(items[0]),int(items[1])


if __name__=="__main__":
    resource.setrlimit(resource.RLIMIT_CORE,(0,0))
    if os.geteuid()!=0:
        raise SystemExit(2)
    try:
        if sys.argv[1:]==["--inner"]:
            print(inner_worker())
        elif sys.argv[1:]==["--client"]:
            # Unwind the child and the private charon, including on link loss.
            def cancel(signum, frame):
                raise SystemExit(1)
            signal.signal(signal.SIGTERM,cancel)
            run()
        elif sys.argv[1:]==["--offline"]:
            test_device()
        else:
            raise SystemExit(2)
    except PDNError as exc:
        print(link.safe_result(str(exc)))
        raise SystemExit(1)
    except Exception as exc:
        print("wifi-service",type(exc).__name__)
        raise SystemExit(1)
