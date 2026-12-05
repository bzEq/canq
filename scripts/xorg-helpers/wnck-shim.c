/* Compatibility shim for libwnck's fallback window icon.
 *
 * gdk-pixbuf 2.44 sends resource-backed images through glycin.  In a GTK
 * session that path can fail, and libwnck asserts that its 16x16 default
 * icon loaded.  Retry the image as a file-backed icon, then as a generated
 * 16x16 pixbuf, so the fallback can never return NULL. */
#include <dlfcn.h>
#include <string.h>

typedef struct _GdkPixbuf GdkPixbuf;
typedef struct _GError GError;
struct _GError {
    unsigned int domain;
    int code;
    char *message;
};

extern GdkPixbuf *gdk_pixbuf_new_from_file(const char *filename, GError **error);
extern void g_error_free(GError *error);

extern GdkPixbuf *gdk_pixbuf_new(int colorspace, int has_alpha, int bits_per_sample,
                                 int width, int height);
extern void gdk_pixbuf_fill(GdkPixbuf *pixbuf, unsigned int pixel);

typedef GdkPixbuf *(*resource_fn)(const char *path, GError **error);

GdkPixbuf *gdk_pixbuf_new_from_resource(const char *path, GError **error) {
    static resource_fn real;

    if (real == 0) {
        real = (resource_fn)dlsym(RTLD_NEXT, "gdk_pixbuf_new_from_resource");
    }
    if (real != 0) {
        GdkPixbuf *pixbuf = real(path, error);
        if (pixbuf != 0) {
            return pixbuf;
        }
    }
    if (path == 0 || strstr(path, "/org/gnome/libwnck/") == 0) {
        return 0;
    }
    if (error != 0 && *error != 0) {
        g_error_free(*error);
        *error = 0;
    }
    GdkPixbuf *fallback = gdk_pixbuf_new_from_file("/usr/share/canq-icon.png", error);
    if (fallback != 0) {
        return fallback;
    }
    if (error != 0 && *error != 0) {
        g_error_free(*error);
        *error = 0;
    }
    /* Never return NULL: libwnck asserts that its fallback icon loaded. */
    fallback = gdk_pixbuf_new(0, 1, 8, 16, 16);
    if (fallback != 0) {
        gdk_pixbuf_fill(fallback, 0x336699ff);
    }
    return fallback;
}
