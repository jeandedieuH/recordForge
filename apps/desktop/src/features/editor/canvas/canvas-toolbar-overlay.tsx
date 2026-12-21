import { useState, type KeyboardEvent, type PointerEvent } from "react"
import type { CanvasAspectRatio } from "@recordforge/contracts"
import { createUpdateCanvasCommand } from "@recordforge/editor-core"
import { Kbd, Popover, PopoverContent, PopoverTrigger, SliderField, cn } from "@recordforge/ui"
import { Check, ChevronDown, Eye, Focus, Frame } from "lucide-react"
import { useTimelineStore } from "../../../stores/timeline-store"
import { ASPECT_RATIO_OPTIONS } from "../panels/layout/aspect-ratio-selector"
import { useScreenFramingStatus } from "../panels/layout/screen-framing-state"

const PADDING_PRESETS = [0, 24, 48, 64]

const ASPECT_GLYPH_CLASSES: Record<CanvasAspectRatio, string> = {
  "16:9": "w-4 h-2.5",
  "9:16": "w-2.5 h-4",
  "1:1": "w-3.5 h-3.5",
  "5:4": "w-4 h-3",
  "4:5": "w-3 h-4",
}

interface AspectFrameGlyphProps {
  ratio: CanvasAspectRatio
  active?: boolean
}

/** Proportional miniature frame outline matching each canvas aspect ratio. */
function AspectFrameGlyph({ ratio, active = false }: AspectFrameGlyphProps) {
  return (
    <span
      className={cn(
        "inline-block shrink-0 rounded-[2px] border-[1.5px] transition-colors",
        ASPECT_GLYPH_CLASSES[ratio] ?? "w-3.5 h-3.5",
        active ? "border-primary bg-primary/15" : "border-muted-foreground/70 bg-transparent",
      )}
      aria-hidden
    />
  )
}

interface CanvasToolbarOverlayProps {
  className?: string
  /** Hold-to-peek: show the full uncropped recording while pressed (or `\` held). */
  onPeekActiveChange?: (active: boolean) => void
}

/**
 * Single-row studio framing bar docked above the monitor canvas. Provides
 * popover pickers for aspect ratio (with live resolution readout) and padding,
 * plus Smart fill and hold-to-peek controls when framing applies.
 */
export function CanvasToolbarOverlay({ className, onPeekActiveChange }: CanvasToolbarOverlayProps) {
  const engine = useTimelineStore((state) => state.engine)
  const draftTimeline = useTimelineStore((state) => state.draftTimeline)
  const timeline = draftTimeline ?? engine?.history.present ?? null
  const execute = useTimelineStore((state) => state.execute)
  const projectAssets = useTimelineStore((state) => state.project?.assets)
  const cursorEngine = useTimelineStore((state) => state.cursorEngine)
  const framingStatus = useScreenFramingStatus(timeline, projectAssets, cursorEngine)

  const [ratioOpen, setRatioOpen] = useState(false)
  const [isPeeking, setIsPeeking] = useState(false)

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
    setRatioOpen(false)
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

  const setPeek = (active: boolean) => {
    setIsPeeking(active)
    onPeekActiveChange?.(active)
  }

  const peekHandlers = onPeekActiveChange
    ? {
        onPointerDown: (event: PointerEvent<HTMLButtonElement>) => {
          if (event.button !== 0) return
          event.currentTarget.setPointerCapture?.(event.pointerId)
          setPeek(true)
        },
        onPointerUp: () => setPeek(false),
        onPointerCancel: () => setPeek(false),
        onLostPointerCapture: () => setPeek(false),
        onKeyDown: (event: KeyboardEvent<HTMLButtonElement>) => {
          if ((event.key === " " || event.key === "Enter") && !event.repeat) {
            event.preventDefault()
            setPeek(true)
          }
        },
        onKeyUp: (event: KeyboardEvent<HTMLButtonElement>) => {
          if (event.key === " " || event.key === "Enter") {
            event.preventDefault()
            setPeek(false)
          }
        },
        onBlur: () => setPeek(false),
      }
    : {}

  const triggerClassName =
    "h-7 inline-flex shrink-0 items-center gap-1.5 rounded-md border border-border bg-surface px-2.5 text-xs font-medium text-foreground shadow-e1 whitespace-nowrap transition-colors hover:border-border-strong hover:bg-surface-dim focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/50 cursor-pointer"

  return (
    <div
      className={cn("flex h-8 shrink-0 items-center justify-between gap-2", className)}
      role="toolbar"
      aria-label="Canvas framing controls"
    >
      {/* Left zone: aspect ratio & padding pickers */}
      <div className="flex min-w-0 items-center gap-1.5">
        <Popover open={ratioOpen} onOpenChange={setRatioOpen}>
          <PopoverTrigger asChild>
            <button
              type="button"
              className={triggerClassName}
              title={`Aspect ratio ${currentRatio} (${timeline.canvas.width}×${timeline.canvas.height})`}
            >
              <AspectFrameGlyph ratio={currentRatio} active />
              <span className="font-mono text-[11px] font-semibold tabular-nums">
                {currentRatio}
              </span>
              <span className="hidden text-border-strong sm:inline" aria-hidden>
                ·
              </span>
              <span className="hidden font-mono text-[11px] text-muted-foreground tabular-nums sm:inline">
                {timeline.canvas.width}×{timeline.canvas.height}
              </span>
              <ChevronDown className="size-3.5 text-muted-foreground" aria-hidden />
            </button>
          </PopoverTrigger>
          <PopoverContent align="start" className="w-64 rounded-lg p-1.5">
            <div className="px-2 py-1 text-[11px] font-medium text-subtle-foreground">
              Aspect ratio
            </div>
            <div className="flex flex-col gap-0.5" role="radiogroup" aria-label="Aspect ratio">
              {ASPECT_RATIO_OPTIONS.map((opt) => {
                const isSelected = currentRatio === opt.value
                return (
                  <button
                    key={opt.value}
                    type="button"
                    role="radio"
                    aria-checked={isSelected}
                    onClick={() => handleSelectRatio(opt.value)}
                    className={cn(
                      "flex w-full items-center gap-2.5 rounded-md px-2 py-1.5 text-left transition-colors cursor-pointer",
                      "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/50",
                      isSelected
                        ? "bg-primary/10 text-foreground"
                        : "text-foreground hover:bg-overlay",
                    )}
                  >
                    <span className="flex size-6 shrink-0 items-center justify-center rounded-sm bg-surface-dim">
                      <AspectFrameGlyph ratio={opt.value} active={isSelected} />
                    </span>
                    <span className="min-w-0 flex-1">
                      <span className="flex items-baseline justify-between gap-2">
                        <span className="font-mono text-xs font-semibold">{opt.label}</span>
                        <span className="font-mono text-[10px] text-muted-foreground tabular-nums">
                          {opt.resolution}
                        </span>
                      </span>
                      <span className="block truncate text-[11px] text-muted-foreground">
                        {opt.sublabel}
                      </span>
                    </span>
                    {isSelected ? (
                      <Check className="size-3.5 shrink-0 text-primary" aria-hidden />
                    ) : null}
                  </button>
                )
              })}
            </div>
          </PopoverContent>
        </Popover>

        <Popover>
          <PopoverTrigger asChild>
            <button
              type="button"
              className={triggerClassName}
              title={`Canvas padding (${currentPadding}px)`}
            >
              <Frame className="size-3.5 text-muted-foreground" aria-hidden />
              <span className="hidden text-muted-foreground md:inline">Padding</span>
              <span className="font-mono text-[11px] font-semibold tabular-nums">
                {currentPadding}px
              </span>
              <ChevronDown className="size-3.5 text-muted-foreground" aria-hidden />
            </button>
          </PopoverTrigger>
          <PopoverContent align="start" className="w-60 rounded-lg p-3">
            <SliderField
              label="Canvas padding"
              value={currentPadding}
              min={0}
              max={160}
              step={4}
              unit="px"
              onValueChange={handleSelectPadding}
              presets={PADDING_PRESETS.map((p) => ({ value: p, label: `${p}px` }))}
            />
          </PopoverContent>
        </Popover>
      </div>

      {/* Right zone: Smart fill toggle + hold-to-peek */}
      {showFramingControls && framingStatus ? (
        <div className="flex shrink-0 items-center gap-1.5">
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
              "h-7 inline-flex shrink-0 items-center gap-1.5 rounded-md border px-2.5 text-xs font-medium whitespace-nowrap transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/50 cursor-pointer",
              framingStatus.checked
                ? "border-primary/35 bg-primary/10 text-primary hover:bg-primary/15"
                : "border-border bg-surface text-muted-foreground shadow-e1 hover:border-border-strong hover:bg-surface-dim hover:text-foreground",
            )}
          >
            <Focus className="size-3.5 shrink-0" aria-hidden />
            <span>Smart fill</span>
            {framingStatus.checked ? (
              <span className="size-1.5 shrink-0 rounded-full bg-primary" aria-hidden />
            ) : null}
          </button>

          {onPeekActiveChange ? (
            <button
              type="button"
              title="Hold to show the full recording [\]"
              aria-label="Hold to show the full recording"
              className={cn(
                "h-7 inline-flex shrink-0 items-center gap-1.5 rounded-md border px-2 text-xs font-medium whitespace-nowrap transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/50 cursor-pointer",
                isPeeking
                  ? "border-primary/35 bg-primary/10 text-primary"
                  : "border-border bg-surface text-muted-foreground shadow-e1 hover:border-border-strong hover:bg-surface-dim hover:text-foreground",
              )}
              {...peekHandlers}
            >
              <Eye className="size-3.5 shrink-0" aria-hidden />
              <span>Peek</span>
              <Kbd className="h-4 min-w-4 px-1 text-[10px]">\</Kbd>
            </button>
          ) : null}
        </div>
      ) : null}
    </div>
  )
}
