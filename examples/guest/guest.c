/* Test guest: animates a gradient through tutorial_present, then returns. */
#include <stdint.h>

#define WIDTH 320
#define HEIGHT 180
#define FRAMES 120

extern void tutorial_present(const uint8_t *rgba, uint32_t width, uint32_t height);

static uint8_t pixels[WIDTH * HEIGHT * 4];

void _start(void)
{
    for (uint32_t frame = 0; frame < FRAMES; frame++) {
        uint8_t *p = pixels;
        for (uint32_t y = 0; y < HEIGHT; y++) {
            for (uint32_t x = 0; x < WIDTH; x++) {
                p[0] = (uint8_t)(x + frame * 2);
                p[1] = (uint8_t)y;
                p[2] = 128;
                p[3] = 255;
                p += 4;
            }
        }
        tutorial_present(pixels, WIDTH, HEIGHT);
    }
}