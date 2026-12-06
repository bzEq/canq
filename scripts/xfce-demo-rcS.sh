#!/bin/sh
# Human-facing XFCE demo: start the normal session, then open Thunar and a
# terminal with a few sample files on the desktop.
echo "xfce-smoke: start"
mkdir -p /tmp/.X11-unix /run/dbus /tmp/.ICE-unix /tmp/home/Desktop
chmod 1777 /tmp/.ICE-unix
mkdir -p /tmp/home/.config /tmp/home/.cache /tmp/run
chmod 700 /tmp/run
# Seed the desktop before xfdesktop starts so it picks the files up on load.
mkdir -p /tmp/home/Desktop /tmp/home/Pictures
cp /usr/share/canq-icon.png /tmp/home/Desktop/canq-icon.png
cp /usr/share/canq-icon.png /tmp/home/Pictures/canq-icon.png
printf 'Canq demo desktop\n' > /tmp/home/Desktop/readme.txt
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
export ICEAUTHORITY=/tmp/home/.ICEauthority
# libwnck's GResource fallback icon does not load through glycin in a GTK
# session; the shim retries it as a file-backed icon and then as a generated
# pixbuf.
export LD_PRELOAD=/usr/lib/libwnck-shim.so
# A minimal system bus is enough for upower and the volume monitors.
/usr/bin/dbus-daemon --config-file=/etc/dbus-1/canq-system.conf --fork --print-address=1 --print-pid=1 > /tmp/system-dbus.out 2>&1
export DBUS_SYSTEM_BUS_ADDRESS=$(sed -n 1p /tmp/system-dbus.out)
echo "xfce-smoke: system-dbus-address=$DBUS_SYSTEM_BUS_ADDRESS"
/usr/libexec/upowerd > /tmp/upower.out 2>&1 &
echo "xfce-smoke: upower-pid=$!"
# The session bus passes its own environment to D-Bus activated services;
# export the desktop variables before starting it.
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
echo "xfce-smoke: xfconfd-pid=$!"
sleep 1
# Detach the session from the init shell's terminal so it cannot hold up the
# shell when the desktop is still running.
/bin/busybox setsid /usr/bin/xfce4-session > /tmp/xfce-session.out 2>&1 &
session_pid=$!
echo "xfce-smoke: session-pid=$session_pid"
i=0
while [ $i -lt 80 ]; do
    if /bin/xrootprop 2>/dev/null | grep -q "_NET_CURRENT_DESKTOP: format"; then
        echo "xfce-smoke: wm-ready"
        break
    fi
    i=$((i + 1))
    sleep 5
done
# xfce4-session 4.18 starts failsafe clients once and does not respawn them
# after a runtime crash.  Keep a small watchdog next to the session.
/bin/sh /etc/xfce-wm-watchdog.sh "$session_pid" > /tmp/xfwm4-watchdog.out 2>&1 &
echo "xfce-smoke: wm-watchdog-pid=$!"
sleep 5
echo "xfce-smoke: xviewable:"
/bin/xviewable
if grep -q "MIT-MAGIC-COOKIE-1" /tmp/home/.ICEauthority 2>/dev/null; then
    echo "xfce-smoke: iceauth-ok"
else
    echo "xfce-smoke: iceauth-missing"
fi
/usr/bin/thunar /tmp/home/Desktop > /tmp/demo-thunar.out 2>&1 &
echo "xfce-demo: thunar-pid=$!"
/usr/bin/xfce4-terminal --disable-server --title='Canq Demo' --geometry=90x28+80+80 > /tmp/demo-terminal.out 2>&1 &
echo "xfce-demo: terminal-pid=$!"
echo "xfce-smoke: session-output:"
cat /tmp/xfce-session.out
echo "xfce-smoke: ready"
