# 04 · 音频区间、代理选择与交付

[English](../../internals/04-audio-export.md) · [目录](README.md) · [quercus-engine 2e629cdcd](https://github.com/OakVideoEditorCommunity/quercus-engine/tree/2e629cdcd3362f3fa02de41c21241c439ba7e6b8)

## 从时间线秒数到交错采样

[`quercus_task_audio_render`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L985) 提交时间区间。沿 [`audio_montage`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_audio.rs#L245) 从选中序列追到可听轨道和所需历史长度。解码起点按历史长度前移，让效果拿到前面的采样。恰好在解码起点结束或在区间终点开始的块被排除。解码窗口和输出窗口应分开记录。

对每个候选片段依次查看流选择、时间线入出点、源入点、增益、声像、淡变、效果和侧链引用。合成计划还要记录总线归属。独奏和静音影响轨道选择。改规则前先读 [`audio_montage_respects_solo_and_mute_precedence`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_audio.rs#L713)。直接预览素材会绕过序列路由。

[`execute_audio_ticket`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_audio.rs#L405) 接收本地采样，或先转换共享内存结果再释放共享帧。没有管理器时就地求值。先读 [`buffer_info`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_audio.rs#L137) 再调用 [`copy_samples`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_audio.rs#L163)。容量单位是浮点元素。48 kHz 双声道的 100 毫秒包含 4800 个采样帧、9600 个元素、38400 字节。传容量 4800 会返回零。把字节数 38400 当成小缓冲的元素容量则违反调用约定。

## 排查代理

从 [`spawn_proxy`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L378) 跟到 [`build_arguments`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-task/src/proxy.rs#L139)。硬件探测、并发上限和进度解析都在 proxy.rs。转码完成和使用转码产物是两个观察点。到 [`preview_media`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_video/montage.rs#L22) 和 [`audio source selection`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/preview_audio.rs#L191) 看实际选择的流。分别测试代理启用、禁用和文件缺失，固定查看器尺寸以排除缩放影响。

## 导出与回放从哪里分开

[`quercus_task_export`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/task.rs#L714) 把文件名和参数转成自有值并克隆项目引用。克隆引用仍共享项目。需要冻结作业的宿主应提供独立快照。对照紧接着的字幕版本。此处任务 ID 为零表示提交失败，还没有进入进度回调。

1. [`ExportTask::run`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-task/src/export.rs#L454) 与内部渲染共享取消状态，构造编解码参数，启用视频时确定场序，再打开编码器。创建失败与打开失败要分开排查。
2. [`build_output_pack`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-task/src/export.rs#L315) 决定交付转换。[`frame_downloaded`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-task/src/export.rs#L548) 可以在回读前对 GPU 数据做输出变换和打包。四通道 8 位数据占 RGBA32F 的四分之一。估算收益前先核实实际格式和回退路径。此处再做一遍显示变换会改变结果。
3. 单独跟踪 [`audio_downloaded`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-task/src/export.rs#L644)。短序列依次只导音频、只导视频、同时导出。把脉冲和可见切点放在已知有理时间。测量开头和接近末尾的偏移。固定延迟和逐步增大的漂移需要查不同原因。

---

[← 03 · 视频任务、调度与 OFX](03-render.md) · [05 · 存储、绑定与延迟写入 →](05-storage.md)
