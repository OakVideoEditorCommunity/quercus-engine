# 02 · An edit across the ABI and undo stack

[中文](../zh/internals/02-command.md) · [Contents](README.md) · [quercus-engine 2e629cdcd](https://github.com/OakVideoEditorCommunity/quercus-engine/tree/2e629cdcd3362f3fa02de41c21241c439ba7e6b8)

## Follow operation 24

```text
quercus_editor_edit(session, op, params, result, error, error_len)
  → QuercusEditOp::from_u32 → command → execute
    → split_clips_preserving_links → push → redo → prepare
  → write_result → deferred actions → notify
```

[`quercus_editor_edit`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/abi.rs#L427) checks required pointers and decodes the integer operation before borrowing the structs. A non-null dangling pointer remains the caller’s responsibility. Follow [`24`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/abi.rs#L140) to [`command`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/abi/command.rs#L157), then [`execute`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/execute.rs#L381). The Rust client has a parallel [`mapping`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine-rs/src/edit/execute/map.rs#L201). Updating only one mapping can leave a client silently sending the wrong fields.

[`split_clips_preserving_links`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_commands/generators.rs#L414) obtains the time base through the first block’s track, track list and sequence. The lock scope ends before pushing the command. A timestamp of 30 at a time base of 1001/30000 represents 1.001 seconds. The caller should resolve targets in one sequence. The command builds NodeRefs and gives each the split time.

## Why the first redo behaves differently

[`prepare`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-timeline/src/undosplit.rs#L320) allocates an optional result for each time/block pair. It tests strict containment, prepares and immediately executes each applicable child. For each originally linked pair, if both new blocks exist for that time, it links them. Repeating the same boundary no longer satisfies the interior test on an already shortened block.

```text
before    V ── linked ── A
after     V ── linked ── A     V' ── linked ── A'
undo      V ── linked ── A
```

[`redo`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-timeline/src/undosplit.rs#L376) returns immediately after preparing an empty command list. A second execution there would split twice. Later redo replays stored children in order. Undo reverses them. Follow [`detach_subgraph`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-timeline/src/undosplit.rs#L173) and [`re_attach_subgraph`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-timeline/src/undosplit.rs#L152) to see what happens to the right-hand dependency graph. Check links and upstream effects as well as durations after redo.

## Failure after mutation

[`run_edit`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/abi.rs#L378) holds the session guard during execute and explicitly drops it before writing results, running actions and notifying observers. Result marshalling can fail with −2. A deferred action can report −1. Even then an executed or committed operation can notify subscribers. Error text is bounded and NUL terminated when a buffer is supplied.

**Regression exercise.** Read [`post_commit_action_failure_notifies_at_cap_and_in_group`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/abi.rs#L577). Compare an unknown opcode with a failing callback after a valid edit. Observe status, notification count and history separately. Do not infer rollback solely from a negative return value.

---

[← 01 · Entry points, handles and the live graph](01-session.md) · [03 · Video tasks, scheduling and OFX →](03-render.md)
