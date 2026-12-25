import { describe, expect, it } from "vitest"
import {
  createCursorEngine,
  normalizeCursorTelemetry,
  resolveFollowDeadzoneRatio,
} from "@recordforge/cursor-core"
import {
  defaultCursorSettings,
  type ManualZoomSegment,
  type TimelineState,
} from "@recordforge/domain"
import {
  buildFollowCursorMotionPlan,
  resolveFollowCursorMotionPlanTargetAtTime,
  resolveFollowCursorTarget,
} from "./preview-composition"

function cursorEvent(
  tMs: number,
  x: number,
  y: number,
  buttonEvent: "none" | "left-down" | "left-up" = "none",
) {
  return {
    tMs,
    rawX: Math.round(x),
    rawY: Math.round(y),
    sourceX: x,
    sourceY: y,
    buttons: {
      left: buttonEvent === "left-down",
      right: false,
      middle: false,
      x1: false,
      x2: false,
    },
    buttonEvent,
    visible: true,
    shapeId: "arrow",
    shapeChanged: false,
  }
}

function makeFollowTimeline(
  events: ReturnType<typeof cursorEvent>[],
  segmentOverrides: Partial<ManualZoomSegment> = {},
) {
  const now = "2026-12-25T00:00:00Z"
  const durationMs = segmentOverrides.durationMs ?? 10_000
  const segment: ManualZoomSegment = {
    id: "follow-test",
    startMs: 0,
    durationMs,
    target: { x: 480, y: 270, width: 960, height: 540 },
    scale: 2,
    easing: "smooth",
    transitionInMs: 0,
    transitionOutMs: 0,
    enabled: true,
    locked: false,
    mode: "follow-cursor",
    followSpeed: "balanced",
    ...segmentOverrides,
  }
  const state: TimelineState = {
    version: 1,
    id: "calm-follow",
    name: "Calm follow test",
    recordingId: "rec-1",
    canvas: {
      width: 1920,
      height: 1080,
      fps: 60,
      background: "#000000",
      padding: 0,
      borderRadius: 0,
      shadow: false,
      cursorSettings: { ...defaultCursorSettings, smoothMovement: false },
    },
    tracks: [
      {
        id: "screen",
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
            durationMs,
            sourceInMs: 0,
            sourceOutMs: durationMs,
            speed: 1,
          },
        ],
      },
    ],
    zoomSegments: [segment],
    markers: [],
    createdAt: now,
    updatedAt: now,
  }
  const telemetry = normalizeCursorTelemetry({
    recordingId: "rec-1",
    sourceWidth: 1920,
    sourceHeight: 1080,
    sampleRateHz: 60,
    events,
  })
  const engine = createCursorEngine(telemetry)
  return { state, segment, engine }
}

describe("calm hysteresis follow camera", () => {
  it("produces zero camera drift for subtle local movements inside the steady zone", () => {
    const events = []
    for (let t = 0; t <= 4_000; t += 16) {
      // ±120 px horizontal oscillation inside the ±211 px comfort zone at 2× zoom.
      const x = 960 + Math.sin(t / 140) * 120
      const y = 540 + Math.cos(t / 180) * 60
      events.push(cursorEvent(t, x, y))
    }
    const { state, segment, engine } = makeFollowTimeline(events, { durationMs: 4_000 })
    for (let t = 0; t <= 4_000; t += 50) {
      const target = resolveFollowCursorTarget(segment, state, t, engine)
      expect(target?.x).toBe(480)
      expect(target?.y).toBe(270)
    }
  })

  it("ignores a brief 50 ms flick outside the comfort zone that returns inside", () => {
    const events = []
    for (let t = 0; t <= 3_000; t += 8) {
      // Brief 48 ms bump to +240 px (outside 211 px comfort zone, below 1.35× decisive threshold).
      const flick = t >= 1_000 && t <= 1_048
      events.push(cursorEvent(t, flick ? 1_200 : 960, 540))
    }
    const { state, segment, engine } = makeFollowTimeline(events, { durationMs: 3_000 })
    for (let t = 0; t <= 3_000; t += 25) {
      const target = resolveFollowCursorTarget(segment, state, t, engine)
      expect(target?.x).toBe(480)
      expect(target?.y).toBe(270)
    }
  })

  it("glides smoothly on a significant move and re-locks against subsequent fidgets", () => {
    const events = []
    for (let t = 0; t <= 6_000; t += 16) {
      let x = 960
      if (t >= 500 && t < 800) {
        const u = (t - 500) / 300
        x = 960 + u * 450
      } else if (t >= 800 && t < 2_500) {
        x = 1_410
      } else if (t >= 2_500) {
        // ±80 px fidgets around the new resting spot (1410).
        x = 1_410 + Math.sin((t - 2_500) / 120) * 80
      }
      events.push(cursorEvent(t, x, 540))
    }
    const { state, segment, engine } = makeFollowTimeline(events, { durationMs: 6_000 })
    const initial = resolveFollowCursorTarget(segment, state, 200, engine)!
    const settled = resolveFollowCursorTarget(segment, state, 2_400, engine)!
    expect(settled.x).toBeGreaterThan(initial.x + 300)

    // Once re-locked, subsequent ±80 px fidgets must keep the frame completely still.
    const refX = resolveFollowCursorTarget(segment, state, 3_000, engine)!.x
    for (let t = 3_050; t <= 6_000; t += 50) {
      expect(resolveFollowCursorTarget(segment, state, t, engine)!.x).toBeCloseTo(refX, 4)
    }
  })

  it("fits a C1-continuous cubic Bézier motion plan within tolerance", () => {
    const events = []
    for (let t = 0; t <= 5_000; t += 16) {
      let x = 960
      if (t >= 600 && t <= 1_100) {
        const u = (t - 600) / 500
        x = 960 + u * u * (3 - 2 * u) * 500
      } else if (t > 1_100) {
        x = 1_460
      }
      events.push(cursorEvent(t, x, 540))
    }
    const { state, segment, engine } = makeFollowTimeline(events, { durationMs: 5_000 })
    const plan = buildFollowCursorMotionPlan(segment, state, engine, { tolerancePx: 2 })
    expect(plan).toBeDefined()
    if (!plan) return

    expect(plan.version).toBe(1)
    expect(plan.kind).toBe("cubic-bezier")
    expect(plan.segments[0]?.startMs).toBe(0)
    expect(plan.segments[plan.segments.length - 1]?.endMs).toBe(5_000)

    // Check C1 continuity of internal segment joins (excluding exact static-to-moving transitions).
    for (let i = 1; i < plan.segments.length; i++) {
      const prev = plan.segments[i - 1]
      const curr = plan.segments[i]
      expect(curr.startMs).toBe(prev.endMs)
      const prevDt = Math.max(1, prev.endMs - prev.startMs)
      const currDt = Math.max(1, curr.endMs - curr.startMs)
      const vOutX = (3 * (prev.end.x - prev.control2.x)) / prevDt
      const vInX = (3 * (curr.control1.x - curr.start.x)) / currDt
      expect(Math.abs(vOutX - vInX)).toBeLessThan(0.05)
    }

    // Verify fidelity against the underlying simulation.
    for (let t = 0; t <= 5_000; t += 50) {
      const fromPlan = resolveFollowCursorMotionPlanTargetAtTime(plan, segment, state, t, engine)!
      const fromSim = resolveFollowCursorTarget(segment, state, t, engine)!
      expect(Math.abs(fromPlan.x - fromSim.x)).toBeLessThanOrEqual(2.5)
    }
  })

  it("holds steady during ease-in approach and freezes during ease-out", () => {
    const events = []
    for (let t = 0; t <= 3_000; t += 16) {
      // Cursor approaches the target (960, 540) from afar during ease-in (0..450 ms),
      // rests near it, then drifts away late during ease-out (2550..3000 ms).
      let x = 960
      if (t < 450) {
        x = 600 + (t / 450) * 360
      } else if (t >= 2_550) {
        x = 960 + ((t - 2_550) / 450) * 360
      }
      events.push(cursorEvent(t, x, 540))
    }
    const { state, segment, engine } = makeFollowTimeline(events, {
      durationMs: 3_000,
      transitionInMs: 450,
      transitionOutMs: 450,
    })

    for (let t = 0; t <= 450; t += 25) {
      expect(resolveFollowCursorTarget(segment, state, t, engine)!.x).toBe(480)
    }
    for (let t = 2_600; t <= 3_000; t += 25) {
      expect(resolveFollowCursorTarget(segment, state, t, engine)!.x).toBe(480)
    }
  })

  it("unlocks smoothly on an off-core click inside the steady zone", () => {
    const events = []
    for (let t = 0; t <= 3_000; t += 16) {
      const clickAt = t === 1_008
      const x = t < 960 ? 960 : 1_140 // 180 px offset (~0.85× comfort radius)
      events.push(cursorEvent(t, x, 540, clickAt ? "left-down" : "none"))
    }
    const { state, segment, engine } = makeFollowTimeline(events, { durationMs: 3_000 })
    const before = resolveFollowCursorTarget(segment, state, 980, engine)!
    const after = resolveFollowCursorTarget(segment, state, 2_000, engine)!
    expect(before.x).toBe(480)
    expect(after.x).toBeGreaterThan(560)
  })

  it("auto-upgrades legacy 0.08/0.25 defaults while preserving explicit overrides", () => {
    expect(
      resolveFollowDeadzoneRatio({
        followSpeed: "balanced",
        followDeadzonePercent: 0.08,
        followSmoothingAlpha: 0.25,
      }),
    ).toBe(0.22)
    expect(resolveFollowDeadzoneRatio({ followDeadzonePercent: 0.01 })).toBe(0.01)
    expect(resolveFollowDeadzoneRatio({ followSpeed: "balanced", followDeadzonePercent: 0.35 })).toBe(
      0.35,
    )
  })
})
