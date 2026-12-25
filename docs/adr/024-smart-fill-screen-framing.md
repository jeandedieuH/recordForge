# ADR 024: Smart Fill Screen Framing (Follow Cursor)

## Status

Accepted — 2026-12-19. Extends ADR 018 (GPU compositor), ADR 020 (downgrade
reporting) and ADR 023 (camera frame model).

## Context

Recordings keep their captured aspect ratio, while canvases are often vertical
(9:16, 4:5) or square. The screen is always placed with `contain`: the fitted
video sits inside the padded content rect and the canvas background fills the
bars. In camera projects that framing makes room for the camera layout (split
slot, PiP overlay, circle PiP). When the camera is removed, muted, hidden by
the layout lane, or was never recorded, the same `contain` placement leaves a
letterboxed recording floating on a background — the recording "remains as it
was recorded" even though nothing needs the free space.

Zoom segments exist, but they are editing tools: `follow-cursor` zoom only runs
inside authored/suggested segments, never covers the whole timeline by policy,
does not fill a slot edge-to-edge by construction, and is not tied to whether
a camera is on stage.

## Decision

### 1. Smart fill is a screen-framing mode, not a zoom segment

A screen framing pose maps a normalized sub-rect of the source recording onto a
canvas-space destination rect:

```ts
interface ScreenFramingPose {
  source: { x, y, width, height } // normalized [0,1]² of the screen source
  dest: { x, y, width, height }   // canvas px (full canvas, content rect, or split slot)
}
```

- **Fit pose** (legacy): whole source → fitted rect inside the slot, letterboxed
  (`resolveFitPose` matches the exporters' `video_screen_rect`).
- **Fill pose**: a follow-cursor cover crop of the source (aspect = slot aspect,
  clamped inside the source) → the slot rect, edge-to-edge, with **no bars**.
- **Transition**: source and destination blend together without distortion (the
  destination rect lerps; the source crop stays aspect-matched while its scale
  travels in log space from the whole source to the fill crop).

Framing sits **upstream of the zoom stage**: the screen plate becomes the framed
picture, and existing zoom segments (manual, static, follow-cursor, Glass Loupe)
crop the framed picture as usual — they compound on top of the fill. The
auto-generated follow-cursor smart-zoom suggestions (`mode: "follow-cursor"`,
`source !== "manual"`) are superseded inside fill windows because smart fill is
itself a cursor-following camera; user-created zoom segments (`source:
"manual"`), static zooms, and loupes still compound.

### 2. Canvas setting

`TimelineCanvas.screenFraming` (optional; project v1 stays valid):

```ts
screenFraming?: {
  mode: "auto" | "on" | "off"   // default "auto"
  intensity: number              // 1..2, default 1.5
}
```

- `auto` fills whenever the screen would letterbox (source aspect ≠ fitted slot
  aspect, ±0.5%) **and no camera is visible at that moment**. Padding alone does
  not trigger auto (the content rect keeps the canvas aspect).
- `on` / `off` pin the framing. With a visible camera, `on` fills the resolved
  screen slot (full canvas behind a PiP overlay, the split slot in side-by-side);
  the camera placement itself is untouched.
- **Camera-hidden windows switch dynamically**: layout-lane `hidden` segments
  (including silence auto-hide), a muted camera track and "Show camera" off all
  make the camera invisible, so smart fill takes over for exactly those windows
  and hands back when the camera returns. The switch is animated over the lane
  transition's own easing (`hiddenFraction = 1 - opacity/baseOpacity`).
- Absent setting = `auto`: existing camera-less letterboxed projects adopt
  smart fill automatically. The feature is Free; non-16:9 canvases remain
  Pro-gated through `custom-aspect-ratio`.
- Canvas styling: while filling, padding and background are bypassed (the video
  covers its slot completely); canvas border, corner radius and shadow still
  draw on top of the full-bleed video.

### 3. One resolver, shared keyframes

`packages/editor-core/src/screen-framing.ts` is the single pure resolver:

- Eligibility, stage oracle (`fitSlot`, `fillSlot`, `cameraVisible`,
  `hiddenFraction`), auto/on/off progress.
- Deterministic 120 Hz follow-camera simulation: aspect-aware comfort zone
  (`SCREEN_FRAMING_DEADZONE_RATIO = 0.2`), zero-phase pre-filtered two-state
  hysteresis director (`SCREEN_FRAMING_CONFIRM_MS = 100`), critically damped
  pan (`SCREEN_FRAMING_SMOOTH_TIME_S = 0.38`) with progressive urgency near the
  safe margin,
  adaptive zoom `1..intensity` (relaxed after 1.75 s idle, tightened while the
  cursor moves faster than `0.08` source short edges/s, clicks/presses, or
  optional typing times), a **containment guarantee** (the cursor stays inside a
  15% safe inner zone whenever the crop can move; a 2.5 × keyframe-tolerance
  buffer covers interpolation error), cursor-hidden/absent = idle with the last
  resting position, no telemetry = static centred cover-minimum view.
- `buildScreenFramingPlan` thins the simulated poses to sparse keyframe windows
  (2 px RDP in source/canvas px, transition boundaries anchored, a final
  validation pass at output frames and raw samples re-inserts keyframes where
  containment would drift). Windows cover fill and transition spans only; time
  between windows is the legacy fit placement.
- The render plan carries those windows (`RenderPlan.screenFraming`, flat
  keyframes: normalized `sourceX/Y/Width/Height`, canvas `destX/Y/Width/Height`,
  `mode: "fill" | "transition"`). Preview, the FFmpeg compatibility renderer and
  the GPU compositor all evaluate the same keyframes with linear interpolation
  (`evaluateScreenFramingAt` / `evaluate_screen_framing`).

### 4. Renderer implementation

**Preview** (`timeline-view.tsx`, `playback-overlays.tsx`, `custom-cursor-overlay.tsx`):
the video sits in a crop clip positioned at the pose destination; the framing
wrapper maps the source sub-rect onto it; the zoom transform stays on the outer
surface. Cursor and click effects map through the framing pose before the zoom
crop. While framing holds the frame the manual `Video Position (Y)` controls are
retired. Hold `\` (or the toolbar Peek button) temporarily forces the fit pose
("Showing full recording" badge).

**FFmpeg compatibility renderer** (`exports/mod.rs`, `exports/screen_framing.rs`):

- Passes whose base geometry is static are compiled from the native-resolution
  source (no pre-scale) onto a clean pass-local frame grid.
- *Uniform full-canvas fill* passes (the common camera-less case): a `crop@sf`
  filter crops the source to the per-frame even-aligned source rect — x/y
  expressions or a `sendcmd` script with `w/h/x/y` runtime commands when the
  crop moves — then `scale`s to the canvas. Screen geometry is treated as the
  canvas, so the existing zoom stage, background plate, border, corner mask,
  corner patches and shadow stages apply unchanged.
- *Mixed passes* (fit gaps, lane transitions, split-slot fills): the source is
  pinned to absolute time, cropped per frame via `sendcmd`, scaled to the
  interpolated destination rect (`scale=w='expr':h='expr':eval=frame` from the
  merged pose points, capped at 96 points), overlaid onto the canvas background,
  then the zoom stage runs on the canvas-space framed image.
- `sendcmd` detail verified against the pinned FFmpeg 9.0.1 sidecar: crop
  `w/h/x/y` are only reachable through the full filter target `crop@sf`, and the
  `sendcmd` filter must sit *before* the crop in the chain so a command lands on
  its own frame.
- Cursor: `CursorRenderer` maps source points through the framing pose and the
  canvas-space zoom crop for frames inside framing windows; legacy layout windows
  still serve frames between windows.

**GPU compositor** (`exports/gpu/`): `FrameParams` carries the framing source
sub-rect (`framing`). `plane_uv` applies it after the zoom crop, so zoom
compounds identically; the identity fast path and passthrough bypass are disabled
for framed frames. Framed plans decode at source resolution
(`detail_scale = max(zoom detail scale, source px per content px)`) so the cover
crop samples real source pixels. `FrameRequest.framing` carries the pose plus
the destination-local zoom crop fractions; cursor renderers receive the framing
track; detail plane, border, radius pops, loupe and masks keep working because
they operate on the same canvas-space destination rect. The GPU samples the
same even-snapped source-pixel crop as the compatibility renderer
(`framing_source_crop_px`), so both compositors agree on pixel geometry; the
detail plane passes its exact decoded picture rect (FFmpeg's scale/pad rounding
including yuv420 even alignment) as `source_rect`.

**Downgrades (compatibility renderer only, ADR 020):**

- `smart-fill-frame`: mixed passes drop the static rounded-corner mask, corner
  patches and border plate (the framed destination moves per frame).
- `smart-fill-layout`: passes where a camera layout animates the screen slot, or
  a visible side-by-side camera slot exists, fall back to legacy fit.
- `smart-fill-loupe`: a mixed pass containing a Glass Loupe segment falls back
  to legacy fit (no fixed plate to sample).

The GPU compositor renders every framing pose including transitions; only plans
outside its existing gate (e.g. non-NV12 canvas sizes, mixed source dims) fall
back.

### 5. UI

- Layout panel: new **Screen framing** section directly after "Aspect Ratio &
  Framing" — descriptor **Follow cursor**, Smart fill switch with Auto badge /
  reset-to-Auto when pinned, intensity slider (1.0×–2.0×, step 0.05, default
  1.5×). The section explains when auto applies (e.g. "whenever no camera is on
  stage").
- On-canvas toolbar: compact **Smart fill** pill (flips pinned On/Off) and a
  hold-to-peek **Peek \\** button.
- The `Video Position (Y)` slider and Top/Center/Bottom buttons only show while
  the resolved framing is Fit.

## Consequences

- Camera-less vertical/square projects fill the canvas and follow the cursor in
  preview and both export renderers; the preview is WYSIWYG because preview and
  export evaluate the same keyframe windows.
- A source recording that already matches the canvas aspect is unaffected (auto
  is a no-op; the padding path is preserved).
- Framing plans are a canvas-level setting; no new timeline lane or clip type is
  introduced, camera-hide windows stay owned by the camera-layout lane.
- Preview masks and the preview motion-blur shutter strips do not yet map
  through the framing pose (both are documented follow-ups); the export
  renderers do not have that gap.
- Compatibility-renderer mixed passes are slower than uniform fill passes
  (per-frame `sendcmd` and `eval=frame` expressions); uniform full-canvas fill
  uses a static `crop` when the crop does not move.
