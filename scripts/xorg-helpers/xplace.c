/* Move and resize a mapped top-level window with a plain ConfigureRequest.
 * The window is found by a title substring and must already be reparented by
 * the WM, so group-leader windows with the application name are not mistaken
 * for the real client. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct _XDisplay Display;
typedef unsigned long Window;

extern Display *XOpenDisplay(const char *);
extern int XDefaultScreen(Display *);
extern Window XRootWindow(Display *, int);
extern int XQueryTree(Display *, Window, Window *, Window *, Window **,
                      unsigned int *);
extern int XFetchName(Display *, Window, char **);
extern int XFree(void *);
extern int XMoveResizeWindow(Display *, Window, int, int, unsigned int,
                             unsigned int);
extern int XSync(Display *, int);
extern int XCloseDisplay(Display *);

static Window find_named(Display *dpy, Window win, Window root, const char *want,
                         int depth) {
    if (depth > 8) {
        return 0;
    }
    char *name = 0;
    if (XFetchName(dpy, win, &name) && name) {
        int match = strstr(name, want) != 0;
        XFree(name);
        if (match) {
            Window root_ret, parent = 0, *children = 0;
            unsigned int count = 0;
            if (XQueryTree(dpy, win, &root_ret, &parent, &children, &count)) {
                if (children) {
                    XFree(children);
                }
                if (parent != root) {
                    return win;
                }
            }
        }
    }
    Window root_ret, parent_ret, *children = 0;
    unsigned int count = 0;
    if (!XQueryTree(dpy, win, &root_ret, &parent_ret, &children, &count)) {
        return 0;
    }
    Window found = 0;
    for (unsigned int i = 0; i < count && !found; i++) {
        found = find_named(dpy, children[i], root, want, depth + 1);
    }
    if (children) {
        XFree(children);
    }
    return found;
}

int main(int argc, char **argv) {
    if (argc < 6) {
        printf("usage: xplace <title> <x> <y> <w> <h>\n");
        return 2;
    }
    const char *want = argv[1];
    int x = atoi(argv[2]);
    int y = atoi(argv[3]);
    int w = atoi(argv[4]);
    int h = atoi(argv[5]);
    if (w <= 0 || h <= 0) {
        puts("xplace-bad-geometry");
        return 2;
    }
    Display *dpy = XOpenDisplay(0);
    if (!dpy) {
        puts("xplace-no-display");
        return 1;
    }
    Window root = XRootWindow(dpy, XDefaultScreen(dpy));
    Window found = find_named(dpy, root, root, want, 0);
    if (!found) {
        printf("xplace-missing:%s\n", want);
        XCloseDisplay(dpy);
        return 3;
    }

    /* Use the ICCCM ConfigureRequest path: XMoveResizeWindow on a
     * reparented client is redirected to the WM, which keeps its own
     * geometry bookkeeping consistent.  The EWMH _NET_MOVERESIZE_WINDOW
     * request is equivalent but xfwm4 stops managing new windows after it
     * on this X server, so prefer the plain configure request. */
    XMoveResizeWindow(dpy, found, x, y, (unsigned int) w, (unsigned int) h);
    XSync(dpy, 0);
    printf("xplace-ok:0x%lx:%d,%d:%dx%d\n", found, x, y, w, h);
    XCloseDisplay(dpy);
    return 0;
}
