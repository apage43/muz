#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

// Only OS transport lives here. The caller validates every message and owns
// the only reference to the child. Cancellation never races a recycled PID.
static _Atomic uint64_t generation, completed;
void bmz_singer_cancel(void) { atomic_fetch_add(&generation, 1); }
uint64_t bmz_singer_epoch(void) { return atomic_load(&generation); }
void bmz_singer_update(uint64_t n) { atomic_store(&completed, n); }
uint64_t bmz_singer_progress(void) { return atomic_load(&completed); }

typedef struct {
    int lease, output;
    pid_t pid;
    uint64_t until, epoch;
    size_t cur, used;
    char bytes[8192];
} Child;

static uint64_t now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static int deadline(Child *c) {
    if (c->epoch != bmz_singer_epoch()) return -2;
    if (now_ms() >= c->until) return -3;
    return 0;
}

// Abstract sockets are released even if the owner crashes. Nothing in a
// writable directory can redirect this user-wide lease or replace its inode.
static int acquire(Child *c) {
    struct sockaddr_un addr = { .sun_family = AF_UNIX };
    int n = snprintf(addr.sun_path + 1, sizeof addr.sun_path - 1, "bmz-singer-%u", (unsigned)getuid());
    c->lease = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (c->lease < 0) return -1;
    while (bind(c->lease, (struct sockaddr *)&addr, offsetof(struct sockaddr_un, sun_path) + n + 1)) {
        if (errno != EADDRINUSE && errno != EINTR) return -1;
        int status = deadline(c);
        if (status) return status;
        poll(NULL, 0, 20);
    }
    return deadline(c);
}

void bmz_singer_close(uint64_t token) {
    Child *c = (Child *)(uintptr_t)token;
    if (c->pid > 0) {
        kill(-c->pid, SIGKILL);
        kill(c->pid, SIGKILL);
        while (waitpid(c->pid, NULL, 0) < 0 && errno == EINTR) {}
    }
    if (c->output >= 0) close(c->output);
    if (c->lease >= 0) close(c->lease);
    free(c);
}

static int overridden(const char *s) {
    return !strncmp(s, "BMZ_PIECE_ROOT=", 15) || !strncmp(s, "MZ_PIECE_ROOT=", 14) ||
           !strncmp(s, "BMZ_VOCAL_CONFIG=", 17) || !strncmp(s, "MZ_VOCAL_CONFIG=", 16) ||
           !strncmp(s, "BMZ_VOCAL_CACHE_DIR=", 20) || !strncmp(s, "MZ_VOCAL_CACHE_DIR=", 19);
}

// The Desk cancels a job by terminating its process. A parent-death signal
// on the executable alone would strand Python's CUDA helpers, because that
// signal is cleared across fork. Keep a separate group leader to reap it and
// tear down the whole group even if the job itself is killed mid-request.
static void abandoned(int sig) {
    (void)sig;
    kill(0, SIGKILL);
    _exit(126);
}

static void supervise(pid_t parent, int input, int output, int log, char **argv, char **envp) {
    struct sigaction action = {.sa_handler = abandoned};
    sigset_t empty;
    sigemptyset(&action.sa_mask);
    sigemptyset(&empty);
    if (setpgid(0, 0) || sigaction(SIGUSR2, &action, NULL) ||
        sigprocmask(SIG_SETMASK, &empty, NULL) || prctl(PR_SET_PDEATHSIG, SIGUSR2) ||
        getppid() != parent || dup2(input, 0) < 0 || dup2(output, 1) < 0 ||
        dup2(log, 2) < 0 || close_range(3, ~0u, 0)) _exit(126);
    pid_t child = fork();
    if (child < 0) _exit(126);
    if (child == 0) {
        if (prctl(PR_SET_PDEATHSIG, SIGKILL) || getppid() != getpgrp()) _exit(126);
        execve(argv[0], argv, envp);
        _exit(127);
    }
    close(0);
    close(1);
    close(2);
    int status;
    while (waitpid(child, &status, 0) < 0) if (errno != EINTR) _exit(126);
    _exit(WIFEXITED(status) ? WEXITSTATUS(status) : 126);
}

// Input is a seekable, anonymous descriptor: a worker that never reads stdin
// cannot stall its caller in write(2). No shell, no environment substitution.
int32_t bmz_singer_start(const char *spec, size_t len, const char *line, size_t bytes,
                         uint64_t timeout, uint64_t epoch, uint64_t *token, size_t count) {
    if (count != 1 || !len || spec[len - 1] || !bytes) return -1;
    Child *c = calloc(1, sizeof *c);
    if (!c) return -1;
    c->output = c->lease = -1;
    c->epoch = epoch;
    c->until = now_ms() + timeout;
    int err = acquire(c);
    if (err) { bmz_singer_close((uintptr_t)c); return err; }
    // Waiting for another session's GPU lease is bounded independently
    // and must not consume this batch's synthesis allowance.
    c->until = now_ms() + timeout;
    err = -1;
    int input = -1, log = -1, out[2] = {-1, -1};
    char **envp = NULL, *argv[260];
    size_t argc = 0, size = 0;
    for (size_t i = 0; i < len; i += strlen(spec + i) + 1) {
        if (argc == 259) goto done;
        argv[argc++] = (char *)spec + i;
    }
    enum { settings = 6 };
    if (argc <= settings || argv[settings][0] != '/') goto done;
    argv[argc] = NULL;
    while (environ[size]) ++size;
    envp = calloc(size + settings + 1, sizeof *envp);
    if (!envp) goto done;
    size_t e = 0;
    for (size_t i = 0; i < settings; i++) if (*argv[i]) envp[e++] = argv[i];
    for (size_t i = 0; i < size; i++) if (!overridden(environ[i])) envp[e++] = environ[i];
    input = memfd_create("bmz-vocal-input", MFD_CLOEXEC);
    log = open("/dev/null", O_WRONLY | O_CLOEXEC);
    if (input < 0 || log < 0 || pipe2(out, O_CLOEXEC)) goto done;
    for (size_t off = 0; off < bytes;) {
        ssize_t written = write(input, line + off, bytes - off);
        if (written < 0 && errno == EINTR) continue;
        if (written <= 0) goto done;
        off += (size_t)written;
    }
    if (lseek(input, 0, SEEK_SET) < 0 || fcntl(out[0], F_SETFL, O_NONBLOCK)) goto done;
    pid_t parent = getpid();
    c->pid = fork();
    if (c->pid == 0) supervise(parent, input, out[1], log, argv + settings, envp);
    if (c->pid < 0) goto done;
    setpgid(c->pid, c->pid);
    c->output = out[0]; out[0] = -1;
    token[0] = (uintptr_t)c;
    err = 0;
done:
    free(envp);
    if (out[0] >= 0) close(out[0]);
    if (out[1] >= 0) close(out[1]);
    if (input >= 0) close(input);
    if (log >= 0) close(log);
    if (err) bmz_singer_close((uintptr_t)c);
    return err;
}

// A final response ends the synthesis deadline. Bound cleanup separately:
// neither a lingering helper nor a stream of log messages can hang the job.
void bmz_singer_answered(uint64_t token) {
    Child *c = (Child *)(uintptr_t)token;
    c->until = now_ms() + 10000;
}

// Positive: bytes including newline if present. Keep the leader unreaped
// until close so its process group cannot be reused.
int32_t bmz_singer_line(uint64_t token, char *dst, size_t cap) {
    Child *c = (Child *)(uintptr_t)token;
    size_t n = 0;
    for (;;) {
        int err = deadline(c);
        if (err) return err;
        while (c->cur < c->used) {
            if (n == cap) return -4;
            dst[n++] = c->bytes[c->cur++];
            if (dst[n - 1] == '\n') return (int32_t)n;
        }
        ssize_t got = read(c->output, c->bytes, sizeof c->bytes);
        if (got > 0) { c->cur = 0; c->used = (size_t)got; continue; }
        if (got < 0 && errno == EINTR) continue;
        if (got < 0 && errno != EAGAIN) return -1;
        if (!got && n) return (int32_t)n;
        siginfo_t info = {0};
        if (waitid(P_PID, c->pid, &info, WNOHANG | WNOWAIT | WEXITED)) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (info.si_pid) {
            if (info.si_code != CLD_EXITED || info.si_status) return -5;
            if (!got) return 0;
            // A descendant may still hold stdout; only buffered bytes count.
            struct pollfd fd = {c->output, POLLIN, 0};
            if (poll(&fd, 1, 0) <= 0) return (int32_t)n;
        }
        struct pollfd fd = {got ? c->output : -1, POLLIN, 0};
        poll(&fd, 1, got ? 20 : 5);
    }
}

void bmz_singer_report(uint64_t percent) {
    char line[48];
    int n = snprintf(line, sizeof line, "BMZ_SINGER_PROGRESS %llu\n", (unsigned long long)percent);
    (void)write(STDERR_FILENO, line, (size_t)n);
}
