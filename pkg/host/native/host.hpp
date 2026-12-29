#pragma once
#include "wire.h"
#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstring>
#include <memory>
#include <poll.h>
#include <stdexcept>
#include <string>
#include <unordered_map>
#include <vector>

using Bytes = std::vector<uint8_t>;
using Events = std::vector<EventData>;
using Millis = std::chrono::milliseconds;
using Steady = std::chrono::steady_clock;
inline void require(bool ok, const char *reason) {
    if (!ok) throw std::runtime_error(reason);
}
inline double unit(double x) { return std::clamp(x, 0., 1.); }

struct Descriptor {
    std::string id, name, vendor, version, format;
    bool instrument = false;
    std::string json() const;
};
struct Param {
    uint32_t id;
    std::string name, module;
    double min, max, initial, value;
    bool stepped, writable, automatable, per_voice;
    void *cookie = nullptr;
    // VST3 interval count for score automation. Native values remain normalized.
    uint32_t normalized_steps = 0;
    double clamp(double x) const { return std::clamp(x, min, max); }
};
struct Bus {
    std::string name;
    bool main;
    std::vector<float> data;
    std::vector<float *> channel;
    Bus(std::string name, bool main, int channels);
};
struct WindowHost {
    void *display = nullptr;
    unsigned long window = 0, wm_delete = 0;
    bool owned = false;
    ~WindowHost();
    void open(uint64_t parent, const std::string &name, unsigned w, unsigned h);
    void close();
    bool dismiss();
    bool resize(unsigned w, unsigned h);
};

struct Plugin {
    Descriptor desc;
    std::vector<Bus> inputs, outputs;
    std::vector<Param> params;
    std::unordered_map<uint32_t, size_t> indices;
    WindowHost window;
    double rate = 48000;
    bool offline = false, editor = false, visible = false, active = false;
    bool probe_editor = true;
    bool note_input = false, midi = false, wheel = false, note_expression = false;
    std::atomic<bool> dirty{false}, restart_requested{false};
    std::atomic<bool> preview_pending{false};
    void edited() { dirty = true; preview_pending = true; }
    uint32_t latency = 0, tail = 0;
    uint64_t lost = 0, restarts = 0;
    virtual ~Plugin() = default;
    virtual std::vector<Descriptor> scan() = 0;
    virtual void create() = 0;
    virtual void activate() = 0;
    virtual void stop() = 0;
    virtual void load(const Bytes &) = 0;
    virtual Bytes capture() = 0;
    virtual void set(Param &, double) = 0;
    virtual void refresh() = 0;
    virtual void process(const ClockData &, const Events &, int) = 0;
    virtual void show(uint64_t) = 0;
    virtual void hide() = 0;
    virtual void idle() = 0;
    virtual void update_timing() = 0;
    virtual void reset_audio() = 0;
    void run(const ClockData &, const Events &, std::vector<float> &, const std::vector<float> &);
    void restart();
    void index();
    Param *find(uint64_t id);
    Param &resolve(const std::string &key);
    std::string info() const;
};
std::unique_ptr<Plugin> clap_plugin(void *handle, const std::string &path);
std::unique_ptr<Plugin> vst_plugin(void *handle);
