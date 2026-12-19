import { describe, expect, it } from "vitest"
import { buildPreviewSourceMapping } from "./preview-source-mapping"

const identityCanvasBounds = {
  left: 0,
  top: 0,
  width: 960,
  height: 540,
  scale: 0.5,
  canvasScale: 0.5,
}

describe("buildPreviewSourceMapping", () => {
  it("maps a full-canvas fit video 1:1 into source pixels without zoom", () => {
    const mapping = buildPreviewSourceMapping({
      canvasWidth: 1920,
      canvasHeight: 1080,
      videoWidth: 1920,
      videoHeight: 1080,
      videoBounds: identityCanvasBounds,
    })
    expect(mapping.scaleX).toBeCloseTo(1, 6)
    expect(mapping.offsetX).toBeCloseTo(0, 6)
    expect(mapping.scaleY).toBeCloseTo(1, 6)
    expect(mapping.offsetY).toBeCloseTo(0, 6)
    expect(mapping.visible).toEqual({ x: 0, y: 0, width: 1920, height: 1080 })
  })

  it("accounts for the fitted screen box when the source is letterboxed on the canvas", () => {
    // 4:3 source fitted into a 16:9 canvas: 1440×1080 centred at x=240 (canvas px).
    const mapping = buildPreviewSourceMapping({
      canvasWidth: 1920,
      canvasHeight: 1080,
      videoWidth: 1440,
      videoHeight: 1080,
      videoBounds: {
        left: 120,
        top: 0,
        width: 720,
        height: 540,
        scale: 0.5,
        canvasScale: 0.5,
      },
    })
    expect(mapping.visible).toEqual({ x: 240, y: 0, width: 1440, height: 1080 })
    expect(mapping.scaleX).toBeCloseTo(1, 6)
    expect(mapping.offsetX).toBeCloseTo(-240, 6)
    // Canvas x=240 (left edge of the fitted box) maps to source x=0.
    expect(mapping.offsetX + 240 * mapping.scaleX).toBeCloseTo(0, 6)
    expect(mapping.offsetX + 1680 * mapping.scaleX).toBeCloseTo(1440, 6)
  })

  it("undoes a fit-mode zoom crop before mapping into the source picture", () => {
    const mapping = buildPreviewSourceMapping({
      canvasWidth: 1920,
      canvasHeight: 1080,
      videoWidth: 1920,
      videoHeight: 1080,
      videoBounds: identityCanvasBounds,
      zoomTransform: { crop: { x: 480, y: 270, width: 960, height: 540 } },
    })
    expect(mapping.scaleX).toBeCloseTo(0.5, 6)
    expect(mapping.offsetX).toBeCloseTo(480, 6)
    expect(mapping.scaleY).toBeCloseTo(0.5, 6)
    expect(mapping.offsetY).toBeCloseTo(270, 6)
    expect(mapping.offsetX + 1920 * mapping.scaleX).toBeCloseTo(1440, 6)
  })

  it("maps canvas pixels through the smart fill framing pose", () => {
    // 9:16 fill of a 16:9 source showing the middle half of the source.
    const mapping = buildPreviewSourceMapping({
      canvasWidth: 1080,
      canvasHeight: 1920,
      videoWidth: 1920,
      videoHeight: 1080,
      videoBounds: {
        left: 0,
        top: 0,
        width: 540,
        height: 960,
        scale: 0.5,
        canvasScale: 0.5,
      },
      framingPose: {
        source: { x: 0.25, y: 0, width: 0.5, height: 1 },
        dest: { x: 0, y: 0, width: 1080, height: 1920 },
      },
    })
    expect(mapping.scaleX).toBeCloseTo((0.5 * 1920) / 1080, 6)
    expect(mapping.offsetX).toBeCloseTo(0.25 * 1920, 6)
    expect(mapping.scaleY).toBeCloseTo(1080 / 1920, 6)
    expect(mapping.offsetY).toBeCloseTo(0, 6)
    expect(mapping.visible).toEqual({ x: 0, y: 0, width: 1080, height: 1920 })
    // Right edge of the fill maps to the right edge of the source crop.
    expect(mapping.offsetX + 1080 * mapping.scaleX).toBeCloseTo(0.75 * 1920, 6)
  })

  it("compounds the zoom crop with the framing pose and clips to the fill slot", () => {
    const mapping = buildPreviewSourceMapping({
      canvasWidth: 1080,
      canvasHeight: 1920,
      videoWidth: 1920,
      videoHeight: 1080,
      videoBounds: {
        left: 0,
        top: 0,
        width: 540,
        height: 960,
        scale: 0.5,
        canvasScale: 0.5,
      },
      framingPose: {
        source: { x: 0.25, y: 0, width: 0.5, height: 1 },
        dest: { x: 0, y: 0, width: 540, height: 1920 },
      },
      zoomTransform: { crop: { x: 270, y: 480, width: 540, height: 960 } },
    })
    // The canvas-space zoom crop starts 50% into the 540-wide slot → the source
    // midpoint of the framing crop: (0.25 + 0.5 × 0.5) × 1920 = 960 px.
    expect(mapping.offsetX).toBeCloseTo(960, 6)
    // The zoomed split slot covers the left half of the displayed canvas.
    expect(mapping.visible.x).toBeCloseTo(0, 6)
    expect(mapping.visible.width).toBeCloseTo(540, 6)
  })
})
