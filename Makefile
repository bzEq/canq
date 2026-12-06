.PHONY: build run check tlc race clean heap-test heap-build kani loom verify stress fuzz fuzz-replay gfx-smoke xorg-initramfs xorg-smoke gtk-initramfs gtk-smoke xfce-initramfs xfce-smoke xfce-interactive

TLA_TOOLS = tools/tla2tools.jar
JAVA = tools/jdk/bin/java
TLC = $(JAVA) -XX:+UseParallelGC -jar $(TLA_TOOLS) -deadlock -cleanup -workers 4

build:
	cargo build --release

run: build
	./run.sh

tlc:
	$(TLC) -config specs/Canq.cfg specs/Canq.tla
	$(TLC) -config specs/CanqLive.cfg specs/Canq.tla
	$(TLC) -config specs/FrameAlloc.cfg specs/FrameAlloc.tla
	$(TLC) -config specs/PageTable.cfg specs/PageTable.tla
	$(TLC) -config specs/TlbShootdown.cfg specs/TlbShootdown.tla
	$(TLC) -config specs/Timer.cfg specs/Timer.tla
	$(TLC) -config specs/AddressSpaceCopy.cfg specs/AddressSpaceCopy.tla
	$(TLC) -config specs/Fork.cfg specs/Fork.tla

kani:
	cd verify && cargo kani

# Loom/permutation models for refcount, shootdown, timer and turnstile.
loom:
	cd loom_models && cargo test --target x86_64-unknown-linux-gnu

race:
	@if $(TLC) -config specs/CanqRace.cfg specs/Canq.tla >/tmp/canq-race.log 2>&1; then \
		echo "ERROR: race state was not reachable"; exit 1; \
	elif grep -q "Invariant NoRace is violated" /tmp/canq-race.log; then \
		echo "OK: woken-while-running race is reachable (expected violation)"; \
	else \
		echo "ERROR: TLC failed unexpectedly"; tail -20 /tmp/canq-race.log; exit 1; \
	fi

check:
	./check.sh

fuzz:
	python3 scripts/fuzz.py --runs 10 --iters 10000

fuzz-replay:
	@test -n "$(SEED)" || (echo "usage: make fuzz-replay SEED=<seed> [ITERS=<n>]" >&2; exit 2)
	python3 scripts/fuzz.py --replay --seed $(SEED) --iters $(or $(ITERS),10000)

# Engineering-confidence gate: check.sh (QEMU, heap, Loom, TLC) + Kani + stress.
verify: check kani
	@echo "== QEMU stress: 10 runs =="
	@for i in $$(seq 1 10); do \
		if ! ./run.sh > /tmp/canq-verify-$$i.log 2>&1; then \
			echo "stress run $$i failed"; tail -30 /tmp/canq-verify-$$i.log; exit 1; \
		fi; \
		if ! grep -q "ALL TESTS PASSED" /tmp/canq-verify-$$i.log; then \
			echo "stress run $$i did not pass"; tail -30 /tmp/canq-verify-$$i.log; exit 1; \
		fi; \
		echo "stress run $$i: passed"; \
	done
	@echo "verify: all checks passed"

gfx-smoke:
	python3 scripts/display-smoke.py

xorg-initramfs:
	scripts/xorg-initramfs.py

xorg-smoke: xorg-initramfs
	python3 scripts/xorg-smoke.py

gtk-initramfs:
	python3 scripts/gtk-initramfs.py

gtk-smoke: gtk-initramfs
	python3 scripts/gtk-smoke.py

xfce-initramfs:
	python3 scripts/xfce-initramfs.py

xfce-smoke: xfce-initramfs
	python3 scripts/xfce-smoke.py

xfce-interactive: xfce-initramfs
	CANQ_XFCE_INTERACTIVE=1 CANQ_XFCE_SHOT=/tmp/opencode/xfce-interactive.ppm \
		CANQ_XFCE_DEADLINE=1200 CANQ_TIMEOUT=1300 \
		python3 scripts/xfce-smoke.py

stress:
	@for i in $$(seq 1 10); do \
		if ! ./run.sh > /tmp/canq-stress-$$i.log 2>&1 || ! grep -q "ALL TESTS PASSED" /tmp/canq-stress-$$i.log; then \
			echo "stress run $$i failed"; tail -30 /tmp/canq-stress-$$i.log; exit 1; \
		fi; \
		echo "stress run $$i: passed"; \
	done

# Host tests for the standalone intrusive timer heap.
heap-test:
	cd intrusive_heap && cargo test --target x86_64-unknown-linux-gnu

# Make sure the heap crate is no_std-clean for the kernel target.
heap-build:
	cd intrusive_heap && cargo build --release --target riscv64gc-unknown-none-elf

clean:
	cargo clean
	cd intrusive_heap && cargo clean
	cd loom_models && cargo clean
