import type {
  ExportContainer,
  ExportPreset,
  ExportRange,
  ProFeatureKey,
  TimelineCanvas,
} from "@recordforge/contracts"
import { Badge, NumberInputField, cn } from "@recordforge/ui"
import { Film, Info, Zap } from "lucide-react"
import { formatDuration } from "../../../lib/format"
import { ProBadge } from "../../licensing/pro-badge"

export interface ExportPresetOption {
  id: ExportPreset
  label: string
  description: string
  details: string
}

interface ExportPresetsPanelProps {
  container: ExportContainer
  presets: ExportPresetOption[]
  selectedPreset: ExportPreset
  proPresets: Partial<Record<ExportPreset, ProFeatureKey>>
  isPro: boolean
  isRunning: boolean
  isGif: boolean
  isWebp: boolean
  isProRes: boolean
  isAnimation: boolean
  animationMaxDurationMs: number
  canvas?: TimelineCanvas
  durationMs: number
  rangeStart: number
  rangeEnd: number
  selectedRange?: ExportRange
  isPresetSupported: (
    preset: ExportPreset,
    canvas: TimelineCanvas | undefined,
    range: ExportRange | null | undefined,
  ) => boolean
  onFormatChange: (container: ExportContainer) => void
  onSelectPreset: (preset: ExportPreset) => void
  onUpdateRange: (startMs: number, endMs: number) => void
}

const FORMAT_OPTIONS: Array<{ id: ExportContainer; label: string; proOnly?: boolean }> = [
  { id: "mp4", label: "MP4 Video" },
  { id: "gif", label: "Animated GIF" },
  { id: "webp", label: "Animated WebP" },
  { id: "mov", label: "ProRes", proOnly: true },
]

/** Format selector, render preset grid, and conditional selected-range inputs. */
export function ExportPresetsPanel({
  container,
  presets,
  selectedPreset,
  proPresets,
  isPro,
  isRunning,
  isGif,
  isWebp,
  isProRes,
  isAnimation,
  animationMaxDurationMs,
  canvas,
  durationMs,
  rangeStart,
  rangeEnd,
  selectedRange,
  isPresetSupported,
  onFormatChange,
  onSelectPreset,
  onUpdateRange,
}: ExportPresetsPanelProps) {
  const isFormatActive = (id: ExportContainer) => {
    if (id === "mp4") return !isAnimation && !isProRes
    return container === id
  }

  return (
    <div className="flex flex-col gap-5">
      {/* Export format segmented control */}
      <div className="flex flex-col gap-2.5">
        <div className="flex items-center gap-2 font-label text-xs font-bold uppercase tracking-wider text-subtle-foreground">
          <Film className="size-4 text-track-screen" aria-hidden />
          <span>Export format</span>
        </div>
        <div className="flex w-full max-w-lg rounded-lg border border-border bg-surface p-1">
          {FORMAT_OPTIONS.map((opt) => {
            const active = isFormatActive(opt.id)
            return (
              <button
                key={opt.id}
                type="button"
                disabled={isRunning}
                aria-pressed={active}
                onClick={() => onFormatChange(opt.id)}
                className={cn(
                  "flex flex-1 items-center justify-center gap-1.5 rounded-md px-2 py-1.5 text-xs font-medium whitespace-nowrap transition-colors cursor-pointer disabled:cursor-not-allowed disabled:opacity-50",
                  active
                    ? "bg-primary text-primary-foreground shadow-e1"
                    : "text-subtle-foreground hover:text-foreground",
                )}
              >
                <span>{opt.label}</span>
                {opt.proOnly && !isPro ? <ProBadge /> : null}
              </button>
            )
          })}
        </div>
      </div>

      {/* Compact animation guidance banner (replaces legacy emoji callouts) */}
      {isWebp ? (
        <div className="flex items-start gap-2.5 rounded-lg border border-primary/25 bg-primary/5 px-3.5 py-2.5 text-xs text-subtle-foreground">
          <Info className="mt-0.5 size-4 shrink-0 text-primary" aria-hidden />
          <p className="leading-relaxed">
            <strong className="font-semibold text-foreground">50–80% smaller than GIF.</strong>{" "}
            Animated WebP renders true 24-bit color with crisp UI text — ideal for docs, GitHub PRs,
            Notion, and chat apps.
          </p>
        </div>
      ) : isGif ? (
        <div className="flex items-start gap-2.5 rounded-lg border border-primary/25 bg-primary/5 px-3.5 py-2.5 text-xs text-subtle-foreground">
          <Info className="mt-0.5 size-4 shrink-0 text-primary" aria-hidden />
          <p className="leading-relaxed">
            <strong className="font-semibold text-foreground">Tip for smaller files:</strong> GIFs
            store every frame as a 256-color bitmap. Use Balanced (540p), Fast (360p), or a 3–8s
            Selected range.
          </p>
        </div>
      ) : null}

      {/* Render presets compact 3-column grid */}
      <div className="flex flex-col gap-2.5">
        <div className="flex items-center gap-2 font-label text-xs font-bold uppercase tracking-wider text-subtle-foreground">
          <Zap className="size-4 text-track-screen" aria-hidden />
          <span>Render preset</span>
        </div>
        <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3">
          {presets.map((preset) => {
            const proGated = !isPro && preset.id in proPresets
            const supported =
              preset.id === "selected-range" ||
              proGated ||
              (isPresetSupported(preset.id, canvas, selectedRange) &&
                !(isAnimation && durationMs > animationMaxDurationMs))
            const selected = selectedPreset === preset.id
            const isRecommended =
              !proGated &&
              (preset.id === "balanced" ||
                preset.id === "gif-balanced" ||
                preset.id === "webp-balanced")

            return (
              <button
                key={preset.id}
                type="button"
                disabled={!supported || isRunning}
                aria-pressed={selected}
                onClick={() => onSelectPreset(preset.id)}
                className={cn(
                  "flex flex-col gap-1.5 rounded-lg border p-3 text-left transition-colors cursor-pointer",
                  "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/50",
                  selected
                    ? "border-primary bg-primary/10 ring-1 ring-primary/30"
                    : "border-border bg-surface hover:border-border-strong",
                  !supported ? "cursor-not-allowed opacity-45" : "",
                )}
              >
                <div className="flex items-start justify-between gap-2">
                  <span className="text-sm font-semibold text-foreground">{preset.label}</span>
                  {proGated ? <ProBadge /> : null}
                  {isRecommended ? <Badge variant="accent">Recommended</Badge> : null}
                </div>
                <span className="text-xs leading-snug text-subtle-foreground">
                  {preset.description}
                </span>
                <span className="font-mono text-[11px] text-muted-foreground">
                  {preset.details}
                </span>
              </button>
            )
          })}
        </div>
      </div>

      {/* Inline selected-range editor */}
      {selectedPreset === "selected-range" ? (
        <div className="rounded-lg border border-border bg-surface p-3.5">
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <NumberInputField
              label="Range start"
              unit="s"
              min={0}
              max={durationMs / 1000}
              step={0.1}
              precision={3}
              value={rangeStart / 1000}
              disabled={isRunning}
              error={selectedRange === undefined}
              onChange={(val) => onUpdateRange(val * 1000, rangeEnd)}
            />
            <NumberInputField
              label="Range end"
              unit="s"
              min={0}
              max={durationMs / 1000}
              step={0.1}
              precision={3}
              value={rangeEnd / 1000}
              disabled={isRunning}
              error={selectedRange === undefined}
              onChange={(val) => onUpdateRange(rangeStart, val * 1000)}
            />
          </div>
          {selectedRange ? (
            <p className="mt-2.5 text-[11px] text-subtle-foreground">
              Exports {formatDuration(selectedRange.endMs - selectedRange.startMs)} ·{" "}
              {formatDuration(selectedRange.startMs)}–{formatDuration(selectedRange.endMs)} of{" "}
              {formatDuration(durationMs)} total
            </p>
          ) : (
            <p className="mt-2.5 text-[11px] text-warning">
              Range end must be later than range start.
            </p>
          )}
        </div>
      ) : null}
    </div>
  )
}
