#ifndef BMZ_CLAP_PLUGIN_EVENTS_H
#define BMZ_CLAP_PLUGIN_EVENTS_H

#include <clap/clap.h>
#include <math.h>
#include <string.h>
#include "device.h"

// Keep wheel position normalized until replay: a preceding deferred RPN can
// change its range. The private range message never crosses the device ABI.
enum { BEND_RANGE = -1 };
typedef struct {
    int msb, lsb, semitones, cents;
} Controllers;

static bool controller(Controllers *c, bmz_event *e) {
    if (e->kind == BEND_RANGE) {
        c->semitones = e->index;
        c->cents = (int)e->value;
        return false;
    }
    if (e->kind == BMZ_BEND) e->value *= c->semitones + c->cents / 100.0;
    if (e->kind != BMZ_CC) return true;
    int step = (int)(e->value * 127 + 0.5);
    switch (e->index) {
    case 101: c->msb = step; break;
    case 100: c->lsb = step; break;
    case 98: case 99: c->msb = c->lsb = 127; break; // NRPN
    case 6: if (!c->msb && !c->lsb) c->semitones = step; break;
    case 38: if (!c->msb && !c->lsb) c->cents = step; break;
    default: return true;
    }
    return false;
}

// MIDI 1 bytes and both UMP channel voice formats share status numbering.
static bool midi(bmz_event *e, uint8_t status, int a, int b, bool wide, uint32_t data) {
    a &= 127;
    b &= 127;
    *e = (bmz_event){.channel = status & 15, .note_id = -1, .key = -1,
                     .value = wide ? data / (double)UINT32_MAX : b / 127.0};
    switch (status >> 4) {
    case 2: // MIDI 2.0 registered controller: bank 0, RPN 0
        if (!wide || a || b) return false;
        e->kind = BEND_RANGE;
        e->index = data >> 25;
        e->value = (data >> 18) & 127;
        break;
    case 8: case 9:
        // Only MIDI 1.0 turns zero-velocity attacks into releases.
        e->kind = (status >> 4) == 9 && (wide || b) ? BMZ_ON : BMZ_OFF;
        e->key = a;
        if (wide) e->value = (data >> 16) / 65535.0;
        break;
    case 10: e->kind = BMZ_PRESSURE; e->key = a; break;
    case 11: e->kind = BMZ_CC; e->index = a; break;
    case 13:
        e->kind = BMZ_PRESSURE;
        if (!wide) e->value = a / 127.0;
        break;
    case 14:
        e->kind = BMZ_BEND;
        e->value = wide ? data / 2147483648.0 - 1 : ((b << 7) + a - 8192) / 8192.0;
        break;
    default: return false;
    }
    return true;
}

static bool address(int port, int channel, int key, int32_t id, bool attack) {
    int min = attack ? 0 : -1;
    return port >= min && port <= 0 && channel >= min && channel <= 15 &&
           key >= min && key <= 127 && id >= -1;
}

// An event header need not have the alignment of a payload containing doubles.
static bool decode(const void *bytes, const clap_event_header_t *h, bmz_event *e) {
    switch (h->type) {
    case CLAP_EVENT_PARAM_VALUE: {
        clap_event_param_value_t v;
        if (h->size < sizeof v) return false;
        memcpy(&v, bytes, sizeof v);
        if (v.note_id != -1 || v.key != -1 || v.param_id > INT32_MAX || !isfinite(v.value))
            return false;
        *e = (bmz_event){.kind = BMZ_PARAM, .index = (int32_t)v.param_id, .value = v.value};
        return true;
    }
    case CLAP_EVENT_NOTE_ON: case CLAP_EVENT_NOTE_OFF: case CLAP_EVENT_NOTE_CHOKE: {
        clap_event_note_t n;
        if (h->size < sizeof n) return false;
        memcpy(&n, bytes, sizeof n);
        bool attack = h->type == CLAP_EVENT_NOTE_ON;
        if (!address(n.port_index, n.channel, n.key, n.note_id, attack)) return false;
        if (attack && !isfinite(n.velocity)) return false;
        int kind = attack ? BMZ_ON : h->type == CLAP_EVENT_NOTE_OFF ? BMZ_OFF : BMZ_CHOKE;
        double velocity = kind == BMZ_CHOKE || !isfinite(n.velocity) ? 0 : n.velocity;
        *e = (bmz_event){kind, n.channel, n.key, n.note_id, 0,
                         velocity < 0 ? 0 : velocity > 1 ? 1 : velocity};
        return true;
    }
    case CLAP_EVENT_NOTE_EXPRESSION: {
        clap_event_note_expression_t x;
        if (h->size < sizeof x) return false;
        memcpy(&x, bytes, sizeof x);
        if (!address(x.port_index, x.channel, x.key, x.note_id, false) || !isfinite(x.value) ||
            x.expression_id < CLAP_NOTE_EXPRESSION_VOLUME ||
            x.expression_id > CLAP_NOTE_EXPRESSION_PRESSURE) return false;
        *e = (bmz_event){BMZ_EXPRESSION, x.channel, x.key, x.note_id, x.expression_id, x.value};
        return true;
    }
    case CLAP_EVENT_MIDI: {
        clap_event_midi_t m;
        if (h->size < sizeof m) return false;
        memcpy(&m, bytes, sizeof m);
        return !m.port_index && midi(e, m.data[0], m.data[1], m.data[2], false, 0);
    }
    case CLAP_EVENT_MIDI2: {
        clap_event_midi2_t m;
        if (h->size < sizeof m) return false;
        memcpy(&m, bytes, sizeof m);
        uint32_t word = m.data[0], type = word >> 28;
        return !m.port_index && (type == 2 || type == 4) &&
               midi(e, (uint8_t)(word >> 16), (word >> 8) & 127, word & 127, type == 4, m.data[1]);
    }
    default: return false;
    }
}

#endif
