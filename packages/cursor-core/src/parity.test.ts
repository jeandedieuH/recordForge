import { describe, expect, it, beforeAll, vi } from "vitest"
import { readFileSync } from "node:fs"
import { resolve, dirname } from "node:path"
import { fileURLToPath } from "node:url"
import { initSync, WasmCursorEngine } from "../wasm/cursor_engine.js"
import { wrapWasmCursorEngine } from "./wasm-engine"
import {
  createCursorEngine,
  fitCursorPoint,
  normalizeCursorTelemetry,
  type CursorEngine,
} from "./index"
import {
  defaultCursorSettings,
  type CursorSettings,
  type CursorTelemetryFile,
  type RenderPlanZoomMotionPlan,
} from "@recordforge/contracts"

const __dirname = dirname(fileURLToPath(import.meta.url))

beforeAll(() => {
  const wasmPath = resolve(__dirname, "../wasm/cursor_engine_bg.wasm")
  initSync({ module: readFileSync(wasmPath) })
})

function loadFixture(name: string): CursorTelemetryFile {
  const path = resolve(__dirname, "../../../tooling/fixtures/cursor-fixtures", name)
  const raw = JSON.parse(readFileSync(path, "utf-8"))
  const events = (raw.events ?? []).map((e: any) => {
    const rawButtonEvent = e.buttonEvent ?? (e.clicked ? `${e.button ?? "left"}-down` : "none")
    const buttonEvent =
      rawButtonEvent === "down"
        ? `${e.button ?? "left"}-down`
        : rawButtonEvent === "up"
          ? `${e.button ?? "left"}-up`
          : rawButtonEvent === "held"
            ? `${e.button ?? "left"}-held`
            : rawButtonEvent
    const buttons = e.buttons ?? {
      left: e.button === "left" && (e.clicked || buttonEvent !== "none"),
      right: e.button === "right" && (e.clicked || buttonEvent !== "none"),
      middle: e.button === "middle" && (e.clicked || buttonEvent !== "none"),
      x1: false,
      x2: false,
    }

    return {
      tMs: e.tMs ?? e.t_ms ?? 0,
      rawX: e.rawX ?? e.x ?? 0,
      rawY: e.rawY ?? e.y ?? 0,
      sourceX: e.sourceX ?? e.x ?? 0,
      sourceY: e.sourceY ?? e.y ?? 0,
      buttons,
      buttonEvent,
      visible: e.visible ?? true,
      shapeId: e.shapeId ?? "default",
      shapeChanged: e.shapeChanged ?? false,
    }
  })

  return normalizeCursorTelemetry({
    schemaVersion: 2,
    assetId: raw.assetId ?? `cursor-events:${raw.recordingId ?? "recording"}`,
    recordingId: raw.recordingId ?? "recording",
    sourceWidth: raw.sourceWidth ?? 1920,
    sourceHeight: raw.sourceHeight ?? 1080,
    sampleRateHz: raw.sampleRateHz ?? 60,
    captureBounds: raw.captureBounds ?? {
      x: 0,
      y: 0,
      width: raw.sourceWidth ?? 1920,
      height: raw.sourceHeight ?? 1080,
    },
    coordinateTransform: raw.coordinateTransform ?? {
      a00: 1,
      a01: 0,
      a10: 0,
      a11: 1,
      b0: 0,
      b1: 0,
    },
    events,
  })
}

interface WasmEngine {
  evaluate: (
    timeMs: number,
    settings: CursorSettings,
  ) => ReturnType<ReturnType<typeof createCursorEngine>["evaluate"]>
  evaluateMotionSamples: CursorEngine["evaluateMotionSamples"]
  evaluateMotionPlan: (
    timeMs: number,
    motionPlan: RenderPlanZoomMotionPlan,
  ) => { x: number; y: number } | null
  fit: (
    sourceX: number,
    sourceY: number,
    targetWidth: number,
    targetHeight: number,
    padding: number,
  ) => { x: number; y: number }
}

function createWasmEngine(telemetry: CursorTelemetryFile): WasmEngine {
  const raw = new WasmCursorEngine(JSON.stringify(telemetry), JSON.stringify({}))
  // Exercise the production bridge: packed Float64Array frames decoded through
  // the same wrapper the preview uses.
  const wrapped = wrapWasmCursorEngine(raw, telemetry)
  return {
    evaluate: wrapped.evaluate,
    evaluateMotionSamples: wrapped.evaluateMotionSamples,
    evaluateMotionPlan: (timeMs, motionPlan) =>
      JSON.parse(raw.evaluate_motion_plan(JSON.stringify(motionPlan), timeMs)),
    fit: (sourceX, sourceY, targetWidth, targetHeight, padding) =>
      JSON.parse(raw.fit(sourceX, sourceY, targetWidth, targetHeight, padding)),
  }
}

function framesAreEqual(
  wasm: ReturnType<WasmEngine["evaluate"]>,
  ts: ReturnType<ReturnType<typeof createCursorEngine>["evaluate"]>,
) {
  expect(wasm.sourceTimeMs).toBeCloseTo(ts.sourceTimeMs, 5)
  expect(wasm.sourceX).toBeCloseTo(ts.sourceX, 1)
  expect(wasm.sourceY).toBeCloseTo(ts.sourceY, 1)
  expect(wasm.visible).toBe(ts.visible)
  expect(wasm.iconVisible).toBe(ts.iconVisible)
  expect(wasm.opacity).toBeCloseTo(ts.opacity, 2)
  expect(wasm.isIdle).toBe(ts.isIdle)
  expect(wasm.shapeId).toBe(ts.shapeId)
  expect(wasm.velocityPxPerSec).toBeCloseTo(ts.velocityPxPerSec, 1)
  expect(wasm.clickScale).toBeCloseTo(ts.clickScale, 3)
  expect(wasm.activeClicks.length).toBe(ts.activeClicks.length)
  for (let i = 0; i < wasm.activeClicks.length; i++) {
    expect(wasm.activeClicks[i].button).toBe(ts.activeClicks[i].button)
    expect(wasm.activeClicks[i].startMs).toBe(ts.activeClicks[i].startMs)
    expect(wasm.activeClicks[i].sourceX).toBeCloseTo(ts.activeClicks[i].sourceX, 1)
    expect(wasm.activeClicks[i].sourceY).toBeCloseTo(ts.activeClicks[i].sourceY, 1)
    expect(wasm.activeClicks[i].progress).toBeCloseTo(ts.activeClicks[i].progress, 2)
    expect(wasm.activeClicks[i].intensity).toBeCloseTo(ts.activeClicks[i].intensity, 2)
    expect(wasm.activeClicks[i].expand).toBeCloseTo(ts.activeClicks[i].expand, 2)
    expect(wasm.activeClicks[i].fade).toBeCloseTo(ts.activeClicks[i].fade, 2)
  }
}

describe("cursor engine cross-language parity", () => {
  it("wasm and typescript produce identical source positions for the 100dpi fixture", () => {
    const telemetry = loadFixture("cursor-v1-100dpi-10s.json")
    const tsEngine = createCursorEngine(telemetry)
    const wasmEngine = createWasmEngine(telemetry)

    const times = [0, 33, 123, 1000, 2501, 5000, 9999]
    for (const timeMs of times) {
      framesAreEqual(
        wasmEngine.evaluate(timeMs, defaultCursorSettings),
        tsEngine.evaluate(timeMs, defaultCursorSettings),
      )
    }
  })

  it("wasm and typescript produce identical source positions for the left-clicks fixture", () => {
    const telemetry = loadFixture("cursor-v1-left-clicks-10s.json")
    const tsEngine = createCursorEngine(telemetry)
    const wasmEngine = createWasmEngine(telemetry)

    const times = [0, 50, 250, 800, 1500, 5000]
    for (const timeMs of times) {
      framesAreEqual(
        wasmEngine.evaluate(timeMs, defaultCursorSettings),
        tsEngine.evaluate(timeMs, defaultCursorSettings),
      )
    }

    // Verify parity specifically under cinematic smoothing settings
    const cinematicSettings: CursorSettings = {
      ...defaultCursorSettings,
      smoothMovement: true,
      smoothFactor: 0.15,
      clickPressAnimation: true,
    }
    for (const timeMs of [0, 50, 250, 800, 1500, 5000]) {
      framesAreEqual(
        wasmEngine.evaluate(timeMs, cinematicSettings),
        tsEngine.evaluate(timeMs, cinematicSettings),
      )
    }
  })

  it("wasm and typescript produce identical source positions for the recovery-gap fixture", () => {
    const telemetry = loadFixture("cursor-v1-recovery-gap-10s.json")
    const tsEngine = createCursorEngine(telemetry)
    const wasmEngine = createWasmEngine(telemetry)

    const times = [0, 100, 500, 1500, 3000, 9999]
    for (const timeMs of times) {
      framesAreEqual(
        wasmEngine.evaluate(timeMs, defaultCursorSettings),
        tsEngine.evaluate(timeMs, defaultCursorSettings),
      )
    }
  })

  it("click press spring is identical between wasm and typescript", () => {
    // Synthetic 120 Hz telemetry at (500, 400) covering a tap, a double
    // click, a 1.5 s drag, a right click, and a press split by a telemetry
    // gap (down 6000, silent until 7000, held through 7496, up at 7500).
    const presses = [
      { button: "left", downMs: 1_000, upMs: 1_090 },
      { button: "left", downMs: 2_000, upMs: 2_070 },
      { button: "left", downMs: 2_150, upMs: 2_220 },
      { button: "left", downMs: 3_000, upMs: 4_500 },
      { button: "right", downMs: 5_000, upMs: 5_090 },
    ] as const
    const times = new Set<number>()
    for (let t = 0; t <= 8_000; t += 8) {
      // The gap: no samples between 6008 and 7000.
      if (t > 6_008 && t < 7_000) continue
      times.add(t)
    }
    for (const press of presses) {
      times.add(press.downMs)
      times.add(press.upMs)
    }
    times.add(7_500)
    const events = [...times]
      .sort((left, right) => left - right)
      .map((tMs) => {
        let buttonEvent = "none"
        for (const press of presses) {
          if (tMs === press.downMs) buttonEvent = `${press.button}-down`
          else if (tMs === press.upMs) buttonEvent = `${press.button}-up`
          else if (tMs > press.downMs && tMs < press.upMs) buttonEvent = `${press.button}-held`
        }
        if (tMs === 6_000) buttonEvent = "left-down"
        else if ((tMs > 6_000 && tMs <= 6_008) || (tMs >= 7_000 && tMs < 7_500)) {
          buttonEvent = "left-held"
        } else if (tMs === 7_500) buttonEvent = "left-up"
        const heldLeft =
          (tMs >= 6_000 && tMs < 7_500) ||
          presses.some(
            (press) => press.button === "left" && tMs >= press.downMs && tMs < press.upMs,
          )
        const heldRight = presses.some(
          (press) => press.button === "right" && tMs >= press.downMs && tMs < press.upMs,
        )
        return {
          tMs,
          rawX: 500,
          rawY: 400,
          sourceX: 500,
          sourceY: 400,
          buttons: { left: heldLeft, right: heldRight, middle: false, x1: false, x2: false },
          buttonEvent,
          visible: true,
          shapeId: "arrow",
          shapeChanged: false,
        }
      })
    const telemetry = normalizeCursorTelemetry({
      recordingId: "parity-press",
      sourceWidth: 1920,
      sourceHeight: 1080,
      sampleRateHz: 120,
      events,
    })
    const tsEngine = createCursorEngine(telemetry)
    const wasmEngine = createWasmEngine(telemetry)

    const settingsVariants: CursorSettings[] = [
      defaultCursorSettings,
      { ...defaultCursorSettings, rightClickEnabled: false },
      { ...defaultCursorSettings, clickPressAnimation: false },
    ]
    for (const settings of settingsVariants) {
      for (let timeMs = 0; timeMs <= 8_000; timeMs += 5) {
        const wasm = wasmEngine.evaluate(timeMs, settings).clickScale
        const ts = tsEngine.evaluate(timeMs, settings).clickScale
        expect(wasm, `clickScale at ${timeMs}ms`).toBeCloseTo(ts, 6)
      }
    }
  })

  it("cubic motion-plan evaluation is identical between wasm and typescript", () => {
    const telemetry = loadFixture("cursor-v1-100dpi-10s.json")
    const tsEngine = createCursorEngine(telemetry)
    const wasmEngine = createWasmEngine(telemetry)
    const motionPlan: RenderPlanZoomMotionPlan = {
      version: 1,
      kind: "cubic-bezier",
      segments: [
        {
          startMs: 100,
          endMs: 1_100,
          start: { x: 0, y: 0 },
          control1: { x: 0, y: 0 },
          control2: { x: 100, y: 100 },
          end: { x: 100, y: 100 },
        },
        {
          startMs: 1_100,
          endMs: 2_100,
          start: { x: 100, y: 100 },
          control1: { x: 100, y: 100 },
          control2: { x: 200, y: 0 },
          end: { x: 200, y: 0 },
        },
      ],
    }

    for (const timeMs of [0, 600, 1_100, 1_600, 3_000]) {
      const wasm = wasmEngine.evaluateMotionPlan(timeMs, motionPlan)
      const ts = tsEngine.evaluateMotionPlan(timeMs, motionPlan)
      expect(wasm).not.toBeNull()
      expect(ts).not.toBeNull()
      expect(wasm?.x).toBeCloseTo(ts?.x ?? 0, 10)
      expect(wasm?.y).toBeCloseTo(ts?.y ?? 0, 10)
    }
  })

  it("fit transforms are identical between wasm and typescript", () => {
    const telemetry = loadFixture("cursor-v1-100dpi-10s.json")
    const wasmEngine = createWasmEngine(telemetry)

    const points = [
      { x: 0, y: 0 },
      { x: 960, y: 540 },
      { x: 1920, y: 1080 },
    ]
    for (const point of points) {
      const wasm = wasmEngine.fit(point.x, point.y, 1920, 1080, 0)
      const ts = fitCursorPoint(point, telemetry, 1920, 1080, { clampToSource: true })
      expect(wasm.x).toBeCloseTo(ts.x, 1)
      expect(wasm.y).toBeCloseTo(ts.y, 1)
    }
  })

  it("pushes settings across the bridge only when they change", () => {
    const telemetry = loadFixture("cursor-v1-100dpi-10s.json")
    const raw = new WasmCursorEngine(JSON.stringify(telemetry), JSON.stringify({}))
    const setSettings = vi.spyOn(raw, "set_settings")
    const engine = wrapWasmCursorEngine(raw, telemetry)

    engine.evaluate(100, defaultCursorSettings)
    engine.evaluate(200, defaultCursorSettings)
    expect(setSettings).toHaveBeenCalledTimes(1)

    engine.evaluate(300, { ...defaultCursorSettings, smoothMovement: false })
    expect(setSettings).toHaveBeenCalledTimes(2)

    engine.dispose?.()
  })

  it("dispose frees the wasm instance, is idempotent, and turns evaluate into a no-op", () => {
    const telemetry = loadFixture("cursor-v1-100dpi-10s.json")
    const raw = new WasmCursorEngine(JSON.stringify(telemetry), JSON.stringify({}))
    const engine: CursorEngine = wrapWasmCursorEngine(raw, telemetry)

    expect(engine.evaluate(100, defaultCursorSettings).visible).toBe(true)

    engine.dispose?.()
    engine.dispose?.()

    const frame = engine.evaluate(100, defaultCursorSettings)
    expect(frame.visible).toBe(false)
    expect(frame.opacity).toBe(0)
    expect(frame.activeClicks).toEqual([])
    // Motion-plan evaluation is pure TypeScript and keeps working.
    expect(
      engine.evaluateMotionPlan(0, { version: 1, kind: "cubic-bezier", segments: [] }),
    ).toBeNull()
  })

  it("evaluateMotionSamples is identical between wasm and typescript", () => {
    const telemetry = loadFixture("cursor-v1-left-clicks-10s.json")
    const tsEngine = createCursorEngine(telemetry)
    const wasmEngine = createWasmEngine(telemetry)
    const settings: CursorSettings = {
      ...defaultCursorSettings,
      smoothMovement: true,
      smoothFactor: 0.18,
      clickPressAnimation: true,
    }

    for (const timeMs of [50, 250, 800, 1500, 4200]) {
      for (const [shutter, samples] of [
        [0, 1],
        [0.5, 5],
        [1, 16],
      ] as const) {
        const wasmSamples = wasmEngine.evaluateMotionSamples(
          timeMs,
          1000 / 30,
          shutter,
          samples,
          settings,
        )
        const tsSamples = tsEngine.evaluateMotionSamples(
          timeMs,
          1000 / 30,
          shutter,
          samples,
          settings,
        )
        expect(wasmSamples.length).toBe(tsSamples.length)
        for (let i = 0; i < tsSamples.length; i++) {
          expect(wasmSamples[i].x).toBeCloseTo(tsSamples[i].x, 2)
          expect(wasmSamples[i].y).toBeCloseTo(tsSamples[i].y, 2)
        }
      }
    }
  })

  it("app-drawn hidden runs are identical between wasm and typescript for both icon settings", () => {
    const hidden = (tMs: number, x: number, y: number, buttonEvent = "none", left = false) => ({
      tMs,
      rawX: x,
      rawY: y,
      sourceX: x,
      sourceY: y,
      buttons: { left, right: false, middle: false, x1: false, x2: false },
      buttonEvent,
      visible: false,
      shapeId: "unknown",
      shapeChanged: false,
    })
    const telemetry = normalizeCursorTelemetry({
      recordingId: "app-drawn-parity",
      sourceWidth: 1920,
      sourceHeight: 1080,
      sampleRateHz: 60,
      events: [
        hidden(0, 100, 100),
        hidden(16, 100, 100),
        hidden(32, 100, 100),
        hidden(48, 102, 100),
        hidden(64, 104, 100),
        hidden(80, 104, 100),
      ],
    })
    const tsEngine = createCursorEngine(telemetry)
    const wasmEngine = createWasmEngine(telemetry)

    for (const showOverAppPointer of [false, true]) {
      const settings: CursorSettings = { ...defaultCursorSettings, showOverAppPointer }
      for (const timeMs of [0, 16, 32, 48, 64, 80]) {
        framesAreEqual(wasmEngine.evaluate(timeMs, settings), tsEngine.evaluate(timeMs, settings))
      }
    }
  })
})
