import type {
  ExportCodec,
  ExportEncoderPreference,
  ExportFrameRate,
  ExportRendererPreference,
  ExportResolution,
  ProjectExportSettings,
  ProresProfile,
  TimelineCanvas,
} from "@recordforge/contracts"
import { resolveOutputDimensions } from "@recordforge/contracts"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@recordforge/ui"
import { Film, Volume2, Zap } from "lucide-react"

interface ExportVideoAudioPanelProps {
  canvas?: TimelineCanvas
  exportSettings?: ProjectExportSettings
  resolution: ExportResolution
  resolutionOptions: ExportResolution[]
  proResolutions: ExportResolution[]
  frameRate: ExportFrameRate
  isPro: boolean
  isRunning: boolean
  isGif: boolean
  isWebp: boolean
  isProRes: boolean
  isAnimation: boolean
  hardwareEncoderName?: string | null
  onSelectResolution: (resolution: ExportResolution) => void
  onFrameRateChange?: (frameRate: ExportFrameRate) => void
  onCodecChange?: (codec: ExportCodec) => void
  onProresProfileChange?: (profile: ProresProfile) => void
  onEncoderChange?: (encoder: ExportEncoderPreference) => void
  onRendererChange?: (renderer: ExportRendererPreference) => void
}

/** Video encoding controls (2-column grid) and compact audio summary strip. */
export function ExportVideoAudioPanel({
  canvas,
  exportSettings,
  resolution,
  resolutionOptions,
  proResolutions,
  frameRate,
  isPro,
  isRunning,
  isWebp,
  isProRes,
  isAnimation,
  hardwareEncoderName,
  onSelectResolution,
  onFrameRateChange,
  onCodecChange,
  onProresProfileChange,
  onEncoderChange,
  onRendererChange,
}: ExportVideoAudioPanelProps) {
  return (
    <div className="flex flex-col gap-4">
      {isAnimation ? (
        <div className="flex items-start gap-3 rounded-xl border border-border bg-surface p-4 text-xs text-subtle-foreground">
          <Film className="mt-0.5 size-4 shrink-0 text-track-screen" aria-hidden />
          <div className="flex flex-col gap-1">
            <span className="text-sm font-semibold text-foreground">
              {isWebp ? "Animated WebP" : "Animated GIF"} encoding
            </span>
            <p className="leading-relaxed">
              {isWebp
                ? "Animated WebP presets manage output resolution, frame rate, and 24-bit compression automatically. Switch presets in Format & Presets to trade file size against fidelity."
                : "Animated GIF presets manage output resolution, frame rate, palette generation, and dithering automatically. Switch presets in Format & Presets to trade file size against fidelity."}
            </p>
          </div>
        </div>
      ) : (
        <div className="rounded-xl border border-border bg-surface p-4">
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <label className="flex flex-col gap-1.5 text-xs text-subtle-foreground">
              <span className="font-medium text-foreground">Resolution</span>
              <Select
                value={resolution}
                onValueChange={(value) => onSelectResolution(value as ExportResolution)}
                disabled={isRunning}
              >
                <SelectTrigger
                  aria-label="Export resolution"
                  className="border-border bg-background text-xs text-foreground"
                >
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {resolutionOptions.map((tier) => {
                    const dims = canvas
                      ? resolveOutputDimensions(canvas.width, canvas.height, tier)
                      : null
                    const gated = !isPro && proResolutions.includes(tier)
                    return (
                      <SelectItem key={tier} value={tier}>
                        {tier === "canvas" ? "Project canvas" : tier}
                        {dims ? ` · ${dims.width}×${dims.height}` : ""}
                        {gated ? " (Pro)" : ""}
                      </SelectItem>
                    )
                  })}
                </SelectContent>
              </Select>
              <span className="text-[11px] text-muted-foreground">
                Larger tiers are never upscaled from the project canvas.
              </span>
            </label>

            <label className="flex flex-col gap-1.5 text-xs text-subtle-foreground">
              <span className="font-medium text-foreground">Frame rate</span>
              <Select
                value={frameRate}
                onValueChange={(value) => onFrameRateChange?.(value as ExportFrameRate)}
                disabled={isRunning}
              >
                <SelectTrigger
                  aria-label="Export frame rate"
                  className="border-border bg-background text-xs text-foreground"
                >
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="project">
                    {canvas ? `Project (${canvas.fps} fps)` : "Project"}
                  </SelectItem>
                  <SelectItem value="24">24 fps</SelectItem>
                  <SelectItem value="30">30 fps</SelectItem>
                  <SelectItem value="60">60 fps</SelectItem>
                </SelectContent>
              </Select>
              <span className="text-[11px] text-muted-foreground">
                Motion, zoom, and cursor compose natively at this rate.
              </span>
            </label>

            {isProRes ? (
              <label className="flex flex-col gap-1.5 text-xs text-subtle-foreground sm:col-span-2">
                <span className="font-medium text-foreground">ProRes profile</span>
                <Select
                  value={exportSettings?.proresProfile ?? "hq"}
                  onValueChange={(value) => onProresProfileChange?.(value as ProresProfile)}
                  disabled={isRunning}
                >
                  <SelectTrigger
                    aria-label="ProRes profile"
                    className="border-border bg-background text-xs text-foreground"
                  >
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="hq">422 HQ — mastering (default)</SelectItem>
                    <SelectItem value="standard">422 — high quality</SelectItem>
                    <SelectItem value="lt">422 LT — lighter</SelectItem>
                    <SelectItem value="proxy">422 Proxy — offline edits</SelectItem>
                  </SelectContent>
                </Select>
                <span className="text-[11px] text-muted-foreground">
                  10-bit 4:2:2 intra-only; audio is uncompressed PCM.
                </span>
              </label>
            ) : (
              <>
                <label className="flex flex-col gap-1.5 text-xs text-subtle-foreground">
                  <span className="font-medium text-foreground">Codec</span>
                  <Select
                    value={exportSettings?.codec ?? "h264"}
                    onValueChange={(value) => onCodecChange?.(value as "h264" | "hevc")}
                    disabled={isRunning}
                  >
                    <SelectTrigger
                      aria-label="Export codec"
                      className="border-border bg-background text-xs text-foreground"
                    >
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value="h264">H.264 (AVC)</SelectItem>
                      <SelectItem value="hevc">H.265 (HEVC)</SelectItem>
                    </SelectContent>
                  </Select>
                </label>

                <label className="flex flex-col gap-1.5 text-xs text-subtle-foreground">
                  <span className="font-medium text-foreground">Encoder</span>
                  <Select
                    value={exportSettings?.encoder ?? "auto"}
                    onValueChange={(value) => onEncoderChange?.(value as ExportEncoderPreference)}
                    disabled={isRunning}
                  >
                    <SelectTrigger
                      aria-label="Export encoder"
                      className="border-border bg-background text-xs text-foreground"
                    >
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value="auto">Auto (hardware when available)</SelectItem>
                      <SelectItem value="software">Software (x264/x265)</SelectItem>
                    </SelectContent>
                  </Select>
                  {hardwareEncoderName ? (
                    <span className="flex items-center gap-1.5 text-[11px] text-muted-foreground">
                      <Zap className="size-3 shrink-0 text-track-screen" aria-hidden />
                      {hardwareEncoderName} detected — used by Auto
                    </span>
                  ) : null}
                </label>
              </>
            )}

            <label className="flex flex-col gap-1.5 text-xs text-subtle-foreground sm:col-span-2">
              <span className="font-medium text-foreground">Renderer</span>
              <Select
                value={exportSettings?.renderer ?? "auto"}
                onValueChange={(value) => onRendererChange?.(value as ExportRendererPreference)}
                disabled={isRunning}
              >
                <SelectTrigger
                  aria-label="Export renderer"
                  className="border-border bg-background text-xs text-foreground"
                >
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="auto">Auto (GPU when supported)</SelectItem>
                  <SelectItem value="gpu">GPU compositor</SelectItem>
                  <SelectItem value="compatibility">FFmpeg compatibility</SelectItem>
                </SelectContent>
              </Select>
              <span className="text-[11px] text-muted-foreground">
                Auto composites on the GPU and falls back to FFmpeg when unsupported or unavailable.
              </span>
            </label>
          </div>
        </div>
      )}

      {/* Compact audio status strip */}
      <div className="flex items-center gap-2.5 rounded-lg border border-border bg-surface-dim/50 px-3.5 py-2.5 text-xs text-subtle-foreground">
        <Volume2 className="size-4 shrink-0 text-track-mic" aria-hidden />
        <p className="leading-snug">
          <strong className="font-medium text-foreground">Audio:</strong>{" "}
          {isAnimation
            ? `Animated ${isWebp ? "WebP" : "GIF"} files do not support audio tracks. The exported file will be video-only.`
            : "Audio tracks use the saved mute, solo, gain, fade, role, and speed settings."}
        </p>
      </div>
    </div>
  )
}
