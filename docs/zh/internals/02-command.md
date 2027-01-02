# 02 · 一条编辑命令如何穿过 ABI 与撤销栈

[English](../../internals/02-command.md) · [目录](README.md) · [quercus-engine 2e629cdcd](https://github.com/OakVideoEditorCommunity/quercus-engine/tree/2e629cdcd3362f3fa02de41c21241c439ba7e6b8)

## 跟踪操作 24

```text
quercus_editor_edit(session, op, params, result, error, error_len)
  → QuercusEditOp::from_u32 → command → execute
    → split_clips_preserving_links → push → redo → prepare
  → write_result → deferred actions → notify
```

[`quercus_editor_edit`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/abi.rs#L427) 检查必需指针，解析整数操作码，再借用结构体。非空悬垂指针仍由调用方负责。沿 [`24`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/abi.rs#L140) 找到 [`command`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/abi/command.rs#L157)，再跟进 [`execute`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/execute.rs#L381)。Rust 客户端还有一份对应的 [`mapping`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine-rs/src/edit/execute/map.rs#L201)。只更新一端可能导致客户端悄悄传错字段。

[`split_clips_preserving_links`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_commands/generators.rs#L414) 从第一个块沿轨道、轨道列表找到序列时基。压入命令前已经离开锁的作用域。时基 1001/30000 下时间戳 30 表示 1.001 秒。调用端应从同一序列解析目标。命令建立 NodeRef 并为每项提供分割时间。

## 首次重做为何不同

[`prepare`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-timeline/src/undosplit.rs#L320) 为每个时间与块的组合准备可空结果。它检查切点严格位于内部，准备并立即执行相应子命令。原来链接的两个块若在该时间都产生新块，就把新块连起来。对已缩短的块重复相同切点时，切点已经不在内部。

```text
before    V ── linked ── A
after     V ── linked ── A     V' ── linked ── A'
undo      V ── linked ── A
```

[`redo`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-timeline/src/undosplit.rs#L376) 对空命令列表执行准备后立即返回。若继续执行就会重复分割。后续重做按顺序回放，撤销按逆序执行。沿 [`detach_subgraph`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-timeline/src/undosplit.rs#L173) 和 [`re_attach_subgraph`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-timeline/src/undosplit.rs#L152) 看右段的依赖图如何保留。重做后要同时检查时长、链接和上游效果。

## 修改完成之后仍可能报错

[`run_edit`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/abi.rs#L378) 在 execute 期间持有会话锁，在写回结果、执行后续动作和通知观察者前显式释放。结果写回可能返回 −2，后续动作可能返回 −1。即使如此，已执行或已提交的操作仍可能通知订阅方。调用方提供缓冲时，错误文本受容量限制并以 NUL 结束。

**回归实验。** 阅读 [`post_commit_action_failure_notifies_at_cap_and_in_group`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/abi.rs#L577)。比较未知操作码和有效编辑提交后回调失败。分别观察状态、通知次数和历史。不能只凭负返回值推断已回滚。

---

[← 01 · 入口、句柄与活动节点图](01-session.md) · [03 · 视频任务、调度与 OFX →](03-render.md)
