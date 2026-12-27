#define _GNU_SOURCE
#include "wire.h"
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

struct channel { int32_t fd, pid; uint64_t cookie; };
static uint64_t cookie(int fd) {
    uint64_t id = 0;
    socklen_t size = sizeof id;
    return getsockopt(fd, SOL_SOCKET, SO_COOKIE, &id, &size) == 0 ? id : 0;
}
static int valid(const struct channel *c) {
    return c->cookie && c->pid > 1 && c->cookie == cookie(c->fd);
}

int32_t bmz_host_spawn(struct channel *out) {
    char path[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", path, sizeof path);
    if (n <= 0 || n >= (ssize_t)sizeof path) return -1;
    path[n] = 0;
    char *name = strrchr(path, '/');
    if (!name || name - path + sizeof "/bmz-host" > sizeof path) return -1;
    memcpy(name, "/bmz-host", sizeof "/bmz-host");
    int fd[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, fd)) return -1;
    uint64_t id = cookie(fd[0]);
    posix_spawn_file_actions_t a;
    posix_spawnattr_t attr;
    if (!id || posix_spawn_file_actions_init(&a)) goto fail;
    if (posix_spawnattr_init(&attr)) { posix_spawn_file_actions_destroy(&a); goto fail; }
    char *argv[] = {path, NULL};
    pid_t pid;
    int err = posix_spawnattr_setflags(&attr, POSIX_SPAWN_SETPGROUP) ||
              posix_spawnattr_setpgroup(&attr, 0) ||
              posix_spawn_file_actions_adddup2(&a, fd[1], CONTROL_FD) ||
              posix_spawn_file_actions_addclosefrom_np(&a, CONTROL_FD + 1) ||
              posix_spawn_file_actions_addopen(&a, 0, "/dev/null", O_RDONLY, 0) ||
              posix_spawn_file_actions_addopen(&a, 1, "/dev/null", O_WRONLY, 0) ||
              posix_spawn_file_actions_adddup2(&a, 1, 2) ||
              posix_spawn(&pid, path, &a, &attr, argv, environ);
    posix_spawn_file_actions_destroy(&a);
    posix_spawnattr_destroy(&attr);
    if (err) goto fail;
    close(fd[1]);
    *out = (struct channel){fd[0], pid, id};
    return 0;
fail:
    close(fd[0]);
    close(fd[1]);
    return -1;
}

void bmz_host_terminate(const struct channel *c) {
    if (!valid(c)) return;
    close(c->fd);
    // Keep our child unreaped until its process group has been killed. The
    // leader's PID cannot be reused meanwhile, even on a crash or timeout.
    kill(-c->pid, SIGKILL);
    kill(c->pid, SIGKILL);
    while (waitpid(c->pid, NULL, 0) < 0 && errno == EINTR) {}
}

static int64_t now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}
static int transfer(int fd, int writing, void *data, size_t size, int64_t until) {
    char *p = data;
    while (size) {
        int64_t left = until - now_ms();
        if (left <= 0) return -2;
        ssize_t n = writing ? send(fd, p, size, MSG_NOSIGNAL | MSG_DONTWAIT)
                            : recv(fd, p, size, MSG_DONTWAIT);
        if (n > 0) { p += n; size -= n; continue; }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            struct pollfd f = {fd, writing ? POLLOUT : POLLIN, 0};
            int rc = poll(&f, 1, (int)left);
            if (rc > 0 || (rc < 0 && errno == EINTR)) continue;
            if (!rc) return -2;
        }
        return -1;
    }
    return 0;
}

int32_t bmz_host_request(const struct channel *c, const uint64_t *words, size_t count,
                         const struct ClockData *clock, const uint8_t *path, size_t path_size,
                         const uint8_t *key, size_t key_size, const uint8_t *state, size_t state_size,
                         const struct EventData *events, size_t event_count,
                         float *pcm, size_t samples, const float *side, size_t side_size,
                         struct Reply *r) {
    if (!valid(c)) return -1;
    if (count != 5 || path_size > PATH_MAX || key_size > 65536 || state_size > MAX_STATE ||
        samples > MAX_FRAMES * 2 || samples % 2 || (side_size && side_size != samples) ||
        event_count > MAX_EVENTS) return -3;
    struct Command m = {BMZ_HOST_WIRE, words[0], words[1], words[2], words[3], 0, *clock,
                        path_size, key_size, state_size, event_count, samples / 2, side_size / 2};
    memcpy(&m.value, words + 4, sizeof m.value);
    int64_t until = now_ms() + (m.op == Close ? 1500 : m.op == Block ? 3000 : 10000);
#define TRANSFER(w, p, n) do { int rc = transfer(c->fd, w, (void *)(p), n, until); if (rc) return rc; } while (0)
    TRANSFER(1, &m, sizeof m);
    TRANSFER(1, path, path_size);
    TRANSFER(1, key, key_size);
    TRANSFER(1, state, state_size);
    TRANSFER(1, events, event_count * sizeof *events);
    TRANSFER(1, pcm, samples * sizeof *pcm);
    TRANSFER(1, side, side_size * sizeof *side);
    TRANSFER(0, r, sizeof *r);
    if (r->wire != BMZ_HOST_WIRE || r->text > MAX_TEXT ||
        r->frames != (r->error ? 0 : m.frames) ||
        (m.op == Pin ? r->state != (r->error ? 0 : m.parent)
                     : r->state > MAX_STATE || (r->state && (r->error || (m.op != Capture && m.op != Preview)))) ||
        (r->error && !r->text)) return -3;
    TRANSFER(0, pcm, r->frames * 2 * sizeof *pcm);
#undef TRANSFER
    return 0;
}

int32_t bmz_host_read(const struct channel *c, uint8_t *data, size_t size) {
    if (!valid(c) || size > MAX_STATE) return -3;
    return transfer(c->fd, 0, data, size, now_ms() + 10000);
}
