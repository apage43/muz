#ifndef BMZ_CLAP_DEVICE_H
#define BMZ_CLAP_DEVICE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#define BMZ_INSTRUMENT_ID "com.plausiblyreliable.bmz.instrument"
#define BMZ_FX_ID "com.plausiblyreliable.bmz.fx"
#define BMZ_MAX_STATE (16u << 20)
#define BMZ_MAX_PARAMS 128u
#define BMZ_DEFERRED 4096u

/* The adapter owns exactly one reference. Construction, disposal and state
 * streams are control-thread operations; render, event and reset are RT. */
typedef struct bmz_device bmz_device;
typedef struct {
    char name[256], unit[32], labels[512];
    double min, max, initial, value;
    uint32_t id;
    bool stepped, automatable;
} bmz_param;
typedef struct {
    uint32_t count, latency, tail;
    bmz_param params[BMZ_MAX_PARAMS];
} bmz_info;

enum bmz_event_kind {
    BMZ_ON = 1, BMZ_OFF, BMZ_CHOKE, BMZ_EXPRESSION, BMZ_BEND, BMZ_CC,
    BMZ_PARAM, BMZ_TEMPO, BMZ_BEAT, BMZ_SECONDS, BMZ_PRESSURE, BMZ_PARAM_CHASE
};
/* Expression ids and values are CLAP's; bend is in semitones. CC and
 * pressure are normalized. PARAM and PARAM_CHASE carry plain values; the
 * latter initializes a lane at a transport boundary without a live glide. */
typedef struct {
    int32_t kind, channel, key, note_id, index;
    double value;
} bmz_event;

/* NULL data and zero length select a fresh default. Nonempty state is a raw
 * DeviceState, without the outer .clap-preset envelope. No borrowed data
 * survives the call. `info` is filled only on success. */
bmz_device *bmz_create(bool instrument, uint32_t rate, const uint8_t *data,
                       size_t size, bmz_info *info);
void bmz_destroy(bmz_device *device);
/* Serialize from a stable schema and a current mirror, in parameter order.
 * The returned chunk belongs to the caller; free() it. Never reads DSP. */
uint8_t *bmz_save(const bmz_device *device, const double *values, size_t *size);
bool bmz_reset(bmz_device *device);
bool bmz_apply(bmz_device *device, const bmz_event *event);
/* Left and right inputs may alias either output. Both outputs are required;
 * null main inputs mean silence, null side inputs mean no sidechain. */
bool bmz_render(bmz_device *device, uint32_t count, const float *left, const float *right,
                const float *side_left, const float *side_right, float *out_left, float *out_right);
#endif
