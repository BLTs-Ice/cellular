// SPDX-License-Identifier: GPL-3.0-only
// Only Local (owner socket) commands and SIP messages on the negotiated flows.
// No phone numbers, peer information, raw SIP, SDP, or audio are ever logged.
namespace {
using Action = imsd::engine::Action;
using Kind = Action::Type;

// The engine keeps the dialog of a call to itself, and what the far side said
// last about its sound (SDP).
struct Inside {
    const imsd::msg::Dialog& dialog;
    int& sequence;
    std::string& sound;
    imsd::engine::MediaLeg leg;
};
Inside inside(imsd::engine::CallMachine&);
template <auto Dialog, auto Sequence, auto Sound, auto Leg> struct Open {
    friend Inside inside(imsd::engine::CallMachine& call) {
        return {call.*Dialog, call.*Sequence, call.*Sound, (call.*Leg)()};
    }
};
template struct Open<&imsd::engine::CallMachine::d_, &imsd::engine::CallMachine::nextCseq_,
                     &imsd::engine::CallMachine::answerSdp_,
                     &imsd::engine::CallMachine::ParseAnswer>;

// The engine has no request for what it promises in every INVITE: to refresh
// the call (RFC 4028).
std::string refresh(Session& s, std::string_view seconds) {
    auto [dialog, sequence, sound, leg] = inside(*s.voice);
    const std::vector<std::string> extra = {
        std::format("Contact: <sip:{}@{}>", imsd::msg::ContactUser(s.ctx),
                    imsd::util::HostPort(s.ctx.local, s.ctx.portUs)),
        "Supported: 100rel, timer",
        std::format("Session-Expires: {};refresher=uac", seconds),
        std::format("Min-SE: {}", dialog.minSe),
    };
    return imsd::msg::BuildInDialog(s.ctx, dialog, "UPDATE", ++sequence,
                                    s.random.Token(20), extra);
}

bool clean(std::string_view t, size_t bound) {
    return t.size() <= bound && t.find_first_of("\r\n") == std::string_view::npos;
}

std::string_view tag(std::string_view party) {
    const size_t at = party.find(";tag=");
    if (at == std::string_view::npos) return {};
    party.remove_prefix(at + 5);
    return party.substr(0, party.find(';'));
}

// A message of the engine with another description of the sound.
std::string describe(std::string_view msg, std::string_view sdp) {
    constexpr std::string_view length = "\r\nContent-Length: ";
    const size_t at = msg.substr(0, msg.find("\r\n\r\n")).rfind(length);
    if (at == std::string_view::npos) throw std::logic_error("no description");
    return std::format("{}{}{}\r\n\r\n{}", msg.substr(0, at), length, sdp.size(), sdp);
}

// AMR frames travel in one of two packings (RFC 4867). The engine offers only
// the octet-aligned one. A phone has to ask for the bandwidth-efficient one
// (GSMA IR.92, section 3.2.5), and gateways to 2G and 3G know nothing else: the
// network ended such a call as soon as the other phone rang. Offer both.
std::string offer(std::string_view invite) {
    std::string sdp(imsd::sip::Body(invite));
    auto put = [&](std::string_view before, const std::string& text) {
        const size_t at = sdp.find(before);
        if (at == std::string::npos) throw std::logic_error("no such codec");
        sdp.insert(at, text);
    };
    for (auto [aligned, efficient, codec] :
         {std::tuple{97, 104, "AMR-WB/16000/1"}, std::tuple{99, 102, "AMR/8000/1"}}) {
        put(std::format(" {} ", aligned), std::format(" {}", efficient));
        put(std::format("a=rtpmap:{} ", aligned),
            std::format("a=rtpmap:{0} {1}\r\na=fmtp:{0} mode-change-capability=2;max-red=0\r\n",
                        efficient, codec));
    }
    // We play what the network has to say before the answer (section 2.2.7).
    std::string msg(invite);
    msg.insert(msg.find("\r\nContent-Type: "), "\r\nP-Early-Media: supported");
    return describe(msg, sdp);
}

bool usable(const imsd::engine::MediaLeg& leg) {
    return leg.Valid() && !leg.codec.empty() && leg.remotePort >= 1024 && leg.remoteIp.contains(':');
}

// Opens the sound as the far side has described it. Before the answer this is
// what the network plays, its ringing tone or an announcement (TS 24.628). An
// old way to put a call on hold is to give no address.
void hear(Session& s) {
    Action start{Kind::StartMedia};
    start.media = inside(*s.voice).leg;
    if (usable(start.media) && start.media.remoteIp != "::") s.pending.push_back(start);
}

// The network may change the sound of a call, even before it is answered, or
// only ask whether we are still there. The engine replies with all that it could
// offer itself, or repeats its first answer. An answer names one codec out of the
// offer, with the number that it has there (RFC 3264, section 6.1).
void agree(Session& s, std::string_view request, std::string before) {
    auto [dialog, sequence, sound, leg] = inside(*s.voice);
    const auto body = imsd::sip::Body(request);
    const bool changes = body.contains("m=audio");
    if (changes && !usable(leg)) {
        sound = std::move(before);
        s.pending = {{Kind::SendResponse,
                      imsd::msg::BuildResponse(s.ctx, request, 488, "Not Acceptable Here", "")}};
        return;
    }
    std::optional<std::string> sdp;
    // An INVITE without a description asks for ours. An UPDATE does not.
    if (usable(leg) && (changes || request.starts_with("INVITE "))) {
        sdp = imsd::sdp::BuildAnswer({
            .local = s.ctx.local, .rtpPort = s.mediaPort,
            .sessionId = s.random.UInt(1000000, 9999999), .payloadType = leg.payloadType,
            .octetAlign = leg.octetAlign, .codec = leg.codec, .dtmfPt = leg.dtmfPt});
        // On hold, only one side speaks, or nobody.
        constexpr std::string_view both = "a=sendrecv";
        for (auto [theirs, ours] : {std::pair{"a=sendonly", "a=recvonly"},
                                    std::pair{"a=recvonly", "a=sendonly"},
                                    std::pair{"a=inactive", "a=inactive"}})
            if (body.contains(theirs)) sdp->replace(sdp->find(both), both.size(), ours);
    }
    std::vector<std::string> extra;
    if (auto timer = imsd::sip::Header(request, "Session-Expires"))
        extra = {std::format("Session-Expires: {}{}", *timer,
                             timer->contains("refresher=") ? "" : ";refresher=uac"),
                 "Require: timer"};
    s.pending = {{Kind::SendResponse, imsd::msg::BuildResponse200(s.ctx, request, sdp, extra)}};
    if (!changes) return;
    s.agreed = tag(imsd::sip::Header(request, "From").value_or(""));
    hear(s);
}

void receive(Session &s, std::string_view raw) {
    auto header = [&](std::string_view name) {return imsd::sip::Header(raw, name).value_or("");};
    auto id = header("Call-ID");
    auto status = imsd::sip::Status(raw);
    if (id.empty() || header("CSeq").empty()) return;
    if (status) {
        if (s.voice && id == s.voice->CallId() && header("CSeq").ends_with("INVITE")) {
            // It may repeat what was said before an UPDATE changed the sound.
            if (!s.agreed.empty() && tag(header("To")) == s.agreed)
                raw = raw.substr(0, raw.find("\r\n\r\n") + 4);
            s.pending = s.voice->OnInviteResponse(raw);
            if (s.voice->State() == imsd::engine::CallState::Ringing &&
                imsd::sip::Body(raw).contains("m=audio")) hear(s);
        }
        return;
    }
    auto method = raw.substr(0, raw.find(' '));
    if (s.voice && id == s.voice->CallId()) {
        const bool ringing = s.voice->State() == imsd::engine::CallState::Incoming;
        auto before = inside(*s.voice).sound;
        s.pending = s.voice->OnRequest(raw);
        if (!ringing && (method == "UPDATE" || method == "INVITE"))
            agree(s, raw, std::move(before));
        return;
    }
    if (method == "ACK") return;
    auto answer = [&](int code, std::string_view phrase) {
        s.pending.push_back({Kind::SendResponse,
            imsd::msg::BuildResponse(s.ctx, raw, code, phrase, s.random.Token(12))});
    };
    if (method == "INVITE") {
        if (s.voice || s.userCall) { answer(486, "Busy Here"); return; }
        if (header("To").find(";tag=") != std::string_view::npos) {
            answer(481, "Call/Transaction Does Not Exist"); return;
        }
        s.voice.emplace(s.ctx, s.random, "d211", imsd::engine::IncomingInvite{raw}, s.mediaPort);
        s.pending = s.voice->OnInvite();
        if (!s.voice->Terminated()) {
            s.userCall = true;
            s.pending.push_back({Kind::State, {}, "incoming"});
        }
        return;
    }
    if (method == "NOTIFY" || method == "OPTIONS") {
        s.pending.push_back({Kind::SendResponse, imsd::msg::BuildResponse200(s.ctx, raw)});
    } else if (method == "MESSAGE") {
        // SMS is owned by the modem. Never acknowledge unhandled content.
        answer(480, "Temporarily Unavailable");
    } else if (method == "CANCEL" || method == "BYE") {
        answer(481, "Call/Transaction Does Not Exist");
    } else {
        answer(501, "Not Implemented");
    }
}

std::string packed(const Session& s, const Action& a) {
    switch (a.type) {
        case Kind::SendClient: return "S" + a.text;
        case Kind::SendResponse: return "R" + a.text;
        case Kind::State: return "E" + a.state;
        case Kind::Deleted: return "D";
        case Kind::SetDeadline: return "T" + std::to_string(int(a.seconds));
        case Kind::StartMedia: {
            const auto &m = a.media;
            if (!m.Valid()) return "X";
            // Before the answer there is something to listen to, nothing more.
            const bool answered = s.voice->State() == imsd::engine::CallState::Active;
            return std::format("{}{} {} {} {} {} {} {}", answered ? 'M' : 'L', m.remoteIp, m.remotePort,
                               m.codec, m.payloadType, int(m.octetAlign), m.dtmfPt.value_or(-1),
                               m.dtmfRxPt.value_or(-1));
        }
        case Kind::StopMedia: return "F";
        case Kind::SendDtmf: return "K" + a.text;
        case Kind::Log: return "-";  // potentially private imsd diagnostics
    }
    return "-";
}
}

API int d211_profile(Session* s, const char* aor, const char* ppi, const char* route,
                     int port) noexcept {
    try {
        if (!s || !s->selected || s->cseq != 2 || s->mediaPort || !aor || !ppi || !route ||
            !*aor || !*route || !clean(aor,512) || !clean(ppi,80) || !clean(route,4096) ||
            port < 1024 || port > 65534 || (port & 1)) return -1;
        s->ctx.aor = aor;
        s->ctx.ppi = ppi;
        s->ctx.route = route;
        if (s->ctx.aor == s->ctx.id.impu) return -1;
        s->mediaPort = port;
        return 0;
    } catch (...) { return -1; }
}

API int d211_step(Session* s, int op, const char* arg, size_t n) noexcept {
    try {
        if (!s || !s->mediaPort || !arg || n > 65507) return -1;
        s->pending.clear();
        std::string_view t(arg, n);
        switch (op) {
            case 1: {  // Only explicit subscriber calls in international format.
                if (s->voice || s->userCall || t.size() < 8 || t.size() > 16 ||
                    !t.starts_with('+') || t[1] == '0' ||
                    t.substr(1).find_first_not_of("0123456789") != std::string_view::npos) return -1;
                s->userCall = true;
                s->target = imsd::msg::RuriFor(t, s->ctx.id.domain);
                s->voice.emplace(s->ctx, s->random, "d211", std::string(t), s->mediaPort, false, false);
                s->pending = s->voice->Start();
                break;
            }
            case 2: receive(*s, t); break;
            case 3: if (!s->voice) return -1; s->pending = s->voice->OnAccept(); break;
            case 4: if (!s->voice) return -1; s->pending = s->voice->OnHangup(); break;
            case 5: if (!s->voice) return -1; s->pending = s->voice->OnDeadline(); break;
            case 6: if (!s->voice) return -1; s->pending = s->voice->OnDtmf(t); break;
            case 7: if (!s->voice) return -1; s->pending = s->voice->OnMediaExit(1); break;
            case 8: s->pending.push_back({Kind::SendClient,
                         imsd::msg::BuildSubscribeReg(s->ctx, s->random.Token(26),
                                                     s->random.Token(12), s->random.Token(18))});
                    break;
            case 9: // seconds until the call would end
                if (t.empty() || t.size() > 6 ||
                    t.find_first_not_of("0123456789") != std::string_view::npos) return -1;
                if (s->voice && s->voice->State() == imsd::engine::CallState::Active)
                    s->pending.push_back({Kind::SendClient, refresh(*s, t)});
                break;
            default: return -1;
        }
        for (auto &a : s->pending) {
            if (a.type == Kind::SendClient && a.text.starts_with("INVITE ")) {
                if (s->target.empty() || !a.text.starts_with("INVITE " + s->target + " SIP/2.0\r\n"))
                    return -1; // never retarget or originate emergency fallback
                a.text = offer(a.text);
            }
            if (a.type == Kind::Log) a.text.clear();
        }
        return static_cast<int>(s->pending.size());
    } catch (...) { return -1; }
}

API int d211_action(Session* s, int index, char* buf, size_t size) noexcept {
    try {
        if (!s) return -1;
        if (index == -1 && s->voice) return writeOut("N" + s->voice->Number(), buf, size);
        if (index < 0 || static_cast<size_t>(index) >= s->pending.size()) return -1;
        return writeOut(packed(*s, s->pending[index]), buf, size);
    } catch (...) { return -1; }
}

API int d211_clear_call(Session* s) noexcept {
    if (!s || !s->voice || !s->voice->Terminated()) return -1;
    s->pending.clear();
    s->voice.reset();
    s->target.clear();
    s->agreed.clear();
    s->userCall = false;
    return 0;
}
