// Scalar leaf calls for the patch JIT. The only mutable data reachable here
// is one verified pair of floats in a voice's fast-state arena. Keep each
// operation rounded to f32, including intermediate products before addition.
#include <float.h>
#include <math.h>

#if defined(__clang__)
#pragma clang fp contract(off)
#elif defined(__GNUC__)
#pragma GCC optimize ("fp-contract=off")
#endif

// Both backends use the same single-precision libm entry points. In
// particular, evaluating in double and truncating is not equivalent.
static float bmz_patch_sin(float x)  { return sinf(x); }
static float bmz_patch_tan(float x)  { return tanf(x); }
static float bmz_patch_tanh(float x) { return tanhf(x); }

static const float pi = 0x1.921fb6p+1f, tau = 0x1.921fb6p+2f;
static float clean(float x) { return isfinite(x) ? x : 0.0f; }
static float bound(float x, float lo, float hi) {
    return x < lo ? lo : x > hi ? hi : x;
}
static float jit_recip(float x) { return fabsf(x) < 1e-20f ? 0.0f : 1.0f / x; }
static float jit_pow(float x, float y) { return clean(powf(x, y)); }
static float jit_exp2(float x) { return exp2f(bound(x, -100.0f, 100.0f)); }
static float jit_log2(float x) { return log2f(x > 1e-20f ? x : 1e-20f); }
static float jit_sqrt(float x) { return sqrtf(x > 0.0f ? x : 0.0f); }

static float fract(float x) { return x - truncf(x); }
static float phase_mod(float phase) {
    float r = fract(phase);
    // rem_euclid starts with a remainder, not x - floor(x): an exact
    // negative multiple of a cycle retains the sign of zero.
    if (r == 0.0f) return copysignf(0.0f, phase);
    return r < 0.0f ? r + 1.0f : r;
}
static float blep(float u, float step) {
    if (step == 0.0f) return 0.0f;
    if (u < step) {
        float x = u / step;
        return 2.0f * x - x * x - 1.0f;
    }
    if (u > 1.0f - step) {
        float x = (u - 1.0f) / step;
        return x * x + 2.0f * x + 1.0f;
    }
    return 0.0f;
}
static float jit_phase_sine(float phase) {
    return bmz_patch_sin(tau * phase_mod(0.0f + clean(phase)));
}
static float jit_lfo(float beats, float ticks, float ppq, float offset, uint32_t wave) {
    float phase = beats / (bound(ticks, 1.0f, FLT_MAX) / ppq) + offset;
    if (wave == 3) phase += 0.25f;
    float u = phase_mod(0.0f + clean(phase));
    if (wave == 0) return bmz_patch_sin(tau * u);
    if (wave == 2) return u < 0.5f ? 1.0f : -1.0f;
    float saw = 2.0f * u - 1.0f;
    return wave == 3 ? 1.0f - 2.0f * fabsf(saw) : saw;
}

static float jit_saw(float u, float step) {
    return 2.0f * u - 1.0f - blep(u, step);
}
static float jit_square(float *s, uint32_t wave, uint32_t general,
                        float u, float step, float duty) {
    float width = wave == 2 ? bound(clean(duty), 0.02f, 0.98f) : 0.5f;
    float edge = wave == 3 ? fract(u + 0.5f) :
                 general ? fract(u + 1.0f - width) : phase_mod(u - width);
    float square = (u < width ? 1.0f : -1.0f) + blep(u, step) - blep(edge, step);
    if (wave == 2) return square;
    float leak = 4.0f * step;
    s[1] = leak * square + (1.0f - leak) * s[1];
    return s[1];
}

static uint32_t mix32(uint32_t x) {
    x = (x ^ (x >> 16)) * UINT32_C(0x7feb352d);
    x = (x ^ (x >> 15)) * UINT32_C(0x846ca68b);
    return x ^ (x >> 16);
}
static float jit_white(float *s, uint64_t slot, uint64_t voice) {
    uint32_t x;
    memcpy(&x, s, sizeof x);
    if (x == 0) {
        x = mix32((((uint32_t)voice + 1) << 16) ^ (((uint32_t)slot + 1) * UINT32_C(0x9e3779b9)));
        if (x == 0) x = UINT32_C(0x6d2b79f5);
    }
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    memcpy(s, &x, sizeof x);
    return (float)(int32_t)mix32(x) * 0x1p-31f;
}

static float jit_pole(float *s, uint32_t mode, float x, float hz, float rate) {
    if (mode != 0) {
        x = clean(x);
        hz = clean(hz);
    }
    if (mode == 2) {
        float t = bmz_patch_tan(pi * bound(hz / rate, 0.00001f, 0.49f));
        float a = (t - 1.0f) / (t + 1.0f);
        float y = a * x + s[0];
        s[0] = x - a * y;
        return y;
    }
    s[0] += (x - s[0]) * -expm1f(-tau * bound(hz / rate, 0.0f, 0.5f));
    return mode == 1 ? x - s[0] : s[0];
}
static float jit_resonator(float *s, float x, float hz, float decay, float rate) {
    float w = tau * bound(clean(hz) / rate, 0.0f, 0.49f);
    decay = clean(decay);
    float radius = expf(-6.907755f / ((decay > 1e-5f ? decay : 1e-5f) * rate));
    float c = cosf(w), d = sinf(w);
    float re = radius * (c * s[0] - d * s[1]) + clean(x);
    s[1] = radius * (d * s[0] + c * s[1]);
    s[0] = re;
    return re;
}
static float jit_slew(float *s, float x, float rise, float fall, float rate) {
    x = clean(x);
    float time = bound(clean(x > s[0] ? rise : fall), 0.0f, 60.0f);
    float k = s[1] == 0.0f || time == 0.0f ? 1.0f : -expm1f(-1.0f / (time * rate));
    s[1] = 1.0f;
    s[0] += (x - s[0]) * k;
    return s[0];
}
static float jit_adsr(float *s, float gate, float age_seconds, float rate, float attack,
                      float decay, float sustain, float release) {
    if (gate > 0.0f) {
        float t = age_seconds;
        s[0] = t < attack ? t / attack :
            sustain + (1.0f - sustain) * expf(-5.0f * (t - attack) / decay);
        s[1] = 0.0f;
        return s[0];
    }
    uint32_t elapsed;
    memcpy(&elapsed, s + 1, sizeof elapsed);
    if (elapsed != UINT32_MAX) ++elapsed;
    memcpy(s + 1, &elapsed, sizeof elapsed);
    float t = (float)elapsed / rate;
    return s[0] * expf(-5.0f * t / release);
}
