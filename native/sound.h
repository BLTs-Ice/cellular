// SPDX-License-Identifier: GPL-3.0-only
#pragma once
#include "streams.h"
#include <span>

// One worker per answered IMS call. The same worker and mode survive a
// Wi-Fi -> LTE transfer. ID 256 is reserved for IMS in d211ims/control.py.
class Sound {
    Voice::Mode mode;
    Voice::Streams streams;
    bool captured = false;
public:
    explicit Sound(int hz) : streams(hz, 256, mode, "Phone IMS") {}
    Sound(const Sound&) = delete;

    bool start() { return streams.start(); }
    bool muted() const { return mode.muted; }
    unsigned long long played() const { return streams.played; }
    bool service() {
        if (!streams.service() || !streams.write()) return false;
        if (played() && captured) streams.controlsReady();
        return true;
    }
    void feed(std::span<const int16_t> audio) {
        for (auto x:audio) streams.path.listen(x);
    }
    bool capture(std::span<int16_t> audio) {
        auto& speech=streams.path.speech;
        auto& primed=streams.path.primed;
        if (!muted() && speech.size()>=audio.size()*2) primed=true;
        if (!muted() && primed && speech.size()>=audio.size()) {
            if (speech.size()>audio.size()*4) speech.consume(speech.size()-audio.size()*3);
            for (auto &x:audio) x=speech.pop();
            captured=true;
            return true;
        }
        std::fill(audio.begin(),audio.end(),0);
        return false;
    }
};
