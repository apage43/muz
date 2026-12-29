#include "host.hpp"
#ifdef BMZ_HOST_X11
#include <X11/Xlib.h>
#endif
#include <charconv>
#include <csignal>
#include <dlfcn.h>
#include <fcntl.h>
#include <filesystem>
#include <iomanip>
#include <sstream>
#include <sys/prctl.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

namespace fs = std::filesystem;
using std::string;

static string quote(const string &s) {
    string result = "\"";
    for (unsigned char c : s) {
        if (c < 32) {
            char hex[7];
            snprintf(hex, sizeof hex, "\\u%04x", c);
            result += hex;
        } else {
            if (c == '\\' || c == '"') result += '\\';
            result += c;
        }
    }
    return result + '"';
}
string Descriptor::json() const {
    return "{\"id\":" + quote(id) + ",\"name\":" + quote(name) + ",\"vendor\":" + quote(vendor) +
           ",\"version\":" + quote(version) + ",\"format\":" + quote(format) +
           ",\"instrument\":" + (instrument ? "true}" : "false}");
}
string Plugin::info() const {
    string header = desc.json();
    header.pop_back();
    std::ostringstream out;
    out << header << std::boolalpha << std::setprecision(17)
        << ",\"inputs\":" << inputs.size() << ",\"outputs\":" << outputs.size()
        << ",\"sidechains\":" << std::count_if(inputs.begin(), inputs.end(), [](auto &b) { return !b.main; })
        << ",\"latency\":" << latency << ",\"tail\":" << tail << ",\"offline\":" << offline
        << ",\"note_input\":" << note_input << ",\"note_expression\":" << note_expression
        << ",\"midi\":" << midi << ",\"wheel\":" << wheel << ",\"editor\":" << editor << ",\"ports\":[";
    bool comma = false;
    for (auto buses : {&inputs, &outputs}) for (auto &b : *buses) {
        if (comma) out << ',';
        comma = true;
        out << "{\"name\":" << quote(b.name) << ",\"input\":" << (buses == &inputs)
            << ",\"main\":" << b.main << ",\"channels\":" << b.channel.size() << '}';
    }
    out << "],\"params\":[";
    comma = false;
    for (auto &p : params) {
        require(std::isfinite(p.min) && std::isfinite(p.max) && p.min <= p.max &&
                std::isfinite(p.initial) && std::isfinite(p.value), "Invalid parameter metadata");
        if (comma) out << ',';
        comma = true;
        out << "{\"id\":" << p.id << ",\"name\":" << quote(p.name) << ",\"module\":" << quote(p.module)
            << ",\"min\":" << p.min << ",\"max\":" << p.max << ",\"default\":" << p.initial
            << ",\"value\":" << p.value << ",\"is_stepped\":" << p.stepped
            << ",\"writable\":" << p.writable << ",\"automatable\":" << p.automatable
            << ",\"per_voice\":" << p.per_voice;
        if (p.normalized_steps) out << ",\"normalized_steps\":" << p.normalized_steps;
        out << '}';
        require(out.tellp() <= MAX_TEXT, "Plugin metadata too large");
    }
    out << "]}";
    return out.str();
}
void Plugin::index() {
    indices.clear();
    for (size_t i = 0; i < params.size(); ++i)
        require(indices.emplace(params[i].id, i).second, "Duplicate plugin parameter id");
}
Param *Plugin::find(uint64_t id) {
    if (id > UINT32_MAX) return nullptr;
    auto it = indices.find(id);
    return it == indices.end() ? nullptr : &params[it->second];
}
static string normalized(const string &s) {
    string r;
    for (unsigned char c : s) if (isalnum(c)) r += tolower(c);
    return r;
}
Param &Plugin::resolve(const string &key) {
    auto number = [&](size_t skip) -> uint64_t {
        uint32_t id;
        auto end = key.data() + key.size();
        auto r = std::from_chars(key.data() + skip, end, id);
        if (r.ec == std::errc{} && r.ptr == end) return id;
        return UINT64_MAX;
    };
    auto unique = [&](bool exact) {
        Param *found = nullptr;
        auto label = exact ? key : normalized(key);
        if (!label.empty()) for (auto &p : params) if ((exact ? p.name : normalized(p.name)) == label) {
            require(!found, "Ambiguous plugin parameter name");
            found = &p;
        }
        return found;
    };
    if (key[0] == 'p') if (auto *p = find(number(1))) return *p;
    if (auto *p = unique(true)) return *p;
    if (auto *p = find(number(0))) return *p;
    if (key[0] == '#' && number(1) < params.size()) return params[number(1)];
    if (auto *p = unique(false)) return *p;
    throw std::runtime_error("Unknown plugin parameter");
}

Bus::Bus(string label, bool primary, int channels) : name(std::move(label)), main(primary) {
    require(channels > 0 && channels <= 64, "Unsupported plugin channel count");
    data.resize(MAX_FRAMES * channels);
    for (int i = 0; i < channels; ++i) channel.push_back(data.data() + MAX_FRAMES * i);
}
void Plugin::restart() {
    stop();
    restart_requested = false;
    activate();
    ++restarts;
}
void Plugin::run(const ClockData &clock, const Events &events, std::vector<float> &pcm,
                 const std::vector<float> &side) {
    int frames = pcm.size() / 2;
    require(frames && clock.bpm > 0 && std::isfinite(clock.bpm) && std::isfinite(clock.beat) &&
            std::isfinite(clock.bar_start) && clock.numerator && clock.numerator < 65536 &&
            clock.denominator && clock.denominator < 65536, "Invalid plugin transport");
    uint64_t previous = 0;
    for (const auto &e : events) {
        require(e.offset >= previous && e.offset < pcm.size() / 2 && e.channel < 16 && e.key < 128 &&
                e.note >= -1 && e.note <= INT32_MAX && std::isfinite(e.value), "Invalid plugin event");
        previous = e.offset;
    }
    if (restart_requested) restart();
    if (!active) activate();
    bool used_side = false;
    for (auto &b : inputs) {
        const auto &src = b.main ? pcm : side;
        bool silent = src.empty() || (!b.main && used_side);
        if (!b.main) used_side = true;
        for (size_t c = 0; c < b.channel.size(); ++c) {
            auto *dst = b.channel[c];
            if (silent || c > 1) std::fill_n(dst, frames, 0.f);
            else for (int i = 0; i < frames; ++i)
                dst[i] = b.channel.size() == 1 ? (src[i * 2] + src[i * 2 + 1]) * .5f : src[i * 2 + c];
        }
    }
    if (!side.empty() && !used_side) ++lost;
    Bus *main = nullptr;
    for (auto &b : outputs) {
        if (!main && b.main) main = &b;
        for (auto *c : b.channel) std::fill_n(c, frames, 0.f);
    }
    require(main, "Plugin has no main audio output");
    process(clock, events, frames);
    for (int i = 0; i < frames; ++i) for (int c = 0; c < 2; ++c) {
        float x = main->channel[main->channel.size() == 1 ? 0 : c][i];
        require(std::isfinite(x), "Plugin emitted non-finite audio");
        pcm[i * 2 + c] = x;
    }
}

// Activation can still describe the factory patch. Let the configured DSP
// choose its oversampling and service deferred callbacks before the graph
// allocates any delays. No score events, audio or transport time are consumed.
static void settle(Plugin &p, ClockData clock, std::vector<float> &pcm) {
    clock.playing = 0;
    unsigned stable = 0;
    for (unsigned pass = 0; pass < 8; ++pass) {
        auto before = p.latency;
        pcm.assign(2 * 256, 0.f);
        p.run(clock, {}, pcm, {});
        p.idle();
        p.update_timing();
        if (p.restart_requested || p.latency != before) {
            stable = 0;
            continue;
        }
        if (++stable < 2) continue;
        // Do not deactivate: that can restore the provisional latency.
        p.reset_audio();
        p.idle();
        p.update_timing();
        if (!p.restart_requested && p.latency == before) return;
        stable = 0;
    }
    throw std::runtime_error("Plugin latency did not settle during startup");
}

WindowHost::~WindowHost() { close(); }
#ifdef BMZ_HOST_X11
void WindowHost::open(uint64_t parent, const string &name, unsigned w, unsigned h) {
    require(w && h && w <= 16384 && h <= 16384, "Invalid editor size");
    auto *d = XOpenDisplay(nullptr);
    require(d, "Editor requires X11 or XWayland");
    display = d;
    owned = !parent;
    window = parent;
    if (owned) {
        window = XCreateSimpleWindow(d, DefaultRootWindow(d), 0, 0, w, h, 0, 0, 0);
        XStoreName(d, window, name.c_str());
        wm_delete = XInternAtom(d, "WM_DELETE_WINDOW", False);
        XSetWMProtocols(d, window, &wm_delete, 1);
        XMapWindow(d, window);
    }
    XSelectInput(d, window, StructureNotifyMask);
    XSync(d, False);
}
bool WindowHost::resize(unsigned w, unsigned h) {
    if (!window || !owned || !w || !h || w > 16384 || h > 16384) return false;
    auto *d = static_cast<Display *>(display);
    XResizeWindow(d, window, w, h);
    XFlush(d);
    return true;
}
#else
void WindowHost::open(uint64_t, const string &, unsigned, unsigned) {
    throw std::runtime_error("Plugin editors require the full BMZ host");
}
bool WindowHost::resize(unsigned, unsigned) { return false; }
#endif
bool WindowHost::dismiss() {
#ifdef BMZ_HOST_X11
    auto *d = static_cast<Display *>(display);
    while (d && XPending(d)) {
        XEvent e;
        XNextEvent(d, &e);
        if (e.type == DestroyNotify) { window = 0; return true; }
        if (e.type == ClientMessage && Atom(e.xclient.data.l[0]) == wm_delete) return true;
    }
#endif
    return false;
}
void WindowHost::close() {
#ifdef BMZ_HOST_X11
    if (auto *d = static_cast<Display *>(display)) {
        if (owned && window) XDestroyWindow(d, window);
        XCloseDisplay(d);
    }
#endif
    display = nullptr;
    window = 0;
}

// An open descriptor pins an inode, not its contents. Seal a private copy
// before exposing bytes to the controller, including for in-place updates.
struct Image {
    int fd = -1;
    fs::path source;
    ~Image() { if (fd >= 0) close(fd); }
    static bool copy(int out, int in, uint64_t size) {
        off_t offset = 0;
        while (size) {
            ssize_t n = sendfile(out, in, &offset, std::min<uint64_t>(size, 1 << 20));
            if (n < 0 && errno == EINTR) continue;
            if (n <= 0) return false;
            size -= n;
        }
        return true;
    }
    void pin(const string &path, uint64_t size) {
        require(fd < 0 && !path.empty() && size, "Invalid plugin module identity");
        source = fs::absolute(path);
        int input = open(source.c_str(), O_RDONLY | O_CLOEXEC | O_NONBLOCK | O_NOCTTY);
        require(input >= 0, "Cannot open prepared plugin module; reload the score");
        struct stat st{};
        if (fstat(input, &st) || !S_ISREG(st.st_mode) || st.st_size <= 0 || uint64_t(st.st_size) != size) {
            close(input);
            throw std::runtime_error("Plugin module changed since preparation; reload the score");
        }
        fd = memfd_create("bmz-plugin", MFD_CLOEXEC | MFD_ALLOW_SEALING);
        bool copied = fd >= 0 && copy(fd, input, size);
        close(input);
        require(copied && fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL) == 0,
                "Cannot read and seal the prepared plugin module");
    }
};

struct Module {
    void *handle = nullptr;
    Image image;
    std::unique_ptr<Plugin> plugin;
    ~Module() { unload(); }
    void unload() {
        plugin.reset();
        if (handle) dlclose(handle);
        handle = nullptr;
    }
    string open(const Command &m, const string &path, const string &key, const Bytes &state) {
        const bool pinned = m.op == OpenPinned;
        require(!handle && pinned == (image.fd >= 0) && pinned == path.empty(), "Expected an unopened plugin image");
        auto binary = pinned ? image.source : fs::absolute(path);
        auto ext = normalized(binary.extension().string());
        const bool vst = (m.flags & 6) ? (m.flags & 4) : (ext == "vst3" || ext == "so");
        require(vst || ext == "clap" || (m.flags & 2), "Expected CLAP or VST3 plugin");
        if (!pinned && vst && fs::is_directory(binary)) {
            auto folder = binary / "Contents/x86_64-linux";
            binary = folder / (binary.stem().string() + ".so");
            if (!fs::is_regular_file(binary)) {
                size_t found = 0;
                for (auto &f : fs::directory_iterator(folder)) if (f.is_regular_file() && f.path().extension() == ".so") {
                    binary = f.path();
                    ++found;
                }
                require(found == 1, "Missing or ambiguous VST3 bundle binary");
            }
        }
        if (!pinned) require(fs::is_regular_file(binary), "Plugin binary not found");
        // The original path is still the CLAP resource path. Never retry a
        // failed sealed load by name (including missing $ORIGIN libraries).
        auto load_path = pinned ? "/proc/self/fd/" + std::to_string(image.fd) : binary.string();
        handle = dlopen(load_path.c_str(), RTLD_NOW | RTLD_LOCAL);
        if (!handle) {
            const char *reason = dlerror();
            throw std::runtime_error("Cannot load plugin " + binary.string() + ": " +
                                     (reason ? reason : "unavailable module or dependency"));
        }
        plugin = vst ? vst_plugin(handle) : clap_plugin(handle, binary);
        auto classes = plugin->scan();
        require(!classes.empty(), "No audio plugin classes found");
        if (m.op == Scan) {
            string text = "[";
            for (auto &d : classes) {
                if (text.size() > 1) text += ',';
                text += d.json();
            }
            unload();
            return text + ']';
        }
        const Descriptor *chosen = nullptr;
        for (auto &d : classes) {
            if (key.empty() || d.id == key || d.name == key || (vst && normalized(d.id) == normalized(key))) {
                require(!chosen, "Multiple plugin classes; select a class id");
                chosen = &d;
                if (key.empty()) break;
                if (d.id == key) break;
            }
        }
        require(chosen, "Plugin class not found");
        require(m.rate >= 8000 && m.rate <= 768000, "Unsupported plugin sample rate");
        plugin->desc = *chosen;
        plugin->rate = m.rate;
        plugin->offline = m.flags & 1;
        plugin->probe_editor = !(m.flags & BMZ_HOST_AUDIO_ONLY);
        plugin->create();
        if (!state.empty()) plugin->load(state);
        plugin->activate();
        plugin->refresh();
        plugin->dirty = false;
        return plugin->info();
    }
};

static bool transfer(void *p, size_t size, bool writing = false) {
    auto *bytes = static_cast<char *>(p);
    while (size) {
        ssize_t n = writing ? send(CONTROL_FD, bytes, size, MSG_NOSIGNAL) : recv(CONTROL_FD, bytes, size, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        bytes += n;
        size -= n;
    }
    return true;
}
int main() {
    rlimit no_core{0, 0};
    setrlimit(RLIMIT_CORE, &no_core);
    pid_t parent = getppid();
    if (prctl(PR_SET_PDEATHSIG, SIGKILL) || parent != getppid() ||
        fcntl(CONTROL_FD, F_SETFD, FD_CLOEXEC) < 0) return 2;
#ifdef BMZ_HOST_X11
    XInitThreads();
#endif
    Module module;
    Events events;
    std::vector<float> pcm, side;
    while (true) {
        pollfd pfd{CONTROL_FD, POLLIN, 0};
        int ready = poll(&pfd, 1, module.plugin ? 10 : -1);
        if (ready < 0 && errno == EINTR) continue;
        if (ready < 0 || (pfd.revents & (POLLERR | POLLHUP | POLLNVAL))) return 0;
        if (module.plugin) {
            auto &p = *module.plugin;
            p.idle();
            if (p.visible && p.window.dismiss()) p.hide();
        }
        if (!ready) continue;
        Command m{};
        if (!transfer(&m, sizeof m)) return 0;
        if (m.wire != BMZ_HOST_WIRE || m.path > 4096 || m.key > 65536 || m.state > MAX_STATE ||
            m.events > MAX_EVENTS || m.frames > MAX_FRAMES || (m.side && m.side != m.frames)) return 2;
        string path(m.path, 0), key(m.key, 0), text;
        Bytes data(m.state), result;
        events.resize(m.events);
        pcm.resize(m.frames * 2);
        side.resize(m.side * 2);
        if (!transfer(path.data(), m.path) || !transfer(key.data(), m.key) || !transfer(data.data(), m.state) ||
            !transfer(events.data(), m.events * sizeof(EventData)) || !transfer(pcm.data(), pcm.size() * sizeof(float)) ||
            !transfer(side.data(), side.size() * sizeof(float))) return 2;
        Reply r{};
        r.wire = BMZ_HOST_WIRE;
        try {
            require(path.find('\0') == string::npos && key.find('\0') == string::npos, "Invalid plugin path or key");
            if (m.op == Pin) {
                require(!module.handle, "Plugin already loaded");
                module.image.pin(path, m.parent);
            } else if (m.op == Scan || m.op == Open || m.op == OpenPinned) text = module.open(m, path, key, data);
            else if (m.op == Close) module.unload();
            else {
                require(bool(module.plugin), "No active plugin");
                Plugin &p = *module.plugin;
                switch (m.op) {
                    case Set: {
                        auto &param = p.resolve(key);
                        require(param.writable && std::isfinite(m.value), "Invalid or read-only parameter");
                        p.set(param, param.clamp(m.value));
                        p.refresh();
                        text = p.info();
                        break;
                    }
                    case Load:
                        p.stop(); p.load(data); p.activate(); p.refresh(); p.dirty = false;
                        text = p.info();
                        break;
                    case Preview:
                        // Deliver at most one snapshot per batch of UI edits. It
                        // never acknowledges a save or clears the dirty flag.
                        if (p.dirty && p.preview_pending.exchange(false)) {
                            result = p.capture();
                            require(!result.empty() && result.size() <= MAX_STATE, "No usable live plugin state");
                            p.refresh();
                            text = p.info();
                        }
                        break;
                    case Capture:
                        result = p.capture();
                        require(result.size() <= MAX_STATE, "Plugin state too large");
                        p.dirty = false;
                        break;
                    case Settle:
                        settle(p, m.clock, pcm);
                        p.refresh();
                        text = p.info();
                        break;
                    case Block:
                        p.run(m.clock, events, pcm, side);
                        if (p.restart_requested) p.restart();
                        r.frames = m.frames;
                        break;
                    case Stop: p.stop(); break;
                    case Restart: p.restart(); p.refresh(); text = p.info(); break;
                    case Show:
                        require(!p.visible, "Editor already open");
                        try { p.show(m.parent); } catch (...) { p.hide(); throw; }
                        break;
                    case Hide: p.hide(); break;
                    case StatusQuery: break;
                    default: throw std::runtime_error("Unknown plugin command");
                }
            }
            require(text.size() <= MAX_TEXT, "Plugin metadata too large");
        } catch (const std::exception &error) {
            r.error = 1;
            text = error.what();
            result.clear();
            r.frames = 0;
        }
        if (module.plugin) {
            auto &p = *module.plugin;
            r.flags = p.visible | (unsigned(p.dirty) << 1);
            r.latency = p.latency; r.tail = p.tail; r.lost = p.lost; r.restarts = p.restarts;
        }
        r.text = text.size();
        r.state = m.op == Pin && !r.error ? m.parent : result.size();
        if (!transfer(&r, sizeof r, true) || !transfer(pcm.data(), r.frames * 2 * sizeof(float), true) ||
            !transfer(text.data(), text.size(), true)) return 2;
        if (m.op == Pin && !r.error) {
            if (!Image::copy(CONTROL_FD, module.image.fd, r.state)) return 2;
        } else if (!transfer(result.data(), result.size(), true)) return 2;
        if (m.op == Close || m.op == Scan || ((m.op == Open || m.op == OpenPinned || m.op == Pin) && r.error))
            return r.error ? 1 : 0;
    }
}
