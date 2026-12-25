import {
  defaultScreenFramingSettings,
  type CameraLayoutKind,
  type RenderPlanScreenFraming,
  type RenderPlanScreenFramingKeyframe,
  type ScreenFramingSettings,
  type TimelineState,
} from "@recordforge/contracts"
import {
  cursorSettingsForEffect,
  findCursorEffectAtTime,
  timelineToCursorSourceTime,
  type CursorEngine,
} from "@recordforge/cursor-core"
import {
  FOLLOW_CAMERA_CALM_SPEED_RATIO,
  FOLLOW_CAMERA_CLICK_UNLOCK_RATIO,
  FOLLOW_CAMERA_DECISIVE_RATIO,
  FOLLOW_CAMERA_PREFILTER_TAU_MS,
  FOLLOW_CAMERA_SETTLE_DWELL_MS,
  FOLLOW_CAMERA_SETTLE_RATIO,
  FOLLOW_CAMERA_URGENCY_MIN_SMOOTH_S,
  FOLLOW_CAMERA_URGENCY_START,
  prefilterCursorPath,
} from "./follow-camera"
import { getTotalDuration } from "@recordforge/domain"
import {
  cameraFrameRadius,
  getCameraFrame,
  resolveFramePlacement,
  type CameraFrameCanvas,
} from "./camera-frame"
import {
  evaluateCameraLayoutWindow,
  resolveCameraLayoutWindows,
  screenContentRect,
  type CameraLayoutPose,
  type CameraLayoutWindow,
} from "./camera-layouts"

/**
 * Smart fill (follow cursor) screen framing (ADR 024).
 *
 * A single pure resolver shared by the preview and the render plan: the
 * recording covers the screen slot edge-to-edge (no letterbox) with a virtual
 * camera that follows the cursor, tightens while the cursor is active, and
 * relaxes to the cover-minimum view after ~1.75 s of inactivity.
 *
 * The builder emits sparse keyframe windows in normalized source space + canvas
 * destination space. Preview and the Rust renderers evaluate the exact same
 * keyframes linearly, so the live preview is the exported file. Gaps between
 * windows fall back to the legacy fit/slot placement.
 */

export interface ScreenFramingRect {
  x: number
  y: number
  width: number
  height: number
}

/** Normalized source crop rect, in [0, 1]² of the screen recording. */
export interface NormalizedSourceRect {
  x: number
  y: number
  width: number
  height: number
}

export interface ScreenSourceSize {
  width: number
  height: number
}

export interface ScreenFramingPose {
  /** Source sub-rect shown, normalized to the source. */
  source: NormalizedSourceRect
  /** Canvas-space rect the source sub-rect is drawn into. */
  dest: ScreenFramingRect
}

export interface ScreenFramingKeyframe extends ScreenFramingPose {
  timeMs: number
}

export type ScreenFramingWindowMode = "fill" | "transition"

export interface ScreenFramingWindow {
  startMs: number
  endMs: number
  mode: ScreenFramingWindowMode
  keyframes: ScreenFramingKeyframe[]
}

export interface ScreenFramingPlan {
  windows: ScreenFramingWindow[]
}

export interface ResolvedScreenFraming {
  mode: "fit" | "fill" | "transition"
  pose: ScreenFramingPose
  /** Fill blend progress at this time (1 = pure cover fill, 0 = legacy fit). */
  progress: number
  cameraVisible: boolean
  fitSlot: ScreenFramingRect
  fillSlot: ScreenFramingRect
}

// ---------------------------------------------------------------------------
// Tuning constants (exported so tests and renderers share the same numbers)
// ---------------------------------------------------------------------------

/** Aspect mismatch threshold (relative) for "the fitted screen would letterbox". */
export const SCREEN_FRAMING_ASPECT_TOLERANCE = 0.005
/** Camera-pan critical-damping smooth time, matching smart zoom's calm "balanced" speed. */
export const SCREEN_FRAMING_SMOOTH_TIME_S = 0.38
/** Critically damped smooth time for the adaptive zoom factor. */
export const SCREEN_FRAMING_ZOOM_SMOOTH_TIME_S = 0.35
/** Camera aims where the cursor will be this far ahead (velocity look-ahead). */
export const SCREEN_FRAMING_LOOKAHEAD_MS = 120
/** Per-axis inset the cursor must stay inside while following. */
export const SCREEN_FRAMING_SAFE_MARGIN_RATIO = 0.15
/** Half-width/half-height of the steady comfort box as a fraction of crop size. */
export const SCREEN_FRAMING_DEADZONE_RATIO = 0.2
/** Duration (ms) a cursor must stay outside the comfort box before panning starts. */
export const SCREEN_FRAMING_CONFIRM_MS = 100
/** Idle time before the zoom relaxes back to the cover-minimum view. */
export const SCREEN_FRAMING_IDLE_RELAX_MS = 1_750
/** Cursor movement speed (source short edges per second) that counts as active. */
export const SCREEN_FRAMING_MOVEMENT_SPEED_RATIO = 0.08
/** A typing event keeps the zoom tightened for this long. */
export const SCREEN_FRAMING_TYPING_HOLD_MS = 450
/** Fixed camera integration step (120 Hz) so the simulated path is deterministic. */
export const SCREEN_FRAMING_SUBSTEP_MS = 1_000 / 120
/** Keyframe simplification tolerance, in source/canvas pixels. */
export const SCREEN_FRAMING_KEYFRAME_TOLERANCE_PX = 2
/** Fill progress below this is treated as "no fill" when building windows. */
export const SCREEN_FRAMING_FILL_EPSILON = 1e-4
/** Matches `cameraLayoutIsHidden`'s opacity threshold. */
const CAMERA_VISIBLE_OPACITY_EPSILON = 0.001
const FILL_COMPLETE_EPSILON = 0.999

const FULL_SOURCE: NormalizedSourceRect = { x: 0, y: 0, width: 1, height: 1 }

function clamp(value: number, minimum: number, maximum: number): number {
  return Math.min(maximum, Math.max(minimum, value))
}

function clamp01(value: number): number {
  return clamp(value, 0, 1)
}

function lerp(from: number, to: number, progress: number): number {
  return from + (to - from) * progress
}

function lerpRect(
  from: ScreenFramingRect,
  to: ScreenFramingRect,
  progress: number,
): ScreenFramingRect {
  return {
    x: lerp(from.x, to.x, progress),
    y: lerp(from.y, to.y, progress),
    width: lerp(from.width, to.width, progress),
    height: lerp(from.height, to.height, progress),
  }
}

// ---------------------------------------------------------------------------
// Settings & eligibility
// ---------------------------------------------------------------------------

export function resolveScreenFramingSettings(canvas: {
  screenFraming?: ScreenFramingSettings
}): ScreenFramingSettings {
  const settings = canvas.screenFraming
  if (!settings) return { ...defaultScreenFramingSettings }
  return {
    mode: settings.mode ?? defaultScreenFramingSettings.mode,
    intensity: clamp(
      Number.isFinite(settings.intensity)
        ? settings.intensity
        : defaultScreenFramingSettings.intensity,
      1,
      2,
    ),
  }
}

function isValidSourceSize(
  sourceSize: ScreenSourceSize | null | undefined,
): sourceSize is ScreenSourceSize {
  return (
    !!sourceSize &&
    Number.isFinite(sourceSize.width) &&
    Number.isFinite(sourceSize.height) &&
    sourceSize.width > 0 &&
    sourceSize.height > 0
  )
}

/**
 * True when fitting the source into `slot` would letterbox: the source and slot
 * aspects differ beyond the shared tolerance. Padding alone never qualifies —
 * the content rect keeps the canvas aspect.
 */
export function screenFramingEligible(
  slot: Pick<ScreenFramingRect, "width" | "height">,
  sourceSize: ScreenSourceSize,
): boolean {
  if (slot.width <= 0 || slot.height <= 0 || sourceSize.width <= 0 || sourceSize.height <= 0) {
    return false
  }
  const slotAspect = slot.width / slot.height
  const sourceAspect = sourceSize.width / sourceSize.height
  return Math.abs(slotAspect / sourceAspect - 1) > SCREEN_FRAMING_ASPECT_TOLERANCE
}

/** Video position for the fit pose: 16:9 canvases always centre vertically. */
export function resolvedVideoPositionY(
  canvas: Pick<TimelineState["canvas"], "aspectRatio" | "videoPositionY">,
): number {
  return canvas.aspectRatio === "16:9" ? 0.5 : (canvas.videoPositionY ?? 0.5)
}

/**
 * Fit pose inside `slot`: the whole source letterboxed (the same arithmetic as
 * the exporter's fitted screen rect and the preview's `fitScreenDefault`).
 */
export function resolveFitPose(input: {
  slot: ScreenFramingRect
  sourceSize: ScreenSourceSize
  positionY?: number
}): ScreenFramingPose {
  const { slot, sourceSize } = input
  const positionY = clamp01(input.positionY ?? 0.5)
  const scale = Math.min(slot.width / sourceSize.width, slot.height / sourceSize.height)
  const width = sourceSize.width * scale
  const height = sourceSize.height * scale
  return {
    source: { ...FULL_SOURCE },
    dest: {
      x: slot.x + (slot.width - width) / 2,
      y: slot.y + (slot.height - height) * positionY,
      width,
      height,
    },
  }
}

/**
 * Cover-minimum crop dimensions in source pixels for `targetAspect`: the
 * largest source rect with the target aspect. 16:9 into 9:16 yields a 607×1080
 * vertical slice (full height, horizontal pan only).
 */
export function coverCropSize(
  sourceSize: ScreenSourceSize,
  targetAspect: number,
): { width: number; height: number } {
  const safeAspect = Math.max(0.01, targetAspect)
  const sourceAspect = sourceSize.width / sourceSize.height
  if (safeAspect >= sourceAspect) {
    return { width: sourceSize.width, height: sourceSize.width / safeAspect }
  }
  return { width: sourceSize.height * safeAspect, height: sourceSize.height }
}

// ---------------------------------------------------------------------------
// Camera stage: screen slot + camera visibility over time
// ---------------------------------------------------------------------------

export interface ScreenStageState {
  /** A visible camera is on stage at this time. */
  cameraVisible: boolean
  /** Screen slot used by the legacy fit placement. */
  fitSlot: ScreenFramingRect
  /** Slot smart fill covers: full canvas unless a split slot is on stage. */
  fillSlot: ScreenFramingRect
  /**
   * Eased progress toward a `hidden` camera-layout window (0 = camera shown,
   * 1 = fully hidden); `null` when no `hidden` lane window is active.
   */
  hiddenFraction: number | null
}

export interface ScreenStageOracle {
  evaluate(timeMs: number): ScreenStageState
}

interface CameraStageEntry {
  startMs: number
  endMs: number
  baseMode: "overlay" | "split" | "full"
  baseOpacity: number
  basePose: CameraLayoutPose
  windows: CameraLayoutWindow[]
}

/**
 * Precomputes the camera pieces smart fill needs — active camera clips, lane
 * windows and the content/full-canvas slots — so per-substep evaluation is a
 * few linear interpolations instead of rebuilding lane windows every frame.
 */
export function createScreenStageOracle(state: TimelineState): ScreenStageOracle {
  const frameCanvas: CameraFrameCanvas = {
    width: state.canvas.width,
    height: state.canvas.height,
    padding: state.canvas.padding,
    aspectRatio: state.canvas.aspectRatio,
  }
  const content = screenContentRect(frameCanvas)
  const fullCanvas: ScreenFramingRect = {
    x: 0,
    y: 0,
    width: state.canvas.width,
    height: state.canvas.height,
  }
  const baseStage: ScreenStageState = {
    cameraVisible: false,
    fitSlot: content,
    fillSlot: fullCanvas,
    hiddenFraction: null,
  }

  const segments = state.cameraLayouts ?? []
  const entries: CameraStageEntry[] = []
  for (const track of state.tracks) {
    if (track.kind !== "camera" || track.muted) continue
    for (const clip of track.clips) {
      if (clip.kind !== "camera") continue
      if (clip.transform.visible === false) continue
      const frame = getCameraFrame(clip, frameCanvas)
      if (frame.visible === false) continue
      const { rect, screen } = resolveFramePlacement(frame, frameCanvas)
      const basePose: CameraLayoutPose = {
        camera: rect,
        screen,
        radius: cameraFrameRadius(rect, frame.shape, frame.cornerRadius),
        opacity: frame.style.opacity,
        shape: frame.shape,
      }
      const windows =
        segments.length > 0
          ? resolveCameraLayoutWindows(frameCanvas, segments, { base: basePose })
          : []
      entries.push({
        startMs: clip.startMs,
        endMs: clip.startMs + clip.durationMs,
        baseMode: frame.placement.mode,
        baseOpacity: frame.style.opacity,
        basePose,
        windows,
      })
    }
  }

  return {
    evaluate(timeMs: number): ScreenStageState {
      const entry = entries.find(
        (candidate) => timeMs >= candidate.startMs && timeMs < candidate.endMs,
      )
      if (!entry) return baseStage

      let pose = entry.basePose
      let layout: CameraLayoutKind | "base" = "base"
      let window: CameraLayoutWindow | undefined
      for (const candidate of entry.windows) {
        if (timeMs >= candidate.startMs && timeMs < candidate.endMs) {
          window = candidate
          break
        }
      }
      if (window) {
        pose = evaluateCameraLayoutWindow(window, timeMs)
        layout = window.segment.layout
      }

      const mode =
        layout === "fullscreen"
          ? "full"
          : layout === "side-by-side"
            ? "split"
            : layout === "pip"
              ? "overlay"
              : entry.baseMode
      const cameraVisible = pose.opacity > CAMERA_VISIBLE_OPACITY_EPSILON

      let hiddenFraction: number | null = null
      if (window && layout === "hidden") {
        hiddenFraction =
          entry.baseOpacity > 1e-6 ? clamp01(1 - pose.opacity / entry.baseOpacity) : 1
      }

      return {
        cameraVisible,
        fitSlot: pose.screen,
        fillSlot: mode === "split" ? pose.screen : fullCanvas,
        hiddenFraction,
      }
    },
  }
}

const stageOracleCache = new WeakMap<TimelineState, ScreenStageOracle>()

export function getScreenStageOracle(state: TimelineState): ScreenStageOracle {
  let oracle = stageOracleCache.get(state)
  if (!oracle) {
    oracle = createScreenStageOracle(state)
    stageOracleCache.set(state, oracle)
  }
  return oracle
}

export function resolveScreenStageAt(state: TimelineState, timeMs: number): ScreenStageState {
  return getScreenStageOracle(state).evaluate(timeMs)
}

/**
 * Fill blend progress (0..1) for a stage sample. `on`/`off` pin the framing;
 * `auto` fills only when the fit would letterbox and no camera is visible,
 * easing in/out with a `hidden` lane window's transition.
 */
export function resolveScreenFramingProgress(
  settings: ScreenFramingSettings,
  sourceSize: ScreenSourceSize,
  stage: ScreenStageState,
): number {
  if (settings.mode === "off") return 0
  if (settings.mode === "on") return 1
  if (!screenFramingEligible(stage.fitSlot, sourceSize)) return 0
  if (stage.hiddenFraction !== null) return clamp01(stage.hiddenFraction)
  return stage.cameraVisible ? 0 : 1
}

// ---------------------------------------------------------------------------
// Pose blending: fit ↔ fill
// ---------------------------------------------------------------------------

function poseSourceAspectNorm(source: NormalizedSourceRect): number {
  return source.width / Math.max(1e-9, source.height)
}

function coverBaseNormalized(targetAspectNorm: number): { width: number; height: number } {
  const safeAspect = Math.max(1e-9, targetAspectNorm)
  if (safeAspect <= 1) return { width: safeAspect, height: 1 }
  return { width: 1, height: 1 / safeAspect }
}

/**
 * Blend the letterboxed fit pose into a fill pose. The destination rect lerps
 * linearly; the source rect stays distortion-free at every step (its pixel
 * aspect always matches the destination): its scale travels in log space from
 * the whole source to the fill crop while the center glides from the source
 * center to the fill crop center.
 */
export function blendScreenFramingPoses(
  fit: ScreenFramingPose,
  fill: ScreenFramingPose,
  progress: number,
  sourceSize: ScreenSourceSize,
): ScreenFramingPose {
  const p = clamp01(progress)
  if (p <= 0) {
    return { source: { ...fit.source }, dest: { ...fit.dest } }
  }
  if (p >= 1) {
    return { source: { ...fill.source }, dest: { ...fill.dest } }
  }

  const dest = lerpRect(fit.dest, fill.dest, p)
  const sourceAspect = sourceSize.width / Math.max(1, sourceSize.height)
  const fillAspectNorm = poseSourceAspectNorm(fill.source)
  const fillBase = coverBaseNormalized(fillAspectNorm)
  const fillZoom = Math.max(1, fillBase.width / Math.max(1e-9, fill.source.width))

  const destAspectNorm = dest.width / Math.max(1e-9, dest.height) / sourceAspect
  const base = coverBaseNormalized(destAspectNorm)
  const factor = Math.exp(p * Math.log(fillZoom))
  const width = clamp01(base.width / factor)
  const height = clamp01(base.height / factor)

  const fillCenterX = fill.source.x + fill.source.width / 2
  const fillCenterY = fill.source.y + fill.source.height / 2
  const centerX = 0.5 + (fillCenterX - 0.5) * p
  const centerY = 0.5 + (fillCenterY - 0.5) * p
  const x = clamp(centerX - width / 2, 0, Math.max(0, 1 - width))
  const y = clamp(centerY - height / 2, 0, Math.max(0, 1 - height))

  return {
    source: { x, y, width, height },
    dest,
  }
}

// ---------------------------------------------------------------------------
// Cursor activity sampling
// ---------------------------------------------------------------------------

interface CursorSample {
  /** Cursor position in source pixels. */
  x: number
  y: number
  /** Speed in source short edges per second. */
  speedRatio: number
  clicking: boolean
}

function sampleFramingCursor(
  state: TimelineState,
  timeMs: number,
  cursorEngine: CursorEngine,
  sourceSize: ScreenSourceSize,
): CursorSample | null {
  const sourceTimeMs = timelineToCursorSourceTime(state, timeMs)
  if (sourceTimeMs === null) return null
  const settings = cursorSettingsForEffect(
    state.canvas.cursorSettings,
    findCursorEffectAtTime(state, timeMs),
  )
  const frame = cursorEngine.evaluate(sourceTimeMs, settings)
  if (!frame.visible) return null
  const telemetryWidth = Math.max(1, cursorEngine.telemetry.sourceWidth)
  const telemetryHeight = Math.max(1, cursorEngine.telemetry.sourceHeight)
  const normalizedX = clamp01(frame.sourceX / telemetryWidth)
  const normalizedY = clamp01(frame.sourceY / telemetryHeight)
  return {
    x: normalizedX * sourceSize.width,
    y: normalizedY * sourceSize.height,
    speedRatio: frame.velocityPxPerSec / Math.min(telemetryWidth, telemetryHeight),
    clicking: frame.activeClicks.length > 0,
  }
}

function hasRecentTyping(typingTimesMs: readonly number[] | undefined, timeMs: number): boolean {
  if (!typingTimesMs || typingTimesMs.length === 0) return false
  let low = 0
  let high = typingTimesMs.length - 1
  let found = -1
  while (low <= high) {
    const middle = (low + high) >> 1
    const value = typingTimesMs[middle] ?? 0
    if (value <= timeMs) {
      found = middle
      low = middle + 1
    } else {
      high = middle - 1
    }
  }
  if (found < 0) return false
  return timeMs - (typingTimesMs[found] ?? 0) <= SCREEN_FRAMING_TYPING_HOLD_MS
}

// ---------------------------------------------------------------------------
// Follow camera simulation
// ---------------------------------------------------------------------------

interface RawFramingSample {
  timeMs: number
  progress: number
  pose: ScreenFramingPose
  /** Cursor position in normalized source coordinates, or null when hidden. */
  cursor: { x: number; y: number } | null
}

interface FollowState {
  centerX: number
  centerY: number
  desiredX: number
  desiredY: number
  velocityX: number
  velocityY: number
  zoom: number
  zoomVelocity: number
  lastActiveMs: number
  mode: "locked" | "tracking"
  calmSteps: number
  prevRawX: number | null
  prevRawY: number | null
  initialized: boolean
}

function createFollowState(): FollowState {
  return {
    centerX: 0,
    centerY: 0,
    desiredX: 0,
    desiredY: 0,
    velocityX: 0,
    velocityY: 0,
    zoom: 1,
    zoomVelocity: 0,
    lastActiveMs: Number.NEGATIVE_INFINITY,
    mode: "locked",
    calmSteps: 0,
    prevRawX: null,
    prevRawY: null,
    initialized: false,
  }
}

function smoothDampAxis(
  current: number,
  target: number,
  velocity: number,
  omega: number,
  dtS: number,
  damp: number,
): { value: number; velocity: number } {
  const change = current - target
  const temp = (velocity + omega * change) * dtS
  const nextVelocity = (velocity - omega * temp) * damp
  const nextValue = target + (change + temp) * damp
  return { value: nextValue, velocity: nextVelocity }
}

function clampCenterToSource(
  state: FollowState,
  sourceSize: ScreenSourceSize,
  cropWidth: number,
  cropHeight: number,
): void {
  const halfWidth = cropWidth / 2
  const halfHeight = cropHeight / 2
  const minX = halfWidth
  const maxX = Math.max(halfWidth, sourceSize.width - halfWidth)
  const minY = halfHeight
  const maxY = Math.max(halfHeight, sourceSize.height - halfHeight)
  const nextX = clamp(state.centerX, minX, maxX)
  if (nextX !== state.centerX) {
    state.centerX = nextX
    state.velocityX = 0
  }
  const nextY = clamp(state.centerY, minY, maxY)
  if (nextY !== state.centerY) {
    state.centerY = nextY
    state.velocityY = 0
  }
}

function clampCenterValues(
  x: number,
  y: number,
  sourceSize: ScreenSourceSize,
  cropWidth: number,
  cropHeight: number,
): { x: number; y: number } {
  const halfWidth = cropWidth / 2
  const halfHeight = cropHeight / 2
  return {
    x: clamp(x, halfWidth, Math.max(halfWidth, sourceSize.width - halfWidth)),
    y: clamp(y, halfHeight, Math.max(halfHeight, sourceSize.height - halfHeight)),
  }
}

function stepFollowState(input: {
  state: FollowState
  timeMs: number
  now: CursorSample | null
  filteredPoint: { x: number; y: number } | null
  filteredPoints: ReadonlyArray<{ x: number; y: number } | null>
  filteredIndex: number
  filteredSpeedPxPerSec: number
  progress: number
  intensity: number
  baseCrop: { width: number; height: number }
  sourceSize: ScreenSourceSize
  typingTimesMs: readonly number[] | undefined
}): { centerX: number; centerY: number; cropWidth: number; cropHeight: number } {
  const {
    state,
    timeMs,
    now,
    filteredPoint,
    filteredPoints,
    filteredIndex,
    filteredSpeedPxPerSec,
    progress,
    intensity,
    baseCrop,
    sourceSize,
    typingTimesMs,
  } = input
  const dtS = SCREEN_FRAMING_SUBSTEP_MS / 1000

  if (!state.initialized) {
    state.initialized = true
    if (now) {
      state.centerX = now.x
      state.centerY = now.y
      state.prevRawX = now.x
      state.prevRawY = now.y
    } else {
      state.centerX = sourceSize.width / 2
      state.centerY = sourceSize.height / 2
    }
    clampCenterToSource(state, sourceSize, baseCrop.width, baseCrop.height)
    state.desiredX = state.centerX
    state.desiredY = state.centerY
  }

  // Activity: cursor moving fast enough, a click/press, or recent typing. The
  // cursor being hidden/absent counts as idle and never extends the hold.
  const active =
    now !== null &&
    progress > SCREEN_FRAMING_FILL_EPSILON &&
    (now.speedRatio > SCREEN_FRAMING_MOVEMENT_SPEED_RATIO ||
      now.clicking ||
      hasRecentTyping(typingTimesMs, timeMs))
  if (active) state.lastActiveMs = timeMs
  const holding = now !== null && timeMs - state.lastActiveMs <= SCREEN_FRAMING_IDLE_RELAX_MS
  const zoomTarget = progress > SCREEN_FRAMING_FILL_EPSILON && holding ? intensity : 1

  // Adaptive zoom factor (1 = cover minimum, `intensity` = maximum tighten).
  const omegaZoom = 2 / SCREEN_FRAMING_ZOOM_SMOOTH_TIME_S
  const dampZoom =
    1 / (1 + omegaZoom * dtS + 0.48 * (omegaZoom * dtS) ** 2 + 0.235 * (omegaZoom * dtS) ** 3)
  if (Math.abs(state.zoom - zoomTarget) > 1e-6 || Math.abs(state.zoomVelocity) > 1e-6) {
    const next = smoothDampAxis(
      state.zoom,
      zoomTarget,
      state.zoomVelocity,
      omegaZoom,
      dtS,
      dampZoom,
    )
    state.zoom = clamp(next.value, 1, intensity)
    state.zoomVelocity = next.velocity
    if (state.zoom === 1 && state.zoomVelocity < 0) state.zoomVelocity = 0
    if (state.zoom === intensity && state.zoomVelocity > 0) state.zoomVelocity = 0
  }

  const cropWidth = baseCrop.width / state.zoom
  const cropHeight = baseCrop.height / state.zoom
  const bufferPx = SCREEN_FRAMING_KEYFRAME_TOLERANCE_PX * 2.5
  const maxOffsetX = Math.max(0, (0.5 - SCREEN_FRAMING_SAFE_MARGIN_RATIO) * cropWidth - bufferPx)
  const maxOffsetY = Math.max(0, (0.5 - SCREEN_FRAMING_SAFE_MARGIN_RATIO) * cropHeight - bufferPx)

  // Aspect-aware comfort box & two-state hysteresis director (locked <-> tracking).
  const comfortRx = Math.max(1e-6, SCREEN_FRAMING_DEADZONE_RATIO * cropWidth)
  const comfortRy = Math.max(1e-6, SCREEN_FRAMING_DEADZONE_RATIO * cropHeight)
  const comfortDistance = (px: number, py: number, cx: number, cy: number) =>
    Math.hypot((px - cx) / comfortRx, (py - cy) / comfortRy)
  const confirmSteps = Math.max(
    0,
    Math.round(SCREEN_FRAMING_CONFIRM_MS / SCREEN_FRAMING_SUBSTEP_MS),
  )
  const settleSteps = Math.max(
    1,
    Math.round(FOLLOW_CAMERA_SETTLE_DWELL_MS / SCREEN_FRAMING_SUBSTEP_MS),
  )
  const calmSpeedPxPerSec = FOLLOW_CAMERA_CALM_SPEED_RATIO * Math.min(cropWidth, cropHeight)

  if (filteredPoint) {
    if (state.mode === "locked") {
      const d = comfortDistance(filteredPoint.x, filteredPoint.y, state.desiredX, state.desiredY)
      const outsideSafeMargin =
        now !== null &&
        (Math.abs(now.x - state.centerX) > maxOffsetX ||
          Math.abs(now.y - state.centerY) > maxOffsetY)
      const decisive = d > FOLLOW_CAMERA_DECISIVE_RATIO || outsideSafeMargin
      const offCoreClick = now !== null && now.clicking && d > FOLLOW_CAMERA_CLICK_UNLOCK_RATIO

      let sustained = false
      if (!decisive && !offCoreClick && d > 1.0) {
        const available = filteredPoints.length - 1 - filteredIndex
        const enoughWindow =
          confirmSteps === 0 ||
          available >= confirmSteps ||
          available >= Math.ceil(confirmSteps * 0.5) ||
          d > 1.15
        if (enoughWindow) {
          sustained = true
          const lookEnd = Math.min(filteredPoints.length - 1, filteredIndex + confirmSteps)
          for (let k = filteredIndex; k <= lookEnd; k++) {
            const future = filteredPoints[k]
            if (
              !future ||
              comfortDistance(future.x, future.y, state.desiredX, state.desiredY) <= 1.0
            ) {
              sustained = false
              break
            }
          }
        }
      }

      if (decisive || offCoreClick || sustained) {
        state.mode = "tracking"
        state.calmSteps = 0
        const clamped = clampCenterValues(
          filteredPoint.x,
          filteredPoint.y,
          sourceSize,
          cropWidth,
          cropHeight,
        )
        state.desiredX = clamped.x
        state.desiredY = clamped.y
      }
    } else {
      const clamped = clampCenterValues(
        filteredPoint.x,
        filteredPoint.y,
        sourceSize,
        cropWidth,
        cropHeight,
      )
      state.desiredX = clamped.x
      state.desiredY = clamped.y
      const dTarget = comfortDistance(clamped.x, clamped.y, state.centerX, state.centerY)
      if (filteredSpeedPxPerSec <= calmSpeedPxPerSec && dTarget <= FOLLOW_CAMERA_SETTLE_RATIO) {
        state.calmSteps += 1
        if (state.calmSteps >= settleSteps) {
          state.mode = "locked"
          state.calmSteps = 0
        }
      } else {
        state.calmSteps = 0
      }
    }
  }

  // Keep desired center within the legal source bounds as adaptive zoom changes.
  const clampedDesired = clampCenterValues(
    state.desiredX,
    state.desiredY,
    sourceSize,
    cropWidth,
    cropHeight,
  )
  state.desiredX = clampedDesired.x
  state.desiredY = clampedDesired.y

  // Progressive urgency SmoothDamp pan.
  const edgeRatio = now
    ? Math.max(
        maxOffsetX > 0 ? Math.abs(now.x - state.centerX) / maxOffsetX : 0,
        maxOffsetY > 0 ? Math.abs(now.y - state.centerY) / maxOffsetY : 0,
      )
    : 0
  let effSmoothTimeS = SCREEN_FRAMING_SMOOTH_TIME_S
  if (edgeRatio > FOLLOW_CAMERA_URGENCY_START) {
    const u = clamp01((edgeRatio - FOLLOW_CAMERA_URGENCY_START) / (1 - FOLLOW_CAMERA_URGENCY_START))
    const blend = u * u * (3 - 2 * u)
    const urgentTarget = Math.min(SCREEN_FRAMING_SMOOTH_TIME_S, FOLLOW_CAMERA_URGENCY_MIN_SMOOTH_S)
    effSmoothTimeS =
      SCREEN_FRAMING_SMOOTH_TIME_S + (urgentTarget - SCREEN_FRAMING_SMOOTH_TIME_S) * blend
  }

  const omegaPan = 2 / effSmoothTimeS
  const dampPan =
    1 / (1 + omegaPan * dtS + 0.48 * (omegaPan * dtS) ** 2 + 0.235 * (omegaPan * dtS) ** 3)
  const nextX = smoothDampAxis(
    state.centerX,
    state.desiredX,
    state.velocityX,
    omegaPan,
    dtS,
    dampPan,
  )
  state.centerX = nextX.value
  state.velocityX = nextX.velocity
  const nextY = smoothDampAxis(
    state.centerY,
    state.desiredY,
    state.velocityY,
    omegaPan,
    dtS,
    dampPan,
  )
  state.centerY = nextY.value
  state.velocityY = nextY.velocity

  if (
    state.mode === "locked" &&
    Math.hypot(state.centerX - state.desiredX, state.centerY - state.desiredY) < 0.15 &&
    Math.hypot(state.velocityX, state.velocityY) < 2.0
  ) {
    state.centerX = state.desiredX
    state.centerY = state.desiredY
    state.velocityX = 0
    state.velocityY = 0
  }

  // Velocity-preserving safe-margin containment guarantee.
  if (now) {
    const rawVx = state.prevRawX !== null ? (now.x - state.prevRawX) / dtS : 0
    const rawVy = state.prevRawY !== null ? (now.y - state.prevRawY) / dtS : 0
    const minX = now.x - maxOffsetX
    const maxX = now.x + maxOffsetX
    if (state.centerX < minX) {
      state.centerX = minX
      state.velocityX = Math.max(state.velocityX, rawVx)
    } else if (state.centerX > maxX) {
      state.centerX = maxX
      state.velocityX = Math.min(state.velocityX, rawVx)
    }
    const minY = now.y - maxOffsetY
    const maxY = now.y + maxOffsetY
    if (state.centerY < minY) {
      state.centerY = minY
      state.velocityY = Math.max(state.velocityY, rawVy)
    } else if (state.centerY > maxY) {
      state.centerY = maxY
      state.velocityY = Math.min(state.velocityY, rawVy)
    }
    state.prevRawX = now.x
    state.prevRawY = now.y
  }

  clampCenterToSource(state, sourceSize, cropWidth, cropHeight)
  return { centerX: state.centerX, centerY: state.centerY, cropWidth, cropHeight }
}

// ---------------------------------------------------------------------------
// Plan builder
// ---------------------------------------------------------------------------

export interface BuildScreenFramingPlanInput {
  state: TimelineState
  sourceSize: ScreenSourceSize
  cursorEngine?: CursorEngine | null
  /** Typing event times on the timeline (optional). */
  typingTimesMs?: readonly number[]
  durationMs?: number
}

function normalizeTypingTimes(typingTimesMs: readonly number[] | undefined): number[] | undefined {
  if (!typingTimesMs || typingTimesMs.length === 0) return undefined
  const finite = typingTimesMs.filter((value) => Number.isFinite(value))
  if (finite.length === 0) return undefined
  return [...finite].sort((left, right) => left - right)
}

export function buildScreenFramingPlan(input: BuildScreenFramingPlanInput): ScreenFramingPlan {
  const { state, sourceSize } = input
  if (!isValidSourceSize(sourceSize)) return { windows: [] }
  const settings = resolveScreenFramingSettings(state.canvas)
  if (settings.mode === "off") return { windows: [] }

  const durationMs = Math.max(0, input.durationMs ?? getTotalDuration(state))
  if (durationMs <= 0) return { windows: [] }

  const oracle = createScreenStageOracle(state)
  const positionY = resolvedVideoPositionY(state.canvas)
  const stepCount = Math.max(1, Math.ceil(durationMs / SCREEN_FRAMING_SUBSTEP_MS))
  const progressByStep = new Float64Array(stepCount + 1)
  let firstFill = -1
  let lastFill = -1
  for (let index = 0; index <= stepCount; index++) {
    const timeMs = Math.min(durationMs, index * SCREEN_FRAMING_SUBSTEP_MS)
    const stage = oracle.evaluate(timeMs)
    const progress = resolveScreenFramingProgress(settings, sourceSize, stage)
    progressByStep[index] = progress
    if (progress > SCREEN_FRAMING_FILL_EPSILON) {
      if (firstFill < 0) firstFill = index
      lastFill = index
    }
  }
  if (firstFill < 0) return { windows: [] }

  const cursorEngine = input.cursorEngine ?? null
  const typingTimesMs = normalizeTypingTimes(input.typingTimesMs)
  const intensity = clamp(settings.intensity, 1, 2)
  const follow = createFollowState()
  const raw: RawFramingSample[] = []

  // Pre-sample cursor positions across [firstFill..lastFill] so the pan
  // director can read a zero-phase pre-filtered path and confirm sustained exits
  // while adaptive zoom and containment still inspect raw samples.
  const fillCount = lastFill - firstFill + 1
  const sampledCursors: Array<CursorSample | null> = new Array(fillCount).fill(null)
  const rawPanPoints: Array<{ x: number; y: number } | null> = new Array(fillCount).fill(null)
  let lastRawPoint: { x: number; y: number } | null = null
  for (let offset = 0; offset < fillCount; offset++) {
    const index = firstFill + offset
    const timeMs = Math.min(durationMs, index * SCREEN_FRAMING_SUBSTEP_MS)
    const sample = cursorEngine
      ? sampleFramingCursor(state, timeMs, cursorEngine, sourceSize)
      : null
    sampledCursors[offset] = sample
    if (sample) lastRawPoint = { x: sample.x, y: sample.y }
    rawPanPoints[offset] = lastRawPoint ? { ...lastRawPoint } : null
  }
  const filteredPanPoints = prefilterCursorPath(
    rawPanPoints,
    SCREEN_FRAMING_SUBSTEP_MS,
    FOLLOW_CAMERA_PREFILTER_TAU_MS,
  )

  for (let index = firstFill; index <= lastFill; index++) {
    const offset = index - firstFill
    const timeMs = Math.min(durationMs, index * SCREEN_FRAMING_SUBSTEP_MS)
    const progress = progressByStep[index] ?? 0
    const stage = oracle.evaluate(timeMs)
    const fillAspect = stage.fillSlot.width / Math.max(1, stage.fillSlot.height)
    const baseCrop = coverCropSize(sourceSize, fillAspect)

    const now = sampledCursors[offset]
    const filteredPoint = filteredPanPoints[offset]
    let filteredSpeedPxPerSec = 0
    if (filteredPoint) {
      let lo = Math.max(0, offset - 3)
      let hi = Math.min(fillCount - 1, offset + 3)
      while (lo < offset && !filteredPanPoints[lo]) lo += 1
      while (hi > offset && !filteredPanPoints[hi]) hi -= 1
      if (lo < hi) {
        const pLo = filteredPanPoints[lo]!
        const pHi = filteredPanPoints[hi]!
        const spanS = ((hi - lo) * SCREEN_FRAMING_SUBSTEP_MS) / 1_000
        if (spanS > 0) filteredSpeedPxPerSec = Math.hypot(pHi.x - pLo.x, pHi.y - pLo.y) / spanS
      }
    }

    const step = stepFollowState({
      state: follow,
      timeMs,
      now,
      filteredPoint,
      filteredPoints: filteredPanPoints,
      filteredIndex: offset,
      filteredSpeedPxPerSec,
      progress,
      intensity,
      baseCrop,
      sourceSize,
      typingTimesMs,
    })

    if (progress <= SCREEN_FRAMING_FILL_EPSILON) continue

    const sourceWidth = clamp01(step.cropWidth / sourceSize.width)
    const sourceHeight = clamp01(step.cropHeight / sourceSize.height)
    const sourceX = clamp(
      (step.centerX - step.cropWidth / 2) / sourceSize.width,
      0,
      1 - sourceWidth,
    )
    const sourceY = clamp(
      (step.centerY - step.cropHeight / 2) / sourceSize.height,
      0,
      1 - sourceHeight,
    )
    const fillPose: ScreenFramingPose = {
      source: { x: sourceX, y: sourceY, width: sourceWidth, height: sourceHeight },
      dest: { ...stage.fillSlot },
    }
    let pose: ScreenFramingPose
    if (progress >= FILL_COMPLETE_EPSILON) {
      pose = fillPose
    } else {
      const fitPose = resolveFitPose({ slot: stage.fitSlot, sourceSize, positionY })
      pose = blendScreenFramingPoses(fitPose, fillPose, progress, sourceSize)
    }
    raw.push({
      timeMs,
      progress,
      pose,
      cursor: now ? { x: now.x / sourceSize.width, y: now.y / sourceSize.height } : null,
    })
  }

  const windows = buildWindows(raw, sourceSize)
  const enforced = enforceFrameContainment(windows, raw, {
    state,
    cursorEngine,
    sourceSize,
    canvasFps: state.canvas.fps,
    progressAt: (timeMs) => {
      const index = clamp(Math.round(timeMs / SCREEN_FRAMING_SUBSTEP_MS), 0, stepCount)
      return progressByStep[index] ?? 0
    },
  })
  return { windows: enforced }
}

// ---------------------------------------------------------------------------
// Keyframe simplification
// ---------------------------------------------------------------------------

const FRAMING_CHANNELS = 8

function framingChannels(sample: RawFramingSample, sourceSize: ScreenSourceSize): number[] {
  const { source, dest } = sample.pose
  return [
    source.x * sourceSize.width,
    source.y * sourceSize.height,
    source.width * sourceSize.width,
    source.height * sourceSize.height,
    dest.x,
    dest.y,
    dest.width,
    dest.height,
  ]
}

function framingChannelError(
  channels: readonly number[][],
  times: readonly number[],
  sampleIndex: number,
  startIndex: number,
  endIndex: number,
): number {
  const start = channels[startIndex]
  const end = channels[endIndex]
  const sample = channels[sampleIndex]
  if (!start || !end || !sample) return 0
  const startTime = times[startIndex] ?? 0
  const endTime = times[endIndex] ?? 0
  const time = times[sampleIndex] ?? 0
  const span = Math.max(1e-6, endTime - startTime)
  const alpha = clamp01((time - startTime) / span)
  let error = 0
  for (let channel = 0; channel < FRAMING_CHANNELS; channel++) {
    const expected = lerp(start[channel] ?? 0, end[channel] ?? 0, alpha)
    error = Math.max(error, Math.abs((sample[channel] ?? 0) - expected))
  }
  return error
}

function rdpFramingIndices(
  channels: readonly number[][],
  times: readonly number[],
  startIndex: number,
  endIndex: number,
  tolerancePx: number,
  retained: Set<number>,
): void {
  const stack: Array<[number, number]> = [[startIndex, endIndex]]
  while (stack.length > 0) {
    const [start, end] = stack.pop() ?? [0, 0]
    if (end - start <= 1) continue
    let furthestIndex = -1
    let furthestError = tolerancePx
    for (let index = start + 1; index < end; index++) {
      const error = framingChannelError(channels, times, index, start, end)
      if (error > furthestError) {
        furthestError = error
        furthestIndex = index
      }
    }
    if (furthestIndex < 0) continue
    retained.add(furthestIndex)
    stack.push([start, furthestIndex], [furthestIndex, end])
  }
}

function simplifyFramingIndices(
  channels: readonly number[][],
  times: readonly number[],
  anchors: ReadonlySet<number>,
  tolerancePx: number,
): number[] {
  const sortedAnchors = [...anchors].sort((left, right) => left - right)
  const retained = new Set<number>(sortedAnchors)
  for (let index = 1; index < sortedAnchors.length; index++) {
    rdpFramingIndices(
      channels,
      times,
      sortedAnchors[index - 1] ?? 0,
      sortedAnchors[index] ?? 0,
      tolerancePx,
      retained,
    )
  }
  return [...retained].sort((left, right) => left - right)
}

function sourceRectChannels(sample: RawFramingSample, sourceSize: ScreenSourceSize): number[] {
  const { source } = sample.pose
  return [
    source.x * sourceSize.width,
    source.y * sourceSize.height,
    source.width * sourceSize.width,
    source.height * sourceSize.height,
  ]
}

/**
 * True when the cursor is inside the safe inner zone of the crop, or when the
 * crop is pinned against the matching source edge (near an edge the safe zone
 * is physically unreachable, so the edge wins).
 */
function cursorInsideSafeZone(
  cursor: { x: number; y: number },
  source: NormalizedSourceRect,
): boolean {
  const epsilon = 1e-4
  const marginX = SCREEN_FRAMING_SAFE_MARGIN_RATIO * source.width
  const marginY = SCREEN_FRAMING_SAFE_MARGIN_RATIO * source.height
  const left = source.x
  const right = source.x + source.width
  const top = source.y
  const bottom = source.y + source.height
  const insideX =
    (cursor.x >= left + marginX - epsilon && cursor.x <= right - marginX + epsilon) ||
    (left <= epsilon && cursor.x <= right - marginX + epsilon) ||
    (right >= 1 - epsilon && cursor.x >= left + marginX - epsilon)
  const insideY =
    (cursor.y >= top + marginY - epsilon && cursor.y <= bottom - marginY + epsilon) ||
    (top <= epsilon && cursor.y <= bottom - marginY + epsilon) ||
    (bottom >= 1 - epsilon && cursor.y >= top + marginY - epsilon)
  return insideX && insideY
}

/**
 * Find a raw fill sample whose cursor is outside the safe zone under the
 * linearly-interpolated simplified path. Returns its index, or null.
 */
function findContainmentViolation(
  raw: readonly RawFramingSample[],
  retainedIndices: readonly number[],
  sourceSize: ScreenSourceSize,
): number | null {
  for (let segment = 1; segment < retainedIndices.length; segment++) {
    const startIndex = retainedIndices[segment - 1] ?? 0
    const endIndex = retainedIndices[segment] ?? 0
    const startSample = raw[startIndex]
    const endSample = raw[endIndex]
    if (!startSample || !endSample) continue
    const startChannels = sourceRectChannels(startSample, sourceSize)
    const endChannels = sourceRectChannels(endSample, sourceSize)
    const span = Math.max(1e-6, endSample.timeMs - startSample.timeMs)
    for (let index = startIndex + 1; index < endIndex; index++) {
      const sample = raw[index]
      if (!sample || !sample.cursor || sample.progress < FILL_COMPLETE_EPSILON) continue
      const alpha = clamp01((sample.timeMs - startSample.timeMs) / span)
      const width = lerp(startChannels[2] ?? 0, endChannels[2] ?? 0, alpha) / sourceSize.width
      const height = lerp(startChannels[3] ?? 0, endChannels[3] ?? 0, alpha) / sourceSize.height
      const source: NormalizedSourceRect = {
        x: lerp(startChannels[0] ?? 0, endChannels[0] ?? 0, alpha) / sourceSize.width,
        y: lerp(startChannels[1] ?? 0, endChannels[1] ?? 0, alpha) / sourceSize.height,
        width,
        height,
      }
      if (!cursorInsideSafeZone(sample.cursor, source)) return index
    }
  }
  return null
}

function sampleClass(sample: RawFramingSample): number {
  return sample.progress >= FILL_COMPLETE_EPSILON ? 1 : 0
}

function simplifyFramingRun(
  run: readonly RawFramingSample[],
  sourceSize: ScreenSourceSize,
  tolerancePx: number,
): number[] {
  const count = run.length
  if (count <= 2) return run.map((_, index) => index)
  const channels = run.map((sample) => framingChannels(sample, sourceSize))
  const times = run.map((sample) => sample.timeMs)
  const anchors = new Set<number>([0, count - 1])
  for (let index = 1; index < count; index++) {
    const previous = run[index - 1]
    const current = run[index]
    if (!previous || !current) continue
    if (sampleClass(previous) !== sampleClass(current)) anchors.add(index - 1)
    if (sampleClass(previous) !== sampleClass(current)) anchors.add(index)
  }

  let retained = simplifyFramingIndices(channels, times, anchors, tolerancePx)
  for (let guard = 0; guard < 500; guard++) {
    const violation = findContainmentViolation(run, retained, sourceSize)
    if (violation === null) break
    anchors.add(violation)
    retained = simplifyFramingIndices(channels, times, anchors, tolerancePx)
  }
  return retained
}

function roundFramingKeyframes(
  run: readonly RawFramingSample[],
  retainedIndices: readonly number[],
): ScreenFramingKeyframe[] {
  const keyframes: ScreenFramingKeyframe[] = []
  for (const index of retainedIndices) {
    const sample = run[index]
    if (!sample) continue
    const keyframe: ScreenFramingKeyframe = {
      timeMs: Math.round(sample.timeMs),
      source: { ...sample.pose.source },
      dest: { ...sample.pose.dest },
    }
    const previous = keyframes[keyframes.length - 1]
    if (previous && previous.timeMs === keyframe.timeMs) {
      keyframes[keyframes.length - 1] = keyframe
    } else if (!previous || keyframe.timeMs > previous.timeMs) {
      keyframes.push(keyframe)
    }
  }
  return keyframes
}

function clampSourceRectToCursor(
  source: NormalizedSourceRect,
  cursor: { x: number; y: number },
): NormalizedSourceRect {
  const marginX = SCREEN_FRAMING_SAFE_MARGIN_RATIO * source.width
  const marginY = SCREEN_FRAMING_SAFE_MARGIN_RATIO * source.height
  const nextX = clamp(
    clamp(source.x, cursor.x + marginX - source.width, cursor.x - marginX),
    0,
    Math.max(0, 1 - source.width),
  )
  const nextY = clamp(
    clamp(source.y, cursor.y + marginY - source.height, cursor.y - marginY),
    0,
    Math.max(0, 1 - source.height),
  )
  return { x: nextX, y: nextY, width: source.width, height: source.height }
}

interface EnforceFrameContainmentInput {
  state: TimelineState
  cursorEngine: CursorEngine | null
  sourceSize: ScreenSourceSize
  canvasFps: number
  progressAt: (timeMs: number) => number
}

/**
 * Post-pass over the simplified keyframes: the 120 Hz substep simulation plus
 * the simplification tolerance can leave the cursor a few pixels outside the
 * safe zone between keyframes during very fast moves. Validate at every output
 * frame (and every raw sample) and insert/adjust a corrected keyframe wherever
 * it drifts out. Converges in a couple of passes.
 */
function enforceFrameContainment(
  windows: ScreenFramingWindow[],
  raw: readonly RawFramingSample[],
  input: EnforceFrameContainmentInput,
): ScreenFramingWindow[] {
  const { state, cursorEngine, sourceSize, canvasFps, progressAt } = input
  if (!cursorEngine || windows.length === 0) return windows
  const fps = Math.max(1, Math.round(canvasFps || 30))

  const insertCorrection = (
    keyframes: ScreenFramingKeyframe[],
    timeMs: number,
    cursor: { x: number; y: number },
  ): boolean => {
    const pose = interpolateKeyframes(keyframes, timeMs)
    if (!pose) return false
    if (cursorInsideSafeZone(cursor, pose.source)) return false
    const corrected: ScreenFramingKeyframe = {
      timeMs,
      source: clampSourceRectToCursor(pose.source, cursor),
      dest: { ...pose.dest },
    }
    const existing = keyframes.findIndex((keyframe) => keyframe.timeMs === timeMs)
    if (existing >= 0) {
      const current = keyframes[existing]
      if (
        current &&
        current.source.x === corrected.source.x &&
        current.source.y === corrected.source.y
      ) {
        return false
      }
      keyframes[existing] = corrected
    } else {
      keyframes.push(corrected)
      keyframes.sort((left, right) => left.timeMs - right.timeMs)
    }
    return true
  }

  const result: ScreenFramingWindow[] = []
  for (const window of windows) {
    const keyframes: ScreenFramingKeyframe[] = window.keyframes.map((keyframe) => ({
      timeMs: keyframe.timeMs,
      source: { ...keyframe.source },
      dest: { ...keyframe.dest },
    }))
    const rawSamples = raw.filter((sample) => {
      const rounded = Math.round(sample.timeMs)
      return rounded >= window.startMs && rounded <= window.endMs && sample.cursor
    })

    for (let pass = 0; pass < 200; pass++) {
      let changed = false
      // Output frames.
      const firstFrame = Math.ceil((window.startMs * fps) / 1000)
      const lastFrame = Math.floor((window.endMs * fps) / 1000)
      for (let frame = firstFrame; frame <= lastFrame; frame++) {
        const timeMs = Math.round((frame * 1000) / fps)
        if (timeMs < window.startMs || timeMs > window.endMs) continue
        if (progressAt(timeMs) < FILL_COMPLETE_EPSILON) continue
        const cursor = sampleFramingCursor(state, timeMs, cursorEngine, sourceSize)
        if (!cursor) continue
        const normalized = { x: cursor.x / sourceSize.width, y: cursor.y / sourceSize.height }
        if (insertCorrection(keyframes, timeMs, normalized)) changed = true
      }
      // Raw simulation samples (cover times between output frames).
      for (const sample of rawSamples) {
        if (!sample.cursor) continue
        if (sample.progress < FILL_COMPLETE_EPSILON) continue
        if (insertCorrection(keyframes, Math.round(sample.timeMs), sample.cursor)) changed = true
      }
      if (!changed) break
    }

    const first = keyframes[0]
    const last = keyframes[keyframes.length - 1]
    if (first && last && last.timeMs > first.timeMs) {
      result.push({ ...window, startMs: first.timeMs, endMs: last.timeMs, keyframes })
    }
  }
  return result
}

function buildWindows(
  raw: readonly RawFramingSample[],
  sourceSize: ScreenSourceSize,
): ScreenFramingWindow[] {
  const windows: ScreenFramingWindow[] = []
  if (raw.length === 0) return windows
  const gapThresholdMs = SCREEN_FRAMING_SUBSTEP_MS * 1.5
  let runStart = 0
  for (let index = 1; index <= raw.length; index++) {
    const previous = raw[index - 1]
    const current = raw[index]
    const boundary =
      index === raw.length ||
      (!!previous && !!current && current.timeMs - previous.timeMs > gapThresholdMs)
    if (!boundary) continue
    if (index > runStart) {
      const run = raw.slice(runStart, index)
      const mode: ScreenFramingWindowMode = run.some(
        (sample) =>
          sample.progress > SCREEN_FRAMING_FILL_EPSILON && sample.progress < FILL_COMPLETE_EPSILON,
      )
        ? "transition"
        : "fill"
      const retained = simplifyFramingRun(run, sourceSize, SCREEN_FRAMING_KEYFRAME_TOLERANCE_PX)
      const keyframes = roundFramingKeyframes(run, retained)
      const first = keyframes[0]
      const last = keyframes[keyframes.length - 1]
      if (first && last && keyframes.length >= 2 && last.timeMs > first.timeMs) {
        windows.push({
          startMs: first.timeMs,
          endMs: last.timeMs,
          mode,
          keyframes: keyframes.map((keyframe) => ({
            timeMs: keyframe.timeMs,
            source: { ...keyframe.source },
            dest: { ...keyframe.dest },
          })),
        })
      }
    }
    runStart = index
  }
  return windows
}

// ---------------------------------------------------------------------------
// Evaluation (shared by preview and export)
// ---------------------------------------------------------------------------

function interpolateKeyframes(
  keyframes: readonly ScreenFramingKeyframe[],
  timeMs: number,
): ScreenFramingPose | null {
  const first = keyframes[0]
  const last = keyframes[keyframes.length - 1]
  if (!first || !last) return null
  if (timeMs <= first.timeMs) {
    return { source: { ...first.source }, dest: { ...first.dest } }
  }
  if (timeMs >= last.timeMs) {
    return { source: { ...last.source }, dest: { ...last.dest } }
  }
  let low = 0
  let high = keyframes.length - 1
  while (low + 1 < high) {
    const middle = (low + high) >> 1
    const middleKeyframe = keyframes[middle]
    if (middleKeyframe && middleKeyframe.timeMs <= timeMs) low = middle
    else high = middle
  }
  const left = keyframes[low]
  const right = keyframes[high]
  if (!left || !right) return null
  const span = Math.max(1e-6, right.timeMs - left.timeMs)
  const alpha = clamp01((timeMs - left.timeMs) / span)
  return {
    source: {
      x: lerp(left.source.x, right.source.x, alpha),
      y: lerp(left.source.y, right.source.y, alpha),
      width: lerp(left.source.width, right.source.width, alpha),
      height: lerp(left.source.height, right.source.height, alpha),
    },
    dest: lerpRect(left.dest, right.dest, alpha),
  }
}

/** Evaluate one window's linearly-interpolated pose, clamped to its keyframes. */
export function evaluateScreenFramingWindow(
  window: Pick<ScreenFramingWindow, "keyframes">,
  timeMs: number,
): ScreenFramingPose | null {
  return interpolateKeyframes(window.keyframes, timeMs)
}

/**
 * Evaluate the framing pose for the window covering `timeMs`, or null when the
 * time falls between fill windows (legacy fit placement).
 */
export function evaluateScreenFramingAt(
  windows: readonly Pick<ScreenFramingWindow, "startMs" | "endMs" | "keyframes">[],
  timeMs: number,
): ScreenFramingPose | null {
  if (windows.length === 0) return null
  let low = 0
  let high = windows.length - 1
  let found = -1
  while (low <= high) {
    const middle = (low + high) >> 1
    const window = windows[middle]
    if (window && window.startMs <= timeMs) {
      found = middle
      low = middle + 1
    } else {
      high = middle - 1
    }
  }
  if (found < 0) return null
  const window = windows[found]
  if (!window || timeMs > window.endMs) return null
  return interpolateKeyframes(window.keyframes, timeMs)
}

// ---------------------------------------------------------------------------
// Cached high-level resolution (preview entry point)
// ---------------------------------------------------------------------------

export interface ResolveScreenFramingInput {
  state: TimelineState
  timeMs: number
  sourceSize?: ScreenSourceSize | null
  cursorEngine?: CursorEngine | null
  typingTimesMs?: readonly number[]
  /** Preview-only peek: force the legacy fit pose. */
  forceFit?: boolean
}

const PLAN_CACHE_LIMIT = 8
const planCache = new Map<string, ScreenFramingPlan>()
const objectIds = new WeakMap<object, number>()
let nextObjectId = 1

function objectId(value: object | null | undefined): number {
  if (!value) return 0
  let id = objectIds.get(value)
  if (id === undefined) {
    id = nextObjectId
    nextObjectId += 1
    objectIds.set(value, id)
  }
  return id
}

function typingSignature(typingTimesMs: readonly number[] | undefined): string {
  if (!typingTimesMs || typingTimesMs.length === 0) return ""
  let hash = typingTimesMs.length
  for (const value of typingTimesMs) {
    hash = (hash * 31 + Math.round(value)) | 0
  }
  return `${typingTimesMs.length}:${hash}`
}

interface FramingStateKey {
  signature: string
  durationMs: number
}

const stateKeyCache = new WeakMap<TimelineState, FramingStateKey>()

/**
 * Signature of the timeline state `buildScreenFramingPlan` reads — canvas
 * framing/stage fields, screen/camera/cursor clips and the camera-layout lane.
 * Unrelated edits (captions, annotations, audio, markers …) keep the signature
 * stable, so the follow-camera simulation is reused instead of rebuilt for
 * every timeline change. Cached per state object so playhead ticks stay O(1).
 */
function framingStateKey(state: TimelineState): FramingStateKey {
  const cached = stateKeyCache.get(state)
  if (cached) return cached
  const tracks = state.tracks
    .filter(
      (track) => track.kind === "screen" || track.kind === "camera" || track.kind === "cursor",
    )
    .map((track) => ({ kind: track.kind, muted: track.muted, clips: track.clips }))
  const signature = JSON.stringify({
    canvas: {
      width: state.canvas.width,
      height: state.canvas.height,
      fps: state.canvas.fps,
      padding: state.canvas.padding,
      aspectRatio: state.canvas.aspectRatio,
      videoPositionY: state.canvas.videoPositionY,
      screenFraming: state.canvas.screenFraming ?? null,
      cursorSettings: state.canvas.cursorSettings ?? null,
    },
    tracks,
    cameraLayouts: state.cameraLayouts ?? null,
  })
  const key: FramingStateKey = { signature, durationMs: getTotalDuration(state) }
  stateKeyCache.set(state, key)
  return key
}

/**
 * Cached plan entry point for the preview and the render plan. The cache key
 * hashes the framing-relevant state plus source size, cursor engine and typing
 * times, so timeline edits that do not touch framing reuse the simulated plan.
 */
export function resolveScreenFramingPlan(input: BuildScreenFramingPlanInput): ScreenFramingPlan {
  if (!isValidSourceSize(input.sourceSize)) return { windows: [] }
  const settings = resolveScreenFramingSettings(input.state.canvas)
  if (settings.mode === "off") return { windows: [] }
  const stateKey = framingStateKey(input.state)
  const durationMs = Math.max(0, input.durationMs ?? stateKey.durationMs)
  if (durationMs <= 0) return { windows: [] }
  const key = [
    stateKey.signature,
    `${input.sourceSize.width}x${input.sourceSize.height}`,
    objectId(input.cursorEngine ?? null),
    typingSignature(input.typingTimesMs),
    `d${durationMs}`,
  ].join("|")
  const cached = planCache.get(key)
  if (cached) {
    // Refresh LRU position.
    planCache.delete(key)
    planCache.set(key, cached)
    return cached
  }
  const plan = buildScreenFramingPlan({ ...input, durationMs })
  planCache.set(key, plan)
  if (planCache.size > PLAN_CACHE_LIMIT) {
    const oldest = planCache.keys().next().value
    if (oldest !== undefined) planCache.delete(oldest)
  }
  return plan
}

/**
 * Preview/editor entry point: resolve the framing pose at a timeline time.
 * Uses the exact same keyframe windows the render plan sends to Rust.
 */
export function resolveScreenFraming(input: ResolveScreenFramingInput): ResolvedScreenFraming {
  const { state, timeMs } = input
  const stage = resolveScreenStageAt(state, timeMs)
  const sourceSize = isValidSourceSize(input.sourceSize) ? input.sourceSize : null
  const positionY = resolvedVideoPositionY(state.canvas)
  const fitPose: ScreenFramingPose = sourceSize
    ? resolveFitPose({ slot: stage.fitSlot, sourceSize, positionY })
    : { source: { ...FULL_SOURCE }, dest: { ...stage.fitSlot } }

  if (input.forceFit || !sourceSize) {
    return {
      mode: "fit",
      pose: fitPose,
      progress: 0,
      cameraVisible: stage.cameraVisible,
      fitSlot: stage.fitSlot,
      fillSlot: stage.fillSlot,
    }
  }

  const settings = resolveScreenFramingSettings(state.canvas)
  const progress = resolveScreenFramingProgress(settings, sourceSize, stage)
  if (progress <= SCREEN_FRAMING_FILL_EPSILON) {
    return {
      mode: "fit",
      pose: fitPose,
      progress: 0,
      cameraVisible: stage.cameraVisible,
      fitSlot: stage.fitSlot,
      fillSlot: stage.fillSlot,
    }
  }

  const plan = resolveScreenFramingPlan({
    state,
    sourceSize,
    cursorEngine: input.cursorEngine,
    typingTimesMs: input.typingTimesMs,
  })
  const pose = evaluateScreenFramingAt(plan.windows, timeMs)
  const mode = progress >= FILL_COMPLETE_EPSILON ? "fill" : "transition"
  return {
    mode,
    pose: pose ?? fitPose,
    progress,
    cameraVisible: stage.cameraVisible,
    fitSlot: stage.fitSlot,
    fillSlot: stage.fillSlot,
  }
}

// ---------------------------------------------------------------------------
// Composition helpers
// ---------------------------------------------------------------------------

/** Map a normalized source point (cursor) through a framing pose into canvas px. */
export function mapSourcePointThroughFraming(
  pose: ScreenFramingPose,
  normalizedSourcePoint: { x: number; y: number },
): { x: number; y: number } {
  const safeWidth = Math.max(1e-9, pose.source.width)
  const safeHeight = Math.max(1e-9, pose.source.height)
  const u = (normalizedSourcePoint.x - pose.source.x) / safeWidth
  const v = (normalizedSourcePoint.y - pose.source.y) / safeHeight
  return {
    x: pose.dest.x + u * pose.dest.width,
    y: pose.dest.y + v * pose.dest.height,
  }
}

/**
 * True when a zoom segment is an auto-generated follow-cursor suggestion —
 * the kind smart fill supersedes while it is active. User-created segments
 * (even in follow-cursor mode) carry `source: "manual"`.
 */
export function isAutoGeneratedFollowCursorSegment(segment: {
  mode?: string
  source?: string
}): boolean {
  return segment.mode === "follow-cursor" && segment.source !== "manual"
}

/**
 * True when smart fill holds (or transitions through) the frame at `timeMs`.
 * Callers building zoom shots skip auto-generated follow-cursor segments that
 * overlap those times.
 */
export function isSmartFillCoveringAt(
  windows: readonly Pick<ScreenFramingWindow, "startMs" | "endMs">[],
  timeMs: number,
): boolean {
  return windows.some((window) => timeMs >= window.startMs && timeMs <= window.endMs)
}

/** True when a segment interval overlaps any fill window. */
export function overlapsSmartFillWindow(
  windows: readonly Pick<ScreenFramingWindow, "startMs" | "endMs">[],
  startMs: number,
  endMs: number,
): boolean {
  return windows.some((window) => window.startMs < endMs && window.endMs > startMs)
}

function flattenScreenFramingKeyframe(
  timeMs: number,
  pose: ScreenFramingPose,
): RenderPlanScreenFramingKeyframe {
  return {
    timeMs,
    sourceX: pose.source.x,
    sourceY: pose.source.y,
    sourceWidth: pose.source.width,
    sourceHeight: pose.source.height,
    destX: pose.dest.x,
    destY: pose.dest.y,
    destWidth: pose.dest.width,
    destHeight: pose.dest.height,
  }
}

/**
 * Convert the resolver's nested poses into the flattened render-plan shape.
 * With `range`, windows are clipped to the export range and keyframe times are
 * shifted to range-relative output time (same convention as zoom segments).
 * Returns undefined when there is nothing to fill (legacy fit path).
 */
export function toRenderPlanScreenFraming(
  plan: ScreenFramingPlan,
  options: { range?: { startMs: number; endMs: number } } = {},
): RenderPlanScreenFraming | undefined {
  if (plan.windows.length === 0) return undefined
  const range = options.range
  if (!range) {
    return {
      windows: plan.windows.map((window) => ({
        startMs: window.startMs,
        endMs: window.endMs,
        mode: window.mode,
        keyframes: window.keyframes.map((keyframe) =>
          flattenScreenFramingKeyframe(keyframe.timeMs, keyframe),
        ),
      })),
    }
  }
  const rangeStart = Math.round(range.startMs)
  const rangeEnd = Math.round(range.endMs)
  if (rangeEnd <= rangeStart) return undefined
  const windows: RenderPlanScreenFraming["windows"] = []
  for (const window of plan.windows) {
    const start = Math.max(window.startMs, rangeStart)
    const end = Math.min(window.endMs, rangeEnd)
    if (end - start < 1) continue
    const startPose = evaluateScreenFramingWindow(window, start)
    const endPose = evaluateScreenFramingWindow(window, end)
    if (!startPose || !endPose) continue
    const keyframes: RenderPlanScreenFramingKeyframe[] = []
    const push = (timeMs: number, pose: ScreenFramingPose) => {
      const keyframe = flattenScreenFramingKeyframe(timeMs - rangeStart, pose)
      const previous = keyframes[keyframes.length - 1]
      if (previous && keyframe.timeMs === previous.timeMs) {
        keyframes[keyframes.length - 1] = keyframe
      } else if (!previous || keyframe.timeMs > previous.timeMs) {
        keyframes.push(keyframe)
      }
    }
    push(start, startPose)
    for (const keyframe of window.keyframes) {
      if (keyframe.timeMs > start && keyframe.timeMs < end) {
        push(keyframe.timeMs, { source: keyframe.source, dest: keyframe.dest })
      }
    }
    push(end, endPose)
    const first = keyframes[0]
    const last = keyframes[keyframes.length - 1]
    if (!first || !last || keyframes.length < 2 || last.timeMs <= first.timeMs) continue
    windows.push({
      startMs: first.timeMs,
      endMs: last.timeMs,
      mode: window.mode,
      keyframes,
    })
  }
  return windows.length > 0 ? { windows } : undefined
}
