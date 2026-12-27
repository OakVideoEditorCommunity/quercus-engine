# 01 · 入口、句柄与活动节点图

[English](../../internals/01-session.md) · [目录](README.md) · [quercus-engine 2e629cdcd](https://github.com/OakVideoEditorCommunity/quercus-engine/tree/2e629cdcd3362f3fa02de41c21241c439ba7e6b8)

## 先找边界

宿主加载的是库，编辑器的事件循环在宿主一侧。[`quercus-engine`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/lib.rs#L1) 导出 C 符号，[`quercus-engine-rs`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine-rs/src/lib.rs#L1) 为 Rust 调用方封装这套接口。C# 的 LibraryImport 直接进入前者。断点应下在导出符号上。worker 另有自己的进程生命周期。

```text
Rust host → quercus-engine-rs ─┐
C / C# host ───────────────────┴─ C ABI → EditorSessionHandle
                                            inner → SessionState
                                               ├─ current_sequence, clipboard, observers
                                               └─ Arc<Mutex<Project>> → graph → NodeEntry
```

[`quercus_editor_new`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor.rs#L331) 创建项目，在项目锁内初始化，失败返回空指针。[`quercus_editor_from_project_handle`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor.rs#L320) 接收已有项目句柄，成功时消耗传入的那份引用。Arc 维持项目存活。复制指针本身不会增加拥有的引用数。

## 所有权与身份

逐项读 [`SessionState`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor.rs#L49)。省略序列参数的命令可能依赖 current_sequence。剪贴板数据属于会话。标记和工作区间各有共享对象。字段在编辑时存在、重开却消失时，跟进 [`sync_auxiliary_to_settings`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor.rs#L123) 及对应的恢复函数。代理任务按素材身份索引，用于区分运行中的任务和遗留文件。

[`NodeId::identity`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-node/src/id.rs#L75) 把代次放进高 32 位，槽位放进低 32 位。槽位 17、代次 2 对应 8589934609。即使仍在 17 号槽，代次 3 的替代节点也有另一身份。解包会检查无效哨兵。能否在当前图里取得节点还要问 [`get`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-node/src/graph.rs#L320)。不要把这个整数当指针或跨项目唯一键。

[`add_node`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-node/src/graph.rs#L177) 组合通用状态与具体行为。跟进 `behavior.as_any()` 和向下转型，就能看到操作需要哪些具体字段。读撤销时对照 [`take_node`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-node/src/graph.rs#L268) 和 [`add_entry`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-node/src/graph.rs#L216)。移出再还原条目与新建替代节点对身份的要求不同。

**观察实验。** 在会话创建、查找和释放时下断点。在同一项目切换两条序列。观察哪个 ID 变化，哪个项目仍被共享。排查失效 ID 时同时记录项目身份、完整节点身份和节点类型。显示名称相同不足以定位实例。

---

[02 · 一条编辑命令如何穿过 ABI 与撤销栈 →](02-command.md)
