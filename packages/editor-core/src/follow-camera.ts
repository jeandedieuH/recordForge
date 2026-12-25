import type {
  RenderPlanZoomMotionPlan,
  RenderPlanZoomMotionPoint,
  RenderPlanZoomMotionSegment,
} from "@recordforge/contracts"

/** Fixed camera integration step (120 Hz) for deterministic simulation. */
export const FOLLOW_CAMERA_SUBSTEP_MS = 1_000 / 120
/** Zero-phase pre-filter time constant (ms) applied to the director's target path. */
export const FOLLOW_CAMERA_PREFILTER_TAU_MS = 35
/** Per-axis crop inset the cursor must stay inside while following. */
export const FOLLOW_CAMERA_SAFE_MARGIN_RATIO = 0.08
/** Immediate unlock multiplier on the steady comfort ellipse for decisive sweeps. */
export const FOLLOW_CAMERA_DECISIVE_RATIO = 1.35
/** Off-core click unlock threshold on the comfort ellipse. */
export const FOLLOW_CAMERA_CLICK_UNLOCK_RATIO = 0.75
/** Inner comfort radius ratio where a tracking camera is considered settled. */
export const FOLLOW_CAMERA_SETTLE_RATIO = 0.35
/** Duration (ms) the cursor must stay calm and settled before re-locking. */
export const FOLLOW_CAMERA_SETTLE_DWELL_MS = 160
/** Cursor speed threshold (fraction of crop short side per second) considered calm. */
export const FOLLOW_CAMERA_CALM_SPEED_RATIO = 0.06
/** Normalized distance to safe margin where progressive urgency damping begins. */
export const FOLLOW_CAMERA_URGENCY_START = 0.65
/** Minimum effective smooth time (s) under maximum urgency near the safe margin. */
export const FOLLOW_CAMERA_URGENCY_MIN_SMOOTH_S = 0.08
/** Max normalized comfort distance at the end of ease-in to hold camera steady during zoom-in. */
const FOLLOW_CAMERA_EASE_IN_HOLD_RATIO = 1.15
/** Symmetric speed window half-width in substeps (±3 ≈ ±25 ms at 120 Hz). */
const FOLLOW_CAMERA_SPEED_HALF_STEPS = 3
/** Minimum deadzone ratio that activates pre-filtering, confirmation, and re-locking. */
const FOLLOW_CAMERA_DIRECTOR_MIN_DEADZONE = 0.02

export interface FollowCursorSampleInput {
  x: number
  y: number
  clickEdge: boolean
}

export interface SimulateFollowCameraInput {
  startMs: number
  endMs: number
  initialCenter: { x: number; y: number }
  cropWidth: number
  cropHeight: number
  boundsWidth: number
  boundsHeight: number
  smoothTimeS: number
  deadzoneRatio: number
  confirmMs: number
  safeMarginRatio?: number
  transitionInMs?: number
  transitionOutMs?: number
  sampleCursor: (timeMs: number) => FollowCursorSampleInput | null
}

export interface FollowCameraSimSample {
  /** Timestamp of this substep (clamped to `[startMs, endMs]`). */
  timeMs: number
  /** Clamped camera center in zoom/canvas space. */
  center: { x: number; y: number }
  /** Camera velocity in pixels per millisecond (for C1 Hermite fitting). */
  velocityPxPerMs: { x: number; y: number }
}

function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value))
}

function clamp01(value: number): number {
  return clamp(value, 0, 1)
}

/**
 * Zero-phase bidirectional EMA pre-filter over non-null cursor points so tiny
 * high-frequency twitches never trigger director unlocks or anticipatory pans.
 */
export function prefilterCursorPath(
  rawPoints: ReadonlyArray<{ x: number; y: number } | null>,
  dtMs: number,
  tauMs: number,
): Array<{ x: number; y: number } | null> {
  const count = rawPoints.length
  const output: Array<{ x: number; y: number } | null> = new Array(count).fill(null)
  if (count === 0) return output

  const alpha = tauMs > 0 ? clamp01(1 - Math.exp(-dtMs / tauMs)) : 1
  if (alpha >= 0.999) {
    for (let i = 0; i < count; i++) {
      const point = rawPoints[i]
      output[i] = point ? { x: point.x, y: point.y } : null
    }
    return output
  }

  let runStart = 0
  while (runStart < count) {
    if (rawPoints[runStart] === null) {
      runStart += 1
      continue
    }
    let runEnd = runStart
    while (runEnd + 1 < count && rawPoints[runEnd + 1] !== null) {
      runEnd += 1
    }

    const len = runEnd - runStart + 1
    const fx = new Float64Array(len)
    const fy = new Float64Array(len)
    const first = rawPoints[runStart]!
    fx[0] = first.x
    fy[0] = first.y
    for (let rel = 1; rel < len; rel++) {
      const point = rawPoints[runStart + rel]!
      fx[rel] = fx[rel - 1] + (point.x - fx[rel - 1]) * alpha
      fy[rel] = fy[rel - 1] + (point.y - fy[rel - 1]) * alpha
    }

    let bx = fx[len - 1]
    let by = fy[len - 1]
    output[runEnd] = { x: bx, y: by }
    for (let rel = len - 2; rel >= 0; rel--) {
      bx = bx + (fx[rel] - bx) * alpha
      by = by + (fy[rel] - by) * alpha
      output[runStart + rel] = { x: bx, y: by }
    }

    runStart = runEnd + 1
  }

  return output
}

/**
 * Compute symmetric windowed speed (px/s) over a pre-filtered 120 Hz path.
 */
function computeWindowedSpeed(
  points: ReadonlyArray<{ x: number; y: number } | null>,
  dtMs: number,
): Float64Array {
  const count = points.length
  const speeds = new Float64Array(count)
  if (count <= 1 || dtMs <= 0) return speeds

  for (let i = 0; i < count; i++) {
    if (!points[i]) continue
    let lo = Math.max(0, i - FOLLOW_CAMERA_SPEED_HALF_STEPS)
    let hi = Math.min(count - 1, i + FOLLOW_CAMERA_SPEED_HALF_STEPS)
    while (lo < i && !points[lo]) lo += 1
    while (hi > i && !points[hi]) hi -= 1
    if (lo === hi) continue
    const pLo = points[lo]!
    const pHi = points[hi]!
    const spanS = ((hi - lo) * dtMs) / 1_000
    if (spanS > 0) {
      speeds[i] = Math.hypot(pHi.x - pLo.x, pHi.y - pLo.y) / spanS
    }
  }
  return speeds
}

/**
 * Evaluate one critically-damped SmoothDamp step on a single axis.
 */
export function smoothDampStep(
  current: number,
  target: number,
  velocity: number,
  smoothTimeS: number,
  dtS: number,
): { value: number; velocity: number } {
  const omega = 2 / Math.max(0.01, smoothTimeS)
  const x = omega * dtS
  const exp = 1 / (1 + x + 0.48 * x * x + 0.235 * x * x * x)
  const change = current - target
  const temp = (velocity + omega * change) * dtS
  const nextVelocity = (velocity - omega * temp) * exp
  const nextValue = target + (change + temp) * exp
  return { value: nextValue, velocity: nextVelocity }
}

/**
 * Deterministic calm follow-camera simulation using a two-state hysteresis
 * director (`locked` <-> `tracking`) and a critically-damped fluid-head spring.
 *
 * Inside the central comfort zone the camera remains completely locked at 0 px
 * velocity. It only unlocks when the cursor makes a sustained exit, a decisive
 * sweep, an off-core click, or approaches the safe margin. Once the cursor
 * slows and settles near the new center, the camera re-locks cleanly.
 */
export function simulateFollowCamera(input: SimulateFollowCameraInput): FollowCameraSimSample[] {
  const startMs = input.startMs
  const endMs = Math.max(startMs + 1, input.endMs)
  const durationMs = endMs - startMs
  const cropWidth = Math.max(1, input.cropWidth)
  const cropHeight = Math.max(1, input.cropHeight)
  const boundsWidth = Math.max(cropWidth, input.boundsWidth)
  const boundsHeight = Math.max(cropHeight, input.boundsHeight)
  const halfCropW = cropWidth / 2
  const halfCropH = cropHeight / 2
  const safeMarginRatio = clamp(input.safeMarginRatio ?? FOLLOW_CAMERA_SAFE_MARGIN_RATIO, 0, 0.45)
  const safeHalfW = Math.max(1, halfCropW * (1 - 2 * safeMarginRatio))
  const safeHalfH = Math.max(1, halfCropH * (1 - 2 * safeMarginRatio))
  const deadzoneRatio = clamp(input.deadzoneRatio, 0, 0.45)
  const useDirector = deadzoneRatio > FOLLOW_CAMERA_DIRECTOR_MIN_DEADZONE
  const smoothTimeS = Math.max(0.05, input.smoothTimeS)
  const dtMs = FOLLOW_CAMERA_SUBSTEP_MS
  const stepCount = Math.max(1, Math.ceil(durationMs / dtMs))

  const clampCenter = (x: number, y: number): { x: number; y: number } => ({
    x: clamp(x, halfCropW, Math.max(halfCropW, boundsWidth - halfCropW)),
    y: clamp(y, halfCropH, Math.max(halfCropH, boundsHeight - halfCropH)),
  })

  const comfortRx = deadzoneRatio * cropWidth
  const comfortRy = deadzoneRatio * cropHeight
  const comfortDistance = (
    point: { x: number; y: number },
    center: { x: number; y: number },
  ): number => {
    if (comfortRx <= 1e-6 || comfortRy <= 1e-6) {
      return Math.hypot(point.x - center.x, point.y - center.y) > 1e-6
        ? Number.POSITIVE_INFINITY
        : 0
    }
    return Math.hypot((point.x - center.x) / comfortRx, (point.y - center.y) / comfortRy)
  }

  // Step 1: Pre-sample raw cursor positions (carrying forward across hidden gaps).
  const times = new Float64Array(stepCount + 1)
  const rawPoints: Array<{ x: number; y: number } | null> = new Array(stepCount + 1).fill(null)
  const clickEdges = new Uint8Array(stepCount + 1)
  let lastRaw: { x: number; y: number } | null = null
  for (let i = 0; i <= stepCount; i++) {
    const timeMs = i === stepCount ? endMs : Math.min(endMs, startMs + i * dtMs)
    times[i] = timeMs
    const sample = input.sampleCursor(timeMs)
    if (sample) {
      lastRaw = { x: sample.x, y: sample.y }
      if (sample.clickEdge) clickEdges[i] = 1
    }
    rawPoints[i] = lastRaw ? { ...lastRaw } : null
  }

  // Step 2: Zero-phase pre-filter for the director (tiny explicit deadzones bypass).
  const filteredPoints = useDirector
    ? prefilterCursorPath(rawPoints, dtMs, FOLLOW_CAMERA_PREFILTER_TAU_MS)
    : rawPoints

  // Step 3: Windowed speed for calm re-lock detection.
  const cursorSpeed = computeWindowedSpeed(filteredPoints, dtMs)
  const calmSpeedPxPerSec = FOLLOW_CAMERA_CALM_SPEED_RATIO * Math.min(cropWidth, cropHeight)
  const effectiveConfirmSteps = useDirector ? Math.max(0, Math.round(input.confirmMs / dtMs)) : 0
  const settleSteps = Math.max(1, Math.round(FOLLOW_CAMERA_SETTLE_DWELL_MS / dtMs))

  // Step 4: Transition guards matching resolveZoomTransform clamping rules.
  let transInMs = clamp(input.transitionInMs ?? 0, 0, durationMs)
  let transOutMs = clamp(input.transitionOutMs ?? 0, 0, durationMs)
  if (transInMs + transOutMs > durationMs) {
    transInMs = durationMs / 2
    transOutMs = durationMs - transInMs
  }
  const easeInEndIndex = transInMs > 0 ? Math.min(stepCount, Math.round(transInMs / dtMs)) : 0
  const easeOutStartIndex =
    transOutMs > 0 ? Math.max(0, Math.round((durationMs - transOutMs) / dtMs)) : stepCount + 1

  const initialCamera = clampCenter(input.initialCenter.x, input.initialCenter.y)
  const easeInTarget = easeInEndIndex > 0 ? filteredPoints[easeInEndIndex] : null
  // Hold steady during ease-in when the cursor arrives near the authored target
  // (prevents Smart Zoom approach-path whips while letting manual segments
  // whose cursor starts far away still glide onto the pointer).
  const holdDuringEaseIn =
    useDirector &&
    easeInEndIndex > 0 &&
    easeInTarget !== null &&
    comfortDistance(easeInTarget, initialCamera) <= FOLLOW_CAMERA_EASE_IN_HOLD_RATIO

  let cameraX = initialCamera.x
  let cameraY = initialCamera.y
  let desiredX = initialCamera.x
  let desiredY = initialCamera.y
  let velocityX = 0
  let velocityY = 0
  let mode: "locked" | "tracking" = "locked"
  let calmSteps = 0

  const samples: FollowCameraSimSample[] = new Array(stepCount + 1)
  samples[0] = {
    timeMs: times[0],
    center: { x: cameraX, y: cameraY },
    velocityPxPerMs: { x: 0, y: 0 },
  }

  for (let i = 1; i <= stepCount; i++) {
    const stepDtMs = Math.max(1e-3, times[i] - times[i - 1])
    const stepDtS = stepDtMs / 1_000
    const inEaseInHold = holdDuringEaseIn && i <= easeInEndIndex
    const inEaseOut = useDirector && i >= easeOutStartIndex
    const filt = filteredPoints[i]
    const raw = rawPoints[i]
    const prevRaw = rawPoints[i - 1]

    if (filt) {
      if (mode === "locked") {
        if (!inEaseInHold && !inEaseOut) {
          const d = comfortDistance(filt, { x: desiredX, y: desiredY })
          const outsideSafeMargin =
            raw !== null &&
            (Math.abs(raw.x - cameraX) > safeHalfW || Math.abs(raw.y - cameraY) > safeHalfH)
          const decisive = !useDirector || d > FOLLOW_CAMERA_DECISIVE_RATIO || outsideSafeMargin
          const offCoreClick =
            clickEdges[i] === 1 && deadzoneRatio >= 0.08 && d > FOLLOW_CAMERA_CLICK_UNLOCK_RATIO

          let sustained = false
          if (useDirector && !decisive && !offCoreClick && d > 1.0) {
            const lookEnd = Math.min(stepCount, i + effectiveConfirmSteps)
            const available = stepCount - i
            const enoughWindow =
              effectiveConfirmSteps === 0 ||
              available >= effectiveConfirmSteps ||
              available >= Math.ceil(effectiveConfirmSteps * 0.5) ||
              d > 1.15
            if (enoughWindow) {
              sustained = true
              for (let k = i; k <= lookEnd; k++) {
                const future = filteredPoints[k]
                if (!future || comfortDistance(future, { x: desiredX, y: desiredY }) <= 1.0) {
                  sustained = false
                  break
                }
              }
            }
          }

          if ((decisive && d > (useDirector ? 0 : 1.0)) || offCoreClick || sustained) {
            mode = "tracking"
            calmSteps = 0
            const clamped = clampCenter(filt.x, filt.y)
            desiredX = clamped.x
            desiredY = clamped.y
          }
        }
      } else if (inEaseOut) {
        const clamped = clampCenter(desiredX, desiredY)
        desiredX = clamped.x
        desiredY = clamped.y
        mode = "locked"
        calmSteps = 0
      } else {
        const clamped = clampCenter(filt.x, filt.y)
        desiredX = clamped.x
        desiredY = clamped.y
        if (useDirector) {
          const dTarget = comfortDistance(clamped, { x: cameraX, y: cameraY })
          if (cursorSpeed[i] <= calmSpeedPxPerSec && dTarget <= FOLLOW_CAMERA_SETTLE_RATIO) {
            calmSteps += 1
            if (calmSteps >= settleSteps) {
              desiredX = clamped.x
              desiredY = clamped.y
              mode = "locked"
              calmSteps = 0
            }
          } else {
            calmSteps = 0
          }
        }
      }
    }

    // Progressive urgency damping keeps fast sweeps smooth while preventing
    // the cursor from escaping the safe margin.
    const edgeRatio = raw
      ? Math.max(Math.abs(raw.x - cameraX) / safeHalfW, Math.abs(raw.y - cameraY) / safeHalfH)
      : 0
    let effSmoothTimeS = smoothTimeS
    if (edgeRatio > FOLLOW_CAMERA_URGENCY_START) {
      const u = clamp01(
        (edgeRatio - FOLLOW_CAMERA_URGENCY_START) / (1 - FOLLOW_CAMERA_URGENCY_START),
      )
      const blend = u * u * (3 - 2 * u)
      const urgentTarget = Math.min(smoothTimeS, FOLLOW_CAMERA_URGENCY_MIN_SMOOTH_S)
      effSmoothTimeS = smoothTimeS + (urgentTarget - smoothTimeS) * blend
    }

    const nextX = smoothDampStep(cameraX, desiredX, velocityX, effSmoothTimeS, stepDtS)
    cameraX = nextX.value
    velocityX = nextX.velocity
    const nextY = smoothDampStep(cameraY, desiredY, velocityY, effSmoothTimeS, stepDtS)
    cameraY = nextY.value
    velocityY = nextY.velocity

    // Micro-settle snap so locked frames stay mathematically static.
    if (
      mode === "locked" &&
      Math.hypot(cameraX - desiredX, cameraY - desiredY) < 0.15 &&
      Math.hypot(velocityX, velocityY) < 2.0
    ) {
      cameraX = desiredX
      cameraY = desiredY
      velocityX = 0
      velocityY = 0
    }

    // Velocity-preserving safe-margin containment.
    if (raw && !inEaseInHold) {
      const rawVx = prevRaw ? (raw.x - prevRaw.x) / stepDtS : 0
      const rawVy = prevRaw ? (raw.y - prevRaw.y) / stepDtS : 0
      const minX = raw.x - safeHalfW
      const maxX = raw.x + safeHalfW
      if (cameraX < minX) {
        cameraX = minX
        velocityX = Math.max(velocityX, rawVx)
      } else if (cameraX > maxX) {
        cameraX = maxX
        velocityX = Math.min(velocityX, rawVx)
      }
      const minY = raw.y - safeHalfH
      const maxY = raw.y + safeHalfH
      if (cameraY < minY) {
        cameraY = minY
        velocityY = Math.max(velocityY, rawVy)
      } else if (cameraY > maxY) {
        cameraY = maxY
        velocityY = Math.min(velocityY, rawVy)
      }
    }

    // Canvas boundary clamp zeros outward velocity so wall contact never drifts.
    const minBoundX = halfCropW
    const maxBoundX = Math.max(halfCropW, boundsWidth - halfCropW)
    if (cameraX <= minBoundX) {
      cameraX = minBoundX
      if (velocityX < 0) velocityX = 0
    } else if (cameraX >= maxBoundX) {
      cameraX = maxBoundX
      if (velocityX > 0) velocityX = 0
    }
    const minBoundY = halfCropH
    const maxBoundY = Math.max(halfCropH, boundsHeight - halfCropH)
    if (cameraY <= minBoundY) {
      cameraY = minBoundY
      if (velocityY < 0) velocityY = 0
    } else if (cameraY >= maxBoundY) {
      cameraY = maxBoundY
      if (velocityY > 0) velocityY = 0
    }

    samples[i] = {
      timeMs: times[i],
      center: { x: cameraX, y: cameraY },
      velocityPxPerMs: { x: velocityX / 1_000, y: velocityY / 1_000 },
    }
  }

  return samples
}

function evalCubic(
  segment: Pick<RenderPlanZoomMotionSegment, "start" | "control1" | "control2" | "end">,
  u: number,
): RenderPlanZoomMotionPoint {
  const inv = 1 - u
  const inv2 = inv * inv
  const u2 = u * u
  return {
    x:
      inv2 * inv * segment.start.x +
      3 * inv2 * u * segment.control1.x +
      3 * inv * u2 * segment.control2.x +
      u2 * u * segment.end.x,
    y:
      inv2 * inv * segment.start.y +
      3 * inv2 * u * segment.control1.y +
      3 * inv * u2 * segment.control2.y +
      u2 * u * segment.end.y,
  }
}

function clampControlToBounds(
  point: RenderPlanZoomMotionPoint,
  minX: number,
  maxX: number,
  minY: number,
  maxY: number,
): RenderPlanZoomMotionPoint {
  return {
    x: clamp(point.x, minX, maxX),
    y: clamp(point.y, minY, maxY),
  }
}

function isStaticSample(sample: FollowCameraSimSample, anchor: { x: number; y: number }): boolean {
  return (
    Math.hypot(sample.center.x - anchor.x, sample.center.y - anchor.y) <= 1e-4 &&
    Math.hypot(sample.velocityPxPerMs.x, sample.velocityPxPerMs.y) <= 1e-4
  )
}

/**
 * Fit a C1-continuous cubic Bézier motion plan directly from the simulated
 * 120 Hz camera positions and velocities. Static holds compress to a single
 * exact constant segment; moving spans split adaptively at the worst error
 * point while preserving real endpoint velocities (no corner kinks).
 */
export function fitFollowCursorMotionPlan(
  samples: ReadonlyArray<FollowCameraSimSample>,
  options: {
    tolerancePx: number
    minX: number
    maxX: number
    minY: number
    maxY: number
    timeOffsetMs?: number
  },
): RenderPlanZoomMotionPlan | undefined {
  if (samples.length < 2) return undefined

  const tolerancePx = Math.max(0.25, options.tolerancePx)
  const timeOffsetMs = Number.isFinite(options.timeOffsetMs) ? (options.timeOffsetMs ?? 0) : 0
  const rawSegments: Array<{
    startMs: number
    endMs: number
    start: RenderPlanZoomMotionPoint
    control1: RenderPlanZoomMotionPoint
    control2: RenderPlanZoomMotionPoint
    end: RenderPlanZoomMotionPoint
  }> = []

  // Partition into alternating static holds and moving runs.
  const runs: Array<{ start: number; end: number; isStatic: boolean }> = []
  let cursor = 0
  while (cursor < samples.length - 1) {
    const startCenter = samples[cursor].center
    const staticHere =
      isStaticSample(samples[cursor], startCenter) &&
      isStaticSample(samples[cursor + 1], startCenter)
    let end = cursor + 1
    if (staticHere) {
      while (end + 1 < samples.length && isStaticSample(samples[end + 1], startCenter)) {
        end += 1
      }
    } else {
      while (end + 1 < samples.length) {
        const nextIsStatic =
          isStaticSample(samples[end], samples[end].center) &&
          isStaticSample(samples[end + 1], samples[end].center)
        if (nextIsStatic) break
        end += 1
      }
    }
    runs.push({ start: cursor, end, isStatic: staticHere })
    cursor = end
  }

  for (let runIdx = 0; runIdx < runs.length; runIdx++) {
    const run = runs[runIdx]
    if (run.isStatic) {
      const point = { ...samples[run.start].center }
      rawSegments.push({
        startMs: samples[run.start].timeMs,
        endMs: samples[run.end].timeMs,
        start: point,
        control1: { ...point },
        control2: { ...point },
        end: { ...point },
      })
      continue
    }

    const prevStatic = runIdx > 0 && runs[runIdx - 1].isStatic
    const nextStatic = runIdx + 1 < runs.length && runs[runIdx + 1].isStatic

    const stack: Array<[number, number]> = [[run.start, run.end]]
    const runSegs: typeof rawSegments = []
    while (stack.length > 0) {
      const [a, b] = stack.pop()!
      const sA = samples[a]
      const sB = samples[b]
      const dt = Math.max(1e-6, sB.timeMs - sA.timeMs)
      const vA = prevStatic && a === run.start ? { x: 0, y: 0 } : sA.velocityPxPerMs
      const vB = nextStatic && b === run.end ? { x: 0, y: 0 } : sB.velocityPxPerMs
      const control1 = clampControlToBounds(
        { x: sA.center.x + (vA.x * dt) / 3, y: sA.center.y + (vA.y * dt) / 3 },
        options.minX,
        options.maxX,
        options.minY,
        options.maxY,
      )
      const control2 = clampControlToBounds(
        { x: sB.center.x - (vB.x * dt) / 3, y: sB.center.y - (vB.y * dt) / 3 },
        options.minX,
        options.maxX,
        options.minY,
        options.maxY,
      )
      const candidate = {
        startMs: sA.timeMs,
        endMs: sB.timeMs,
        start: { ...sA.center },
        control1,
        control2,
        end: { ...sB.center },
      }

      let worstIndex = -1
      let worstError = tolerancePx
      if (b - a > 1) {
        for (let k = a + 1; k < b; k++) {
          const u = clamp01((samples[k].timeMs - sA.timeMs) / dt)
          const pt = evalCubic(candidate, u)
          const err = Math.hypot(pt.x - samples[k].center.x, pt.y - samples[k].center.y)
          if (err > worstError) {
            worstError = err
            worstIndex = k
          }
        }
      }

      if (worstIndex < 0) {
        runSegs.push(candidate)
      } else {
        // Push right half first so left half is processed first (sorted order).
        stack.push([worstIndex, b], [a, worstIndex])
      }
    }

    for (const seg of runSegs) rawSegments.push(seg)
  }

  // Round timestamps to integers while preserving contiguous boundaries and
  // dropping any sub-millisecond degenerate spans.
  const segments: RenderPlanZoomMotionSegment[] = []
  for (const seg of rawSegments) {
    const startMs =
      segments.length > 0
        ? segments[segments.length - 1].endMs
        : Math.round(seg.startMs - timeOffsetMs)
    const endMs = Math.round(seg.endMs - timeOffsetMs)
    if (endMs <= startMs) {
      if (segments.length > 0) {
        segments[segments.length - 1].end = { ...seg.end }
      }
      continue
    }
    segments.push({
      startMs,
      endMs,
      start: seg.start,
      control1: seg.control1,
      control2: seg.control2,
      end: seg.end,
    })
  }

  if (segments.length === 0) return undefined

  return {
    version: 1,
    kind: "cubic-bezier",
    segments,
  }
}
