#!/bin/sh
# Keep the window manager and panel alive across runtime crashes.  xfce4-session
# 4.18 starts its failsafe clients once and does not respawn them afterwards,
# so a crashed xfwm4 or xfce4-panel would otherwise leave the session without
# decorations or a panel.
export DISPLAY="${DISPLAY:-:0}"
session_pid=${1:-}

wait_restart() {
    # Wait until the process exists so a slow startup does not spawn several
    # instances in a row.  Registration can take much longer; the
    # _NET_SUPPORTING_WM_CHECK wait belongs to the caller.
    name=$1
    i=0
    while [ $i -lt 30 ]; do
        if /bin/pidof "$name" > /dev/null 2>&1; then
            break
        fi
        i=$((i + 1))
        sleep 1
    done
}

while true; do
    # Stop when the session manager has exited (logout); the interactive
    # smoke has no session manager and passes no pid.
    if [ -n "$session_pid" ] && ! kill -0 "$session_pid" 2>/dev/null; then
        exit 0
    fi
    sleep 2
    if ! /bin/pidof xfwm4 > /dev/null 2>&1; then
        echo "xfce-watchdog: restarting xfwm4" >> /tmp/xfwm4-watchdog.out
        /usr/bin/xfwm4 --replace --sm-client-disable --compositor=off >> /tmp/xfwm4-watchdog.out 2>&1 &
        wait_restart xfwm4
    fi
    if ! /bin/pidof xfce4-panel > /dev/null 2>&1; then
        echo "xfce-watchdog: restarting xfce4-panel" >> /tmp/xfwm4-watchdog.out
        /usr/bin/xfce4-panel >> /tmp/xfwm4-watchdog.out 2>&1 &
        wait_restart xfce4-panel
    fi
done
