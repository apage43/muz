#pragma once
#include "device.h"
#include "meter.h"
#include <clap/clap.h>
#include <pthread.h>

// The checker uses only the CLAP ABI. device.h supplies product IDs and limits,
// not an in-process path to the engine.
enum { RATE = 48000, BLOCK = 512 };
typedef struct {
    clap_host_t host;
    const clap_plugin_t *p;
    const clap_plugin_params_t *params;
    const clap_plugin_state_t *state;
    const clap_plugin_latency_t *latency;
    const clap_plugin_tail_t *tail;
    pthread_t main_thread;
    bool instrument, activating;
    uint32_t restarts, rescans, flags, latency_changes, tail_changes;
} Fixture;

typedef struct Audio Audio;
typedef void (*Scenario)(Audio *);
// Start the first audio thread before the host loads the shared library.
// Subsequent scenarios exercise new threads, including after reactivation.
void start_host_audio(void);
void play(Fixture *f, Scenario scenario, Fixture *other, Scenario parallel);
void instrument(Audio *a);
void onset(Audio *a);
void lane_replay(Audio *a);
void drum_clock(Audio *a);
void woodwind(Audio *a);
void midi_controls(Audio *a);
void automation(Audio *a);
void gain(Audio *a);
void compressor(Audio *a);
void limiter(Audio *a);
void delay(Audio *a);
bool realtime_report(void);
