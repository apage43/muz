#include <clap/clap.h>
#include <math.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "dsp.h"

// Only this translation unit knows CLAP. The generated header owns Voice's
// layout; the instance owns it and all alias scratch until deactivation.
typedef struct {
    clap_plugin_t api;
    const clap_host_t *host;
    dsp_Voice voice;
    double rate;
    uint32_t min, max;
    float *scratch;
    _Atomic float gain;
    int32_t note_id, channel;
    bool running, fault;
} Instance;

enum { LEVEL = 1 };
static const char *const features[] = {CLAP_PLUGIN_FEATURE_INSTRUMENT,
                                       CLAP_PLUGIN_FEATURE_SYNTHESIZER,
                                       CLAP_PLUGIN_FEATURE_STEREO, NULL};
static const clap_plugin_descriptor_t descriptor = {
    .clap_version = CLAP_VERSION, .id = "studio.bmz.voice", .name = "BMZ Voice",
    .vendor = "BMZ", .version = "0.1.0", .features = features,
    .description = "Monophonic voice with stereo through input"
};

static Instance *instance(const clap_plugin_t *p) { return p->plugin_data; }
static bool init(const clap_plugin_t *p) { return atomic_is_lock_free(&instance(p)->gain); }
static void destroy(const clap_plugin_t *p) {
    Instance *s = instance(p);
    free(s->scratch);
    free(s);
}

// Check on the calling thread immediately, even for a zero return value.
static bool accepted(Instance *s, int32_t result) {
    s->fault = blood_last_trap_code() != 0 || result != 1;
    return !s->fault;
}
static void reset(const clap_plugin_t *p) {
    Instance *s = instance(p);
    s->note_id = s->channel = -1;
    accepted(s, bmz_voice_prepare(&s->voice, s->rate));
}
static bool activate(const clap_plugin_t *p, double rate, uint32_t min, uint32_t max) {
    Instance *s = instance(p);
    if (s->scratch || !(rate >= 32000 && rate <= 384000) || !min || min > max || max > INT32_MAX)
        return false;
    s->rate = rate;
    s->min = min;
    s->max = max;
    reset(p);
    if (s->fault) return false;
    s->scratch = malloc(2ULL * max * sizeof(float));
    return s->scratch != NULL;
}
static void deactivate(const clap_plugin_t *p) {
    Instance *s = instance(p);
    free(s->scratch);
    s->scratch = NULL;
}
static bool start(const clap_plugin_t *p) {
    Instance *s = instance(p);
    if (!s->scratch || s->running || s->fault) return false;
    s->running = true;
    return true;
}
static void stop(const clap_plugin_t *p) { instance(p)->running = false; }

static bool overlaps(const float *a, const float *b, size_t bytes) {
    uintptr_t x = (uintptr_t)a, y = (uintptr_t)b;
    return (x > y ? x - y : y - x) < bytes;
}

// block() adds to the dry mix. Exact in-place needs no copy. For a crossed
// layout preserve both input planes before writing either. Two overlapping
// outputs cannot represent stereo and must never become mutable Blood slices.
static bool dry(Instance *s, const clap_process_t *b) {
    const clap_audio_buffer_t *in = b->audio_inputs;
    clap_audio_buffer_t *out = b->audio_outputs;
    if (!in || !out || b->audio_inputs_count != 1 || b->audio_outputs_count != 1 ||
        in->channel_count != 2 || out->channel_count != 2 || !in->data32 || !out->data32)
        return false;
    const float *a = in->data32[0], *c = in->data32[1];
    float *l = out->data32[0], *r = out->data32[1];
    size_t bytes = b->frames_count * sizeof(float);
    if (!l || !r || !a || !c || overlaps(l, r, bytes)) return false;
    out->constant_mask = 0;
    if (a == l && c == r) return true;
    if (overlaps(a, r, bytes) || overlaps(c, l, bytes)) {
        memcpy(s->scratch, a, bytes);
        memcpy(s->scratch + s->max, c, bytes);
        a = s->scratch;
        c = s->scratch + s->max;
    }
    if (a != l) memmove(l, a, bytes);
    if (c != r) memmove(r, c, bytes);
    return true;
}

static bool unit(double value) { return value >= 0 && value <= 1; }
static bool set_level(float *gain, const clap_event_header_t *h) {
    if (h->size < sizeof(clap_event_param_value_t)) return false;
    const clap_event_param_value_t *e = (const void *)h;
    if (e->param_id != LEVEL) return true;
    if (!unit(e->value)) return false;
    *gain = (float)e->value;
    return true;
}

static bool event(Instance *s, const clap_event_header_t *h, float *gain) {
    if (h->space_id != CLAP_CORE_EVENT_SPACE_ID) return true;
    if (h->type == CLAP_EVENT_PARAM_VALUE) return set_level(gain, h);
    if (h->type > CLAP_EVENT_NOTE_CHOKE) return true;
    if (h->size < sizeof(clap_event_note_t)) return false;
    const clap_event_note_t *e = (const void *)h;
    bool on = h->type == CLAP_EVENT_NOTE_ON;
    int min = on ? 0 : -1;
    if (e->port_index < min || e->port_index > 0 || e->channel < min || e->channel > 15 ||
        e->key < min || (!on && e->key > 127) || e->note_id < -1) return false;
    if (on) {
        // The checked Blood note-on entry owns the upper MIDI key bound.
        // A refused key must latch an instance fault until an explicit reset.
        if (!unit(e->velocity)) return false;
        s->note_id = e->note_id;
        s->channel = e->channel;
    } else {
        if ((e->note_id != -1 && e->note_id != s->note_id) ||
            (e->channel != -1 && e->channel != s->channel) ||
            (e->key != -1 && e->key != s->voice.key)) return true;
        if (h->type == CLAP_EVENT_NOTE_CHOKE) {
            reset(&s->api);
            return !s->fault;
        }
    }
    return accepted(s, bmz_voice_note(&s->voice, e->key, on ? (float)e->velocity : 0, on));
}

static bool render(Instance *s, float **out, uint32_t at, uint32_t n, float gain) {
    if (!n) return true;
    return accepted(s, bmz_voice_block(&s->voice, out[0] + at, n, out[1] + at, n, gain, gain));
}
static clap_process_status process(const clap_plugin_t *p, const clap_process_t *b) {
    Instance *s = instance(p);
    if (!s->running || s->fault || !b || b->frames_count < s->min || b->frames_count > s->max ||
        !dry(s, b)) return CLAP_PROCESS_ERROR;
    const clap_input_events_t *in = b->in_events;
    if (in && (!in->size || !in->get)) return CLAP_PROCESS_ERROR;
    uint32_t count = in ? in->size(in) : 0, at = 0;
    float **out = b->audio_outputs->data32;
    // Only commit automation if the entire block succeeds. A rejected suffix
    // also invalidates any voice state advanced by the prefix.
    const float initial = atomic_load_explicit(&s->gain, memory_order_relaxed);
    float gain = initial;
    for (uint32_t i = 0; i < count; i++) {
        const clap_event_header_t *h = in->get(in, i);
        if (!h || h->size < sizeof(*h) || h->time < at || h->time >= b->frames_count ||
            !render(s, out, at, h->time - at, gain) || !event(s, h, &gain)) goto reject;
        at = h->time;
    }
    if (!render(s, out, at, b->frames_count - at, gain)) goto reject;
    if (gain != initial) atomic_store_explicit(&s->gain, gain, memory_order_relaxed);
    return CLAP_PROCESS_CONTINUE;
reject:
    s->fault = true;
    return CLAP_PROCESS_ERROR;
}

static uint32_t audio_count(const clap_plugin_t *p, bool input) { (void)p; (void)input; return 1; }
static bool audio_info(const clap_plugin_t *p, uint32_t i, bool input, clap_audio_port_info_t *info) {
    (void)p; (void)input;
    if (i || !info) return false;
    *info = (clap_audio_port_info_t){.id = 0, .name = "Stereo", .flags = CLAP_AUDIO_PORT_IS_MAIN,
        .channel_count = 2, .port_type = CLAP_PORT_STEREO, .in_place_pair = 0};
    return true;
}
static uint32_t note_count(const clap_plugin_t *p, bool input) { (void)p; return input; }
static bool note_info(const clap_plugin_t *p, uint32_t i, bool input, clap_note_port_info_t *info) {
    (void)p;
    if (i || !input || !info) return false;
    *info = (clap_note_port_info_t){.id = 0, .name = "Notes",
        .supported_dialects = CLAP_NOTE_DIALECT_CLAP, .preferred_dialect = CLAP_NOTE_DIALECT_CLAP};
    return true;
}
static uint32_t param_count(const clap_plugin_t *p) { (void)p; return 1; }
static bool param_info(const clap_plugin_t *p, uint32_t i, clap_param_info_t *info) {
    (void)p;
    if (i || !info) return false;
    *info = (clap_param_info_t){.id = LEVEL, .name = "Voice level", .flags = CLAP_PARAM_IS_AUTOMATABLE,
        .min_value = 0, .max_value = 1, .default_value = 0.25};
    return true;
}
static bool param_get(const clap_plugin_t *p, clap_id id, double *out) {
    if (id != LEVEL || !out) return false;
    *out = atomic_load_explicit(&instance(p)->gain, memory_order_relaxed);
    return true;
}
static bool param_text(const clap_plugin_t *p, clap_id id, double value, char *text, uint32_t cap) {
    (void)p;
    if (id != LEVEL || !text || !cap || !unit(value)) return false;
    int n = snprintf(text, cap, "%.9g", value);
    return n > 0 && (uint32_t)n < cap;
}
static bool param_parse(const clap_plugin_t *p, clap_id id, const char *text, double *out) {
    (void)p;
    if (id != LEVEL || !text || !out) return false;
    char *end;
    double v = strtod(text, &end);
    if (end == text || *end || !unit(v)) return false;
    *out = v;
    return true;
}
static void flush(const clap_plugin_t *p, const clap_input_events_t *in, const clap_output_events_t *out) {
    (void)out;
    if (!in || !in->size || !in->get) return;
    uint32_t count = in->size(in);
    Instance *s = instance(p);
    float gain = atomic_load_explicit(&s->gain, memory_order_relaxed);
    for (uint32_t i = 0; i < count; i++) {
        const clap_event_header_t *h = in->get(in, i);
        if (h && h->space_id == CLAP_CORE_EVENT_SPACE_ID && h->type == CLAP_EVENT_PARAM_VALUE)
            set_level(&gain, h);
    }
    atomic_store_explicit(&s->gain, gain, memory_order_relaxed);
}

// Presets contain the durable control, not a note in flight. Versioned little-
// endian binary32, with short I/O support and no mutation on failed load.
static bool save(const clap_plugin_t *p, const clap_ostream_t *stream) {
    if (!stream || !stream->write) return false;
    uint8_t data[8] = {'B', 'M', 'Z', 1};
    float v = atomic_load_explicit(&instance(p)->gain, memory_order_relaxed);
    uint32_t bits;
    memcpy(&bits, &v, sizeof bits);
    for (unsigned i = 0; i < 4; i++) data[4 + i] = bits >> (i * 8);
    for (int64_t pos = 0; pos < 8;) {
        int64_t n = stream->write(stream, data + pos, 8 - pos);
        if (n <= 0 || n > 8 - pos) return false;
        pos += n;
    }
    return true;
}
static bool load(const clap_plugin_t *p, const clap_istream_t *stream) {
    if (!stream || !stream->read) return false;
    uint8_t data[8];
    for (int64_t pos = 0; pos < 8;) {
        int64_t n = stream->read(stream, data + pos, 8 - pos);
        if (n <= 0 || n > 8 - pos) return false;
        pos += n;
    }
    if (memcmp(data, "BMZ\1", 4)) return false;
    uint32_t bits = 0;
    for (unsigned i = 0; i < 4; i++) bits |= (uint32_t)data[4 + i] << (i * 8);
    float v;
    memcpy(&v, &bits, sizeof v);
    if (!unit(v)) return false;
    Instance *s = instance(p);
    atomic_store_explicit(&s->gain, v, memory_order_relaxed);
    const clap_host_params_t *params = s->host->get_extension(s->host, CLAP_EXT_PARAMS);
    if (params) params->rescan(s->host, CLAP_PARAM_RESCAN_VALUES);
    return true;
}

static const void *extension(const clap_plugin_t *p, const char *id) {
    (void)p;
    static const clap_plugin_audio_ports_t audio = {audio_count, audio_info};
    static const clap_plugin_note_ports_t notes = {note_count, note_info};
    static const clap_plugin_params_t params = {param_count, param_info, param_get, param_text, param_parse, flush};
    static const clap_plugin_state_t state = {save, load};
    if (!id) return NULL;
    if (!strcmp(id, CLAP_EXT_AUDIO_PORTS)) return &audio;
    if (!strcmp(id, CLAP_EXT_NOTE_PORTS)) return &notes;
    if (!strcmp(id, CLAP_EXT_PARAMS)) return &params;
    if (!strcmp(id, CLAP_EXT_STATE)) return &state;
    return NULL;
}
static void on_main(const clap_plugin_t *p) { (void)p; }
static uint32_t count(const clap_plugin_factory_t *f) { (void)f; return 1; }
static const clap_plugin_descriptor_t *describe(const clap_plugin_factory_t *f, uint32_t index) {
    (void)f;
    return index ? NULL : &descriptor;
}
static const clap_plugin_t *create(const clap_plugin_factory_t *f, const clap_host_t *host, const char *id) {
    (void)f;
    if (!host || !host->get_extension || !clap_version_is_compatible(host->clap_version) ||
        !id || strcmp(id, descriptor.id)) return NULL;
    Instance *s = calloc(1, sizeof *s);
    if (!s) return NULL;
    s->api = (clap_plugin_t){&descriptor, s, init, destroy, activate, deactivate, start, stop,
                             reset, process, extension, on_main};
    s->host = host;
    atomic_init(&s->gain, 0.25f);
    return &s->api;
}
static bool entry_init(const char *path) { return path != NULL; }
static void entry_deinit(void) {}
static const void *factory(const char *id) {
    static const clap_plugin_factory_t plugins = {count, describe, create};
    return id && !strcmp(id, CLAP_PLUGIN_FACTORY_ID) ? &plugins : NULL;
}
CLAP_EXPORT const clap_plugin_entry_t clap_entry = {CLAP_VERSION, entry_init, entry_deinit, factory};
