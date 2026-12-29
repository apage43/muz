.DEFAULT_GOAL := headless
.NOTPARALLEL:
.DELETE_ON_ERROR:
SHELL := /bin/sh

BLOOD := $(CURDIR)/.tools/blood/blood
BUILD := $(CURDIR)/build
BC := $(BLOOD) --db $(BUILD)/db
NATIVE := BLOOD_CC="$(CURDIR)/tools/cc"

.PHONY: bootstrap load worker headless desk studio check plugin test-clap test-dsp test-session test-decision test-desk test-writing test-language test-sound test-record test-interchange test-studio test-windows test-compat
.PHONY: test-docs test-examples test-physical test-dist test-cutover dist dist-full dist-headless
bootstrap:
	@tools/bootstrap $(if $(filter desk studio test-desk test-studio test-windows check dist dist-full test-dist test-cutover,$(MAKECMDGOALS)),desk)

pkg/book/embedded.blood: tools/embed_book.py $(wildcard std/*.mz packs/*.mz)
	python3 tools/embed_book.py

pkg/bmz/embedded_docs.blood: tools/embed_docs.py PROPOSAL.md $(wildcard docs/*.md std/*.mz packs/*.mz skills/*/SKILL.md) \
		pkg/muse/builtins_signatures.blood pkg/muse/pattern_records.blood pkg/perform/lower.blood \
		pkg/patch/src/ops.blood pkg/patch/src/expressions.blood
	python3 tools/embed_docs.py

pkg/gate/embedded_cmudict.blood: tools/embed_cmudict.py pkg/gate/cmudict.txt.xz
	python3 tools/embed_cmudict.py

load: bootstrap pkg/book/embedded.blood pkg/bmz/embedded_docs.blood pkg/gate/embedded_cmudict.blood
	python3 tools/audio_build.py
	@mkdir -p "$(BUILD)"
	$(BC) load .

worker: bootstrap
	$(MAKE) -C pkg/host worker-headless
	install -m755 pkg/singer/scripts/soulx_singer.py "$(BUILD)/soulx_singer.py"

headless: load worker
	$(BC) --frozen build bmz.main --release -o "$(BUILD)/bmz"

desk: headless
	$(MAKE) -C pkg/host worker
	install -Dm755 .tools/wgpu/lib/libwgpu_native.so "$(BUILD)/lib/libwgpu_native.so.new"
	mv -f "$(BUILD)/lib/libwgpu_native.so.new" "$(BUILD)/lib/libwgpu_native.so"
	$(BC) --frozen build sink.main --release -o "$(BUILD)/bmz-output"
	$(NATIVE) BMZ_PORTABLE_DESK=1 $(BC) --frozen build desk.main --release -o "$(BUILD)/bmz-desk"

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
	$(NATIVE) $(BC) --frozen test pkg/desk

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
	python3 tools/check-migration.py "$(BUILD)/bmz" --reference "$(MZ)"

test-studio: studio
	$(MAKE) -C pkg/host fixtures
	$(NATIVE) $(BC) --frozen test pkg/relay pkg/host pkg/plugs pkg/singer
	python3 tools/check-output.py "$(BUILD)/bmz-output"
	python3 tools/check-monitor.py "$(BUILD)/bmz"
	@set -e; for check in journal daemon changes review migration host devices vocals external resources evidence engine; do \
	    python3 "tools/check-$$check.py" "$(BUILD)/bmz"; \
	done

test-windows: studio
	$(MAKE) -C pkg/host fixtures
	python3 tools/check-daemon.py "$(BUILD)/bmz" --desk
	python3 tools/check-windows.py "$(BUILD)/bmz"
	python3 tools/check-devices.py "$(BUILD)/bmz" --desk

test-docs: headless
	python3 tools/embed_docs.py --check
	python3 tools/check-docs.py "$(BUILD)/bmz"
	python3 tools/check-skills.py "$(BUILD)/bmz"

test-examples: headless
	python3 tools/check-examples.py "$(BUILD)/bmz"

test-physical: headless
	python3 tools/check-physical.py "$(BUILD)/bmz"

dist-headless: headless plugin
	python3 tools/dist.py headless

dist-full: studio plugin
	python3 tools/dist.py full

dist: dist-headless dist-full

test-dist: dist
	$(MAKE) -C pkg/host fixtures
	python3 tools/check-dist.py

test-cutover: test-dist
	python3 tools/check-cutover.py

check: test-session test-decision test-desk test-writing test-language test-sound test-record test-interchange test-studio test-clap test-docs
