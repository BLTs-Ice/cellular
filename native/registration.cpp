// SPDX-License-Identifier: GPL-3.0-only
// Bindings for the Catcrafts imsd 1.2.7 message and IPsec engines.
// No modem access, sockets, disk output or logging in this translation unit.
#include "Imsd.hpp"
#include <cstring>

namespace {
using namespace imsd;
struct Session {
    msg::Context ctx;
    util::Rng random;
    ipsec::SaParams sa;
    std::string call, tag, authorization, opaque;
    bool selected = false;
    bool first = false;
    int cseq = 1;
    std::optional<engine::CallMachine> voice;
    std::vector<engine::Action> pending;
    int mediaPort = 0;
    bool userCall = false;
    std::string target;
    std::string agreed;  // the far side whose UPDATE has changed the sound
    Session(std::string peer, std::string local, std::string imsi, unsigned width) {
        if ((width != 2 && width != 3) || imsi.size() <= 3 + width || imsi.size() > 15 ||
            imsi.starts_with("000") || imsi.find_first_not_of("0123456789") != std::string::npos ||
            util::CanonicalIp6(local) != local || util::CanonicalIp6(peer) != peer)
            throw std::invalid_argument("profile");
        ctx.id = aka::MakeIdentity(imsi, imsi.substr(0,3), imsi.substr(3,width));
        ctx.local = sa.local = local;
        sa.pcscf = peer;
        ctx.userAgent.clear();
        ctx.contactUser = util::Uuid4(random);
        ctx.smsOverIp = false;
        ctx.transport = "UDP";
        call = random.Token(26);
        tag = random.Token(11);
        sa.spiUc = random.UInt(65536, 0x3fffffff);
        do { sa.spiUs = random.UInt(65536, 0x3fffffff); } while(sa.spiUs == sa.spiUc);
    }
    std::string initial() {
        if (first) throw std::logic_error("once");
        first = true;
        return msg::BuildRegisterInitial(ctx, call, tag, random.Token(18), sa.spiUc, sa.spiUs);
    }
    int security(std::string_view header) {
        if (!first || selected || header.empty() || header.size() > 4096 ||
            header.find_first_of("\r\n") != std::string_view::npos) return 0;
        auto s = ipsec::ParseSecurityServer(header, sa.alg, ctx.ealgOffer);
        if (!s || !s->offerMatched) return 0;
        auto& alg = s->Selected();
        auto& ports = s->Carrier();
        if ((!alg.prot.empty() && alg.prot != "esp") ||
            (!alg.mod.empty() && alg.mod != "trans") ||
            (!alg.alg.empty() && alg.alg != sa.alg) ||
            ports.spiPs.value_or(0) < 256 || ports.spiPc.value_or(0) < 256 ||
            ports.spiPs == ports.spiPc || ports.portPc.value_or(0) < 1024 ||
            ports.portPs.value_or(0) < 1024 || *ports.portPc > 65535 ||
            *ports.portPs > 65535) return 0;
        sa.ealg = ipsec::NormalizeEalg(alg.ealg);
        if (sa.ealg != "aes-cbc" && sa.ealg != "null") return 0;
        sa.spiPs = *ports.spiPs;
        sa.spiPc = *ports.spiPc;
        sa.portPs = *ports.portPs;
        sa.portPc = *ports.portPc;
        ctx.securityServer = header;
        selected = true;
        return sa.ealg == "aes-cbc" ? 1 : 2;
    }
    std::string request(bool remove, bool renew=false) {
        if (!selected || authorization.empty()) throw std::logic_error("no usim");
        auto uc = sa.spiUc, us = sa.spiUs;
        int nextPort = sa.portUc;
        if (cseq > 1) {
            // TS 24.229 5.1.1.6.2 d, TS 33.203 7.4. The request itself
            // still uses the live SAs. Offer a *new* pair in Security-Client
            // if the registrar requires fresh authentication. The protected
            // server port and our Contact must remain unchanged.
            auto fresh = [this](std::uint32_t n) {
                return n != sa.spiUc && n != sa.spiUs && n != sa.spiPc && n != sa.spiPs;
            };
            do { uc = random.UInt(65536, 0x3fffffff); } while (!fresh(uc));
            do { us = random.UInt(65536, 0x3fffffff); } while (!fresh(us) || uc == us);
            do { nextPort = random.UInt(49152, 65535); }
                while (nextPort == sa.portUc || nextPort == sa.portUs);
        }
        if (!remove && cseq > 1 && !renew) throw std::logic_error("trial already sent");
        return msg::BuildRegisterProtected(ctx, call, tag, random.Token(18), ++cseq,
                                           uc, us, authorization, nextPort);
    }
};
int writeOut(const std::string& data, char* buf, size_t size) {
    if (data.empty() || !buf || data.size() >= size) return -1;
    std::memcpy(buf, data.data(), data.size());
    buf[data.size()] = '\0';
    return static_cast<int>(data.size());
}
// The engine asks for 600000 seconds, as TS 24.229 has every phone do. The
// network grants what it likes. Ask for less only to sign off: a phone that is
// asleep cannot renew, and no call finds it once its time is up.
std::string signOff(std::string value) {
    for (std::string_view prefix : {";expires=", "\r\nExpires: "}) {
        const size_t i = value.find(prefix);
        if (i == std::string::npos) throw std::logic_error("expiry");
        const size_t pos = i + prefix.size();
        value.replace(pos, value.find_first_not_of("0123456789", pos)-pos, "0");
    }
    return value;
}
}
#define API extern "C" __attribute__((visibility("default")))
API Session* ims_new_plmn(const char* peer, const char* local, const char* imsi, unsigned width) noexcept {
    if (!peer || !local || !imsi) return nullptr;
    try { return new Session(peer, local, imsi, width); } catch (...) { return nullptr; }
}
API void ims_free(Session* s) noexcept { delete s; }
API int ims_initial(Session* s, char* buf, size_t size) noexcept {
    try { return writeOut(s->initial(), buf, size); } catch (...) { return -1; }
}
API int ims_opaque(Session* s, const char* val) noexcept {
    try {
        if (!s || !s->selected || !s->authorization.empty() || !val) return -1;
        std::string_view v(val);
        if (v.size() > 512) return -1;
        for (unsigned char ch : v)
            if (ch < 0x20 || ch >= 0x7f || ch == '"' || ch == '\\') return -1;
        s->opaque.assign(v);
        return 0;
    } catch (...) { return -1; }
}
API int ims_isim(Session* s, const char* domain, const char* impi, const char* impu) noexcept {
    try {
        if (!s || s->first || !domain || !impi || !impu) return -1;
        auto ok = [](std::string_view v) {
            if (v.empty() || v.size() > 255) return false;
            for (unsigned char ch : v)
                if (ch < 0x21 || ch >= 0x7f || ch == '"') return false;
            return true;
        };
        std::string_view d(domain), pi(impi), pu(impu);
        if (!ok(d) || !ok(pi) || !ok(pu) || pi.find('@') == std::string_view::npos ||
            !pu.starts_with("sip:"))
            return -1;
        s->ctx.id.domain.assign(d);
        s->ctx.id.impi.assign(pi);
        s->ctx.id.impu.assign(pu);
        s->ctx.id.regUri = "sip:" + s->ctx.id.domain;
        return 0;
    } catch (...) { return -1; }
}
API int ims_pani(Session* s, const char* pani) noexcept {
    try {
        // An established dialog can move between LTE and Wi-Fi. The call
        // engine references this context. An empty value removes stale PANI.
        if (!s || !pani) return -1;
        std::string_view v(pani);
        if (v.size() > 255) return -1;
        for (unsigned char ch : v)
            if (ch < 0x20 || ch >= 0x7f) return -1;
        s->ctx.panInfo.assign(v);
        return 0;
    } catch (...) { return -1; }
}
API int ims_security(Session* s, const char* header) noexcept {
    try { return s->security(header); } catch (...) { return 0; }
}
API int ims_transport(Session* s, int tcp) noexcept {
    try {
        if (!s || !s->selected || s->cseq != 1 || (tcp != 0 && tcp != 1)) return -1;
        s->ctx.transport = tcp ? "TCP" : "UDP";
        return 0;
    } catch (...) { return -1; }
}
API int ims_port(Session* s, int n) noexcept {
    if (!s->selected) return 0;
    switch (n) {
        case 0: return s->sa.portPs;
        case 1: return s->sa.portPc;
        case 2: return s->sa.portUc;
        case 3: return s->sa.portUs;
        default: return 0;
    }
}
API int ims_protected(Session* s, int end, char* buf, size_t size) noexcept {
    try { return writeOut(end ? signOff(s->request(true)) : s->request(false), buf, size); }
    catch (...) { return -1; }
}
API int ims_renew(Session* s, char* buf, size_t size) noexcept {
    try {
        if (!s || s->cseq < 2 || !s->mediaPort) return -1;
        return writeOut(s->request(false,true),buf,size);
    } catch (...) { return -1; }
}
API int ims_setup2(Session* s, const char* nonce, const char* cnonce, int quality,
                   const unsigned char* res, size_t len,
                   const unsigned char* ck, const unsigned char* ik,
                   char* buf, size_t size) noexcept {
    try {
        if (!s->selected || len < 4 || len > 16 || !s->authorization.empty()) return -1;
        auto& ctx = s->ctx;
        if (quality == 1) {
            auto digest = imsd::aka::DigestAkav1(nonce, {res, len}, cnonce, ctx.id.regUri,
                                                 ctx.id.impi, ctx.id.domain);
            s->authorization = imsd::msg::AuthAka(ctx, nonce, cnonce, digest);
        } else {
            if (quality != 0 && quality != 2) return -1;
            // RFC 2617 section 3.2.2.1 and RFC 3310. REGISTER has no body.
            using H = imsd::util::Md5;
            H a1;
            a1.Update(std::format("{}:{}:", ctx.id.impi, ctx.id.domain));
            a1.Update(std::span<const unsigned char>{res, len});
            auto h1 = imsd::util::ToHex(a1.Digest());
            std::string a2 = "REGISTER:" + ctx.id.regUri;
            if (quality == 2) a2 += ":" + H::HexDigest("");
            auto digest = H::HexDigest(h1 + ":" + nonce +
                    (quality == 2 ? std::format(":00000001:{}:auth-int:", cnonce) : ":")
                    + H::HexDigest(a2));
            s->authorization = std::format(
                "Authorization: Digest username=\"{}\", realm=\"{}\", uri=\"{}\", "
                "nonce=\"{}\", {}response=\"{}\", algorithm=AKAv1-MD5",
                ctx.id.impi, ctx.id.domain, ctx.id.regUri, nonce,
                quality == 2 ? std::format("qop=auth-int, nc=00000001, cnonce=\"{}\", ", cnonce) : "",
                digest);
        }
        if (!s->opaque.empty()) s->authorization += std::format(", opaque=\"{}\"", s->opaque);
        auto& sa = s->sa;
        sa.ck.assign(ck, ck+16);
        sa.ik.assign(ik, ik+16);
        auto commands = imsd::ipsec::BuildSetupCommands(sa);
        std::string batch;
        for (const auto& line : commands) {
            if (line.size() < 4 || line[0] != "ip" || line[1] != "xfrm" || line[3] != "add")
                return -1;
            for (size_t i = 1; i < line.size(); ++i) {
                if (line[i].find_first_of("\r\n\t ") != std::string::npos) return -1;
                if (i != 1) batch += ' ';
                // ip -batch needs an actual empty argument for cipher_null.
                // A lone 0x is treated as two bytes by iproute2.
                batch += line[i].empty() ? "\"\"" : line[i];
            }
            batch += '\n';
        }
        auto n = writeOut(batch, buf, size);
        explicit_bzero(batch.data(), batch.size());
        explicit_bzero(sa.ck.data(), sa.ck.size());
        explicit_bzero(sa.ik.data(), sa.ik.size());
        for (auto& line : commands)
            for (auto& arg : line) explicit_bzero(arg.data(), arg.size());
        return n;
    } catch (...) { return -1; }
}

#include "dialog.inc"
