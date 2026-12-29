# OpenFX Host Functional Coverage

This document records how much of the OpenFX 1.5.1 image-effect protocol the Quercus host implements, as opposed to whether the binary interface matches. The ABI itself is audited separately in [ofx-abi-audit.md](ofx-abi-audit.md); this document is about behaviour: which actions, properties, parameter features and capabilities are actually supported.

| Item | Value |
| --- | --- |
| Audit date | 2026-12-18 |
| Engine revision | `82d0369+` (workspace `0.7.2`) |
| Implementation | `crates/quercus-ofx-plugin` (host side, `src/host.rs`, `src/instance.rs`, `src/clip.rs`, `src/render_driver.rs`, `src/suites/*`) |
| Specification | *OpenFX, Release 1.5.1* (readthedocs PDF, 2026-11-11) |
| Companion | [ofx-abi-audit.md](ofx-abi-audit.md) |
| Assumed targets | 64-bit macOS / Linux / Windows |

Legend:

- **Full** — the protocol behaviour is implemented and used by the production path.
- **Partial** — implemented for a subset of the cases the specification describes (the narrowing is noted).
- **Missing** — not implemented at all.
- **Advertised, not backed** — the host declares a capability it does not actually provide. This is the dangerous category: a conforming plug-in will rely on the declaration.

## 1. Headline findings

1. **Random temporal access is implemented.** The host advertises `kOfxImageEffectPropTemporalClipAccess = 1`, asks for `GetFramesNeeded`, evaluates the requested upstream times, and stores each job's input textures in a time-keyed clip cache. The same frames cross the isolated-worker protocol, and the cache is released after rendering.
2. **Clip metadata is available from instance creation.** Source format and time domains remain separate from the negotiated output.
3. **Spatial rendering** supports scaled CPU windows and canonical region fetches. Input RoI is advisory.
4. **Custom parameter interacts** are available through the host, C ABI and Rust SDK.

## 2. Capability advertisement vs. implementation

| Host property | Declared | Actual behaviour | Risk |
| --- | --- | --- | --- |
| `kOfxImageEffectPropTemporalClipAccess` | `1` | Time-keyed input snapshots honour non-current `clipGetImage` and `GetFramesNeeded` ranges | OK |
| `kOfxImageEffectPropSupportsMultiResolution` | 1 | CPU proxy render with independently sized inputs | GPU renders stay at full scale |
| `kOfxImageEffectPropSupportsTiles` | 1 | CPU tile window and cropped input fetch | Full output backing |
| `kOfxImageEffectPropSupportsMultipleClipPARs` | 1 | Per-clip PAR in CPU and GL images and canonical geometry | Invalid preferences use project PAR |
| `kOfxParamHostPropSupportsCustomInteract` | 1 | Per-parameter interact controls and independent viewer overlay | Drawing needs GL |
| `kOfxImageEffectPropSupportsOverlays` | `1` | Overlay interacts and the Draw suite are implemented | OK |
| `kOfxImageEffectPropOpenGLRenderSupported` | `"true"` (`src/host.rs:1728`) | GL render path exists on all three supported platforms | OK (platform-dependent) |
| `kOfxImageEffectPropRenderQualityDraft` | `1` (`src/host.rs:1709`) | Render in-args always pass `0` (`src/instance.rs:693`) | Low — capability unused |
| `kOfxParamHostPropSupportsStrChoice` | `1` (`src/host.rs:1677`) | `StrChoice` is implemented and advertised | OK |
| `kOfxImageEffectPropSetableFrameRate` | `0` | Plug-ins cannot change the output frame rate | Limitation (retimers) |
| `kOfxImageEffectPropSetableFielding` | `0` | No field output control | Limitation |
| `kOfxImageEffectPropSupportsMultipleClipDepths` | `1` | Independent input depths for effects declaring mixed support | OK |

## 3. Action coverage

### 3.1 Core and lifecycle actions

| Action | Status | Notes |
| --- | --- | --- |
| `kOfxActionLoad` | Full | Called after `setHost` |
| `kOfxActionDescribe` | Full | |
| `kOfxActionDescribeInContext` | Full | |
| `kOfxActionCreateInstance` | Full | |
| `kOfxActionDestroyInstance` | Full | |
| `kOfxActionInstanceChanged` | Full | User/plugin/time reasons, null `outArgs`, queued nested writes without recursive dispatch |
| `kOfxActionBeginInstanceChanged` | Full | Outermost scope of a single change or a nested batch |
| `kOfxActionEndInstanceChanged` | Full | Paired by RAII scope; original OFX errors are preserved |
| `kOfxActionBeginInstanceEdit` | Full | First overlay interact editor; nested editors are counted per instance |
| `kOfxActionEndInstanceEdit` | Full | Last overlay interact closes before interact/effect destruction |
| `kOfxActionPurgeCaches` | Full | Best-effort fan-out to all live instances on local and isolated-host cache eviction |
| `kOfxActionSyncPrivateData` | Full | Project-scoped, deduplicated sync before path/bytes/editor/storage serialization |
| `kOfxActionUnload` | Full | Once per binary after instance destruction and before `dlclose`, including post-Load rejection paths |
| `kOfxActionDialog` | Implemented | UI thread dispatch for registered effect instances (see §9) |

Lifecycle ordering and failure semantics:

```text
setHost → Load → Describe → DescribeInContext → CreateInstance
overlay Describe/CreateInstance → BeginInstanceEdit
BeginInstanceChanged → InstanceChanged (one or more) → EndInstanceChanged
cache eviction → PurgeCaches (all live instances)
project save → SyncPrivateData (project instances only) → serialize
EndInstanceEdit → DestroyInstanceInteract → DestroyInstance → Unload (per binary) → dlclose
```

- Nested InstanceChanged scopes emit only the outermost bracket. A nested plug-in edit writes the value and undo command immediately. Its notification runs after the current callback returns, with duplicate pending changes coalesced.
- `paramEditBegin`/`paramEditEnd` remain the undo-transaction boundary and are distinct from the editor-open InstanceEdit bracket. One interactive param edit transaction produces one undo entry.
- Unload errors are logged and ignored because destruction cannot be rolled back. PurgeCaches continues after individual failures and returns the first error. SyncPrivateData skips null placeholder handles. A stale nonzero handle or a failed sync aborts serialization. Synchronous parameter writes during sync update the saved values without adding undo entries or sending nested InstanceChanged actions.
- Cache clearing, budget pruning and explicit prune notify both the in-process host and the isolated OFX host through `plugin_purge_caches`. A normal isolated-host shutdown performs the same DestroyInstance/Unload sequence.
- InstanceEdit covers overlays and parameter controls. Tracker and paint workspaces remain separate.
- `tests/lifecycle_test.rs` and the engine persistence/worker tests use the real C fixture to verify Load/Purge/Sync/Unload ordering. Rust fixtures additionally cover multiple effects per binary, post-Load Describe failure, nested edits, recursion suppression, undo grouping, post-Unload guards and isolated-host control messages.

### 3.2 Image-effect actions

| Action | Status | Notes |
| --- | --- | --- |
| `kOfxImageEffectActionGetClipPreferences` | Full | Re-evaluated for every render |
| `kOfxImageEffectActionGetRegionOfDefinition` | Full | Render scale is always 1 |
| `kOfxImageEffectActionGetRegionsOfInterest` | Partial | Action is sent, but the result is advisory: inputs are always fetched full-frame (`src/render_driver.rs:395-397`) |
| `kOfxImageEffectActionIsIdentity` | Full | Uses `kOfxPropName` for the pass-through clip |
| `kOfxImageEffectActionRender` | Full | CPU and GL paths |
| `kOfxImageEffectActionBeginSequenceRender` | Full | |
| `kOfxImageEffectActionEndSequenceRender` | Full | |
| `kOfxImageEffectActionGetFramesNeeded` | Full | Sent before rendering for effects declaring temporal access. Requested ranges drive upstream evaluation and worker input slots |
| `kOfxImageEffectActionGetTimeDomain` | Partial | General context only, before clip preferences. Valid ranges replace the default duration. |
| `kOfxImageEffectActionGetOutputColourspace` | Full | ofxColour path |
| `kOfxActionOpenGLContextAttached` | Full | Called around GL renders (`src/instance.rs:836`) |
| `kOfxActionOpenGLContextDetached` | Full | Called around GL renders (`src/instance.rs:860`) |

Filter, Generator, Transition and General retain their existing preference and render paths. Retimer requires temporal access. Its mandatory SourceTime Double is measured in project frames, with keys evaluated at effect time in seconds. An explicit GetFramesNeeded request wins. ReplyDefault requests floor and ceil of SourceTime and the fixture interpolates those samples. At 24 fps, SourceTime 12 selects 0.5 seconds even for 48 fps media (native frame 24). The mapped clip interval [a,b) exposes frames a × fps through b × fps − 1 for aligned endpoints, with original rate and bounds in UnmappedFrameRate and UnmappedFrameRange. Sequence order applies to output requests, so source sampling can move backward. Missing input samples fail the job. Paint requires overlay support. The Tracker extension also requires temporal clip access and sequence support. Both interactive contexts require a root overlay entry and Source and Output clips. Explicit selection of an unavailable context returns ErrUnsupported.

#### Interactive contexts

1. Load, Describe and filter capabilities, then DescribeInContext, populate clips and parameters, apply project metadata and CreateInstance. Oak must supply the project snapshot before editing and bind the graph node for persistence.
2. Reserve one overlay per instance. Describe and create it before BeginInstanceEdit. Forward focus, keys, pen and Draw through the Interact suite. Draw needs a current GL bridge and Draw suite, and can return ErrMissingHostFeature headlessly. Draw suite primitives currently render on macOS only. Other platforms return Failed for those primitives. Pen input works without GL. Oak supplies seconds and top-left viewport pixels. Before Draw the viewport fits the native project at its pixel aspect ratio. Draw supplies viewport dimensions and screen pixels per canonical unit. The host inverts that scale for OFX, flips Y and adds the project offset. Oak must remove any letterboxing or pan first. OFX receives frame time at the project rate. Each handled drag forms one undo group. Pen up, focus loss, errors and destruction end the group. Parameter Suite changes use the existing guarded InstanceChanged brackets.
3. For each job restore parameter and animation snapshots. Negotiate temporal dependencies (GetFramesNeeded for Tracker), clip preferences, regions and identity before Render. GetTimeDomain remains available on demand. The existing sequence policy handles Begin/EndSequenceRender for sequential effects. Cancellation drops input bindings. Workers reconstruct from snapshots without UI pointers.
4. SyncPrivateData before saving. EndInstanceEdit and destroy the overlay before DestroyInstance. Oak owns the workspace and controls.

The bundled CPU fixtures operate on full-frame, unit-aspect, zero-origin RGBA float images. Tracker captures a reference point and frame, then marks the closest RGB match green (first raster match breaks ties). Paint replaces one red line segment per drag. Both use ordinary numeric parameters. Multi-stroke brush engines, proprietary tracking databases and arbitrary vendor suites remain unverified.

Project/composition metadata is populated at three points:

- **Creation**: inspector/other non-render instances use the snapshot supplied by `quercus_ofx_set_project_metadata` (or `quercus_ofx_set_project_extent` for width/height only).
- **Every render**: `JobSpec::Plugin` and `OfxJobMsg` carry an independent snapshot, so a shared isolated worker cannot reuse another project's values. The instance is updated before input collection, General-context `GetTimeDomain` and `GetClipPreferences`.
- **Graph evaluation**: sequence width/height, offset, extent, PAR and frame rate come from `SequenceBehavior::video_params`; interactive/background status comes from the render entry point. Clip, transition and adjustment durations come from the current block range, with sequence duration as fallback.

Sequence width in raster pixels is multiplied by PAR for OFX canonical size and extent. A 3840×2160 raster at PAR 1.5 reports 5760×2160 even for a proxy render. Explicit API coordinates are already canonical. The output raster for a source-free generator comes from the render target. Montage effects retain native geometry and their block duration across worker dispatch.

Geometry, PAR, frame rate and duration must be finite and positive; invalid values use the documented defaults (1920×1080, PAR 1.0, 24 fps, one second). Offsets may be any finite value. `quercus_node::value::VideoParams` persists optional PAR and offset attributes without changing the legacy XML shape when they are 1:1 and zero.

Only the General context receives `GetTimeDomain`, as required by the bundled OpenFX header. The host controls duration for Generator, Filter and Transition. On `ReplyDefault` or an invalid range the General action uses the instance fallback `[0, EffectDuration]` requested in #34. The full OFX default based on mandatory input ranges or an infinite domain is still pending. A valid plugin-provided `OfxImageEffectPropFrameRange` replaces the instance range and duration. Project/block durations cross the render API in seconds and are converted to the frame units required by OFX using the project frame rate. Tests cover 1920×1080@24, 3840×2160@25 with PAR 1.5, project and per-block transition durations, graph rendering and interactive status (`tests/project_metadata_test.rs`).

### 3.3 Interact actions

| Action | Status | Notes |
| --- | --- | --- |
| `kOfxActionDescribeInteract` | Full | Sent through the aliased generic `kOfxActionDescribe` |
| `kOfxActionCreateInstanceInteract` | Full | Aliased generic `kOfxActionCreateInstance` |
| `kOfxActionDestroyInstanceInteract` | Full | Aliased generic `kOfxActionDestroyInstance` |
| `kOfxInteractActionDraw` | Partial | Opaque GL labels and platform-specific primitives |
| `kOfxInteractActionPenMotion` / `PenDown` / `PenUp` | Full | |
| `kOfxInteractActionKeyDown` / `KeyUp` | Full | |
| `kOfxInteractActionKeyRepeat` | Supported | Forward OS auto-repeat via key down |
| `kOfxInteractActionGainFocus` / `LoseFocus` | Full | |
| `kOfxInteractActionIdle` | Non-standard | Host extension; not an OFX action |

## 4. Parameter coverage

### 4.1 Parameter types

| Type | Status | Notes |
| --- | --- | --- |
| Integer / Integer2D / Integer3D | Full | |
| Double / Double2D / Double3D | Full | |
| Boolean | Full | |
| Choice | Full | `ChoiceOption`/`ChoiceEnum`/`ChoiceOrder` honoured (`src/node_factory.rs:795-816`) |
| StrChoice | Full | Type, values and keyframes not animatable |
| String | Full | |
| RGB / RGBA | Full | |
| Custom | Partial | Binary values with custom GUI support (see §4.3). No custom interpolation. |
| Bytes | Supported | Non-animated OfxBytes pointers via variadic get/set. Reads are retained for the instance lifetime. A parameter can retain 4096 distinct reads up to 64 MiB total, then returns ErrMemory. |
| Group / Page | Full | Page/group hierarchy is built in `src/node_factory.rs` |
| PushButton | Full | Fires `InstanceChanged` |
| Parametric | Partial | Type and `OfxParametricParameterSuite` are implemented; no interactive curve editor |

Host capability flags declare string, choice, boolean and custom animation as unsupported (`src/host.rs:1689-1692`); numeric parameters (integer/double/RGB/RGBA) are animatable.

### 4.2 Parameter operations

| Operation | Status | Notes |
| --- | --- | --- |
| `paramGetValue` / `paramSetValue` / `...AtTime` | Full | Variadic C shim per parameter kind |
| Keyframe queries (`paramGetNumKeys`, `paramGetKeyTime`, `paramGetKeyIndex`, `paramDeleteKey`, `paramDeleteAllKeys`) | Full | |
| `paramGetDerivative` | Full | Double/RGB/RGBA, component-wise Hold/Linear/Bezier; other types return `kOfxStatErrUnsupported` |
| `paramGetIntegral` | Full | Double/RGB/RGBA, analytic Bezier integration, reverse intervals and constant pre/post-key regions |
| `paramCopy` | Partial | Core value/track replacement is implemented; uncommon filtered and self-copy edge cases remain hardening work |
| `paramEditBegin` / `paramEditEnd` | Full | Maps to the undo transaction brackets |
| `OfxParametricParameterSuite` | Full | Control-point get/set/add/delete (`src/suites/parametric.rs`) |

### 4.3 Parameter UI

- Dynamic Secret, Enabled, Label, Hint, Min/Max, DisplayMin/DisplayMax and Choice options
  synchronize incrementally into `NodeCore::Input` without rebuilding the node; edits are
  undoable and preserve values, tracks, connections and identity.
- Loop, ping-pong, relative and independent pre/post-key extrapolation are serializable and
  deterministic across value, derivative, integral, XML and worker snapshots; ease remains a
  Bezier preset rather than a new interpolation type.
- Graph-mode worker instances are isolated by `(type_id, instance_key)`; main-process and worker
  renders agree for animated values across random seek and crash/retry in that path. The montage
  path still uses `instance = 0` and does not forward animation tracks, so this guarantee does
  not cover montage jobs.
- **Overlay interacts** are implemented (`RefBox<Instance>::new_interact`), including Begin/EndInstanceEdit on create/destroy and cleanup during effect destruction.
- **Custom parameter interacts** use the descriptor's `kOfxParamPropInteractV1` entry. Open one control per parameter with `Instance::create_parameter_interact` or `quercus_ofx_param_interact_create`. A missing entry leaves the normal editor in place.
- Read `parameter_size()` or `quercus_ofx_param_interact_size` before allocating a viewport. Preferred dimensions are constrained by the minimum size and aspect. Zero aspect permits independent dimensions. Bind the GL framebuffer and use the ordinary interact draw and event functions. A draw updates the parameter's reported size. A viewport that violates the minimum or aspect returns ErrValue and leaves the previous size and scale intact.
- Pen-down through pen-up groups plugin parameter writes into one undo entry. Focus loss and destruction close an unfinished gesture. Each control is destroyed before its owner. Close controls explicitly when leaving the editor.
- Parametric parameters are exposed as a JSON text value; there is no host curve editor bound to the parametric suite.

## 5. Clips and images

### 5.1 Clip instance properties

The clip instance property set is built by cloning the descriptor (`src/clip.rs:94-128`) and then writing components, depth and PAR after clip-preferences negotiation (`src/instance.rs:354-364`). `ofxs` validates the following properties on every `Clip` construction (`Support/Library/ofxsPropertyValidation.cpp:437-463`) and reads most of them without defaults:

| Property | Host writes it? | Consequence if a plug-in reads it |
| --- | --- | --- |
| `OfxPropType`, `OfxPropName`, `OfxPropLabel`, short/long label | Yes | — |
| `kOfxImageEffectPropSupportedComponents` | Yes | — |
| `kOfxImageClipPropFieldExtraction` | Yes | — |
| `kOfxImageEffectPropPixelDepth` / `Components` | Yes (after prefs) | — |
| `kOfxImageClipPropUnmappedPixelDepth` / `UnmappedComponents` | Yes | Available before render and refreshed for each job |
| `kOfxImageEffectPropPreMultiplication` | Yes (after prefs) | — |
| `kOfxImageClipPropFieldOrder` | Yes | — |
| `kOfxImageEffectPropTemporalClipAccess` / `Optional` / `IsMask` / `SupportsTiles` / `Connected` | Yes | — |
| `kOfxImageClipPropContinuousSamples` | Yes | Available before render and refreshed for each job |
| `kOfxImagePropPixelAspectRatio` | Yes | Negotiated per clip |
| `kOfxImageEffectPropFrameRate` | Yes | Available before render and refreshed for each job |
| `kOfxImageEffectPropFrameRange` | Yes | Available before render and refreshed for each job |
| `kOfxImageEffectPropUnmappedFrameRate` / `UnmappedFrameRange` | Yes | Available before render and refreshed for each job |

Each side of a transition uses its own media interval during evaluation. The output stays on the job frame grid because the host disables frame-rate overrides. Graph jobs carry the block interval in seconds and source metadata from unambiguous upstream media. The host converts half-open intervals to inclusive frame ranges. Unconnected clips expose safe defaults from creation. When neither an interval nor a media duration is known, the range covers the current sample only. Montage jobs carry the sequence time base. Render actions and time-based suite calls translate between engine seconds and OFX frames. Legacy jobs default to 24 fps.

### 5.2 Time and space

- Input requests are canonical. The host converts to scaled pixel coordinates with each negotiated PAR and clips to the source raster.
- A tile has its own pixel bounds and stride. The image RoD covers the full scaled raster.
- `clipGetImage(time, region)` looks up `time` in the job's time-keyed cache and returns `kOfxStatFailed` when it is absent. Region requests crop the selected sample when tiles are supported.
- Temporal preview uses graph evaluation for ordinary clips and adjustments so upstream animation follows each sample. The host estimates seven retained copies per CPU frame across the memo, job and isolated rendering stages and accounts for additional upstream tables. Requests over the 4 GiB estimate fail before rendering. This is a planning limit, not an operating system memory guarantee.
- Graph jobs reuse upstream samples within a traversal. Montage clips and adjustment layers replay the lower stack at requested times. Isolated graph and montage jobs ask the worker for ranges before dispatching frames. Graph adjustments re-evaluate lower tracks across cuts. Montage snapshots can only sample clips included in the snapshot. Missing samples fail explicitly. Each clip request is capped at 256 samples. Graph traversal also limits additional upstream pulls to 256 and nested temporal depth to 32. Graph adjustment sampling stops after eight nested sweeps. Each temporal plan, graph adjustment stack, graph traversal memo and worker pool payload has its own 4 GiB budget. These limits do not cap total process memory. An oversized job leaves the worker crash budget intact.
- The region of definition is stored in a single slot per clip; `set_region_of_definition` ignores its `time` argument (`src/clip.rs:162-173`), so time-varying RoDs collapse to the last write.
- `set_input_frames` replaces the clip's snapshot for each render job; the render guard releases all time-keyed input textures on every exit path.
- Clip preferences are re-negotiated on every render, so `ClipPreferencesSlaveParam` has no practical effect.

### 5.3 Images

Image handles carry the full required property set (`Data`, `RowBytes`, `Bounds`, `RoD`, `Components`, `PixelDepth`, `PreMultiplication`, `Field`, `PAR`, `UniqueIdentifier`, `RenderScale`) — see `src/image.rs:278-340`. Two caveats:

- CPU and GL image properties use the negotiated clip pixel aspect ratio. The host rejects mixed ratios for effects without multiple-PAR support. CPU outputs and OFX shared-memory slots retain the ratio across effects.
- CPU and CUDA images use negotiated Float, Half, Short or Byte samples for RGBA/RGB/Alpha. GL textures require Float.

## 6. Rendering pipeline

### 6.1 Project metadata

`init_instance_props` uses the current project snapshot, falling back to 1920×1080, offset 0,0, PAR 1.0, 24 fps, one second and non-interactive status only when no project values are available. Each render job reapplies its own snapshot before any plug-in action. Graph evaluation derives geometry and frame rate from the sequence and effect duration from the active block (or the sequence as fallback). The public metadata setter covers instances created outside render jobs, including inspector instances.

### 6.2 Render request

`render_in_args` (`src/instance.rs:656-668`) supplies `kOfxPropTime`, `kOfxImageEffectPropRenderScale`, `kOfxImageEffectPropRenderWindow`, `kOfxImageEffectPropFieldToRender`, sequential/interactive/draft status, and `kOfxImageEffectPropOpenGLEnabled` on the GL path. In production:

- `render_driver::render_frame_region` accepts full-resolution inputs, a destination at the requested proxy resolution and an optional half-open integer window. Input sampling uses nearest pixel centres.
- CPU proxy renders run outside active sequences. Effects that opt out of tiles get full images and the host copies only the requested window. The standard entry point keeps the full-frame path.
- FieldToRender follows the CPU frame interlacing metadata. The progressive default is OfxFieldNone.
- The per-request interactive flag or interactive project snapshot enables both interactive and draft rendering. Export clears both flags.
- The host supplies a full output backing and preserves pixels outside the window. Input RoI is advisory because upstream textures are already available.

### 6.3 Sequence and sequential rendering

- `BeginSequenceRender`/`EndSequenceRender` are called with a frame range and step 1.
- The host reports sequential capability 2. An explicit begin/end bracket for an effect requiring order (1) reports status 1 throughout. The same instance must receive every frame from the start in unit steps at a fixed rate. A one-frame bracket is valid. End and restart before seeking or retrying a failed action. Cancellation before dispatch consumes no frame.
- Optional and non-sequential effects report status 0 and may seek. Requirement changes take effect before dispatch. Independent graph and worker tickets cannot maintain ordered state across restarts and explicitly reject required effects.
- Host-frame threading is not performed even though `kOfxImageEffectPluginPropHostFrameThreading` defaults to 1 (performance only).

### 6.4 Pixel formats and fields

- CPU depth preference is Float, Half, Short, Byte in that order within the advertised set. Missing declarations default to Float. Unsupported lists are rejected. GetClipPreferences selects a common output depth unless the effect enables mixed depths. Byte and Short clamp to [0,1] with nearest rounding. Half retains HDR values. Image rows use the negotiated sample size. Results return to the F32 graph. GL textures require Float.
- Supported components: RGBA, RGB, Alpha.
- Full-frame CPU rendering supports top-first and bottom-first interlaced inputs. OFX lower rows are even from the bottom. Engine row zero is the top. Fielded frames require even height. Single extraction supplies packed half-height images, Doubled replicates lines, Both retains interleaving. The host weaves two passes spaced half a frame apart unless the descriptor opts out for static frames. The staged FFmpeg decoder reads frame flags before scaling. Worker slots preserve field order. Mixed field orders are rejected. The two passes request temporal inputs separately. Set QUERCUS_TEST_INTERLACED_DECODE=1 with the FFmpeg CLI installed for the MPEG-2 test. Field order is fixed by the supplied frame, so SetableFielding remains zero. Graph tickets may pre-scale a full raster with independent fields. Fielded requests for tiles, direct region scaling, GPU-only effects or ordered state return an error. GPU textures without field metadata are treated as progressive.

### 6.5 Multi-view

The host renders a single view. A second live overlay on the same instance is rejected. Destroy the first overlay before opening another.

## 7. GPU and colour

- **OpenGL**: `OfxImageEffectOpenGLRenderSuiteV1` is implemented, with `clipLoadTexture`, `clipFreeTexture` and `flushResources`; GL context attach/detach actions are sent; the host advertises `OpenGLRenderSupported = "true"`.
- **GL `format`**: the suite accepts NULL and `OfxBitDepthFloat`; other standardized depths return `kOfxStatErrUnsupported`, and unknown names return `kOfxStatErrValue`.
- **CUDA**: OFX 1.5 CUDA render properties and device-backed images are implemented on 64-bit Linux and Windows. The host advertises CUDA only after the NVIDIA Driver API, a device primary context, and an allocation/copy round trip succeed. Stream support is advertised separately only when non-blocking streams and asynchronous copies are available.
- **CUDA formats**: Byte, Short, Half and Float depths with RGBA, RGB or Alpha components are supported and assembled back into the engine's F32 frames. Input upload, output initialization/readback, and released-image retention use the active sequence stream when one was negotiated. Recoverable CUDA render failures can retry on OpenGL or CPU when the plug-in permits them.
- **CUDA limitations**: the host currently selects device ordinal 0 and its primary context, has no CUDA/Vulkan zero-copy interop, and reads the result back to CPU memory. CUDA is not provided on macOS; device pointers and stream state are valid only for the negotiated render action/sequence lifetime. Real-device tests remain opt-in through `QUERCUS_CUDA_TESTS=1`.
- **OpenCL buffers** are opt-in with `QUERCUS_OFX_OPENCL=1` before host initialization. Linux, Windows and macOS use the platform loader. Verified with NVIDIA on Linux. One GPU context and in-order queue serve the process. The host advertises buffer support and the v1 program suite only after setup. Programs build with `-cl-std=CL1.1`, with 16 cached source entries per context. Release the returned program reference after use.
- Plugins receive `cl_mem` in `OfxImagePropData` with the negotiated packed RGBA, RGB or Alpha samples and row stride. Transfers use host staging. GL and CUDA take precedence. Failed ordinary frames can retry on CPU if permitted. Ordered renders fail without replay. OpenCL image objects and Metal remain unavailable.
- The OFX library test `opencl_negotiation_and_frame` checks CPU fallback by default. Set both `QUERCUS_OFX_OPENCL=1` and `QUERCUS_TEST_REQUIRE_OPENCL=1` to require GPU execution.
- **Colour management (ofxColour)**: host/instance/clip properties are set, and `GetOutputColourspace` is implemented (`src/instance.rs:893-970`). This crate records the negotiated space; pixel conversion is outside the OFX host layer.

## 8. Interact and Draw

- Overlay interacts (V1 OpenGL and V2 Draw) are implemented; the host sends describe/create/draw/pen/key/focus/destroy actions.
- `drawText` uses plain, monochrome 10 pt labels in a current GL viewport (1024 UTF-8 bytes, up to 8192 × 512 pixels). Baseline positioning is approximate. Translucent labels return Unsupported.
- Forward each OS auto-repeat as a key down. The interact sends KeyRepeat until key up or focus loss.
- Viewport size is exposed as the vendor-prefixed `QuercusOfxInteractPropViewportSize` extension.
- Parameter controls and overlays share draw and event dispatch (see §4.3).

## 9. Auxiliary suites

| Suite | Status | Notes |
| --- | --- | --- |
| `OfxPropertySuite` | Partial | Reset restores definition values and dimensions. Undefined reset returns Unsupported. Read-only properties are not enforced. |
| `OfxMemorySuite` | Full | 16-byte alignment, ledger-backed frees |
| `OfxMultiThreadSuite` | Full | After the ABI-1 fix |
| `OfxMessageSuite` v1/v2 | Full | Persistent messages implemented |
| `OfxProgressSuite` v1/v2 | Full | |
| `OfxTimeLineSuite` | Supported | After attaching a viewer, poll once to enable seeks. Snapshot-only clients return Unsupported. gotoTime updates the active viewer snapshot and queues a seek in seconds for quercus_ofx_take_viewer_seek. Call quercus_ofx_clear_viewer on detach. Headless and render calls return Unsupported. |
| `OfxDialogSuite` | V1/V2, optional | Bind with `quercus_ofx_dialog_bind` before scanning, then call `quercus_ofx_dialog_pump` in the UI loop. V1 uses the current effect action. V2 uses the explicit effect handle. Headless processes omit the suite. |
| `OfxOpenCLProgramSuite` | Supported | Opt-in, requires GPU queue |
| `OfxImageEffectOpenGLRenderSuite` | Full | See §7 |
| `OfxInteractSuite` | Full | |
| `OfxDrawSuite` | Partial | Opaque labels |
| `OfxParametricParameterSuite` | Full | |

## 10. Prioritized remediation

**P0 — wrong output for conforming plug-ins**

1. Random temporal access is implemented.
2. Clip instance metadata is implemented (see §5).
3. Spatial requests are supported by the CPU driver (see §6).

**P1 — missing capability that is currently advertised or commonly used**

5. Custom parameter controls are implemented (see §4.3).
6. Explicit ordered sequences are supported (see §6.3).
7. Temporal access is implemented.
8. Extend retimer region negotiation to variable-size source frames.
9. CPU images carry the negotiated PAR.

**P2 — feature breadth**

10. Native non-Float GL textures.
13. Metal rendering.
SingleInstance creation returns kOfxStatErrExists for a second live instance. Obsolete descriptors are hidden from enumeration and remain available by identifier for existing projects.

## 11. Issue tracking

The functional gaps above are tracked in the upstream repository:

| Gap | Issue |
| --- | --- |
| Random temporal access / `GetFramesNeeded` implemented | [#32](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/32) |
| Clip instance metadata implemented | [#33](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/33) |
| Project metadata / `GetTimeDomain` | Implemented for [#34](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/34) |
| Tiles / multi-resolution / multiple-clip PAR / RoI | [#35](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/35) |
| Sequential render requirement | [#36](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/36) |
| Custom parameter interacts | [#37](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/37) |
| Lifecycle actions | Implemented for [#38](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/38) |
| Retimer context | Implemented for [#39](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/39) |
| Byte/Short/Half pixel depths | Implemented for [#40](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/40) |
| `KeyRepeat` / `drawText` | Implemented for [#41](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/41) |
| OpenCL render / `OfxOpenCLProgramSuite` | Buffer support for [#42](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/42) |
| `propReset`, `gotoTime`, `SingleInstance`/`Obsolete`, Bytes | See [#43](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/43) |
| Field rendering / draft-interactive flags / multi-view | Single-view implementation for [#44](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/44) |
| CUDA / Metal render suites | [#7](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/7), [#8](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/8) |
| Dynamic parameter properties and advanced track behavior | [#9](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/9) |
| Tracker and paint contexts | [#10](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/10) |
| Optional mask lifecycle and tests | [#5](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/5), [#14](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/14), [#15](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/15) |
| Third-party compatibility validation | [#11](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/11) |

## 12. References

- OpenFX 1.5.1: §1.2 (loading), §1.4 (actions), §1.11-1.13 (images/clips/rendering), §1.14 (interacts), §1.18 (suites), §1.19 (properties), §1.21 (action/property index).
- Code: `crates/quercus-ofx-plugin/src/host.rs`, `instance.rs`, `clip.rs`, `render_driver.rs`, `suites/*.rs`, `node_factory.rs`, `param.rs`.
- `ofxs` validation and getters: `Support/Library/ofxsPropertyValidation.cpp:437-463`, `Support/Library/ofxsImageEffect.cpp:1014-1135`.
