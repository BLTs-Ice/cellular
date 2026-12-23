// SPDX-License-Identifier: GPL-3.0-only
// Audio for one circuit-switched call. The modem carries speech on its own
// PCM link; this worker joins that link to the phone's microphone and
// speakers for as long as the service keeps its standard input open.
// With --ring it plays a ringing tone for that long instead.
// It sees no SIM, modem control channel, network or phone number.
#include "streams.h"

#include <alsa/asoundlib.h>
#include <poll.h>
#include <pulse/simple.h>
#include <sys/prctl.h>
#include <systemd/sd-bus.h>
#include <unistd.h>

#include <algorithm>
#include <charconv>
#include <cmath>
#include <cstdint>
#include <ctime>
#include <memory>
#include <string>
#include <string_view>

namespace {
// ALSA sets the DMA buffer geometry. The modem clocks the link.
constexpr int nominal = 16000;
constexpr int period = nominal / 50;

int64_t now() {
    timespec t{};
    clock_gettime(CLOCK_MONOTONIC, &t);
    return int64_t(t.tv_sec) * 1000 + t.tv_nsec / 1000000;
}

// The kernel calls the modem's link "Baseband". It belongs to the phone's sound
// card, and the name of the card and the place of the link differ by phone.
std::string modemLink() {
    snd_pcm_info_t *info;
    snd_pcm_info_alloca(&info);
    std::string found;
    for (int card = -1; found.empty() && snd_card_next(&card) >= 0 && card >= 0;) {
        const auto name = "hw:" + std::to_string(card);
        snd_ctl_t *control;
        if (snd_ctl_open(&control, name.c_str(), SND_CTL_NONBLOCK) < 0)
            continue;
        for (int device = -1; found.empty() && snd_ctl_pcm_next_device(control, &device) >= 0 &&
                              device >= 0;) {
            snd_pcm_info_set_device(info, device);
            snd_pcm_info_set_stream(info, SND_PCM_STREAM_CAPTURE);
            if (snd_ctl_pcm_info(control, info) >= 0 &&
                std::string_view(snd_pcm_info_get_id(info)).starts_with("Baseband"))
                found = name + "," + std::to_string(device);
        }
        snd_ctl_close(control);
    }
    return found;
}

struct Pcm {
    snd_pcm_t *pcm = nullptr;
    snd_pcm_sframes_t capacity = 0;
    ~Pcm() {
        if (pcm) {
            snd_pcm_drop(pcm);
            snd_pcm_close(pcm);
        }
    }
    bool open(snd_pcm_stream_t direction) {
        const auto link = modemLink();
        int rc = link.empty() ? -ENODEV
                              : snd_pcm_open(&pcm, link.c_str(), direction, SND_PCM_NONBLOCK);
        if (rc >= 0)
            rc = snd_pcm_set_params(pcm, SND_PCM_FORMAT_S16_LE, SND_PCM_ACCESS_RW_INTERLEAVED,
                                    2, nominal, 0, 80000);
        if (rc >= 0 && direction == SND_PCM_STREAM_CAPTURE)
            rc = snd_pcm_start(pcm);
        if (rc >= 0 && direction == SND_PCM_STREAM_PLAYBACK) {
            capacity = snd_pcm_avail(pcm);
            if (capacity <= 0)
                rc = -EIO;
        }
        return rc >= 0;
    }
};

// One attempt at the call's audio. A failed attempt is dropped whole, so the
// next one starts from empty buffers and measures the modem clock again.
class Audio {
    Pcm rx, tx;
    std::unique_ptr<Voice::Streams> sound;
    int call;
    Voice::Mode &mode;
    int64_t start = now(), lastRx = 0, lastTx = 0, lastMic = 0, lastEar = 0;
    uint64_t received = 0, sent = 0;
    Voice::Clock clock;
    bool announced = false;

    bool ready() const {
        return sound && sound->canPlay() && sound->played && sent > uint64_t(tx.capacity) &&
               (mode.muted || (sound->received && sound->path.primed));
    }

    bool downlink(int64_t at) {
        int16_t raw[period * 2];
        for (int i = 0; i < 5; ++i) {
            const auto n = snd_pcm_readi(rx.pcm, raw, period);
            if (!n || n == -EAGAIN)
                break;
            if (n < 0)
                return false;
            lastRx = at;
            received += n;
            if (sound && sound->canPlay())
                for (int j = 0; j < n; ++j)
                    sound->path.listen(raw[j * 2]);
        }
        if (!sound)
            return true;
        const auto before = sound->played;
        if (!sound->write())
            return false;
        if (sound->played != before)
            lastEar = at;
        return true;
    }

    bool uplink(int64_t at) {
        auto space = snd_pcm_avail(tx.pcm);
        if (space < 0)
            return false;
        // Let the transmitter run with about two periods of headroom after
        // its initial fill. Missing samples are always silence.
        if (snd_pcm_state(tx.pcm) == SND_PCM_STATE_RUNNING)
            space -= std::max<snd_pcm_sframes_t>(0, tx.capacity - 2 * period);
        auto &speech = sound->path.speech;
        auto &primed = sound->path.primed;
        if (!mode.muted && speech.size() >= 3 * period)
            primed = true;
        while (space > 0) {
            const int n = std::min<snd_pcm_sframes_t>(space, period);
            int16_t samples[period * 2];
            for (int i = 0; i < n; ++i)
                Voice::modemFrame(&samples[2 * i], (!mode.muted && primed) ? speech.peek(i) : 0);
            const auto written = snd_pcm_writei(tx.pcm, samples, n);
            if (written == -EAGAIN || !written)
                break;
            if (written < 0)
                return false;
            if (primed)
                speech.consume(written);
            sent += written;
            space -= written;
            lastTx = at;
        }
        return true;
    }

public:
    Audio(int id, Voice::Mode &state) : call(id), mode(state) {}

    bool advance() {
        const auto at = now() - start;
        if (!rx.pcm && !rx.open(SND_PCM_STREAM_CAPTURE))
            return false;
        if (sound) {
            const auto before = sound->received;
            if (!sound->service())
                return false;
            if (sound->received != before || mode.muted)
                lastMic = at;
        }
        if (!downlink(at))
            return false;
        // The modem starts its clock when the call connects.
        if (at - lastRx > (received ? 350 : 2500))
            return false;
        if (!tx.pcm) {
            const int measured = clock.observe(at, received);
            if (!measured)
                return true;
            if (measured < 0)
                return false;
            sound = std::make_unique<Voice::Streams>(measured, call, mode, "Phone");
            if (!tx.open(SND_PCM_STREAM_PLAYBACK) || !sound->start())
                return false;
            lastEar = lastMic = at;
        }
        if (!uplink(at))
            return false;
        if (at - lastTx > 350 || at - lastMic > 2000 || at - lastEar > 2000 ||
            (!announced && !ready() && at > 4000))
            return false;
        if (!announced && ready()) {
            sound->controlsReady();
            announced = true;
        }
        return true;
    }
};

// Phone used to ship this bridge itself. Where that helper still runs it owns
// the modem's PCM link, and a second bridge would only fight it for the link.
bool otherBridge() {
    sd_bus *bus = nullptr;
    int owned = 0;
    if (sd_bus_open_user(&bus) >= 0) {
        sd_bus_message *reply = nullptr;
        if (sd_bus_call_method(bus, "org.freedesktop.DBus", "/org/freedesktop/DBus",
                               "org.freedesktop.DBus", "NameHasOwner", nullptr, &reply, "s",
                               "org.omarchy.PhoneVoice") >= 0)
            sd_bus_message_read(reply, "b", &owned);
        sd_bus_message_unref(reply);
    }
    sd_bus_flush_close_unref(bus);
    return owned;
}

// True while the service still wants audio: it closes our input to end it.
bool wanted(int ms) {
    pollfd input{0, POLLIN, 0};
    if (poll(&input, 1, ms) <= 0)
        return true;
    char byte;
    return read(0, &byte, 1) > 0;
}

// The ringing tone that a caller hears: 425 Hz, one second on and four seconds
// off (3GPP TS 22.001, table 1).
int ring() {
    constexpr int rate = 48000, step = rate / 50;
    const pa_sample_spec spec{PA_SAMPLE_S16NE, rate, 1};
    const uint32_t any = -1, size = step * sizeof(int16_t);
    // A short buffer: the tone has to end with the answer.
    const pa_buffer_attr buffer{any, 3 * size, any, any, any};
    auto *out = pa_simple_new(nullptr, "Phone", PA_STREAM_PLAYBACK, nullptr, "Ringing tone",
                              &spec, nullptr, &buffer, nullptr);
    if (!out)
        return 4;
    bool playing = true;
    for (int at = 0; playing && wanted(0); at = (at + step) % (5 * rate)) {
        int16_t samples[step];
        for (int i = 0; i < step; ++i) {
            const int edge = std::min(at + i, rate - at - i); // to where it is silent
            const double level = std::clamp(edge / (rate * .01), 0., 1.);
            samples[i] = int16_t(4000 * level * std::sin(2 * M_PI * 425 * (at + i) / rate));
        }
        playing = pa_simple_write(out, samples, size, nullptr) >= 0;
    }
    pa_simple_free(out);
    return playing ? 0 : 4;
}
} // namespace

int main(int argc, char **argv) {
    const bool rings = argc == 2 && std::string_view(argv[1]) == "--ring";
    int call = -1;
    if (argc == 3 && std::string_view(argv[1]) == "--call") {
        const std::string_view id(argv[2]);
        auto [end, error] = std::from_chars(id.data(), id.data() + id.size(), call);
        if (error != std::errc{} || end != id.data() + id.size())
            call = -1;
    }
    if (!rings && (call < 0 || call > 255))
        return 2;
    if (prctl(PR_SET_DUMPABLE, 0) || prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) || !geteuid())
        return 3;
    if (rings)
        return ring();
    if (otherBridge())
        return 0;
    // A mute outlives a retry. The call's end resets it with this process.
    Voice::Mode mode;
    std::unique_ptr<Audio> audio;
    for (int retries = 0; wanted(5);) {
        if (!audio)
            audio = std::make_unique<Audio>(call, mode);
        if (audio->advance())
            continue;
        // Allow a transient device or sound server failure to clear.
        audio.reset();
        if (++retries > 2)
            return 4;
        if (!wanted(500))
            break;
    }
    return 0;
}
