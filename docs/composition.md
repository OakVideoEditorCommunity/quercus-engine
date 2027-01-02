# Standalone 2D compositions (v1)

A composition is an immutable snapshot. Edit the JSON in the host, load a
replacement and swap handles after validation. Save returns a normalized UTF-8
document including nested scenes. Media stays external. This format is
independent of sequence project files and does not alter timeline playback.

## Media playback and export

Load a v1 snapshot and create a player with a UTF-8 JSON dictionary such as
`{"title":"/approved/title.png","clip":"/approved/take.mp4"}`. Media names
are opaque identifiers. Only bind local files explicitly chosen by the host.
Use separate players for preview and export and run decoding off the UI thread.
A player retains its document. After an edit or relink, replace the player to
invalidate its cache. Playback decodes the first video stream, resizes it to
the declared layer dimensions and selects the shared wgpu device when available.

| Operation | Rust SDK | Quercus.NET |
| --- | --- | --- |
| Open player | `Composition::player` | `Composition.CreatePlayer` |
| Sample | `Player::preview([num, den], divider)` | `CompositionPlayer.Render(num, den, span, divider)` |
| Active compositor | `Player::backend()` | `CompositionPlayer.Backend` |
| Stereo preview | `Player::audio(start, buffer)` | `CompositionPlayer.Audio(start, buffer)` |
| Deliver MP4 | `start_export`, `advance`, `cancel` | `ExportVideo` with cancellation and progress |
| Read binary AE data | `composition::import_aep` | `Composition.ImportAep` |

Dividers 1, 2, 4 and 8 round each dimension up. Allocate
`PreviewBytes(divider)` bytes for .NET. The cache budget (0–1024 MiB) is
shared by completed previews, the latest scene-linear canvas and device-local
source buffers. Up to one third (128 MiB maximum) is reserved on GPU players
for immutable vector and artwork sources and eligible native effect stacks. Keys cover content and, for vector
nodes, raster size and animation time when applicable. Replacing the scene
invalidates the final canvas and delivery frames. Matching source nodes and deterministic stacks on solid or shared artwork
can survive replacement. Animated, routed and plugin stacks bypass that cache. Zero disables all three caches. The engine owns the shared footage cache. Decoder memory,
the current render, lazy artwork and the encoder are separate. For exact
color management or other stream selection use the raw frame workflow.

The export path must be a **new** .mp4 file on a filesystem supporting hard
links. The encoder writes a temporary sibling, flushes it and publishes the
completed file without overwriting an existing destination. Dropping the
player or cancelling between frames removes the partial file. H.264 output
is full size, even dimensions, black behind transparency. The
positive frame rate is supplied as a fraction up to 240 fps. Output contains
ceil(duration × fps) frames, starting at zero.

C callers own the reference returned by `quercus_composition_player_new`.
For `quercus_composition_player_copy`, pass denominator zero to read the last
error as UTF-8 bytes. A null destination queries capacity. For
`quercus_composition_player_export`, action 0 takes the output path and fps
and returns the total. Action 1 returns the remaining count after one frame.
Action 2 cancels. Negative results signal an error. Release the player with
`quercus_composition_player_release`.

See [read-only AEP import](aep-import.md) for the report and compatibility limits.

## Raw frame workflow

1. Load a document with Rust `composition::Composition::load`, C
   `quercus_composition_load` or .NET `Quercus.Composition.Load`.
2. Plan at a rational timestamp. At half a second pass [1,2]. The result
   looks like `{"size":[1920,1080],"frames":[{"name":"title","time":[1,2],"size":[640,80]}]}`.
3. Decode or generate each requested image in order, including repeated names.
   Supply exactly the concatenated, top-down, tightly packed straight RGBA8
   bytes. The host chooses how to handle out-of-range media times. Use an
   empty buffer for a scene with no media. Plan and render must use the same
   document and time.
4. Render returns the canvas in the same pixel format. All sources must
   already be in the same working color space. The CPU path uses alpha-aware bilinear
   sampling at pixel centers and rounds to 8 bits after each layer.

For C, copy operations 0, 1 and 2 select save, plan and render respectively.
Use a null destination to query byte length, then provide that capacity.
Short buffers are untouched. A render size query only returns canvas capacity.
Check the second call too. Zero means failure. JSON excludes a trailing NUL.
Keep input and destination separate. Balance each load or add_ref with release.

## Document

```json
{
  "version": 1,
  "root": {
    "size": [1920,1080],
    "duration": [5,1],
    "layers": [
      {"id":1,"source":{"solid":{"size":[1920,1080],"rgba":[20,30,40,255]}}},
      {"id":2,"source":"null","curves":{"x":[
        {"time":[0,1],"value":0,"mode":"bezier","outgoing":[0.4,0]},
        {"time":[1,1],"value":640,"mode":"bezier","incoming":[-0.4,0]}
      ]}},
      {"id":3,"parent":2,"source":{"media":{"name":"title","size":[640,80]}}}
    ]
  }
}
```

- Sizes are positive integer pixel pairs. Times are signed 32-bit numerator
  and positive 32-bit denominator in seconds. Duration is positive. Sample
  from zero inclusive to duration exclusive.
- Layers paint in array order with unique unsigned 64-bit IDs per scene.
  Optional name is retained when saving. Optional fields default to enabled true, start and source_in zero, end at
  scene duration. Each span is half-open. Source time equals scene time
  minus start plus source_in. Animation ignores source_in.
- A source can also be `{"comp":<scene>}` with a complete inline scene in the
  same shape as root. Outside its duration it contributes transparent pixels.
  A parent ID may refer to any layer in the same scene. Cycles are rejected. Parent transforms apply even
  while hidden. Opacity is local. Null layers only supply transforms.
- Curves accept x, y, anchor_x, anchor_y (pixels), scale_x, scale_y (ratios),
  rotation (clockwise degrees) and opacity (clamped to 0 through 1).
  Defaults are zero except unit scale and opacity. Apply negative anchor,
  scale, rotation, position, then parent. Keys are strictly increasing in
  layer-local time. Mode is linear by default, hold or bezier. Incoming and
  outgoing handles are [seconds offset, value offset] from the key.
- A source may be `{"ellipse":{"size":[80,80],"rgba":[120,80,255,255]}}`
  or `{"text":{"size":[640,100],"text":"Oak","font":"Sans","points":32,"rgba":[255,255,255,255]}}`.
  Text uses the Quercus text engine. Font is optional and results depend on
  installed fonts. Artwork is cached on first use, with a 256 MiB budget
  across nested scenes.
- Additional curves are source_time (absolute seconds, overriding source_in),
  exposure (−16 to 16 stops), saturation (0–8, default 1) and blur (box
  radius in source pixels, 0–128). Exposure and saturation precede blur.
- Legacy byte blends are normal, multiply, screen and add. GPU modes are listed below. Optional matte consumes
  the immediately preceding layer as a canvas-space mask and hides it from
  the main stack. Use alpha, inverted_alpha, luma or inverted_luma. Luma uses
  linear AP1 luminance on GPU (Rec.709 weights in legacy CPU mode),
  multiplied by alpha and bounded to coverage before inversion.
- Limits are 4096 layers per scene, 12 nested levels, 16,777,216 pixels per
  image and a conservative 384 MiB ancestor frame budget. Plan discards
  inactive layers. Transparent or offscreen active media may still be requested.

## Composition backend

The host uses the existing player calls. The JSON fields described below
require no C ABI change. A host can query the active adapter with
`quercus_composition_player_backend`. Set `QUERCUS_COMPOSITION_BACKEND=cpu`
before creating players to force the reference backend.

| Stage | Reused Quercus implementation | Composition responsibility |
| --- | --- | --- |
| Video and stills | `eval::render_footage_frame` and its CPU staging variant, shared decoder sessions and frame cache | Resolve approved names, select stream and requested preview size |
| Seeking and sampling | `KeyframeTrack::value_at`, rational time and footage requests | Map layer-local time, parent transforms and source_time, cache finished frames by time, resolution and output encoding |
| Artwork | Text engine, Shape and Unpremult shader jobs | Layout bounds, compound paths and CPU fallback |
| Effects | Node factory, `RenderEvalHooks`, shader pipeline cache and montage plugin executor | Bind layer inputs and bridge straight linear float buffers to float textures |
| Sound | Codec audio retrieval and the Volume and Pan nodes | Mix layer spans on a common sample grid |
| Delivery | Codec encoder factory, H.264 and AAC | Step over standalone scene frames, report progress and publish a new file after flush |

The existing timeline ExportTask expects a viewer node and depends on the
render crate. The independent player accepts a scene snapshot and offers
stepped delivery. The host supplies the playback clock and schedules seeks.

GPU composition uses straight scene-linear ACEScg RGBA F32 buffers. Media
already enters in the engine working space. Solid and raster artwork colors
are sRGB, converted on input. Masks are coverage. Sampling and associated
effects multiply by alpha in linear light. Nested scenes, exposure, blur,
matte and native effects stay in float until the root output transform.
Text, vector rasterization and mask coverage still originate as byte rasters.
The GPU storage binding limit also applies to each 16-byte-per-pixel surface.
The legacy raw RGBA8 render function and CPU reference retain byte semantics.
An error on a GPU player no longer silently retries in byte space.

For `quercus_composition_player_copy`, the low byte of divider selects 1, 2,
4 or 8. The default returns straight sRGB RGBA8. OR with 0x100 for sRGB F32
or 0x200 for BT.2020 PQ F32 (GPU only). These display targets composite RGB
on black before transfer, and ignore alpha at presentation. Query the byte
count with the same flags. The .NET wrapper exposes RenderDisplay. The
native GPU export path separately packs F32 delivery samples directly
for the encoder and does not consume the preview cache.

## Layer controls

- Add `"audio":{"gain_db":-6,"pan":0.25,"mute":false}` to a media layer
  to mix its first audio stream. Use `"source":{"audio":{"name":"voice"}}`
  for an audio-only layer. Nested scene controls apply to their whole mix.
  Start, end and source_in are rounded on the 48 kHz grid. Video time remapping
  does not change audio speed. Gain defaults to 0 dB and pan to center.
  Playback sums channels and clips to ±1. The C function
  `quercus_composition_player_audio` takes a start sample frame and an even
  float count for interleaved stereo (up to ten seconds). MP4 includes AAC
  only when an audio source is enabled.
- Expressions replace a scalar curve at sample time. For example
  `"expressions":{"x":{"add":[{"property":[2,"x"]},{"mul":[{"constant":10},{"sin":"time"}]}]},"opacity":{"loop":2}}`.
  Time is local seconds. Trigonometry uses radians. Available operations
  include add, mul, div, sin, cos, constant, time, value, loop, property, wiggle, loop_out, value_at_time, random and seeded. Loop
  wraps the underlying curve at the supplied period. Property reads another
  raw curve in its own local time, excluding source_time. Links never
  recurse into other expressions. There is no script interpreter.
- Draw paths on solids or clip any source using `masks`. For example
  `"masks":[{"keys":[{"time":[0,1],"vertices":[[0,0,0,0,0,0],[100,0,0,0,0,50],[0,100,50,0,0,0]]}],"feather":2}]`.
  Each vertex stores x, y and relative incoming and outgoing control pairs.
  Ordered keys with matching topology interpolate linearly. Closed paths
  use even-odd fill. Positive stroke width selects an outline and allows
  closed=false. Feather is a box radius. Invert reverses coverage. Masks
  multiply alpha in order after curve effects and before the effect stack.
- Use `"effects":[{"type_id":"invert"},{"type_id":"org.olivevideoeditor.Olive.opacity","params":{"opacity_in":0.5}}]`.
  Entries run in order. Set enabled=false for bypass. Local filters include
  invert, blur (radius), saturation (factor) and exposure (stops). Native
  montage clamp and opacity and installed single-input OpenFX filters use
  F32 RGBA, static numeric params and an optional input name (default Source).
  Plugin errors fail the render. Temporal dependencies and arbitrary node
  graphs are outside this interface. Only load trusted scene documents
  when plugins are registered. AEP import never forwards arbitrary plugin IDs.

## Native effects

The same `effects` array accepts existing factory IDs. The GPU player
evaluates their node defaults, shader variants and iteration counts.
Provide numeric inputs by their original names in `params`, including
0 or 1 for toggles. Set vector and RGBA inputs in `vectors`.

```json
[
  {"type_id":"org.olivevideoeditor.Olive.gamma","params":{"gamma_in":1.2}},
  {"type_id":"org.olivevideoeditor.Olive.stroke","params":{"radius_in":3},
   "vectors":{"color_in":[0.1,0.3,0.8,1]}}
]
```

Supported suffixes after `org.olivevideoeditor.Olive.` are gamma, invert,
saturation, edgedetect, sharpen, mirror, flip, mosaicfilter, dilate, erode,
swirl, whitebalance, wave, ripple, dirblur, blur, chromakey, despill,
stroke, grade, clamp, opacity, dropshadow, threewaycolor, colordifferencekey, colormatrix, colorcorrect, tile, crop, cornerpin, ramp, noise, checkerboard, merge and keymix. Chroma key needs the host's OCIO
configuration. Raw rendering and CPU-only players support the short
filter names plus native clamp and opacity. They report an error for
GPU-only shader IDs. The short invert form preserves alpha. The short
blur form retains the v1 edge and alpha rules.

## Compound vector sources

Use this as the layer's `source`. Shapes paint in order. A shape combines
animated contours with either even-odd or winding fill. Its optional
transform is the six-element affine matrix [a,b,c,d,tx,ty], mapping x to
a·x+c·y+tx and y to b·x+d·y+ty. Contours share mask key and handle syntax.
A stroke can use butt, round or square caps, miter, round or bevel joins,
a miter_limit, and alternating dash lengths with an offset.

```json
{"vector":{"size":[128,128],"shapes":[{
  "contours":[{"keys":[{"time":[0,1],"vertices":[
    [64,8,0,0,0,0],[120,112,0,0,0,0],[8,112,0,0,0,0]
  ]}]}],
  "fill":{"radial":{"center":[64,64],"radius":64,
    "stops":[[0,[255,200,60,255]],[1,[180,20,40,255]]]}},
  "stroke":{"brush":{"solid":[20,20,30,255]},"width":3,
    "cap":"round","join":"round","dash":[8,4]}
}]}}
```

A linear brush takes `from`, `to` and the same sorted stops. A stop pairs
a position in [0,1] with straight RGBA8. The renderer rasterizes paths at
the requested preview resolution.

## Verification

Run `cargo test --locked -p quercus-render --lib composition` and
`cargo test --locked -p quercus-engine-rs --lib composition`. With a native
debug build and runtime libraries on the loader path, run the examples:

```sh
cc -std=c11 -Icrates/quercus-engine/include examples/c/composition.c -Ltarget/debug -lquercus_engine -o target/composition
target/composition
dotnet run --project examples/dotnet/Composition.csproj
```

The C example verifies every pixel of a 1080p frame. The .NET example
includes the source binding from bindings/Quercus.NET and exercises a
media frame, save/load and animated translation.


The .NET example can also exercise the decoder, quarter-size preview,
seeking and MP4 export with a new output path.

```sh
dotnet run --project examples/dotnet/Composition.csproj -- testdata/demo.mp4 /tmp/new-output.mp4
```

## Canvas editing

Operation 3 of quercus_composition_copy and Composition.Transforms in .NET
return an array of [layer ID, matrix] pairs in root paint order. Each 2x3
matrix maps source pixels to composition pixels after applying parents and
expressions at the requested time. This does not decode media. The existing
frame request JSON and ABI signatures are unchanged.

Operation 4 and Composition.Properties return the twelve evaluated scalar
channels per root layer in paint order, including key interpolation and
expressions. Position, scale, anchor and rotation are local to each layer.
Sampling does not request footage or create a player.

### Preview snapshot replacement

Use `quercus_composition_player_replace` (Rust `Player::replace`, .NET
`CompositionPlayer.Replace`) to install a validated composition, authorized
media bindings and a 0–1024 MiB budget on an existing player. GPU pipelines
are retained. Cached frames and open readers are discarded even when paths
match. A failed update or active export leaves the previous snapshot intact.
The C function returns 1 on success and 0 on failure. Serialize size queries
and rendering with replacement on the host. Use zero cache for one-pass export.

## Motion graphics extensions to scene v1

- Operation 5 (Composition.Velocities) returns signed raw rates per second
  in layer order using KeyframeTrack.derivative_at. Driven and unkeyed
  tracks are absent. Undefined derivatives serialize as null. Operation 4
  retains its original shape.
- Scene and layer markers are rational time arrays. Scene work_area is a
  half-open pair of times for playback. Export retains the scene duration.
- A layer with source "adjustment" filters the existing canvas. Optional
  shutter on a regular image layer takes seconds and samples (2 to 32).
  This samples opacity and the entire parent transform chain around the
  frame time. The source image, masks and effect stack use center time.
- GPU blend names in shader order are
  normal, multiply, screen, add, darken, color_burn, linear_burn, darker_color, lighten, color_dodge, linear_dodge, lighter_color, overlay, soft_light, hard_light, linear_light, vivid_light, pin_light, hard_mix, difference, exclusion, subtract, divide, hue, saturation, color, luminosity, dissolve, dancing_dissolve, classic_color_burn, classic_color_dodge, classic_difference, stencil_alpha, stencil_luma, silhouette_alpha, silhouette_luma, alpha_add, luminescent_premul.
  These are engine blend operations in linear AP1, without a claim of
  byte parity to any external application.
- Effects can have curves keyed by numeric parameter ID in params.
  The sources object maps input names to earlier layer IDs. Merge requires
  blend_in. KeyMix also accepts mask_in. The chroma and color difference
  keyers accept core_in and garbage_in. Inputs are post-effect layer images
  before transformation, scaled on GPU to the destination layer. Inactive
  inputs are transparent. Cycles and forward references fail on load.
- Text accepts horizontal `align` (0 left, 1 center, 2 right) and `valign`
  (0 top, 1 middle, 2 bottom) inside the given pixel size. The host can use
  `auto_size` to remember whether edits should update that size. Optional
  `args` substitute numbered placeholders such as %1 using the title generator.
  Weight (1–1000), italic, underline and caption `appearance` share the
  caption layout engine. Stroke and glow use em units. The optional
  `outline_enabled` and `glow_enabled` switches preserve the stored radii.
- Text accepts spacing, leading and the existing captions animation model
  in animator. Duration uses milliseconds. Units are Grapheme, Word or Line.
  Motions are Still, Fade, Slide, Reveal and Highlight. Range is [first,last).
- Each shape accepts ordered operators. Kind is trim, repeat, union, subtract,
  intersect, xor, offset, round, wiggle, pucker, twist or zig_zag. Amount can
  be animated by keys and speed per second. Wiggle uses speed as frequency.
  Trim uses x and amount as start and end percentages. Repeat uses count,
  x/y steps and a rotation in degrees. Geometric operations flatten cubics
  to polylines and require closed contours for boolean and offset operations.
- The high bit of cache_mib (CompositionPlayer.DiskCacheFlag) opts into
  Quercus frameio with a 2 GiB / 2048-frame per-snapshot limit under the
  configured media cache or an absolute OAK_EFFECTS_CACHE_DIR. The low bits
  retain the 0–1024 MiB memory budget. Replacement invalidates both final-frame cache levels.

### Composition graph ports

A visual layer may publish a unique, nonzero u64 `graph_output` distinct from
all layer IDs in its composition. Later layers can read that port via
`"source":{"branch":{"layer":101}}` or by passing 101 in an effect's
`sources` map. Branch port 0 means unplugged. Reading a layer ID directly
in the effect map retains the original pre-transform behavior. Graph ports
carry a canvas-sized GPU image after effects, transform, opacity and matte,
before blending against the background. A branch reads the current composition
time. It does not duplicate sound. Set `node_only` to omit the layer from
direct output while keeping its consumers and adjacent track matte working.
Optional `graph_position` stores editor coordinates [x,y] in graph space.
The composition itself can store the final output card position in `graph_output_position` as [x,y], even with no layers.

### Motion and typography controls

- Layer effects use the existing animation lanes. Additional GPU IDs under
  `org.olivevideoeditor.Olive.` are `tint`, `posterize`, `vignette`, `particles`
  and `perspective`. A perspective plane is applied at the layer transform
  stage, once per layer. Its pivot is the transformed source origin. The
  last visible null carrying a `camera` or `light` controller supplies the
  respective scene controls. Paint order and 2D parenting remain unchanged.
- The camera looks along positive Z. Its position is the null's world XY.
  Focal length and depth use full-resolution pixels. A point light uses
  world XY, depth and intensity. The particle field samples local seconds
  directly, so random access requires no history buffers.
- Text sources can stack up to 16 `selectors`. Each has unit, first, last,
  reverse, smooth, delay, stagger, duration, x, y, rotation, scale, opacity,
  tint and RGBA color. Times are milliseconds. Optional fields are rotate_x,
  rotate_y, depth, blur, path (eight cubic coordinates) and expression.
  The selector expression returns a percentage. In addition to arithmetic
  and noise it accepts text_index (one-based), text_total and selector_value.
  Scale and opacity stack multiplicatively. A selector path uses source
  pixels and is independent of the animation envelope.


## Editing and host queries

A host may attach a `comp_ref` resource ID to a layer with a `source.comp`.
The host resolves resource links and rejects cycles before publishing. Rendering
and audio read the embedded snapshot without consulting a library or opening
another project. Existing inline compositions remain independent.

`quercus_composition_query` takes UTF-8 input (at most 4096 bytes) and emits
UTF-8 JSON. Operation 0 parses one expression with the same allowlist as AEP
import, in unit scale. Operation 1 lists auxiliary image inputs for the supplied
effect type. The implicit main input is excluded. A null output measures bytes.
Zero means unsupported operation or invalid input. No script executes and no
plug-in instance is created. The managed ExpressionService also resolves
layer names and Oak syntax using a caller-supplied context.

For GPU preview sampling, `quercus_composition_player_pixel` accepts coordinates
in the downscaled raster. It returns four straight sRGB bytes from a 1×1 GPU
crop using the normal preview transform. If the canvas was evicted, it is
rendered again. The call never requires a second full RGBA8 display readback.
