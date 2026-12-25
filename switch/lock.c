#include <stdbool.h>
#include <stddef.h>
#include <stdio.h>
#include <setjmp.h>
#include <jpeglib.h>

struct DecodeError {
    struct jpeg_error_mgr error;
    jmp_buf jump;
};

static void fail(j_common_ptr c) {
    longjmp(((struct DecodeError *)c->err)->jump, 1);
}

// Match the Home ring, roof, doorway and the A prompt in both Start and Continue.
static bool matches(unsigned char p[90][160]) {
    int bg = p[41][70];
    if (bg < 30 || bg > 65) return false;
    for (int y = 20; y < 85; y += 3)
        for (int x = 56; x <= 152; x += 4)
            if ((x < 80 || x > 124) && (p[y][x] < bg-8 || p[y][x] > bg+8)) return false;
    return p[41][92] > 170 && p[41][112] > 170 && p[41][102] > 200 &&
           p[44][99] > 190 && p[44][105] > 190 && p[44][102] < 70 &&
           p[46][102] > 190 && p[37][102] < 100 && p[49][102] < 70 &&
           ((p[78][91] > 180 && p[82][91] > 180 && p[80][91] < 180) ||
            (p[78][96] > 180 && p[82][96] > 180 && p[80][96] < 180));
}

bool lock_screen(const unsigned char *data, size_t size) {
    static unsigned char pixels[90][160];
    static struct jpeg_decompress_struct c;
    struct DecodeError err;
    c.err = jpeg_std_error(&err.error);
    err.error.error_exit = fail;
    if (setjmp(err.jump)) {
        jpeg_destroy_decompress(&c);
        return false;
    }
    jpeg_create_decompress(&c);
    jpeg_mem_src(&c, data, size);
    jpeg_read_header(&c, TRUE);
    c.scale_num = 1;
    c.scale_denom = 8;
    c.out_color_space = JCS_GRAYSCALE;
    bool ok = c.image_width == 1280 && c.image_height == 720 && !c.progressive_mode &&
              jpeg_start_decompress(&c) && c.output_width == 160 && c.output_height == 90;
    while (ok && c.output_scanline < 90) {
        JSAMPROW row = pixels[c.output_scanline];
        ok = jpeg_read_scanlines(&c, &row, 1) == 1;
    }
    ok = ok && jpeg_finish_decompress(&c) && !err.error.num_warnings && matches(pixels);
    jpeg_destroy_decompress(&c);
    return ok;
}
