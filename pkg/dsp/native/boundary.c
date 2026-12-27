// Linux leaf-ABI adapter, not part of the normal Blood static library.
// The AOT object is allowed exactly one import: its terminal trap reporter.
// Keep the compiler's checked C entries, site records and category strings.
// A trap jumps only over leaf numeric code (no allocation or owned values).
#include "dsp.h"
#include <setjmp.h>
#include <stdlib.h>

// No dynamic TLS lookup on an audio thread, even immediately after dlopen.
// A loader without enough static TLS must reject this DSO at load time.
static _Thread_local struct {
    jmp_buf *target;
    const void *site;
    const char *message;
} fault __attribute__((tls_model("initial-exec")));

_Noreturn void __blood_trap_common(const void *site, const char *message, uint64_t frame) {
    (void)frame;
    fault.site = site;
    fault.message = message;
    if (!fault.target) abort();
    longjmp(*fault.target, 1);
}
int32_t blood_last_trap_code(void) { return fault.site != NULL; }
const char *blood_last_trap_msg(void) { return fault.message; }

// GNU ld wraps all three C call sites before they reach the generated object.
// setjmp must be in the frame that is still live at the point of failure.
#define GUARDED(call) do {                        \
    jmp_buf current;                              \
    jmp_buf *outer = fault.target;                \
    fault.target = &current;                      \
    fault.site = NULL;                            \
    fault.message = NULL;                         \
    if (setjmp(current)) {                        \
        fault.target = outer;                     \
        return 0;                                 \
    }                                             \
    int32_t result = (call);                      \
    fault.target = outer;                         \
    return result;                                \
} while (0)

extern __typeof__(bmz_voice_prepare) __real_bmz_voice_prepare;
extern __typeof__(bmz_voice_note) __real_bmz_voice_note;
extern __typeof__(bmz_voice_block) __real_bmz_voice_block;
int32_t __wrap_bmz_voice_prepare(dsp_Voice *v, double rate) {
    GUARDED(__real_bmz_voice_prepare(v, rate));
}
int32_t __wrap_bmz_voice_note(dsp_Voice *v, int32_t key, float velocity, int32_t on) {
    GUARDED(__real_bmz_voice_note(v, key, velocity, on));
}
int32_t __wrap_bmz_voice_block(dsp_Voice *v, float *l, size_t nl, float *r, size_t nr, float gl, float gr) {
    GUARDED(__real_bmz_voice_block(v, l, nl, r, nr, gl, gr));
}
