// Decodes a list of temporal units with dav1d, as heifer-av1-dec is called in main.rs.
#include <dav1d/dav1d.h>
#include <errno.h>
#include <string.h>
#include <sys/resource.h>

static void keep(const uint8_t *b, void *c) { (void)b; (void)c; }
static void quiet(void *c, const char *f, va_list a) { (void)c; (void)f; (void)a; }

static uint64_t fnv(uint64_t h, const uint8_t *p, size_t n) {
    for (size_t i = 0; i < n; i++) { h ^= p[i]; h *= 0x100000001b3ull; }
    return h;
}

static void take(Dav1dPicture *p, uint64_t *h) {
    if (h) {
        int layout = p->p.layout, bytes = p->p.bpc > 8 ? 2 : 1;
        for (int k = 0; k < (layout == DAV1D_PIXEL_LAYOUT_I400 ? 1 : 3); k++) {
            int sx = k && layout != DAV1D_PIXEL_LAYOUT_I444, sy = k && layout == DAV1D_PIXEL_LAYOUT_I420;
            int w = (p->p.w + sx) >> sx, rows = (p->p.h + sy) >> sy;
            for (int y = 0; y < rows; y++)
                *h = fnv(*h, (uint8_t *)p->data[k] + y * p->stride[k ? 1 : 0], (size_t)w * bytes);
        }
    }
    dav1d_picture_unref(p);
}

// Opens dav1d, decodes everything and closes it. Returns the number of pictures, or less than 0.
int dv_run(int threads, int delay, const uint8_t **tu, const size_t *size, int n, uint64_t *h) {
    Dav1dSettings s;
    Dav1dContext *c = 0;
    Dav1dPicture p;
    int r, pictures = 0;
    dav1d_default_settings(&s);
    s.n_threads = threads;
    s.max_frame_delay = delay;
    s.logger.callback = quiet;
    if ((r = dav1d_open(&c, &s))) return r;
    for (int i = 0; i < n; i++) {
        Dav1dData d;
        if ((r = dav1d_data_wrap(&d, tu[i], size[i], keep, 0))) return r;
        do {
            r = dav1d_send_data(c, &d);
            if (r < 0 && r != DAV1D_ERR(EAGAIN)) return r;
            memset(&p, 0, sizeof p);
            r = dav1d_get_picture(c, &p);
            if (r == 0) { pictures++; take(&p, h); } else if (r != DAV1D_ERR(EAGAIN)) return r;
        } while (d.sz);
    }
    for (;;) {
        memset(&p, 0, sizeof p);
        r = dav1d_get_picture(c, &p);
        if (r) break;
        pictures++;
        take(&p, h);
    }
    dav1d_close(&c);
    return pictures;
}

// Processor time of the process, in milliseconds.
double cpu_ms(void) {
    struct rusage u;
    getrusage(RUSAGE_SELF, &u);
    return (u.ru_utime.tv_sec + u.ru_stime.tv_sec) * 1e3 + (u.ru_utime.tv_usec + u.ru_stime.tv_usec) / 1e3;
}
