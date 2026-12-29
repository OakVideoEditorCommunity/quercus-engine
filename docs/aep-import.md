# Read-only After Effects project import

The native importer accepts binary big-endian RIFX Egg! projects. It works
on bytes without launching After Effects. No expression, script, plugin or
linked asset is executed or opened. The API does not write AEP. AEPX and
other containers are outside this reader.

## Opening a project

Use the Rust SDK function `composition::import_aep`, the source binding
`Quercus.Composition.ImportAep` or `quercus_composition_import_aep` in C.
C returns a byte count, zero for an invalid file or no loadable compositions.
Call first with a null destination, then with a buffer of the returned size.
Both calls must receive the same bytes. The report is UTF-8 JSON.

With the native library on the loader path, the example prints a report
to stdout. Run from the repository root after building the engine.

```sh
dotnet build examples/dotnet/Composition.csproj
dotnet run --no-build --project examples/dotnet/Composition.csproj -- import-aep input.aep
```

1. Present `warnings` and the list of `compositions`. Each entry contains
   id, name, fps, a standalone document and a `referenced` flag. The flag
   tells the host whether another layer refers to that composition. A host
   can offer unreferenced compositions first. Use the item ID to disambiguate
   duplicate names. A rejected composition is listed in warnings.
2. Open the selected `document` with the [composition API](composition.md).
   Retain the import report with the converted scene. The frame rate lives
   on the report entry, so keep it for playback and export.
3. Resolve `assets` by binding name, for example `asset-14`. Never trust
   path_hint as authorization. Ask the host to select or relink files.
4. Edit the converted layers and save the v1 JSON separately. Nested
   compositions expand inline and do not retain shared-edit relationships.

## Fidelity

| Area | Behavior |
| --- | --- |
| Composition | Folders scanned recursively, dimensions, duration, rate and paint order |
| Layers | Solids, media references, precompositions, nulls, visibility, parents, positive stretch and trims |
| Transform | Position including separated dimensions, anchor, scale, Z rotation and opacity |
| Animation | Scalar and spatial keys, hold and linear modes, approximate Bézier timing. Roving, tangent paths and expressions are not reproduced |
| Compositing | Normal, add, multiply, screen and adjacent alpha/luma mattes, including inverted modes |
| Text | UTF-16 story, first recognized font size and simple fill, approximate font and placement |
| Shapes | Experimental static groups, contours, rounded rectangles, ellipses, stars and polygons with fill or stroke. Rotation, scale, group position and anchor are approximated. No parity claim for operators, fractional points, rounded stars or animated styles |
| Masks | First closed Bézier shape, inversion and uniform feather. Initial Add, Subtract and Intersect are supported |
| Effects | RGB invert, static exposure and box approximations of Gaussian Blur 2 and Fast Blur with explicit values. Unknown plugins are omitted with warnings |
| Audio | External WAV layers can be bound as audio. Embedded sound and AE audio effects are omitted |
| Other features | Plugins, cameras, 3D, adjustment effects and reverse stretch are not faithfully reproduced. Unsupported layers may be null placeholders |

These are conversion paths, not a list of pixel-equivalent AE features.
Only a comparison of the entire rendered RGBA buffer against a matching AE
reference can establish an exact frame match. Synthetic fixtures test specific
values and must not be counted as AE-rendered reference frames.

The label and binding list are informational. Conversion is best effort.
Opening a project does not certify frame parity. Inspect warnings and compare
critical frames with a reference before delivery. Inputs are limited to
128 MiB, 500,000 chunks, 48 container levels, and bounded scene expansion.
Scene limits are listed in the composition guide.

## Validation sources

The unit tests construct small, independent chunk fixtures for timing,
animated pixels, UTF-8, odd padding, truncation and bad chunk lengths.
Additional local verification used [lottie-web helperProject.aep](https://github.com/airbnb/lottie-web/blob/master/build/old_parser/helperProject.aep)
and [py-aep sample projects](https://github.com/forticheprod/py-aep/tree/ce835f24ec33ea3a9d7945a116ac19c6b4e3ffdc/samples).
Reference material includes [AEP-Tools format notes](https://github.com/ChenxingM/AEP-Tools/blob/471b0fd8efbcc0a5b4e72db27b373835fbbf6725/docs/aep-format.md)
and [py-aep binary layouts](https://github.com/forticheprod/py-aep/tree/ce835f24ec33ea3a9d7945a116ac19c6b4e3ffdc/src/py_aep/binary).
No third-party projects or parser runtime are bundled.

To repeat the offline fixture check on Linux, set AE_SAMPLES to a local
checkout of the py-aep samples directory with its Git LFS data present.
The validator never downloads fixtures. It loads every converted scene and
checks the original bytes after import. The optional reference flag expects
the following three fixtures. It verifies eight frames across the projects.

```sh
python3 tooling/check_aep_import.py --reference target/debug/libquercus_engine.so \
  "$AE_SAMPLES/models/footage/solid_colors.aep" \
  "$AE_SAMPLES/models/property/keyframe_HOLD.aep" \
  "$AE_SAMPLES/models/property/keyframe_linear_2D_position.aep"
```

### Checking AE-rendered frames

Use `--frames /path/to/manifest.json` with the same checker. Each entry
identifies one project basename and numeric composition ID. Supply a trusted
manifest. Only the optional explicit bindings map authorizes file reads.
The reference must be a full-resolution, straight-alpha RGBA8 byte buffer
from AE in matching color space, with no row padding. The path is relative
to the manifest. One different byte, including transparent RGB, fails the
comparison. Record the AE version, project settings and frame times alongside
the fixtures. A passing frame establishes only that frame.

```json
[{"project":"shot.aep","id":16,"size":[100,100],"time":[1,2],"rgba":"shot.rgba","bindings":{}}]
```
