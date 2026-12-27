#include "device.h"
#include <setjmp.h>
#include <stdlib.h>
#include <string.h>

/* Checked slice exports from kernel.blood. No runtime struct layout crosses
 * this boundary. The generated executable's crash reporter is not linked. */
extern uint64_t bmz_kernel_open(uint64_t, uint32_t, uint32_t, const uint8_t *, size_t);
extern int32_t bmz_kernel_close(uint64_t);
extern int32_t bmz_kernel_reset(uint64_t);
extern int32_t bmz_kernel_event(uint64_t, int32_t, int32_t, int32_t, int32_t, int32_t, double);
extern int32_t bmz_kernel_block(uint64_t, uint32_t, float *, size_t, float *, size_t,
                                const float *, size_t, const float *, size_t,
                                const float *, size_t, const float *, size_t);
extern uint64_t bmz_patch_audio_begin(void);
extern void bmz_patch_audio_end(uint64_t);

struct bmz_device {
    uint64_t token;
    uint8_t *raw;
    size_t size;
    bmz_info *info;
    size_t offsets[BMZ_MAX_PARAMS];
    bool poisoned;
};

/* An unexpected compiler trap cannot install signal handlers, print a stack
 * trace or terminate the host. Never re-enter a partially unwound graph. */
static _Thread_local jmp_buf *target __attribute__((tls_model("initial-exec")));
// A trap can leave a checked-out handle, nested drain or arena in TLS. Do
// not reuse that thread's runtime after unwinding a fatal compiler trap.
static _Thread_local bool trapped __attribute__((tls_model("initial-exec")));
_Noreturn void __blood_trap_common(const void *site, const char *message, uint64_t frame) {
    (void)site; (void)message; (void)frame;
    if (!target) abort();
    trapped = true;
    longjmp(*target, 1);
}

int32_t bmz_kernel_state(uint64_t ctx, const uint8_t *raw, size_t size, uint64_t latency, uint64_t tail) {
    bmz_device *d = (bmz_device *)(uintptr_t)ctx;
    if (!d || size < 4 || size > BMZ_MAX_STATE || latency > UINT32_MAX || tail > UINT32_MAX) return 0;
    d->raw = malloc(size);
    if (!d->raw) return 0;
    memcpy(d->raw, raw, size);
    d->size = size;
    d->info->latency = (uint32_t)latency;
    d->info->tail = (uint32_t)tail;
    return 1;
}

static bool text(char *dest, size_t cap, const char *src, size_t size) {
    if (size >= cap || (size && memchr(src, 0, size))) return false;
    if (size) memcpy(dest, src, size);
    dest[size] = 0;
    return true;
}

int32_t bmz_kernel_param(uint64_t ctx, const char *name, size_t n, const char *unit, size_t u,
                         const char *labels, size_t l, double low, double high, double initial,
                         double value, uint64_t offset, uint32_t flags) {
    bmz_device *d = (bmz_device *)(uintptr_t)ctx;
    uint32_t i = d->info->count;
    if (i >= BMZ_MAX_PARAMS || !n || offset > d->size - 4) return 0;
    bmz_param *p = &d->info->params[i];
    if (!text(p->name, sizeof p->name, name, n) || !text(p->unit, sizeof p->unit, unit, u) ||
        !text(p->labels, sizeof p->labels, labels, l)) return 0;
    p->min = low; p->max = high; p->initial = initial; p->value = value;
    p->stepped = flags & 1; p->automatable = flags & 2; p->id = i;
    d->offsets[i] = offset;
    d->info->count++;
    return 1;
}

static uint64_t open_kernel(bmz_device *d, bool instrument, uint32_t rate, const uint8_t *raw, size_t size) {
    if (trapped) return 0;
    jmp_buf scope, *outer = target;
    target = &scope;
    uint64_t mode = bmz_patch_audio_begin();
    uint64_t token = 0;
    if (!setjmp(scope)) token = bmz_kernel_open((uintptr_t)d, instrument, rate, raw, size);
    bmz_patch_audio_end(mode);
    target = outer;
    return token;
}

bmz_device *bmz_create(bool instrument, uint32_t rate, const uint8_t *raw, size_t size, bmz_info *info) {
    if (!rate || size > BMZ_MAX_STATE || (size && !raw)) return NULL;
    bmz_device *d = calloc(1, sizeof *d);
    if (!d) return NULL;
    *info = (bmz_info){0};
    d->info = info;
    d->token = open_kernel(d, instrument, rate, raw, size);
    if (!d->token) { free(d->raw); free(d); return NULL; }
    return d;
}

void bmz_destroy(bmz_device *d) {
    if (!d) return;
    jmp_buf scope, *outer = target;
    target = &scope;
    if (!trapped && !d->poisoned) {
        if (!setjmp(scope)) bmz_kernel_close(d->token);
    }
    target = outer;
    free(d->raw);
    free(d);
}

uint8_t *bmz_save(const bmz_device *d, const double *values, size_t *size) {
    uint8_t *copy = malloc(d->size);
    if (!copy) return NULL;
    memcpy(copy, d->raw, d->size);
    for (uint32_t i = 0; i < d->info->count; ++i) {
        float v = (float)values[i];
        memcpy(copy + d->offsets[i], &v, sizeof v); // MZDS, Linux x86-64 little endian
    }
    *size = d->size;
    return copy;
}

#define AUDIO_CALL(expr) do {                                         \
    if (trapped || d->poisoned) return false;                         \
    jmp_buf scope, *outer = target;                                   \
    target = &scope;                                                  \
    uint64_t mode = bmz_patch_audio_begin();                          \
    bool ok = false;                                                  \
    if (setjmp(scope)) d->poisoned = true;                           \
    else ok = (expr);                                                \
    bmz_patch_audio_end(mode);                                       \
    target = outer;                                                  \
    return ok;                                                       \
} while (0)

bool bmz_reset(bmz_device *d) { AUDIO_CALL(bmz_kernel_reset(d->token)); }

bool bmz_apply(bmz_device *d, const bmz_event *e) {
    AUDIO_CALL(bmz_kernel_event(d->token, e->kind, e->channel, e->key, e->note_id, e->index, e->value));
}

// Only partial/cross-channel aliases and an aliased sidechain need scratch.
// buffers() rejects shifted overlaps before the first write to host memory.
static bool overlapping(bmz_device *d, uint32_t n, const float *l, const float *r,
                        const float *kl, const float *kr, float *ol, float *or) {
    float a[256], b[256];
    for (uint32_t i = 0; i < n;) {
        size_t m = n - i > 256 ? 256 : n - i, bytes = m * sizeof(float);
        size_t input = l ? m : 0, key = kl ? m : 0;
        if (!bmz_kernel_block(d->token, 0, a, m, b, m,
                              l ? l + i : NULL, input, r ? r + i : NULL, input,
                              kl ? kl + i : NULL, key, kr ? kr + i : NULL, key))
            return false;
        memcpy(ol + i, a, bytes);
        memcpy(or + i, b, bytes);
        i += m;
    }
    return true;
}

static bool planes(bmz_device *d, uint32_t n, const float *l, const float *r,
                   const float *kl, const float *kr, float *ol, float *or) {
    bool in_place = l == ol && r == or;
    if ((!in_place && (l == ol || l == or || r == ol || r == or)) ||
        kl == ol || kl == or || kr == ol || kr == or)
        return overlapping(d, n, l, r, kl, kr, ol, or);
    size_t input = l && !in_place ? n : 0, key = kl ? n : 0;
    return bmz_kernel_block(d->token, in_place, ol, n, or, n,
                            input ? l : NULL, input, input ? r : NULL, input, kl, key, kr, key);
}

bool bmz_render(bmz_device *d, uint32_t n, const float *l, const float *r,
                const float *kl, const float *kr, float *ol, float *or) {
    AUDIO_CALL(planes(d, n, l, r, kl, kr, ol, or));
}
