SHELL := /bin/bash
.SHELLFLAGS := -eu -o pipefail -c
.DELETE_ON_ERROR:
ROOT := $(abspath ../..)
OUT ?= $(ROOT)/build
override OUT := $(abspath $(OUT))
CLAP := $(OUT)/dsp/clap-1.2.6/include
SDK := $(OUT)/host/vst3-3.8.0_build_66
SHA := c922f0a35f2c093dfcb24ccd95282e70d00cc2de42fc0c8ac1577398ffe7b6d4
CXX := clang++
FLAGS := -std=c++17 -O2 -Wall -Wextra -Werror -fvisibility=hidden -pthread -I$(CLAP) -isystem $(SDK) -Wl,-z,now,-z,defs
CLAP_HEADER := $(CLAP)/clap/clap.h
VST_HEADER := $(SDK)/pluginterfaces/vst/ivstaudioprocessor.h
WORKER := $(OUT)/bmz-host
HEADLESS := $(OUT)/host/headless/bmz-host
FULL := $(OUT)/host/full/bmz-host
FIX := $(OUT)/host/fixtures
VST := $(FIX)/Probe.vst3/Contents/x86_64-linux/Probe.so

.PHONY: worker worker-headless fixtures
worker: $(FULL)
# Keep the local worker editor-capable if Desk is already installed. Archives
# always select their own profile, not whichever worker was installed last.
worker-headless: $(if $(wildcard $(OUT)/bmz-desk),$(FULL)) $(HEADLESS)
worker worker-headless:
	@if [[ ! -x "$(WORKER)" ]] || ! cmp -s "$<" "$(WORKER)"; then \
		install -m755 "$<" "$(WORKER).new" && mv -f "$(WORKER).new" "$(WORKER)"; \
	fi
fixtures: $(FIX)/Probe.clap $(VST)

$(CLAP_HEADER):
	$(MAKE) -C ../dsp OUT=$(OUT)/dsp $@
$(VST_HEADER):
	mkdir -p $(SDK)/pluginterfaces
	cd $(SDK) && curl -fsSL --max-time 45 https://codeload.github.com/steinbergmedia/vst3_pluginterfaces/tar.gz/refs/tags/v3.8.0_build_66 -o vst.tar.gz && \
	 echo '$(SHA)  vst.tar.gz' | sha256sum -c - && tar xzf vst.tar.gz --strip-components=1 -C pluginterfaces

$(HEADLESS) $(FULL): native/worker.cpp native/clap.cpp native/vst.cpp native/host.hpp native/wire.h \
		native/vst_abi.hpp $(CLAP_HEADER) $(VST_HEADER) Makefile
	mkdir -p $(@D)
	$(CXX) $(FLAGS) $(filter %.cpp,$^) -o $@ $(if $(filter $(FULL),$@),-DBMZ_HOST_X11 -lX11) -ldl
$(FIX)/Probe.clap: fixtures/clap.cpp fixtures/probe.hpp $(CLAP_HEADER)
	mkdir -p $(@D)
	$(CXX) $(FLAGS) -shared -fPIC $< -o $@ -lX11
$(VST): fixtures/vst.cpp fixtures/probe.hpp $(VST_HEADER)
	mkdir -p $(@D)
	$(CXX) $(FLAGS) -shared -fPIC $< -o $@ -lX11
