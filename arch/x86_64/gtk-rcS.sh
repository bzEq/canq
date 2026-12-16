#!/bin/sh
echo "gtk-rcS: start"
mkdir -p /tmp/.X11-unix /run/dbus
/usr/libexec/Xorg :0 -ac -nolisten tcp -nolock -noreset \
    -logfile /tmp/Xorg.0.log -extension GLX -extension MIT-SHM \
    > /tmp/xorg.out 2> /tmp/xorg.err &
i=0
while [ $i -lt 20 ]; do
    if DISPLAY=:0 /usr/bin/xsetroot -solid red; then
        echo "gtk-rcS: xorg-ok"
        break
    fi
    i=$((i + 1))
    sleep 1
done
if [ $i -eq 20 ]; then
    echo "gtk-rcS: xorg-failed"
    cat /tmp/xorg.err
    cat /tmp/Xorg.0.log
fi
export DISPLAY=:0
export HOME=/tmp
export XDG_CACHE_HOME=/tmp
export XDG_RUNTIME_DIR=/tmp
export NO_AT_BRIDGE=1
export GLYCIN_DISABLE_SANDBOX=i-know-the-risks
export GSETTINGS_SCHEMA_DIR=/usr/share/glib-2.0/schemas
# The legacy gdk-pixbuf build lacks the cairo/X11 helpers GTK references;
# provide them from a small preloaded shim.
export LD_PRELOAD=/usr/lib/libgdkpixbuf-shim.so
/usr/bin/gdk-pixbuf-pixdata /usr/share/icons/hicolor/48x48/apps/gtk3-demo.png /tmp/glycin-png.pixdata
echo "gtk-rcS: pixdata-png=$?"
/usr/bin/gdk-pixbuf-pixdata /usr/share/icons/Adwaita/scalable/status/image-missing.svg /tmp/glycin-svg.pixdata
echo "gtk-rcS: pixdata-svg=$?"
/bin/gtk-window < /dev/null > /tmp/gtk.out 2>&1 &
echo "gtk-rcS: gtk-pid=$!"
sleep 8
/bin/xlist
echo "gtk-rcS: gtk-output:"
cat /tmp/gtk.out
echo "gtk-rcS: ready"
while true; do
    sleep 10
done
