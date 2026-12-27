.DEFAULT_GOAL := headless
.NOTPARALLEL:
.DELETE_ON_ERROR:
SHELL := /bin/sh

BLOOD := $(CURDIR)/.tools/blood/blood
BUILD := $(CURDIR)/build
BC := $(BLOOD) --db $(BUILD)/db
GUI := BLOOD_CC="$(CURDIR)/tools/cc"

.PHONY: bootstrap load worker headless desk studio check plugin test-clap test-dsp test-session test-decision test-desk test-writing test-language test-sound test-record test-interchange test-studio test-windows test-compat
bootstrap:
	@tools/bootstrap $(if $(filter desk studio test-desk test-studio test-windows check,$(MAKECMDGOALS)),desk)

pkg/book/embedded.blood: tools/embed_book.py $(wildcard std/*.mz packs/*.mz)
	python3 tools/embed_book.py

load: bootstrap pkg/book/embedded.blood
	python3 tools/audio_build.py
	@mkdir -p "$(BUILD)"
	$(BC) load .

worker: bootstrap
	$(MAKE) -C pkg/host worker
	install -m755 pkg/singer/scripts/soulx_singer.py "$(BUILD)/soulx_singer.py"

headless: load worker
	$(BC) --frozen build bmz.main --release -o "$(BUILD)/bmz"

desk: headless
	$(BC) --frozen build output.main --release -o "$(BUILD)/bmz-output"
	$(GUI) $(BC) --frozen build desk.main --release -o "$(BUILD)/bmz-desk"

studio: headless desk

plugin: load
	$(MAKE) -C pkg/clap plugin

test-clap: headless
	$(MAKE) -C pkg/clap qualify

test-dsp: bootstrap
	$(MAKE) -C pkg/dsp check

test-session: load
	$(BC) --frozen test pkg/score pkg/patch pkg/journal pkg/output pkg/session pkg/bmz

test-decision: headless
	python3 tools/check-decision.py "$(BUILD)/bmz"

test-desk: load
	$(GUI) $(BC) --frozen test desk

test-language: load
	$(BC) --frozen test pkg/syntax pkg/book pkg/conductor pkg/device pkg/muse pkg/notate pkg/perform pkg/samples pkg/wire pkg/gate pkg/keys pkg/sketch pkg/catalog

test-writing: headless
	python3 tools/embed_book.py --check
	python3 tools/check-writing.py "$(BUILD)/bmz"

test-sound: load
	$(BC) --frozen test pkg/voices pkg/fx pkg/waves pkg/sampling pkg/sound

test-record: headless
	python3 tools/check-jit.py "$(BUILD)/bmz"
	python3 tools/check-kernels.py "$(BUILD)/bmz"
	python3 tools/check-record.py "$(BUILD)/bmz"
	python3 tools/check-acoustic.py "$(BUILD)/bmz"

test-interchange: headless
	python3 tools/check-interchange.py "$(BUILD)/bmz"

# The Rust reference binaries are test inputs, never product dependencies.
test-compat: headless
	@test -x "$(MZ)" && test -x "$(MZ_EVENTS)" || { echo 'Set MZ and MZ_EVENTS to the reference CLI and scheduler.' >&2; exit 2; }
	$(MAKE) -C pkg/host fixtures
	python3 tools/check-projects.py --self-check
	python3 tools/check-events.py --self-check
	python3 tools/check-schedule.py --self-check
	python3 tools/check-corpus-audio.py --self-check
	python3 tools/check-routing-compat.py "$(BUILD)/bmz"
	python3 tools/check-schedule.py "$(BUILD)/bmz" --reference "$(MZ_EVENTS)" --probes
	python3 tools/check-midi-events.py "$(BUILD)/bmz" --reference "$(MZ)"
	python3 tools/check-audio-compat.py "$(BUILD)/bmz" --reference "$(MZ)"

test-studio: studio
	$(MAKE) -C pkg/host fixtures
	$(GUI) $(BC) --frozen test pkg/relay pkg/host pkg/plugs pkg/singer
	python3 tools/check-output.py "$(BUILD)/bmz-output"
	@set -e; for check in journal daemon changes review migration host devices vocals external resources evidence engine; do \
	    python3 "tools/check-$$check.py" "$(BUILD)/bmz"; \
	done

test-windows: studio
	python3 tools/check-windows.py "$(BUILD)/bmz"

check: test-session test-decision test-desk test-writing test-language test-sound test-record test-interchange test-studio test-clap
