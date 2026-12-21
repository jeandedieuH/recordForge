import type { ProFeatureKey, RenderChapterMode } from "@recordforge/contracts"
import {
  Badge,
  Button,
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@recordforge/ui"
import { Bookmark, Check, Copy } from "lucide-react"
import { ProBadge } from "../../licensing/pro-badge"

interface ExportChaptersPanelProps {
  chapterMode: RenderChapterMode
  markerCount: number
  youtubeChapterText: string
  chaptersMeetYouTubeRules: boolean
  copiedTimestamps: boolean
  isAnimation: boolean
  isWebp: boolean
  isPro: boolean
  isRunning: boolean
  onChapterModeChange?: (mode: RenderChapterMode) => void
  onCopyTimestamps: () => void
  onOpenUpgradeDialog: (features: ProFeatureKey[]) => void
}

/** Chapter export delivery mode and YouTube timestamp preview/copy card. */
export function ExportChaptersPanel({
  chapterMode,
  markerCount,
  youtubeChapterText,
  chaptersMeetYouTubeRules,
  copiedTimestamps,
  isAnimation,
  isWebp,
  isPro,
  isRunning,
  onChapterModeChange,
  onCopyTimestamps,
  onOpenUpgradeDialog,
}: ExportChaptersPanelProps) {
  return (
    <div className="flex flex-col gap-4">
      {/* Chapter delivery card */}
      <div className="flex flex-col gap-3 rounded-xl border border-border bg-surface p-4">
        <div className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-2 font-label text-xs font-bold uppercase tracking-wider text-muted-foreground">
            <Bookmark className="size-4 text-primary" aria-hidden />
            <span>Chapter delivery</span>
            {!isPro && !isAnimation ? <ProBadge /> : null}
          </div>
          <Badge variant="outline" className="text-[10px] font-normal">
            {markerCount} {markerCount === 1 ? "marker" : "markers"}
          </Badge>
        </div>

        {!isAnimation ? (
          <label className="flex flex-col gap-1.5 text-xs text-subtle-foreground">
            <span className="font-medium text-foreground">Export mode</span>
            <Select
              value={chapterMode}
              onValueChange={(value) => {
                // Chapter output is Pro; "none" stays available on Free.
                if (!isPro && value !== "none") {
                  onOpenUpgradeDialog(["chapters"])
                  return
                }
                onChapterModeChange?.(value as RenderChapterMode)
              }}
              disabled={isRunning}
            >
              <SelectTrigger
                aria-label="Chapter export mode"
                className="border-border bg-background text-xs text-foreground"
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="embed">Embed in MP4 metadata (Recommended)</SelectItem>
                <SelectItem value="sidecar">Write YouTube chapter file (.chapters.txt)</SelectItem>
                <SelectItem value="both">Embed MP4 & write YouTube chapter file</SelectItem>
                <SelectItem value="none">Do not export chapters</SelectItem>
              </SelectContent>
            </Select>
          </label>
        ) : (
          <p className="text-xs leading-relaxed text-subtle-foreground">
            {isWebp ? "WebP" : "GIF"} containers do not support embedded chapter tracks. You can
            still copy YouTube chapter timestamps below.
          </p>
        )}
      </div>

      {/* YouTube timestamps card */}
      {youtubeChapterText ? (
        <div className="flex flex-col gap-2.5 rounded-xl border border-border bg-surface p-4">
          <div className="flex items-center justify-between gap-2">
            <span className="text-sm font-semibold text-foreground">YouTube Timestamps</span>
            <Button
              variant="outline"
              size="sm"
              className="h-7 gap-1.5 text-xs"
              onClick={() => {
                if (!isPro) {
                  onOpenUpgradeDialog(["chapters"])
                  return
                }
                onCopyTimestamps()
              }}
            >
              {copiedTimestamps ? (
                <>
                  <Check className="size-3.5 text-success" aria-hidden />
                  <span>Copied</span>
                </>
              ) : (
                <>
                  <Copy className="size-3.5" aria-hidden />
                  <span>Copy timestamps</span>
                  {!isPro ? <ProBadge /> : null}
                </>
              )}
            </Button>
          </div>
          <pre className="max-h-44 overflow-y-auto whitespace-pre-wrap rounded-md border border-border/60 bg-background p-3 font-mono text-[11px] text-subtle-foreground select-text">
            {youtubeChapterText}
          </pre>
          <p className="text-[11px] text-muted-foreground">
            Paste these timestamps into your video description to enable video chapters.
          </p>
          {!chaptersMeetYouTubeRules ? (
            <p className="flex items-center gap-1.5 text-[11px] font-medium text-warning">
              <Bookmark className="size-3 shrink-0" aria-hidden />
              YouTube requires 3+ chapters spaced at least 10 seconds apart — these may not render
              as chapters.
            </p>
          ) : null}
        </div>
      ) : (
        <div className="rounded-xl border border-dashed border-border bg-surface-dim/50 p-4 text-xs leading-relaxed text-subtle-foreground">
          No markers on the timeline yet. Add one with the flag button, the &quot;M&quot; shortcut,
          or by double-clicking the time ruler — markers become export chapters and YouTube
          timestamps.
        </div>
      )}
    </div>
  )
}
