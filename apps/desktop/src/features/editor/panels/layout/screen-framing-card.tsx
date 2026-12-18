import { useId } from "react"
import type { ScreenFramingMode, ScreenFramingSettings } from "@recordforge/contracts"
import { createUpdateCanvasCommand } from "@recordforge/editor-core"
import { Button, SliderField, Switch } from "@recordforge/ui"
import { Focus, RotateCcw } from "lucide-react"
import { useTimelineStore } from "../../../../stores/timeline-store"
import { useScreenFramingStatus } from "./screen-framing-state"

const INTENSITY_PRESETS = [
  { value: 1, label: "1.0×" },
  { value: 1.5, label: "1.5×" },
  { value: 2, label: "2.0×" },
]

/**
 * Screen framing card (ADR 024 — Smart fill). Smart fill covers the screen
 * slot edge-to-edge and follows the cursor whenever the fitted recording would
 * letterbox and no camera is visible; the switch pins it On/Off, and the
 * intensity slider caps the tighten-over-cover zoom while the cursor is active.
 */
export function ScreenFramingCard() {
  const execute = useTimelineStore((state) => state.execute)
  const timeline = useTimelineStore((state) => state.engine?.history.present)
  const assets = useTimelineStore((state) => state.project?.assets)
  const cursorEngine = useTimelineStore((state) => state.cursorEngine)
  const status = useScreenFramingStatus(timeline ?? null, assets, cursorEngine)
  const toggleId = useId()
  const descId = useId()
  const headingId = useId()

  if (!status) return null
  const { settings, sourceSize, eligible, hasCamera, pinned, checked, active } = status

  const apply = (next: Partial<ScreenFramingSettings>) => {
    execute(createUpdateCanvasCommand({ screenFraming: { ...settings, ...next } }))
  }
  const setMode = (mode: ScreenFramingMode) => apply({ mode })
  const handleToggle = (on: boolean) => setMode(on ? "on" : "off")
  const switchDisabled = !pinned && eligible !== true

  let helper: string
  if (settings.mode === "off") {
    helper = "Off — the recording keeps its letterboxed framing."
  } else if (settings.mode === "on") {
    helper = "Always fills the screen slot, following the cursor."
  } else if (sourceSize === null) {
    helper = "Available once the recording dimensions are known."
  } else if (eligible === false) {
    helper = "Not needed — the recording already matches the canvas."
  } else if (hasCamera) {
    helper =
      "Fills the canvas whenever no camera is on stage — hidden layout windows, mute, or Show camera off."
  } else {
    helper = "Fills the canvas and follows the cursor while it moves."
  }

  return (
    <section
      aria-labelledby={headingId}
      className="flex flex-col gap-3 rounded-lg border border-border bg-surface-dim/50 p-3"
    >
      <div className="flex items-center justify-between gap-2">
        <div className="flex flex-col">
          <h3 id={headingId} className="text-xs font-semibold text-foreground">
            Screen framing
          </h3>
          <span className="text-[10px] text-subtle-foreground">Follow cursor</span>
        </div>
        <div className="flex items-center gap-1.5">
          {active ? (
            <span
              className="rounded-sm bg-primary/10 px-1.5 py-0.5 font-mono text-[10px] font-medium text-primary"
              title="Smart fill is active at the playhead"
            >
              Active
            </span>
          ) : null}
          {pinned ? (
            <Button
              type="button"
              variant="ghost"
              size="sm"
              className="h-6 gap-1 px-1.5 text-[10px] text-subtle-foreground hover:text-foreground"
              onClick={() => setMode("auto")}
              title="Reset screen framing to automatic (Auto)"
              aria-label="Reset screen framing to automatic"
            >
              <RotateCcw className="size-3" aria-hidden />
              Auto
            </Button>
          ) : (
            <span
              className="rounded-sm border border-border/70 bg-surface px-1.5 py-0.5 font-mono text-[10px] font-medium text-subtle-foreground"
              title="Follows the default rule: fill when the recording would letterbox and no camera is visible"
            >
              Auto
            </span>
          )}
        </div>
      </div>

      <div className="flex items-center justify-between gap-2">
        <label
          htmlFor={toggleId}
          className="flex min-h-6 cursor-pointer items-center gap-2 text-xs font-medium text-foreground"
        >
          <Focus className="size-4 text-primary" aria-hidden />
          <span>Smart fill</span>
        </label>
        <Switch
          id={toggleId}
          checked={checked}
          disabled={switchDisabled}
          aria-describedby={descId}
          onCheckedChange={handleToggle}
        />
      </div>

      <p id={descId} className="text-[11px] leading-snug text-subtle-foreground">
        {helper}
      </p>

      <SliderField
        label="Follow intensity"
        size="sm"
        value={settings.intensity}
        min={1}
        max={2}
        step={0.05}
        formatValue={(value) => `${value.toFixed(2)}×`}
        onChange={(value) => apply({ intensity: Math.round(value * 100) / 100 })}
        presets={INTENSITY_PRESETS}
      />
    </section>
  )
}
