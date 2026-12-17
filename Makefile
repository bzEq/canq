.PHONY: build run check x86-check common-test kernel_core-test tlc tlc-race tlc-irq-race tlc-syscall-irq-race tlc-cow-race tlc-futex-race tlc-mm-race tlc-handoff-race tlc-priority-race tlc-pi-race tlc-pi-chain-race tlc-group-exit tlc-group-exit-race tlc-task-reap tlc-task-reap-race tlc-pi-complete-race tlc-witness race clean heap-test heap-build kani verus loom lean verify stress gate gate-full fuzz fuzz-replay trace hooks gfx-smoke xorg-initramfs xorg-smoke gtk-initramfs gtk-smoke xfce-initramfs xfce-smoke xfce-interactive

TLA_TOOLS = tools/tla2tools.jar
JAVA = tools/jdk/bin/java
# TLC is multithreaded.  Small models are dominated by JVM/TLC startup, so
# raising this much above the default usually does not help.  Override for a
# large run: `make tlc TLC_WORKERS=16`.
TLC_WORKERS ?= 8
TLC = $(JAVA) -XX:+UseParallelGC -jar $(TLA_TOOLS) -deadlock -cleanup -workers $(TLC_WORKERS)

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
	$(TLC) -config specs/SyscallIrq.cfg specs/SyscallIrq.tla
	$(TLC) -config specs/AddressSpaceCopy.cfg specs/AddressSpaceCopy.tla
	$(TLC) -config specs/Fork.cfg specs/Fork.tla
	$(TLC) -config specs/WorkStealing.cfg specs/WorkStealing.tla
	$(TLC) -config specs/GlobalQueue.cfg specs/GlobalQueue.tla
	$(TLC) -config specs/GlobalQueuePinned.cfg specs/GlobalQueue.tla
	$(TLC) -config specs/GlobalQueueIrq.cfg specs/GlobalQueueIrq.tla
	$(TLC) -config specs/PriorityQueue.cfg specs/PriorityQueue.tla
	$(TLC) -config specs/PriorityQueuePinned.cfg specs/PriorityQueue.tla
	$(TLC) -config specs/CowConcurrent.cfg specs/CowConcurrent.tla
	$(TLC) -config specs/FutexWake.cfg specs/FutexWake.tla
	$(TLC) -config specs/FutexPi.cfg specs/FutexPi.tla
	$(TLC) -config specs/PiTimeout.cfg specs/PiTimeout.tla
	$(TLC) -config specs/PiChain.cfg specs/PiChain.tla
	$(TLC) -config specs/GroupExit.cfg specs/GroupExit.tla
	$(TLC) -config specs/TaskReap.cfg specs/TaskReap.tla
	$(TLC) -config specs/TaskReapParented.cfg specs/TaskReap.tla
	$(TLC) -config specs/PiDeath.cfg specs/PiDeath.tla
	$(TLC) -config specs/PiRequeue.cfg specs/PiRequeue.tla
	$(TLC) -config specs/RobustList.cfg specs/RobustList.tla
	$(TLC) -config specs/PiChainDepthFixed.cfg specs/PiChainDepth.tla
	$(TLC) -config specs/PiPool.cfg specs/PiPool.tla
	$(TLC) -config specs/PiKey.cfg specs/PiKey.tla
	$(TLC) -config specs/MmFutexTlb.cfg specs/MmFutexTlb.tla
	$(TLC) -config specs/SwitchHandoff.cfg specs/SwitchHandoff.tla
	scripts/tlc-witnesses.sh

# Deliberately disable the on_cpu check and require TLC to find the
# double-run race.  This keeps the model honest about why Task.on_cpu exists.
tlc-race:
	@mkdir -p target
	@if $(TLC) -config specs/GlobalQueueRace.cfg specs/GlobalQueue.tla > target/tlc-race.log 2>&1; then \
		echo "GlobalQueueRace: expected NoDoubleRun violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant NoDoubleRun is violated" target/tlc-race.log
	@echo "GlobalQueueRace: NoDoubleRun violation reproduced (on_cpu required)"

# The two intentionally failing GlobalQueueIrq configs exercise the
# instruction-level current-CPU and GS/swapgs races.
tlc-irq-race:
	@mkdir -p target
	@if $(TLC) -config specs/GlobalQueueIrqStale.cfg specs/GlobalQueueIrq.tla > target/tlc-irq-stale.log 2>&1; then \
		echo "GlobalQueueIrqStale: expected NoStaleUse violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant NoStaleUse is violated" target/tlc-irq-stale.log
	@if $(TLC) -config specs/GlobalQueueIrqGs.cfg specs/GlobalQueueIrq.tla > target/tlc-irq-gs.log 2>&1; then \
		echo "GlobalQueueIrqGs: expected GsMatchesMode violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant GsMatchesMode is violated" target/tlc-irq-gs.log
	@echo "GlobalQueueIrq: stale-CPU and GS/swapgs violations reproduced"

# The legacy per-call RISC-V IRQ policy leaves waitpid polling with SIE clear.
# With the timer-blocked tasks off-CPU, ticks stop and the liveness property
# and syscall-body invariant must both fail.
tlc-syscall-irq-race:
	@mkdir -p target
	@if $(TLC) -config specs/SyscallIrqLegacy.cfg specs/SyscallIrq.tla > target/tlc-syscall-irq-legacy.log 2>&1; then \
		echo "SyscallIrqLegacy: expected TimerWake violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Temporal properties were violated" target/tlc-syscall-irq-legacy.log
	@if $(TLC) -config specs/SyscallIrqInvariant.cfg specs/SyscallIrq.tla > target/tlc-syscall-irq-invariant.log 2>&1; then \
		echo "SyscallIrqInvariant: expected SyscallBodyIrqEnabled violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant SyscallBodyIrqEnabled is violated" target/tlc-syscall-irq-invariant.log
	@echo "SyscallIrq: timer wake starvation and IRQ-off syscall body reproduced"

# Ignoring on_cpu while selecting from a priority bucket lets two CPUs run the
# same task.  The fixed PriorityQueue configs pass with RespectOnCpu = TRUE.
tlc-priority-race:
	@mkdir -p target
	@if $(TLC) -config specs/PriorityQueueRace.cfg specs/PriorityQueue.tla > target/tlc-priority-race.log 2>&1; then \
		echo "PriorityQueueRace: expected NoDoubleRun violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant NoDoubleRun is violated" target/tlc-priority-race.log
	@echo "PriorityQueueRace: on_cpu double-run reproduced"

# Disabling donation loses the owner boost.  Raising eprio without moving a
# queued owner keeps the scheduler looking in the old bucket.
tlc-pi-race:
	@mkdir -p target
	@if $(TLC) -config specs/FutexPiNoDonate.cfg specs/FutexPi.tla > target/tlc-pi-nodonate.log 2>&1; then \
		echo "FutexPiNoDonate: expected OwnerInherits violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant OwnerInherits is violated" target/tlc-pi-nodonate.log
	@if $(TLC) -config specs/FutexPiNoMove.cfg specs/FutexPi.tla > target/tlc-pi-nomove.log 2>&1; then \
		echo "FutexPiNoMove: expected BucketMatchesEprio violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant BucketMatchesEprio is violated" target/tlc-pi-nomove.log
	@echo "FutexPi: missing donation and missing bucket move reproduced"

# Without chain propagation a boosted owner that is itself waiting on another
# lock never donates the boost to that lock's owner.
tlc-pi-chain-race:
	@mkdir -p target
	@if $(TLC) -config specs/PiChainNoPropagate.cfg specs/PiChain.tla > target/tlc-pi-chain.log 2>&1; then \
		echo "PiChainNoPropagate: expected OwnerInherits violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant OwnerInherits is violated" target/tlc-pi-chain.log
	@echo "PiChain: missing chain propagation reproduced"

# exit_group must not mark a running sibling Exited while its kernel stack
# still owns MM_LOCK.  The old forced-exit protocol loses the guard and leaves
# every later user copy spinning; the safe protocol defers the exit to the
# return-to-user check.
tlc-group-exit:
	@mkdir -p target
	$(TLC) -config specs/GroupExit.cfg specs/GroupExit.tla

tlc-group-exit-race:
	@mkdir -p target
	@if $(TLC) -config specs/GroupExitForced.cfg specs/GroupExit.tla > target/tlc-group-exit-forced.log 2>&1; then \
		echo "GroupExitForced: expected ForcedExitWaitsForLock violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -qE "Invariant (ForcedExitWaitsForLock|LockOwnerLive) is violated" target/tlc-group-exit-forced.log
	@if $(TLC) -config specs/GroupExitReap.cfg specs/GroupExit.tla > target/tlc-group-exit-reap.log 2>&1; then \
		echo "GroupExitReap: expected NoReapWithLock violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant NoReapWithLock is violated" target/tlc-group-exit-reap.log
	@if $(TLC) -config specs/GroupExitBlocked.cfg specs/GroupExit.tla > target/tlc-group-exit-blocked.log 2>&1; then \
		echo "GroupExitBlocked: expected NoReapWithPiState violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant NoReapWithPiState is violated" target/tlc-group-exit-blocked.log
	@if $(TLC) -config specs/GroupExitLive.cfg specs/GroupExit.tla > target/tlc-group-exit-live.log 2>&1; then \
		echo "GroupExitLive: expected LockEventuallyFree violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Temporal properties were violated" target/tlc-group-exit-live.log
	@echo "GroupExit: forced exit, live-guard stack reap, skipped futex cleanup and stuck MM_LOCK reproduced"

# Complete reaping checklist: MM_LOCK, PI owner/waiter, normal futex waiter,
# poll wait, clear_child_tid, ready queue, on_cpu and stack.
tlc-task-reap:
	@mkdir -p target
	$(TLC) -config specs/TaskReap.cfg specs/TaskReap.tla
	$(TLC) -config specs/TaskReapParented.cfg specs/TaskReap.tla
	$(TLC) -config specs/PiDeath.cfg specs/PiDeath.tla
	$(TLC) -config specs/PiRequeue.cfg specs/PiRequeue.tla
	$(TLC) -config specs/RobustList.cfg specs/RobustList.tla
	$(TLC) -config specs/PiChainDepthFixed.cfg specs/PiChainDepth.tla
	$(TLC) -config specs/PiPool.cfg specs/PiPool.tla
	$(TLC) -config specs/PiKey.cfg specs/PiKey.tla

# Old forced exit leaves live registrations; the robust-list syscall is still
# a stub, so a task can be reaped with a robust-list registration.
tlc-task-reap-race:
	@mkdir -p target
	@if $(TLC) -config specs/TaskReapForced.cfg specs/TaskReap.tla > target/tlc-task-reap-forced.log 2>&1; then \
		echo "TaskReapForced: expected ReapRequiresTaskClean violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant ReapRequiresTaskClean is violated" target/tlc-task-reap-forced.log
	@if $(TLC) -config specs/TaskReapRobust.cfg specs/TaskReap.tla > target/tlc-task-reap-robust.log 2>&1; then \
		echo "TaskReapRobust: expected NoReapRobustList violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant NoReapRobustList is violated" target/tlc-task-reap-robust.log
	@echo "TaskReap: forced-exit leaks and missing robust-list cleanup reproduced"

# Without serializing a COW fault, both CPUs drop the shared old frame while
# the parent still maps it.
tlc-cow-race:
	@mkdir -p target
	@if $(TLC) -config specs/CowConcurrentBug.cfg specs/CowConcurrent.tla > target/tlc-cow-bug.log 2>&1; then \
		echo "CowConcurrentBug: expected MappedLive violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant MappedLive is violated" target/tlc-cow-bug.log
	@echo "CowConcurrent: concurrent COW refcount race reproduced"

# A wake that lands between futex registration and block_current disappears
# when wake_task only considers already-Blocked tasks.
tlc-futex-race:
	@mkdir -p target
	@if $(TLC) -config specs/FutexWakeBug.cfg specs/FutexWake.tla > target/tlc-futex-bug.log 2>&1; then \
		echo "FutexWakeBug: expected NoLostWake violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant NoLostWake is violated" target/tlc-futex-bug.log
	@echo "FutexWake: registration/block lost wake reproduced"

# A timed PI waiter must not leave the queue after UNLOCK_PI reserved it for
# handoff, or the unlocker hands the mutex to a task that returned ETIMEDOUT.
tlc-pi-timeout-race:
	@mkdir -p target
	@if $(TLC) -config specs/PiTimeoutBug.cfg specs/PiTimeout.tla > target/tlc-pi-timeout-bug.log 2>&1; then \
		echo "PiTimeoutBug: expected ReservedNotTimedOut violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant ReservedNotTimedOut is violated" target/tlc-pi-timeout-bug.log
	@echo "PiTimeout: reserved waiter timeout race reproduced"

# sys_futex must not wait for MM_LOCK while holding FUTEX_LOCK: the TLB
# shootdown then waits for a CPU that spins with interrupts disabled.
tlc-mm-race:
	@mkdir -p target
	@if $(TLC) -config specs/MmFutexTlbBug.cfg specs/MmFutexTlb.tla > target/tlc-mm-bug.log 2>&1; then \
		echo "MmFutexTlbBug: expected NoFutexWaitMm violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant NoFutexWaitMm is violated" target/tlc-mm-bug.log
	@if $(TLC) -config specs/MmFutexTlbDeadlock.cfg specs/MmFutexTlb.tla > target/tlc-mm-deadlock.log 2>&1; then \
		echo "MmFutexTlbDeadlock: expected NoTlbDeadlock violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant NoTlbDeadlock is violated" target/tlc-mm-deadlock.log
	@echo "MmFutexTlb: TLB/futex/MM circular wait reproduced"

# finish_switch must clear this CPU's PREV_TASK and only reap tasks that are
# no longer on_cpu.  The bug configs show the live-stack free and the
# wrong-outgoing finish that leaves a task stuck on_cpu.
tlc-handoff-race:
	@mkdir -p target
	@if $(TLC) -config specs/SwitchHandoffReap.cfg specs/SwitchHandoff.tla > target/tlc-handoff-reap.log 2>&1; then \
		echo "SwitchHandoffReap: expected NoReapLive violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant NoReapLive is violated" target/tlc-handoff-reap.log
	@if $(TLC) -config specs/SwitchHandoffFinish.cfg specs/SwitchHandoff.tla > target/tlc-handoff-finish.log 2>&1; then \
		echo "SwitchHandoffFinish: expected OnCpuIsCurrentOrOutgoing violation, but TLC passed" >&2; \
		exit 1; \
	fi
	@grep -q "Invariant OnCpuIsCurrentOrOutgoing is violated" target/tlc-handoff-finish.log
	@echo "SwitchHandoff: live-stack reap and wrong-finish handoff reproduced"

# Every PI audit item has a deliberately failing witness config.
tlc-pi-complete-race:
	@mkdir -p target
	@if $(TLC) -config specs/PiDeathRepair.cfg specs/PiDeath.tla > target/tlc-pi-death-repair.log 2>&1; then \
		echo "PiDeathRepair: expected TableMatchesWord violation" >&2; exit 1; fi
	@grep -q "Invariant TableMatchesWord is violated" target/tlc-pi-death-repair.log
	@if $(TLC) -config specs/PiDeathReport.cfg specs/PiDeath.tla > target/tlc-pi-death-report.log 2>&1; then \
		echo "PiDeathReport: expected DeathDelivered violation" >&2; exit 1; fi
	@grep -q "Invariant DeathDelivered is violated" target/tlc-pi-death-report.log
	@if $(TLC) -config specs/PiDeathWaiters.cfg specs/PiDeath.tla > target/tlc-pi-death-waiters.log 2>&1; then \
		echo "PiDeathWaiters: expected WaitersBit violation" >&2; exit 1; fi
	@grep -q "Invariant WaitersBit is violated" target/tlc-pi-death-waiters.log
	@if $(TLC) -config specs/PiRequeueBug.cfg specs/PiRequeue.tla > target/tlc-pi-requeue-bug.log 2>&1; then \
		echo "PiRequeueBug: expected SignaledGetsMutex violation" >&2; exit 1; fi
	@grep -q "Invariant SignaledGetsMutex is violated" target/tlc-pi-requeue-bug.log
	@if $(TLC) -config specs/RobustListStub.cfg specs/RobustList.tla > target/tlc-robust-stub.log 2>&1; then \
		echo "RobustListStub: expected NoStaleOwner violation" >&2; exit 1; fi
	@grep -q "Invariant NoStaleOwner is violated" target/tlc-robust-stub.log
	@if $(TLC) -config specs/PiChainDepth.cfg specs/PiChainDepth.tla > target/tlc-pi-chain-depth.log 2>&1; then \
		echo "PiChainDepth: expected OwnerInherits violation" >&2; exit 1; fi
	@grep -q "Invariant OwnerInherits is violated" target/tlc-pi-chain-depth.log
	@if $(TLC) -config specs/PiPoolBug.cfg specs/PiPool.tla > target/tlc-pi-pool-bug.log 2>&1; then \
		echo "PiPoolBug: expected NoRejectedWaiter violation" >&2; exit 1; fi
	@grep -q "Invariant NoRejectedWaiter is violated" target/tlc-pi-pool-bug.log
	@if $(TLC) -config specs/PiKeyShared.cfg specs/PiKey.tla > target/tlc-pi-key-shared.log 2>&1; then \
		echo "PiKeyShared: expected SharedSameEntry violation" >&2; exit 1; fi
	@grep -q "Invariant SharedSameEntry is violated" target/tlc-pi-key-shared.log
	@if $(TLC) -config specs/PiKeyTeardown.cfg specs/PiKey.tla > target/tlc-pi-key-teardown.log 2>&1; then \
		echo "PiKeyTeardown: expected NoDeadRootEntry violation" >&2; exit 1; fi
	@grep -q "Invariant NoDeadRootEntry is violated" target/tlc-pi-key-teardown.log
	@echo "Pi complete: owner death, WAITERS, requeue, robust list, chain depth, pool and key bugs reproduced"

# Kept separately callable when only the reachability witnesses are needed.
tlc-witness:
	scripts/tlc-witnesses.sh

kani:
	cd verify && cargo kani

VERUS ?= verus
# Verus deductive verification: the syscall-IRQ model (verify/verus) plus
# the annotated copies of kernel policy (verify_verus).
verus:
	$(VERUS) verify/verus/syscall_irq.rs
	cd verify_verus && VERUS="$(VERUS)" ./run.sh

# Loom/permutation models for refcount, shootdown, timer and turnstile.
loom:
	cd loom_models && RUSTFLAGS="--cfg loom" cargo test --target x86_64-unknown-linux-gnu

race:
	@if $(TLC) -config specs/CanqRace.cfg specs/Canq.tla >/tmp/canq-race.log 2>&1; then \
		echo "ERROR: race state was not reachable"; exit 1; \
	elif grep -q "Invariant NoRace is violated" /tmp/canq-race.log; then \
		echo "OK: woken-while-running race is reachable (expected violation)"; \
	else \
		echo "ERROR: TLC failed unexpectedly"; tail -20 /tmp/canq-race.log; exit 1; \
	fi

# Lean 4 models and machine-checked proofs for the shared algorithm cores.
lean:
	cd formal && lake build

common-test:
	cd common && cargo test --target x86_64-unknown-linux-gnu

kernel_core-test:
	cd kernel_core && cargo test --target x86_64-unknown-linux-gnu

check: common-test kernel_core-test
	./check.sh

# x86_64 boot/regression smoke; run by scripts/gate.sh.
x86-check:
	cd arch/x86_64 && ./check.sh

fuzz:
	python3 scripts/fuzz.py --runs 10 --iters 10000

fuzz-replay:
	@test -n "$(SEED)" || (echo "usage: make fuzz-replay SEED=<seed> [ITERS=<n>]" >&2; exit 2)
	python3 scripts/fuzz.py --replay --seed $(SEED) --iters $(or $(ITERS),10000)

trace:
	python3 scripts/trace-smoke.py

gate:
	scripts/gate.sh

gate-full:
	scripts/gate.sh --stress

hooks:
	scripts/install-hooks.sh

# Engineering-confidence gate: fixed checks plus ten repeated QEMU boots.
verify: gate-full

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
	rm -rf formal/.lake
