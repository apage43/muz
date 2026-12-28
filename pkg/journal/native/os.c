#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/openat2.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/xattr.h>
#include <unistd.h>

// All calls borrow their buffers. Handles and nonnegative results are distinct
// from -errno. Never resolve a project-relative symlink or cross a mount.
static int name(char out[PATH_MAX], const char *s, size_t n) {
    if (!n || n >= PATH_MAX || memchr(s, '\0', n)) return -EINVAL;
    memcpy(out, s, n);
    out[n] = 0;
    return 0;
}

static int beneath(int root, const char *path, int flags) {
    struct open_how how = {
        .flags = flags | O_CLOEXEC,
        .resolve = RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV,
    };
    int fd = syscall(SYS_openat2, root, path, &how, sizeof how);
    return fd < 0 ? -errno : fd;
}

// Only read-only discovery may start outside a pinned project directory.
// Its path must already be absolute; never follow an intermediate alias.
static int absolute(const char *path, int flags) {
    if (path[0] != '/') return -EINVAL;
    struct open_how how = {
        .flags = flags | O_CLOEXEC,
        .resolve = RESOLVE_NO_SYMLINKS,
    };
    int fd = syscall(SYS_openat2, AT_FDCWD, path, &how, sizeof how);
    return fd < 0 ? -errno : fd;
}

// Pin the parent before any operation that takes a basename rather than a file descriptor.
static int parent(int root, char buf[PATH_MAX], const char *s, size_t n, const char **leaf) {
    int rc = name(buf, s, n);
    if (rc < 0) return rc;
    char *slash = strrchr(buf, '/');
    *leaf = slash ? slash + 1 : buf;
    if (!**leaf || !strcmp(*leaf, ".") || !strcmp(*leaf, "..")) return -EINVAL;
    if (slash) *slash = 0;
    return beneath(root, slash ? buf : ".", O_RDONLY | O_DIRECTORY);
}

int bmz_journal_lock(const char *s, size_t n) {
    char buf[PATH_MAX];
    int rc = name(buf, s, n);
    if (rc < 0) return rc;
    int fd = open(buf, O_DIRECTORY | O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0) return -errno;
    while (flock(fd, LOCK_EX) < 0) {
        if (errno == EINTR) continue;
        rc = -errno;
        close(fd);
        return rc;
    }
    return fd;
}

void bmz_journal_close(int fd) { close(fd); }

int bmz_journal_directory(int root, const char *s, size_t n) {
    char buf[PATH_MAX];
    int rc = name(buf, s, n);
    if (rc < 0) return rc;
    int flags = O_DIRECTORY | O_RDONLY;
    return root == AT_FDCWD ? absolute(buf, flags) : beneath(root, buf, flags);
}

// Compact a getdents64 batch into (kind, byte length, basename) records.
// Each output record is smaller than the corresponding kernel record.
int bmz_journal_entries(int fd, unsigned char *out, size_t capacity) {
    struct dirent64 block[32];
    size_t want = capacity < sizeof block ? capacity : sizeof block;
    long got;
    do { got = syscall(SYS_getdents64, fd, block, want); } while (got < 0 && errno == EINTR);
    if (got < 0) return -errno;
    int used = 0;
    for (long i = 0; i < got;) {
        struct dirent64 *entry = (struct dirent64 *)((char *)block + i);
        unsigned char kind = entry->d_type;
        if (kind == DT_UNKNOWN) {
            struct stat st;
            if (fstatat(fd, entry->d_name, &st, AT_SYMLINK_NOFOLLOW)) return -errno;
            kind = IFTODT(st.st_mode);
        }
        size_t len = strlen(entry->d_name);
        if (len > UINT8_MAX) return -ENAMETOOLONG;
        out[used++] = kind == DT_REG ? 1 : kind == DT_LNK ? 2 : 0;
        out[used++] = (unsigned char)len;
        memcpy(out + used, entry->d_name, len);
        used += (int)len;
        i += entry->d_reclen;
    }
    return used;
}

int bmz_journal_same_dir(int root, const char *s, size_t n, int fd) {
    int other = bmz_journal_directory(root, s, n);
    if (other < 0) return other;
    struct stat a, b;
    int rc = fstat(fd, &a) || fstat(other, &b) ? -errno :
             a.st_dev == b.st_dev && a.st_ino == b.st_ino;
    close(other);
    return rc;
}

int bmz_journal_mkdir_exclusive(int root, const char *s, size_t n) {
    char buf[PATH_MAX];
    const char *leaf;
    int dir = parent(root, buf, s, n, &leaf);
    if (dir < 0) return dir;
    int rc = mkdirat(dir, leaf, 0700) || fsync(dir) ? -errno : 0;
    close(dir);
    return rc;
}

int bmz_journal_rmdir(int root, const char *s, size_t n) {
    char buf[PATH_MAX];
    const char *leaf;
    int dir = parent(root, buf, s, n, &leaf);
    if (dir < 0) return dir;
    int rc = unlinkat(dir, leaf, AT_REMOVEDIR) || fsync(dir) ? -errno : 0;
    close(dir);
    return rc;
}

int bmz_journal_mkdir(int root, const char *s, size_t n, int private_dir) {
    char buf[PATH_MAX];
    const char *leaf;
    int dir = parent(root, buf, s, n, &leaf);
    if (dir < 0) return dir;
    int rc = 0;
    if (mkdirat(dir, leaf, 0700) < 0 && errno != EEXIST) rc = -errno;
    if (!rc) {
        int fd = beneath(dir, leaf, O_DIRECTORY | O_RDONLY);
        if (fd < 0) rc = fd;
        else {
            struct stat st;
            if (private_dir && fstat(fd, &st)) rc = -errno;
            else if (private_dir && (st.st_uid != geteuid() || (st.st_mode & 077))) rc = -EPERM;
            close(fd);
        }
    }
    if (!rc && fsync(dir)) rc = -errno;
    close(dir);
    return rc;
}

static int open_regular(int root, const char *s, size_t n, int external) {
    char buf[PATH_MAX];
    int rc = name(buf, s, n);
    if (rc < 0) return rc;
    int flags = O_RDONLY | O_NONBLOCK | O_NOCTTY;
    int fd = external ? absolute(buf, flags) : beneath(root, buf, flags);
    if (fd < 0) return fd;
    struct stat st;
    if (fstat(fd, &st)) rc = -errno;
    else if (!S_ISREG(st.st_mode) || st.st_nlink != 1) rc = -EINVAL;
    if (rc < 0) close(fd);
    return rc < 0 ? rc : fd;
}

int bmz_journal_open(int root, const char *s, size_t n) {
    return open_regular(root, s, n, 0);
}

int bmz_journal_external(const char *s, size_t n) {
    return open_regular(AT_FDCWD, s, n, 1);
}

// Import lookup tests file *kind*, not readability or directory existence.
// O_PATH never opens a device or blocks on a FIFO. Keep the original spelling
// (including parents before "..") and the same no-alias rule as byte guards.
static int probe_file(int root, const char *s, size_t n, struct stat *st) {
    char buf[PATH_MAX];
    int rc = name(buf, s, n);
    if (rc < 0) return rc;
    int fd = buf[0] == '/' ? absolute(buf, O_PATH) : beneath(root, buf, O_PATH);
    if (fd == -ENOENT || fd == -ENOTDIR) return 0;
    if (fd < 0) return fd;
    rc = fstat(fd, st) ? -errno : S_ISREG(st->st_mode);
    close(fd);
    return rc;
}

int bmz_journal_probe(int root, const char *path, size_t n, const char *resolved, size_t len) {
    struct stat actual, expected;
    int rc = probe_file(root, path, n, &actual);
    if (rc < 0) return rc;
    if (!len) return !rc;
    if (!rc) return 0;
    rc = probe_file(root, resolved, len, &expected);
    if (rc <= 0) return rc;
    return actual.st_dev == expected.st_dev && actual.st_ino == expected.st_ino;
}

int bmz_journal_chunk(int fd, unsigned char *out, size_t n) {
    if (n > INT_MAX) return -EINVAL;
    ssize_t got;
    do { got = read(fd, out, n); } while (got < 0 && errno == EINTR);
    return got < 0 ? -errno : (int)got;
}

int64_t bmz_journal_size(int fd) {
    struct stat st;
    return fstat(fd, &st) ? -errno : st.st_size;
}

int bmz_journal_read(int fd, unsigned char *out, size_t n) {
    while (n) {
        ssize_t got = read(fd, out, n);
        if (got < 0 && errno == EINTR) continue;
        if (got <= 0) return got ? -errno : -ESTALE;
        out += got;
        n -= got;
    }
    unsigned char extra;
    ssize_t got = read(fd, &extra, 1);
    return got < 0 ? -errno : got ? -ESTALE : 0;
}

// Refuse metadata we cannot reproduce instead of dropping ACLs, capabilities
// or ownership. For a creation there is no existing file to inspect.
static int metadata(int root, const char *s, size_t n, struct stat *st) {
    int fd = bmz_journal_open(root, s, n);
    if (fd < 0) return fd;
    int rc = 0;
    if (fstat(fd, st)) rc = -errno;
    else if (st->st_uid != geteuid() || !(st->st_mode & S_IWUSR) || (st->st_mode & 07000)) rc = -EPERM;
    else if (flistxattr(fd, NULL, 0) != 0) rc = -ENOTSUP;
    close(fd);
    return rc;
}

static int copy_mode(int fd, const struct stat *source) {
    if (fchown(fd, source->st_uid, source->st_gid)) return -errno;
    return fchmod(fd, source->st_mode & 0777) ? -errno : 0;
}

int bmz_journal_writable(int root, const char *s, size_t n, int exists,
                         const char *store, size_t store_len) {
    char buf[PATH_MAX];
    const char *leaf;
    int dir = parent(root, buf, s, n, &leaf);
    if (dir < 0) return dir;
    int rc = faccessat(dir, ".", W_OK | X_OK, AT_EACCESS) ? -errno : 0;
    close(dir);
    if (rc || !exists) return rc;
    struct stat st;
    rc = metadata(root, s, n, &st);
    if (rc || !store_len) return rc;
    // The owner of a score need not still be a member of its group. Check
    // the actual filesystem and credentials before making redo durable.
    rc = name(buf, store, store_len);
    if (rc) return rc;
    dir = beneath(root, buf, O_DIRECTORY | O_RDONLY);
    if (dir < 0) return dir;
    int fd = openat(dir, ".", O_TMPFILE | O_WRONLY | O_CLOEXEC, 0600);
    rc = fd < 0 ? -errno : copy_mode(fd, &st);
    if (!rc && flistxattr(fd, NULL, 0) != 0) rc = -ENOTSUP;
    if (fd >= 0) close(fd);
    close(dir);
    return rc;
}

// A named stage is always complete, even after process death during write.
static int stage_file(int root, const char *s, size_t n, const unsigned char *data,
                      size_t len, const char *like, size_t like_len, int *owned) {
    char buf[PATH_MAX];
    const char *leaf;
    int dir = parent(root, buf, s, n, &leaf);
    if (dir < 0) return dir;
    int fd = openat(dir, ".", O_TMPFILE | O_WRONLY | O_CLOEXEC, 0600);
    int rc = fd < 0 ? -errno : 0;
    while (!rc && len) {
        ssize_t put = write(fd, data, len);
        if (put < 0 && errno == EINTR) continue;
        if (put <= 0) { rc = put ? -errno : -EIO; break; }
        data += put;
        len -= put;
    }
    if (!rc && like_len) {
        struct stat st;
        rc = metadata(root, like, like_len, &st);
        if (!rc) rc = copy_mode(fd, &st);
    }
    if (!rc && flistxattr(fd, NULL, 0) != 0) rc = -ENOTSUP;
    if (!rc && fsync(fd)) rc = -errno;
    if (!rc && linkat(fd, "", dir, leaf, AT_EMPTY_PATH)) rc = -errno;
    if (!rc && owned) { *owned = fd; fd = -1; }
    if (fd >= 0 && close(fd) && !rc) rc = -errno;
    if (!rc && fsync(dir)) rc = -errno;
    close(dir);
    return rc;
}

int bmz_journal_stage(int root, const char *s, size_t n, const unsigned char *data,
                      size_t len, const char *like, size_t like_len) {
    return stage_file(root, s, n, data, len, like, like_len, NULL);
}

static int rename_paths(int root, const char *a, size_t an, const char *b, size_t bn,
                        int exchange, int journal_file) {
    char from[PATH_MAX], to[PATH_MAX];
    const char *src, *dst;
    int first = parent(root, from, a, an, &src);
    if (first < 0) return first;
    int second = parent(root, to, b, bn, &dst);
    int rc = second < 0 ? second : 0;
    if (!rc && journal_file) {
        struct stat staged;
        rc = metadata(first, src, strlen(src), &staged);
        if (!rc && !exchange && (staged.st_mode & 077)) rc = -EPERM;
    }
    if (!rc && exchange) {
        // Recovery may be reusing a stage prepared before a chmod/chgrp.
        // Refresh it against the current target, not the stale file mode.
        struct stat live, stage;
        rc = metadata(second, dst, strlen(dst), &live);
        if (!rc) {
            int fd = bmz_journal_open(first, src, strlen(src));
            if (fd < 0) rc = fd;
            else {
                if (fstat(fd, &stage)) rc = -errno;
                else if (stage.st_uid != live.st_uid || stage.st_gid != live.st_gid ||
                         stage.st_mode != live.st_mode) {
                    rc = copy_mode(fd, &live);
                    if (!rc && fsync(fd)) rc = -errno;
                }
                close(fd);
            }
        }
    }
    if (!rc && renameat2(first, src, second, dst, exchange ? RENAME_EXCHANGE : RENAME_NOREPLACE)) rc = -errno;
    if (!rc && fsync(second)) rc = -errno;
    if (!rc && fsync(first)) rc = -errno;
    if (second >= 0) close(second);
    close(first);
    return rc;
}

int bmz_journal_rename(int root, const char *a, size_t an, const char *b, size_t bn, int exchange) {
    return rename_paths(root, a, an, b, bn, exchange, 0);
}

int bmz_journal_install(int root, const char *a, size_t an, const char *b, size_t bn, int exchange) {
    return rename_paths(root, a, an, b, bn, exchange, 1);
}

int bmz_journal_sync_parent(int root, const char *s, size_t n) {
    char buf[PATH_MAX];
    const char *leaf;
    int dir = parent(root, buf, s, n, &leaf);
    if (dir < 0) return dir;
    int rc = fsync(dir) ? -errno : 0;
    close(dir);
    return rc;
}

// Only a newly linked copy yields an ownership handle. A surviving file from
// an interrupted attempt must be durable too; the journal verifies its digest.
int bmz_journal_listening_copy(int root, const char *s, size_t n, const unsigned char *data,
                              size_t len, int *owned, size_t count) {
    if (count != 1) return -EINVAL;
    *owned = -1;
    int fd = bmz_journal_open(root, s, n);
    if (fd == -ENOENT) return stage_file(root, s, n, data, len, "", 0, owned);
    if (fd < 0) return fd;
    int rc = bmz_journal_size(fd) == (int64_t)len ? 0 : -ESTALE;
    if (!rc && fsync(fd)) rc = -errno;
    close(fd);
    return rc ? rc : bmz_journal_sync_parent(root, s, n);
}

// Never remove an existing copy or a replacement racing a failed publication.
void bmz_journal_discard_copy(int root, const char *s, size_t n, int owned) {
    char buf[PATH_MAX];
    const char *leaf;
    int dir = parent(root, buf, s, n, &leaf);
    if (dir < 0) return;
    struct stat expected, actual;
    if (!fstat(owned, &expected) && !fstatat(dir, leaf, &actual, AT_SYMLINK_NOFOLLOW) &&
        expected.st_dev == actual.st_dev && expected.st_ino == actual.st_ino &&
        !unlinkat(dir, leaf, 0)) fsync(dir);
    close(dir);
}

int bmz_journal_remove(int root, const char *s, size_t n) {
    char buf[PATH_MAX];
    const char *leaf;
    int dir = parent(root, buf, s, n, &leaf);
    if (dir < 0) return dir;
    int rc = 0;
    if (unlinkat(dir, leaf, 0) && errno != ENOENT) rc = -errno;
    if (!rc && fsync(dir)) rc = -errno;
    close(dir);
    return rc;
}
