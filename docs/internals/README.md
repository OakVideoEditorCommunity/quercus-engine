# Quercus internals · A reader’s handbook

[中文](../zh/internals/README.md) · [quercus-engine 2e629cdcd](https://github.com/OakVideoEditorCommunity/quercus-engine/tree/2e629cdcd3362f3fa02de41c21241c439ba7e6b8)

Quercus is loaded by a host. Choose a request before reading the workspace. For a first trace, start at [`quercus_editor_new`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor.rs#L331), follow [`quercus_editor_edit`](https://github.com/OakVideoEditorCommunity/quercus-engine/blob/2e629cdcd3362f3fa02de41c21241c439ba7e6b8/crates/quercus-engine/src/editor_dispatch/abi.rs#L427) and stop at the first undo command. For an image defect, begin with the exact exported symbol used by the host.

- [01 · Entry points, handles and the live graph](01-session.md)
- [02 · An edit across the ABI and undo stack](02-command.md)
- [03 · Video tasks, scheduling and OFX](03-render.md)
- [04 · Audio ranges, proxy selection and delivery](04-audio-export.md)
- [05 · Storage, binding and deferred writes](05-storage.md)

## Where to change behavior

The following names omit the `quercus-` prefix. Treat the internal crates as implementation details. New hosts should start with the SDK or public header.

| Crates | Responsibility | First question |
| --- | --- | --- |
| engine, engine-rs | ABI, session, safe Rust wrapper | Which side owns the handle after return? |
| core, node | time, color, identities, graph and behavior | Which time base and project? |
| timeline, undo, captions | reversible edits, linked blocks, cues | What must be restored together? |
| render, ofx-plugin | evaluation, scheduling, plug-in hosting | Which job and texture reached the executor? |
| codec, ffmpeg-link, audio | frame/sample formats, native linkage, audio processing | Are units samples, elements or bytes? |
| task, otio, storage | asynchronous work, interchange, persistence | Is the result owned, published or durable? |

## Before debugging a host

```sh
git rev-parse HEAD
cargo metadata --no-deps --format-version 1
rg -n 'quercus_editor_edit\(' crates/quercus-engine{,-rs}
rg -n 'take_video|video_buffer_release' crates/quercus-engine
```

Compare the loaded native build, header and generated bindings. A declaration in the SDK shows caller expectations. Read the implementation for checks, lock scopes and ownership transfer. The examples assume a local build with the native dependencies described in the [build guide](../build.md).

For a regression test, choose one invariant from a chapter, find the nearest fixture and vary one input. Preserve the original time base and stream layout. Report the revision, backend, first divergent value and expected owner. A valid screenshot cannot establish correct lifetime or cancellation.
