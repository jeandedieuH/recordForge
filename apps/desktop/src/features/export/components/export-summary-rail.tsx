import type {
  ExportContainer,
  ExportPreset,
  ExportRange,
  ProjectExportSettings,
  RenderCaptionMode,
  RenderChapterMode,
} from "@recordforge/contracts"
import { Badge, Button, cn } from "@recordforge/ui"
import { AlertTriangle, Play } from "lucide-react"
import { formatDuration } from "../../../lib/format"

export type ExportTabId = "presets" | "video" | "overlays" | "chapters" | "publish" | "status"

interface ExportSummaryRailProps {
  container: ExportContainer
  presetLabel: string
  outputFormat: { width: number; height: number; fps: number } | null
  durationMs: number
  selectedPreset: ExportPreset
  selectedRange?: ExportRange
  exportSettings?: ProjectExportSettings
  captionMode: RenderCaptionMode
  chapterMode: RenderChapterMode
  markerCount: number
  hardwareEncoderName?: string | null
  isAnimation: boolean
  isWebp: boolean
  isProRes: boolean
  canStart: boolean
  animationDurationBlocked: boolean
  isStarting: boolean
  isRunning: boolean
  exportPercent: number
  onSelectTab: (tab: ExportTabId) => void
  onStartExport: () => void
  onBack: () => void
}

interface SummaryRow {
  label: string
  value: string
  tab: ExportTabId
}

const CAPTION_LABELS: Record<RenderCaptionMode, string> = {
  "burn-in": "Burn-in",
  sidecar: "SRT sidecar",
  none: "Off",
}

const CHAPTER_LABELS: Record<RenderChapterMode, string> = {
  embed: "Embed",
  sidecar: "Sidecar",
  both: "Both",
  none: "Off",
}

const PRORES_LABELS: Record<string, string> = {
  hq: "422 HQ",
  standard: "422",
  lt: "422 LT",
  proxy: "422 Proxy",
}

/**
 * Always-visible right-hand summary dock. Every spec row jumps straight to the
 * tab that edits it, and the primary export action stays pinned at the bottom.
 */
export function ExportSummaryRail({
  container,
  presetLabel,
  outputFormat,
  durationMs,
  selectedPreset,
  selectedRange,
  exportSettings,
  captionMode,
  chapterMode,
  markerCount,
  hardwareEncoderName,
  isAnimation,
  isWebp,
  isProRes,
  canStart,
  animationDurationBlocked,
  isStarting,
  isRunning,
  exportPercent,
  onSelectTab,
  onStartExport,
  onBack,
}: ExportSummaryRailProps) {
  const effectiveDuration =
    selectedPreset === "selected-range" && selectedRange
      ? formatDuration(selectedRange.endMs - selectedRange.startMs)
      : formatDuration(durationMs)

  const codecLabel = isWebp
    ? "WebP"
    : container === "gif"
      ? "GIF"
      : isProRes
        ? `ProRes ${PRORES_LABELS[exportSettings?.proresProfile ?? "hq"] ?? "422 HQ"}`
        : (exportSettings?.codec ?? "h264").toUpperCase()

  const encoderLabel =
    exportSettings?.encoder === "software" ? "Software" : hardwareEncoderName ? "Hardware" : "Auto"

  const rows: SummaryRow[] = [
    { label: "Preset", value: presetLabel, tab: "presets" },
    {
      label: "Dimensions",
      value: outputFormat ? `${outputFormat.width}×${outputFormat.height}` : "Source",
      tab: "video",
    },
    {
      label: "Frame rate",
      value: outputFormat ? `${outputFormat.fps} fps` : "Project",
      tab: "video",
    },
    { label: "Duration", value: effectiveDuration, tab: "presets" },
    { label: "Codec", value: codecLabel, tab: "video" },
  ]

  if (!isAnimation && !isProRes) {
    rows.push({ label: "Encoder", value: encoderLabel, tab: "video" })
  }

  rows.push({ label: "Captions", value: CAPTION_LABELS[captionMode], tab: "overlays" })

  if (!isAnimation) {
    rows.push({
      label: "Chapters",
      value: chapterMode === "none" ? "Off" : `${markerCount} · ${CHAPTER_LABELS[chapterMode]}`,
      tab: "chapters",
    })
  }

  if (exportSettings) {
    rows.push({
      label: "Keystrokes",
      value: exportSettings.keystrokeOverlay.enabled ? "On" : "Off",
      tab: "overlays",
    })
  }

  if (!isAnimation && !isProRes) {
    rows.push({
      label: "YouTube",
      value: exportSettings?.youtubePublish?.enabled ? "Auto-publish" : "Manual",
      tab: "publish",
    })
  }

  return (
    <aside
      aria-label="Export output summary"
      className="flex w-72 shrink-0 flex-col border-l border-border bg-surface-dim/35 xl:w-80"
    >
      <div className="flex flex-1 flex-col gap-3 overflow-y-auto p-4">
        <div className="rounded-xl border border-border bg-surface p-3.5">
          <div className="mb-2.5 flex items-center justify-between gap-2">
            <span className="font-label text-[11px] font-bold uppercase tracking-wider text-muted-foreground">
              Output summary
            </span>
            <Badge variant="outline" className="font-mono text-[10px] leading-none">
              {container.toUpperCase()}
            </Badge>
          </div>

          <div className="flex flex-col divide-y divide-border/60">
            {rows.map((row) => (
              <button
                key={row.label}
                type="button"
                onClick={() => onSelectTab(row.tab)}
                className={cn(
                  "flex w-full items-center justify-between gap-3 rounded-sm px-1 py-2 text-left text-xs transition-colors cursor-pointer",
                  "hover:bg-overlay focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/50",
                )}
              >
                <span className="shrink-0 text-subtle-foreground">{row.label}</span>
                <span className="truncate font-mono text-[11px] font-medium text-foreground tabular-nums">
                  {row.value}
                </span>
              </button>
            ))}
          </div>
        </div>

        {!canStart ? (
          <div
            role="alert"
            className="flex items-start gap-2 rounded-lg border border-warning/30 bg-warning/10 p-3 text-xs text-warning"
          >
            <AlertTriangle className="mt-0.5 size-3.5 shrink-0" aria-hidden />
            <p className="leading-snug">
              {animationDurationBlocked
                ? `Animated ${isWebp ? "WebP" : "GIF"} exports are limited to 60 seconds. Choose Selected range and pick a clip of 60 seconds or less.`
                : "Choose a compatible canvas or a positive range before starting this preset."}
            </p>
          </div>
        ) : null}
      </div>

      {/* Pinned action footer */}
      <div className="flex shrink-0 flex-col gap-2 border-t border-border bg-surface p-4">
        <Button
          className="w-full"
          onClick={onStartExport}
          disabled={isStarting || isRunning || !canStart}
        >
          <Play className="mr-2 size-3.5 fill-current" aria-hidden />
          {isStarting
            ? "Choosing destination…"
            : isRunning
              ? `Exporting ${exportPercent}%`
              : "Choose destination"}
        </Button>
        <Button variant="secondary" className="w-full" onClick={onBack} disabled={isRunning}>
          Back to editor
        </Button>
      </div>
    </aside>
  )
}
