# 05 · 存储、绑定与延迟写入

[English](../../internals/05-storage.md) · [目录](README.md) · [quercus-engine 2e629cdcd](https://github.com/OakVideoEditorCommunity/quercus-engine/tree/2e629cdcd3362f3fa02de41c21241c439ba7e6b8)

## 打开与绑定的区别

对照 [`quercus_editor_open`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor.rs#L371) 和 [`Registry::resolve`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/registry.rs#L107)。注册表返回第一个 can_handle 接受该 URI 的后端。NoBackend 表示选择失败。已选定的后端仍可能在加载时失败。记录协议和操作类型时避免写入含凭据的完整 URI。

[`storage::Session`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/session.rs#L30) 保存 URI 和可选项目。比较 project() 借用与 take() 移出。编辑会话还保存命令上下文。[`bind_project`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/writethrough.rs#L241) 按共享项目的内存身份查找活动绑定，并检查已有绑定、配置、项目库 URI 和项目 UUID。活动分配的标识不能当数据库持久标识。

## 观察者与 I/O 边界

[`note_command`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/writethrough.rs#L379) 在互斥锁内遍历绑定。从同一条编辑命令分别跟踪三种策略。

| 策略 | 持有绑定锁时 | 解锁后 |
| --- | --- | --- |
| 合并 | 置待写，重置静默间隔 | 唤醒快照线程 |
| 显式 | 置待写，记录时间 | 本观察者不立即写入 |
| 即时 | 收集键 | 逐项调用 write_through |

延迟工作沿 [`snapshot_loop`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/writethrough.rs#L631) 和 [`flush_pending_coalesced`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/writethrough.rs#L687) 追踪。防抖间隔内再次编辑会重置计时。比较连续拖动和两次间隔较长的点击，分别统计命令数、待写绑定数和后端写入数。解除绑定前检查 [`last_error`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/writethrough.rs#L350)。

**宿主边界。** Oak 另有托管检查点与写入租约路径。添加保存回调之前，先确定测试项目由哪一层负责持久化。用临时数据库完成编辑、等待、关闭、重开，比较 UUID、已提交版本和节点图。撤销位置改变不能证明已经落盘。

---

[← 04 · 音频区间、代理选择与交付](04-audio-export.md)
