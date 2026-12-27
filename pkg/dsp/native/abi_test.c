#include "dsp.h"
#include "meter.h"
#include <math.h>
#include <string.h>

// The two executables have identical callers: one links the unmodified Blood
// archive, one the leaf object and its trap boundary. stdout is binary PCM for
// a streaming comparison; nothing here opens a device or records user audio.
static void rejected(int rc) {
    CHECK(blood_last_trap_code() != 0 && rc == 0);
    const char *msg = blood_last_trap_msg();
    CHECK(msg && strstr(msg, "assertion_failed"));
}
static void accepted(int rc) { CHECK(blood_last_trap_code() == 0 && rc == 1); }
int main(void) {
    dsp_Voice v = {0};
    float l[513], r[513];
    rejected(bmz_voice_prepare(NULL, 48000));
    rejected(bmz_voice_prepare(&v, NAN));
    accepted(bmz_voice_prepare(&v, 48000));
    accepted(bmz_voice_block(&v, NULL, 0, NULL, 0, 1, 1));
    rejected(bmz_voice_block(&v, NULL, 1, r, 1, 1, 1));
    rejected(bmz_voice_block(&v, l, 5, l + 4, 5, 1, 1));
    rejected(bmz_voice_block(&v, l, 4, r, 3, 1, 1));
    rejected(bmz_voice_note(&v, 128, 1, 1));
    rejected(bmz_voice_note(&v, 60, NAN, 1));
    for (int rate = 44100; rate <= 48000; rate += 3900) {
        accepted(bmz_voice_prepare(&v, rate));
        for (int key = 0; key < 128; key++) {
            accepted(bmz_voice_note(&v, key, 0.75f, 1));
            memset(l, 0, sizeof l);
            memset(r, 0, sizeof r);
            accepted(bmz_voice_block(&v, l, 257, r, 257, 0.125f, -0.5f));
            accepted(bmz_voice_note(&v, key, 0, 0));
            accepted(bmz_voice_block(&v, l + 257, 256, r + 257, 256, 0.125f, -0.5f));
            CHECK(l[1] > 0 && l[512] == 0);
            for (unsigned i = 0; i < 513; i++) CHECK(isfinite(l[i]) && r[i] == -4 * l[i]);
            CHECK(fwrite(l, sizeof l, 1, stdout) == 1 && fwrite(r, sizeof r, 1, stdout) == 1);
        }
    }
    CHECK(!fflush(stdout));
}
