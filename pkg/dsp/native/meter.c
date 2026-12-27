// Linux/glibc acceptance host only. Link the executable with -rdynamic to
// interpose DSO imports as well as calls from this host and the ELF loader.
#define _GNU_SOURCE
#include "meter.h"
#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

extern void *__libc_malloc(size_t), *__libc_calloc(size_t, size_t);
extern void *__libc_realloc(void *, size_t), *__libc_memalign(size_t, size_t);
extern void __libc_free(void *);
static _Thread_local Meter *active;

static void allocation(size_t n) { if (active) { active->allocs++; active->bytes += n; } }
static void release(void *p) { if (active && p) active->frees++; }
void *malloc(size_t n) { allocation(n); return __libc_malloc(n); }
void *calloc(size_t n, size_t size) { allocation(n * size); return __libc_calloc(n, size); }
void free(void *p) { release(p); __libc_free(p); }
void *realloc(void *p, size_t n) {
    if (n) allocation(n);
    release(p);
    return __libc_realloc(p, n);
}
void *memalign(size_t a, size_t n) { allocation(n); return __libc_memalign(a, n); }
void *aligned_alloc(size_t a, size_t n) { return memalign(a, n); }
int posix_memalign(void **p, size_t a, size_t n) {
    if (a < sizeof(void *) || (a & (a - 1))) return EINVAL;
    void *q = memalign(a, n);
    if (!q) return ENOMEM;
    *p = q;
    return 0;
}
void *mmap(void *addr, size_t len, int prot, int flags, int fd, off_t offset) {
    allocation(len);
    return (void *)syscall(SYS_mmap, addr, len, prot, flags, fd, offset);
}
int munmap(void *addr, size_t len) {
    release(addr);
    return (int)syscall(SYS_munmap, addr, len);
}

#define LOCK(fn, type) \
    static int (*real_##fn)(type *); \
    int fn(type *p) { if (active) active->locks++; return real_##fn(p); }
LOCK(pthread_mutex_lock, pthread_mutex_t)
LOCK(pthread_mutex_trylock, pthread_mutex_t)
LOCK(pthread_rwlock_rdlock, pthread_rwlock_t)
LOCK(pthread_rwlock_wrlock, pthread_rwlock_t)
LOCK(pthread_spin_lock, pthread_spinlock_t)

uint64_t now_ns(void) {
    struct timespec t;
    CHECK(!clock_gettime(CLOCK_MONOTONIC, &t));
    return t.tv_sec * 1000000000ULL + t.tv_nsec;
}
void begin(Meter *m) {
    m->start_ns = now_ns();
    active = m;
}
void end(Meter *m, uint32_t frames) {
    active = NULL;
    uint64_t dt = now_ns() - m->start_ns;
    if (dt > m->max_ns) m->max_ns = dt;
    m->calls++;
    if (dt * 48000 > frames * 1000000000ULL) m->late++;
}
bool report(const char *name, Meter m) {
    printf("%s calls=%lu allocations=%lu bytes=%lu frees=%lu locks=%lu max_ns=%lu deadline_misses=%lu\n",
           name, m.calls, m.allocs, m.bytes, m.frees, m.locks, m.max_ns, m.late);
    return m.calls && !m.allocs && !m.frees && !m.locks && !m.late;
}

void verify_meter(void) {
#define RESOLVE(fn) CHECK((real_##fn = dlsym(RTLD_NEXT, #fn)))
    RESOLVE(pthread_mutex_lock);
    RESOLVE(pthread_mutex_trylock);
    RESOLVE(pthread_rwlock_rdlock);
    RESOLVE(pthread_rwlock_wrlock);
    RESOLVE(pthread_spin_lock);
    pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
    Meter probe = {0};
    begin(&probe);
    void *p = malloc(17);
    free(p);
    CHECK(!pthread_mutex_lock(&mutex));
    CHECK(!pthread_mutex_unlock(&mutex));
    end(&probe, 512);
    CHECK(probe.allocs == 1 && probe.bytes == 17 && probe.frees == 1 && probe.locks == 1);
    CHECK(!pthread_mutex_destroy(&mutex));
}
