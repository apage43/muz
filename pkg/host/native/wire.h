#pragma once
#include <stdint.h>

// Private little-endian SysV wire format. No pointers, file names in argv,
// shared memory or variable-length reads into controller-owned objects.
#define BMZ_HOST_WIRE UINT64_C(0x424d5a4800000002)
#define CONTROL_FD 3
#define MAX_STATE (256u << 20)
#define MAX_TEXT (32u << 20)
#define MAX_EVENTS 65536u
#define MAX_FRAMES 4096u

// Command.flags on open: bit 0 offline, bits 1/2 CLAP/VST3. A render
// session never needs an editor, even in an editor-capable installation.
#define BMZ_HOST_AUDIO_ONLY 8u

// Pin: path is the selected file, parent is its expected byte count. Reply
// streams that many sealed bytes in state. Only OpenPinned approves loading.
enum Operation { Scan = 1, Open, Set, Load, Capture, Block, Stop, Restart, Show, Hide, StatusQuery, Close, Pin, OpenPinned, Settle, Preview };
enum EventKind { On = 1, Off, Parameter, CC, Bend, Tune, Volume, Pan, Vibrato, Expression, Brightness, Pressure };
struct EventData {
    uint64_t kind, offset, key;
    int64_t note;
    uint64_t channel, id;
    double value;
};
struct ClockData {
    uint64_t frame;
    double beat, bpm, bar_start;
    uint64_t numerator, denominator;
    // Use the spare high half of the little-endian playing word. The
    // conductor supplies the zero-based ordinal, including after a seek.
    uint32_t playing, bar_number;
};
struct Command {
    uint64_t wire, op, rate, flags, parent;
    double value;
    struct ClockData clock;
    uint64_t path, key, state, events, frames, side;
};
struct Reply {
    uint64_t wire, error, text, state, frames, latency, tail, lost, restarts, flags;
};
