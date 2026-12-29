#define _GNU_SOURCE
#include "check.h"
#include <dlfcn.h>
#include <math.h>
#include <signal.h>
#include <string.h>

static Fixture *owner(const clap_host_t *h) { return h->host_data; }
static bool is_main(const clap_host_t *h) { return pthread_equal(pthread_self(), owner(h)->main_thread); }
static void restart(const clap_host_t *h) { owner(h)->restarts++; }
static void rescan(const clap_host_t *h, uint32_t flags) {
    CHECK(is_main(h));
    owner(h)->rescans++;
    owner(h)->flags = flags;
}
static void latency_changed(const clap_host_t *h) {
    CHECK(is_main(h) && owner(h)->activating);
    owner(h)->latency_changes++;
}
static void tail_changed(const clap_host_t *h) {
    CHECK(!is_main(h));
    owner(h)->tail_changes++;
}
static void ignore(const clap_host_t *h) { (void)h; }
static void clear(const clap_host_t *h, clap_id id, uint32_t flags) { (void)h; (void)id; (void)flags; }
static const void *extension(const clap_host_t *h, const char *id) {
    (void)h;
    static const clap_host_params_t params = {.rescan = rescan, .clear = clear, .request_flush = ignore};
    static const clap_host_latency_t latency = {.changed = latency_changed};
    static const clap_host_tail_t tail = {.changed = tail_changed};
    if (!strcmp(id, CLAP_EXT_PARAMS)) return &params;
    if (!strcmp(id, CLAP_EXT_LATENCY)) return &latency;
    if (!strcmp(id, CLAP_EXT_TAIL)) return &tail;
    return NULL;
}

static void ports(Fixture *f) {
    const clap_plugin_t *p = f->p;
    const clap_plugin_audio_ports_t *audio = p->get_extension(p, CLAP_EXT_AUDIO_PORTS);
    const clap_plugin_note_ports_t *notes = p->get_extension(p, CLAP_EXT_NOTE_PORTS);
    CHECK(audio && audio->count(p, true) == (f->instrument ? 0u : 2u) && audio->count(p, false) == 1);
    for (int input = 0; input <= 1; input++) {
        clap_audio_port_info_t info;
        uint32_t count = audio->count(p, input);
        clap_id first = CLAP_INVALID_ID;
        for (uint32_t i = 0; i < count; i++) {
            CHECK(audio->get(p, i, input, &info));
            CHECK(info.id != CLAP_INVALID_ID && info.id != first && info.name[0]);
            CHECK(info.channel_count == 2 && info.port_type && !strcmp(info.port_type, CLAP_PORT_STEREO));
            CHECK(!!(info.flags & CLAP_AUDIO_PORT_IS_MAIN) == (i == 0));
            first = info.id;
        }
        CHECK(!audio->get(p, count, input, &info));
    }
    if (f->instrument) {
        clap_note_port_info_t info;
        uint32_t dialects = CLAP_NOTE_DIALECT_CLAP | CLAP_NOTE_DIALECT_MIDI | CLAP_NOTE_DIALECT_MIDI2;
        CHECK(notes && notes->count(p, true) == 1 && !notes->count(p, false));
        CHECK(notes->get(p, 0, true, &info) && info.id != CLAP_INVALID_ID);
        CHECK((info.supported_dialects & dialects) == dialects && (info.preferred_dialect & dialects));
        CHECK(!notes->get(p, 1, true, &info));
    } else CHECK(!notes || (!notes->count(p, true) && !notes->count(p, false)));
}

static double value(Fixture *f, clap_id id) {
    double v;
    CHECK(f->params->get_value(f->p, id, &v) && isfinite(v));
    return v;
}

static void parameters(Fixture *f) {
    const clap_plugin_t *p = f->p;
    const clap_plugin_params_t *params = f->params;
    uint32_t count = params->count(p);
    CHECK(count == (f->instrument ? 12u : 3u));
    clap_param_info_t info;
    char text[128];
    double v;
    for (uint32_t i = 0; i < count; i++) {
        CHECK(params->get_info(p, i, &info) && info.id == i && info.name[0]);
        CHECK(isfinite(info.min_value) && isfinite(info.max_value));
        CHECK(info.min_value <= info.default_value && info.default_value <= info.max_value);
        CHECK(fabs(value(f, i) - info.default_value) < 1e-5);
    }
    CHECK(!params->get_info(p, count, &info) && !params->get_value(p, CLAP_INVALID_ID, &v));
    CHECK(params->get_info(p, 0, &info) && !strcmp(info.name, "gain_db"));
    CHECK((info.flags & CLAP_PARAM_IS_AUTOMATABLE) && !(info.flags & CLAP_PARAM_IS_STEPPED));
    CHECK(params->value_to_text(p, 0, -6.5, text, sizeof text));
    CHECK(params->text_to_value(p, 0, text, &v) && v == -6.5);
    CHECK(params->text_to_value(p, 0, "-12 dB", &v) && v == -12);
    CHECK(!params->text_to_value(p, 0, "NaN", &v) && !params->text_to_value(p, 0, "bad", &v));
    CHECK(!params->value_to_text(p, CLAP_INVALID_ID, 1, text, sizeof text));
    CHECK(!params->value_to_text(p, 0, 1, text, 0));
    if (f->instrument) {
        CHECK(params->get_info(p, 3, &info) && (info.flags & CLAP_PARAM_IS_STEPPED));
        CHECK(params->value_to_text(p, 3, 2, text, sizeof text) && strstr(text, "sine"));
        CHECK(params->text_to_value(p, 3, "sine", &v) && v == 2);
    }
}

static void create(Fixture *f, const clap_plugin_factory_t *factory, bool synth) {
    *f = (Fixture){.instrument = synth, .main_thread = pthread_self(), .host = {
        .clap_version = CLAP_VERSION, .host_data = f, .name = "BMZ checker", .vendor = "BMZ",
        .version = "1", .url = "https://localhost/", .get_extension = extension,
        .request_restart = restart, .request_callback = ignore, .request_process = ignore}};
    const char *id = synth ? BMZ_INSTRUMENT_ID : BMZ_FX_ID;
    const clap_plugin_t *p = f->p = factory->create_plugin(factory, &f->host, id);
    CHECK(p && p->desc && !strcmp(p->desc->id, id) && p->init(p));
    f->params = p->get_extension(p, CLAP_EXT_PARAMS);
    f->state = p->get_extension(p, CLAP_EXT_STATE);
    f->latency = p->get_extension(p, CLAP_EXT_LATENCY);
    f->tail = p->get_extension(p, CLAP_EXT_TAIL);
    CHECK(f->params && f->state && f->latency && f->tail && !p->get_extension(p, "unknown"));
    ports(f);
    parameters(f);
}
static void activate(Fixture *f, unsigned rate) {
    f->activating = true;
    CHECK(f->p->activate(f->p, rate, 1, BLOCK));
    f->activating = false;
}

// Minimal independent MZDS v2 encoder. No product serializer or Rust library is linked.
typedef struct { uint8_t bytes[32768]; size_t len; } Chunk;
typedef struct { uint16_t index; const char *name; float value; } Param;
static void append(Chunk *c, const void *p, size_t n) {
    CHECK(n <= sizeof c->bytes - c->len);
    memcpy(c->bytes + c->len, p, n);
    c->len += n;
}
static void number(Chunk *c, uint32_t n, unsigned width) {
    uint8_t bytes[] = {n, n >> 8, n >> 16, n >> 24};
    append(c, bytes, width);
}
static void string(Chunk *c, const char *s) {
    size_t len = strlen(s);
    number(c, len, 4);
    append(c, s, len);
}
#define TAIL(specs) "{\"voice_mode\":\"Poly\",\"patch\":null,\"asset_path\":null,\"param_specs\":[" specs "]}"
static Chunk preset(const char *id, const Param *params, size_t count, const char *tail) {
    Chunk c = {0};
    append(&c, "MZDS\2\0\0\0", 8);
    string(&c, id);
    number(&c, count, 4);
    for (size_t i = 0; i < count; i++) {
        uint32_t bits;
        memcpy(&bits, &params[i].value, sizeof bits);
        number(&c, params[i].index, 2);
        string(&c, params[i].name);
        number(&c, bits, 4);
    }
    string(&c, tail);
    return c;
}
static Chunk builtin(const char *id) { return preset(id, NULL, 0, TAIL("")); }

typedef struct { Chunk *c; size_t pos; bool fail; } Stream;
static int64_t write_part(const clap_ostream_t *out, const void *p, uint64_t n) {
    Stream *s = out->ctx;
    if (s->fail && s->c->len) return -1;
    if (n > 7) n = 7;
    append(s->c, p, n);
    return n;
}
static int64_t read_part(const clap_istream_t *in, void *p, uint64_t n) {
    Stream *s = in->ctx;
    if (s->fail && s->pos) return -1;
    if (n > 3) n = 3;
    if (n > s->c->len - s->pos) n = s->c->len - s->pos;
    memcpy(p, s->c->bytes + s->pos, n);
    s->pos += n;
    return n;
}
static bool load(Fixture *f, Chunk *c) {
    Stream s = {.c = c};
    return f->state->load(f->p, &(clap_istream_t){&s, read_part});
}
static Chunk save(Fixture *f) {
    Chunk c = {0};
    Stream s = {.c = &c};
    CHECK(f->state->save(f->p, &(clap_ostream_t){&s, write_part}));
    CHECK(c.len > 8 && !memcmp(c.bytes, "MZDS\2\0", 6));
    return c;
}
static void unchanged(Fixture *f, const Chunk *before) {
    Chunk now = save(f);
    CHECK(now.len == before->len && !memcmp(now.bytes, before->bytes, now.len));
}
static void invalid(Fixture *f) {
    Chunk before = save(f), c = {0};
    uint32_t rescans = f->rescans, restarts = f->restarts;
    Stream s = {.c = &c, .fail = true};
    CHECK(!f->state->save(f->p, &(clap_ostream_t){&s, write_part}));
    c = builtin("fx.hp");
    CHECK(!f->state->load(f->p, &(clap_istream_t){&s, read_part}));
    c.len--;
    CHECK(!load(f, &c));
    c.len += 2;
    CHECK(!load(f, &c));
    c.len--;
    c.bytes[0] ^= 1;
    CHECK(!load(f, &c));
    c = builtin("synth.studio");
    CHECK(!load(f, &c));
    c = builtin("fx.unknown");
    CHECK(!load(f, &c));
    Param bad[] = {{0, "gain_db", -1}, {0, "gain_db", -2}};
    c = preset("fx.gain", bad, 2, TAIL(""));
    CHECK(!load(f, &c));
    bad[0].value = NAN;
    c = preset("fx.gain", bad, 1, TAIL(""));
    CHECK(!load(f, &c));
    c = preset("fx.gain", NULL, 0, TAIL("{}"));
    CHECK(!load(f, &c));
    char nested[2050];
    memset(nested, '[', 1024);
    nested[1024] = '0';
    memset(nested + 1025, ']', 1024);
    nested[2049] = 0;
    c = preset("fx.gain", NULL, 0, nested);
    CHECK(!load(f, &c));
    CHECK(f->rescans == rescans && f->restarts == restarts);
    unchanged(f, &before);
}

static void swap_states(Fixture *f, Fixture *reader) {
    const clap_plugin_t *p = f->p;
    Chunk played = save(f);
    CHECK(load(reader, &played) && value(reader, 0) == -6);
    uint32_t rescans = f->rescans;
    Chunk c = preset("fx.gain", &(Param){0, "gain_db", -12}, 1, TAIL(""));
    CHECK(load(f, &c) && !f->restarts && f->rescans == ++rescans);
    CHECK(f->flags == (CLAP_PARAM_RESCAN_VALUES | CLAP_PARAM_RESCAN_TEXT));
    CHECK(value(f, 0) == -12);
    invalid(f);
    play(f, gain, NULL, NULL);

    // Coalesce restarts. The accepted compressor must be saved, but the old
    // layout and gain must still be audible until the host deactivates us.
    c = builtin("fx.hp");
    CHECK(load(f, &c));
    c = preset("fx.comp", &(Param){0, "threshold_db", -21}, 1, TAIL(""));
    CHECK(load(f, &c) && f->restarts == 1 && f->rescans == rescans);
    CHECK(f->params->count(p) == 3 && value(f, 0) == -12);
    invalid(f);
    Chunk pending = save(f);
    CHECK(load(reader, &pending) && reader->params->count(reader->p) == 11 && value(reader, 0) == -21);
    play(f, gain, NULL, NULL);
    p->deactivate(p);
    CHECK(f->rescans == rescans + 1 && f->flags == CLAP_PARAM_RESCAN_ALL);
    CHECK(f->params->count(p) == 11 && value(f, 0) == -21);
    unchanged(f, &pending);
    activate(f, RATE);
    play(f, compressor, NULL, NULL);
    p->deactivate(p);
}

static void timing(Fixture *f, Fixture *reader) {
    const clap_plugin_t *p = f->p;
    Chunk c = builtin("fx.limiter");
    CHECK(load(f, &c));
    uint32_t latency = f->latency_changes, tail = f->tail_changes, restarts = f->restarts;
    activate(f, RATE);
    CHECK(f->latency_changes == latency + 1 && f->latency->get(p) == 96 && f->tail->get(p) >= 96);
    play(f, limiter, NULL, NULL);
    CHECK(f->tail_changes == tail + 1);
    // Same schema, but different lookahead: an active swap is illegal.
    c = preset("fx.limiter", &(Param){2, "lookahead_ms", 5}, 1, TAIL(""));
    CHECK(load(f, &c) && f->restarts == restarts + 1);
    CHECK(f->latency->get(p) == 96 && value(f, 2) == 2);
    Chunk pending = save(f);
    CHECK(load(reader, &pending) && value(reader, 2) == 5);
    play(f, limiter, NULL, NULL);
    CHECK(f->latency_changes == latency + 1 && f->tail_changes == tail + 1);
    p->deactivate(p);
    unchanged(f, &pending);
    activate(f, RATE);
    CHECK(f->latency_changes == latency + 2 && f->latency->get(p) == 240 && f->tail->get(p) >= 240);
    play(f, limiter, NULL, NULL);
    p->deactivate(p);
    activate(f, 96000);
    CHECK(f->latency->get(p) == 480);
    play(f, limiter, NULL, NULL);
    p->deactivate(p);

    const Param taps[] = {{0, "time_s", 1.0f / 128}, {1, "feedback", 0}, {2, "mix", 1}};
    c = preset("fx.delay", taps, 3, TAIL(
        "{\"domain\":{\"storage\":\"Beats\",\"display\":\"Beats\",\"time\":\"Tempo\",\"labels\":\"Numeric\"},"
        "\"index\":0,\"id\":\"time_s\",\"label\":\"time_s\",\"scale\":{\"Linear\":{\"min\":0,\"max\":4}},"
        "\"default_value\":0.5,\"automatable\":true,\"per_voice\":false}"));
    CHECK(load(f, &c));
    activate(f, RATE);
    CHECK(!f->latency->get(p));
    play(f, delay, NULL, NULL);
    p->deactivate(p);
}

static const int signals[] = {SIGSEGV, SIGBUS, SIGABRT, SIGFPE, SIGILL};
static struct sigaction saved[sizeof signals / sizeof *signals];
static stack_t alternate;
static void signals_intact(bool capture) {
    stack_t stack;
    CHECK(!sigaltstack(NULL, &stack));
    if (capture) alternate = stack;
    else CHECK(stack.ss_flags == alternate.ss_flags && stack.ss_sp == alternate.ss_sp &&
               stack.ss_size == alternate.ss_size);
    for (size_t i = 0; i < sizeof signals / sizeof *signals; i++) {
        struct sigaction action;
        CHECK(!sigaction(signals[i], NULL, &action));
        if (capture) saved[i] = action;
        else CHECK(action.sa_handler == saved[i].sa_handler && action.sa_flags == saved[i].sa_flags);
    }
}

int main(int argc, char **argv) {
    CHECK(argc == 2);
    verify_meter();
    start_host_audio();
    signals_intact(true);
    void *lib = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    if (!lib) fprintf(stderr, "%s\n", dlerror());
    CHECK(lib);
    const clap_plugin_entry_t *entry = dlsym(lib, "clap_entry");
    CHECK(entry && clap_version_is_compatible(entry->clap_version));
    CHECK(entry->init(argv[1]) && entry->init(argv[1]));
    entry->deinit();
    CHECK(!entry->get_factory("unknown"));
    const clap_plugin_factory_t *factory = entry->get_factory(CLAP_PLUGIN_FACTORY_ID);
    CHECK(factory && factory->get_plugin_count(factory) == 2 && !factory->get_plugin_descriptor(factory, 2));
    unsigned found = 0;
    for (uint32_t i = 0; i < 2; i++) {
        const clap_plugin_descriptor_t *d = factory->get_plugin_descriptor(factory, i);
        CHECK(d && d->name && *d->name && d->id && clap_version_is_compatible(d->clap_version));
        if (!strcmp(d->id, BMZ_INSTRUMENT_ID)) found |= 1;
        if (!strcmp(d->id, BMZ_FX_ID)) found |= 2;
    }
    CHECK(found == 3);
    Fixture synth, fx, reader;
    create(&synth, factory, true);
    create(&fx, factory, false);
    CHECK(!factory->create_plugin(factory, &fx.host, "unknown"));
    CHECK(!fx.p->activate(fx.p, NAN, 1, BLOCK) && !fx.p->activate(fx.p, RATE, 0, BLOCK));
    activate(&synth, RATE);
    activate(&fx, RATE);
    CHECK(synth.tail->get(synth.p) > 0 && synth.tail->get(synth.p) < INT32_MAX);
    CHECK(!fx.latency->get(fx.p) && !fx.tail->get(fx.p));
    signals_intact(false);
    play(&synth, instrument, &fx, automation);
    CHECK(value(&synth, 3) == 2 && value(&fx, 0) == -6);
    synth.p->deactivate(synth.p);
    CHECK(value(&synth, 3) == 1 && value(&synth, 1) == 1200);
    Chunk last = save(&synth);
    synth.p->destroy(synth.p);
    create(&synth, factory, true);
    CHECK(load(&synth, &last) && value(&synth, 1) == 1200);
    unchanged(&synth, &last);
    activate(&synth, RATE);
    play(&synth, onset, NULL, NULL);
    CHECK(value(&synth, 1) == 1800);
    const clap_plugin_param_indication_t *lanes = synth.p->get_extension(synth.p, CLAP_EXT_PARAM_INDICATION);
    CHECK(lanes);
    Chunk base = save(&synth);
    lanes->set_automation(synth.p, 1, CLAP_PARAM_INDICATION_AUTOMATION_PLAYING, NULL);
    play(&synth, lane_replay, NULL, NULL);
    CHECK(value(&synth, 1) == 1200);
    lanes->set_automation(synth.p, 1, CLAP_PARAM_INDICATION_AUTOMATION_PLAYING, NULL);
    unchanged(&synth, &base);
    lanes->set_automation(synth.p, 1, CLAP_PARAM_INDICATION_AUTOMATION_OVERRIDING, NULL);
    unchanged(&synth, &last);
    synth.p->deactivate(synth.p);
    Chunk drums = builtin("synth.drums");
    CHECK(load(&synth, &drums));
    activate(&synth, RATE);
    play(&synth, drum_clock, NULL, NULL);
    synth.p->deactivate(synth.p);
    Chunk wind = builtin("synth.woodwind");
    CHECK(load(&synth, &wind));
    activate(&synth, RATE);
    play(&synth, woodwind, NULL, NULL);
    synth.p->deactivate(synth.p);
    // The strict CLI export contains an actual sine patch with an envelope.
    // Unlike the Studio oscillator, it consumes sustain and the pitch wheel.
    Chunk patch = {0};
    patch.len = fread(patch.bytes, 1, sizeof patch.bytes, stdin);
    CHECK(patch.len && feof(stdin) && !ferror(stdin) && load(&synth, &patch));
    unchanged(&synth, &patch);
    activate(&synth, RATE);
    play(&synth, midi_controls, NULL, NULL);
    synth.p->deactivate(synth.p);
    unchanged(&synth, &patch);
    synth.p->destroy(synth.p);
    create(&reader, factory, false);
    swap_states(&fx, &reader);
    timing(&fx, &reader);
    reader.p->destroy(reader.p);
    fx.p->destroy(fx.p);
    entry->deinit();
    CHECK(!dlclose(lib));
    signals_intact(false);
    bool safe = realtime_report();
    printf("BMZ.clap functional=pass concurrent_instances=2 realtime=%s\n", safe ? "pass" : "BLOCKED");
    return safe ? 0 : 2;
}
