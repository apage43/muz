#define _POSIX_C_SOURCE 200809L
#include "dsp.h"
#include "meter.h"
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <string.h>
#include <time.h>

// Native device-boundary harness. Producer owns write, callback owns read;
// publishing one cursor commits both stereo planes. No audio device needed.
enum { RATE = 48000, CAP = 4096, QUANTUM = 240, LEAD = 8 * QUANTUM, FRAMES = 24000 };
typedef struct {
    _Alignas(64) _Atomic uint64_t write;
    _Alignas(64) _Atomic uint64_t read;
    uint64_t underruns, missing;
    _Alignas(64) float l[CAP], r[CAP];
} Ring;

typedef struct {
    Ring q;
    dsp_Voice voice;
    uint64_t epoch, producer_late, sink_late;
    Meter first_produce, produce, first_drain, drain;
    float left[FRAMES], right[FRAMES];
} Session;

static bool generate(dsp_Voice *v, float *l, float *r, uint32_t n) {
    memset(l, 0, n * sizeof *l);
    memset(r, 0, n * sizeof *r);
    int rc = bmz_voice_block(v, l, n, r, n, 0.25f, -0.5f);
    return !blood_last_trap_code() && rc == 1;
}
static bool produce(Ring *q, dsp_Voice *voice, uint32_t n) {
    uint64_t pos = atomic_load_explicit(&q->write, memory_order_relaxed);
    uint64_t used = pos - atomic_load_explicit(&q->read, memory_order_acquire);
    if (n > CAP - used) return false;
    uint32_t i = pos % CAP, first = n < CAP - i ? n : CAP - i;
    if (!generate(voice, q->l + i, q->r + i, first)) return false;
    if (n > first && !generate(voice, q->l, q->r, n - first)) return false;
    atomic_store_explicit(&q->write, pos + n, memory_order_release);
    return true;
}
static void drain(Ring *q, float *l, float *r, uint32_t n) {
    uint64_t pos = atomic_load_explicit(&q->read, memory_order_relaxed);
    uint64_t ready = atomic_load_explicit(&q->write, memory_order_acquire) - pos;
    uint32_t take = ready < n ? (uint32_t)ready : n;
    uint32_t i = pos % CAP, first = take < CAP - i ? take : CAP - i;
    memcpy(l, q->l + i, first * sizeof *l);
    memcpy(r, q->r + i, first * sizeof *r);
    if (take > first) {
        memcpy(l + first, q->l, (take - first) * sizeof *l);
        memcpy(r + first, q->r, (take - first) * sizeof *r);
    }
    atomic_store_explicit(&q->read, pos + take, memory_order_release);
    if (take < n) {
        memset(l + take, 0, (n - take) * sizeof *l);
        memset(r + take, 0, (n - take) * sizeof *r);
        q->underruns++;
        q->missing += n - take;
    }
}

// Sleep only in the simulated driver, never inside the callback. Absolute
// frame dates prevent a late wakeup from moving every subsequent deadline.
static uint64_t stamp(uint64_t epoch, uint32_t frame) {
    return epoch + frame * 1000000000ULL / RATE;
}
static void pace(uint64_t ns) {
    struct timespec target = {.tv_sec = ns / 1000000000, .tv_nsec = ns % 1000000000};
    int err;
    do { err = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &target, NULL); } while (err == EINTR);
    CHECK(!err);
}
static void *worker(void *ctx) {
    Session *s = ctx;
    for (uint32_t pos = 0; pos < FRAMES; pos += QUANTUM) {
        pace(stamp(s->epoch, pos));
        Meter *m = pos ? &s->produce : &s->first_produce;
        begin(m);
        bool ok = produce(&s->q, &s->voice, QUANTUM);
        end(m, QUANTUM);
        CHECK(ok);
        if (now_ns() > stamp(s->epoch, pos + QUANTUM)) s->producer_late++;
    }
    return NULL;
}
static void *sink(void *ctx) {
    Session *s = ctx;
    const uint32_t sizes[] = {128, 352, 192, 288};
    for (uint32_t pos = 0, k = 0; pos < FRAMES; k++) {
        uint32_t n = sizes[k % 4];
        pace(stamp(s->epoch, pos + LEAD));
        Meter *m = pos ? &s->drain : &s->first_drain;
        begin(m);
        drain(&s->q, s->left + pos, s->right + pos, n);
        end(m, n);
        pos += n;
        if (now_ns() > stamp(s->epoch, pos + LEAD)) s->sink_late++;
    }
    return NULL;
}
static void prepare(dsp_Voice *v) {
    int rc = bmz_voice_prepare(v, RATE);
    CHECK(!blood_last_trap_code() && rc == 1);
    rc = bmz_voice_note(v, 69, 0.75f, 1);
    CHECK(!blood_last_trap_code() && rc == 1);
}
static void shortage(void) {
    Ring q = {0};
    dsp_Voice v;
    prepare(&v);
    float l[32], r[32];
    for (unsigned i = 0; i < 32; i++) l[i] = r[i] = 1;
    CHECK(produce(&q, &v, 15));
    CHECK(!produce(&q, &v, CAP));
    Meter m = {0};
    begin(&m);
    drain(&q, l, r, 32);
    end(&m, 32);
    CHECK(q.underruns == 1 && q.missing == 17 && q.read == q.write);
    CHECK(l[14] > 0 && r[14] == -2 * l[14]);
    for (unsigned i = 15; i < 32; i++) CHECK(l[i] == 0 && r[i] == 0);
    CHECK(report("sink.injected_shortage", m));
    printf("injected underruns=%lu missing_frames=%lu zero_fill=pass\n", q.underruns, q.missing);
}
int main(void) {
    verify_meter();
    static Session s;
    CHECK(atomic_is_lock_free(&s.q.read) && atomic_is_lock_free(&s.q.write));
    prepare(&s.voice);
    pthread_t producer, consumer;
    s.epoch = now_ns() + 10000000;
    CHECK(!pthread_create(&producer, NULL, worker, &s));
    CHECK(!pthread_create(&consumer, NULL, sink, &s));
    CHECK(!pthread_join(producer, NULL));
    CHECK(!pthread_join(consumer, NULL));
    bool safe = report("producer.first", s.first_produce);
    safe &= report("producer.steady", s.produce);
    safe &= report("sink.first", s.first_drain);
    safe &= report("sink.steady", s.drain);
    printf("paced rate=%d frames=%d capacity=%d lead=%d underruns=%lu missing_frames=%lu "
           "producer_schedule_misses=%lu sink_schedule_misses=%lu\n", RATE, FRAMES, CAP, LEAD,
           s.q.underruns, s.q.missing, s.producer_late, s.sink_late);
    CHECK(s.q.read == FRAMES && s.q.write == FRAMES && !s.q.underruns && !s.q.missing);
    // Reference is generated offline, after the device has detached. Every
    // sample must survive wrapping and the mismatched producer/drain sizes.
    dsp_Voice reference;
    prepare(&reference);
    static float l[FRAMES], r[FRAMES];
    CHECK(generate(&reference, l, r, FRAMES));
    CHECK(l[27] > 0 && r[27] == -2 * l[27]);
    CHECK(!memcmp(l, s.left, sizeof l) && !memcmp(r, s.right, sizeof r));
    shortage();
    return safe && !s.producer_late && !s.sink_late ? 0 : 2;
}
