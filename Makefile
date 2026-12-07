.PHONY: build build32 run run32 check coverage-host miri-host tlc race stress stress-replay hil-flash hil-smoke clean

TLA_TOOLS = tools/tla2tools.jar
JAVA = tools/jdk/bin/java
TLC = $(JAVA) -XX:+UseParallelGC -jar $(TLA_TOOLS) -deadlock -cleanup -workers 4
HOST_TRIPLE = $(shell rustc -vV | sed -n 's/^host: //p')

build:
	cargo build --release

build32:
	cargo build --release --target riscv32imac-unknown-none-elf

run: build
	./run.sh

run32: build32
	./run32.sh

tlc:
	$(TLC) -config specs/Canq.cfg specs/Canq.tla
	$(TLC) -config specs/CanqLive.cfg specs/Canq.tla
	$(TLC) -config specs/FrameAlloc.cfg specs/FrameAlloc.tla
	$(TLC) -config specs/PageTable.cfg specs/PageTable.tla
	$(TLC) -config specs/TlbShootdown.cfg specs/TlbShootdown.tla

kani:
	cd verify && cargo kani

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

coverage-host:
	./scripts/host_coverage.sh

miri-host:
	cd intrusive_heap && cargo miri test --target $(HOST_TRIPLE)
	cd host-tests && cargo miri test --target $(HOST_TRIPLE)

stress:
	python3 scripts/workqueue_stress.py --runs 10 --iters 10000

stress-replay:
	@test -n "$(SEED)" || (echo "usage: make stress-replay SEED=<seed> [ITERS=<n>]" >&2; exit 2)
	python3 scripts/workqueue_stress.py --replay --seed $(SEED) --iters $(or $(ITERS),10000)

hil-flash:
	./build-rp2350.sh && python3 scripts/hil_flash.py

hil-smoke:
	python3 scripts/hil_smoke.py

clean:
	cargo clean
