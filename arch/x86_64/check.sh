#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

LOG=target/x86-smoke-serial.log
QEMU_LOG=target/x86-smoke-qemu.log
TIMEOUT=${CANQ_BOOT_TIMEOUT:-25}

fail() {
    echo "x86_64 boot smoke: FAIL: $*" >&2
    echo "--- serial log ---" >&2
    tail -60 "$LOG" >&2 2>/dev/null || true
    exit 1
}

mkdir -p target
./build.sh > target/x86-smoke-build.log 2>&1

DISK=target/x86-smoke-disk.img
[ -f "$DISK" ] || truncate -s 8M "$DISK"

QEMU=(
    -machine q35 -m 2G -smp 4
    -cdrom target/canq-x86.iso -boot d
    -serial "file:$LOG" -display none
    -no-reboot -no-shutdown
    -drive "file=$DISK,if=none,id=persist,format=raw"
    -device virtio-blk-pci,drive=persist
)

if [ -z "${CANQ_NO_KVM:-}" ] && [ -r /dev/kvm ]; then
    QEMU+=(-enable-kvm -cpu host)
fi

if [ "${CANQ_UEFI:-0}" = 1 ]; then
    OVMF_CODE=${OVMF_CODE:-/usr/share/OVMF/OVMF_CODE_4M.fd}
    OVMF_VARS=${OVMF_VARS:-/usr/share/OVMF/OVMF_VARS_4M.fd}
    [ -r "$OVMF_CODE" ] || fail "OVMF code not found: $OVMF_CODE"
    [ -r "$OVMF_VARS" ] || fail "OVMF vars not found: $OVMF_VARS"
    cp -f "$OVMF_VARS" target/OVMF_VARS_4M.fd
    QEMU+=(
        -drive "if=pflash,format=raw,readonly=on,file=$OVMF_CODE"
        -drive "if=pflash,format=raw,file=target/OVMF_VARS_4M.fd"
    )
    MODE=uefi
else
    MODE=bios
fi

rm -f "$LOG" "$QEMU_LOG"
set +e
timeout "$TIMEOUT" qemu-system-x86_64 "${QEMU[@]}" > "$QEMU_LOG" 2>&1
rc=$?
set -e

[ -s "$LOG" ] || fail "empty serial log (qemu rc=$rc)"
grep -q "canq-x86: entered via Limine" "$LOG" || fail "no Limine entry"
grep -q "canq-x86: CR3 switched to" "$LOG" || fail "no CR3 switch"
grep -q "canq-x86: no identity map" "$LOG" || fail "no identity-map check"
grep -q "canq-x86: protections: CR0.WP=yes EFER.NXE=yes CR4.PGE=yes" "$LOG" \
    || fail "protection bits not enabled"
grep -q "canq-x86: SMP online 3/3 APs" "$LOG" || fail "APs did not all come online"
grep -Eq "canq-x86: LAPIC timer observed [1-9][0-9]* ticks" "$LOG" \
    || fail "LAPIC timer did not fire"
grep -q "canq-x86: IPI acknowledged by 3/3 APs" "$LOG" || fail "APs did not acknowledge IPI"
grep -q "canq-x86: IOAPIC id=" "$LOG" || fail "IOAPIC not initialized"
grep -q "canq-x86: arch console trait ok" "$LOG" \
    || fail "shared console trait not exercised"
grep -q "canq-x86: arch devices timer=100Hz block=8MiB inputs=2" "$LOG" \
    || fail "shared device summary not reported"
grep -Eq "canq-x86: virtio-blk 8 MiB boot-counter=[1-9][0-9]*" "$LOG" \
    || fail "virtio-blk persistence counter failed"
grep -q "canq-x86: virtio-blk irq ok" "$LOG" \
    || fail "virtio-blk interrupt completion not observed"
grep -Eq "canq-user: persist counter=[1-9][0-9]*" "$LOG" \
    || fail "userland /persist round-trip failed"
grep -Eq "canq-x86: PIT IRQ0 observed [1-9][0-9]* ticks" "$LOG" \
    || fail "PIT IRQ0 did not fire"
grep -q "canq-x86: vmalloc kernel stack" "$LOG" || fail "VMALLOC kernel stack not allocated"
grep -q "canq-x86: mm COW self-test ok" "$LOG" || fail "COW self-test failed"
grep -q "canq-x86: task self-test ok" "$LOG" || fail "task scheduler self-test failed"
grep -q "canq-x86: preempt self-test ok" "$LOG" || fail "timer preemption self-test failed"
grep -q "canq-x86: ap task self-test ok" "$LOG" || fail "AP task self-test failed"
grep -Eq "canq-x86: ap task self-test ok: cpus=[1-9][0-9]* timer=yes preempted=yes" "$LOG" \
    || fail "AP timer preemption not observed"
grep -q "canq-x86: tlb shootdown self-test ok: .*first=0xaa second=0xbb" "$LOG" \
    || fail "TLB shootdown self-test failed"
grep -q "canq-x86: migration self-test ok: .*first=0 second=1" "$LOG" \
    || fail "task migration self-test failed"
grep -q "canq-x86: running migration self-test ok: .*first=1 second=0" "$LOG" \
    || fail "running-task migration self-test failed"
grep -q "canq-x86: entering user mode" "$LOG" || fail "user mode was not entered"
grep -q "canq-x86: user mode ok" "$LOG" || fail "user mode did not complete"
grep -Eq "canq-x86: user mode ok .*cow_faults=[1-9][0-9]*" "$LOG" \
    || fail "user COW faults not observed"
grep -Eq "canq-x86: user mode ok .*user_preemptions=[1-9][0-9]*" "$LOG" \
    || fail "user task was not timer-preempted"
grep -q "canq-x86: user mode ok .*user_smp=yes" "$LOG" \
    || fail "user task did not run on an AP"
grep -Eq "canq-x86: user mode ok .*ap_user_switches=[1-9][0-9]*" "$LOG" \
    || fail "AP user task did not run on the AP"
grep -q "canq-x86: same-as threads ok: .*cpus=0,1 migrated=yes cow_faults=0 refs=1" "$LOG" \
    || fail "same-address-space thread test failed"
grep -q "canq-x86: user remap ok: .*cpus=0,1 data=0x43 report=0x43" "$LOG" \
    || fail "user-page TLB remap test failed"
grep -q "canq-x86: fork/wait/exec ok: pid=.* forks=1 waits=1 execs=1 statuses=42,21" "$LOG" \
    || fail "process fork/wait/exec lifecycle failed"
grep -q "canq-x86: module 0 .*initramfs.cpio" "$LOG" \
    || fail "initramfs module was not loaded"
grep -q "canq-user: VFS test starting" "$LOG" \
    || fail "ELF init did not run"
grep -q "canq-user: motd: Welcome to Canq x86_64." "$LOG" \
    || fail "VFS /motd read failed"
grep -q "canq-user: file mmap ok" "$LOG" \
    || fail "file-backed mmap failed"
grep -q "canq-user: fbdev ok" "$LOG" \
    || fail "fbdev ioctl/mmap test failed"
grep -q "canq-user: tmpfs and devices ok" "$LOG" \
    || fail "tmpfs/device test failed"
grep -q "canq-user: symlink path ok" "$LOG" \
    || fail "symlink path resolution failed"
grep -q "canq-user: clone and futex ok" "$LOG" \
    || fail "clone/futex test failed"
grep -q "canq-user: signals ok" "$LOG" \
    || fail "signal test failed"
grep -q "canq-user: tkill/tgkill ok" "$LOG" \
    || fail "tkill/tgkill targeting test failed"
grep -q "canq-user: timer interrupt signals ok" "$LOG" \
    || fail "timer-interrupt signal delivery failed"
grep -q "canq-user: SIGSEGV handler ok" "$LOG" \
    || fail "SIGSEGV handler delivery failed"
grep -q "canq-user: sockets and polling ok" "$LOG" \
    || fail "socket/poll test failed"
grep -q "canq-user: eventfd and timerfd ok" "$LOG" \
    || fail "eventfd/timerfd test failed"
grep -q "canq-user: sysinfo and pwait2 ok" "$LOG" \
    || fail "sysinfo/epoll_pwait2 test failed"
grep -q "canq-user: signalfd ok" "$LOG" \
    || fail "signalfd test failed"
grep -q "canq-user: stop/continue ok" "$LOG" \
    || fail "stop/continue test failed"
grep -q "canq-user: process groups ok" "$LOG" \
    || fail "process group/session test failed"
grep -q "canq-user: pty job control ok" "$LOG" \
    || fail "PTY job-control test failed"
grep -q "canq-user: fd semantics ok" "$LOG" \
    || fail "fd semantics test failed"
grep -q "canq-user: /hello status 7" "$LOG" \
    || fail "VFS /hello exec/wait failed"
grep -q "canq-user: WUNTRACED wait ok" "$LOG" \
    || fail "WUNTRACED wait test failed"
grep -q "canq-user: mmap/brk ok" "$LOG" \
    || fail "anonymous mmap/brk test failed"
grep -q "canq-user: user fault killed the child" "$LOG" \
    || fail "user fault did not terminate the child"
if grep -q "canq-x86: vfs /bin/busybox" "$LOG"; then
    grep -q "canq-busybox-ok" "$LOG" || fail "static BusyBox echo failed"
    grep -q "canq-user: busybox ok" "$LOG" || fail "static BusyBox probe failed"
    grep -q "shell-ok" "$LOG" || fail "BusyBox sh -c output missing"
    grep -q "canq-user: sh pid=.* status=0" "$LOG" || fail "BusyBox sh failed"
fi
if grep -q "canq-x86: vfs /bin/busybox.dyn" "$LOG"; then
    grep -q "dyn-busybox-ok" "$LOG" || fail "dynamic BusyBox output missing"
    grep -q "canq-user: dynamic busybox ok" "$LOG" || fail "dynamic BusyBox failed"
fi
if grep -q "canq-x86: vfs /usr/bin/jq" "$LOG"; then
    grep -q "jq-1.8.2" "$LOG" || fail "jq version output missing"
    grep -q "canq-user: jq ok" "$LOG" || fail "jq shared-library load failed"
fi
grep -q "canq-x86: ELF init ok: pid=.* status=42" "$LOG" \
    || fail "ELF init did not exit cleanly"
grep -q "canq-x86: boot stage trace complete" "$LOG" || fail "boot did not complete"
if grep -q "PANIC" "$LOG"; then
    fail "panic in serial log"
fi
if grep -q "warning:" "$LOG"; then
    fail "warning in serial log"
fi

echo "x86_64 boot smoke: ok ($MODE)"
