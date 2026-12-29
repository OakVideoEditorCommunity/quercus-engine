#pragma once
#include <stdint.h>

#ifdef _WIN32
#ifdef quercus_speech_EXPORTS
#define QS_API __declspec(dllexport)
#else
#define QS_API __declspec(dllimport)
#endif
#else
#define QS_API __attribute__((visibility("default")))
#endif
#ifdef __cplusplus
extern "C" {
#endif
// One owner per model. Run, read segments and release serially on a worker.
// Model path, language code ("auto" or ISO 639-1) and text are UTF-8.
typedef struct qs_model qs_model;
QS_API qs_model *quercus_speech_open(const char *path, int gpu);
QS_API void quercus_speech_close(qs_model *model);
// Mono 16 kHz PCM. The optional cancellation callback must be thread safe.
// Returns the segment count, -1 on invalid input, -2 on failure or cancellation.
typedef int (*qs_cancel)(void *);
QS_API int quercus_speech_run(qs_model *model, const float *samples, int count,
                               const char *language, qs_cancel cancel, void *user);
// Relative milliseconds. Borrowed text expires on next run or close.
QS_API const char *quercus_speech_segment(qs_model *model, int index, int64_t *start, int64_t *end);
#ifdef __cplusplus
}
#endif
