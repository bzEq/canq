#include <stdio.h>
#include <unistd.h>

typedef struct _XDisplay Display;
typedef unsigned long Window;

extern Display *XOpenDisplay(const char *);
extern int XDefaultScreen(Display *);
extern Window XRootWindow(Display *, int);
extern Window XCreateSimpleWindow(Display *, Window, int, int,
                                  unsigned int, unsigned int, unsigned int,
                                  unsigned long, unsigned long);
extern int XSelectInput(Display *, Window, long);
extern int XMapWindow(Display *, Window);
extern int XSetInputFocus(Display *, Window, int, unsigned long);
extern int XRaiseWindow(Display *, Window);
extern int XStoreName(Display *, Window, const char *);
extern int XFlush(Display *);
extern int XNextEvent(Display *, void *);
extern int XDestroyWindow(Display *, Window);

int main(void) {
    Display *dpy = XOpenDisplay(0);
    if (!dpy) {
        puts("xkey-no-display");
        return 1;
    }
    Window root = XRootWindow(dpy, XDefaultScreen(dpy));
    Window win = XCreateSimpleWindow(dpy, root, 0, 0, 200, 120, 0, 0, 0);
    XStoreName(dpy, win, "xkey");
    XSelectInput(dpy, win, (1L << 0) | (1L << 1));
    XMapWindow(dpy, win);
    XRaiseWindow(dpy, win);
    XFlush(dpy);
    sleep(1);
    XSetInputFocus(dpy, win, 2 /* RevertToParent */, 0 /* CurrentTime */);
    XFlush(dpy);
    puts("xkey-ready");
    fflush(stdout);
    for (;;) {
        unsigned long event[32];
        XNextEvent(dpy, event);
        int type = (int)event[0];
        if (type == 2) {
            puts("xkey-press");
            fflush(stdout);
            return 0;
        }
        if (type == 3) {
            puts("xkey-release");
            fflush(stdout);
        }
    }
}
