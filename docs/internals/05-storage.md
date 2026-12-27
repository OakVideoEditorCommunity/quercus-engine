# 05 · Storage, binding and deferred writes

[中文](../zh/internals/05-storage.md) · [Contents](README.md) · [quercus-engine 2e629cdcd](https://github.com/OakVideoEditorCommunity/quercus-engine/tree/2e629cdcd3362f3fa02de41c21241c439ba7e6b8)

## Opening and binding are distinct

Read [`quercus_editor_open`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor.rs#L371) with [`Registry::resolve`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/registry.rs#L107). The registry returns the first backend whose can_handle accepts the URI. NoBackend means selection failed. A selected backend can still fail during load. Record the scheme and operation without recording a credential-bearing URI.

[`storage::Session`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/session.rs#L30) holds a URI and optional project. Compare borrowing project() with moving via take(). The editor session additionally holds command context. [`bind_project`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/writethrough.rs#L241) keys a live binding by the shared project allocation. It checks existing bindings, configuration, library URI and project UUID. A live allocation key must never be used as the durable database identifier.

## The observer and the I/O boundary

[`note_command`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/writethrough.rs#L379) visits the bindings under a mutex. Trace each policy from the same edit.

| Policy | Under the bindings lock | After unlocking |
| --- | --- | --- |
| Coalesced | Mark pending, restart quiet interval | Wake snapshot thread |
| Explicit | Mark pending and remember time | No immediate write from this observer |
| Immediate | Collect keys | Call write_through for each key |

Follow [`snapshot_loop`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/writethrough.rs#L631) and [`flush_pending_coalesced`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/writethrough.rs#L687) for delayed work. A second change before the debounce interval resets the clock. Compare an uninterrupted drag with two isolated clicks. Count commands, pending bindings and backend writes separately. Inspect [`last_error`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-storage/src/writethrough.rs#L350) before unbinding.

**Host boundary.** Oak also has a managed checkpoint and writer-lease path. Determine which layer owns persistence for the project under test before adding a save callback. For a disposable database, edit, wait, close, reopen and compare the UUID, committed revision and graph. A changed undo cursor alone cannot establish durability.

---

[← 04 · Audio ranges, proxy selection and delivery](04-audio-export.md)
