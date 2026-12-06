/* Focus a top-level window by title, including clients reparented by a WM. */
#include <stdio.h>
#include <string.h>

typedef struct _XDisplay Display;
typedef unsigned long Window;
typedef unsigned long Atom;

typedef struct {
    int type;
    unsigned long serial;
    int send_event;
    Display *display;
    Window window;
    Atom message_type;
    int format;
    union {
        char b[20];
        short s[10];
        long l[5];
    } data;
} XClientMessageEvent;

typedef union {
    int type;
    XClientMessageEvent xclient;
    long pad[24];
} XEvent;

extern Display *XOpenDisplay(const char *);
extern int XDefaultScreen(Display *);
extern Window XRootWindow(Display *, int);
extern int XQueryTree(Display *, Window, Window *, Window *, Window **,
                      unsigned int *);
extern int XFetchName(Display *, Window, char **);
extern int XFree(void *);
extern int XTranslateCoordinates(Display *, Window, Window, int, int, int *,
                                 int *, Window *);
extern int XGetGeometry(Display *, Window, Window *, int *, int *,
                        unsigned int *, unsigned int *, unsigned int *,
                        unsigned int *);
extern int XSetInputFocus(Display *, Window, int, unsigned long);
extern int XRaiseWindow(Display *, Window);
extern Atom XInternAtom(Display *, const char *, int);
extern int XSendEvent(Display *, Window, int, long, XEvent *);
extern int XFlush(Display *);
extern int XCloseDisplay(Display *);

static Window find_named(Display *dpy, Window win, const char *want, int depth) {
    if (depth > 8) {
        return 0;
    }
    char *name = 0;
    if (XFetchName(dpy, win, &name) && name) {
        int match = strstr(name, want) != 0;
        XFree(name);
        if (match) {
            return win;
        }
    }
    Window root_ret, parent_ret, *children = 0;
    unsigned int count = 0;
    if (!XQueryTree(dpy, win, &root_ret, &parent_ret, &children, &count)) {
        return 0;
    }
    Window found = 0;
    for (unsigned int i = 0; i < count && !found; i++) {
        found = find_named(dpy, children[i], want, depth + 1);
    }
    if (children) {
        XFree(children);
    }
    return found;
}

int main(int argc, char **argv) {
    const char *want = argc > 1 ? argv[1] : "xterm";
    Display *dpy = XOpenDisplay(0);
    if (!dpy) {
        puts("xfocus-no-display");
        return 1;
    }
    Window root = XRootWindow(dpy, XDefaultScreen(dpy));
    printf("xfocus-root:0x%lx\n", root);
    Window found = find_named(dpy, root, want, 0);
    if (!found) {
        printf("xfocus-missing:%s\n", want);
        XCloseDisplay(dpy);
        return 3;
    }

    Window root_ret, parent = 0, *children = 0;
    unsigned int count = 0;
    if (XQueryTree(dpy, found, &root_ret, &parent, &children, &count)) {
        if (children) {
            XFree(children);
        }
        printf("xfocus-parent:0x%lx\n", parent);
        if (parent != root) {
            puts("xfocus-decorated");
        }
    }

    int gx = 0, gy = 0;
    unsigned int gw = 0, gh = 0, gb = 0, gd = 0;
    int rx = 0, ry = 0;
    Window gc = 0;
    if (XGetGeometry(dpy, found, &root_ret, &gx, &gy, &gw, &gh, &gb, &gd)
        && XTranslateCoordinates(dpy, found, root, 0, 0, &rx, &ry, &gc)) {
        printf("xfocus-geom:%d,%d,%d,%d\n", rx, ry, (int)gw, (int)gh);
    }

    XEvent event;
    memset(&event, 0, sizeof(event));
    event.xclient.type = 33; /* ClientMessage */
    event.xclient.send_event = 1;
    event.xclient.display = dpy;
    event.xclient.window = found;
    event.xclient.message_type = XInternAtom(dpy, "_NET_ACTIVE_WINDOW", 0);
    event.xclient.format = 32;
    event.xclient.data.l[0] = 2; /* source indication: pager */
    XSendEvent(dpy, root, 0, (1L << 20) | (1L << 19), &event);

    XSetInputFocus(dpy, found, 2 /* RevertToParent */, 0 /* CurrentTime */);
    XRaiseWindow(dpy, found);
    XFlush(dpy);
    printf("xfocus-ok:0x%lx\n", found);
    XCloseDisplay(dpy);
    return 0;
}
