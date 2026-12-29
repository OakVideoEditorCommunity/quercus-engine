# Quercus speech recognition

Optional C ABI for local inference. The separate library keeps the video engine
usable without Whisper and hides version-specific Whisper structs from callers.
Build against matching whisper.cpp and GGML headers and shared libraries
(tested with whisper.cpp 1.9.5 and GGML 1.3.0). For Arch Linux with split GGML
plugins use the following commands. Omit QUERCUS_GGML_BACKENDS for built-in
backends. Only point this option at a trusted system directory.

```sh
cmake -S crates/quercus-speech -B "$BUILD/speech" -DCMAKE_BUILD_TYPE=Release \
    -DQUERCUS_GGML_BACKENDS=/usr/lib/ggml
cmake --build "$BUILD/speech"
ctest --test-dir "$BUILD/speech" --output-on-failure
cmake --install "$BUILD/speech" --prefix "$BUILD/sdk"
```

Create a model from a trusted local GGML file once per batch. Pass mono float
samples at 16 kHz to quercus_speech_run. Read all segments before the next
call. Add the block start time to segment times. Cancellation is cooperative
during inference. Do not destroy a context while a call is in progress.
See speech.h for lifetime and error handling. The library does not download
models, open media, transmit audio or create cache files.
