#include "speech.h"

int main() {
    if (quercus_speech_open(nullptr, 1) || quercus_speech_open("", 0)) return 1;
    if (quercus_speech_open("missing-voice-model.bin", 0)) return 2;
    if (quercus_speech_run(nullptr, nullptr, 0, "auto", nullptr, nullptr) != -1) return 3;
    if (quercus_speech_segment(nullptr, -1, nullptr, nullptr)) return 4;
    quercus_speech_close(nullptr);
}
