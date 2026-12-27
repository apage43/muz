#define _GNU_SOURCE
#include "meter.h"
#include <clap/clap.h>
#include <dlfcn.h>
#include <math.h>
#include <pthread.h>
#include <string.h>

static unsigned rescans;
static void rescan(const clap_host_t *h, uint32_t flags) {
    (void)h;
    CHECK(flags == CLAP_PARAM_RESCAN_VALUES);
    rescans++;
}
static const void *extension(const clap_host_t *h, const char *name) {
    (void)h;
    static const clap_host_params_t params = {.rescan = rescan};
    return !strcmp(name, CLAP_EXT_PARAMS) ? &params : NULL;
}
static void unexpected_request(const clap_host_t *h) { (void)h; CHECK(false); }
static const clap_host_t host = {.clap_version = CLAP_VERSION, .name = "BMZ lab", .vendor = "BMZ",
    .url = "https://localhost/", .version = "1", .get_extension = extension,
    .request_callback = unexpected_request, .request_restart = unexpected_request,
    .request_process = unexpected_request};

typedef struct {
    const clap_event_header_t **data;
    uint32_t count, read;
} Events;
static uint32_t size(const clap_input_events_t *in) { return ((Events *)in->ctx)->count; }
static const clap_event_header_t *get(const clap_input_events_t *in, uint32_t index) {
    Events *e = in->ctx;
    CHECK(index < e->count);
    e->read++;
    return e->data[index];
}
static clap_event_note_t note(uint32_t time, uint16_t type, int key, double v) {
    return (clap_event_note_t){.header = {.size = sizeof(clap_event_note_t), .time = time, .type = type},
        .note_id = -1, .key = key, .velocity = v};
}
static clap_event_param_value_t level(uint32_t time, clap_id id, double v) {
    return (clap_event_param_value_t){.header = {.size = sizeof(clap_event_param_value_t), .time = time,
        .type = CLAP_EVENT_PARAM_VALUE}, .param_id = id, .value = v,
        .note_id = -1, .key = -1, .channel = -1, .port_index = -1};
}

typedef struct { uint8_t bytes[16]; size_t len, pos; } Preset;
static int64_t write_part(const clap_ostream_t *out, const void *p, uint64_t n) {
    Preset *s = out->ctx;
    if (n > 2) n = 2;
    if (s->len + n > sizeof s->bytes) return -1;
    memcpy(s->bytes + s->len, p, n);
    s->len += n;
    return n;
}
static int64_t read_part(const clap_istream_t *in, void *p, uint64_t n) {
    Preset *s = in->ctx;
    if (n > 3) n = 3;
    if (n > s->len - s->pos) n = s->len - s->pos;
    memcpy(p, s->bytes + s->pos, n);
    s->pos += n;
    return n;
}
static clap_id configure(const clap_plugin_t *p, double v, Preset *preset, bool restore) {
    CHECK(p && p->init(p));
    const clap_plugin_audio_ports_t *audio = p->get_extension(p, CLAP_EXT_AUDIO_PORTS);
    const clap_plugin_note_ports_t *notes = p->get_extension(p, CLAP_EXT_NOTE_PORTS);
    const clap_plugin_params_t *params = p->get_extension(p, CLAP_EXT_PARAMS);
    const clap_plugin_state_t *state = p->get_extension(p, CLAP_EXT_STATE);
    CHECK(audio && notes && params && state && !p->get_extension(p, "unknown"));
    clap_audio_port_info_t a, b;
    clap_note_port_info_t n;
    CHECK(audio->count(p, true) == 1 && audio->count(p, false) == 1);
    CHECK(audio->get(p, 0, true, &a) && audio->get(p, 0, false, &b));
    CHECK(a.channel_count == 2 && b.channel_count == 2 && a.in_place_pair == b.id && b.in_place_pair == a.id);
    CHECK(notes->count(p, true) == 1 && notes->get(p, 0, true, &n) && (n.supported_dialects & CLAP_NOTE_DIALECT_CLAP));
    clap_param_info_t info;
    CHECK(params->count(p) == 1 && params->get_info(p, 0, &info));
    double current;
    CHECK(params->get_value(p, info.id, &current) && current == info.default_value);
    if (!restore) {
        clap_event_param_value_t change = level(0, info.id, v);
        const clap_event_header_t *one = &change.header;
        Events e = {&one, 1, 0};
        clap_input_events_t in = {&e, size, get};
        params->flush(p, &in, NULL);
        clap_ostream_t out = {preset, write_part};
        CHECK(state->save(p, &out) && preset->len > 2);
    } else {
        clap_istream_t in = {preset, read_part};
        preset->len--;
        CHECK(!state->load(p, &in));
        preset->len++;
        preset->pos = 0;
        preset->bytes[0] ^= 1;
        CHECK(!state->load(p, &in));
        preset->bytes[0] ^= 1;
        preset->pos = 0;
        CHECK(params->get_value(p, info.id, &current) && current == info.default_value);
        unsigned before = rescans;
        CHECK(state->load(p, &in) && rescans == before + 1);
    }
    CHECK(params->get_value(p, info.id, &current) && current == v);
    CHECK(!p->activate(p, NAN, 1, 512) && !p->activate(p, 48000, 0, 512));
    CHECK(p->activate(p, 48000, 1, 512));
    return info.id;
}

enum { N = 512, BURST = 1024 };
typedef struct {
    const clap_plugin_t *p;
    clap_id level_id;
    int key;
    float gain;
    pthread_barrier_t *barrier;
    Meter first, steady, control, trap;
    float output[2][N];
} Job;

static void *run(void *arg) {
    Job *j = arg;
    const clap_plugin_t *p = j->p;
    float dry[2][N], wet[2][N];
    float *input[] = {dry[0], dry[1]}, *output[] = {wet[0], wet[1]};
    clap_audio_buffer_t src = {.data32 = input, .channel_count = 2};
    clap_audio_buffer_t dst = {.data32 = output, .channel_count = 2};
    clap_event_note_t on = note(17, CLAP_EVENT_NOTE_ON, j->key, 1);
    clap_event_note_t ignored = note(50, CLAP_EVENT_NOTE_OFF, j->key, 0);
    ignored.channel = 3;
    clap_event_note_t choke = note(380, CLAP_EVENT_NOTE_CHOKE, -1, 0);
    clap_event_param_value_t mute = level(257, j->level_id, 0);
    clap_event_param_value_t unmute = level(320, j->level_id, j->gain);
    const clap_event_header_t *list[BURST + 5];
    list[0] = &on.header;
    list[1] = &ignored.header;
    list[2] = &mute.header;
    list[3] = &unmute.header;
    list[4] = &choke.header;
    Events events = {list, 5, 0};
    clap_input_events_t in = {&events, size, get};
    clap_process_t b = {.steady_time = -1, .frames_count = N, .audio_inputs = &src, .audio_outputs = &dst,
        .audio_inputs_count = 1, .audio_outputs_count = 1, .in_events = &in};
    for (int k = 0; k < N; k++) { dry[0][k] = 0.125f; dry[1][k] = -0.375f; }
    pthread_barrier_wait(j->barrier);
    begin(&j->control);
    bool started = p->start_processing(p);
    end(&j->control, N);
    CHECK(started);
    begin(&j->first);
    clap_process_status result = p->process(p, &b);
    end(&j->first, N);
    CHECK(result == CLAP_PROCESS_CONTINUE && events.read == 5);
    float peak = 0;
    for (int i = 0; i < N; i++) {
        float x = wet[0][i] - dry[0][i];
        CHECK(isfinite(x) && fabsf(x - (wet[1][i] - dry[1][i])) < 1e-6f);
        if (i <= 17 || (i >= 257 && i < 320) || i >= 380) CHECK(x == 0);
        if (i == 18 || i == 320) CHECK(x != 0);
        if (fabsf(x) > peak) peak = fabsf(x);
    }
    CHECK(fabsf(peak - j->gain) < 0.001f);
    memcpy(j->output, wet, sizeof wet);

    // Every pair is a same-frame on/off; the final note must win. Reproduce
    // the first output exactly with each legal alias layout.
    clap_event_note_t pulse = note(17, CLAP_EVENT_NOTE_ON, 36, 0.5);
    clap_event_note_t off = note(17, CLAP_EVENT_NOTE_OFF, 36, 0);
    memmove(list + BURST, list, 5 * sizeof *list);
    for (int i = 0; i < BURST; i++) list[i] = i % 2 ? &off.header : &pulse.header;
    events.count += BURST;
    for (unsigned mode = 0; mode < 3; mode++) {
        begin(&j->control);
        p->reset(p);
        end(&j->control, N);
        events.read = 0;
        output[0] = mode == 2 ? dry[1] : dry[0];
        output[1] = mode == 2 ? dry[0] : mode == 1 ? wet[1] : dry[1];
        begin(&j->steady);
        result = p->process(p, &b);
        end(&j->steady, N);
        CHECK(result == CLAP_PROCESS_CONTINUE && events.read == events.count);
        CHECK(!memcmp(j->output[0], output[0], sizeof wet[0]));
        CHECK(!memcmp(j->output[1], output[1], sizeof wet[1]));
        for (int k = 0; k < N; k++) { dry[0][k] = 0.125f; dry[1][k] = -0.375f; }
    }
    output[0] = wet[0];
    output[1] = wet[1];
    on.header.time = 0;
    events.data = list + BURST;
    events.count = 1;
    static const unsigned sizes[] = {1, 7, 31, 64, 113, 128, 257, 512};
    pthread_barrier_wait(j->barrier);
    for (int k = 0; k < 256; k++) {
        b.frames_count = sizes[k % 8];
        begin(&j->steady);
        result = p->process(p, &b);
        end(&j->steady, b.frames_count);
        CHECK(result == CLAP_PROCESS_CONTINUE);
        b.in_events = NULL;
        for (unsigned i = 0; i < b.frames_count; i++) {
            CHECK(isfinite(wet[0][i]) && fabsf(wet[0][i] - dry[0][i]) <= j->gain + 1e-6f);
            CHECK(fabsf(wet[0][i] - wet[1][i] - 0.5f) < 1e-6f);
        }
    }
    CHECK(p->process(p, NULL) == CLAP_PROCESS_ERROR);
    output[1] = NULL;
    CHECK(p->process(p, &b) == CLAP_PROCESS_ERROR);
    output[1] = output[0] + 1;
    CHECK(p->process(p, &b) == CLAP_PROCESS_ERROR);
    output[1] = wet[1];
    b.in_events = &in;
    on.header.time = N;
    CHECK(p->process(p, &b) == CLAP_PROCESS_ERROR);
    p->reset(p);
    on.header.time = 0;
    on.header.size = sizeof(clap_event_header_t);
    CHECK(p->process(p, &b) == CLAP_PROCESS_ERROR);
    p->reset(p);
    on.header.size = sizeof on;
    clap_event_note_t short_note = note(16, CLAP_EVENT_NOTE_OFF, j->key, 0);
    short_note.header.size = sizeof(clap_event_header_t);
    clap_event_param_value_t silence = level(8, j->level_id, 0);
    const clap_event_header_t *late[] = {&on.header, &silence.header, &short_note.header};
    events.data = late;
    events.count = 3;
    CHECK(p->process(p, &b) == CLAP_PROCESS_ERROR);
    CHECK(wet[0][1] > dry[0][1] && wet[0][9] == dry[0][9]);
    events.count = 1;
    CHECK(p->process(p, &b) == CLAP_PROCESS_ERROR);
    p->reset(p);
    CHECK(p->process(p, &b) == CLAP_PROCESS_CONTINUE && wet[0][1] > dry[0][1]);
    // A representable but out-of-domain key reaches the checked Blood
    // export after a partial block. A valid call cannot resume a failed
    // instance; reset must both clear the fault and discard partial state.
    p->reset(p);
    on.header.time = 16;
    on.key = 128;
    begin(&j->trap);
    result = p->process(p, &b);
    end(&j->trap, N);
    CHECK(result == CLAP_PROCESS_ERROR);
    on.key = j->key;
    CHECK(p->process(p, &b) == CLAP_PROCESS_ERROR);
    p->reset(p);
    CHECK(p->process(p, &b) == CLAP_PROCESS_CONTINUE);
    CHECK(wet[0][15] == dry[0][15] && wet[0][17] > dry[0][17]);
    begin(&j->control);
    p->stop_processing(p);
    end(&j->control, N);
    return NULL;
}

int main(int argc, char **argv) {
    CHECK(argc == 2);
    verify_meter();
    Preset preset[2] = {0};
    float reference[2][2][N];
    bool safe = true;
    for (int reload = 0; reload < 2; reload++) {
        void *lib = dlopen(argv[1], RTLD_LOCAL | RTLD_NOW);
        if (!lib) fprintf(stderr, "%s\n", dlerror());
        CHECK(lib);
        const clap_plugin_entry_t *entry = dlsym(lib, "clap_entry");
        CHECK(entry && clap_version_is_compatible(entry->clap_version));
        CHECK(entry->init(argv[1]) && entry->init(argv[1]));
        CHECK(!entry->get_factory("unknown"));
        const clap_plugin_factory_t *f = entry->get_factory(CLAP_PLUGIN_FACTORY_ID);
        CHECK(f && f->get_plugin_count(f) == 1 && !f->get_plugin_descriptor(f, 1));
        const clap_plugin_descriptor_t *d = f->get_plugin_descriptor(f, 0);
        CHECK(d && !f->create_plugin(f, NULL, d->id) && !f->create_plugin(f, &host, "unknown"));
        pthread_barrier_t gate;
        CHECK(!pthread_barrier_init(&gate, NULL, 2));
        Job jobs[2] = {{.key = 69, .gain = 0.5f}, {.key = 81, .gain = 0.125f}};
        for (int i = 0; i < 2; i++) {
            Job *j = &jobs[i];
            j->p = f->create_plugin(f, &host, d->id);
            j->level_id = configure(j->p, j->gain, &preset[i], reload);
            j->barrier = &gate;
        }
        for (int restart = 0; restart < 2; restart++) {
            pthread_t threads[2];
            for (int i = 0; i < 2; i++) {
                Job *j = &jobs[i];
                if (restart) CHECK(j->p->activate(j->p, 48000, 1, N));
                j->control = j->first = j->steady = j->trap = (Meter){0};
                CHECK(!pthread_create(&threads[i], NULL, run, j));
            }
            for (int i = 0; i < 2; i++) {
                Job *j = &jobs[i];
                CHECK(!pthread_join(threads[i], NULL));
                j->p->deactivate(j->p);
                if (!reload && !restart) memcpy(reference[i], j->output, sizeof j->output);
                else CHECK(!memcmp(reference[i], j->output, sizeof j->output));
                printf("load=%d restart=%d instance=%d\n", reload, restart, i);
                safe &= report("clap.start/reset/stop", j->control);
                safe &= report("clap.first", j->first);
                safe &= report("clap.steady", j->steady);
                safe &= report("clap.trap/rejected", j->trap);
            }
        }
        for (int i = 0; i < 2; i++) jobs[i].p->destroy(jobs[i].p);
        CHECK(!pthread_barrier_destroy(&gate));
        entry->deinit();
        entry->deinit();
        CHECK(!dlclose(lib));
        CHECK(!dlopen(argv[1], RTLD_NOLOAD | RTLD_NOW));
    }
    printf("clap.functional=pass unloads=2 concurrent_instances=2 burst=%d realtime=%s\n",
           BURST + 5, safe ? "pass" : "BLOCKED");
    return safe ? 0 : 2;
}
