import { useMemo, useState } from "react"
import type { CanvasAspectRatio } from "@recordforge/contracts"
import { createUpdateCanvasCommand } from "@recordforge/editor-core"
import { Button, cn } from "@recordforge/ui"
import {
  ChevronDown,
  ChevronUp,
  Eye,
  Focus,
  LayoutTemplate,
  Monitor,
  Smartphone,
  Square,
  Tv,
} from "lucide-react"
import { useTimelineStore } from "../../../stores/timeline-store"
import { ASPECT_RATIO_OPTIONS } from "../panels/layout/aspect-ratio-selector"
import { useScreenFramingStatus } from "../panels/layout/screen-framing-state"

const PADDING_PRESETS = [0, 24, 48, 64]

interface CanvasToolbarOverlayProps {
  className?: string
  /** Hold-to-peek: show the full uncropped recording while pressed (or `\` held). */
  onPeekActiveChange?: (active: boolean) => void
}

/**
 * Floating on-canvas direct layout toolbar providing 1-click aspect ratio switching,
 * canvas resolution badge, and padding presets directly over the canvas monitor.
 */
export function CanvasToolbarOverlay({ className, onPeekActiveChange }: CanvasToolbarOverlayProps) {
  const engine = useTimelineStore((state) => state.engine)
  const draftTimeline = useTimelineStore((state) => state.draftTimeline)
  const timeline = draftTimeline ?? engine?.history.present ?? null
  const execute = useTimelineStore((state) => state.execute)
  const selection = useTimelineStore((state) => state.view.selection)
  const projectAssets = useTimelineStore((state) => state.project?.assets)
  const cursorEngine = useTimelineStore((state) => state.cursorEngine)
  const [userCollapsed, setUserCollapsed] = useState<boolean | null>(null)
  const framingStatus = useScreenFramingStatus(timeline, projectAssets, cursorEngine)

  const isOverlaySelected = useMemo(() => {
    if (!selection || selection.kind !== "clip" || !timeline) return false
    const ids =
      selection.clipIds.length > 0
        ? selection.clipIds
        : selection.primaryClipId
          ? [selection.primaryClipId]
          : []
    return timeline.tracks.some(
      (t) =>
        (t.kind === "titles" ||
          t.kind === "annotations" ||
          t.kind === "graphics" ||
          t.kind === "overlay") &&
        t.clips.some((c) => ids.includes(c.id)),
    )
  }, [selection, timeline])

  const effectiveCollapsed = userCollapsed ?? isOverlaySelected

  if (!timeline) return null

  const currentRatio: CanvasAspectRatio = timeline.canvas.aspectRatio ?? "16:9"
  const currentPadding = timeline.canvas.padding

  const handleSelectRatio = (ratio: CanvasAspectRatio) => {
    const option = ASPECT_RATIO_OPTIONS.find((opt) => opt.value === ratio)
    if (!option) return
    // The engine applies the ratio's default layout; real camera source sizes
    // keep the rebuilt preset crops pixel-correct.
    execute(
      createUpdateCanvasCommand({
        aspectRatio: option.value,
        width: option.width,
        height: option.height,
      }),
    )
  }

  const handleSelectPadding = (padding: number) => {
    execute(createUpdateCanvasCommand({ padding }))
  }

  const showFramingControls = Boolean(
    framingStatus && (framingStatus.eligible || framingStatus.pinned),
  )
  const handleToggleSmartFill = () => {
    if (!framingStatus) return
    execute(
      createUpdateCanvasCommand({
        screenFraming: {
          ...framingStatus.settings,
          mode: framingStatus.checked ? "off" : "on",
        },
      }),
    )
  }
  const peekHandlers = onPeekActiveChange
    ? {
        onPointerDown: (event: React.PointerEvent<HTMLButtonElement>) => {
          if (event.button !== 0) return
          event.currentTarget.setPointerCapture?.(event.pointerId)
          onPeekActiveChange(true)
        },
        onPointerUp: () => onPeekActiveChange(false),
        onPointerCancel: () => onPeekActiveChange(false),
        onLostPointerCapture: () => onPeekActiveChange(false),
        onKeyDown: (event: React.KeyboardEvent<HTMLButtonElement>) => {
          if ((event.key === " " || event.key === "Enter") && !event.repeat) {
            event.preventDefault()
            onPeekActiveChange(true)
          }
        },
        onKeyUp: (event: React.KeyboardEvent<HTMLButtonElement>) => {
          if (event.key === " " || event.key === "Enter") {
            event.preventDefault()
            onPeekActiveChange(false)
          }
        },
        onBlur: () => onPeekActiveChange(false),
      }
    : {}

  const getRatioIcon = (ratio: CanvasAspectRatio) => {
    switch (ratio) {
      case "16:9":
        return <Monitor className="size-3" aria-hidden />
      case "9:16":
      case "4:5":
        return <Smartphone className="size-3" aria-hidden />
      case "1:1":
        return <Square className="size-3" aria-hidden />
      case "5:4":
        return <Tv className="size-3" aria-hidden />
      default:
        return <LayoutTemplate className="size-3" aria-hidden />
    }
  }

  return (
    <div
      className={cn(
        "pointer-events-auto absolute top-3 left-1/2 -translate-x-1/2 z-30 flex items-center gap-1.5 rounded-full border border-border/70 bg-background/80 px-2 py-1 shadow-e3 backdrop-blur-md transition-all",
        className,
      )}
      role="toolbar"
      aria-label="Direct canvas layout framing controls"
    >
      {effectiveCollapsed ? (
        <button
          type="button"
          onClick={() => setUserCollapsed(false)}
          className="flex items-center gap-1.5 px-2 py-0.5 text-[11px] font-medium text-muted-foreground hover:text-foreground transition-colors cursor-pointer"
          title="Expand canvas framing toolbar"
        >
          {getRatioIcon(currentRatio)}
          <span className="font-mono text-[10px] font-semibold text-foreground">
            {currentRatio}
          </span>
          <ChevronDown className="size-3 opacity-60" aria-hidden />
        </button>
      ) : (
        <>
          {/* Aspect Ratio Selector Pills */}
          <div className="flex items-center gap-0.5" role="radiogroup" aria-label="Aspect ratio">
            {ASPECT_RATIO_OPTIONS.map((opt) => {
              const isSelected = currentRatio === opt.value
              return (
                <button
                  key={opt.value}
                  type="button"
                  role="radio"
                  aria-checked={isSelected}
                  title={`${opt.label} (${opt.resolution}) — ${opt.sublabel}`}
                  onClick={() => handleSelectRatio(opt.value)}
                  className={cn(
                    "flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium transition-all",
                    isSelected
                      ? "bg-primary text-primary-foreground shadow-xs font-semibold"
                      : "text-subtle-foreground hover:bg-surface-hover hover:text-foreground",
                  )}
                >
                  {getRatioIcon(opt.value)}
                  <span className="font-mono text-[10px]">{opt.label}</span>
                </button>
              )
            })}
          </div>

          <div className="h-3 w-px bg-border/80" aria-hidden />

          {/* Quick Padding Presets */}
          <div className="flex items-center gap-0.5" aria-label="Canvas padding">
            {PADDING_PRESETS.map((p) => (
              <button
                key={p}
                type="button"
                title={`Canvas Padding ${p}px`}
                onClick={() => handleSelectPadding(p)}
                className={cn(
                  "rounded px-1.5 py-0.5 font-mono text-[10px] font-medium transition-colors",
                  currentPadding === p
                    ? "bg-surface-dim text-foreground font-bold shadow-xs border border-border"
                    : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                )}
              >
                {p === 0 ? "0" : `${p}`}
              </button>
            ))}
          </div>

          <div className="h-3 w-px bg-border/80" aria-hidden />

          {/* Smart fill (follow cursor) toggle + hold-to-peek */}
          {showFramingControls && framingStatus ? (
            <>
              <button
                type="button"
                aria-pressed={framingStatus.checked}
                title={
                  framingStatus.pinned
                    ? "Smart fill (Follow cursor) is pinned — reset to Auto in the Layout panel"
                    : "Smart fill (Follow cursor) — fills the canvas and follows the cursor when no camera is on stage"
                }
                onClick={handleToggleSmartFill}
                className={cn(
                  "flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium transition-all cursor-pointer",
                  framingStatus.checked
                    ? "bg-primary text-primary-foreground shadow-xs font-semibold"
                    : "text-subtle-foreground hover:bg-surface-hover hover:text-foreground",
                )}
              >
                <Focus className="size-3" aria-hidden />
                <span>Smart fill</span>
              </button>
              {onPeekActiveChange ? (
                <button
                  type="button"
                  title="Hold to show the full recording [\]"
                  aria-label="Hold to show the full recording"
                  className="flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium text-subtle-foreground transition-colors hover:bg-surface-hover hover:text-foreground cursor-pointer"
                  {...peekHandlers}
                >
                  <Eye className="size-3" aria-hidden />
                  <span>Peek</span>
                  <span className="font-mono text-[9px] opacity-70" aria-hidden>
                    \
                  </span>
                </button>
              ) : null}
              <div className="h-3 w-px bg-border/80" aria-hidden />
            </>
          ) : null}

          {/* Current Resolution Badge */}
          <span className="font-mono text-[9px] text-muted-foreground px-1">
            {timeline.canvas.width}×{timeline.canvas.height}
          </span>

          {/* Collapse Button */}
          <Button
            variant="ghost"
            size="sm"
            className="size-5 p-0 text-muted-foreground hover:text-foreground"
            onClick={() => setUserCollapsed(true)}
            title="Collapse toolbar"
            aria-label="Collapse toolbar"
          >
            <ChevronUp className="size-3" aria-hidden />
          </Button>
        </>
      )}
    </div>
  )
}
