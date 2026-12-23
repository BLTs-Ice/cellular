// SPDX-License-Identifier: GPL-3.0-only
#include <arpa/inet.h>
#include <sys/prctl.h>
#include <sys/random.h>
#include "ImsdRtp.hpp"
#include "sound.h"

namespace {
using Samples = std::vector<int16_t>;
using Bytes = std::vector<uint8_t>;

struct AudioCodec {
    Codec type;
    int n, mode;
    bool octet;
    Encoder enc;
    Decoder dec;
    AudioCodec(Codec codec, bool align) : type(codec), n(FrameSamples(codec)),
        mode(codec == Codec::AmrWb ? 2 : 7), octet(align) {}
    bool open() { return !IsAmr(type) || (enc.Open(type,0) && dec.Open(type)); }
    Bytes encode(Samples& x) {
        if (!IsAmr(type)) return G711Payload(type,x);
        auto encoded = enc.Encode(x.data(),mode,0);
        if (encoded.empty()) return {};
        return PayloadFromFrame(type,encoded,octet);
    }
    Samples decode(const Bytes& frame) {
        if (!IsAmr(type)) return G711DecodeFrame(type,frame);
        if (frame.empty() || !(frame[0]&4)) return Samples(n);
        return dec.Decode(frame.data(),frame.size());
    }
    // A silence descriptor starts a stretch where the peer sends one frame in
    // eight. The decoder fills the rest with comfort noise when it is told
    // that no data arrived (frame type 15).
    bool silence(const Bytes& frame) const {
        if (!IsAmr(type) || frame.empty()) return false;
        int ft=(frame[0]>>3)&15;
        return type==Codec::AmrWb ? ft==9 : ft>=8 && ft<=11;
    }
    Samples comfort() {
        Bytes none(64);
        none[0]=15<<3|4;
        return dec.Decode(none.data(),1);
    }
    std::vector<Bytes> unpack(std::span<const uint8_t> pl) {
        std::vector<Bytes> frames;
        if (pl.empty() || pl.size() > 1200) return frames;
        if (!IsAmr(type)) {
            if (pl.size()%n != 0 || pl.size() > size_t(n)*6) return frames;
            for (size_t i=0; i<pl.size(); i+=n)
                frames.emplace_back(pl.begin()+i,pl.begin()+i+n);
            return frames;
        }
        for (auto& [toc, bytes] : Depay(type,pl,octet)) {
            int ft = (toc >> 3)&15;
            int len = AmrBytes(type,ft);
            if (len<=0 || bytes.size()!=size_t(len) || frames.size()>=6) break;
            bytes.insert(bytes.begin(),toc);
            frames.push_back(std::move(bytes));
        }
        return frames;
    }
};

uint32_t word(const uint8_t* p) {
    uint32_t v;
    memcpy(&v,p,4);
    return ntohl(v);
}

// Sort by codec timestamp *before* decoding. Keep at most 240 ms. A long
// silence descriptor gap or a new SSRC starts a fresh playout timeline.
class Playout {
    AudioCodec& codec;
    int pt;
    std::optional<uint32_t> source;
    uint32_t cursor = 0;
    bool primed = false, started = false, quiet = false;
    unsigned wait = 0, gaps = 0;
    std::map<uint32_t, Bytes> frames;
    Samples last;
public:
    // Unfilled playout slots include intentional silence suppression. Track
    // RTP sequence gaps separately so DTX is never logged as packet loss.
    unsigned received = 0, played = 0, missing = 0, late = 0, gapsInRtp = 0;
    uint16_t newest = 0;
    uint64_t recent = 0;
    unsigned span = 0;
    explicit Playout(AudioCodec& c, int payload) : codec(c), pt(payload), last(c.n) {}
    void observeSequence(uint32_t ssrc, uint16_t seq) {
        int delta = int16_t(seq-newest);
        if (!span || source!=ssrc || delta>1000) {
            recent=1;
            newest=seq;
            span=1;
        } else if (delta>0) {
            gapsInRtp+=delta-1;
            recent=(delta>=64 ? 0 : recent<<delta)|1;
            newest=seq;
            span=std::min(64U,span+unsigned(delta));
        } else if (delta<0 && unsigned(-delta)<span) {
            uint64_t bit=uint64_t(1)<<-delta;
            if (!(recent&bit) && gapsInRtp) --gapsInRtp;
            recent|=bit;
        }
    }
    void packet(std::span<const uint8_t> bytes) {
        if (bytes.size()<13 || bytes[0]>>6!=2 || (bytes[1]&127)!=pt) return;
        size_t offset=RtpPayloadOffset(bytes);
        size_t end=bytes.size();
        if (offset>=end || (bytes[0]&0x10 && offset<16+4*size_t(bytes[0]&15))) return;
        if (bytes[0]&0x20) {
            if (!bytes.back() || bytes.back()>=end-offset) return;
            end-=bytes.back();
        }
        uint32_t ssrc=word(bytes.data()+8);
        observeSequence(ssrc, uint16_t(bytes[2]<<8|bytes[3]));
        auto parts=codec.unpack(bytes.subspan(offset,end-offset));
        if (parts.empty()) return;
        uint32_t ts=word(bytes.data()+4);
        if (!started || source!=ssrc || int32_t(ts-cursor)>codec.n*12) {
            frames.clear();
            cursor=ts;
            source=ssrc;
            started=true;
            primed=false;
            wait=gaps=0;
        }
        ++received;
        for (auto& part:parts) {
            int32_t delta=int32_t(ts-cursor);
            if (!primed && delta<0 && delta>=-codec.n*3 && delta%codec.n==0) {
                cursor=ts;
                delta=0;
            }
            if (delta<0 || delta%codec.n || frames.size()>=12) ++late;
            else frames.try_emplace(ts,std::move(part));
            ts+=codec.n;
        }
    }
    Samples play() {
        if (!started) return Samples(codec.n);
        if (!primed && frames.size()<3 && ++wait<4) return Samples(codec.n);
        primed=true;
        auto it=frames.find(cursor);
        cursor+=codec.n;
        if (it==frames.end()) {
            ++missing;
            ++gaps;
            // Silence suppression is not loss: keep the comfort noise steady
            // instead of one burst per descriptor, and allow two late ones.
            if (quiet) last=codec.comfort();
            else for (auto& x:last) x=gaps>2 ? 0 : int16_t(x/3);
            if (gaps>=(quiet ? 24U : 8U)) started=quiet=false;
        } else {
            ++played;
            quiet=codec.silence(it->second);
            last=codec.decode(it->second);
            frames.erase(it);
            gaps=0;
        }
        return last;
    }
};

Samples tone(int n, int tick) {
    Samples a(n);
    for (int i=0;i<n;++i) a[i]=int16_t(5100*std::sin(6.28318530718*440*(tick+i/double(n))/50));
    return a;
}

int selftest() {
    for (Codec c : {Codec::AmrWb,Codec::AmrNb,Codec::Pcma,Codec::Pcmu})
        for (bool octet : {false,true}) {
            AudioCodec codec(c,octet);
            if (!codec.open()) return 20;
            Playout q(codec,97);
            uint32_t stamp=0xffffff30;
            std::vector<Bytes> packets;
            for (int k=0;k<18;++k) {
                auto frame=tone(codec.n,k);
                auto bytes=codec.encode(frame);
                if (bytes.empty()) return 21;
                Bytes pkt{0x80,97,0,uint8_t(k),uint8_t(stamp>>24),uint8_t(stamp>>16),
                          uint8_t(stamp>>8),uint8_t(stamp),0,0,0,1};
                pkt.insert(pkt.end(),bytes.begin(),bytes.end());
                stamp+=codec.n;
                packets.push_back(pkt);
            }
            int64_t level=0;
            q.packet(packets[1]); q.packet(packets[0]); q.packet(packets[2]);
            q.packet(packets[2]); // duplicate
            for (int k=0;k<18;++k) {
                if (k+3<18 && k!=4) q.packet(packets[k+3]);
                auto part=q.play();
                if (part.size()!=size_t(codec.n)) return 22;
                for (auto x:part) level+=std::abs(int(x));
            }
            if (q.played!=17 || q.missing!=1 || q.gapsInRtp!=1 || level<codec.n*1000) return 23;
            q.observeSequence(1,7);
            if (q.gapsInRtp!=0) return 25;
            q.observeSequence(1,7);
            if (q.gapsInRtp!=0) return 26;
            for (auto& p:packets) {
                p[0] = 0xbf;
                p[1] = 97;
                q.packet(p);
                q.packet(std::span(p.data(),size_t(11)));
            }
            if (q.received!=18) return 24;
            if (IsAmr(c)) {
                // One descriptor in eight frames plays as unbroken comfort noise.
                Playout quiet(codec,97);
                int ft=c==Codec::AmrWb ? 9 : 8;
                Bytes sid(1+AmrBytes(c,ft));
                sid[0]=ft<<3|4;
                auto body=PayloadFromFrame(c,sid,octet);
                for (int k=0;k<3;++k) {
                    uint32_t at=8*codec.n*k;
                    Bytes pkt{0x80,97,0,uint8_t(k),uint8_t(at>>24),uint8_t(at>>16),
                              uint8_t(at>>8),uint8_t(at),0,0,0,2};
                    pkt.insert(pkt.end(),body.begin(),body.end());
                    quiet.packet(pkt);
                    for (int slot=0;slot<8;++slot)
                        if (quiet.play().size()!=size_t(codec.n)) return 27;
                }
                if (quiet.played!=3 || quiet.missing<14) return 28;
            }
        }
    std::puts("Codec, RTP, wrap, reorder, loss and duplicate checks passed");
    return 0;
}

bool report(unsigned tx, unsigned rx, unsigned mic, unsigned ear, unsigned lost) {
    auto msg=std::format("{} {} {} {} {}",tx,rx,mic,ear,lost);
    return send(0,msg.data(),msg.size(),MSG_NOSIGNAL|MSG_DONTWAIT)>=0 || errno==EAGAIN;
}

// The long-lived service keeps ProtectHome=yes. A separate, unprivileged
// per-call unit receives the already connected RTP socket over its stdin.
// It never sees an IMS identity, an ARI descriptor or an IPsec key.
int takeRtp() {
    struct ucred cred{};
    socklen_t length=sizeof(cred);
    if (geteuid()==0 || getsockopt(0,SOL_SOCKET,SO_PEERCRED,&cred,&length) ||
        length!=sizeof(cred) || cred.uid!=0 || cred.pid<=1) return -1;
    pollfd pending{0,POLLIN,0};
    if (poll(&pending,1,1800)!=1 || pending.revents!=POLLIN) return -1;
    alignas(cmsghdr) char control[CMSG_SPACE(sizeof(int))]{};
    char tag=0;
    iovec body{&tag,1};
    msghdr msg{};
    msg.msg_iov=&body;
    msg.msg_iovlen=1;
    msg.msg_control=control;
    msg.msg_controllen=sizeof(control);
    if (recvmsg(0,&msg,MSG_CMSG_CLOEXEC)!=1 || tag!='R' ||
        (msg.msg_flags&(MSG_CTRUNC|MSG_TRUNC))) return -1;
    auto* header=CMSG_FIRSTHDR(&msg);
    if (!header || header->cmsg_level!=SOL_SOCKET || header->cmsg_type!=SCM_RIGHTS ||
        header->cmsg_len!=CMSG_LEN(sizeof(int)) || CMSG_NXTHDR(&msg,header)) return -1;
    int fd=-1;
    memcpy(&fd,CMSG_DATA(header),sizeof(fd));
    return fd;
}

int session(int fd, bool simulated) {
    // fd 0 is a private inherited SOCK_SEQPACKET. fd is an already bound and
    // connected RTP socket. No peer details on the command line or in files.
    int type=0;
    socklen_t len=sizeof(type);
    if (fd<3 || getsockopt(0,SOL_SOCKET,SO_TYPE,&type,&len) || type!=SOCK_SEQPACKET ||
        getsockopt(fd,SOL_SOCKET,SO_TYPE,&type,&len) || type!=SOCK_DGRAM) return 31;
    TxState tx;
    tx.dstLen=sizeof(tx.dst);
    if (getpeername(fd,reinterpret_cast<sockaddr*>(&tx.dst),&tx.dstLen) ||
        tx.dst.ss_family!=AF_INET6) return 32;
    auto& remote=*reinterpret_cast<const sockaddr_in6*>(&tx.dst);
    if (bool(IN6_IS_ADDR_LOOPBACK(&remote.sin6_addr))!=simulated) return 33;
    if (!simulated && (geteuid()==0 || ntohs(remote.sin6_port)<1024)) return 34;
    char config[100];
    pollfd initial{0,POLLIN,0};
    if (poll(&initial,1,1800)!=1) return 35;
    auto count=recv(0,config,sizeof(config),0);
    if (count<=0 || count>=ssize_t(sizeof(config))) return 36;
    std::istringstream in(std::string(config,count));
    int octets, dtmf;
    std::string name;
    if (!(in>>name>>tx.pt>>octets>>dtmf) || tx.pt<0 || tx.pt>127 || dtmf>127 ||
        dtmf< -1 || (octets!=0 && octets!=1) || CodecName(ParseCodec(name))!=name) return 37;
    AudioCodec codec(ParseCodec(name),octets==1);
    // Before the answer we only listen. The microphone is open, so that nothing
    // of the first words gets lost, but what it hears goes nowhere.
    bool talking=true;
    // Optional: the highest encoder mode the peer's mode set allows.
    if (int mode; in>>mode && mode!=-1) {
        if (!IsAmr(codec.type) || mode<0 || mode>(codec.type==Codec::AmrWb ? 8 : 7)) return 37;
        codec.mode=mode;
    }
    if (int talk; in>>talk) talking=talk!=0;
    if (!codec.open()) return 38;
    tx.tsStep=codec.n;
    uint32_t randoms[3];
    if (getrandom(randoms,sizeof(randoms),0)!=ssize_t(sizeof(randoms))) return 39;
    tx.ssrc=randoms[0]; tx.ts=randoms[1]; tx.seq=randoms[2]&65535;
    Playout q(codec,tx.pt);
    DtmfSender tones;
    Sound audio(CodecRate(codec.type));
    // A hang-up can race unit startup. Never open devices with a closed
    // control channel or an already queued stop request.
    if (!simulated) {
        char pending=0;
        const auto count=recv(0,&pending,1,MSG_DONTWAIT|MSG_PEEK);
        if (count==0 || (count>0 && pending!='K' && pending!='T') ||
            (count<0 && errno!=EAGAIN && errno!=EWOULDBLOCK)) return 0;
    }
    if (!simulated && !audio.start()) return 40;
    double start=Now(), next=start+.02, stats=start+1, lastMic=start;
    int tick=0;
    unsigned mic=0, ear=0;
    while (true) {
        pollfd events[]={{0,POLLIN,0},{fd,POLLIN,0}};
        int rc=poll(events,2,std::clamp(int((next-Now())*1000+.5),0,4));
        if (rc<0 && errno!=EINTR) return 41;
        if (events[0].revents) {
            char msg[36];
            auto n=recv(0,msg,sizeof(msg),MSG_DONTWAIT);
            if (n==1 && msg[0]=='T') talking=true;
            else if (n<=0 || msg[0]!='K') break;
            else if (dtmf>=0 && n<=33) tones.Queue(std::string_view(msg+1,n-1));
        }
        if (events[1].revents) for (int i=0;i<32;++i) {
            uint8_t packet[2048];
            auto n=recv(fd,packet,sizeof(packet),MSG_DONTWAIT|MSG_TRUNC);
            if (n<=0) break;
            if (n<=ssize_t(sizeof(packet))) q.packet({packet,size_t(n)});
        }
        if (!simulated && !audio.service()) return 42;
        double now=Now();
        if (now<next) continue;
        next+=.02;
        if (next<now-.04) next=now+.02;
        ++tick;
        auto pcm=q.play();
        if (!simulated) audio.feed(pcm);
        ear=simulated ? q.played : audio.played()/codec.n;
        Samples input(codec.n);
        if (simulated) input=tone(codec.n,tick);
        const bool live=simulated || audio.capture(input);
        // Send zero PCM at the negotiated cadence during a deliberate mute and
        // before the answer. The microphone counter stays still until then.
        if (live || audio.muted()) lastMic=now;
        if (!talking) std::ranges::fill(input,0);
        else if (live) ++mic;
        if (now-lastMic>4.0) return 43;
        auto data=codec.encode(input);
        if (data.empty()) return 44;
        tones.SendSlot(fd,tx,dtmf,data);
        if (now>=stats) {
            if (!report(tx.tx,q.played,mic,ear,q.gapsInRtp)) break;
            stats=now+1;
        }
    }
    report(tx.tx,q.played,mic,ear,q.gapsInRtp);
    return 0;
}
}

int main(int argc, char** argv) {
    if (argc==2 && std::string_view(argv[1])=="--selftest") return selftest();
    if (argc==2 && (std::string_view(argv[1])=="--handoff" ||
                    std::string_view(argv[1])=="--handoff-loopback")) {
        if (prctl(PR_SET_DUMPABLE,0) || prctl(PR_SET_NO_NEW_PRIVS,1,0,0,0)) return 3;
        int fd=takeRtp();
        if (fd<3) return 30;
        return session(fd,std::string_view(argv[1])=="--handoff-loopback");
    }
    if (argc!=3) return 2;
    if (std::string_view(argv[1])!="--call" && std::string_view(argv[1])!="--loopback") return 2;
    if (prctl(PR_SET_DUMPABLE,0) || prctl(PR_SET_NO_NEW_PRIVS,1,0,0,0)) return 3;
    return session(std::atoi(argv[2]),std::string_view(argv[1])=="--loopback");
}
