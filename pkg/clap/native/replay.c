/* Detached, offline CLAP host for tools/check-clap-chain.py. No engine linkage.
 * stdin: timing, events, optional interleaved bus input, then each device's
 * ID and raw state. stdout: the post-chain stereo float tap. */
#include <clap/clap.h>
#include <dlfcn.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define REQUIRE(test) do { if (!(test)) { \
    fprintf(stderr, "replay: device %u: %s failed\n", device, #test); exit(1); \
} } while (0)

static unsigned device;

enum { TEMPO, RELEASE, ATTACK, VOLUME };
typedef struct {
    uint32_t frame, kind;
    int32_t id;
    int16_t channel, key;
    double value;
} point;

typedef union {
    clap_event_header_t header;
    clap_event_note_t note;
    clap_event_note_expression_t expression;
    clap_event_transport_t transport;
} event;

typedef struct {
    event *items;
    uint32_t count;
} batch;

static uint32_t CLAP_ABI size(const clap_input_events_t *list) {
    return ((batch *)list->ctx)->count;
}

static const clap_event_header_t *CLAP_ABI get(const clap_input_events_t *list, uint32_t i) {
    batch *b = list->ctx;
    return i < b->count ? &b->items[i].header : NULL;
}

static bool CLAP_ABI discard(const clap_output_events_t *list, const clap_event_header_t *e) {
    (void)list;
    (void)e;
    return true;
}

static const void *CLAP_ABI extension(const clap_host_t *host, const char *id) {
    (void)host;
    (void)id;
    return NULL;
}

static void CLAP_ABI request(const clap_host_t *host) { (void)host; }

static const clap_host_t host = {
    .clap_version = CLAP_VERSION, .name = "BMZ chain replay", .version = "1",
    .get_extension = extension, .request_restart = request,
    .request_process = request, .request_callback = request,
};

static void read_exact(void *data, size_t n) {
    REQUIRE(fread(data, 1, n, stdin) == n);
}

static uint32_t number(void) {
    uint32_t value;
    read_exact(&value, sizeof value);
    return value;
}

static int64_t CLAP_ABI read_state(const clap_istream_t *stream, void *data, uint64_t n) {
    uint32_t *left = stream->ctx;
    if (n > *left) n = *left;
    if (!n) return 0;
    read_exact(data, n);
    *left -= n;
    return (int64_t)n;
}

static const clap_plugin_t *load(const clap_plugin_factory_t *factory) {
    char id[256];
    uint32_t length = number();
    REQUIRE(length && length < sizeof id);
    read_exact(id, length);
    id[length] = 0;
    const clap_plugin_t *p = factory->create_plugin(factory, &host, id);
    REQUIRE(p && !strcmp(p->desc->id, id) && p->init(p));
    const clap_plugin_state_t *state = p->get_extension(p, CLAP_EXT_STATE);
    uint32_t left = number();
    const clap_istream_t stream = {.ctx = &left, .read = read_state};
    REQUIRE(state && left && state->load(p, &stream) && !left);
    return p;
}

static clap_event_transport_t transport(double bpm, uint32_t offset) {
    return (clap_event_transport_t){
        .header = {.size = sizeof(clap_event_transport_t), .time = offset, .type = CLAP_EVENT_TRANSPORT},
        .flags = CLAP_TRANSPORT_IS_PLAYING | CLAP_TRANSPORT_HAS_TEMPO, .tempo = bpm,
    };
}

static event note_event(point q, uint32_t offset) {
    if (q.kind == VOLUME) {
        return (event){.expression = {
            .header = {.size = sizeof(clap_event_note_expression_t), .time = offset,
                       .type = CLAP_EVENT_NOTE_EXPRESSION},
            .expression_id = CLAP_NOTE_EXPRESSION_VOLUME, .note_id = q.id,
            .channel = q.channel, .key = q.key, .value = q.value,
        }};
    }
    REQUIRE(q.kind == ATTACK || q.kind == RELEASE);
    return (event){.note = {
        .header = {.size = sizeof(clap_event_note_t), .time = offset,
                   .type = q.kind == ATTACK ? CLAP_EVENT_NOTE_ON : CLAP_EVENT_NOTE_OFF},
        .note_id = q.id, .channel = q.channel, .key = q.key, .velocity = q.value,
    }};
}

enum { MAX_BLOCK = 4096, MAX_CYCLE = 16 };
typedef struct {
    uint32_t rate, frames, cycle, blocks[MAX_CYCLE], count;
    point *points;
    batch events;
    float *pcm;
} channel;

static void play(channel *c, const clap_plugin_t *p, bool instrument) {
    const clap_plugin_audio_ports_t *ports = p->get_extension(p, CLAP_EXT_AUDIO_PORTS);
    REQUIRE(ports && ports->count(p, false) == 1);
    uint32_t inputs = ports->count(p, true);
    REQUIRE(instrument ? inputs == 0 : (inputs == 1 || inputs == 2));
    REQUIRE(p->activate(p, c->rate, 1, MAX_BLOCK) && p->start_processing(p));
    float in[2][MAX_BLOCK], out[2][MAX_BLOCK], silence[MAX_BLOCK] = {0};
    clap_audio_buffer_t source[] = {
        {.data32 = (float *[]){in[0], in[1]}, .channel_count = 2},
        {.data32 = (float *[]){silence, silence}, .channel_count = 2, .constant_mask = 3},
    };
    clap_audio_buffer_t sink = {.data32 = (float *[]){out[0], out[1]}, .channel_count = 2};
    const clap_input_events_t events = {.ctx = &c->events, .size = size, .get = get};
    const clap_output_events_t outputs = {.try_push = discard};
    uint32_t next = 1, block = 0;
    double bpm = c->points[0].value;
    for (uint32_t at = 0; at < c->frames;) {
        uint32_t n = c->blocks[block++ % c->cycle];
        if (n > c->frames - at) n = c->frames - at;
        clap_event_transport_t clock = transport(bpm, 0);
        c->events.count = 0;
        while (next < c->count && c->points[next].frame < at + n) {
            point q = c->points[next++];
            REQUIRE(q.frame >= at);
            if (q.kind == TEMPO) {
                bpm = q.value;
                if (q.frame == at) clock = transport(bpm, 0);
                else c->events.items[c->events.count++].transport = transport(bpm, q.frame - at);
            } else if (instrument) {
                c->events.items[c->events.count++] = note_event(q, q.frame - at);
            }
        }
        if (!instrument) {
            for (uint32_t i = 0; i < n; ++i) {
                in[0][i] = c->pcm[2 * (at + i)];
                in[1][i] = c->pcm[2 * (at + i) + 1];
            }
        }
        /* An unwritten output must fail, not reuse the previous block. */
        for (uint32_t i = 0; i < n; ++i) out[0][i] = out[1][i] = NAN;
        const clap_process_t process = {
            .steady_time = at, .frames_count = n, .transport = &clock,
            .audio_inputs = instrument ? NULL : source, .audio_inputs_count = inputs,
            .audio_outputs = &sink, .audio_outputs_count = 1,
            .in_events = &events, .out_events = &outputs,
        };
        REQUIRE(p->process(p, &process) != CLAP_PROCESS_ERROR);
        for (uint32_t i = 0; i < n; ++i) {
            REQUIRE(isfinite(out[0][i]) && isfinite(out[1][i]));
            c->pcm[2 * (at + i)] = out[0][i];
            c->pcm[2 * (at + i) + 1] = out[1][i];
        }
        at += n;
    }
    REQUIRE(next == c->count);
    p->stop_processing(p);
    p->deactivate(p);
    p->destroy(p);
}

int main(int argc, char **argv) {
    REQUIRE(argc == 2);
    void *module = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    if (!module) { fprintf(stderr, "%s\n", dlerror()); return 1; }
    const clap_plugin_entry_t *entry = dlsym(module, "clap_entry");
    REQUIRE(entry && clap_version_is_compatible(entry->clap_version) && entry->init(argv[1]));
    const clap_plugin_factory_t *factory = entry->get_factory(CLAP_PLUGIN_FACTORY_ID);
    REQUIRE(factory);

    channel c;
    c.rate = number();
    c.frames = number();
    c.cycle = number();
    REQUIRE(c.rate && c.frames && c.frames < UINT32_MAX / 2 && c.cycle && c.cycle <= MAX_CYCLE);
    for (uint32_t i = 0; i < c.cycle; ++i) {
        c.blocks[i] = number();
        REQUIRE(c.blocks[i] && c.blocks[i] <= MAX_BLOCK);
    }
    c.count = number();
    REQUIRE(c.count);
    c.points = malloc(c.count * sizeof(point));
    c.events.items = malloc(c.count * sizeof(event));
    size_t bytes = 2 * sizeof(float) * c.frames;
    c.pcm = malloc(bytes);
    REQUIRE(c.points && c.events.items && c.pcm);
    read_exact(c.points, c.count * sizeof(point));
    REQUIRE(c.points[0].kind == TEMPO && c.points[0].frame == 0);
    bool instrument = number() != 0;
    if (!instrument) read_exact(c.pcm, bytes);
    uint32_t devices = number();
    REQUIRE(devices);
    for (device = 0; device < devices; ++device) {
        play(&c, load(factory), instrument && device == 0);
    }
    REQUIRE(getchar() == EOF && !ferror(stdin));
    entry->deinit();
    dlclose(module);
    REQUIRE(fwrite(c.pcm, 1, bytes, stdout) == bytes && fflush(stdout) == 0);
    free(c.pcm);
    free(c.events.items);
    free(c.points);
    return 0;
}
