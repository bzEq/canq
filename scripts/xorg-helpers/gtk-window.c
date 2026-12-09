/* Minimal GTK3 window used by the desktop smoke test.  Declaring the small
 * ABI surface by hand keeps the initramfs build independent of GTK headers. */
#include <stdio.h>

typedef struct _GtkWidget GtkWidget;
typedef struct _GtkWindow GtkWindow;
typedef struct _GError GError;
struct _GError {
    unsigned int domain;
    int code;
    char *message;
};

extern void gtk_init(int *argc, char ***argv);
extern GtkWidget *gtk_window_new(int type);
extern void gtk_window_set_title(GtkWindow *window, const char *title);
extern void gtk_window_set_default_size(GtkWindow *window, int width, int height);
extern GtkWidget *gtk_label_new(const char *text);
extern void gtk_container_add(GtkWidget *container, GtkWidget *widget);
extern void gtk_widget_show_all(GtkWidget *widget);
extern void gtk_main(void);
extern unsigned long g_signal_connect_data(void *instance, const char *signal,
                                           void *handler, void *data,
                                           void *destroy, int flags);

struct KeyEvent {
    int type;
    int pad;
    void *window;
    signed char send_event;
    char pad2[3];
    unsigned int time;
    unsigned int state;
    unsigned int keyval;
    unsigned int length;
    char *string;
    unsigned short hardware_keycode;
    unsigned char group;
    unsigned char is_modifier;
};

static int on_key(void *widget, void *event, void *data) {
    (void)widget;
    (void)data;
    struct KeyEvent *key = (struct KeyEvent *)event;
    printf("gtk-window: keyval=%u state=%u\n", key->keyval, key->state);
    fflush(stdout);
    return 0;
}
extern int gtk_window_set_icon_from_file(GtkWindow *window, const char *filename,
                                         GError **error);
extern void g_error_free(GError *error);

#define GTK_WINDOW_TOPLEVEL 0

int main(int argc, char **argv) {
    gtk_init(&argc, &argv);
    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title((GtkWindow *)window, "Canq GTK3");
    gtk_window_set_default_size((GtkWindow *)window, 640, 480);
    GtkWidget *label = gtk_label_new("Canq GTK3");
    gtk_container_add(window, label);
    gtk_widget_show_all(window);
    g_signal_connect_data(window, "key-press-event", (void *)on_key, 0, 0, 0);
    GError *error = 0;
    if (gtk_window_set_icon_from_file(
            (GtkWindow *)window,
            "/usr/share/icons/hicolor/48x48/apps/gtk3-demo.png", &error)) {
        printf("gtk-window: icon-ok\n");
    } else {
        printf("gtk-window: icon-fail: %s\n",
               error ? error->message : "unknown error");
        if (error) {
            g_error_free(error);
        }
    }
    fflush(stdout);
    gtk_main();
    return 0;
}
