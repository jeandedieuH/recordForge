// Pure timeline command engine.
// No React or DOM dependencies here.

export * from "@recordforge/domain"
export * from "./camera-presets"
export * from "./presets/preset-registry"
export * from "./text-presets"
export * from "./creator-title-presets"
export * from "./title-preset-helpers"
export * from "./annotation-presets"
export * from "./background-presets"
export { DEFAULT_CANVAS_BACKGROUND } from "./background-presets"
export * from "./background-prefilter"
export * from "./command-records"
export * from "./time-mapping"
export * from "./time-warp"
export * from "./history"
export * from "./commands"
export * from "./engine"
export * from "./grouping"
export * from "./selection"
export * from "./snap"
export * from "./trim-limits"
export * from "./composition"
export * from "./pro-features"
export * from "./camera-shots"
export * from "./camera-layouts"
export * from "./camera-frame"
export * from "./camera-frame-state"
export * from "./camera-frame-gesture"
export * from "./screen-framing"
export * from "./video-layers"
export * from "./zoom-loupe"
export * from "./motion-blur"
export * from "./playback-clock"
export * from "./follow-camera"
export * from "./preview-segments"
export * from "./preview-composition"
export * from "./interaction-transaction"
export * from "./overlay-transaction"
export * from "./smart-zoom-builder"
export * from "./chapters"
export * from "./smart-cut"
export * from "./smart-cut-fillers"
export * from "./camera-silence"
export * from "./face-crop"
export * from "./looks"
export * from "./captions"
export * from "./keystrokes"
export * from "./audio-envelope"
export {
  analyzeCursorTelemetry,
  clampZoomTarget as clampCursorZoomTarget,
  generateSmartZoomSuggestions,
  generateZoomSuggestions,
  zoomTargetForCursorPoint,
} from "@recordforge/cursor-core"
export type {
  CursorAnalysisOptions,
  CursorClickFeature,
  CursorDwellFeature,
  CursorInteractionFeatures,
  CursorMovementFeature,
  CursorSafeEdgeFeature,
  SmartZoomGenerationOptions,
} from "@recordforge/cursor-core"
