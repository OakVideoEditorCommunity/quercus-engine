#include "speech.h"
#include <whisper.h>
#include <ggml-backend.h>
#include <mutex>
#include <algorithm>
#include <thread>
#include <memory>
#include <cstring>

struct qs_model {
    whisper_context *ctx = nullptr;
    int segments = 0;
    ~qs_model() { if (ctx) whisper_free(ctx); }
};

qs_model *quercus_speech_open(const char *path, int gpu) try {
    if (!path || !*path) return nullptr;
    // Distro GGML builds split CPU and accelerator backends into plugins.
    // Do not search the current working directory for shared objects.
    static std::once_flag init;
    std::call_once(init, [] {
#ifdef QUERCUS_GGML_BACKENDS
        ggml_backend_load_all_from_path(QUERCUS_GGML_BACKENDS);
#endif
        whisper_log_set([](ggml_log_level, const char *, void *) {}, nullptr);
    });
    if (!ggml_backend_dev_by_type(GGML_BACKEND_DEVICE_TYPE_CPU)) return nullptr;
    auto model = std::make_unique<qs_model>();
    auto options = whisper_context_default_params();
    options.use_gpu = gpu != 0;
    model->ctx = whisper_init_from_file_with_params(path, options);
    return model->ctx ? model.release() : nullptr;
} catch (...) { return nullptr; }

void quercus_speech_close(qs_model *model) { delete model; }

int quercus_speech_run(qs_model *model, const float *samples, int count, const char *language,
                       qs_cancel cancel, void *user) try {
    if (!model) return -1;
    model->segments = 0;
    if (!samples || count <= 0 || count > 16000 * 600 || !language ||
        (std::strcmp(language, "auto") && whisper_lang_id(language) < 0)) return -1;
    if (cancel && cancel(user)) return -2;
    auto p = whisper_full_default_params(WHISPER_SAMPLING_GREEDY);
    p.n_threads = std::clamp(std::thread::hardware_concurrency() / 2, 1u, 8u);
    p.print_progress = p.print_realtime = p.print_timestamps = p.print_special = false;
    p.no_context = true;
    p.language = language;
    struct Abort { qs_cancel cancel; void *user; } abort{cancel, user};
    p.abort_callback_user_data = &abort;
    p.abort_callback = [](void *ptr) {
        auto &a = *static_cast<Abort *>(ptr);
        return a.cancel && a.cancel(a.user) != 0;
    };
    if (whisper_full(model->ctx, p, samples, count) || (cancel && cancel(user))) return -2;
    return model->segments = whisper_full_n_segments(model->ctx);
} catch (...) { return -2; }

const char *quercus_speech_segment(qs_model *model, int index, int64_t *start, int64_t *end) {
    if (!model || !start || !end || index < 0 || index >= model->segments) return nullptr;
    *start = whisper_full_get_segment_t0(model->ctx, index) * 10;
    *end = whisper_full_get_segment_t1(model->ctx, index) * 10;
    return whisper_full_get_segment_text(model->ctx, index);
}
