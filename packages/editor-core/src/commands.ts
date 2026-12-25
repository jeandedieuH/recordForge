import {
  annotationClipSchema,
  imageClipSchema,
  normalizeOverlayClipInput,
  textClipSchema,
  videoClipSchema,
} from "@recordforge/domain"
import type {
  AnnotationClip,
  AppError,
  AudioClip,
  CameraLayoutSegment,
  CaptionClip,
  CaptionCue,
  CaptionDesign,
  CameraClip,
  CanvasAspectRatio,
  ClipTransform,
  CursorEffectClip,
  ImageClip,
  ManualZoomSegment,
  MaskClip,
  MaskRect,
  OverlayAnimation,
  TextClip,
  TimelineClip,
  TimelineCanvas,
  TimelineState,
  TimelineTrack,
  TrackUpdate,
  VideoClip,
} from "@recordforge/domain"
import {
  cameraLayoutPipSchema,
  cameraLayoutSegmentSchema,
  DEFAULT_CAPTION_DESIGN,
  defaultSmartZoomSettings,
  findClip,
  findTrack,
  getTotalDuration,
  trackAcceptsClipKind,
  trackAllowsOverlap,
  validateNoOverlap,
} from "@recordforge/domain"
import {
  cameraColorSchema,
  cameraCutoutSchema,
  cameraFaceTrackingSchema,
} from "@recordforge/contracts"
import { canonicalizeZoomTarget } from "@recordforge/cursor-core"
import { canvasSizeForAspectRatio, clampZoomTarget, getManualZoomSegments } from "./composition"
import { buildCameraSilenceLayouts } from "./camera-silence"
import { partitionAudioEnvelope } from "./audio-envelope"
import { resolveCaptionDesign } from "./captions/caption-layout"
import {
  captionWords,
  clampCaptionWordTiming,
  keptCaptionWordIndices,
  partitionCaptionWordTiming,
  partitionCaptionWordTimingByIndex,
  rangeCaptionWordTiming,
  rangeCaptionWordTimingByIndex,
  reflowCueText,
  sliceCaptionText,
  SPACELESS_CHAR,
  splitCaptionText,
} from "./captions/caption-text"
import {
  applyCueTiming,
  captionSegmentationProfile,
  collectAudioClipsForStream,
  projectWordToClips,
  type TimelineWord,
} from "./captions/caption-transcript"
import { getClipGroupId } from "./grouping"
import { applyLookToState } from "./looks"
import { cameraFrameFromLegacyTransform } from "./camera-frame"
import {
  applyCameraPresetFrame,
  mergeCameraFramePatch,
  reconcileCameraFramesForCanvas,
  syncCameraTransform,
  updateCameraClipTransform,
  type CameraFramePatch,
} from "./camera-frame-state"
import { clipDurationFromSourceRange, timelineToSource } from "./time-mapping"
import { snapRangeEdgeToFrame } from "./smart-cut"
import { warpTimeline } from "./time-warp"
import { resolveLoupeSettings } from "./zoom-loupe"
import type {
  AddAnnotationClipCommand,
  AddCameraLayoutCommand,
  AddCaptionClipCommand,
  AddCursorRangeCommand,
  AddExternalAudioClipCommand,
  AddImageClipCommand,
  AddMaskClipCommand,
  AddMarkerCommand,
  AddTextClipCommand,
  AddTrackCommand,
  AddVideoClipCommand,
  AddZoomSegmentCommand,
  ApplyCameraPresetCommand,
  ApplyLookCommand,
  CommandRecord,
  DeleteCameraLayoutCommand,
  DeleteCameraLayoutsCommand,
  DeleteClipCommand,
  DeleteClipsCommand,
  DeleteCursorRangeCommand,
  DeleteMarkerCommand,
  DeleteRangeCommand,
  DeleteTrackCommand,
  DeleteZoomSegmentCommand,
  DeleteZoomSegmentsCommand,
  DuplicateClipCommand,
  DuplicateClipsCommand,
  GenerateCameraSilenceLayoutsCommand,
  GroupClipsCommand,
  UngroupClipsCommand,
  ImportCaptionCuesCommand,
  MergeCaptionClipsCommand,
  MoveClipCommand,
  MoveClipsCommand,
  MoveTrackCommand,
  RegenerateZoomSuggestionsCommand,
  ReorderTracksCommand,
  ReplaceCaptionTextCommand,
  ResyncCaptionTrackCommand,
  ResizeCameraLayoutCommand,
  ResizeCursorRangeCommand,
  ResizeZoomSegmentCommand,
  SetCameraEffectsCommand,
  SetClipSpeedCommand,
  RippleDeleteClipCommand,
  RippleDeleteClipsCommand,
  RippleDeleteRangeCommand,
  RippleDeleteRangesCommand,
  SplitAllClipsCommand,
  SplitCameraLayoutCommand,
  SplitClipCommand,
  SplitCursorRangeCommand,
  SplitZoomSegmentCommand,
  TrimClipCommand,
  TrimTimelineEndsCommand,
  UpdateAnnotationClipCommand,
  UpdateCameraFrameCommand,
  UpdateCameraLayoutCommand,
  UpdateCanvasCommand,
  UpdateCaptionClipCommand,
  UpdateCaptionTrackCommand,
  UpdateClipAudioCommand,
  UpdateClipTransformCommand,
  UpdateCursorRangeCommand,
  UpdateCursorSettingsCommand,
  UpdateImageClipCommand,
  UpdateMarkerCommand,
  UpdateMaskClipCommand,
  UpdateSmartZoomSettingsCommand,
  UpdateTextClipCommand,
  UpdateTrackCommand,
  UpdateVideoClipCommand,
  UpdateZoomSegmentCommand,
} from "./command-records"
import type { CommandResult } from "./history"

function editorError(code: string, message: string): AppError {
  return { category: "editor", code, message }
}

type OverlayClipUpdate<T> = Partial<Omit<T, "overlayAnimation">> & {
  overlayAnimation?: Partial<OverlayAnimation>
}

function now(): string {
  return new Date().toISOString()
}

function updateTrackInState(
  state: TimelineState,
  trackId: string,
  next: TimelineTrack,
): TimelineState {
  return {
    ...state,
    tracks: state.tracks.map((t) => (t.id === trackId ? next : t)),
    updatedAt: now(),
  }
}

function replaceClipInState(
  state: TimelineState,
  trackId: string,
  clipId: string,
  next: TimelineClip,
): TimelineState {
  const track = findTrack(state, trackId)
  if (!track) return state
  return updateTrackInState(state, trackId, {
    ...track,
    clips: track.clips.map((c) => (c.id === clipId ? next : c)),
  })
}

function validateClipBoundaries(clip: TimelineClip): CommandResult<TimelineClip> {
  if (clip.sourceInMs >= clip.sourceOutMs) {
    return {
      ok: false,
      error: editorError("invalid_clip", "Clip source in must be less than source out"),
    }
  }
  const expectedDuration = clipDurationFromSourceRange(
    clip.sourceInMs,
    clip.sourceOutMs,
    clip.speed,
  )
  if (Math.abs(clip.durationMs - expectedDuration) > 1) {
    return {
      ok: false,
      error: editorError("invalid_clip", "Clip duration must match source range and speed"),
    }
  }
  return { ok: true, value: clip }
}

/** True when a caption clip carries AI provenance (`sourceWords`/`sourceStreamIndex`). */
function hasCaptionProvenance(clip: CaptionClip): boolean {
  return (clip.sourceWords?.length ?? 0) > 0 || clip.sourceStreamIndex != null
}

/**
 * Finalize a caption piece's timing fields after a structural edit. `words`
 * keeps the (possibly rebased) display-token timings; `sourceWords` keeps the
 * ABSOLUTE container times index-filtered by the same token set — the two
 * can never diverge in length because both slices come from one partition.
 * A piece that loses provenance also drops `sourceStreamIndex` and its
 * source range falls back to timeline base (matching manual cues); kept
 * provenance re-anchors `sourceInMs`/`sourceOutMs` to the kept tokens'
 * container span. Clips that never had provenance keep their computed range.
 */
function finalizeCaptionPiece(
  piece: CaptionClip,
  words: CaptionClip["words"] | undefined,
  sourceWords: CaptionClip["sourceWords"] | undefined,
  hadProvenance: boolean,
): void {
  const keptWords = words !== undefined && words.length > 0 ? words : undefined
  const keptSource =
    keptWords !== undefined && sourceWords !== undefined && sourceWords.length > 0
      ? sourceWords
      : undefined
  if (keptWords === undefined) {
    delete piece.words
  } else {
    piece.words = keptWords
  }
  if (keptSource === undefined) {
    delete piece.sourceWords
    delete piece.sourceStreamIndex
    if (hadProvenance) {
      piece.sourceInMs = piece.startMs
      piece.sourceOutMs = piece.startMs + piece.durationMs
    }
    return
  }
  piece.sourceWords = keptSource
  piece.sourceInMs = keptSource[0].startMs
  piece.sourceOutMs = Math.max(keptSource[keptSource.length - 1].endMs, keptSource[0].startMs + 1)
}

function sortAndValidateTrack(
  state: TimelineState,
  trackId: string,
  ignoreClipId?: string,
): CommandResult<TimelineTrack> {
  const track = findTrack(state, trackId)
  if (!track) {
    return { ok: false, error: editorError("track_not_found", "Track not found") }
  }
  const sorted = [...track.clips].sort((a, b) => a.startMs - b.startMs)
  // Overlay and effect layers are composited visually and may overlap;
  // single-lane media tracks remain strictly non-overlapping.
  const allowsOverlap = trackAllowsOverlap(track)
  if (!allowsOverlap && !validateNoOverlap(sorted, ignoreClipId)) {
    return { ok: false, error: editorError("clip_overlap", "Clips overlap on this track") }
  }
  return { ok: true, value: { ...track, clips: sorted } }
}

function isOnlyLockChange(update: TrackUpdate, track: TimelineTrack): boolean {
  // Allow unlocking a locked track; all other edits on a locked track are blocked.
  return track.locked && update.locked === false && Object.keys(update).length === 1
}

function checkTrackLocked(track: TimelineTrack, update?: TrackUpdate): CommandResult<void> {
  if (!track.locked) return { ok: true, value: undefined }
  if (update && isOnlyLockChange(update, track)) return { ok: true, value: undefined }
  return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
}

function findCursorRange(
  state: TimelineState,
  rangeId: string,
): {
  track: TimelineTrack
  range: CursorEffectClip
} | null {
  for (const track of state.tracks) {
    if (track.kind !== "cursor") continue
    const range = track.clips.find(
      (clip): clip is CursorEffectClip => clip.kind === "cursor-effect" && clip.id === rangeId,
    )
    if (range) return { track, range }
  }
  return null
}

function isClipLocked(clip: TimelineClip): boolean {
  if ("locked" in clip && Boolean((clip as { locked?: boolean }).locked)) {
    return true
  }
  return false
}

function findZoomSegment(state: TimelineState, segmentId: string): ManualZoomSegment | null {
  return getManualZoomSegments(state).find((segment) => segment.id === segmentId) ?? null
}

function validateZoomSegments(segments: ManualZoomSegment[]): CommandResult<ManualZoomSegment[]> {
  const sorted = [...segments].sort(
    (left, right) => left.startMs - right.startMs || left.id.localeCompare(right.id),
  )
  for (let index = 0; index < sorted.length; index++) {
    const segment = sorted[index]
    if (segment.durationMs <= 0) {
      return {
        ok: false,
        error: editorError("invalid_zoom_segment", "Zoom segment must have a duration"),
      }
    }
    if (index > 0) {
      const previous = sorted[index - 1]
      if (previous.startMs + previous.durationMs > segment.startMs) {
        return {
          ok: false,
          error: editorError("zoom_segment_overlap", "Zoom segments cannot overlap"),
        }
      }
    }
    if (segment.target.width <= 0 || segment.target.height <= 0) {
      return {
        ok: false,
        error: editorError("invalid_zoom_target", "Zoom target must have positive dimensions"),
      }
    }
  }
  return { ok: true, value: sorted }
}

function getCameraLayoutSegments(state: TimelineState): CameraLayoutSegment[] {
  return state.cameraLayouts ?? []
}

function findCameraLayoutSegment(
  state: TimelineState,
  segmentId: string,
): CameraLayoutSegment | null {
  return getCameraLayoutSegments(state).find((segment) => segment.id === segmentId) ?? null
}

/** The camera layout lane is locked through its anchor track (#5). */
function cameraLayoutLaneLocked(state: TimelineState): boolean {
  return state.tracks.some((track) => track.kind === "camera-layouts" && track.locked)
}

function validateCameraLayoutSegments(
  segments: CameraLayoutSegment[],
): CommandResult<CameraLayoutSegment[]> {
  const sorted = [...segments].sort(
    (left, right) => left.startMs - right.startMs || left.id.localeCompare(right.id),
  )
  for (let index = 0; index < sorted.length; index++) {
    const segment = sorted[index]
    if (segment.durationMs <= 0) {
      return {
        ok: false,
        error: editorError("invalid_camera_layout", "Camera layout must have a duration"),
      }
    }
    if (index > 0) {
      const previous = sorted[index - 1]
      if (previous.startMs + previous.durationMs > segment.startMs) {
        return {
          ok: false,
          error: editorError("camera_layout_overlap", "Camera layout segments cannot overlap"),
        }
      }
    }
    if (segment.layout === "pip" && segment.pip?.sizeFraction !== undefined) {
      if (segment.pip.sizeFraction <= 0 || segment.pip.sizeFraction > 0.6) {
        return {
          ok: false,
          error: editorError("invalid_camera_layout", "Camera PiP size must be within 5–60%"),
        }
      }
    }
  }
  return { ok: true, value: sorted }
}

function validateCaptionCues(cues: CaptionCue[]): CommandResult<CaptionCue[]> {
  const sorted = [...cues].sort(
    (left, right) => left.startMs - right.startMs || left.id.localeCompare(right.id),
  )
  for (let index = 0; index < sorted.length; index++) {
    const cue = sorted[index]
    if (cue.endMs <= cue.startMs || cue.text.trim().length === 0 || cue.text.length > 10_000) {
      return {
        ok: false,
        error: editorError("invalid_caption", "Caption timing or text is invalid"),
      }
    }
    if (index > 0 && cue.startMs < sorted[index - 1].endMs) {
      return {
        ok: false,
        error: editorError("caption_overlap", "Caption clips cannot overlap on one track"),
      }
    }
  }
  return { ok: true, value: sorted }
}

function normalizeMaskRect(rect: MaskRect, canvas: TimelineState["canvas"]): MaskRect {
  const width = Math.min(Math.max(1, rect.width), canvas.width)
  const height = Math.min(Math.max(1, rect.height), canvas.height)
  return {
    x: Math.min(Math.max(0, rect.x), Math.max(0, canvas.width - width)),
    y: Math.min(Math.max(0, rect.y), Math.max(0, canvas.height - height)),
    width,
    height,
  }
}

function validateCursorRanges(track: TimelineTrack): CommandResult<TimelineTrack> {
  const ranges = track.clips
    .filter((clip): clip is CursorEffectClip => clip.kind === "cursor-effect")
    .sort((a, b) => a.startMs - b.startMs || a.id.localeCompare(b.id))
  for (let index = 0; index < ranges.length; index++) {
    const range = ranges[index]
    if (range.durationMs <= 0) {
      return {
        ok: false,
        error: editorError("invalid_cursor_range", "Cursor range must have a duration"),
      }
    }
    if (index > 0) {
      const previous = ranges[index - 1]
      if (previous.startMs + previous.durationMs > range.startMs) {
        return {
          ok: false,
          error: editorError("cursor_range_overlap", "Cursor ranges cannot overlap"),
        }
      }
    }
  }
  return { ok: true, value: { ...track, clips: ranges } }
}

// --- Command application ---

export function canApplyCommand(state: TimelineState, command: CommandRecord): CommandResult<void> {
  switch (command.kind) {
    case "add-marker":
      return { ok: true, value: undefined }
    case "update-marker": {
      const marker = state.markers.find((candidate) => candidate.id === command.markerId)
      if (!marker) return { ok: false, error: editorError("marker_not_found", "Marker not found") }
      return { ok: true, value: undefined }
    }
    case "delete-marker": {
      const marker = state.markers.find((m) => m.id === command.markerId)
      if (!marker) return { ok: false, error: editorError("marker_not_found", "Marker not found") }
      return { ok: true, value: undefined }
    }
    case "add-track":
      return { ok: true, value: undefined }
    case "move-track": {
      const track = findTrack(state, command.trackId)
      if (!track) return { ok: false, error: editorError("track_not_found", "Track not found") }
      return { ok: true, value: undefined }
    }
    case "reorder-tracks":
      return { ok: true, value: undefined }
    case "delete-track": {
      const track = findTrack(state, command.trackId)
      if (!track) return { ok: false, error: editorError("track_not_found", "Track not found") }
      if (track.locked) {
        return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
      }
      return { ok: true, value: undefined }
    }
    case "trim-clip":
    case "split-clip":
    case "delete-clip":
    case "update-clip-audio":
    case "update-clip-transform":
    case "update-camera-frame":
    case "apply-camera-preset":
    case "update-caption-clip":
    case "update-mask-clip":
    case "move-clip":
    case "duplicate-clip": {
      const found = findClip(state, command.clipId)
      if (!found) return { ok: false, error: editorError("clip_not_found", "Clip not found") }
      const trackResult = checkTrackLocked(found.track)
      if (!trackResult.ok) return trackResult
      if (isClipLocked(found.clip)) {
        return { ok: false, error: editorError("clip_locked", "Clip is locked") }
      }
      if (command.kind === "move-clip") {
        const target = command.newTrackId ? findTrack(state, command.newTrackId) : found.track
        if (!target)
          return { ok: false, error: editorError("track_not_found", "Target track not found") }
        const targetResult = checkTrackLocked(target)
        if (!targetResult.ok) return targetResult
        if (!trackAcceptsClipKind(target.kind, found.clip.kind)) {
          return {
            ok: false,
            error: editorError("invalid_move", "Clip kind does not match target track"),
          }
        }
      }
      return { ok: true, value: undefined }
    }
    case "set-camera-effects": {
      const found = findClip(state, command.clipId)
      if (!found) return { ok: false, error: editorError("clip_not_found", "Clip not found") }
      const trackResult = checkTrackLocked(found.track)
      if (!trackResult.ok) return trackResult
      if (isClipLocked(found.clip)) {
        return { ok: false, error: editorError("clip_locked", "Clip is locked") }
      }
      if (found.clip.kind !== "camera") {
        return {
          ok: false,
          error: editorError("invalid_clip", "Camera effects need a camera clip"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "set-clip-speed": {
      for (const clipId of command.clipIds) {
        const found = findClip(state, clipId)
        if (!found) return { ok: false, error: editorError("clip_not_found", "Clip not found") }
        const trackResult = checkTrackLocked(found.track)
        if (!trackResult.ok) return trackResult
        if (isClipLocked(found.clip)) {
          return { ok: false, error: editorError("clip_locked", "Clip is locked") }
        }
        if (!RETIMABLE_TRACK_KINDS.has(found.track.kind)) {
          return {
            ok: false,
            error: editorError("clip_speed_unsupported", "Speed applies to video and audio clips"),
          }
        }
      }
      return { ok: true, value: undefined }
    }
    case "ripple-delete-clip": {
      const found = findClip(state, command.clipId)
      if (found) {
        const trackResult = checkTrackLocked(found.track)
        if (!trackResult.ok) return trackResult
        if (isClipLocked(found.clip)) {
          return { ok: false, error: editorError("clip_locked", "Clip is locked") }
        }
        return { ok: true, value: undefined }
      }
      const foundZoom = findZoomSegment(state, command.clipId)
      if (foundZoom) {
        const zoomTrack = state.tracks.find((t) => t.kind === "zoom")
        if (zoomTrack?.locked) {
          return { ok: false, error: editorError("track_locked", 'Track "Zoom" is locked') }
        }
        if (foundZoom.locked) {
          return { ok: false, error: editorError("zoom_segment_locked", "Zoom segment is locked") }
        }
        return { ok: true, value: undefined }
      }
      return { ok: false, error: editorError("clip_not_found", "Clip not found") }
    }
    case "move-clips":
    case "duplicate-clips": {
      const foundClips = command.clipIds.map((clipId) => findClip(state, clipId))
      if (foundClips.some((found) => !found)) {
        return { ok: false, error: editorError("clip_not_found", "Clip not found") }
      }
      const lockedClip = foundClips.find(
        (found) => found?.track.locked || (found?.clip && isClipLocked(found.clip)),
      )
      if (lockedClip) {
        return {
          ok: false,
          error: editorError("track_locked", `Track "${lockedClip.track.name}" is locked`),
        }
      }
      const deltaMs = "deltaMs" in command ? (command.deltaMs ?? 0) : 0
      if (foundClips.some((found) => (found?.clip.startMs ?? 0) + deltaMs < 0)) {
        return { ok: false, error: editorError("invalid_move", "Clip cannot start before zero") }
      }
      return { ok: true, value: undefined }
    }
    case "delete-clips":
    case "group-clips":
    case "ungroup-clips": {
      const foundClips = command.clipIds.map((clipId) => findClip(state, clipId))
      if (foundClips.some((found) => !found)) {
        return { ok: false, error: editorError("clip_not_found", "Clip not found") }
      }
      const lockedClip = foundClips.find(
        (found) => found?.track.locked || (found?.clip && isClipLocked(found.clip)),
      )
      if (lockedClip) {
        return {
          ok: false,
          error: editorError("track_locked", `Track "${lockedClip.track.name}" is locked`),
        }
      }
      if (command.kind === "group-clips" && command.clipIds.length < 2) {
        return {
          ok: false,
          error: editorError("invalid_group", "A group needs at least two clips"),
        }
      }
      if (
        command.kind === "ungroup-clips" &&
        !foundClips.some((found) => found?.clip && getClipGroupId(found.clip))
      ) {
        return {
          ok: false,
          error: editorError("not_grouped", "None of the selected clips are grouped"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "ripple-delete-clips": {
      for (const id of command.clipIds) {
        const found = findClip(state, id)
        if (found) {
          if (found.track.locked) {
            return {
              ok: false,
              error: editorError("track_locked", `Track "${found.track.name}" is locked`),
            }
          }
          if (isClipLocked(found.clip)) {
            return { ok: false, error: editorError("clip_locked", "Clip is locked") }
          }
          continue
        }
        const foundZoom = findZoomSegment(state, id)
        if (foundZoom) {
          const zoomTrack = state.tracks.find((t) => t.kind === "zoom")
          if (zoomTrack?.locked) {
            return { ok: false, error: editorError("track_locked", 'Track "Zoom" is locked') }
          }
          if (foundZoom.locked) {
            return {
              ok: false,
              error: editorError("zoom_segment_locked", "Zoom segment is locked"),
            }
          }
          continue
        }
        return { ok: false, error: editorError("clip_not_found", "Clip not found") }
      }
      return { ok: true, value: undefined }
    }
    case "delete-range":
    case "ripple-delete-range": {
      if (command.startMs >= command.endMs) {
        return {
          ok: false,
          error: editorError("invalid_range", "Range end must be greater than range start"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "ripple-delete-ranges": {
      if (command.ranges.some((range) => range.startMs >= range.endMs)) {
        return {
          ok: false,
          error: editorError("invalid_range", "Range end must be greater than range start"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "split-all-clips": {
      if (command.splitTimeMs < 0) {
        return {
          ok: false,
          error: editorError("invalid_split", "Split time cannot be negative"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "update-track": {
      const track = findTrack(state, command.trackId)
      if (!track) return { ok: false, error: editorError("track_not_found", "Track not found") }
      const lockedResult = checkTrackLocked(track, command.update)
      if (!lockedResult.ok) return lockedResult
      return { ok: true, value: undefined }
    }
    case "add-caption-clip": {
      const track = command.trackId
        ? findTrack(state, command.trackId)
        : state.tracks.find((candidate) => candidate.kind === "captions")
      if (command.trackId && !track) {
        return { ok: false, error: editorError("track_not_found", "Track not found") }
      }
      if (track?.locked) {
        return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
      }
      if (track && track.kind !== "captions") {
        return {
          ok: false,
          error: editorError("invalid_track", "Captions can only be added to a captions track"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "update-caption-track": {
      const track = findTrack(state, command.trackId)
      if (!track) return { ok: false, error: editorError("track_not_found", "Track not found") }
      if (track.locked) {
        return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
      }
      if (track.kind !== "captions") {
        return {
          ok: false,
          error: editorError("invalid_track", "Only captions tracks support caption styling"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "import-caption-cues": {
      const track = command.trackId
        ? findTrack(state, command.trackId)
        : state.tracks.find((candidate) => candidate.kind === "captions")
      if (track?.kind !== undefined && track.kind !== "captions") {
        return {
          ok: false,
          error: editorError("invalid_track", "Captions can only be imported to a captions track"),
        }
      }
      if (track?.locked) {
        return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
      }
      const valid = validateCaptionCues(command.cues)
      return valid.ok ? { ok: true, value: undefined } : valid
    }
    case "merge-caption-clips": {
      const foundClips = command.clipIds.map((clipId) => findClip(state, clipId))
      if (foundClips.some((found) => !found)) {
        return { ok: false, error: editorError("clip_not_found", "Clip not found") }
      }
      const located = foundClips as NonNullable<(typeof foundClips)[number]>[]
      const trackId = located[0].track.id
      if (located.some((found) => found.track.id !== trackId)) {
        return {
          ok: false,
          error: editorError("invalid_track", "Captions to merge must sit on one track"),
        }
      }
      const track = located[0].track
      if (track.kind !== "captions") {
        return {
          ok: false,
          error: editorError("invalid_track", "Only caption clips can be merged"),
        }
      }
      if (track.locked) {
        return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
      }
      if (located.some((found) => found.clip.kind !== "caption")) {
        return {
          ok: false,
          error: editorError("invalid_clip", "Only caption clips can be merged"),
        }
      }
      const starts = located.map((found) => found.clip.startMs)
      const firstStart = Math.min(...starts)
      const lastEnd = Math.max(...located.map((f) => f.clip.startMs + f.clip.durationMs))
      // Adjacent = no caption clip outside the selection starts inside the
      // merged span.
      const intruder = track.clips.some(
        (clip) =>
          clip.kind === "caption" &&
          !command.clipIds.includes(clip.id) &&
          clip.startMs >= firstStart &&
          clip.startMs < lastEnd,
      )
      if (intruder) {
        return {
          ok: false,
          error: editorError("not_adjacent", "Captions must be adjacent to merge"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "replace-caption-text": {
      const track = command.trackId
        ? findTrack(state, command.trackId)
        : state.tracks.find((candidate) => candidate.kind === "captions")
      if (!track) {
        return { ok: false, error: editorError("track_not_found", "Captions track not found") }
      }
      if (track.kind !== "captions") {
        return {
          ok: false,
          error: editorError("invalid_track", "Only captions tracks support find & replace"),
        }
      }
      if (track.locked) {
        return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
      }
      const { matches } = countCaptionTextMatches(track.clips, command)
      if (matches === 0) {
        return {
          ok: false,
          error: editorError("no_matches", `No captions match "${command.find}"`),
        }
      }
      return { ok: true, value: undefined }
    }
    case "resync-caption-track": {
      const track = findTrack(state, command.trackId)
      if (!track) {
        return { ok: false, error: editorError("track_not_found", "Captions track not found") }
      }
      if (track.kind !== "captions") {
        return {
          ok: false,
          error: editorError("invalid_track", "Only captions tracks can resync"),
        }
      }
      if (track.locked) {
        return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
      }
      if (!track.clips.some((clip) => clip.kind === "caption" && clip.sourceWords?.length)) {
        return {
          ok: false,
          error: editorError("nothing_to_resync", "No AI-generated captions to resync"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "add-mask-clip": {
      const track = command.trackId
        ? findTrack(state, command.trackId)
        : state.tracks.find((candidate) => candidate.kind === "effects")
      if (track?.kind !== undefined && track.kind !== "effects") {
        return { ok: false, error: editorError("invalid_track", "Masks require an effects track") }
      }
      if (track?.locked) {
        return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
      }
      if (command.startMs >= command.endMs) {
        return {
          ok: false,
          error: editorError("invalid_mask", "Mask end must be greater than start"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "add-cursor-range": {
      const track = command.trackId
        ? findTrack(state, command.trackId)
        : state.tracks.find((t) => t.kind === "cursor")
      if (track) {
        if (track.kind !== "cursor") {
          return {
            ok: false,
            error: editorError("invalid_track", "Cursor ranges require a cursor track"),
          }
        }
        if (track.locked) {
          return {
            ok: false,
            error: editorError("track_locked", `Track "${track.name}" is locked`),
          }
        }
      }
      if (command.startMs >= command.endMs) {
        return {
          ok: false,
          error: editorError("invalid_cursor_range", "Cursor range end must be greater than start"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "split-cursor-range":
    case "resize-cursor-range":
    case "update-cursor-range":
    case "delete-cursor-range": {
      const found = findCursorRange(state, command.rangeId)
      if (!found)
        return { ok: false, error: editorError("cursor_range_not_found", "Cursor range not found") }
      if (found.track.locked || (found.range.locked && command.kind !== "update-cursor-range")) {
        return { ok: false, error: editorError("cursor_range_locked", "Cursor range is locked") }
      }
      if (command.kind === "update-cursor-range" && found.range.locked) {
        const onlyUnlock =
          command.locked === false &&
          command.enabled === undefined &&
          command.presetId === undefined &&
          command.scale === undefined &&
          command.smoothing === undefined &&
          command.settings === undefined
        if (!onlyUnlock)
          return { ok: false, error: editorError("cursor_range_locked", "Cursor range is locked") }
      }
      if (command.kind === "resize-cursor-range") {
        const nextStart = command.startMs ?? found.range.startMs
        const nextEnd = command.endMs ?? found.range.startMs + found.range.durationMs
        if (nextStart >= nextEnd) {
          return {
            ok: false,
            error: editorError(
              "invalid_cursor_range",
              "Cursor range end must be greater than start",
            ),
          }
        }
      }
      if (command.kind === "split-cursor-range") {
        const end = found.range.startMs + found.range.durationMs
        if (command.splitTimeMs <= found.range.startMs || command.splitTimeMs >= end) {
          return {
            ok: false,
            error: editorError("invalid_cursor_split", "Split point is outside cursor range"),
          }
        }
      }
      return { ok: true, value: undefined }
    }
    case "add-zoom-segment": {
      if (command.startMs >= command.endMs) {
        return {
          ok: false,
          error: editorError("invalid_zoom_segment", "Zoom segment end must be greater than start"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "regenerate-zoom-suggestions": {
      const valid = validateZoomSegments(command.segments)
      return valid.ok ? { ok: true, value: undefined } : valid
    }
    case "split-zoom-segment":
    case "resize-zoom-segment":
    case "update-zoom-segment":
    case "delete-zoom-segment": {
      const segment = findZoomSegment(state, command.segmentId)
      if (!segment) {
        return { ok: false, error: editorError("zoom_segment_not_found", "Zoom segment not found") }
      }
      if (segment.locked) {
        const onlyUnlock =
          command.kind === "update-zoom-segment" &&
          command.locked === false &&
          command.startMs === undefined &&
          command.endMs === undefined &&
          command.target === undefined &&
          command.scale === undefined &&
          command.easing === undefined &&
          command.enabled === undefined &&
          command.mode === undefined &&
          command.source === undefined &&
          command.preset === undefined
        if (!onlyUnlock) {
          return { ok: false, error: editorError("zoom_segment_locked", "Zoom segment is locked") }
        }
      }
      if (command.kind === "split-zoom-segment") {
        const end = segment.startMs + segment.durationMs
        if (command.splitTimeMs <= segment.startMs || command.splitTimeMs >= end) {
          return {
            ok: false,
            error: editorError("invalid_zoom_split", "Split point is outside zoom segment"),
          }
        }
      }
      if (command.kind === "resize-zoom-segment" || command.kind === "update-zoom-segment") {
        const nextStart = command.startMs ?? segment.startMs
        const nextEnd = command.endMs ?? segment.startMs + segment.durationMs
        if (nextStart >= nextEnd) {
          return {
            ok: false,
            error: editorError(
              "invalid_zoom_segment",
              "Zoom segment end must be greater than start",
            ),
          }
        }
      }
      return { ok: true, value: undefined }
    }
    case "delete-zoom-segments": {
      const segments = command.segmentIds.map((id) => findZoomSegment(state, id))
      if (segments.some((segment) => !segment)) {
        return { ok: false, error: editorError("zoom_segment_not_found", "Zoom segment not found") }
      }
      if (segments.some((segment) => segment?.locked)) {
        return { ok: false, error: editorError("zoom_segment_locked", "Zoom segment is locked") }
      }
      return { ok: true, value: undefined }
    }
    case "add-camera-layout": {
      if (cameraLayoutLaneLocked(state)) {
        return {
          ok: false,
          error: editorError("camera_layout_lane_locked", "The camera layouts lane is locked"),
        }
      }
      if (command.startMs >= command.endMs) {
        return {
          ok: false,
          error: editorError(
            "invalid_camera_layout",
            "Camera layout end must be greater than start",
          ),
        }
      }
      return { ok: true, value: undefined }
    }
    case "split-camera-layout":
    case "resize-camera-layout":
    case "update-camera-layout":
    case "delete-camera-layout": {
      if (cameraLayoutLaneLocked(state)) {
        return {
          ok: false,
          error: editorError("camera_layout_lane_locked", "The camera layouts lane is locked"),
        }
      }
      const segment = findCameraLayoutSegment(state, command.segmentId)
      if (!segment) {
        return {
          ok: false,
          error: editorError("camera_layout_not_found", "Camera layout segment not found"),
        }
      }
      if (segment.locked) {
        const onlyUnlock =
          command.kind === "update-camera-layout" &&
          command.locked === false &&
          command.startMs === undefined &&
          command.endMs === undefined &&
          command.layout === undefined &&
          command.pip === undefined &&
          command.transitionInMs === undefined &&
          command.transitionOutMs === undefined &&
          command.easing === undefined &&
          command.enabled === undefined &&
          command.label === undefined
        if (!onlyUnlock) {
          return {
            ok: false,
            error: editorError("camera_layout_locked", "Camera layout segment is locked"),
          }
        }
      }
      if (command.kind === "split-camera-layout") {
        const end = segment.startMs + segment.durationMs
        if (command.splitTimeMs <= segment.startMs || command.splitTimeMs >= end) {
          return {
            ok: false,
            error: editorError(
              "invalid_camera_layout_split",
              "Split point is outside the camera layout segment",
            ),
          }
        }
      }
      if (command.kind === "resize-camera-layout" || command.kind === "update-camera-layout") {
        const nextStart = command.startMs ?? segment.startMs
        const nextEnd = command.endMs ?? segment.startMs + segment.durationMs
        if (nextStart >= nextEnd) {
          return {
            ok: false,
            error: editorError(
              "invalid_camera_layout",
              "Camera layout end must be greater than start",
            ),
          }
        }
      }
      return { ok: true, value: undefined }
    }
    case "delete-camera-layouts": {
      if (cameraLayoutLaneLocked(state)) {
        return {
          ok: false,
          error: editorError("camera_layout_lane_locked", "The camera layouts lane is locked"),
        }
      }
      const segments = command.segmentIds.map((id) => findCameraLayoutSegment(state, id))
      if (segments.some((segment) => !segment)) {
        return {
          ok: false,
          error: editorError("camera_layout_not_found", "Camera layout segment not found"),
        }
      }
      if (segments.some((segment) => segment?.locked)) {
        return {
          ok: false,
          error: editorError("camera_layout_locked", "Camera layout segment is locked"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "generate-camera-silence-layouts": {
      if (cameraLayoutLaneLocked(state)) {
        return {
          ok: false,
          error: editorError("camera_layout_lane_locked", "The camera layouts lane is locked"),
        }
      }
      if (command.durationMs <= 0) {
        return {
          ok: false,
          error: editorError("invalid_camera_layout", "Timeline has no duration"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "update-canvas":
      return { ok: true, value: undefined }
    case "update-smart-zoom-settings":
      return { ok: true, value: undefined }
    case "update-cursor-settings":
      return { ok: true, value: undefined }
    case "apply-look":
      return { ok: true, value: undefined }
    case "trim-timeline-ends": {
      if (command.startMs >= command.endMs) {
        return {
          ok: false,
          error: editorError("invalid_trim", "Trim end must be greater than start"),
        }
      }
      return { ok: true, value: undefined }
    }
    case "add-annotation-clip":
    case "add-text-clip":
    case "add-image-clip":
    case "add-video-clip":
    case "add-external-audio-clip":
      return { ok: true, value: undefined }
    case "update-annotation-clip":
    case "update-text-clip":
    case "update-image-clip":
    case "update-video-clip": {
      const found = findClip(state, command.clipId)
      if (!found) return { ok: false, error: editorError("clip_not_found", "Clip not found") }
      const trackResult = checkTrackLocked(found.track)
      if (!trackResult.ok) return trackResult
      return { ok: true, value: undefined }
    }
    default:
      return { ok: false, error: editorError("unknown_command", "Unknown command kind") }
  }
}

export function applyCommand(
  state: TimelineState,
  command: CommandRecord,
): CommandResult<TimelineState> {
  const can = canApplyCommand(state, command)
  if (!can.ok) return can

  switch (command.kind) {
    case "add-marker":
      return applyAddMarker(state, command)
    case "update-marker":
      return applyUpdateMarker(state, command)
    case "delete-marker":
      return applyDeleteMarker(state, command)
    case "add-track":
      return applyAddTrack(state, command)
    case "delete-track":
      return applyDeleteTrack(state, command)
    case "move-track":
      return applyMoveTrack(state, command)
    case "reorder-tracks":
      return applyReorderTracks(state, command)
    case "trim-clip":
      return applyTrimClip(state, command)
    case "set-clip-speed":
      return applySetClipSpeed(state, command)
    case "split-clip":
      return applySplitClip(state, command)
    case "split-all-clips":
      return applySplitAllClips(state, command)
    case "move-clip":
      return applyMoveClip(state, command)
    case "duplicate-clip":
      return applyDuplicateClip(state, command)
    case "move-clips":
      return applyMoveClips(state, command)
    case "duplicate-clips":
      return applyDuplicateClips(state, command)
    case "delete-clip":
      return applyDeleteClip(state, command)
    case "delete-clips":
      return applyDeleteClips(state, command)
    case "group-clips":
      return applyGroupClips(state, command)
    case "ungroup-clips":
      return applyUngroupClips(state, command)
    case "ripple-delete-clip":
      return applyRippleDeleteClip(state, command)
    case "delete-range":
      return applyDeleteRange(state, command)
    case "ripple-delete-range":
      return applyRippleDeleteRange(state, command)
    case "ripple-delete-ranges":
      return applyRippleDeleteRanges(state, command)
    case "ripple-delete-clips":
      return applyRippleDeleteClips(state, command)
    case "update-track":
      return applyUpdateTrack(state, command)
    case "update-clip-audio":
      return applyUpdateClipAudio(state, command)
    case "update-clip-transform":
      return applyUpdateClipTransform(state, command)
    case "update-camera-frame":
      return applyUpdateCameraFrame(state, command)
    case "apply-camera-preset":
      return applyApplyCameraPreset(state, command)
    case "set-camera-effects":
      return applySetCameraEffects(state, command)
    case "add-caption-clip":
      return applyAddCaptionClip(state, command)
    case "update-caption-clip":
      return applyUpdateCaptionClip(state, command)
    case "update-caption-track":
      return applyUpdateCaptionTrack(state, command)
    case "import-caption-cues":
      return applyImportCaptionCues(state, command)
    case "merge-caption-clips":
      return applyMergeCaptionClips(state, command)
    case "replace-caption-text":
      return applyReplaceCaptionText(state, command)
    case "resync-caption-track":
      return applyResyncCaptionTrack(state, command)
    case "add-mask-clip":
      return applyAddMaskClip(state, command)
    case "update-mask-clip":
      return applyUpdateMaskClip(state, command)
    case "add-annotation-clip":
      return applyAddAnnotationClip(state, command)
    case "update-annotation-clip":
      return applyUpdateAnnotationClip(state, command)
    case "add-text-clip":
      return applyAddTextClip(state, command)
    case "update-text-clip":
      return applyUpdateTextClip(state, command)
    case "add-image-clip":
      return applyAddImageClip(state, command)
    case "update-image-clip":
      return applyUpdateImageClip(state, command)
    case "add-video-clip":
      return applyAddVideoClip(state, command)
    case "update-video-clip":
      return applyUpdateVideoClip(state, command)
    case "add-external-audio-clip":
      return applyAddExternalAudioClip(state, command)
    case "update-canvas":
      return applyUpdateCanvas(state, command)
    case "update-smart-zoom-settings":
      return applyUpdateSmartZoomSettings(state, command)
    case "update-cursor-settings":
      return applyUpdateCursorSettings(state, command)
    case "apply-look":
      return applyApplyLook(state, command)
    case "add-cursor-range":
      return applyAddCursorRange(state, command)
    case "split-cursor-range":
      return applySplitCursorRange(state, command)
    case "resize-cursor-range":
      return applyResizeCursorRange(state, command)
    case "update-cursor-range":
      return applyUpdateCursorRange(state, command)
    case "delete-cursor-range":
      return applyDeleteCursorRange(state, command)
    case "add-zoom-segment":
      return applyAddZoomSegment(state, command)
    case "update-zoom-segment":
      return applyUpdateZoomSegment(state, command)
    case "split-zoom-segment":
      return applySplitZoomSegment(state, command)
    case "resize-zoom-segment":
      return applyResizeZoomSegment(state, command)
    case "delete-zoom-segment":
      return applyDeleteZoomSegment(state, command)
    case "delete-zoom-segments":
      return applyDeleteZoomSegments(state, command)
    case "regenerate-zoom-suggestions":
      return applyRegenerateZoomSuggestions(state, command)
    case "add-camera-layout":
      return applyAddCameraLayout(state, command)
    case "update-camera-layout":
      return applyUpdateCameraLayout(state, command)
    case "split-camera-layout":
      return applySplitCameraLayout(state, command)
    case "resize-camera-layout":
      return applyResizeCameraLayout(state, command)
    case "delete-camera-layout":
      return applyDeleteCameraLayout(state, command)
    case "delete-camera-layouts":
      return applyDeleteCameraLayouts(state, command)
    case "generate-camera-silence-layouts":
      return applyGenerateCameraSilenceLayouts(state, command)
    case "trim-timeline-ends":
      return applyTrimTimelineEnds(state, command)
    default:
      return { ok: false, error: editorError("unknown_command", "Unknown command kind") }
  }
}

// Markers double as export chapters; clamping them to the media extent keeps a
// stray marker from inflating the total duration and exporting a dead tail.
function mediaEndMs(state: TimelineState): number {
  let end = 0
  for (const track of state.tracks) {
    for (const clip of track.clips) {
      end = Math.max(end, clip.startMs + clip.durationMs)
    }
  }
  return end
}

function clampMarkerTime(state: TimelineState, timeMs: number): number {
  const rounded = Math.max(0, Math.round(timeMs))
  const end = mediaEndMs(state)
  return end > 0 ? Math.min(rounded, end) : rounded
}

function applyAddMarker(
  state: TimelineState,
  command: AddMarkerCommand,
): CommandResult<TimelineState> {
  const roundedTime = clampMarkerTime(state, command.timeMs)
  const marker = {
    id: command.markerId ?? `marker:${roundedTime}:${command.label}`,
    timeMs: roundedTime,
    label: command.label,
    color: command.color,
  }
  return {
    ok: true,
    value: {
      ...state,
      markers: [...state.markers, marker].sort(
        (a, b) => a.timeMs - b.timeMs || a.id.localeCompare(b.id),
      ),
      updatedAt: now(),
    },
  }
}

function applyUpdateMarker(
  state: TimelineState,
  command: UpdateMarkerCommand,
): CommandResult<TimelineState> {
  const marker = state.markers.find((candidate) => candidate.id === command.markerId)
  if (!marker) {
    return { ok: false, error: editorError("marker_not_found", "Marker not found") }
  }
  const nextMarker = {
    ...marker,
    ...(command.timeMs === undefined ? {} : { timeMs: clampMarkerTime(state, command.timeMs) }),
    ...(command.label === undefined ? {} : { label: command.label }),
    ...(command.color === undefined ? {} : { color: command.color }),
  }
  return {
    ok: true,
    value: {
      ...state,
      markers: state.markers
        .map((candidate) => (candidate.id === command.markerId ? nextMarker : candidate))
        .sort((a, b) => a.timeMs - b.timeMs || a.id.localeCompare(b.id)),
      updatedAt: now(),
    },
  }
}

function applyDeleteMarker(
  state: TimelineState,
  command: DeleteMarkerCommand,
): CommandResult<TimelineState> {
  return {
    ok: true,
    value: {
      ...state,
      markers: state.markers.filter((m) => m.id !== command.markerId),
      updatedAt: now(),
    },
  }
}

function applyAddTrack(
  state: TimelineState,
  command: AddTrackCommand,
): CommandResult<TimelineState> {
  const track: TimelineTrack = {
    id: command.trackId ?? `track:${command.trackKind}:${command.trackName ?? "track"}`,
    kind: command.trackKind,
    name: command.trackName ?? `${command.trackKind} track`,
    muted: false,
    locked: false,
    solo: false,
    volume: 1,
    clips: [],
  }
  return { ok: true, value: { ...state, tracks: [...state.tracks, track], updatedAt: now() } }
}

function applyDeleteTrack(
  state: TimelineState,
  command: DeleteTrackCommand,
): CommandResult<TimelineState> {
  const track = findTrack(state, command.trackId)
  if (!track) {
    return { ok: false, error: editorError("track_not_found", "Track not found") }
  }
  if (track.kind === "camera-layouts") {
    // The lane is the anchor row for `cameraLayouts`; deleting it would strand
    // the segments with nowhere to edit them.
    return {
      ok: false,
      error: editorError(
        "camera_layout_lane_required",
        "The camera layouts lane cannot be deleted",
      ),
    }
  }
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  return {
    ok: true,
    value: {
      ...state,
      tracks: state.tracks.filter((t) => t.id !== command.trackId),
      updatedAt: now(),
    },
  }
}

function applyMoveTrack(
  state: TimelineState,
  command: MoveTrackCommand,
): CommandResult<TimelineState> {
  const currentIndex = state.tracks.findIndex((t) => t.id === command.trackId)
  if (currentIndex === -1) {
    return { ok: false, error: editorError("track_not_found", "Track not found") }
  }
  const track = state.tracks[currentIndex]
  if (!track) {
    return { ok: false, error: editorError("track_not_found", "Track not found") }
  }
  const targetIndex = Math.max(0, Math.min(state.tracks.length - 1, command.newIndex))
  if (currentIndex === targetIndex) {
    return { ok: true, value: state }
  }
  const tracks = [...state.tracks]
  tracks.splice(currentIndex, 1)
  tracks.splice(targetIndex, 0, track)
  return {
    ok: true,
    value: {
      ...state,
      tracks,
      updatedAt: now(),
    },
  }
}

function applyReorderTracks(
  state: TimelineState,
  command: ReorderTracksCommand,
): CommandResult<TimelineState> {
  const trackMap = new Map(state.tracks.map((t) => [t.id, t]))
  const nextTracks: TimelineTrack[] = []
  for (const trackId of command.trackIds) {
    const track = trackMap.get(trackId)
    if (track) {
      nextTracks.push(track)
      trackMap.delete(trackId)
    }
  }
  for (const remaining of trackMap.values()) {
    nextTracks.push(remaining)
  }
  return {
    ok: true,
    value: {
      ...state,
      tracks: nextTracks,
      updatedAt: now(),
    },
  }
}

function applyTrimClip(
  state: TimelineState,
  command: TrimClipCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) {
    return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  }
  const { track, clip } = found
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  if (clip.kind === "cursor-effect") {
    const nextStart = command.startMs ?? clip.startMs
    const nextEnd =
      command.sourceOutMs > command.sourceInMs
        ? nextStart +
          Math.round((command.sourceOutMs - command.sourceInMs) / Math.max(clip.speed, 0.001))
        : nextStart + clip.durationMs
    return applyResizeCursorRange(state, {
      kind: "resize-cursor-range",
      name: "Resize cursor range",
      rangeId: clip.id,
      startMs: nextStart,
      endMs: nextEnd,
    })
  }

  const isSourceAnchoredCaption = clip.kind === "caption" && hasCaptionProvenance(clip)
  // A container-anchored caption's source range is a provenance span, not a
  // duration encoding: left trims carry the new edge explicitly in startMs
  // (the far edge holds), while right trims keep working because the command
  // encodes sourceOut as stored-sourceIn + timeline delta.
  const durationMs =
    isSourceAnchoredCaption && command.startMs !== undefined
      ? Math.max(1, clip.startMs + clip.durationMs - command.startMs)
      : Math.round(clipDurationFromSourceRange(command.sourceInMs, command.sourceOutMs, clip.speed))
  const nextClip: TimelineClip = {
    ...clip,
    ...(command.startMs === undefined ? {} : { startMs: command.startMs }),
    sourceInMs: command.sourceInMs,
    sourceOutMs: command.sourceOutMs,
    durationMs,
  }
  // Caption clips keep the word timings still inside the trimmed window
  // (rebased for a moved start); survivors that no longer cover the text
  // simply fall back to proportional weighting in the layout engine.
  if (clip.kind === "caption") {
    const offsetMs = nextClip.startMs - clip.startMs
    // The same index set decides which `words` (rebased) AND `sourceWords`
    // (absolute, verbatim) survive the trimmed window.
    const indices = keptCaptionWordIndices(clip.words, offsetMs, nextClip.durationMs)
    const indexSet = indices ? new Set(indices) : null
    finalizeCaptionPiece(
      nextClip as CaptionClip,
      indexSet ? clampCaptionWordTiming(clip.words, offsetMs, nextClip.durationMs) : undefined,
      indexSet ? clip.sourceWords?.filter((_, i) => indexSet.has(i)) : undefined,
      isSourceAnchoredCaption,
    )
  }
  // The generic duration↔source-range invariant can't apply to a clip whose
  // source fields hold a container-time provenance span.
  const valid = isSourceAnchoredCaption
    ? nextClip.durationMs > 0 && nextClip.sourceInMs < nextClip.sourceOutMs
      ? ({ ok: true, value: nextClip } as const)
      : {
          ok: false as const,
          error: editorError("invalid_clip", "Trimmed caption must keep a positive duration"),
        }
    : validateClipBoundaries(nextClip)
  if (!valid.ok) return valid

  const withClip = replaceClipInState(state, track.id, command.clipId, valid.value)
  const trackResult = sortAndValidateTrack(withClip, track.id)
  if (!trackResult.ok) return trackResult

  return { ok: true, value: updateTrackInState(withClip, track.id, trackResult.value) }
}

/**
 * Envelope fields for an audio piece created by a split or range delete.
 * Audio only: video clips have no fade/volume envelope to partition.
 */
/** Track kinds whose clips carry a playable source that can be retimed. */
const RETIMABLE_TRACK_KINDS = new Set<TimelineTrack["kind"]>(["screen", "camera", "audio"])

/**
 * Retime a clip selection: duration becomes `(sourceOut − sourceIn) / speed`,
 * the whole retime unit (grouped members + span-aligned screen/camera/mic
 * siblings) moves together, and later timeline content is remapped through the
 * time warp (clip speed #9 / F5). Non-ripple mode leaves later clips in place
 * and fails if the changed clip would overlap them.
 */
function applySetClipSpeed(
  state: TimelineState,
  command: SetClipSpeedCommand,
): CommandResult<TimelineState> {
  const selected = new Map<string, TimelineClip>()
  let spanStartMs = 0
  let spanEndMs = 0
  for (const clipId of command.clipIds) {
    const found = findClip(state, clipId)
    if (!found) {
      return { ok: false, error: editorError("clip_not_found", "Clip not found") }
    }
    if (found.track.locked) {
      return {
        ok: false,
        error: editorError("track_locked", `Track "${found.track.name}" is locked`),
      }
    }
    if (selected.size === 0) {
      spanStartMs = found.clip.startMs
      spanEndMs = found.clip.startMs + found.clip.durationMs
    }
    selected.set(clipId, found.clip)
  }

  // Recorded siblings share the span (screen + camera + mic) and always follow
  // the retime; grouped members follow their group even when their span
  // differs (each gets its own `sourceSpan / speed` duration).
  const retime = new Map(selected)
  const groupIds = new Set(
    [...selected.values()]
      .map((clip) => getClipGroupId(clip))
      .filter((groupId): groupId is string => groupId !== undefined),
  )
  for (const track of state.tracks) {
    if (track.locked || !RETIMABLE_TRACK_KINDS.has(track.kind)) continue
    for (const clip of track.clips) {
      if (retime.has(clip.id)) continue
      const groupId = getClipGroupId(clip)
      const sameSpan = clip.startMs === spanStartMs && clip.startMs + clip.durationMs === spanEndMs
      if (sameSpan || (groupId !== undefined && groupIds.has(groupId))) {
        retime.set(clip.id, clip)
      }
    }
  }
  // Explicit multi-selections must be span-aligned; group members may differ
  // because each one is retimed against its own source span.
  for (const clip of selected.values()) {
    if (clip.startMs !== spanStartMs || clip.startMs + clip.durationMs !== spanEndMs) {
      return {
        ok: false,
        error: editorError("clip_speed_span", "Speed requires clips that share the same span"),
      }
    }
  }

  const primary = retime.get(command.clipIds[0])
  if (!primary) {
    return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  }
  const sourceSpanMs = primary.sourceOutMs - primary.sourceInMs
  if (sourceSpanMs <= 0) {
    return { ok: false, error: editorError("invalid_clip", "Clip has no source range") }
  }

  const fps = state.canvas.fps
  // Frame-snapped duration for one clip at the requested rate. Group members
  // with a different span keep their own placement and get their own length.
  const retimedDurationMs = (clip: TimelineClip): number =>
    Math.max(
      1,
      snapRangeEdgeToFrame(
        clip.startMs + Math.round((clip.sourceOutMs - clip.sourceInMs) / command.speed),
        fps,
      ) - clip.startMs,
    )
  const nextDurationMs = retimedDurationMs(primary)
  if (
    retime.size === 1 &&
    nextDurationMs === spanEndMs - spanStartMs &&
    primary.speed === command.speed
  ) {
    return { ok: true, value: state }
  }

  const retimeIds = new Set(retime.keys())
  const withSpeed: TimelineState = {
    ...state,
    tracks: state.tracks.map((track) =>
      track.clips.some((clip) => retimeIds.has(clip.id))
        ? {
            ...track,
            clips: track.clips.map((clip) =>
              retimeIds.has(clip.id)
                ? { ...clip, speed: command.speed, durationMs: retimedDurationMs(clip) }
                : clip,
            ),
          }
        : track,
    ),
    updatedAt: now(),
  }

  let next = warpTimeline(withSpeed, spanStartMs, spanEndMs, nextDurationMs, {
    ripple: command.ripple,
    excludeClipIds: retimeIds,
  })
  // Every lane changed by the warp is re-sorted and overlap-checked; single-lane
  // media tracks reject a non-ripple speed change that would cover the next clip.
  for (const track of next.tracks) {
    const result = sortAndValidateTrack(next, track.id)
    if (!result.ok) return result
    next = updateTrackInState(next, track.id, result.value)
  }
  return { ok: true, value: next }
}

function audioPieceEnvelope(
  clip: TimelineClip,
  piece: {
    durationMs: number
    sourceInMs: number
    keepFadeIn: boolean
    keepFadeOut: boolean
  },
): Pick<AudioClip, "fadeInMs" | "fadeOutMs" | "volumeKeyframes"> | Record<string, never> {
  if (clip.kind !== "audio") return {}
  return partitionAudioEnvelope(clip, piece)
}

function applySplitClip(
  state: TimelineState,
  command: SplitClipCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) {
    return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  }
  const { track, clip } = found
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  if (clip.kind === "cursor-effect") {
    return applySplitCursorRange(state, {
      kind: "split-cursor-range",
      name: "Split cursor range",
      rangeId: clip.id,
      splitTimeMs: command.splitTimeMs,
      leftRangeId: command.leftClipId,
      rightRangeId: command.rightClipId,
    })
  }

  const clipEndMs = clip.startMs + clip.durationMs
  if (command.splitTimeMs <= clip.startMs + 1 || command.splitTimeMs >= clipEndMs - 1) {
    return { ok: false, error: editorError("invalid_split", "Split time is outside the clip") }
  }

  const isSynthetic =
    clip.sourceOutMs <= clip.sourceInMs ||
    clip.kind === "annotation" ||
    clip.kind === "text" ||
    clip.kind === "mask" ||
    clip.kind === "image"
  // A container-anchored caption's source span only covers its words — a
  // split inside the lead/tail padding would fail the media-range check, so
  // the provisional fields below are placeholders: finalizeCaptionPiece
  // re-anchors each half to its kept sourceWords (or timeline base).
  const anchoredCaption = !isSynthetic && clip.kind === "caption" && hasCaptionProvenance(clip)

  let leftDuration: number
  let rightDuration: number
  let leftSourceIn: number
  let leftSourceOut: number
  let rightSourceIn: number
  let rightSourceOut: number

  if (isSynthetic) {
    const offsetMs = command.splitTimeMs - clip.startMs
    leftDuration = offsetMs
    rightDuration = clip.durationMs - offsetMs
    leftSourceIn = 0
    leftSourceOut = offsetMs
    rightSourceIn = 0
    rightSourceOut = rightDuration
  } else if (anchoredCaption) {
    leftDuration = command.splitTimeMs - clip.startMs
    rightDuration = clip.durationMs - leftDuration
    leftSourceIn = clip.sourceInMs
    leftSourceOut = clip.sourceOutMs
    rightSourceIn = clip.sourceInMs
    rightSourceOut = clip.sourceOutMs
  } else {
    const mappedSplitSource = timelineToSource(clip, command.splitTimeMs)
    if (mappedSplitSource === null) {
      return {
        ok: false,
        error: editorError("invalid_split", "Split point is outside the source range"),
      }
    }
    const splitSource = Math.round(mappedSplitSource)
    if (splitSource <= clip.sourceInMs || splitSource >= clip.sourceOutMs) {
      return {
        ok: false,
        error: editorError("invalid_split", "Split point is outside the source range"),
      }
    }
    leftDuration = command.splitTimeMs - clip.startMs
    rightDuration = clip.durationMs - leftDuration
    leftSourceIn = clip.sourceInMs
    leftSourceOut = splitSource
    rightSourceIn = splitSource
    rightSourceOut = clip.sourceOutMs
  }

  const leftClipId = command.leftClipId ?? `${clip.id}:split:${command.splitTimeMs}:left`
  const rightClipId = command.rightClipId ?? `${clip.id}:split:${command.splitTimeMs}:right`

  // Caption text splits at the word boundary nearest the cut so halves carry
  // only their own words (single-word cues keep the full text on both).
  const captionSplit =
    clip.kind === "caption"
      ? splitCaptionText(clip.text, (command.splitTimeMs - clip.startMs) / clip.durationMs)
      : null
  // Stored word timings partition by the same boundary index — an
  // inconsistent partition drops rather than mis-times karaoke.
  const captionWordParts =
    clip.kind === "caption" && captionSplit
      ? partitionCaptionWordTiming(
          clip.words,
          captionSplit[0],
          captionSplit[1],
          command.splitTimeMs - clip.startMs,
        )
      : undefined
  // `sourceWords` shares the index boundary but is absolute container ms —
  // sliced, never rebased.
  const captionSourceParts =
    clip.kind === "caption" && captionSplit
      ? partitionCaptionWordTimingByIndex(clip.sourceWords, captionSplit[0], captionSplit[1])
      : undefined

  // A split leaves each half with only its own real edge: the left piece keeps
  // the clip's fade-in, the right piece its fade-out. Copies of both would fade
  // at every one of Smart Cut's hundreds of splices.
  const left: TimelineClip = {
    ...clip,
    id: leftClipId,
    durationMs: leftDuration,
    sourceInMs: leftSourceIn,
    sourceOutMs: leftSourceOut,
    ...(captionSplit ? { text: captionSplit[0] } : {}),
    ...audioPieceEnvelope(clip, {
      durationMs: leftDuration,
      sourceInMs: leftSourceIn,
      keepFadeIn: true,
      keepFadeOut: false,
    }),
  }

  const right: TimelineClip = {
    ...clip,
    id: rightClipId,
    startMs: command.splitTimeMs,
    durationMs: rightDuration,
    sourceInMs: rightSourceIn,
    sourceOutMs: rightSourceOut,
    ...(captionSplit ? { text: captionSplit[1] } : {}),
    ...audioPieceEnvelope(clip, {
      durationMs: rightDuration,
      sourceInMs: rightSourceIn,
      keepFadeIn: false,
      keepFadeOut: true,
    }),
  }
  if (clip.kind === "caption") {
    const hadProvenance = hasCaptionProvenance(clip)
    finalizeCaptionPiece(
      left as CaptionClip,
      captionWordParts?.left,
      captionWordParts?.left !== undefined ? captionSourceParts?.left : undefined,
      hadProvenance,
    )
    finalizeCaptionPiece(
      right as CaptionClip,
      captionWordParts?.right,
      captionWordParts?.right !== undefined ? captionSourceParts?.right : undefined,
      hadProvenance,
    )
  }

  const newClips = track.clips.filter((c) => c.id !== command.clipId).concat(left, right)
  const newTrack: TimelineTrack = { ...track, clips: newClips }
  const trackResult = sortAndValidateTrack(updateTrackInState(state, track.id, newTrack), track.id)
  if (!trackResult.ok) return trackResult

  return { ok: true, value: updateTrackInState(state, track.id, trackResult.value) }
}

function applySplitAllClips(
  state: TimelineState,
  command: SplitAllClipsCommand,
): CommandResult<TimelineState> {
  const splitTimeMs = Math.round(command.splitTimeMs)
  const targetTrackIds = command.trackIds ? new Set(command.trackIds) : null

  let nextState = state
  let splitCount = 0

  for (const track of state.tracks) {
    if (track.locked) continue
    if (targetTrackIds && !targetTrackIds.has(track.id)) continue

    // Find any clip on this track spanning splitTimeMs
    const eligibleClips = track.clips.filter((clip) => {
      if ("locked" in clip && Boolean((clip as { locked?: boolean }).locked)) return false
      const clipEndMs = clip.startMs + clip.durationMs
      return splitTimeMs > clip.startMs + 1 && splitTimeMs < clipEndMs - 1
    })

    if (eligibleClips.length === 0) continue

    let updatedClips = [...track.clips]
    let trackModified = false

    for (const clip of eligibleClips) {
      if (clip.kind === "cursor-effect") {
        const splitOffset = splitTimeMs - clip.startMs
        const left: CursorEffectClip = {
          ...clip,
          id: `${clip.id}:left:${splitTimeMs}`,
          durationMs: splitOffset,
        }
        const right: CursorEffectClip = {
          ...clip,
          id: `${clip.id}:right:${splitTimeMs}`,
          startMs: splitTimeMs,
          durationMs: clip.durationMs - splitOffset,
        }
        updatedClips = updatedClips.filter((c) => c.id !== clip.id).concat(left, right)
        splitCount++
        trackModified = true
        continue
      }

      const isSynthetic =
        clip.sourceOutMs <= clip.sourceInMs ||
        clip.kind === "annotation" ||
        clip.kind === "text" ||
        clip.kind === "mask" ||
        clip.kind === "image"
      // Same anchored-caption handling as applySplitClip — the provisional
      // source fields are placeholders re-anchored by finalizeCaptionPiece.
      const anchoredCaption = !isSynthetic && clip.kind === "caption" && hasCaptionProvenance(clip)

      let leftDuration: number
      let rightDuration: number
      let leftSourceIn: number
      let leftSourceOut: number
      let rightSourceIn: number
      let rightSourceOut: number

      if (isSynthetic) {
        const offsetMs = splitTimeMs - clip.startMs
        leftDuration = offsetMs
        rightDuration = clip.durationMs - offsetMs
        leftSourceIn = 0
        leftSourceOut = offsetMs
        rightSourceIn = 0
        rightSourceOut = rightDuration
      } else if (anchoredCaption) {
        leftDuration = splitTimeMs - clip.startMs
        rightDuration = clip.durationMs - leftDuration
        leftSourceIn = clip.sourceInMs
        leftSourceOut = clip.sourceOutMs
        rightSourceIn = clip.sourceInMs
        rightSourceOut = clip.sourceOutMs
      } else {
        const mappedSplitSource = timelineToSource(clip, splitTimeMs)
        if (mappedSplitSource === null) continue
        const splitSource = Math.round(mappedSplitSource)
        if (splitSource <= clip.sourceInMs || splitSource >= clip.sourceOutMs) continue

        leftDuration = splitTimeMs - clip.startMs
        rightDuration = clip.durationMs - leftDuration
        leftSourceIn = clip.sourceInMs
        leftSourceOut = splitSource
        rightSourceIn = splitSource
        rightSourceOut = clip.sourceOutMs
      }

      const leftClipId = `${clip.id}:split:${splitTimeMs}:left`
      const rightClipId = `${clip.id}:split:${splitTimeMs}:right`

      // Same caption-text split as applySplitClip — no duplicated cue text.
      const captionSplit =
        clip.kind === "caption"
          ? splitCaptionText(clip.text, (splitTimeMs - clip.startMs) / clip.durationMs)
          : null
      const captionWordParts =
        clip.kind === "caption" && captionSplit
          ? partitionCaptionWordTiming(
              clip.words,
              captionSplit[0],
              captionSplit[1],
              splitTimeMs - clip.startMs,
            )
          : undefined
      const captionSourceParts =
        clip.kind === "caption" && captionSplit
          ? partitionCaptionWordTimingByIndex(clip.sourceWords, captionSplit[0], captionSplit[1])
          : undefined

      const left: TimelineClip = {
        ...clip,
        id: leftClipId,
        durationMs: leftDuration,
        sourceInMs: leftSourceIn,
        sourceOutMs: leftSourceOut,
        ...(captionSplit ? { text: captionSplit[0] } : {}),
      }

      const right: TimelineClip = {
        ...clip,
        id: rightClipId,
        startMs: splitTimeMs,
        durationMs: rightDuration,
        sourceInMs: rightSourceIn,
        sourceOutMs: rightSourceOut,
        ...(captionSplit ? { text: captionSplit[1] } : {}),
      }
      if (clip.kind === "caption") {
        const hadProvenance = hasCaptionProvenance(clip)
        finalizeCaptionPiece(
          left as CaptionClip,
          captionWordParts?.left,
          captionWordParts?.left !== undefined ? captionSourceParts?.left : undefined,
          hadProvenance,
        )
        finalizeCaptionPiece(
          right as CaptionClip,
          captionWordParts?.right,
          captionWordParts?.right !== undefined ? captionSourceParts?.right : undefined,
          hadProvenance,
        )
      }

      updatedClips = updatedClips.filter((c) => c.id !== clip.id).concat(left, right)
      splitCount++
      trackModified = true
    }

    if (!trackModified) continue

    const updatedTrack: TimelineTrack = { ...track, clips: updatedClips }
    if (track.kind === "cursor") {
      const valid = validateCursorRanges(updatedTrack)
      if (!valid.ok) return valid
      nextState = updateTrackInState(nextState, track.id, valid.value)
    } else {
      const trackResult = sortAndValidateTrack(
        updateTrackInState(nextState, track.id, updatedTrack),
        track.id,
      )
      if (!trackResult.ok) return trackResult
      nextState = updateTrackInState(nextState, track.id, trackResult.value)
    }
  }

  // Handle zoom segments if zoom track is present and unlocked
  const zoomTrack = nextState.tracks.find((t) => t.kind === "zoom")
  if (!zoomTrack?.locked && (!targetTrackIds || (zoomTrack && targetTrackIds.has(zoomTrack.id)))) {
    const zoomSegments = getManualZoomSegments(nextState)
    const eligibleZoom = zoomSegments.find(
      (segment) =>
        !segment.locked &&
        splitTimeMs > segment.startMs + 1 &&
        splitTimeMs < segment.startMs + segment.durationMs - 1,
    )
    if (eligibleZoom) {
      const leftDuration = splitTimeMs - eligibleZoom.startMs
      const left: ManualZoomSegment = {
        ...eligibleZoom,
        id: `${eligibleZoom.id}:left:${splitTimeMs}`,
        durationMs: leftDuration,
      }
      const right: ManualZoomSegment = {
        ...eligibleZoom,
        id: `${eligibleZoom.id}:right:${splitTimeMs}`,
        startMs: splitTimeMs,
        durationMs: eligibleZoom.durationMs - leftDuration,
      }
      const updatedSegments = zoomSegments
        .filter((s) => s.id !== eligibleZoom.id)
        .concat(left, right)
      const valid = validateZoomSegments(updatedSegments)
      if (!valid.ok) return valid
      nextState = { ...nextState, zoomSegments: valid.value, updatedAt: now() }
      splitCount++
    }
  }

  if (splitCount === 0) {
    return {
      ok: false,
      error: editorError("no_clips_to_split", "No clips found at split position"),
    }
  }

  return { ok: true, value: { ...nextState, updatedAt: now() } }
}

function applyMoveClip(
  state: TimelineState,
  command: MoveClipCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) {
    return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  }
  const { track, clip, clipIndex } = found

  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  if (command.newStartMs < 0) {
    return { ok: false, error: editorError("invalid_move", "Clip cannot start before zero") }
  }

  const targetTrackId = command.newTrackId ?? track.id
  const targetTrack = findTrack(state, targetTrackId)
  if (!targetTrack) {
    return { ok: false, error: editorError("track_not_found", "Target track not found") }
  }
  if (targetTrack.locked) {
    return {
      ok: false,
      error: editorError("track_locked", `Track "${targetTrack.name}" is locked`),
    }
  }
  const targetAcceptsClip = trackAcceptsClipKind(targetTrack.kind, clip.kind)
  if (!targetAcceptsClip) {
    return {
      ok: false,
      error: editorError("invalid_move", "Clip kind does not match target track"),
    }
  }

  if (targetTrackId === track.id) {
    const newClips = [...track.clips]
    newClips[clipIndex] = { ...clip, startMs: command.newStartMs }
    const trackResult = sortAndValidateTrack(
      updateTrackInState(state, track.id, { ...track, clips: newClips }),
      track.id,
    )
    if (!trackResult.ok) return trackResult
    return { ok: true, value: updateTrackInState(state, track.id, trackResult.value) }
  }

  const sourceClips = track.clips.filter((c) => c.id !== command.clipId)
  const targetClips = [...targetTrack.clips, { ...clip, startMs: command.newStartMs }]
  const sourceResult = sortAndValidateTrack(
    updateTrackInState(state, track.id, { ...track, clips: sourceClips }),
    track.id,
  )
  if (!sourceResult.ok) return sourceResult

  const withSource = updateTrackInState(state, track.id, sourceResult.value)
  const targetResult = sortAndValidateTrack(
    updateTrackInState(withSource, targetTrack.id, { ...targetTrack, clips: targetClips }),
    targetTrack.id,
  )
  if (!targetResult.ok) return targetResult

  return { ok: true, value: updateTrackInState(withSource, targetTrack.id, targetResult.value) }
}

function applyMoveClips(
  state: TimelineState,
  command: MoveClipsCommand,
): CommandResult<TimelineState> {
  const clipIds = new Set(command.clipIds)
  let next = state
  for (const track of state.tracks) {
    const clips = track.clips.map((clip) =>
      clipIds.has(clip.id) ? { ...clip, startMs: clip.startMs + command.deltaMs } : clip,
    )
    const trackResult = sortAndValidateTrack(
      updateTrackInState(next, track.id, { ...track, clips }),
      track.id,
    )
    if (!trackResult.ok) return trackResult
    next = updateTrackInState(next, track.id, trackResult.value)
  }
  return { ok: true, value: { ...next, updatedAt: now() } }
}

function duplicateClipWithStart(
  clip: TimelineClip,
  newId: string,
  newStartMs: number,
): TimelineClip {
  return { ...clip, id: newId, startMs: newStartMs }
}

function applyDuplicateClip(
  state: TimelineState,
  command: DuplicateClipCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) {
    return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  }
  const { track, clip } = found
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  if (clip.kind === "cursor-effect" && clip.locked) {
    return { ok: false, error: editorError("cursor_range_locked", "Cursor range is locked") }
  }

  const frameMs = Math.round(1000 / Math.max(1, state.canvas.fps))
  let newStartMs = command.newStartMs

  if (newStartMs === undefined) {
    const candidateStartMs = clip.startMs + clip.durationMs + frameMs
    const candidateEndMs = candidateStartMs + clip.durationMs
    const allowsOverlap = trackAllowsOverlap(track)
    const overlaps =
      !allowsOverlap &&
      track.clips.some(
        (c) =>
          c.id !== clip.id &&
          candidateStartMs < c.startMs + c.durationMs &&
          candidateEndMs > c.startMs,
      )

    if (overlaps) {
      const maxEndMs = Math.max(0, ...track.clips.map((c) => c.startMs + c.durationMs))
      newStartMs = maxEndMs + frameMs
    } else {
      newStartMs = candidateStartMs
    }
  }

  if (newStartMs < 0) {
    return {
      ok: false,
      error: editorError("invalid_duplicate", "Duplicate cannot start before zero"),
    }
  }

  const newClipId = command.newClipId ?? `${clip.id}:dup:${newStartMs}`
  const newClip = duplicateClipWithStart(clip, newClipId, newStartMs)
  // A lone copy of a grouped clip must not keep the source group — otherwise
  // selecting it would still pull the whole original group into the selection.
  delete newClip.groupId
  const newClips = [...track.clips, newClip]
  const trackResult = sortAndValidateTrack(
    updateTrackInState(state, track.id, { ...track, clips: newClips }),
    track.id,
  )
  if (!trackResult.ok) return trackResult

  return { ok: true, value: updateTrackInState(state, track.id, trackResult.value) }
}

function applyDuplicateClips(
  state: TimelineState,
  command: DuplicateClipsCommand,
): CommandResult<TimelineState> {
  const clipIds = new Set(command.clipIds)
  const foundClips: { track: TimelineTrack; clip: TimelineClip }[] = []
  for (const track of state.tracks) {
    for (const clip of track.clips) {
      if (clipIds.has(clip.id)) {
        if (track.locked) {
          return {
            ok: false,
            error: editorError("track_locked", `Track "${track.name}" is locked`),
          }
        }
        if (clip.kind === "cursor-effect" && clip.locked) {
          return { ok: false, error: editorError("cursor_range_locked", "Cursor range is locked") }
        }
        foundClips.push({ track, clip })
      }
    }
  }
  if (foundClips.length !== command.clipIds.length) {
    return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  }

  const leftmost = Math.min(...foundClips.map(({ clip }) => clip.startMs))
  const rightmost = Math.max(...foundClips.map(({ clip }) => clip.startMs + clip.durationMs))
  const frameMs = Math.round(1000 / Math.max(1, state.canvas.fps))
  let deltaMs = command.deltaMs

  if (deltaMs === undefined) {
    const candidateDeltaMs = rightmost - leftmost + frameMs
    // Check if candidateDelta causes any overlap on affected tracks
    let causesOverlap = false
    for (const { track, clip } of foundClips) {
      const allowsOverlap = trackAllowsOverlap(track)
      if (allowsOverlap) continue
      const targetStart = clip.startMs + candidateDeltaMs
      const targetEnd = targetStart + clip.durationMs
      if (
        track.clips.some(
          (c) =>
            !clipIds.has(c.id) && targetStart < c.startMs + c.durationMs && targetEnd > c.startMs,
        )
      ) {
        causesOverlap = true
        break
      }
    }

    if (causesOverlap) {
      const maxEndAcrossAffected = Math.max(
        0,
        ...foundClips.flatMap(({ track }) => track.clips.map((c) => c.startMs + c.durationMs)),
      )
      deltaMs = maxEndAcrossAffected - leftmost + frameMs
    } else {
      deltaMs = candidateDeltaMs
    }
  }

  if (foundClips.some(({ clip }) => clip.startMs + deltaMs! < 0)) {
    return {
      ok: false,
      error: editorError("invalid_duplicate", "Duplicate cannot start before zero"),
    }
  }

  const effectiveDeltaMs = deltaMs!
  const duplicatedByTrack = new Map<string, TimelineClip[]>()
  // Grouped sources duplicate as a new unit: every distinct source groupId maps
  // to a fresh groupId so the copies stay linked without merging into the
  // original group.
  const remappedGroupIds = new Map<string, string>()
  for (const { track, clip } of foundClips) {
    const newClip = duplicateClipWithStart(
      clip,
      `${clip.id}:dup:${clip.startMs + effectiveDeltaMs}`,
      clip.startMs + effectiveDeltaMs,
    )
    const sourceGroupId = getClipGroupId(clip)
    if (sourceGroupId) {
      let mappedGroupId = remappedGroupIds.get(sourceGroupId)
      if (!mappedGroupId) {
        mappedGroupId = `group:${crypto.randomUUID()}`
        remappedGroupIds.set(sourceGroupId, mappedGroupId)
      }
      newClip.groupId = mappedGroupId
    }
    const trackClips = duplicatedByTrack.get(track.id) ?? []
    trackClips.push(newClip)
    duplicatedByTrack.set(track.id, trackClips)
  }

  let next = state
  for (const [trackId, newClips] of duplicatedByTrack) {
    const track = findTrack(next, trackId)
    if (!track) return { ok: false, error: editorError("track_not_found", "Track not found") }
    const combined = [...track.clips, ...newClips]
    const trackResult = sortAndValidateTrack(
      updateTrackInState(next, trackId, { ...track, clips: combined }),
      trackId,
    )
    if (!trackResult.ok) return trackResult
    next = updateTrackInState(next, trackId, trackResult.value)
  }

  return { ok: true, value: { ...next, updatedAt: now() } }
}

function applyDeleteClip(
  state: TimelineState,
  command: DeleteClipCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) {
    return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  }
  const { track } = found
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  const newTrack: TimelineTrack = {
    ...track,
    clips: track.clips.filter((c) => c.id !== command.clipId),
  }
  return { ok: true, value: updateTrackInState(state, track.id, newTrack) }
}

function clipSegmentsAfterRange(
  clip: TimelineClip,
  deleteStartMs: number,
  deleteEndMs: number,
  ripple: boolean,
): TimelineClip[] {
  if (isClipLocked(clip)) return [clip]
  const clipEndMs = clip.startMs + clip.durationMs
  if (clipEndMs <= deleteStartMs) return [clip]
  if (clip.startMs >= deleteEndMs) {
    return ripple ? [{ ...clip, startMs: clip.startMs - (deleteEndMs - deleteStartMs) }] : [clip]
  }

  const segments: TimelineClip[] = []
  const hasLeft = clip.startMs < deleteStartMs
  const hasRight = clipEndMs > deleteEndMs
  const leftEndMs = Math.min(deleteStartMs, clipEndMs)
  const rightStartMs = Math.max(deleteEndMs, clip.startMs)

  // Captions straddling the cut keep only the words on each kept side; a side
  // whose slice is empty drops out, and a clip sliced on BOTH sides keeps the
  // longer piece with the full text when neither slice has words.
  const isCaption = clip.kind === "caption"
  const leftFrac = hasLeft ? (leftEndMs - clip.startMs) / clip.durationMs : 0
  const rightFrac = hasRight ? (clipEndMs - rightStartMs) / clip.durationMs : 0
  const leftText = isCaption ? sliceCaptionText(clip.text, 0, leftFrac) : null
  const rightText = isCaption ? sliceCaptionText(clip.text, 1 - rightFrac, 1) : null
  const keepLeft = !isCaption || (leftText !== null && leftText !== "")
  const keepRight = !isCaption || (rightText !== null && rightText !== "")
  // Word timings partition by index per kept piece; overlapping indices or
  // the full-text fallback drop the stored list on both sides. `sourceWords`
  // shares the same index slice but keeps absolute container times verbatim.
  const wordParts = isCaption
    ? rangeCaptionWordTiming(
        clip.words,
        keepLeft ? leftText : null,
        keepRight ? rightText : null,
        clip.text,
        rightStartMs - clip.startMs,
      )
    : undefined
  const sourceParts = isCaption
    ? rangeCaptionWordTimingByIndex(
        clip.sourceWords,
        keepLeft ? leftText : null,
        keepRight ? rightText : null,
        clip.text,
      )
    : undefined
  const hadProvenance = isCaption && hasCaptionProvenance(clip)

  if (hasLeft && leftEndMs > clip.startMs && keepLeft) {
    const leftDurationMs = leftEndMs - clip.startMs
    const leftClip: TimelineClip = {
      ...clip,
      durationMs: Math.round(leftDurationMs),
      sourceOutMs: clip.sourceInMs + Math.round(leftDurationMs * clip.speed),
      ...(isCaption ? { text: leftText ?? clip.text } : {}),
      ...audioPieceEnvelope(clip, {
        durationMs: leftDurationMs,
        sourceInMs: clip.sourceInMs,
        keepFadeIn: true,
        keepFadeOut: false,
      }),
    }
    if (isCaption) {
      finalizeCaptionPiece(
        leftClip as CaptionClip,
        wordParts?.left,
        wordParts?.left !== undefined ? sourceParts?.left : undefined,
        hadProvenance,
      )
    }
    segments.push(leftClip)
  }

  if (hasRight && clipEndMs > rightStartMs && keepRight) {
    const rightDurationMs = clipEndMs - rightStartMs
    const nextStartMs = ripple ? deleteStartMs : rightStartMs
    const rightSourceInMs = clip.sourceInMs + Math.round((rightStartMs - clip.startMs) * clip.speed)
    const rightClip: TimelineClip = {
      ...clip,
      id: hasLeft ? `${clip.id}:range:${deleteStartMs}:${deleteEndMs}:right` : clip.id,
      startMs: nextStartMs,
      durationMs: Math.round(rightDurationMs),
      sourceInMs: rightSourceInMs,
      ...(isCaption ? { text: rightText ?? clip.text } : {}),
      ...audioPieceEnvelope(clip, {
        durationMs: rightDurationMs,
        sourceInMs: rightSourceInMs,
        keepFadeIn: false,
        keepFadeOut: true,
      }),
    }
    if (isCaption) {
      finalizeCaptionPiece(
        rightClip as CaptionClip,
        wordParts?.right,
        wordParts?.right !== undefined ? sourceParts?.right : undefined,
        hadProvenance,
      )
    }
    segments.push(rightClip)
  }

  if (isCaption && segments.length === 0 && hasLeft && hasRight) {
    // Both slices emptied — keep the longer piece with the original text.
    // The text no longer matches stored timings — drop them.
    const leftDur = leftEndMs - clip.startMs
    const rightDur = clipEndMs - rightStartMs
    const fallbackRightSourceIn =
      clip.sourceInMs + Math.round((rightStartMs - clip.startMs) * clip.speed)
    const fallback: TimelineClip =
      leftDur >= rightDur
        ? {
            ...clip,
            durationMs: Math.round(leftDur),
            sourceOutMs: clip.sourceInMs + Math.round(leftDur * clip.speed),
            ...audioPieceEnvelope(clip, {
              durationMs: leftDur,
              sourceInMs: clip.sourceInMs,
              keepFadeIn: true,
              keepFadeOut: false,
            }),
          }
        : {
            ...clip,
            startMs: ripple ? deleteStartMs : rightStartMs,
            durationMs: Math.round(rightDur),
            sourceInMs: fallbackRightSourceIn,
            ...audioPieceEnvelope(clip, {
              durationMs: rightDur,
              sourceInMs: fallbackRightSourceIn,
              keepFadeIn: false,
              keepFadeOut: true,
            }),
          }
    finalizeCaptionPiece(fallback as CaptionClip, undefined, undefined, hadProvenance)
    segments.push(fallback)
  }

  return segments
}

function deleteRangeFromTrack(
  track: TimelineTrack,
  deleteStartMs: number,
  deleteEndMs: number,
  ripple: boolean,
): TimelineTrack {
  if (track.locked) return track
  const clips = track.clips.flatMap((clip) =>
    clipSegmentsAfterRange(clip, deleteStartMs, deleteEndMs, ripple),
  )
  return {
    ...track,
    clips: clips.sort((a, b) => a.startMs - b.startMs || a.id.localeCompare(b.id)),
  }
}

/** Minimal shape shared by the zoom and camera-layout effect lanes. */
interface EffectLaneSegment {
  id: string
  startMs: number
  durationMs: number
  locked?: boolean
}

/**
 * Remap one effect-lane segment across a deleted range. Shared by the zoom and
 * camera-layout lanes so a ripple delete cannot desynchronize them.
 */
function laneSegmentsAfterRange<T extends EffectLaneSegment>(
  segments: T[],
  deleteStartMs: number,
  deleteEndMs: number,
  ripple: boolean,
): T[] {
  return segments.flatMap((segment) => {
    if (segment.locked) return [segment]
    const segmentEndMs = segment.startMs + segment.durationMs
    if (segmentEndMs <= deleteStartMs) return [segment]
    if (segment.startMs >= deleteEndMs) {
      return ripple
        ? [{ ...segment, startMs: segment.startMs - (deleteEndMs - deleteStartMs) }]
        : [segment]
    }

    const leftEndMs = Math.min(deleteStartMs, segmentEndMs)
    const rightStartMs = Math.max(deleteEndMs, segment.startMs)
    const hasLeft = segment.startMs < deleteStartMs && leftEndMs > segment.startMs
    const hasRight = segmentEndMs > deleteEndMs && segmentEndMs > rightStartMs

    // If ripple-deleting a range directly inside an existing zoom segment that starts before
    // and ends after the cut, fuse the remaining spans into a single continuous zoom segment
    // so the zoom effect stays active and smoothly continuous across the spliced cut.
    if (ripple && hasLeft && hasRight) {
      const deletedSpan = deleteEndMs - deleteStartMs
      return [
        {
          ...segment,
          durationMs: segment.durationMs - deletedSpan,
        },
      ]
    }

    const next: T[] = []
    if (hasLeft) {
      next.push({ ...segment, durationMs: leftEndMs - segment.startMs })
    }
    if (hasRight) {
      next.push({
        ...segment,
        id:
          next.length > 0
            ? `${segment.id}:range:${deleteStartMs}:${deleteEndMs}:right`
            : segment.id,
        startMs: ripple ? deleteStartMs : rightStartMs,
        durationMs: segmentEndMs - rightStartMs,
      })
    }
    return next
  })
}

function zoomSegmentsAfterRange(
  segments: ManualZoomSegment[],
  deleteStartMs: number,
  deleteEndMs: number,
  ripple: boolean,
): ManualZoomSegment[] {
  return laneSegmentsAfterRange(segments, deleteStartMs, deleteEndMs, ripple)
}

function cameraLayoutsAfterRange(
  segments: CameraLayoutSegment[],
  deleteStartMs: number,
  deleteEndMs: number,
  ripple: boolean,
): CameraLayoutSegment[] {
  return laneSegmentsAfterRange(segments, deleteStartMs, deleteEndMs, ripple)
}

function deleteMarkersInRange(
  markers: TimelineState["markers"],
  deleteStartMs: number,
  deleteEndMs: number,
): TimelineState["markers"] {
  return markers.filter((marker) => marker.timeMs < deleteStartMs || marker.timeMs >= deleteEndMs)
}

function shiftMarkersAfterRipple(
  markers: TimelineState["markers"],
  deleteStartMs: number,
  deleteEndMs: number,
): TimelineState["markers"] {
  const deletedDuration = deleteEndMs - deleteStartMs
  return markers
    .filter((marker) => marker.timeMs < deleteStartMs || marker.timeMs >= deleteEndMs)
    .map((marker) =>
      marker.timeMs >= deleteEndMs
        ? { ...marker, timeMs: marker.timeMs - deletedDuration }
        : marker,
    )
}

function applyDeleteRangeInternal(
  state: TimelineState,
  deleteStartMs: number,
  deleteEndMs: number,
  ripple: boolean,
): TimelineState {
  const isZoomTrackLocked = state.tracks.some((track) => track.kind === "zoom" && track.locked)
  const tracks = state.tracks.map((track) =>
    deleteRangeFromTrack(track, deleteStartMs, deleteEndMs, ripple),
  )
  const markers = ripple
    ? shiftMarkersAfterRipple(state.markers, deleteStartMs, deleteEndMs)
    : deleteMarkersInRange(state.markers, deleteStartMs, deleteEndMs)
  const zoomSegments = isZoomTrackLocked
    ? (state.zoomSegments ?? [])
    : zoomSegmentsAfterRange(getManualZoomSegments(state), deleteStartMs, deleteEndMs, ripple)
  const cameraLayouts = cameraLayoutsAfterRange(
    getCameraLayoutSegments(state),
    deleteStartMs,
    deleteEndMs,
    ripple,
  )
  return { ...state, tracks, markers, zoomSegments, cameraLayouts, updatedAt: now() }
}

function applyDeleteClips(
  state: TimelineState,
  command: DeleteClipsCommand,
): CommandResult<TimelineState> {
  const clipIds = new Set(command.clipIds)
  const tracks = state.tracks.map((track) => ({
    ...track,
    clips: track.clips.filter((clip) => !clipIds.has(clip.id)),
  }))
  return { ok: true, value: { ...state, tracks, updatedAt: now() } }
}

// Members of a previous group keep that membership only while at least one
// sibling stays behind; regrouping replaces the id wholesale, which also lets a
// clip migrate groups without an explicit leave step.
function applyGroupClips(
  state: TimelineState,
  command: GroupClipsCommand,
): CommandResult<TimelineState> {
  const clipIds = new Set(command.clipIds)
  const groupId = command.groupId ?? `group:${crypto.randomUUID()}`
  const tracks = state.tracks.map((track) => ({
    ...track,
    clips: track.clips.map((clip) => (clipIds.has(clip.id) ? { ...clip, groupId } : clip)),
  }))
  return { ok: true, value: { ...state, tracks, updatedAt: now() } }
}

// Clearing the key entirely (rather than setting undefined) keeps serialized
// project files free of dead group fields.
function applyUngroupClips(
  state: TimelineState,
  command: UngroupClipsCommand,
): CommandResult<TimelineState> {
  const clipIds = new Set(command.clipIds)
  const tracks = state.tracks.map((track) => ({
    ...track,
    clips: track.clips.map((clip) => {
      if (!clipIds.has(clip.id)) return clip
      const next = { ...clip }
      delete (next as { groupId?: string }).groupId
      return next
    }),
  }))
  return { ok: true, value: { ...state, tracks, updatedAt: now() } }
}

function applyDeleteRange(
  state: TimelineState,
  command: DeleteRangeCommand,
): CommandResult<TimelineState> {
  return {
    ok: true,
    value: applyDeleteRangeInternal(state, command.startMs, command.endMs, false),
  }
}

function applyRippleDeleteRange(
  state: TimelineState,
  command: RippleDeleteRangeCommand,
): CommandResult<TimelineState> {
  return {
    ok: true,
    value: applyDeleteRangeInternal(state, command.startMs, command.endMs, true),
  }
}

function mergeTimelineRanges(
  ranges: { startMs: number; endMs: number }[],
): { startMs: number; endMs: number }[] {
  if (ranges.length === 0) return []
  const sorted = [...ranges].sort((a, b) => a.startMs - b.startMs || a.endMs - b.endMs)
  const merged: { startMs: number; endMs: number }[] = [sorted[0]]
  for (let i = 1; i < sorted.length; i++) {
    const current = sorted[i]
    const last = merged[merged.length - 1]
    if (current.startMs <= last.endMs) {
      last.endMs = Math.max(last.endMs, current.endMs)
    } else {
      merged.push({ ...current })
    }
  }
  return merged
}

// Smart Cut: delete arbitrary ranges as one undoable command. Overlapping
// ranges are merged, then applied latest-first so earlier coordinates stay
// valid while each deletion shifts the tail.
function applyRippleDeleteRanges(
  state: TimelineState,
  command: RippleDeleteRangesCommand,
): CommandResult<TimelineState> {
  const mergedRanges = mergeTimelineRanges(command.ranges).sort(
    (a, b) => b.startMs - a.startMs || b.endMs - a.endMs,
  )
  let next = state
  for (const range of mergedRanges) {
    if (range.endMs <= range.startMs) continue
    next = applyDeleteRangeInternal(next, range.startMs, range.endMs, true)
  }
  return { ok: true, value: next }
}

function applyRippleDeleteClips(
  state: TimelineState,
  command: RippleDeleteClipsCommand,
): CommandResult<TimelineState> {
  const rawRanges: { startMs: number; endMs: number }[] = []
  for (const id of command.clipIds) {
    const foundClip = findClip(state, id)
    if (foundClip) {
      if (foundClip.track.locked || isClipLocked(foundClip.clip)) continue
      rawRanges.push({
        startMs: foundClip.clip.startMs,
        endMs: foundClip.clip.startMs + foundClip.clip.durationMs,
      })
      continue
    }
    const foundZoom = findZoomSegment(state, id)
    if (foundZoom) {
      const zoomTrackLocked = state.tracks.some((t) => t.kind === "zoom" && t.locked)
      if (zoomTrackLocked || foundZoom.locked) continue
      rawRanges.push({
        startMs: foundZoom.startMs,
        endMs: foundZoom.startMs + foundZoom.durationMs,
      })
    }
  }

  if (rawRanges.length === 0) {
    return { ok: true, value: state }
  }

  const mergedRanges = mergeTimelineRanges(rawRanges).sort(
    (a, b) => b.startMs - a.startMs || b.endMs - a.endMs,
  )

  let next = state
  for (const range of mergedRanges) {
    if (range.endMs <= range.startMs) continue
    next = applyDeleteRangeInternal(next, range.startMs, range.endMs, true)
  }
  return { ok: true, value: next }
}

function applyRippleDeleteClip(
  state: TimelineState,
  command: RippleDeleteClipCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (found) {
    const { track, clip } = found
    if (track.locked) {
      return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
    }
    if (isClipLocked(clip)) {
      return { ok: false, error: editorError("clip_locked", "Clip is locked") }
    }
    return {
      ok: true,
      value: applyDeleteRangeInternal(state, clip.startMs, clip.startMs + clip.durationMs, true),
    }
  }

  const foundZoom = findZoomSegment(state, command.clipId)
  if (foundZoom) {
    const zoomTrackLocked = state.tracks.some((t) => t.kind === "zoom" && t.locked)
    if (zoomTrackLocked) {
      return { ok: false, error: editorError("track_locked", 'Track "Zoom" is locked') }
    }
    if (foundZoom.locked) {
      return { ok: false, error: editorError("zoom_segment_locked", "Zoom segment is locked") }
    }
    return {
      ok: true,
      value: applyDeleteRangeInternal(
        state,
        foundZoom.startMs,
        foundZoom.startMs + foundZoom.durationMs,
        true,
      ),
    }
  }

  return { ok: false, error: editorError("clip_not_found", "Clip not found") }
}

function applyUpdateTrack(
  state: TimelineState,
  command: UpdateTrackCommand,
): CommandResult<TimelineState> {
  const track = findTrack(state, command.trackId)
  if (!track) {
    return { ok: false, error: editorError("track_not_found", "Track not found") }
  }
  if (track.locked && !isOnlyLockChange(command.update, track)) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  const next: TimelineTrack = {
    ...track,
    ...command.update,
    clips: track.clips,
  }
  return { ok: true, value: updateTrackInState(state, command.trackId, next) }
}

function applyUpdateClipAudio(
  state: TimelineState,
  command: UpdateClipAudioCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) {
    return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  }
  const { track, clip } = found
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  if (clip.kind !== "audio") {
    return {
      ok: false,
      error: editorError("invalid_clip", "Only audio clips support audio settings"),
    }
  }

  const update: Partial<Pick<AudioClip, "volume" | "fadeInMs" | "fadeOutMs" | "volumeKeyframes">> =
    {}
  if (command.volume !== undefined) update.volume = command.volume
  if (command.fadeInMs !== undefined) update.fadeInMs = command.fadeInMs
  if (command.fadeOutMs !== undefined) update.fadeOutMs = command.fadeOutMs
  if (command.volumeKeyframes !== undefined) update.volumeKeyframes = command.volumeKeyframes

  const next: AudioClip = { ...clip, ...update }
  if (next.volume < 0 || next.volume > 2) {
    return {
      ok: false,
      error: editorError("invalid_volume", "Audio volume must be between 0 and 2"),
    }
  }
  if (next.fadeInMs < 0 || next.fadeOutMs < 0) {
    return { ok: false, error: editorError("invalid_fade", "Audio fades cannot be negative") }
  }
  if (next.fadeInMs + next.fadeOutMs > next.durationMs) {
    return {
      ok: false,
      error: editorError("invalid_fade", "Audio fades cannot exceed the clip duration"),
    }
  }
  return { ok: true, value: replaceClipInState(state, track.id, command.clipId, next) }
}

function normalizeClipTransform(
  transform: ClipTransform,
  canvas: TimelineState["canvas"],
): ClipTransform {
  const width = Math.min(Math.max(0, transform.width), canvas.width)
  const height = Math.min(Math.max(0, transform.height), canvas.height)
  return {
    ...transform,
    x: Math.min(Math.max(0, transform.x), Math.max(0, canvas.width - width)),
    y: Math.min(Math.max(0, transform.y), Math.max(0, canvas.height - height)),
    width,
    height,
    opacity: Math.min(1, Math.max(0, transform.opacity)),
    visible: transform.visible ?? true,
    borderWidth: Math.max(0, transform.borderWidth ?? 0),
    borderOpacity: Math.min(1, Math.max(0, transform.borderOpacity ?? 1)),
    shadowBlur: Math.max(0, transform.shadowBlur ?? 0),
    crop: transform.crop
      ? {
          ...transform.crop,
          x: Math.max(0, transform.crop.x),
          y: Math.max(0, transform.crop.y),
          width: Math.max(1, transform.crop.width),
          height: Math.max(1, transform.crop.height),
        }
      : undefined,
  }
}

function applyUpdateClipTransform(
  state: TimelineState,
  command: UpdateClipTransformCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) {
    return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  }
  const { track, clip } = found
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  if (clip.kind !== "camera") {
    return {
      ok: false,
      error: editorError("invalid_clip", "Only camera clips support transforms"),
    }
  }
  const nextTransform = normalizeClipTransform(command.transform, state.canvas)
  // The pixel write routes through the frame model: migrate to a frame
  // (preset-matched -> auto, otherwise pinned), keep framing/cornerRadius the
  // transform cannot express, then mirror the transform back.
  const next = updateCameraClipTransform(clip, nextTransform, state.canvas)
  return { ok: true, value: replaceClipInState(state, track.id, command.clipId, next) }
}

function applyUpdateCameraFrame(
  state: TimelineState,
  command: UpdateCameraFrameCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) {
    return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  }
  const { track, clip } = found
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  if (clip.kind !== "camera") {
    return {
      ok: false,
      error: editorError("invalid_clip", "Only camera clips support frames"),
    }
  }
  const frame = mergeCameraFramePatch(
    clip.frame ?? cameraFrameFromLegacyTransform(clip.transform, state.canvas),
    command.patch,
  )
  const next = syncCameraTransform({ ...clip, frame }, state.canvas)
  return { ok: true, value: replaceClipInState(state, track.id, command.clipId, next) }
}

function applyApplyCameraPreset(
  state: TimelineState,
  command: ApplyCameraPresetCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) {
    return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  }
  const { track, clip } = found
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  if (clip.kind !== "camera") {
    return {
      ok: false,
      error: editorError("invalid_clip", "Only camera clips support presets"),
    }
  }
  const frame = applyCameraPresetFrame(clip.frame, clip, command.preset, state.canvas)
  const next = syncCameraTransform({ ...clip, frame }, state.canvas)
  return { ok: true, value: replaceClipInState(state, track.id, command.clipId, next) }
}

function applySetCameraEffects(
  state: TimelineState,
  command: SetCameraEffectsCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) {
    return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  }
  if (found.clip.kind !== "camera") {
    return { ok: false, error: editorError("invalid_clip", "Camera effects need a camera clip") }
  }
  const next: CameraClip = { ...found.clip }
  if (command.color !== undefined) {
    next.color = command.color === null ? undefined : cameraColorSchema.parse(command.color)
  }
  if (command.cutout !== undefined) {
    next.cutout = command.cutout === null ? undefined : cameraCutoutSchema.parse(command.cutout)
  }
  if (command.faceTracking !== undefined) {
    next.faceTracking =
      command.faceTracking === null
        ? undefined
        : cameraFaceTrackingSchema.parse(command.faceTracking)
  }
  return {
    ok: true,
    value: replaceClipInState(state, found.track.id, command.clipId, next),
  }
}
function applyAddCaptionClip(
  state: TimelineState,
  command: AddCaptionClipCommand,
): CommandResult<TimelineState> {
  // Without an explicit trackId, captions land on the shared captions track,
  // which is created on demand — same behavior as caption imports.
  const existingTrack = command.trackId
    ? findTrack(state, command.trackId)
    : state.tracks.find((track) => track.kind === "captions")
  if (command.trackId && !existingTrack) {
    return { ok: false, error: editorError("track_not_found", "Track not found") }
  }
  if (existingTrack && existingTrack.kind !== "captions") {
    return {
      ok: false,
      error: editorError("invalid_track", "Captions can only be added to a captions track"),
    }
  }
  if (existingTrack?.locked) {
    return {
      ok: false,
      error: editorError("track_locked", `Track "${existingTrack.name}" is locked`),
    }
  }
  const track: TimelineTrack = existingTrack ?? {
    id: "track:captions",
    kind: "captions",
    name: "Captions",
    muted: false,
    locked: false,
    solo: false,
    volume: 1,
    clips: [],
    // New tracks carry the shared look; clips inherit it via style "default".
    captionDesign: { ...DEFAULT_CAPTION_DESIGN },
  }
  const newClip: TimelineClip = {
    id: command.clipId ?? `caption:${track.id}:${command.startMs}:${command.text}`,
    kind: "caption",
    assetId: track.id,
    startMs: command.startMs,
    durationMs: command.durationMs,
    sourceInMs: command.startMs,
    sourceOutMs: command.startMs + command.durationMs,
    speed: 1,
    text: command.text,
    style: command.style ?? "default",
    // placement/safeAreaMargin are per-clip overrides — only stored when set.
    ...(command.placement === undefined ? {} : { placement: command.placement }),
    ...(command.safeAreaMargin === undefined ? {} : { safeAreaMargin: command.safeAreaMargin }),
  }
  const nextTrack: TimelineTrack = { ...track, clips: [...track.clips, newClip] }
  if (!existingTrack) {
    return { ok: true, value: { ...state, tracks: [...state.tracks, nextTrack], updatedAt: now() } }
  }
  const trackResult = sortAndValidateTrack(updateTrackInState(state, track.id, nextTrack), track.id)
  if (!trackResult.ok) return trackResult
  return { ok: true, value: updateTrackInState(state, track.id, trackResult.value) }
}

function applyUpdateCaptionTrack(
  state: TimelineState,
  command: UpdateCaptionTrackCommand,
): CommandResult<TimelineState> {
  const track = findTrack(state, command.trackId)
  if (!track) return { ok: false, error: editorError("track_not_found", "Track not found") }
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  if (track.kind !== "captions") {
    return {
      ok: false,
      error: editorError("invalid_track", "Only captions tracks support caption styling"),
    }
  }

  // Legacy style/placement mirror into the design so old callers and the new
  // design API stay on one source of truth.
  const designPatch: NonNullable<UpdateCaptionTrackCommand["design"]> = {
    ...(command.design ?? {}),
  }
  if (command.style !== undefined) designPatch.preset = command.style
  if (command.placement !== undefined) designPatch.placement = command.placement
  const touchesDesign =
    command.design !== undefined || command.style !== undefined || command.placement !== undefined

  let captionDesign = track.captionDesign
  if (touchesDesign) {
    // Legacy tracks have no captionDesign — resolve the effective design first
    // so a first edit migrates instead of wiping clip-inherited values.
    const base = resolveCaptionDesign(track)
    const merged: CaptionDesign = { ...base }
    if (designPatch.preset !== undefined) merged.preset = designPatch.preset
    if (designPatch.sizeScale !== undefined) merged.sizeScale = designPatch.sizeScale
    if (designPatch.placement !== undefined) merged.placement = designPatch.placement
    if (designPatch.offsetY !== undefined) merged.offsetY = designPatch.offsetY
    if (designPatch.uppercase === null) delete merged.uppercase
    else if (designPatch.uppercase !== undefined) merged.uppercase = designPatch.uppercase
    if (designPatch.accentColor === null) delete merged.accentColor
    else if (designPatch.accentColor !== undefined) merged.accentColor = designPatch.accentColor
    captionDesign = merged
  }

  const resetStyle = designPatch.preset !== undefined
  const resetPlacement = designPatch.placement !== undefined
  const nextTrack: TimelineTrack = {
    ...track,
    ...(touchesDesign ? { captionDesign } : {}),
    clips: track.clips.map((clip) => {
      if (clip.kind !== "caption") return clip
      const next: CaptionClip = {
        ...clip,
        // A preset/placement set on the design makes per-clip style/placement
        // overrides obsolete — reset them to inherit.
        ...(resetStyle ? { style: "default" as const } : {}),
        ...(resetPlacement ? { placement: undefined } : {}),
        ...(command.safeAreaMargin === undefined ? {} : { safeAreaMargin: command.safeAreaMargin }),
      }
      if (resetPlacement) delete next.placement
      return next
    }),
  }
  return { ok: true, value: updateTrackInState(state, track.id, nextTrack) }
}

function applyUpdateCaptionClip(
  state: TimelineState,
  command: UpdateCaptionClipCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  if (found.track.locked) {
    return {
      ok: false,
      error: editorError("track_locked", `Track "${found.track.name}" is locked`),
    }
  }
  if (found.clip.kind !== "caption") {
    return {
      ok: false,
      error: editorError("invalid_clip", "Only caption clips support caption settings"),
    }
  }
  if (
    command.text !== undefined &&
    (command.text.trim().length === 0 || command.text.length > 10_000)
  ) {
    return {
      ok: false,
      error: editorError("invalid_caption", "Caption text must be between 1 and 10,000 characters"),
    }
  }
  const next: CaptionClip = {
    ...found.clip,
    ...(command.text === undefined ? {} : { text: command.text }),
    ...(command.style === undefined ? {} : { style: command.style }),
    ...(command.placement === undefined || command.placement === null
      ? {}
      : { placement: command.placement }),
    ...(command.safeAreaMargin === undefined ? {} : { safeAreaMargin: command.safeAreaMargin }),
  }
  // Text edits make stored word timings stale — drop them entirely along
  // with the container-time provenance (an edited cue is no longer
  // resyncable) and fall back to timeline-base source fields.
  if (command.text !== undefined) {
    delete next.words
    delete next.sourceWords
    delete next.sourceStreamIndex
    next.sourceInMs = next.startMs
    next.sourceOutMs = next.startMs + next.durationMs
  }
  // placement: null clears the per-clip override back to inherit — the same
  // convention as design.accentColor: null on update-caption-track.
  if (command.placement === null) delete next.placement
  return { ok: true, value: replaceClipInState(state, found.track.id, command.clipId, next) }
}

function applyImportCaptionCues(
  state: TimelineState,
  command: ImportCaptionCuesCommand,
): CommandResult<TimelineState> {
  const valid = validateCaptionCues(command.cues)
  if (!valid.ok) return valid
  const existingTrack = command.trackId
    ? findTrack(state, command.trackId)
    : state.tracks.find((track) => track.kind === "captions")
  if (existingTrack?.kind !== undefined && existingTrack.kind !== "captions") {
    return { ok: false, error: editorError("invalid_track", "Captions require a captions track") }
  }
  const track: TimelineTrack = existingTrack ?? {
    id: command.trackId ?? "track:captions",
    kind: "captions",
    name: command.trackName ?? "Captions",
    muted: false,
    locked: false,
    solo: false,
    volume: 1,
    clips: [],
    // The design is set once at track creation; it is the single look source.
    captionDesign: { ...DEFAULT_CAPTION_DESIGN, ...command.design },
  }
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  // "replace" drops the track's existing caption clips — the cues' own overlap
  // check (validateCaptionCues) is then the only guard, done as one undo step.
  const replace = command.mode === "replace"
  const keptClips = replace ? track.clips.filter((clip) => clip.kind !== "caption") : track.clips
  const existingIds = new Set(keptClips.map((clip) => clip.id))
  const imported: CaptionClip[] = valid.value.map((cue, index) => {
    const baseId = `caption:${track.id}:${cue.id}:${cue.startMs}`
    const id = existingIds.has(baseId) ? `${baseId}:${index}` : baseId
    existingIds.add(id)
    // Dual-base source fields: a cue carrying provenance anchors
    // sourceIn/sourceOut to its CONTAINER span (the recording coordinates it
    // was transcribed from — lets resync re-map it through the edited audio),
    // while manual/SRT cues keep the cue-time timeline base and stay
    // non-resyncable.
    const anchored = cue.sourceWords !== undefined && cue.sourceWords.length > 0
    return {
      id,
      kind: "caption",
      assetId: track.id,
      startMs: cue.startMs,
      durationMs: cue.endMs - cue.startMs,
      sourceInMs: anchored ? cue.sourceWords![0].startMs : cue.startMs,
      sourceOutMs: anchored ? cue.sourceWords![cue.sourceWords!.length - 1].endMs : cue.endMs,
      speed: 1,
      text: cue.text,
      // Measured word timings ride the cue — both are relative to the same
      // cue start, so they transfer verbatim.
      ...(cue.words === undefined ? {} : { words: cue.words }),
      // Container-time provenance transfers verbatim too — it is absolute,
      // so it never needs rebasing.
      ...(cue.sourceWords === undefined ? {} : { sourceWords: cue.sourceWords }),
      ...(cue.sourceStreamIndex == null ? {} : { sourceStreamIndex: cue.sourceStreamIndex }),
      style: command.style ?? "default",
      // Per-clip overrides are stored only when explicitly provided — clips
      // inherit the track design otherwise.
      ...(command.placement === undefined ? {} : { placement: command.placement }),
      ...(command.safeAreaMargin === undefined ? {} : { safeAreaMargin: command.safeAreaMargin }),
    }
  })
  const nextTrack: TimelineTrack = { ...track, clips: [...keptClips, ...imported] }
  const trackResult = existingTrack
    ? sortAndValidateTrack(updateTrackInState(state, track.id, nextTrack), track.id)
    : { ok: true as const, value: nextTrack }
  if (!trackResult.ok) return trackResult
  const tracks = existingTrack
    ? state.tracks.map((candidate) => (candidate.id === track.id ? trackResult.value : candidate))
    : [...state.tracks, trackResult.value]
  return { ok: true, value: { ...state, tracks, updatedAt: now() } }
}

function applyMergeCaptionClips(
  state: TimelineState,
  command: MergeCaptionClipsCommand,
): CommandResult<TimelineState> {
  const found = command.clipIds.map((clipId) => findClip(state, clipId))
  if (found.some((entry) => !entry || entry.clip.kind !== "caption")) {
    return { ok: false, error: editorError("clip_not_found", "Caption clip not found") }
  }
  const located = found as NonNullable<(typeof found)[number]>[]
  const track = located[0].track
  if (located.some((entry) => entry.track.id !== track.id) || track.kind !== "captions") {
    return {
      ok: false,
      error: editorError("invalid_track", "Captions to merge must sit on one captions track"),
    }
  }
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  const ordered = located
    .map((entry) => entry.clip as CaptionClip)
    .sort((a, b) => a.startMs - b.startMs)
  const firstStart = ordered[0].startMs
  const lastEnd = ordered[ordered.length - 1].startMs + ordered[ordered.length - 1].durationMs
  const intruder = track.clips.some(
    (clip) =>
      clip.kind === "caption" &&
      !command.clipIds.includes(clip.id) &&
      clip.startMs >= firstStart &&
      clip.startMs < lastEnd,
  )
  if (intruder) {
    return {
      ok: false,
      error: editorError("not_adjacent", "Captions must be adjacent to merge"),
    }
  }
  // Join cue texts; no space across a spaceless-script boundary.
  const text = ordered
    .map((clip) => clip.text)
    .reduce((acc, piece) => {
      if (acc === "") return piece
      const leftChar = acc[acc.length - 1]
      const rightChar = piece[0]
      const spaceless = SPACELESS_CHAR.test(leftChar) || SPACELESS_CHAR.test(rightChar)
      return acc + (spaceless ? "" : " ") + piece
    })
  // Measured timings concatenate rebased to the first clip's start — only
  // when EVERY merged clip carries them; otherwise the joined text is
  // untimed and the layout falls back to proportional weighting.
  const mergedWords = ordered.every((clip) => clip.words !== undefined && clip.words.length > 0)
    ? ordered.flatMap((clip) =>
        (clip.words ?? []).map((w) => ({
          text: w.text,
          startMs: w.startMs + (clip.startMs - firstStart),
          endMs: w.endMs + (clip.startMs - firstStart),
        })),
      )
    : undefined
  // Container-time provenance concatenates VERBATIM (absolute coordinates
  // don't rebase) — only when every merged cue carries it AND shares one
  // source stream. Mixing streams or a hand-edited clip drops resyncability.
  const mergedSource =
    ordered.every((clip) => (clip.sourceWords?.length ?? 0) > 0) &&
    ordered.every((clip) => clip.sourceStreamIndex === ordered[0].sourceStreamIndex)
      ? ordered.flatMap((clip) => clip.sourceWords!)
      : undefined
  const merged: CaptionClip = {
    ...ordered[0],
    durationMs: lastEnd - firstStart,
    sourceOutMs: ordered[0].sourceInMs + (lastEnd - firstStart),
    text,
  }
  finalizeCaptionPiece(
    merged,
    mergedWords,
    mergedSource,
    ordered.some((clip) => hasCaptionProvenance(clip)),
  )
  const ids = new Set(command.clipIds)
  const clips = track.clips.filter((clip) => !ids.has(clip.id)).concat(merged)
  const nextTrack: TimelineTrack = { ...track, clips }
  const trackResult = sortAndValidateTrack(updateTrackInState(state, track.id, nextTrack), track.id)
  if (!trackResult.ok) return trackResult
  return { ok: true, value: updateTrackInState(state, track.id, trackResult.value) }
}

function captionTextRegex(options: {
  find: string
  matchCase: boolean
  wholeWord: boolean
}): RegExp {
  const escaped = options.find.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")
  const source = options.wholeWord ? `(?<![\\p{L}\\p{N}_])${escaped}(?![\\p{L}\\p{N}_])` : escaped
  return new RegExp(source, options.matchCase ? "gu" : "giu")
}

/** Pure match counter — the UI calls this live while typing. */
export function countCaptionTextMatches(
  clips: TimelineClip[],
  options: { find: string; matchCase: boolean; wholeWord: boolean },
): { matches: number; cues: number } {
  if (options.find === "") return { matches: 0, cues: 0 }
  const regex = captionTextRegex(options)
  let matches = 0
  let cues = 0
  for (const clip of clips) {
    if (clip.kind !== "caption") continue
    const count = clip.text.match(regex)?.length ?? 0
    if (count > 0) {
      matches += count
      cues += 1
    }
  }
  return { matches, cues }
}

function applyReplaceCaptionText(
  state: TimelineState,
  command: ReplaceCaptionTextCommand,
): CommandResult<TimelineState> {
  const track = command.trackId
    ? findTrack(state, command.trackId)
    : state.tracks.find((candidate) => candidate.kind === "captions")
  if (!track || track.kind !== "captions") {
    return { ok: false, error: editorError("track_not_found", "Captions track not found") }
  }
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  const regex = captionTextRegex(command)
  let changed = false
  const clips = track.clips.map((clip) => {
    if (clip.kind !== "caption") return clip
    const next = clip.text.replace(regex, command.replace)
    // A clip whose text would go empty keeps its old text.
    if (next === clip.text || next.trim() === "") return clip
    changed = true
    // The text changed — stored word timings and container-time provenance
    // are stale, drop them and fall back to timeline-base source fields.
    const edited: CaptionClip = { ...clip, text: next }
    delete edited.words
    delete edited.sourceWords
    delete edited.sourceStreamIndex
    edited.sourceInMs = edited.startMs
    edited.sourceOutMs = edited.startMs + edited.durationMs
    return edited
  })
  if (!changed) {
    return { ok: false, error: editorError("no_matches", `No captions match "${command.find}"`) }
  }
  const nextTrack: TimelineTrack = { ...track, clips }
  return { ok: true, value: updateTrackInState(state, track.id, nextTrack) }
}

/**
 * Provenance-anchored re-alignment: replays every cue's `sourceWords`
 * (absolute container ms) through the CURRENT audio coverage of the stream
 * it was transcribed from, then rebuilds cue timing via the shared
 * `applyCueTiming` pass. Audio moves re-time the cue, trims slice its token
 * set, and cuts split one cue into contiguous runs — no whisper re-run.
 * Manual/imported/edited cues carry no `sourceWords` and pass through
 * untouched; a rebuilt piece that would overlap them drops instead (user
 * content wins). One command ⇒ one undo step.
 */
function applyResyncCaptionTrack(
  state: TimelineState,
  command: ResyncCaptionTrackCommand,
): CommandResult<TimelineState> {
  const track = findTrack(state, command.trackId)
  if (!track)
    return { ok: false, error: editorError("track_not_found", "Captions track not found") }
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  if (track.kind !== "captions") {
    return { ok: false, error: editorError("invalid_track", "Only captions tracks can resync") }
  }

  const profile = captionSegmentationProfile(state.canvas, resolveCaptionDesign(track))
  const streamClips = new Map<number | null, AudioClip[]>()
  const audioFor = (stream: number | null): AudioClip[] => {
    let clips = streamClips.get(stream)
    if (!clips) {
      clips = collectAudioClipsForStream(state, state.recordingId, stream)
      streamClips.set(stream, clips)
    }
    return clips
  }

  // Occupied timeline intervals — seeded with every NON-resyncable clip so
  // user-authored content always wins collisions, then grown with each kept
  // rebuilt piece so pathological piece-vs-piece overlap is also refused.
  const occupied: { startMs: number; endMs: number }[] = []
  for (const clip of track.clips) {
    if (clip.kind !== "caption" || !(clip.sourceWords?.length ?? 0)) {
      occupied.push({ startMs: clip.startMs, endMs: clip.startMs + clip.durationMs })
    }
  }
  const collides = (startMs: number, endMs: number) =>
    occupied.some((span) => startMs < span.endMs && endMs > span.startMs)

  const clips: TimelineClip[] = []
  for (const clip of track.clips) {
    if (clip.kind !== "caption" || !(clip.sourceWords?.length ?? 0)) {
      clips.push(clip)
      continue
    }
    const audio = audioFor(clip.sourceStreamIndex ?? null)
    // The original display tokens carry the spaceBefore flags the rebuilt
    // text needs; `sourceWords` is index-aligned with them by construction.
    const tokens = captionWords(reflowCueText(clip.text))
    const mapped: TimelineWord[] = []
    clip.sourceWords!.forEach((src, i) => {
      for (const projection of projectWordToClips(src, audio)) {
        mapped.push({
          text: src.text,
          startMs: projection.startMs,
          endMs: projection.endMs,
          spaceBefore: tokens[i]?.spaceBefore ?? (i > 0 && !SPACELESS_CHAR.test(src.text)),
          srcStartMs: src.startMs,
          srcEndMs: src.endMs,
        })
      }
    })
    mapped.sort((a, b) => a.startMs - b.startMs)

    // A mid-cue cut leaves a mapped gap wider than a speech pause — split
    // the cue into one piece per contiguous run.
    const runs: TimelineWord[][] = []
    for (const word of mapped) {
      const run = runs[runs.length - 1]
      if (run === undefined || word.startMs - run[run.length - 1].endMs > profile.hardPauseMs) {
        runs.push([word])
      } else {
        run.push(word)
      }
    }
    const cues = applyCueTiming(runs, profile)
    cues.forEach((cue, i) => {
      if (collides(cue.startMs, cue.endMs)) return
      const piece: CaptionClip = {
        ...clip,
        id: i === 0 ? clip.id : `${clip.id}:resync:${i}`,
        startMs: cue.startMs,
        durationMs: cue.endMs - cue.startMs,
        // Re-anchor the clip's source range to the surviving tokens' span.
        sourceInMs: cue.sourceWords?.[0]?.startMs ?? clip.sourceInMs,
        sourceOutMs: cue.sourceWords?.[cue.sourceWords.length - 1]?.endMs ?? clip.sourceOutMs,
        text: cue.text,
      }
      if (cue.words === undefined) delete piece.words
      else piece.words = cue.words
      if (cue.sourceWords === undefined) delete piece.sourceWords
      else piece.sourceWords = cue.sourceWords
      occupied.push({ startMs: cue.startMs, endMs: cue.endMs })
      clips.push(piece)
    })
    // A provenance clip whose words all lost coverage emits no pieces — the
    // cue's audio was cut, so the cue is removed with it.
  }

  const nextTrack: TimelineTrack = { ...track, clips }
  const trackResult = sortAndValidateTrack(updateTrackInState(state, track.id, nextTrack), track.id)
  if (!trackResult.ok) return trackResult
  return { ok: true, value: updateTrackInState(state, track.id, trackResult.value) }
}

function applyAddMaskClip(
  state: TimelineState,
  command: AddMaskClipCommand,
): CommandResult<TimelineState> {
  const existingTrack = command.trackId
    ? findTrack(state, command.trackId)
    : state.tracks.find((track) => track.kind === "effects")
  if (existingTrack?.kind !== undefined && existingTrack.kind !== "effects") {
    return { ok: false, error: editorError("invalid_track", "Masks require an effects track") }
  }
  const track: TimelineTrack = existingTrack ?? {
    id: command.trackId ?? "track:effects",
    kind: "effects",
    name: "Effects",
    muted: false,
    locked: false,
    solo: false,
    volume: 1,
    clips: [],
  }
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  // The UI can pass fractional milliseconds (e.g. playhead from video currentTime).
  // Project schemas require integer time fields, so normalize before creating the clip.
  const startMs = Math.round(command.startMs)
  const endMs = Math.round(command.endMs)
  if (endMs <= startMs) {
    return {
      ok: false,
      error: editorError("invalid_mask", "Mask end must be greater than start"),
    }
  }
  const durationMs = endMs - startMs
  const mask: MaskClip = {
    id: command.clipId ?? `mask:${track.id}:${startMs}`,
    kind: "mask",
    assetId: command.assetId,
    startMs,
    durationMs,
    sourceInMs: 0,
    sourceOutMs: durationMs,
    speed: 1,
    mode: command.mode,
    rect: normalizeMaskRect(command.rect, state.canvas),
    blurRadius: command.blurRadius ?? 24,
    pixelSize: command.pixelSize ?? 12,
    redactColor: command.redactColor ?? "black",
    enabled: true,
  }
  const nextTrack: TimelineTrack = { ...track, clips: [...track.clips, mask] }
  const trackResult = existingTrack
    ? sortAndValidateTrack(updateTrackInState(state, track.id, nextTrack), track.id)
    : { ok: true as const, value: nextTrack }
  if (!trackResult.ok) return trackResult
  const tracks = existingTrack
    ? state.tracks.map((candidate) => (candidate.id === track.id ? trackResult.value : candidate))
    : [...state.tracks, trackResult.value]
  return { ok: true, value: { ...state, tracks, updatedAt: now() } }
}

function applyUpdateMaskClip(
  state: TimelineState,
  command: UpdateMaskClipCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  if (found.track.locked) {
    return {
      ok: false,
      error: editorError("track_locked", `Track "${found.track.name}" is locked`),
    }
  }
  if (found.clip.kind !== "mask") {
    return {
      ok: false,
      error: editorError("invalid_clip", "Only mask clips support mask settings"),
    }
  }
  const next: MaskClip = {
    ...found.clip,
    ...(command.mode === undefined ? {} : { mode: command.mode }),
    ...(command.blurRadius === undefined ? {} : { blurRadius: command.blurRadius }),
    ...(command.pixelSize === undefined ? {} : { pixelSize: command.pixelSize }),
    ...(command.redactColor === undefined ? {} : { redactColor: command.redactColor }),
    ...(command.enabled === undefined ? {} : { enabled: command.enabled }),
    rect: command.rect
      ? normalizeMaskRect({ ...found.clip.rect, ...command.rect }, state.canvas)
      : found.clip.rect,
  }
  return { ok: true, value: replaceClipInState(state, found.track.id, command.clipId, next) }
}

function applyAddAnnotationClip(
  state: TimelineState,
  command: AddAnnotationClipCommand,
): CommandResult<TimelineState> {
  const existingTrack = command.trackId
    ? findTrack(state, command.trackId)
    : state.tracks.find((t) => t.kind === "annotations")
  const track: TimelineTrack = existingTrack ?? {
    id: command.trackId ?? `track:annotations:${Date.now()}`,
    kind: "annotations",
    name: "Annotations",
    muted: false,
    locked: false,
    solo: false,
    volume: 1,
    clips: [],
  }
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  const clip = annotationClipSchema.parse(normalizeOverlayClipInput(command.clip))
  const nextTrack: TimelineTrack = { ...track, clips: [...track.clips, clip] }
  const tracks = existingTrack
    ? state.tracks.map((t) => (t.id === track.id ? nextTrack : t))
    : [...state.tracks, nextTrack]
  return { ok: true, value: { ...state, tracks, updatedAt: now() } }
}

function applyUpdateAnnotationClip(
  state: TimelineState,
  command: UpdateAnnotationClipCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  if (found.track.locked) {
    return {
      ok: false,
      error: editorError("track_locked", `Track "${found.track.name}" is locked`),
    }
  }
  if (found.clip.kind !== "annotation") {
    return { ok: false, error: editorError("invalid_clip", "Clip is not an annotation") }
  }
  const next = annotationClipSchema.parse(
    normalizeOverlayClipInput({
      ...found.clip,
      ...command.update,
      overlayAnimation:
        command.update.overlayAnimation === undefined
          ? found.clip.overlayAnimation
          : { ...found.clip.overlayAnimation, ...command.update.overlayAnimation },
    }),
  )
  return { ok: true, value: replaceClipInState(state, found.track.id, command.clipId, next) }
}

function applyAddTextClip(
  state: TimelineState,
  command: AddTextClipCommand,
): CommandResult<TimelineState> {
  const existingTrack = command.trackId
    ? findTrack(state, command.trackId)
    : state.tracks.find((t) => t.kind === "titles")
  const track: TimelineTrack = existingTrack ?? {
    id: command.trackId ?? `track:titles:${Date.now()}`,
    kind: "titles",
    name: "Titles & Text",
    muted: false,
    locked: false,
    solo: false,
    volume: 1,
    clips: [],
  }
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  const clip = textClipSchema.parse(normalizeOverlayClipInput(command.clip))
  const nextTrack: TimelineTrack = { ...track, clips: [...track.clips, clip] }
  const tracks = existingTrack
    ? state.tracks.map((t) => (t.id === track.id ? nextTrack : t))
    : [...state.tracks, nextTrack]
  return { ok: true, value: { ...state, tracks, updatedAt: now() } }
}

function applyUpdateTextClip(
  state: TimelineState,
  command: UpdateTextClipCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  if (found.track.locked) {
    return {
      ok: false,
      error: editorError("track_locked", `Track "${found.track.name}" is locked`),
    }
  }
  if (found.clip.kind !== "text") {
    return { ok: false, error: editorError("invalid_clip", "Clip is not a text clip") }
  }
  const next = textClipSchema.parse(
    normalizeOverlayClipInput({
      ...found.clip,
      ...command.update,
      overlayAnimation:
        command.update.overlayAnimation === undefined
          ? found.clip.overlayAnimation
          : { ...found.clip.overlayAnimation, ...command.update.overlayAnimation },
    }),
  )
  return { ok: true, value: replaceClipInState(state, found.track.id, command.clipId, next) }
}

function applyAddImageClip(
  state: TimelineState,
  command: AddImageClipCommand,
): CommandResult<TimelineState> {
  const existingTrack = command.trackId
    ? findTrack(state, command.trackId)
    : state.tracks.find((t) => t.kind === "graphics")
  const track: TimelineTrack = existingTrack ?? {
    id: command.trackId ?? `track:graphics:${Date.now()}`,
    kind: "graphics",
    name: "Graphics & Overlays",
    muted: false,
    locked: false,
    solo: false,
    volume: 1,
    clips: [],
  }
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  const clip = imageClipSchema.parse(normalizeOverlayClipInput(command.clip))
  const nextTrack: TimelineTrack = { ...track, clips: [...track.clips, clip] }
  const tracks = existingTrack
    ? state.tracks.map((t) => (t.id === track.id ? nextTrack : t))
    : [...state.tracks, nextTrack]
  return { ok: true, value: { ...state, tracks, updatedAt: now() } }
}

function applyUpdateImageClip(
  state: TimelineState,
  command: UpdateImageClipCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  if (found.track.locked) {
    return {
      ok: false,
      error: editorError("track_locked", `Track "${found.track.name}" is locked`),
    }
  }
  if (found.clip.kind !== "image") {
    return { ok: false, error: editorError("invalid_clip", "Clip is not an image clip") }
  }
  const next = imageClipSchema.parse(
    normalizeOverlayClipInput({
      ...found.clip,
      ...command.update,
      overlayAnimation:
        command.update.overlayAnimation === undefined
          ? found.clip.overlayAnimation
          : { ...found.clip.overlayAnimation, ...command.update.overlayAnimation },
    }),
  )
  return { ok: true, value: replaceClipInState(state, found.track.id, command.clipId, next) }
}

function applyAddVideoClip(
  state: TimelineState,
  command: AddVideoClipCommand,
): CommandResult<TimelineState> {
  const existingTrack = command.trackId
    ? findTrack(state, command.trackId)
    : state.tracks.find((track) => track.kind === "media")
  if (existingTrack && !trackAcceptsClipKind(existingTrack.kind, "video")) {
    return {
      ok: false,
      error: editorError("invalid_track", `Track "${existingTrack.name}" cannot hold video`),
    }
  }
  const track: TimelineTrack = existingTrack ?? {
    id: command.trackId ?? `track:media:${Date.now()}`,
    kind: "media",
    name: "Media",
    muted: false,
    locked: false,
    solo: false,
    volume: 1,
    clips: [],
  }
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  const clip = videoClipSchema.parse(command.clip)
  const nextTrack: TimelineTrack = {
    ...track,
    clips: [...track.clips, clip].sort(
      (left, right) => left.startMs - right.startMs || left.id.localeCompare(right.id),
    ),
  }
  const tracks = existingTrack
    ? state.tracks.map((candidate) => (candidate.id === track.id ? nextTrack : candidate))
    : [...state.tracks, nextTrack]
  return { ok: true, value: { ...state, tracks, updatedAt: now() } }
}

function applyUpdateVideoClip(
  state: TimelineState,
  command: UpdateVideoClipCommand,
): CommandResult<TimelineState> {
  const found = findClip(state, command.clipId)
  if (!found) return { ok: false, error: editorError("clip_not_found", "Clip not found") }
  if (found.track.locked) {
    return {
      ok: false,
      error: editorError("track_locked", `Track "${found.track.name}" is locked`),
    }
  }
  if (found.clip.kind !== "video") {
    return { ok: false, error: editorError("invalid_clip", "Clip is not a video clip") }
  }
  const next = videoClipSchema.parse({ ...found.clip, ...command.update })
  return { ok: true, value: replaceClipInState(state, found.track.id, command.clipId, next) }
}

function applyAddExternalAudioClip(
  state: TimelineState,
  command: AddExternalAudioClipCommand,
): CommandResult<TimelineState> {
  const existingTrack = command.trackId ? findTrack(state, command.trackId) : null
  const track: TimelineTrack = existingTrack ?? {
    id: command.trackId ?? `track:audio:${Date.now()}`,
    kind: "audio",
    name: command.trackName ?? "Audio Track",
    muted: false,
    locked: false,
    solo: false,
    volume: 1,
    clips: [],
  }
  if (track.locked) {
    return { ok: false, error: editorError("track_locked", `Track "${track.name}" is locked`) }
  }
  const clipId = command.clipId ?? `audio:${command.assetId}:${command.startMs}`
  const audioClip: AudioClip = {
    id: clipId,
    assetId: command.assetId,
    kind: "audio",
    role: command.role ?? "music",
    startMs: command.startMs,
    durationMs: command.durationMs,
    sourceInMs: command.sourceInMs,
    sourceOutMs: command.sourceOutMs,
    speed: 1,
    volume: command.volume ?? 1,
    fadeInMs: 0,
    fadeOutMs: 0,
  }
  const nextTrack: TimelineTrack = { ...track, clips: [...track.clips, audioClip] }
  const trackResult = sortAndValidateTrack(
    existingTrack ? updateTrackInState(state, track.id, nextTrack) : state,
    track.id,
  )
  const tracks = existingTrack
    ? state.tracks.map((t) =>
        t.id === track.id ? (trackResult.ok ? trackResult.value : nextTrack) : t,
      )
    : [...state.tracks, nextTrack]
  return { ok: true, value: { ...state, tracks, updatedAt: now() } }
}

// Smart per-ratio layout defaults, applied when an update-canvas command
// switches the aspect ratio. Non-16:9 ratios get compact 24px framing and push
// the screen video upward to make room for the circular PiP placed by the
// per-ratio spec in `buildCameraPresetTransform`; 16:9 keeps the caller's
// canvas fields and moves the camera to the side-by-side layout.
const SMART_LAYOUT_INSET = 24
const SMART_LAYOUT_VIDEO_POSITION_Y: Record<CanvasAspectRatio, number> = {
  "16:9": 0.5,
  "9:16": 0.15,
  "1:1": 0.05,
  "5:4": 0.05,
  "4:5": 0.1,
}
/**
 * Rescale zoom targets and loupe offsets/centres proportionally when canvas
 * dimensions change (resolution tier or aspect ratio switch), preserving each
 * segment's normalized focal position and magnification instead of pinning old
 * pixel rects to the top-left of a larger canvas.
 */
function reconcileZoomSegmentsForCanvas(
  state: TimelineState,
  previousCanvas: TimelineCanvas,
): TimelineState {
  const segments = state.zoomSegments
  if (!segments || segments.length === 0) return state
  if (
    previousCanvas.width === state.canvas.width &&
    previousCanvas.height === state.canvas.height
  ) {
    return state
  }
  const oldW = Math.max(1, previousCanvas.width)
  const oldH = Math.max(1, previousCanvas.height)
  const scaleX = state.canvas.width / oldW
  const scaleY = state.canvas.height / oldH

  const nextSegments = segments.map((segment) => {
    const scaledTarget = {
      x: segment.target.x * scaleX,
      y: segment.target.y * scaleY,
      width: segment.target.width * scaleX,
      height: segment.target.height * scaleY,
    }
    const target = canonicalizeZoomTarget(scaledTarget, state.canvas, segment.scale)
    const loupe = segment.loupe
      ? {
          ...segment.loupe,
          ...(segment.loupe.center
            ? {
                center: {
                  x: segment.loupe.center.x * scaleX,
                  y: segment.loupe.center.y * scaleY,
                },
              }
            : {}),
          ...(segment.loupe.offset
            ? {
                offset: {
                  x: segment.loupe.offset.x * scaleX,
                  y: segment.loupe.offset.y * scaleY,
                },
              }
            : {}),
        }
      : undefined
    return {
      ...segment,
      target,
      ...(loupe ? { loupe } : {}),
    }
  })

  return { ...state, zoomSegments: nextSegments }
}

function applyUpdateCanvas(
  state: TimelineState,
  command: UpdateCanvasCommand,
): CommandResult<TimelineState> {
  const nextCanvas = { ...state.canvas, ...command.canvas }
  if (nextCanvas.width <= 0 || nextCanvas.height <= 0 || nextCanvas.fps <= 0) {
    return {
      ok: false,
      error: editorError("invalid_canvas", "Canvas dimensions and frame rate must be positive"),
    }
  }
  if (nextCanvas.aspectRatio) {
    const size = canvasSizeForAspectRatio(nextCanvas.aspectRatio, nextCanvas)
    nextCanvas.width = size.width
    nextCanvas.height = size.height
  }

  // A ratio switch applies the target ratio's default configuration. Fields
  // the caller explicitly sent still win over the defaults.
  const targetAspectRatio = command.canvas.aspectRatio
  const ratioChanged =
    targetAspectRatio !== undefined && targetAspectRatio !== state.canvas.aspectRatio
  if (ratioChanged) {
    if (targetAspectRatio !== "16:9") {
      if (command.canvas.padding === undefined) nextCanvas.padding = SMART_LAYOUT_INSET
      if (command.canvas.borderRadius === undefined) {
        nextCanvas.borderRadius = SMART_LAYOUT_INSET
      }
    }
    if (command.canvas.videoPositionY === undefined) {
      nextCanvas.videoPositionY = SMART_LAYOUT_VIDEO_POSITION_Y[targetAspectRatio]
    }
  }

  if (nextCanvas.videoPositionY !== undefined) {
    nextCanvas.videoPositionY = Math.min(1, Math.max(0, nextCanvas.videoPositionY))
  }
  if (nextCanvas.padding * 2 >= Math.min(nextCanvas.width, nextCanvas.height)) {
    return {
      ok: false,
      error: editorError("invalid_canvas", "Canvas padding leaves no content area"),
    }
  }

  // ADR 023 phase 4: camera frames are resolution-independent, so a canvas
  // change rebuilds `origin: "auto"` frames for the new ratio and re-mirrors
  // every clip's transform — pinned placements keep their fractions. Zoom
  // segments rescale proportionally so targets stay registered on the canvas.
  const updated = reconcileZoomSegmentsForCanvas(
    { ...state, canvas: nextCanvas, updatedAt: now() },
    state.canvas,
  )
  return {
    ok: true,
    value: reconcileCameraFramesForCanvas(updated, state.canvas),
  }
}

function applyUpdateSmartZoomSettings(
  state: TimelineState,
  command: UpdateSmartZoomSettingsCommand,
): CommandResult<TimelineState> {
  return {
    ok: true,
    value: {
      ...state,
      smartZoomSettings: {
        ...defaultSmartZoomSettings,
        ...state.smartZoomSettings,
        ...command.settings,
      },
      updatedAt: now(),
    },
  }
}

function applyUpdateCursorSettings(
  state: TimelineState,
  command: UpdateCursorSettingsCommand,
): CommandResult<TimelineState> {
  const currentCanvas = state.canvas
  const currentCursor = currentCanvas.cursorSettings ?? {}
  return {
    ok: true,
    value: {
      ...state,
      canvas: {
        ...currentCanvas,
        cursorSettings: { ...currentCursor, ...command.cursorSettings },
      },
      updatedAt: now(),
    },
  }
}

// apply-look is a single command so canvas + every camera transform + cursor
// settings commit (and undo) as one step.
function applyApplyLook(
  state: TimelineState,
  command: ApplyLookCommand,
): CommandResult<TimelineState> {
  return {
    ok: true,
    value: {
      ...applyLookToState(state, command.look, {
        scope: command.scope,
        includeAspectRatio: command.includeAspectRatio,
      }),
      updatedAt: now(),
    },
  }
}

function applyAddCursorRange(
  state: TimelineState,
  command: AddCursorRangeCommand,
): CommandResult<TimelineState> {
  const existingTrack = command.trackId
    ? findTrack(state, command.trackId)
    : state.tracks.find((track) => track.kind === "cursor")
  const track: TimelineTrack = existingTrack ?? {
    id: command.trackId ?? "track:cursor",
    kind: "cursor",
    name: "Cursor",
    muted: false,
    locked: false,
    solo: false,
    volume: 1,
    clips: [],
  }
  const settings = command.settings ?? {}
  const range: CursorEffectClip = {
    id: command.rangeId ?? `cursor-effect:${command.startMs}:${command.endMs}`,
    kind: "cursor-effect",
    assetId: command.assetId,
    startMs: command.startMs,
    durationMs: command.endMs - command.startMs,
    sourceInMs: 0,
    sourceOutMs: 0,
    speed: 1,
    presetId: command.presetId ?? settings.preset ?? "recorded-system",
    scale: command.scale ?? settings.scale ?? 1,
    smoothing: command.smoothing ?? (settings.smoothMovement === false ? "off" : "smooth"),
    settings,
    enabled: settings.enabled ?? true,
    locked: false,
  }
  const nextTrack = { ...track, clips: [...track.clips, range] }
  const valid = validateCursorRanges(nextTrack)
  if (!valid.ok) return valid
  const tracks = existingTrack
    ? state.tracks.map((candidate) => (candidate.id === track.id ? valid.value : candidate))
    : [...state.tracks, valid.value]
  return { ok: true, value: { ...state, tracks, updatedAt: now() } }
}

function applySplitCursorRange(
  state: TimelineState,
  command: SplitCursorRangeCommand,
): CommandResult<TimelineState> {
  const found = findCursorRange(state, command.rangeId)
  if (!found)
    return { ok: false, error: editorError("cursor_range_not_found", "Cursor range not found") }
  const splitOffset = command.splitTimeMs - found.range.startMs
  const left: CursorEffectClip = {
    ...found.range,
    id: command.leftRangeId ?? `${found.range.id}:left:${command.splitTimeMs}`,
    durationMs: splitOffset,
  }
  const right: CursorEffectClip = {
    ...found.range,
    id: command.rightRangeId ?? `${found.range.id}:right:${command.splitTimeMs}`,
    startMs: command.splitTimeMs,
    durationMs: found.range.durationMs - splitOffset,
  }
  const nextTrack = {
    ...found.track,
    clips: found.track.clips.filter((clip) => clip.id !== command.rangeId).concat(left, right),
  }
  const valid = validateCursorRanges(nextTrack)
  if (!valid.ok) return valid
  return { ok: true, value: updateTrackInState(state, found.track.id, valid.value) }
}

function applyResizeCursorRange(
  state: TimelineState,
  command: ResizeCursorRangeCommand,
): CommandResult<TimelineState> {
  const found = findCursorRange(state, command.rangeId)
  if (!found)
    return { ok: false, error: editorError("cursor_range_not_found", "Cursor range not found") }
  const startMs = command.startMs ?? found.range.startMs
  const endMs = command.endMs ?? found.range.startMs + found.range.durationMs
  const range = { ...found.range, startMs, durationMs: endMs - startMs }
  const nextTrack = {
    ...found.track,
    clips: found.track.clips.map((clip) => (clip.id === range.id ? range : clip)),
  }
  const valid = validateCursorRanges(nextTrack)
  if (!valid.ok) return valid
  return { ok: true, value: updateTrackInState(state, found.track.id, valid.value) }
}

function applyUpdateCursorRange(
  state: TimelineState,
  command: UpdateCursorRangeCommand,
): CommandResult<TimelineState> {
  const found = findCursorRange(state, command.rangeId)
  if (!found)
    return { ok: false, error: editorError("cursor_range_not_found", "Cursor range not found") }
  const nextSettings = command.replaceSettings
    ? { ...(command.settings ?? {}) }
    : { ...found.range.settings, ...(command.settings ?? {}) }
  const range: CursorEffectClip = {
    ...found.range,
    ...(command.enabled === undefined ? {} : { enabled: command.enabled }),
    ...(command.locked === undefined ? {} : { locked: command.locked }),
    ...(command.presetId === undefined ? {} : { presetId: command.presetId }),
    ...(command.scale === undefined ? {} : { scale: command.scale }),
    ...(command.smoothing === undefined ? {} : { smoothing: command.smoothing }),
    settings: nextSettings,
  }
  const nextTrack = {
    ...found.track,
    clips: found.track.clips.map((clip) => (clip.id === range.id ? range : clip)),
  }
  return { ok: true, value: updateTrackInState(state, found.track.id, nextTrack) }
}

function applyDeleteCursorRange(
  state: TimelineState,
  command: DeleteCursorRangeCommand,
): CommandResult<TimelineState> {
  const found = findCursorRange(state, command.rangeId)
  if (!found)
    return { ok: false, error: editorError("cursor_range_not_found", "Cursor range not found") }
  const nextTrack = {
    ...found.track,
    clips: found.track.clips.filter((clip) => clip.id !== command.rangeId),
  }
  return { ok: true, value: updateTrackInState(state, found.track.id, nextTrack) }
}

function applyAddZoomSegment(
  state: TimelineState,
  command: AddZoomSegmentCommand,
): CommandResult<TimelineState> {
  const startMs = Math.max(0, Math.round(command.startMs))
  const endMs = Math.max(startMs + 1, Math.round(command.endMs))
  const duration = Math.max(1, endMs - startMs)
  const defaultTrans = Math.min(450, Math.max(60, Math.round(duration * 0.3)))
  const segment: ManualZoomSegment = {
    id: command.segmentId ?? `zoom:${startMs}:${endMs}`,
    startMs,
    durationMs: duration,
    target: clampZoomTarget(command.target, state.canvas),
    scale: command.scale ?? 1.5,
    easing: command.easing ?? "smooth",
    transitionInMs: command.transitionInMs ?? defaultTrans,
    transitionOutMs: command.transitionOutMs ?? defaultTrans,
    enabled: true,
    locked: false,
    mode: command.mode ?? "follow-cursor",
    source: command.source ?? "manual",
    preset: command.preset ?? "product-demo",
    followDeadzonePercent: command.followDeadzonePercent,
    followSmoothingAlpha: command.followSmoothingAlpha,
    followSpeed: command.followSpeed,
    label: command.label,
    style: command.style,
    // Glass Loupe settings are stored fully resolved so the render plan never
    // has to guess defaults.
    loupe: command.loupe ? resolveLoupeSettings(command.loupe) : undefined,
  }
  // A flat (1x) lens magnifies nothing: adding a loupe at an unmagnified zoom
  // bumps the lens to 2x. Existing loupes keep their scale untouched.
  if (segment.style === "loupe" && segment.scale < 1.05) {
    segment.scale = 2
  }
  const segments = [...getManualZoomSegments(state), segment]
  const valid = validateZoomSegments(segments)
  if (!valid.ok) return valid
  return { ok: true, value: { ...state, zoomSegments: valid.value, updatedAt: now() } }
}

function applyUpdateZoomSegment(
  state: TimelineState,
  command: UpdateZoomSegmentCommand,
): CommandResult<TimelineState> {
  const current = findZoomSegment(state, command.segmentId)
  if (!current) {
    return { ok: false, error: editorError("zoom_segment_not_found", "Zoom segment not found") }
  }
  const startMs = command.startMs ?? current.startMs
  const endMs = command.endMs ?? current.startMs + current.durationMs
  const onlyUnlock =
    command.locked === false &&
    command.startMs === undefined &&
    command.endMs === undefined &&
    command.target === undefined &&
    command.scale === undefined &&
    command.easing === undefined &&
    command.enabled === undefined &&
    command.mode === undefined &&
    command.source === undefined &&
    command.preset === undefined &&
    command.transitionInMs === undefined &&
    command.transitionOutMs === undefined &&
    command.style === undefined &&
    command.loupe === undefined
  const hasManualEdit =
    !onlyUnlock &&
    (command.startMs !== undefined ||
      command.endMs !== undefined ||
      command.target !== undefined ||
      command.scale !== undefined ||
      command.easing !== undefined ||
      command.transitionInMs !== undefined ||
      command.transitionOutMs !== undefined ||
      command.style !== undefined)
  const next: ManualZoomSegment = {
    ...current,
    startMs,
    durationMs: endMs - startMs,
    target: command.target
      ? clampZoomTarget({ ...current.target, ...command.target }, state.canvas)
      : current.target,
    scale: command.scale ?? current.scale,
    easing: command.easing ?? current.easing,
    transitionInMs: command.transitionInMs ?? current.transitionInMs,
    transitionOutMs: command.transitionOutMs ?? current.transitionOutMs,
    enabled: command.enabled ?? current.enabled,
    locked: command.locked ?? current.locked,
    mode: command.mode ?? (hasManualEdit && current.mode === "auto" ? "manual" : current.mode),
    source:
      command.source ?? (hasManualEdit && current.source !== "manual" ? "manual" : current.source),
    preset: command.preset ?? (hasManualEdit ? "manual-only" : current.preset),
    followDeadzonePercent:
      command.followDeadzonePercent === null
        ? undefined
        : (command.followDeadzonePercent ?? current.followDeadzonePercent),
    followSmoothingAlpha: command.followSmoothingAlpha ?? current.followSmoothingAlpha,
    followSpeed: command.followSpeed ?? current.followSpeed,
    label: command.label ?? current.label,
    style: command.style ?? current.style,
    loupe:
      command.loupe === undefined
        ? current.loupe
        : resolveLoupeSettings({ ...current.loupe, ...command.loupe }),
  }
  // A flat (1x) lens magnifies nothing: switching a frame zoom into `loupe`
  // style bumps the lens to 2x. Updates to an existing loupe keep its scale.
  if (next.style === "loupe" && current.style !== "loupe" && next.scale < 1.05) {
    next.scale = 2
  }
  const segments = getManualZoomSegments(state).map((segment) =>
    segment.id === command.segmentId ? next : segment,
  )
  const valid = validateZoomSegments(segments)
  if (!valid.ok) return valid
  return { ok: true, value: { ...state, zoomSegments: valid.value, updatedAt: now() } }
}

function applySplitZoomSegment(
  state: TimelineState,
  command: SplitZoomSegmentCommand,
): CommandResult<TimelineState> {
  const current = findZoomSegment(state, command.segmentId)
  if (!current) {
    return { ok: false, error: editorError("zoom_segment_not_found", "Zoom segment not found") }
  }
  const leftDuration = command.splitTimeMs - current.startMs
  const left: ManualZoomSegment = {
    ...current,
    id: command.leftSegmentId ?? `${current.id}:left:${command.splitTimeMs}`,
    durationMs: leftDuration,
  }
  const right: ManualZoomSegment = {
    ...current,
    id: command.rightSegmentId ?? `${current.id}:right:${command.splitTimeMs}`,
    startMs: command.splitTimeMs,
    durationMs: current.durationMs - leftDuration,
  }
  const segments = getManualZoomSegments(state)
    .filter((segment) => segment.id !== command.segmentId)
    .concat(left, right)
  const valid = validateZoomSegments(segments)
  if (!valid.ok) return valid
  return { ok: true, value: { ...state, zoomSegments: valid.value, updatedAt: now() } }
}

function applyResizeZoomSegment(
  state: TimelineState,
  command: ResizeZoomSegmentCommand,
): CommandResult<TimelineState> {
  const current = findZoomSegment(state, command.segmentId)
  if (!current) {
    return { ok: false, error: editorError("zoom_segment_not_found", "Zoom segment not found") }
  }
  const startMs = command.startMs ?? current.startMs
  const endMs = command.endMs ?? current.startMs + current.durationMs
  const next = { ...current, startMs, durationMs: endMs - startMs }
  const segments = getManualZoomSegments(state).map((segment) =>
    segment.id === command.segmentId ? next : segment,
  )
  const valid = validateZoomSegments(segments)
  if (!valid.ok) return valid
  return { ok: true, value: { ...state, zoomSegments: valid.value, updatedAt: now() } }
}

function applyDeleteZoomSegment(
  state: TimelineState,
  command: DeleteZoomSegmentCommand,
): CommandResult<TimelineState> {
  if (!findZoomSegment(state, command.segmentId)) {
    return { ok: false, error: editorError("zoom_segment_not_found", "Zoom segment not found") }
  }
  return {
    ok: true,
    value: {
      ...state,
      zoomSegments: getManualZoomSegments(state).filter(
        (segment) => segment.id !== command.segmentId,
      ),
      updatedAt: now(),
    },
  }
}

function applyDeleteZoomSegments(
  state: TimelineState,
  command: DeleteZoomSegmentsCommand,
): CommandResult<TimelineState> {
  const removed = new Set(command.segmentIds)
  return {
    ok: true,
    value: {
      ...state,
      zoomSegments: getManualZoomSegments(state).filter((segment) => !removed.has(segment.id)),
      updatedAt: now(),
    },
  }
}

function applyAddCameraLayout(
  state: TimelineState,
  command: AddCameraLayoutCommand,
): CommandResult<TimelineState> {
  const startMs = Math.max(0, Math.round(command.startMs))
  const endMs = Math.max(startMs + 1, Math.round(command.endMs))
  const duration = Math.max(1, endMs - startMs)
  const defaultTrans = Math.min(450, Math.max(60, Math.round(duration * 0.3)))
  const segment = cameraLayoutSegmentSchema.parse({
    id: command.segmentId ?? `camera-layout:${startMs}:${endMs}`,
    startMs,
    durationMs: duration,
    layout: command.layout,
    pip:
      command.layout === "pip"
        ? { ...(command.pip ?? {}) }
        : command.pip
          ? { ...command.pip }
          : undefined,
    transitionInMs: command.transitionInMs ?? defaultTrans,
    transitionOutMs: command.transitionOutMs ?? defaultTrans,
    easing: command.easing ?? "smooth",
    source: command.source ?? "manual",
    label: command.label,
  })
  const valid = validateCameraLayoutSegments([...getCameraLayoutSegments(state), segment])
  if (!valid.ok) return valid
  return { ok: true, value: { ...state, cameraLayouts: valid.value, updatedAt: now() } }
}

function applyUpdateCameraLayout(
  state: TimelineState,
  command: UpdateCameraLayoutCommand,
): CommandResult<TimelineState> {
  const current = findCameraLayoutSegment(state, command.segmentId)
  if (!current) {
    return {
      ok: false,
      error: editorError("camera_layout_not_found", "Camera layout segment not found"),
    }
  }
  const startMs = Math.max(0, command.startMs ?? current.startMs)
  const endMs = Math.max(startMs + 1, command.endMs ?? current.startMs + current.durationMs)
  const layout = command.layout ?? current.layout
  const next: CameraLayoutSegment = {
    ...current,
    startMs,
    durationMs: endMs - startMs,
    layout,
    pip:
      command.pip === undefined
        ? current.pip
        : cameraLayoutPipSchema.parse({
            ...(current.pip ?? {}),
            ...command.pip,
          }),
    transitionInMs: command.transitionInMs ?? current.transitionInMs,
    transitionOutMs: command.transitionOutMs ?? current.transitionOutMs,
    easing: command.easing ?? current.easing,
    enabled: command.enabled ?? current.enabled,
    locked: command.locked ?? current.locked,
    label: command.label ?? current.label,
  }
  const segments = getCameraLayoutSegments(state).map((segment) =>
    segment.id === command.segmentId ? next : segment,
  )
  const valid = validateCameraLayoutSegments(segments)
  if (!valid.ok) return valid
  return { ok: true, value: { ...state, cameraLayouts: valid.value, updatedAt: now() } }
}

function applySplitCameraLayout(
  state: TimelineState,
  command: SplitCameraLayoutCommand,
): CommandResult<TimelineState> {
  const current = findCameraLayoutSegment(state, command.segmentId)
  if (!current) {
    return {
      ok: false,
      error: editorError("camera_layout_not_found", "Camera layout segment not found"),
    }
  }
  const leftDuration = command.splitTimeMs - current.startMs
  const left: CameraLayoutSegment = {
    ...current,
    id: command.leftSegmentId ?? `${current.id}:left:${command.splitTimeMs}`,
    durationMs: leftDuration,
  }
  const right: CameraLayoutSegment = {
    ...current,
    id: command.rightSegmentId ?? `${current.id}:right:${command.splitTimeMs}`,
    startMs: command.splitTimeMs,
    durationMs: current.durationMs - leftDuration,
  }
  const segments = getCameraLayoutSegments(state)
    .filter((segment) => segment.id !== command.segmentId)
    .concat(left, right)
  const valid = validateCameraLayoutSegments(segments)
  if (!valid.ok) return valid
  return { ok: true, value: { ...state, cameraLayouts: valid.value, updatedAt: now() } }
}

function applyResizeCameraLayout(
  state: TimelineState,
  command: ResizeCameraLayoutCommand,
): CommandResult<TimelineState> {
  const current = findCameraLayoutSegment(state, command.segmentId)
  if (!current) {
    return {
      ok: false,
      error: editorError("camera_layout_not_found", "Camera layout segment not found"),
    }
  }
  const startMs = Math.max(0, command.startMs ?? current.startMs)
  const endMs = Math.max(startMs + 1, command.endMs ?? current.startMs + current.durationMs)
  const segments = getCameraLayoutSegments(state).map((segment) =>
    segment.id === command.segmentId
      ? { ...current, startMs, durationMs: endMs - startMs }
      : segment,
  )
  const valid = validateCameraLayoutSegments(segments)
  if (!valid.ok) return valid
  return { ok: true, value: { ...state, cameraLayouts: valid.value, updatedAt: now() } }
}

function applyDeleteCameraLayout(
  state: TimelineState,
  command: DeleteCameraLayoutCommand,
): CommandResult<TimelineState> {
  if (!findCameraLayoutSegment(state, command.segmentId)) {
    return {
      ok: false,
      error: editorError("camera_layout_not_found", "Camera layout segment not found"),
    }
  }
  return {
    ok: true,
    value: {
      ...state,
      cameraLayouts: getCameraLayoutSegments(state).filter(
        (segment) => segment.id !== command.segmentId,
      ),
      updatedAt: now(),
    },
  }
}

function applyDeleteCameraLayouts(
  state: TimelineState,
  command: DeleteCameraLayoutsCommand,
): CommandResult<TimelineState> {
  const removed = new Set(command.segmentIds)
  return {
    ok: true,
    value: {
      ...state,
      cameraLayouts: getCameraLayoutSegments(state).filter((segment) => !removed.has(segment.id)),
      updatedAt: now(),
    },
  }
}

function applyGenerateCameraSilenceLayouts(
  state: TimelineState,
  command: GenerateCameraSilenceLayoutsCommand,
): CommandResult<TimelineState> {
  const cameraLayouts = buildCameraSilenceLayouts(
    getCameraLayoutSegments(state),
    command.ranges,
    {
      minSilenceMs: command.minSilenceMs,
      padMs: command.padMs,
      transitionMs: command.transitionMs,
      fps: command.fps ?? state.canvas.fps,
      durationMs: command.durationMs,
    },
    () => crypto.randomUUID(),
  )
  const valid = validateCameraLayoutSegments(cameraLayouts)
  if (!valid.ok) return valid
  return { ok: true, value: { ...state, cameraLayouts: valid.value, updatedAt: now() } }
}

function zoomSegmentsOverlap(left: ManualZoomSegment, right: ManualZoomSegment): boolean {
  return (
    left.startMs < right.startMs + right.durationMs &&
    right.startMs < left.startMs + left.durationMs
  )
}

function applyRegenerateZoomSuggestions(
  state: TimelineState,
  command: RegenerateZoomSuggestionsCommand,
): CommandResult<TimelineState> {
  const existing = getManualZoomSegments(state)
  const preserved = existing.filter((segment) => {
    if (segment.locked) return true
    if (segment.source === "manual" || segment.source === "follow") return true
    // Legacy segments without a source are user-authored unless marked auto.
    return segment.source === undefined && segment.mode !== "auto"
  })
  const generated = command.segments
    .map((segment) => ({
      ...segment,
      target: clampZoomTarget(segment.target, state.canvas),
      mode: segment.mode ?? "auto",
      source: segment.source ?? "manual",
      preset: segment.preset ?? "product-demo",
      locked: segment.locked ?? false,
    }))
    .filter((segment) => !preserved.some((existing) => zoomSegmentsOverlap(existing, segment)))
    .filter((segment, index, segments) =>
      segments.slice(0, index).every((previous) => !zoomSegmentsOverlap(previous, segment)),
    )
  const valid = validateZoomSegments([...preserved, ...generated])
  if (!valid.ok) return valid
  return { ok: true, value: { ...state, zoomSegments: valid.value, updatedAt: now() } }
}

function applyTrimTimelineEnds(
  state: TimelineState,
  command: TrimTimelineEndsCommand,
): CommandResult<TimelineState> {
  if (command.startMs >= command.endMs) {
    return { ok: false, error: editorError("invalid_trim", "Trim end must be greater than start") }
  }

  const tracks = state.tracks.map((track) => {
    if (track.locked) return track
    const clips = track.clips
      .map((clip) => {
        if (clip.kind === "cursor-effect" && clip.locked) return clip
        const clipEnd = clip.startMs + clip.durationMs
        if (clipEnd <= command.startMs || clip.startMs >= command.endMs) {
          return null
        }
        const newStart = Math.max(clip.startMs, command.startMs)
        const newEnd = Math.min(clipEnd, command.endMs)
        const sourceOffset = (newStart - clip.startMs) * clip.speed
        const sourceEndOffset = (clipEnd - newEnd) * clip.speed
        const next = {
          ...clip,
          startMs: newStart - command.startMs,
          durationMs: newEnd - newStart,
          sourceInMs: clip.sourceInMs + sourceOffset,
          sourceOutMs: clip.sourceOutMs - sourceEndOffset,
        } as TimelineClip
        // Captions keep the words inside the trimmed window (rebased to the
        // piece); container-time provenance shares the same index slice.
        if (clip.kind === "caption") {
          const offsetMs = newStart - clip.startMs
          const indices = keptCaptionWordIndices(clip.words, offsetMs, next.durationMs)
          const indexSet = indices ? new Set(indices) : null
          finalizeCaptionPiece(
            next as CaptionClip,
            indexSet ? clampCaptionWordTiming(clip.words, offsetMs, next.durationMs) : undefined,
            indexSet ? clip.sourceWords?.filter((_, i) => indexSet.has(i)) : undefined,
            hasCaptionProvenance(clip),
          )
        }
        return next
      })
      .filter((c): c is TimelineClip => c !== null)
    return { ...track, clips }
  })

  const markers = state.markers
    .filter((m) => m.timeMs >= command.startMs && m.timeMs <= command.endMs)
    .map((m) => ({ ...m, timeMs: m.timeMs - command.startMs }))
  const zoomSegments = getManualZoomSegments(state)
    .map((segment) => {
      if (segment.locked) return segment
      const segmentEnd = segment.startMs + segment.durationMs
      if (segmentEnd <= command.startMs || segment.startMs >= command.endMs) return null
      const nextStart = Math.max(segment.startMs, command.startMs)
      const nextEnd = Math.min(segmentEnd, command.endMs)
      return {
        ...segment,
        startMs: nextStart - command.startMs,
        durationMs: nextEnd - nextStart,
      }
    })
    .filter((segment): segment is ManualZoomSegment => segment !== null)

  return {
    ok: true,
    value: { ...state, tracks, markers, zoomSegments, updatedAt: now() },
  }
}

// --- Command factories ---

export function createAddMarkerCommand(
  timeMs: number,
  label: string,
  color = "#f59e0b",
): CommandRecord {
  return {
    kind: "add-marker",
    name: "Add marker",
    markerId: crypto.randomUUID(),
    timeMs: Math.max(0, Math.round(timeMs)),
    label,
    color,
  }
}

export function createUpdateMarkerCommand(
  markerId: string,
  update: Pick<UpdateMarkerCommand, "timeMs" | "label" | "color">,
): CommandRecord {
  const roundedTimeMs =
    update.timeMs !== undefined ? Math.max(0, Math.round(update.timeMs)) : undefined
  // Time drags and color-picker sweeps emit high-frequency updates that must
  // undo as a single step; field-scoped keys keep them from merging together.
  const coalesceKey =
    update.timeMs !== undefined
      ? `marker:${markerId}:time`
      : update.color !== undefined
        ? `marker:${markerId}:color`
        : undefined
  return {
    kind: "update-marker",
    name: "Update marker",
    markerId,
    ...update,
    ...(roundedTimeMs !== undefined ? { timeMs: roundedTimeMs } : {}),
    coalesce: coalesceKey !== undefined,
    coalesceKey,
  }
}

export function createDeleteMarkerCommand(markerId: string): CommandRecord {
  return {
    kind: "delete-marker",
    name: "Delete marker",
    markerId,
  }
}

export function createAddTrackCommand(
  kind: import("@recordforge/contracts").TimelineTrackKind,
  trackName?: string,
): CommandRecord {
  return {
    kind: "add-track",
    name: "Add track",
    trackId: crypto.randomUUID(),
    trackKind: kind,
    trackName: trackName ?? `${kind} track`,
  }
}

export function createDeleteTrackCommand(trackId: string): CommandRecord {
  return {
    kind: "delete-track",
    name: "Delete track",
    trackId,
  }
}

export function createMoveTrackCommand(trackId: string, newIndex: number): CommandRecord {
  return {
    kind: "move-track",
    name: "Move track",
    trackId,
    newIndex,
  }
}

export function createReorderTracksCommand(trackIds: string[]): CommandRecord {
  return {
    kind: "reorder-tracks",
    name: "Reorder tracks",
    trackIds,
  }
}

export function createTrimClipCommand(
  clipId: string,
  sourceInMs: number,
  sourceOutMs: number,
  options: { startMs?: number; coalesceKey?: string } = {},
): CommandRecord {
  return {
    kind: "trim-clip",
    name: "Trim clip",
    clipId,
    ...(options.startMs === undefined ? {} : { startMs: options.startMs }),
    sourceInMs,
    sourceOutMs,
    coalesce: true,
    coalesceKey: options.coalesceKey ?? `trim:${clipId}`,
  }
}

/** Retime one or more span-aligned clips (video/audio) with the F5 time warp. */
export function createSetClipSpeedCommand(
  clipIds: string[],
  speed: number,
  options: { ripple?: boolean } = {},
): CommandRecord {
  return {
    kind: "set-clip-speed",
    name: `Set speed ${speed}×`,
    clipIds,
    speed,
    ripple: options.ripple ?? true,
  }
}

export function createSplitClipCommand(
  clipId: string,
  splitTimeMs: number,
  options: { leftClipId?: string; rightClipId?: string } = {},
): CommandRecord {
  return {
    kind: "split-clip",
    name: "Split clip",
    clipId,
    splitTimeMs: Math.round(splitTimeMs),
    leftClipId: options.leftClipId ?? crypto.randomUUID(),
    rightClipId: options.rightClipId ?? crypto.randomUUID(),
  }
}

export function createSplitAllClipsCommand(
  splitTimeMs: number,
  trackIds?: string[],
): CommandRecord {
  return {
    kind: "split-all-clips",
    name: "Split all clips",
    splitTimeMs: Math.round(splitTimeMs),
    ...(trackIds ? { trackIds } : {}),
  }
}

export function createMoveClipCommand(
  clipId: string,
  newStartMs: number,
  newTrackId?: string,
  options: { coalesceKey?: string } = {},
): CommandRecord {
  return {
    kind: "move-clip",
    name: "Move clip",
    clipId,
    newStartMs,
    newTrackId,
    coalesce: true,
    coalesceKey: options.coalesceKey ?? `move:${clipId}`,
  }
}

export function createMoveClipsCommand(
  clipIds: string[],
  deltaMs: number,
  options: { coalesceKey?: string } = {},
): CommandRecord {
  return {
    kind: "move-clips",
    name: "Move clips",
    clipIds: [...new Set(clipIds)],
    deltaMs,
    coalesce: true,
    coalesceKey: options.coalesceKey ?? `move-clips:${[...new Set(clipIds)].sort().join(",")}`,
  }
}

export function createDuplicateClipCommand(
  clipId: string,
  options: { newStartMs?: number; newClipId?: string } = {},
): CommandRecord {
  return {
    kind: "duplicate-clip",
    name: "Duplicate clip",
    clipId,
    newStartMs: options.newStartMs,
    newClipId: options.newClipId,
  }
}

export function createDuplicateClipsCommand(
  clipIds: string[],
  options: { deltaMs?: number } = {},
): CommandRecord {
  return {
    kind: "duplicate-clips",
    name: "Duplicate clips",
    clipIds: [...new Set(clipIds)],
    deltaMs: options.deltaMs,
  }
}

export function createDeleteClipCommand(clipId: string): CommandRecord {
  return {
    kind: "delete-clip",
    name: "Delete clip",
    clipId,
  }
}

export function createDeleteClipsCommand(clipIds: string[]): CommandRecord {
  return {
    kind: "delete-clips",
    name: "Delete clips",
    clipIds: [...new Set(clipIds)],
  }
}

export function createGroupClipsCommand(
  clipIds: string[],
  options: { groupId?: string } = {},
): CommandRecord {
  return {
    kind: "group-clips",
    name: "Group clips",
    clipIds: [...new Set(clipIds)],
    groupId: options.groupId,
  }
}

export function createUngroupClipsCommand(clipIds: string[]): CommandRecord {
  return {
    kind: "ungroup-clips",
    name: "Ungroup clips",
    clipIds: [...new Set(clipIds)],
  }
}

export function createRippleDeleteClipCommand(clipId: string): CommandRecord {
  return {
    kind: "ripple-delete-clip",
    name: "Ripple delete",
    clipId,
  }
}

export function createDeleteRangeCommand(startMs: number, endMs: number): CommandRecord {
  return {
    kind: "delete-range",
    name: "Delete range",
    startMs,
    endMs,
  }
}

export function createRippleDeleteRangeCommand(startMs: number, endMs: number): CommandRecord {
  return {
    kind: "ripple-delete-range",
    name: "Ripple delete range",
    startMs,
    endMs,
  }
}

// Smart Cut: one command covering every silence range → a single undo step.
export function createRippleDeleteRangesCommand(
  ranges: { startMs: number; endMs: number }[],
): CommandRecord {
  return {
    kind: "ripple-delete-ranges",
    name: `Remove ${ranges.length} silence${ranges.length === 1 ? "" : "s"}`,
    ranges,
  }
}

export function createRippleDeleteClipsCommand(clipIds: string[]): CommandRecord {
  return {
    kind: "ripple-delete-clips",
    name: "Ripple delete clips",
    clipIds: [...new Set(clipIds)],
  }
}

export function createAddCursorRangeCommand(
  assetId: string,
  startMs: number,
  endMs: number,
  options: {
    trackId?: string
    rangeId?: string
    presetId?: import("@recordforge/contracts").CursorIconPreset
    scale?: number
    smoothing?: import("@recordforge/contracts").CursorSmoothing
    settings?: import("@recordforge/contracts").CursorEffectSettings
  } = {},
): CommandRecord {
  return {
    kind: "add-cursor-range",
    name: "Add cursor range",
    assetId,
    startMs,
    endMs,
    trackId: options.trackId,
    rangeId: options.rangeId ?? crypto.randomUUID(),
    presetId: options.presetId,
    scale: options.scale,
    smoothing: options.smoothing,
    settings: options.settings,
  }
}

export function createSplitCursorRangeCommand(
  rangeId: string,
  splitTimeMs: number,
  options: { leftRangeId?: string; rightRangeId?: string } = {},
): CommandRecord {
  return {
    kind: "split-cursor-range",
    name: "Split cursor range",
    rangeId,
    splitTimeMs: Math.round(splitTimeMs),
    leftRangeId: options.leftRangeId ?? crypto.randomUUID(),
    rightRangeId: options.rightRangeId ?? crypto.randomUUID(),
  }
}

export function createResizeCursorRangeCommand(
  rangeId: string,
  update: { startMs?: number; endMs?: number },
  options: { coalesceKey?: string } = {},
): CommandRecord {
  return {
    kind: "resize-cursor-range",
    name: "Resize cursor range",
    rangeId,
    startMs: update.startMs,
    endMs: update.endMs,
    coalesce: true,
    coalesceKey: options.coalesceKey ?? `cursor-resize:${rangeId}`,
  }
}

export function createUpdateCursorRangeCommand(
  rangeId: string,
  update: {
    enabled?: boolean
    locked?: boolean
    presetId?: import("@recordforge/contracts").CursorIconPreset
    scale?: number
    smoothing?: import("@recordforge/contracts").CursorSmoothing
    settings?: import("@recordforge/contracts").CursorEffectSettings
    replaceSettings?: boolean
  },
): CommandRecord {
  return {
    kind: "update-cursor-range",
    name: "Update cursor range",
    rangeId,
    ...update,
    coalesce: true,
    coalesceKey: `cursor-settings:${rangeId}`,
  }
}

export function createDeleteCursorRangeCommand(rangeId: string): CommandRecord {
  return {
    kind: "delete-cursor-range",
    name: "Delete cursor range",
    rangeId,
  }
}

export function createAddZoomSegmentCommand(
  startMs: number,
  endMs: number,
  target: ManualZoomSegment["target"],
  options: {
    segmentId?: string
    scale?: number
    easing?: ManualZoomSegment["easing"]
    transitionInMs?: number
    transitionOutMs?: number
    mode?: ManualZoomSegment["mode"]
    source?: ManualZoomSegment["source"]
    preset?: ManualZoomSegment["preset"]
    followDeadzonePercent?: number
    followSmoothingAlpha?: number
    followSpeed?: ManualZoomSegment["followSpeed"]
    label?: string
    style?: ManualZoomSegment["style"]
    loupe?: Partial<NonNullable<ManualZoomSegment["loupe"]>>
  } = {},
): CommandRecord {
  return {
    kind: "add-zoom-segment",
    name: "Add zoom segment",
    segmentId: options.segmentId ?? crypto.randomUUID(),
    startMs,
    endMs,
    target,
    scale: options.scale,
    easing: options.easing,
    transitionInMs: options.transitionInMs,
    transitionOutMs: options.transitionOutMs,
    mode: options.mode,
    source: options.source,
    preset: options.preset,
    followDeadzonePercent: options.followDeadzonePercent,
    followSmoothingAlpha: options.followSmoothingAlpha,
    followSpeed: options.followSpeed,
    label: options.label,
    style: options.style,
    loupe: options.loupe,
  }
}

export function createUpdateZoomSegmentCommand(
  segmentId: string,
  update: {
    startMs?: number
    endMs?: number
    target?: Partial<ManualZoomSegment["target"]>
    scale?: number
    easing?: ManualZoomSegment["easing"]
    transitionInMs?: number
    transitionOutMs?: number
    enabled?: boolean
    locked?: boolean
    mode?: ManualZoomSegment["mode"]
    source?: ManualZoomSegment["source"]
    preset?: ManualZoomSegment["preset"]
    followDeadzonePercent?: number | null
    followSmoothingAlpha?: number
    followSpeed?: ManualZoomSegment["followSpeed"]
    label?: string
    style?: ManualZoomSegment["style"]
    loupe?: Partial<NonNullable<ManualZoomSegment["loupe"]>>
  },
): CommandRecord {
  return {
    kind: "update-zoom-segment",
    name: "Update zoom segment",
    segmentId,
    ...update,
    coalesce: true,
    coalesceKey: `zoom:${segmentId}`,
  }
}

export function createSplitZoomSegmentCommand(
  segmentId: string,
  splitTimeMs: number,
): CommandRecord {
  return {
    kind: "split-zoom-segment",
    name: "Split zoom segment",
    segmentId,
    splitTimeMs: Math.round(splitTimeMs),
    leftSegmentId: crypto.randomUUID(),
    rightSegmentId: crypto.randomUUID(),
  }
}

export function createResizeZoomSegmentCommand(
  segmentId: string,
  update: { startMs?: number; endMs?: number },
  options: { coalesceKey?: string } = {},
): CommandRecord {
  return {
    kind: "resize-zoom-segment",
    name: "Resize zoom segment",
    segmentId,
    ...update,
    coalesce: true,
    coalesceKey: options.coalesceKey ?? `zoom-resize:${segmentId}`,
  }
}

export function createDeleteZoomSegmentCommand(segmentId: string): CommandRecord {
  return {
    kind: "delete-zoom-segment",
    name: "Delete zoom segment",
    segmentId,
  }
}

export function createDeleteZoomSegmentsCommand(segmentIds: string[]): CommandRecord {
  return {
    kind: "delete-zoom-segments",
    name: "Delete zoom segments",
    segmentIds: [...segmentIds],
  }
}

export function createAddCameraLayoutCommand(
  startMs: number,
  endMs: number,
  layout: CameraLayoutSegment["layout"],
  options: {
    segmentId?: string
    pip?: Partial<NonNullable<CameraLayoutSegment["pip"]>>
    transitionInMs?: number
    transitionOutMs?: number
    easing?: CameraLayoutSegment["easing"]
    source?: CameraLayoutSegment["source"]
    label?: string
  } = {},
): CommandRecord {
  return {
    kind: "add-camera-layout",
    name: "Add camera layout",
    segmentId: options.segmentId ?? crypto.randomUUID(),
    startMs: Math.round(startMs),
    endMs: Math.max(Math.round(startMs) + 1, Math.round(endMs)),
    layout,
    pip: options.pip,
    transitionInMs: options.transitionInMs,
    transitionOutMs: options.transitionOutMs,
    easing: options.easing,
    source: options.source,
    label: options.label,
  }
}

export function createUpdateCameraLayoutCommand(
  segmentId: string,
  update: {
    startMs?: number
    endMs?: number
    layout?: CameraLayoutSegment["layout"]
    pip?: Partial<NonNullable<CameraLayoutSegment["pip"]>>
    transitionInMs?: number
    transitionOutMs?: number
    easing?: CameraLayoutSegment["easing"]
    enabled?: boolean
    locked?: boolean
    label?: string
  },
): CommandRecord {
  return {
    kind: "update-camera-layout",
    name: "Update camera layout",
    segmentId,
    ...update,
    coalesce: true,
    coalesceKey: `camera-layout:${segmentId}`,
  }
}

export function createSplitCameraLayoutCommand(
  segmentId: string,
  splitTimeMs: number,
): CommandRecord {
  return {
    kind: "split-camera-layout",
    name: "Split camera layout",
    segmentId,
    splitTimeMs: Math.round(splitTimeMs),
    leftSegmentId: crypto.randomUUID(),
    rightSegmentId: crypto.randomUUID(),
  }
}

export function createResizeCameraLayoutCommand(
  segmentId: string,
  update: { startMs?: number; endMs?: number },
  options: { coalesceKey?: string } = {},
): CommandRecord {
  return {
    kind: "resize-camera-layout",
    name: "Resize camera layout",
    segmentId,
    ...update,
    coalesce: true,
    coalesceKey: options.coalesceKey ?? `camera-layout-resize:${segmentId}`,
  }
}

export function createDeleteCameraLayoutCommand(segmentId: string): CommandRecord {
  return {
    kind: "delete-camera-layout",
    name: "Delete camera layout",
    segmentId,
  }
}

export function createDeleteCameraLayoutsCommand(segmentIds: string[]): CommandRecord {
  return {
    kind: "delete-camera-layouts",
    name: "Delete camera layouts",
    segmentIds: [...segmentIds],
  }
}

/** #4d: one undoable replacement of every silence-generated camera layout. */
export function createGenerateCameraSilenceLayoutsCommand(
  ranges: Array<{ startMs: number; endMs: number }>,
  options: {
    durationMs: number
    minSilenceMs?: number
    padMs?: number
    transitionMs?: number
    fps?: number
  },
): CommandRecord {
  return {
    kind: "generate-camera-silence-layouts",
    name: "Hide camera during silence",
    ranges: ranges.map((range) => ({
      startMs: Math.max(0, Math.round(range.startMs)),
      endMs: Math.max(0, Math.round(range.endMs)),
    })),
    minSilenceMs: options.minSilenceMs ?? 2500,
    padMs: options.padMs ?? 150,
    transitionMs: options.transitionMs ?? 400,
    durationMs: Math.max(0, Math.round(options.durationMs)),
    fps: options.fps,
  }
}

export function createRegenerateZoomSuggestionsCommand(
  segments: ManualZoomSegment[],
): CommandRecord {
  return {
    kind: "regenerate-zoom-suggestions",
    name: "Regenerate smart zoom suggestions",
    segments: segments.map((segment) => ({ ...segment })),
  }
}

export function createUpdateTrackCommand(trackId: string, update: TrackUpdate): CommandRecord {
  const coalesce =
    update.volume !== undefined &&
    update.muted === undefined &&
    update.locked === undefined &&
    update.solo === undefined &&
    update.name === undefined

  return {
    kind: "update-track",
    name: "Update track",
    trackId,
    update,
    coalesce,
    coalesceKey: coalesce ? `track:${trackId}` : undefined,
  }
}

export function createUpdateClipAudioCommand(
  clipId: string,
  command: Partial<Pick<AudioClip, "volume" | "fadeInMs" | "fadeOutMs" | "volumeKeyframes">>,
): CommandRecord {
  return {
    kind: "update-clip-audio",
    name: "Update audio clip",
    clipId,
    volume: command.volume,
    fadeInMs: command.fadeInMs,
    fadeOutMs: command.fadeOutMs,
    volumeKeyframes: command.volumeKeyframes,
    coalesce: true,
    coalesceKey: `audio:${clipId}`,
  }
}

export function createUpdateClipTransformCommand(
  clipId: string,
  transform: ClipTransform,
): CommandRecord {
  return {
    kind: "update-clip-transform",
    name: "Update PiP transform",
    clipId,
    transform,
    coalesce: true,
    coalesceKey: `transform:${clipId}`,
  }
}

/** ADR 023 phase 4: frame-level edits; the engine pins placement on geometry
 * patches and mirrors the legacy transform for older readers. */
export function createUpdateCameraFrameCommand(
  clipId: string,
  patch: CameraFramePatch,
): CommandRecord {
  return {
    kind: "update-camera-frame",
    name: "Update camera frame",
    clipId,
    patch,
    coalesce: true,
    coalesceKey: `camera-frame:${clipId}`,
  }
}

/** Rebuild a camera clip's frame from a named placement preset. */
export function createApplyCameraPresetCommand(
  clipId: string,
  preset: NonNullable<CameraClip["transform"]["preset"]>,
): CommandRecord {
  return {
    kind: "apply-camera-preset",
    name: "Apply camera preset",
    clipId,
    preset,
  }
}

/** M4: update/clear camera colour, cutout, and face tracking in one command. */
export function createSetCameraEffectsCommand(
  clipId: string,
  effects: {
    color?: CameraClip["color"] | null
    cutout?: CameraClip["cutout"] | null
    faceTracking?: CameraClip["faceTracking"] | null
  },
  options: { coalesceKey?: string } = {},
): CommandRecord {
  return {
    kind: "set-camera-effects",
    name: "Update camera effects",
    clipId,
    ...effects,
    coalesce: options.coalesceKey !== undefined,
    coalesceKey: options.coalesceKey,
  }
}

export function createAddCaptionClipCommand(
  text: string,
  startMs: number,
  durationMs: number,
  options: {
    trackId?: string
    clipId?: string
    style?: CaptionClip["style"]
    placement?: CaptionClip["placement"]
    safeAreaMargin?: number
  } = {},
): CommandRecord {
  return {
    kind: "add-caption-clip",
    name: "Add caption",
    trackId: options.trackId,
    clipId: options.clipId ?? crypto.randomUUID(),
    text,
    startMs,
    durationMs,
    style: options.style,
    placement: options.placement,
    safeAreaMargin: options.safeAreaMargin,
  }
}

export function createUpdateCaptionClipCommand(
  clipId: string,
  update: Partial<Pick<CaptionClip, "text" | "style" | "safeAreaMargin">> & {
    // null clears the per-clip placement override back to inherit.
    placement?: CaptionClip["placement"] | null
  },
): CommandRecord {
  return {
    kind: "update-caption-clip",
    name: "Update caption",
    clipId,
    ...update,
    coalesce: update.text !== undefined,
    coalesceKey: update.text !== undefined ? `caption:${clipId}` : undefined,
  }
}

export function createUpdateCaptionTrackCommand(
  trackId: string,
  update: Partial<Pick<CaptionClip, "style" | "placement" | "safeAreaMargin">> & {
    design?: UpdateCaptionTrackCommand["design"]
  },
): CommandRecord {
  // Continuous design controls coalesce into one undo step; discrete changes
  // (preset, placement, uppercase, accent) stay separate.
  const designKeys = update.design ? Object.keys(update.design) : []
  const continuousOnly =
    update.design !== undefined &&
    update.style === undefined &&
    update.placement === undefined &&
    update.safeAreaMargin === undefined &&
    designKeys.length > 0 &&
    designKeys.every((key) => key === "sizeScale" || key === "offsetY")
  return {
    kind: "update-caption-track",
    name: "Restyle captions",
    trackId,
    ...update,
    coalesce: continuousOnly,
    coalesceKey: continuousOnly ? `caption-design:${trackId}` : undefined,
  }
}

export function createImportCaptionCuesCommand(
  cues: CaptionCue[],
  options: {
    trackId?: string
    trackName?: string
    mode?: "append" | "replace"
    design?: ImportCaptionCuesCommand["design"]
    style?: CaptionClip["style"]
    placement?: CaptionClip["placement"]
    safeAreaMargin?: number
  } = {},
): CommandRecord {
  return {
    kind: "import-caption-cues",
    name: options.mode === "replace" ? "Replace captions" : "Import captions",
    ...options,
    cues,
  }
}

export function createMergeCaptionClipsCommand(clipIds: string[]): CommandRecord {
  return {
    kind: "merge-caption-clips",
    name: "Merge captions",
    clipIds: [...clipIds],
  }
}

export function createReplaceCaptionTextCommand(options: {
  trackId?: string
  find: string
  replace: string
  matchCase?: boolean
  wholeWord?: boolean
}): CommandRecord {
  return {
    kind: "replace-caption-text",
    name: "Replace caption text",
    trackId: options.trackId,
    find: options.find,
    replace: options.replace,
    matchCase: options.matchCase ?? false,
    wholeWord: options.wholeWord ?? false,
  }
}

/**
 * Re-time every AI caption on the track through the CURRENT audio coverage —
 * replay each cue's container-time `sourceWords` instead of re-transcribing.
 * Atomic: one command record, one undo step.
 */
export function createResyncCaptionsCommand(trackId: string): CommandRecord {
  return {
    kind: "resync-caption-track",
    name: "Resync captions",
    trackId,
  }
}

/**
 * Shift every caption clip on the track by deltaMs via a move-clips record.
 * applyMoveClips adds the delta verbatim — there is no clamping inside the
 * engine and validate rejects any clip landing below 0, so the delta is
 * clamped to -minStart here. Returns null when nothing can move.
 */
export function createShiftCaptionsCommand(
  track: TimelineTrack,
  deltaMs: number,
): CommandRecord | null {
  const clipIds = track.clips.filter((clip) => clip.kind === "caption").map((clip) => clip.id)
  if (clipIds.length === 0) return null
  const minStart = Math.min(
    ...track.clips.filter((clip) => clipIds.includes(clip.id)).map((clip) => clip.startMs),
  )
  const effective = Math.max(deltaMs, -minStart)
  if (effective === 0) return null
  return {
    kind: "move-clips",
    name: deltaMs < 0 ? "Shift captions earlier" : "Shift captions later",
    clipIds,
    deltaMs: Math.round(effective),
    coalesce: true,
    coalesceKey: `shift-captions:${track.id}`,
  }
}

export function createAddMaskClipCommand(
  assetId: string,
  startMs: number,
  endMs: number,
  mode: MaskClip["mode"],
  rect: MaskClip["rect"],
  options: {
    trackId?: string
    clipId?: string
    blurRadius?: number
    pixelSize?: number
    redactColor?: MaskClip["redactColor"]
  } = {},
): CommandRecord {
  return {
    kind: "add-mask-clip",
    name: "Add privacy mask",
    ...options,
    assetId,
    startMs,
    endMs,
    mode,
    rect,
  }
}

export function createUpdateMaskClipCommand(
  clipId: string,
  update: {
    mode?: MaskClip["mode"]
    rect?: Partial<MaskClip["rect"]>
    blurRadius?: MaskClip["blurRadius"]
    pixelSize?: MaskClip["pixelSize"]
    redactColor?: MaskClip["redactColor"]
    enabled?: MaskClip["enabled"]
  },
): CommandRecord {
  return {
    kind: "update-mask-clip",
    name: "Update privacy mask",
    clipId,
    ...update,
    coalesce: update.rect !== undefined,
    coalesceKey: update.rect !== undefined ? `mask:${clipId}` : undefined,
  }
}

export function createAddAnnotationClipCommand(
  clip: AnnotationClip,
  trackId?: string,
): CommandRecord {
  return {
    kind: "add-annotation-clip",
    name: "Add annotation",
    clip,
    trackId,
  }
}

export function createUpdateAnnotationClipCommand(
  clipId: string,
  update: OverlayClipUpdate<AnnotationClip>,
): CommandRecord {
  const transformOrMotion =
    update.x !== undefined ||
    update.y !== undefined ||
    update.width !== undefined ||
    update.height !== undefined ||
    update.rotation !== undefined ||
    update.anchorX !== undefined ||
    update.anchorY !== undefined ||
    update.zIndex !== undefined ||
    update.opacity !== undefined ||
    update.overlayAnimation !== undefined
  const textEdit =
    update.text !== undefined || update.fontSize !== undefined || update.textColor !== undefined
  const styleEdit =
    update.strokeColor !== undefined ||
    update.strokeWidth !== undefined ||
    update.strokeStyle !== undefined ||
    update.fillColor !== undefined ||
    update.fillOpacity !== undefined ||
    update.cornerRadius !== undefined ||
    update.shadowEnabled !== undefined ||
    update.shadowColor !== undefined ||
    update.shadowBlur !== undefined
  return {
    kind: "update-annotation-clip",
    name: "Update annotation",
    clipId,
    update,
    // Typing, sliders and color pickers are high-frequency edits; coalescing
    // them keeps one undo step per burst instead of one per keystroke.
    coalesce: transformOrMotion || textEdit || styleEdit,
    coalesceKey: textEdit
      ? `annotation-text:${clipId}`
      : styleEdit
        ? `annotation-style:${clipId}`
        : `annotation:${clipId}`,
  }
}

export function createAddTextClipCommand(clip: TextClip, trackId?: string): CommandRecord {
  return {
    kind: "add-text-clip",
    name: "Add title / text",
    clip,
    trackId,
  }
}

export function createUpdateTextClipCommand(
  clipId: string,
  update: OverlayClipUpdate<TextClip>,
): CommandRecord {
  const transformOrMotion =
    update.x !== undefined ||
    update.y !== undefined ||
    update.width !== undefined ||
    update.height !== undefined ||
    update.rotation !== undefined ||
    update.anchorX !== undefined ||
    update.anchorY !== undefined ||
    update.zIndex !== undefined ||
    update.opacity !== undefined ||
    update.overlayAnimation !== undefined
  const styleEdit =
    update.fontSize !== undefined ||
    update.fontFamily !== undefined ||
    update.fontWeight !== undefined ||
    update.textColor !== undefined ||
    update.secondaryTextColor !== undefined ||
    update.accentColor !== undefined ||
    update.backdropStyle !== undefined ||
    update.backdropColor !== undefined ||
    update.backdropOpacity !== undefined ||
    update.backdropBlur !== undefined ||
    update.backdropBorderRadius !== undefined ||
    update.backdropPaddingX !== undefined ||
    update.backdropPaddingY !== undefined ||
    update.shadowEnabled !== undefined ||
    update.shadowColor !== undefined ||
    update.shadowBlur !== undefined ||
    update.titleDesign !== undefined
  return {
    kind: "update-text-clip",
    name: "Update title / text",
    clipId,
    update,
    coalesce: transformOrMotion || styleEdit,
    coalesceKey: styleEdit ? `text-style:${clipId}` : `text:${clipId}`,
  }
}

export function createAddImageClipCommand(clip: ImageClip, trackId?: string): CommandRecord {
  return {
    kind: "add-image-clip",
    name: "Add image / graphic",
    clip,
    trackId,
  }
}

export function createUpdateImageClipCommand(
  clipId: string,
  update: OverlayClipUpdate<ImageClip>,
): CommandRecord {
  return {
    kind: "update-image-clip",
    name: "Update image / graphic",
    clipId,
    update,
    coalesce:
      update.x !== undefined ||
      update.y !== undefined ||
      update.width !== undefined ||
      update.height !== undefined ||
      update.rotation !== undefined ||
      update.anchorX !== undefined ||
      update.anchorY !== undefined ||
      update.zIndex !== undefined ||
      update.opacity !== undefined ||
      update.overlayAnimation !== undefined,
    coalesceKey: `image:${clipId}`,
  }
}

export function createAddVideoClipCommand(clip: VideoClip, trackId?: string): CommandRecord {
  return {
    kind: "add-video-clip",
    name: "Add video",
    clip,
    trackId,
  }
}

export function createUpdateVideoClipCommand(
  clipId: string,
  update: Partial<VideoClip>,
): CommandRecord {
  return {
    kind: "update-video-clip",
    name: "Update video",
    clipId,
    update,
    coalesce:
      update.x !== undefined ||
      update.y !== undefined ||
      update.width !== undefined ||
      update.height !== undefined ||
      update.opacity !== undefined ||
      update.volume !== undefined,
    coalesceKey: `video:${clipId}`,
  }
}

export function createAddExternalAudioClipCommand(
  assetId: string,
  startMs: number,
  durationMs: number,
  options?: {
    sourceInMs?: number
    sourceOutMs?: number
    volume?: number
    role?: AudioClip["role"]
    trackName?: string
    trackId?: string
    clipId?: string
  },
): CommandRecord {
  return {
    kind: "add-external-audio-clip",
    name: "Add audio track",
    assetId,
    startMs,
    durationMs,
    sourceInMs: options?.sourceInMs ?? 0,
    sourceOutMs: options?.sourceOutMs ?? durationMs,
    volume: options?.volume ?? 1,
    role: options?.role ?? "music",
    trackName: options?.trackName,
    trackId: options?.trackId,
    clipId: options?.clipId,
  }
}

export function createUpdateCanvasCommand(canvas: Partial<TimelineCanvas>): CommandRecord {
  return {
    kind: "update-canvas",
    name: "Update canvas",
    canvas,
  }
}

export function createUpdateSmartZoomSettingsCommand(
  settings: Partial<import("@recordforge/contracts").SmartZoomSettings>,
): CommandRecord {
  return {
    kind: "update-smart-zoom-settings",
    name: "Update smart zoom settings",
    settings,
    coalesce: true,
    coalesceKey: "smart-zoom-settings",
  }
}

export function createUpdateCursorSettingsCommand(
  cursorSettings: Partial<import("@recordforge/contracts").CursorSettings>,
): CommandRecord {
  return {
    kind: "update-cursor-settings",
    name: "Update cursor settings",
    cursorSettings,
    coalesce: true,
    coalesceKey: "cursor",
  }
}

export function createApplyLookCommand(
  look: import("@recordforge/contracts").LookValues,
  options?: {
    scope?: import("@recordforge/contracts").LookScope
    includeAspectRatio?: boolean
    name?: string
  },
): CommandRecord {
  return {
    kind: "apply-look",
    name: options?.name ?? "Apply look",
    look,
    scope: options?.scope ?? "all",
    includeAspectRatio: options?.includeAspectRatio ?? false,
  }
}

export function createTrimTimelineEndsCommand(startMs: number, endMs: number): CommandRecord {
  return {
    kind: "trim-timeline-ends",
    name: "Trim timeline",
    startMs,
    endMs,
  }
}

export function getEngineDuration(state: TimelineState): number {
  return getTotalDuration(state)
}
