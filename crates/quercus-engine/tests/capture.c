// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise invalid arguments without opening an input device.
#include "quercus_engine.h"
#include <assert.h>
int main(void) {
    int32_t rate = 0;
    const uint8_t invalid[] = {0xff};
    assert(!quercus_capture_open(NULL, 0, NULL));
    assert(!quercus_capture_open(NULL, 1, &rate));
    assert(!quercus_capture_open(invalid, sizeof invalid, &rate));
    assert(!quercus_capture_open(invalid, SIZE_MAX, &rate));
    assert(rate == 0);
    float sample = 0;
    assert(quercus_capture_read(NULL, &sample, 1) == -1);
    quercus_capture_stop(NULL);
    quercus_capture_release(NULL);
    return 0;
}
