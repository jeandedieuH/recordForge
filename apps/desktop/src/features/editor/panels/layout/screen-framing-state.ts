import { useSyncExternalStore } from "react"
import type { ProjectAsset, ScreenFramingSettings, TimelineState } from "@recordforge/contracts"
import type { CursorEngine } from "@recordforge/cursor-core"
import {
  resolveScreenFraming,
  resolveScreenFramingSettings,
  screenFramingEligible,
  type ScreenSourceSize,
} from "@recordforge/editor-core"
import { getPlayheadSnapshot, subscribeToPlayhead } from "../../timeline/use-playback-state"

/** Native screen-recording dimensions from the screen clip's project asset. */
export function screenSourceSizeForTimeline(
  timeline: TimelineState | null | undefined,
  assets: readonly ProjectAsset[] | null | undefined,
): ScreenSourceSize | null {
  if (!timeline || !assets || assets.length === 0) return null
  for (const track of timeline.tracks) {
    if (track.kind !== "screen") continue
    for (const clip of track.clips) {
      const asset = assets.find((candidate) => candidate.id === clip.assetId)
      if (
        asset &&
        typeof asset.width === "number" &&
        asset.width > 0 &&
        typeof asset.height === "number" &&
        asset.height > 0
      ) {
        return { width: asset.width, height: asset.height }
      }
    }
  }
  return null
}

export interface ScreenFramingStatus {
  settings: ScreenFramingSettings
  sourceSize: ScreenSourceSize | null
  /** True when the recording would letterbox against the canvas aspect. */
  eligible: boolean | null
  /** True when an unmuted camera clip is visible in the timeline. */
  hasCamera: boolean
  /** True when the user pinned On/Off instead of Auto. */
  pinned: boolean
  /** Switch state: the pinned mode, or the auto rule when eligible. */
  checked: boolean
  /** True when smart fill holds (or transitions through) the frame at the playhead. */
  active: boolean
}

/**
 * Shared state for the Screen framing card and the on-canvas Smart fill pill.
 * The playhead-dependent `active` flag goes through `useSyncExternalStore` and
 * returns a boolean, so the panel only re-renders when the framing flips.
 */
export function useScreenFramingStatus(
  timeline: TimelineState | null,
  assets: readonly ProjectAsset[] | null | undefined,
  cursorEngine: CursorEngine | null | undefined,
): ScreenFramingStatus | null {
  const active = useSyncExternalStore(
    subscribeToPlayhead,
    () => {
      if (!timeline) return false
      const sourceSize = screenSourceSizeForTimeline(timeline, assets)
      if (!sourceSize) return false
      return (
        resolveScreenFraming({
          state: timeline,
          timeMs: getPlayheadSnapshot(),
          sourceSize,
          cursorEngine,
        }).mode !== "fit"
      )
    },
    () => false,
  )

  if (!timeline) return null
  const settings = resolveScreenFramingSettings(timeline.canvas)
  const sourceSize = screenSourceSizeForTimeline(timeline, assets)
  const eligible = sourceSize ? screenFramingEligible(timeline.canvas, sourceSize) : null
  const hasCamera = timeline.tracks.some(
    (track) =>
      track.kind === "camera" &&
      !track.muted &&
      track.clips.some((clip) => clip.kind === "camera" && clip.transform.visible !== false),
  )
  const pinned = settings.mode !== "auto"
  const checked =
    settings.mode === "on" ? true : settings.mode === "off" ? false : (eligible ?? false)
  return { settings, sourceSize, eligible, hasCamera, pinned, checked, active }
}
