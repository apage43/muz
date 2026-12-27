#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#include <wavpack/wavpack.h>

// The Blood decoder borrows one mapping through close. In particular,
// libwavpack must not reopen the path (or silently read a sidecar).
struct input {
    WavpackContext *codec;
    const unsigned char *bytes;
    int64_t size, at;
    int channels;
};

static int32_t read_bytes(void *p, void *dst, int32_t count) {
    struct input *in = p;
    if (count <= 0) return 0;
    if (count > in->size - in->at) count = in->size - in->at;
    memcpy(dst, in->bytes + in->at, count);
    in->at += count;
    return count;
}

static int64_t position(void *p) { return ((struct input *)p)->at; }
static int64_t length(void *p) { return ((struct input *)p)->size; }
static int seekable(void *p) { (void)p; return 1; }
static int absolute(void *p, int64_t pos) {
    struct input *in = p;
    if (pos < 0 || pos > in->size) return -1;
    in->at = pos;
    return 0;
}
static int relative(void *p, int64_t delta, int origin) {
    int64_t base = origin == SEEK_CUR ? position(p) : origin == SEEK_END ? length(p) : 0;
    if (delta > INT64_MAX - base) return -1;
    return absolute(p, base + delta);
}
static int back(void *p, int c) { return absolute(p, position(p) - 1) ? EOF : c; }

static WavpackStreamReader64 reader = {
    .read_bytes = read_bytes, .get_pos = position, .get_length = length,
    .set_pos_abs = absolute, .set_pos_rel = relative, .push_back_byte = back, .can_seek = seekable,
};

uint64_t bmz_audio_decoder(const unsigned char *bytes, size_t size, uint64_t *info, size_t n) {
    if (n != 4 || size > INT64_MAX) return 0;
    struct input *in = calloc(1, sizeof *in);
    if (!in) return 0;
    in->bytes = bytes;
    in->size = size;
    char error[80];
    WavpackContext *codec = WavpackOpenFileInputEx64(&reader, in, NULL, error, OPEN_NORMALIZE, 0);
    if (!codec) { free(in); return 0; }
    in->codec = codec;
    in->channels = WavpackGetNumChannels(codec);
    int64_t frames = WavpackGetNumSamples64(codec);
    info[0] = WavpackGetSampleRate(codec);
    info[1] = in->channels;
    info[2] = frames > 0 ? frames : 0;
    info[3] = WavpackGetMode(codec) & MODE_FLOAT ? 0 : 8 * WavpackGetBytesPerSample(codec);
    return (uintptr_t)in;
}

int32_t bmz_audio_unpack(uint64_t handle, int32_t *words, size_t n) {
    struct input *in = (struct input *)(uintptr_t)handle;
    uint32_t count = WavpackUnpackSamples(in->codec, words, n / in->channels);
    return WavpackGetNumErrors(in->codec) ? -1 : (int32_t)count;
}

void bmz_audio_close(uint64_t handle) {
    struct input *in = (struct input *)(uintptr_t)handle;
    WavpackCloseFile(in->codec);
    free(in);
}

// A writer owns its directory and file descriptors. Resolve the directory
// once so neither cwd changes nor swaps of an ancestor redirect the commit.
struct output {
    int dir, fd;
    char leaf[NAME_MAX + 1], stage[NAME_MAX + 1];
    WavpackContext *codec;
    int32_t first_block;
};

static int write_all(int fd, const void *data, size_t n) {
    const unsigned char *bytes = data;
    while (n) {
        ssize_t put = write(fd, bytes, n);
        if (put < 0 && errno == EINTR) continue;
        if (put <= 0) return put ? -errno : -EIO;
        bytes += put;
        n -= put;
    }
    return 0;
}

static int block_out(void *p, void *data, int32_t n) {
    struct output *out = p;
    if (!out->first_block) out->first_block = n;
    return n > 0 && !write_all(out->fd, data, n);
}

static int same_file(struct output *out, const char *name) {
    struct stat a, b;
    return !fstat(out->fd, &a) && !fstatat(out->dir, name, &b, AT_SYMLINK_NOFOLLOW) &&
           a.st_ino == b.st_ino && a.st_dev == b.st_dev;
}

void bmz_audio_cancel(uint64_t handle) {
    struct output *out = (struct output *)(uintptr_t)handle;
    if (out->codec) WavpackCloseFile(out->codec);
    if (out->fd >= 0) {
        if (same_file(out, out->stage)) unlinkat(out->dir, out->stage, 0);
        close(out->fd);
    }
    if (out->dir >= 0) close(out->dir);
    free(out);
}

int32_t bmz_audio_create(const char *path, size_t n, const char *suffix, size_t m,
                         uint32_t pack_rate, uint64_t *handle, size_t count) {
    if (count != 1 || !n || n >= PATH_MAX || memchr(path, 0, n) || !m || m > NAME_MAX ||
        memchr(suffix, '/', m) || memchr(suffix, 0, m)) return -EINVAL;
    char buf[PATH_MAX];
    memcpy(buf, path, n);
    buf[n] = 0;
    char *slash = strrchr(buf, '/');
    const char *leaf = slash ? slash + 1 : buf;
    size_t len = strlen(leaf);
    if (!len || len + m > NAME_MAX) return -EINVAL;
    struct output *out = calloc(1, sizeof *out);
    if (!out) return -ENOMEM;
    out->fd = -1;
    memcpy(out->leaf, leaf, len);
    memcpy(out->stage, leaf, len);
    memcpy(out->stage + len, suffix, m);
    if (slash) slash[1] = 0;
    out->dir = open(slash ? buf : ".", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    if (out->dir < 0) goto fail;
    struct stat st;
    if (!fstatat(out->dir, out->leaf, &st, AT_SYMLINK_NOFOLLOW)) { errno = EEXIST; goto fail; }
    if (errno != ENOENT) goto fail;
    out->fd = openat(out->dir, out->stage, O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    if (out->fd < 0) goto fail;
    if (pack_rate) {
        WavpackConfig config = {
            .bits_per_sample = 32, .bytes_per_sample = 4, .num_channels = 2,
            .channel_mask = 3, .float_norm_exp = 127, .sample_rate = (int32_t)pack_rate,
        };
        out->codec = WavpackOpenFileOutput(block_out, out, NULL);
        if (!out->codec || !WavpackSetConfiguration64(out->codec, &config, -1, NULL) ||
            !WavpackPackInit(out->codec)) { errno = EIO; goto fail; }
    }
    *handle = (uintptr_t)out;
    return 0;
fail: {
    int rc = -errno;
    bmz_audio_cancel((uintptr_t)out);
    return rc;
}
}

int32_t bmz_audio_write(uint64_t handle, unsigned char *data, size_t n) {
    struct output *out = (struct output *)(uintptr_t)handle;
    if (!out->codec) return write_all(out->fd, data, n);
    // Bytes are native f32le on the Linux x86-64 ABI. WavPack accepts the
    // identical bit patterns through an aligned, mutable int32_t buffer.
    if (n % 8 || (uintptr_t)data % _Alignof(int32_t)) return -EINVAL;
    return WavpackPackSamples(out->codec, (int32_t *)data, n / 8) ? 0 : -EIO;
}

int32_t bmz_audio_seal(uint64_t handle, const unsigned char *header, size_t n) {
    struct output *out = (struct output *)(uintptr_t)handle;
    if (out->codec && (!WavpackFlushSamples(out->codec) || out->first_block <= 0)) return -EIO;
    // A named partial may have been truncated or extended independently.
    // Do not turn a short write into a syntactically complete recording.
    struct stat st;
    if (fstat(out->fd, &st)) return -errno;
    if (st.st_size != lseek(out->fd, 0, SEEK_CUR)) return -ESTALE;
    int rc;
    if (out->codec) {
        // The final length was unknown when the first block was emitted.
        // Have libwavpack fix both its embedded WAV header and checksum.
        size_t size = out->first_block;
        void *block = malloc(size);
        if (!block) return -ENOMEM;
        if (pread(out->fd, block, size, 0) != (ssize_t)size) { free(block); return -EIO; }
        WavpackUpdateNumSamples(out->codec, block);
        rc = lseek(out->fd, 0, SEEK_SET) < 0 ? -errno : write_all(out->fd, block, size);
        free(block);
        out->codec = WavpackCloseFile(out->codec);
    } else {
        rc = lseek(out->fd, 0, SEEK_SET) < 0 ? -errno : write_all(out->fd, header, n);
    }
    if (rc) return rc;
    return fsync(out->fd) || lseek(out->fd, 0, SEEK_SET) < 0 ? -errno : 0;
}

int32_t bmz_audio_read(uint64_t handle, unsigned char *data, size_t n) {
    struct output *out = (struct output *)(uintptr_t)handle;
    ssize_t got;
    do { got = read(out->fd, data, n); } while (got < 0 && errno == EINTR);
    return got < 0 ? -errno : (int32_t)got;
}

int32_t bmz_audio_publish(uint64_t handle) {
    struct output *out = (struct output *)(uintptr_t)handle;
    if (!same_file(out, out->stage)) return -ESTALE;
    if (renameat2(out->dir, out->stage, out->dir, out->leaf, RENAME_NOREPLACE)) return -errno;
    if (fsync(out->dir)) {
        int rc = -errno;
        if (same_file(out, out->leaf)) unlinkat(out->dir, out->leaf, 0);
        return rc;
    }
    return 0;
}
