#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <poll.h>
#include <pulse/simple.h>
#include <signal.h>
#include <spawn.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

// Only the control socket survives exec. The parent holds a pidfd, never a
// recyclable process number, and its UI thread never joins the worker.
#define CONTROL 3
struct channel { int32_t socket, process; uint64_t cookie; };

static uint64_t cookie(int fd) {
    uint64_t value;
    socklen_t n = sizeof value;
    return getsockopt(fd, SOL_SOCKET, SO_COOKIE, &value, &n) == 0 ? value : 0;
}

static void *reap(void *arg) {
    while (waitpid((pid_t)(intptr_t)arg, NULL, 0) < 0 && errno == EINTR) {}
    return NULL;
}

int32_t bmz_output_spawn(struct channel *out) {
    char path[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", path, sizeof path);
    if (n <= 0 || (size_t)n >= sizeof path) return -1;
    path[n] = 0;
    char *name = strrchr(path, '/');
    if (!name || (size_t)(name - path) + sizeof "/bmz-output" > sizeof path) return -1;
    memcpy(name, "/bmz-output", sizeof "/bmz-output");

    int fd[2];
    if (socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0, fd) < 0) return -1;
    uint64_t id = cookie(fd[0]);
    posix_spawn_file_actions_t actions;
    if (!id || posix_spawn_file_actions_init(&actions)) goto error;
    char *argv[] = {path, NULL};
    pid_t pid;
    int failed = posix_spawn_file_actions_adddup2(&actions, fd[1], CONTROL) ||
                 posix_spawn_file_actions_addclosefrom_np(&actions, CONTROL + 1) ||
                 posix_spawn(&pid, path, &actions, NULL, argv, environ);
    posix_spawn_file_actions_destroy(&actions);
    if (failed) goto error;
    int process = (int)syscall(SYS_pidfd_open, pid, 0);
    pthread_t reaper;
    if (process < 0 || pthread_create(&reaper, NULL, reap, (void *)(intptr_t)pid)) {
        // The worker cannot open a sink before its first packet. Closing both
        // sockets unblocks it even if setup of the process handle has failed.
        if (process >= 0) close(process);
        close(fd[0]);
        close(fd[1]);
        reap((void *)(intptr_t)pid);
        return -1;
    }
    pthread_detach(reaper);
    close(fd[1]);
    *out = (struct channel){fd[0], process, id};
    return 0;
error:
    close(fd[0]);
    close(fd[1]);
    return -1;
}

void bmz_output_terminate(const struct channel *c) {
    if (!c->cookie || cookie(c->socket) != c->cookie) return;
    syscall(SYS_pidfd_send_signal, c->process, SIGKILL, NULL, 0);
    close(c->process);
    close(c->socket);
}

#define SEALED (F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL)
union rights { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(int))]; };

int32_t bmz_output_submit(const struct channel *c, const float *samples, size_t count,
                          const uint64_t *command, size_t words) {
    if (!c->cookie || cookie(c->socket) != c->cookie) return -1;
    // Live controls share the ordered, bounded packet queue with PCM swaps.
    // A failed send tears down the session; never silently lose a note-off.
    if (!count) {
        size_t bytes = words * sizeof *command;
        ssize_t n;
        do {
            n = send(c->socket, command, bytes, MSG_DONTWAIT | MSG_NOSIGNAL);
        } while (n < 0 && errno == EINTR);
        return n == (ssize_t)bytes ? 0 : -1;
    }
    int file = memfd_create("bmz-loop", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (file < 0) return -1;
    int result = -1;
    size_t bytes = count * sizeof *samples;
    const char *data = (const char *)samples;
    while (bytes) {
        ssize_t n = write(file, data, bytes);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) goto done;
        data += n;
        bytes -= n;
    }
    if (fcntl(file, F_ADD_SEALS, SEALED) < 0) goto done;
    union rights control = {0};
    struct iovec io = {(void *)command, words * sizeof *command};
    struct msghdr msg = {.msg_iov = &io, .msg_iovlen = 1,
                          .msg_control = control.bytes, .msg_controllen = sizeof control.bytes};
    struct cmsghdr *hdr = CMSG_FIRSTHDR(&msg);
    hdr->cmsg_level = SOL_SOCKET;
    hdr->cmsg_type = SCM_RIGHTS;
    hdr->cmsg_len = CMSG_LEN(sizeof file);
    memcpy(CMSG_DATA(hdr), &file, sizeof file);
    if (sendmsg(c->socket, &msg, MSG_DONTWAIT | MSG_NOSIGNAL) == (ssize_t)io.iov_len) result = 0;
done:
    close(file);
    return result;
}

void bmz_output_wait(const struct channel *c, uint64_t ms) {
    if (!c->cookie || cookie(c->socket) != c->cookie) return;
    struct pollfd fd = {.fd = c->socket, .events = POLLIN};
    poll(&fd, 1, (int)ms);
}

int32_t bmz_output_receive(const struct channel *c, uint64_t *receipt, size_t words) {
    if (!c->cookie || cookie(c->socket) != c->cookie) return -1;
    ssize_t n = recv(c->socket, receipt, words * sizeof *receipt, MSG_DONTWAIT | MSG_TRUNC);
    if (n < 0 && (errno == EAGAIN || errno == EINTR)) return 0;
    if (n <= 0) return -1;
    return (size_t)n == words * sizeof *receipt ? 1 : -2;
}

// Worker-only state. Attach before receiving any command, accounting for the
// race in which the launching thread dies before PR_SET_PDEATHSIG is armed.
// One staging descriptor: Blood validates the command and chooses its owner
// before a mapping can replace either transport or a live key.
struct region { const float *data; size_t samples; };
// 384 key owners, one complete loop, and at most two five-minute
// traversals in half-second sealed pages (cursor suffix + repeated loop).
static struct region incoming, regions[385 + 1200];

int32_t bmz_output_attach(void) {
    struct ucred peer;
    socklen_t n = sizeof peer;
    if (prctl(PR_SET_PDEATHSIG, SIGKILL) ||
        getsockopt(CONTROL, SOL_SOCKET, SO_PEERCRED, &peer, &n) ||
        peer.pid != getppid() || peer.uid != geteuid()) return -1;
    return fcntl(CONTROL, F_SETFD, FD_CLOEXEC);
}

// Return stereo frames for a mapping, -2 for a control without a descriptor,
// 0 for an empty queue, -1 for a broken channel or malformed packet.
int64_t bmz_output_accept(uint64_t *command, size_t words, int32_t initial) {
    union rights control;
    struct iovec io = {command, words * sizeof *command};
    struct msghdr msg = {.msg_iov = &io, .msg_iovlen = 1,
                          .msg_control = control.bytes, .msg_controllen = sizeof control.bytes};
    ssize_t n;
    do {
        n = recvmsg(CONTROL, &msg, MSG_CMSG_CLOEXEC | (initial ? 0 : MSG_DONTWAIT));
    } while (n < 0 && errno == EINTR);
    if (n < 0 && errno == EAGAIN) return 0;
    if (n <= 0) return -1;
    struct cmsghdr *hdr = CMSG_FIRSTHDR(&msg);
    if (!hdr)
        return (size_t)n == io.iov_len && !(msg.msg_flags & (MSG_TRUNC | MSG_CTRUNC)) ? -2 : -1;
    if (hdr->cmsg_level != SOL_SOCKET || hdr->cmsg_type != SCM_RIGHTS ||
        hdr->cmsg_len != CMSG_LEN(sizeof(int))) return -1;
    int file;
    memcpy(&file, CMSG_DATA(hdr), sizeof file);
    struct stat st;
    int seals = fcntl(file, F_GET_SEALS);
    if ((size_t)n != io.iov_len || (msg.msg_flags & (MSG_TRUNC | MSG_CTRUNC)) ||
        seals < 0 || (seals & SEALED) != SEALED || fstat(file, &st) ||
        st.st_size <= 0 || st.st_size % (2 * sizeof(float))) {
        close(file);
        return -1;
    }
    const float *next = mmap(NULL, st.st_size, PROT_READ, MAP_SHARED, file, 0);
    close(file);
    if (next == MAP_FAILED) return -1;
    if (incoming.data) {
        munmap((void *)next, st.st_size);
        return -1;
    }
    incoming = (struct region){next, st.st_size / sizeof *next};
    return (int64_t)(incoming.samples / 2);
}

static void dispose(struct region *p) {
    if (p->data) munmap((void *)p->data, p->samples * sizeof *p->data);
    *p = (struct region){0};
}

void bmz_output_retire(uint64_t id) {
    if (id < sizeof regions / sizeof *regions) dispose(&regions[id]);
}

int32_t bmz_output_install(uint64_t id) {
    if (id >= sizeof regions / sizeof *regions || !incoming.data) return -1;
    dispose(&regions[id]);
    regions[id] = incoming;
    incoming = (struct region){0};
    return 0;
}

int32_t bmz_output_copy(uint64_t id, uint64_t offset, float *dst, size_t count) {
    if (id >= sizeof regions / sizeof *regions) return -1;
    const struct region *p = &regions[id];
    if (offset > p->samples || count > p->samples - offset) return -1;
    memcpy(dst, p->data + offset, count * sizeof *p->data);
    return 0;
}

int32_t bmz_output_reply(const uint64_t *receipt, size_t words) {
    ssize_t n = send(CONTROL, receipt, words * sizeof *receipt, MSG_DONTWAIT | MSG_NOSIGNAL);
    if (n < 0 && (errno == EAGAIN || errno == EINTR)) return 0;
    return n == (ssize_t)(words * sizeof *receipt) ? 1 : -1;
}

uint64_t bmz_output_now(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

int32_t bmz_output_until(uint64_t deadline) {
    struct timespec then = {deadline / 1000000000, deadline % 1000000000};
    int rc;
    do { rc = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &then, NULL); } while (rc == EINTR);
    return rc;
}

// Use Pulse's actual declarations, but resolve them only in an expressly
// audible worker. Never dlopen or probe a device in a controller or null sink.
static void *library;
static pa_simple *stream;
static __typeof__(&pa_simple_write) pulse_write;
static __typeof__(&pa_simple_get_latency) pulse_latency;
static __typeof__(&pa_simple_free) pulse_free;

int32_t bmz_output_open(void) {
    library = dlopen("libpulse-simple.so.0", RTLD_NOW | RTLD_LOCAL);
    if (!library) return -1;
    __typeof__(&pa_simple_new) create = dlsym(library, "pa_simple_new");
    pulse_write = dlsym(library, "pa_simple_write");
    pulse_latency = dlsym(library, "pa_simple_get_latency");
    pulse_free = dlsym(library, "pa_simple_free");
    if (!create || !pulse_write || !pulse_latency || !pulse_free) return -1;
    pa_sample_spec spec = {PA_SAMPLE_FLOAT32NE, 48000, 2};
    pa_buffer_attr attr = {UINT32_MAX, 3840 * 4, UINT32_MAX, 3840, UINT32_MAX};
    stream = create(NULL, "BMZ", PA_STREAM_PLAYBACK, NULL, "Audition", &spec, NULL, &attr, NULL);
    return stream ? 0 : -1;
}

int64_t bmz_output_write(const float *block, size_t count) {
    if (pulse_write(stream, block, count * sizeof *block, NULL) < 0) return -1;
    pa_usec_t delay = pulse_latency(stream, NULL);
    return delay == (pa_usec_t)-1 ? -1 : (int64_t)delay;
}

void bmz_output_device_close(void);
void bmz_output_seq_close(void);

void bmz_output_release(void) {
    bmz_output_device_close();
    bmz_output_seq_close();
    if (stream) pulse_free(stream);
    if (library) dlclose(library);
    dispose(&incoming);
    for (size_t i = 0; i < sizeof regions / sizeof *regions; i++) dispose(&regions[i]);
    close(CONTROL);
}
