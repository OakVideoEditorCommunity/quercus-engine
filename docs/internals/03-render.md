# 03 · Video tasks, scheduling and OFX

[中文](../zh/internals/03-render.md) · [Contents](README.md) · [quercus-engine 2e629cdcd](https://github.com/OakVideoEditorCommunity/quercus-engine/tree/2e629cdcd3362f3fa02de41c21241c439ba7e6b8)

## Two APIs that look similar in a debugger

Check the engine revision before placing breakpoints. The Oak snapshot at 24697601a pins [909d6f72](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/909d6f72f12634bcb39b480641a2a093f56a910b/crates/quercus-engine/src/render.rs#L432). Its managed preview uses `quercus_render_preview_f32_or_fd` with caller-provided buffers. This chapter follows the task interface at the revision in the header. The two paths have different return and ownership contracts.

```text
host → task_video_render[_playback] → task registry ID
          worker → render_video → VideoTicketParams → ticket ID
                                      ↓
             video_slot ← VideoBufferData ← TicketPayload::Video
host → task_take_video → VideoBufferHandle
```

[`quercus_task_video_render`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L1021) submits ordinary work. [`quercus_task_video_render_playback`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L1065) adds playback context. At [`render_video call`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L442) the outer task already exists. The [`ticket ID`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video.rs#L710) belongs to the render manager. Logging only one bare integer can conflate unrelated requests. Include viewer, rational time, generation and both IDs when available.

## Plan under lock, follow the actual branch

Read [`render_video`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video.rs#L572) from the top. Some paths return before the manager branch. At [`RenderManager::global`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video.rs#L656) the project guard protects inspection of the live graph. A track request narrows the input. A sequence collects montage and adjustments. A footage viewer resolves a stream. The guard ends before ticket submission and wait. Extending the guard across wait can block a consumer that needs the same project.

Compare [`video_montage_with_adjustments`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video/montage.rs#L164) with [`requires_graph_mode`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video/montage.rs#L347). A list of active clips answers what overlaps the time. The graph-mode decision asks whether the dependencies can be represented by that list. Inspect `needs_effect_graph` and `temporal_angle` before blaming decoding for a change after adding an effect.

## The node-to-render boundary

[`RenderHooks`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-render/src/eval.rs#L17) connects graph traversal to job execution. At [`process_job`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-render/src/eval/job_hooks.rs#L255) inspect the job variant, source texture and output. [`expand_temporal_inputs`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-render/src/eval/job_hooks.rs#L476) is a place to check extra frame demand. One requested output need not imply one decoded source frame.

[`process_plugin_job`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-render/src/eval/job_hooks.rs#L131) checks that connected mask inputs have real frames. A missing connected mask can fail here before any plug-in call. With a host client it submits the specification and source. Otherwise it looks for the registered executor. In this function a host error or missing executor records failure and can produce a purple diagnostic frame. Check the failure record even if the caller received a texture.

## Transfer and cancellation protocol

* [`TicketPayload`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video.rs#L730) may contain CPU data or a GPU texture. If the host display transform is not required, the code can try adopting a compatible GPU texture. Trace adoption, fallback and readback separately. GPU evaluation does not guarantee GPU presentation.
* [`task_wait`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L1227) returns false for failure, cancellation and unknown IDs. Read state and error while the task remains registered. [`task_take_video`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L1330) takes the successful slot once. Release the resulting handle via `quercus_video_buffer_release`. [`task_release`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L1238) removes the registry entry and can cancel and join running work. Keep this blocking step away from a latency-sensitive callback.
* [`video_buffer_take_texture`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video.rs#L304) has another contract. It clones an Arc and transfers a raw reference for a compatible Rust consumer. Do not treat this as a Vulkan file descriptor. For CPU consumers inspect [`video_buffer_info`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video.rs#L244) before copying bytes.

---

[← 02 · An edit across the ABI and undo stack](02-command.md) · [04 · Audio ranges, proxy selection and delivery →](04-audio-export.md)
