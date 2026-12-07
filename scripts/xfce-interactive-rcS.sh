#!/bin/sh
# Start Xorg, D-Bus, the panel, xfwm4, xfdesktop and xfce4-terminal for the
# interactive smoke test.  The session-manager path is covered separately by
# scripts/xfce-rcS.sh.
echo "xfce-smoke: start"
mkdir -p /tmp/.X11-unix /run/dbus /tmp/home/.config /tmp/home/.cache /tmp/home/Desktop /tmp/run
chmod 700 /tmp/run
/usr/libexec/Xorg :0 -ac -nolisten tcp -keeptty -nolock -noreset -logfile /tmp/Xorg.0.log -extension GLX -extension MIT-SHM > /tmp/xorg.out 2> /tmp/xorg.err &
i=0
while [ $i -lt 20 ]; do
    if DISPLAY=:0 /usr/bin/xsetroot -solid '#204060'; then
        echo "xfce-smoke: xorg-ok"
        break
    fi
    i=$((i + 1))
    sleep 1
done
export DISPLAY=:0
export HOME=/tmp/home
export XDG_CONFIG_HOME=/tmp/home/.config
export XDG_CACHE_HOME=/tmp/home/.cache
export XDG_RUNTIME_DIR=/tmp/run
export PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
export NO_AT_BRIDGE=1
export GLYCIN_DISABLE_SANDBOX=i-know-the-risks
export GSETTINGS_SCHEMA_DIR=/usr/share/glib-2.0/schemas
/usr/bin/dbus-daemon --config-file=/etc/dbus-1/canq-system.conf --fork --print-address=1 --print-pid=1 > /tmp/system-dbus.out 2>&1
export DBUS_SYSTEM_BUS_ADDRESS=$(sed -n 1p /tmp/system-dbus.out)
echo "xfce-smoke: system-dbus-address=$DBUS_SYSTEM_BUS_ADDRESS"
/usr/libexec/upowerd > /tmp/upower.out 2>&1 &
echo "xfce-smoke: upower-pid=$!"
/usr/bin/dbus-daemon --config-file=/etc/dbus-1/canq-session.conf --fork --print-address=1 --print-pid=1 > /tmp/dbus.out 2>&1
export DBUS_SESSION_BUS_ADDRESS=$(sed -n 1p /tmp/dbus.out)
echo "xfce-smoke: dbus-address=$DBUS_SESSION_BUS_ADDRESS"
/usr/libexec/gvfs/gvfsd > /tmp/gvfsd.out 2>&1 &
echo "xfce-smoke: gvfsd-pid=$!"
/usr/lib/tumbler-1/tumblerd > /tmp/tumbler.out 2>&1 &
echo "xfce-smoke: tumbler-pid=$!"
sleep 1
if /usr/bin/dbus-send --session --print-reply --dest=org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus.ListNames 2>/dev/null | grep -q "org.gtk.vfs.Daemon"; then
    echo "xfce-smoke: gvfs-ready"
fi
if /usr/bin/dbus-send --session --print-reply --dest=org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus.ListNames 2>/dev/null | grep -q "org.freedesktop.thumbnails.Thumbnailer1"; then
    echo "xfce-smoke: thumbnailer-ready"
fi
/usr/lib/xfce4/xfconf/xfconfd > /tmp/xfconfd.out 2>&1 &
sleep 1
/usr/bin/xfce4-panel > /tmp/panel.out 2>&1 &
echo "xfce-smoke: panel-pid=$!"
sleep 2
/usr/bin/xfwm4 --compositor=off > /tmp/xfwm4.out 2>&1 &
echo "xfce-smoke: wm-pid=$!"
i=0
while [ $i -lt 40 ]; do
    if /bin/xrootprop 2>/dev/null | grep -q "_NET_CURRENT_DESKTOP: format"; then
        echo "xfce-smoke: wm-ready"
        break
    fi
    i=$((i + 1))
    sleep 5
done
# xfce4-session 4.18 starts failsafe clients once and does not respawn them
# after a runtime crash.  Keep a small watchdog next to the session.
/bin/sh /etc/xfce-wm-watchdog.sh > /tmp/xfwm4-watchdog.out 2>&1 &
echo "xfce-smoke: wm-watchdog-pid=$!"
sleep 5
echo "xfce-smoke: xviewable:"
/bin/xviewable
/usr/bin/xfdesktop > /tmp/desktop.out 2>&1 &
echo "xfce-smoke: desktop-pid=$!"
# xfdesktop loads its settings and icons through D-Bus; give it time to
# paint the root window before the terminal adds load to the session.
sleep 20
baseline=$(/bin/xviewable | sed -n 's/^xviewable-count://p')
echo "xfce-smoke: desktop-mouse-ready baseline=$baseline"
i=0
while [ $i -lt 10 ]; do
    count=$(/bin/xviewable | sed -n 's/^xviewable-count://p')
    if [ -n "$count" ] && [ "$count" -gt "$baseline" ]; then
        echo "xfce-smoke: desktop-menu-ok"
        break
    fi
    i=$((i + 1))
    sleep 1
done
sleep 1
start_terminal() {
    /usr/bin/xfce4-terminal --disable-server --title=CanqTerminal --geometry=80x24+80+80 > /tmp/terminal.out 2>&1 &
    TERM_PID=$!
    echo "xfce-smoke: terminal-pid=$TERM_PID"
    i=0
    while [ $i -lt 40 ]; do
        if /bin/xfocus CanqTerminal > /tmp/xfocus.out 2>&1; then
            echo "xfce-smoke: terminal-mapped"
            return 0
        fi
        if ! kill -0 $TERM_PID 2>/dev/null; then
            return 1
        fi
        i=$((i + 1))
        sleep 2
    done
    return 1
}
echo "xfce-smoke: terminal-launch"
if ! start_terminal; then
    echo "xfce-smoke: terminal-retry"
    /bin/kill -9 $TERM_PID 2>/dev/null
    start_terminal || true
fi
echo "xfce-smoke: xfocus:"
cat /tmp/xfocus.out
sleep 2
/bin/xfocus CanqTerminal > /tmp/xfocus.out 2>&1
cat /tmp/xfocus.out
echo "xfce-smoke: terminal-ready"
i=0
while [ $i -lt 60 ]; do
    if [ -d /tmp/xfcekey ]; then
        echo "xfce-smoke: terminal-key-ok"
        break
    fi
    i=$((i + 1))
    sleep 1
done
sleep 2
echo "xfce-smoke: thunar-launch"
mkdir -p /tmp/home/CanqFolder
echo "canq thunar" > /tmp/home/CanqFolder/CanqFile.txt
# Browse an image-free directory: thumbnail generation is not part of the
# pointer test and is very slow under emulation.
/usr/bin/thunar /tmp/home/CanqFolder > /tmp/thunar.out 2>&1 &
thunar_pid=$!
echo "xfce-smoke: thunar-pid=$thunar_pid"
i=0
while [ $i -lt 40 ]; do
    if /bin/xfocus "CanqFolder - Thunar" > /tmp/xfocus-thunar.out 2>&1; then
        echo "xfce-smoke: thunar-mapped"
        break
    fi
    i=$((i + 1))
    sleep 2
done
echo "xfce-smoke: xfocus-thunar:"
cat /tmp/xfocus-thunar.out
sleep 2
/bin/xfocus "CanqFolder - Thunar" > /tmp/xfocus-thunar.out 2>&1
cat /tmp/xfocus-thunar.out
echo "xfce-smoke: thunar-ready"
# The host clicks the file view once; the window must stay alive and keep
# its title.
sleep 2
if kill -0 $thunar_pid 2>/dev/null && /bin/xfocus "CanqFolder - Thunar" > /tmp/xfocus-thunar2.out 2>&1; then
    echo "xfce-smoke: thunar-click-ok"
fi

# Runtime recovery: the watchdog must replace a crashed window manager.
old_wm=$(/bin/pidof xfwm4)
old_check=$(/bin/xrootprop | sed -n 's/^_NET_SUPPORTING_WM_CHECK: window=//p')
# Xorg may reuse the old check-window id for the replacement WM.  A value
# equal to old_check is still valid when the window now belongs to a live
# xfwm4 instance; only a stale id (window gone) means the WM did not
# republish the property.
wm_check_owned() {
    [ -n "$1" ] || return 1
    /bin/xviewable 2>/dev/null | grep -q "$1.*xfwm4"
}
echo "xfce-smoke: wm-watchdog-old-pid=$old_wm old-check=$old_check"
if [ -n "$old_wm" ]; then
    echo "xfce-smoke: wm-watchdog-killing"
    /bin/kill -9 $old_wm
    echo "xfce-smoke: wm-watchdog-killed"
fi
i=0
new_wm=
while [ $i -lt 180 ]; do
    sleep 1
    /bin/pidof xfwm4 > /tmp/wm-pids.out 2>/dev/null
    while read line; do
        for p in $line; do
            if [ "$p" != "$old_wm" ]; then
                new_wm=$p
                break
            fi
        done
        if [ -n "$new_wm" ]; then
            break
        fi
    done < /tmp/wm-pids.out
    if [ -n "$new_wm" ]; then
        break
    fi
    i=$((i + 1))
done
echo "xfce-smoke: wm-watchdog-new-pid=$new_wm"
new_check=
if [ -n "$new_wm" ]; then
    i=0
    while [ $i -lt 120 ]; do
        /bin/xrootprop > /tmp/rootprop.out 2>/dev/null
        while read line; do
            case "$line" in
                _NET_SUPPORTING_WM_CHECK:*) new_check=${line##*window=} ;;
            esac
        done < /tmp/rootprop.out
        if [ -n "$new_check" ] \
            && { [ "$new_check" != "$old_check" ] || wm_check_owned "$new_check"; }; then
            echo "xfce-smoke: wm-watchdog-ok"
            break
        fi
        i=$((i + 1))
        sleep 1
    done
fi
echo "xfce-smoke: wm-watchdog-pids=$(/bin/pidof xfwm4)"
cat /tmp/xfwm4-watchdog.out
if [ -z "$new_wm" ] || [ -z "$new_check" ] \
    || { [ "$new_check" = "$old_check" ] && ! wm_check_owned "$new_check"; }; then
    echo "xfce-smoke: wm-watchdog-failed"
fi

# Runtime recovery: the watchdog must also restart a crashed panel.
old_panel=$(/bin/pidof xfce4-panel)
echo "xfce-smoke: panel-watchdog-old-pid=$old_panel"
if [ -n "$old_panel" ]; then
    echo "xfce-smoke: panel-watchdog-killing"
    /bin/kill -9 $old_panel
    echo "xfce-smoke: panel-watchdog-killed"
fi
i=0
new_panel=
while [ $i -lt 60 ]; do
    sleep 1
    new_panel=$(/bin/pidof xfce4-panel)
    if [ -n "$new_panel" ] && [ "$new_panel" != "$old_panel" ]; then
        break
    fi
    i=$((i + 1))
done
echo "xfce-smoke: panel-watchdog-new-pid=$new_panel"
if [ -n "$new_panel" ] && [ "$new_panel" != "$old_panel" ]; then
    echo "xfce-smoke: panel-watchdog-ok"
else
    echo "xfce-smoke: panel-watchdog-failed"
fi

echo "xfce-smoke: xviewable-after:"
/bin/xviewable
echo "xfce-smoke: thunar-output:"
cat /tmp/thunar.out
echo "xfce-smoke: terminal-output:"
cat /tmp/terminal.out
echo "xfce-smoke: desktop-output:"
cat /tmp/desktop.out
echo "xfce-smoke: session-output:"
cat /tmp/xfce-session.out 2>/dev/null
echo "xfce-smoke: ready"
