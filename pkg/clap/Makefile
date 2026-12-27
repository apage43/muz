# The root load target supplies the frozen workspace. Keep the proof in dsp/
# independent: the product exports only the CLAP entry, never the kernel ABI.
SHELL := /bin/bash
.SHELLFLAGS := -eu -o pipefail -c
.DELETE_ON_ERROR:
ROOT := $(abspath ../..)
BUILD := $(ROOT)/build
OUT := $(BUILD)/clap
DSP := ../dsp/native
HEADERS := $(BUILD)/dsp/clap-1.2.6/include
CLAP := $(HEADERS)/clap/clap.h
BC := $(ROOT)/.tools/blood/blood --db $(BUILD)/db --frozen
FLAGS := -std=c11 -O2 -Wall -Wextra -Werror -fno-builtin -I$(HEADERS) -pthread -Wl,-z,now
SOURCES := native/device.c native/plugin.c ../patch/native/compile.c ../waves/native/wave.c
DEPS := native/device.h native/plugin_events.h $(wildcard ../patch/native/*.h) $(DSP)/plugin.map

.PHONY: plugin qualify
plugin: $(BUILD)/BMZ.clap
qualify: plugin $(OUT)/check $(OUT)/replay
	python3 $(ROOT)/tools/check-clap-chain.py $(BUILD)/bmz $(BUILD)/BMZ.clap $(OUT)/check $(OUT)/replay

$(OUT):
	mkdir -p $@
$(CLAP):
	$(MAKE) -C ../dsp $@
$(OUT)/kernel.o: kernel.blood package.blood ../sound/build.blood native/kernel.sh native/host_ir.py $(DSP)/isolate.sh $(ROOT)/.tools/blood/blood | $(OUT)
	rm -rf $(OUT)/ir
	cd $(ROOT) && $(BC) build clap.main --release --emit ir -o $(OUT)/ir
	bash native/kernel.sh $(OUT)
$(BUILD)/BMZ.clap: $(OUT)/kernel.o $(CLAP) $(SOURCES) $(DEPS) Makefile
	$(CC) $(FLAGS) -shared -fPIC -fvisibility=hidden -ffunction-sections -fdata-sections \
		-Wl,-z,defs,--gc-sections,--version-script=$(DSP)/plugin.map $(SOURCES) $< \
		-lLLVM -lcrypto -lwavpack -ldl -lm -o $@
	test "$$(nm -D --defined-only $@ | awk '{print $$2, $$3}')" = 'D clap_entry'
$(OUT)/check: native/check.c native/check_audio.c $(DSP)/meter.c $(DSP)/meter.h native/check.h native/device.h $(CLAP) Makefile | $(OUT)
	$(CC) $(FLAGS) -I$(DSP) -rdynamic $(filter %.c,$^) -ldl -lm -o $@
$(OUT)/replay: native/replay.c $(CLAP) Makefile | $(OUT)
	$(CC) $(FLAGS) $< -ldl -lm -o $@
