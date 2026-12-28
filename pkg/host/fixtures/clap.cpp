#include <clap/clap.h>
#include "probe.hpp"

namespace {
using P = const clap_plugin_t *;
const char *synth[] = {CLAP_PLUGIN_FEATURE_INSTRUMENT, nullptr};
const char *effect[] = {CLAP_PLUGIN_FEATURE_AUDIO_EFFECT, nullptr};
const clap_plugin_descriptor_t classes[] = {
    {CLAP_VERSION, "org.bmz.probe.synth", "Probe Synth", "BMZ", "", "", "", "1", "", synth},
    {CLAP_VERSION, "org.bmz.probe.effect", "Probe Effect", "BMZ", "", "", "", "1", "", effect}
};
struct Instance : probe::Voice {
    const clap_host_t *host;
    clap_plugin_t api{};
    probe::Editor editor;
    clap_id timer = CLAP_INVALID_ID;
    bool requested = false;
    Instance(const clap_host_t *host, unsigned index) : Voice(!index), host(host) {}
    template<class T> const T *ext(const char *id) { return static_cast<const T *>(host->get_extension(host, id)); }
};
Instance &get(P p) { return *static_cast<Instance *>(p->plugin_data); }
void apply(Instance &p, const clap_event_header_t *event) {
    if (event->type == CLAP_EVENT_PARAM_VALUE) {
        auto &v = *reinterpret_cast<const clap_event_param_value_t *>(event);
        p.trace.event(event->time, "param", v.channel, v.key, v.note_id, v.value, v.param_id);
        p.parameter(v.param_id, v.value);
    } else if (event->type == CLAP_EVENT_NOTE_ON || event->type == CLAP_EVENT_NOTE_OFF) {
        auto &n = *reinterpret_cast<const clap_event_note_t *>(event);
        p.trace.event(event->time, event->type == CLAP_EVENT_NOTE_ON ? "on" : "off",
                      n.channel, n.key, n.note_id, n.velocity);
        p.note(event->type == CLAP_EVENT_NOTE_ON, n.key, n.note_id, n.velocity);
    } else if (event->type == CLAP_EVENT_NOTE_EXPRESSION) {
        auto &n = *reinterpret_cast<const clap_event_note_expression_t *>(event);
        p.trace.event(event->time, "expression", n.channel, n.key, n.note_id, n.value, n.expression_id);
        if (n.note_id != p.id) return;
        if (n.expression_id == CLAP_NOTE_EXPRESSION_TUNING) p.tuning = n.value;
        if (n.expression_id == CLAP_NOTE_EXPRESSION_PRESSURE) p.pressure = n.value;
        if (n.expression_id == CLAP_NOTE_EXPRESSION_VOLUME) p.volume = n.value;
    } else if (event->type == CLAP_EVENT_MIDI) {
        auto *data = reinterpret_cast<const clap_event_midi_t *>(event)->data;
        p.trace.event(event->time, "midi", data[0] & 15, data[1], -1, data[2], data[0] & 240);
        if ((data[0] & 240) == 0x90 || (data[0] & 240) == 0x80)
            p.note((data[0] & 240) == 0x90 && data[2], data[1], -1, data[2] / 127.);
        if ((data[0] & 240) == 0xb0 && data[1] == 1) p.mod = data[2] / 127.;
        if ((data[0] & 240) == 0xe0) p.bend = ((data[2] << 7) + data[1] - 8192) / 4096.;
    }
}
clap_process_status process(P plug, const clap_process_t *block) {
    auto &p = get(plug);
    if (probe::fault("process")) abort();
    if (probe::fault("hang")) for (;;) pause();
    if (probe::fault("restart") && !p.requested) { p.requested = true; p.host->request_restart(p.host); }
    // A host may settle latency with a stationary, silent transport.
    if (!block->transport || (block->transport->tempo <= 0 && block->in_events->size(block->in_events)) ||
        (probe::fault("transport") && (!p.offline || block->transport->tempo != 97 || block->transport->tsig_num != 7)))
        return CLAP_PROCESS_ERROR;
    if (block->frames_count && !p.rendezvous('C', block->transport->flags & CLAP_TRANSPORT_IS_PLAYING))
        return CLAP_PROCESS_ERROR;
    p.trace.begin(std::llround(block->transport->song_pos_seconds * p.rate / CLAP_SECTIME_FACTOR), block->frames_count);
    auto &clock = *block->transport;
    if (probe::fault("timeline") && (clock.flags & CLAP_TRANSPORT_IS_PLAYING)) {
        constexpr uint32_t required = CLAP_TRANSPORT_HAS_TEMPO | CLAP_TRANSPORT_HAS_BEATS_TIMELINE |
                                      CLAP_TRANSPORT_HAS_SECONDS_TIMELINE | CLAP_TRANSPORT_HAS_TIME_SIGNATURE;
        if ((clock.flags & required) != required || clock.tempo != 120) return CLAP_PROCESS_ERROR;
        p.transport(block->steady_time == 0, clock.tsig_num, clock.tsig_denom, clock.bar_number,
                    double(clock.song_pos_beats) / CLAP_BEATTIME_FACTOR, double(clock.bar_start) / CLAP_BEATTIME_FACTOR);
    }
    auto *events = block->in_events;
    bool echo = p.instrument && probe::fault("note-output");
    uint32_t at = 0;
    for (uint32_t i = 0; i < block->frames_count; ++i) {
        while (at < events->size(events) && events->get(events, at)->time == i) {
            auto *event = events->get(events, at++);
            apply(p, event);
            if (echo && (event->type == CLAP_EVENT_NOTE_ON || event->type == CLAP_EVENT_NOTE_OFF))
                block->out_events->try_push(block->out_events, event);
        }
        float sample = p.instrument ? p.sample() : 0;
        for (int ch = 0; ch < 2; ++ch) block->audio_outputs[0].data32[ch][i] = p.delayed(ch, p.instrument ? sample :
            p.effect(block->audio_inputs[0].data32[ch][i], block->audio_inputs[1].data32[ch][i]));
    }
    p.trace.begin(0, 0);
    if (at != events->size(events)) return CLAP_PROCESS_ERROR;
    if (p.timing(block->transport->flags & CLAP_TRANSPORT_IS_PLAYING))
        p.ext<clap_host_latency_t>(CLAP_EXT_LATENCY)->changed(p.host);
    if (!p.requested && probe::fault("edit") && (block->transport->flags & CLAP_TRANSPORT_IS_PLAYING)) {
        p.requested = true;
        p.host->request_callback(p.host);
    }
    return CLAP_PROCESS_CONTINUE;
}
const clap_plugin_audio_ports_t ports{
    [](P p, bool input) { return input ? (get(p).instrument ? 0u : 2u) : 1u; },
    [](P, uint32_t i, bool, clap_audio_port_info_t *b) {
        b->id = i; strcpy(b->name, i ? "Sidechain" : "Main"); b->flags = i ? 0 : CLAP_AUDIO_PORT_IS_MAIN;
        b->channel_count = 2; b->port_type = CLAP_PORT_STEREO; b->in_place_pair = CLAP_INVALID_ID;
        return true;
    }};
const clap_plugin_note_ports_t notes{
    [](P p, bool input) { return uint32_t(get(p).instrument && (input || probe::fault("note-output"))); },
    [](P, uint32_t, bool, clap_note_port_info_t *info) {
        info->id = 0; info->supported_dialects = CLAP_NOTE_DIALECT_CLAP | CLAP_NOTE_DIALECT_MIDI;
        if (probe::fault("midi-only")) info->supported_dialects = CLAP_NOTE_DIALECT_MIDI;
        if (probe::fault("clap-only")) info->supported_dialects = CLAP_NOTE_DIALECT_CLAP;
        info->preferred_dialect = info->supported_dialects & CLAP_NOTE_DIALECT_CLAP ?
            CLAP_NOTE_DIALECT_CLAP : CLAP_NOTE_DIALECT_MIDI;
        strcpy(info->name, "Notes"); return true;
    }};
const clap_plugin_params_t params{
    [](P) { return 2u; },
    [](P, uint32_t i, clap_param_info_t *p) {
        p->id = 7 + i; p->flags = CLAP_PARAM_IS_AUTOMATABLE | (i ? CLAP_PARAM_IS_STEPPED : 0);
        strcpy(p->name, i ? "Mode" : "Gain"); strcpy(p->module, "Main");
        p->min_value = 0; p->max_value = 1; p->default_value = i ? 0 : .5; return true;
    },
    [](P p, clap_id id, double *value) { *value = get(p).value(id); return id == 7 || id == 8; },
    [](P, clap_id, double v, char *s, uint32_t n) { return snprintf(s, n, "%.3f", v) > 0; },
    [](P, clap_id, const char *s, double *v) { return sscanf(s, "%lf", v) == 1; },
    [](P p, const clap_input_events_t *in, const clap_output_events_t *) {
        for (uint32_t i = 0; i < in->size(in); ++i) apply(get(p), in->get(in, i));
    }};
const clap_plugin_state_t state{
    [](P p, const clap_ostream_t *s) { return s->write(s, &get(p).settings, sizeof(probe::Settings)) == 16; },
    [](P p, const clap_istream_t *s) {
        probe::Settings settings;
        char extra;
        if (s->read(s, &settings, sizeof settings) != 16 || !settings.valid() || s->read(s, &extra, 1) != 0) return false;
        get(p).settings = settings; return true;
    }};
const clap_plugin_timer_support_t timer{[](P plug, clap_id) {
    auto &p = get(plug);
    if (p.editor.poll(p.settings.gain)) p.ext<clap_host_state_t>(CLAP_EXT_STATE)->mark_dirty(p.host);
}};
const clap_plugin_gui_t gui{
    [](P, const char *api, bool floating) { return !floating && !strcmp(api, CLAP_WINDOW_API_X11); },
    [](P, const char **api, bool *floating) { *api = CLAP_WINDOW_API_X11; *floating = false; return true; },
    [](P, const char *, bool floating) { return !floating; },
    [](P plug) {
        auto &p = get(plug);
        if (p.timer != CLAP_INVALID_ID) p.ext<clap_host_timer_support_t>(CLAP_EXT_TIMER_SUPPORT)->unregister_timer(p.host, p.timer);
        p.timer = CLAP_INVALID_ID; p.editor.close();
    },
    [](P, double) { return false; },
    [](P, uint32_t *w, uint32_t *h) { *w = 300; *h = 80; return true; },
    [](P) { return false; }, [](P, clap_gui_resize_hints_t *) { return false; },
    [](P, uint32_t *, uint32_t *) { return false; }, [](P, uint32_t, uint32_t) { return false; },
    [](P plug, const clap_window_t *parent) {
        auto &p = get(plug);
        auto *t = p.ext<clap_host_timer_support_t>(CLAP_EXT_TIMER_SUPPORT);
        return t && p.editor.open(parent->x11) && t->register_timer(p.host, 20, &p.timer);
    },
    [](P, const clap_window_t *) { return false; }, [](P, const char *) {},
    [](P p) { return get(p).editor.child != 0; },
    [](P p) { auto &e = get(p).editor; XUnmapWindow(e.display, e.child); return true; }};
const void *extension(P, const char *id) {
    static const clap_plugin_latency_t latency{[](P p) { return probe::fault("latency") ? 19u : get(p).latency; }};
    static const clap_plugin_tail_t tail{[](P) { return 32u; }};
    static const clap_plugin_render_t render{[](P) { return false; }, [](P p, int32_t mode) {
        get(p).offline = mode == CLAP_RENDER_OFFLINE; return true;
    }};
    if (!strcmp(id, CLAP_EXT_AUDIO_PORTS)) return &ports;
    if (!strcmp(id, CLAP_EXT_NOTE_PORTS)) return &notes;
    if (!strcmp(id, CLAP_EXT_PARAMS)) return &params;
    if (!strcmp(id, CLAP_EXT_STATE)) return &state;
    if (!strcmp(id, CLAP_EXT_TAIL)) return &tail;
    if (!strcmp(id, CLAP_EXT_LATENCY)) return &latency;
    if (!strcmp(id, CLAP_EXT_RENDER)) return &render;
    if (!strcmp(id, CLAP_EXT_GUI)) return &gui;
    if (!strcmp(id, CLAP_EXT_TIMER_SUPPORT)) return &timer;
    return nullptr;
}
const clap_plugin_factory_t factory{
    [](const clap_plugin_factory_t *) { return 2u; },
    [](const clap_plugin_factory_t *, uint32_t i) { return i < 2 ? &classes[i] : nullptr; },
    [](const clap_plugin_factory_t *, const clap_host_t *host, const char *id) -> P {
        for (unsigned i = 0; i < 2; ++i) if (!strcmp(id, classes[i].id)) {
            auto *p = new Instance(host, i);
            p->api = {&classes[i], p, [](P) { return true; }, [](P p) { delete &get(p); },
                [](P p, double rate, uint32_t, uint32_t) { get(p).rate = rate; return true; },
                [](P) {}, [](P) { return true; }, [](P) {}, [](P p) { get(p).reset(); }, process, extension, [](P plug) {
                    auto &p = get(plug);
                    p.settings.gain = .25;
                    p.ext<clap_host_state_t>(CLAP_EXT_STATE)->mark_dirty(p.host);
                }};
            return &p->api;
        }
        return nullptr;
    }};
} // namespace
extern "C" CLAP_EXPORT const clap_plugin_entry_t clap_entry{
    CLAP_VERSION, [](const char *path) {
        if (auto *expected = getenv("BMZ_PROBE_PATH"); expected && (!path || strcmp(path, expected))) return false;
        probe::started();
        return true;
    }, []() {},
    [](const char *id) -> const void * { return !strcmp(id, CLAP_PLUGIN_FACTORY_ID) ? &factory : nullptr; }};
