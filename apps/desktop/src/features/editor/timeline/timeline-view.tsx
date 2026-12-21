import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react"
import { useShallow } from "zustand/react/shallow"
import { importAssets, toAssetUrl } from "../../../lib/assets"
import { isTauri } from "../../../lib/settings"
import {
  type AnnotationClip,
  type CursorSmoothing,
  type ImageClip,
  type ManualZoomSegment,
  type MaskClip,
  type MediaJob,
  type MediaVideoTrackOutput,
  type ProjectAsset,
  type TextClip,
  type TimelineClip,
  type TimelineMarker,
  type TimelineTrack,
  type ZoomPreset,
} from "@recordforge/contracts"
import {
  buildSmartZoomSegment,
  createAddAnnotationClipCommand,
  createAddCameraLayoutCommand,
  createAddExternalAudioClipCommand,
  createAddImageClipCommand,
  createAddMaskClipCommand,
  createAddMarkerCommand,
  createAddTrackCommand,
  createAddVideoClipCommand,
  createAddZoomSegmentCommand,
  createDeleteClipCommand,
  createDeleteCameraLayoutCommand,
  createDeleteClipsCommand,
  createDeleteMarkerCommand,
  createDeleteRangeCommand,
  createDeleteCursorRangeCommand,
  createDeleteZoomSegmentCommand,
  createDuplicateClipCommand,
  createDuplicateClipsCommand,
  createGroupClipsCommand,
  createMoveClipCommand,
  createMoveClipsCommand,
  createMoveTrackCommand,
  createRippleDeleteClipCommand,
  createRippleDeleteClipsCommand,
  createRippleDeleteRangeCommand,
  createResizeCursorRangeCommand,
  createSplitAllClipsCommand,
  createSetClipSpeedCommand,
  createSplitClipCommand,
  createSplitCursorRangeCommand,
  createSplitZoomSegmentCommand,
  createTrimClipCommand,
  createUngroupClipsCommand,
  createUpdateClipAudioCommand,
  createUpdateCameraLayoutCommand,
  createUpdateCursorRangeCommand,
  createUpdateMarkerCommand,
  createUpdateTrackCommand,
  createUpdateZoomSegmentCommand,
  clipsInTimelineOrder,
  expandClipIdsThroughGroups,
  extendClipSelection,
  findClip,
  getClipGroupId,
  getManualZoomSegments,
  mergeClipIds,
  nextCameraLayoutKind,
  selectAllClipIds,
  toggleClipSelection,
  sourceToTimelineForTrack,
  canvasShadowStyle,
  computeBackgroundImageLayerStyle,
  getCameraFrame,
  resolveCameraFrame,
  resolveKeystrokeTimelineTimes,
  resolveScreenFraming,
} from "@recordforge/editor-core"
import {
  findCursorEventAtTime,
  getCursorPointAtTimelineTime,
  isCursorClickEdge,
  sourcePointToZoomSpace,
  timelineToCursorSourceTime,
  zoomTargetForCursorPoint,
} from "@recordforge/cursor-core"
import { buildOverlayRenderPlan, isTimelineAudioMuted } from "@recordforge/media-core"
import { AlertCircle, Eye, Monitor, ZoomIn } from "lucide-react"
import { Button, EmptyState, IconButton, Progress, Skeleton, cn, useToast } from "@recordforge/ui"
import { useEditorStore } from "../../../stores/editor-store"
import { useTimelineStore } from "../../../stores/timeline-store"
import type {
  DerivativeResource,
  WaveformResources,
  ThumbnailManifest,
  VideoTrackThumbnailResources,
} from "../media/derivative-resources"
import { AudioTrackPreview } from "./audio-track-preview"
import { CaptionPreview } from "./caption-preview"
import { KeystrokePreview } from "../keystrokes/keystroke-preview"
import { CameraPreview } from "./camera-preview"
import { MaskPreview } from "./mask-preview"
import { OverlayCanvas } from "../canvas/overlay-canvas"
import { getAnnotationEditTime, type AnnotationDrawSettings } from "../annotations/annotation-tools"
import { OverlaySelectionLayer } from "../canvas/overlay-selection-layer"
import { VideoLayerOverlay, type VideoLayerPreviewItem } from "../canvas/video-layer-overlay"
import { usePreRenderedBackground } from "../canvas/background-cache"
import {
  assetDurationMs,
  createImageClipForAsset,
  createVideoClipForAsset,
} from "../assets/asset-clip-factory"
import { TimelineLanes, type CursorRangeAction, type ZoomSegmentAction } from "./timeline-lanes"
import { TimelineToolbar, type TimelineTool } from "./timeline-toolbar"
import { formatTimelineTime } from "./timeline-ruler"
import { findNextCut, findPreviousCut, getTimelineEditPoints } from "./timeline-navigation"
import { useOverlayInteraction } from "../canvas/use-overlay-interaction"
import { useTimelineInteraction } from "./use-timeline-interaction"
import { usePlaybackClock } from "./use-playback-clock"
import { PlaybackOverlays } from "../canvas/playback-overlays"
import { BorderOverlay } from "../canvas/border-overlay"
import { getPlayheadSnapshot, subscribeToPlayhead } from "./use-playback-state"
import { ResizableHandle } from "../shell/resizable-handle"
import { useResizableDimension } from "../shell/use-resizable-dimension"
import { VideoCanvasControls } from "../canvas/video-canvas-controls"
import {
  contentRect,
  fitScreenDefault,
  fitScreenInSlot,
  sameScreenSlot,
  type ScreenSlotRect,
} from "../canvas/screen-slot-bounds"
import { CanvasToolbarOverlay } from "../canvas/canvas-toolbar-overlay"

interface TimelineViewProps {
  recordingId: string
  thumbnailResource: DerivativeResource<ThumbnailManifest> & { retry: () => void }
  videoThumbnailResources?: VideoTrackThumbnailResources
  waveformResources: WaveformResources
  drawMode?: boolean
  drawSettings?: AnnotationDrawSettings
  onFinishDrawing?: () => void
}

interface SelectedClip {
  clip: TimelineClip
  track: TimelineTrack
}

interface VideoBounds {
  left: number
  top: number
  width: number
  height: number
  scale: number
  /** CSS pixels per canvas pixel — stays uniform even in side-by-side slots. */
  canvasScale: number
}

function isOverlayClip(clip: TimelineClip): clip is AnnotationClip | TextClip | ImageClip {
  return clip.kind === "annotation" || clip.kind === "text" || clip.kind === "image"
}

function isPreparingJob(job: MediaJob | null): boolean {
  return job?.kind === "prepare" && (job.status === "pending" || job.status === "running")
}

function isFailedPreparationJob(job: MediaJob | null): boolean {
  return job?.kind === "prepare" && job.status === "failed"
}

function TimelineLoadingState() {
  return (
    <div
      className="flex h-full min-h-160 flex-col overflow-hidden bg-background text-foreground select-none"
      aria-label="Loading timeline"
      aria-busy="true"
    >
      {/* Top Section: Monitor Canvas Preview */}
      <div className="flex min-h-0 flex-1 border-b border-border">
        <div className="flex min-w-0 flex-1 flex-col bg-background p-4">
          <div className="@container-size relative flex min-h-0 flex-1 items-center justify-center overflow-hidden rounded-xl border border-border bg-black p-2 shadow-e2">
            {/* Centered Canvas Container */}
            <div className="relative flex aspect-video max-h-full w-full max-w-4xl items-center justify-center rounded-lg border border-border/20 bg-surface-dim/40">
              <div className="flex flex-col items-center gap-3 text-center">
                <div className="flex size-16 items-center justify-center rounded-2xl bg-surface-dim text-primary/30">
                  <Monitor className="size-8 animate-pulse" aria-hidden />
                </div>
                <Skeleton className="h-4 w-32 rounded-md" />
              </div>
            </div>

            {/* Media status badge skeleton at top-left */}
            <div className="pointer-events-none absolute left-4 top-4 flex items-center gap-1.5 rounded-full border border-border/80 bg-background/80 px-2.5 py-1 backdrop-blur shadow-e1">
              <Skeleton className="size-1.5 rounded-full" />
              <Skeleton className="h-2.5 w-20 rounded" />
            </div>
          </div>
        </div>
      </div>

      {/* Resizable handle divider placeholder */}
      <div className="h-1 shrink-0 border-y border-border bg-surface-dim" />

      {/* Bottom Section: Integrated Toolbar & Timeline Lanes */}
      <div className="flex shrink-0 flex-col bg-surface-dim" style={{ height: 340 }}>
        {/* TimelineToolbar Skeleton */}
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border bg-surface-dim/80 px-3 py-1.5 backdrop-blur-md">
          {/* Left Section: Tool Selection & Quick Actions */}
          <div className="flex items-center gap-1.5">
            <div className="flex items-center rounded-lg border border-border/80 bg-surface/90 p-0.5 shadow-e1 gap-1">
              <Skeleton className="size-7 rounded-md" />
              <Skeleton className="size-7 rounded-md" />
              <Skeleton className="size-7 rounded-md" />
            </div>
            <div className="h-4 w-px bg-border/60" />
            <Skeleton className="h-7 w-20 rounded-md" />
            <Skeleton className="size-7 rounded-md" />
            <Skeleton className="h-7 w-16 rounded-md" />
            <Skeleton className="h-7 w-18 rounded-md" />
          </div>

          {/* Center Section: Transport Controls & Timecode */}
          <div className="flex items-center gap-2">
            <Skeleton className="size-7 rounded-md" />
            <Skeleton className="size-7 rounded-md" />
            <Skeleton className="size-8 rounded-full" />
            <Skeleton className="size-7 rounded-md" />
            <Skeleton className="size-7 rounded-md" />
            <Skeleton className="h-6 w-32 rounded-md" />
          </div>

          {/* Right Section: Playback Speed & Zoom Controls */}
          <div className="flex items-center gap-2">
            <Skeleton className="h-7 w-18 rounded-md" />
            <div className="hidden h-4 w-px bg-border/60 sm:block" />
            <div className="hidden items-center gap-1 sm:flex">
              <Skeleton className="size-7 rounded-md" />
              <Skeleton className="h-2 w-20 rounded-full" />
              <Skeleton className="size-7 rounded-md" />
              <Skeleton className="h-6 w-12 rounded-md" />
              <Skeleton className="h-3 w-8 rounded" />
            </div>
          </div>
        </div>

        {/* TimelineLanes Skeleton */}
        <div className="flex min-h-0 flex-1 select-none overflow-hidden">
          {/* Left Column: Track Headers */}
          <div className="w-48 shrink-0 overflow-hidden border-r border-border bg-surface shadow-e1 z-20 flex flex-col">
            <div className="flex h-13 flex-col justify-center border-b border-border/80 bg-surface-dim/95 px-3">
              <Skeleton className="h-3 w-24 rounded" />
              <Skeleton className="mt-1.5 h-2 w-16 rounded" />
            </div>
            <div className="flex flex-col divide-y divide-border/40">
              {[
                { label: "Screen", width: "w-20" },
                { label: "Audio", width: "w-16" },
                { label: "Camera", width: "w-18" },
              ].map((item, idx) => (
                <div key={idx} className="flex h-14 items-center justify-between px-3">
                  <div className="flex items-center gap-2">
                    <Skeleton className="size-4 rounded" />
                    <Skeleton className={`h-3.5 ${item.width} rounded`} />
                  </div>
                  <div className="flex items-center gap-1">
                    <Skeleton className="size-5 rounded" />
                    <Skeleton className="size-5 rounded" />
                    <Skeleton className="size-5 rounded" />
                  </div>
                </div>
              ))}
            </div>
          </div>

          {/* Right Column: Scrollable Ruler & Tracks Area */}
          <div className="min-w-0 flex-1 overflow-hidden flex flex-col bg-surface-dim/40">
            {/* Ruler Skeleton */}
            <div className="flex h-13 items-center border-b border-border/80 bg-surface-dim/90 px-4">
              <div className="flex w-full items-center justify-between opacity-60">
                {Array.from({ length: 6 }).map((_, i) => (
                  <div key={i} className="flex flex-col items-center gap-1">
                    <Skeleton className="h-2 w-10 rounded" />
                    <div className="h-2 w-px bg-border" />
                  </div>
                ))}
              </div>
            </div>

            {/* Track Lanes Skeleton */}
            <div className="flex flex-1 flex-col gap-2 p-2">
              <div className="flex h-14 items-center rounded-md bg-surface-dim/60 px-2">
                <Skeleton className="h-10 w-3/4 rounded-lg bg-overlay/80" />
              </div>
              <div className="flex h-14 items-center rounded-md bg-surface-dim/60 px-2">
                <Skeleton className="h-10 w-4/5 rounded-lg bg-overlay/80" />
              </div>
              <div className="flex h-14 items-center rounded-md bg-surface-dim/60 px-2">
                <Skeleton className="h-10 w-1/2 rounded-lg bg-overlay/80" />
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>
  )
}

function EditorErrorState({
  recordingId,
  message,
  onRetry,
}: {
  recordingId: string
  message: string
  onRetry: () => void
}) {
  return (
    <div className="flex h-full min-h-160 items-center justify-center p-8">
      <EmptyState
        icon={AlertCircle}
        title="Couldn't load this recording"
        description="The editor could not load the recording assets. Try again, or return to the library."
        action={<Button onClick={onRetry}>Retry loading</Button>}
        secondaryAction={
          <span className="text-xs text-subtle-foreground">
            {import.meta.env.DEV
              ? `${message} (${recordingId})`
              : "Your original recording is unchanged."}
          </span>
        }
        className="max-w-lg"
      />
    </div>
  )
}

export function TimelineView({
  recordingId,
  thumbnailResource,
  videoThumbnailResources,
  waveformResources,
  drawMode = false,
  drawSettings,
  onFinishDrawing,
}: TimelineViewProps) {
  const engine = useTimelineStore((state) => state.engine)
  const draftTimeline = useTimelineStore((state) => state.draftTimeline)
  const timeline = draftTimeline ?? engine?.history.present ?? null
  // Everything in view except playheadMs — shallow equality means a playback
  // tick produces an identical object, so this component no longer re-renders
  // per video frame. Playhead consumers read getPlayheadSnapshot() in event
  // handlers or subscribe via leaf components (PlaybackOverlays, needles).
  const view = useTimelineStore(
    useShallow((state) => ({
      zoom: state.view.zoom,
      scrollMs: state.view.scrollMs,
      isPlaying: state.view.isPlaying,
      playbackRate: state.view.playbackRate,
      previewQuality: state.view.previewQuality,
      durationMs: state.view.durationMs,
      selection: state.view.selection,
      snapEnabled: state.view.snapEnabled,
      snapThresholdMs: state.view.snapThresholdMs,
      collapsedTrackIds: state.view.collapsedTrackIds,
      trackHeights: state.view.trackHeights,
    })),
  )
  const recording = useTimelineStore((state) => state.recording)
  const project = useTimelineStore((state) => state.project)
  const assetPaths = useTimelineStore((state) => state.assetPaths)
  const syncProject = useTimelineStore((state) => state.syncProject)
  const refreshAssetPaths = useTimelineStore((state) => state.refreshAssetPaths)
  const metadata = useTimelineStore((state) => state.metadata)
  const cursorTelemetry = useTimelineStore((state) => state.cursorTelemetry)
  const cursorEngine = useTimelineStore((state) => state.cursorEngine)
  const keystrokeData = useTimelineStore((state) => state.keystrokeData)
  const activeJob = useTimelineStore((state) => state.activeJob)
  const cursorClickSourceTimesMs = useMemo(() => {
    if (!cursorTelemetry) return []
    return cursorTelemetry.events.filter(isCursorClickEdge).map((event) => event.tMs)
  }, [cursorTelemetry])
  // Typing activity for smart fill's follow-camera: keystroke times live in the
  // recording clock, so map them onto timeline time through the screen clips.
  const typingTimesMs = useMemo(
    () =>
      timeline && keystrokeData
        ? resolveKeystrokeTimelineTimes(timeline, keystrokeData.events)
        : [],
    [timeline, keystrokeData],
  )
  const isLoading = useTimelineStore((state) => state.isLoading)
  const error = useTimelineStore((state) => state.error)
  const draftError = useTimelineStore((state) => state.draftError)
  const load = useTimelineStore((state) => state.load)
  const execute = useTimelineStore((state) => state.execute)
  const undo = useTimelineStore((state) => state.undo)
  const redo = useTimelineStore((state) => state.redo)
  const save = useTimelineStore((state) => state.save)
  const play = useTimelineStore((state) => state.play)
  const pause = useTimelineStore((state) => state.pause)
  const togglePlay = useTimelineStore((state) => state.togglePlay)
  const seek = useTimelineStore((state) => state.seek)
  const setPlaybackRate = useTimelineStore((state) => state.setPlaybackRate)
  const setZoom = useTimelineStore((state) => state.setZoom)
  const setScroll = useTimelineStore((state) => state.setScroll)
  const setSnapEnabled = useTimelineStore((state) => state.setSnapEnabled)
  const setSnapThreshold = useTimelineStore((state) => state.setSnapThreshold)
  const toggleTrackCollapsed = useTimelineStore((state) => state.toggleTrackCollapsed)
  const setTrackHeight = useTimelineStore((state) => state.setTrackHeight)
  const setSelection = useTimelineStore((state) => state.setSelection)
  const clearError = useTimelineStore((state) => state.clearError)
  const missingAssets = useEditorStore((state) => state.missingAssets)
  const { toast } = useToast()

  const videoRef = useRef<HTMLVideoElement | null>(null)
  // Wrapper around the screen's A/B video slots. Zoom transforms target this
  // element so a slot swap mid-zoom keeps one continuous transform.
  const screenSurfaceRef = useRef<HTMLDivElement | null>(null)
  const monitorRef = useRef<HTMLDivElement>(null)
  const canvasRef = useRef<HTMLDivElement>(null)
  const [videoBounds, setVideoBounds] = useState<VideoBounds | null>(null)
  const [tool, setTool] = useState<TimelineTool>("select")
  const [useOriginalMedia, setUseOriginalMedia] = useState(false)
  const [rescueWithProxy, setRescueWithProxy] = useState(false)
  const [mediaError, setMediaError] = useState(false)
  const [thumbnailSpriteError, setThumbnailSpriteError] = useState(false)
  const [showMinimap, setShowMinimap] = useState(true)

  const [timelineHeight, setTimelineHeight] = useResizableDimension({
    defaultValue: 340,
    min: 180,
    max: 560,
    storageKey: "recordforge:editor:timelineHeight",
  })

  const interaction = useTimelineInteraction()
  const overlayInteraction = useOverlayInteraction({
    canvasRef,
    canvasWidth: timeline?.canvas.width ?? 1,
    canvasHeight: timeline?.canvas.height ?? 1,
  })

  const selectedClip = useMemo<SelectedClip | null>(() => {
    const selection = view.selection
    if (!timeline || !selection || selection.kind !== "clip") return null
    for (const track of timeline.tracks) {
      const clip = track.clips.find((candidate) => candidate.id === selection.primaryClipId)
      if (clip) return { clip, track }
    }
    return null
  }, [timeline, view.selection])

  const selectedOverlayClip =
    selectedClip && isOverlayClip(selectedClip.clip) ? selectedClip.clip : null

  const selectedMarker = useMemo<TimelineMarker | null>(() => {
    const selection = view.selection
    if (!timeline || !selection || selection.kind !== "marker") return null
    return timeline.markers.find((marker) => marker.id === selection.markerId) ?? null
  }, [timeline, view.selection])

  useEffect(() => {
    if (view.selection?.kind === "clip" && !selectedClip) setSelection(null)
    if (view.selection?.kind === "marker" && !selectedMarker) setSelection(null)
  }, [selectedClip, selectedMarker, setSelection, view.selection])

  useEffect(() => {
    setUseOriginalMedia(false)
    setRescueWithProxy(false)
    setMediaError(false)
    setThumbnailSpriteError(false)
  }, [recordingId])

  useEffect(() => {
    setThumbnailSpriteError(false)
  }, [activeJob?.id, activeJob?.outputs?.thumbnailManifestPath])

  const proxyPath = activeJob?.outputs?.proxyPath ?? null
  const originalPath = recording?.outputPath ?? null
  // The preview decodes the original in Quality mode; reduced modes prefer
  // the on-demand proxy. rescueWithProxy swaps to the proxy when the original
  // cannot be decoded (unsupported codec in the webview).
  const wantsProxy = view.previewQuality !== "quality" || rescueWithProxy
  const isUsingProxy = Boolean(wantsProxy && proxyPath && !useOriginalMedia)
  const isPreparing = isPreparingJob(activeJob)
  const isPreparationFailed = isFailedPreparationJob(activeJob)
  const mediaPath = isUsingProxy ? proxyPath : originalPath
  const mediaUrl = useMemo(
    () => toAssetUrl(mediaPath, recording?.workDir),
    [mediaPath, recording?.workDir],
  )
  const selectedZoomSegment = useMemo(() => {
    if (!view.selection || view.selection.kind !== "zoom" || !timeline) return null
    const zoomSelection = view.selection
    return (timeline.zoomSegments ?? []).find((s) => s.id === zoomSelection.segmentId) ?? null
  }, [view.selection, timeline])
  // Framing mode: while a zoom segment is selected the screen renders unzoomed
  // so the overlay frame matches what is on screen. "Preview zoom" opts back
  // into the real zoomed render without leaving edit mode.
  const zoomPreviewActive = useTimelineStore((state) => state.zoomPreviewActive)
  const setZoomPreviewActive = useTimelineStore((state) => state.setZoomPreviewActive)
  const isZoomFraming = Boolean(selectedZoomSegment?.enabled) && !zoomPreviewActive
  const cursorClickTimesMs = useMemo(() => {
    if (!timeline) return []
    const screenAssetId = timeline.tracks.find((track) => track.kind === "screen")?.clips[0]
      ?.assetId
    if (!screenAssetId) return []
    return cursorClickSourceTimesMs.flatMap((sourceTimeMs) => {
      const mapped = sourceToTimelineForTrack(timeline, "screen", screenAssetId, sourceTimeMs)
      return mapped ? [mapped.timelineMs] : []
    })
  }, [cursorClickSourceTimesMs, timeline])
  const audioTrackOutputs = activeJob?.outputs?.audioTracks ?? []
  const cameraVideoOutputs: MediaVideoTrackOutput[] = activeJob?.outputs?.videoTracks ?? []
  const cameraClips = useMemo(
    () =>
      timeline?.tracks
        .filter((track) => track.kind === "camera" && !track.muted)
        .flatMap((track) =>
          track.clips.filter(
            (clip): clip is Extract<TimelineClip, { kind: "camera" }> => clip.kind === "camera",
          ),
        ) ?? [],
    [timeline],
  )
  const maskClips = useMemo(
    () =>
      timeline?.tracks
        .filter((track) => track.kind === "effects" && !track.muted)
        .flatMap((track) => track.clips.filter((clip): clip is MaskClip => clip.kind === "mask")) ??
      [],
    [timeline],
  )
  const annotationClips = useMemo(
    () =>
      timeline?.tracks
        .filter((track) => !track.muted)
        .flatMap((track) =>
          track.clips.filter((clip): clip is AnnotationClip => clip.kind === "annotation"),
        ) ?? [],
    [timeline],
  )
  const textClips = useMemo(
    () =>
      timeline?.tracks
        .filter((track) => !track.muted)
        .flatMap((track) => track.clips.filter((clip): clip is TextClip => clip.kind === "text")) ??
      [],
    [timeline],
  )
  const imageClips = useMemo(
    () =>
      timeline?.tracks
        .filter((track) => !track.muted)
        .flatMap((track) =>
          track.clips.filter((clip): clip is ImageClip => clip.kind === "image"),
        ) ?? [],
    [timeline],
  )
  /**
   * B-roll preview layers (#13) in paint order. Earlier tracks sit on top
   * (`layerOrder`), so the list is built bottom-up for DOM painting.
   */
  const videoLayers = useMemo<VideoLayerPreviewItem[]>(() => {
    const items: VideoLayerPreviewItem[] = []
    for (const track of [...(timeline?.tracks ?? [])].reverse()) {
      if (track.muted) continue
      for (const clip of track.clips) {
        if (clip.kind !== "video" || clip.enabled === false) continue
        items.push({ clip, muted: track.muted, volume: clip.volume * track.volume })
      }
    }
    return items
  }, [timeline])
  const videoClips = useMemo(() => videoLayers.map((layer) => layer.clip), [videoLayers])
  const overlayRenderPlan = useMemo(
    () => (timeline ? buildOverlayRenderPlan(timeline, project?.assets) : null),
    [project?.assets, timeline],
  )
  const overlayAssetUrls = useMemo(
    () =>
      Object.fromEntries(
        (project?.assets ?? [])
          .filter(
            (asset) =>
              // Images/graphics feed the overlay canvas; video assets feed the
              // b-roll preview surface (#13).
              (asset.kind === "image" || asset.kind === "video" || asset.role === "graphic") &&
              asset.status !== "missing",
          )
          .flatMap((asset) => {
            const rawPath = assetPaths[asset.id] ?? asset.path
            const url = toAssetUrl(rawPath, recording?.workDir)
            return url ? [[asset.id, url] as const] : []
          }),
      ),
    [assetPaths, project?.assets, recording?.workDir],
  )
  const isPreviewMuted =
    audioTrackOutputs.length > 0 || (timeline ? isTimelineAudioMuted(timeline) : false)

  useEffect(() => {
    const video = videoRef.current
    if (video) {
      video.muted = isPreviewMuted
    }
  }, [isPreviewMuted, mediaUrl])
  const retryThumbnail = useCallback(() => {
    setThumbnailSpriteError(false)
    // Retry every sprite source: the recording sprite plus the per-stream and
    // per-asset manifests behind camera and b-roll filmstrips.
    thumbnailResource.retry()
    videoThumbnailResources?.retry()
  }, [thumbnailResource, videoThumbnailResources])

  // One non-blocking retry surface when a clip sprite manifest cannot be read;
  // the timeline itself keeps working without filmstrips.
  const spriteRetryShownRef = useRef(false)
  const videoThumbnailStatus = videoThumbnailResources?.status
  const assetThumbnailsFailed = videoThumbnailResources?.byAsset
  useEffect(() => {
    if (videoThumbnailStatus === "error" && !spriteRetryShownRef.current) {
      spriteRetryShownRef.current = true
      // Name the assets that failed so the user knows which clip lost its strip.
      const failingNames = [...(assetThumbnailsFailed?.entries() ?? [])]
        .filter(([, resource]) => resource.status === "error")
        .flatMap(([assetId]) => {
          const asset = project?.assets.find((candidate) => candidate.id === assetId)
          if (!asset) return []
          const name = asset.path.split(/[\\/]/).pop()
          return [name ?? asset.role]
        })
      toast({
        title: "Clip thumbnails unavailable",
        description:
          failingNames.length > 0
            ? `Could not load the filmstrip for ${failingNames.slice(0, 2).join(", ")}${
                failingNames.length > 2 ? ` and ${failingNames.length - 2} more` : ""
              }.`
            : "A clip filmstrip could not load its sprite image.",
        variant: "warning",
        action: {
          label: "Retry",
          onClick: () => {
            spriteRetryShownRef.current = false
            retryThumbnail()
          },
        },
      })
    }
    if (videoThumbnailStatus === "content" || videoThumbnailStatus === "missing") {
      spriteRetryShownRef.current = false
    }
  }, [assetThumbnailsFailed, project?.assets, retryThumbnail, toast, videoThumbnailStatus])

  // Whether the playhead sits inside a side-by-side camera clip — tracked in a
  // ref and recomputed via an imperative playhead subscription so playback
  // Resolved camera screen slot (clip-level split or a layout-lane side-by-side
  // window). The ref keeps per-tick slot resolution out of React state.
  const screenSlotRef = useRef<ScreenSlotRect | null>(null)
  // Smart fill (ADR 024): the clip/framing wrappers inside the zoom surface.
  // PlaybackOverlays writes the framing pose straight to their styles so
  // cursor-following updates bypass React during playback.
  const screenClipRef = useRef<HTMLDivElement | null>(null)
  const screenFramingRef = useRef<HTMLDivElement | null>(null)
  const screenFramingEngagedRef = useRef(false)
  const screenFramingWouldRef = useRef(false)
  const [screenFramingEngaged, setScreenFramingEngaged] = useState(false)
  const [screenFramingWould, setScreenFramingWould] = useState(false)
  const peekFullRecordingRef = useRef(false)
  const [peekFullRecording, setPeekFullRecording] = useState(false)
  const [screenSourceSize, setScreenSourceSize] = useState<{
    width: number
    height: number
  } | null>(null)

  const resolveFramingEngaged = useCallback(
    (timeMs: number): boolean => {
      const video = videoRef.current
      if (!timeline || !video || video.videoWidth <= 0 || video.videoHeight <= 0) return false
      const framing = resolveScreenFraming({
        state: timeline,
        timeMs,
        sourceSize: { width: video.videoWidth, height: video.videoHeight },
        cursorEngine,
        typingTimesMs,
      })
      return framing.mode !== "fit"
    },
    [timeline, cursorEngine, typingTimesMs],
  )

  const updateVideoBounds = useCallback(() => {
    const canvas = canvasRef.current
    const video = videoRef.current
    if (!canvas) {
      setVideoBounds(null)
      return
    }

    const canvasRect = canvas.getBoundingClientRect()
    const canvasWidth = canvas.clientWidth
    const canvasHeight = canvas.clientHeight
    if (canvasWidth <= 0 || canvasHeight <= 0) {
      setVideoBounds(null)
      return
    }

    const width = Math.max(1, timeline?.canvas.width ?? 1)
    const height = Math.max(1, timeline?.canvas.height ?? 1)
    const padding = timeline?.canvas.padding ?? 0

    const canvasScale = canvasWidth / width

    const sourceWidth = video && video.videoWidth > 0 ? video.videoWidth : width
    const sourceHeight = video && video.videoHeight > 0 ? video.videoHeight : height
    if (video && video.videoWidth > 0 && video.videoHeight > 0) {
      setScreenSourceSize((previous) =>
        previous?.width === video.videoWidth && previous?.height === video.videoHeight
          ? previous
          : { width: video.videoWidth, height: video.videoHeight },
      )
    }
    const positionY =
      timeline?.canvas.aspectRatio === "16:9" ? 0.5 : (timeline?.canvas.videoPositionY ?? 0.5)

    // Smart fill engages its framing wrapper (PlaybackOverlays writes the pose
    // per frame), so the clip/zoom surface spans the whole canvas here. While
    // the user holds Peek (`\`), the surface falls back to the fitted bounds.
    const framingWould = resolveFramingEngaged(getPlayheadSnapshot())
    const framingEngaged = framingWould && !peekFullRecordingRef.current
    screenFramingWouldRef.current = framingWould
    screenFramingEngagedRef.current = framingEngaged
    setScreenFramingWould(framingWould)
    setScreenFramingEngaged(framingEngaged)

    const slot = screenSlotRef.current
    const nextBounds: VideoBounds = framingEngaged
      ? {
          left: 0,
          top: 0,
          width: canvasWidth,
          height: canvasHeight,
          scale: canvasScale,
          canvasScale,
        }
      : {
          ...(slot
            ? // Split or layout-lane screen slot — same fit the export applies inside
              // the resolver's slot rect.
              fitScreenInSlot({
                slot,
                canvasWidth: width,
                sourceWidth,
                sourceHeight,
                canvasScale,
                positionY,
              })
            : fitScreenDefault({
                canvas: { width, height, padding },
                sourceWidth,
                sourceHeight,
                canvasScale,
                canvasCssWidth: canvasRect.width,
                positionY,
              })),
          canvasScale,
        }
    setVideoBounds((previous) => {
      if (
        previous &&
        previous.left === nextBounds.left &&
        previous.top === nextBounds.top &&
        previous.width === nextBounds.width &&
        previous.height === nextBounds.height &&
        previous.scale === nextBounds.scale &&
        previous.canvasScale === nextBounds.canvasScale
      ) {
        return previous
      }
      return nextBounds
    })
  }, [
    timeline?.canvas.width,
    timeline?.canvas.height,
    timeline?.canvas.padding,
    timeline?.canvas.aspectRatio,
    timeline?.canvas.videoPositionY,
    resolveFramingEngaged,
  ])

  // When the playhead crosses a camera split boundary or a layout-lane window
  // moves the screen slot, videoBounds must be recomputed outside the render
  // path. The slot comes from the same resolver the render plan uses; it is
  // null whenever the resolved screen equals the default content rect.
  useEffect(() => {
    const computeScreenSlot = (timeMs: number): ScreenSlotRect | null => {
      const canvas = timeline?.canvas
      if (!canvas) return null
      const clip = cameraClips.find(
        (c) =>
          c.transform.visible !== false && timeMs >= c.startMs && timeMs < c.startMs + c.durationMs,
      )
      if (!clip) return null
      const frameCanvas = {
        width: canvas.width,
        height: canvas.height,
        padding: canvas.padding,
        aspectRatio: canvas.aspectRatio,
      }
      const resolved = resolveCameraFrame({
        frame: getCameraFrame(clip, frameCanvas),
        canvas: frameCanvas,
        segments: timeline.cameraLayouts,
        timeMs,
      })
      return sameScreenSlot(resolved.screen, contentRect(frameCanvas)) ? null : resolved.screen
    }
    const refreshIfChanged = () => {
      const next = computeScreenSlot(getPlayheadSnapshot())
      if (!sameScreenSlot(next, screenSlotRef.current)) {
        screenSlotRef.current = next
        updateVideoBounds()
      }
    }
    refreshIfChanged()
    // Smart fill turns on/off at camera-lane hidden windows; recompute bounds
    // when the resolved framing mode flips.
    const refreshFramingIfChanged = () => {
      const next = resolveFramingEngaged(getPlayheadSnapshot())
      if (next !== screenFramingWouldRef.current) {
        screenFramingWouldRef.current = next
        updateVideoBounds()
      }
    }
    refreshFramingIfChanged()
    const unsubscribeSlot = subscribeToPlayhead(refreshIfChanged)
    const unsubscribeFraming = subscribeToPlayhead(refreshFramingIfChanged)
    return () => {
      unsubscribeSlot()
      unsubscribeFraming()
    }
  }, [
    cameraClips,
    timeline?.canvas,
    timeline?.cameraLayouts,
    updateVideoBounds,
    resolveFramingEngaged,
  ])

  // Hold `\` to peek at the full uncropped recording (same as the toolbar Peek
  // button). Re-runs updateVideoBounds so the surface returns to the fitted box.
  useEffect(() => {
    peekFullRecordingRef.current = peekFullRecording
    updateVideoBounds()
  }, [peekFullRecording, updateVideoBounds])

  useEffect(() => {
    const isEditableTarget = (target: EventTarget | null): boolean => {
      if (!(target instanceof HTMLElement)) return false
      const tag = target.tagName
      return target.isContentEditable || tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT"
    }
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "\\" || event.repeat || event.ctrlKey || event.metaKey || event.altKey) {
        return
      }
      if (isEditableTarget(event.target)) return
      event.preventDefault()
      setPeekFullRecording(true)
    }
    const handleKeyUp = (event: KeyboardEvent) => {
      if (event.key !== "\\") return
      setPeekFullRecording(false)
    }
    const handleBlur = () => setPeekFullRecording(false)
    window.addEventListener("keydown", handleKeyDown)
    window.addEventListener("keyup", handleKeyUp)
    window.addEventListener("blur", handleBlur)
    return () => {
      window.removeEventListener("keydown", handleKeyDown)
      window.removeEventListener("keyup", handleKeyUp)
      window.removeEventListener("blur", handleBlur)
    }
  }, [])

  const canvasStyle = useMemo<React.CSSProperties>(() => {
    if (!timeline) return {}
    const width = Math.max(1, timeline.canvas.width)
    const height = Math.max(1, timeline.canvas.height)
    return {
      width: `min(100cqw, calc(100cqh * ${width / height}))`,
      aspectRatio: `${width} / ${height}`,
    }
  }, [timeline])

  const preRenderedBackground = usePreRenderedBackground(timeline?.canvas, view.previewQuality)

  const backgroundLayerStyle = useMemo(() => {
    if (!timeline) return { filter: undefined, transform: undefined, overlayOpacity: undefined }
    if (preRenderedBackground.isPreRendered) {
      return {
        filter: preRenderedBackground.filter,
        transform: preRenderedBackground.transform,
        overlayOpacity: preRenderedBackground.overlayOpacity,
      }
    }
    return computeBackgroundImageLayerStyle(
      timeline.canvas.backgroundBlur,
      timeline.canvas.backgroundDim,
    )
  }, [timeline, preRenderedBackground])

  const screenStyle = useMemo<React.CSSProperties>(() => {
    if (!timeline || !videoBounds) {
      return { position: "absolute", inset: 0, overflow: "hidden" }
    }

    const shadow =
      view.previewQuality === "power"
        ? undefined
        : canvasShadowStyle(timeline.canvas, videoBounds.scale)

    return {
      position: "absolute",
      left: videoBounds.left,
      top: videoBounds.top,
      width: videoBounds.width,
      height: videoBounds.height,
      borderRadius: timeline.canvas.borderRadius * videoBounds.scale,
      boxShadow: shadow,
      overflow: "hidden",
    }
  }, [videoBounds, timeline, view.previewQuality])

  const {
    isSeeking: isVideoSeeking,
    activeSlot: activeScreenSlot,
    screenSlots,
    videoProps: playbackVideoProps,
  } = usePlaybackClock({
    timeline,
    previewQuality: view.previewQuality,
    mediaUrl,
    onSeek: seek,
    onPause: pause,
  })

  // The active/standby pair swaps at cuts. `videoRef` remains the one ref the
  // rest of the view (masks, zoom overlays, bounds) reads, so it always points
  // at the slot that is actually on screen.
  const [activeScreenVideo, setActiveScreenVideo] = useState<HTMLVideoElement | null>(null)
  useEffect(() => {
    const active = screenSlots[activeScreenSlot].current
    videoRef.current = active
    setActiveScreenVideo(active)
    screenSlots.forEach((slot, index) => {
      const element = slot.current
      if (element) element.muted = isPreviewMuted || index !== activeScreenSlot
    })
    updateVideoBounds()
  }, [activeScreenSlot, isPreviewMuted, mediaUrl, screenSlots, updateVideoBounds])

  useEffect(() => {
    setVideoBounds(null)
  }, [mediaUrl])

  useLayoutEffect(() => {
    const canvas = canvasRef.current
    if (!canvas || !mediaUrl) return
    const observer = new ResizeObserver(updateVideoBounds)
    observer.observe(canvas)
    updateVideoBounds()
    return () => observer.disconnect()
  }, [mediaUrl, updateVideoBounds])

  const frameMs = Math.max(1, Math.round(1000 / Math.max(1, timeline?.canvas.fps ?? 30)))

  // Two media slots share the screen source. The active one is visible; the
  // standby is pre-seeked to the next Smart Cut segment and takes over at the
  // cut without a seek. Events from the standby are ignored.
  const screenVideoSlots =
    mediaUrl && !mediaError ? (
      <div ref={screenSurfaceRef} className="relative size-full" style={{ transformOrigin: "0 0" }}>
        {/* Smart fill clips the crop to its destination rect and maps the source
            through the framing pose; PlaybackOverlays writes both styles per
            frame. In legacy fit mode these wrappers stay identity. */}
        <div
          ref={screenClipRef}
          className="absolute overflow-hidden"
          style={{ left: 0, top: 0, width: "100%", height: "100%" }}
        >
          <div
            ref={screenFramingRef}
            className="absolute inset-0"
            style={{ transformOrigin: "0 0" }}
          >
            {([0, 1] as const).map((slot) => (
              <video
                key={`${mediaUrl}-${slot}`}
                ref={screenSlots[slot]}
                // Same asset-protocol origin fix as the camera slots: keeps the
                // frames origin-clean for canvas/WebGL samplers (mask shader). Set
                // before `src` so the resource fetch runs in CORS mode.
                crossOrigin="anonymous"
                src={mediaUrl}
                {...playbackVideoProps}
                className="absolute inset-0 size-full object-contain cursor-pointer"
                // Zoom transform is applied imperatively by PlaybackOverlays so
                // playback frames bypass React. The standby is always muted.
                muted={isPreviewMuted || activeScreenSlot !== slot}
                playsInline
                style={{ visibility: activeScreenSlot === slot ? "visible" : "hidden" }}
                onError={() => {
                  if (activeScreenSlot !== slot) return
                  setVideoBounds(null)
                  if (isUsingProxy && originalPath) {
                    setUseOriginalMedia(true)
                    setMediaError(false)
                    return
                  }
                  if (!isUsingProxy && proxyPath && !rescueWithProxy) {
                    // Original failed to decode — fall back to the proxy.
                    setRescueWithProxy(true)
                    setMediaError(false)
                    return
                  }
                  setMediaError(true)
                }}
                onLoadedMetadata={(event) => {
                  event.currentTarget.muted = isPreviewMuted || activeScreenSlot !== slot
                  if (activeScreenSlot === slot) updateVideoBounds()
                }}
                onLoadedData={(event) => {
                  event.currentTarget.muted = isPreviewMuted || activeScreenSlot !== slot
                  if (activeScreenSlot !== slot) return
                  setMediaError(false)
                  updateVideoBounds()
                }}
              />
            ))}
          </div>
        </div>
      </div>
    ) : null

  function stepFrame(direction: -1 | 1) {
    seek(Math.max(0, Math.min(view.durationMs, getPlayheadSnapshot() + direction * frameMs)))
  }

  const zoomToFit = useCallback(() => {
    setZoom(0)
    setScroll(0)
  }, [setZoom, setScroll])

  const editPoints = useMemo(
    () => (timeline ? getTimelineEditPoints(timeline, view.durationMs) : [0, view.durationMs]),
    [timeline, view.durationMs],
  )

  const jumpToPreviousCut = useCallback(() => {
    const targetMs = findPreviousCut(editPoints, getPlayheadSnapshot())
    seek(targetMs)
  }, [editPoints, seek])

  const jumpToNextCut = useCallback(() => {
    const targetMs = findNextCut(editPoints, getPlayheadSnapshot())
    seek(targetMs)
  }, [editPoints, seek])

  const handleSplitAllAtTime = useCallback(
    (timeMs: number) => {
      const command = createSplitAllClipsCommand(timeMs)
      const success = execute(command)
      if (success) {
        toast({
          title: "Timeline split",
          description: `Split clips across unlocked tracks at ${formatTimelineTime(timeMs)}`,
        })
      } else {
        toast({
          title: "Cannot split here",
          description: "No clips or zoom segments intersect this position to split.",
        })
      }
    },
    [execute, toast],
  )

  const splitSelected = useCallback(() => {
    const selection = view.selection
    const playheadMs = Math.round(getPlayheadSnapshot())

    // 1. If a zoom segment is selected:
    if (selection?.kind === "zoom" && timeline) {
      const segment = getManualZoomSegments(timeline).find((s) => s.id === selection.segmentId)
      if (segment) {
        if (segment.locked) {
          toast({
            title: "Cannot split zoom segment",
            description: "Selected zoom segment is locked.",
            variant: "error",
          })
          return
        }
        if (
          playheadMs <= segment.startMs + 1 ||
          playheadMs >= segment.startMs + segment.durationMs - 1
        ) {
          toast({
            title: "Cannot split here",
            description: `Playhead at ${formatTimelineTime(playheadMs)} is outside the active range of the selected zoom segment (${formatTimelineTime(segment.startMs)} – ${formatTimelineTime(segment.startMs + segment.durationMs)}).`,
          })
          return
        }
        const ok = execute(createSplitZoomSegmentCommand(segment.id, playheadMs))
        if (ok) {
          toast({
            title: "Zoom segment split",
            description: `Split zoom segment at ${formatTimelineTime(playheadMs)}`,
          })
        }
        return
      }
    }

    // 2. If one or more clips are selected:
    if (selection?.kind === "clip" && timeline) {
      const clipIds =
        selection.clipIds && selection.clipIds.length > 0
          ? selection.clipIds
          : selection.primaryClipId
            ? [selection.primaryClipId]
            : []

      const foundClips: Array<{ clip: TimelineClip; track: TimelineTrack }> = []
      for (const track of timeline.tracks) {
        for (const clip of track.clips) {
          if (clipIds.includes(clip.id)) {
            foundClips.push({ clip, track })
          }
        }
      }

      if (foundClips.length > 0) {
        const unlockedClips = foundClips.filter(
          ({ clip, track }) =>
            !track.locked && !("locked" in clip && Boolean((clip as { locked?: boolean }).locked)),
        )
        if (unlockedClips.length === 0) {
          toast({
            title: "Cannot split clip",
            description: "Selected clip or track is locked.",
            variant: "error",
          })
          return
        }

        const intersectingClips = unlockedClips.filter(({ clip }) => {
          const clipEndMs = clip.startMs + clip.durationMs
          return playheadMs > clip.startMs + 1 && playheadMs < clipEndMs - 1
        })

        if (intersectingClips.length === 0) {
          // Check if any unlocked clip across tracks intersects the playhead as a fallback
          const clipsUnderPlayhead: Array<{ clip: TimelineClip; track: TimelineTrack }> = []
          for (const track of timeline.tracks) {
            if (track.locked) continue
            for (const clip of track.clips) {
              if ("locked" in clip && Boolean((clip as { locked?: boolean }).locked)) continue
              const clipEndMs = clip.startMs + clip.durationMs
              if (playheadMs > clip.startMs + 1 && playheadMs < clipEndMs - 1) {
                clipsUnderPlayhead.push({ clip, track })
              }
            }
          }

          if (clipsUnderPlayhead.length > 0) {
            let anySplit = false
            const newRightClipIds: string[] = []
            for (const { clip } of clipsUnderPlayhead) {
              const rightClipId = `${clip.id}:split:${playheadMs}:right`
              if (clip.kind === "cursor-effect") {
                const ok = execute(
                  createSplitCursorRangeCommand(clip.id, playheadMs, { rightRangeId: rightClipId }),
                )
                if (ok) {
                  anySplit = true
                  newRightClipIds.push(rightClipId)
                }
              } else {
                const ok = execute(createSplitClipCommand(clip.id, playheadMs, { rightClipId }))
                if (ok) {
                  anySplit = true
                  newRightClipIds.push(rightClipId)
                }
              }
            }
            if (anySplit) {
              if (newRightClipIds.length > 0) {
                setSelection({
                  kind: "clip",
                  primaryClipId: newRightClipIds[0],
                  clipIds: newRightClipIds,
                })
              }
              toast({
                title: "Clip split",
                description: `Split ${clipsUnderPlayhead.length} clip${clipsUnderPlayhead.length > 1 ? "s" : ""} at ${formatTimelineTime(playheadMs)}`,
              })
              return
            }
          }

          const first = unlockedClips[0].clip
          const clipEndMs = first.startMs + first.durationMs
          if (playheadMs < first.startMs || playheadMs > clipEndMs) {
            toast({
              title: "Cannot split selected clip",
              description: `Playhead is at ${formatTimelineTime(playheadMs)}, outside selected clip (${formatTimelineTime(first.startMs)} – ${formatTimelineTime(clipEndMs)}). Move the playhead over the clip to split.`,
            })
          } else {
            toast({
              title: "Cannot split at clip boundary",
              description:
                "Playhead is at the edge of the clip. Move the playhead inside the clip to split.",
            })
          }
          return
        }

        let anySplit = false
        const newRightClipIds: string[] = []
        for (const { clip } of intersectingClips) {
          const rightClipId = `${clip.id}:split:${playheadMs}:right`
          if (clip.kind === "cursor-effect") {
            const ok = execute(
              createSplitCursorRangeCommand(clip.id, playheadMs, { rightRangeId: rightClipId }),
            )
            if (ok) {
              anySplit = true
              newRightClipIds.push(rightClipId)
            }
          } else {
            const ok = execute(createSplitClipCommand(clip.id, playheadMs, { rightClipId }))
            if (ok) {
              anySplit = true
              newRightClipIds.push(rightClipId)
            }
          }
        }
        if (anySplit) {
          if (newRightClipIds.length > 0) {
            setSelection({
              kind: "clip",
              primaryClipId: newRightClipIds[0],
              clipIds: newRightClipIds,
            })
          }
          toast({
            title: "Clip split",
            description: `Split ${intersectingClips.length} selected clip${intersectingClips.length > 1 ? "s" : ""} at ${formatTimelineTime(playheadMs)}`,
          })
        }
        return
      }
    }

    // 3. Fallback: ONLY when no clip or zoom segment is selected, split all clips at playhead
    handleSplitAllAtTime(playheadMs)
  }, [view.selection, timeline, execute, toast, handleSplitAllAtTime, setSelection])

  const deleteSelected = useCallback(
    (ripple: boolean) => {
      const selection = view.selection
      if (!selection) return
      if (selection.kind === "range") {
        execute(
          ripple
            ? createRippleDeleteRangeCommand(selection.startMs, selection.endMs)
            : createDeleteRangeCommand(selection.startMs, selection.endMs),
        )
        setSelection(null)
        return
      }
      if (selection.kind === "marker") {
        execute(createDeleteMarkerCommand(selection.markerId))
        setSelection(null)
        return
      }
      if (selection.kind === "zoom") {
        if (ripple && timeline) {
          const segment = getManualZoomSegments(timeline).find((s) => s.id === selection.segmentId)
          if (segment) {
            execute(createRippleDeleteClipCommand(segment.id))
            setSelection(null)
            return
          }
        }
        execute(createDeleteZoomSegmentCommand(selection.segmentId))
        setSelection(null)
        return
      }
      if (selection.kind === "camera-layout") {
        execute(createDeleteCameraLayoutCommand(selection.segmentId))
        setSelection(null)
        return
      }
      if (selection.kind !== "clip") return
      if (selection.clipIds.length > 1) {
        execute(
          ripple
            ? createRippleDeleteClipsCommand(selection.clipIds)
            : createDeleteClipsCommand(selection.clipIds),
        )
        setSelection(null)
        return
      }
      if (
        !selectedClip ||
        selectedClip.track.locked ||
        (selectedClip.clip.kind === "cursor-effect" && selectedClip.clip.locked)
      )
        return
      if (selectedClip.clip.kind === "cursor-effect" && !ripple) {
        execute(createDeleteCursorRangeCommand(selectedClip.clip.id))
        setSelection(null)
        return
      }
      execute(
        ripple
          ? createRippleDeleteClipCommand(selectedClip.clip.id)
          : createDeleteClipCommand(selectedClip.clip.id),
      )
      setSelection(null)
    },
    [view.selection, selectedClip, timeline, execute, setSelection],
  )

  const handleRippleDeleteRange = useCallback(
    (startMs: number, endMs: number) => {
      const command = createRippleDeleteRangeCommand(startMs, endMs)
      execute(command)
      toast({
        title: "Gap Closed",
        description: `Ripple deleted ${((endMs - startMs) / 1000).toFixed(2)}s gap`,
      })
    },
    [execute, toast],
  )

  const nudgeSelected = useCallback(
    (deltaMs: number) => {
      if (
        !selectedClip ||
        selectedClip.track.locked ||
        (selectedClip.clip.kind === "cursor-effect" && selectedClip.clip.locked)
      )
        return
      const selection = view.selection
      if (selection?.kind === "clip" && selection.clipIds.length > 1) {
        execute(
          createMoveClipsCommand(selection.clipIds, Math.round(deltaMs), {
            coalesceKey: `keyboard-move:${selection.clipIds.slice().sort().join(",")}`,
          }),
        )
        return
      }
      const nextStartMs = Math.max(0, Math.round(selectedClip.clip.startMs + deltaMs))
      execute(
        createMoveClipCommand(selectedClip.clip.id, nextStartMs, undefined, {
          coalesceKey: `keyboard-move:${selectedClip.clip.id}`,
        }),
      )
    },
    [selectedClip, view.selection, execute],
  )

  const trimSelected = useCallback(
    (edge: "start" | "end", deltaMs: number) => {
      if (
        !selectedClip ||
        selectedClip.track.locked ||
        (selectedClip.clip.kind === "cursor-effect" && selectedClip.clip.locked)
      )
        return
      const { clip } = selectedClip
      const clipEndMs = clip.startMs + clip.durationMs
      if (clip.kind === "cursor-effect") {
        const nextStartMs =
          edge === "start"
            ? Math.max(0, Math.min(clipEndMs - 1, clip.startMs + deltaMs))
            : clip.startMs
        const nextEndMs =
          edge === "end" ? Math.max(clip.startMs + 1, clipEndMs + deltaMs) : clipEndMs
        execute(createResizeCursorRangeCommand(clip.id, { startMs: nextStartMs, endMs: nextEndMs }))
        return
      }
      if (edge === "start") {
        const nextStartMs = Math.max(0, Math.min(clipEndMs - 1, clip.startMs + deltaMs))
        const sourceInMs = Math.max(
          0,
          clip.sourceInMs + Math.round((nextStartMs - clip.startMs) * clip.speed),
        )
        if (sourceInMs >= clip.sourceOutMs) return
        execute(
          createTrimClipCommand(clip.id, sourceInMs, clip.sourceOutMs, { startMs: nextStartMs }),
        )
        return
      }
      const nextEndMs = Math.max(clip.startMs + 1, clipEndMs + deltaMs)
      const sourceDurationMs = Math.max(metadata?.durationMs ?? 0, clip.sourceOutMs)
      const sourceOutMs = Math.min(
        sourceDurationMs,
        clip.sourceInMs + Math.round((nextEndMs - clip.startMs) * clip.speed),
      )
      if (sourceOutMs <= clip.sourceInMs) return
      execute(createTrimClipCommand(clip.id, clip.sourceInMs, sourceOutMs))
    },
    [selectedClip, metadata?.durationMs, execute],
  )

  const duplicateSelected = useCallback(() => {
    const selection = view.selection
    if (selection?.kind === "clip" && selection.clipIds.length > 1) {
      execute(createDuplicateClipsCommand(selection.clipIds))
      return
    }
    if (
      !selectedClip ||
      selectedClip.track.locked ||
      (selectedClip.clip.kind === "cursor-effect" && selectedClip.clip.locked)
    )
      return
    execute(createDuplicateClipCommand(selectedClip.clip.id))
  }, [view.selection, selectedClip, execute])

  function duplicateClip(clip: TimelineClip) {
    const selection = view.selection
    if (
      selection?.kind === "clip" &&
      selection.clipIds.length > 1 &&
      selection.clipIds.includes(clip.id)
    ) {
      execute(createDuplicateClipsCommand(selection.clipIds))
      return
    }
    execute(createDuplicateClipCommand(clip.id))
  }

  function splitClip(clip: TimelineClip, splitTimeMs?: number) {
    const timeMs = Math.round(splitTimeMs ?? getPlayheadSnapshot())
    if (splitTimeMs !== undefined) {
      seek(timeMs)
    }
    const rightClipId = `${clip.id}:split:${timeMs}:right`
    if (clip.kind === "cursor-effect") {
      const ok = execute(
        createSplitCursorRangeCommand(clip.id, timeMs, { rightRangeId: rightClipId }),
      )
      if (ok) {
        setSelection({
          kind: "clip",
          primaryClipId: rightClipId,
          clipIds: [rightClipId],
        })
        toast({
          title: "Clip split",
          description: `Split cursor range at ${formatTimelineTime(timeMs)}`,
        })
      }
      return
    }
    const ok = execute(createSplitClipCommand(clip.id, timeMs, { rightClipId }))
    if (ok) {
      setSelection({
        kind: "clip",
        primaryClipId: rightClipId,
        clipIds: [rightClipId],
      })
      toast({
        title: "Clip split",
        description: `Split clip at ${formatTimelineTime(timeMs)}`,
      })
    } else {
      toast({
        title: "Cannot split clip",
        description: "Split position must be inside the clip source boundaries.",
        variant: "error",
      })
    }
  }

  function splitAllAtPlayhead() {
    handleSplitAllAtTime(getPlayheadSnapshot())
  }

  function setClipSpeed(clip: TimelineClip, speed: number) {
    // Retime the whole selection when the clicked clip is part of it; the
    // command itself expands span-aligned recorded siblings and group members.
    const selection = view.selection
    const clipIds =
      selection?.kind === "clip" && selection.clipIds.includes(clip.id)
        ? selection.clipIds
        : [clip.id]
    execute(createSetClipSpeedCommand(clipIds, speed))
  }

  function deleteClip(clip: TimelineClip, ripple = false) {
    const selection = view.selection
    if (
      selection?.kind === "clip" &&
      selection.clipIds.length > 1 &&
      selection.clipIds.includes(clip.id)
    ) {
      execute(
        ripple
          ? createRippleDeleteClipsCommand(selection.clipIds)
          : createDeleteClipsCommand(selection.clipIds),
      )
      setSelection(null)
      return
    }
    execute(ripple ? createRippleDeleteClipCommand(clip.id) : createDeleteClipCommand(clip.id))
    if (selection?.kind === "clip" && selection.primaryClipId === clip.id) {
      setSelection(null)
    }
  }

  function onCursorRangeAction(action: CursorRangeAction) {
    const range = findClip(timeline!, action.rangeId)?.clip
    if (!range || range.kind !== "cursor-effect") return
    if (range.locked && action.kind !== "toggle-lock") return

    if (action.kind === "toggle-enabled") {
      execute(createUpdateCursorRangeCommand(range.id, { enabled: !range.enabled }))
      return
    }

    if (action.kind === "toggle-lock") {
      execute(createUpdateCursorRangeCommand(range.id, { locked: !range.locked }))
      return
    }

    if (action.kind === "set-smoothing") {
      const smoothing: CursorSmoothing = action.smoothing ?? "smooth"
      execute(createUpdateCursorRangeCommand(range.id, { smoothing }))
    }
  }

  /** Nearest click edge to a timeline ms, in *timeline* ms (clicks are mapped
   *  through the screen-clip speed ratio elsewhere via cursorClickTimesMs). */
  function findNearestClickTimeMs(timeMs: number): number | null {
    if (!cursorTelemetry || cursorClickTimesMs.length === 0) return null
    let nearest = cursorClickTimesMs[0]
    let nearestDistance = Math.abs(nearest - timeMs)
    for (const clickMs of cursorClickTimesMs) {
      const distance = Math.abs(clickMs - timeMs)
      if (distance < nearestDistance) {
        nearest = clickMs
        nearestDistance = distance
      }
    }
    return nearest
  }

  function regenerateZoomFromClick(segment: ManualZoomSegment) {
    if (!cursorTelemetry || !timeline) return
    const clickTimeMs = findNearestClickTimeMs(segment.startMs + Math.floor(segment.durationMs / 2))
    if (clickTimeMs === null) return
    // Telemetry lookup is indexed by source time — map the timeline click back.
    const clickSourceTimeMs = timelineToCursorSourceTime(timeline, clickTimeMs)
    if (clickSourceTimeMs === null) return
    const lookup = findCursorEventAtTime(cursorTelemetry, clickSourceTimeMs)
    if (!lookup) return
    const point = sourcePointToZoomSpace(cursorTelemetry, timeline.canvas, {
      x: lookup.event.sourceX,
      y: lookup.event.sourceY,
    })
    const targetScale = timeline.smartZoomSettings?.targetScale ?? 1.5
    const target = zoomTargetForCursorPoint(point, timeline.canvas, targetScale)
    execute(
      createUpdateZoomSegmentCommand(segment.id, {
        target,
        mode: "manual",
        source: "manual",
      }),
    )
  }

  function onZoomSegmentAction(action: ZoomSegmentAction) {
    if (!timeline) return
    const segment = getManualZoomSegments(timeline).find((s) => s.id === action.segmentId)
    if (!segment) return

    switch (action.kind) {
      case "toggle-enabled":
        if (segment.locked) return
        execute(createUpdateZoomSegmentCommand(segment.id, { enabled: !segment.enabled }))
        return
      case "toggle-lock":
        execute(createUpdateZoomSegmentCommand(segment.id, { locked: !segment.locked }))
        return
      case "split":
        if (segment.locked) return
        execute(
          createSplitZoomSegmentCommand(
            segment.id,
            segment.startMs + Math.floor(segment.durationMs / 2),
          ),
        )
        return
      case "delete":
        if (segment.locked) return
        execute(createDeleteZoomSegmentCommand(segment.id))
        if (view.selection?.kind === "zoom" && view.selection.segmentId === segment.id) {
          setSelection(null)
        }
        return
      case "ripple-delete":
        if (segment.locked) return
        execute(createRippleDeleteClipCommand(segment.id))
        if (view.selection?.kind === "zoom" && view.selection.segmentId === segment.id) {
          setSelection(null)
        }
        return
      case "regenerate-from-click":
        if (segment.locked) return
        regenerateZoomFromClick(segment)
        return
    }
  }

  function selectClip(clip: TimelineClip, track: TimelineTrack, event: React.MouseEvent) {
    if (tool === "split") {
      // Split clicks are handled directly at the pointer position by TimelineLanes
      return
    }
    if (!timeline) return
    // Alt-click isolates a single clip even inside a group; plain clicks and
    // modifier gestures always complete groups unless Alt bypasses them.
    const expandGroups = !event.altKey
    const memberIds = expandGroups ? expandClipIdsThroughGroups(timeline, [clip.id]) : [clip.id]

    if (event.shiftKey && view.selection?.kind === "clip") {
      const next = extendClipSelection(timeline, view.selection, clip.id, { expandGroups })
      if (next) setSelection(next)
      return
    }
    if (event.ctrlKey || event.metaKey) {
      const current =
        view.selection?.kind === "clip"
          ? view.selection
          : { kind: "clip" as const, primaryClipId: clip.id, clipIds: [], trackId: track.id }
      const next = toggleClipSelection(current, clip.id, track.id, memberIds)
      setSelection(next.clipIds.length === 0 ? null : next)
      return
    }
    setSelection({ kind: "clip", primaryClipId: clip.id, clipIds: memberIds, trackId: track.id })
  }

  function selectMultipleClips(
    clipIds: string[],
    primaryClipId: string,
    trackId: string,
    options?: { additive?: boolean; expandGroups?: boolean },
  ) {
    if (!timeline) return
    const expanded =
      options?.expandGroups === false ? clipIds : expandClipIdsThroughGroups(timeline, clipIds)
    if (options?.additive && view.selection?.kind === "clip") {
      const merged = mergeClipIds(view.selection.clipIds, expanded)
      const nextPrimary = view.selection.clipIds.includes(view.selection.primaryClipId)
        ? view.selection.primaryClipId
        : primaryClipId
      setSelection({ kind: "clip", primaryClipId: nextPrimary, clipIds: merged, trackId })
      return
    }
    if (expanded.length === 0) return
    setSelection({ kind: "clip", primaryClipId, clipIds: expanded, trackId })
  }

  function selectTrackClips(track: TimelineTrack) {
    if (!timeline) return
    const clipIds = [...track.clips].sort((a, b) => a.startMs - b.startMs).map((clip) => clip.id)
    if (clipIds.length === 0) return
    setSelection({
      kind: "clip",
      primaryClipId: clipIds[0],
      clipIds: expandClipIdsThroughGroups(timeline, clipIds),
      trackId: track.id,
    })
  }

  const selectAllClips = useCallback(() => {
    if (!timeline) return
    const clipIds = selectAllClipIds(timeline)
    if (clipIds.length === 0) return
    setSelection({ kind: "clip", primaryClipId: clipIds[0], clipIds })
  }, [timeline, setSelection])

  // Tab cycling skips the whole current selection so grouped units advance as
  // one stop instead of stepping through every member.
  const cycleClipSelection = useCallback(
    (direction: 1 | -1) => {
      if (!timeline) return
      const ordered = clipsInTimelineOrder(timeline)
      if (ordered.length === 0) return
      const selection = view.selection?.kind === "clip" ? view.selection : null
      const selectedIds = new Set(selection?.clipIds ?? [])
      const primaryIndex = selection
        ? ordered.findIndex(({ clip }) => clip.id === selection.primaryClipId)
        : -1
      let entry = ordered[0]
      if (primaryIndex >= 0) {
        const count = ordered.length
        for (let step = 1; step <= count; step++) {
          const candidate = ordered[(((primaryIndex + direction * step) % count) + count) % count]
          if (!selectedIds.has(candidate.clip.id)) {
            entry = candidate
            break
          }
        }
      }
      setSelection({
        kind: "clip",
        primaryClipId: entry.clip.id,
        clipIds: expandClipIdsThroughGroups(timeline, [entry.clip.id]),
        trackId: entry.track.id,
      })
    },
    [timeline, view.selection, setSelection],
  )

  const groupSelectedClips = useCallback(() => {
    if (!timeline) return
    const selection = view.selection?.kind === "clip" ? view.selection : null
    if (!selection || selection.clipIds.length < 2) {
      toast({
        title: "Nothing to group",
        description: "Select at least two clips to create a group.",
      })
      return
    }
    if (execute(createGroupClipsCommand(selection.clipIds))) {
      toast({
        title: "Clips grouped",
        description: `${selection.clipIds.length} clips now move and edit as one.`,
      })
    } else {
      toast({
        title: "Cannot group clips",
        description: useTimelineStore.getState().error ?? "Some clips or tracks are locked.",
        variant: "error",
      })
    }
  }, [timeline, view.selection, execute, toast])

  const ungroupSelectedClips = useCallback(() => {
    if (!timeline) return
    const selection = view.selection?.kind === "clip" ? view.selection : null
    if (!selection) return
    // Only the selected clips leave their groups; a partially-selected member
    // can detach while its siblings stay grouped.
    const clipIds = selection.clipIds.filter((clipId) => {
      const found = findClip(timeline, clipId)
      return found ? getClipGroupId(found.clip) !== undefined : false
    })
    if (clipIds.length === 0) {
      toast({ title: "Nothing to ungroup", description: "The selected clips are not grouped." })
      return
    }
    execute(createUngroupClipsCommand(clipIds))
  }, [timeline, view.selection, execute, toast])

  function selectRange(startMs: number, endMs: number) {
    if (endMs <= startMs) return
    setSelection({ kind: "range", startMs: Math.round(startMs), endMs: Math.round(endMs) })
  }

  function selectMarker(marker: TimelineMarker) {
    setSelection({ kind: "marker", markerId: marker.id })
    seek(marker.timeMs)
  }

  function deleteMarker(markerId: string) {
    execute(createDeleteMarkerCommand(markerId))
    if (view.selection?.kind === "marker" && view.selection.markerId === markerId) {
      setSelection(null)
    }
  }

  /** Add one project asset (already resolved) to the timeline at `timeMs`. */
  function addAssetRecordAtTime(asset: ProjectAsset, timeMs: number) {
    if (!timeline) return

    if (asset.kind === "audio") {
      const durationMs = assetDurationMs(asset, 30_000)
      const audioTrack = timeline.tracks.find(
        (track) => track.kind === "audio" && track.name.toLowerCase().includes("music"),
      )
      execute(
        createAddExternalAudioClipCommand(asset.id, Math.round(timeMs), durationMs, {
          sourceInMs: 0,
          sourceOutMs: durationMs,
          role: asset.role === "music" ? "music" : "other",
          trackId: audioTrack?.id,
          trackName: audioTrack?.name ?? "Audio Track",
        }),
      )
      return
    }

    if (asset.kind === "image") {
      const clip = createImageClipForAsset(asset, timeMs, timeline.canvas)
      const graphicsTrack = timeline.tracks.find((track) => track.kind === "graphics")
      if (execute(createAddImageClipCommand(clip, graphicsTrack?.id))) {
        setSelection({ kind: "clip", clipIds: [clip.id], primaryClipId: clip.id })
      }
      return
    }

    if (asset.kind === "video") {
      // B-roll (#13): dropped video assets become a media-track layer whose
      // embedded audio mixes automatically.
      const clip = createVideoClipForAsset(asset, timeMs, timeline.canvas)
      const mediaTrack = timeline.tracks.find((track) => track.kind === "media")
      if (execute(createAddVideoClipCommand(clip, mediaTrack?.id))) {
        setSelection({ kind: "clip", clipIds: [clip.id], primaryClipId: clip.id })
      }
    }
  }

  function addAssetAtTime(assetId: string, timeMs: number) {
    if (!timeline || !project) return
    const asset = project.assets.find((candidate) => candidate.id === assetId)
    if (!asset || asset.status === "missing") return
    addAssetRecordAtTime(asset, timeMs)
  }

  /**
   * Files dropped from the OS land here: import them into the project bin, then
   * add each one at the drop time. Import is copy-by-default, matching the
   * Import media dialog.
   */
  async function importPathsAtTime(paths: string[], timeMs: number) {
    if (!recording || !timeline || paths.length === 0) return
    if (!isTauri()) return
    try {
      const result = await importAssets({
        recordingId: recording.id,
        paths,
        strategy: "copy",
      })
      syncProject(result.project)
      await refreshAssetPaths()
      for (const record of result.imported) {
        addAssetRecordAtTime(record.asset, Math.round(timeMs))
      }
      if (result.imported.length > 0) {
        toast({
          title: `${result.imported.length} asset${result.imported.length === 1 ? "" : "s"} added`,
          description: "Imported and placed at the drop point.",
        })
      }
      if (result.skipped.length > 0) {
        toast({
          title: "Some files were skipped",
          description: result.skipped.map((item) => `${item.sourceName}: ${item.reason}`).join(" "),
        })
      }
    } catch (error) {
      toast({
        title: "Import failed",
        description:
          error instanceof Error ? error.message : "The dropped files could not be imported.",
      })
    }
  }

  const addMarkerAtTime = useCallback(
    (timeMs: number) => {
      const roundedTimeMs = Math.max(0, Math.round(timeMs))
      execute(createAddMarkerCommand(roundedTimeMs, nextMarkerLabel(timeline?.markers ?? [])))
    },
    [execute, timeline],
  )

  // Marker drags preview locally on the ruler and land here as one commit.
  const moveMarker = useCallback(
    (marker: TimelineMarker, timeMs: number) => {
      execute(createUpdateMarkerCommand(marker.id, { timeMs }))
    },
    [execute],
  )

  const renameMarker = useCallback(
    (marker: TimelineMarker, label: string) => {
      execute(createUpdateMarkerCommand(marker.id, { label }))
    },
    [execute],
  )

  function cycleTrackHeight(track: TimelineTrack) {
    const currentHeight = view.trackHeights[track.id] ?? 56
    const nextHeight = currentHeight >= 88 ? 56 : currentHeight + 16
    setTrackHeight(track.id, nextHeight)
  }

  const addMarker = useCallback(() => {
    addMarkerAtTime(getPlayheadSnapshot())
  }, [addMarkerAtTime])

  function addMask(mode: MaskClip["mode"]) {
    if (!timeline) return
    const screenAssetId = timeline.tracks.find((track) => track.kind === "screen")?.clips[0]
      ?.assetId
    if (!screenAssetId) return
    const selectedRange = view.selection?.kind === "range" ? view.selection : null
    const startMs = Math.round(selectedRange?.startMs ?? getPlayheadSnapshot())
    const endMs = Math.round(selectedRange?.endMs ?? Math.min(view.durationMs, startMs + 2_000))
    if (endMs <= startMs) return
    execute(
      createAddMaskClipCommand(screenAssetId, startMs, endMs, mode, {
        x: timeline.canvas.width * 0.3,
        y: timeline.canvas.height * 0.3,
        width: timeline.canvas.width * 0.4,
        height: timeline.canvas.height * 0.25,
      }),
    )
  }

  function selectMask(mask: MaskClip) {
    const track = timeline?.tracks.find((candidate) => candidate.kind === "effects")
    if (!track) return
    setSelection({ kind: "clip", primaryClipId: mask.id, clipIds: [mask.id], trackId: track.id })
  }

  const handleAddZoom = useCallback(
    (
      timeOrOptions?:
        | number
        | {
            timeMs?: number
            endMs?: number
            preset?: ZoomPreset
            scale?: number
            mode?: ManualZoomSegment["mode"]
          },
      maybeOptions?: {
        preset?: ZoomPreset
        scale?: number
        endMs?: number
        mode?: ManualZoomSegment["mode"]
      },
    ) => {
      if (!timeline) return

      let timeMs: number | undefined
      let endMs: number | undefined
      let preset: ZoomPreset | undefined
      let scale: number | undefined
      let mode: ManualZoomSegment["mode"] | undefined

      if (typeof timeOrOptions === "number") {
        timeMs = timeOrOptions
        endMs = maybeOptions?.endMs
        preset = maybeOptions?.preset
        scale = maybeOptions?.scale
        mode = maybeOptions?.mode
      } else if (timeOrOptions) {
        timeMs = timeOrOptions.timeMs
        endMs = timeOrOptions.endMs
        preset = timeOrOptions.preset
        scale = timeOrOptions.scale
        mode = timeOrOptions.mode
      }

      const rangeSelection = view.selection?.kind === "range" ? view.selection : null
      const effectiveStartMs =
        timeMs !== undefined
          ? timeMs
          : rangeSelection
            ? rangeSelection.startMs
            : getPlayheadSnapshot()
      const effectiveEndMs =
        endMs !== undefined
          ? endMs
          : rangeSelection && timeMs === undefined
            ? rangeSelection.endMs
            : undefined

      const cursorPoint = getCursorPointAtTimelineTime(
        timeline,
        effectiveStartMs,
        cursorTelemetry,
        cursorEngine,
      )

      const segment = buildSmartZoomSegment(timeline, cursorPoint, {
        startMs: effectiveStartMs,
        endMs: effectiveEndMs,
        preset,
        scale,
        mode,
      })

      const success = execute(
        createAddZoomSegmentCommand(
          segment.startMs,
          segment.startMs + segment.durationMs,
          segment.target,
          {
            segmentId: segment.id,
            scale: segment.scale,
            easing: segment.easing,
            transitionInMs: segment.transitionInMs,
            transitionOutMs: segment.transitionOutMs,
            mode: segment.mode,
            source: segment.source,
            preset: segment.preset,
            label: segment.label,
          },
        ),
      )

      if (success) {
        setSelection({ kind: "zoom", segmentId: segment.id })
        const durationSec = (segment.durationMs / 1000).toFixed(1)
        toast({
          title: `Added ${segment.scale.toFixed(1)}× Zoom`,
          description: `${segment.label ?? "Zoom segment"} (${durationSec}s) at ${formatTimelineTime(segment.startMs)}`,
        })
      }
    },
    [timeline, view.selection, cursorTelemetry, cursorEngine, execute, toast, setSelection],
  )

  const handleTimelineKeyDown = useCallback(
    (event: React.KeyboardEvent<HTMLDivElement>) => {
      const target = event.target as HTMLElement | null
      if (target?.closest("input, textarea, select, button")) return
      const key = event.key.toLowerCase()
      const hasModifier = event.ctrlKey || event.metaKey

      if (event.code === "Space") {
        event.preventDefault()
        togglePlay()
      } else if (hasModifier && key === "z") {
        event.preventDefault()
        if (event.shiftKey) redo()
        else undo()
      } else if (hasModifier && key === "y") {
        event.preventDefault()
        redo()
      } else if (hasModifier && key === "s") {
        event.preventDefault()
        void save()
      } else if (hasModifier && key === "d") {
        event.preventDefault()
        duplicateSelected()
      } else if (hasModifier && key === "a") {
        event.preventDefault()
        selectAllClips()
      } else if (hasModifier && key === "g") {
        event.preventDefault()
        if (event.shiftKey) ungroupSelectedClips()
        else groupSelectedClips()
      } else if (hasModifier && (key === "=" || key === "+")) {
        event.preventDefault()
        setZoom(Math.min(100, Math.round(view.zoom + 10)))
      } else if (hasModifier && (key === "-" || key === "_")) {
        event.preventDefault()
        setZoom(Math.max(0, Math.round(view.zoom - 10)))
      } else if (event.shiftKey && key === "z") {
        event.preventDefault()
        zoomToFit()
      } else if (key === "r" && selectedOverlayClip && !hasModifier) {
        event.preventDefault()
        if (overlayInteraction.isRotateMode) overlayInteraction.finishRotateMode()
        else overlayInteraction.startRotateMode(selectedOverlayClip.id)
      } else if (key === "escape") {
        event.preventDefault()
        overlayInteraction.cancel()
        setTool("select")
        if (view.selection) {
          setSelection(null)
        }
      } else if (key === "v") {
        setTool("select")
      } else if (key === "c") {
        setTool((prev) => (prev === "split" ? "select" : "split"))
      } else if (key === "r") {
        setTool((prev) => (prev === "range" ? "select" : "range"))
      } else if (key === "s") {
        event.preventDefault()
        splitSelected()
      } else if (key === "m") {
        event.preventDefault()
        addMarker()
      } else if (key === "z") {
        event.preventDefault()
        handleAddZoom()
      } else if (key === "j") {
        event.preventDefault()
        if (view.isPlaying) {
          const nextRate =
            view.playbackRate > 2
              ? 2
              : view.playbackRate > 1.5
                ? 1.5
                : view.playbackRate > 1
                  ? 1
                  : view.playbackRate > 0.5
                    ? 0.5
                    : 0.25
          setPlaybackRate(nextRate)
        } else {
          setPlaybackRate(0.5)
          play()
        }
      } else if (key === "k") {
        event.preventDefault()
        pause()
      } else if (key === "l") {
        event.preventDefault()
        if (view.isPlaying) {
          const nextRate =
            view.playbackRate >= 2
              ? 4
              : view.playbackRate >= 1.5
                ? 2
                : view.playbackRate >= 1
                  ? 1.5
                  : view.playbackRate >= 0.5
                    ? 1
                    : 0.5
          setPlaybackRate(nextRate)
        } else {
          setPlaybackRate(1)
          play()
        }
      } else if (event.key === "Delete" || event.key === "Backspace") {
        event.preventDefault()
        deleteSelected(event.shiftKey)
      } else if (event.key === "Tab") {
        event.preventDefault()
        cycleClipSelection(event.shiftKey ? -1 : 1)
      } else if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
        event.preventDefault()
        const direction = event.key === "ArrowLeft" ? -1 : 1
        if (selectedOverlayClip && overlayInteraction.isRotateMode) {
          overlayInteraction.rotateSelected(
            selectedOverlayClip.id,
            direction * (event.shiftKey ? 15 : 1),
          )
        } else if (selectedOverlayClip && hasModifier) {
          overlayInteraction.resizeSelected(
            selectedOverlayClip.id,
            event.key === "ArrowRight"
              ? event.shiftKey
                ? 10
                : 1
              : event.key === "ArrowLeft"
                ? event.shiftKey
                  ? -10
                  : -1
                : 0,
            0,
          )
        } else if (selectedOverlayClip) {
          overlayInteraction.nudgeSelected(
            selectedOverlayClip.id,
            direction * (event.shiftKey ? 10 : 1),
            0,
          )
        } else if (event.altKey && selectedClip) {
          trimSelected(
            event.shiftKey
              ? direction === -1
                ? "end"
                : "start"
              : direction === -1
                ? "start"
                : "end",
            direction * frameMs,
          )
        } else if (hasModifier && selectedMarker) {
          // Same nudge affordance clips get: Ctrl/Cmd+Arrow moves the marker by
          // one frame (or one second with Shift).
          execute(
            createUpdateMarkerCommand(selectedMarker.id, {
              timeMs: Math.max(
                0,
                selectedMarker.timeMs + direction * (event.shiftKey ? 1_000 : frameMs),
              ),
            }),
          )
        } else if (hasModifier && selectedClip) {
          nudgeSelected(direction * (event.shiftKey ? 1_000 : frameMs))
        } else {
          seek(getPlayheadSnapshot() + direction * (event.shiftKey ? 1_000 : frameMs))
        }
      } else if (event.key === "ArrowUp" || event.key === "ArrowDown") {
        event.preventDefault()
        if (selectedOverlayClip && overlayInteraction.isRotateMode) {
          overlayInteraction.rotateSelected(
            selectedOverlayClip.id,
            (event.key === "ArrowUp" ? -1 : 1) * (event.shiftKey ? 15 : 1),
          )
        } else if (selectedOverlayClip && hasModifier) {
          overlayInteraction.resizeSelected(
            selectedOverlayClip.id,
            0,
            event.key === "ArrowDown" ? (event.shiftKey ? 10 : 1) : event.shiftKey ? -10 : -1,
          )
        } else if (selectedOverlayClip) {
          overlayInteraction.nudgeSelected(
            selectedOverlayClip.id,
            0,
            event.key === "ArrowDown" ? (event.shiftKey ? 10 : 1) : event.shiftKey ? -10 : -1,
          )
        } else {
          // Standard timeline navigation: Jump to previous/next edit cut point or marker
          if (event.key === "ArrowUp") {
            jumpToPreviousCut()
          } else {
            jumpToNextCut()
          }
        }
      } else if (event.key === "Home") {
        event.preventDefault()
        seek(0)
      } else if (event.key === "End") {
        event.preventDefault()
        seek(view.durationMs)
      }
    },
    [
      addMarker,
      cycleClipSelection,
      deleteSelected,
      duplicateSelected,
      execute,
      frameMs,
      groupSelectedClips,
      handleAddZoom,
      jumpToNextCut,
      jumpToPreviousCut,
      nudgeSelected,
      selectAllClips,
      overlayInteraction,
      pause,
      play,
      redo,
      save,
      seek,
      selectedClip,
      selectedMarker,
      selectedOverlayClip,
      setPlaybackRate,
      setSelection,
      setZoom,
      splitSelected,
      togglePlay,
      trimSelected,
      undo,
      ungroupSelectedClips,
      view.durationMs,
      view.isPlaying,
      view.playbackRate,
      view.selection,
      view.zoom,
      zoomToFit,
    ],
  )

  if (isLoading) return <TimelineLoadingState />
  if (!timeline || !recording) {
    return (
      <EditorErrorState
        recordingId={recordingId}
        message={error ?? "No timeline was returned"}
        onRetry={() => void load(recordingId)}
      />
    )
  }

  const effectiveThumbnailResource = thumbnailSpriteError
    ? {
        status: "error" as const,
        message: "Thumbnail sprite unavailable",
        retry: retryThumbnail,
      }
    : thumbnailResource

  return (
    <div
      className="flex h-full min-h-160 flex-col overflow-hidden bg-background text-foreground select-none"
      onKeyDown={handleTimelineKeyDown}
    >
      {/* Top Section: Monitor Canvas Preview */}
      <div className="flex min-h-0 flex-1 border-b border-border">
        <div className="flex min-w-0 flex-1 flex-col gap-2 bg-background px-4 pb-3 pt-2.5">
          {error ? (
            <div
              className="mb-2 flex items-center justify-between gap-3 rounded-lg border border-warning/30 bg-warning/10 px-3 py-1.5 text-xs text-foreground"
              role="alert"
            >
              <span className="flex min-w-0 items-center gap-2">
                <AlertCircle className="size-4 shrink-0 text-warning" aria-hidden />
                <span className="truncate">{error}</span>
              </span>
              <Button variant="ghost" size="sm" onClick={clearError}>
                Dismiss
              </Button>
            </div>
          ) : null}

          {draftError ? (
            <div
              className="mb-2 flex items-center justify-between gap-3 rounded-lg border border-warning/30 bg-warning/10 px-3 py-1.5 text-xs text-foreground"
              role="status"
            >
              <span className="flex min-w-0 items-center gap-2">
                <AlertCircle className="size-4 shrink-0 text-warning" aria-hidden />
                <span className="truncate">{draftError.message}</span>
              </span>
            </div>
          ) : null}

          {isPreparing ? (
            <div
              className="mb-2 space-y-1.5 rounded-lg border border-primary/30 bg-primary/10 px-3 py-2 text-xs text-foreground"
              role="status"
            >
              <div className="flex items-center justify-between gap-3">
                <span>
                  {activeJob?.stage === "proxy"
                    ? "Generating the performance preview in the background"
                    : "Preparing preview media in the background"}
                </span>
                <span className="shrink-0 font-mono text-subtle-foreground">
                  {Math.round((activeJob?.progress ?? 0) * 100)}%
                </span>
              </div>
              <Progress value={activeJob?.progress ?? 0} />
            </div>
          ) : null}

          {isPreparationFailed ? (
            <div
              className="mb-2 flex items-center gap-2 rounded-lg border border-warning/30 bg-warning/10 px-3 py-1.5 text-xs text-foreground"
              role="status"
            >
              <AlertCircle className="size-4 shrink-0 text-warning" aria-hidden />
              <span>Preview preparation failed; editing the original source.</span>
            </div>
          ) : null}

          {/* Direct On-Canvas Framing & Aspect Ratio Bar */}
          <CanvasToolbarOverlay onPeekActiveChange={setPeekFullRecording} />

          <div
            ref={monitorRef}
            className="@container-size relative flex min-h-0 flex-1 items-center justify-center overflow-hidden rounded-xl border border-border bg-black p-2 shadow-e2"
          >
            {/* Hold-to-peek badge: visible only while the full recording is shown. */}
            {peekFullRecording && screenFramingWould ? (
              <div
                className="pointer-events-none absolute right-3 top-3 z-40 flex items-center gap-1.5 rounded-full border border-primary/40 bg-background/85 px-2.5 py-1 text-[11px] font-medium text-foreground shadow-e3 backdrop-blur-md"
                role="status"
              >
                <Eye className="size-3.5 text-primary" aria-hidden />
                <span>Showing full recording</span>
              </div>
            ) : null}

            {/* Zoom framing: while a zoom segment is selected the screen renders
                unzoomed for accurate frame editing; this toggles back to the real
                zoomed preview. */}
            {selectedZoomSegment?.enabled && videoBounds ? (
              <IconButton
                label={zoomPreviewActive ? "Back to framing" : "Preview zoom"}
                tooltipSide="left"
                variant="ghost"
                aria-pressed={zoomPreviewActive}
                className={cn(
                  "absolute right-3 top-3 z-40 size-8 rounded-full border border-border/70 shadow-e2 backdrop-blur-md",
                  zoomPreviewActive
                    ? "bg-primary text-primary-foreground hover:bg-primary/90 hover:text-primary-foreground"
                    : "bg-background/80 text-muted-foreground hover:text-foreground",
                )}
                onClick={() => setZoomPreviewActive(!zoomPreviewActive)}
              >
                <ZoomIn className="size-4" aria-hidden />
              </IconButton>
            ) : null}

            <div
              ref={canvasRef}
              className="relative flex items-center justify-center overflow-visible"
              style={canvasStyle}
            >
              {/* Background Layer */}
              <div className="absolute inset-0 overflow-hidden pointer-events-none rounded-[inherit] z-0">
                {timeline?.canvas.backgroundFit === "contain" &&
                !preRenderedBackground.isPreRendered ? (
                  <>
                    {/* Ambient blurred underlay */}
                    <div
                      className="absolute inset-0 scale-110"
                      style={{
                        background: preRenderedBackground.backgroundStyle,
                        backgroundSize: "cover",
                        backgroundPosition: "center",
                        backgroundRepeat: "no-repeat",
                        filter: "blur(24px) brightness(0.65)",
                      }}
                    />
                    {/* Main uncropped contain image */}
                    <div
                      className="relative size-full"
                      style={{
                        background: preRenderedBackground.backgroundStyle,
                        backgroundSize: "contain",
                        backgroundPosition: "center",
                        backgroundRepeat: "no-repeat",
                        filter: backgroundLayerStyle.filter,
                        transform: backgroundLayerStyle.transform,
                      }}
                    />
                  </>
                ) : (
                  <div
                    className="size-full"
                    style={{
                      background: preRenderedBackground.backgroundStyle,
                      backgroundSize:
                        timeline?.canvas.backgroundFit === "contain" ? "contain" : "cover",
                      backgroundPosition: "center",
                      backgroundRepeat: "no-repeat",
                      filter: backgroundLayerStyle.filter,
                      transform: backgroundLayerStyle.transform,
                    }}
                  />
                )}
                {backgroundLayerStyle.overlayOpacity !== undefined && (
                  <div
                    className="absolute inset-0 bg-black pointer-events-none"
                    style={{ opacity: backgroundLayerStyle.overlayOpacity }}
                  />
                )}
              </div>
              {mediaUrl && !mediaError && videoBounds ? (
                <VideoCanvasControls
                  videoBounds={videoBounds}
                  canvasWidth={
                    canvasRef.current?.clientWidth ?? timeline.canvas.width * videoBounds.scale
                  }
                  canvasHeight={
                    canvasRef.current?.clientHeight ?? timeline.canvas.height * videoBounds.scale
                  }
                  padding={timeline.canvas.padding}
                  aspectRatio={timeline.canvas.aspectRatio}
                  videoPositionY={timeline.canvas.videoPositionY ?? 0.5}
                  onTogglePlay={togglePlay}
                  isPlaying={view.isPlaying}
                  disabled={screenFramingEngaged}
                  style={screenStyle}
                >
                  {screenVideoSlots}
                </VideoCanvasControls>
              ) : mediaUrl && !mediaError ? (
                <div style={screenStyle} onClick={togglePlay}>
                  {screenVideoSlots}
                </div>
              ) : (
                <div className="flex flex-col items-center gap-3 text-center">
                  <div className="flex size-16 items-center justify-center rounded-2xl bg-surface-dim text-primary/50">
                    <Monitor className="size-8" aria-hidden />
                  </div>
                  <div>
                    <p className="text-sm font-semibold text-foreground">
                      {mediaError ? "Preview unavailable" : "No preview source"}
                    </p>
                    <p className="mt-1 text-xs text-subtle-foreground">
                      {mediaError
                        ? "The recording source could not be loaded. Timeline edits remain available."
                        : "This recording does not have a playable media source yet."}
                    </p>
                  </div>
                </div>
              )}

              {/* Canvas frame border — above the screen, below camera bubbles
                  and overlay items, the same stacking the exporters use. */}
              {videoBounds && (timeline.canvas.borderWidth ?? 0) > 0 ? (
                <div
                  className="pointer-events-none absolute z-20"
                  style={{
                    left: videoBounds.left,
                    top: videoBounds.top,
                    width: videoBounds.width,
                    height: videoBounds.height,
                  }}
                >
                  <BorderOverlay
                    width={videoBounds.width}
                    height={videoBounds.height}
                    radius={timeline.canvas.borderRadius * videoBounds.scale}
                    borderWidth={(timeline.canvas.borderWidth ?? 0) * videoBounds.scale}
                    style={timeline.canvas.borderStyle ?? "solid"}
                    color={timeline.canvas.borderColor ?? "#ffffff"}
                    opacity={timeline.canvas.borderOpacity ?? 1}
                    gradient={timeline.canvas.borderGradient}
                  />
                </div>
              ) : null}

              {mediaUrl && cameraClips.length > 0 ? (
                <CameraPreview
                  clips={cameraClips}
                  outputs={cameraVideoOutputs}
                  workDir={recording?.workDir}
                  isPlaying={view.isPlaying}
                  playbackRate={view.playbackRate}
                  frameMs={frameMs}
                  canvasWidth={timeline.canvas.width}
                  canvasHeight={timeline.canvas.height}
                  canvasPadding={timeline.canvas.padding}
                  canvasAspectRatio={timeline.canvas.aspectRatio}
                  cameraLayouts={timeline.cameraLayouts}
                  assetUrls={overlayAssetUrls}
                  previewScale={videoBounds?.scale ?? 1}
                  selectedClipId={
                    view.selection?.kind === "clip" ? view.selection.primaryClipId : null
                  }
                  onSelectClip={(clipId) =>
                    setSelection({ kind: "clip", primaryClipId: clipId, clipIds: [clipId] })
                  }
                  onUpdateFrame={(clipId, patch, options) =>
                    interaction.updateCameraFrame(clipId, patch, options)
                  }
                  onUpdateCameraLayout={(segmentId, update) =>
                    execute(createUpdateCameraLayoutCommand(segmentId, update))
                  }
                />
              ) : null}

              {/* B-roll / media-track video (#13). z-30: above the camera
                  bubble and the screen, below the overlay items plate. */}
              {videoLayers.length > 0 ? (
                <VideoLayerOverlay
                  layers={videoLayers}
                  isPlaying={view.isPlaying}
                  playbackRate={view.playbackRate}
                  canvasWidth={timeline.canvas.width}
                  canvasHeight={timeline.canvas.height}
                  assetUrls={overlayAssetUrls}
                  selectedClipId={
                    view.selection?.kind === "clip" ? view.selection.primaryClipId : null
                  }
                  className="z-30"
                />
              ) : null}

              {mediaUrl && maskClips.length > 0 ? (
                <MaskPreview
                  clips={maskClips}
                  canvasWidth={timeline.canvas.width}
                  canvasHeight={timeline.canvas.height}
                  videoElement={activeScreenVideo}
                  videoBounds={videoBounds}
                  timeline={timeline}
                  cursorEngine={cursorEngine}
                  screenSourceSize={screenSourceSize}
                  forceFitFraming={peekFullRecording}
                  typingTimesMs={typingTimesMs}
                  selectedClipId={
                    view.selection?.kind === "clip" ? view.selection.primaryClipId : null
                  }
                  useShaderOptimization={false}
                  onSelectMask={selectMask}
                  onUpdateMask={(clipId, rect, options) =>
                    interaction.updateMaskRect(clipId, rect, options)
                  }
                />
              ) : null}

              <CaptionPreview timeline={timeline} />

              {/* Keystroke badges — the shared display model renders the same
                  row SVG the export rasterizes, mapped through the screen
                  track so edits stay aligned. z-45: above captions, below
                  overlay-selection chrome. */}
              {project ? (
                <KeystrokePreview
                  timeline={timeline}
                  settings={project.exportSettings.keystrokeOverlay}
                  data={keystrokeData}
                />
              ) : null}

              {mediaUrl && !mediaError && videoBounds ? (
                <PlaybackOverlays
                  timeline={timeline}
                  cursorEngine={cursorEngine}
                  cursorTelemetry={cursorTelemetry}
                  surfaceRef={screenSurfaceRef}
                  clipRef={screenClipRef}
                  framingRef={screenFramingRef}
                  screenSourceSize={screenSourceSize}
                  forceFitFraming={peekFullRecording}
                  typingTimesMs={typingTimesMs}
                  videoBounds={videoBounds}
                  isZoomFraming={isZoomFraming}
                  selectedZoomSegment={selectedZoomSegment}
                  borderRadius={screenStyle.borderRadius as number | string | undefined}
                  onUpdateZoomTarget={interaction.updateZoomTarget}
                />
              ) : null}

              {overlayRenderPlan &&
              (overlayRenderPlan.items.length > 0 || drawMode || videoClips.length > 0) ? (
                <>
                  <OverlayCanvas
                    renderPlan={overlayRenderPlan}
                    canvasWidth={timeline.canvas.width}
                    canvasHeight={timeline.canvas.height}
                    assetUrls={overlayAssetUrls}
                    drawMode={drawMode}
                    drawSettings={drawSettings}
                    onCreateClip={(clip) => {
                      const track = timeline.tracks.find(
                        (candidate) => candidate.kind === "annotations" && !candidate.locked,
                      )
                      // Drawing past the last screen frame is allowed; export
                      // holds the final frame for overlay-only tails.
                      const nextClip = clip
                      const ok = execute(createAddAnnotationClipCommand(nextClip, track?.id))
                      if (ok) {
                        pause()
                        setSelection({
                          kind: "clip",
                          clipIds: [nextClip.id],
                          primaryClipId: nextClip.id,
                        })
                        seek(getAnnotationEditTime(nextClip))
                        onFinishDrawing?.()
                        if (track?.muted) {
                          toast({
                            title: "Annotation added to a muted track",
                            description:
                              "Unmute the Annotations track to see it in the preview and export.",
                          })
                        }
                      }
                    }}
                    className="z-35"
                  />
                  <OverlaySelectionLayer
                    clips={[...annotationClips, ...textClips, ...imageClips, ...videoClips]}
                    canvasWidth={timeline.canvas.width}
                    canvasHeight={timeline.canvas.height}
                    selectedClipId={
                      view.selection?.kind === "clip" ? view.selection.primaryClipId : null
                    }
                    interaction={overlayInteraction}
                    drawMode={drawMode}
                    onSelectClip={(clip) =>
                      setSelection({
                        kind: "clip",
                        clipIds: [clip.id],
                        primaryClipId: clip.id,
                      })
                    }
                    className="z-40"
                  />
                </>
              ) : null}
            </div>

            <AudioTrackPreview
              tracks={timeline.tracks}
              outputs={audioTrackOutputs}
              isPlaying={view.isPlaying}
              playbackRate={view.playbackRate}
              frameMs={frameMs}
              assetPaths={assetPaths}
              workDir={recording?.workDir}
              isVideoSeeking={isVideoSeeking}
            />

            {/* Media status badge */}
            <div className="pointer-events-none absolute left-4 top-4 flex items-center gap-1.5 rounded-full border border-border/80 bg-background/80 px-2.5 py-1 text-[10px] text-muted-foreground backdrop-blur shadow-e1">
              <span
                className={cn(
                  "size-1.5 rounded-full",
                  mediaUrl && !mediaError ? "bg-success" : "bg-warning",
                )}
              />
              <span className="font-medium tracking-wide">
                {mediaUrl && !mediaError
                  ? isUsingProxy
                    ? "PROXY PREVIEW"
                    : "ORIGINAL"
                  : "PREVIEW UNAVAILABLE"}
              </span>
            </div>
          </div>
        </div>
      </div>

      <ResizableHandle
        direction="vertical"
        value={timelineHeight}
        min={180}
        max={560}
        onChange={setTimelineHeight}
        className="bg-surface-dim hover:bg-primary/40 transition-colors"
      />

      {/* Bottom Section: Integrated Toolbar & Timeline Lanes */}
      <div className="flex shrink-0 flex-col bg-surface-dim" style={{ height: timelineHeight }}>
        <TimelineToolbar
          tool={tool}
          onSelectTool={setTool}
          snapEnabled={view.snapEnabled}
          snapThresholdMs={view.snapThresholdMs}
          onToggleSnap={(enabled) => setSnapEnabled(enabled)}
          onChangeSnapThreshold={(threshold) => setSnapThreshold(threshold)}
          durationMs={view.durationMs}
          isPlaying={view.isPlaying}
          playbackRate={view.playbackRate}
          zoom={view.zoom}
          canRippleDelete={Boolean(view.selection)}
          selectedRange={
            view.selection?.kind === "range"
              ? { startMs: view.selection.startMs, endMs: view.selection.endMs }
              : null
          }
          showMinimap={showMinimap}
          markers={timeline.markers}
          onToggleMinimap={() => setShowMinimap((prev) => !prev)}
          onTogglePlay={togglePlay}
          onSeek={seek}
          onStepFrame={stepFrame}
          onJumpPreviousCut={jumpToPreviousCut}
          onJumpNextCut={jumpToNextCut}
          onSetPlaybackRate={setPlaybackRate}
          onSetZoom={setZoom}
          onZoomToFit={zoomToFit}
          onAddMarker={addMarker}
          onAddMask={addMask}
          onAddTrack={(kind) => {
            const name = kind === "media" ? "Media" : "Audio"
            if (execute(createAddTrackCommand(kind, name))) {
              toast({ title: `${name} track added` })
            }
          }}
          onAddZoom={handleAddZoom}
          onSplitAtPlayhead={splitSelected}
          onRippleDeleteSelected={() => deleteSelected(true)}
        />

        <TimelineLanes
          timeline={timeline}
          view={view}
          tool={tool}
          showMinimap={showMinimap}
          onRippleDeleteRange={handleRippleDeleteRange}
          cursorClickTimesMs={cursorClickTimesMs}
          thumbnailResource={effectiveThumbnailResource}
          videoThumbnailResources={videoThumbnailResources}
          waveformResources={waveformResources}
          workDir={recording?.workDir}
          onSeek={seek}
          onPause={pause}
          onSetScroll={setScroll}
          onSetZoom={setZoom}
          onSelectClip={selectClip}
          onSelectMultipleClips={selectMultipleClips}
          onSelectRange={selectRange}
          onSelectTrackClips={selectTrackClips}
          onGroupClips={groupSelectedClips}
          onUngroupClips={ungroupSelectedClips}
          onMoveClip={interaction.moveClip}
          onTrimClip={interaction.trimClip}
          onSelectMarker={selectMarker}
          onDeleteMarker={deleteMarker}
          onAddMarkerAtTime={addMarkerAtTime}
          onMoveMarker={moveMarker}
          onRenameMarker={renameMarker}
          onSelectZoom={(segmentId) => setSelection({ kind: "zoom", segmentId })}
          onAddZoomAtTime={handleAddZoom}
          onMoveZoomSegment={interaction.moveZoomSegment}
          onResizeZoomSegment={interaction.resizeZoomSegment}
          onAddCameraLayoutAt={(timeMs) => {
            const segments = [...(timeline.cameraLayouts ?? [])].sort(
              (left, right) => left.startMs - right.startMs,
            )
            const startMs = Math.max(0, Math.round(timeMs))
            const nextStart = segments.find((segment) => segment.startMs >= startMs)?.startMs
            const endMs = Math.min(startMs + 4_000, nextStart ?? Number.POSITIVE_INFINITY)
            if (endMs - startMs < 500) {
              toast({
                title: "No room for a camera layout",
                description: "Move the playhead or shorten the next layout segment.",
              })
              return
            }
            execute(
              createAddCameraLayoutCommand(startMs, endMs, "pip", {
                pip: { corner: "br", sizeFraction: 0.24, shape: "rounded" },
              }),
            )
          }}
          onMoveCameraLayout={(segment, startMs, endMs) =>
            execute(createUpdateCameraLayoutCommand(segment.id, { startMs, endMs }))
          }
          onResizeCameraLayout={(segment, startMs, endMs) =>
            execute(createUpdateCameraLayoutCommand(segment.id, { startMs, endMs }))
          }
          onCycleCameraLayout={(segment) => {
            const layout = nextCameraLayoutKind(segment.layout)
            execute(
              createUpdateCameraLayoutCommand(segment.id, {
                layout,
                ...(layout === "pip" && !segment.pip
                  ? {
                      pip: { corner: "br" as const, sizeFraction: 0.24, shape: "rounded" as const },
                    }
                  : {}),
              }),
            )
          }}
          onDeleteCameraLayout={(segment) => execute(createDeleteCameraLayoutCommand(segment.id))}
          onSelectCameraLayout={(segmentId) => setSelection({ kind: "camera-layout", segmentId })}
          onDeleteSelection={deleteSelected}
          onDuplicateClip={duplicateClip}
          onSplitClip={splitClip}
          onDeleteClip={deleteClip}
          onSetClipSpeed={setClipSpeed}
          onAddAssetAtTime={addAssetAtTime}
          onImportFilesAtTime={(paths, timeMs) => void importPathsAtTime(paths, timeMs)}
          onCursorRangeAction={onCursorRangeAction}
          onZoomSegmentAction={onZoomSegmentAction}
          onSplitAllAtTime={handleSplitAllAtTime}
          onSplitAllAtPlayhead={splitAllAtPlayhead}
          onDeselectAll={() => setSelection(null)}
          onToggleTrackMuted={(track) =>
            execute(createUpdateTrackCommand(track.id, { muted: !track.muted }))
          }
          onToggleTrackSolo={(track) =>
            execute(createUpdateTrackCommand(track.id, { solo: !track.solo }))
          }
          onToggleTrackLocked={(track) =>
            execute(createUpdateTrackCommand(track.id, { locked: !track.locked }))
          }
          onToggleTrackCollapsed={(track) => toggleTrackCollapsed(track.id)}
          onCycleTrackHeight={cycleTrackHeight}
          onSetTrackHeight={(track, height) => setTrackHeight(track.id, height)}
          sourceDurationMs={metadata?.durationMs}
          onRenameTrack={(track, name) => execute(createUpdateTrackCommand(track.id, { name }))}
          onMoveTrack={(trackId, newIndex) => {
            execute(createMoveTrackCommand(trackId, newIndex))
          }}
          onUpdateClipAudio={(clip, update) => {
            execute(createUpdateClipAudioCommand(clip.id, update))
          }}
          onSpriteError={() => setThumbnailSpriteError(true)}
        />
      </div>

      {missingAssets.length > 0 ? (
        <div
          className="absolute bottom-4 left-4 rounded-lg border border-destructive/30 bg-surface px-3 py-2 text-xs text-destructive shadow-e2"
          role="status"
        >
          <span className="font-medium">Export blocked:</span> relink missing assets before
          rendering.
        </div>
      ) : null}
    </div>
  )
}

// Auto-numbered labels stay gap-free: deleting "Marker 2" of three reuses "Marker 2"
// for the next insert instead of producing a second "Marker 4".
function nextMarkerLabel(markers: TimelineMarker[]): string {
  const usedNumbers = new Set<number>()
  for (const marker of markers) {
    const match = /^Marker (\d+)$/.exec(marker.label.trim())
    if (match) usedNumbers.add(Number(match[1]))
  }
  let next = 1
  while (usedNumbers.has(next)) next += 1
  return `Marker ${next}`
}
