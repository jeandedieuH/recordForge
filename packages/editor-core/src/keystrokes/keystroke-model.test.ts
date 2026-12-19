import { describe, expect, it } from "vitest"
import { defaultCursorSettings, type TimelineState } from "@recordforge/contracts"
import {
  capsKey,
  eventCaps,
  normalizeKeystrokeEvents,
  normalizeV1Event,
  resolveKeystrokeTimelineTimes,
} from "./keystroke-model"

function screenState(
  clips: Array<{
    startMs: number
    durationMs: number
    sourceInMs: number
    sourceOutMs: number
    speed: number
  }>,
): TimelineState {
  return {
    version: 1,
    id: "project",
    name: "Keystrokes",
    recordingId: "rec",
    canvas: {
      width: 1920,
      height: 1080,
      fps: 30,
      background: "#000000",
      padding: 0,
      borderRadius: 0,
      shadow: false,
      cursorSettings: defaultCursorSettings,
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
        clips: clips.map((clip, index) => ({
          id: `clip-${index}`,
          kind: "screen" as const,
          assetId: "asset",
          ...clip,
        })),
      },
    ],
    markers: [],
    createdAt: "2026-12-01T00:00:00Z",
    updatedAt: "2026-12-01T00:00:00Z",
  }
}

describe("normalizeV1Event", () => {
  it("splits modifier labels into structured events", () => {
    expect(normalizeV1Event({ tMs: 100, label: "Ctrl+Shift+S" })).toEqual({
      tMs: 100,
      key: "S",
      modifiers: ["ctrl", "shift"],
    })
  })

  it("maps Win and Cmd to meta in canonical order", () => {
    expect(normalizeV1Event({ tMs: 0, label: "Ctrl+Alt+Shift+Cmd+P" })).toEqual({
      tMs: 0,
      key: "P",
      modifiers: ["ctrl", "alt", "shift", "meta"],
    })
    expect(normalizeV1Event({ tMs: 0, label: "Win+D" })).toEqual({
      tMs: 0,
      key: "D",
      modifiers: ["meta"],
    })
  })

  it("rejects labels without a modifier (privacy rule)", () => {
    expect(normalizeV1Event({ tMs: 0, label: "S" })).toBeNull()
    expect(normalizeV1Event({ tMs: 0, label: "" })).toBeNull()
  })
})

describe("normalizeKeystrokeEvents", () => {
  it("sorts and normalizes mixed v1/v2 input", () => {
    const events = normalizeKeystrokeEvents([
      { tMs: 500, label: "Ctrl+V" },
      { tMs: 100, key: "C", modifiers: ["ctrl"] },
    ])
    expect(events.map((e) => e.tMs)).toEqual([100, 500])
    expect(events[1]).toEqual({ tMs: 500, key: "V", modifiers: ["ctrl"] })
  })
})

describe("resolveKeystrokeTimelineTimes", () => {
  it("maps source times through trimmed and sped-up screen clips", () => {
    const state = screenState([
      { startMs: 1_000, durationMs: 2_000, sourceInMs: 5_000, sourceOutMs: 9_000, speed: 2 },
    ])
    // 7000 in source is 2 s into a 2× clip that starts at 1 s → 2000 on the timeline.
    expect(resolveKeystrokeTimelineTimes(state, [{ tMs: 7_000 }])).toEqual([2_000])
  })

  it("drops trimmed-away events, ignores non-finite times and keeps times sorted", () => {
    const state = screenState([
      { startMs: 0, durationMs: 1_000, sourceInMs: 0, sourceOutMs: 1_000, speed: 1 },
      { startMs: 2_000, durationMs: 1_000, sourceInMs: 5_000, sourceOutMs: 6_000, speed: 1 },
    ])
    const times = resolveKeystrokeTimelineTimes(state, [
      { tMs: 5_500 },
      { tMs: 3_000 },
      { tMs: 500 },
      { tMs: Number.NaN },
    ])
    expect(times).toEqual([500, 2_500])
  })

  it("returns one time per clip when a source range is shown twice", () => {
    const state = screenState([
      { startMs: 0, durationMs: 1_000, sourceInMs: 0, sourceOutMs: 2_000, speed: 2 },
      { startMs: 4_000, durationMs: 1_000, sourceInMs: 0, sourceOutMs: 2_000, speed: 2 },
    ])
    expect(resolveKeystrokeTimelineTimes(state, [{ tMs: 1_000 }])).toEqual([500, 4_500])
  })
})

describe("eventCaps", () => {
  it("renders macOS modifiers as glyphs in symbol mode", () => {
    const caps = eventCaps(
      { tMs: 0, key: "P", modifiers: ["meta", "shift"] },
      { platform: "macos", modifierStyle: "symbols" },
    )
    expect(caps).toEqual([
      { glyphId: "mod-shift", text: null, isModifier: true },
      { glyphId: "mod-meta-cmd", text: null, isModifier: true },
      { glyphId: null, text: "P", isModifier: false },
    ])
  })

  it("renders Windows modifiers as text, meta as the logo glyph", () => {
    const caps = eventCaps(
      { tMs: 0, key: "S", modifiers: ["ctrl", "meta"] },
      { platform: "windows", modifierStyle: "symbols" },
    )
    expect(caps).toEqual([
      { glyphId: null, text: "Ctrl", isModifier: true },
      { glyphId: "mod-meta-win", text: null, isModifier: true },
      { glyphId: null, text: "S", isModifier: false },
    ])
  })

  it("text mode forces names on every platform", () => {
    const caps = eventCaps(
      { tMs: 0, key: "Z", modifiers: ["meta"] },
      { platform: "macos", modifierStyle: "text" },
    )
    expect(caps[0]).toEqual({ glyphId: null, text: "Cmd", isModifier: true })
  })

  it("maps named keys to icon glyphs and keeps Esc as text", () => {
    const caps = eventCaps(
      { tMs: 0, key: "Enter", modifiers: ["ctrl"] },
      { platform: "windows", modifierStyle: "symbols" },
    )
    expect(caps[1]).toEqual({ glyphId: "enter", text: null, isModifier: false })
    const esc = eventCaps(
      { tMs: 0, key: "Esc", modifiers: ["ctrl"] },
      { platform: "windows", modifierStyle: "symbols" },
    )
    expect(esc[1]).toEqual({ glyphId: null, text: "Esc", isModifier: false })
  })

  it("capsKey distinguishes shapes for repeat merging", () => {
    const a = eventCaps(
      { tMs: 0, key: "C", modifiers: ["ctrl"] },
      { platform: "windows", modifierStyle: "symbols" },
    )
    const b = eventCaps(
      { tMs: 0, key: "V", modifiers: ["ctrl"] },
      { platform: "windows", modifierStyle: "symbols" },
    )
    const a2 = eventCaps(
      { tMs: 0, key: "C", modifiers: ["ctrl"] },
      { platform: "windows", modifierStyle: "symbols" },
    )
    expect(capsKey(a)).not.toBe(capsKey(b))
    expect(capsKey(a)).toBe(capsKey(a2))
  })
})
