#!/bin/sh
# Start Xorg, the session D-Bus, xfconf and the XFCE desktop on the x86_64
# framebuffer.  Like the RISC-V demo session this starts the panel, window
# manager and desktop directly: xfce4-session tears its ICE session down after
# the startup timeout under emulation and takes the panel and WM with it.
echo "xfce-smoke: start"
/bin/sigchld-check
/bin/block-check
mkdir -p /tmp/.X11-unix /run/dbus /tmp/.ICE-unix /tmp/home/Desktop
chmod 1777 /tmp/.ICE-unix
mkdir -p /tmp/home/.config /tmp/home/.cache /tmp/run
chmod 700 /tmp/run
/usr/libexec/Xorg :0 -ac -nolisten tcp -keeptty -nolock -noreset \
    -logfile /tmp/Xorg.0.log -extension GLX -extension MIT-SHM \
    > /tmp/xorg.out 2> /tmp/xorg.err &
xorg_pid=$!
echo "xfce-smoke: xorg-pid=$xorg_pid"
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
sleep 2
/usr/bin/xsetroot -solid '#204060'
echo "xfce-smoke: xorg-recheck-status=$?"
export HOME=/tmp/home
export XDG_CONFIG_HOME=/tmp/home/.config
export XDG_CACHE_HOME=/tmp/home/.cache
export XDG_RUNTIME_DIR=/tmp/run
export PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
# BusyBox `ls` with no arguments opens "."; keep a serial marker so the
# XFCE smoke check catches missing dot-component path normalization.
if (cd / && /bin/ls > /tmp/ls.out 2>&1); then
    echo "xfce-smoke: ls-ok"
else
    echo "xfce-smoke: ls-failed"
fi
export NO_AT_BRIDGE=1
export GLYCIN_DISABLE_SANDBOX=i-know-the-risks
export GSETTINGS_SCHEMA_DIR=/usr/share/glib-2.0/schemas
export ICEAUTHORITY=/tmp/home/.ICEauthority
# libwnck's GResource fallback icon and the two gdk-pixbuf cairo helpers are
# provided by this preloaded shim (see helpers/gdkpixbuf-compat.c).
export LD_PRELOAD=/usr/lib/libwnck-shim.so

# A minimal system bus is enough for upower and the volume monitors.  Run it
# in the foreground of a background job so the shell never has to collect a
# forked daemon's output.
/usr/bin/dbus-daemon --config-file=/etc/dbus-1/canq-system.conf --nofork \
    --print-address=1 > /tmp/system-dbus.out 2>&1 &
i=0
while [ $i -lt 20 ] && [ ! -s /tmp/system-dbus.out ]; do
    i=$((i + 1))
    sleep 1
done
read -r DBUS_SYSTEM_BUS_ADDRESS < /tmp/system-dbus.out
export DBUS_SYSTEM_BUS_ADDRESS
echo "xfce-smoke: system-dbus-address=$DBUS_SYSTEM_BUS_ADDRESS"
/usr/libexec/upowerd > /tmp/upower.out 2>&1 &
# The session bus passes its own environment to D-Bus activated services;
# export the desktop variables before starting it.
/usr/bin/dbus-daemon --config-file=/etc/dbus-1/canq-session.conf --nofork \
    --print-address=1 > /tmp/dbus.out 2>&1 &
i=0
while [ $i -lt 20 ] && [ ! -s /tmp/dbus.out ]; do
    i=$((i + 1))
    sleep 1
done
read -r DBUS_SESSION_BUS_ADDRESS < /tmp/dbus.out
export DBUS_SESSION_BUS_ADDRESS
echo "xfce-smoke: dbus-address=$DBUS_SESSION_BUS_ADDRESS"
/usr/libexec/gvfs/gvfsd > /tmp/gvfsd.out 2>&1 &
/usr/lib/tumbler-1/tumblerd > /tmp/tumbler.out 2>&1 &
sleep 1
/usr/bin/dbus-send --session --print-reply --dest=org.freedesktop.DBus \
    /org/freedesktop/DBus org.freedesktop.DBus.ListNames \
    > /tmp/names.out 2> /tmp/names.err
if grep -q "org.gtk.vfs.Daemon" /tmp/names.out; then
    echo "xfce-smoke: gvfs-ready"
fi
if grep -q "org.freedesktop.thumbnails.Thumbnailer1" /tmp/names.out; then
    echo "xfce-smoke: thumbnailer-ready"
fi
/usr/lib/xfce4/xfconf/xfconfd > /tmp/xfconfd.out 2>&1 &
sleep 1

# The panel goes first: it publishes the strut that keeps new windows out of
# the top edge.  xfwm4 then registers the WM check window used by the smoke.
/usr/bin/xfce4-panel > /tmp/panel.out 2>&1 &
echo "xfce-smoke: panel-pid=$!"
sleep 2
/usr/bin/xfwm4 --compositor=off > /tmp/xfwm4.out 2>&1 &
echo "xfce-smoke: wm-pid=$!"
i=0
while [ $i -lt 60 ]; do
    if /bin/xrootprop 2>/dev/null | grep -q "_NET_CURRENT_DESKTOP: format"; then
        echo "xfce-smoke: wm-ready"
        break
    fi
    i=$((i + 1))
    sleep 2
done
/usr/bin/xfdesktop > /tmp/desktop.out 2>&1 &
echo "xfce-smoke: desktop-pid=$!"
i=0
while [ $i -lt 40 ]; do
    if /bin/xviewable 2>/dev/null | grep -q "state=2:1280x30+0+0"; then
        echo "xfce-smoke: panel-ready"
        break
    fi
    i=$((i + 1))
    sleep 2
done
# Tile the demo windows: Thunar and the GTK sample on the left, the terminal
# filling the right column.  xplace waits for each client to be reparented by
# xfwm4, so a slow map cannot race the placement.  A rare user fault can kill
# a client during startup; retry each one instead of leaving an empty tile.
thunar_attempt=0
thunar_placed=0
while [ $thunar_attempt -lt 3 ]; do
    /usr/bin/thunar /tmp/home/Desktop > /tmp/thunar.out 2>&1 &
    thunar_pid=$!
    echo "xfce-smoke: thunar-pid=$thunar_pid"
    i=0
    while [ $i -lt 10 ]; do
        if /bin/xplace 'Desktop - Thunar' 16 48 600 450 > /tmp/xplace.out 2>&1; then
            echo "xfce-smoke: thunar-placed"
            thunar_placed=1
            break
        fi
        i=$((i + 1))
        sleep 1
    done
    if [ $thunar_placed -eq 1 ]; then
        break
    fi
    echo "xfce-smoke: thunar-retry"
    kill $thunar_pid 2>/dev/null
    thunar_attempt=$((thunar_attempt + 1))
    sleep 1
done
gtk_attempt=0
gtk_placed=0
while [ $gtk_attempt -lt 3 ]; do
    /bin/gtk-window > /tmp/gtkw.out 2>&1 &
    gtk_pid=$!
    echo "xfce-smoke: gtk-window-pid=$gtk_pid"
    i=0
    while [ $i -lt 10 ]; do
        if /bin/xplace 'Canq GTK3' 16 534 600 230 > /tmp/xplace.out 2>&1; then
            echo "xfce-smoke: gtk-window-placed"
            gtk_placed=1
            break
        fi
        i=$((i + 1))
        sleep 1
    done
    if [ $gtk_placed -eq 1 ]; then
        break
    fi
    echo "xfce-smoke: gtk-window-retry"
    kill $gtk_pid 2>/dev/null
    gtk_attempt=$((gtk_attempt + 1))
    sleep 1
done
attempt=0
terminal_placed=0
while [ $attempt -lt 3 ]; do
    SHELL=/bin/sh /usr/bin/xfce4-terminal --disable-server --title='Canq Demo' \
        --geometry=60x32+0+0 --color-bg='#ffffff' --color-text='#000000' \
        > /tmp/terminal.out 2>&1 &
    terminal_pid=$!
    echo "xfce-smoke: terminal-pid=$terminal_pid"
    i=0
    while [ $i -lt 15 ]; do
        if /bin/xplace 'Canq Demo' 632 48 632 722 > /tmp/xplace.out 2>&1; then
            echo "xfce-smoke: terminal-placed"
            terminal_placed=1
            break
        fi
        i=$((i + 1))
        sleep 1
    done
    if [ $terminal_placed -eq 1 ]; then
        break
    fi
    # A rare FS/stack-protector fault kills the first client; retry it.
    echo "xfce-smoke: terminal-retry"
    kill $terminal_pid 2>/dev/null
    attempt=$((attempt + 1))
    sleep 1
done
i=0
while [ $i -lt 30 ]; do
    if /bin/xfocus 'Canq Demo' > /tmp/xfocus.out 2>&1 &&
        grep -q xfocus-ok /tmp/xfocus.out; then
        echo "xfce-smoke: terminal-focused"
        break
    fi
    i=$((i + 1))
    sleep 1
done
sleep 2
echo "xfce-smoke: xviewable:"
/bin/xviewable
echo "xfce-smoke: session-output:"
cat /tmp/panel.out /tmp/xfwm4.out /tmp/desktop.out /tmp/gtkw.out \
    /tmp/terminal.out /tmp/thunar.out /tmp/xplace.out /tmp/xfocus.out 2>/dev/null
echo "xfce-smoke: xorg-input"
grep -aE "Using input driver|Configuring as" /tmp/Xorg.0.log
echo "xfce-smoke: ready"
while true; do
    sleep 10
done
