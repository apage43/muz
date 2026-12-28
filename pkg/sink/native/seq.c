#define _GNU_SOURCE
#include <alsa/asoundlib.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

static snd_seq_t *input;

void bmz_output_seq_close(void) {
    if (input) snd_seq_close(input);
    input = NULL;
}

// Selection is carried in the versioned launch message, never read from a
// score or a project file. Auto excludes software and system-through ports.
int32_t bmz_output_subscribe(const uint64_t *source, size_t words) {
    const char *name = (const char *)source;
    if (words != 13 || !name[0] || !memchr(name, 0, words * sizeof *source)) return -1;
    if (snd_seq_open(&input, "default", SND_SEQ_OPEN_INPUT, SND_SEQ_NONBLOCK) < 0) return -1;
    if (snd_seq_set_client_name(input, "BMZ Desk") < 0) goto error;
    int dest = snd_seq_create_simple_port(input, "Keyboard In",
        SND_SEQ_PORT_CAP_WRITE | SND_SEQ_PORT_CAP_SUBS_WRITE, SND_SEQ_PORT_TYPE_APPLICATION);
    if (dest < 0) goto error;
    snd_seq_client_info_t *client;
    snd_seq_port_info_t *port;
    snd_seq_client_info_alloca(&client);
    snd_seq_port_info_alloca(&port);
    snd_seq_client_info_set_client(client, -1);
    bool found = false;
    while (snd_seq_query_next_client(input, client) >= 0) {
        int id = snd_seq_client_info_get_client(client);
        if (id == SND_SEQ_CLIENT_SYSTEM || id == snd_seq_client_id(input)) continue;
        snd_seq_port_info_set_client(port, id);
        snd_seq_port_info_set_port(port, -1);
        while (snd_seq_query_next_port(input, port) >= 0) {
            const unsigned caps = SND_SEQ_PORT_CAP_READ | SND_SEQ_PORT_CAP_SUBS_READ;
            if ((snd_seq_port_info_get_capability(port) & caps) != caps) continue;
            int number = snd_seq_port_info_get_port(port);
            char address[32];
            snprintf(address, sizeof address, "%d:%d", id, number);
            if (!strcmp(name, "auto")) {
                if (!(snd_seq_port_info_get_type(port) & SND_SEQ_PORT_TYPE_HARDWARE)) continue;
            } else if (strcmp(name, address) && !strcasestr(snd_seq_client_info_get_name(client), name) &&
                       !strcasestr(snd_seq_port_info_get_name(port), name)) continue;
            if (snd_seq_connect_from(input, dest, id, number) < 0) goto error;
            found = true;
        }
    }
    if (found) return 0;
error:
    bmz_output_seq_close();
    return -1;
}

// 0: drained, -1: disconnected/overrun, otherwise one channel packet. The
// Blood router handles pedal state and counts non-channel messages as well.
int64_t bmz_output_message(void) {
    if (!input) return -1;
    for (;;) {
        snd_seq_event_t *e;
        int rc = snd_seq_event_input(input, &e);
        if (rc == -EAGAIN) return 0;
        if (rc == -EINTR) continue;
        if (rc < 0 || !e) return -1;
        switch (e->type) {
        case SND_SEQ_EVENT_PORT_SUBSCRIBED: continue;
        case SND_SEQ_EVENT_PORT_UNSUBSCRIBED: return -1;
        case SND_SEQ_EVENT_NOTEON:
        case SND_SEQ_EVENT_NOTEOFF:
            return (e->type == SND_SEQ_EVENT_NOTEON ? 0x900000 : 0x800000) |
                   ((uint32_t)e->data.note.channel << 16) | ((uint32_t)e->data.note.note << 8) |
                   e->data.note.velocity;
        case SND_SEQ_EVENT_CONTROLLER:
            if (e->data.control.param > 127 || e->data.control.value < 0 || e->data.control.value > 127) return 1;
            return 0xb00000 | ((uint32_t)e->data.control.channel << 16) |
                   (e->data.control.param << 8) | (uint32_t)e->data.control.value;
        case SND_SEQ_EVENT_PITCHBEND: return 0xe00000;
        default: return 1;
        }
    }
}
