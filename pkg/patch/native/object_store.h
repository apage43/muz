// Included by compile.c. The persistent cache is optional, but its contents
// become native code. Never give LLVM a view onto mutable cache storage.
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <openssl/core_names.h>
#include <openssl/crypto.h>
#include <openssl/evp.h>
#include <openssl/params.h>
#include <openssl/rand.h>
#include <pthread.h>
#include <stdio.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>

#define JIT_OBJECT_LIMIT 1048576
#define JIT_STORE_LIMIT (64 * JIT_OBJECT_LIMIT)

static int jit_store_fd = -1;
static unsigned char jit_store_secret[32];
static const char jit_hex[] = "0123456789abcdef";

typedef struct {
    uint64_t mask;
    unsigned char tag[32];
} JitHeader;

// Walk from /, pinning each component before creating or opening the next.
// Only root or the current user may control ancestors. A shared sticky root
// (e.g. /tmp) must lead directly into a private directory owned by this user.
static int jit_directory(const char *variable, const char *fallback, const char *suffix) {
    const char *base = getenv(variable);
    if (base && base[0] == '/') fallback = "";
    else base = getenv("HOME");
    if (!base || base[0] != '/') return -1;
    char path[PATH_MAX];
    int n = snprintf(path, sizeof path, "%s%s/%s", base, fallback, suffix);
    if (n < 0 || (size_t)n >= sizeof path || strstr(path, "/../")) return -1;
    const char *private_start = path + n - strlen(suffix);
    uid_t uid = geteuid();
    int dir = open("/", O_PATH | O_DIRECTORY | O_CLOEXEC);
    int private_dir = 0;
    char *save, *part = strtok_r(path, "/", &save);
    while (dir >= 0) {
        struct stat st;
        if (fstat(dir, &st)) break;
        int sticky = st.st_uid == 0 && (st.st_mode & S_ISVTX);
        if (private_dir) {
            if (st.st_uid != uid || (st.st_mode & 077)) break;
        } else if ((st.st_uid != uid && st.st_uid != 0) || ((st.st_mode & 022) && !sticky)) {
            break;
        }
        if (!part) return dir;
        private_dir = sticky || part >= private_start;
        int flags = O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW | (private_dir ? O_RDONLY : O_PATH);
        int next = openat(dir, part, flags);
        if (next < 0 && errno == ENOENT && (!mkdirat(dir, part, 0700) || errno == EEXIST))
            next = openat(dir, part, flags);
        close(dir);
        dir = next;
        part = strtok_r(NULL, "/", &save);
    }
    if (dir >= 0) close(dir);
    return -1;
}

static int jit_private(const struct stat *st) {
    return S_ISREG(st->st_mode) && st->st_nlink == 1 && st->st_uid == geteuid() &&
           !(st->st_mode & 077);
}

static int jit_read_fd(int dir, const char *name) {
    return openat(dir, name, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK | O_NOCTTY);
}

// Caller holds an exclusive directory lease. Only ever write a newly created
// inode. A killed writer can leave at most one private, reclaimable stage.
static void jit_publish(int dir, const char *name, const JitHeader *header,
                        const void *data, size_t size) {
    const char *stage = ".jit.pending";
    struct stat st;
    if (!fstatat(dir, stage, &st, AT_SYMLINK_NOFOLLOW)) {
        if (!jit_private(&st) || unlinkat(dir, stage, 0)) return;
    } else if (errno != ENOENT) return;
    int fd = openat(dir, stage, O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (fd < 0) return;
    int ok = !fstat(fd, &st) && jit_private(&st) && (st.st_mode & 0600) == 0600 &&
             (!header || write(fd, header, sizeof *header) == (ssize_t)sizeof *header) &&
             write(fd, data, size) == (ssize_t)size && (header || !fsync(fd));
    if (close(fd) || !ok || renameat2(dir, stage, dir, name, header ? 0 : RENAME_NOREPLACE))
        unlinkat(dir, stage, 0);
}

static int jit_load_secret(int dir) {
    int fd = jit_read_fd(dir, "jit.key");
    if (fd < 0 && errno == ENOENT && !flock(dir, LOCK_EX | LOCK_NB)) {
        if (RAND_priv_bytes(jit_store_secret, sizeof jit_store_secret) != 1) return 0;
        jit_publish(dir, "jit.key", NULL, jit_store_secret, sizeof jit_store_secret);
        // A concurrent first user may have published before we got the lease.
        fd = jit_read_fd(dir, "jit.key");
    }
    if (fd < 0) return 0;
    struct stat st;
    int ok = !fstat(fd, &st) && jit_private(&st) && st.st_size == sizeof jit_store_secret &&
             read(fd, jit_store_secret, sizeof jit_store_secret) == sizeof jit_store_secret;
    close(fd);
    return ok;
}

// Called once, on demand. No path from the project enters either namespace.
static int jit_store_init(void) {
    int objects = jit_directory("XDG_CACHE_HOME", "/.cache", "bmz/jit");
    if (objects < 0) return 0;
    int state = jit_directory("XDG_STATE_HOME", "/.local/state", "bmz");
    int ok = state >= 0 && jit_load_secret(state);
    if (state >= 0) close(state);
    if (!ok) {
        close(objects);
        return 0;
    }
    jit_store_fd = objects;
    return 1;
}

static void jit_name(const unsigned char key[32], char name[67]) {
    for (int i = 0; i < 32; ++i) {
        name[2 * i] = jit_hex[key[i] >> 4];
        name[2 * i + 1] = jit_hex[key[i] & 15];
    }
    memcpy(name + 64, ".o", 3);
}

// The fixed-width identity and mask precede all object bytes in the MAC.
// Authenticate the caller's identity, not one claimed by the cache entry.
static int jit_tag(const unsigned char key[32], uint64_t mask, const void *data,
                   size_t size, unsigned char tag[32]) {
    EVP_MAC *mac = EVP_MAC_fetch(NULL, "HMAC", NULL);
    if (!mac) return 0;
    EVP_MAC_CTX *ctx = EVP_MAC_CTX_new(mac);
    EVP_MAC_free(mac);
    if (!ctx) return 0;
    char digest[] = "SHA256";
    OSSL_PARAM params[] = {
        OSSL_PARAM_construct_utf8_string(OSSL_MAC_PARAM_DIGEST, digest, 0),
        OSSL_PARAM_construct_end()
    };
    size_t len;
    int ok = EVP_MAC_init(ctx, jit_store_secret, sizeof jit_store_secret, params) &&
             EVP_MAC_update(ctx, key, 32) &&
             EVP_MAC_update(ctx, (const unsigned char *)&mask, sizeof mask) &&
             EVP_MAC_update(ctx, data, size) && EVP_MAC_final(ctx, tag, &len, 32) && len == 32;
    EVP_MAC_CTX_free(ctx);
    return ok;
}

static LLVMMemoryBufferRef jit_store_get(const unsigned char key[32], uint64_t *mask) {
    char name[67];
    jit_name(key, name);
    int fd = jit_read_fd(jit_store_fd, name);
    if (fd < 0) return NULL;
    struct stat st;
    JitHeader header;
    LLVMMemoryBufferRef buffer = NULL;
    if (!fstat(fd, &st) && jit_private(&st) && st.st_size > (off_t)sizeof header &&
        st.st_size <= (off_t)sizeof header + JIT_OBJECT_LIMIT &&
        read(fd, &header, sizeof header) == sizeof header) {
        size_t size = (size_t)st.st_size - sizeof header;
        char *data = malloc(size);
        unsigned char tag[32];
        if (data && read(fd, data, size) == (ssize_t)size &&
            jit_tag(key, header.mask, data, size, tag) &&
            !CRYPTO_memcmp(header.tag, tag, sizeof tag)) {
            buffer = LLVMCreateMemoryBufferWithMemoryRangeCopy(data, size, name);
            *mask = header.mask;
        }
        free(data);
    }
    close(fd);
    return buffer;
}

// Charge at least one page per entry, also bounding the number of tiny
// objects. Only a full cache needs a second pass to reclaim space. Do not
// follow, replace or evict unsafe entries, even if their names look right.
static int jit_make_room(DIR *entries, const char *name, size_t size) {
    int dir = dirfd(entries);
    uint64_t total = size < 4096 ? 4096 : size;
    for (int evict = 0; evict <= 1; ++evict) {
        for (;;) {
            errno = 0;
            struct dirent *entry = readdir(entries);
            if (!entry) {
                if (errno) return 0;
                break;
            }
            const char *file = entry->d_name;
            if (strspn(file, jit_hex) != 64 || strcmp(file + 64, ".o")) continue;
            struct stat st;
            if (fstatat(dir, file, &st, AT_SYMLINK_NOFOLLOW)) return 0;
            if (!strcmp(file, name)) {
                if (!jit_private(&st)) return 0;
                continue;
            }
            if (!jit_private(&st)) continue;
            uint64_t cost = st.st_size < 4096 ? 4096 : (uint64_t)st.st_size;
            if (evict) {
                if (unlinkat(dir, file, 0)) return 0;
                total -= cost;
                if (total <= JIT_STORE_LIMIT) return 1;
            } else {
                if (cost > UINT64_MAX - total) return 0;
                total += cost;
            }
        }
        if (total <= JIT_STORE_LIMIT) return 1;
        rewinddir(entries);
    }
    return 0;
}

static void jit_store_put(const unsigned char key[32], uint64_t mask,
                          const void *data, size_t size) {
    if (!size || size > JIT_OBJECT_LIMIT) return;
    JitHeader header = { .mask = mask };
    if (!jit_tag(key, mask, data, size, header.tag)) return;
    char name[67];
    jit_name(key, name);
    // Each writer needs a distinct open file description for both flock and
    // readdir. The lease covers accounting, eviction and atomic replacement.
    int dir = openat(jit_store_fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
    if (dir < 0) return;
    DIR *entries = fdopendir(dir);
    if (!entries) {
        close(dir);
        return;
    }
    // Sibling channels finish compilation together. Queue their publishes
    // locally instead of dropping a repaired object on our own flock. Other
    // processes must still never stall this render over an optional cache.
    static pthread_mutex_t publish_lock = PTHREAD_MUTEX_INITIALIZER;
    pthread_mutex_lock(&publish_lock);
    if (!flock(dir, LOCK_EX | LOCK_NB) && jit_make_room(entries, name, sizeof header + size))
        jit_publish(dir, name, &header, data, size);
    closedir(entries);
    pthread_mutex_unlock(&publish_lock);
}
