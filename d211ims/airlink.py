"""One Wi-Fi-bound IKEv2/NAT-T transport. No host routes, VPN or DNS changes."""
from contextlib import ExitStack
import fcntl
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import select
import socket
import struct
import subprocess
import threading
import time

from .epdg import LOCAL, GATEWAY
from .pdn import PDNError
from .link import ip, empty_namespace, links

TUN = "d211air"
OUTER = "d211outer"
INNER = "d211inner"
PORTS = (500,4500)


def interface():
    up = [i["ifname"] for i in links() if i.get("operstate")=="UP"
          and any((Path("/sys/class/net")/i["ifname"]/p).exists() for p in ("wireless","phy80211"))]
    if len(up)!=1 or not re.fullmatch(r"[A-Za-z0-9_-]{1,15}",up[0]):
        raise PDNError("wifi-no-link")
    return up[0]


def bound(name, peer, port):
    if port not in (*PORTS,53):
        raise PDNError("wifi-destination")
    sock=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)
    try:
        sock.setsockopt(socket.SOL_SOCKET,socket.SO_BINDTODEVICE,name.encode()+b"\0")
        sock.settimeout(3)
        sock.connect((str(peer), port))
        return sock
    except OSError:
        sock.close()
        raise PDNError("wifi-no-route") from None


def name_at(data, offset):
    labels=[]
    end=None
    seen=set()
    while offset<len(data) and len(seen)<70:
        if offset in seen:
            break
        seen.add(offset)
        n=data[offset]
        if n==0:
            return b".".join(labels).lower(), end or offset+1
        if (n&0xc0)==0xc0 and offset+1<len(data):
            end=end or offset+2
            offset=((n&63)<<8)|data[offset+1]
            continue
        if n>63 or offset+1+n>len(data):
            break
        labels.append(data[offset+1:offset+1+n])
        offset+=n+1
    raise PDNError("wifi-dns-format")


def query(nonce):
    qname=b"".join(bytes([len(x)])+x.encode() for x in GATEWAY.split("."))+b"\0"
    return struct.pack("!6H",nonce,256,1,0,0,0)+qname+struct.pack("!HH",1,1)


def answers(data, nonce):
    try:
        seq,flags,nq,na,_,_=struct.unpack_from("!6H",data)
        question,offset=name_at(data,12)
        if (seq!=nonce or (flags & 0xfa0f)!=0x8000 or nq!=1 or na>64 or
                question!=GATEWAY.encode() or data[offset:offset+4]!=b"\0\1\0\1"):
            raise PDNError("wifi-dns-invalid")
        offset+=4
        names={question}
        records=[]
        for _ in range(na):
            name,offset=name_at(data,offset)
            kind,klass,_,size=struct.unpack_from("!HHIH",data,offset)
            offset+=10
            if offset+size>len(data):
                raise PDNError("wifi-dns-format")
            if name in names and klass==1:
                if kind==5:
                    cname,end=name_at(data,offset)
                    if end!=offset+size or not cname:
                        raise PDNError("wifi-dns-format")
                    names.add(cname)
                elif kind==1 and size==4:
                    addr=ipaddress.IPv4Address(data[offset:offset+size])
                    if addr.is_global and not addr.is_multicast and addr not in records:
                        records.append(addr)
            offset+=size
        return records
    except (ValueError, struct.error):
        raise PDNError("wifi-dns-format") from None


def gateway(dev):
    p=subprocess.run(["/usr/bin/nmcli","-g","IP4.DNS","device","show",dev],
                     capture_output=True, timeout=5)
    for line in p.stdout.splitlines()[:3]:
        try:
            dest=ipaddress.IPv4Address(line.decode("ascii"))
            if dest.is_unspecified or dest.is_multicast or dest.is_loopback:
                continue
            ident=secrets.randbelow(65536)
            with bound(dev,dest,53) as s:
                s.send(query(ident))
                hosts=answers(s.recv(4096),ident)
            if hosts:
                return hosts[0]
        except (ValueError,OSError,PDNError):
            continue
    raise PDNError("wifi-no-gateway")


def frame(peer, port, data):
    # IPv4 permits a zero UDP checksum. The kernel validates and creates
    # real UDP headers on the Wi-Fi-facing side. The TUN is private.
    if not 1<=len(data)<=65507 or port not in PORTS:
        raise PDNError("wifi-envelope")
    header=struct.pack("!BBHHHBBH4s4s",0x45,0,28+len(data),0,0,64,17,0,peer.packed,LOCAL.packed)
    checksum=sum(struct.unpack("!10H",header))
    checksum=(checksum>>16)+(checksum&65535)
    checksum=(checksum>>16)+(checksum&65535)
    return (header[:10]+struct.pack("!H",~checksum & 65535)+header[12:]+
            struct.pack("!HHHH",port,port,len(data)+8,0)+data)


def outgoing(peer, packet):
    if (len(packet)<29 or packet[0]!=0x45 or packet[9]!=17 or
            packet[12:20]!=LOCAL.packed+peer.packed or
            int.from_bytes(packet[2:4],"big")!=len(packet) or
            int.from_bytes(packet[6:8],"big")&0x3fff):
        return None
    src,dst,size=struct.unpack_from("!HHH",packet,20)
    if src!=dst or dst not in PORTS or size!=len(packet)-20:
        return None
    return dst,packet[28:]


class AirLink:
    """Create the only two outside sockets BEFORE leaving the phone network."""
    def __init__(self):
        self.stack=ExitStack()
        self.close_event=threading.Event()
        self.tx=self.rx=0
        self.error=False

    def __enter__(self):
        try:
            self.origin=os.stat("/proc/self/ns/net").st_ino
            dev=interface()
            self.peer=gateway(dev)
            self.udp={p:self.stack.enter_context(bound(dev,self.peer,p)) for p in PORTS}
            os.unshare(os.CLONE_NEWNET)
            if os.stat("/proc/self/ns/net").st_ino==self.origin or not empty_namespace(links()):
                raise PDNError("wifi-namespace")
            self.setup()
            return self
        except BaseException:
            self.stack.close()
            raise

    def setup(self):
        self.tun=os.open("/dev/net/tun",os.O_RDWR | os.O_CLOEXEC | os.O_NONBLOCK)
        self.stack.callback(os.close,self.tun)
        fcntl.ioctl(self.tun,0x400454ca,struct.pack("16sH22x",TUN.encode(),0x1001))
        ip("-batch","-",step="wifi-link",data=(
            f"link set lo up\nlink set {TUN} mtu 1420 up\n"
            f"addr add {LOCAL}/32 dev {TUN}\nroute add {self.peer}/32 dev {TUN} src {LOCAL}\n"))
        for s in self.udp.values():
            s.setblocking(False)
        thread=threading.Thread(target=self.forward,daemon=True)
        thread.start()
        self.stack.callback(thread.join,1)
        self.stack.callback(self.close_event.set)

    def forward(self):
        inputs=[self.tun,*self.udp.values()]
        try:
            while not self.close_event.is_set():
                for src in select.select(inputs,[],[],.1)[0]:
                    try:
                        if src==self.tun:
                            msg=outgoing(self.peer,os.read(self.tun,65535))
                            if msg:
                                self.udp[msg[0]].send(msg[1])
                                self.tx+=1
                        else:
                            port=src.getpeername()[1]
                            data=src.recv(65535)
                            if data:
                                os.write(self.tun,frame(self.peer,port,data))
                                self.rx+=1
                    except (BlockingIOError,ConnectionRefusedError):
                        continue
        except (OSError, PDNError):
            self.error=True

    def __exit__(self,*exc):
        self.stack.close()


def valid_ipv6(pkt, local, outbound):
    if (not 40 <= len(pkt) <= (1280 if outbound else 4096) or pkt[0] >> 4 != 6 or
            int.from_bytes(pkt[4:6],"big") != len(pkt)-40):
        return False
    return (pkt[8:24] if outbound else pkt[24:40]) == local.packed


class Handoff:
    """Keep the IKE tunnel and IMS transport policies in different namespaces.

    An XFRM interface moved between namespaces retains its original inbound
    policy lookup. On D211 this swallowed nested ESP after decryption. Two
    private TUNs transfer only IPv6 for the negotiated /128, without carrying
    an outer device or security path into the SIP stack. The outside TUN
    still emits only the two Wi-Fi-bound UDP streams in AirLink.
    """
    def __init__(self, local):
        self.local = local
        self.stack = ExitStack()
        self.stop = threading.Event()
        self.failed = False
        self.tx = self.rx = 0

    def tun(self,name):
        fd = os.open("/dev/net/tun",os.O_RDWR | os.O_CLOEXEC | os.O_NONBLOCK)
        self.stack.callback(os.close,fd)
        fcntl.ioctl(fd,0x400454ca,struct.pack("16sH22x",name.encode(),0x1001))
        return fd

    def prepare(self, origin):
        # Only the private IKE namespace. Do not enable routing on the phone.
        if (os.stat("/proc/self/ns/net").st_ino == origin or
                {d["ifname"] for d in links()} - {"lo","sit0",TUN} or
                TUN not in {d["ifname"] for d in links()}):
            raise PDNError("wifi-namespace")
        self.outer = self.tun(OUTER)
        # Accept the carrier's reassembled ESP packets even when its
        # transport MTU exceeds our outbound route's IPv6 minimum.
        ip("-batch","-",step="wifi-ipv6",data=(
            f"link set {OUTER} mtu 4096 up\n"
            f"route add {self.local}/128 dev {OUTER}\n"
            f"route add ::/0 dev {TUN}\n"))
        Path("/proc/sys/net/ipv6/conf/all/forwarding").write_text("1\n")

    def start(self):
        if not empty_namespace(links()):
            raise PDNError("wifi-namespace")
        self.inner = self.tun(INNER)
        ip("-batch","-",step="wifi-ipv6",data=(
            f"link set lo up\nlink set {INNER} mtu 1280 up\n"
            f"address add {self.local}/128 dev {INNER} nodad\n"
            f"route add ::/0 dev {INNER} src {self.local} advmss 1000\n"))
        t=threading.Thread(target=self.forward,daemon=True)
        t.start()
        self.stack.callback(t.join,1)
        self.stack.callback(self.stop.set)

    def forward(self):
        try:
            while not self.stop.is_set():
                for fd in select.select([self.inner,self.outer],[],[],.2)[0]:
                    try:
                        data=os.read(fd,65536)
                        tx=fd==self.inner
                        if not valid_ipv6(data,self.local,tx):
                            continue
                        if os.write(self.outer if tx else self.inner,data)!=len(data):
                            raise OSError()
                        if tx: self.tx+=1
                        else: self.rx+=1
                    except BlockingIOError:
                        continue
        except OSError:
            self.failed=True
