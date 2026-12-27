# 01 · Entry points, handles and the live graph

[中文](../zh/internals/01-session.md) · [Contents](README.md) · [quercus-engine 2e629cdcd](https://github.com/OakVideoEditorCommunity/quercus-engine/tree/2e629cdcd3362f3fa02de41c21241c439ba7e6b8)

## Find the boundary first

A host loads a library. There is no editor event loop here. [`quercus-engine`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/lib.rs#L1) exports C symbols and [`quercus-engine-rs`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine-rs/src/lib.rs#L1) wraps that interface for Rust. A C# call through LibraryImport enters the first crate directly. Set a breakpoint at the exported symbol, not in the Rust SDK wrapper. The worker has a separate process lifetime.

```text
Rust host → quercus-engine-rs ─┐
C / C# host ───────────────────┴─ C ABI → EditorSessionHandle
                                            inner → SessionState
                                               ├─ current_sequence, clipboard, observers
                                               └─ Arc<Mutex<Project>> → graph → NodeEntry
```

[`quercus_editor_new`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor.rs#L331) creates a project, runs initialization under the project lock and returns null on failure. [`quercus_editor_from_project_handle`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor.rs#L320) adapts an existing handle. On success that input reference is consumed. The project remains alive through its Arc. Copying a pointer does not create another owned reference.

## Ownership and identity

Read [`SessionState`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor.rs#L49) field by field. A command without an explicit sequence can depend on current_sequence. Clipboard data belongs to the session. Markers and work area have separate shared objects. Follow [`sync_auxiliary_to_settings`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor.rs#L123) and its restore counterpart when a field survives edits but disappears after reload. Proxy task IDs are indexed by footage identity to distinguish live work from leftover files.

[`NodeId::identity`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-node/src/id.rs#L75) packs generation in the upper 32 bits and index in the lower 32. Slot 17 at generation 2 has identity 8589934609. A replacement at generation 3 is different even at slot 17. Decoding checks the sentinel. [`get`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-node/src/graph.rs#L320) answers whether that ID resolves in this graph. A packed integer is neither a pointer nor a globally unique project key.

[`add_node`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-node/src/graph.rs#L177) pairs common state with behavior. Follow a lookup through `behavior.as_any()` and a downcast to see which concrete fields an operation needs. Compare [`take_node`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-node/src/graph.rs#L268) and [`add_entry`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-node/src/graph.rs#L216) when reading undo. Moving an entry out and restoring it has different identity requirements from creating a replacement.

**Inspection exercise.** Put breakpoints at session construction, lookup and drop. Open two sequences in one project. Observe which ID changes and which project stays shared. When checking a stale ID, record project identity, full node identity and node type. A matching display label proves little.

---

[02 · An edit across the ABI and undo stack →](02-command.md)
