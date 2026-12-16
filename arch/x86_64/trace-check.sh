#!/usr/bin/env bash
# Boot the x86_64 kernel with canq.trace / canq.trace.all and validate the
# P0 text dump.
set -euo pipefail
cd "$(dirname "$0")"

TIMEOUT=${CANQ_BOOT_TIMEOUT:-30}
QEMU_BASE=(
    -machine q35 -m 2G -smp 4
    -cdrom target/canq-x86.iso -boot d
    -display none -no-reboot -no-shutdown
)

fail() {
    echo "x86_64 trace check: FAIL: $*" >&2
    echo "--- serial log ---" >&2
    tail -80 "$LOG" >&2 2>/dev/null || true
    exit 1
}

run_mode() {
    local mode=$1
    local log="target/x86-trace-${mode//./-}.log"
    LOG=$log
    rm -f "$LOG" "target/x86-trace-${mode//./-}-qemu.log"

    CANQ_CMDLINE="$mode" ./build.sh > "target/x86-trace-${mode//./-}-build.log" 2>&1

    local qemu=("${QEMU_BASE[@]}" -serial "file:$LOG")
    if [ -z "${CANQ_NO_KVM:-}" ] && [ -r /dev/kvm ]; then
        qemu+=(-enable-kvm -cpu host)
    fi
    if [ "${CANQ_UEFI:-0}" = 1 ]; then
        local ovmf_code=${OVMF_CODE:-/usr/share/OVMF/OVMF_CODE_4M.fd}
        local ovmf_vars=${OVMF_VARS:-/usr/share/OVMF/OVMF_VARS_4M.fd}
        [ -r "$ovmf_code" ] || fail "OVMF code not found: $ovmf_code"
        [ -r "$ovmf_vars" ] || fail "OVMF vars not found: $ovmf_vars"
        cp -f "$ovmf_vars" target/OVMF_VARS_4M.fd
        qemu+=(
            -drive "if=pflash,format=raw,readonly=on,file=$ovmf_code"
            -drive "if=pflash,format=raw,file=target/OVMF_VARS_4M.fd"
        )
    fi

    set +e
    timeout "$TIMEOUT" qemu-system-x86_64 "${qemu[@]}" \
        > "target/x86-trace-${mode//./-}-qemu.log" 2>&1
    local rc=$?
    set -e

    [ -s "$LOG" ] || fail "$mode: empty serial log (qemu rc=$rc)"
    grep -q "canq-x86: cmdline=$mode" "$LOG" || fail "$mode: kernel did not see the cmdline"
    grep -q "^TRACE begin" "$LOG" || fail "$mode: missing TRACE begin"
    grep -q "^TRACE end" "$LOG" || fail "$mode: missing TRACE end"
    grep -q "TRACE dropped 0" "$LOG" || fail "$mode: trace dropped events"
    grep -q "^TRACE boot " "$LOG" || fail "$mode: missing boot-stage events"
    grep -q "canq-x86: user mode ok" "$LOG" || fail "$mode: user mode did not complete"
    grep -q "canq-x86: boot stage trace complete" "$LOG" || fail "$mode: boot did not complete"
    if grep -q "PANIC" "$LOG"; then
        fail "$mode: panic in serial log"
    fi

    echo "x86_64 trace check: ok ($mode)"
}

run_cmdline_mode() {
    local mode=$1
    run_mode "$mode"

    case "$mode" in
        canq.trace)
            if grep -Eq "^TRACE (66|67|68|70|192|193) " "$LOG"; then
                fail "$mode: new probes were recorded without canq.trace.all"
            fi
            ;;
        canq.trace.all)
            local id
            for id in 66 67 68 70 192 193; do
                grep -Eq "^TRACE $id " "$LOG" \
                    || fail "$mode: missing new probe id $id"
            done
            ;;
    esac
}

run_cmdline_mode canq.trace
run_cmdline_mode canq.trace.all

echo "x86_64 trace check: all modes ok"
