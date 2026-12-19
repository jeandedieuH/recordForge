import { useEffect, useMemo } from "react"
import type { CursorTelemetryFile, ManualZoomSegment, TimelineState } from "@recordforge/contracts"
import {
  createUpdateZoomSegmentCommand,
  findLoupeAtTime,
  resolveCameraShots,
  resolveCursorMotionBlurSamples,
  resolveLoupeAt,
  resolvePreviewComposition,
  resolveScreenMotionBlurStrip,
  zoomTransformToCss,
} from "@recordforge/editor-core"
import {
  fitCursorPoint,
  getCursorPointAtTimelineTime,
  mapCursorPointThroughZoom,
  type CursorEngine,
} from "@recordforge/cursor-core"
import { LoupeOverlay } from "./loupe-overlay"
import { ScreenMotionBlurOverlay } from "./screen-motion-blur-overlay"
import { CustomCursorOverlay } from "../cursor"
import { ZoomCanvasOverlay } from "./zoom-canvas-overlay"
import { usePlayheadMs } from "../timeline/use-playback-state"

export interface PlaybackVideoBounds {
  left: number
  top: number
  width: number
  height: number
  scale: number
  /** CSS px per canvas px (falls back to `scale` for legacy callers). */
  canvasScale?: number
}

interface PlaybackOverlaysProps {
  timeline: TimelineState
  cursorEngine: CursorEngine | null
  cursorTelemetry: CursorTelemetryFile | null
  /** Wrapper around the screen's A/B video slots (the zoom transform target). */
  surfaceRef: React.RefObject<HTMLDivElement | null>
  /** Smart fill: crop clip + framing pose wrappers inside `surfaceRef`. */
  clipRef: React.RefObject<HTMLDivElement | null>
  framingRef: React.RefObject<HTMLDivElement | null>
  /** Native screen recording dimensions (smart fill aspect + pose mapping). */
  screenSourceSize?: { width: number; height: number } | null
  /** Hold-to-peek: force the legacy fit framing (full uncropped recording). */
  forceFitFraming?: boolean
  /** Keystroke event times on the timeline (smart fill typing activity). */
  typingTimesMs?: readonly number[]
  videoBounds: PlaybackVideoBounds
  isZoomFraming: boolean
  selectedZoomSegment: ManualZoomSegment | null
  borderRadius?: number | string
  onUpdateZoomTarget: (
    segmentId: string,
    update: Parameters<typeof createUpdateZoomSegmentCommand>[1],
    options?: { phase?: "draft" | "commit" | "cancel" },
  ) => void
}

/**
 * Playhead-driven overlay layer for the monitor stack. Subscribing to the
 * playhead here (instead of the parent TimelineView) bounds every video-frame
 * re-render to this small subtree, and the screen's zoom transform is written
 * straight to the video element's style so it never passes through React at
 * all during playback.
 */
const EMPTY_TYPING_TIMES: readonly number[] = []

export function PlaybackOverlays({
  timeline,
  cursorEngine,
  cursorTelemetry,
  surfaceRef,
  clipRef,
  framingRef,
  screenSourceSize,
  forceFitFraming = false,
  typingTimesMs = EMPTY_TYPING_TIMES,
  videoBounds,
  isZoomFraming,
  selectedZoomSegment,
  borderRadius,
  onUpdateZoomTarget,
}: PlaybackOverlaysProps) {
  const playheadMs = usePlayheadMs()

  const composition = useMemo(
    () =>
      resolvePreviewComposition(timeline, playheadMs, {
        cursorEngine,
        sourceSize: screenSourceSize,
        typingTimesMs,
        forceFitFraming,
      }),
    [cursorEngine, timeline, playheadMs, screenSourceSize, typingTimesMs, forceFitFraming],
  )

  const cssZoomTransform = useMemo(
    () =>
      composition?.screen.zoomTransform
        ? zoomTransformToCss(composition.screen.zoomTransform, timeline.canvas, {
            width: videoBounds.width,
            height: videoBounds.height,
          })
        : undefined,
    [composition?.screen.zoomTransform, timeline.canvas, videoBounds],
  )

  // Imperative transform on the slot wrapper: neither <video> element carries a
  // transform in its React style, so writes here survive both parent re-renders
  // and the A/B slot swap at a cut.
  useEffect(() => {
    const surface = surfaceRef.current
    if (!surface) return
    const css = isZoomFraming ? undefined : cssZoomTransform
    surface.style.transform = css ?? ""
    surface.style.transformOrigin = "0 0"
    surface.style.willChange = css ? "transform" : ""

    return () => {
      surface.style.transform = ""
      surface.style.willChange = ""
    }
  }, [cssZoomTransform, isZoomFraming, surfaceRef])

  // Smart fill: position the crop clip at the framing destination and map the
  // video through the source crop. Legacy fit keeps the plain surface.
  const screenFraming = composition?.screen.framing
  useEffect(() => {
    const clip = clipRef.current
    const framingEl = framingRef.current
    if (!clip || !framingEl) return
    if (!screenFraming || screenFraming.mode === "fit" || !screenSourceSize) {
      clip.style.left = "0px"
      clip.style.top = "0px"
      clip.style.width = "100%"
      clip.style.height = "100%"
      framingEl.style.transform = ""
      return
    }
    const cssPerCanvas = Math.max(1e-4, videoBounds.canvasScale ?? videoBounds.scale)
    const originX = videoBounds.left / cssPerCanvas
    const originY = videoBounds.top / cssPerCanvas
    const { source, dest } = screenFraming.pose
    const boxW = Math.max(1, dest.width * cssPerCanvas)
    const boxH = Math.max(1, dest.height * cssPerCanvas)
    clip.style.left = `${(dest.x - originX) * cssPerCanvas}px`
    clip.style.top = `${(dest.y - originY) * cssPerCanvas}px`
    clip.style.width = `${boxW}px`
    clip.style.height = `${boxH}px`
    // Base `object-contain` image box inside the clip, mapped so the selected
    // source sub-rect fills the clip exactly.
    const baseScale = Math.min(boxW / screenSourceSize.width, boxH / screenSourceSize.height)
    const imageWidth = screenSourceSize.width * baseScale
    const x0 = (boxW - imageWidth) / 2
    const y0 = (boxH - screenSourceSize.height * baseScale) / 2
    const fullWidth = boxW / Math.max(1e-6, source.width)
    const scale = fullWidth / Math.max(1e-6, imageWidth)
    const translateX = -(source.x / Math.max(1e-6, source.width)) * boxW - x0 * scale
    const translateY = -(source.y / Math.max(1e-6, source.height)) * boxH - y0 * scale
    framingEl.style.transform = `matrix(${scale}, 0, 0, ${scale}, ${translateX}, ${translateY})`
  }, [screenFraming, screenSourceSize, videoBounds, clipRef, framingRef])

  const framingActive = screenFraming !== undefined && screenFraming.mode !== "fit"

  // Real-time GPU shutter-strip motion blur for zoom & pan: deterministic at
  // any timestamp so paused frames, scrubbing, and playback all match export.
  const blurSetting = timeline.canvas.motionBlur
  const screenBlurEnabled = useMemo(() => {
    if (!blurSetting?.enabled) return false
    if ((blurSetting.zoom ?? 0) <= 0 && (blurSetting.pan ?? 0) <= 0) return false
    return resolveCameraShots(timeline, cursorEngine).length > 0
  }, [blurSetting, timeline, cursorEngine])

  const framingPose = framingActive ? screenFraming.pose : null

  const screenMotionBlurStrip = useMemo(() => {
    if (!screenBlurEnabled || isZoomFraming || !composition?.screen.active) return null
    return resolveScreenMotionBlurStrip(
      timeline,
      playheadMs,
      { width: videoBounds.width, height: videoBounds.height },
      cursorEngine,
      { framingPose },
    )
  }, [
    screenBlurEnabled,
    isZoomFraming,
    framingPose,
    composition?.screen.active,
    timeline,
    playheadMs,
    videoBounds.width,
    videoBounds.height,
    cursorEngine,
  ])

  const cursorMotionBlurSamples = useMemo(() => {
    if (!blurSetting?.enabled || (blurSetting.cursor ?? 0) <= 0) return undefined
    if (!composition?.cursor.active || !cursorEngine) return undefined
    const samples = resolveCursorMotionBlurSamples(
      timeline,
      playheadMs,
      cursorEngine,
      { width: videoBounds.width, height: videoBounds.height },
      { isZoomFraming, framingPose },
    )
    return samples.length > 1 ? samples : undefined
  }, [
    blurSetting,
    framingPose,
    composition?.cursor.active,
    cursorEngine,
    timeline,
    playheadMs,
    videoBounds.width,
    videoBounds.height,
    isZoomFraming,
  ])

  const canvasScale = Math.max(0.0001, videoBounds.canvasScale ?? videoBounds.scale)
  const screenRect = useMemo(
    () => ({
      x: videoBounds.left / canvasScale,
      y: videoBounds.top / canvasScale,
      width: videoBounds.width / canvasScale,
      height: videoBounds.height / canvasScale,
    }),
    [videoBounds.left, videoBounds.top, videoBounds.width, videoBounds.height, canvasScale],
  )

  const cursorPointAtPlayhead = useMemo(() => {
    if (composition?.cursor.zoomSpacePoint) return composition.cursor.zoomSpacePoint
    return getCursorPointAtTimelineTime(timeline, playheadMs, cursorTelemetry, cursorEngine)
  }, [composition?.cursor.zoomSpacePoint, timeline, playheadMs, cursorTelemetry, cursorEngine])

  // Displayed cursor tip in canvas pixels (after any active frame zoom) so a
  // Glass Loupe riding the cursor tracks the visible pointer while still
  // magnifying the unzoomed screen point underneath it — matching export.
  const displayCursorPoint = useMemo(() => {
    if (!cursorPointAtPlayhead) return null
    const activeZoom = isZoomFraming ? null : composition?.screen.zoomTransform
    if (framingActive) {
      // Smart fill: `cursorPointAtPlayhead` is already in canvas pixels (mapped
      // through the framing pose) and the surface spans the canvas, so only the
      // canvas-space zoom crop remains to apply.
      const canvasPoint = mapCursorPointThroughZoom(
        cursorPointAtPlayhead,
        { width: timeline.canvas.width, height: timeline.canvas.height },
        { width: timeline.canvas.width, height: timeline.canvas.height },
        activeZoom,
      )
      return { x: canvasPoint.x, y: canvasPoint.y }
    }
    const localPoint =
      composition?.cursor.frame && cursorTelemetry
        ? fitCursorPoint(
            { x: composition.cursor.frame.sourceX, y: composition.cursor.frame.sourceY },
            cursorTelemetry,
            screenRect.width,
            screenRect.height,
          )
        : {
            x: (cursorPointAtPlayhead.x / Math.max(1, timeline.canvas.width)) * screenRect.width,
            y: (cursorPointAtPlayhead.y / Math.max(1, timeline.canvas.height)) * screenRect.height,
          }
    const mapped = activeZoom
      ? mapCursorPointThroughZoom(localPoint, screenRect, timeline.canvas, activeZoom)
      : localPoint
    return {
      x: screenRect.x + mapped.x,
      y: screenRect.y + mapped.y,
    }
  }, [
    cursorPointAtPlayhead,
    framingActive,
    isZoomFraming,
    composition?.screen.zoomTransform,
    composition?.cursor.frame,
    cursorTelemetry,
    screenRect,
    timeline.canvas,
  ])

  // Resolve the lens pose once so the overlay and the cursor-suppression
  // decision share it: while a loupe rides the cursor, the drawn pointer
  // hides under the glass (matching the export's lens → cursor order).
  const loupePose = useMemo(() => {
    const segment = findLoupeAtTime(timeline, playheadMs)
    return segment
      ? resolveLoupeAt(segment, timeline, playheadMs, cursorEngine, cursorPointAtPlayhead, {
          screenRect,
          displayCursorPoint,
        })
      : null
  }, [timeline, playheadMs, cursorEngine, cursorPointAtPlayhead, screenRect, displayCursorPoint])

  return (
    <>
      {/* Screen zoom/pan motion blur — sits directly above the screen video
          (z-[2]) and below Glass Loupe (z-[6]) and cursor (z-10). */}
      <ScreenMotionBlurOverlay
        enabled={screenBlurEnabled && !isZoomFraming}
        strip={screenMotionBlurStrip}
        surfaceRef={surfaceRef}
        videoBounds={videoBounds}
        framing={
          framingPose
            ? {
                pose: framingPose,
                canvasWidth: timeline.canvas.width,
                canvasHeight: timeline.canvas.height,
              }
            : null
        }
        borderRadius={borderRadius}
      />
      {/* Glass Loupe: the lens floats over the screen but under the cursor
          (z-10 below) — the export's screen → lens → cursor order. */}
      <LoupeOverlay
        pose={loupePose}
        surfaceRef={surfaceRef}
        videoBounds={videoBounds}
        canvasWidth={timeline.canvas.width}
        canvasHeight={timeline.canvas.height}
      />
      {composition?.cursor.active &&
      composition.cursor.frame &&
      cursorTelemetry &&
      !(loupePose?.visible && loupePose.following) ? (
        <CustomCursorOverlay
          frame={composition.cursor.frame}
          cursorSettings={composition.cursor.settings}
          telemetry={cursorTelemetry}
          containerWidth={videoBounds.width}
          containerHeight={videoBounds.height}
          canvasWidth={timeline.canvas.width}
          canvasHeight={timeline.canvas.height}
          offsetX={videoBounds.left}
          offsetY={videoBounds.top}
          borderRadius={borderRadius}
          zoomTransform={isZoomFraming ? undefined : composition?.screen.zoomTransform}
          screenFraming={framingActive ? screenFraming.pose : undefined}
          motionBlurEnabled={Boolean(blurSetting?.enabled && (blurSetting.cursor ?? 0) > 0)}
          motionBlurSamples={cursorMotionBlurSamples}
        />
      ) : null}

      {selectedZoomSegment ? (
        <ZoomCanvasOverlay
          segment={selectedZoomSegment}
          canvasWidth={timeline.canvas.width}
          canvasHeight={timeline.canvas.height}
          containerWidth={videoBounds.width}
          containerHeight={videoBounds.height}
          offsetX={videoBounds.left}
          offsetY={videoBounds.top}
          canvasScale={canvasScale}
          screenRect={screenRect}
          cursorPointAtPlayhead={cursorPointAtPlayhead}
          displayCursorPoint={displayCursorPoint}
          dimOutsideFrame={isZoomFraming}
          onUpdateTarget={(target, options) =>
            onUpdateZoomTarget(selectedZoomSegment.id, { target }, options)
          }
          onUpdateSegment={(update, options) =>
            onUpdateZoomTarget(selectedZoomSegment.id, update, options)
          }
        />
      ) : null}
    </>
  )
}
