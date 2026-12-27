#pragma once
#include <stdint.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "%s:%d failed: %s\n", __FILE__, __LINE__, #x); exit(1); } } while (0)

typedef struct {
    uint64_t allocs, frees, locks, bytes, calls, max_ns, late, start_ns;
} Meter;
uint64_t now_ns(void);
void begin(Meter *m);
void end(Meter *m, uint32_t frames);
bool report(const char *name, Meter m);
void verify_meter(void);
