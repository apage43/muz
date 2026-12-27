#define _GNU_SOURCE
#include <alsa/asoundlib.h>
#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <sys/resource.h>
#include <time.h>
#include <unistd.h>

uint64_t bmz_output_now(void);
int32_t bmz_output_until(uint64_t deadline);

uint64_t bmz_output_cpu(void) {
    struct timespec t;
    clock_gettime(CLOCK_THREAD_CPUTIME_ID, &t);
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}

int32_t bmz_output_promote(void) {
    struct sched_param p = {.sched_priority = 40};
    if (!pthread_setschedparam(pthread_self(), SCHED_FIFO, &p)) return 0;
    struct rlimit limit;
    if (getrlimit(RLIMIT_RTPRIO, &limit) || !limit.rlim_cur || limit.rlim_cur >= 40) return -1;
    p.sched_priority = (int)limit.rlim_cur;
    return pthread_setschedparam(pthread_self(), SCHED_FIFO, &p);
}

// All storage belongs to this disposable worker. One producer publishes
// complete 480-frame blocks. Only the device reads the ring, in its own
// quantum. A short read never drops the unserved tail from the song clock.
enum { PIPEWIRE = 1, ALSA = 2, ALSA_NULL = 3, LOOPBACK = 4 };
enum { BLOCK = 480, MAX_REQUEST = 8192, CAP = BLOCK * 128, STRIDE = 2 * sizeof(float) };
_Static_assert(ATOMIC_LLONG_LOCK_FREE == 2, "callback counters must be lock-free");
static struct {
    _Alignas(64) _Atomic uint64_t head;
    _Alignas(64) _Atomic uint64_t tail;
    _Atomic bool failed, stopping;
    _Atomic uint64_t target;
    float samples[2 * CAP];
    bool serving[CAP / BLOCK];
} ring;

// Only the consumer writes these counters. Publish a consistent snapshot
// without locking or making a real-time callback wait for the controller.
static struct {
    uint64_t presented, periods, short_periods, missing;
    bool started, serving;
    _Atomic uint64_t revision, status[6];
} sink;
static int backend;
static struct pw_thread_loop *loop;
static struct pw_stream *stream;
static snd_pcm_t *pcm;
static pthread_t playback;
static bool threaded;
static uint64_t quantum, rate = 48000, deadline, phase_units, allowance = UINT64_MAX;
static float buffer[2 * MAX_REQUEST];

static void publish(uint64_t consumed, uint64_t hz, uint64_t frames) {
    if (consumed > sink.presented) sink.presented = consumed;
    sink.revision++;
    sink.status[0] = sink.presented;
    sink.status[1] = sink.periods;
    sink.status[2] = sink.short_periods;
    sink.status[3] = sink.missing;
    sink.status[4] = hz;
    sink.status[5] = frames;
    sink.revision++;
}

static void pull(float *dst, uint64_t requested) {
    const uint64_t r = atomic_load_explicit(&ring.tail, memory_order_relaxed);
    const uint64_t w = atomic_load_explicit(&ring.head, memory_order_acquire);
    uint64_t n = w - r;
    if (n > requested) n = requested;
    uint64_t offset = r % CAP, first = CAP - offset;
    if (first > n) first = n;
    memcpy(dst, ring.samples + offset * 2, first * STRIDE);
    if (first < n) memcpy(dst + first * 2, ring.samples, (n - first) * STRIDE);
    if (n) sink.serving = ring.serving[((r + n - 1) % CAP) / BLOCK];
    else if (w > r) sink.serving = ring.serving[(r % CAP) / BLOCK];
    if (n < requested) {
        memset(dst + n * 2, 0, (requested - n) * STRIDE);
        if (sink.serving) {
            sink.short_periods++;
            sink.missing += requested - n;
        }
    }
    sink.periods++;
    atomic_store_explicit(&ring.tail, r + n, memory_order_release);
}

static void pw_state(void *data, enum pw_stream_state old, enum pw_stream_state state, const char *error) {
    (void)data; (void)error;
    if (state == PW_STREAM_STATE_ERROR ||
        (state == PW_STREAM_STATE_UNCONNECTED && old != PW_STREAM_STATE_UNCONNECTED)) ring.failed = true;
}

static void pw_process(void *data) {
    (void)data;
    struct pw_buffer *out = pw_stream_dequeue_buffer(stream);
    if (!out) return;
    struct spa_data *d = out->buffer->datas;
    if (out->buffer->n_datas != 1 || !d || !d->data || !d->chunk || d->maxsize < STRIDE) {
        ring.failed = true;
        pw_stream_queue_buffer(stream, out);
        return;
    }
    uint64_t n = d->maxsize / STRIDE;
    if (out->requested && out->requested < n) n = out->requested;
    if (n > MAX_REQUEST) n = MAX_REQUEST;
    ring.target = n * 2;
    // queued, buffered and delay refer to frames *before* this callback's
    // buffer. The graph clock can change while the client stays at 48 kHz.
    struct pw_time time = {0};
    if (pw_stream_get_time_n(stream, &time, sizeof time) == 0 && time.rate.num && time.rate.denom) {
        uint64_t delay = time.queued + time.buffered;
        if (time.delay > 0) delay += ((uint64_t)time.delay * 48000 * time.rate.num + time.rate.denom - 1) / time.rate.denom;
        uint64_t r = ring.tail;
        publish(r > delay ? r - delay : 0, time.rate.denom / time.rate.num, n);
    }
    if (!sink.started && ring.head >= n * 2) sink.started = true;
    if (sink.started) pull(d->data, n);
    else memset(d->data, 0, n * STRIDE);
    d->chunk->offset = 0;
    d->chunk->size = n * STRIDE;
    d->chunk->stride = STRIDE;
    out->size = n;
    if (pw_stream_queue_buffer(stream, out) < 0) ring.failed = true;
}

static int open_pipewire(void) {
    static const struct pw_stream_events events = {
        .version = PW_VERSION_STREAM_EVENTS, .state_changed = pw_state, .process = pw_process
    };
    pw_init(NULL, NULL);
    loop = pw_thread_loop_new("bmz-output", NULL);
    if (!loop) return -1;
    struct pw_properties *props = pw_properties_new(PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Playback", PW_KEY_MEDIA_ROLE, "Music",
        PW_KEY_NODE_LATENCY, "480/48000", NULL);
    if (!props) return -1;
    stream = pw_stream_new_simple(pw_thread_loop_get_loop(loop), "BMZ", props, &events, NULL);
    if (!stream) return -1;
    uint8_t bytes[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(bytes, sizeof bytes);
    struct spa_audio_info_raw format = {.format = SPA_AUDIO_FORMAT_F32, .rate = 48000,
        .channels = 2, .position = {SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR}};
    const struct spa_pod *pod = spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &format);
    if (!pod || pw_stream_connect(stream, PW_DIRECTION_OUTPUT, PW_ID_ANY,
            PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS,
            &pod, 1) < 0) return -1;
    return pw_thread_loop_start(loop);
}

static int pcm_write(uint64_t frames) {
    uint64_t offset = 0;
    snd_pcm_status_t *s;
    snd_pcm_status_alloca(&s);
    while (offset < frames) {
        snd_pcm_sframes_t n = snd_pcm_writei(pcm, buffer + 2 * offset, frames - offset);
        if (n == -EINTR) continue;
        if (n == -EPIPE) {
            // ALSA records the instant the device stopped on an xrun.
            if (snd_pcm_status(pcm, s) < 0 || snd_pcm_status_get_state(s) != SND_PCM_STATE_XRUN) return -1;
            snd_htimestamp_t start, now;
            snd_pcm_status_get_trigger_htstamp(s, &start);
            snd_pcm_status_get_htstamp(s, &now);
            int64_t ns = (now.tv_sec - start.tv_sec) * 1000000000LL + now.tv_nsec - start.tv_nsec;
            if (sink.serving && ns > 0) {
                uint64_t gap = ((uint64_t)ns * 48000 + 999999999) / 1000000000;
                uint64_t periods = (gap + frames - 1) / frames;
                sink.short_periods += periods;
                sink.periods += periods;
                sink.missing += gap;
            }
            if (snd_pcm_prepare(pcm) < 0) return -1;
            continue;
        }
        if (n <= 0) return -1;
        offset += (uint64_t)n;
    }
    return 0;
}

static void *alsa_loop(void *arg) {
    (void)arg;
    bmz_output_promote();
    while (!ring.stopping && ring.head < ring.target) usleep(250);
    while (!ring.stopping) {
        pull(buffer, quantum);
        if (pcm_write(quantum)) break;
        snd_pcm_sframes_t delay;
        if (snd_pcm_delay(pcm, &delay) < 0) break;
        uint64_t r = ring.tail, buffered = delay > 0 ? (uint64_t)delay : 0;
        publish(r > buffered ? r - buffered : 0, rate, quantum);
    }
    ring.failed = true;
    return NULL;
}

// A clocked loopback endpoint also exercises the exact callback under
// variable requests and a constrained producer. No host device is involved.
int32_t bmz_output_loopback(uint64_t hz, uint64_t frames, uint64_t budget) {
    if (backend == LOOPBACK && !hz && !frames && !budget) {
        ring.failed = true;
        return 0;
    }
    if (backend != LOOPBACK || hz < 8000 || hz > 192000 || frames < 32 || frames > MAX_REQUEST ||
        frames * 48000 > MAX_REQUEST * hz) return -1;
    rate = hz;
    quantum = frames;
    allowance = budget;
    phase_units = 0;
    return 0;
}

int32_t bmz_output_device_open(uint64_t kind, uint64_t frames) {
    backend = (int)kind;
    ring.target = 2 * BLOCK;
    publish(0, 48000, BLOCK);
    if (kind == PIPEWIRE) return open_pipewire();
    if (kind == LOOPBACK) {
        if (bmz_output_loopback(48000, frames, UINT64_MAX)) return -1;
        publish(0, rate, quantum);
        return 0;
    }
    if (kind != ALSA && kind != ALSA_NULL) return -1;
    if (snd_pcm_open(&pcm, kind == ALSA_NULL ? "null" : "default", SND_PCM_STREAM_PLAYBACK, 0) < 0 ||
        snd_pcm_set_params(pcm, SND_PCM_FORMAT_FLOAT_LE, SND_PCM_ACCESS_RW_INTERLEAVED, 2, 48000, 1, 40000) < 0) return -1;
    snd_pcm_uframes_t size, period;
    if (snd_pcm_get_params(pcm, &size, &period) < 0 || !period || period > MAX_REQUEST || size > CAP / 2) return -1;
    quantum = period;
    if (kind == ALSA_NULL) return 0;
    ring.target = size + 2 * quantum;
    if (pthread_create(&playback, NULL, alsa_loop, NULL)) return -1;
    threaded = true;
    return 0;
}

static int clocked(uint64_t end) {
    if (!deadline) deadline = bmz_output_now();
    // Limit publication, not the callback. The withheld part arrives late,
    // remains in order and is still playable after the underrun.
    bool late = allowance < end - ring.tail;
    uint64_t ready = late ? ring.tail + allowance : end;
    if (ready > ring.head) ring.head = ready;
    allowance = UINT64_MAX;
    for (;;) {
        uint64_t units = quantum * 48000 + phase_units;
        uint64_t request = units / rate;
        if (ring.head - ring.tail < request && !late) break;
        phase_units = units % rate;
        deadline += quantum * 1000000000 / rate;
        if (bmz_output_until(deadline)) return -1;
        pull(buffer, request);
        if (late) { ring.head = end; late = false; }
        if (backend == ALSA_NULL && pcm_write(request)) return -1;
        publish(ring.tail, rate, quantum);
    }
    return 0;
}

int32_t bmz_output_transfer(const float *src, size_t samples, int32_t serving, uint64_t *stats, size_t words) {
    if (samples != BLOCK * 2 || words != 6) return -1;
    const uint64_t w = ring.head;
    if (backend < ALSA_NULL) {
        while (w - ring.tail >= ring.target && !ring.failed) usleep(250);
    }
    if (ring.failed) return -1;
    if (w - ring.tail > CAP - BLOCK) return -1;
    memcpy(ring.samples + 2 * (w % CAP), src, BLOCK * STRIDE);
    ring.serving[(w % CAP) / BLOCK] = serving != 0;
    if (backend >= ALSA_NULL) {
        if (clocked(w + BLOCK)) return -1;
    } else {
        atomic_store_explicit(&ring.head, w + BLOCK, memory_order_release);
    }
    // A FIFO producer can preempt a non-RT device thread mid-publication.
    // Never spin on it: keep the preceding coherent receipt for this block.
    uint64_t rev = sink.revision;
    if (!(rev & 1)) {
        uint64_t snapshot[6];
        for (unsigned i = 0; i < 6; i++) snapshot[i] = sink.status[i];
        if (rev == sink.revision) memcpy(stats, snapshot, sizeof snapshot);
    }
    if (!stats[4]) { stats[4] = 48000; stats[5] = BLOCK; }
    return 0;
}

void bmz_output_device_close(void) {
    ring.stopping = true;
    if (threaded) pthread_join(playback, NULL);
    if (pcm) snd_pcm_close(pcm);
    if (loop) pw_thread_loop_stop(loop);
    if (stream) pw_stream_destroy(stream);
    if (loop) pw_thread_loop_destroy(loop);
    if (backend == PIPEWIRE) pw_deinit();
}
