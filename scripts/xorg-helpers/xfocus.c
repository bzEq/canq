#include <stdio.h>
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
extern int XSetInputFocus(Display *, Window, int, unsigned long);
extern int XRaiseWindow(Display *, Window);
extern int XFlush(Display *);
extern int XCloseDisplay(Display *);

int main(int argc, char **argv) {
    const char *want = argc > 1 ? argv[1] : "xterm";
    Display *dpy = XOpenDisplay(0);
    if (!dpy) {
        puts("xfocus-no-display");
        return 1;
    }
    Window root = XRootWindow(dpy, XDefaultScreen(dpy));
    Window root_ret, parent_ret, *children = 0;
    unsigned int count = 0;
    if (!XQueryTree(dpy, root, &root_ret, &parent_ret, &children, &count)) {
        puts("xfocus-no-tree");
        return 2;
    }
    Window found = 0;
    for (unsigned int i = 0; i < count; i++) {
        char *name = 0;
        if (XFetchName(dpy, children[i], &name) && name) {
            if (strstr(name, want)) {
                found = children[i];
            }
            XFree(name);
        }
        if (found)
            break;
    }
    if (children)
        XFree(children);
    if (!found) {
        printf("xfocus-missing:%s\n", want);
        return 3;
    }
    XSetInputFocus(dpy, found, 2 /* RevertToParent */, 0 /* CurrentTime */);
    XRaiseWindow(dpy, found);
    XFlush(dpy);
    puts("xfocus-ok");
    XCloseDisplay(dpy);
    return 0;
}
