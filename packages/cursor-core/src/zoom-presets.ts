import type { ZoomEasing, ZoomPreset } from "@recordforge/contracts"

/**
 * Camera tracking speeds for follow-cursor zoom segments. The schema enum in
 * contracts is duplicated as a literal list (`z.enum(["relaxed", "balanced",
 * "tight"])`) because contracts cannot import from this package.
 */
export const followSpeedSchemaValues = ["relaxed", "balanced", "tight"] as const
export type FollowSpeed = (typeof followSpeedSchemaValues)[number]

export interface ZoomPresetDefinition {
  id: ZoomPreset
  label: string
  description: string
  scale: number
  easing: ZoomEasing
  transitionInMs: number
  transitionOutMs: number
  clickDurationMs: number
  dwellTailMs: number
  followSpeed: FollowSpeed
}

/**
 * Single source of truth for zoom preset behavior: suggestion generation,
 * manual segment building, the settings UI, and the follow camera all read
 * from this table instead of keeping parallel per-preset literals.
 */
export const ZOOM_PRESETS: Record<ZoomPreset, ZoomPresetDefinition> = {
  subtle: {
    id: "subtle",
    label: "Subtle",
    description: "Gentle push-ins that keep context",
    scale: 1.25,
    easing: "smooth",
    transitionInMs: 450,
    transitionOutMs: 450,
    clickDurationMs: 900,
    dwellTailMs: 450,
    followSpeed: "relaxed",
  },
  "product-demo": {
    id: "product-demo",
    label: "Product demo",
    description: "Balanced focus on every click",
    scale: 1.5,
    easing: "smooth",
    transitionInMs: 450,
    transitionOutMs: 450,
    clickDurationMs: 1_200,
    dwellTailMs: 600,
    followSpeed: "balanced",
  },
  cinematic: {
    id: "cinematic",
    label: "Cinematic",
    description: "Slow, dramatic camera moves",
    scale: 1.8,
    easing: "cinematic",
    transitionInMs: 700,
    transitionOutMs: 700,
    clickDurationMs: 1_800,
    dwellTailMs: 900,
    followSpeed: "relaxed",
  },
  developer: {
    id: "developer",
    label: "Developer",
    description: "Tight framing for code and small UI",
    scale: 2.2,
    easing: "smooth",
    transitionInMs: 320,
    transitionOutMs: 320,
    clickDurationMs: 1_400,
    dwellTailMs: 700,
    followSpeed: "tight",
  },
  "manual-only": {
    id: "manual-only",
    label: "Manual only",
    description: "No automatic zooms",
    scale: 1.5,
    easing: "smooth",
    transitionInMs: 450,
    transitionOutMs: 450,
    clickDurationMs: 0,
    dwellTailMs: 0,
    followSpeed: "balanced",
  },
}

/**
 * Critically damped camera smooth time per follow speed, in seconds. Lower
 * values track the cursor faster; "relaxed" intentionally glides calmly.
 */
export const FOLLOW_SPEED_SMOOTH_TIME_S: Record<FollowSpeed, number> = {
  relaxed: 0.55,
  balanced: 0.38,
  tight: 0.24,
}

/**
 * Half-width/half-height of the central steady comfort zone per follow speed,
 * as a fraction of the active crop dimensions (e.g. 0.22 = central 44% stays
 * rock-steady while the user works locally).
 */
export const FOLLOW_SPEED_DEADZONE_RATIO: Record<FollowSpeed, number> = {
  relaxed: 0.28,
  balanced: 0.22,
  tight: 0.15,
}

/**
 * Duration (ms) a cursor must stay outside the steady comfort zone before the
 * follow camera unlocks and glides to re-frame (rejects brief accidental flicks).
 */
export const FOLLOW_SPEED_CONFIRM_MS: Record<FollowSpeed, number> = {
  relaxed: 140,
  balanced: 100,
  tight: 60,
}

/**
 * Resolve the effective follow speed for a zoom segment.
 */
export function resolveFollowSpeedForSegment(segment: {
  followSpeed?: FollowSpeed
  preset?: ZoomPreset
}): FollowSpeed {
  return (
    segment.followSpeed ??
    (segment.preset ? ZOOM_PRESETS[segment.preset].followSpeed : undefined) ??
    "balanced"
  )
}

/**
 * Detects legacy auto-generated segments that stamped the old 8% deadzone and
 * 0.25 smoothing alpha verbatim so they automatically inherit the calmer
 * steady zone paired with their followSpeed.
 */
export function isLegacyAutoFollowDefaults(segment: {
  followDeadzonePercent?: number
  followSmoothingAlpha?: number
  followSpeed?: FollowSpeed
}): boolean {
  return (
    segment.followSpeed !== undefined &&
    segment.followDeadzonePercent !== undefined &&
    Math.abs(segment.followDeadzonePercent - 0.08) < 1e-6 &&
    segment.followSmoothingAlpha !== undefined &&
    Math.abs(segment.followSmoothingAlpha - 0.25) < 1e-6
  )
}

/**
 * True when the segment specifies a user-authored steady-zone override rather
 * than inheriting its follow speed preset or legacy auto defaults.
 */
export function hasCustomFollowDeadzone(segment: {
  followDeadzonePercent?: number
  followSmoothingAlpha?: number
  followSpeed?: FollowSpeed
}): boolean {
  return (
    segment.followDeadzonePercent !== undefined &&
    Number.isFinite(segment.followDeadzonePercent) &&
    !isLegacyAutoFollowDefaults(segment)
  )
}

/**
 * Resolve the steady comfort zone ratio for a follow-cursor zoom segment.
 */
export function resolveFollowDeadzoneRatio(segment: {
  followDeadzonePercent?: number
  followSmoothingAlpha?: number
  followSpeed?: FollowSpeed
  preset?: ZoomPreset
}): number {
  if (hasCustomFollowDeadzone(segment) && segment.followDeadzonePercent !== undefined) {
    return Math.min(0.42, Math.max(0, segment.followDeadzonePercent))
  }
  return FOLLOW_SPEED_DEADZONE_RATIO[resolveFollowSpeedForSegment(segment)]
}
