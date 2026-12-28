import { useCallback, useEffect, useId, useMemo } from "react"
import {
  cursorSizeFactor,
  fitCursorPoint,
  mapCursorPointThroughZoom,
  renderCursorAssetSvg,
  resolveCursorAsset,
  type CursorFrame,
  type CursorZoomTransform,
} from "@recordforge/cursor-core"
import type { CursorSettings, CursorTelemetryFile } from "@recordforge/contracts"
import {
  mapSourcePointThroughFraming,
  type CursorMotionBlurSample,
  type ScreenFramingPose,
} from "@recordforge/editor-core"
import { CursorMotionBlurCanvas, preloadCursorMotionBitmap } from "./cursor-motion-blur-canvas"

interface CustomCursorOverlayProps {
  /** Canonical cursor frame from the engine. */
  frame: CursorFrame
  cursorSettings: CursorSettings
  telemetry: CursorTelemetryFile
  containerWidth: number
  containerHeight: number
  canvasWidth: number
  canvasHeight: number
  offsetX?: number
  offsetY?: number
  /** The structured transform used by the video, not a second CSS transform. */
  zoomTransform?: CursorZoomTransform | null
  /**
   * Smart fill framing pose (normalized source crop → canvas rect). When set,
   * the container spans the canvas box and the cursor is mapped through the
   * framing pose instead of the fitted-video rect.
   */
  screenFraming?: ScreenFramingPose | null
  /** Radius for clipping the overlay to the video screen. */
  borderRadius?: number | string
  /** Whether cursor motion blur is enabled (triggers bitmap preloading when cursor rests). */
  motionBlurEnabled?: boolean
  /** Optional shutter samples for linear premultiplied cursor motion blur. */
  motionBlurSamples?: readonly CursorMotionBlurSample[]
}

function fitSourcePoint(
  point: { x: number; y: number },
  telemetry: CursorTelemetryFile,
  width: number,
  height: number,
) {
  return fitCursorPoint(point, telemetry, width, height)
}

export function CustomCursorOverlay({
  frame,
  cursorSettings,
  telemetry,
  containerWidth,
  containerHeight,
  canvasWidth,
  canvasHeight,
  offsetX = 0,
  offsetY = 0,
  zoomTransform,
  screenFraming,
  borderRadius,
  motionBlurEnabled = false,
  motionBlurSamples,
}: CustomCursorOverlayProps) {
  const instanceId = useId()
  const spotlightMaskId = `spotlight-mask-${instanceId.replace(/:/g, "")}`
  const spotlightFeatherId = `${spotlightMaskId}-feather`
  const clickGlowId = `${spotlightMaskId}-click`

  // Source-pixel point → container CSS px. Legacy fit uses the fitted video
  // rect; smart fill maps through the framing pose (container = canvas box).
  const mapSourceToContainer = useCallback(
    (point: { x: number; y: number }): { x: number; y: number; scale: number } => {
      if (screenFraming) {
        const canvasPoint = mapSourcePointThroughFraming(screenFraming, {
          x: point.x / Math.max(1, telemetry.sourceWidth),
          y: point.y / Math.max(1, telemetry.sourceHeight),
        })
        const cssPerCanvas = containerWidth / Math.max(1, canvasWidth)
        return {
          x: canvasPoint.x * cssPerCanvas,
          y: canvasPoint.y * cssPerCanvas,
          scale:
            ((screenFraming.dest.width / Math.max(1e-9, screenFraming.source.width)) *
              cssPerCanvas) /
            Math.max(1, telemetry.sourceWidth),
        }
      }
      return fitSourcePoint(point, telemetry, containerWidth, containerHeight)
    },
    [screenFraming, telemetry, containerWidth, containerHeight, canvasWidth],
  )

  const fitted = useMemo(
    () => mapSourceToContainer({ x: frame.sourceX, y: frame.sourceY }),
    [mapSourceToContainer, frame.sourceX, frame.sourceY],
  )

  const zoomed = useMemo(
    () =>
      mapCursorPointThroughZoom(
        { x: fitted.x, y: fitted.y },
        { width: containerWidth, height: containerHeight },
        { width: canvasWidth, height: canvasHeight },
        zoomTransform,
      ),
    [fitted.x, fitted.y, containerWidth, containerHeight, canvasWidth, canvasHeight, zoomTransform],
  )

  const clickEffects = useMemo(
    () =>
      frame.activeClicks.map((click) => {
        const clickFitted = mapSourceToContainer({ x: click.sourceX, y: click.sourceY })
        return {
          ...click,
          fitted: clickFitted,
          zoomed: mapCursorPointThroughZoom(
            { x: clickFitted.x, y: clickFitted.y },
            { width: containerWidth, height: containerHeight },
            { width: canvasWidth, height: canvasHeight },
            zoomTransform,
          ),
        }
      }),
    [
      frame.activeClicks,
      mapSourceToContainer,
      containerWidth,
      containerHeight,
      canvasWidth,
      canvasHeight,
      zoomTransform,
    ],
  )

  const asset = useMemo(
    () =>
      resolveCursorAsset(frame.shapeId, cursorSettings.preset, {
        shapeMode: cursorSettings.shapeMode,
        shapes: telemetry.shapes,
      }),
    [frame.shapeId, cursorSettings.preset, cursorSettings.shapeMode, telemetry],
  )

  const cursorMarkup = useMemo(
    () =>
      renderCursorAssetSvg(asset, {
        fill: cursorSettings.fillColor,
        fillOpacity: cursorSettings.fillOpacity,
        stroke: cursorSettings.strokeColor,
        strokeWidth: cursorSettings.strokeWidth,
        strokeOpacity: cursorSettings.strokeOpacity,
      }),
    [
      asset,
      cursorSettings.fillColor,
      cursorSettings.fillOpacity,
      cursorSettings.strokeColor,
      cursorSettings.strokeWidth,
      cursorSettings.strokeOpacity,
    ],
  )

  // Preload the supersampled raster while stationary so the first moving frame renders blurred without flashing sharp SVG.
  const sizeFactor = cursorSizeFactor(cursorSettings, telemetry)
  const unzoomedScale = (cursorSettings.scale ?? 1) * sizeFactor * (fitted.scale ?? 1)
  const baseScale = unzoomedScale * (frame.clickScale ?? 1)
  const cursorScale = baseScale * zoomed.scale
  const isCursorVisible = cursorSettings.enabled && frame.visible && frame.opacity > 0
  const isIconVisible = cursorSettings.enabled && frame.iconVisible && frame.opacity > 0
  const hasMotionBlur = isIconVisible && (motionBlurSamples?.length ?? 0) > 1
  const dpr = typeof window !== "undefined" ? Math.min(2, window.devicePixelRatio || 1) : 1

  useEffect(() => {
    if (!motionBlurEnabled || !isIconVisible || !containerWidth || !containerHeight) return
    void preloadCursorMotionBitmap(asset, cursorMarkup, cursorSettings, unzoomedScale, dpr)
  }, [
    motionBlurEnabled,
    isIconVisible,
    containerWidth,
    containerHeight,
    asset,
    cursorMarkup,
    cursorSettings,
    unzoomedScale,
    dpr,
  ])

  if (!containerWidth || !containerHeight) return null

  const posX = zoomed.x
  const posY = zoomed.y

  return (
    <div
      aria-hidden={!isCursorVisible}
      className="pointer-events-none absolute z-10 overflow-hidden rounded-lg"
      style={{
        left: offsetX,
        top: offsetY,
        width: containerWidth,
        height: containerHeight,
        borderRadius,
      }}
    >
      {/* Spotlight mode background mask (black dim + feathered hole, same as export) */}
      {isCursorVisible && cursorSettings.spotlightMode
        ? (() => {
            const radius =
              (cursorSettings.spotlightRadius ?? 0) *
              (fitted.scale ?? 1) *
              (cursorSettings.scale ?? 1) *
              sizeFactor *
              zoomed.scale
            const feather = Math.max(1.5, 0.12 * radius)
            const outer = radius + feather
            const innerFrac = outer > 0 ? Math.min(1, radius / outer) : 1
            return (
              <svg className="pointer-events-none absolute inset-0 size-full">
                <defs>
                  <radialGradient
                    id={spotlightFeatherId}
                    gradientUnits="userSpaceOnUse"
                    cx={posX}
                    cy={posY}
                    r={outer}
                  >
                    <stop offset={innerFrac} stopColor="black" />
                    <stop offset="100%" stopColor="white" />
                  </radialGradient>
                  <mask id={spotlightMaskId}>
                    <rect width="100%" height="100%" fill="white" />
                    <circle cx={posX} cy={posY} r={outer} fill={`url(#${spotlightFeatherId})`} />
                  </mask>
                </defs>
                <rect
                  width="100%"
                  height="100%"
                  fill="black"
                  fillOpacity={cursorSettings.spotlightDimOpacity ?? 0.5}
                  mask={`url(#${spotlightMaskId})`}
                />
              </svg>
            )
          })()
        : null}

      {/* Click feedback rendered from engine expand/fade — same geometry as
          the export renderer: r = D/2 * (0.25 + 0.75*expand), alpha = 0.75*fade. */}
      {isCursorVisible && cursorSettings.clickFeedback !== "none"
        ? clickEffects.map((click, index) => {
            const clickSize =
              Math.max(10, cursorSettings.clickSize) *
              (click.fitted.scale ?? 1) *
              (cursorSettings.scale ?? 1) *
              sizeFactor *
              click.zoomed.scale
            const radius = Math.max(1, (clickSize / 2) * (0.25 + 0.75 * click.expand))
            const alpha = 0.75 * click.fade
            if (alpha <= 0) return null
            const color = cursorSettings.clickColor
            const diameter = radius * 2 + 2
            const center = diameter / 2

            return (
              <svg
                key={`${click.startMs}-${index}`}
                className="pointer-events-none absolute overflow-visible"
                style={{
                  left: 0,
                  top: 0,
                  width: diameter,
                  height: diameter,
                  transform: `translate3d(${click.zoomed.x - center}px, ${click.zoomed.y - center}px, 0)`,
                  willChange: "transform",
                }}
              >
                {cursorSettings.clickFeedback === "ripple" ? (
                  <circle
                    cx={center}
                    cy={center}
                    r={radius}
                    fill="none"
                    stroke={color}
                    strokeWidth={Math.max(1, 0.08 * clickSize)}
                    strokeOpacity={alpha}
                  />
                ) : cursorSettings.clickFeedback === "spotlight" ? (
                  <>
                    <defs>
                      <radialGradient
                        id={`${clickGlowId}-${index}`}
                        gradientUnits="userSpaceOnUse"
                        cx={center}
                        cy={center}
                        r={radius}
                      >
                        {/* Core at alpha to 0.55r, then quadratic ×0.5 halo. */}
                        <stop offset="0%" stopColor={color} stopOpacity={alpha} />
                        <stop offset="55%" stopColor={color} stopOpacity={alpha} />
                        <stop offset="55.0001%" stopColor={color} stopOpacity={alpha * 0.5} />
                        <stop offset="77.5%" stopColor={color} stopOpacity={alpha * 0.125} />
                        <stop offset="100%" stopColor={color} stopOpacity={0} />
                      </radialGradient>
                    </defs>
                    <circle
                      cx={center}
                      cy={center}
                      r={radius}
                      fill={`url(#${clickGlowId}-${index})`}
                    />
                  </>
                ) : (
                  <circle cx={center} cy={center} r={radius} fill={color} fillOpacity={alpha} />
                )}
              </svg>
            )
          })
        : null}

      {/* Custom cursor icon — linear shutter accumulator when motion blur is active */}
      {isIconVisible
        ? (() => {
            const tx = posX - asset.hotspotX * (asset.width / 24) * cursorScale
            const ty = posY - asset.hotspotY * (asset.height / 24) * cursorScale
            const sharpCursor = (
              <div
                className="pointer-events-none absolute"
                style={{
                  left: 0,
                  top: 0,
                  transform: asset.isCenterHotspot
                    ? `translate3d(${tx}px, ${ty}px, 0) translate(-50%, -50%) scale(${cursorScale})`
                    : `translate3d(${tx}px, ${ty}px, 0) scale(${cursorScale})`,
                  transformOrigin: asset.isCenterHotspot ? "center" : "top left",
                  filter: cursorSettings.shadowEnabled
                    ? `drop-shadow(${cursorSettings.shadowOffsetX}px ${cursorSettings.shadowOffsetY}px ${cursorSettings.shadowBlur}px ${cursorSettings.shadowColor})`
                    : "none",
                  opacity: frame.opacity,
                  willChange: "transform, opacity",
                }}
              >
                <svg
                  width={asset.width}
                  height={asset.height}
                  viewBox={asset.viewBox}
                  className="overflow-visible"
                  aria-hidden
                >
                  <g dangerouslySetInnerHTML={{ __html: cursorMarkup }} />
                </svg>
              </div>
            )
            if (hasMotionBlur && motionBlurSamples) {
              return (
                <CursorMotionBlurCanvas
                  asset={asset}
                  cursorMarkup={cursorMarkup}
                  cursorSettings={cursorSettings}
                  baseScale={baseScale}
                  unzoomedScale={unzoomedScale}
                  opacity={frame.opacity}
                  samples={motionBlurSamples}
                  containerWidth={containerWidth}
                  containerHeight={containerHeight}
                  fallback={sharpCursor}
                />
              )
            }
            return sharpCursor
          })()
        : null}
    </div>
  )
}
