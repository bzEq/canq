/* Minimal GTK3 window used by the desktop smoke test.  Declaring the small
 * ABI surface by hand keeps the initramfs build independent of GTK headers. */
typedef struct _GtkWidget GtkWidget;
typedef struct _GtkWindow GtkWindow;

extern void gtk_init(int *argc, char ***argv);
extern GtkWidget *gtk_window_new(int type);
extern void gtk_window_set_title(GtkWindow *window, const char *title);
extern void gtk_window_set_default_size(GtkWindow *window, int width, int height);
extern GtkWidget *gtk_label_new(const char *text);
extern void gtk_container_add(GtkWidget *container, GtkWidget *widget);
extern void gtk_widget_show_all(GtkWidget *widget);
extern void gtk_main(void);

#define GTK_WINDOW_TOPLEVEL 0

int main(int argc, char **argv) {
    gtk_init(&argc, &argv);
    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title((GtkWindow *)window, "Canq GTK3");
    gtk_window_set_default_size((GtkWindow *)window, 640, 480);
    GtkWidget *label = gtk_label_new("Canq GTK3");
    gtk_container_add(window, label);
    gtk_widget_show_all(window);
    gtk_main();
    return 0;
}
