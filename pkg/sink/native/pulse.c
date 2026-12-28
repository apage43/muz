#include <dlfcn.h>
#include <pulse/simple.h>
#include <stdint.h>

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
    // Request two 10 ms periods at the sink. The producer has its own
    // adaptive reserve; adding another four here only delays a live gesture.
    pa_buffer_attr attr = {UINT32_MAX, 3840 * 2, UINT32_MAX, 3840, UINT32_MAX};
    stream = create(NULL, "BMZ", PA_STREAM_PLAYBACK, NULL, "Audition", &spec, NULL, &attr, NULL);
    return stream ? 0 : -1;
}

int64_t bmz_output_write(const float *block, size_t count) {
    if (pulse_write(stream, block, count * sizeof *block, NULL) < 0) return -1;
    pa_usec_t delay = pulse_latency(stream, NULL);
    return delay == (pa_usec_t)-1 ? -1 : (int64_t)delay;
}

void bmz_output_pulse_close(void) {
    if (stream) pulse_free(stream);
    if (library) dlclose(library);
}
