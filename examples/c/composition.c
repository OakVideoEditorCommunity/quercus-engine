// Render a 1080p composition without a decoder or display server.
#include "quercus_engine.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(void) {
    static const char document[] =
        "{\"version\":1,\"root\":{\"size\":[1920,1080],\"duration\":[2,1],\"layers\":["
        "{\"id\":1,\"source\":{\"solid\":{\"size\":[1920,1080],\"rgba\":[0,0,255,255]}}},"
        "{\"id\":2,\"source\":{\"solid\":{\"size\":[10,10],\"rgba\":[255,0,0,255]}},"
        "\"curves\":{\"x\":[{\"time\":[0,1],\"value\":0},{\"time\":[1,1],\"value\":960}]}}]}}";
    const void *scene = quercus_composition_load((const uint8_t *)document, sizeof document - 1);
    if (!scene) return 1;
    const size_t size = quercus_composition_copy(scene, 2, 1, 2, NULL, 0, NULL, 0);
    uint8_t *rgba = (uint8_t *)malloc(size);
    int ok = size == 1920 * 1080 * 4 && rgba;
    if (ok) {
        rgba[0] = 42;
        ok = quercus_composition_copy(scene, 2, 1, 2, NULL, 0, rgba, size - 1) == size
             && rgba[0] == 42
             && quercus_composition_copy(scene, 2, 1, 2, NULL, 0, rgba, size) == size;
    }
    const uint8_t blue[] = {0, 0, 255, 255}, red[] = {255, 0, 0, 255};
    for (size_t y = 0; ok && y < 1080; ++y) {
        for (size_t x = 0; ok && x < 1920; ++x) {
            const uint8_t *expected = y < 10 && x >= 480 && x < 490 ? red : blue;
            ok = memcmp(rgba + 4 * (1920 * y + x), expected, 4) == 0;
        }
    }
    free(rgba);
    quercus_composition_release(scene);
    puts(ok ? "1080p composition passed" : "Unexpected frame");
    return ok ? 0 : 1;
}
