# Quercus 源码阅读手册

[English](../../internals/README.md) · [quercus-engine 2e629cdcd](https://github.com/OakVideoEditorCommunity/quercus-engine/tree/2e629cdcd3362f3fa02de41c21241c439ba7e6b8)

Quercus 由宿主加载。读整个工作区之前先选一个具体请求。第一次跟踪从 [`quercus_editor_new`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor.rs#L331) 开始，经过 [`quercus_editor_edit`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/abi.rs#L427)，停在第一条撤销命令。追画面问题时，从宿主实际调用的导出符号进入。

- [01 · 入口、句柄与活动节点图](01-session.md)
- [02 · 一条编辑命令如何穿过 ABI 与撤销栈](02-command.md)
- [03 · 视频任务、调度与 OFX](03-render.md)
- [04 · 音频区间、代理选择与交付](04-audio-export.md)
- [05 · 存储、绑定与延迟写入](05-storage.md)

## 应该在哪一层改行为

下列名称省略 `quercus-` 前缀。内部 crate 属于实现细节，新宿主从 SDK 或公开头文件接入。

| crate | 职责 | 先问什么 |
| --- | --- | --- |
| engine、engine-rs | ABI、会话、Rust 安全封装 | 返回后谁持有句柄？ |
| core、node | 时间、颜色、身份、图与行为 | 哪个时基、哪个项目？ |
| timeline、undo、captions | 可逆编辑、联动块、字幕 | 哪些状态必须一起还原？ |
| render、ofx-plugin | 求值、调度、插件宿主 | 执行器收到什么作业与纹理？ |
| codec、ffmpeg-link、audio | 帧与采样格式、原生链接、音频处理 | 单位是采样帧、元素还是字节？ |
| task、otio、storage | 异步作业、交换、持久化 | 结果已取得、已发布还是已落盘？ |

## 调试宿主之前

```sh
git rev-parse HEAD
cargo metadata --no-deps --format-version 1
rg -n 'quercus_editor_edit\(' crates/quercus-engine{,-rs}
rg -n 'take_video|video_buffer_release' crates/quercus-engine
```

对照实际加载的库、头文件和生成绑定。SDK 声明给出调用方预期，具体校验、锁范围和所有权转移要查实现。示例所需原生依赖见[构建文档](../../build.md)。

做回归测试时，从章节里选一条应始终成立的条件，找最近的测试样例，每次只改一个输入。保留原时基和流布局。记录提交、后端、第一个偏离预期的值和预期的所有者。一张画面正确的截图无法证明生命周期和取消行为正确。
