# OpenFX Host Functional Coverage

This document records how much of the OpenFX 1.5.1 image-effect protocol the Quercus host implements, as opposed to whether the binary interface matches. The ABI itself is audited separately in [ofx-abi-audit.md](ofx-abi-audit.md); this document is about behaviour: which actions, properties, parameter features and capabilities are actually supported.

| Item | Value |
| --- | --- |
| Audit date | 2026-11-30 |
| Engine revision | `e42b20b` (workspace `0.7.2`) |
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

1. **Random temporal access is advertised but not implemented.** The host declares `kOfxImageEffectPropTemporalClipAccess = 1` (`src/host.rs:1687`), but `clipGetImage` ignores its `time` argument (`src/clip.rs:260`), the `GetFramesNeeded` action is never sent, and `ClipInstance::frame_range` returns an error (`src/clip.rs:475-483`). Any temporal plug-in (retimer, degrainer, frame hold, time offset) gets the current frame for every requested time.
2. **Project metadata is hard-coded.** Every instance reports a 1920×1080 project at 24 fps with a 1-second duration (`src/host.rs:1758-1772`). Nothing updates these values from the actual project. Plug-ins that derive time or geometry from the instance see the wrong project.
3. **The clip instance property set is incomplete.** Seven properties that `ofxs` validates and reads on every clip are never written by the host (frame rate, frame range, unmapped values, continuous samples). `ofxs` getters such as `Clip::getFrameRate()` and `Clip::getFrameRange()` read without defaults, so they throw for these clips.
4. **Several host capability flags overshoot the implementation**: tiles, multi-resolution and multiple clip PARs are advertised, while clip regions fail, render scale is pinned to 1 and CPU images always report PAR 1.0.
5. **Custom parameter interacts are advertised but never created.** `kOfxParamHostPropSupportsCustomInteract = 1` (`src/host.rs:1682`), yet only overlay interacts are instantiated; `kOfxParamPropInteractV1` is only pre-set to null (`src/param.rs:536`) and never consumed.
6. **Several lifecycle actions are never sent**: `kOfxActionUnload`, `kOfxActionPurgeCaches`, `kOfxActionSyncPrivateData`, `kOfxActionBeginInstanceChanged`, `kOfxActionEndInstanceChanged`, `kOfxActionBeginInstanceEdit`, `kOfxActionEndInstanceEdit`.

## 2. Capability advertisement vs. implementation

| Host property | Declared | Actual behaviour | Risk |
| --- | --- | --- | --- |
| `kOfxImageEffectPropTemporalClipAccess` | `1` (`src/host.rs:1687`) | `clipGetImage` ignores `time`; no `GetFramesNeeded`; clip frame range unavailable | **High** — wrong frames for temporal effects |
| `kOfxImageEffectPropSupportsMultiResolution` | `1` (`src/host.rs:1688`) | Render scale is pinned to 1 in the production driver (`src/render_driver.rs:433/469/491/512`); input fetch ignores scale (`src/clip.rs:260`) | Medium — proxy/multi-res rendering not available |
| `kOfxImageEffectPropSupportsTiles` | `1` (`src/host.rs:1689`) | `clipGetImage` with a region returns `kOfxStatFailed` for input clips (`src/clip.rs:261-265`); render window is always the full frame (`src/render_driver.rs:402-407`) | Medium — tiled fetches fail |
| `kOfxImageEffectPropSupportsMultipleClipPARs` | `1` (`src/host.rs:1690`) | CPU images hard-code `OfxImagePropPixelAspectRatio = 1.0` (`src/image.rs:317`) even when the clip negotiated another PAR | Medium — wrong geometry for anamorphic clips |
| `kOfxParamHostPropSupportsCustomInteract` | `1` (`src/host.rs:1682`) | Only overlay interacts are created; custom parameter UIs are not | **High** — custom-parameter plug-ins get no UI |
| `kOfxImageEffectPropSupportsOverlays` | `1` | Overlay interacts and the Draw suite are implemented | OK |
| `kOfxImageEffectPropOpenGLRenderSupported` | `"true"` (`src/host.rs:1728`) | GL render path exists on all three supported platforms | OK (platform-dependent) |
| `kOfxImageEffectPropRenderQualityDraft` | `1` (`src/host.rs:1709`) | Render in-args always pass `0` (`src/instance.rs:693`) | Low — capability unused |
| `kOfxParamHostPropSupportsStrChoice` | `1` (`src/host.rs:1677`) | `StrChoice` is implemented and advertised | OK |
| `kOfxImageEffectPropSetableFrameRate` | `0` | Plug-ins cannot change the output frame rate | Limitation (retimers) |
| `kOfxImageEffectPropSetableFielding` | `0` | No field output control | Limitation |
| `kOfxImageEffectPropSupportsMultipleClipDepths` | `0` | Consistent: the pipeline is float-only | OK |

## 3. Action coverage

### 3.1 Core and lifecycle actions

| Action | Status | Notes |
| --- | --- | --- |
| `kOfxActionLoad` | Full | Called after `setHost` |
| `kOfxActionDescribe` | Full | |
| `kOfxActionDescribeInContext` | Full | |
| `kOfxActionCreateInstance` | Full | |
| `kOfxActionDestroyInstance` | Full | |
| `kOfxActionInstanceChanged` | Full | Begin/End brackets, null `outArgs`, user/plugin/time reasons; Undo/Redo/Load notify changed parameters |
| `kOfxActionBeginInstanceChanged` | Missing | Plug-ins cannot bracket a batch of changes |
| `kOfxActionEndInstanceChanged` | Missing | |
| `kOfxActionBeginInstanceEdit` | Missing | No edit brackets for undo grouping |
| `kOfxActionEndInstanceEdit` | Missing | |
| `kOfxActionPurgeCaches` | Missing | Plug-in caches are never asked to shrink |
| `kOfxActionSyncPrivateData` | Missing | Private data is never synced before save |
| `kOfxActionUnload` | Missing | `unload_all` marks plug-ins dead and `dlclose`s them without sending Unload (`src/host.rs:1253-1268`) |
| `kOfxActionDialog` | Missing | No `OfxDialogSuite` (see §9) |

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
| `kOfxImageEffectActionGetFramesNeeded` | Missing | Not implemented; temporal access cannot work correctly |
| `kOfxImageEffectActionGetTimeDomain` | Missing | Effect duration stays at the hard-coded 1 second |
| `kOfxImageEffectActionGetOutputColourspace` | Full | ofxColour path |
| `kOfxActionOpenGLContextAttached` | Full | Called around GL renders (`src/instance.rs:836`) |
| `kOfxActionOpenGLContextDetached` | Full | Called around GL renders (`src/instance.rs:860`) |

Contexts: the loader keeps only Filter, Generator, Transition and General (`src/host.rs:1193-1199`), matching the host's supported-context declaration (`src/host.rs:1669-1672`). **Paint and Retimer are not supported**; plug-ins that declare only those contexts are dropped at load.

### 3.3 Interact actions

| Action | Status | Notes |
| --- | --- | --- |
| `kOfxActionDescribeInteract` | Full | Sent through the aliased generic `kOfxActionDescribe` |
| `kOfxActionCreateInstanceInteract` | Full | Aliased generic `kOfxActionCreateInstance` |
| `kOfxActionDestroyInstanceInteract` | Full | Aliased generic `kOfxActionDestroyInstance` |
| `kOfxInteractActionDraw` | Partial | Draw suite `drawText` is unsupported (§7) |
| `kOfxInteractActionPenMotion` / `PenDown` / `PenUp` | Full | |
| `kOfxInteractActionKeyDown` / `KeyUp` | Full | |
| `kOfxInteractActionKeyRepeat` | Missing | Not defined or sent |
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
| Custom | Partial | Value stored as binary; no custom GUI (see §4.3) |
| Bytes | Partial | Value stored; no variadic get/set |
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
- Worker instances are isolated by `(type_id, instance_key)`; main-process and worker renders
  agree for animated values across random seek and crash/retry, and `quercus-worker` provides
  the executable used by process-level regression tests.
- **Overlay interacts** are implemented (`Instance::new_interact`, `src/instance.rs:1244-1290`).
- **Custom parameter interacts** (`kOfxParamPropInteractV1`) are **not** implemented: the property is only pre-set to null (`src/param.rs:536`), and nothing reads the plug-in's value to construct an interact. This contradicts the advertised `kOfxParamHostPropSupportsCustomInteract = 1`.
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
| `kOfxImageClipPropUnmappedPixelDepth` / `UnmappedComponents` | **No** | `Clip::getUnmappedPixelDepth()` throws |
| `kOfxImageEffectPropPreMultiplication` | Yes (after prefs) | — |
| `kOfxImageClipPropFieldOrder` | Yes | — |
| `kOfxImageEffectPropTemporalClipAccess` / `Optional` / `IsMask` / `SupportsTiles` / `Connected` | Yes | — |
| `kOfxImageClipPropContinuousSamples` | **No** | `Clip::hasContinuousSamples()` throws |
| `kOfxImagePropPixelAspectRatio` | Yes (after prefs) | CPU images still report 1.0 |
| `kOfxImageEffectPropFrameRate` | **No** | `Clip::getFrameRate()` throws |
| `kOfxImageEffectPropFrameRange` | **No** | `Clip::getFrameRange()` throws; `ClipInstance::frame_range()` returns an error (`src/clip.rs:475-483`) |
| `kOfxImageEffectPropUnmappedFrameRate` / `UnmappedFrameRange` | **No** | Corresponding getters throw |

The missing entries only produce log lines during `ofxs` validation, but the corresponding getters (`getFrameRate`, `getFrameRange`, `getUnmappedFrameRate`, `getUnmappedFrameRange`, `getUnmappedPixelDepth`, `getUnmappedComponents`, `hasContinuousSamples`) read them without defaults, so a plug-in that calls one of them throws and typically reports a missing host feature.

### 5.2 Time and space

- `clipGetImage(time, region)` ignores `time` and rejects non-NULL `region` for input clips (`src/clip.rs:256-265`).
- Input images are always allocated at `0,0..width,height` (`src/clip.rs:292-300`); project offsets and negative bounds are not represented.
- The region of definition is stored in a single slot per clip; `set_region_of_definition` ignores its `time` argument (`src/clip.rs:162-173`), so time-varying RoDs collapse to the last write.
- `set_input_texture` also ignores `time` (`src/clip.rs:176-190`): one texture per clip, not a frame-indexed cache.
- Clip preferences are re-negotiated on every render, so `ClipPreferencesSlaveParam` has no practical effect.

### 5.3 Images

Image handles carry the full required property set (`Data`, `RowBytes`, `Bounds`, `RoD`, `Components`, `PixelDepth`, `PreMultiplication`, `Field`, `PAR`, `UniqueIdentifier`, `RenderScale`) — see `src/image.rs:278-340`. Two caveats:

- `OfxImagePropPixelAspectRatio` is hard-coded to 1.0 on the CPU path.
- All images are float RGBA/RGB/Alpha; the source texture is converted to F32 on fetch (`src/clip.rs:269-340`).

## 6. Rendering pipeline

### 6.1 Project metadata

`init_instance_props` writes fixed values (`src/host.rs:1758-1772`): project size and extent 1920×1080, offset 0,0, PAR 1.0, effect duration 1.0 s, frame rate 24, interactive 0. Neither the project nor the composition updates them. Consequences:

- Generators size themselves from a 1920×1080 project even when rendering 4K.
- Time-to-frame conversion inside plug-ins assumes 24 fps.
- Transitions and duration-driven effects see a 1-second effect.

### 6.2 Render request

`render_in_args` (`src/instance.rs:656-668`) supplies `kOfxPropTime`, `kOfxImageEffectPropRenderScale`, `kOfxImageEffectPropRenderWindow`, `kOfxImageEffectPropFieldToRender`, sequential/interactive/draft status, and `kOfxImageEffectPropOpenGLEnabled` on the GL path. In production:

- render scale is always `1,1` (`src/render_driver.rs:433`);
- the render window is always the full frame (`src/render_driver.rs:402-407`);
- `kOfxImageEffectPropFieldToRender` is always `OfxFieldNone` (field rendering is not implemented);
- interactive and draft status are always `0`;
- the render output is allocated full-frame; sub-window rendering is not exercised.

### 6.3 Sequence and sequential rendering

- `BeginSequenceRender`/`EndSequenceRender` are called with a frame range and step 1.
- `BeginSequenceRender` declares `kOfxImageEffectPropSequentialRenderStatus = 1` (`src/instance.rs:1116`), but each per-frame `Render` declares `0` (`src/instance.rs:691`). A plug-in that checks the per-frame status sees an inconsistent picture.
- A plug-in's own `kOfxImageEffectInstancePropSequentialRender` requirement is never read; the host may render frames in any order. Temporal plug-ins that require sequential rendering can produce wrong results.
- Host-frame threading is not performed even though `kOfxImageEffectPluginPropHostFrameThreading` defaults to 1 (performance only).

### 6.4 Pixel formats and fields

- Host-supported pixel depths: `OfxBitDepthFloat` only (`src/host.rs:1646-1651`). Plug-ins that support only byte/short/half depths will typically decline to load when they check the host description.
- Supported components: RGBA, RGB, Alpha.
- Field rendering is not implemented: fielding is advertised as non-settable, field extraction is not performed, and every image/clip is progressive.

### 6.5 Multi-view

The host renders a single view. Interacts are drawn once with one viewport/pixel scale; the multi-view interact semantics of §1.14 are not implemented.

## 7. GPU and colour

- **OpenGL**: `OfxImageEffectOpenGLRenderSuiteV1` is implemented, with `clipLoadTexture`, `clipFreeTexture` and `flushResources`; GL context attach/detach actions are sent; the host advertises `OpenGLRenderSupported = "true"`.
- **GL `format`**: the suite accepts NULL and `OfxBitDepthFloat`; other standardized depths return `kOfxStatErrUnsupported`, and unknown names return `kOfxStatErrValue`.
- **Metal / CUDA / OpenCL**: not implemented and not advertised. `OfxOpenCLProgramSuiteV1` is not provided.
- **Colour management (ofxColour)**: host/instance/clip properties are set, and `GetOutputColourspace` is implemented (`src/instance.rs:893-970`). This crate records the negotiated space; pixel conversion is outside the OFX host layer.

## 8. Interact and Draw

- Overlay interacts (V1 OpenGL and V2 Draw) are implemented; the host sends describe/create/draw/pen/key/focus/destroy actions.
- `OfxDrawSuiteV1` implements `getColour`, `setColour`, `setLineWidth`, `setLineStipple`, `draw`; `drawText` returns `kOfxStatErrUnsupported` because there is no font rasterizer (`src/suites/draw.rs:48-52`, `:487-504`).
- `KeyRepeat` is not sent.
- Viewport size is exposed as the vendor-prefixed `QuercusOfxInteractPropViewportSize` extension.
- Custom parameter interacts are missing (see §4.3).

## 9. Auxiliary suites

| Suite | Status | Notes |
| --- | --- | --- |
| `OfxPropertySuite` | Partial | `propReset` returns `kOfxStatErrUnsupported` (`src/suites/property.rs:1059-1070`); read-only properties are not enforced |
| `OfxMemorySuite` | Full | 16-byte alignment, ledger-backed frees |
| `OfxMultiThreadSuite` | Full | After the ABI-1 fix |
| `OfxMessageSuite` v1/v2 | Full | Persistent messages implemented |
| `OfxProgressSuite` v1/v2 | Full | |
| `OfxTimeLineSuite` | Partial | `getTime`/`getTimeBounds` work; `gotoTime` is an explicit no-op (`src/suites/timeline.rs:25-27`) |
| `OfxDialogSuite` | Missing | Not provided; `RequestDialog`/`NotifyRedrawPending` unavailable |
| `OfxOpenCLProgramSuite` | Missing | Not advertised |
| `OfxImageEffectOpenGLRenderSuite` | Full | See §7 |
| `OfxInteractSuite` | Full | |
| `OfxDrawSuite` | Partial | `drawText` unsupported |
| `OfxParametricParameterSuite` | Full | |

## 10. Prioritized remediation

**P0 — wrong output for conforming plug-ins**

1. Either implement random temporal access (`time`-keyed clip fetches, `GetFramesNeeded`, clip frame rate/range) or set `kOfxImageEffectPropTemporalClipAccess = 0` so temporal plug-ins decline to load instead of producing wrong frames.
2. Populate instance metadata from the real project/composition before rendering (size, offset, extent, PAR, frame rate, duration), or explicitly document the supported fixed format and reject others.
3. Write the missing clip instance properties (`FrameRate`, `FrameRange`, `UnmappedFrameRate`, `UnmappedFrameRange`, `UnmappedPixelDepth`, `UnmappedComponents`, `ContinuousSamples`) and derive them from the render job.
4. Stop advertising tiles, multi-resolution and multiple clip PARs until regions, render scale and PAR are actually honoured.

**P1 — missing capability that is currently advertised or commonly used**

5. Implement custom parameter interacts (or set `kOfxParamHostPropSupportsCustomInteract = 0`).
6. Honour `kOfxImageEffectInstancePropSequentialRender` and make `Render` status consistent with `BeginSequenceRender`.
7. Send the lifecycle actions: `Unload` at shutdown, `PurgeCaches` on cache eviction, `SyncPrivateData` before save, `Begin/EndInstanceChanged` around batches, `Begin/EndInstanceEdit` around interactive edits.
8. Add `GetTimeDomain` and `GetFramesNeeded`.
9. Support the Paint and Retimer contexts (or document the narrower context set as a product limitation).
10. Make CPU images carry the negotiated PAR.

**P2 — feature breadth**

11. Byte/Short/Half pixel-depth support.
12. `KeyRepeat`.
13. `drawText`.
14. Dialog and OpenCL program suites; Metal/CUDA/OpenCL rendering.
15. `propReset`, functional `gotoTime`, `SingleInstance`/`Obsolete` handling.

## 11. Issue tracking

The functional gaps above are tracked in the upstream repository:

| Gap | Issue |
| --- | --- |
| Random temporal access / `GetFramesNeeded` | [#32](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/32) |
| Clip instance metadata | [#33](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/33) |
| Project metadata / `GetTimeDomain` | [#34](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/34) |
| Tiles / multi-resolution / multiple-clip PAR / RoI | [#35](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/35) |
| Sequential render requirement | [#36](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/36) |
| Custom parameter interacts | [#37](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/37) |
| Lifecycle actions | [#38](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/38) |
| Retimer context | [#39](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/39) |
| Byte/Short/Half pixel depths | [#40](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/40) |
| `KeyRepeat` / `drawText` | [#41](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/41) |
| OpenCL render / `OfxOpenCLProgramSuite` | [#42](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/42) |
| `propReset`, `gotoTime`, `SingleInstance`/`Obsolete`, Dialog, Bytes | [#43](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/43) |
| Field rendering / draft-interactive flags / multi-view | [#44](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/44) |
| CUDA / Metal render suites | [#7](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/7), [#8](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/8) |
| Dynamic parameter properties and advanced track behavior | [#9](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/9) |
| Tracker and paint contexts | [#10](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/10) |
| Optional mask lifecycle and tests | [#5](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/5), [#14](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/14), [#15](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/15) |
| Third-party compatibility validation | [#11](https://github.com/OakVideoEditorCommunity/quercus-engine/issues/11) |

## 12. References

- OpenFX 1.5.1: §1.2 (loading), §1.4 (actions), §1.11-1.13 (images/clips/rendering), §1.14 (interacts), §1.18 (suites), §1.19 (properties), §1.21 (action/property index).
- Code: `crates/quercus-ofx-plugin/src/host.rs`, `instance.rs`, `clip.rs`, `render_driver.rs`, `suites/*.rs`, `node_factory.rs`, `param.rs`.
- `ofxs` validation and getters: `Support/Library/ofxsPropertyValidation.cpp:437-463`, `Support/Library/ofxsImageEffect.cpp:1014-1135`.
