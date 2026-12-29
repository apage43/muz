#include "host.hpp"
#include <clap/clap.h>
#include <dlfcn.h>
#include <thread>

namespace {
union Input {
    clap_event_header_t header;
    clap_event_note_t note;
    clap_event_note_expression_t expression;
    clap_event_midi_t midi;
    clap_event_param_value_t param;
};
struct Timer { uint32_t period; Steady::time_point next; };
using Host = const clap_host_t *;
class Clap final : public Plugin {
    const clap_plugin_entry_t *entry = nullptr;
    const clap_plugin_factory_t *factory = nullptr;
    const clap_plugin_t *plug = nullptr;
    const clap_plugin_params_t *parameters = nullptr;
    const clap_plugin_gui_t *gui = nullptr;
    const clap_plugin_state_t *state = nullptr;
    std::thread::id owner = std::this_thread::get_id();
    std::atomic<bool> audio{false}, callback{false}, flush{false}, rescan{false}, closing{false};
    std::atomic<bool> resized{false}, timing{false};
    bool gui_created = false, processing = false;
    uint32_t next_timer = 1;
    std::unordered_map<clap_id, Timer> timers;
    std::unordered_map<int, uint32_t> descriptors;
    std::vector<clap_audio_buffer_t> in, out;
    std::vector<Input> queue;
    int64_t steady = 0;
    static Clap &self(Host h) { return *static_cast<Clap *>(h->host_data); }
    template<class T> const T *ext(const char *name) const {
        return static_cast<const T *>(plug->get_extension(plug, name));
    }
    static const void *extension(Host, const char *id) {
        static const clap_host_thread_check_t threads{
            [](Host h) { return self(h).owner == std::this_thread::get_id(); },
            [](Host h) { return self(h).owner == std::this_thread::get_id() && self(h).audio.load(); }};
        static const clap_host_params_t params{
            [](Host h, uint32_t flags) {
                auto &p = self(h);
                if (p.visible && (flags & (CLAP_PARAM_RESCAN_VALUES | CLAP_PARAM_RESCAN_ALL))) p.edited();
                p.rescan = true;
            },
            [](Host h, clap_id, uint32_t) { self(h).rescan = true; },
            [](Host h) { self(h).flush = true; }};
        static const clap_host_state_t state{[](Host h) { self(h).edited(); }};
        static const clap_host_latency_t latency{[](Host h) { self(h).timing = true; }};
        static const clap_host_tail_t tail{[](Host h) { self(h).timing = true; }};
        static const clap_host_timer_support_t timers{
            [](Host h, uint32_t ms, clap_id *id) {
                auto &p = self(h);
                if (!ms || !id || p.timers.size() >= 1024) return false;
                *id = p.next_timer++;
                p.timers[*id] = {ms, Steady::now() + Millis(ms)};
                return true;
            }, [](Host h, clap_id id) { return self(h).timers.erase(id) != 0; }};
        static const clap_host_posix_fd_support_t fds{
            [](Host h, int fd, uint32_t flags) {
                return fd >= 0 && fd != CONTROL_FD && self(h).descriptors.emplace(fd, flags).second;
            }, [](Host h, int fd, uint32_t flags) {
                auto &d = self(h).descriptors;
                if (!d.count(fd)) return false;
                d[fd] = flags;
                return true;
            }, [](Host h, int fd) { return self(h).descriptors.erase(fd) != 0; }};
#ifdef BMZ_HOST_X11
        static const clap_host_gui_t gui{
            [](Host h) { self(h).resized = true; },
            [](Host h, uint32_t w, uint32_t height) {
                return self(h).owner == std::this_thread::get_id() && self(h).window.resize(w, height);
            }, [](Host) { return false; },
            [](Host h) { self(h).closing = true; return true; },
            [](Host h, bool) { self(h).closing = true; }};
        if (!strcmp(id, CLAP_EXT_GUI)) return &gui;
#endif
        if (!strcmp(id, CLAP_EXT_THREAD_CHECK)) return &threads;
        if (!strcmp(id, CLAP_EXT_PARAMS)) return &params;
        if (!strcmp(id, CLAP_EXT_STATE)) return &state;
        if (!strcmp(id, CLAP_EXT_LATENCY)) return &latency;
        if (!strcmp(id, CLAP_EXT_TAIL)) return &tail;
        if (!strcmp(id, CLAP_EXT_TIMER_SUPPORT)) return &timers;
        if (!strcmp(id, CLAP_EXT_POSIX_FD_SUPPORT)) return &fds;
        return nullptr;
    }
    clap_host_t host{CLAP_VERSION, this, "BMZ", "BMZ", "https://github.com/free-audio/clap", "1",
        extension, [](Host h) { self(h).restart_requested = true; },
        [](Host h) { self(h).flush = true; }, [](Host h) { self(h).callback = true; }};
    clap_input_events_t input{this,
        [](const clap_input_events_t *list) { return uint32_t(static_cast<Clap *>(list->ctx)->queue.size()); },
        [](const clap_input_events_t *list, uint32_t i) -> const clap_event_header_t * {
            auto &queue = static_cast<Clap *>(list->ctx)->queue;
            return i < queue.size() ? &queue[i].header : nullptr;
        }};
    clap_output_events_t output{this, [](const clap_output_events_t *list, const clap_event_header_t *e) {
        auto &p = *static_cast<Clap *>(list->ctx);
        if (e->space_id == CLAP_CORE_EVENT_SPACE_ID) {
            if (e->type == CLAP_EVENT_NOTE_END) return true;
            if (e->type == CLAP_EVENT_PARAM_VALUE || e->type == CLAP_EVENT_PARAM_GESTURE_END ||
                e->type == CLAP_EVENT_PARAM_GESTURE_BEGIN) {
                p.edited();
                p.rescan = true;
                return true;
            }
        }
        ++p.lost;
        return false;
    }};
    void update_timing() override {
        if (auto *l = ext<clap_plugin_latency_t>(CLAP_EXT_LATENCY)) latency = l->get(plug);
        if (auto *t = ext<clap_plugin_tail_t>(CLAP_EXT_TAIL)) tail = t->get(plug);
    }
    void buses(bool is_input, std::vector<Bus> &buses, std::vector<clap_audio_buffer_t> &buffers) {
        auto *ports = ext<clap_plugin_audio_ports_t>(CLAP_EXT_AUDIO_PORTS);
        require(ports, "CLAP plugin has no audio ports");
        auto count = ports->count(plug, is_input);
        require(count <= 64, "Too many CLAP audio buses");
        buses.clear(); buffers.clear();
        for (uint32_t i = 0; i < count; ++i) {
            clap_audio_port_info_t b{};
            require(ports->get(plug, i, is_input, &b), "Cannot inspect CLAP bus");
            buses.emplace_back(b.name, (b.flags & CLAP_AUDIO_PORT_IS_MAIN) != 0, b.channel_count);
            buffers.push_back({buses.back().channel.data(), nullptr, b.channel_count, 0, 0});
        }
    }
    void param(Input &item, const Param &p, const EventData &e) {
        auto &x = item.param;
        x.header = {sizeof x, uint32_t(e.offset), CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_PARAM_VALUE, 0};
        x.param_id = p.id; x.cookie = p.cookie; x.note_id = e.note;
        x.port_index = e.note < 0 ? -1 : 0;
        x.channel = e.note < 0 ? -1 : int(e.channel);
        x.key = e.note < 0 ? -1 : int(e.key);
        x.value = p.clamp(p.stepped ? std::round(e.value) : e.value);
    }
    // Append only events with an ABI destination. An unassigned lane is
    // neither a queue entry nor a failed delivery.
    bool translate(const EventData &e) {
        uint32_t t = e.offset;
        if (e.kind == Parameter) {
            auto *p = find(e.id);
            if (!p || !p->writable || !p->automatable || (e.note >= 0 && !p->per_voice)) return false;
            param(queue.emplace_back(), *p, e);
            return true;
        }
        if (!note_input) return false;
        if ((e.kind == On || e.kind == Off) && note_expression) {
            auto &x = queue.emplace_back().note;
            x.header = {sizeof x, t, 0, uint16_t(e.kind == On ? CLAP_EVENT_NOTE_ON : CLAP_EVENT_NOTE_OFF), 0};
            x.note_id = e.note; x.port_index = 0; x.channel = e.channel; x.key = e.key; x.velocity = unit(e.value);
            return true;
        }
        if (e.kind >= Tune && e.kind <= Pressure) {
            // MIDI-only ports receive channel gestures and notes, never a
            // per-note lane recast as poly pressure or a channel wheel.
            if (!note_expression) return true;
            static constexpr int types[] = {CLAP_NOTE_EXPRESSION_TUNING, CLAP_NOTE_EXPRESSION_VOLUME,
                CLAP_NOTE_EXPRESSION_PAN, CLAP_NOTE_EXPRESSION_VIBRATO, CLAP_NOTE_EXPRESSION_EXPRESSION,
                CLAP_NOTE_EXPRESSION_BRIGHTNESS, CLAP_NOTE_EXPRESSION_PRESSURE};
            auto &x = queue.emplace_back().expression;
            x.header = {sizeof x, t, 0, CLAP_EVENT_NOTE_EXPRESSION, 0};
            x.note_id = e.note; x.port_index = 0; x.channel = e.channel; x.key = e.key;
            x.expression_id = types[e.kind - Tune]; x.value = e.value;
            return true;
        }
        if (e.kind == CC && note_expression && !midi) {
            int32_t id;
            switch (e.id) {
                case 1: id = CLAP_NOTE_EXPRESSION_VIBRATO; break;
                case 7: id = CLAP_NOTE_EXPRESSION_VOLUME; break;
                case 10: id = CLAP_NOTE_EXPRESSION_PAN; break;
                case 11: id = CLAP_NOTE_EXPRESSION_EXPRESSION; break;
                case 74: id = CLAP_NOTE_EXPRESSION_BRIGHTNESS; break;
                default: return true; // No corresponding CLAP expression.
            }
            auto &x = queue.emplace_back().expression;
            x.expression_id = id;
            x.header = {sizeof x, t, 0, CLAP_EVENT_NOTE_EXPRESSION, 0};
            x.port_index = 0; x.note_id = x.channel = x.key = -1;
            x.value = unit(e.value / 127.);
            return true;
        }
        if (!midi) return false;
        if (e.kind != Bend && e.kind != On && e.kind != Off && !(e.kind == CC && e.id < 128)) return false;
        auto &x = queue.emplace_back().midi;
        x.header = {sizeof x, t, 0, CLAP_EVENT_MIDI, 0};
        x.port_index = 0;
        if (e.kind == Bend) {
            int v = std::lround(std::clamp(e.value, 0., 16383.));
            x.data[0] = 0xe0; x.data[1] = v & 127; x.data[2] = v >> 7;
        } else if (e.kind == CC) {
            x.data[0] = 0xb0; x.data[1] = e.id; x.data[2] = std::lround(std::clamp(e.value, 0., 127.));
        } else {
            x.data[0] = e.kind == On ? 0x90 : 0x80;
            // MIDI interprets note-on with zero velocity as note-off.
            x.data[1] = e.key;
            x.data[2] = std::max(long(e.kind == On), std::lround(float(unit(e.value)) * 127.f));
        }
        x.data[0] |= e.channel;
        return true;
    }
    void send_params() {
        audio = active;
        parameters->flush(plug, &input, &output);
        audio = false;
    }
public:
    void init(void *handle, const std::string &path) {
        auto *e = static_cast<const clap_plugin_entry_t *>(dlsym(handle, "clap_entry"));
        require(e && clap_version_is_compatible(e->clap_version) && e->init(path.c_str()), "Cannot initialize CLAP module");
        entry = e;
        factory = static_cast<const clap_plugin_factory_t *>(entry->get_factory(CLAP_PLUGIN_FACTORY_ID));
        require(factory, "Missing CLAP factory");
    }
    ~Clap() override {
        hide(); stop();
        if (plug) plug->destroy(plug);
        if (entry) entry->deinit();
    }
    std::vector<Descriptor> scan() override {
        std::vector<Descriptor> result;
        auto count = factory->get_plugin_count(factory);
        require(count <= 4096, "Too many CLAP classes");
        for (uint32_t i = 0; i < count; ++i) {
            auto *d = factory->get_plugin_descriptor(factory, i);
            require(d && d->id && d->name && clap_version_is_compatible(d->clap_version), "Invalid CLAP descriptor");
            bool instrument = false;
            if (d->features) for (auto f = d->features; *f; ++f)
                if (!strcmp(*f, CLAP_PLUGIN_FEATURE_INSTRUMENT)) instrument = true;
            result.push_back({d->id, d->name, d->vendor ? d->vendor : "", d->version ? d->version : "", "clap", instrument});
        }
        return result;
    }
    void create() override {
        plug = factory->create_plugin(factory, &host, desc.id.c_str());
        require(plug && plug->init(plug), "Cannot initialize CLAP plugin");
        parameters = ext<clap_plugin_params_t>(CLAP_EXT_PARAMS);
        state = ext<clap_plugin_state_t>(CLAP_EXT_STATE);
#ifdef BMZ_HOST_X11
        if (probe_editor) {
            gui = ext<clap_plugin_gui_t>(CLAP_EXT_GUI);
            editor = gui && (gui->is_api_supported(plug, CLAP_WINDOW_API_X11, true) ||
                             gui->is_api_supported(plug, CLAP_WINDOW_API_X11, false));
        }
#endif
    }
    void activate() override {
        if (auto *render = ext<clap_plugin_render_t>(CLAP_EXT_RENDER)) {
            if (offline && render->has_hard_realtime_requirement(plug)) offline = false;
            if (!render->set(plug, offline ? CLAP_RENDER_OFFLINE : CLAP_RENDER_REALTIME)) {
                require(offline && render->set(plug, CLAP_RENDER_REALTIME), "CLAP render mode rejected");
                offline = false;
            }
        }
        buses(true, inputs, in); buses(false, outputs, out);
        auto *notes = ext<clap_plugin_note_ports_t>(CLAP_EXT_NOTE_PORTS);
        clap_note_port_info_t port{};
        if (notes && notes->count(plug, true)) require(notes->get(plug, 0, true, &port), "Cannot inspect CLAP notes");
        note_expression = port.supported_dialects & CLAP_NOTE_DIALECT_CLAP;
        midi = port.supported_dialects & (CLAP_NOTE_DIALECT_MIDI | CLAP_NOTE_DIALECT_MIDI_MPE);
        wheel = midi;
        note_input = note_expression || midi;
        require(plug->activate(plug, rate, 1, MAX_FRAMES), "CLAP activation failed");
        active = true;
        update_timing();
        audio = true;
        processing = plug->start_processing(plug);
        audio = false;
        require(processing, "CLAP processing failed to start");
        refresh();
    }
    void reset_audio() override {
        audio = true;
        plug->reset(plug);
        audio = false;
        steady = 0;
    }
    void stop() override {
        if (!active) return;
        audio = true;
        if (processing) plug->stop_processing(plug);
        plug->reset(plug);
        audio = false;
        plug->deactivate(plug);
        processing = active = false;
    }
    void refresh() override {
        params.clear();
        uint32_t count = parameters ? parameters->count(plug) : 0;
        require(count <= 65536, "Too many CLAP parameters");
        for (uint32_t i = 0; i < count; ++i) {
            clap_param_info_t p{};
            double value = 0;
            require(parameters->get_info(plug, i, &p) && parameters->get_value(plug, p.id, &value), "Cannot inspect CLAP parameter");
            params.push_back({p.id, p.name, p.module, p.min_value, p.max_value, p.default_value, value,
                bool(p.flags & CLAP_PARAM_IS_STEPPED), !(p.flags & CLAP_PARAM_IS_READONLY),
                bool(p.flags & CLAP_PARAM_IS_AUTOMATABLE), bool(p.flags & CLAP_PARAM_IS_AUTOMATABLE_PER_NOTE_ID), p.cookie});
        }
        index();
    }
    void set(Param &p, double value) override {
        queue.resize(1);
        param(queue.front(), p, {Parameter, 0, 0, -1, 0, p.id, value});
        bool previous = dirty;
        send_params();
        dirty = previous;
    }
    void process(const ClockData &c, const Events &events, int frames) override {
        queue.clear();
        for (auto &e : events) if (!translate(e)) ++lost;
        clap_event_transport_t t{};
        t.header = {sizeof t, 0, 0, CLAP_EVENT_TRANSPORT, 0};
        t.flags = CLAP_TRANSPORT_HAS_TEMPO | CLAP_TRANSPORT_HAS_BEATS_TIMELINE | CLAP_TRANSPORT_HAS_SECONDS_TIMELINE |
                  CLAP_TRANSPORT_HAS_TIME_SIGNATURE | (c.playing ? CLAP_TRANSPORT_IS_PLAYING : 0);
        t.song_pos_beats = std::llround(c.beat * CLAP_BEATTIME_FACTOR);
        t.song_pos_seconds = std::llround(c.frame / rate * CLAP_SECTIME_FACTOR);
        t.bar_start = std::llround(c.bar_start * CLAP_BEATTIME_FACTOR);
        t.bar_number = std::min(c.bar_number, uint32_t(INT32_MAX));
        t.tempo = c.bpm; t.tsig_num = c.numerator; t.tsig_denom = c.denominator;
        for (auto &b : out) b.constant_mask = 0;
        clap_process_t block{steady, uint32_t(frames), &t, in.data(), out.data(), uint32_t(in.size()),
                             uint32_t(out.size()), &input, &output};
        audio = true;
        int status = plug->process(plug, &block);
        audio = false;
        require(status != CLAP_PROCESS_ERROR, "CLAP processor failed");
        steady += frames;
        // Some adapters announce a new delay from process, not activate.
        // Report it at this boundary, before the next block is scheduled.
        if (timing.exchange(false)) update_timing();
    }
    void load(const Bytes &bytes) override {
        struct Reader { const Bytes &data; size_t offset; } r{bytes, 0};
        clap_istream_t stream{&r, [](const clap_istream_t *s, void *out, uint64_t n) -> int64_t {
            auto &r = *static_cast<Reader *>(s->ctx);
            n = std::min(n, r.data.size() - r.offset);
            if (n) memcpy(out, r.data.data() + r.offset, n);
            r.offset += n;
            return n;
        }};
        require(state && state->load(plug, &stream), "CLAP state load failed");
    }
    Bytes capture() override {
        struct Writer { Bytes data; bool failed = false; } w;
        clap_ostream_t stream{&w, [](const clap_ostream_t *s, const void *src, uint64_t n) -> int64_t {
            auto &w = *static_cast<Writer *>(s->ctx);
            if (n > MAX_STATE - w.data.size()) { w.failed = true; return -1; }
            auto *p = static_cast<const uint8_t *>(src);
            if (n) w.data.insert(w.data.end(), p, p + n);
            return n;
        }};
        require(state && state->save(plug, &stream) && !w.failed, "CLAP state capture failed");
        return std::move(w.data);
    }
    void show(uint64_t parent) override {
        require(editor, "No X11 CLAP editor");
        bool floating = !parent && gui->is_api_supported(plug, CLAP_WINDOW_API_X11, true);
        require(gui->is_api_supported(plug, CLAP_WINDOW_API_X11, floating) &&
                gui->create(plug, CLAP_WINDOW_API_X11, floating), "Cannot create CLAP editor");
        gui_created = true;
        if (!floating) {
            uint32_t w, h;
            require(gui->get_size(plug, &w, &h), "Cannot size CLAP editor");
            window.open(parent, desc.name, w, h);
            clap_window_t x{}; x.api = CLAP_WINDOW_API_X11; x.x11 = window.window;
            require(gui->set_parent(plug, &x), "Cannot embed CLAP editor");
        } else gui->suggest_title(plug, desc.name.c_str());
        require(gui->show(plug), "Cannot show CLAP editor");
        visible = true;
    }
    void hide() override {
        if (gui_created) {
            if (visible && !closing) gui->hide(plug);
            gui->destroy(plug);
            if (flush.exchange(false) && parameters) { queue.clear(); send_params(); }
        }
        visible = gui_created = false;
        closing = false;
        window.close();
    }
    void idle() override {
        if (callback.exchange(false)) plug->on_main_thread(plug);
        if (flush.exchange(false) && parameters) { queue.clear(); send_params(); }
        if (timing.exchange(false) && active) update_timing();
        if (rescan.exchange(false)) refresh();
        if (closing) hide();
        if (resized.exchange(false) && visible && window.owned) {
            uint32_t w, h;
            if (gui->get_size(plug, &w, &h)) window.resize(w, h);
        }
        if (!timers.empty()) if (auto *t = ext<clap_plugin_timer_support_t>(CLAP_EXT_TIMER_SUPPORT)) {
            auto now = Steady::now();
            std::vector<clap_id> due;
            for (auto &[id, timer] : timers) if (timer.next <= now) {
                timer.next = now + Millis(timer.period);
                due.push_back(id);
            }
            for (auto id : due) if (timers.count(id)) t->on_timer(plug, id);
        }
        if (!descriptors.empty()) if (auto *d = ext<clap_plugin_posix_fd_support_t>(CLAP_EXT_POSIX_FD_SUPPORT)) {
            std::vector<pollfd> fds;
            for (auto [fd, flags] : descriptors) fds.push_back({fd, short((flags & 1 ? POLLIN : 0) | (flags & 2 ? POLLOUT : 0)), 0});
            if (poll(fds.data(), fds.size(), 0) > 0) for (auto &f : fds) if (f.revents && descriptors.count(f.fd))
                d->on_fd(plug, f.fd, (f.revents & POLLIN ? 1 : 0) | (f.revents & POLLOUT ? 2 : 0) |
                         (f.revents & (POLLERR | POLLHUP | POLLNVAL) ? 4 : 0));
        }
    }
};
} // namespace

std::unique_ptr<Plugin> clap_plugin(void *handle, const std::string &path) {
    auto p = std::make_unique<Clap>();
    p->init(handle, path);
    return p;
}
