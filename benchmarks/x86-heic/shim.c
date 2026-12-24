#include <libavcodec/avcodec.h>
#include <libavutil/pixdesc.h>
#include <libheif/heif.h>
#include <stdint.h>
#include <stdio.h>

/* The main picture to RGBA8 with libheif. Returns its width, or -1. */
int lh_dec(const uint8_t *data, size_t len, int threads) {
    int width = -1;
    struct heif_context *c = heif_context_alloc();
    struct heif_image_handle *handle = 0;
    struct heif_image *image = 0;
    heif_context_set_max_decoding_threads(c, threads == 1 ? 0 : threads);
    if (!heif_context_read_from_memory_without_copy(c, data, len, 0).code
        && !heif_context_get_primary_image_handle(c, &handle).code
        && !heif_decode_image(handle, &image, heif_colorspace_RGB, heif_chroma_interleaved_RGBA, 0).code)
        width = heif_image_get_width(image, heif_channel_interleaved);
    if (image) heif_image_release(image);
    if (handle) heif_image_handle_release(handle);
    heif_context_free(c);
    return width;
}

/* One HEVC picture, padded by the caller, to planes with FFmpeg. sum: FNV of its luma samples. */
int av_dec(const uint8_t *data, int len, int threads, uint64_t *sum) {
    int width = -1;
    AVCodecContext *c = avcodec_alloc_context3(avcodec_find_decoder_by_name("hevc"));
    AVPacket *packet = av_packet_alloc();
    AVFrame *f = av_frame_alloc();
    av_log_set_level(AV_LOG_QUIET);
    c->thread_count = threads;
    c->thread_type = FF_THREAD_SLICE;
    if (avcodec_open2(c, c->codec, 0) < 0) goto end;
    packet->data = (uint8_t *)data;
    packet->size = len;
    if (avcodec_send_packet(c, packet) < 0) goto end;
    avcodec_send_packet(c, 0);
    if (avcodec_receive_frame(c, f) < 0) goto end;
    width = f->width;
    if (sum) {
        uint64_t h = 0xcbf29ce484222325ull;
        int wide = av_pix_fmt_desc_get(f->format)->comp[0].depth > 8;
        for (int y = 0; y < f->height; y++) {
            const uint8_t *row = f->data[0] + y * (long)f->linesize[0];
            for (int x = 0; x < f->width; x++) {
                unsigned v = wide ? ((const uint16_t *)row)[x] : row[x];
                h = (h ^ v) * 0x100000001b3ull;
            }
        }
        *sum = h;
    }
end:
    av_frame_free(&f);
    av_packet_free(&packet);
    avcodec_free_context(&c);
    return width;
}

void versions(void) {
    printf("libheif %s, libavcodec %s\n", heif_get_version(), av_version_info());
}
