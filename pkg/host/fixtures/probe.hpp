#pragma once
#include <X11/Xlib.h>
#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <poll.h>
#include <string>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

namespace probe {
inline bool fault(const char *name) {
    auto *value = getenv("BMZ_PROBE_FAULT");
    return value && !strcmp(name, value);
}
// A factory/init witness alone would miss an unsafe dlopen followed by a
// digest rejection. Observe the very first execution of module code.
__attribute__((constructor)) static void loaded() {
    if (auto *path = getenv("BMZ_PROBE_LOADED")) {
        FILE *out = fopen(path, "a");
        if (!out) abort();
        fputs("loaded\n", out);
        fclose(out);
    }
}
inline void started() {
    // A noisy plugin must not corrupt controller JSON or its diagnostics.
    puts("Probe initialized"); fflush(stdout);
    if (fault("crash")) abort();
    if (fault("timeout")) {
        // A plugin helper can retain descriptors even after its parent dies.
        // Keep a witness open so the test can detect a leaked process group.
        if (auto *path = getenv("BMZ_PROBE_WITNESS"); path && !fork()) {
            alarm(20);
            sockaddr_un address{};
            address.sun_family = AF_UNIX;
            if (strlen(path) >= sizeof address.sun_path) _exit(1);
            strcpy(address.sun_path, path);
            int fd = socket(AF_UNIX, SOCK_STREAM, 0);
            if (fd < 0 || connect(fd, reinterpret_cast<sockaddr *>(&address), sizeof address)) _exit(1);
        }
        for (;;) pause();
    }
}
struct Settings {
    double gain = .5, mode = 0;
    bool valid(bool binary = true) const {
        return gain >= 0 && gain <= 1 && (binary ? mode == 0 || mode == 1 : mode >= 0 && mode <= 1);
    }
};
// Opt-in consumer-side witness. Record the actual ABI payload at the sample
// where the plugin applies it, not a copy of the host's scheduled events.
struct Trace {
    const char *path = getenv("BMZ_PROBE_EVENTS");
    FILE *out = nullptr;
    long long frame = 0;
    unsigned frames = 0;
    ~Trace() { if (out) fclose(out); }
    void begin(long long start, unsigned count) { frame = start; frames = count; }
    void event(unsigned offset, const char *kind, int channel, int key, int note, double value, double detail = 0) {
        if (!path || !frames) return;
        if (!out) {
            // A directory keeps each isolated consumer's stream in ABI order
            // without imposing any order on events from different workers.
            struct stat info{};
            if (!stat(path, &info) && S_ISDIR(info.st_mode)) {
                auto file = std::string(path) + "/" + std::to_string(getpid()) + ".events";
                out = fopen(file.c_str(), "a");
            } else out = fopen(path, "a");
            if (!out) abort();
            setvbuf(out, nullptr, _IOLBF, 0);
        }
        if (offset >= frames || fprintf(out, "%lld %u %u %s %d %d %d %.17g %.17g\n",
            frame, frames, offset, kind, channel, key, note, value, detail) < 0) abort();
    }
};
struct Voice {
    bool instrument;
    Trace trace;
    const char *gate = getenv("BMZ_PROBE_RENDEZVOUS");
    const char *witness = getenv("BMZ_PROBE_FIRST_SAMPLE");
    Settings settings;
    double rate = 48000, phase = 0, velocity = 0, tuning = 0, bend = 0, pressure = 1, volume = 1, mod = 1;
    int key = 0, id = -1;
    bool offline = false;
    // The changing-latency modes delay actual samples, unlike the metadata-
    // only "latency" probe. Both formats exercise the same processor.
    unsigned latency = 0, blocks = 0, cursor = 0;
    float history[2][39]{};
    explicit Voice(bool instrument) : instrument(instrument) {
        if (!instrument && fault("settle")) latency = 39;
    }
    // Wait in the first playing callback, or during setup when testing
    // failed starts. Only one rendezvous per isolated instance.
    bool rendezvous(char format, bool playing) {
        if (!gate || (!playing && !getenv("BMZ_PROBE_STARTUP"))) return true;
        sockaddr_un address{};
        address.sun_family = AF_UNIX;
        if (strlen(gate) >= sizeof address.sun_path) return false;
        strcpy(address.sun_path, gate);
        gate = nullptr;
        int fd = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK, 0);
        if (fd < 0) return false;
        char tag[] = {format, instrument ? 's' : 'e'}, reply = 0;
        pollfd wait{fd, POLLIN, 0};
        bool ok = !connect(fd, reinterpret_cast<sockaddr *>(&address), sizeof address) &&
                  send(fd, tag, sizeof tag, MSG_NOSIGNAL) == 2 &&
                  poll(&wait, 1, 2000) > 0 && recv(fd, &reply, 1, 0) == 1;
        close(fd);
        if (ok && reply == 'x') _exit(1);
        return ok && reply == 'r';
    }
    void reset() {
        velocity = phase = tuning = bend = 0; pressure = volume = mod = 1;
        cursor = 0;
        memset(history, 0, sizeof history);
    }
    float delayed(int ch, float sample) {
        if (!latency) return sample;
        float out = history[ch][cursor];
        history[ch][cursor] = sample;
        if (ch && ++cursor == latency) cursor = 0;
        return out;
    }
    bool timing(bool playing) {
        auto next = latency;
        if (fault("settle") && !playing) {
            // The first probe can finish before the DSP chooses its delay.
            if (++blocks >= 2) next = instrument ? 3 : offline ? 6 : 5;
            // A frame of leftover internal audio must not reach the song.
            history[0][0] = 1.f;
        }
        if (fault("unsettled")) next = latency ? 0 : 1;
        if (!instrument && fault("live-change") && playing) {
            if (++blocks == 4) next = 39;
            if (blocks == 14) next = 5;
        }
        if (next == latency) return false;
        latency = next;
        cursor = 0;
        return true;
    }
    void transport(bool first, int num, int den, int bar, double beat, double start) {
        if (first) trace.event(0, "origin", -1, -1, -1, settings.mode, settings.gain);
        trace.event(0, instrument ? "synth" : "effect", num, den, bar, beat, start);
    }
    void note(bool down, int pitch, int note_id, double v) {
        if (down) {
            key = pitch; id = note_id; velocity = v;
            tuning = phase = 0; pressure = volume = 1;
        } else if (key == pitch && (note_id < 0 || id == note_id)) velocity = 0;
    }
    void parameter(unsigned id, double value) {
        if (id == 7) settings.gain = value;
        if (id == 8) settings.mode = value;
        if (id == 9) mod = value;
        if (id == 10) bend = (value * 16383 - 8192) / 4096;
    }
    double value(unsigned id) const {
        if (id == 7) return settings.gain;
        if (id == 8) return settings.mode;
        if (id == 9) return mod;
        return (8192 + 4096 * bend) / 16383;
    }
    float sample() {
        phase += std::exp2((key + tuning + bend - 69) / 12.) * 440. / rate;
        phase -= std::floor(phase);
        double wave = (1 - settings.mode) * std::sin(phase * 6.283185307179586) + settings.mode * (2 * phase - 1);
        float x = wave * velocity * settings.gain * pressure * volume * mod;
        // One actual nonzero output per performance, not editor metadata
        // or stationary setup blocks. Only the private window test opts in.
        if (witness && x != 0) {
            FILE *out = fopen(witness, "a");
            if (!out) abort();
            fprintf(out, "%d %.17g %.9g\n", getpid(), settings.gain, x);
            fclose(out);
            witness = nullptr;
        }
        return x;
    }
    float effect(float main, float side) const {
        return (1 - 2 * settings.mode) * main * settings.gain + side * .25;
    }
};
struct Editor {
    Display *display = nullptr;
    Window child = 0;
    ~Editor() { close(); }
    bool open(unsigned long parent) {
        display = XOpenDisplay(nullptr);
        if (!display) return false;
        child = XCreateSimpleWindow(display, parent, 0, 0, 300, 80, 0, 0, 0x294765);
        XSelectInput(display, child, ButtonPressMask | ExposureMask);
        XMapWindow(display, child);
        XSync(display, False);
        return true;
    }
    bool poll(double &gain) {
        bool changed = false;
        while (display && XPending(display)) {
            XEvent e;
            XNextEvent(display, &e);
            if (e.type == ButtonPress) { gain = std::clamp(e.xbutton.x / 300., 0., 1.); changed = true; }
            if (e.type == Expose || changed) {
                GC gc = DefaultGC(display, DefaultScreen(display));
                XSetForeground(display, gc, 0xffffff);
                constexpr char label[] = "Probe gain - click to change";
                XDrawString(display, child, gc, 15, 40, label, sizeof(label) - 1);
                XFlush(display);
            }
        }
        return changed;
    }
    void close() {
        if (display) { XDestroyWindow(display, child); XCloseDisplay(display); }
        child = 0; display = nullptr;
    }
};
} // namespace probe
