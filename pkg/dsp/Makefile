# Linux x86-64 / glibc. No device or display required. The default gate uses
# the isolated Blood leaf. runtime-check measures the stock staticlib in the
# same host and deliberately fails if the loader allocates on a fresh thread.
SHELL := /bin/bash
.SHELLFLAGS := -eu -o pipefail -c
.DELETE_ON_ERROR:
.NOTPARALLEL:
ROOT := $(abspath ../..)
BLOOD ?= $(ROOT)/.tools/blood/blood
OUT ?= $(ROOT)/build/dsp
override OUT := $(abspath $(OUT))
DB ?= $(OUT)/db
BC := $(BLOOD) --db $(DB)
SOURCES := package.blood voice.blood studio.blood limiter.blood math.blood abi.blood native/kernel.blood
CLAP := $(OUT)/clap-1.2.6/include
CLAP_SHA256 := 6548b5831ad9e92551c752753e535b18fead4001165ef1df8e643efefa7133b7
HEADERS := $(CLAP)/clap/clap.h
CFLAGS := -std=c11 -O2 -Wall -Wextra -Werror -fno-builtin -I$(OUT) -I$(CLAP) -pthread -Wl,-z,now,--gc-sections
LIBS := -ldl -lm
WRAP := -Wl,--wrap=bmz_voice_prepare,--wrap=bmz_voice_note,--wrap=bmz_voice_block
PLUGIN := -shared -fPIC -fvisibility=hidden -Wl,-z,defs,--version-script=native/plugin.map

.PHONY: check runtime-check abi-check plugin ring test
check: test abi-check ring plugin $(OUT)/host
	$(OUT)/host $(OUT)/bmz.clap
runtime-check: $(OUT)/runtime.clap $(OUT)/host
	$(OUT)/host $(OUT)/runtime.clap
plugin: $(OUT)/bmz.clap
ring: $(OUT)/ring
	$(OUT)/ring
test: | $(OUT)
	cd $(ROOT) && $(BC) test pkg/dsp
abi-check: $(OUT)/abi-runtime $(OUT)/abi-leaf
	native=$$($(OUT)/abi-runtime | sha256sum); leaf=$$($(OUT)/abi-leaf | sha256sum); \
	 test "$$native" = "$$leaf"; echo "ABI traps and stereo PCM match: $$leaf"

$(OUT):
	mkdir -p $@
$(HEADERS): | $(OUT)
	cd $(OUT) && curl -fsSL --max-time 45 https://codeload.github.com/free-audio/clap/tar.gz/refs/tags/1.2.6 -o clap.tar.gz && \
	 echo '$(CLAP_SHA256)  clap.tar.gz' | sha256sum -c - && tar xzf clap.tar.gz clap-1.2.6/include
$(OUT)/libdsp.a $(OUT)/dsp.h &: $(SOURCES) $(BLOOD) | $(OUT)
	cd $(ROOT) && $(BC) build dsp --release --emit staticlib --emit-header $(OUT)/dsp.h -o $(OUT)/libdsp.a
$(OUT)/leaf.o: $(SOURCES) native/leaf.sh native/isolate.sh $(BLOOD) | $(OUT)
	cd $(ROOT) && $(BC) build dsp.kernel.main --release --emit ir -o $(OUT)/ir
	bash native/leaf.sh $(OUT)
$(OUT)/abi-runtime: native/abi_test.c native/meter.h $(OUT)/libdsp.a $(OUT)/dsp.h
	$(CC) $(CFLAGS) $< $(OUT)/libdsp.a $(LIBS) -o $@
$(OUT)/abi-leaf: native/abi_test.c native/meter.h native/boundary.c $(OUT)/dsp.h $(OUT)/leaf.o
	$(CC) $(CFLAGS) $< native/boundary.c $(OUT)/leaf.o $(WRAP) $(LIBS) -o $@
$(OUT)/ring: native/ring.c native/meter.c native/meter.h $(OUT)/libdsp.a $(OUT)/dsp.h
	$(CC) $(CFLAGS) -rdynamic $< native/meter.c $(OUT)/libdsp.a $(LIBS) -o $@
$(OUT)/host: native/host.c native/meter.c native/meter.h $(HEADERS) | $(OUT)
	$(CC) $(CFLAGS) -rdynamic $< native/meter.c $(LIBS) -o $@
$(OUT)/bmz.clap: native/plugin.c native/boundary.c native/plugin.map $(HEADERS) $(OUT)/dsp.h $(OUT)/leaf.o
	$(CC) $(CFLAGS) $(PLUGIN) $< native/boundary.c $(OUT)/leaf.o $(WRAP) $(LIBS) -o $@
	test "$$(nm -D --defined-only $@ | awk '{print $$2, $$3}')" = 'D clap_entry'
$(OUT)/runtime.clap: native/plugin.c native/plugin.map $(HEADERS) $(OUT)/libdsp.a $(OUT)/dsp.h
	$(CC) $(CFLAGS) $(PLUGIN) $< $(OUT)/libdsp.a $(LIBS) -o $@
