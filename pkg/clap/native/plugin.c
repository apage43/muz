#include <ctype.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <strings.h>
#include "plugin_events.h"

// The entire advertised backlog is usable by any event. Keep additional
// space for one release per voice, and an unconditional reset fence.
enum { RESTORE_ORIGIN = -1, RESET_DEVICE = 0, MAX_QUEUED = BMZ_DEFERRED + 16 };

typedef struct {
    bmz_info info; // Immutable, including the values at construction.
    bmz_device *device;
    Controllers controls;
    bool side_latched, fault;
} Prepared;

typedef struct {
    clap_plugin_t api;
    const clap_host_t *host;
    const clap_host_params_t *params;
    const clap_host_latency_t *latency_host;
    const clap_host_tail_t *tail_host;
    bool instrument, active, processing;
    uint32_t rate, minimum, maximum, latency;
    Prepared *pending; // Main thread only; never visible to audio.

    // Only installation changes live. Audio takes the gate once or defers;
    // control-thread readers need only the immutable schema and atomic mirror.
    Prepared *live;
    atomic_bool busy, tail_changed;
    atomic_uint tail;
    _Atomic double values[BMZ_MAX_PARAMS];
    // The host owns a playing lane. Its last sample is not the project's
    // base knob value. NaN marks controls without an active indication.
    _Atomic double origin[BMZ_MAX_PARAMS];

    // CLAP serializes process, reset and active flush. The installer must not
    // touch this queue until the host has deactivated the plugin.
    bmz_event deferred[MAX_QUEUED + 1];
    uint32_t queued;
    bool flush_error;
    uint32_t transport_flags;
    clap_beattime beat;
    clap_sectime seconds;
} Instance;

static Instance *instance(const clap_plugin_t *p) { return p->plugin_data; }

static bool acquire(Instance *s) {
    return !atomic_exchange_explicit(&s->busy, true, memory_order_acquire);
}
static void release(Instance *s) {
    atomic_store_explicit(&s->busy, false, memory_order_release);
}

static Prepared *prepare(bool instrument, uint32_t rate, const uint8_t *data, size_t size) {
    Prepared *a = calloc(1, sizeof *a);
    if (!a) return NULL;
    a->device = bmz_create(instrument, rate, data, size, &a->info);
    if (!a->device) { free(a); return NULL; }
    a->controls = (Controllers){127, 127, 2, 0};
    return a;
}
static void dispose(Prepared *a) {
    if (!a) return;
    bmz_destroy(a->device);
    free(a);
}

static bool same_layout(const bmz_info *a, const bmz_info *b) {
    if (a->count != b->count) return false;
    for (uint32_t i = 0; i < a->count; i++) {
        const bmz_param *x = &a->params[i], *y = &b->params[i];
        if (x->id != y->id || x->min != y->min || x->max != y->max || x->initial != y->initial ||
            x->stepped != y->stepped || x->automatable != y->automatable ||
            strcmp(x->name, y->name) || strcmp(x->unit, y->unit) || strcmp(x->labels, y->labels))
            return false;
    }
    return true;
}

static void install(Instance *s, Prepared *next) {
    // Main thread only. The old device stays usable throughout construction;
    // neither destruction nor host callbacks run inside the gate.
    while (!acquire(s)) sched_yield();
    Prepared *old = s->live;
    s->live = next;
    bool keep = old && same_layout(&old->info, &next->info);
    for (uint32_t i = 0; i < next->info.count; i++) {
        atomic_store_explicit(&s->values[i], next->info.params[i].value, memory_order_relaxed);
        bool automated = keep && isfinite(atomic_load_explicit(&s->origin[i], memory_order_relaxed));
        atomic_store_explicit(&s->origin[i], automated ? next->info.params[i].value : NAN, memory_order_relaxed);
    }
    if (atomic_exchange(&s->tail, next->info.tail) != next->info.tail)
        atomic_store(&s->tail_changed, true);
    release(s);
    dispose(old);
}

static void install_preset(Instance *s, Prepared *next, bool layout_changed) {
    install(s, next);
    if (s->params && s->params->rescan)
        s->params->rescan(s->host, layout_changed ? CLAP_PARAM_RESCAN_ALL :
                          CLAP_PARAM_RESCAN_VALUES | CLAP_PARAM_RESCAN_TEXT);
}

// An accepted load belongs to the project immediately, even when the host
// has not yet serviced the restart request. Never overlay the old layout.
static uint8_t *snapshot(Instance *s, size_t *size) {
    Prepared *a = s->pending ? s->pending : s->live;
    double values[BMZ_MAX_PARAMS];
    for (uint32_t i = 0; i < a->info.count; i++) {
        double base = atomic_load_explicit(&s->origin[i], memory_order_relaxed);
        values[i] = s->pending ? a->info.params[i].value :
                    isfinite(base) ? base : atomic_load_explicit(&s->values[i], memory_order_relaxed);
    }
    return bmz_save(a->device, values, size);
}

static bool save(const clap_plugin_t *p, const clap_ostream_t *stream) {
    if (!stream || !stream->write) return false;
    size_t size = 0, at = 0;
    uint8_t *data = snapshot(instance(p), &size);
    if (!data) return false;
    while (at < size) {
        int64_t n = stream->write(stream, data + at, size - at);
        if (n <= 0 || (uint64_t)n > size - at) break;
        at += (size_t)n;
    }
    free(data);
    return size && at == size;
}

static Prepared *read_preset(Instance *s, const clap_istream_t *stream) {
    size_t size = 0, cap = 0;
    uint8_t *data = NULL;
    Prepared *next = NULL;
    // Read one byte past the limit to distinguish an exact fit from overflow.
    while (size <= BMZ_MAX_STATE) {
        if (size == cap) {
            cap = cap ? cap * 2 : 4096;
            if (cap > BMZ_MAX_STATE) cap = BMZ_MAX_STATE + 1;
            uint8_t *grown = realloc(data, cap);
            if (!grown) break;
            data = grown;
        }
        int64_t n = stream->read(stream, data + size, cap - size);
        if (n < 0 || (uint64_t)n > cap - size) break;
        if (!n) {
            if (size) next = prepare(s->instrument, s->rate, data, size);
            break;
        }
        size += (size_t)n;
    }
    free(data);
    return next;
}

static bool load(const clap_plugin_t *p, const clap_istream_t *stream) {
    if (!stream || !stream->read) return false;
    Instance *s = instance(p);
    Prepared *next = read_preset(s, stream);
    if (!next) return false;
    bool changed = !same_layout(&s->live->info, &next->info);
    if (s->active && (changed || next->info.latency != s->latency)) {
        if (!s->host->request_restart) { dispose(next); return false; }
        bool first = !s->pending;
        dispose(s->pending);
        s->pending = next;
        if (first) s->host->request_restart(s->host);
    } else {
        dispose(s->pending);
        s->pending = NULL;
        install_preset(s, next, changed);
    }
    return true;
}

static bool init(const clap_plugin_t *p) {
    Instance *s = instance(p);
    if (s->host->get_extension) {
        s->params = s->host->get_extension(s->host, CLAP_EXT_PARAMS);
        s->latency_host = s->host->get_extension(s->host, CLAP_EXT_LATENCY);
        s->tail_host = s->host->get_extension(s->host, CLAP_EXT_TAIL);
    }
    return atomic_is_lock_free(&s->busy) && atomic_is_lock_free(&s->tail) &&
           atomic_is_lock_free(&s->values[0]);
}
static void destroy(const clap_plugin_t *p) {
    Instance *s = instance(p);
    dispose(s->pending);
    dispose(s->live);
    free(s);
}
static bool activate(const clap_plugin_t *p, double rate, uint32_t min, uint32_t max) {
    Instance *s = instance(p);
    if (s->active || !(rate >= 1 && rate <= UINT32_MAX) || !min || min > max || max > INT32_MAX)
        return false;
    size_t size = 0;
    uint8_t *data = snapshot(s, &size);
    if (!data) return false;
    uint32_t rounded = (uint32_t)round(rate);
    Prepared *next = prepare(s->instrument, rounded, data, size);
    free(data);
    if (!next) return false;
    install(s, next);
    s->rate = rounded;
    s->minimum = min;
    s->maximum = max;
    s->active = true;
    if (s->latency != next->info.latency) {
        s->latency = next->info.latency;
        if (s->latency_host && s->latency_host->changed) s->latency_host->changed(s->host);
    }
    return true;
}
static bool replay(Instance *s);
static void deactivate(const clap_plugin_t *p) {
    Instance *s = instance(p);
    s->active = s->processing = false;
    s->transport_flags = 0;
    // No more audio callbacks before activation. Commit accepted automation
    // to the snapshot, but never apply old IDs to a replacement layout.
    if (!s->pending) replay(s);
    s->queued = 0;
    if (s->pending) {
        Prepared *next = s->pending;
        s->pending = NULL;
        install_preset(s, next, !same_layout(&s->live->info, &next->info));
    }
}
static bool start(const clap_plugin_t *p) {
    Instance *s = instance(p);
    if (!s->active || s->processing) return false;
    s->processing = true;
    return true;
}
static void stop(const clap_plugin_t *p) { instance(p)->processing = false; }
static void on_main(const clap_plugin_t *p) { (void)p; }
static uint32_t latency(const clap_plugin_t *p) { return instance(p)->latency; }
static uint32_t tail(const clap_plugin_t *p) { return atomic_load(&instance(p)->tail); }

static uint32_t audio_count(const clap_plugin_t *p, bool input) {
    return !input ? 1 : instance(p)->instrument ? 0 : 2;
}
static bool audio_info(const clap_plugin_t *p, uint32_t i, bool input, clap_audio_port_info_t *out) {
    if (!out || i >= audio_count(p, input)) return false;
    *out = (clap_audio_port_info_t){.id = i, .flags = i ? 0 : CLAP_AUDIO_PORT_IS_MAIN,
        .channel_count = 2, .port_type = CLAP_PORT_STEREO,
        .in_place_pair = !i && !instance(p)->instrument ? 0 : CLAP_INVALID_ID};
    strcpy(out->name, !input ? "out" : i ? "sidechain" : "in");
    return true;
}
static uint32_t note_count(const clap_plugin_t *p, bool input) {
    return input && instance(p)->instrument;
}
static bool note_info(const clap_plugin_t *p, uint32_t i, bool input, clap_note_port_info_t *out) {
    if (!out || i >= note_count(p, input)) return false;
    *out = (clap_note_port_info_t){.id = 0, .name = "notes",
        .supported_dialects = CLAP_NOTE_DIALECT_CLAP | CLAP_NOTE_DIALECT_MIDI | CLAP_NOTE_DIALECT_MIDI2,
        .preferred_dialect = CLAP_NOTE_DIALECT_CLAP};
    return true;
}

static uint32_t param_count(const clap_plugin_t *p) { return instance(p)->live->info.count; }
static const bmz_param *find_param(const bmz_info *info, clap_id id) {
    if (id < info->count && info->params[id].id == id) return &info->params[id];
    for (uint32_t i = 0; i < info->count; i++)
        if (info->params[i].id == id) return &info->params[i];
    return NULL;
}
static bool param_info(const clap_plugin_t *p, uint32_t i, clap_param_info_t *out) {
    if (!out || i >= param_count(p)) return false;
    const bmz_param *v = &instance(p)->live->info.params[i];
    *out = (clap_param_info_t){.id = v->id, .min_value = v->min, .max_value = v->max,
        .default_value = v->initial, .flags = (v->automatable ? CLAP_PARAM_IS_AUTOMATABLE : 0) |
            (v->stepped ? CLAP_PARAM_IS_STEPPED : 0) |
            (v->stepped && *v->labels ? CLAP_PARAM_IS_ENUM : 0)};
    memcpy(out->name, v->name, sizeof out->name);
    return true;
}
static bool param_get(const clap_plugin_t *p, clap_id id, double *out) {
    Instance *s = instance(p);
    const bmz_param *v = find_param(&s->live->info, id);
    if (!v || !out) return false;
    *out = atomic_load_explicit(&s->values[v - s->live->info.params], memory_order_relaxed);
    return true;
}

// CLAP's mapping callback only supplies visual decoration for a plugin
// editor. BMZ has no plugin editor; the host owns that display.
static void mapping(const clap_plugin_t *p, clap_id id, bool mapped, const clap_color_t *color,
                    const char *label, const char *description) {
    (void)p; (void)id; (void)mapped; (void)color; (void)label; (void)description;
}
static void automation(const clap_plugin_t *p, clap_id id, uint32_t state, const clap_color_t *color) {
    (void)color;
    Instance *s = instance(p);
    const bmz_param *v = find_param(&s->live->info, id);
    if (!v || !v->automatable) return;
    uint32_t i = (uint32_t)(v - s->live->info.params);
    if (state != CLAP_PARAM_INDICATION_AUTOMATION_PLAYING) {
        // An override, recording pass or removed lane owns its new value.
        atomic_store_explicit(&s->origin[i], NAN, memory_order_relaxed);
    } else if (!isfinite(atomic_load_explicit(&s->origin[i], memory_order_relaxed))) {
        double base = atomic_load_explicit(&s->values[i], memory_order_relaxed);
        atomic_store_explicit(&s->origin[i], base, memory_order_relaxed);
    }
}

// Catalogue labels use spaces between choices and '|' between aliases.
static bool param_text(const clap_plugin_t *p, clap_id id, double value, char *out, uint32_t cap) {
    const bmz_param *v = find_param(&instance(p)->live->info, id);
    if (!v || !out || !cap || !isfinite(value)) return false;
    if (v->stepped) value = trunc(value);
    const char *name = v->labels;
    for (double choice = v->min; *name; choice++) {
        if (choice == value) {
            size_t len = strcspn(name, " |");
            if (len >= cap) { *out = 0; return false; }
            memcpy(out, name, len);
            out[len] = 0;
            return true;
        }
        name += strcspn(name, " ");
        if (*name) name++;
    }
    int n = snprintf(out, cap, "%.9g%s%s", value, *v->unit ? " " : "", v->unit);
    return n > 0 && (uint32_t)n < cap;
}
static bool param_parse(const clap_plugin_t *p, clap_id id, const char *text, double *out) {
    const bmz_param *v = find_param(&instance(p)->live->info, id);
    if (!v || !text || !out) return false;
    while (isspace((unsigned char)*text)) text++;
    size_t len = strlen(text);
    while (len && isspace((unsigned char)text[len - 1])) len--;
    if (!len) return false;
    double choice = v->min;
    for (const char *name = v->labels; *name; name++) {
        size_t n = strcspn(name, " |");
        if (len == n && !strncasecmp(name, text, n)) { *out = choice; return true; }
        name += n;
        if (!*name) break;
        if (*name == ' ') choice++;
    }
    char *end;
    double value = strtod(text, &end);
    if (end == text || !isfinite(value)) return false;
    while (end < text + len && isspace((unsigned char)*end)) end++;
    size_t rest = (size_t)(text + len - end);
    if (rest && (rest != strlen(v->unit) || strncasecmp(end, v->unit, rest))) return false;
    *out = v->stepped ? trunc(value) : value;
    return true;
}

static void clear_audio(Prepared *a) {
    a->controls.msb = a->controls.lsb = 127; // Keep the configured wheel range.
    a->side_latched = false;
    a->fault = !bmz_reset(a->device);
}
static void queue_reset(Instance *s) {
    s->transport_flags = 0;
    if (!s->queued || s->deferred[s->queued - 1].kind != RESET_DEVICE)
        s->deferred[s->queued++] = (bmz_event){.kind = RESET_DEVICE};
}
static void reset(const clap_plugin_t *p) {
    Instance *s = instance(p);
    queue_reset(s);
    if (acquire(s)) {
        replay(s);
        release(s);
    }
}

static bool defer(Instance *s, bmz_event e) {
    // Keep raw events, including parameter changes and RPNs, in arrival
    // order. A busy callback cannot consult the device being installed.
    bool off = e.kind == BMZ_OFF || e.kind == BMZ_CHOKE ||
               (e.kind == BMZ_CC && ((e.index == 64 && e.value < 0.5) ||
                                     e.index == 120 || e.index == 123));
    if (s->queued >= (off ? MAX_QUEUED : BMZ_DEFERRED)) return false;
    s->deferred[s->queued++] = e;
    return true;
}

static bool deliver(Instance *s, bmz_event e, bool busy) {
    if (busy) return defer(s, e);
    Prepared *a = s->live;
    if (e.kind == RESTORE_ORIGIN) {
        // The first automation event may arrive *after* the first note.
        // Use the base only at timeline zero, never anticipate a later
        // event, and leave voices and effect history intact.
        for (uint32_t i = 0; i < a->info.count; i++) {
            double base = atomic_load_explicit(&s->origin[i], memory_order_relaxed);
            if (!isfinite(base)) continue;
            bmz_event seed = {.kind = BMZ_PARAM_CHASE, .index = (int32_t)i, .value = base};
            if (!bmz_apply(a->device, &seed)) return false;
            atomic_store_explicit(&s->values[i], base, memory_order_relaxed);
        }
        return true;
    }
    if (e.kind == BMZ_PARAM || e.kind == BMZ_PARAM_CHASE) {
        const bmz_param *v = find_param(&a->info, (clap_id)e.index);
        if (!v) return true;
        e.index = (int32_t)(v - a->info.params);
        if (e.value < v->min) e.value = v->min;
        if (e.value > v->max) e.value = v->max;
        if (v->stepped) e.value = trunc(e.value);
        if (!bmz_apply(a->device, &e)) return false;
        atomic_store_explicit(&s->values[e.index], e.value, memory_order_relaxed);
        return true;
    }
    return !controller(&a->controls, &e) || bmz_apply(a->device, &e);
}

static bool replay(Instance *s) {
    Prepared *a = s->live;
    for (uint32_t i = 0; i < s->queued; i++) {
        bmz_event e = s->deferred[i];
        if (e.kind == RESET_DEVICE) clear_audio(a);
        else if (!a->fault) a->fault = !deliver(s, e, false);
    }
    s->queued = 0;
    return !a->fault;
}

typedef struct {
    float *main[2], *side[2], *out[2];
    uint32_t frames, at;
    double tempo, slope;
    bool chase;
} Block;

static bool transport(Instance *s, Block *b, const clap_event_transport_t *t, bool busy) {
    // A host may process many idle blocks after restoring the last saved
    // target. Only automation at the play edge or rewind is a starting value.
    uint32_t common = s->transport_flags & t->flags;
    bool start = (t->flags & CLAP_TRANSPORT_IS_PLAYING) &&
        (!(common & CLAP_TRANSPORT_IS_PLAYING) ||
         (s->transport_flags & ~t->flags & CLAP_TRANSPORT_IS_WITHIN_PRE_ROLL) ||
         ((common & CLAP_TRANSPORT_HAS_BEATS_TIMELINE) && t->song_pos_beats < s->beat) ||
         ((common & CLAP_TRANSPORT_HAS_SECONDS_TIMELINE) && t->song_pos_seconds < s->seconds));
    s->transport_flags = t->flags;
    b->chase = (t->flags & CLAP_TRANSPORT_IS_PLAYING) && (b->chase || start);
    bool origin = (t->flags & CLAP_TRANSPORT_HAS_BEATS_TIMELINE) ? t->song_pos_beats == 0 :
                  (t->flags & CLAP_TRANSPORT_HAS_SECONDS_TIMELINE) && t->song_pos_seconds == 0;
    if (start && origin && !deliver(s, (bmz_event){.kind = RESTORE_ORIGIN}, busy)) return false;
    if ((t->flags & CLAP_TRANSPORT_HAS_TEMPO) && t->tempo > 0 && isfinite(t->tempo)) {
        b->tempo = t->tempo;
        b->slope = isfinite(t->tempo_inc) ? t->tempo_inc : 0;
        if (!deliver(s, (bmz_event){.kind = BMZ_TEMPO, .value = t->tempo}, busy)) return false;
    }
    if (t->flags & CLAP_TRANSPORT_HAS_BEATS_TIMELINE) {
        s->beat = t->song_pos_beats;
        double beat = t->song_pos_beats / (double)CLAP_BEATTIME_FACTOR;
        if (!deliver(s, (bmz_event){.kind = BMZ_BEAT, .value = beat}, busy)) return false;
    }
    if (t->flags & CLAP_TRANSPORT_HAS_SECONDS_TIMELINE) {
        s->seconds = t->song_pos_seconds;
        double seconds = t->song_pos_seconds / (double)CLAP_SECTIME_FACTOR;
        if (!deliver(s, (bmz_event){.kind = BMZ_SECONDS, .value = seconds}, busy)) return false;
    }
    return true;
}

static bool render_to(Prepared *a, Block *b, uint32_t end) {
    float discard[256]; // Mono hosts take the left plane only.
    bool stereo = b->out[0] != b->out[1];
    while (b->at < end) {
        uint32_t i = b->at, n = end - i;
        if (b->slope) n = 1;
        if (!stereo && n > 256) n = 256;
        if (!bmz_render(a->device, n,
                        b->main[0] ? b->main[0] + i : NULL, b->main[1] ? b->main[1] + i : NULL,
                        b->side[0] ? b->side[0] + i : NULL, b->side[1] ? b->side[1] + i : NULL,
                        b->out[0] + i, stereo ? b->out[1] + i : discard)) return false;
        b->at += n;
        if (b->slope) {
            b->tempo += b->slope;
            if (!isfinite(b->tempo) || b->tempo <= 0) b->slope = 0;
            else if (!bmz_apply(a->device, &(bmz_event){.kind = BMZ_TEMPO, .value = b->tempo}))
                return false;
        }
    }
    return true;
}

// A NULL block is params.flush: only device-wide values, no sample offsets.
static bool events(Instance *s, Block *b, const clap_input_events_t *list, bool busy) {
    if (!list || !list->size || !list->get) return true;
    uint32_t count = list->size(list);
    for (uint32_t i = 0; i < count; i++) {
        const void *bytes = list->get(list, i);
        if (!bytes) continue;
        clap_event_header_t h;
        memcpy(&h, bytes, sizeof h);
        if (h.size < sizeof h || h.space_id != CLAP_CORE_EVENT_SPACE_ID) continue;
        bool clock = h.type == CLAP_EVENT_TRANSPORT;
        if (h.type != CLAP_EVENT_PARAM_VALUE && (!b || (!s->instrument && !clock))) continue;
        bmz_event e;
        if (clock ? h.size < sizeof(clap_event_transport_t) : !decode(bytes, &h, &e)) continue;
        if (b) {
            // A late event lands on the last sample. A backwards timestamp
            // never rewinds the device or subtracts from an unsigned offset.
            uint32_t at = h.time < b->frames ? h.time : b->frames - 1;
            if (at > b->at) {
                b->chase = false;
                if (busy) b->at = at;
                else if (!render_to(s->live, b, at)) return false;
            }
            if (!clock && b->chase && e.kind == BMZ_PARAM && !(h.flags & CLAP_EVENT_IS_LIVE))
                e.kind = BMZ_PARAM_CHASE;
        }
        if (clock) {
            clap_event_transport_t t;
            memcpy(&t, bytes, sizeof t);
            if (!transport(s, b, &t, busy)) return false;
        } else if (!deliver(s, e, busy)) return false;
    }
    return true;
}

static void flush(const clap_plugin_t *p, const clap_input_events_t *in, const clap_output_events_t *out) {
    (void)out;
    Instance *s = instance(p);
    if (!acquire(s)) {
        uint32_t start = s->queued;
        if (!events(s, NULL, in, true)) {
            // flush has no status result. Reject the transaction as a unit
            // and surface the error through the enclosing or next process.
            s->queued = start;
            s->flush_error = true;
        }
        return;
    }
    s->live->fault = !replay(s) || !events(s, NULL, in, false);
    release(s);
}

static bool planes(const clap_audio_buffer_t *port, float *pair[2]) {
    if (!port->data32 || !port->channel_count) return false;
    pair[0] = port->data32[0];
    pair[1] = port->channel_count == 1 ? pair[0] : port->data32[1];
    return pair[0] && pair[1];
}
static bool shifted(const float *a, const float *b, size_t bytes) {
    uintptr_t x = (uintptr_t)a, y = (uintptr_t)b;
    return a && a != b && (x > y ? x - y : y - x) < bytes;
}
static bool buffers(const Instance *s, const clap_process_t *p, Block *b) {
    if (!p || p->frames_count < s->minimum || p->frames_count > s->maximum ||
        !p->audio_outputs || p->audio_outputs_count != 1 || !planes(p->audio_outputs, b->out))
        return false;
    b->frames = p->frames_count;
    size_t bytes = b->frames * sizeof(float);
    if (shifted(b->out[0], b->out[1], bytes)) return false;
    if (!s->instrument && p->audio_inputs_count) {
        if (!p->audio_inputs || p->audio_inputs_count > 2 || !planes(p->audio_inputs, b->main) ||
            (p->audio_inputs_count == 2 && !planes(p->audio_inputs + 1, b->side))) return false;
        for (int i = 0; i < 2; i++)
            for (int j = 0; j < 2; j++)
                if (shifted(b->main[i], b->out[j], bytes) || shifted(b->side[i], b->out[j], bytes))
                    return false;
    }
    clap_audio_buffer_t *out = p->audio_outputs;
    out->constant_mask = 0;
    for (uint32_t i = 2; i < out->channel_count; i++)
        if (out->data32[i]) memset(out->data32[i], 0, bytes);
    return true;
}

static clap_process_status process(const clap_plugin_t *plugin, const clap_process_t *p) {
    Instance *s = instance(plugin);
    Block b = {0};
    if (!s->processing || !buffers(s, p, &b)) return CLAP_PROCESS_ERROR;
    bool busy = !acquire(s);
    uint32_t start = s->queued;
    bool ok = busy || replay(s);
    if (!busy && b.side[0] && !s->live->side_latched) {
        // Hosts typically connect silence to an unpatched auxiliary port.
        for (uint32_t i = 0; i < b.frames; i++) {
            if (b.side[0][i] != 0 || b.side[1][i] != 0) {
                s->live->side_latched = true;
                break;
            }
        }
        if (!s->live->side_latched) b.side[0] = b.side[1] = NULL;
    }
    if (ok && p->transport) ok = transport(s, &b, p->transport, busy);
    if (ok) ok = events(s, &b, p->in_events, busy);
    if (busy && !ok) {
        // The rejected block may contain a release we never reached. Do
        // not commit its prefix or erase earlier accepted automation. Reset
        // after the accepted work, before any subsequent attacks.
        s->queued = start;
        queue_reset(s);
    } else if (!busy) {
        if (ok) ok = render_to(s->live, &b, b.frames);
        s->live->fault = !ok;
        release(s);
    }
    if (s->flush_error) {
        s->flush_error = false;
        queue_reset(s);
        ok = false;
    }
    if (busy || !ok) {
        memset(b.out[0], 0, b.frames * sizeof(float));
        if (b.out[1] != b.out[0]) memset(b.out[1], 0, b.frames * sizeof(float));
    }
    if (atomic_exchange(&s->tail_changed, false) && s->tail_host && s->tail_host->changed)
        s->tail_host->changed(s->host);
    return ok ? CLAP_PROCESS_CONTINUE : CLAP_PROCESS_ERROR;
}

static const void *extension(const clap_plugin_t *p, const char *id) {
    static const clap_plugin_audio_ports_t audio = {audio_count, audio_info};
    static const clap_plugin_note_ports_t notes = {note_count, note_info};
    static const clap_plugin_params_t params = {param_count, param_info, param_get, param_text, param_parse, flush};
    static const clap_plugin_param_indication_t indication = {mapping, automation};
    static const clap_plugin_state_t state = {save, load};
    static const clap_plugin_latency_t delay = {latency};
    static const clap_plugin_tail_t decay = {tail};
    if (!id) return NULL;
    if (!strcmp(id, CLAP_EXT_AUDIO_PORTS)) return &audio;
    if (!strcmp(id, CLAP_EXT_NOTE_PORTS) && instance(p)->instrument) return &notes;
    if (!strcmp(id, CLAP_EXT_PARAMS)) return &params;
    if (!strcmp(id, CLAP_EXT_PARAM_INDICATION)) return &indication;
    if (!strcmp(id, CLAP_EXT_STATE)) return &state;
    if (!strcmp(id, CLAP_EXT_LATENCY)) return &delay;
    if (!strcmp(id, CLAP_EXT_TAIL)) return &decay;
    return NULL;
}

static const char *const synth_features[] = {CLAP_PLUGIN_FEATURE_INSTRUMENT,
    CLAP_PLUGIN_FEATURE_SYNTHESIZER, CLAP_PLUGIN_FEATURE_STEREO, NULL};
static const char *const fx_features[] = {CLAP_PLUGIN_FEATURE_AUDIO_EFFECT, CLAP_PLUGIN_FEATURE_STEREO, NULL};
static const clap_plugin_descriptor_t descriptors[] = {
    {.clap_version = CLAP_VERSION, .id = BMZ_INSTRUMENT_ID, .name = "BMZ", .vendor = "BMZ",
     .version = "0.1.0", .features = synth_features},
    {.clap_version = CLAP_VERSION, .id = BMZ_FX_ID, .name = "BMZ FX", .vendor = "BMZ",
     .version = "0.1.0", .features = fx_features}
};
static uint32_t count(const clap_plugin_factory_t *f) {
    (void)f;
    return sizeof descriptors / sizeof *descriptors;
}
static const clap_plugin_descriptor_t *describe(const clap_plugin_factory_t *f, uint32_t i) {
    return i < count(f) ? &descriptors[i] : NULL;
}
static const clap_plugin_t *create(const clap_plugin_factory_t *f, const clap_host_t *host, const char *id) {
    if (!host || !clap_version_is_compatible(host->clap_version) || !id) return NULL;
    uint32_t i = 0;
    while (i < count(f) && strcmp(id, descriptors[i].id)) i++;
    if (i == count(f)) return NULL;
    Instance *s = calloc(1, sizeof *s);
    if (!s) return NULL;
    s->api = (clap_plugin_t){&descriptors[i], s, init, destroy, activate, deactivate,
                              start, stop, reset, process, extension, on_main};
    s->host = host;
    s->instrument = i == 0;
    s->rate = 48000;
    Prepared *initial = prepare(s->instrument, s->rate, NULL, 0);
    if (!initial) { free(s); return NULL; }
    atomic_init(&s->busy, false);
    atomic_init(&s->tail, 0);
    atomic_init(&s->tail_changed, false);
    for (uint32_t k = 0; k < BMZ_MAX_PARAMS; k++) {
        atomic_init(&s->values[k], 0);
        atomic_init(&s->origin[k], NAN);
    }
    install(s, initial);
    return &s->api;
}
static bool entry_init(const char *path) { (void)path; return true; }
static void entry_deinit(void) {}
static const void *factory(const char *id) {
    static const clap_plugin_factory_t plugins = {count, describe, create};
    return id && !strcmp(id, CLAP_PLUGIN_FACTORY_ID) ? &plugins : NULL;
}
CLAP_EXPORT const clap_plugin_entry_t clap_entry = {CLAP_VERSION, entry_init, entry_deinit, factory};
