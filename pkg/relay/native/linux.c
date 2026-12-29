#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/random.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

// No pathname in a project is used for discovery, control or process launch.
// Abstract sockets disappear with the last open description (including on
// SIGKILL). Both directions check credentials before receiving any payload.
int bmz_relay_root(const char *path, size_t len, char *root, size_t cap,
                   uint64_t *key, size_t words) {
    char buf[PATH_MAX];
    if (!len || len >= sizeof buf || memchr(path, 0, len) || cap < PATH_MAX || words < 3) return -1;
    memcpy(buf, path, len); buf[len] = 0;
    struct stat s;
    if (stat(buf, &s) < 0 || !S_ISDIR(s.st_mode)) {
        char *slash = strrchr(buf, '/');
        if (slash) slash[slash == buf] = 0;
        else strcpy(buf, ".");
    }
    if (!realpath(buf, root) || stat(root, &s) || !S_ISDIR(s.st_mode)) return -1;
    key[0] = geteuid(); key[1] = s.st_dev; key[2] = s.st_ino;
    return (int)strlen(root);
}

uint64_t bmz_relay_now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000ULL + ts.tv_nsec / 1000000;
}

uint64_t bmz_relay_nonce(void) {
    uint64_t n;
    ssize_t rc;
    do rc = getrandom(&n, sizeof n, 0); while (rc < 0 && errno == EINTR);
    return rc == sizeof n ? n : 0;
}

static int peer(int fd) {
    struct ucred c;
    socklen_t n = sizeof c;
    if (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &c, &n) || n != sizeof c ||
        c.uid != geteuid() || c.pid <= 0) return -1;
    return c.pid;
}

int bmz_relay_pid(int fd) { return fd < 0 ? getpid() : peer(fd); }
void bmz_relay_close(int fd) { if (fd >= 0) close(fd); }

int bmz_relay_socket(const char *key, size_t len, int kind) {
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    if (!len || len >= sizeof addr.sun_path) return -EINVAL;
    memcpy(addr.sun_path + 1, key, len);
    socklen_t n = offsetof(struct sockaddr_un, sun_path) + 1 + len;
    int fd = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return -errno;
    int rc = kind ? bind(fd, (void *)&addr, n) : connect(fd, (void *)&addr, n);
    if (!rc && kind == 1) rc = listen(fd, 64);
    if (!rc && !kind && peer(fd) < 0) { errno = EPERM; rc = -1; }
    if (!rc) return fd;
    int err = errno;
    close(fd);
    return -err;
}

int bmz_relay_accept(int server) {
    int fd = accept4(server, NULL, NULL, SOCK_CLOEXEC | SOCK_NONBLOCK);
    if (fd >= 0 && peer(fd) < 0) { close(fd); return -1; }
    return fd;
}

// One packet per request. Truncation and short writes are never retried as
// another message. A full receive queue cannot block the event loop.
int bmz_relay_send(int fd, const void *data, size_t n) {
    ssize_t sent;
    do sent = send(fd, data, n, MSG_NOSIGNAL | MSG_DONTWAIT); while (sent < 0 && errno == EINTR);
    return sent == (ssize_t)n ? 0 : -1;
}

int bmz_relay_read(int fd, void *data, size_t n) {
    ssize_t got;
    do got = recv(fd, data, n, MSG_TRUNC | MSG_DONTWAIT); while (got < 0 && errno == EINTR);
    return got > 0 && got <= (ssize_t)n ? (int)got : -1;
}

int bmz_relay_poll(const int *fds, size_t n, uint8_t *ready, size_t cap, int ms) {
    struct pollfd p[128];
    if (n > 128 || n > cap) return -1;
    for (size_t i = 0; i < n; i++) p[i] = (struct pollfd){fds[i], POLLIN, 0};
    int count = poll(p, n, ms);
    if (count < 0 && errno == EINTR) count = 0;
    for (size_t i = 0; i < n; i++) ready[i] = count > 0 && p[i].revents != 0;
    return count;
}

int bmz_relay_replaced(void) {
    char path[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", path, sizeof path);
    if (n <= 0 || (size_t)n >= sizeof path) return 1;
    path[n] = 0;
    struct stat before, after;
    return stat("/proc/self/exe", &before) || stat(path, &after) ||
           before.st_dev != after.st_dev || before.st_ino != after.st_ino;
}

// Only a direct child of the authenticated peer can be enrolled. Keep the
// pidfd, not the number the peer provided; never signal a recycled pid.
int bmz_relay_watch(int socket, int pid) {
    if (pid < 1) return -1;
    int fd = syscall(SYS_pidfd_open, pid, 0);
    if (fd < 0) return -1;
    char path[80], line[256];
    snprintf(path, sizeof path, "/proc/%d/status", pid);
    FILE *file = fopen(path, "re");
    int parent = 0;
    if (file) {
        while (fgets(line, sizeof line, file) && sscanf(line, "PPid: %d", &parent) != 1) {}
        fclose(file);
    }
    if (parent > 0 && parent == peer(socket)) return fd;
    close(fd);
    return -1;
}

void bmz_relay_kill(int handle) {
    if (handle >= 0) syscall(SYS_pidfd_send_signal, handle, SIGKILL, NULL, 0);
}

#define CONTROL 3
#define WORKER_IMAGE 4
#define HANDOFF_NAME "bmz:handoff"

// Pin the sibling before opening the library. An atomic rebuild can unlink
// either executable while this window is still using its original protocol.
// Only Desk keeps this fd, and only until it exits.
static int sibling = -1;

static int usable(int fd) {
    struct stat s;
    return fd >= 0 && !fstat(fd, &s) && S_ISREG(s.st_mode) && !(s.st_mode & 0022) &&
           (s.st_uid == geteuid() || s.st_uid == 0) && !faccessat(fd, "", X_OK, AT_EMPTY_PATH | AT_EACCESS);
}

void bmz_relay_pin_worker(void) {
    char path[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", path, sizeof path);
    if (sibling >= 0 || n <= 0 || (size_t)n >= sizeof path) return;
    path[n] = 0;
    char *base = strrchr(path, '/');
    if (!base || strcmp(base, "/bmz-desk")) return;
    strcpy(base, "/bmz");
    int fd = open(path, O_PATH | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0) return;
    // Never let the child stdio or control dup2 actions overwrite our source.
    if (usable(fd)) sibling = fd < WORKER_IMAGE ? fcntl(fd, F_DUPFD_CLOEXEC, WORKER_IMAGE) : fd;
    if (sibling != fd) close(fd);
}

static int executable(char path[PATH_MAX], int desk, int worker) {
    if (!desk) { strcpy(path, "/proc/self/exe"); return 0; }
    if (!usable(sibling)) return -1;
    snprintf(path, PATH_MAX, "/proc/self/fd/%d", worker ? WORKER_IMAGE : sibling);
    return 0;
}

// Only supervisory launches may be redirected. Worker children must still
// come from the running binary; never interpret MZ_DAEMON as a BMZ path.
static int supervisor(char path[PATH_MAX], int desk) {
    const char *configured = getenv("BMZ_DAEMON");
    if (!configured || !*configured) return executable(path, desk, 0);
    struct stat s;
    if (*configured != '/' || strlen(configured) >= PATH_MAX ||
        lstat(configured, &s) || !S_ISREG(s.st_mode) || (s.st_mode & 0022) ||
        (s.st_uid != geteuid() && s.st_uid != 0) || access(configured, X_OK)) return -1;
    strcpy(path, configured);
    return 0;
}

// Only recover a listener served by this installation's CLI.
// A socket name or process name alone is not authority for a forced signal.
int bmz_relay_recover(int socket, int desk) {
    char exe[PATH_MAX];
    if (supervisor(exe, desk)) return -1;
    int pid = peer(socket);
    if (pid <= 0) return -1;
    int handle = syscall(SYS_pidfd_open, pid, 0);
    if (handle < 0) return -1;
    char path[80];
    snprintf(path, sizeof path, "/proc/%d/exe", pid);
    struct stat a, b;
    int ok = !stat(path, &a) && !stat(exe, &b) && a.st_dev == b.st_dev &&
             a.st_ino == b.st_ino && peer(socket) == pid;
    int rc = ok ? (int)syscall(SYS_pidfd_send_signal, handle, SIGKILL, NULL, 0) : -1;
    close(handle);
    return rc;
}

// A staged sibling offers its build on a private socket before touching the
// project listener. An ordinary serve (including an explicit restart) never
// waits for, or inherits, such an authorization.
int bmz_relay_handoff(void) {
    return !strcmp(program_invocation_name, HANDOFF_NAME) ? CONTROL : -1;
}

int bmz_relay_detach(const char *path, size_t n, int desk) {
    char root[PATH_MAX], exe[PATH_MAX];
    if (!n || n >= sizeof root || memchr(path, 0, n)) return -1;
    memcpy(root, path, n); root[n] = 0;
    int staged = desk == 2;
    if (staged ? executable(exe, 1, 0) : supervisor(exe, desk)) return -1;
    int pair[2] = {-1, -1};
    if (staged && socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0, pair)) return -1;
    char *argv[] = {staged ? HANDOFF_NAME : "bmz", "daemon", "serve", "--root", root, NULL};
    pid_t pid = fork();
    if (!pid) {
        if (setsid() < 0) _exit(1);
        pid_t server = fork();
        if (server < 0) _exit(1);
        if (server) _exit(0);
        int fd = open("/dev/null", O_RDWR);
        if (fd < 0 || dup2(fd, 0) < 0 || dup2(fd, 1) < 0 || dup2(fd, 2) < 0) _exit(1);
        // The pinned CLI must remain available through execve, not after it.
        if (close_range(3, UINT_MAX, CLOSE_RANGE_CLOEXEC)) _exit(1);
        if (staged && (dup2(pair[1], CONTROL) < 0 || fcntl(CONTROL, F_SETFD, 0))) _exit(1);
        execve(exe, argv, environ);
        _exit(1);
    }
    bmz_relay_close(pair[1]);
    if (pid > 0) {
        int status;
        pid_t child;
        do child = waitpid(pid, &status, 0); while (child < 0 && errno == EINTR);
        if (child == pid && WIFEXITED(status) && !WEXITSTATUS(status)) return staged ? pair[0] : 0;
    }
    bmz_relay_close(pair[0]);
    return -1;
}

// Exec, rather than running Blood after fork. The only admission capability is
// a private socket from the live controller. No environment switch, worker
// path or command line supplied by the project or the daemon is interpreted.
#define WORKER_NAME "bmz:supervised"
#define SEALED (F_SEAL_WRITE | F_SEAL_GROW | F_SEAL_SHRINK | F_SEAL_SEAL)

// Delivered after registration, not by ambient fd number. An audio job can
// also supply a sealed host-state snapshot, never a path to reopen.
union rights { struct cmsghdr align; char bytes[CMSG_SPACE(2 * sizeof(int))]; };
static int destination = -1, state = -1;
static size_t remaining;

int bmz_relay_admit(int fd, const void *data, size_t len, int audio, int input) {
    if (audio < 0) return input < 0 ? bmz_relay_send(fd, data, len) : -1;
    int files[] = {audio, input};
    size_t bytes = input < 0 ? sizeof(int) : sizeof files;
    union rights rights = {0};
    struct iovec io = {(void *)data, len};
    struct msghdr msg = {.msg_iov = &io, .msg_iovlen = 1,
        .msg_control = rights.bytes, .msg_controllen = CMSG_SPACE(bytes)};
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(bytes);
    memcpy(CMSG_DATA(c), files, bytes);
    ssize_t n;
    do n = sendmsg(fd, &msg, MSG_NOSIGNAL | MSG_DONTWAIT); while (n < 0 && errno == EINTR);
    return n == (ssize_t)len ? 0 : -1;
}

static int immutable(int fd) {
    int seals = fcntl(fd, F_GET_SEALS);
    return seals >= 0 && (seals & SEALED) == SEALED;
}

// Strip the procfs suffix only for comparisons, never to reopen a deleted image.
static ssize_t image_name(const char *path, char name[PATH_MAX], const struct stat *file) {
    ssize_t n = readlink(path, name, PATH_MAX);
    if (n <= 0 || n >= PATH_MAX) return -1;
    static const char deleted[] = " (deleted)";
    const ssize_t len = sizeof deleted - 1;
    if (!file->st_nlink && n > len && !memcmp(name + n - len, deleted, len)) n -= len;
    return n;
}

// A build mismatch alone is not an upgrade. Require a deleted CLI from the
// same installation as the *current* Desk and its pinned, still-installed CLI.
// An intentionally redirected supervisor is never an automatic upgrade target.
int bmz_relay_successor(int socket, int desk) {
    const char *configured = getenv("BMZ_DAEMON");
    int pid = peer(socket);
    if ((configured && *configured) || pid <= 0) return 0;
    char other[80], cli[PATH_MAX], gui[PATH_MAX];
    snprintf(other, sizeof other, "/proc/%d/exe", pid);
    const char *old = desk ? other : "/proc/self/exe";
    const char *current = desk ? "/proc/self/exe" : other;
    struct stat a, b, installed, pinned;
    if (stat(old, &a) || a.st_nlink || stat(current, &b) || !b.st_nlink) return 0;
    ssize_t n = image_name(old, cli, &a), k = image_name(current, gui, &b);
    if (n < 4 || k != n + 5 || memcmp(cli + n - 4, "/bmz", 4) ||
        memcmp(gui, cli, n) || memcmp(gui + n, "-desk", 5)) return 0;
    gui[k] = 0;
    if (stat(gui, &installed) || b.st_dev != installed.st_dev || b.st_ino != installed.st_ino) return 0;
    gui[n] = 0;
    int fd = open(gui, O_PATH | O_NOFOLLOW | O_CLOEXEC);
    int ok = usable(fd) && (!desk || (!fstat(fd, &installed) && !fstat(sibling, &pinned) &&
             installed.st_dev == pinned.st_dev && installed.st_ino == pinned.st_ino));
    bmz_relay_close(fd);
    return ok;
}

int bmz_relay_worker(const char *admission, size_t len) {
    // argv[0] can only *require* authentication. It cannot grant it. If the
    // controller died before exec, never redispatch the orphan as a new CLI.
    if (strcmp(program_invocation_name, WORKER_NAME)) return 0;
    pid_t parent = getppid();
    if (parent <= 1 || peer(CONTROL) != parent) _exit(125);
    char path[80], name[PATH_MAX], own[PATH_MAX];
    snprintf(path, sizeof path, "/proc/%d/exe", parent);
    struct stat a, b;
    if (stat(path, &a) || stat("/proc/self/exe", &b)) _exit(125);
    int desk = a.st_ino != b.st_ino || a.st_dev != b.st_dev;
    if (desk) {
        struct stat image;
        if (fstat(WORKER_IMAGE, &image) || image.st_dev != b.st_dev || image.st_ino != b.st_ino) _exit(125);
        close(WORKER_IMAGE);
        ssize_t n = image_name(path, name, &a);
        ssize_t k = image_name("/proc/self/exe", own, &b);
        if (k < 4 || n != k + 5 || memcmp(own + k - 4, "/bmz", 4) || memcmp(name, own, k) ||
            memcmp(name + k, "-desk", 5) || !immutable(STDIN_FILENO) ||
            fcntl(STDIN_FILENO, F_SETFD, FD_CLOEXEC)) _exit(125);
    }
    if (prctl(PR_SET_PDEATHSIG, SIGKILL) || getppid() != parent) _exit(125);
    char go[128];
    union rights rights;
    struct iovec io = {go, sizeof go};
    struct msghdr msg = {.msg_iov = &io, .msg_iovlen = 1,
        .msg_control = rights.bytes, .msg_controllen = sizeof rights.bytes};
    ssize_t n;
    do n = recvmsg(CONTROL, &msg, MSG_CMSG_CLOEXEC); while (n < 0 && errno == EINTR);
    if (n <= 0 || (msg.msg_flags & (MSG_TRUNC | MSG_CTRUNC)) ||
        (size_t)n != len || len > sizeof go || memcmp(go, admission, len)) _exit(125);
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    if (c) {
        int files[2] = {-1, -1};
        if (!desk || c->cmsg_level != SOL_SOCKET || c->cmsg_type != SCM_RIGHTS ||
            (c->cmsg_len != CMSG_LEN(sizeof(int)) && c->cmsg_len != CMSG_LEN(sizeof files)) ||
            CMSG_NXTHDR(&msg, c)) _exit(125);
        memcpy(files, CMSG_DATA(c), c->cmsg_len - CMSG_LEN(0));
        struct stat st;
        if (fcntl(files[0], F_GET_SEALS) != F_SEAL_GROW || fstat(files[0], &st) ||
            !S_ISREG(st.st_mode) || st.st_size <= 0 || st.st_size % (2 * sizeof(float)) ||
            (files[1] >= 0 && !immutable(files[1]))) _exit(125);
        remaining = st.st_size / sizeof(float);
        destination = files[0];
        state = files[1];
    }
    close(CONTROL);
    return 1;
}

static int write_all(int fd, const void *data, size_t size) {
    const char *src = data;
    while (size) {
        ssize_t n = write(fd, src, size);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return -1;
        src += n;
        size -= n;
    }
    return 0;
}

int bmz_relay_sealed(const char *data, size_t size) {
    int fd = memfd_create("bmz-snapshot", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) return -1;
    if (!write_all(fd, data, size) && lseek(fd, 0, SEEK_SET) == 0 &&
        !fcntl(fd, F_ADD_SEALS, SEALED)) return fd;
    close(fd);
    return -1;
}

int bmz_relay_read_state(void *data, size_t size) {
    int fd = state;
    if (fd < 0) return -1;
    state = -1;
    struct stat st;
    size_t pos = 0;
    if (!fstat(fd, &st) && st.st_size > 0 && (uint64_t)st.st_size == size) {
        while (pos < size) {
            ssize_t n = pread(fd, (char *)data + pos, size - pos, pos);
            if (n < 0 && errno == EINTR) continue;
            if (n <= 0) break;
            pos += n;
        }
    }
    close(fd);
    return pos == size && pos ? 0 : -1;
}

// Set the hard ceiling before admission. The sparse tail costs no PCM
// storage; the shared description's write cursor marks the produced prefix.
int bmz_relay_scratch(uint64_t limit) {
    if (limit > INT64_MAX / sizeof(float)) return -1;
    int fd = memfd_create("bmz-pcm", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) return -1;
    if (!ftruncate(fd, limit * sizeof(float)) && !fcntl(fd, F_ADD_SEALS, F_SEAL_GROW)) return fd;
    close(fd);
    return -1;
}

int bmz_relay_append_audio(const float *samples, size_t count) {
    if (destination < 0 || count > remaining) return -1;
    if (write_all(destination, samples, count * sizeof(float))) {
        close(destination);
        destination = -1;
        return -1;
    }
    remaining -= count;
    return 0;
}

// Seal before inspecting the result. A surviving writable shared mapping
// makes F_SEAL_WRITE fail: no mutable fallback or partially trusted size.
uint64_t bmz_relay_seal_audio(int fd, uint64_t limit) {
    struct stat st;
    off_t end = lseek(fd, 0, SEEK_CUR);
    if (end < 0 || ftruncate(fd, end) || fcntl(fd, F_ADD_SEALS, SEALED) ||
        fstat(fd, &st) || st.st_size != end ||
        st.st_size % (2 * sizeof(float)) || st.st_size / sizeof(float) > limit) return UINT64_MAX;
    return st.st_size / sizeof(float);
}

int bmz_relay_copy_audio(int fd, uint64_t offset, float *samples, size_t count) {
    struct stat st;
    if (!immutable(fd) || fstat(fd, &st) || st.st_size <= 0 || st.st_size % (2 * sizeof(float))) return -1;
    size_t total = st.st_size / sizeof(float);
    if (offset > total || count > total - offset) return -1;
    if (!count) return 0;
    const float *src = mmap(NULL, st.st_size, PROT_READ, MAP_SHARED, fd, 0);
    if (src == MAP_FAILED) return -1;
    memcpy(samples, src + offset, count * sizeof(float));
    return munmap((void *)src, st.st_size);
}

int bmz_relay_spawn(const char *args, size_t n, const char *payload, size_t size,
                    int *out, size_t cap) {
    int desk = size != 0;
    char exe[PATH_MAX];
    if (cap < 5 || (!desk && (!n || args[n-1]))) return -1;
    if (executable(exe, desk, 1)) return -2;
    char *snapshot[] = {WORKER_NAME, "__snapshot", NULL};
    char **argv = snapshot;
    if (!desk) {
        size_t count = 0;
        for (size_t i = 0; i < n; i++) count += args[i] == 0;
        argv = calloc(count + 2, sizeof *argv);
        if (!argv) return -1;
        argv[0] = WORKER_NAME;
        for (size_t i = 0, j = 1; i < n; i += strlen(args+i) + 1) argv[j++] = (char *)args + i;
    }
    int pair[2] = {-1, -1}, stream[2] = {-1, -1}, input = -1, rc = -1;
    int progress[2] = {-1, -1};
    if (socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0, pair)) goto done;
    if (desk && ((input = bmz_relay_sealed(payload, size)) < 0 || pipe2(stream, O_CLOEXEC) ||
                 pipe2(progress, O_CLOEXEC) || fcntl(stream[0], F_SETFL, O_NONBLOCK) ||
                 fcntl(progress[0], F_SETFL, O_NONBLOCK))) goto done;
    posix_spawn_file_actions_t act;
    posix_spawnattr_t attr;
    if (posix_spawnattr_init(&attr)) goto done;
    if (posix_spawnattr_setflags(&attr, POSIX_SPAWN_SETPGROUP) ||
        posix_spawnattr_setpgroup(&attr, 0) || posix_spawn_file_actions_init(&act)) {
        posix_spawnattr_destroy(&attr);
        goto done;
    }
    pid_t pid;
    int failed = (desk && (posix_spawn_file_actions_adddup2(&act, input, 0) ||
                          posix_spawn_file_actions_adddup2(&act, stream[1], 1) ||
                          posix_spawn_file_actions_adddup2(&act, progress[1], 2))) ||
                 posix_spawn_file_actions_adddup2(&act, pair[1], CONTROL) ||
                 (desk && posix_spawn_file_actions_adddup2(&act, sibling, WORKER_IMAGE)) ||
                 posix_spawn_file_actions_addclosefrom_np(&act, (desk ? WORKER_IMAGE : CONTROL) + 1) ||
                 posix_spawn(&pid, exe, &act, &attr, argv, environ);
    posix_spawnattr_destroy(&attr);
    posix_spawn_file_actions_destroy(&act);
    if (failed) goto done;
    int handle = syscall(SYS_pidfd_open, pid, 0);
    if (handle < 0) {
        close(pair[0]); pair[0] = -1;
        while (waitpid(pid, NULL, 0) < 0 && errno == EINTR) {}
        goto done;
    }
    out[0] = pid; out[1] = handle; out[2] = pair[0]; out[3] = stream[0];
    out[4] = progress[0];
    pair[0] = stream[0] = progress[0] = -1;
    rc = 0;
done:
    if (!desk) free(argv);
    bmz_relay_close(pair[0]); bmz_relay_close(pair[1]);
    bmz_relay_close(input); bmz_relay_close(stream[0]); bmz_relay_close(stream[1]);
    bmz_relay_close(progress[0]); bmz_relay_close(progress[1]);
    return rc;
}

int bmz_relay_drain(int fd, void *data, size_t cap) {
    ssize_t n;
    do n = read(fd, data, cap); while (n < 0 && errno == EINTR);
    if (n < 0 && errno == EAGAIN) return -2;
    return (int)n;
}

int bmz_relay_reap(int pid) {
    // The direct child is still waitable, so its private group id cannot be
    // recycled. Reap descendants' group even on an unexpected worker crash.
    if (pid <= 1) return -1;
    kill(-pid, SIGKILL);
    int status;
    pid_t rc;
    do rc = waitpid(pid, &status, 0); while (rc < 0 && errno == EINTR);
    if (rc == pid && WIFEXITED(status)) return WEXITSTATUS(status);
    return rc == pid && WIFSIGNALED(status) ? -WTERMSIG(status) : -1;
}
