import { describe, expect, it } from "vitest"
import {
  defaultCursorSettings,
  type CameraLayoutSegment,
  type ManualZoomSegment,
  type ProjectAsset,
  type TimelineState,
} from "@recordforge/domain"
import { createCursorEngine, normalizeCursorTelemetry } from "@recordforge/cursor-core"
import { buildRenderPlan } from "./render-plan"

const now = "2026-12-01T00:00:00Z"

function screenAsset(width = 1920, height = 1080): ProjectAsset {
  return {
    id: "rec-1",
    role: "screen",
    path: "screen.mp4",
    status: "available",
    derivativeVersion: 1,
    durationMs: 20_000,
    hasAudio: false,
    width,
    height,
  } as ProjectAsset
}

function makeTimeline(
  options: { canvas?: Partial<TimelineState["canvas"]>; camera?: boolean } = {},
): TimelineState {
  const state: TimelineState = {
    version: 1,
    id: "project-1",
    name: "Smart fill",
    recordingId: "rec-1",
    canvas: {
      width: 1080,
      height: 1920,
      fps: 30,
      background: "#000000",
      padding: 0,
      borderRadius: 0,
      shadow: false,
      cursorSettings: defaultCursorSettings,
      ...options.canvas,
    },
    tracks: [
      {
        id: "screen-track",
        kind: "screen",
        name: "Screen",
        muted: false,
        locked: false,
        solo: false,
        volume: 1,
        clips: [
          {
            id: "screen-clip",
            kind: "screen",
            assetId: "rec-1",
            startMs: 0,
            durationMs: 20_000,
            sourceInMs: 0,
            sourceOutMs: 20_000,
            speed: 1,
          },
        ],
      },
    ],
    markers: [],
    createdAt: now,
    updatedAt: now,
  }
  if (options.camera) {
    state.tracks.push({
      id: "camera-track",
      kind: "camera",
      name: "Camera",
      muted: false,
      locked: false,
      solo: false,
      volume: 1,
      clips: [
        {
          id: "camera-clip",
          kind: "camera",
          assetId: "camera-asset",
          startMs: 0,
          durationMs: 20_000,
          sourceInMs: 0,
          sourceOutMs: 20_000,
          speed: 1,
          transform: { x: 700, y: 1300, width: 320, height: 260, opacity: 1, shape: "rounded" },
        },
      ],
    })
  }
  return state
}

function followSegment(overrides: Partial<ManualZoomSegment>): ManualZoomSegment {
  return {
    id: "zoom",
    startMs: 500,
    durationMs: 1_000,
    target: { x: 270, y: 480, width: 540, height: 960 },
    scale: 2,
    easing: "smooth",
    transitionInMs: 100,
    transitionOutMs: 100,
    enabled: true,
    locked: false,
    mode: "follow-cursor",
    source: "click",
    ...overrides,
  }
}

function hiddenLane(startMs: number, durationMs: number): CameraLayoutSegment {
  return {
    id: "hide",
    startMs,
    durationMs,
    layout: "hidden",
    transitionInMs: 200,
    transitionOutMs: 200,
    easing: "smooth",
    source: "manual",
    enabled: true,
    locked: false,
  }
}

describe("buildRenderPlan smart fill", () => {
  it("emits screenFraming windows for a letterboxed camera-less project", () => {
    const state = makeTimeline()
    const result = buildRenderPlan({ state, projectId: state.id, assets: [screenAsset()] })
    expect(result.ok).toBe(true)
    if (!result.ok) return
    const framing = result.value.screenFraming
    expect(framing?.windows).toHaveLength(1)
    const window = framing!.windows[0]!
    expect(window.startMs).toBe(0)
    expect(window.endMs).toBe(20_000)
    expect(window.mode).toBe("fill")
    expect(window.keyframes[0]?.destWidth).toBe(1080)
    expect(window.keyframes[0]?.destHeight).toBe(1920)
    expect(window.keyframes[0]?.sourceWidth).toBeCloseTo((1080 * (9 / 16)) / 1920, 4)
    expect(window.keyframes[0]?.sourceHeight).toBeCloseTo(1, 5)
  })

  it("omits screenFraming when the source matches the canvas or dimensions are unknown", () => {
    const matching = makeTimeline({ canvas: { width: 1920, height: 1080, aspectRatio: "16:9" } })
    const plan = buildRenderPlan({
      state: matching,
      projectId: matching.id,
      assets: [screenAsset()],
    })
    expect(plan.ok).toBe(true)
    if (plan.ok) expect(plan.value.screenFraming).toBeUndefined()

    const unknown = makeTimeline()
    const unknownPlan = buildRenderPlan({ state: unknown, projectId: unknown.id })
    expect(unknownPlan.ok).toBe(true)
    if (unknownPlan.ok) expect(unknownPlan.value.screenFraming).toBeUndefined()
  })

  it("does not fill while a camera is on stage and keeps auto zoom shots active", () => {
    const state = makeTimeline({ camera: true })
    state.zoomSegments = [followSegment({})]
    const result = buildRenderPlan({ state, projectId: state.id, assets: [screenAsset()] })
    expect(result.ok).toBe(true)
    if (!result.ok) return
    expect(result.value.screenFraming).toBeUndefined()
    expect(result.value.zoomSegments).toHaveLength(1)
  })

  it("supersedes auto follow-cursor zoom shots only where smart fill holds the frame", () => {
    const state = makeTimeline({ camera: true })
    state.cameraLayouts = [hiddenLane(4_000, 2_000)]
    state.zoomSegments = [
      followSegment({ id: "auto-outside", startMs: 500, durationMs: 1_000, source: "click" }),
      followSegment({ id: "auto-inside", startMs: 4_300, durationMs: 1_400, source: "cluster" }),
      followSegment({ id: "manual-inside", startMs: 4_500, durationMs: 1_000, source: "manual" }),
      followSegment({
        id: "static-inside",
        startMs: 4_600,
        durationMs: 800,
        mode: "static",
        source: "manual",
      }),
    ]
    const result = buildRenderPlan({ state, projectId: state.id, assets: [screenAsset()] })
    expect(result.ok).toBe(true)
    if (!result.ok) return
    expect(result.value.screenFraming?.windows).toHaveLength(1)
    const framingWindow = result.value.screenFraming!.windows[0]!
    expect(framingWindow.startMs).toBeGreaterThanOrEqual(4_000)
    expect(framingWindow.endMs).toBeLessThanOrEqual(6_000)
    const zoomIds = result.value.zoomSegments.map((segment) => segment.id)
    expect(zoomIds).toContain("auto-outside")
    expect(zoomIds).not.toContain("auto-inside")
    expect(zoomIds).toContain("manual-inside")
    expect(zoomIds).toContain("static-inside")
  })

  it("drops auto follow-cursor shots when the camera track is muted (whole timeline fills)", () => {
    const state = makeTimeline({ camera: true })
    const cameraTrack = state.tracks.find((track) => track.kind === "camera")
    if (cameraTrack) cameraTrack.muted = true
    state.zoomSegments = [followSegment({ id: "auto", source: "movement" })]
    const result = buildRenderPlan({ state, projectId: state.id, assets: [screenAsset()] })
    expect(result.ok).toBe(true)
    if (!result.ok) return
    expect(result.value.screenFraming?.windows).toHaveLength(1)
    expect(result.value.zoomSegments).toHaveLength(0)
  })

  it("passes typing activity times into the smart fill follow-camera", () => {
    const state = makeTimeline({
      canvas: { cursorSettings: { ...defaultCursorSettings, smoothMovement: false } },
    })
    const events = Array.from({ length: 501 }, (_, index) => {
      const tMs = index * 16
      const moving = tMs >= 200 && tMs <= 1_000
      const x = moving ? 200 + ((tMs - 200) / 800) * 1_400 : tMs < 200 ? 200 : 1_600
      return {
        tMs,
        rawX: Math.round(x),
        rawY: 540,
        sourceX: x,
        sourceY: 540,
        buttons: { left: false, right: false, middle: false, x1: false, x2: false },
        buttonEvent: "none" as const,
        visible: true,
        shapeId: "arrow",
        shapeChanged: false,
      }
    })
    const telemetry = normalizeCursorTelemetry({
      schemaVersion: 1,
      recordingId: "rec-1",
      sourceWidth: 1920,
      sourceHeight: 1080,
      sampleRateHz: 60,
      events,
    })
    const cursorEngine = createCursorEngine(telemetry)
    const sourceWidthAt = (
      result: ReturnType<typeof buildRenderPlan>,
      timeMs: number,
    ): number | undefined => {
      if (!result.ok) return undefined
      const keys = result.value.screenFraming?.windows[0]?.keyframes ?? []
      const first = keys[0]
      const last = keys[keys.length - 1]
      if (!first || !last) return undefined
      if (timeMs <= first.timeMs) return first.sourceWidth
      if (timeMs >= last.timeMs) return last.sourceWidth
      for (let index = 1; index < keys.length; index++) {
        const from = keys[index - 1]!
        const to = keys[index]!
        if (timeMs <= to.timeMs) {
          const alpha = (timeMs - from.timeMs) / Math.max(1e-6, to.timeMs - from.timeMs)
          return from.sourceWidth + (to.sourceWidth - from.sourceWidth) * alpha
        }
      }
      return last.sourceWidth
    }
    const quiet = buildRenderPlan({
      state,
      projectId: state.id,
      assets: [screenAsset()],
      cursorEngine,
    })
    const typing = buildRenderPlan({
      state,
      projectId: state.id,
      assets: [screenAsset()],
      cursorEngine,
      typingTimesMs: [2_000, 2_800, 3_600, 4_000],
    })
    const coverWidth = (1080 * (9 / 16)) / 1920
    expect(sourceWidthAt(quiet, 4_000)).toBeGreaterThan(coverWidth * 0.97)
    expect(sourceWidthAt(typing, 4_000)).toBeLessThan(coverWidth * 0.9)
  })

  it("clips framing windows to a selected export range", () => {
    const state = makeTimeline()
    const result = buildRenderPlan({
      state,
      projectId: state.id,
      assets: [screenAsset()],
      range: { startMs: 2_000, endMs: 6_000 },
    })
    expect(result.ok).toBe(true)
    if (!result.ok) return
    expect(result.value.durationMs).toBe(4_000)
    const window = result.value.screenFraming?.windows[0]
    expect(window).toBeDefined()
    expect(window?.startMs).toBe(0)
    expect(window?.endMs).toBe(4_000)
    expect(window?.keyframes[0]?.timeMs).toBe(0)
    expect(window?.keyframes[window.keyframes.length - 1]?.timeMs).toBe(4_000)
  })
})
