import type { ScreenFramingPose, ZoomTransform } from "@recordforge/editor-core"

export interface PreviewVideoBounds {
  left: number
  top: number
  width: number
  height: number
  scale: number
  canvasScale?: number
}

/**
 * Affine map from preview canvas pixels to raw screen-video source pixels for
 * overlay effects that sample the `<video>` element directly (pixelate masks,
 * motion-blur shutter taps). Preview video is nested in DOM transforms (zoom
 * crop + smart fill framing wrappers), so overlays cannot assume the fitted
 * box fills the canvas.
 */
export interface PreviewSourceMapping {
  /** Source px per canvas px along X. */
  scaleX: number
  /** Source px per canvas px along Y. */
  scaleY: number
  /** Source px at canvas x = 0. */
  offsetX: number
  /** Source px at canvas y = 0. */
  offsetY: number
  /** Canvas-pixel region where the mapped source is visible. */
  visible: { x: number; y: number; width: number; height: number }
}

export interface PreviewSourceMappingInput {
  canvasWidth: number
  canvasHeight: number
  videoWidth: number
  videoHeight: number
  videoBounds: PreviewVideoBounds
  /** Smart fill framing pose when it holds the frame (ADR 024). */
  framingPose?: ScreenFramingPose | null
  /** Active zoom crop in canvas px, or null for no zoom. */
  zoomTransform?: Pick<ZoomTransform, "crop"> | null
}

function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value))
}

/**
 * Build the canvas → source mapping for the preview screen at one frame.
 *
 * Framing mode (smart fill): the CSS zoom transform is applied to the
 * canvas-sized surface holding the framing clip, so undo zoom to the unzoomed
 * canvas plate coordinate and map the framing destination rect into the source
 * sub-rect. Fit mode: undo zoom inside the fitted screen box, then map through
 * the box's object-contain picture rect.
 */
export function buildPreviewSourceMapping(input: PreviewSourceMappingInput): PreviewSourceMapping {
  const canvasWidth = Math.max(1, input.canvasWidth)
  const canvasHeight = Math.max(1, input.canvasHeight)
  const videoWidth = Math.max(1, input.videoWidth)
  const videoHeight = Math.max(1, input.videoHeight)
  const crop = input.zoomTransform?.crop ?? {
    x: 0,
    y: 0,
    width: canvasWidth,
    height: canvasHeight,
  }
  const cropX = Number.isFinite(crop.x) ? crop.x : 0
  const cropY = Number.isFinite(crop.y) ? crop.y : 0
  const cropWidth = Math.max(1e-6, Number.isFinite(crop.width) ? crop.width : canvasWidth)
  const cropHeight = Math.max(1e-6, Number.isFinite(crop.height) ? crop.height : canvasHeight)

  if (input.framingPose) {
    const { source, dest } = input.framingPose
    const destWidth = Math.max(1e-6, dest.width)
    const destHeight = Math.max(1e-6, dest.height)
    const sourceWidth = Math.max(1e-6, source.width)
    const sourceHeight = Math.max(1e-6, source.height)
    // p → q = crop.xy + p * crop.zw / canvas → dest-local → source normalized.
    const scaleX = (cropWidth / canvasWidth) * ((sourceWidth * videoWidth) / destWidth)
    const offsetX =
      ((cropX - dest.x) / destWidth) * sourceWidth * videoWidth + source.x * videoWidth
    const scaleY = (cropHeight / canvasHeight) * ((sourceHeight * videoHeight) / destHeight)
    const offsetY =
      ((cropY - dest.y) / destHeight) * sourceHeight * videoHeight + source.y * videoHeight

    const x0 = clamp(((dest.x - cropX) / cropWidth) * canvasWidth, 0, canvasWidth)
    const x1 = clamp(((dest.x + dest.width - cropX) / cropWidth) * canvasWidth, 0, canvasWidth)
    const y0 = clamp(((dest.y - cropY) / cropHeight) * canvasHeight, 0, canvasHeight)
    const y1 = clamp(((dest.y + dest.height - cropY) / cropHeight) * canvasHeight, 0, canvasHeight)
    return {
      scaleX,
      scaleY,
      offsetX,
      offsetY,
      visible: {
        x: Math.min(x0, x1),
        y: Math.min(y0, y1),
        width: Math.max(0, Math.abs(x1 - x0)),
        height: Math.max(0, Math.abs(y1 - y0)),
      },
    }
  }

  // Legacy fit: the zoom transform lives inside the fitted screen box and the
  // visible domain is that box.
  const canvasScale =
    input.videoBounds.canvasScale && input.videoBounds.canvasScale > 0
      ? input.videoBounds.canvasScale
      : Math.max(1e-6, input.videoBounds.scale)
  const originX = input.videoBounds.left / canvasScale
  const originY = input.videoBounds.top / canvasScale
  const wrapperWidth = Math.max(1e-6, input.videoBounds.width / canvasScale)
  const wrapperHeight = Math.max(1e-6, input.videoBounds.height / canvasScale)
  // The `<video>` uses object-contain inside the surface wrapper.
  const fitScale = Math.min(wrapperWidth / videoWidth, wrapperHeight / videoHeight)
  const pictureWidth = videoWidth * fitScale
  const pictureHeight = videoHeight * fitScale
  const pictureX = (wrapperWidth - pictureWidth) / 2
  const pictureY = (wrapperHeight - pictureHeight) / 2

  const scaleX = (cropWidth / canvasWidth) * (videoWidth / pictureWidth)
  const offsetX =
    (((cropX / canvasWidth) * wrapperWidth - pictureX) / pictureWidth) * videoWidth -
    originX * scaleX
  const scaleY = (cropHeight / canvasHeight) * (videoHeight / pictureHeight)
  const offsetY =
    (((cropY / canvasHeight) * wrapperHeight - pictureY) / pictureHeight) * videoHeight -
    originY * scaleY
  return {
    scaleX,
    scaleY,
    offsetX,
    offsetY,
    visible: { x: originX, y: originY, width: wrapperWidth, height: wrapperHeight },
  }
}
