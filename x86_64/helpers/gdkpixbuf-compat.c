/* Compatibility shims for the two gdk-pixbuf helpers that Alpine's
 * gdk-pixbuf build omits (it is configured without cairo/X11 support).
 * GTK 3 and XFCE reference both symbols, and musl resolves every relocation
 * at load time, so a missing definition aborts the process.
 *
 * This file is linked into the globally preloaded libwnck-shim.so, which is
 * also loaded by processes that do not link cairo.  The cairo entry points
 * are therefore resolved on demand instead of becoming link dependencies. */
#include <dlfcn.h>
#include <stddef.h>

typedef struct _GdkPixbuf GdkPixbuf;
typedef struct _cairo_surface cairo_surface_t;

#define GDK_COLORSPACE_RGB 0
#define CAIRO_FORMAT_ARGB32 0
#define CAIRO_FORMAT_RGB24 1

extern GdkPixbuf *gdk_pixbuf_new(int colorspace, int has_alpha,
                                 int bits_per_sample, int width, int height);
extern unsigned char *gdk_pixbuf_get_pixels(const GdkPixbuf *pixbuf);
extern int gdk_pixbuf_get_rowstride(const GdkPixbuf *pixbuf);

typedef int (*surface_int_fn)(cairo_surface_t *surface);
typedef unsigned char *(*surface_data_fn)(cairo_surface_t *surface);
typedef void (*surface_flush_fn)(cairo_surface_t *surface);
typedef cairo_surface_t *(*surface_map_fn)(cairo_surface_t *surface,
                                           const void *extents);
typedef void (*surface_unmap_fn)(cairo_surface_t *surface,
                                 cairo_surface_t *image);

static surface_int_fn cairo_get_format;
static surface_int_fn cairo_get_width;
static surface_int_fn cairo_get_height;
static surface_int_fn cairo_get_stride;
static surface_data_fn cairo_get_data;
static surface_flush_fn cairo_flush;
static surface_map_fn cairo_map_to_image;
static surface_unmap_fn cairo_unmap_image;

static void resolve_cairo(void) {
    static int resolved;
    if (resolved) {
        return;
    }
    resolved = 1;
    cairo_get_format =
        (surface_int_fn)dlsym(RTLD_DEFAULT, "cairo_image_surface_get_format");
    cairo_get_width =
        (surface_int_fn)dlsym(RTLD_DEFAULT, "cairo_image_surface_get_width");
    cairo_get_height =
        (surface_int_fn)dlsym(RTLD_DEFAULT, "cairo_image_surface_get_height");
    cairo_get_stride =
        (surface_int_fn)dlsym(RTLD_DEFAULT, "cairo_image_surface_get_stride");
    cairo_get_data =
        (surface_data_fn)dlsym(RTLD_DEFAULT, "cairo_image_surface_get_data");
    cairo_flush =
        (surface_flush_fn)dlsym(RTLD_DEFAULT, "cairo_surface_flush");
    cairo_map_to_image =
        (surface_map_fn)dlsym(RTLD_DEFAULT, "cairo_surface_map_to_image");
    cairo_unmap_image =
        (surface_unmap_fn)dlsym(RTLD_DEFAULT, "cairo_surface_unmap_image");
}

GdkPixbuf *gdk_pixbuf_get_from_surface(cairo_surface_t *surface, int src_x,
                                       int src_y, int width, int height) {
    resolve_cairo();
    if (surface == NULL || cairo_get_format == NULL || cairo_get_width == NULL ||
        cairo_get_height == NULL || cairo_get_stride == NULL ||
        cairo_get_data == NULL || cairo_flush == NULL ||
        cairo_map_to_image == NULL || cairo_unmap_image == NULL) {
        return NULL;
    }
    if (width <= 0 || height <= 0) {
        return NULL;
    }
    /* The caller may pass a window or pixmap surface; map it to an image so
     * the pixels can be copied without depending on the surface backend. */
    cairo_surface_t *image = cairo_map_to_image(surface, NULL);
    if (image == NULL) {
        return NULL;
    }
    GdkPixbuf *pixbuf = NULL;
    int format = cairo_get_format(image);
    int surface_width = cairo_get_width(image);
    int surface_height = cairo_get_height(image);
    if ((format == CAIRO_FORMAT_ARGB32 || format == CAIRO_FORMAT_RGB24) &&
        src_x >= 0 && src_y >= 0 && src_x + width <= surface_width &&
        src_y + height <= surface_height) {
        pixbuf = gdk_pixbuf_new(GDK_COLORSPACE_RGB, 1, 8, width, height);
        if (pixbuf != NULL) {
            cairo_flush(image);
            const unsigned char *src = cairo_get_data(image);
            unsigned char *dst = gdk_pixbuf_get_pixels(pixbuf);
            int src_stride = cairo_get_stride(image);
            int dst_stride = gdk_pixbuf_get_rowstride(pixbuf);
            if (src == NULL) {
                /* Leave the pixbuf allocated but empty. */
                dst = NULL;
            }
            if (dst != NULL) {
                for (int y = 0; y < height; y++) {
                    const unsigned char *from =
                        src + (src_y + y) * src_stride + src_x * 4;
                    unsigned char *to = dst + y * dst_stride;
                    for (int x = 0; x < width; x++) {
                        /* Cairo stores native-endian ARGB32 (little-endian
                         * B,G,R,A); GdkPixbuf expects R,G,B,A. */
                        to[0] = from[2];
                        to[1] = from[1];
                        to[2] = from[0];
                        to[3] = format == CAIRO_FORMAT_ARGB32 ? from[3] : 0xff;
                        from += 4;
                        to += 4;
                    }
                }
            }
        }
    }
    cairo_unmap_image(surface, image);
    return pixbuf;
}

GdkPixbuf *gdk_pixbuf_get_from_window(void *window, int src_x, int src_y,
                                      int width, int height) {
    (void)window;
    (void)src_x;
    (void)src_y;
    (void)width;
    (void)height;
    return NULL;
}
