import { describe, expect, it } from "vitest"
import { zoomPresetSchema } from "@recordforge/contracts"
import {
  FOLLOW_SPEED_CONFIRM_MS,
  FOLLOW_SPEED_DEADZONE_RATIO,
  FOLLOW_SPEED_SMOOTH_TIME_S,
  ZOOM_PRESETS,
  followSpeedSchemaValues,
  hasCustomFollowDeadzone,
  resolveFollowDeadzoneRatio,
  resolveFollowSpeedForSegment,
  type FollowSpeed,
} from "./zoom-presets"

describe("zoom presets", () => {
  it("covers every schema preset exactly once", () => {
    const schemaValues = zoomPresetSchema.options
    expect(Object.keys(ZOOM_PRESETS).sort()).toEqual([...schemaValues].sort())
    for (const preset of schemaValues) {
      expect(ZOOM_PRESETS[preset].id).toBe(preset)
    }
  })

  it("keeps the settled scale and transition values per preset", () => {
    expect(ZOOM_PRESETS.subtle).toMatchObject({
      label: "Subtle",
      scale: 1.25,
      easing: "smooth",
      transitionInMs: 450,
      transitionOutMs: 450,
      clickDurationMs: 900,
      dwellTailMs: 450,
      followSpeed: "relaxed",
    })
    expect(ZOOM_PRESETS["product-demo"]).toMatchObject({
      label: "Product demo",
      scale: 1.5,
      easing: "smooth",
      transitionInMs: 450,
      transitionOutMs: 450,
      clickDurationMs: 1_200,
      dwellTailMs: 600,
      followSpeed: "balanced",
    })
    expect(ZOOM_PRESETS.cinematic).toMatchObject({
      label: "Cinematic",
      scale: 1.8,
      easing: "cinematic",
      transitionInMs: 700,
      transitionOutMs: 700,
      clickDurationMs: 1_800,
      dwellTailMs: 900,
      followSpeed: "relaxed",
    })
    expect(ZOOM_PRESETS.developer).toMatchObject({
      label: "Developer",
      scale: 2.2,
      easing: "smooth",
      transitionInMs: 320,
      transitionOutMs: 320,
      clickDurationMs: 1_400,
      dwellTailMs: 700,
      followSpeed: "tight",
    })
    expect(ZOOM_PRESETS["manual-only"]).toMatchObject({
      label: "Manual only",
      scale: 1.5,
      easing: "smooth",
      transitionInMs: 450,
      transitionOutMs: 450,
      clickDurationMs: 0,
      dwellTailMs: 0,
      followSpeed: "balanced",
    })
  })

  it("orders follow smooth times, deadzone ratios, and confirmation windows", () => {
    expect(FOLLOW_SPEED_SMOOTH_TIME_S.relaxed).toBe(0.55)
    expect(FOLLOW_SPEED_SMOOTH_TIME_S.balanced).toBe(0.38)
    expect(FOLLOW_SPEED_SMOOTH_TIME_S.tight).toBe(0.24)
    expect(FOLLOW_SPEED_DEADZONE_RATIO.relaxed).toBe(0.28)
    expect(FOLLOW_SPEED_DEADZONE_RATIO.balanced).toBe(0.22)
    expect(FOLLOW_SPEED_DEADZONE_RATIO.tight).toBe(0.15)
    expect(FOLLOW_SPEED_CONFIRM_MS.relaxed).toBe(140)
    expect(FOLLOW_SPEED_CONFIRM_MS.balanced).toBe(100)
    expect(FOLLOW_SPEED_CONFIRM_MS.tight).toBe(60)
    const values: FollowSpeed[] = [...followSpeedSchemaValues]
    expect(values.every((speed) => FOLLOW_SPEED_SMOOTH_TIME_S[speed] !== undefined)).toBe(true)
    expect(values.every((speed) => FOLLOW_SPEED_DEADZONE_RATIO[speed] !== undefined)).toBe(true)
    expect(values.every((speed) => FOLLOW_SPEED_CONFIRM_MS[speed] !== undefined)).toBe(true)
  })

  it("migrates legacy auto defaults while honoring explicit deadzone overrides", () => {
    const legacy = {
      followSpeed: "balanced" as const,
      followDeadzonePercent: 0.08,
      followSmoothingAlpha: 0.25,
    }
    expect(hasCustomFollowDeadzone(legacy)).toBe(false)
    expect(resolveFollowDeadzoneRatio(legacy)).toBe(0.22)
    expect(resolveFollowSpeedForSegment({ preset: "cinematic" })).toBe("relaxed")
    expect(resolveFollowDeadzoneRatio({ preset: "cinematic" })).toBe(0.28)

    const explicitTiny = { followDeadzonePercent: 0.01, followSmoothingAlpha: 1 }
    expect(hasCustomFollowDeadzone(explicitTiny)).toBe(true)
    expect(resolveFollowDeadzoneRatio(explicitTiny)).toBe(0.01)

    const explicitCustom = { followSpeed: "balanced" as const, followDeadzonePercent: 0.35 }
    expect(hasCustomFollowDeadzone(explicitCustom)).toBe(true)
    expect(resolveFollowDeadzoneRatio(explicitCustom)).toBe(0.35)
  })
})
