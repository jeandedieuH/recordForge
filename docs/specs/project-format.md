# Project Format Specification

> **Status:** Draft — Phase 1  
> **Scope:** Defines the on-disk project file format, asset registry, versioning, and persistence rules  
> **Owner:** `packages/domain`, `packages/contracts`, Rust `projects` module

---

## 1. Overview

A RecordForge **project** is an editable timeline referencing immutable recording assets. Projects are non-destructive — all edits are metadata references into source media. The project file is the single source of truth for the editor state.

---

## 2. On-Disk Format

### 2.1 File location

Projects are stored alongside their source recording:

```text
sessions/{session_id}/
    session.json           # Recording manifest
    output.mp4             # Immutable original
    project.json           # Project file (editor state)
    project.json.bak       # Last known good backup
    assets/                  # copied external media sources
    derivatives/
        proxy/proxy.mp4
        thumbnails/
        waveform/
        assets/{asset-id}/     # imported asset derivatives
```

### 2.2 `project.json` Schema

```jsonc
{
  "format": "recordforge.project",
  "version": 1,
  "id": "project-uuid",
  "name": "Recording abc12345",
  "recordingId": "session-uuid",
  "canvas": {
    "width": 1920,
    "height": 1080,
    "fps": 30,
    "background": "#000000",
    "padding": 0,
    "borderRadius": 0,
    "shadow": false,
    // Smart fill screen framing (ADR 024). Optional; absent = auto (mode "auto", intensity 1.5).
    "screenFraming": { "mode": "auto", "intensity": 1.5 },
    // Frame border (#11). Every field is optional; absent means no border.
    "borderWidth": 8,
    "borderColor": "#ffffff",
    "borderOpacity": 1,
    "borderStyle": "solid",
    "borderGradient": { "from": "#38bdf8", "to": "#6366f1", "angle": 135 },
  },
  "assets": [
    {
      "id": "asset-uuid-screen",
      "role": "screen",
      "path": "output.mp4", // Relative to project dir for copied assets
      "status": "available",
      "kind": "video",
      "importStrategy": "copy",
      "derivativeVersion": 1,
      "durationMs": 180000,
      "width": 1920,
      "height": 1080,
      "fps": 30,
      "hasAudio": true,
      "streamIndex": null,
    },
    {
      "id": "asset-uuid-webcam",
      "role": "webcam",
      "path": "webcam.mp4",
      "status": "available",
      "durationMs": 180000,
      "width": 1280,
      "height": 720,
      "fps": 30,
      "hasAudio": false,
      "streamIndex": null,
    },
  ],
  "tracks": [
    {
      "id": "track-uuid-screen",
      "kind": "screen",
      "name": "Screen",
      "muted": false,
      "locked": false,
      "solo": false,
      "volume": 1.0,
      "clips": [
        {
          "id": "clip-uuid",
          "kind": "screen",
          "assetId": "asset-uuid-screen",
          "startMs": 0,
          "durationMs": 180000,
          "sourceInMs": 0,
          "sourceOutMs": 180000,
          "speed": 1.0,
        },
      ],
    },
  ],
  "markers": [],
  "zoomSegments": [],
  "smartZoomSettings": {
    "preset": "product-demo",
    "minDwellMs": 700,
    "dwellTolerancePx": 12,
    "clickLeadInMs": 220,
    "clickDurationMs": 1100,
    "dwellLeadInMs": 160,
    "dwellTailMs": 540,
    "minSegmentDurationMs": 500,
    "maxSegmentDurationMs": 2400,
    "safeEdgePadding": 32,
    "targetScale": 1.5,
    "includeClicks": true,
    "includeDwells": true,
  },
  "exportSettings": {
    "preset": "default-mp4",
    "codec": "h264",
    "container": "mp4",
    "resolution": "canvas",
    "frameRate": "project",
    "proresProfile": "hq",
    "captionMode": "burn-in",
    "range": null,
  },
  "createdAt": "2026-01-01T00:00:00Z",
  "updatedAt": "2026-01-01T00:05:00Z",
  "checksum": "sha256:abc...",
}
```

### 2.2.1 Canvas frame border

`canvas.borderWidth` draws a rim **inside** the screen rect, so it frames the recording instead of covering it. The other border fields are optional and only read when `borderWidth > 0`.

| Field            | Type         | Default   | Description                                                                                       |
| ---------------- | ------------ | --------- | ------------------------------------------------------------------------------------------------- |
| `borderWidth`    | number 0–200 | `0`       | Rim thickness in canvas px                                                                        |
| `borderColor`    | string       | `#ffffff` | Solid colour, and the tint for `glass`                                                            |
| `borderOpacity`  | number 0–1   | `1`       | Multiplies the rim alpha                                                                          |
| `borderStyle`    | enum         | `solid`   | `solid`, `gradient`, `double` (two strokes with a gap), or `glass` (tinted rim + inner highlight) |
| `borderGradient` | object       | —         | `{ from, to, angle }` for `gradient`; `angle` is degrees clockwise from the top (default `135`)   |

Camera bubbles carry the same treatment per clip: `frame.style.borderStyle` and `frame.style.borderGradient` (mirrored into `transform.*` for older readers, §2.2.4). Both renderers rasterize the same ring — a tiny-skia plate on the compatibility path, an analytic SDF ring in the GPU composite pass — so the preview, the GPU export and the FFmpeg export agree. The exception is a side-by-side camera layout that moves the screen rect mid-timeline: the compatibility renderer cannot follow it with a static plate, drops the canvas border, and reports a `canvas-border` downgrade on the job (ADR 020).

### 2.2.2 Camera layout lane (view-only track)

The camera layout lane (#5) is an effect lane like `zoomSegments`: the segments
themselves live in the project's `cameraLayouts` array, and the lane row needs an
anchor in `tracks` so it can be virtualized, renamed, reordered and locked like
every other lane.

That anchor is a `kind: "camera-layouts"` track with **no clips**, and it is
created on load and **stripped on save** (`timelineToProject`). Keeping it out of
the file means an older build that does not know the kind can still open the
project; the lane simply reappears (empty-safe) the next time a current build
opens it. Deleting the anchor is rejected by the command engine.

### 2.2.3 Camera clip effects (M4)

Camera clips may carry three optional effect blocks (ADR 021). All are optional
on project v1; absent means today's plain camera.

| Field          | Type   | Description                                                                                                                                                                                               |
| -------------- | ------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `color`        | object | `{ exposure (-2…2), contrast (-1…1), saturation (-1…1), temperature (-1…1), tint (-1…1), lutId?, lutIntensity 0…1 }`. `lutId` is a bundled `look:*` id or a project asset id (`role: "lut"`). Free.       |
| `cutout`       | object | `{ enabled, background ∈ {"none", "blur", "color", "image"}, blurRadius, color, imageAssetId?, edgeSoftness, edgeShrink }`. Pro.                                                                          |
| `faceTracking` | object | `{ enabled, framing ∈ {"tight", "medium", "wide"}, smoothness 0…1, headroom 0…1 }`. Pro. The face track itself is a derivative (`camera_ai` job), not stored in the project.                              |

Hide-during-silence is expressed in the existing `cameraLayouts` lane:
generated segments have `source: "silence"` and `layout: "hidden"`, and are
replaced wholesale by `generate-camera-silence-layouts`. Manual segments always
win on overlap. Free exports strip silence-generated segments.

### 2.2.4 Camera frame geometry (ADR 023)

Camera clips may carry an optional `frame` object — the resolution-independent
camera spec. When present it **wins over `transform` on read**; `transform` is
kept in sync as a pixel mirror so older app versions still render the camera.

| Field          | Type         | Description                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| -------------- | ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `placement`    | object       | `{ mode ∈ {"overlay", "split", "full"}, align: {x,y 0–1}, size, margin, anchorTo ∈ {"content", "canvas"}, split: {side, ratio, gap, fit}, origin }`. `size`/`margin` are fractions of the canvas **short edge**; `align` positions the frame inside the margin-inset anchor area ((1,1) = bottom-right). `origin` records whether the placement came from the auto policy (`"auto"` — rebuilt on aspect-ratio changes) or a manual edit (`"pinned"` — fractions survive ratio and resolution changes). |
| `shape`        | enum         | `rectangle`, `rounded`, or `circle`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `aspect`       | enum/number  | `"source"` or a ratio (`1:1`, `4:3`, `3:4`, `5:7`, `16:9`, `9:16`); circles and `full` placements ignore it.                                                                                                                                                                                                                                                                                                                                                                                           |
| `cornerRadius` | number 0–0.5 | Fraction of the frame's short side for `rounded`.                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `style`        | object       | `{ opacity, borderWidth, borderColor, borderOpacity, borderStyle?, borderGradient?, shadowEnabled, shadowColor, shadowBlur, shadowOffsetX, shadowOffsetY }`. Lengths are **design units** — px on a 1080-short-edge canvas, scaled by `shortEdge / 1080` at resolve time.                                                                                                                                                                                                                              |
| `framing`      | object       | `{ focusX, focusY (0–1), zoom (≥1) }` — the source window inside the cover crop; face tracking overrides it when enabled.                                                                                                                                                                                                                                                                                                                                                                              |
| `preset`       | enum         | Optional `cameraPlacementPreset` recorded for auto frames.                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `visible`      | boolean      | Optional; absent means visible.                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |

**Invariants.** Every camera clip entering the command engine is normalised in
`createEngine` (`normalizeCameraFrames`): a missing `frame` is migrated from the
legacy pixel `transform` (preset-matching geometry becomes `auto`, everything
else `pinned`), and `transform` is then mirrored back from the frame
(`syncCameraTransform`). Canvas changes reconcile `auto` frames only — `pinned`
frames are never touched. New projects written by older builds therefore load
with both fields, and projects written by this build still open in older builds
via the mirrored `transform`.

### 2.2.5 Smart fill screen framing (ADR 024)

`canvas.screenFraming` is optional; absent means `{ mode: "auto", intensity: 1.5 }`
(so existing camera-less letterboxed projects adopt smart fill automatically).

| Field       | Type   | Default  | Description                                                                                                                  |
| ----------- | ------ | -------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `mode`      | enum   | `auto`   | `auto`: fill when the screen would letterbox and no camera is visible; `on` / `off`: pin the framing.                        |
| `intensity` | number | `1.5`    | Maximum extra zoom over the cover-minimum fill view while the cursor is active (1–2).                                         |

- A canvas-level framing setting only — no timeline lane or clip type. Screen
  framing windows are compiled by `buildScreenFramingPlan` and persisted in the
  render plan (`screenFraming`, ADR 024), not in `project.json`.
- While filling, canvas padding and background are bypassed (the recording
  covers its slot edge-to-edge); border, corner radius and shadow still draw on
  top. The manual `videoPositionY` placement is only consulted while the
  resolved framing is Fit.
- `auto` fills only when the source aspect differs from the fitted slot aspect
  (±0.5%); padding alone does not trigger it. Camera-hidden windows (layout lane
  `hidden`, silence auto-hide, muted camera track, Show camera off) switch to
  fill dynamically over the lane's transition timing.

### 2.3 Checksum

The `checksum` field holds `sha256:<hex>` where the hex value is the SHA-256 digest of the canonical JSON of the project object with the `checksum` field removed. Rust recomputes it on every atomic save and validates it on every load, falling back to `project.json.bak` when the primary file is corrupt.

**Forward compatibility.** New optional fields (for example `exportSettings.resolution`, `frameRate` and `proresProfile`) are unknown to older app builds, and those builds strip unknown keys when they save a project. Editing the same project in an older version can therefore drop a newer field; the release notes call this out whenever a field ships, and defaults keep the older behaviour until the field is edited again. New **enum values** are not stripped the same way — a `media` track or a `video` clip written by M3+ is rejected outright by an older reader — so those only ship in a release whose notes call out the minimum app version. The camera layout lane avoids the issue entirely by never being persisted (§2.2.2).

---

### 2.4 Asset fields

| Field            | Type    | Required | Description                                                                |
| ---------------- | ------- | -------- | -------------------------------------------------------------------------- |
| `id`             | string  | yes      | Durable id that clips use as `assetId`                                     |
| `role`           | string  | yes      | Timeline purpose such as `music`, `graphic`, or `b_roll`                   |
| `kind`           | string  | no       | Source kind: `audio`, `image`, `video`, `cursor`, `caption`, or `lut`      |
| `path`           | string  | yes      | Project-relative copied path, or canonical absolute path for a reference   |
| `status`         | string  | no       | `available` (default), `missing`, or `relinked`                            |
| `contentHash`    | string  | no       | SHA-256 source hash used for project-local deduplication                   |
| `importStrategy` | string  | no       | `copy` (default) or `reference`                                            |
| `originalPath`   | string  | no       | Source path captured at import/relink time                                 |
| `svgSafe`        | boolean | no       | Whether an SVG passed script, event-handler, and external-reference checks |
| `derivatives`    | object  | no       | Derivative name to project-relative path map                               |
| `durationMs`     | integer | no       | Cached source duration in milliseconds                                     |
| `width`          | integer | no       | Cached media width                                                         |
| `height`         | integer | no       | Cached media height                                                        |
| `fps`            | float   | no       | Cached frame rate                                                          |
| `hasAudio`       | boolean | no       | Whether the source has at least one audio stream                           |
| `streamIndex`    | integer | no       | Optional FFmpeg stream index used for multi-stream files                   |

## 3. Asset Registry

### 3.1 Asset Roles

| Role            | Description                          | Source                            |
| --------------- | ------------------------------------ | --------------------------------- |
| `screen`        | Primary screen/window/region capture | Recording session                 |
| `microphone`    | Independent mic audio track          | Native WASAPI capture             |
| `system_audio`  | Independent system audio track       | Native WASAPI loopback            |
| `webcam`        | Webcam sidecar video                 | Separate FFmpeg process           |
| `cursor_events` | Cursor position/click metadata       | Editor capture/editor integration |
| `music`         | Imported background music            | Project asset importer            |
| `audio_track`   | Imported non-music audio             | Project asset importer            |
| `graphic`       | Imported image or SVG overlay        | Project asset importer            |
| `b_roll`        | Imported video overlay source        | Project asset importer            |
| `image`         | Legacy user-imported image           | Manual import                     |
| `caption`       | Text/subtitle data                   | User-created                      |
| `lut`           | Imported `.cube` camera LUT          | Project asset importer            |

### 3.2 Asset Resolution

Copied assets store paths relative to the project directory. Reference assets retain a canonical absolute source path. Rust resolves and validates both forms at load time:

```rust
let absolute = if asset.import_strategy.as_deref() == Some("reference") {
    PathBuf::from(&asset.path)
} else {
    project_dir.join(&asset.path)
};
// Copied paths must remain contained; reference paths must be regular files
// outside protected system directories.
```

**Security rule:** The render pipeline NEVER accepts paths from React/IPC. It resolves paths from asset IDs through the project's asset registry and applies `PathPolicy` before probing, previewing, or exporting.

### 3.3 Missing Asset Handling

If an asset file is missing on project load:

1. Set its `status` to `missing` in the project file
2. Mark the asset as missing in the UI
3. Offer a "Relink" action for the user to locate the file
4. Do not allow export with missing assets
5. Do not silently skip missing assets

---

## 4. Versioning and Migration

### 4.1 Format and version fields

Every project file has a `format` discriminator and a `version` integer. Parsers must check both before loading.

The current runtime `TimelineState.version = 1` is not a persisted project format because the editor does not currently save it. Durable project version 1 is reserved for the shape defined by this document and must not be inferred from the runtime state.

### 4.2 Forward-only migration

The initial durable project format is version 1. Future migrations must be added to this table before a new project version is released:

| From | To  | Changes |
| ---- | --- | ------- |
| 1    | 2   | TBD     |

### 4.3 Migration rules

- Migrations are run automatically on project load
- Each migration step is applied in order
- The original file is backed up to `project.json.bak` before migration
- If migration fails, the original is preserved and an error is shown

---

## 5. Persistence Rules

### 5.1 Atomic writes

Projects are written atomically using the same temp-file + rename pattern as manifests:

1. Serialize to JSON
2. Write to `project.json.tmp`
3. Rename → `project.json`
4. Update `project.json.bak` (copy of previous version)

### 5.2 Autosave

- Autosave triggers after every command that modifies the project (debounced to 2 seconds)
- Autosave writes to `project.json` via atomic write
- A manual save indicator shows dirty/saving/saved/error states

### 5.3 Backup snapshots

- Before destructive operations (delete track, ripple delete), create a snapshot
- Snapshots are stored as `project.{timestamp}.json.bak` (max 5, oldest pruned)

---

## 6. SQLite Index

Projects are indexed in the `projects` table for library queries:

```sql
CREATE TABLE projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    recording_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    project_json TEXT NOT NULL,   -- Full JSON for quick load
    FOREIGN KEY (recording_id) REFERENCES recordings(id) ON DELETE CASCADE
);
CREATE INDEX idx_projects_recording ON projects(recording_id);
```

---

## 7. Current Implementation Gaps

| Gap                     | Current State                                          | Required                                            |
| ----------------------- | ------------------------------------------------------ | --------------------------------------------------- |
| No project persistence  | Projects regenerated with new IDs on every editor open | Load/save `project.json`                            |
| No asset registry       | `recordingId` assumed to be single-file                | Asset array with roles                              |
| No autosave             | —                                                      | Debounced atomic writes                             |
| No dirty state tracking | —                                                      | Dirty/saving/saved/error indicators                 |
| No backup snapshots     | —                                                      | Pre-destructive snapshots                           |
| No migration            | —                                                      | Version-gated forward-only migration                |
| History unbounded       | Editor command history grows without limit             | Cap at N commands, coalesce adjacent                |
| No checksum             | —                                                      | SHA-256 of project content for corruption detection |

---

## 8. Time Semantics

A RecordForge project uses three coordinate systems for time:

| Coordinate | Description                                          | Source of truth                                                 |
| ---------- | ---------------------------------------------------- | --------------------------------------------------------------- |
| Source     | A position in an immutable source asset (ms)         | Asset file and `clip.sourceInMs` / `clip.sourceOutMs`           |
| Timeline   | A position in the editable project (ms)              | `clip.startMs` and `clip.durationMs` on tracks                  |
| Output     | A position in the final rendered/previewed file (ms) | Render plan `outputStartMs` / `outputEndMs` or preview playhead |

### 8.1 Clip time model

Each clip stores five time fields:

- `startMs` — position on the timeline where the clip begins.
- `durationMs` — how long the clip occupies on the timeline.
- `sourceInMs` — source time corresponding to `startMs`.
- `sourceOutMs` — source time corresponding to `startMs + durationMs`.
- `speed` — playback rate. `durationMs = (sourceOutMs - sourceInMs) / speed`.

### 8.2 Default output mapping

By default, the output timeline preserves the timeline position of every clip. This means an intentional gap (a span with no clip on the relevant track) becomes silence or black filler. The total output duration is the maximum `startMs + durationMs` across all clips and markers.

### 8.3 Squeeze/gapless mapping

A caller may request a compressed output (`squeezeGaps: true`). In that mode the output removes the duration of all gaps and plays only clip content. Audio, video, and overlay segments must use the same squeezed output coordinate system so they remain synchronized.

### 8.4 Marker behavior

Markers are timeline-level references. Under edit commands they behave as follows:

- **Trim/split** — markers keep their timeline time unless the clip they were anchored to is removed or the marker falls in a trimmed-away range.
- **Ripple delete** — markers inside the deleted time range are removed; markers after the deleted range shift left by the deleted duration.
- **Trim timeline ends** — markers outside the trimmed range are removed; markers inside shift to the new start.

### 8.5 Track locks and timing

A locked track cannot be modified by direct clip commands or ripple delete. Ripple delete still removes the same output time window from unlocked tracks; locked tracks keep their clips unchanged. This preserves the editor's intent while protecting finished tracks from accidental edits.
