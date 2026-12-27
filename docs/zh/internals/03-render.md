# 03 · 视频任务、调度与 OFX

[English](../../internals/03-render.md) · [目录](README.md) · [quercus-engine 2e629cdcd](https://github.com/OakVideoEditorCommunity/quercus-engine/tree/2e629cdcd3362f3fa02de41c21241c439ba7e6b8)

## 调试时容易混淆的两套接口

下断点前先对照引擎版本。Oak 在 24697601a 固定到 [909d6f72](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/909d6f72f12634bcb39b480641a2a093f56a910b/crates/quercus-engine/src/render.rs#L432)，托管预览调用 `quercus_render_preview_f32_or_fd`，缓冲由调用方提供。本章跟踪页首版本的任务接口。两条路径的返回值和所有权约定不同。

```text
host → task_video_render[_playback] → task registry ID
          worker → render_video → VideoTicketParams → ticket ID
                                      ↓
             video_slot ← VideoBufferData ← TicketPayload::Video
host → task_take_video → VideoBufferHandle
```

[`quercus_task_video_render`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L1021) 提交一般请求。[`quercus_task_video_render_playback`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L1065) 另带播放上下文。到 [`render_video call`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L442) 时，外层任务已存在。[`ticket ID`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video.rs#L710) 属于渲染管理器。日志里只写一个没有名称的整数可能把无关请求混在一起。尽量记录查看器、有理时间、代次和两种 ID。

## 在锁内规划，沿实际分支追踪

从头阅读 [`render_video`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video.rs#L572)，有些路径在管理器分支之前就返回。到 [`RenderManager::global`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video.rs#L656) 时，项目锁保护对活动图的读取。单轨请求缩小输入范围，序列收集合成片段和调整层，素材查看器解析媒体流。提交和等待票据之前已离开锁的作用域。若把锁延长到等待结束，可能阻塞同样需要项目的消费方。

对照 [`video_montage_with_adjustments`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video/montage.rs#L164) 和 [`requires_graph_mode`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video/montage.rs#L347)。活动片段列表回答当前时间有哪些片段。图模式判断还要考虑这些依赖能否仅靠列表表达。加上效果之后性能变化时，先查 `needs_effect_graph` 和 `temporal_angle`，再分析解码。

## 节点如何触发实际渲染

[`RenderHooks`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-render/src/eval.rs#L17) 连接遍历和作业执行。在 [`process_job`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-render/src/eval/job_hooks.rs#L255) 查看作业类型、源纹理和输出。额外的取帧需求可从 [`expand_temporal_inputs`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-render/src/eval/job_hooks.rs#L476) 查起。请求一帧输出可能需要解码多帧源画面。

[`process_plugin_job`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-render/src/eval/job_hooks.rs#L131) 检查已连接蒙版是否获得真实帧。蒙版缺帧可能在调用插件之前就失败。有宿主客户端时提交作业说明和源，否则查找注册的执行器。在这个函数里，宿主报错或执行器缺失会记录失败，还可能产生紫色诊断帧。即使上层拿到纹理，仍需检查失败记录。

## 传输与取消约定

* [`TicketPayload`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video.rs#L730) 可以带 CPU 数据或 GPU 纹理。无需宿主显示变换时可尝试接管兼容的 GPU 纹理。分别跟踪接管、回退和回读。GPU 求值不能保证最终由 GPU 直接显示。
* [`task_wait`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L1227) 对失败、取消和未知 ID 都返回 false。在任务仍注册时读状态和错误。[`task_take_video`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L1330) 只取走一次成功结果。所得句柄用 `quercus_video_buffer_release` 释放。[`task_release`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L1238) 移除注册记录，可能取消并等待正在运行的工作。避免在延迟敏感的回调中做这一步。
* [`video_buffer_take_texture`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video.rs#L304) 另有约定。它克隆 Arc 并把原始引用交给兼容的 Rust 消费方。不能把它当 Vulkan 文件描述符。CPU 消费者复制字节前先读 [`video_buffer_info`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video.rs#L244)。

---

[← 02 · 一条编辑命令如何穿过 ABI 与撤销栈](02-command.md) · [04 · 音频区间、代理选择与交付 →](04-audio-export.md)
