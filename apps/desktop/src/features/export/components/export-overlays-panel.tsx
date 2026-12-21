import type {
  ProFeatureKey,
  ProjectExportSettings,
  RenderCaptionMode,
} from "@recordforge/contracts"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
  Switch,
} from "@recordforge/ui"
import { Keyboard, Subtitles } from "lucide-react"
import { ProBadge } from "../../licensing/pro-badge"

interface ExportOverlaysPanelProps {
  captionMode: RenderCaptionMode
  exportSettings?: ProjectExportSettings
  isAnimation: boolean
  isPro: boolean
  isRunning: boolean
  onCaptionModeChange?: (mode: RenderCaptionMode) => void
  onKeystrokeOverlayChange?: (patch: { enabled: boolean }) => void
  onOpenUpgradeDialog: (features: ProFeatureKey[]) => void
}

/** Caption delivery options and Pro keystroke badge overlay toggle. */
export function ExportOverlaysPanel({
  captionMode,
  exportSettings,
  isAnimation,
  isPro,
  isRunning,
  onCaptionModeChange,
  onKeystrokeOverlayChange,
  onOpenUpgradeDialog,
}: ExportOverlaysPanelProps) {
  return (
    <div className="flex flex-col gap-4">
      {/* Caption delivery card */}
      <div className="flex flex-col gap-3 rounded-xl border border-border bg-surface p-4">
        <div className="flex items-center gap-2 font-label text-xs font-bold uppercase tracking-wider text-muted-foreground">
          <Subtitles className="size-4 text-track-captions" aria-hidden />
          <span>Caption delivery</span>
        </div>
        <label className="flex flex-col gap-1.5 text-xs text-subtle-foreground">
          <span className="font-medium text-foreground">Output mode</span>
          <Select
            value={captionMode}
            onValueChange={(value) => onCaptionModeChange?.(value as RenderCaptionMode)}
            disabled={isRunning}
          >
            <SelectTrigger
              aria-label="Caption output mode"
              className="border-border bg-background text-xs text-foreground"
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value="burn-in">Burn into video</SelectItem>
              {!isAnimation ? <SelectItem value="sidecar">Write SRT sidecar</SelectItem> : null}
              <SelectItem value="none">Do not export captions</SelectItem>
            </SelectContent>
          </Select>
        </label>
      </div>

      {/* Keystroke overlay (Pro) */}
      {exportSettings ? (
        <div className="overflow-hidden rounded-xl border border-border bg-surface">
          <div className="flex items-center justify-between gap-4 p-4">
            <div className="flex items-center gap-2 font-label text-xs font-bold uppercase tracking-wider text-muted-foreground">
              <Keyboard className="size-4 text-primary" aria-hidden />
              <span>Keystroke badges</span>
              {!isPro ? <ProBadge /> : null}
            </div>
            <Switch
              checked={exportSettings.keystrokeOverlay.enabled}
              disabled={isRunning}
              aria-label="Keystroke badges"
              onCheckedChange={(enabled) => {
                if (enabled && !isPro) {
                  onOpenUpgradeDialog(["keystroke-overlay"])
                  return
                }
                onKeystrokeOverlayChange?.({ enabled })
              }}
            />
          </div>
          <p className="border-t border-border bg-surface-dim/40 px-4 py-3 text-xs leading-relaxed text-subtle-foreground">
            {exportSettings.keystrokeOverlay.enabled
              ? "Modifier combos recorded during capture (Ctrl+C, Alt+Tab…) appear as keycap badges — position, size, stack, and theme are configured under Keys in the editor. Plain typing is never recorded or shown."
              : "Enable to display recorded modifier shortcuts as keycap badges during playback. Plain typing is never recorded or shown."}
          </p>
        </div>
      ) : null}

      <p className="text-[11px] leading-relaxed text-muted-foreground">
        Canvas transforms, camera, cursor, captions, masks, audio fades, speed, and timeline gaps
        are resolved from the saved project.
      </p>
    </div>
  )
}
