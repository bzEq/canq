/* Print the EWMH root properties used by XFCE. */
#include <stdio.h>

typedef struct _XDisplay Display;
typedef unsigned long Window;
typedef unsigned long Atom;
typedef unsigned char Bool;
typedef struct {
    Atom atom;
    int format;
    unsigned long nitems;
    unsigned long bytes_after;
    unsigned char *value;
} Prop;

extern Display *XOpenDisplay(const char *);
extern int XDefaultScreen(Display *);
extern Window XRootWindow(Display *, int);
extern Atom XInternAtom(Display *, const char *, int);
extern int XGetWindowProperty(Display *, Window, Atom, long, long, int, Atom,
                              Atom *, int *, unsigned long *, unsigned long *,
                              unsigned char **);
extern int XFetchName(Display *, Window, char **);
extern int XFree(void *);

static void show(Display *dpy, Window root, const char *name) {
    Atom atom = XInternAtom(dpy, name, 1);
    Atom type = 0;
    int format = 0;
    unsigned long count = 0, after = 0;
    unsigned char *value = 0;
    if (!atom) {
        printf("%s: no-atom\n", name);
        return;
    }
    if (XGetWindowProperty(dpy, root, atom, 0, 4, 0, 0, &type, &format,
                           &count, &after, &value) != 0 ||
        !value) {
        printf("%s: missing\n", name);
        return;
    }
    if (type == 33 && count >= 1) { /* XA_WINDOW */
        printf("%s: window=0x%lx\n", name, *(unsigned long *)value);
    } else if (count >= 1) {
        printf("%s: format=%d value=%lu\n", name, format,
               *(unsigned long *)value);
    } else {
        printf("%s: empty\n", name);
    }
    XFree(value);
}

int main(void) {
    Display *dpy = XOpenDisplay(0);
    if (!dpy) {
        puts("xrootprop-no-display");
        return 1;
    }
    Window root = XRootWindow(dpy, XDefaultScreen(dpy));
    show(dpy, root, "_NET_SUPPORTING_WM_CHECK");
    show(dpy, root, "_NET_CURRENT_DESKTOP");
    show(dpy, root, "_NET_NUMBER_OF_DESKTOPS");
    show(dpy, root, "_NET_WORKAREA");
    return 0;
}
