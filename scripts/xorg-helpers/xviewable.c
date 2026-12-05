/* List top-level X11 windows with their map state.  XWindowAttributes is
 * declared as an opaque buffer; map_state is at byte 92 on LP64. */
#include <stdio.h>

typedef struct _XDisplay Display;
typedef unsigned long Window;

extern Display *XOpenDisplay(const char *);
extern int XDefaultScreen(Display *);
extern Window XRootWindow(Display *, int);
extern int XQueryTree(Display *, Window, Window *, Window *, Window **,
                      unsigned int *);
extern int XFetchName(Display *, Window, char **);
extern int XGetGeometry(Display *, Window, Window *, int *, int *,
                        unsigned int *, unsigned int *, unsigned int *,
                        unsigned int *);
extern int XGetWindowAttributes(Display *, Window, void *);
extern int XFree(void *);

int main(void) {
    Display *dpy = XOpenDisplay(0);
    if (!dpy) {
        puts("xviewable-no-display");
        return 1;
    }
    Window root = XRootWindow(dpy, XDefaultScreen(dpy));
    Window root_ret, parent_ret, *children = 0;
    unsigned int count = 0;
    if (!XQueryTree(dpy, root, &root_ret, &parent_ret, &children, &count)) {
        puts("xviewable-no-tree");
        return 2;
    }
    printf("xviewable-count:%u\n", count);
    for (unsigned int i = 0; i < count; i++) {
        unsigned char attrs[256];
        if (!XGetWindowAttributes(dpy, children[i], attrs)) {
            continue;
        }
        int state = *(int *)(attrs + 92);
        int x, y;
        unsigned int width, height, border, depth;
        if (!XGetGeometry(dpy, children[i], &root_ret, &x, &y, &width,
                          &height, &border, &depth)) {
            continue;
        }
        char *name = 0;
        XFetchName(dpy, children[i], &name);
        printf("xviewable-window:0x%lx:state=%d:%dx%d+%d+%d:%s\n",
               children[i], state, width, height, x, y, name ? name : "");
        if (name) {
            XFree(name);
        }
    }
    if (children) {
        XFree(children);
    }
    return 0;
}
