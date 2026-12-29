#define _POSIX_C_SOURCE 200809L
#include "check.h"
#include <math.h>
#include <string.h>

enum { FIRST, STEADY, FLUSH, RESET, START_STOP, METERS };
static Meter totals[METERS];
struct Audio {
    Fixture *f;
    Scenario scenario;
    pthread_barrier_t *barrier;
    Meter meters[METERS];
    uint32_t latency;
    float dry[2][BLOCK], key[2][BLOCK], wet[2][BLOCK];
    clap_process_t block;
};

typedef struct Events {
    const clap_event_header_t **items;
    uint32_t count;
    const clap_plugin_t *reenter;
    const clap_process_t *nested;
    const clap_input_events_t *flush;
    bool reset_after_flush;
    struct Events *next;
    bool reject;
} Events;

// The host's event callback runs inside the processing gate. Re-enter there
// to force a busy block deterministically, without a private plugin export,
// a scheduler race or an artificial engine. Only the outer call is metered.
static uint32_t size(const clap_input_events_t *in) {
    Events *e = in->ctx;
    if (e->reenter) {
        const clap_plugin_t *p = e->reenter;
        e->reenter = NULL;
        if (e->nested) {
            clap_process_t block = *e->nested;
            clap_input_events_t input = *block.in_events;
            block.in_events = &input;
            float **out = block.audio_outputs->data32;
            for (Events *batch = input.ctx; batch; batch = batch->next) {
                input.ctx = batch;
                for (uint32_t i = 0; i < block.frames_count; i++) out[0][i] = out[1][i] = NAN;
                CHECK(p->process(p, &block) == (batch->reject ? CLAP_PROCESS_ERROR : CLAP_PROCESS_CONTINUE));
                for (uint32_t i = 0; i < block.frames_count; i++) CHECK(out[0][i] == 0 && out[1][i] == 0);
            }
        } else if (e->flush) {
            const clap_plugin_params_t *params = p->get_extension(p, CLAP_EXT_PARAMS);
            params->flush(p, e->flush, NULL);
            if (e->reset_after_flush) p->reset(p);
        } else p->reset(p);
    }
    return e->count;
}
static const clap_event_header_t *get(const clap_input_events_t *in, uint32_t index) {
    Events *e = in->ctx;
    CHECK(index < e->count);
    return e->items[index];
}
static bool accept(const clap_output_events_t *out, const clap_event_header_t *event) {
    (void)out;
    CHECK(event && event->size >= sizeof *event);
    return true;
}
static const clap_output_events_t output = {.try_push = accept};
#define HEADER(kind, event, offset) {.type = kind, .size = sizeof(event), .time = offset}
#define EVENTS(...) &(Events){.items = (const clap_event_header_t *[]){__VA_ARGS__}, \
    .count = sizeof((const clap_event_header_t *[]){__VA_ARGS__}) / sizeof(const clap_event_header_t *)}
static clap_event_param_value_t param(uint32_t at, clap_id id, double value) {
    return (clap_event_param_value_t){.header = HEADER(CLAP_EVENT_PARAM_VALUE, clap_event_param_value_t, at),
        .note_id = -1, .channel = -1, .key = -1, .port_index = -1, .param_id = id, .value = value};
}
static clap_event_midi_t midi(uint8_t status, uint8_t key, uint8_t v) {
    return (clap_event_midi_t){.header = HEADER(CLAP_EVENT_MIDI, clap_event_midi_t, 0), .data = {status, key, v}};
}
static clap_event_midi2_t ump(uint32_t hi, uint32_t lo) {
    return (clap_event_midi2_t){.header = HEADER(CLAP_EVENT_MIDI2, clap_event_midi2_t, 0), .data = {hi, lo}};
}
static void reset(Audio *a) {
    begin(&a->meters[RESET]);
    a->f->p->reset(a->f->p);
    end(&a->meters[RESET], BLOCK);
}
static void flush(Audio *a, clap_id id, double value) {
    clap_event_param_value_t change = param(0, id, value);
    clap_input_events_t in = {EVENTS(&change.header), size, get};
    begin(&a->meters[FLUSH]);
    a->f->params->flush(a->f->p, &in, &output);
    end(&a->meters[FLUSH], BLOCK);
}
static float render(Audio *a, Events *events) {
    clap_input_events_t in = {events ? events : &(Events){0}, size, get};
    a->block.in_events = &in;
    uint32_t frames = a->block.frames_count;
    for (unsigned i = 0; i < frames; i++) a->wet[0][i] = a->wet[1][i] = NAN;
    Meter *m = &a->meters[a->meters[FIRST].calls ? STEADY : FIRST];
    begin(m);
    clap_process_status status = a->f->p->process(a->f->p, &a->block);
    end(m, frames);
    a->block.in_events = NULL;
    CHECK(status == (events && events->reject ? CLAP_PROCESS_ERROR : CLAP_PROCESS_CONTINUE));
    float peak = 0;
    for (unsigned ch = 0; ch < 2; ch++) {
        for (unsigned i = 0; i < frames; i++) {
            float x = a->wet[ch][i];
            CHECK(isfinite(x));
            if (fabsf(x) > peak) peak = fabsf(x);
        }
    }
    return peak;
}

static float busy(Audio *a, Events *events) {
    float silence[2][BLOCK];
    float *channels[] = {silence[0], silence[1]};
    clap_audio_buffer_t out = {.data32 = channels, .channel_count = 2};
    clap_input_events_t in = {events, size, get};
    clap_process_t nested = a->block;
    nested.audio_outputs = &out;
    nested.in_events = &in;
    Events outer = {.reenter = a->f->p, .nested = events ? &nested : NULL};
    float peak = render(a, &outer);
    CHECK(!outer.reenter);
    return peak;
}
static float ring_out(Audio *a) {
    // The default studio release lasts 180 ms; a held sustain is still audible.
    for (int i = 0; i < 20; i++) render(a, NULL);
    return render(a, NULL);
}
static void dense(Audio *a, const clap_event_note_t *on, const clap_event_note_t *off) {
    clap_event_note_t next = *on;
    next.note_id++;
    next.key = 60;
    clap_event_note_expression_t tune = {.header = HEADER(CLAP_EVENT_NOTE_EXPRESSION, tune, 0),
        .expression_id = CLAP_NOTE_EXPRESSION_TUNING, .note_id = next.note_id,
        .channel = -1, .key = -1, .value = 12};
    clap_event_note_expression_t pressure = tune;
    pressure.expression_id = CLAP_NOTE_EXPRESSION_PRESSURE;
    pressure.note_id = on->note_id;
    pressure.value = 0.5;
    clap_event_param_value_t square = param(0, 3, 1), sine = param(0, 3, 2);

    // A reference attack and its continuation catch both missing events
    // and duplicate replay. Only the second, retuned note should sound.
    float attack[2][BLOCK], held[2][BLOCK];
    reset(a);
    CHECK(render(a, EVENTS(&next.header, &tune.header)) > 0.01f);
    memcpy(attack, a->wet, sizeof attack);
    render(a, NULL);
    memcpy(held, a->wet, sizeof held);
    reset(a);
    flush(a, 3, 0);
    const clap_event_header_t *burst[BMZ_DEFERRED + 1];
    burst[0] = &on->header;
    burst[1] = &square.header;
    for (unsigned i = 2; i < BMZ_DEFERRED - 3; i++) burst[i] = &pressure.header;
    burst[BMZ_DEFERRED - 3] = &next.header;
    burst[BMZ_DEFERRED - 2] = &tune.header;
    burst[BMZ_DEFERRED - 1] = &sine.header;
    burst[BMZ_DEFERRED] = &off->header;
    unsigned half = BMZ_DEFERRED / 2;
    Events second = {.items = burst + half, .count = BMZ_DEFERRED + 1 - half};
    Events first = {.items = burst, .count = half, .next = &second};
    CHECK(busy(a, &first) == 0);
    render(a, NULL);
    CHECK(!memcmp(attack, a->wet, sizeof attack));
    render(a, NULL);
    CHECK(!memcmp(held, a->wet, sizeof held));

    // Overflow must reject the *whole* failing block. Its final release
    // cannot be relied on. The earlier square target survives recovery,
    // the previous voice does not, and the following attack still plays.
    reset(a);
    CHECK(render(a, EVENTS(&square.header, &on->header)) > 0.01f);
    memcpy(attack, a->wet, sizeof attack);
    reset(a);
    CHECK(render(a, EVENTS(&sine.header, &next.header)) > 0.01f);
    for (unsigned i = 0; i < BMZ_DEFERRED; i++) burst[i] = &sine.header;
    next.header.type = CLAP_EVENT_NOTE_OFF;
    burst[BMZ_DEFERRED] = &next.header;
    Events *accepted = EVENTS(&square.header);
    Events rejected = {.items = burst, .count = BMZ_DEFERRED + 1, .reject = true, .next = EVENTS(&on->header)};
    accepted->next = &rejected;
    CHECK(busy(a, accepted) > 0);
    render(a, NULL);
    CHECK(!memcmp(attack, a->wet, sizeof attack));
    CHECK(render(a, EVENTS(&off->header)) > 0 && ring_out(a) == 0);

    // Even a release-only backlog is bounded. Releases for a different
    // address must not hide overflow or leave this key sounding forever.
    CHECK(render(a, EVENTS(&on->header)) > 0.01f);
    for (unsigned i = 0; i < BMZ_DEFERRED; i++) burst[i] = &next.header;
    Events extra = {.items = burst, .count = BMZ_DEFERRED, .reject = true};
    Events full = {.items = burst, .count = BMZ_DEFERRED, .next = &extra};
    CHECK(busy(a, &full) > 0);
    CHECK(render(a, NULL) == 0);
    flush(a, 3, 2);
}

static void deferred(Audio *a, clap_event_note_t *on) {
    clap_event_note_t off = *on;
    off.header.type = CLAP_EVENT_NOTE_OFF;
    off.velocity = 0;
    reset(a);
    CHECK(busy(a, EVENTS(&on->header)) == 0);
    CHECK(render(a, NULL) > 0);
    CHECK(busy(a, EVENTS(&off.header)) > 0);
    CHECK(ring_out(a) == 0);
    CHECK(render(a, EVENTS(&on->header)) > 0);
    CHECK(busy(a, NULL) > 0);
    CHECK(render(a, NULL) == 0);

    // Non-release traffic must not consume the last safe note-off slots.
    clap_event_midi_t mod = midi(0xb0, 1, 64);
    const clap_event_header_t *burst[BMZ_DEFERRED + 1];
    for (unsigned i = 0; i < BMZ_DEFERRED; i++) burst[i] = &mod.header;
    burst[BMZ_DEFERRED] = &off.header;
    CHECK(render(a, EVENTS(&on->header)) > 0);
    CHECK(busy(a, &(Events){.items = burst, .count = BMZ_DEFERRED + 1}) > 0);
    CHECK(ring_out(a) == 0);
    dense(a, on, &off);
    // Reset wins over earlier attacks, but not later ones.
    reset(a);
    CHECK(busy(a, EVENTS(&on->header)) == 0);
    CHECK(busy(a, NULL) > 0);
    CHECK(render(a, NULL) == 0);
    CHECK(busy(a, NULL) == 0);
    CHECK(render(a, EVENTS(&on->header)) > 0);
    CHECK(render(a, EVENTS(&off.header)) > 0 && ring_out(a) == 0);
}

// Count positive-going crossings. Verify the audible pitches, not just
// that each packet was consumed or produced nonzero audio.
static void pitch(Audio *a, Events *attack, unsigned expected) {
    reset(a);
    unsigned crossings = 0;
    float previous = 0;
    for (int block = 0; block < 6; block++) {
        CHECK(render(a, block ? NULL : attack) > 0.01f);
        for (int i = 0; i < BLOCK; i++) {
            float sample = a->wet[0][i];
            if (previous <= 0 && sample > 0) crossings++;
            previous = sample;
        }
    }
    CHECK(crossings + 1 >= expected && crossings <= expected + 1);
}
void instrument(Audio *a) {
    clap_event_note_t on = {.header = HEADER(CLAP_EVENT_NOTE_ON, on, 31), .key = 69, .note_id = 42, .velocity = 1};
    CHECK(render(a, EVENTS(&on.header)) > 0.01f);
    for (int i = 0; i < 31; i++) CHECK(a->wet[0][i] == 0 && a->wet[1][i] == 0);
    flush(a, 3, 2); // sine
    on.header.time = 0;
    clap_event_note_expression_t tune = {.header = HEADER(CLAP_EVENT_NOTE_EXPRESSION, tune, 0),
        .expression_id = CLAP_NOTE_EXPRESSION_TUNING, .note_id = 43, .key = -1, .channel = -1, .value = 12};
    pitch(a, EVENTS(&on.header, &tune.header), 28); // another note ID is unaffected
    tune.note_id = 42;
    pitch(a, EVENTS(&on.header, &tune.header), 56);
    clap_event_note_t choke = {.header = HEADER(CLAP_EVENT_NOTE_CHOKE, choke, 0),
        .key = -1, .note_id = -1, .port_index = -1, .channel = -1};
    // Rust routes a choke to a zero-velocity release. Match its actual
    // envelope, including the audible tail, not an instantaneous hard cut.
    CHECK(render(a, EVENTS(&choke.header)) > 0);
    float tail[2][BLOCK];
    memcpy(tail, a->wet, sizeof tail);
    CHECK(ring_out(a) == 0);
    pitch(a, EVENTS(&on.header, &tune.header), 56);
    clap_event_note_t release = on;
    release.header.type = CLAP_EVENT_NOTE_OFF;
    release.velocity = 0;
    render(a, EVENTS(&release.header));
    CHECK(!memcmp(tail, a->wet, sizeof tail));
    deferred(a, &on);
    // Stop before another process call: deactivation must commit pending
    // automation to the project, not discard it with the live voices.
    clap_event_param_value_t pending = param(0, 3, 1), last = param(0, 1, 1200);
    CHECK(busy(a, EVENTS(&pending.header, &last.header)) == 0);
}

void onset(Audio *a) {
    // Reopened at the last cutoff (1200 Hz), not the lane start (1800 Hz).
    // Run 1024 stopped frames, then attack on the same frame as the chase.
    clap_event_transport_t clock = {.header = HEADER(CLAP_EVENT_TRANSPORT, clock, 0),
        .flags = CLAP_TRANSPORT_HAS_TEMPO, .tempo = 120};
    a->block.transport = &clock;
    CHECK(render(a, NULL) == 0 && render(a, NULL) == 0);
    clock.flags |= CLAP_TRANSPORT_IS_PLAYING;
    clap_event_param_value_t first = param(0, 1, 1800);
    clap_event_note_t on = {.header = HEADER(CLAP_EVENT_NOTE_ON, on, 0), .key = 60, .note_id = 1, .velocity = 0.8};
    float attack[3][2][BLOCK];
    for (int i = 0; i < 3; i++) {
        CHECK(render(a, i ? NULL : EVENTS(&on.header, &first.header)) > 0.01f);
        memcpy(attack[i], a->wet, sizeof a->wet);
    }
    // The cold control has no lane events. Compare past the full glide
    // and filter decay, not just the steady portion of the note.
    reset(a);
    flush(a, 1, 1800);
    for (int i = 0; i < 3; i++) {
        render(a, i ? NULL : EVENTS(&on.header));
        CHECK(!memcmp(attack[i], a->wet, sizeof a->wet));
    }
}

void lane_replay(Audio *a) {
    clap_event_transport_t clock = {.header = HEADER(CLAP_EVENT_TRANSPORT, clock, 0),
        .flags = CLAP_TRANSPORT_HAS_BEATS_TIMELINE | CLAP_TRANSPORT_IS_PLAYING};
    a->block.transport = &clock;
    clap_event_note_t on = {.header = HEADER(CLAP_EVENT_NOTE_ON, on, 0), .key = 60, .note_id = 1, .velocity = 0.8};
    clap_event_param_value_t point = param(64, 1, 1800);
    float first[2][BLOCK];
    for (int i = 0; i < 2; i++) {
        // As observed in Bitwig: note-on at zero, first point 64 frames
        // later. The second pass starts after the cutoff ended at 1200.
        reset(a);
        CHECK(render(a, EVENTS(&on.header, &point.header)) > 0.01f);
        if (!i) memcpy(first, a->wet, sizeof first);
        else CHECK(!memcmp(first, a->wet, sizeof first));
        clap_event_param_value_t end = param(91, 1, 1200);
        render(a, EVENTS(&end.header));
        render(a, NULL);
    }
    // A seek into the middle must *not* inject the origin before its cue.
    reset(a);
    clock.song_pos_beats = 4 * CLAP_BEATTIME_FACTOR;
    CHECK(render(a, EVENTS(&on.header, &point.header)) > 0.01f);
    CHECK(memcmp(first, a->wet, sizeof first));
    flush(a, 1, 1200);
}

void drum_clock(Audio *a) {
    clap_event_transport_t clock = {.header = HEADER(CLAP_EVENT_TRANSPORT, clock, 0),
        .flags = CLAP_TRANSPORT_HAS_SECONDS_TIMELINE | CLAP_TRANSPORT_IS_PLAYING};
    a->block.transport = &clock;
    clap_event_note_t on = {.header = HEADER(CLAP_EVENT_NOTE_ON, on, 0), .key = 42, .note_id = 1, .velocity = 0.8};
    float hit[2][BLOCK], tail[2][BLOCK];
    CHECK(render(a, EVENTS(&on.header)) > 0.01f);
    memcpy(hit, a->wet, sizeof hit);
    clock.song_pos_seconds = BLOCK * CLAP_SECTIME_FACTOR / RATE;
    CHECK(render(a, NULL) > 0.01f);
    memcpy(tail, a->wet, sizeof tail);

    // Let the hit ring out. Loop without resetting the instance, then
    // jump while it is sounding: the clock seeds attacks, not tails.
    for (int i = 0; i < 24; i++) {
        clock.song_pos_seconds += BLOCK * CLAP_SECTIME_FACTOR / RATE;
        render(a, NULL);
    }
    clock.song_pos_seconds = 0;
    CHECK(render(a, EVENTS(&on.header)) > 0.01f);
    CHECK(!memcmp(hit, a->wet, sizeof hit));
    clock.song_pos_seconds = 5 * CLAP_SECTIME_FACTOR;
    render(a, NULL);
    CHECK(!memcmp(tail, a->wet, sizeof tail));

    // Bitwig's latency compensation puts time zero at offset 24. Round
    // the negative block origin down to a representable CLAP clock tick.
    reset(a);
    on.header.time = 24;
    clock.song_pos_seconds = -(24 * CLAP_SECTIME_FACTOR + RATE - 1) / RATE;
    CHECK(render(a, EVENTS(&on.header)) > 0.01f);
    for (int ch = 0; ch < 2; ch++)
        CHECK(!memcmp(hit[ch], a->wet[ch] + 24, (BLOCK - 24) * sizeof(float)));
}

typedef float WindTake[8][2][BLOCK];
static void wind_take(Audio *a, const clap_event_header_t *edge, WindTake take) {
    clap_event_note_t on = {.header = HEADER(CLAP_EVENT_NOTE_ON, on, 0), .key = 69, .note_id = 1, .velocity = 0.8};
    reset(a);
    for (int b = 0; b < 8; b++) {
        render(a, b == 0 ? EVENTS(&on.header) : b == 6 ? EVENTS(edge) : NULL);
        memcpy(take[b], a->wet, sizeof a->wet);
    }
    for (int ch = 0; ch < 2; ch++) {
        float peak = 0;
        for (int i = 0; i < BLOCK; i++) peak = fmaxf(peak, fabsf(take[7][ch][i]));
        CHECK(peak > 0);
    }
}

void woodwind(Audio *a) {
    // At frame 3073 the attack has settled. Cutting pressure to zero
    // and releasing with velocity 6/7 both drain the breath over 5 ms.
    clap_event_note_t off = {.header = HEADER(CLAP_EVENT_NOTE_OFF, off, 1),
        .key = 69, .note_id = 1, .velocity = 6.0 / 7.0};
    clap_event_note_expression_t pressure = {.header = HEADER(CLAP_EVENT_NOTE_EXPRESSION, pressure, 1),
        .expression_id = CLAP_NOTE_EXPRESSION_PRESSURE, .key = 69, .note_id = 1, .value = 0};
    WindTake reference, actual;
    wind_take(a, &pressure.header, reference);
    wind_take(a, &off.header, actual);
    CHECK(!memcmp(reference, actual, sizeof actual));

    off.velocity = 0;
    wind_take(a, &off.header, actual);
    CHECK(!memcmp(reference, actual, 6 * sizeof actual[0]) && memcmp(reference, actual, sizeof actual));
    clap_event_note_t choke = off;
    choke.header.type = CLAP_EVENT_NOTE_CHOKE;
    wind_take(a, &choke.header, reference);
    CHECK(!memcmp(reference, actual, sizeof actual));

    off.velocity = 109.0 / 127.0;
    clap_event_midi_t release = midi(0x80, 69, 109);
    release.header.time = 1;
    wind_take(a, &off.header, reference);
    wind_take(a, &release.header, actual);
    CHECK(!memcmp(reference, actual, sizeof actual));
}

void midi_controls(Audio *a) {
    clap_event_midi_t start = midi(0x90, 69, 127), pedal = midi(0xb0, 64, 127), off = midi(0x90, 69, 0);
    pitch(a, EVENTS(&start.header), 28);
    render(a, EVENTS(&pedal.header, &off.header));
    CHECK(ring_out(a) > 0.01f);
    pedal.data[2] = 0;
    render(a, EVENTS(&pedal.header));
    CHECK(ring_out(a) == 0);

    clap_event_midi_t msb = midi(0xb0, 101, 0), lsb = midi(0xb0, 100, 0), range = midi(0xb0, 6, 12);
    clap_event_midi_t wheel = midi(0xe0, 0, 96); // +1/2 of a 12-semitone range
    pitch(a, EVENTS(&msb.header, &lsb.header, &range.header, &wheel.header, &start.header), 40);
    clap_event_midi2_t bend = ump(0x40200000, 12u << 25), half = ump(0x40e00000, 0xc0000000);
    clap_event_midi2_t strike = ump(0x40904500, 0xffff0000), pressure = ump(0x40a04500, 0x80000000);
    pitch(a, EVENTS(&bend.header, &half.header, &strike.header, &pressure.header), 40);
}

static void input(Audio *a, float left, float right) {
    for (int i = 0; i < BLOCK; i++) { a->dry[0][i] = left; a->dry[1][i] = right; }
}
static void check_gain(Audio *a, int i, float factor) {
    for (int ch = 0; ch < 2; ch++) CHECK(fabsf(a->wet[ch][i] - a->dry[ch][i] * factor) < 2e-6f);
}
static void transport_gain(Audio *a) {
    clap_event_transport_t clock = {.header = HEADER(CLAP_EVENT_TRANSPORT, clock, 0),
        .flags = CLAP_TRANSPORT_HAS_BEATS_TIMELINE};
    a->block.transport = &clock;
    clap_event_transport_t start = clock;
    start.flags |= CLAP_TRANSPORT_IS_PLAYING;
    start.header.time = 37;
    start.song_pos_beats = 8 * CLAP_BEATTIME_FACTOR;
    clap_event_param_value_t first = param(37, 0, -12), change = param(0, 0, -24);
    render(a, EVENTS(&start.header, &first.header));
    check_gain(a, 36, powf(10, -6.0f / 20));
    check_gain(a, 37, powf(10, -12.0f / 20));

    // A new block is not a new playback. A rewind to beat zero is, even
    // if the lane happens to target a value we're already gliding toward.
    clock.flags = start.flags;
    clock.song_pos_beats = 9 * CLAP_BEATTIME_FACTOR;
    render(a, EVENTS(&change.header));
    check_gain(a, 0, powf(10, -12.0f / 20));
    check_gain(a, 480, powf(10, -18.0f / 20));
    clock.song_pos_beats = 0;
    render(a, EVENTS(&change.header));
    check_gain(a, 0, powf(10, -24.0f / 20));

    clock.flags &= ~CLAP_TRANSPORT_IS_PLAYING;
    render(a, NULL);
    clock.flags |= CLAP_TRANSPORT_IS_PLAYING;
    change.value = -6;
    change.header.flags = CLAP_EVENT_IS_LIVE;
    render(a, EVENTS(&change.header));
    check_gain(a, 0, powf(10, -24.0f / 20));
    render(a, NULL);
    check_gain(a, BLOCK - 1, powf(10, -6.0f / 20));
    a->block.transport = NULL;
}
void automation(Audio *a) {
    input(a, 0.5f, -0.25f);
    clap_event_param_value_t invert = param(17, 1, 1), normal = param(119, 1, 0);
    render(a, EVENTS(&invert.header, &normal.header));
    for (int i = 0; i < BLOCK; i++) check_gain(a, i, i >= 17 && i < 119 ? -1 : 1);
    clap_event_param_value_t change = param(83, 0, -24);
    float previous = 0.5f;
    for (int b = 0; b < 3; b++) {
        // Refresh the same target in the middle of the ramp. Its deadline
        // must not depend on the host's parameter update cadence.
        if (b == 1) change.header.time = 0;
        render(a, b == 2 ? NULL : EVENTS(&change.header));
        for (int i = 0; i < BLOCK; i++) {
            int t = b * BLOCK + i - 83;
            if (t < 0) check_gain(a, i, 1);
            if (t == 480) CHECK(fabsf(a->wet[0][i] - 0.5f * powf(10, -12.0f / 20)) < 0.001f);
            if (t >= 960) check_gain(a, i, powf(10, -24.0f / 20));
            CHECK(a->wet[0][i] <= previous && previous - a->wet[0][i] < 0.003f);
            previous = a->wet[0][i];
        }
    }
    flush(a, 0, -6);
    render(a, NULL);
    CHECK(fabsf(a->wet[0][0] - previous) < 0.001f && a->wet[0][BLOCK - 1] > previous);
    render(a, NULL);
    check_gain(a, BLOCK - 1, powf(10, -6.0f / 20));
    reset(a);
    render(a, NULL);
    check_gain(a, 0, powf(10, -6.0f / 20));
    transport_gain(a);

    // Re-entrant parameter flush under the process gate: keep the last
    // target, even across reset. Reset is never a factory-preset recall.
    clap_event_param_value_t phase = param(0, 1, 1), undo = param(0, 1, 0);
    clap_input_events_t nested = {EVENTS(&phase.header, &undo.header, &phase.header), size, get};
    Events outer = {.reenter = a->f->p, .flush = &nested, .reset_after_flush = true};
    render(a, &outer);
    check_gain(a, 0, powf(10, -6.0f / 20));
    render(a, NULL);
    check_gain(a, 0, -powf(10, -6.0f / 20));
    flush(a, 1, 0);
    render(a, NULL);
    check_gain(a, 0, powf(10, -6.0f / 20));

    // A contended flush is void, so the process enclosing it must report
    // overflow and silence its output. No prefix may change the next block.
    const clap_event_header_t *burst[BMZ_DEFERRED + 1];
    for (unsigned i = 0; i <= BMZ_DEFERRED; i++) burst[i] = &phase.header;
    nested.ctx = &(Events){.items = burst, .count = BMZ_DEFERRED + 1};
    Events failed = {.reenter = a->f->p, .flush = &nested, .reject = true};
    CHECK(render(a, &failed) == 0);
    render(a, NULL);
    check_gain(a, 0, powf(10, -6.0f / 20));

    const clap_plugin_t *p = a->f->p;
    clap_process_t bad = a->block;
    bad.frames_count = BLOCK + 1;
    CHECK(p->process(p, &bad) == CLAP_PROCESS_ERROR);
    bad.frames_count = BLOCK;
    bad.audio_outputs[0].data32[1] = NULL;
    CHECK(p->process(p, &bad) == CLAP_PROCESS_ERROR);
    bad.audio_outputs[0].data32[1] = a->wet[1];
}
void gain(Audio *a) {
    input(a, 0.25f, -0.5f);
    float scale = powf(10, -12.0f / 20);
    const uint32_t sizes[] = {BLOCK, 1, 7, 113, 256, 511};
    for (unsigned i = 0; i < sizeof sizes / sizeof *sizes; i++) {
        a->block.frames_count = sizes[i];
        render(a, NULL);
        for (unsigned k = 0; k < sizes[i]; k++) check_gain(a, k, scale);
    }
    input(a, 1e-40f, -1e-40f);
    CHECK(render(a, NULL) == 0);
    a->block.frames_count = BLOCK;
    const clap_plugin_t *p = a->f->p;
    clap_audio_buffer_t out = {.channel_count = 2};
    clap_process_t io = a->block;
    io.audio_outputs = &out;
    for (unsigned layout = 0; layout < 4; layout++) {
        input(a, 0.25f, -0.5f);
        float *pair[] = {layout == 1 ? a->dry[1] : layout == 3 ? a->key[0] : a->dry[0],
                         layout == 1 ? a->dry[0] : layout == 2 ? a->wet[1] : a->dry[1]};
        out.data32 = pair;
        begin(&a->meters[STEADY]);
        clap_process_status status = p->process(p, &io);
        end(&a->meters[STEADY], BLOCK);
        CHECK(status == CLAP_PROCESS_CONTINUE);
        for (int i = 0; i < BLOCK; i++) {
            CHECK(fabsf(pair[0][i] - 0.25f * scale) < 2e-6f);
            CHECK(fabsf(pair[1][i] + 0.5f * scale) < 2e-6f);
        }
    }
    float *shifted[] = {a->dry[0] + 1, a->wet[1]};
    out.data32 = shifted;
    io.frames_count--;
    CHECK(p->process(p, &io) == CLAP_PROCESS_ERROR);
}
void compressor(Audio *a) {
    input(a, 0.03125f, -0.0625f);
    render(a, NULL);
    check_gain(a, BLOCK - 1, 1);
    for (int i = 0; i < BLOCK; i++) a->key[1][i] = 1;
    render(a, NULL);
    render(a, NULL);
    CHECK(a->wet[0][BLOCK - 1] > 0 && a->wet[0][BLOCK - 1] < 0.01f);
    CHECK(a->wet[1][BLOCK - 1] == -2 * a->wet[0][BLOCK - 1]);
    reset(a);
    memset(a->key, 0, sizeof a->key);
    render(a, NULL);
    check_gain(a, 0, 1);
}
void limiter(Audio *a) {
    CHECK(a->latency < BLOCK);
    a->dry[0][0] = 0.125f;
    a->dry[1][0] = -0.25f;
    render(a, NULL);
    for (unsigned i = 0; i < BLOCK; i++) {
        CHECK(a->wet[0][i] == (i == a->latency ? 0.125f : 0));
        CHECK(a->wet[1][i] == (i == a->latency ? -0.25f : 0));
    }
    input(a, 0, 0);
    a->dry[0][BLOCK - 1] = 0.25f;
    render(a, NULL);
    reset(a);
    input(a, 0, 0);
    CHECK(render(a, NULL) == 0);
}
void delay(Audio *a) {
    // 1/128 beat is 150 frames at 150 BPM. At frame 200 change the read
    // distance to 300 frames: the same impulse must be read a second time.
    clap_event_transport_t clock = {.header = HEADER(CLAP_EVENT_TRANSPORT, clock, 0),
        .flags = CLAP_TRANSPORT_HAS_TEMPO | CLAP_TRANSPORT_HAS_BEATS_TIMELINE |
                 CLAP_TRANSPORT_HAS_SECONDS_TIMELINE | CLAP_TRANSPORT_IS_PLAYING,
        .tempo = 150, .song_pos_beats = 10 * CLAP_BEATTIME_FACTOR, .song_pos_seconds = 4 * CLAP_SECTIME_FACTOR};
    clap_event_transport_t slower = {.header = HEADER(CLAP_EVENT_TRANSPORT, slower, 200),
        .flags = CLAP_TRANSPORT_HAS_TEMPO | CLAP_TRANSPORT_IS_PLAYING, .tempo = 75};
    a->block.transport = &clock;
    a->dry[0][0] = 0.5f;
    render(a, EVENTS(&slower.header));
    for (int i = 0; i < BLOCK; i++) CHECK(fabsf(a->wet[0][i] - (i == 150 || i == 300 ? 0.5f : 0)) < 1e-5f);
    a->block.transport = NULL;
    render(a, NULL);
    CHECK(a->wet[0][150] == 0 && fabsf(a->wet[0][300] - 0.5f) < 1e-5f);
    input(a, 0, 0);
    a->dry[0][BLOCK - 1] = 1;
    render(a, NULL);
    reset(a);
    input(a, 0, 0);
    CHECK(render(a, NULL) == 0);
}

static void *run(void *arg) {
    Audio *a = arg;
    const clap_plugin_t *p = a->f->p;
    float *main[] = {a->dry[0], a->dry[1]}, *side[] = {a->key[0], a->key[1]}, *out[] = {a->wet[0], a->wet[1]};
    clap_audio_buffer_t inputs[] = {{.data32 = main, .channel_count = 2}, {.data32 = side, .channel_count = 2}};
    clap_audio_buffer_t dst = {.data32 = out, .channel_count = 2};
    a->block = (clap_process_t){.steady_time = -1, .frames_count = BLOCK,
        .audio_inputs = a->f->instrument ? NULL : inputs, .audio_inputs_count = a->f->instrument ? 0 : 2,
        .audio_outputs = &dst, .audio_outputs_count = 1, .out_events = &output};
    if (a->barrier) pthread_barrier_wait(a->barrier);
    begin(&a->meters[START_STOP]);
    bool started = p->start_processing(p);
    end(&a->meters[START_STOP], BLOCK);
    CHECK(started);
    a->scenario(a);
    begin(&a->meters[START_STOP]);
    p->stop_processing(p);
    end(&a->meters[START_STOP], BLOCK);
    return NULL;
}
static pthread_barrier_t ready;
static pthread_t existing;
static Audio *first;
static bool waiting;
static void *host_audio(void *unused) {
    (void)unused;
    pthread_barrier_wait(&ready);
    pthread_barrier_wait(&ready);
    return run(first);
}
void start_host_audio(void) {
    waiting = true;
    CHECK(!pthread_barrier_init(&ready, NULL, 2));
    CHECK(!pthread_create(&existing, NULL, host_audio, NULL));
    pthread_barrier_wait(&ready);
}

void play(Fixture *f, Scenario scenario, Fixture *other, Scenario parallel) {
    Audio jobs[2] = {{.f = f, .scenario = scenario}, {.f = other, .scenario = parallel}};
    pthread_t threads[2];
    pthread_barrier_t barrier;
    unsigned count = other ? 2 : 1;
    if (other) CHECK(!pthread_barrier_init(&barrier, NULL, count));
    for (unsigned i = 0; i < count; i++) {
        Audio *a = &jobs[i];
        a->latency = a->f->latency->get(a->f->p);
        a->barrier = other ? &barrier : NULL;
        if (waiting) {
            waiting = false;
            first = a;
            threads[i] = existing;
            pthread_barrier_wait(&ready);
        } else CHECK(!pthread_create(&threads[i], NULL, run, a));
    }
    for (unsigned i = 0; i < count; i++) {
        CHECK(!pthread_join(threads[i], NULL));
        if (first == &jobs[i]) {
            CHECK(!pthread_barrier_destroy(&ready));
            first = NULL;
        }
        for (unsigned k = 0; k < METERS; k++) {
            Meter m = jobs[i].meters[k], *t = totals + k;
            t->calls += m.calls;
            t->allocs += m.allocs;
            t->bytes += m.bytes;
            t->frees += m.frees;
            t->locks += m.locks;
            t->late += m.late;
            if (m.max_ns > t->max_ns) t->max_ns = m.max_ns;
        }
    }
    if (other) CHECK(!pthread_barrier_destroy(&barrier));
}
bool realtime_report(void) {
    const char *names[] = {"clap.first", "clap.steady", "clap.flush", "clap.reset", "clap.start/stop"};
    bool safe = true;
    for (unsigned i = 0; i < METERS; i++) {
        Meter m = totals[i];
        // Wall time is diagnostic on a shared machine. Heap traffic and locks
        // are hard failures even on the first call from a foreign thread.
        report(names[i], m);
        safe &= m.calls && !m.allocs && !m.frees && !m.locks;
    }
    return safe;
}
