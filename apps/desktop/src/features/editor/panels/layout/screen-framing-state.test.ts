import { describe, expect, it } from "vitest"
import {
  defaultCursorSettings,
  type ProjectAsset,
  type TimelineState,
} from "@recordforge/contracts"
import { screenSourceSizeForTimeline } from "./screen-framing-state"

function makeTimeline(): TimelineState {
  const now = "2026-12-01T00:00:00Z"
  return {
    version: 1,
    id: "project",
    name: "Project",
    recordingId: "recording",
    canvas: {
      width: 1080,
      height: 1920,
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
        clips: [
          {
            id: "screen-clip",
            kind: "screen",
            assetId: "screen-asset",
            startMs: 0,
            durationMs: 5_000,
            sourceInMs: 0,
            sourceOutMs: 5_000,
            speed: 1,
          },
        ],
      },
    ],
    markers: [],
    createdAt: now,
    updatedAt: now,
  }
}

function asset(overrides: Partial<ProjectAsset>): ProjectAsset {
  return {
    id: "screen-asset",
    role: "screen",
    path: "screen.mp4",
    status: "available",
    derivativeVersion: 1,
    durationMs: 5_000,
    hasAudio: false,
    ...overrides,
  } as ProjectAsset
}

describe("screenSourceSizeForTimeline", () => {
  it("reads the native dimensions from the screen clip's project asset", () => {
    const size = screenSourceSizeForTimeline(makeTimeline(), [asset({ width: 1920, height: 1080 })])
    expect(size).toEqual({ width: 1920, height: 1080 })
  })

  it("returns null when the asset is missing, unnamed, or has no dimensions", () => {
    expect(screenSourceSizeForTimeline(makeTimeline(), null)).toBeNull()
    expect(screenSourceSizeForTimeline(null, [asset({ width: 1920, height: 1080 })])).toBeNull()
    expect(screenSourceSizeForTimeline(makeTimeline(), [])).toBeNull()
    expect(
      screenSourceSizeForTimeline(makeTimeline(), [
        asset({ id: "other", width: 1920, height: 1080 }),
      ]),
    ).toBeNull()
    expect(
      screenSourceSizeForTimeline(makeTimeline(), [asset({ width: 0, height: 1080 })]),
    ).toBeNull()
    expect(
      screenSourceSizeForTimeline(makeTimeline(), [asset({ width: 1920, height: null })]),
    ).toBeNull()
  })

  it("ignores non-screen tracks and picks the first screen clip with known dimensions", () => {
    const timeline = makeTimeline()
    timeline.tracks.unshift({
      id: "camera",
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
          durationMs: 5_000,
          sourceInMs: 0,
          sourceOutMs: 5_000,
          speed: 1,
          transform: { x: 0, y: 0, width: 320, height: 180, opacity: 1, shape: "rounded" },
        },
      ],
    })
    const size = screenSourceSizeForTimeline(timeline, [
      asset({ id: "camera-asset", role: "webcam", width: 1280, height: 720 }),
      asset({ id: "screen-asset", width: 2560, height: 1440 }),
    ])
    expect(size).toEqual({ width: 2560, height: 1440 })
  })
})
