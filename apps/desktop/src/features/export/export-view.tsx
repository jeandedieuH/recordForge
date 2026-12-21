import { useEffect, useMemo, useRef, useState } from "react"
import type {
  ExportCodec,
  ExportContainer,
  ExportEncoderPreference,
  ExportFrameRate,
  ExportPreset,
  ExportRange,
  ExportResolution,
  ExportRendererPreference,
  JobDeliveryKind,
  MediaJob,
  ProFeatureKey,
  ProjectExportSettings,
  ProresProfile,
  RenderCaptionMode,
  RenderChapterMode,
  TimelineCanvas,
  TimelineMarker,
  YouTubeAutoPublishSettings,
} from "@recordforge/contracts"
import {
  EXPORT_RESOLUTION_EDGE,
  resolveOutputDimensions,
  resolveOutputFrameRate,
} from "@recordforge/contracts"
import { canvasResolutionTier, formatYouTubeChapters } from "@recordforge/editor-core"
import { Badge, Button, cn } from "@recordforge/ui"
import {
  AlertCircle,
  ArrowLeft,
  Bookmark,
  CheckCircle2,
  SlidersHorizontal,
  SquarePlay,
  Subtitles,
  Zap,
} from "lucide-react"
import { onDeliveryProgress } from "../../lib/delivery"
import { formatDuration } from "../../lib/format"
import { useLicenseStore } from "../../stores/license-store"
import { UploadDialog } from "../storage/components/upload-dialog"
import { ExportChaptersPanel } from "./components/export-chapters-panel"
import { ExportOverlaysPanel } from "./components/export-overlays-panel"
import { ExportPresetsPanel, type ExportPresetOption } from "./components/export-presets-panel"
import { ExportProgressCard } from "./components/export-progress-card"
import { ExportSummaryRail, type ExportTabId } from "./components/export-summary-rail"
import { ExportVideoAudioPanel } from "./components/export-video-audio-panel"
import { YouTubePublishCard } from "./youtube-publish-card"

export type { ExportTabId }

interface ExportViewProps {
  projectName?: string
  canvas?: TimelineCanvas
  durationMs?: number
  exportSettings?: ProjectExportSettings
  captionMode?: RenderCaptionMode
  onCaptionModeChange?: (mode: RenderCaptionMode) => void
  chapterMode?: RenderChapterMode
  onChapterModeChange?: (mode: RenderChapterMode) => void
  onKeystrokeOverlayChange?: (patch: { enabled: boolean }) => void
  // YouTube auto-publish preferences (Pro), persisted per project.
  onYouTubePublishChange?: (settings: YouTubeAutoPublishSettings) => void
  // Re-run one post-export delivery (youtube) on the completed export.
  onRetryDelivery?: (kind: JobDeliveryKind) => void | Promise<void>
  markers?: TimelineMarker[]
  onContainerChange?: (container: ExportContainer) => void
  onPresetChange?: (preset: ExportPreset) => void
  onCodecChange?: (codec: ExportCodec) => void
  onProresProfileChange?: (profile: ProresProfile) => void
  onResolutionChange?: (resolution: ExportResolution) => void
  onFrameRateChange?: (frameRate: ExportFrameRate) => void
  onEncoderChange?: (encoder: ExportEncoderPreference) => void
  onRendererChange?: (renderer: ExportRendererPreference) => void
  /** Display name of the detected hardware encoder, or null when none was found. */
  hardwareEncoderName?: string | null
  onRangeChange?: (range: ExportRange | undefined) => void
  exportJob?: MediaJob | null
  error?: string | null
  onDismissError?: () => void
  onCancelExport?: () => void | Promise<void>
  onRetryExport?: () => void | Promise<void>
  onRevealExport?: () => void | Promise<void>
  onBack: () => void
  onStartExport?: () => void | Promise<void>
}

const MP4_PRESETS: ExportPresetOption[] = [
  {
    id: "fast-share",
    label: "Fast share",
    description: "Small MP4 for quick review",
    details: "H.264 · project fps · fast",
  },
  {
    id: "balanced",
    label: "Balanced",
    description: "Recommended quality and size",
    details: "H.264 · efficient",
  },
  {
    id: "smooth-60fps",
    label: "Smooth 60 fps",
    description: "High framerate for fluid motion",
    details: "H.264 · 60 fps · fluid",
  },
  {
    id: "high-quality",
    label: "High quality",
    description: "More detail for final delivery",
    details: "H.264 · CRF 18 · AAC 192k",
  },
  {
    id: "ultra-4k",
    label: "Ultra 4K",
    description: "Crisp 3840×2160 UHD output",
    details: "H.264/HEVC · 4K · pristine",
  },
  {
    id: "ultra-4k-60",
    label: "Ultra 4K 60 fps",
    description: "Ultimate high-framerate UHD presentation",
    details: "H.264/HEVC · 4K60 · broadcast",
  },
  {
    id: "vertical",
    label: "Vertical",
    description: "Use a vertical project canvas (9:16 or 4:5)",
    details: "MP4 · social framing",
  },
  {
    id: "square",
    label: "Square",
    description: "Use a 1:1 project canvas",
    details: "MP4 · social framing",
  },
  {
    id: "selected-range",
    label: "Selected range",
    description: "Export only the chosen timeline range",
    details: "Non-destructive · remapped time",
  },
]

const GIF_PRESETS: ExportPresetOption[] = [
  {
    id: "gif-balanced",
    label: "Balanced GIF",
    description: "Scaled to 540p at 20 fps for balanced size and crisp UI text",
    details: "GIF · 960px max · 20 fps · Bayer dither",
  },
  {
    id: "gif-fast",
    label: "Fast GIF (Web & Chat)",
    description: "Compact 360p at 15 fps optimized for Slack, Discord, and PRs",
    details: "GIF · 640px max · 15 fps · Lightweight",
  },
  {
    id: "gif-high-quality",
    label: "High quality GIF",
    description: "Full resolution at 30 fps with Floyd-Steinberg dither (large file)",
    details: "GIF · Original px · 30 fps · Max fidelity",
  },
  {
    id: "selected-range",
    label: "Selected range",
    description: "Export chosen range as animated GIF",
    details: "Non-destructive · animated GIF",
  },
]

const WEBP_PRESETS: ExportPresetOption[] = [
  {
    id: "webp-balanced",
    label: "Balanced WebP",
    description: "Scaled to 1280px at 24 fps for lightweight, crisp screen demos",
    details: "WebP · 1280px max · 24 fps · 24-bit color",
  },
  {
    id: "webp-fast",
    label: "Fast WebP (Web & Chat)",
    description: "Compact 800px at 15 fps optimized for Slack, Discord, and PRs",
    details: "WebP · 800px max · 15 fps · Ultra-compact",
  },
  {
    id: "webp-high-quality",
    label: "High quality WebP",
    description: "Full resolution at 30 fps with high quality for sharp UI text",
    details: "WebP · Original px · 30 fps · Max fidelity",
  },
  {
    id: "webp-lossless",
    label: "Lossless WebP",
    description: "Pixel-perfect lossless rendering for text and vector coding demos",
    details: "WebP · Original px · 30 fps · Lossless",
  },
  {
    id: "selected-range",
    label: "Selected range",
    description: "Export chosen range as animated WebP",
    details: "Non-destructive · animated WebP",
  },
]

/** Presets requiring a Pro license, mapped to the feature key that owns them. */
export const PRO_PRESETS: Partial<Record<ExportPreset, ProFeatureKey>> = {
  "ultra-4k": "high-res-export",
  "ultra-4k-60": "high-res-export",
  vertical: "custom-aspect-ratio",
  square: "custom-aspect-ratio",
}

/** Output raster tiers, largest last (options above the canvas are hidden). */
export const EXPORT_RESOLUTIONS: ExportResolution[] = ["canvas", "720p", "1080p", "1440p", "2160p"]

/** Output frame-rate tiers; `project` keeps the canvas grid. */
export const EXPORT_FRAME_RATES: ExportFrameRate[] = ["project", "24", "30", "60"]

/** Tiers above 1080p are Pro — Free exports are capped at 1080p in Rust. */
export const PRO_RESOLUTIONS: ExportResolution[] = ["1440p", "2160p"]

export const ANIMATION_MAX_DURATION_MS = 60_000

// The GIF encoder builds one global palette and animated WebP frames are
// buffered for whole-animation compression, so FFmpeg holds every frame in
// RAM until the stream ends; animation exports are capped at one minute
// (mirrored by MAX_ANIMATION_DURATION_MS in Rust). The Selected range preset
// is judged by its range length rather than the whole timeline. A
// selected-range preset with no valid range reports false here — the
// existing range check already blocks that state.
export function exceedsAnimationDurationLimit(
  container: ExportContainer,
  preset: ExportPreset,
  durationMs: number,
  range: ExportRange | undefined,
): boolean {
  if (container !== "gif" && container !== "webp") return false
  if (preset === "selected-range") {
    return Boolean(range && range.endMs - range.startMs > ANIMATION_MAX_DURATION_MS)
  }
  return durationMs > ANIMATION_MAX_DURATION_MS
}

export function isPresetSupported(
  preset: ExportPreset,
  canvas: TimelineCanvas | undefined,
  range: ExportRange | null | undefined,
): boolean {
  if (preset === "vertical") return Boolean(canvas && canvas.height > canvas.width)
  if (preset === "square") return Boolean(canvas && canvas.width === canvas.height)
  // Ultra 4K is an encode profile only — output size comes from the canvas,
  // so the preset is honest only when the canvas is at the 2160p tier.
  if (preset === "ultra-4k" || preset === "ultra-4k-60") {
    return Boolean(canvas && canvasResolutionTier(canvas) === "2160p")
  }
  if (preset === "selected-range") return Boolean(range && range.endMs > range.startMs)
  return true
}

// Resolve a draft range (in ms) into a persistable ExportRange: rounded to
// whole ms, clamped to the recording bounds, and defined only when it forms a
// positive duration. The UI edits in seconds but the contract stays in ms.
export function resolveExportRange(
  startMs: number,
  endMs: number,
  durationMs: number,
): ExportRange | undefined {
  const start = Math.max(0, Math.round(startMs))
  const end = Math.min(Math.max(0, Math.round(durationMs)), Math.round(endMs))
  if (end <= start) return undefined
  return { startMs: start, endMs: end }
}

function normalizePreset(
  preset: ExportPreset | undefined,
  container: ExportContainer = "mp4",
): ExportPreset {
  if (!preset || preset === "default-mp4") {
    return container === "webp"
      ? "webp-balanced"
      : container === "gif"
        ? "gif-balanced"
        : "balanced"
  }
  return preset
}

export function ExportView({
  projectName = "Recording",
  canvas,
  durationMs = 0,
  exportSettings,
  captionMode = "burn-in",
  onCaptionModeChange,
  chapterMode = "embed",
  onChapterModeChange,
  onKeystrokeOverlayChange,
  onYouTubePublishChange,
  onRetryDelivery,
  markers = [],
  onContainerChange,
  onPresetChange,
  onCodecChange,
  onProresProfileChange,
  onResolutionChange,
  onFrameRateChange,
  onEncoderChange,
  onRendererChange,
  hardwareEncoderName = null,
  onRangeChange,
  exportJob = null,
  error = null,
  onDismissError,
  onCancelExport,
  onRetryExport,
  onRevealExport,
  onBack,
  onStartExport,
}: ExportViewProps) {
  const container =
    exportSettings?.container ??
    (exportSettings?.preset?.startsWith("gif-")
      ? "gif"
      : exportSettings?.preset?.startsWith("webp-")
        ? "webp"
        : "mp4")
  const isGif = container === "gif"
  const isWebp = container === "webp"
  const isProRes = container === "mov"
  const isAnimation = isGif || isWebp
  const canPublishYouTube = !isAnimation && !isProRes
  const presets = isWebp ? WEBP_PRESETS : isGif ? GIF_PRESETS : MP4_PRESETS
  const isPro = useLicenseStore((state) => state.status.tier === "pro")
  const openUpgradeDialog = useLicenseStore((state) => state.openUpgradeDialog)
  // Effects the finished job rendered below full quality (ADR 020). Rust
  // persists them on the job, so this survives reopening the export view.
  const renderNotes = exportJob?.outputs.renderNotes ?? []
  const resolution = exportSettings?.resolution ?? "canvas"
  const frameRate = exportSettings?.frameRate ?? "project"
  // A tier only ever scales down, so options above the canvas are hidden.
  const resolutionOptions = useMemo<ExportResolution[]>(() => {
    const shortEdge = canvas ? Math.min(canvas.width, canvas.height) : null
    return EXPORT_RESOLUTIONS.filter((tier) => {
      const edge = EXPORT_RESOLUTION_EDGE[tier]
      return edge === null || shortEdge === null || edge <= shortEdge
    })
  }, [canvas])
  // The delivered raster and grid: the badge shows what the file will be,
  // which is the canvas exactly when both fields stay at `canvas`/`project`.
  // Animated GIF/WebP exports keep the canvas grid here — their presets own
  // the palette scaling and frame rate.
  const outputFormat = useMemo(() => {
    if (!canvas) return null
    if (isAnimation) return { width: canvas.width, height: canvas.height, fps: canvas.fps }
    return {
      ...resolveOutputDimensions(canvas.width, canvas.height, resolution),
      fps: resolveOutputFrameRate(frameRate, canvas.fps),
    }
  }, [canvas, isAnimation, resolution, frameRate])

  const [selectedPreset, setSelectedPreset] = useState<ExportPreset>(
    normalizePreset(exportSettings?.preset, container),
  )
  const [isStarting, setIsStarting] = useState(false)
  const [copiedTimestamps, setCopiedTimestamps] = useState(false)
  const [rangeStart, setRangeStart] = useState(exportSettings?.range?.startMs ?? 0)
  const [rangeEnd, setRangeEnd] = useState(exportSettings?.range?.endMs ?? durationMs)
  const [uploadDialogOpen, setUploadDialogOpen] = useState(false)

  const isRunning = exportJob?.status === "running" || exportJob?.status === "pending"
  const [activeTab, setActiveTab] = useState<ExportTabId>(() => (isRunning ? "status" : "presets"))

  // Auto-switch to Export Status once per newly started job so users can still
  // inspect other tabs freely while the export runs.
  const lastAutoSwitchedJobRef = useRef<string | null>(
    isRunning && exportJob?.id ? exportJob.id : null,
  )
  useEffect(() => {
    if (exportJob?.id && isRunning && lastAutoSwitchedJobRef.current !== exportJob.id) {
      lastAutoSwitchedJobRef.current = exportJob.id
      setActiveTab("status")
    }
  }, [exportJob?.id, isRunning])

  // Keep the active tab valid when container changes or job clears.
  const effectiveTab: ExportTabId =
    activeTab === "publish" && !canPublishYouTube
      ? "presets"
      : activeTab === "status" && !exportJob
        ? "presets"
        : activeTab

  const youtubeChapterText = useMemo(() => {
    return formatYouTubeChapters(markers, durationMs, projectName || "Intro")
  }, [markers, durationMs, projectName])

  // YouTube only renders chapter markers when there are 3+ entries and every
  // chapter spans at least 10 seconds (the synthesized 0:00 intro counts).
  const chaptersMeetYouTubeRules = useMemo(() => {
    const times = markers.map((marker) => marker.timeMs).sort((a, b) => a - b)
    if (times.length === 0) return true
    const chapterStarts = times[0] === 0 ? times : [0, ...times]
    if (chapterStarts.length < 3) return false
    return chapterStarts.every(
      (time, index) => index === 0 || time - chapterStarts[index - 1]! >= 10_000,
    )
  }, [markers])

  async function handleCopyYouTubeChapters() {
    if (!youtubeChapterText) return
    try {
      await navigator.clipboard.writeText(youtubeChapterText)
      setCopiedTimestamps(true)
      setTimeout(() => setCopiedTimestamps(false), 2000)
    } catch {
      // Ignore clipboard write failure
    }
  }

  useEffect(() => {
    const nextPreset = normalizePreset(exportSettings?.preset, container)
    setSelectedPreset(nextPreset)
    setRangeStart(exportSettings?.range?.startMs ?? 0)
    setRangeEnd(exportSettings?.range?.endMs ?? durationMs)
  }, [
    container,
    durationMs,
    exportSettings?.preset,
    exportSettings?.range?.endMs,
    exportSettings?.range?.startMs,
  ])

  const selectedRange = useMemo<ExportRange | undefined>(
    () => resolveExportRange(rangeStart, rangeEnd, durationMs),
    [durationMs, rangeEnd, rangeStart],
  )
  const animationDurationBlocked = exceedsAnimationDurationLimit(
    container,
    selectedPreset,
    durationMs,
    selectedRange,
  )
  const canStart =
    isPresetSupported(selectedPreset, canvas, selectedRange) && !animationDurationBlocked
  const exportPercent = Math.min(100, Math.max(0, Math.round((exportJob?.progress ?? 0) * 100)))

  const presetLabel =
    presets.find((preset) => preset.id === selectedPreset)?.label ?? selectedPreset

  // Byte-level progress for running deliveries — `export-delivery-progress`
  // is emitted by the export worker's delivery stage; only the visible job's
  // updates count.
  const [deliveryProgress, setDeliveryProgress] = useState<Record<string, number>>({})
  const exportJobId = exportJob?.id
  useEffect(() => {
    setDeliveryProgress({})
    if (!exportJobId) return
    let disposed = false
    const unlisten = onDeliveryProgress((event) => {
      if (disposed || event.jobId !== exportJobId) return
      const fraction = event.totalBytes > 0 ? event.uploadedBytes / event.totalBytes : 0
      setDeliveryProgress((previous) => ({ ...previous, [event.kind]: fraction }))
    })
    return () => {
      disposed = true
      void unlisten.then((fn) => fn())
    }
  }, [exportJobId])

  function selectPreset(preset: ExportPreset) {
    // Pro presets stay clickable on Free — selecting one opens the upgrade
    // dialog instead of applying, so the gate is discoverable.
    const proGate = PRO_PRESETS[preset]
    if (!isPro && proGate) {
      openUpgradeDialog([proGate])
      return
    }
    // "Selected range" stays clickable even while the draft range is invalid —
    // disabling the card would deadlock it, since the inputs hide once another
    // preset is selected. Selecting it normalizes the draft instead.
    if (preset !== "selected-range" && !isPresetSupported(preset, canvas, selectedRange)) return
    setSelectedPreset(preset)
    onPresetChange?.(preset)
    if (preset === "selected-range") {
      const candidate = selectedRange ?? exportSettings?.range
      const startMs = Math.max(0, candidate?.startMs ?? 0)
      const endMs = Math.min(durationMs, candidate?.endMs ?? durationMs)
      if (endMs > startMs) updateRange(startMs, endMs)
      else updateRange(0, durationMs)
    }
  }

  function selectResolution(next: ExportResolution) {
    // Above-1080p tiers stay selectable on Free — picking one opens the
    // upgrade dialog instead of silently rendering a capped file.
    if (!isPro && PRO_RESOLUTIONS.includes(next)) {
      openUpgradeDialog(["high-res-export"])
      return
    }
    onResolutionChange?.(next)
  }

  function handleFormatChange(nextContainer: ExportContainer) {
    if (nextContainer === container) return
    // ProRes is a Pro delivery codec — the format button opens the upgrade
    // dialog instead of switching the export.
    if (nextContainer === "mov" && !isPro) {
      openUpgradeDialog(["prores-export"])
      return
    }
    onContainerChange?.(nextContainer)
    const nextPreset: ExportPreset =
      nextContainer === "webp"
        ? "webp-balanced"
        : nextContainer === "gif"
          ? "gif-balanced"
          : nextContainer === "mov"
            ? selectedPreset.startsWith("gif-") || selectedPreset.startsWith("webp-")
              ? "high-quality"
              : selectedPreset
            : "balanced"
    setSelectedPreset(nextPreset)
    onPresetChange?.(nextPreset)
  }

  function updateRange(startMs: number, endMs: number) {
    const start = Math.round(startMs)
    const end = Math.round(endMs)
    setRangeStart(start)
    setRangeEnd(end)
    // Only persist positive ranges. Emitting undefined for an in-progress edit
    // (e.g. start moved past end) would echo back through exportSettings and
    // reset both inputs while the user is still typing.
    const nextRange = resolveExportRange(start, end, durationMs)
    if (nextRange) onRangeChange?.(nextRange)
  }

  async function handleStartExport() {
    if (!onStartExport || isStarting || isRunning || !canStart) return
    setIsStarting(true)
    try {
      await onStartExport()
    } finally {
      setIsStarting(false)
    }
  }

  const tabButtonClass = (tabId: ExportTabId) =>
    cn(
      "inline-flex h-8 shrink-0 items-center gap-1.5 rounded-md px-3 text-xs font-medium whitespace-nowrap transition-colors cursor-pointer",
      "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/50",
      effectiveTab === tabId
        ? "bg-primary/10 text-primary"
        : "text-subtle-foreground hover:bg-overlay hover:text-foreground",
    )

  return (
    <div className="flex h-full min-h-0 flex-col overflow-hidden bg-background text-foreground select-none">
      {/* Compact studio header */}
      <header className="flex h-12 shrink-0 items-center justify-between gap-4 border-b border-border px-5">
        <div className="flex min-w-0 items-center gap-2 text-xs">
          <button
            type="button"
            onClick={onBack}
            className="flex shrink-0 items-center gap-1.5 font-medium text-subtle-foreground transition-colors hover:text-foreground cursor-pointer"
          >
            <ArrowLeft className="size-4" aria-hidden />
            <span>Editor</span>
          </button>
          <span className="text-border-strong" aria-hidden>
            /
          </span>
          <h1 className="truncate font-display text-sm font-semibold text-foreground">
            Export {projectName}
          </h1>
        </div>

        <div className="flex shrink-0 items-center gap-2">
          <Badge variant="outline" className="font-mono text-[11px] leading-none tabular-nums">
            {formatDuration(durationMs)}
          </Badge>
          {outputFormat ? (
            <Badge variant="outline" className="font-mono text-[11px] leading-none tabular-nums">
              {outputFormat.width}×{outputFormat.height} @ {outputFormat.fps}fps
            </Badge>
          ) : null}
        </div>
      </header>

      {/* Two-column zero-scroll workspace */}
      <div className="flex min-h-0 flex-1 overflow-hidden">
        {/* Left pane: pinned tabs + active feature panel */}
        <div className="flex min-w-0 flex-1 flex-col overflow-hidden">
          {error ? (
            <div
              className="flex shrink-0 items-center justify-between gap-3 border-b border-recording/30 bg-recording/10 px-5 py-2 text-xs text-recording"
              role="alert"
            >
              <span className="truncate">{error}</span>
              {onDismissError ? (
                <Button variant="ghost" size="sm" onClick={onDismissError}>
                  Dismiss
                </Button>
              ) : null}
            </div>
          ) : null}

          <nav
            role="tablist"
            aria-label="Export settings sections"
            className="flex h-11 shrink-0 items-center gap-1 overflow-x-auto border-b border-border bg-surface/50 px-5"
          >
            <button
              type="button"
              role="tab"
              aria-selected={effectiveTab === "presets"}
              onClick={() => setActiveTab("presets")}
              className={tabButtonClass("presets")}
            >
              <Zap className="size-3.5 shrink-0" aria-hidden />
              <span>Format &amp; Presets</span>
            </button>

            <button
              type="button"
              role="tab"
              aria-selected={effectiveTab === "video"}
              onClick={() => setActiveTab("video")}
              className={tabButtonClass("video")}
            >
              <SlidersHorizontal className="size-3.5 shrink-0" aria-hidden />
              <span>Video &amp; Audio</span>
            </button>

            <button
              type="button"
              role="tab"
              aria-selected={effectiveTab === "overlays"}
              onClick={() => setActiveTab("overlays")}
              className={tabButtonClass("overlays")}
            >
              <Subtitles className="size-3.5 shrink-0" aria-hidden />
              <span>Captions &amp; Keys</span>
            </button>

            <button
              type="button"
              role="tab"
              aria-selected={effectiveTab === "chapters"}
              onClick={() => setActiveTab("chapters")}
              className={tabButtonClass("chapters")}
            >
              <Bookmark className="size-3.5 shrink-0" aria-hidden />
              <span>Chapters</span>
              {markers.length > 0 ? (
                <span className="inline-flex h-4 min-w-4 items-center justify-center rounded-full bg-overlay px-1 font-mono text-[10px] text-muted-foreground tabular-nums">
                  {markers.length}
                </span>
              ) : null}
            </button>

            {canPublishYouTube ? (
              <button
                type="button"
                role="tab"
                aria-selected={effectiveTab === "publish"}
                onClick={() => setActiveTab("publish")}
                className={tabButtonClass("publish")}
              >
                <SquarePlay className="size-3.5 shrink-0" aria-hidden />
                <span>Publish</span>
                {exportSettings?.youtubePublish?.enabled ? (
                  <span className="size-1.5 shrink-0 rounded-full bg-primary" aria-hidden />
                ) : null}
              </button>
            ) : null}

            {exportJob ? (
              <button
                type="button"
                role="tab"
                aria-selected={effectiveTab === "status"}
                onClick={() => setActiveTab("status")}
                className={tabButtonClass("status")}
              >
                {isRunning ? (
                  <span className="relative flex size-2 shrink-0" aria-hidden>
                    <span className="absolute inline-flex h-full w-full animate-ping rounded-full bg-primary opacity-75" />
                    <span className="relative inline-flex size-2 rounded-full bg-primary" />
                  </span>
                ) : exportJob.status === "completed" ? (
                  <CheckCircle2 className="size-3.5 shrink-0 text-success" aria-hidden />
                ) : exportJob.status === "failed" ? (
                  <AlertCircle className="size-3.5 shrink-0 text-recording" aria-hidden />
                ) : null}
                <span>{isRunning ? `Export Status ${exportPercent}%` : "Export Status"}</span>
              </button>
            ) : null}
          </nav>

          {/* Active tab panel */}
          <div role="tabpanel" className="min-h-0 flex-1 overflow-y-auto px-6 py-5">
            <div className="mx-auto max-w-3xl">
              {effectiveTab === "presets" ? (
                <ExportPresetsPanel
                  container={container}
                  presets={presets}
                  selectedPreset={selectedPreset}
                  proPresets={PRO_PRESETS}
                  isPro={isPro}
                  isRunning={isRunning}
                  isGif={isGif}
                  isWebp={isWebp}
                  isProRes={isProRes}
                  isAnimation={isAnimation}
                  animationMaxDurationMs={ANIMATION_MAX_DURATION_MS}
                  canvas={canvas}
                  durationMs={durationMs}
                  rangeStart={rangeStart}
                  rangeEnd={rangeEnd}
                  selectedRange={selectedRange}
                  isPresetSupported={isPresetSupported}
                  onFormatChange={handleFormatChange}
                  onSelectPreset={selectPreset}
                  onUpdateRange={updateRange}
                />
              ) : null}

              {effectiveTab === "video" ? (
                <ExportVideoAudioPanel
                  canvas={canvas}
                  exportSettings={exportSettings}
                  resolution={resolution}
                  resolutionOptions={resolutionOptions}
                  proResolutions={PRO_RESOLUTIONS}
                  frameRate={frameRate}
                  isPro={isPro}
                  isRunning={isRunning}
                  isGif={isGif}
                  isWebp={isWebp}
                  isProRes={isProRes}
                  isAnimation={isAnimation}
                  hardwareEncoderName={hardwareEncoderName}
                  onSelectResolution={selectResolution}
                  onFrameRateChange={onFrameRateChange}
                  onCodecChange={onCodecChange}
                  onProresProfileChange={onProresProfileChange}
                  onEncoderChange={onEncoderChange}
                  onRendererChange={onRendererChange}
                />
              ) : null}

              {effectiveTab === "overlays" ? (
                <ExportOverlaysPanel
                  captionMode={captionMode}
                  exportSettings={exportSettings}
                  isAnimation={isAnimation}
                  isPro={isPro}
                  isRunning={isRunning}
                  onCaptionModeChange={onCaptionModeChange}
                  onKeystrokeOverlayChange={onKeystrokeOverlayChange}
                  onOpenUpgradeDialog={openUpgradeDialog}
                />
              ) : null}

              {effectiveTab === "chapters" ? (
                <ExportChaptersPanel
                  chapterMode={chapterMode}
                  markerCount={markers.length}
                  youtubeChapterText={youtubeChapterText}
                  chaptersMeetYouTubeRules={chaptersMeetYouTubeRules}
                  copiedTimestamps={copiedTimestamps}
                  isAnimation={isAnimation}
                  isWebp={isWebp}
                  isPro={isPro}
                  isRunning={isRunning}
                  onChapterModeChange={onChapterModeChange}
                  onCopyTimestamps={() => void handleCopyYouTubeChapters()}
                  onOpenUpgradeDialog={openUpgradeDialog}
                />
              ) : null}

              {effectiveTab === "publish" && canPublishYouTube ? (
                <YouTubePublishCard
                  exportJob={exportJob}
                  projectName={projectName ?? "RecordForge export"}
                  markers={markers}
                  disabled={isRunning}
                  autoPublish={exportSettings?.youtubePublish}
                  onAutoPublishChange={onYouTubePublishChange}
                  onRetryDelivery={
                    onRetryDelivery ? () => void onRetryDelivery("youtube") : undefined
                  }
                  onCancelDelivery={onCancelExport ? () => void onCancelExport() : undefined}
                  deliveryProgress={deliveryProgress.youtube}
                />
              ) : null}

              {effectiveTab === "status" && exportJob ? (
                <div className="flex flex-col gap-4">
                  {renderNotes.length > 0 ? (
                    <div
                      className="flex flex-col gap-1 rounded-lg border border-border bg-surface px-3.5 py-2.5 text-xs text-subtle-foreground"
                      role="status"
                    >
                      <span className="font-semibold text-foreground">
                        Rendered with simplifications
                      </span>
                      <ul className="flex list-disc flex-col gap-0.5 pl-4">
                        {renderNotes.map((note) => (
                          <li key={`${note.effect}-${note.reason}`}>{note.reason}</li>
                        ))}
                      </ul>
                    </div>
                  ) : null}

                  <ExportProgressCard
                    job={exportJob}
                    projectName={projectName}
                    canvas={canvas}
                    durationMs={durationMs}
                    exportSettings={exportSettings}
                    hardwareEncoderName={hardwareEncoderName}
                    selectedPreset={selectedPreset}
                    onCancel={onCancelExport ? () => void onCancelExport() : undefined}
                    onRetry={onRetryExport ? () => void onRetryExport() : undefined}
                    onReveal={onRevealExport ? () => void onRevealExport() : undefined}
                    onUploadCloud={() => setUploadDialogOpen(true)}
                  />
                </div>
              ) : null}
            </div>
          </div>
        </div>

        {/* Right pane: always-visible summary & pinned action dock */}
        <ExportSummaryRail
          container={container}
          presetLabel={presetLabel}
          outputFormat={outputFormat}
          durationMs={durationMs}
          selectedPreset={selectedPreset}
          selectedRange={selectedRange}
          exportSettings={exportSettings}
          captionMode={captionMode}
          chapterMode={chapterMode}
          markerCount={markers.length}
          hardwareEncoderName={hardwareEncoderName}
          isAnimation={isAnimation}
          isWebp={isWebp}
          isProRes={isProRes}
          canStart={canStart}
          animationDurationBlocked={animationDurationBlocked}
          isStarting={isStarting}
          isRunning={isRunning}
          exportPercent={exportPercent}
          onSelectTab={setActiveTab}
          onStartExport={() => void handleStartExport()}
          onBack={onBack}
        />
      </div>

      <UploadDialog
        open={uploadDialogOpen}
        onOpenChange={setUploadDialogOpen}
        localPath={exportJob?.outputs?.outputPath ?? ""}
        exportId={exportJob?.id}
        defaultName={`${projectName ?? "export"}.${
          isWebp ? "webp" : isGif ? "gif" : isProRes ? "mov" : "mp4"
        }`}
      />
    </div>
  )
}
