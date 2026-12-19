use crate::database::library::get_recording;
use crate::database::media::MediaJob;
use crate::errors::{InternalError, Result};
use crate::events::EventPublisher;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tauri::Manager;
use tracing::{info, instrument, warn};

use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, Path as SkiaPath, PathBuilder, Pixmap,
    PixmapPaint, Point, Rect, SpreadMode, Transform,
};

mod annotations;
mod camera;
mod captions;
mod cursor;
mod encoding;
mod gpu;
mod keystrokes;
mod loupe;
mod screen_framing;
mod zoom_detail;

#[allow(unused_imports)]
pub(crate) use camera::build_zoompan_expressions;
// Re-exported for tests and sibling modules that validate against the shared
// camera geometry helpers.
#[allow(unused_imports)]
pub(crate) use camera::{
    clamped_zoom_crop, clamped_zoom_target, effective_zoom_scale, zoom_easing_expression,
};

pub use annotations::{RenderPlanAnnotation, RenderPlanImage, RenderPlanText};
pub use cursor::RenderCanvas;

/// Auto-cleanup guard for temporary mask PNG files and filter complex scripts generated during timeline compositing.
struct TempMaskFile(PathBuf);

impl Drop for TempMaskFile {
    fn drop(&mut self) {
        // RECORDFORGE_EXPORT_KEEP_TEMP keeps generated plates/scripts around
        // for filtergraph debugging instead of unlinking them on drop.
        if std::env::var_os("RECORDFORGE_EXPORT_KEEP_TEMP").is_some() {
            return;
        }
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Removes a whole temp directory (caption script + embedded font) on drop.
pub(crate) struct TempExportDir(PathBuf);

impl Drop for TempExportDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Temp artifacts an export leaves behind when the process dies mid-job.
const STALE_EXPORT_TEMP_PREFIXES: [&str; 12] = [
    "recordforge_chunks_",
    "recordforge_bg_",
    "recordforge_cam_shadow_",
    "rf-corner-patches-",
    "rf-sendcmd-",
    "rf-filter-complex-",
    "rf-mask-",
    "rf-border-cam-",
    "rf-border-screen-",
    "rf-chapters-",
    "rf-captions-",
    "rf-encoder-probe-",
];

/// Remove stale export temp artifacts that are direct children of `root`
/// (the OS temp dir) and older than `max_age`. Prefix-matched so unrelated
/// temp files survive; per-entry failures are ignored.
pub(crate) fn sweep_stale_temp_files(root: &Path, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let cutoff = SystemTime::now().checked_sub(max_age);
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !STALE_EXPORT_TEMP_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        let is_stale = cutoff.is_none_or(|cutoff| {
            entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| modified < cutoff)
        });
        if !is_stale {
            continue;
        }
        let path = entry.path();
        let removed_entry = if path.is_dir() {
            std::fs::remove_dir_all(&path).is_ok()
        } else {
            std::fs::remove_file(&path).is_ok()
        };
        if removed_entry {
            removed += 1;
        }
    }
    removed
}

/// One effect rendered below full quality, surfaced on the finished job and in
/// the export UI (ADR 020). Ids come from the ADR's effect table.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectDowngrade {
    /// Stable effect id (`motion-blur`, `loupe-glass`, `zoom-detail`, …).
    pub effect: String,
    /// Short user-facing explanation ("GPU unavailable").
    pub reason: String,
}

/// What one composition run actually emitted — returned to the caller so
/// output validation checks the rendered result instead of re-deriving the
/// expectation from the plan.
#[derive(Debug, Default)]
pub(crate) struct RenderOutcome {
    /// `[aout]` was emitted (single/standalone pass) or the dedicated audio
    /// job ran (chunked export).
    pub has_audio: bool,
    /// Effects this render could not deliver at full quality.
    pub downgrades: Vec<EffectDowngrade>,
}

impl RenderOutcome {
    fn with_downgrades(mut self, downgrades: Vec<EffectDowngrade>) -> Self {
        self.downgrades = downgrades;
        self
    }
}

type MediaProber =
    Box<dyn Fn(&Path, &str) -> Result<crate::database::media::MediaMetadata> + Send + Sync>;

/// Benchmark tuning knob: `RECORDFORGE_EXPORT_*` env vars let the export
/// harness A/B scheduling parameters without code changes. Not user-facing.
fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
}

/// FFprobe metadata memoized across the passes of one export. A `None` prober
/// disables probing entirely — callers then behave exactly like the legacy
/// `ffprobe_path: None` path (no probe, specifier guesses only).
pub(crate) struct ProbeCache {
    prober: Option<MediaProber>,
    entries: Mutex<HashMap<PathBuf, Arc<crate::database::media::MediaMetadata>>>,
}

impl ProbeCache {
    fn new(ffprobe_path: Option<&Path>) -> Self {
        let prober = ffprobe_path.map(|path| {
            let path = path.to_string_lossy().to_string();
            Box::new(move |input: &Path, asset_id: &str| {
                crate::media::probe::probe_media(&path, input, asset_id)
            }) as MediaProber
        });
        Self {
            prober,
            entries: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    fn with_prober(
        prober: impl Fn(&Path, &str) -> Result<crate::database::media::MediaMetadata>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self {
            prober: Some(Box::new(prober)),
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Probe `path` once per export, memoized under the path. `None` when
    /// probing is disabled.
    fn metadata(
        &self,
        path: &Path,
        asset_id: &str,
    ) -> Option<Result<Arc<crate::database::media::MediaMetadata>>> {
        let prober = self.prober.as_ref()?;
        // The lock is held across the probe call so parallel chunk passes
        // probe each path exactly once.
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(hit) = entries.get(path) {
            return Some(Ok(Arc::clone(hit)));
        }
        let metadata = match prober(path, asset_id) {
            Ok(metadata) => Arc::new(metadata),
            Err(error) => return Some(Err(error)),
        };
        entries.insert(path.to_path_buf(), Arc::clone(&metadata));
        Some(Ok(metadata))
    }

    /// `video stream start − earliest stream start`, in seconds: the offset a
    /// B-frame-delayed video stream carries into `STARTPTS` re-anchoring. 0
    /// when unknown or probing is disabled.
    fn video_start_delay_s(&self, path: &Path, asset_id: &str) -> f64 {
        let Some(Ok(metadata)) = self.metadata(path, asset_id) else {
            return 0.0;
        };
        let first_start = metadata
            .streams
            .iter()
            .filter_map(|stream| stream.start_ms)
            .min()
            .unwrap_or(0);
        metadata
            .streams
            .iter()
            .filter(|stream| stream.kind == "video")
            .filter_map(|stream| stream.start_ms)
            .min()
            .map(|start| start.saturating_sub(first_start) as f64 / 1000.0)
            .unwrap_or(0.0)
    }
}

/// Generated image inputs (canvas plates, camera masks/borders/shadows)
/// memoized across the passes of one export. Cache-owned temp files are
/// guarded until the cache drops so every chunk pass sees the same path.
pub(crate) struct PlateCache {
    entries: Mutex<HashMap<String, Option<PathBuf>>>,
    guards: Mutex<Vec<TempMaskFile>>,
}

impl PlateCache {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            guards: Mutex::new(Vec::new()),
        }
    }

    /// Return the plate for `key`, generating it once per export. `create`
    /// yields the path plus whether it is a cache-owned temp file (owned
    /// files are deleted when the export ends). `None` — "no plate" — is
    /// memoized too.
    fn get_or_create(
        &self,
        key: &str,
        create: impl FnOnce() -> Result<Option<(PathBuf, bool)>>,
    ) -> Result<Option<PathBuf>> {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = entries.get(key) {
            return Ok(entry.clone());
        }
        let created = create()?;
        if let Some((path, true)) = &created {
            self.guards
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(TempMaskFile(path.clone()));
        }
        let path = created.map(|(path, _)| path);
        entries.insert(key.to_string(), path.clone());
        Ok(path)
    }
}

/// Per-export state shared by every composition pass: probe and generated-plate
/// memoization plus the prepared cursor/overlay/keystroke engines, so chunk
/// passes stop redoing telemetry reads, plan parsing, and image decodes — and
/// a hardware→software retry reuses everything.
pub(crate) struct CompositionShared {
    probe: ProbeCache,
    plates: PlateCache,
    /// Cursor engines keyed by telemetry asset id. `None` memoizes degraded
    /// assets the same way the per-chunk loader did. The engine's evaluate is
    /// a pure read (its RefCell smoothing cache lives behind the Mutex), so
    /// one instance can serve every chunk pass.
    cursor_engines: Mutex<HashMap<String, Option<Arc<Mutex<cursor_engine::CursorEngine>>>>>,
    /// Prepared overlay engine: outer `None` = not built yet; the inner
    /// `Result` keeps a deterministic build error stable across passes.
    overlay_engine:
        Mutex<Option<std::result::Result<Option<Arc<overlay_engine::OverlayEngine>>, String>>>,
    /// Prepared keystroke renderer, cloned per pass — `render_frame_at` is
    /// `&self` but the type's RefCell badge cache makes it !Sync, so `Arc`
    /// sharing is out; cloning still shares the warm `Arc<Pixmap>` cache.
    keystroke_renderer: Mutex<Option<Option<keystrokes::KeystrokeRenderer>>>,
    /// Composed camera LUT files keyed by their settings fingerprint.
    luts: Mutex<HashMap<String, Arc<PathBuf>>>,
    /// Owns generated `.cube` files for the export's lifetime.
    lut_guards: Mutex<Vec<TempMaskFile>>,
}

impl CompositionShared {
    pub(crate) fn new(ffprobe_path: Option<&Path>) -> Self {
        Self {
            probe: ProbeCache::new(ffprobe_path),
            plates: PlateCache::new(),
            cursor_engines: Mutex::new(HashMap::new()),
            overlay_engine: Mutex::new(None),
            keystroke_renderer: Mutex::new(None),
            luts: Mutex::new(HashMap::new()),
            lut_guards: Mutex::new(Vec::new()),
        }
    }

    /// Resolve (and cache) the composed `.cube` for one camera colour setup.
    /// `None` means the camera needs no colour pass at all — the zero-cost path.
    pub(crate) fn camera_lut_file(
        &self,
        color: &RenderCameraColor,
        asset_paths: &HashMap<String, PathBuf>,
    ) -> Result<Option<Arc<PathBuf>>> {
        if color.is_neutral() {
            return Ok(None);
        }
        let asset_text = match color.lut_asset_id.as_deref() {
            Some(asset_id) => {
                let path = asset_paths.get(asset_id).ok_or_else(|| {
                    InternalError::Media("camera LUT references an unknown asset".into())
                })?;
                let metadata = std::fs::metadata(path)
                    .map_err(|error| InternalError::Storage(format!("read camera LUT: {error}")))?;
                if !metadata.is_file() || metadata.len() > 8_000_000 {
                    return Err(InternalError::Media("camera LUT is too large".into()).into());
                }
                Some(
                    std::fs::read_to_string(path).map_err(|error| {
                        InternalError::Storage(format!("read camera LUT: {error}"))
                    })?,
                )
            }
            None => None,
        };
        let asset_hash = asset_text.as_deref().map(|text| {
            use sha2::Digest;
            hex::encode(sha2::Sha256::digest(text.as_bytes()))
        });
        let key = format!(
            "{:?}:{:?}:{}:{}:{}:{}:{}:{}:{}",
            color.lut_id,
            asset_hash,
            color.lut_id.as_deref().unwrap_or(""),
            color.exposure,
            color.contrast,
            color.saturation,
            color.temperature,
            color.tint,
            color.lut_intensity
        );
        {
            let luts = self
                .luts
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(path) = luts.get(&key) {
                return Ok(Some(Arc::clone(path)));
            }
        }
        let request = overlay_engine::color::CameraColorRequest {
            exposure: color.exposure as f32,
            contrast: color.contrast as f32,
            saturation: color.saturation as f32,
            temperature: color.temperature as f32,
            tint: color.tint as f32,
            lut_id: color.lut_id.clone(),
            lut_intensity: color.lut_intensity as f32,
            cube_text: asset_text,
        };
        let cube = overlay_engine::color::camera_lut_cube(&request)
            .map_err(|error| InternalError::Media(format!("camera LUT: {error}")))?;
        let path = std::env::temp_dir().join(format!("rf-lut-{}.cube", uuid::Uuid::new_v4()));
        std::fs::write(&path, cube)
            .map_err(|error| InternalError::Storage(format!("write camera LUT: {error}")))?;
        self.lut_guards
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(TempMaskFile(path.clone()));
        let path = Arc::new(path);
        self.luts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(key, Arc::clone(&path));
        Ok(Some(path))
    }

    /// Return the cursor engine for `asset_id`, running `load` at most once
    /// per export per asset. `None` ("degraded telemetry") is memoized too.
    /// Load errors are not cached — a retry pass gets to retry the read.
    fn cursor_engine(
        &self,
        asset_id: &str,
        load: impl FnOnce() -> Result<Option<Arc<Mutex<cursor_engine::CursorEngine>>>>,
    ) -> Result<Option<Arc<Mutex<cursor_engine::CursorEngine>>>> {
        let mut engines = self
            .cursor_engines
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = engines.get(asset_id) {
            return Ok(entry.clone());
        }
        let loaded = load()?;
        engines.insert(asset_id.to_string(), loaded.clone());
        Ok(loaded)
    }

    /// Build the overlay engine once per export. The render plan, canvas
    /// override, and image decode set are identical across chunk passes, and
    /// `OverlayEngine::evaluate`/`render_to_pixmap` are `&self` reads, so one
    /// shared `Arc` serves every pass and every plate producer worker.
    fn overlay_engine(
        &self,
        build: impl FnOnce() -> Result<Option<overlay_engine::OverlayEngine>>,
    ) -> Result<Option<Arc<overlay_engine::OverlayEngine>>> {
        let mut slot = self
            .overlay_engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(result) = slot.as_ref() {
            return result
                .clone()
                .map_err(|message| InternalError::Media(message).into());
        }
        let built = build()
            .map(|engine| engine.map(Arc::new))
            .map_err(|error| error.to_string());
        *slot = Some(built.clone());
        built.map_err(|message| InternalError::Media(message).into())
    }

    /// Build the keystroke renderer once per export; construction failures
    /// already degrade to "no overlay", so only the Option is memoized.
    /// Returns a clone — the renderer is !Sync so each pass needs its own.
    fn keystroke_renderer(
        &self,
        build: impl FnOnce() -> Option<keystrokes::KeystrokeRenderer>,
    ) -> Option<keystrokes::KeystrokeRenderer> {
        let mut slot = self
            .keystroke_renderer
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(build());
        }
        slot.as_ref().expect("keystroke slot initialized").clone()
    }
}

/// A single trimmed segment in the final export.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderSegment {
    pub asset_id: String,
    pub stream_index: Option<i32>,
    pub volume: Option<f64>,
    pub fade_in_ms: Option<f64>,
    pub fade_out_ms: Option<f64>,
    #[serde(default)]
    pub volume_keyframes: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub audio_filter: Option<String>,
    pub speed: f64,
    pub source_in_ms: u64,
    pub source_out_ms: u64,
    pub output_start_ms: u64,
    pub output_end_ms: u64,
    pub source_width: Option<u32>,
    pub source_height: Option<u32>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanGap {
    pub start_ms: u64,
    pub end_ms: u64,
}

/// A single chapter span in the final export.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanChapter {
    pub id: String,
    pub title: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Render plan sent from the TypeScript timeline editor.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlan {
    pub project_id: String,
    pub duration_ms: u64,
    pub segments: Vec<RenderSegment>,
    #[serde(default)]
    pub gaps: Vec<RenderPlanGap>,
    #[serde(default)]
    pub overlays: Vec<RenderPlanOverlay>,
    #[serde(default)]
    pub captions: Vec<RenderPlanCaption>,
    #[serde(default = "default_caption_mode")]
    pub caption_mode: String,
    #[serde(default)]
    pub chapters: Vec<RenderPlanChapter>,
    #[serde(default = "default_chapter_mode")]
    pub chapter_mode: String,
    #[serde(default)]
    pub masks: Vec<RenderPlanMask>,
    #[serde(default)]
    pub zoom_segments: Vec<RenderPlanZoomSegment>,
    /// Camera layout lane (#5): per-frame camera/screen poses.
    #[serde(default)]
    pub camera_layouts: Vec<RenderPlanCameraLayout>,
    /// Smart fill screen framing (ADR 024): source→canvas pose keyframes.
    /// Absent = legacy fit placement.
    #[serde(default)]
    pub screen_framing: Option<RenderPlanScreenFraming>,
    /// Middle-band draw order (#13/#14, F4).
    #[serde(default)]
    pub layer_order: Vec<RenderPlanLayerEntry>,
    #[serde(default)]
    pub cursor_effects: Vec<RenderPlanCursorEffect>,
    #[serde(default)]
    pub overlay_render_plan: Option<serde_json::Value>,
    #[serde(default)]
    pub canvas: Option<cursor::RenderCanvas>,
    #[serde(default)]
    pub audio: Option<RenderPlanAudio>,
    // `Some(empty)` means the current editor intentionally has no audio tracks.
    #[serde(default)]
    pub audio_tracks: Option<Vec<RenderPlanAudio>>,
    #[serde(default)]
    pub annotations: Vec<RenderPlanAnnotation>,
    #[serde(default)]
    pub texts: Vec<RenderPlanText>,
    #[serde(default)]
    pub images: Vec<RenderPlanImage>,
    /// Keystroke-overlay events — attached by `run_render_plan` from the work
    /// dir's keystrokes.json; never sent by the frontend.
    #[serde(default)]
    pub keystrokes: Vec<crate::capture::keystrokes::KeystrokeEvent>,
    /// Platform the keystrokes were captured on — drives glyph selection.
    #[serde(default = "default_keystroke_platform_field")]
    pub keystroke_platform: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanCaption {
    pub id: String,
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default = "default_caption_style")]
    pub style: String,
    #[serde(default = "default_caption_placement")]
    pub placement: String,
    #[serde(default = "default_caption_margin")]
    pub safe_area_margin: u64,
    /// Px-resolved layout from the editor-core caption engine. When every
    /// caption carries one, the dedicated ASS writer reproduces the preview
    /// exactly; the legacy per-cue path ignores it. Skipped on serialize so
    /// absent layouts never emit a zod-incompatible null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<captions::CaptionLayoutPlan>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanMask {
    pub id: String,
    pub asset_id: Option<String>,
    pub start_ms: u64,
    pub end_ms: u64,
    pub mode: String,
    pub rect: RenderCropFloat,
    #[serde(default = "default_mask_blur_radius")]
    pub blur_radius: f64,
    #[serde(default = "default_mask_pixel_size")]
    pub pixel_size: u64,
    #[serde(default = "default_mask_color")]
    pub redact_color: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanOverlay {
    /// Clip id; the frontend sends it so layer order and diagnostics can refer
    /// to the same identity the editor uses.
    #[serde(default)]
    pub id: Option<String>,
    pub asset_id: String,
    pub stream_index: Option<i32>,
    pub source_in_ms: u64,
    pub source_out_ms: u64,
    pub output_start_ms: u64,
    pub output_end_ms: u64,
    #[serde(default = "default_overlay_speed")]
    pub speed: f64,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub crop: Option<RenderCrop>,
    #[serde(default = "default_overlay_opacity")]
    pub opacity: f64,
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(default = "default_overlay_shape")]
    pub shape: String,
    /// Corner radius in canvas px for `shape: "rounded"` (video layers carry
    /// their own border radius; the camera bubble keeps its proportional one).
    #[serde(default)]
    pub radius: Option<f64>,
    /// Camera placement mode from the frame resolver (ADR 023). `split`
    /// overlays carry a static `screen` slot.
    #[serde(default)]
    pub mode: Option<String>,
    /// Screen slot for `mode: "split"` camera layers, in canvas px.
    #[serde(default)]
    pub screen: Option<RenderPlanScreenSlot>,
    /// How the source fills the layer rect: `contain`, `cover` (camera default)
    /// or `fill`.
    #[serde(default)]
    pub fit: Option<String>,
    /// Animated pose (fade/scale/slide in and out), absolute output ms. When
    /// present it replaces the static rect/opacity for the frames it covers.
    #[serde(default)]
    pub keyframes: Vec<RenderLayoutKeyframe>,
    /// `camera` for the camera bubble, `video` for b-roll / media-track video.
    #[serde(default)]
    pub role: Option<String>,
    pub border_width: Option<f64>,
    pub border_color: Option<String>,
    pub border_opacity: Option<f64>,
    /// Border treatment (`solid`/`gradient`/`double`/`glass`) and its ramp.
    pub border_style: Option<String>,
    pub border_gradient: Option<cursor::RenderBorderGradient>,
    pub shadow_enabled: Option<bool>,
    pub shadow_color: Option<String>,
    pub shadow_blur: Option<f64>,
    pub shadow_offset_x: Option<f64>,
    pub shadow_offset_y: Option<f64>,
    pub preset: Option<String>,
    /// Camera colour grade (#4a). Composed into one `.cube` per unique setup.
    #[serde(default)]
    pub color: Option<RenderCameraColor>,
    /// Portrait cutout (#4b): derived matte path + background mode.
    #[serde(default)]
    pub cutout: Option<RenderCameraCutout>,
    /// Face-tracked framing (#4c): fixed-size source crop, moving centre.
    #[serde(default)]
    pub crop_keyframes: Vec<RenderCropKeyframe>,
}

/// Camera colour settings carried by the render plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderCameraColor {
    #[serde(default)]
    pub exposure: f64,
    #[serde(default)]
    pub contrast: f64,
    #[serde(default)]
    pub saturation: f64,
    #[serde(default)]
    pub temperature: f64,
    #[serde(default)]
    pub tint: f64,
    /// Bundled `look:*` id.
    pub lut_id: Option<String>,
    /// Project `.cube` asset id; resolved against the plan's asset map.
    pub lut_asset_id: Option<String>,
    #[serde(default = "default_lut_intensity")]
    pub lut_intensity: f64,
}

fn default_lut_intensity() -> f64 {
    1.0
}

impl RenderCameraColor {
    fn is_neutral(&self) -> bool {
        self.lut_id.is_none()
            && self.lut_asset_id.is_none()
            && self.exposure.abs() < 1e-4
            && self.contrast.abs() < 1e-4
            && self.saturation.abs() < 1e-4
            && self.temperature.abs() < 1e-4
            && self.tint.abs() < 1e-4
    }
}

/// Portrait-cutout composition settings (the matte itself is a derivative).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderCameraCutout {
    #[serde(default = "default_cutout_background")]
    pub background: String,
    #[serde(default = "default_cutout_blur")]
    pub blur_radius: f64,
    #[serde(default = "default_cutout_color")]
    pub color: String,
    pub image_asset_id: Option<String>,
    #[serde(default)]
    pub edge_softness: f64,
    #[serde(default)]
    pub edge_shrink: f64,
    /// Absolute path of the derived grayscale matte; validated by the export.
    pub matte_path: Option<String>,
}

fn default_cutout_background() -> String {
    "none".into()
}

fn default_cutout_blur() -> f64 {
    18.0
}

fn default_cutout_color() -> String {
    "#0f172a".into()
}

/// One face-tracked crop keyframe, absolute output ms, source pixels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderCropKeyframe {
    pub time_ms: u64,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// One sampled layout pose (camera layouts, video layer animation). Renderers
/// interpolate linearly between adjacent keyframes.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderLayoutKeyframe {
    pub time_ms: u64,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(default)]
    pub radius: f64,
    #[serde(default = "default_overlay_opacity")]
    pub opacity: f64,
}

/// One camera-layout window (#5): per-frame camera and screen poses.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanCameraLayout {
    pub id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub camera: Vec<RenderLayoutKeyframe>,
    #[serde(default)]
    pub screen: Option<Vec<RenderLayoutKeyframe>>,
    /// `silence` marks hide-during-silence segments (#4d, Pro).
    #[serde(default)]
    pub source: Option<String>,
}

/// Smart fill screen framing (ADR 024): sampled source→canvas poses. Gaps
/// between windows fall back to the legacy fit/slot placement; preview and
/// both renderers interpolate linearly between keyframes.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanScreenFraming {
    pub windows: Vec<RenderPlanScreenFramingWindow>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanScreenFramingWindow {
    pub start_ms: u64,
    pub end_ms: u64,
    /// `fill` holds the cover crop; `transition` blends between fit and fill
    /// (camera-lane hide transitions).
    pub mode: String,
    pub keyframes: Vec<RenderPlanScreenFramingKeyframe>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanScreenFramingKeyframe {
    pub time_ms: u64,
    /// Source sub-rect shown, normalized to [0, 1]² of the screen recording.
    pub source_x: f64,
    pub source_y: f64,
    pub source_width: f64,
    pub source_height: f64,
    /// Canvas-space destination rect the source sub-rect is drawn into.
    pub dest_x: f64,
    pub dest_y: f64,
    pub dest_width: f64,
    pub dest_height: f64,
}

/// One entry in the middle-band draw order (F3/F4).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanLayerEntry {
    pub kind: String,
    pub id: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderCrop {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Static screen slot a `mode: "split"` camera overlay reserves (ADR 023), in
/// canvas px. Emitted by the TS resolver; absent on older plans, where the
/// legacy 76% slot arithmetic still applies.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanScreenSlot {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanZoomKeyframe {
    pub time_ms: u64,
    pub target: RenderCropFloat,
}

pub use cursor_engine::{
    CubicBezierMotionPlan as RenderPlanZoomMotionPlan,
    CubicBezierMotionPoint as RenderPlanZoomMotionPoint,
    CubicBezierMotionSegment as RenderPlanZoomMotionSegment,
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanZoomSegment {
    pub id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub target: RenderCropFloat,
    #[serde(default = "default_zoom_scale")]
    pub scale: f64,
    #[serde(default = "default_zoom_easing")]
    pub easing: String,
    #[serde(default = "default_transition_ms")]
    pub transition_in_ms: u64,
    #[serde(default = "default_transition_ms")]
    pub transition_out_ms: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_zoom_mode")]
    pub mode: String,
    #[serde(default = "default_zoom_source")]
    pub source: String,
    #[serde(default = "default_zoom_preset")]
    pub preset: String,
    #[serde(default)]
    pub follow_deadzone_percent: Option<f64>,
    #[serde(default)]
    pub follow_smoothing_alpha: Option<f64>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub from_target: Option<RenderCropFloat>,
    #[serde(default)]
    pub from_scale: Option<f64>,
    #[serde(default)]
    pub keyframes: Option<Vec<RenderPlanZoomKeyframe>>,
    #[serde(default)]
    pub motion_plan: Option<RenderPlanZoomMotionPlan>,
    /// `frame` (default) or `loupe`. A loupe segment magnifies inside a lens
    /// and must never be resolved as a frame zoom (`camera::evaluate_zoom_transform`).
    #[serde(default)]
    pub style: Option<String>,
    #[serde(default)]
    pub loupe: Option<RenderLoupe>,
}

/// Glass Loupe presentation (M2 #2). Lengths are canvas pixels except `size`
/// (a fraction of the canvas short edge) and `corner_radius` (a fraction of
/// the lens size).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct RenderLoupe {
    pub shape: String,
    pub size: f64,
    pub corner_radius: f64,
    pub ring_width: f64,
    pub ring_color: String,
    pub ring_opacity: f64,
    /// Inner highlight plus rim refraction; false renders a flat ring.
    pub glass: bool,
    pub shadow_blur: f64,
    pub shadow_opacity: f64,
    /// Reserved: the lens rides the cursor whenever a cursor point resolves on
    /// both renderers; a parked-lens toggle would gate on this. Ignored today.
    pub follow_cursor: bool,
    pub center: Option<RenderPoint>,
    pub offset: Option<RenderPoint>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPoint {
    pub x: f64,
    pub y: f64,
}

impl Default for RenderLoupe {
    fn default() -> Self {
        Self {
            shape: "circle".into(),
            size: 0.34,
            corner_radius: 0.24,
            ring_width: 6.0,
            ring_color: "#ffffff".into(),
            ring_opacity: 0.9,
            glass: true,
            shadow_blur: 36.0,
            shadow_opacity: 0.35,
            follow_cursor: false,
            center: None,
            offset: None,
        }
    }
}

impl RenderLoupe {
    pub fn is_circle(&self) -> bool {
        self.shape == "circle"
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderCropFloat {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

fn default_caption_mode() -> String {
    "burn-in".into()
}

fn default_caption_style() -> String {
    "default".into()
}

fn default_caption_placement() -> String {
    "bottom".into()
}

fn default_caption_margin() -> u64 {
    48
}

fn default_mask_blur_radius() -> f64 {
    24.0
}

fn default_mask_pixel_size() -> u64 {
    12
}

fn default_mask_color() -> String {
    "black".into()
}

fn default_overlay_opacity() -> f64 {
    1.0
}

fn default_overlay_speed() -> f64 {
    1.0
}

fn default_true() -> bool {
    true
}

fn default_overlay_shape() -> String {
    "rectangle".into()
}

fn default_transition_ms() -> u64 {
    400
}

fn default_zoom_scale() -> f64 {
    1.5
}

fn default_zoom_easing() -> String {
    "smooth".into()
}

fn default_zoom_mode() -> String {
    "follow-cursor".into()
}

fn default_zoom_source() -> String {
    "manual".into()
}

fn default_zoom_preset() -> String {
    "product-demo".into()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderPlanAudio {
    pub asset_id: String,
    pub stream_index: Option<i32>,
    pub role: Option<String>,
    #[serde(default)]
    pub muted: bool,
    #[serde(default = "default_audio_volume")]
    pub volume: f64,
    #[serde(default)]
    pub segments: Vec<RenderSegment>,
}

fn default_audio_volume() -> f64 {
    1.0
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExportRange {
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExportSettings {
    #[serde(default = "default_export_preset")]
    pub preset: String,
    #[serde(default = "default_export_codec")]
    pub codec: String,
    #[serde(default = "default_export_encoder")]
    pub encoder: String,
    #[serde(default = "default_export_container")]
    pub container: String,
    /// Output raster tier: `canvas` (default) keeps the composed canvas, any
    /// other tier (720p/1080p/1440p/2160p) scales the delivered frame down to
    /// that short edge. Never upscales, and animated containers keep the
    /// canvas raster because their presets own the scaling.
    #[serde(default = "default_export_resolution")]
    pub resolution: String,
    /// Output frame rate tier: `project` (default) follows the canvas grid;
    /// `24`, `30` and `60` re-grid the whole composition before any pass runs.
    #[serde(default = "default_export_frame_rate")]
    pub frame_rate: String,
    /// ProRes profile for `codec: "prores"`: `proxy`, `lt`, `standard` or
    /// `hq` (default). Ignored by every other codec.
    #[serde(default = "default_prores_profile")]
    pub prores_profile: String,
    #[serde(default = "default_caption_mode")]
    pub caption_mode: String,
    #[serde(default = "default_chapter_mode")]
    pub chapter_mode: String,
    #[serde(default)]
    pub range: Option<ExportRange>,
    #[serde(default)]
    pub keystroke_overlay: Option<KeystrokeOverlay>,
    /// Compositor selection: `auto` (GPU when the plan and adapter allow it,
    /// FFmpeg otherwise), `gpu` (native wgpu compositor, degrades per feature)
    /// or `compatibility` (always FFmpeg). `RECORDFORGE_EXPORT_GPU=0` opts
    /// `auto` out, and repeated GPU failures drop it back for the process.
    #[serde(default = "default_export_renderer")]
    pub renderer: String,
}

/// Keystroke overlay (Pro): keycap badges for modifier-combo presses captured
/// during recording. Style fields mirror `keystrokeOverlaySettingsSchema` in
/// `packages/contracts/src/keystrokes.ts` — the editor preview and this
/// renderer read the same values (WYSIWYG).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeystrokeOverlay {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_keystroke_position")]
    pub position: String,
    #[serde(default = "default_keystroke_theme")]
    pub theme: String,
    #[serde(default = "default_keystroke_scale")]
    pub scale: f64,
    #[serde(default = "default_keystroke_max_stack")]
    pub max_stack: u32,
    #[serde(default = "default_keystroke_hold_ms")]
    pub hold_ms: u64,
    #[serde(default = "default_keystroke_modifier_style")]
    pub modifier_style: String,
}

fn default_keystroke_position() -> String {
    "bottom-center".into()
}
fn default_keystroke_theme() -> String {
    "dark".into()
}
fn default_keystroke_scale() -> f64 {
    1.0
}
fn default_keystroke_max_stack() -> u32 {
    3
}
fn default_keystroke_hold_ms() -> u64 {
    2200
}
fn default_keystroke_modifier_style() -> String {
    "symbols".into()
}

fn default_keystroke_platform_field() -> String {
    "unknown".into()
}

fn default_export_preset() -> String {
    "default-mp4".into()
}

fn default_export_codec() -> String {
    "h264".into()
}

fn default_export_encoder() -> String {
    "auto".into()
}

fn default_export_container() -> String {
    "mp4".into()
}

fn default_export_resolution() -> String {
    "canvas".into()
}

fn default_export_frame_rate() -> String {
    "project".into()
}

fn default_prores_profile() -> String {
    "hq".into()
}

fn default_chapter_mode() -> String {
    "embed".into()
}

fn default_export_renderer() -> String {
    "auto".into()
}

/// Maximum raster an export may emit, driven by the license tier. `None`
/// keeps the canvas size; Free-tier exports pass `FULL_HD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOutputCap {
    pub max_width: u32,
    pub max_height: u32,
}

impl ExportOutputCap {
    pub const FULL_HD: Self = Self {
        max_width: 1920,
        max_height: 1080,
    };
}

/// Fit `width`×`height` inside the cap preserving aspect (even dimensions,
/// minimum 2). With no cap — or a canvas already inside it — the canvas size
/// is returned unchanged so uncapped exports emit byte-identical filters.
pub fn capped_output_dimensions(
    width: u32,
    height: u32,
    cap: Option<ExportOutputCap>,
) -> (u32, u32) {
    let Some(cap) = cap else {
        return (width, height);
    };
    if width <= cap.max_width && height <= cap.max_height {
        return (width, height);
    }
    let scale = (cap.max_width as f64 / width as f64).min(cap.max_height as f64 / height as f64);
    let out_w = ((width as f64 * scale).round() as u32 / 2 * 2).max(2);
    let out_h = ((height as f64 * scale).round() as u32 / 2 * 2).max(2);
    (out_w, out_h)
}

/// Short edge requested by a resolution tier (`None` keeps the canvas).
fn resolution_short_edge(resolution: &str) -> Option<u32> {
    match resolution {
        "720p" => Some(720),
        "1080p" => Some(1080),
        "1440p" => Some(1440),
        "2160p" => Some(2160),
        _ => None,
    }
}

/// Frame rate requested by a frame-rate tier (`None` keeps the canvas grid).
fn requested_frame_rate(frame_rate: &str) -> Option<u32> {
    match frame_rate {
        "24" => Some(24),
        "30" => Some(30),
        "60" => Some(60),
        _ => None,
    }
}

/// Fit a canvas down to a requested short edge, keeping the aspect ratio and
/// even dimensions. Requests at or above the current short edge are no-ops, so
/// a tier can never upscale.
fn resolution_dimensions(width: u32, height: u32, short_edge: Option<u32>) -> (u32, u32) {
    let Some(edge) = short_edge else {
        return (width, height);
    };
    let current = width.min(height).max(1);
    if edge >= current {
        return (width, height);
    }
    let scale = edge as f64 / current as f64;
    let out_w = ((width as f64 * scale).round() as u32 / 2 * 2).max(2);
    let out_h = ((height as f64 * scale).round() as u32 / 2 * 2).max(2);
    (out_w, out_h)
}

/// Delivered raster for an export: the canvas scaled down to the requested
/// resolution tier, then clamped by the license cap (ADR 016). Animated
/// containers keep the canvas raster — their presets own the output scaling.
pub fn export_output_dimensions(
    width: u32,
    height: u32,
    settings: &ExportSettings,
    cap: Option<ExportOutputCap>,
) -> (u32, u32) {
    let (width, height) = if matches!(settings.container.as_str(), "gif" | "webp") {
        (width, height)
    } else {
        resolution_dimensions(width, height, resolution_short_edge(&settings.resolution))
    };
    capped_output_dimensions(width, height, cap)
}

/// Rewrite the plan's canvas frame rate to the requested tier before any pass
/// runs. Every frame grid (decode `fps=`, window spans, zoom pieces, cursor
/// sampling, plates, frame counts) derives from `canvas.fps`, so the whole
/// composition is re-gridded instead of letting the encoder duplicate frames.
fn apply_output_frame_rate(plan: &mut RenderPlan, settings: &ExportSettings) {
    // Animated GIF/WebP exports keep their preset rate — their palette passes
    // hardcode `fps=` per preset, so re-gridding the plan would be dead work.
    if matches!(settings.container.as_str(), "gif" | "webp") {
        return;
    }
    let Some(fps) = requested_frame_rate(&settings.frame_rate) else {
        return;
    };
    if let Some(canvas) = plan.canvas.as_mut() {
        canvas.fps = fps;
    }
}

pub fn escape_ffmetadata_value(val: &str) -> String {
    let mut escaped = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '=' | ';' | '#' | '\\' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            '\n' => {
                escaped.push_str("\\\n");
            }
            '\r' => {}
            _ => escaped.push(ch),
        }
    }
    escaped
}

pub fn generate_ffmetadata(project_name: &str, chapters: &[RenderPlanChapter]) -> String {
    let mut meta = String::from(";FFMETADATA1\n");
    if !project_name.trim().is_empty() {
        meta.push_str(&format!(
            "title={}\n",
            escape_ffmetadata_value(project_name)
        ));
    }
    for chapter in chapters {
        if chapter.end_ms <= chapter.start_ms {
            continue;
        }
        meta.push_str("\n[CHAPTER]\n");
        meta.push_str("TIMEBASE=1/1000\n");
        meta.push_str(&format!("START={}\n", chapter.start_ms));
        meta.push_str(&format!("END={}\n", chapter.end_ms));
        meta.push_str(&format!(
            "title={}\n",
            escape_ffmetadata_value(&chapter.title)
        ));
    }
    meta
}

pub fn generate_youtube_chapters(chapters: &[RenderPlanChapter]) -> String {
    let max_time = chapters.iter().map(|c| c.end_ms).max().unwrap_or(0);
    let force_hours = max_time >= 3_600_000;
    let mut lines = Vec::with_capacity(chapters.len());
    for chapter in chapters {
        let total_seconds = chapter.start_ms / 1000;
        let hours = total_seconds / 3600;
        let minutes = (total_seconds % 3600) / 60;
        let seconds = total_seconds % 60;
        let stamp = if hours > 0 || force_hours {
            format!("{:02}:{:02}:{:02}", hours, minutes, seconds)
        } else {
            format!("{:02}:{:02}", minutes, seconds)
        };
        let sanitized_title = chapter.title.replace(['\r', '\n'], " ");
        lines.push(format!("{} {}", stamp, sanitized_title.trim()));
    }
    lines.join("\n")
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct RenderPlanCursorEffect {
    pub id: String,
    pub asset_id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub enabled: bool,
    pub preset_id: String,
    pub scale: f64,
    pub smoothing: String,
    pub settings: serde_json::Value,
}

/// Render one persisted project request into a validated, atomically published file.
#[allow(clippy::too_many_arguments)]
#[instrument(skip(
    ffmpeg_path,
    ffprobe_path,
    db,
    plan,
    app,
    cancel,
    output_path,
    settings,
    available_encoders
))]
pub fn run_render_plan(
    job_id: &str,
    project_id: &str,
    output_path: &Path,
    mut plan: RenderPlan,
    settings: ExportSettings,
    ffmpeg_path: &Path,
    ffprobe_path: &Path,
    db: Arc<Mutex<rusqlite::Connection>>,
    app: &tauri::AppHandle,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    available_encoders: &[String],
    output_cap: Option<ExportOutputCap>,
) -> Result<Vec<EffectDowngrade>> {
    plan.validate()?;
    if plan.project_id != project_id {
        return Err(
            InternalError::Project("render plan project does not match the job".into()).into(),
        );
    }
    validate_export_settings(&settings, &plan)?;
    // Re-grid the whole composition for the requested frame-rate tier before
    // any duration/frame math runs (decode, windows, plates, encoder).
    apply_output_frame_rate(&mut plan, &settings);
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(InternalError::Media("export cancelled".into()).into());
    }

    let work_dir = {
        let conn = db
            .lock()
            .map_err(|_| InternalError::Storage("database mutex poisoned".into()))?;
        let project = crate::database::projects::get_project(&conn, project_id)?
            .ok_or_else(|| InternalError::Project("export project was not found".into()))?;
        let recording = get_recording(&conn, &project.recording_id)?;
        PathBuf::from(recording.work_dir)
    };
    let policy = crate::path_policy::PathPolicy::new(work_dir.clone(), work_dir.clone());
    // Camera cutout mattes are the only plan-carried absolute paths. They must
    // exist inside the recording work dir; anything else is rejected before a
    // job can read it.
    let work_root = crate::path_policy::canonicalize_path(&work_dir)
        .map_err(|error| InternalError::Storage(format!("resolve project dir: {error}")))?;
    for overlay in &plan.overlays {
        let Some(cutout) = overlay.cutout.as_ref() else {
            continue;
        };
        let Some(matte) = cutout.matte_path.as_deref() else {
            return Err(InternalError::Project(
                "the camera cutout matte is missing; run Camera AI again".into(),
            )
            .into());
        };
        let canonical = crate::path_policy::canonicalize_path(Path::new(matte)).map_err(|_| {
            InternalError::Project("the camera cutout matte is missing; run Camera AI again".into())
        })?;
        if !canonical.starts_with(&work_root) {
            return Err(InternalError::Permissions(
                "camera cutout matte is outside the project".into(),
            )
            .into());
        }
    }
    let loaded = crate::projects::load_project(&work_dir, &policy)?
        .ok_or_else(|| InternalError::Project("project file is required for export".into()))?;
    if loaded.project.id != project_id {
        return Err(InternalError::Project(
            "project identity does not match the export request".into(),
        )
        .into());
    }
    // Keystroke overlay events live in the work dir — attach post-plan so the
    // frontend never touches the session filesystem. Only when enabled: a
    // stale file must not leak badges into an export that opted out.
    if settings
        .keystroke_overlay
        .as_ref()
        .is_some_and(|overlay| overlay.enabled)
    {
        if let Some(file) = crate::capture::keystrokes::load_events(&work_dir) {
            plan.keystrokes = file.events;
            plan.keystroke_platform = file.platform;
        } else {
            plan.keystrokes.clear();
        }
    } else {
        plan.keystrokes.clear();
    }

    let asset_paths = crate::projects::load_asset_path_map(&work_dir)?;
    let managed_paths = managed_export_paths(output_path, &plan);
    if asset_paths.values().any(|asset_path| {
        managed_paths
            .iter()
            .any(|managed_path| paths_refer_to_same_file(asset_path, managed_path))
    }) {
        return Err(InternalError::Permissions(
            "export files cannot overwrite a project asset".into(),
        )
        .into());
    }
    let partial_path = partial_output_path(output_path);
    cleanup_export_files(output_path);
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| InternalError::Storage(format!("create export directory: {error}")))?;
    }
    ensure_export_disk_space(output_path, &plan, &settings)?;

    update_progress(
        &db,
        app,
        job_id,
        0.02,
        "resolving-assets",
        Some("resolving project assets"),
    )?;
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        cleanup_export_files(output_path);
        return Err(InternalError::Media("export cancelled".into()).into());
    }

    // The startup probe covers h264 hardware encoders only (shared with the
    // capture path), so hevc exports verify the vendor's hevc variant with a
    // one-second test encode before committing the job to it.
    let ffmpeg = ffmpeg_path.to_string_lossy().to_string();
    let probe_started = std::time::Instant::now();
    let mut encoder = encoding::resolve_export_encoder(
        &settings.encoder,
        &settings.codec,
        available_encoders,
        |candidate| crate::capture::encoder::probe_encoder(&ffmpeg, candidate.hevc_id()),
    );
    info!(
        project_id = %project_id,
        encoder = encoder.display_name(),
        probe_ms = probe_started.elapsed().as_millis() as u64,
        "selected export encoder"
    );
    // Hardware init can depend on resolution/pixel format, which the generic
    // startup probe does not cover. A two-frame encode at the real geometry
    // catches that now instead of after a whole failed render + software
    // retry.
    if encoder != encoding::ExportEncoder::Software {
        if let Some(canvas) = plan.canvas.as_ref() {
            let (out_w, out_h) =
                export_output_dimensions(canvas.width, canvas.height, &settings, output_cap);
            let preflight_started = std::time::Instant::now();
            if let Err(detail) = encoding::preflight_export_encoder(
                &ffmpeg, &settings, encoder, canvas.fps, out_w, out_h,
            ) {
                warn!(
                    project_id = %project_id,
                    encoder = encoder.display_name(),
                    detail = %detail,
                    "hardware encoder pre-flight failed; using software"
                );
                update_progress(
                    &db,
                    app,
                    job_id,
                    0.04,
                    "rendering",
                    Some("hardware encoder unavailable at this size; using software"),
                )?;
                encoder = encoding::ExportEncoder::Software;
            } else {
                info!(
                    project_id = %project_id,
                    preflight_ms = preflight_started.elapsed().as_millis() as u64,
                    encoder = encoder.display_name(),
                    "export: encoder pre-flight passed"
                );
            }
        }
    }

    // Composition is the primary export workload (0.05..0.96 of the job); FFmpeg reports elapsed time.
    let progress_reporter = {
        let db = Arc::clone(&db);
        let app_handle = app.clone();
        let job = job_id.to_string();
        let last_emit = Arc::new(Mutex::new(None::<std::time::Instant>));
        move |ratio: f64| {
            let mut last = last_emit
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if last.is_some_and(|value| value.elapsed() < Duration::from_millis(250)) {
                return;
            }
            *last = Some(std::time::Instant::now());
            drop(last);
            let progress = 0.05 + ratio.clamp(0.0, 1.0) * 0.91;
            let _ = update_progress(&db, &app_handle, &job, progress, "rendering", None);
        }
    };

    update_progress(
        &db,
        app,
        job_id,
        0.05,
        "rendering",
        Some("compositing timeline tracks"),
    )?;
    let resource_dir = app.path().resource_dir().ok();
    // One probe/plate cache serves both the primary render and the software
    // retry so the fallback does not re-run the same ffprobe/plate work.
    let shared = CompositionShared::new(Some(ffprobe_path));

    let composition_started = std::time::Instant::now();
    let composition = render_timeline_composition_shared(
        &ffmpeg,
        &partial_path,
        &plan,
        project_id,
        &asset_paths,
        &settings,
        encoder,
        cancel.clone(),
        &progress_reporter,
        resource_dir.as_deref(),
        &shared,
        output_cap,
    );
    // A hardware encoder can fail to initialize even after a passing probe
    // (driver capabilities differ by resolution and pixel format), so retry
    // once on software instead of failing the export outright. Cancelled jobs
    // propagate unchanged.
    let outcome = match composition {
        Ok(outcome) => outcome,
        Err(error) => {
            if cancel.load(std::sync::atomic::Ordering::Relaxed)
                || encoder == encoding::ExportEncoder::Software
            {
                cleanup_export_files(output_path);
                return Err(error);
            }
            warn!(
                project_id = %project_id,
                encoder = encoder.display_name(),
                error = %error,
                "hardware export encoder failed; retrying with software"
            );
            let retry_detail = format!(
                "Hardware encoder ({}) failed: {}; retrying with software",
                encoder.display_name(),
                error
            );
            update_progress(&db, app, job_id, 0.05, "rendering", Some(&retry_detail))?;
            let retry_started = std::time::Instant::now();
            let retry = render_timeline_composition_shared(
                &ffmpeg,
                &partial_path,
                &plan,
                project_id,
                &asset_paths,
                &settings,
                encoding::ExportEncoder::Software,
                cancel.clone(),
                &progress_reporter,
                resource_dir.as_deref(),
                &shared,
                output_cap,
            );
            info!(
                project_id = %project_id,
                retry_ms = retry_started.elapsed().as_millis() as u64,
                succeeded = retry.is_ok(),
                "export: software retry finished"
            );
            retry?
        }
    };
    info!(
        project_id = %project_id,
        composition_ms = composition_started.elapsed().as_millis() as u64,
        "export: composition finished"
    );

    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        cleanup_export_files(output_path);
        return Err(InternalError::Media("export cancelled".into()).into());
    }

    if plan.caption_mode == "sidecar" {
        update_progress(
            &db,
            app,
            job_id,
            0.97,
            "captions",
            Some("writing caption sidecar"),
        )?;
        write_caption_sidecar(&partial_path, &plan.captions)?;
    }

    if (plan.chapter_mode == "sidecar" || plan.chapter_mode == "both") && !plan.chapters.is_empty()
    {
        update_progress(
            &db,
            app,
            job_id,
            0.98,
            "chapters",
            Some("writing chapter sidecar"),
        )?;
        let sidecar_path = partial_path.with_extension("chapters.txt");
        let sidecar_content = generate_youtube_chapters(&plan.chapters);
        std::fs::write(&sidecar_path, sidecar_content.as_bytes())
            .map_err(|err| InternalError::Storage(format!("write chapter sidecar: {err}")))?;
    }

    update_progress(
        &db,
        app,
        job_id,
        0.99,
        "validating",
        Some("validating rendered media"),
    )?;
    let output_dims = plan
        .canvas
        .as_ref()
        .map(|canvas| export_output_dimensions(canvas.width, canvas.height, &settings, output_cap));
    let validate_started = std::time::Instant::now();
    validate_export_output_with_dims(
        ffprobe_path,
        &partial_path,
        &plan,
        &settings,
        outcome.has_audio,
        output_dims,
    )?;
    info!(
        project_id = %project_id,
        validate_ms = validate_started.elapsed().as_millis() as u64,
        "export: output validated"
    );
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        cleanup_export_files(output_path);
        return Err(InternalError::Media("export cancelled".into()).into());
    }

    crate::capture::disk::atomic_replace(&partial_path, output_path)?;
    if plan.caption_mode == "sidecar" {
        let partial_sidecar = partial_path.with_extension("srt");
        let final_sidecar = output_path.with_extension("srt");
        if let Err(error) = crate::capture::disk::atomic_replace(&partial_sidecar, &final_sidecar) {
            let _ = std::fs::remove_file(output_path);
            let _ = std::fs::remove_file(&final_sidecar);
            return Err(error);
        }
    }
    if (plan.chapter_mode == "sidecar" || plan.chapter_mode == "both") && !plan.chapters.is_empty()
    {
        let partial_sidecar = partial_path.with_extension("chapters.txt");
        let final_sidecar = output_path.with_extension("chapters.txt");
        if let Err(error) = crate::capture::disk::atomic_replace(&partial_sidecar, &final_sidecar) {
            let _ = std::fs::remove_file(output_path);
            let _ = std::fs::remove_file(&final_sidecar);
            return Err(error);
        }
    }
    info!(project_id = %project_id, "timeline export rendered");
    Ok(outcome.downgrades)
}

// ---------------------------------------------------------------------------
// Dev-only spec harness used by `src/bin/export_harness.rs` (built with
// `--features export-harness`) to drive the real composition entry points
// with a JSON spec — the same serde types `export_timeline` receives — so
// export behavior can be reproduced end-to-end on a dev box without the
// Tauri UI. Not compiled into the app.
// ---------------------------------------------------------------------------

#[cfg(feature = "export-harness")]
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExportHarnessSpec {
    pub plan: RenderPlan,
    pub settings: ExportSettings,
    pub asset_paths: HashMap<String, PathBuf>,
    pub ffmpeg_path: String,
    pub ffprobe_path: String,
    pub output_path: String,
    #[serde(default)]
    pub force_single_pass: bool,
    /// Free-tier raster cap applied at the final filter node, so harness specs
    /// can exercise the same downscale path licensed exports use.
    #[serde(default)]
    pub output_cap: Option<ExportOutputCap>,
    /// Encoder override: `"software"` (default) or a pinned variant —
    /// `"nvenc"`, `"qsv"`, `"amf"`, `"mf"`, `"videotoolbox"`, `"vaapi"` —
    /// used without probing. `"auto"` probes every hardware candidate at
    /// spec-load time and resolves through the normal priority list.
    #[serde(default)]
    pub encoder: Option<String>,
}

/// Resolve the spec's `encoder` override. Pinned hardware variants are trusted
/// verbatim — the harness is a measurement tool, so a failing encoder should
/// fail the render rather than silently fall back to software. `"auto"` has
/// no startup probe list to reuse, so it probes every candidate on demand.
#[cfg(feature = "export-harness")]
fn resolve_harness_encoder(
    request: Option<&str>,
    ffmpeg_path: &str,
    codec: &str,
) -> std::result::Result<encoding::ExportEncoder, String> {
    match request {
        None | Some("software") => Ok(encoding::ExportEncoder::Software),
        Some("nvenc") => Ok(encoding::ExportEncoder::Nvenc),
        Some("qsv") => Ok(encoding::ExportEncoder::Qsv),
        Some("amf") => Ok(encoding::ExportEncoder::Amf),
        Some("mf") => Ok(encoding::ExportEncoder::Mf),
        Some("videotoolbox") => Ok(encoding::ExportEncoder::VideoToolbox),
        Some("vaapi") => Ok(encoding::ExportEncoder::Vaapi),
        Some("auto") => {
            let available: Vec<String> = encoding::HARDWARE_PRIORITY
                .iter()
                .filter(|candidate| {
                    crate::capture::encoder::probe_encoder(ffmpeg_path, candidate.h264_id())
                })
                .map(|candidate| candidate.h264_id().to_string())
                .collect();
            Ok(encoding::resolve_export_encoder(
                "auto",
                codec,
                &available,
                |candidate| {
                    crate::capture::encoder::probe_encoder(ffmpeg_path, candidate.hevc_id())
                },
            ))
        }
        Some(other) => Err(format!("unknown encoder {other:?}")),
    }
}

/// Render a JSON `ExportHarnessSpec` through the real export path.
/// Returns 0 on success, 2 on spec parse failure, 1 on render or output
/// validation failure.
#[cfg(feature = "export-harness")]
pub fn run_export_harness_spec(spec_json: &[u8]) -> i32 {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    let mut spec: ExportHarnessSpec = match serde_json::from_slice(spec_json) {
        Ok(spec) => spec,
        Err(error) => {
            eprintln!("export_harness: spec parse failed: {error}");
            return 2;
        }
    };
    // Mirror `run_render_plan`: the harness drives the renderers directly, so
    // it re-grids the plan for the requested frame-rate tier itself.
    let harness_settings = spec.settings.clone();
    apply_output_frame_rate(&mut spec.plan, &harness_settings);

    let encoder = match resolve_harness_encoder(
        spec.encoder.as_deref(),
        &spec.ffmpeg_path,
        &spec.settings.codec,
    ) {
        Ok(encoder) => encoder,
        Err(error) => {
            eprintln!("export_harness: {error}");
            return 2;
        }
    };
    tracing::info!(
        encoder = encoder.display_name(),
        "export harness: encoder resolved"
    );

    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let on_progress = |ratio: f64| {
        eprintln!("[progress] {:.1}%", ratio.clamp(0.0, 1.0) * 100.0);
    };
    let shared = CompositionShared::new(Some(Path::new(&spec.ffprobe_path)));
    // The harness bypasses `run_render_plan`, so emit the same composition
    // total here — the bench parser expects the field either way.
    let composition_started = std::time::Instant::now();
    // A GPU render is a whole-timeline single pass by construction, so
    // `forceSinglePass` must not bypass it (that entry point is the FFmpeg
    // graph without chunking).
    let result = if spec.force_single_pass && spec.settings.renderer != "gpu" {
        render_composition_window(
            &spec.ffmpeg_path,
            Path::new(&spec.output_path),
            &spec.plan,
            "export-harness",
            &spec.asset_paths,
            &spec.settings,
            encoder,
            cancel,
            None,
            &on_progress,
            None,
            &shared,
            &CompositionWindow::full(&spec.plan),
            &CompositionPass::standalone(),
            spec.output_cap,
        )
    } else {
        render_timeline_composition_shared(
            &spec.ffmpeg_path,
            Path::new(&spec.output_path),
            &spec.plan,
            "export-harness",
            &spec.asset_paths,
            &spec.settings,
            encoder,
            cancel,
            &on_progress,
            None,
            &shared,
            spec.output_cap,
        )
    };

    tracing::info!(
        composition_ms = composition_started.elapsed().as_millis() as u64,
        "export: composition finished"
    );
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            eprintln!("export_harness: render failed: {error}");
            return 1;
        }
    };
    let harness_dims = spec.plan.canvas.as_ref().map(|canvas| {
        export_output_dimensions(canvas.width, canvas.height, &spec.settings, spec.output_cap)
    });
    if let Err(error) = validate_export_output_with_dims(
        Path::new(&spec.ffprobe_path),
        Path::new(&spec.output_path),
        &spec.plan,
        &spec.settings,
        outcome.has_audio,
        harness_dims,
    ) {
        eprintln!("export_harness: output validation failed: {error}");
        return 1;
    }
    0
}

/// Returns a source size shared by every screen segment, or `None` when the
/// segments are missing dimensions or have mixed source sizes.
fn common_screen_source(
    segments: &[RenderSegment],
    asset_paths: &HashMap<String, PathBuf>,
    probe: &ProbeCache,
) -> Option<(u32, u32)> {
    let mut common: Option<(u32, u32)> = None;
    for segment in segments {
        let dimensions = if let (Some(w), Some(h)) = (segment.source_width, segment.source_height) {
            Some((w, h))
        } else if let Some(path) = asset_paths.get(&segment.asset_id) {
            match probe.metadata(path, &segment.asset_id) {
                Some(Ok(metadata)) => match (metadata.width, metadata.height) {
                    (Some(w), Some(h)) => Some((w as u32, h as u32)),
                    _ => None,
                },
                _ => None,
            }
        } else {
            None
        };

        let (width, height) = dimensions?;
        match common {
            None => common = Some((width, height)),
            Some((w, h)) if w == width && h == height => {}
            _ => return None,
        }
    }
    common
}

/// True when a camera overlay uses the side-by-side layout. ADR 023 plans mark
/// it explicitly via `mode: "split"`; the preset check keeps older plans —
/// which carry `preset: "side-by-side"` but no mode — working unchanged.
/// `visible` overlays only: a hidden clip never drives the layout.
fn overlay_is_side_by_side(overlay: &RenderPlanOverlay) -> bool {
    overlay.visible
        && (overlay.mode.as_deref() == Some("split")
            || overlay.preset.as_deref() == Some("side-by-side"))
}

/// Merge `[start_ms, end_ms)` windows, sorted by start. Unlike
/// `plate_enable_expr` this never collapses dense windows into one wide span —
/// layout switching must follow the exact overlay edges, not a widened union.
fn merge_ms_windows(windows: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    let mut windows: Vec<(u64, u64)> = windows
        .into_iter()
        .filter(|(start, end)| end > start)
        .collect();
    windows.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(windows.len());
    for (start, end) in windows {
        match merged.last_mut() {
            Some((_, prev_end)) if start <= *prev_end => *prev_end = (*prev_end).max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Corner radius as a fraction of the frame's shorter side (ADR 023). Plans
/// carry px radii resolved by the TS frame resolver; this constant remains
/// only as the fallback for older plans whose overlays lack `radius`.
pub(crate) const CAMERA_CORNER_RADIUS_FRACTION: f64 = 0.12;

/// Resolved camera corner radius for a `rounded` shape (ADR 023): the plan's
/// px radius is authoritative — clamped to the frame half-extent, no floor.
/// Plans without `radius` keep the legacy fraction with its 4px floor.
pub(crate) fn camera_corner_radius(radius: Option<f64>, width: f64, height: f64) -> f32 {
    let short = width.min(height);
    radius
        .map(|value| value.clamp(0.0, short / 2.0) as f32)
        .unwrap_or_else(|| (short * CAMERA_CORNER_RADIUS_FRACTION).max(4.0) as f32)
}

/// Corner radius for a `rounded` alpha mask, in mask px. Animated layouts
/// derive the ratio from the largest pose so a fullscreen beat keeps its
/// corner geometry proportional after the stretch; otherwise the plan's
/// `overlay.radius` supplies the ratio — plan radii are authoritative, so no
/// 4px floor. The fraction constant is the old-plan last resort.
fn camera_mask_radius(
    pose: &[RenderLayoutKeyframe],
    rect_varies: bool,
    overlay: &RenderPlanOverlay,
    mask_w: u32,
    mask_h: u32,
) -> f32 {
    let plan_ratio = pose
        .iter()
        .max_by(|a, b| {
            (a.width * a.height)
                .partial_cmp(&(b.width * b.height))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .filter(|_| rect_varies)
        .map(|keyframe| {
            let shortest = keyframe.width.min(keyframe.height);
            if shortest > 1.0 {
                keyframe.radius / shortest
            } else {
                0.0
            }
        })
        .filter(|value| *value > 0.0)
        .or_else(|| {
            overlay
                .radius
                .map(|radius| radius / overlay.width.min(overlay.height).max(1.0))
        });
    let mask_short = mask_w.min(mask_h) as f64;
    match plan_ratio {
        Some(ratio) => (mask_short * ratio).clamp(0.0, mask_short / 2.0) as f32,
        None => (mask_short * CAMERA_CORNER_RADIUS_FRACTION).max(4.0) as f32,
    }
}

/// Screen share of the legacy side-by-side slot, used only when a plan
/// carries no explicit `overlay.screen` (pre-ADR-023 plans).
const SIDE_BY_SIDE_SCREEN_RATIO: f64 = 0.76;

/// The screen slot today's side-by-side arithmetic produces, in canvas px.
/// Kept verbatim — including the unrounded slot origin — so plans without
/// `overlay.screen` render bit-identically to before.
fn legacy_side_by_side_slot(canvas: &cursor::RenderCanvas) -> (f64, f64, f64, f64) {
    let padding = canvas.padding as f64;
    let content_width = (canvas.width as f64 - padding * 2.0).max(1.0);
    let content_height = (canvas.height as f64 - padding * 2.0).max(1.0);
    // Video dimensions and coordinates must be even integers for YUV420 chroma
    // alignment and hardware encoder macroblock requirements.
    let target_w =
        ((content_width * SIDE_BY_SIDE_SCREEN_RATIO).round() as u32 / 2 * 2).max(2) as f64;
    let target_h = (((target_w / canvas.width as f64) * canvas.height as f64).round() as u32 / 2
        * 2)
    .max(2) as f64;
    (
        padding,
        padding + (content_height - target_h) / 2.0,
        target_w,
        target_h,
    )
}

/// Fit the screen stream into `sbs_slot` (`Some((x, y, w, h))` in canvas px)
/// or across the whole content area when `None`. The slot is the plan's
/// explicit `overlay.screen` or the legacy 76% target box — the fit itself is
/// shared: letterbox the source inside the slot, even-rounded for YUV420.
fn video_screen_rect(
    canvas: &cursor::RenderCanvas,
    source: Option<(u32, u32)>,
    sbs_slot: Option<(f64, f64, f64, f64)>,
) -> (f64, f64, f64, f64) {
    let padding = canvas.padding as f64;
    let content_width = (canvas.width as f64 - padding * 2.0).max(1.0);
    let content_height = (canvas.height as f64 - padding * 2.0).max(1.0);
    let position_y = if canvas.aspect_ratio.as_deref() == Some("16:9") {
        0.5
    } else {
        canvas.video_position_y.unwrap_or(0.5).clamp(0.0, 1.0)
    };
    if let Some((slot_x, slot_y, slot_w, slot_h)) = sbs_slot {
        let (source_w, source_h) = match source {
            Some((w, h)) => (w as f64, h as f64),
            None => (slot_w, slot_h),
        };
        let fit_scale = (slot_w / source_w).min(slot_h / source_h);
        // Video dimensions and coordinates must be even integers for YUV420 chroma alignment
        // and hardware encoder macroblock requirements.
        let fit_width = ((source_w * fit_scale).round() as u32 / 2 * 2).max(2) as f64;
        let fit_height = ((source_h * fit_scale).round() as u32 / 2 * 2).max(2) as f64;
        let x = (((slot_x + (slot_w - fit_width) / 2.0).round() as u32 / 2 * 2) as f64)
            .min(canvas.width as f64);
        let y = (((slot_y + (slot_h - fit_height) * position_y).round() as u32 / 2 * 2) as f64)
            .min(canvas.height as f64);
        (x, y, fit_width, fit_height)
    } else {
        let (source_w, source_h) = match source {
            Some((w, h)) => (w as f64, h as f64),
            None => (content_width, content_height),
        };
        let fit_scale = (content_width / source_w).min(content_height / source_h);
        // Video dimensions and coordinates must be even integers for YUV420 chroma alignment
        // and hardware encoder macroblock requirements.
        let fit_width = ((source_w * fit_scale).round() as u32 / 2 * 2).max(2) as f64;
        let fit_height = ((source_h * fit_scale).round() as u32 / 2 * 2).max(2) as f64;
        let x = (((padding + (content_width - fit_width) / 2.0).round() as u32 / 2 * 2) as f64)
            .min(canvas.width as f64);
        let y = (((padding + (content_height - fit_height) * position_y).round() as u32 / 2 * 2)
            as f64)
            .min(canvas.height as f64);
        (x, y, fit_width, fit_height)
    }
}

/// The camera-layout lane (#5): flattened, time-sorted camera keyframes across
/// every layout window. Mirrors `gpu::camera_layout_pose` — the pose track the
/// compositor evaluates per frame — so both renderers interpolate identically.
fn camera_layout_pose(plan: &RenderPlan) -> Vec<RenderLayoutKeyframe> {
    let mut keyframes: Vec<RenderLayoutKeyframe> = plan
        .camera_layouts
        .iter()
        .flat_map(|layout| layout.camera.iter().cloned())
        .collect();
    keyframes.sort_by_key(|keyframe| keyframe.time_ms);
    keyframes
}

/// Layout keyframes arrive sampled at 80 ms; a long window can therefore carry
/// hundreds of points. `eval=frame` expressions are trees — one `if(lt(t,...))`
/// branch per segment — so dense tracks are decimated to a bounded count while
/// keeping both endpoints. Dropped points sit on the linear interpolation
/// between kept neighbours, which is the same curve the compositor renders.
const LAYOUT_EXPR_MAX_KEYFRAMES: usize = 96;

fn decimate_layout_keyframes(
    keyframes: &[RenderLayoutKeyframe],
    max_keyframes: usize,
) -> Vec<RenderLayoutKeyframe> {
    if keyframes.len() <= max_keyframes {
        return keyframes.to_vec();
    }
    let keep = max_keyframes.max(2);
    let step = (keyframes.len() - 1) as f64 / (keep - 1) as f64;
    (0..keep)
        .map(|index| keyframes[((index as f64) * step).round() as usize].clone())
        .collect()
}

/// Nested `if(lt(t,K),…)` expression evaluating one pose field as a piecewise
/// linear signal over sorted keyframes — the expression-level equivalent of
/// the compositor's `pose_at` inner loop. Below the first keyframe the inner
/// chain yields the first lerp segment; callers gate the span externally.
/// `time_var` is the filter's timestamp variable: `t` for scale/overlay,
/// `T` for geq.
fn layout_lerp_expr(
    keyframes: &[RenderLayoutKeyframe],
    field: impl Fn(&RenderLayoutKeyframe) -> f64,
    time_var: &str,
) -> String {
    let last = keyframes.last().expect("lerp chain needs keyframes");
    let mut expr = format!("{:.4}", field(last));
    for pair in keyframes.windows(2).rev() {
        let (from, to) = (&pair[0], &pair[1]);
        let span_s = (to.time_ms - from.time_ms).max(1) as f64 / 1000.0;
        let slope = (field(to) - field(from)) / span_s;
        expr = format!(
            "if(lt({time_var},{}),{:.4}+({:.6})*({time_var}-{}),{expr})",
            seconds(to.time_ms),
            field(from),
            slope,
            seconds(from.time_ms),
        );
    }
    expr
}

/// Camera-pose field expression matching `gpu::pose_at`: inside the flattened
/// span the keyframes interpolate; outside it the base transform resumes. Note
/// the whole flattened track interpolates — a gap between two layout windows
/// eases from the first window's exit pose to the second's entry pose.
fn camera_pose_expr(
    pose: &[RenderLayoutKeyframe],
    field: impl Fn(&RenderLayoutKeyframe) -> f64,
    base: f64,
    time_var: &str,
) -> String {
    let (first, last) = (
        pose.first().expect("pose needs keyframes"),
        pose.last().expect("pose needs keyframes"),
    );
    format!(
        "if(between({time_var},{},{}),{},{:.4})",
        seconds(first.time_ms),
        seconds(last.time_ms),
        layout_lerp_expr(pose, field, time_var),
        base,
    )
}

/// Screen-rect field expression matching `gpu::screen_layout_rect_at`: the
/// last window containing `t` wins, its screen keyframes interpolate inside
/// their own span, and every other frame falls back to `default_expr` (the
/// overlay side-by-side slot or the base rect).
fn screen_layout_expr(
    layouts: &[&RenderPlanCameraLayout],
    field: impl Fn(&RenderLayoutKeyframe) -> f64 + Copy,
    default_expr: &str,
    time_var: &str,
) -> String {
    // Forward iteration nests each successive window *outside* the previous
    // ones, so the last overlapping window evaluates first — matching the
    // `rfind` the compositor uses to pick the active layout.
    let mut expr = default_expr.to_string();
    for layout in layouts.iter() {
        let Some(keyframes) = layout.screen.as_ref().filter(|k| !k.is_empty()) else {
            continue;
        };
        let (first, last) = (keyframes[0].time_ms, keyframes[keyframes.len() - 1].time_ms);
        let inner = format!(
            "if(between({time_var},{},{}),{},{})",
            seconds(first),
            seconds(last),
            layout_lerp_expr(keyframes, field, time_var),
            default_expr,
        );
        expr = format!(
            "if(gte({time_var},{})*lt({time_var},{}),{},{})",
            seconds(layout.start_ms),
            seconds(layout.end_ms),
            inner,
            expr,
        );
    }
    expr
}

/// Force an eval=frame width/height expression onto the even grid YUV420
/// chroma needs, never below 2 px.
fn even_layout_expr(expr: &str) -> String {
    format!("max(2,floor(({expr})/2)*2)")
}

/// The rect the screen rests at inside a layout window — evaluated at the
/// window midpoint so it always lands in the post-transition hold, which is
/// where the baked shadow plate needs to sit.
fn layout_rest_screen_rect(layout: &RenderPlanCameraLayout) -> Option<(f64, f64, f64, f64)> {
    let keyframes = layout.screen.as_ref()?;
    let mid = (layout.start_ms + layout.end_ms) / 2;
    screen_pose_rect_at(keyframes, mid as f64)
}

/// Interpolate a screen keyframe track at `time_ms`; `None` outside the span
/// (mirrors `gpu::screen_layout_rect_at`'s miss, which falls back to the base
/// rect).
fn screen_pose_rect_at(
    keyframes: &[RenderLayoutKeyframe],
    time_ms: f64,
) -> Option<(f64, f64, f64, f64)> {
    let first = keyframes.first()?;
    let last = keyframes.last()?;
    if time_ms < first.time_ms as f64 || time_ms > last.time_ms as f64 {
        return None;
    }
    let mut previous = first;
    for keyframe in keyframes {
        if (keyframe.time_ms as f64) > time_ms {
            let span = (keyframe.time_ms - previous.time_ms).max(1) as f64;
            let t = ((time_ms - previous.time_ms as f64) / span).clamp(0.0, 1.0);
            let mix = |from: f64, to: f64| from + (to - from) * t;
            return Some((
                mix(previous.x, keyframe.x),
                mix(previous.y, keyframe.y),
                mix(previous.width, keyframe.width),
                mix(previous.height, keyframe.height),
            ));
        }
        previous = keyframe;
    }
    Some((last.x, last.y, last.width, last.height))
}

/// Compose screen, manual zoom, camera overlays, canvas framing, cursor
/// telemetry, overlay items, and semantic audio tracks in one FFmpeg graph.
/// The generated layers are rendered frame by frame in Rust and streamed over
/// stdin as a rawvideo input — packed side by side when cursor and overlay
/// items coexist so the graph can composite each at its own stack position —
/// keeping the whole export a single encode. Keeping the graph here makes the
/// export path authoritative for every control exposed by the editor.
// Tests drive this entry point directly; production callers hold a
// `CompositionShared` and use `render_timeline_composition_shared`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn render_timeline_composition(
    ffmpeg_path: &str,
    output_path: &Path,
    plan: &RenderPlan,
    project_id: &str,
    asset_paths: &HashMap<String, PathBuf>,
    settings: &ExportSettings,
    encoder: encoding::ExportEncoder,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    on_progress: &(dyn Fn(f64) + Sync),
    resource_dir: Option<&Path>,
    ffprobe_path: Option<&Path>,
) -> Result<RenderOutcome> {
    let shared = CompositionShared::new(ffprobe_path);
    render_timeline_composition_shared(
        ffmpeg_path,
        output_path,
        plan,
        project_id,
        asset_paths,
        settings,
        encoder,
        cancel,
        on_progress,
        resource_dir,
        &shared,
        None,
    )
}

/// `render_timeline_composition` with caller-owned per-export state so all
/// passes of one export (chunks, hardware→software retry) share probe results
/// and generated plates.
#[allow(clippy::too_many_arguments)]
fn render_timeline_composition_shared(
    ffmpeg_path: &str,
    output_path: &Path,
    plan: &RenderPlan,
    project_id: &str,
    asset_paths: &HashMap<String, PathBuf>,
    settings: &ExportSettings,
    encoder: encoding::ExportEncoder,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    on_progress: &(dyn Fn(f64) + Sync),
    resource_dir: Option<&Path>,
    shared: &CompositionShared,
    output_cap: Option<ExportOutputCap>,
) -> Result<RenderOutcome> {
    // The native compositor is a whole-timeline single pass: it decodes with
    // one FFmpeg sidecar and encodes with another, so neither the chunked
    // scheduler nor the filter graph applies. Unsupported plans and runtime
    // failures (device loss, adapter trouble) fall through to the
    // compatibility renderer below.
    let renderer = gpu::resolve_renderer(&settings.renderer, plan, settings, shared, asset_paths);
    // Why the compatibility renderer runs when the plan asked for GPU: carried
    // onto the job's render notes so a simplified export names the renderer
    // change, not just the effects it dropped.
    let mut compat_reason = renderer.reason.clone();
    match renderer.renderer {
        gpu::ExportRenderer::Gpu => {
            info!(
                project_id,
                renderer = renderer.renderer.label(),
                "export: renderer selected"
            );
            match gpu::render_timeline_on_gpu(
                ffmpeg_path,
                output_path,
                plan,
                project_id,
                asset_paths,
                settings,
                encoder,
                Arc::clone(&cancel),
                on_progress,
                resource_dir,
                shared,
                output_cap,
            ) {
                Ok(outcome) => {
                    gpu::note_gpu_success();
                    return Ok(outcome.with_downgrades(gpu::effect_support(
                        plan,
                        settings,
                        gpu::ExportRenderer::Gpu,
                    )));
                }
                Err(error) => {
                    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        return Err(error);
                    }
                    gpu::note_gpu_failure();
                    warn!(
                        project_id,
                        error = %error,
                        "export: GPU render failed; retrying on the compatibility renderer"
                    );
                    // The raw error stays in the warn log; the note is a
                    // path-free sentence safe to persist on the job.
                    compat_reason = Some("a GPU render attempt failed (see diagnostics)".into());
                    let _ = std::fs::remove_file(output_path);
                }
            }
        }
        gpu::ExportRenderer::Compatibility => {
            if let Some(reason) = renderer.reason.as_deref() {
                info!(
                    project_id,
                    reason, "export: compatibility renderer selected"
                );
            }
        }
    }

    // Everything below renders on the compatibility path (selected up front,
    // gated by `plan_limitations`, or after a runtime GPU failure). Report the
    // effects that path cannot deliver at full quality.
    let compat_downgrades = compat_render_notes(plan, settings, compat_reason);
    if should_render_chunked(plan, settings) && chunk_temp_space_ok(plan, settings) {
        let outcome = render_timeline_chunked(
            ffmpeg_path,
            output_path,
            plan,
            project_id,
            asset_paths,
            settings,
            encoder,
            cancel,
            on_progress,
            resource_dir,
            shared,
            output_cap,
        )?;
        return Ok(outcome.with_downgrades(compat_downgrades));
    }
    let outcome = render_composition_window(
        ffmpeg_path,
        output_path,
        plan,
        project_id,
        asset_paths,
        settings,
        encoder,
        cancel,
        None,
        on_progress,
        resource_dir,
        shared,
        &CompositionWindow::full(plan),
        &CompositionPass::standalone(),
        output_cap,
    )?;
    Ok(outcome.with_downgrades(compat_downgrades))
}

/// Downgrade list for a compatibility-rendered export: the per-effect notes,
/// prefixed with why the GPU compositor did not run when the plan asked for
/// it. A clean compatibility render (explicit preference, or `auto` on a plan
/// with nothing to drop) leaves the list untouched — the renderer change only
/// matters when it cost the export an effect.
fn compat_render_notes(
    plan: &RenderPlan,
    settings: &ExportSettings,
    renderer_reason: Option<String>,
) -> Vec<EffectDowngrade> {
    let mut notes = gpu::effect_support(plan, settings, gpu::ExportRenderer::Compatibility);
    if let Some(reason) = renderer_reason.filter(|_| !notes.is_empty()) {
        notes.insert(
            0,
            EffectDowngrade {
                effect: "renderer".into(),
                reason: format!("Rendered on the FFmpeg compatibility renderer — {reason}"),
            },
        );
    }
    notes
}

/// Output-time window one composition pass renders, in absolute timeline
/// coordinates. A full render uses `CompositionWindow::full` — `start_s` = 0
/// keeps every generated filter identical to an unchunked export. Chunked
/// passes shift the composed stream by `start_s`, so `between(t,…)`, zoompan
/// `it`, timed camera `setpts` offsets and libass cue times all evaluate in
/// absolute timeline seconds.
pub(crate) struct CompositionWindow {
    /// Absolute index of the first frame this pass emits (0 for a full pass).
    first_frame: u64,
    /// Number of CFR frames this pass emits.
    frame_count: u64,
    /// Absolute output time of `first_frame`, seconds.
    start_s: f64,
    /// Absolute output time of `first_frame + frame_count`, seconds.
    end_s: f64,
    /// Stream length for `-t` and progress reporting, ms.
    duration_ms: u64,
}

impl CompositionWindow {
    fn full(plan: &RenderPlan) -> Self {
        let fps = plan
            .canvas
            .as_ref()
            .map(|canvas| canvas.fps)
            .unwrap_or(1)
            .max(1) as u64;
        let frame_count = plan
            .duration_ms
            .saturating_mul(fps)
            .saturating_add(999)
            .checked_div(1000)
            .unwrap_or(1)
            .max(1);
        Self {
            first_frame: 0,
            frame_count,
            start_s: 0.0,
            end_s: plan.duration_ms as f64 / 1000.0,
            duration_ms: plan.duration_ms,
        }
    }

    fn from_frames(first_frame: u64, frame_count: u64, fps: u64) -> Self {
        let start_s = first_frame as f64 / fps as f64;
        let end_s = (first_frame + frame_count) as f64 / fps as f64;
        Self {
            first_frame,
            frame_count,
            start_s,
            end_s,
            duration_ms: ((end_s - start_s) * 1000.0).round() as u64,
        }
    }

    fn start_ms(&self) -> f64 {
        self.start_s * 1000.0
    }

    fn end_ms(&self) -> f64 {
        self.end_s * 1000.0
    }
}

/// Per-pass switches for `render_composition_window`. `standalone` emits a
/// finished deliverable (chapter mapping + faststart); chunk passes write
/// intermediate slices and let the mux stage own both. `include_audio`
/// controls the audio graph — chunk passes stay video-only because the mux
/// splices in one continuous audio render, which also avoids per-chunk AAC
/// priming at the seams.
struct CompositionPass {
    standalone: bool,
    include_audio: bool,
    /// Share of the machine the overlay producer may use (see CursorFramePlan).
    plate_divisor: usize,
    /// Filter-graph/encoder thread cap; 0 leaves FFmpeg's default (standalone
    /// passes). Chunk passes cap threads so `workers` parallel FFmpeg
    /// processes share the machine instead of oversubscribing it.
    threads: usize,
}

impl CompositionPass {
    fn standalone() -> Self {
        Self {
            standalone: true,
            include_audio: true,
            plate_divisor: 1,
            threads: 0,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_composition_window(
    ffmpeg_path: &str,
    output_path: &Path,
    plan: &RenderPlan,
    project_id: &str,
    asset_paths: &HashMap<String, PathBuf>,
    settings: &ExportSettings,
    encoder: encoding::ExportEncoder,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    halt: Option<&Arc<std::sync::atomic::AtomicBool>>,
    on_progress: &(dyn Fn(f64) + Sync),
    resource_dir: Option<&Path>,
    shared: &CompositionShared,
    window: &CompositionWindow,
    pass: &CompositionPass,
    output_cap: Option<ExportOutputCap>,
) -> Result<RenderOutcome> {
    if plan.segments.is_empty() {
        return Err(InternalError::Media("timeline has no video segments".into()).into());
    }
    captions::validate_captions(&plan.captions)?;
    let video_duration_ms = plan
        .segments
        .iter()
        .map(|segment| segment.output_end_ms)
        .max()
        .unwrap_or(0);
    if plan
        .captions
        .iter()
        .any(|caption| caption.end_ms > video_duration_ms)
    {
        return Err(
            InternalError::Media("caption extends beyond the rendered timeline".into()).into(),
        );
    }
    if plan
        .masks
        .iter()
        .any(|mask| mask.end_ms > video_duration_ms)
    {
        return Err(InternalError::Media(
            "privacy mask extends beyond the rendered timeline".into(),
        )
        .into());
    }
    let canvas = plan
        .canvas
        .as_ref()
        .ok_or_else(|| InternalError::Media("timeline has no render canvas".into()))?;
    validate_canvas(canvas)?;
    // Side-by-side layout follows the overlay's timeline windows, matching
    // preview: when the camera clip is absent (deleted or not yet started) the
    // screen expands over the freed slot. Computing it once for the whole
    // render leaves a dead static region wherever the camera was removed.
    let sbs_windows = merge_ms_windows(
        plan.overlays
            .iter()
            .filter(|overlay| overlay_is_side_by_side(overlay))
            .map(|overlay| (overlay.output_start_ms, overlay.output_end_ms))
            .collect(),
    );
    let uniform_sbs =
        sbs_windows.len() == 1 && sbs_windows[0].0 == 0 && sbs_windows[0].1 >= plan.duration_ms;
    let overlay_sbs_varies = !sbs_windows.is_empty() && !uniform_sbs;
    let is_side_by_side = uniform_sbs;
    // Absolute-time expression evaluating to true inside side-by-side windows;
    // every timestamped construct in the graph (scale/overlay eval=frame,
    // gated shadow plate) shares this one gate.
    let sbs_expr = if overlay_sbs_varies {
        sbs_windows
            .iter()
            .map(|(start, end)| format!("between(t,{},{})", seconds(*start), seconds(*end)))
            .collect::<Vec<_>>()
            .join("+")
    } else {
        String::new()
    };

    let screen_source = common_screen_source(&plan.segments, asset_paths, &shared.probe);
    let full_screen_rect = video_screen_rect(canvas, screen_source, None);
    // The plan's explicit screen slot wins (ADR 023); plans without one keep
    // the legacy 76% target box so their output is unchanged.
    let sbs_slot = plan
        .overlays
        .iter()
        .find(|overlay| overlay_is_side_by_side(overlay))
        .and_then(|overlay| overlay.screen)
        .map(|slot| (slot.x, slot.y, slot.width, slot.height))
        .unwrap_or_else(|| legacy_side_by_side_slot(canvas));
    // `screen_*` is the fitted stream's base geometry: the side-by-side rect
    // when the layout is uniformly so, otherwise the full rect — for a
    // varying layout the stream is rendered at the larger full geometry and
    // eval-scaled down inside side-by-side windows.
    let (screen_x, screen_y, screen_w, screen_h) = if uniform_sbs {
        video_screen_rect(canvas, screen_source, Some(sbs_slot))
    } else {
        full_screen_rect
    };
    let sbs_screen_rect = if overlay_sbs_varies {
        Some(video_screen_rect(canvas, screen_source, Some(sbs_slot)))
    } else {
        None
    };

    // Camera-layout lane (#5): a window whose screen keyframes leave the base
    // rect animates the fitted stream every frame, joining the overlay
    // side-by-side switch in `layout_varies` — the flag that drops the static
    // canvas border/corner plates and vetoes the direct-pad fast path.
    // Constant keyframes (e.g. a PiP-only layout whose screen lane emits the
    // base rect) move nothing, so they keep the border and the fast path.
    let base_rect = (screen_x, screen_y, screen_w, screen_h);
    let layout_screen_windows: Vec<&RenderPlanCameraLayout> = plan
        .camera_layouts
        .iter()
        .filter(|layout| {
            (layout.end_ms as f64) > window.start_ms()
                && (layout.start_ms as f64) < window.end_ms()
                && layout.screen.as_ref().is_some_and(|keyframes| {
                    keyframes.len() > 1
                        && keyframes.iter().any(|keyframe| {
                            let first = &keyframes[0];
                            let differs =
                                |a: &RenderLayoutKeyframe, x: f64, y: f64, w: f64, h: f64| {
                                    (a.x - x).abs() > 0.5
                                        || (a.y - y).abs() > 0.5
                                        || (a.width - w).abs() > 0.5
                                        || (a.height - h).abs() > 0.5
                                };
                            differs(keyframe, first.x, first.y, first.width, first.height)
                                || differs(
                                    keyframe,
                                    base_rect.0,
                                    base_rect.1,
                                    base_rect.2,
                                    base_rect.3,
                                )
                        })
                })
        })
        .collect();
    let layout_varies = overlay_sbs_varies || !layout_screen_windows.is_empty();

    let mut temp_mask_guards = Vec::new();
    let mut temp_dir_guards: Vec<TempExportDir> = Vec::new();
    let win_start_ms = window.start_ms();
    let win_end_ms = window.end_ms();

    // Smart fill (ADR 024): the compatibility renderer consumes the plan's
    // framing windows for passes with a static base screen geometry. Uniform
    // full-canvas fill passes render on a canvas-sized framed plate and reuse
    // the existing full-frame branches; mixed passes (fit gaps, lane
    // transitions, split-slot fills) compose the framed screen per frame onto
    // the background.
    let loupe_in_window = loupe::loupe_segments(&plan.zoom_segments)
        .iter()
        .any(|segment| {
            (segment.end_ms as f64) > win_start_ms && (segment.start_ms as f64) < win_end_ms
        });
    let framing_overlaps_pass = plan.screen_framing.as_ref().is_some_and(|framing| {
        framing.windows.iter().any(|window| {
            (window.end_ms as f64) > win_start_ms && (window.start_ms as f64) < win_end_ms
        })
    });
    let mut framing_track =
        if framing_overlaps_pass && screen_source.is_some() && !layout_varies && !is_side_by_side {
            plan.screen_framing
                .as_ref()
                .map(|framing| screen_framing::ScreenFramingTrack {
                    framing: framing.clone(),
                    fit_rect: full_screen_rect,
                })
        } else {
            None
        };
    let framing_uniform_fill = framing_track.as_ref().is_some_and(|track| {
        (0..window.frame_count).all(|frame| {
            let time_ms = cursor::frame_time_ms(window.first_frame + frame, canvas.fps.max(1));
            track.pose_covers_canvas(
                &track.pose_at(time_ms),
                canvas.width as f64,
                canvas.height as f64,
            )
        })
    });
    let mut framing_mixed = framing_track.is_some() && !framing_uniform_fill;
    // The compat loupe samples the fitted screen plate; a mixed framing pass
    // has no fixed plate to sample, so fall back to the legacy fit there.
    if framing_mixed && loupe_in_window {
        framing_track = None;
        framing_mixed = false;
    }
    // Uniform full-canvas fill: the framed plate spans the canvas, so every
    // downstream stage sees a canvas-sized screen rect.
    let (screen_x, screen_y, screen_w, screen_h) = if framing_uniform_fill {
        (0.0, 0.0, canvas.width as f64, canvas.height as f64)
    } else {
        (screen_x, screen_y, screen_w, screen_h)
    };
    let base_rect = (screen_x, screen_y, screen_w, screen_h);

    // Per-pass source planning: each intersecting segment becomes a
    // `SourceRequest` already cut to the window, and `plan_segment_inputs`
    // coalesces forward-adjacent requests on the same asset into one
    // `-ss`-seeked input so a chunk pass never decodes the whole file.
    let mut segment_jobs: Vec<SegmentJob> = Vec::new();
    let mut segment_requests: Vec<SourceRequest> = Vec::new();
    for (index, segment) in plan.segments.iter().enumerate() {
        let segment_start = segment.output_start_ms as f64;
        let segment_end = segment.output_end_ms as f64;
        let clamped_start = segment_start.clamp(win_start_ms, win_end_ms);
        let clamped_end = segment_end.clamp(win_start_ms, win_end_ms);
        if clamped_end <= clamped_start {
            continue;
        }
        let cut_in_s = (clamped_start - segment_start) / 1000.0;
        // A mid-segment cut re-anchors the sub-clip to the cut offset instead
        // of zero so the fps resampler lands on the same absolute frame grid
        // the unchunked render produces — chunk seams stay sample-identical.
        // When the video stream starts late (B-frame delay) that first frame
        // sits at `video_delay_s`, so a mid-segment cut aims past the delay.
        let video_delay_s = asset_paths
            .get(&segment.asset_id)
            .map(|path| shared.probe.video_start_delay_s(path, &segment.asset_id))
            .unwrap_or(0.0);
        let source_in_s =
            corrected_source_in_s(segment.source_in_ms, cut_in_s, segment.speed, video_delay_s);
        // The exclusive trim end must keep every source frame that maps to
        // an output inside the window: the stream's first frame sits
        // `delay_s` into the file (B-frame start offset) and the resample
        // anchor can overshoot the target by up to one source frame — both
        // push the last needed frame past the naive end, and the chain's
        // tpad would silently clone the last frame over the gap instead.
        // Extra frames past the need are dropped by the trailing
        // trim=duration anyway. Capping at the segment's raw source end
        // keeps a window ending on the segment boundary identical to the
        // single pass.
        let base_s = segment.source_in_ms as f64 / 1000.0;
        let delay_s = (video_delay_s - base_s).max(0.0);
        let source_out_s = (base_s
            + delay_s
            + (cut_in_s + (clamped_end - clamped_start) / 1000.0) * segment.speed
            + 1.0 / (canvas.fps.max(1) as f64))
            .min(segment.source_out_ms as f64 / 1000.0);
        segment_jobs.push(SegmentJob {
            segment_index: index,
            request_index: segment_requests.len(),
            clamped_start,
            clamped_end,
            cut_in_s,
        });
        segment_requests.push(SourceRequest {
            asset_id: segment.asset_id.clone(),
            stream_index: segment.stream_index,
            source_in_s,
            source_out_s,
        });
    }

    // Camera pieces coalesce into tracks (one decoder/chain per run), then
    // each track intersecting this window keeps only its visible pieces.
    let camera_tracks = coalesce_camera_overlays(&plan.overlays);
    let mut camera_track_jobs: Vec<CameraTrackJob> = Vec::new();
    for (track_index, track) in camera_tracks.iter().enumerate() {
        if !track.is_renderable(plan.duration_ms) {
            continue;
        }
        if (track.end_ms as f64) <= win_start_ms || (track.start_ms as f64) >= win_end_ms {
            continue;
        }
        let mut pieces = Vec::new();
        for &overlay_index in &track.pieces {
            let overlay = &plan.overlays[overlay_index];
            if !overlay.speed.is_finite() || overlay.speed <= 0.0 {
                return Err(InternalError::Media("camera overlay speed is invalid".into()).into());
            }
            let video_delay_s = asset_paths
                .get(&overlay.asset_id)
                .map(|path| shared.probe.video_start_delay_s(path, &overlay.asset_id))
                .unwrap_or(0.0);
            if let Some(clamp) = camera_window_clamp(
                overlay.output_start_ms,
                overlay.output_end_ms,
                overlay.source_in_ms,
                overlay.source_out_ms,
                overlay.speed,
                canvas.fps as f64,
                win_start_ms,
                win_end_ms,
                video_delay_s,
            ) {
                pieces.push(CameraPieceJob {
                    overlay_index,
                    clamp,
                });
            }
        }
        if pieces.is_empty() {
            continue;
        }
        camera_track_jobs.push(CameraTrackJob {
            track_index,
            pieces,
            input_index: 0,
            seek_s: 0.0,
            matte_input_index: None,
            matte_seek_s: 0.0,
            matte_delay_s: 0.0,
            bg_image_input_index: None,
        });
    }

    // Beyond MAX_SEEK_INPUTS the legacy one-input-per-asset layout wins:
    // every extra input costs a demuxer/decoder, and wide fan-out is worse
    // than decoding each file once.
    let seek_plan = plan_segment_inputs(&segment_requests)
        .filter(|planned| planned.inputs.len() + camera_track_jobs.len() <= MAX_SEEK_INPUTS);

    let asset_inputs = collect_input_assets(plan, asset_paths)?;
    let hwaccel_inputs = encoder != encoding::ExportEncoder::Software;
    let mut input_specs: Vec<InputSpec> = Vec::new();
    // Audio-only inputs in the seeked layout get their own decode window;
    // `append_audio_graph` needs the same seek offsets to rebase atrim.
    let audio_windows = if pass.include_audio {
        audio_input_windows(plan, plan.duration_ms.max(1))
    } else {
        HashMap::new()
    };
    let mut audio_seek_by_asset: HashMap<String, f64> = HashMap::new();
    // asset_id → input index. Holds every asset in the legacy layout, only
    // audio-referenced assets in the seeked layout — segments and camera
    // overlays consume their dedicated window inputs instead.
    let mut input_indices: HashMap<String, usize> = HashMap::new();
    // window index in `planned.inputs` → input_specs index.
    let mut window_input_indices: Vec<usize> = Vec::new();
    match &seek_plan {
        Some(planned) => {
            for window in &planned.inputs {
                let path = asset_paths.get(&window.asset_id).cloned().ok_or_else(|| {
                    InternalError::Media("render plan references an unknown asset".into())
                })?;
                window_input_indices.push(input_specs.len());
                input_specs.push(InputSpec {
                    key: format!("src:{}:{}", window.asset_id, window_input_indices.len() - 1),
                    path,
                    seek_s: Some(window.seek_s),
                    duration_s: Some(window.end_s - window.seek_s + SEEK_TAIL_MARGIN_S),
                    hwaccel: hwaccel_inputs,
                });
            }
            // One seeked input per camera track, covering every piece it
            // shows in this window; the pieces are trimmed out of that decode
            // in-graph. Smart Cut's hundreds of contiguous pieces therefore
            // cost one decoder, not hundreds.
            for job in &mut camera_track_jobs {
                let first = &plan.overlays[job.pieces[0].overlay_index];
                let path = asset_paths.get(&first.asset_id).cloned().ok_or_else(|| {
                    InternalError::Media("camera overlay references an unknown asset".into())
                })?;
                let src_in_s = job
                    .pieces
                    .iter()
                    .map(|piece| piece.clamp.src_in_s)
                    .fold(f64::INFINITY, f64::min);
                let src_out_s = job
                    .pieces
                    .iter()
                    .map(|piece| piece.clamp.src_out_s)
                    .fold(f64::NEG_INFINITY, f64::max);
                let seek_s = floor_to_ms(src_in_s - SEEK_PREROLL_S).max(0.0);
                let video_delay_s = asset_paths
                    .get(&first.asset_id)
                    .map(|path| shared.probe.video_start_delay_s(path, &first.asset_id))
                    .unwrap_or(0.0);
                let matte_seek_s = floor_to_ms(src_in_s - SEEK_PREROLL_S - video_delay_s).max(0.0);
                job.input_index = input_specs.len();
                job.seek_s = seek_s;
                input_specs.push(InputSpec {
                    key: format!("cam:{}:{}", first.asset_id, job.track_index),
                    path,
                    seek_s: Some(seek_s),
                    duration_s: Some(src_out_s - seek_s + SEEK_TAIL_MARGIN_S),
                    hwaccel: hwaccel_inputs,
                });
                push_camera_ai_inputs(
                    job,
                    first,
                    asset_paths,
                    &mut input_specs,
                    Some(seek_s),
                    matte_seek_s,
                    video_delay_s,
                    Some((src_out_s - video_delay_s - matte_seek_s).max(0.0) + SEEK_TAIL_MARGIN_S),
                    false,
                );
            }
            if pass.include_audio {
                // Audio chains read asset-level (unseeked) inputs — atrim
                // applies its own source offsets.
                let mut audio_asset_ids = std::collections::BTreeSet::new();
                if let Some(tracks) = &plan.audio_tracks {
                    for track in tracks {
                        audio_asset_ids.insert(&track.asset_id);
                        audio_asset_ids
                            .extend(track.segments.iter().map(|segment| &segment.asset_id));
                    }
                }
                if let Some(track) = &plan.audio {
                    audio_asset_ids.insert(&track.asset_id);
                    audio_asset_ids.extend(track.segments.iter().map(|segment| &segment.asset_id));
                }
                for (asset_id, path) in &asset_inputs {
                    if !audio_asset_ids.contains(asset_id) {
                        continue;
                    }
                    let window = audio_windows.get(asset_id).copied();
                    if let Some((seek_s, _)) = window {
                        audio_seek_by_asset.insert(asset_id.clone(), seek_s);
                    }
                    input_indices.insert(asset_id.clone(), input_specs.len());
                    input_specs.push(InputSpec {
                        key: asset_id.clone(),
                        path: path.clone(),
                        seek_s: window.map(|(seek_s, _)| seek_s),
                        duration_s: window.map(|(_, duration_s)| duration_s),
                        hwaccel: false,
                    });
                }
            }
        }
        None => {
            for (asset_id, path) in &asset_inputs {
                input_indices.insert(asset_id.clone(), input_specs.len());
                input_specs.push(InputSpec {
                    key: asset_id.clone(),
                    path: path.clone(),
                    seek_s: None,
                    duration_s: None,
                    hwaccel: hwaccel_inputs,
                });
            }
            for job in &mut camera_track_jobs {
                let first = &plan.overlays[job.pieces[0].overlay_index];
                let input_index = *input_indices.get(&first.asset_id).ok_or_else(|| {
                    InternalError::Media("camera overlay references an unknown asset".into())
                })?;
                let video_delay_s = asset_paths
                    .get(&first.asset_id)
                    .map(|path| shared.probe.video_start_delay_s(path, &first.asset_id))
                    .unwrap_or(0.0);
                // The legacy chain consumes each piece's full source range
                // from the whole-asset input.
                for piece in &mut job.pieces {
                    let overlay = &plan.overlays[piece.overlay_index];
                    piece.clamp = CameraClamp {
                        cut_out_s: 0.0,
                        chain_dur_s: (overlay.output_end_ms - overlay.output_start_ms) as f64
                            / 1000.0,
                        src_in_s: overlay.source_in_ms as f64 / 1000.0,
                        src_out_s: overlay.source_out_ms as f64 / 1000.0,
                    };
                }
                job.input_index = input_index;
                job.seek_s = 0.0;
                push_camera_ai_inputs(
                    job,
                    first,
                    asset_paths,
                    &mut input_specs,
                    None,
                    0.0,
                    video_delay_s,
                    None,
                    false,
                );
            }
        }
    }

    // The flattened camera-layout pose (#5): sorted keyframes across every
    // layout window, matching the compositor's pose track. Only `camera`-role
    // tracks consume it — b-roll layers keep their own animation keyframes.
    let camera_pose =
        decimate_layout_keyframes(&camera_layout_pose(plan), LAYOUT_EXPR_MAX_KEYFRAMES);
    // Per-track animation state: the decode/geometry plane covers the union
    // of the base rect and every pose keyframe (like `camera_decode_size`),
    // and the pose only earns eval=frame filters when it actually moves.
    let track_anims: Vec<Option<CameraLayoutAnim>> = camera_track_jobs
        .iter()
        .map(|job| {
            let overlay = &plan.overlays[job.pieces[0].overlay_index];
            if overlay.role.as_deref() != Some("camera") || camera_pose.is_empty() {
                return None;
            }
            let (mut plane_w, mut plane_h) = (overlay.width, overlay.height);
            for keyframe in &camera_pose {
                plane_w = plane_w.max(keyframe.width);
                plane_h = plane_h.max(keyframe.height);
            }
            let rect_varies = camera_pose.iter().any(|keyframe| {
                (keyframe.x - overlay.x).abs() > 0.5
                    || (keyframe.y - overlay.y).abs() > 0.5
                    || (keyframe.width - overlay.width).abs() > 0.5
                    || (keyframe.height - overlay.height).abs() > 0.5
            });
            let opacity_varies = camera_pose
                .iter()
                .any(|keyframe| (keyframe.opacity - overlay.opacity).abs() > 0.004);
            (rect_varies || opacity_varies).then(|| CameraLayoutAnim {
                plane_w: ((plane_w.round() as u32) / 2 * 2).max(2),
                plane_h: ((plane_h.round() as u32) / 2 * 2).max(2),
                rect_varies,
                opacity_varies,
                pose_first_ms: camera_pose[0].time_ms,
                pose_last_ms: camera_pose[camera_pose.len() - 1].time_ms,
            })
        })
        .collect();

    // Plates are cached across the export's passes: the file is generated
    // once and the same path is reused as an input in every chunk pass.
    // A mixed framing pass composites onto the whole canvas (its destination
    // moves between the fit rect and the fill slot), so its background plate —
    // including a baked canvas shadow — spans the canvas.
    let bg_rect = if framing_mixed {
        (0.0, 0.0, canvas.width as f64, canvas.height as f64)
    } else {
        (screen_x, screen_y, screen_w, screen_h)
    };
    let covers_canvas =
        background_plate_unneeded(plan, canvas, bg_rect, is_side_by_side, layout_varies);
    let bg_image_path = if covers_canvas {
        None
    } else {
        let bg_key = format!(
            "bg:{}:{}:{}:{}",
            bg_rect.0.round() as i64,
            bg_rect.1.round() as i64,
            bg_rect.2.round() as i64,
            bg_rect.3.round() as i64
        );
        shared.plates.get_or_create(&bg_key, || {
            Ok(
                prepare_canvas_background_plate(canvas, bg_rect, asset_paths, resource_dir).map(
                    |path| {
                        let owned = is_owned_bg_plate(&path);
                        (path, owned)
                    },
                ),
            )
        })?
    };
    // A baked canvas shadow tracks the video rect; when the rect moves with
    // the layout extra plates — composited only inside their windows — keep
    // the shadow pinned to the active slot. Overlay side-by-side windows get
    // the sbs rect; a camera-layout window animates the rect continuously, so
    // its plate sits at the window's rest pose — exact for the hold and
    // waiting at the destination during the brief transitions.
    let mut bg_anim_plates: Vec<((f64, f64, f64, f64), String)> = Vec::new();
    if layout_varies && canvas.shadow {
        if let Some(rect) = sbs_screen_rect {
            bg_anim_plates.push((rect, sbs_expr.clone()));
        }
        for layout in &layout_screen_windows {
            if let Some(rect) = layout_rest_screen_rect(layout) {
                let keyframes = layout.screen.as_ref().expect("screen keyframes");
                bg_anim_plates.push((
                    rect,
                    format!(
                        "between(t,{},{})",
                        seconds(keyframes[0].time_ms),
                        seconds(keyframes[keyframes.len() - 1].time_ms)
                    ),
                ));
            }
        }
    }
    let bg_anim_plate_paths: Vec<Option<PathBuf>> = bg_anim_plates
        .iter()
        .map(|(rect, _)| {
            let key = format!(
                "bg_anim:{}:{}:{}:{}",
                rect.0.round() as i64,
                rect.1.round() as i64,
                rect.2.round() as i64,
                rect.3.round() as i64
            );
            shared.plates.get_or_create(&key, || {
                Ok(
                    prepare_canvas_background_plate(canvas, *rect, asset_paths, resource_dir).map(
                        |path| {
                            let owned = is_owned_bg_plate(&path);
                            (path, owned)
                        },
                    ),
                )
            })
        })
        .collect::<Result<_>>()?;
    let push_generated = |input_specs: &mut Vec<InputSpec>, key: &str, path: &Path| -> usize {
        input_specs.push(InputSpec {
            key: key.to_string(),
            path: path.to_path_buf(),
            seek_s: None,
            duration_s: None,
            hwaccel: false,
        });
        input_specs.len() - 1
    };
    let bg_input_index = bg_image_path
        .as_ref()
        .map(|path| push_generated(&mut input_specs, "canvas:background", path));
    let bg_anim_input_indices: Vec<(usize, String)> = bg_anim_plate_paths
        .iter()
        .zip(bg_anim_plates.iter())
        .filter_map(|(path, (_, enable))| {
            path.as_ref().map(|path| {
                (
                    push_generated(&mut input_specs, "canvas:background_anim", path),
                    enable.clone(),
                )
            })
        })
        .collect();
    let chapters_input_index = if (settings.chapter_mode == "embed"
        || settings.chapter_mode == "both")
        && !plan.chapters.is_empty()
    {
        // The ffmeta file stays per pass — it is near-free to write and the
        // standalone pass maps it while chunk passes never do.
        let meta_content = generate_ffmetadata(project_id, &plan.chapters);
        let meta_path = std::env::temp_dir().join(format!(
            "rf-chapters-{}-{}.ffmeta",
            project_id,
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&meta_path, meta_content.as_bytes())
            .map_err(|err| InternalError::Storage(format!("write ffmetadata: {err}")))?;
        let idx = push_generated(&mut input_specs, "meta:chapters", &meta_path);
        temp_mask_guards.push(TempMaskFile(meta_path));
        Some(idx)
    } else {
        None
    };

    // Rounded canvas corners can be rendered as four small patches over an
    // opaque screen instead of a full-frame RGBA screen stream + alphamerge
    // (`RECORDFORGE_EXPORT_CORNER_PATCHES=1`, opt-in while its ~1-code-level
    // anti-aliasing shift is outside the export parity gate). The patch path
    // needs a static screen rect and no transparent gap frames; otherwise it
    // falls back to the alphamerge path.
    let window_has_gap = plan
        .gaps
        .iter()
        .any(|gap| (gap.end_ms as f64) > win_start_ms && (gap.start_ms as f64) < win_end_ms);
    let corner_patches = if corner_patches_enabled()
        && canvas.border_radius > 0
        && !layout_varies
        && !framing_mixed
        && !window_has_gap
    {
        let key = format!(
            "corner_patches:{}:{}:{}:{}:{}:{}",
            screen_x.round() as i64,
            screen_y.round() as i64,
            screen_w.round() as i64,
            screen_h.round() as i64,
            canvas.border_radius,
            bg_image_path
                .as_ref()
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or_default(),
        );
        shared.plates.get_or_create(&key, || {
            Ok(generate_canvas_corner_patches_png(
                canvas,
                (screen_x, screen_y, screen_w, screen_h),
                bg_image_path.as_deref(),
            )
            .and_then(|bytes| {
                let path = std::env::temp_dir().join(format!(
                    "rf-corner-patches-{}-{}.png",
                    project_id,
                    uuid::Uuid::new_v4()
                ));
                std::fs::write(&path, &bytes).ok()?;
                Some((path, true))
            }))
        })?
    } else {
        None
    };
    let canvas_mask_idx = if canvas.border_radius > 0 && corner_patches.is_none() && !framing_mixed
    {
        let radius = (canvas.border_radius as f32)
            .min(screen_w as f32 / 2.0)
            .min(screen_h as f32 / 2.0);
        let mask_w = screen_w.round().max(1.0) as u32;
        let mask_h = screen_h.round().max(1.0) as u32;
        let key = format!("mask:canvas:{mask_w}:{mask_h}:{radius:.2}");
        let mask_path = shared.plates.get_or_create(&key, || {
            let mask_bytes = cursor::generate_rounded_rect_mask_png(mask_w, mask_h, radius)
                .map_err(|err| {
                    InternalError::Media(format!("generate canvas border mask: {err}"))
                })?;
            let mask_path = std::env::temp_dir().join(format!(
                "rf-mask-canvas-{}-{}-{}-{}.png",
                project_id,
                mask_w,
                mask_h,
                uuid::Uuid::new_v4()
            ));
            std::fs::write(&mask_path, &mask_bytes).map_err(|err| {
                InternalError::Storage(format!("write canvas border mask: {err}"))
            })?;
            Ok(Some((mask_path, true)))
        })?;
        mask_path.map(|path| push_generated(&mut input_specs, "mask:canvas", &path))
    } else {
        None
    };
    let corner_patch_idx = corner_patches
        .as_ref()
        .map(|path| push_generated(&mut input_specs, "canvas:corners", path));
    let corner_patch_size = if corner_patch_idx.is_some() {
        canvas_corner_patch_size(canvas, (screen_x, screen_y, screen_w, screen_h))
    } else {
        None
    };

    // Canvas frame border (#11). The ring is static for the whole window, so it
    // ships as one plate over the composited screen and costs nothing per frame.
    // A side-by-side window moves and shrinks the screen rect per frame, which a
    // static plate cannot follow; those plans render the ring on the GPU
    // compositor and report the drop through `effect_support` (ADR 020).
    let screen_border_idx = match canvas.border_width.filter(|width| *width > 0.0) {
        Some(border_width) if !layout_varies && !framing_mixed => {
            let plate_w = screen_w.round().max(1.0) as u32;
            let plate_h = screen_h.round().max(1.0) as u32;
            let radius = (canvas.border_radius as f32)
                .min(plate_w as f32 / 2.0)
                .min(plate_h as f32 / 2.0);
            let key = format!(
                "screen_border:{plate_w}:{plate_h}:{radius:.2}:{border_width}:{}",
                border_paint_key(
                    "rounded",
                    canvas.border_style.as_deref(),
                    canvas.border_color.as_deref(),
                    canvas.border_opacity,
                    canvas.border_gradient.as_ref(),
                )
            );
            let path = shared.plates.get_or_create(&key, || {
                let bytes = generate_screen_border_png(
                    plate_w,
                    plate_h,
                    radius as f64,
                    border_width,
                    canvas.border_color.as_deref(),
                    canvas.border_opacity,
                    canvas.border_style.as_deref(),
                    canvas.border_gradient.as_ref(),
                )
                .map_err(|err| InternalError::Media(format!("generate canvas border: {err}")))?;
                let path = std::env::temp_dir().join(format!(
                    "rf-border-screen-{}-{}-{}-{}.png",
                    project_id,
                    plate_w,
                    plate_h,
                    uuid::Uuid::new_v4()
                ));
                std::fs::write(&path, &bytes)
                    .map_err(|err| InternalError::Storage(format!("write canvas border: {err}")))?;
                Ok(Some((path, true)))
            })?;
            path.map(|path| push_generated(&mut input_specs, "border:canvas", &path))
        }
        _ => None,
    };

    let mut camera_mask_indices = HashMap::new();
    let mut camera_border_indices = HashMap::new();
    // camera track index → (shadow input index, plate origin x, origin y).
    let mut camera_shadow_indices: HashMap<usize, (usize, u32, u32)> = HashMap::new();
    for (index, job) in camera_track_jobs.iter().enumerate() {
        let overlay = &plan.overlays[job.pieces[0].overlay_index];
        // Snap camera overlay dimensions and coordinates to even integers to prevent
        // YUV420 chroma subsampling misalignment and encoder EINVAL errors.
        let overlay_w = ((overlay.width.round() as u32) / 2 * 2).max(2);
        let overlay_h = ((overlay.height.round() as u32) / 2 * 2).max(2);
        let overlay_x = (overlay.x.round() as i32) / 2 * 2;
        let overlay_y = (overlay.y.round() as i32) / 2 * 2;

        if overlay.shadow_enabled.unwrap_or(false) {
            let key = format!("cam_shadow:{index}:{overlay_x}:{overlay_y}:{overlay_w}:{overlay_h}");
            if let Some(sp) = shared.plates.get_or_create(&key, || {
                Ok(generate_camera_shadow_plate_png(
                    canvas.width,
                    canvas.height,
                    overlay_x as f64,
                    overlay_y as f64,
                    overlay_w as f64,
                    overlay_h as f64,
                    &overlay.shape,
                    overlay.radius,
                    overlay.shadow_color.as_deref(),
                    overlay.shadow_blur,
                    overlay.shadow_offset_x,
                    overlay.shadow_offset_y,
                )
                .map(|(path, _, _)| (path, true)))
            })? {
                // The plate file is the cropped shadow; its origin was baked in
                // at generation time. Recompute it (same inputs) for the
                // compositor. Both are pure functions of the overlay geometry.
                let (origin_x, origin_y, _, _) = camera_shadow_bounds(
                    canvas.width,
                    canvas.height,
                    overlay_x as f64 + overlay.shadow_offset_x.unwrap_or(0.0),
                    overlay_y as f64 + overlay.shadow_offset_y.unwrap_or(4.0),
                    overlay_w as f64,
                    overlay_h as f64,
                    camera_shadow_blur_radius(overlay.shadow_blur),
                );
                camera_shadow_indices.insert(
                    index,
                    (
                        push_generated(&mut input_specs, &format!("shadow:cam:{index}"), &sp),
                        origin_x,
                        origin_y,
                    ),
                );
            }
        }

        if overlay.shape == "circle" || overlay.shape == "rounded" {
            let shape = overlay.shape.as_str();
            // Animated layouts scale the camera stream between pose rects, so
            // the alpha mask is baked at the decode-plane size — the shader
            // equivalent stretches its SDF across the posed quad the same way.
            let (mask_w, mask_h) = track_anims[index]
                .as_ref()
                .filter(|anim| anim.rect_varies)
                .map(|anim| (anim.plane_w, anim.plane_h))
                .unwrap_or((overlay_w, overlay_h));
            let key = format!("cam_mask:{index}:{shape}:{mask_w}:{mask_h}");
            let mask_path = shared.plates.get_or_create(&key, || {
                let mask_bytes = if overlay.shape == "circle" {
                    cursor::generate_circle_mask_png(mask_w, mask_h).map_err(|err| {
                        InternalError::Media(format!("generate circle mask: {err}"))
                    })?
                } else {
                    let radius = camera_mask_radius(
                        &camera_pose,
                        track_anims[index]
                            .as_ref()
                            .is_some_and(|anim| anim.rect_varies),
                        overlay,
                        mask_w,
                        mask_h,
                    );
                    cursor::generate_rounded_rect_mask_png(mask_w, mask_h, radius).map_err(
                        |err| InternalError::Media(format!("generate rounded mask: {err}")),
                    )?
                };
                let mask_path = std::env::temp_dir().join(format!(
                    "rf-mask-cam-{shape}-{}-{}-{}-{}-{}.png",
                    project_id,
                    index,
                    mask_w,
                    mask_h,
                    uuid::Uuid::new_v4()
                ));
                std::fs::write(&mask_path, &mask_bytes)
                    .map_err(|err| InternalError::Storage(format!("write {shape} mask: {err}")))?;
                Ok(Some((mask_path, true)))
            })?;
            if let Some(path) = mask_path {
                camera_mask_indices.insert(
                    index,
                    push_generated(
                        &mut input_specs,
                        &format!("mask:cam_{shape}:{index}"),
                        &path,
                    ),
                );
            }
        }

        if let Some(border_width) = overlay.border_width.filter(|value| *value > 0.0) {
            // The plate cache is keyed by every input that changes the pixels,
            // so a style or colour edit can never reuse a stale border.
            let key = format!(
                "cam_border:{index}:{overlay_w}:{overlay_h}:{border_width}:{}",
                border_paint_key(
                    &overlay.shape,
                    overlay.border_style.as_deref(),
                    overlay.border_color.as_deref(),
                    overlay.border_opacity,
                    overlay.border_gradient.as_ref(),
                )
            );
            let border_path = shared.plates.get_or_create(&key, || {
                let border_bytes = generate_camera_border_png(
                    overlay_w,
                    overlay_h,
                    &overlay.shape,
                    overlay.radius,
                    border_width,
                    overlay.border_color.as_deref(),
                    overlay.border_opacity,
                    overlay.border_style.as_deref(),
                    overlay.border_gradient.as_ref(),
                )
                .map_err(|err| InternalError::Media(format!("generate camera border: {err}")))?;
                let border_path = std::env::temp_dir().join(format!(
                    "rf-border-cam-{}-{}-{}-{}-{}.png",
                    project_id,
                    index,
                    overlay_w,
                    overlay_h,
                    uuid::Uuid::new_v4()
                ));
                std::fs::write(&border_path, &border_bytes)
                    .map_err(|err| InternalError::Storage(format!("write camera border: {err}")))?;
                Ok(Some((border_path, true)))
            })?;
            if let Some(path) = border_path {
                camera_border_indices.insert(
                    index,
                    push_generated(&mut input_specs, &format!("border:cam:{index}"), &path),
                );
            }
        }
    }
    let plan_has_zoom = plan
        .zoom_segments
        .iter()
        .any(|segment| segment.enabled && !camera::segment_is_loupe(segment));
    // Window-local zoom: a pass whose frames all sample the full canvas skips
    // `zoompan` entirely. Chunks fully outside every zoom region then run the
    // cached swscale pass below instead of zoompan's per-frame SwsContext
    // allocation. `RECORDFORGE_EXPORT_ZOOM_SNAP=1` can additionally snap chunk
    // boundaries onto region edges, but the measured matrix preferred the
    // uniform grid.
    let has_zoom = camera::window_needs_zoom(
        &plan.zoom_segments,
        canvas,
        window.first_frame,
        window.frame_count,
    );
    let can_pad_canvas = bg_input_index.is_none()
        && canvas.border_radius == 0
        && !canvas.shadow
        && !is_side_by_side
        && !layout_varies
        && !framing_mixed
        && canvas.background_dim.unwrap_or(0.0) <= 0.0;
    let can_direct_pad = can_pad_canvas && !has_zoom;

    // Framing passes decode the screen at native resolution: the framing crop
    // stage turns it into the canvas-sized framed plate.
    let framed_source_mode = framing_uniform_fill || framing_mixed;
    let source_dims = screen_source.unwrap_or((canvas.width, canvas.height));
    // When direct padding is enabled, each segment is scaled to screen dimensions
    // and padded directly onto the full canvas at (screen_x, screen_y), avoiding
    // synthetic background generation, cropping, and software overlay blending.
    let (target_seg_w, target_seg_h) = if framed_source_mode {
        source_dims
    } else if can_direct_pad {
        (canvas.width, canvas.height)
    } else {
        (screen_w.round() as u32, screen_h.round() as u32)
    };

    let background = safe_filter_color(&canvas.background);
    let mut filters = Vec::new();
    let mut video_labels = Vec::new();
    // Suffix re-anchoring a fresh stream to this window's absolute start: every
    // timestamped construct downstream (enable windows, zoompan `it`, timed
    // camera offsets, libass cue times) then evaluates in absolute plan
    // seconds, which is what makes chunk boundaries seamless.
    let abs_pts = if window.start_s > 1e-9 {
        format!("+{:.6}/TB", window.start_s)
    } else {
        String::new()
    };
    let win_len_s = fmt_secs(window.end_s - window.start_s);
    // Segment and gap lengths live on the output frame grid, so their frame
    // counts telescope to `window.frame_count` exactly. Trimming in milliseconds
    // made every cut emit `ceil(d·fps)` frames, adding a frame here and there
    // until video drifted seconds ahead of the audio.
    let fps = canvas.fps.max(1) as f64;
    let mut filled_frames = 0u64;
    for job in &segment_jobs {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(InternalError::Media("export cancelled".into()).into());
        }
        let index = job.segment_index;
        let segment = &plan.segments[index];
        let Some((start_frame, end_frame)) =
            window_frame_span(window, fps, job.clamped_start, job.clamped_end)
        else {
            continue;
        };
        let frames = end_frame - start_frame;
        if frames == 0 {
            continue;
        }
        if start_frame > filled_frames {
            let gap_label = format!("gap{index}");
            let gap_color = if bg_input_index.is_some() {
                "black@0".to_string()
            } else {
                background.clone()
            };
            filters.push(format!(
                "color=c={gap_color}:s={target_seg_w}x{target_seg_h}:r={}:d={}[{gap_label}]",
                canvas.fps,
                fmt_secs((start_frame - filled_frames) as f64 / fps),
            ));
            video_labels.push(format!("[{gap_label}]"));
        }
        validate_segment_known(segment, project_id, asset_paths)?;
        let (input_index, seek_s) = match &seek_plan {
            Some(planned) => {
                let window_index = planned.assignment[job.request_index];
                (
                    window_input_indices[window_index],
                    planned.inputs[window_index].seek_s,
                )
            }
            None => (
                *input_indices.get(&segment.asset_id).ok_or_else(|| {
                    InternalError::Media("render plan references an unknown asset".into())
                })?,
                0.0,
            ),
        };
        let asset_path = asset_paths.get(&segment.asset_id).ok_or_else(|| {
            InternalError::Media("render plan references an unknown asset".into())
        })?;
        let input = resolve_video_stream_specifier(
            &shared.probe,
            asset_path,
            &segment.asset_id,
            input_index,
            segment.stream_index,
        )?;
        let label = format!("screen{index}");
        // The request's source range is absolute; with a `-ss` input the
        // in-graph timestamps are shifted by the seek, so the trim subtracts
        // it (a legacy input keeps the absolute range).
        let speed = segment.speed;
        let request = &segment_requests[job.request_index];
        let source_in_s = request.source_in_s - seek_s;
        let source_out_s = request.source_out_s - seek_s;
        let phase = if job.cut_in_s > 1e-9 {
            format!("+{:.6}/TB", job.cut_in_s * speed)
        } else {
            String::new()
        };
        let mut filter = format!(
            "{input}trim=start={}:end={},setpts=PTS-STARTPTS{phase}",
            fmt_secs(source_in_s),
            fmt_secs(source_out_s),
        );
        if (speed - 1.0).abs() > f64::EPSILON {
            filter.push_str(&format!(",setpts=PTS/{:.6}", speed));
        }
        let pad_color = if bg_input_index.is_some() {
            "black@0".to_string()
        } else {
            background.clone()
        };
        let segment_duration = fmt_secs(frames as f64 / fps);
        let canvas_w = canvas.width;
        let canvas_h = canvas.height;
        // scale runs per source frame at full canvas resolution and defaults
        // to a single swscale thread; `threads=auto` slices it across cores —
        // measured +7% export throughput on 1080p60 with the pinned FFmpeg.
        if framed_source_mode {
            // Smart fill: keep the native-resolution source through the
            // concat; the framing stage crops and scales it per frame.
            filter.push_str(&format!(
                ",fps={},setsar=1,tpad=stop_mode=clone:stop_duration={segment_duration},tpad=stop_mode=add:stop_duration={segment_duration}:color={pad_color},trim=end_frame={frames},setpts=PTS-STARTPTS[{label}]",
                canvas.fps,
            ));
        } else if can_direct_pad {
            filter.push_str(&format!(
                ",scale={screen_w:.0}:{screen_h:.0}:force_original_aspect_ratio=decrease:force_divisible_by=2:threads=auto,pad={canvas_w}:{canvas_h}:{screen_x:.0}:{screen_y:.0}:color={pad_color},fps={},setsar=1,tpad=stop_mode=clone:stop_duration={segment_duration},tpad=stop_mode=add:stop_duration={segment_duration}:color={pad_color},trim=end_frame={frames},setpts=PTS-STARTPTS[{label}]",
                canvas.fps,
            ));
        } else {
            filter.push_str(&format!(
                ",scale={screen_w:.0}:{screen_h:.0}:force_original_aspect_ratio=decrease:force_divisible_by=2:threads=auto,pad={screen_w:.0}:{screen_h:.0}:(ow-iw)/2:(oh-ih)/2:color={pad_color},fps={},setsar=1,tpad=stop_mode=clone:stop_duration={segment_duration},tpad=stop_mode=add:stop_duration={segment_duration}:color={pad_color},trim=end_frame={frames},setpts=PTS-STARTPTS[{label}]",
                canvas.fps,
            ));
        }
        filters.push(filter);
        video_labels.push(format!("[{label}]"));
        filled_frames = end_frame;
    }
    if filled_frames < window.frame_count && video_labels.is_empty() {
        // A window with no screen frames still needs a source. Mid-timeline
        // gaps are already covered by the `start_frame > filled_frames` color
        // segments above; a *trailing* shortfall is either encoder tail lag or
        // an overlay-only end-card tail, both of which must hold the last
        // picture instead of painting the background. Leaving the gap out lets
        // the `tpad=stop_mode=clone` pin below extend the final frame.
        let gap_label = "gap_trailing";
        let gap_color = if bg_input_index.is_some() {
            "black@0".to_string()
        } else {
            background.clone()
        };
        filters.push(format!(
            "color=c={gap_color}:s={target_seg_w}x{target_seg_h}:r={}:d={}[{gap_label}]",
            canvas.fps,
            fmt_secs((window.frame_count - filled_frames) as f64 / fps),
        ));
        video_labels.push(format!("[{gap_label}]"));
    }

    let video_input = if video_labels.len() == 1 {
        video_labels[0].clone()
    } else {
        let label = "screen_concat";
        filters.push(format!(
            "{}concat=n={}:v=1:a=0[{label}]",
            video_labels.join(""),
            video_labels.len()
        ));
        format!("[{label}]")
    };

    // Framing passes decode at native resolution; re-grid the concat onto a
    // clean pass-local frame grid (timebase 1/fps, PTS = frame index) so framing
    // crop commands and expressions evaluate at exact frame times.
    let video_input = if framed_source_mode {
        filters.push(format!(
            "{video_input}settb=1/{},setpts=N[framing_src_grid]",
            canvas.fps.max(1)
        ));
        "[framing_src_grid]".to_string()
    } else {
        video_input
    };

    // Uniform full-canvas fill: crop each frame to its framing source rect
    // (sendcmd follows the cursor) and scale to the canvas. The result is a
    // canvas-sized, pass-local plate — exactly what the canvas branches expect
    // before their timestamp pinning.
    let video_input = if framing_uniform_fill {
        let track = framing_track.as_ref().expect("framing track");
        push_framing_uniform_fill_stage(
            &mut filters,
            &video_input,
            canvas,
            window,
            track,
            source_dims,
            project_id,
            &mut temp_mask_guards,
        )?
    } else {
        video_input
    };

    // The Glass Loupe samples the *fitted* screen plate — the same stream the
    // zoom stage consumes — so a lens can magnify source pixels no matter
    // which canvas/zoom branch the pass took. Splitting the concat output is
    // cheaper than touching every downstream branch.
    let video_input = if loupe_in_window {
        filters.push(format!("{video_input}split=2[vfit][loupe_src]"));
        "[vfit]".to_string()
    } else {
        video_input
    };

    // Pin the video to the plan duration: recordings can end their video
    // stream slightly before the audio (encoder tail lag), which trims would
    // otherwise silently shorten. tpad clones the last frame across any
    // shortfall and trim caps the stream at the exact planned duration.
    // Filters are pull-based, so the oversized stop_duration only materializes
    // frames up to the trim cutoff.
    let plan_duration = win_len_s.clone();

    let is_fullscreen_canvas = bg_input_index.is_none()
        && canvas.border_radius == 0
        && !canvas.shadow
        && !is_side_by_side
        && !layout_varies
        && canvas.background_dim.unwrap_or(0.0) <= 0.0
        && screen_w >= (canvas.width as f64 - 0.5)
        && screen_h >= (canvas.height as f64 - 0.5)
        && screen_x.abs() < 0.5
        && screen_y.abs() < 0.5;

    let base_label = "canvas_base";
    // Zoom clarity (#3) on the compatibility renderer: gate `unsharp` on the
    // exact same `analyze_zoom_detail` criterion as the GPU compositor (`m > r`
    // and `r > 1.02`, mode != "off"), and pass it into `push_zoom_stage` so
    // only zoomed, non-motion-blurred pieces are sharpened — identity frames in
    // a zoomed chunk keep their untouched pixels like GPU.
    let zoom_detail_plan = screen_source.map(|source| {
        zoom_detail::analyze_zoom_detail(
            &plan.zoom_segments,
            canvas,
            (
                screen_w.round().max(1.0) as u32,
                screen_h.round().max(1.0) as u32,
            ),
            source,
            window.first_frame,
            window.frame_count,
        )
    });
    let zoom_sharpening = if zoom_detail_plan.is_some_and(|detail| detail.sharpening > 0.0) {
        compat_zoom_sharpening(canvas)
    } else {
        None
    };
    if framing_mixed {
        let track = framing_track.as_ref().expect("framing track");
        push_framing_mixed_stage(
            &mut filters,
            &video_input,
            plan,
            canvas,
            window,
            track,
            source_dims,
            has_zoom,
            &abs_pts,
            &plan_duration,
            zoom_sharpening.as_deref(),
            bg_input_index,
            &background,
            project_id,
            &mut temp_mask_guards,
        )?;
    } else if can_direct_pad {
        filters.push(format!(
            "{video_input}tpad=stop_mode=clone:stop_duration={plan_duration},tpad=stop_mode=add:stop_duration={plan_duration}:color=black,trim=duration={plan_duration},setpts=PTS-STARTPTS{abs_pts},setsar=1[{base_label}]"
        ));
    } else if is_fullscreen_canvas && has_zoom {
        // Pin the zoom stage's input to yuv420p so its chroma-subsample origin
        // snap is always 2px and the cursor registration model stays exact.
        filters.push(format!(
            "{video_input}tpad=stop_mode=clone:stop_duration={plan_duration},tpad=stop_mode=add:stop_duration={plan_duration}:color=black,trim=duration={plan_duration},setpts=PTS-STARTPTS{abs_pts},format=yuv420p[zoom_src]"
        ));
        push_zoom_stage(
            &mut filters,
            "[zoom_src]",
            base_label,
            plan,
            canvas,
            window.first_frame,
            window.frame_count,
            canvas.width as f64,
            canvas.height as f64,
            &abs_pts,
            zoom_sharpening.as_deref(),
        );
    } else if can_pad_canvas && has_zoom {
        let canvas_w = canvas.width;
        let canvas_h = canvas.height;
        filters.push(format!(
            "{video_input}tpad=stop_mode=clone:stop_duration={plan_duration},tpad=stop_mode=add:stop_duration={plan_duration}:color=black,trim=duration={plan_duration},setpts=PTS-STARTPTS{abs_pts},format=yuv420p[zoom_src]"
        ));
        push_zoom_stage(
            &mut filters,
            "[zoom_src]",
            "zoom_fitted",
            plan,
            canvas,
            window.first_frame,
            window.frame_count,
            screen_w,
            screen_h,
            &abs_pts,
            zoom_sharpening.as_deref(),
        );
        filters.push(format!(
            "[zoom_fitted]pad={canvas_w}:{canvas_h}:{screen_x:.0}:{screen_y:.0}:color={background},setsar=1[{base_label}]"
        ));
    } else {
        // 1. Generate the background plate [bg_plate]
        if let Some(bg_idx) = bg_input_index {
            filters.push(format!(
                "[{bg_idx}:v]format=yuv420p,setsar=1,loop=loop=-1:size=1:start=0,fps={},trim=duration={plan_duration},setpts=PTS-STARTPTS{abs_pts}[bg_plate]",
                canvas.fps
            ));
        } else {
            let mut solid_filter = format!(
                "color=c={background}:s={}x{}:r={}:d={}",
                canvas.width, canvas.height, canvas.fps, plan_duration
            );
            if !abs_pts.is_empty() {
                solid_filter.push_str(&format!(",setpts=PTS{abs_pts}"));
            }
            let bg_dim = canvas.background_dim.unwrap_or(0.0).clamp(0.0, 1.0);
            if bg_dim > 0.0 {
                solid_filter.push_str(&format!(
                    ",drawbox=x=0:y=0:w={}:h={}:color=black@{:.3}:t=fill",
                    canvas.width, canvas.height, bg_dim
                ));
            }
            solid_filter.push_str("[bg_plate]");
            filters.push(solid_filter);
        }
        let mut bg_label = "bg_plate".to_string();
        for (plate_index, (input_index, enable)) in bg_anim_input_indices.iter().enumerate() {
            // Each rect-state plate carries the canvas shadow for one layout
            // slot and is composited only inside its window, so the baked
            // shadow follows the video slot as the layout changes.
            let next = format!("bg_shaded{plate_index}");
            filters.push(format!(
                "[{input_index}:v]format=yuv420p,setsar=1,loop=loop=-1:size=1:start=0,fps={},trim=duration={plan_duration},setpts=PTS-STARTPTS{abs_pts}[bg_anim_plate{plate_index}];\
                 [{bg_label}][bg_anim_plate{plate_index}]overlay=x=0:y=0:eof_action=repeat:enable='{enable}':format=auto[{next}]",
                canvas.fps
            ));
            bg_label = next;
        }

        // 2. Format the fitted video layer [screen_fitted]
        let screen_base = "screen_base";
        if has_zoom {
            filters.push(format!(
                "{video_input}tpad=stop_mode=clone:stop_duration={plan_duration},tpad=stop_mode=add:stop_duration={plan_duration}:color=black,trim=duration={plan_duration},setpts=PTS-STARTPTS{abs_pts},format=yuv420p[zoom_src]"
            ));
            push_zoom_stage(
                &mut filters,
                "[zoom_src]",
                screen_base,
                plan,
                canvas,
                window.first_frame,
                window.frame_count,
                screen_w,
                screen_h,
                &abs_pts,
                zoom_sharpening.as_deref(),
            );
        } else {
            // A zoom-free chunk inside a zoomed timeline still carries the
            // same-size swscale pass identity `zoompan` performed, so its
            // pixels stay bit-compatible with the zoomed passes. A `scale`
            // filter caches its SwsContext instead of allocating one per
            // frame, which is the cost Phase 1 removes.
            let parity_scale = if plan_has_zoom {
                format!(",scale={screen_w:.0}:{screen_h:.0}:flags=bicubic:threads=auto")
            } else {
                String::new()
            };
            filters.push(format!(
                "{video_input}tpad=stop_mode=clone:stop_duration={plan_duration},tpad=stop_mode=add:stop_duration={plan_duration}:color=black,trim=duration={plan_duration},setpts=PTS-STARTPTS{abs_pts}{parity_scale},setsar=1[{screen_base}]"
            ));
        }
        let fitted_label = if let Some(mask_idx) = canvas_mask_idx {
            let raw_label = "screen_unmasked";
            let mask_label = "screen_mask_loop";
            filters.push(format!("[{screen_base}]format=rgba[{raw_label}]"));
            filters.push(format!(
                "[{mask_idx}:v]format=gray,scale={screen_w:.0}:{screen_h:.0},setsar=1,loop=loop=-1:size=1:start=0,fps={},trim=duration={plan_duration},setpts=PTS-STARTPTS[{mask_label}];\
                 [{raw_label}][{mask_label}]alphamerge[screen_fitted]",
                canvas.fps
            ));
            "screen_fitted".to_string()
        } else {
            screen_base.to_string()
        };

        // The fitted stream is rendered at the full-area geometry; inside
        // side-by-side windows an eval=frame scale resizes it to the smaller
        // rect and the overlay position exprs re-anchor it - the same
        // per-frame layout switch the preview performs on the playhead.
        // Camera-layout windows (#5) take precedence: their screen keyframes
        // interpolate per frame, matching `gpu::screen_layout_rect_at`.
        let field_expr = |pick: &dyn Fn(&RenderLayoutKeyframe) -> f64,
                          sbs_value: f64,
                          base_value: f64|
         -> String {
            let default = if !sbs_expr.is_empty() {
                format!("if({sbs_expr},{sbs_value:.2},{base_value:.2})")
            } else {
                format!("{base_value:.2}")
            };
            screen_layout_expr(&layout_screen_windows, pick, &default, "t")
        };
        let (sbs_x, sbs_y, sbs_w, sbs_h) = sbs_screen_rect.unwrap_or(base_rect);
        let overlay_args = if layout_varies {
            let w_expr = even_layout_expr(&field_expr(&|k| k.width, sbs_w, screen_w));
            let h_expr = even_layout_expr(&field_expr(&|k| k.height, sbs_h, screen_h));
            let x_expr = field_expr(&|k| k.x, sbs_x, screen_x);
            let y_expr = field_expr(&|k| k.y, sbs_y, screen_y);
            filters.push(format!(
                "[{fitted_label}]scale=w='{w_expr}':h='{h_expr}':eval=frame,setsar=1[screen_fitted_dyn]"
            ));
            format!("x='{x_expr}':y='{y_expr}':eval=frame")
        } else {
            format!("x={screen_x:.0}:y={screen_y:.0}")
        };
        let fitted_label = if layout_varies {
            "screen_fitted_dyn".to_string()
        } else {
            fitted_label
        };

        // 3. Composite screen layer onto background plate [canvas_base]
        let overlay_format = if canvas_mask_idx.is_some() {
            "format=auto"
        } else {
            "format=yuv420"
        };
        filters.push(format!(
            "[{bg_label}][{fitted_label}]overlay={overlay_args}:shortest=1:{overlay_format}[{base_label}]"
        ));
    }

    let mut composed_label = base_label.to_string();

    // Paint the four precomputed background corner patches over the opaque
    // screen. Patch alpha is `1 - rounded mask coverage`, so the blend restores
    // `screen*a + background*(1-a)` without an RGBA screen stream.
    if let (Some(corner_idx), Some(corner)) = (corner_patch_idx, corner_patch_size) {
        let canvas_w = canvas.width;
        let canvas_h = canvas.height;
        filters.push(format!(
            "[{corner_idx}:v]format=rgba,setsar=1,loop=loop=-1:size=1:start=0,fps={},trim=duration={plan_duration},setpts=PTS-STARTPTS{abs_pts},split=4[corner_tl_src][corner_tr_src][corner_bl_src][corner_br_src]",
            canvas.fps
        ));
        for (label, slice_x) in [
            ("tl", 0),
            ("tr", corner),
            ("bl", corner * 2),
            ("br", corner * 3),
        ] {
            filters.push(format!(
                "[corner_{label}_src]crop={corner}:{corner}:{slice_x}:0[corner_{label}]"
            ));
        }
        let right_x = (screen_x + screen_w).round() as i64 - corner as i64;
        let bottom_y = (screen_y + screen_h).round() as i64 - corner as i64;
        let left_x = screen_x.round() as i64;
        let top_y = screen_y.round() as i64;
        let corners = [
            ("tl", left_x, top_y),
            ("tr", right_x, top_y),
            ("bl", left_x, bottom_y),
            ("br", right_x, bottom_y),
        ];
        let mut chain_input = base_label.to_string();
        for (label, x, y) in corners {
            let output = format!("corner_stage_{label}");
            filters.push(format!(
                "[{chain_input}][corner_{label}]overlay=x={}:y={}:eof_action=repeat[{output}]",
                x.clamp(0, canvas_w as i64),
                y.clamp(0, canvas_h as i64),
            ));
            chain_input = output;
        }
        composed_label = chain_input;
    }

    let mut current_label = composed_label;

    // Canvas frame border (#11): directly on the screen, below the cursor,
    // camera bubbles and overlay items — the same stacking the GPU compositor
    // uses, where the composite pass paints the ring itself.
    if let Some(border_idx) = screen_border_idx {
        let plate_w = screen_w.round().max(1.0) as u32;
        let plate_h = screen_h.round().max(1.0) as u32;
        current_label = push_screen_border_stage(
            &mut filters,
            border_idx,
            &current_label,
            screen_x,
            screen_y,
            plate_w,
            plate_h,
        );
    }

    // The generated overlay stream packs two canvas-sized RGBA planes side by
    // side into one rawvideo input: the cursor plane on the left and the
    // annotation/text/image plane on the right. Compositing them at different
    // points of the graph matches the editor preview stacking order — cursor
    // below camera bubbles and privacy masks, overlay items above both, and
    // burned-in captions on top.
    // Layout windows the cursor maps through: the full rect outside
    // side-by-side windows, the smaller slot inside them. Camera-layout
    // windows map through their rest pose so the pointer lands on the slot
    // the screen holds for most of the window. The tile sweep evaluates the
    // active window per frame, so only the drawn cursor is streamed.
    type ScreenState = (u64, u64, (f64, f64, f64, f64));
    let mut screen_states: Vec<ScreenState> = Vec::new();
    if let Some(sbs_rect) = sbs_screen_rect {
        for &(start, end) in &sbs_windows {
            screen_states.push((start, end, sbs_rect));
        }
    }
    for layout in &layout_screen_windows {
        if let (Some(keyframes), Some(rect)) =
            (layout.screen.as_ref(), layout_rest_screen_rect(layout))
        {
            screen_states.push((
                keyframes[0].time_ms,
                keyframes[keyframes.len() - 1].time_ms,
                rect,
            ));
        }
    }
    let cursor_screen_windows = if screen_states.is_empty() {
        None
    } else {
        screen_states.sort_by_key(|(start, _, _)| *start);
        let base = (screen_x, screen_y, screen_w, screen_h);
        let mut windows: Vec<cursor::ScreenRectWindow> = Vec::new();
        let mut cursor = 0u64;
        for (start, end, rect) in screen_states {
            if end <= cursor {
                continue;
            }
            let start = start.max(cursor);
            if start > cursor {
                windows.push(cursor::ScreenRectWindow {
                    start_ms: cursor,
                    end_ms: start,
                    rect: base,
                });
            }
            windows.push(cursor::ScreenRectWindow {
                start_ms: start,
                end_ms: end,
                rect,
            });
            cursor = end;
        }
        if cursor < plan.duration_ms {
            windows.push(cursor::ScreenRectWindow {
                start_ms: cursor,
                end_ms: plan.duration_ms,
                rect: base,
            });
        }
        Some(windows)
    };
    // Smart fill: framed frames map the cursor through the framing pose
    // (attached to each renderer below); frames between framing windows keep
    // the legacy fit rect. The Full cursor tile sizes to the canvas on framed
    // passes because a fill spans the whole canvas.
    let cursor_screen_rect = if framing_track.is_some() {
        (0.0, 0.0, canvas.width as f64, canvas.height as f64)
    } else {
        (screen_x, screen_y, screen_w, screen_h)
    };
    let cursor_fit_rect = if framing_uniform_fill {
        full_screen_rect
    } else {
        (screen_x, screen_y, screen_w, screen_h)
    };
    let mut cursor_renderers = build_cursor_renderers(
        plan,
        project_id,
        asset_paths,
        canvas,
        cursor_fit_rect,
        cursor_screen_windows.clone(),
        shared,
        framing_track.clone(),
    )?;
    // Renderers whose window never intersects this pass can never produce a
    // visible frame; dropping them lets a cursor-free chunk skip the plate
    // input and its stdin feed entirely.
    cursor_renderers.retain(|(start_ms, end_ms, _)| {
        (*end_ms as f64) > win_start_ms && (*start_ms as f64) < win_end_ms
    });
    let cursor_windows: Vec<(u64, u64)> = cursor_renderers
        .iter()
        .map(|(start_ms, end_ms, _)| (*start_ms, *end_ms))
        .collect();
    // An overlay render plan that parses to zero items is treated as "no
    // items": it lets us skip the generated plate input (and its stdin feed)
    // entirely instead of streaming transparent frames for the whole export.
    // Chunked passes additionally require the items to overlap the window.
    let overlay_item_windows = collect_overlay_item_windows(plan);
    let overlaps_window = |start_ms: u64, end_ms: u64| {
        (end_ms as f64) > win_start_ms && (start_ms as f64) < win_end_ms
    };
    let legacy_items_in_window = plan
        .annotations
        .iter()
        .map(|item| (item.start_ms, item.end_ms))
        .chain(plan.texts.iter().map(|item| (item.start_ms, item.end_ms)))
        .chain(plan.images.iter().map(|item| (item.start_ms, item.end_ms)))
        .any(|(start_ms, end_ms)| overlaps_window(start_ms, end_ms));
    let has_overlay_items = legacy_items_in_window
        || overlay_item_windows
            .as_ref()
            .map(|windows| {
                windows
                    .iter()
                    .any(|(start_ms, end_ms)| overlaps_window(*start_ms, *end_ms))
            })
            .unwrap_or_else(|| plan.overlay_render_plan.is_some());
    let mut cursor_plan = None;
    // Label of the overlay-items plate (already bracketed), composited after
    // the camera and privacy-mask passes so titles render above them, plus the
    // plate's canvas-space rect — the stream ships only the bounding crop, so
    // the composite must offset back to the rect origin.
    let mut items_plate_label: Option<String> = None;
    let mut items_plate_rect: Option<(u32, u32, u32, u32)> = None;
    let mut items_enable: Option<String> = None;
    // Label of the keystroke plate — the topmost composite, applied after the
    // watermark pass near the end of the graph — plus its canvas-space rect.
    let mut keys_plate_label: Option<String> = None;
    let mut keys_plate_rect: Option<(u32, u32, u32, u32)> = None;
    let mut keys_enable: Option<String> = None;
    let has_keystrokes = settings
        .keystroke_overlay
        .as_ref()
        .is_some_and(|overlay| overlay.enabled)
        && !plan.keystrokes.is_empty();
    // The lens plate samples the fitted screen stream (`loupe_src`) — plate
    // dims follow the layout branch: a direct-pad pass ships the whole canvas,
    // the other branches ship the screen rect the stream was fitted to.
    let (loupe_plate, loupe_origin) = if can_direct_pad || framing_uniform_fill {
        ((canvas.width, canvas.height), (0.0, 0.0))
    } else {
        ((target_seg_w, target_seg_h), (screen_x, screen_y))
    };
    let loupe_prepared = if loupe_in_window {
        loupe::prepare_compat_loupe(
            plan,
            canvas,
            &cursor_renderers,
            (screen_x, screen_y, screen_w, screen_h),
            cursor_screen_windows.as_deref().unwrap_or(&[]),
            loupe_origin,
            loupe_plate,
            window.first_frame,
            window.frame_count,
        )
    } else {
        None
    };
    if !cursor_renderers.is_empty() || has_overlay_items || has_keystrokes {
        let plate_input_index = input_specs.len();
        let plate_source = format!("[{plate_input_index}:v]");
        // Shift the generated stream into absolute time so it framesyncs with
        // the shifted canvas stream (a full pass keeps the zero-shifted form).
        let plate_source = if abs_pts.is_empty() {
            plate_source
        } else {
            filters.push(format!("{plate_source}setpts=PTS{abs_pts}[plate_shifted]"));
            "[plate_shifted]".to_string()
        };
        // This pass emits only its window of plate frames; renderer
        // timestamps are absolute, so the feed offsets by `first_frame_index`,
        // and the per-plane crop rects are swept over the same window.
        let mut prepared = prepare_cursor_frame_plan(
            canvas,
            cursor_renderers,
            plan,
            settings,
            asset_paths,
            cursor_screen_rect,
            shared,
            window.first_frame,
            window.frame_count,
        )?;
        prepared.parallel_divisor = pass.plate_divisor;
        // Gate each plate overlay to the time windows where its content can be
        // visible; outside them the blend is skipped and the base passes
        // through untouched, which keeps the CPU cost of an idle plate near
        // zero (the plate input itself is still consumed at CFR rate). While a
        // Glass Loupe lens is visible the cursor plane hides under the glass —
        // the GPU compositor drops it the same way.
        let cursor_enable = match (
            plate_enable_expr(cursor_windows, plan.duration_ms),
            loupe_prepared.as_ref(),
        ) {
            (Some(expr), Some(loupe)) => {
                format!(":enable='({expr})*({})'", loupe.cursor_suppression)
            }
            (Some(expr), None) => format!(":enable='{expr}'"),
            (None, Some(loupe)) => format!(":enable='{}'", loupe.cursor_suppression),
            (None, None) => String::new(),
        };
        if prepared.planes.len() > 1 {
            // Crop each packed slice out of the stream into its own plate
            // label, then composite each at its stack position. Slices pack
            // side-by-side at their own bounding rects, so the crop origin
            // walks the cumulative width and each plate composites back at
            // its rect's canvas origin.
            let mut split = format!("{plate_source}split={}", prepared.planes.len());
            for index in 0..prepared.planes.len() {
                split.push_str(&format!("[plate_src{index}]"));
            }
            filters.push(split);
            for (index, kind) in prepared.planes.iter().enumerate() {
                let label = match kind {
                    PlatePlane::Cursor => "cursor_plate",
                    PlatePlane::Items => "items_plate",
                    PlatePlane::Keys => "keys_plate",
                };
                let (_, _, plane_w, plane_h) = prepared.plane_rects[index];
                let (slice_x, slice_y) = prepared.plane_offsets[index];
                filters.push(format!(
                    "[plate_src{index}]crop={plane_w}:{plane_h}:{slice_x}:{slice_y}[{label}]"
                ));
            }
            if let Some((plate_x, plate_y, _, _)) = prepared.plane_rect(PlatePlane::Cursor) {
                let cursor_source = if let Some(path) = prepared.sendcmd_path.as_ref() {
                    let escaped = captions::escape_filter_path(path);
                    filters.push(format!(
                        "[cursor_plate]sendcmd=f='{escaped}'[cursor_plate_cmd]"
                    ));
                    "[cursor_plate_cmd]".to_string()
                } else {
                    "[cursor_plate]".to_string()
                };
                filters.push(format!(
                    "[{current_label}]{cursor_source}overlay@cursor=x={plate_x}:y={plate_y}:shortest=1:format=yuv420{cursor_enable}[with_cursor]"
                ));
                current_label = "with_cursor".to_string();
            }
            if let Some((x, y, w, h)) = prepared.plane_rect(PlatePlane::Items) {
                items_plate_label = Some("[items_plate]".to_string());
                items_plate_rect = Some((x, y, w, h));
            }
            if let Some((x, y, w, h)) = prepared.plane_rect(PlatePlane::Keys) {
                keys_plate_label = Some("[keys_plate]".to_string());
                keys_plate_rect = Some((x, y, w, h));
            }
        } else {
            match prepared.planes.first().copied() {
                Some(PlatePlane::Cursor) => {
                    // Cursor-only stream: composite directly below the camera
                    // layer at the plate rect's canvas origin; sendcmd moves
                    // the overlay with the tile.
                    let (plate_x, plate_y) = prepared
                        .plane_rect(PlatePlane::Cursor)
                        .map(|(x, y, _, _)| (x, y))
                        .unwrap_or((0, 0));
                    let cursor_source = if let Some(path) = prepared.sendcmd_path.as_ref() {
                        let escaped = captions::escape_filter_path(path);
                        filters.push(format!(
                            "{plate_source}sendcmd=f='{escaped}'[cursor_plate_cmd]"
                        ));
                        "[cursor_plate_cmd]".to_string()
                    } else {
                        plate_source.clone()
                    };
                    filters.push(format!(
                        "[{current_label}]{cursor_source}overlay@cursor=x={plate_x}:y={plate_y}:shortest=1:format=yuv420{cursor_enable}[with_cursor]"
                    ));
                    current_label = "with_cursor".to_string();
                }
                Some(PlatePlane::Items) => {
                    items_plate_label = Some(plate_source);
                    items_plate_rect = prepared.plane_rect(PlatePlane::Items);
                }
                Some(PlatePlane::Keys) => {
                    keys_plate_label = Some(plate_source);
                    keys_plate_rect = prepared.plane_rect(PlatePlane::Keys);
                }
                None => {}
            }
        }
        if items_plate_label.is_some() {
            items_enable = overlay_item_windows
                .and_then(|windows| plate_enable_expr(windows, plan.duration_ms))
                .map(|expr| format!(":enable='{expr}'"));
        }
        if keys_plate_label.is_some() {
            // The keys composite runs after `setpts=PTS-STARTPTS` re-anchors
            // the output stream, so its `enable` windows must be relative to
            // this pass's start — unlike the camera/items overlays, which see
            // absolute-shifted timestamps.
            let pass_start_ms = win_start_ms as u64;
            let pass_dur_ms = (win_end_ms - win_start_ms).max(0.0) as u64;
            keys_enable = prepared
                .keystroke_renderer
                .as_ref()
                .map(|renderer| {
                    renderer
                        .output_windows()
                        .iter()
                        .map(|(start, end)| {
                            (
                                start.saturating_sub(pass_start_ms),
                                end.saturating_sub(pass_start_ms),
                            )
                        })
                        .collect()
                })
                .and_then(|windows| plate_enable_expr(windows, pass_dur_ms))
                .map(|expr| format!(":enable='{expr}'"));
        }
        cursor_plan = Some(prepared);
    }

    // Glass Loupe (M2 #2): composite the lens above the cursor plate — items
    // and keys still layer over it afterwards, matching the GPU order. The
    // lens content itself samples `loupe_src`, the pre-zoom fitted screen.
    if let Some(prepared) = loupe_prepared.as_ref() {
        let sendcmd_path = if prepared.sendcmd.is_empty() {
            None
        } else {
            let path = std::env::temp_dir().join(format!(
                "rf-loupe-{}-{}.txt",
                plan.project_id,
                uuid::Uuid::new_v4()
            ));
            std::fs::write(&path, prepared.sendcmd.as_bytes()).map_err(|error| {
                InternalError::Storage(format!("write loupe sendcmd script: {error}"))
            })?;
            temp_mask_guards.push(TempMaskFile(path.clone()));
            Some(path)
        };
        current_label = loupe::push_compat_loupe(
            &mut filters,
            "[loupe_src]",
            &current_label,
            prepared,
            sendcmd_path.as_deref(),
            canvas.fps,
            &seconds((win_end_ms - win_start_ms).max(0.0) as u64),
            &abs_pts,
        );
    } else if loupe_in_window {
        // A loupe segment covers this window but never reaches a visible pose
        // (e.g. the pass clips its first sub-millisecond of presence): the
        // `[loupe_src]` split pad still has to be drained or the graph fails
        // with an unconnected output.
        filters.push("[loupe_src]nullsink".to_string());
    }

    for (index, job) in camera_track_jobs.iter().enumerate() {
        let track = &camera_tracks[job.track_index];
        let overlay = &plan.overlays[track.pieces[0]];
        validate_overlay(overlay, project_id, asset_paths, canvas)?;
        for piece in &job.pieces {
            validate_overlay(
                &plan.overlays[piece.overlay_index],
                project_id,
                asset_paths,
                canvas,
            )?;
        }

        let enable = format!(
            "between(t,{},{})",
            seconds(track.start_ms),
            seconds(track.end_ms)
        );

        let mut geometry_ops = String::new();
        let mut matte_geometry_ops = String::new();
        let overlay_w = ((overlay.width.round() as u32) / 2 * 2).max(2);
        let overlay_h = ((overlay.height.round() as u32) / 2 * 2).max(2);
        let overlay_x = (overlay.x.round() as i32) / 2 * 2;
        let overlay_y = (overlay.y.round() as i32) / 2 * 2;
        // Camera layouts (#5): when the pose rect actually moves, the decode
        // fits the union plane and an eval=frame scale/overlay interpolates
        // per frame — the compositor stretches the same fixed plane into the
        // posed quad. Baked border/shadow plates stay at the base rect, so
        // they are gated off across the pose span like `posed` does on GPU.
        let anim = track_anims.get(index).and_then(|anim| anim.as_ref());
        let rect_animated = anim.is_some_and(|anim| anim.rect_varies);
        let (fit_w, fit_h) = match anim.filter(|anim| anim.rect_varies) {
            Some(anim) => (anim.plane_w, anim.plane_h),
            None => (overlay_w, overlay_h),
        };
        let pose_gate = anim
            .map(|anim| {
                format!(
                    "*not(between(t,{},{}))",
                    seconds(anim.pose_first_ms),
                    seconds(anim.pose_last_ms)
                )
            })
            .unwrap_or_default();

        // 1. Composite shadow underlay if present
        if let Some(&(shadow_idx, shadow_x, shadow_y)) = camera_shadow_indices.get(&index) {
            let after_shadow_label = format!("cam_with_shadow{index}");
            let shadow_loop_label = format!("cam_shadow_loop{index}");
            filters.push(format!(
                "[{shadow_idx}:v]format=rgba,setsar=1,loop=loop=-1:size=1:start=0[{shadow_loop_label}];\
                 [{current_label}][{shadow_loop_label}]overlay=x={shadow_x}:y={shadow_y}:eof_action=repeat:enable='{enable}{pose_gate}':format=auto[{after_shadow_label}]"
            ));
            current_label = after_shadow_label;
        }

        // 2. Decode every piece in this window, frame-snap each to its output
        // length, then concatenate. One chain per track replaces one chain per
        // Smart Cut piece.
        let chain_start_ms = plan.overlays[job.pieces[0].overlay_index].output_start_ms as f64
            + job.pieces[0].clamp.cut_out_s * 1000.0;
        let face_tracked = overlay.crop_keyframes.len() > 1;
        // The matte derivative is stored at a downscaled working size while
        // crop rects live in source pixels: bring it back to the camera
        // stream's decoded size so shared crop ops land on the same region.
        let matte_prescale = if face_tracked || overlay.crop.is_some() {
            asset_paths
                .get(&overlay.asset_id)
                .and_then(|path| {
                    camera_stream_dimensions(
                        &shared.probe,
                        path,
                        &overlay.asset_id,
                        overlay.stream_index,
                    )
                })
                .map(|(width, height)| format!(",scale={width}:{height}:flags=bilinear"))
                .unwrap_or_default()
        } else {
            String::new()
        };

        if face_tracked {
            let first = &overlay.crop_keyframes[0];
            let matte_name = format!("cammatte{index}");
            let camera_name = format!("camface{index}");
            let script = build_camera_crop_sendcmd(
                &overlay.crop_keyframes,
                chain_start_ms,
                &[camera_name.clone(), matte_name.clone()],
            );
            let path = std::env::temp_dir().join(format!(
                "rf-sendcmd-{}-{}.txt",
                plan.project_id,
                uuid::Uuid::new_v4()
            ));
            if !script.is_empty() {
                std::fs::write(&path, script.as_bytes()).map_err(|error| {
                    InternalError::Storage(format!("write camera crop script: {error}"))
                })?;
                temp_mask_guards.push(TempMaskFile(path.clone()));
                let escaped = captions::escape_filter_path(&path);
                geometry_ops.push_str(&format!(
                    ",crop@{camera_name}=w={}:h={}:x={}:y={},sendcmd=f='{escaped}'",
                    first.width, first.height, first.x, first.y
                ));
                matte_geometry_ops.push_str(&format!(
                    "{matte_prescale},crop@{matte_name}=w={}:h={}:x={}:y={},sendcmd=f='{escaped}'",
                    first.width, first.height, first.x, first.y
                ));
            }
            let fit_ops = format!(
                ",scale={fit_w}:{fit_h}:force_original_aspect_ratio=decrease:force_divisible_by=2:threads=auto,pad={fit_w}:{fit_h}:(ow-iw)/2:(oh-ih)/2:color=black@0"
            );
            geometry_ops.push_str(&fit_ops);
            matte_geometry_ops.push_str(&fit_ops);
        } else if let Some(crop) = &overlay.crop {
            let crop_ops = format!(",crop={}:{}:{}:{}", crop.width, crop.height, crop.x, crop.y);
            geometry_ops.push_str(&crop_ops);
            matte_geometry_ops.push_str(&format!("{matte_prescale}{crop_ops}"));
            let fit_ops = format!(
                ",scale={fit_w}:{fit_h}:force_original_aspect_ratio=decrease:force_divisible_by=2:threads=auto,pad={fit_w}:{fit_h}:(ow-iw)/2:(oh-ih)/2:color=black@0"
            );
            geometry_ops.push_str(&fit_ops);
            matte_geometry_ops.push_str(&fit_ops);
        } else {
            geometry_ops.push_str(&format!(
                ",scale={fit_w}:{fit_h}:force_original_aspect_ratio=increase:force_divisible_by=2:threads=auto,crop={fit_w}:{fit_h}:(iw-ow)/2:(ih-oh)/2"
            ));
        }

        let fps = canvas.fps.max(1) as f64;
        let mut piece_labels: Vec<String> = Vec::with_capacity(job.pieces.len());
        let mut chain_frames = 0u64;
        for (piece_index, piece) in job.pieces.iter().enumerate() {
            let piece_overlay = &plan.overlays[piece.overlay_index];
            let asset_path = asset_paths.get(&piece_overlay.asset_id).ok_or_else(|| {
                InternalError::Media("camera overlay references an unknown asset".into())
            })?;
            let input = resolve_video_stream_specifier(
                &shared.probe,
                asset_path,
                &piece_overlay.asset_id,
                job.input_index,
                piece_overlay.stream_index,
            )?;
            let clamp = piece.clamp;
            let frames = ((clamp.chain_dur_s * fps).round().max(0.0) as u64).max(1);
            chain_frames += frames;
            let piece_duration = fmt_secs(frames as f64 / fps);
            let label = format!("camera{index}_piece{piece_index}");
            filters.push(format!(
                "{input}trim=start={}:end={},setpts=(PTS-STARTPTS+{:.6}/TB)/{:.6},fps={},setsar=1,tpad=stop_mode=clone:stop_duration={piece_duration},tpad=stop_mode=add:stop_duration={piece_duration}:color=black,trim=end_frame={frames},setpts=PTS-STARTPTS[{label}]",
                fmt_secs(clamp.src_in_s - job.seek_s),
                fmt_secs(clamp.src_out_s - job.seek_s),
                clamp.cut_out_s * piece_overlay.speed,
                piece_overlay.speed,
                canvas.fps,
            ));
            piece_labels.push(format!("[{label}]"));
        }
        let raw_label = if piece_labels.len() == 1 {
            piece_labels.remove(0)
        } else {
            let label = format!("camera{index}_concat");
            filters.push(format!(
                "{}concat=n={}:v=1:a=0[{label}]",
                piece_labels.join(""),
                piece_labels.len()
            ));
            format!("[{label}]")
        };

        // 3. Shared geometry/mask apply once, after the pieces are joined.
        // Camera colour (#4a): one composed `.cube`, applied identically by
        // both renderers. `None` means the camera needs no colour pass.
        let lut_path = overlay
            .color
            .as_ref()
            .map(|color| shared.camera_lut_file(color, asset_paths))
            .transpose()?
            .flatten();
        // Cutout (#4b): decode the matte with the same piece timing so it stays
        // frame-aligned with the camera stream.
        let matte_label = if let Some(matte_index) = job.matte_input_index {
            let mut labels = Vec::with_capacity(job.pieces.len());
            for (piece_index, piece) in job.pieces.iter().enumerate() {
                let piece_overlay = &plan.overlays[piece.overlay_index];
                let clamp = piece.clamp;
                let frames = ((clamp.chain_dur_s * fps).round().max(0.0) as u64).max(1);
                let piece_duration = fmt_secs(frames as f64 / fps);
                let label = format!("camera{index}_matte_piece{piece_index}");
                // Mirror the camera piece's setpts (cut_out offset + speed) so
                // the matte frames stay on the same output grid.
                filters.push(format!(
                    "[{matte_index}:v]trim=start={}:end={},setpts=(PTS-STARTPTS+{:.6}/TB)/{:.6},fps={},setsar=1,tpad=stop_mode=clone:stop_duration={piece_duration},tpad=stop_mode=add:stop_duration={piece_duration}:color=black,trim=end_frame={frames},setpts=PTS-STARTPTS[{label}]",
                    fmt_secs((clamp.src_in_s - job.matte_delay_s - job.matte_seek_s).max(0.0)),
                    fmt_secs((clamp.src_out_s - job.matte_delay_s - job.matte_seek_s).max(0.0)),
                    clamp.cut_out_s * piece_overlay.speed,
                    piece_overlay.speed,
                    canvas.fps,
                ));
                labels.push(format!("[{label}]"));
            }
            let joined = if labels.len() == 1 {
                labels.remove(0)
            } else {
                let label = format!("camera{index}_matte_concat");
                filters.push(format!(
                    "{}concat=n={}:v=1:a=0[{label}]",
                    labels.join(""),
                    labels.len()
                ));
                format!("[{label}]")
            };
            let matte_label = format!("camera{index}_matte");
            let mut matte_filter =
                format!("{joined}{}", matte_geometry_ops.trim_start_matches(','));
            matte_filter.push_str(&format!(
                ",scale={fit_w}:{fit_h}:force_original_aspect_ratio=increase:force_divisible_by=2:threads=auto,crop={fit_w}:{fit_h},format=gray"
            ));
            let cutout = overlay.cutout.as_ref();
            let softness = cutout.map(|c| c.edge_softness).unwrap_or(0.0);
            if softness > 0.2 {
                matte_filter.push_str(&format!(
                    ",boxblur=lr={:.2}:lp=2",
                    softness.clamp(0.0, 16.0)
                ));
            }
            let shrink = cutout.map(|c| c.edge_shrink).unwrap_or(0.0);
            if shrink.abs() > 0.2 {
                // Positive shrink pulls the matte in; negative expands it.
                let shift = (shrink.clamp(-8.0, 8.0) * 12.0).round();
                matte_filter.push_str(&format!(",lut=y='clip((val-({shift}))*1.04,0,255)'"));
            }
            matte_filter.push_str(&format!("[{matte_label}]"));
            filters.push(matte_filter);
            Some(matte_label)
        } else {
            None
        };

        // `geometry_ops` is written as a suffix (`",crop=...,"`) for the
        // decode chain; here it follows an input label, so the leading comma
        // would parse as an empty filter.
        let mut camera_filter = format!("{raw_label}{}", geometry_ops.trim_start_matches(','));
        if let Some(path) = lut_path.as_deref() {
            let escaped = captions::escape_filter_path(path);
            camera_filter.push_str(&format!(
                ",format=rgb24,lut3d=file='{escaped}':interp=tetrahedral"
            ));
        }
        let camera_stream_label = if let Some(matte_label) = matte_label.as_deref() {
            let rgb_label = format!("camera{index}_rgb");
            camera_filter.push_str(&format!(",format=rgb24[{rgb_label}]"));
            filters.push(camera_filter);
            let cutout = overlay.cutout.as_ref();
            let background = cutout
                .map(|cutout| cutout.background.as_str())
                .unwrap_or("none");
            let foreground = format!("camera{index}_fg");
            let blur_pair = if background == "blur" {
                let fg_source = format!("camera{index}_fg_src");
                let bg_source = format!("camera{index}_bg_src");
                filters.push(format!("[{rgb_label}]split=2[{fg_source}][{bg_source}]"));
                Some((fg_source, bg_source))
            } else {
                None
            };
            let foreground_source = blur_pair
                .as_ref()
                .map(|(fg_source, _)| fg_source.clone())
                .unwrap_or_else(|| rgb_label.clone());
            filters.push(format!(
                "[{foreground_source}][{matte_label}]alphamerge[{foreground}]"
            ));
            let out_label = format!("camera_cutout{index}");
            match background {
                "blur" => {
                    let radius = cutout
                        .map(|c| c.blur_radius)
                        .unwrap_or(18.0)
                        .clamp(0.0, 100.0);
                    let blurred = format!("camera{index}_bg_blur");
                    let bg_source = blur_pair
                        .as_ref()
                        .map(|(_, bg_source)| bg_source.clone())
                        .unwrap_or_else(|| rgb_label.clone());
                    filters.push(format!(
                        "[{bg_source}]boxblur=lr={radius:.2}:lp=2[{blurred}]"
                    ));
                    filters.push(format!(
                        "[{blurred}][{foreground}]overlay=0:0:format=auto[{out_label}]"
                    ));
                }
                "color" => {
                    let color = cutout
                        .map(|c| safe_filter_color(&c.color))
                        .unwrap_or_else(|| "0x0f172a".to_string());
                    filters.push(format!(
                        "color=c={color}:s={fit_w}x{fit_h}:r={fps}[{out_label}_bg]"
                    ));
                    filters.push(format!(
                        "[{out_label}_bg][{foreground}]overlay=0:0:format=auto[{out_label}]"
                    ));
                }
                "image" => {
                    if let Some(bg_index) = job.bg_image_input_index {
                        let bg = format!("camera{index}_bg_image");
                        filters.push(format!(
                            "[{bg_index}:v]scale={fit_w}:{fit_h}:force_original_aspect_ratio=increase,crop={fit_w}:{fit_h},format=rgba[{bg}]"
                        ));
                        filters.push(format!(
                            "[{bg}][{foreground}]overlay=0:0:format=auto[{out_label}]"
                        ));
                    } else {
                        // Missing image asset: fall back to the transparent
                        // cutout rather than failing the whole export.
                        filters.push(format!("[{foreground}]null[{out_label}]"));
                    }
                }
                _ => {
                    filters.push(format!("[{foreground}]null[{out_label}]"));
                }
            }
            out_label
        } else {
            let label = format!("camera_stream{index}");
            // Animated pose opacity is applied per frame by the geq stage
            // below; a static mixer would bake the wrong alpha mid-window.
            let opacity_animated = anim.is_some_and(|anim| anim.opacity_varies);
            if overlay.opacity < 1.0 && !opacity_animated {
                camera_filter.push_str(&format!(",colorchannelmixer=aa={:.4}", overlay.opacity));
            }
            camera_filter.push_str(&format!(",format=rgba[{label}]"));
            filters.push(camera_filter);
            label
        };

        // 4. Mask camera video stream (for circle and rounded shapes)
        let chain_duration = fmt_secs(chain_frames as f64 / fps);
        let masked_camera_label = if let Some(&cam_mask_idx) = camera_mask_indices.get(&index) {
            let mask_label = format!("cam_mask_loop{index}");
            let masked_label = format!("camera_masked{index}");
            filters.push(format!(
                "[{cam_mask_idx}:v]format=gray,scale={fit_w}:{fit_h},setsar=1,loop=loop=-1:size=1:start=0,fps={},trim=duration={chain_duration},setpts=PTS-STARTPTS[{mask_label}];\
                 [{camera_stream_label}][{mask_label}]alphamerge[{masked_label}]",
                canvas.fps
            ));
            masked_label
        } else {
            camera_stream_label
        };

        // 5. Shift timestamps to the first piece's output start plus whatever
        // the window clamp cut from its head, then composite on the canvas.
        let first_piece = &job.pieces[0];
        let timed_offset_s = plan.overlays[first_piece.overlay_index].output_start_ms as f64
            / 1000.0
            + first_piece.clamp.cut_out_s;
        let timed_camera_label = if timed_offset_s > 1e-9 {
            let label = format!("camera_timed{index}");
            filters.push(format!(
                "[{masked_camera_label}]setpts=PTS+{:.6}/TB[{label}]",
                timed_offset_s
            ));
            label
        } else {
            masked_camera_label
        };

        // Camera layouts (#5): after the setpts shift the stream's `t` equals
        // output time, so eval=frame expressions here interpolate the pose
        // exactly when the preview does. The geq alpha multiply must run on
        // the fixed-size plane *before* the dynamic scale: geq bakes its
        // working dimensions at init and silently clips to them when fed
        // frames whose size changes per frame. Scaling a straight-alpha rgba
        // frame afterwards interpolates the alpha edge correctly, so
        // `hidden` windows still fade out while the rect animates.
        let mut camera_out_label = timed_camera_label;
        if anim.is_some_and(|anim| anim.opacity_varies) {
            let opacity_expr = camera_pose_expr(
                &camera_pose,
                |keyframe| keyframe.opacity,
                overlay.opacity,
                "T",
            );
            let alpha_label = format!("camera_layout_alpha{index}");
            filters.push(format!(
                "[{camera_out_label}]format=rgba,geq=r='r(X,Y)':g='g(X,Y)':b='b(X,Y)':a='clip(alpha(X,Y)*({opacity_expr}),0,255)'[{alpha_label}]"
            ));
            camera_out_label = alpha_label;
        }
        if rect_animated {
            let w_expr = even_layout_expr(&camera_pose_expr(
                &camera_pose,
                |keyframe| keyframe.width,
                overlay.width,
                "t",
            ));
            let h_expr = even_layout_expr(&camera_pose_expr(
                &camera_pose,
                |keyframe| keyframe.height,
                overlay.height,
                "t",
            ));
            let dyn_label = format!("camera_layout_dyn{index}");
            filters.push(format!(
                "[{camera_out_label}]scale=w='{w_expr}':h='{h_expr}':eval=frame,setsar=1[{dyn_label}]"
            ));
            camera_out_label = dyn_label;
        }
        let overlay_xy = if rect_animated {
            let x_expr = camera_pose_expr(&camera_pose, |keyframe| keyframe.x, overlay.x, "t");
            let y_expr = camera_pose_expr(&camera_pose, |keyframe| keyframe.y, overlay.y, "t");
            format!("x='{x_expr}':y='{y_expr}':eval=frame")
        } else {
            format!("x={overlay_x}:y={overlay_y}")
        };

        let after_camera_label = format!("cam_composite{index}");
        filters.push(format!(
            "[{current_label}][{camera_out_label}]overlay={overlay_xy}:eof_action=pass:enable='{enable}':format=auto[{after_camera_label}]"
        ));
        current_label = after_camera_label;

        // 6. Overlay border stroke directly on top of canvas if present
        if let Some(&border_idx) = camera_border_indices.get(&index) {
            let border_loop_label = format!("cam_border_loop{index}");
            let after_border_label = format!("cam_with_border{index}");
            filters.push(format!(
                "[{border_idx}:v]format=rgba,scale={overlay_w}:{overlay_h},setsar=1,loop=loop=-1:size=1:start=0[{border_loop_label}];\
                 [{current_label}][{border_loop_label}]overlay=x={overlay_x}:y={overlay_y}:eof_action=repeat:enable='{enable}{pose_gate}':format=auto[{after_border_label}]"
            ));
            current_label = after_border_label;
        }
    }

    for (index, mask) in plan.masks.iter().enumerate() {
        if !mask.enabled || mask.end_ms <= mask.start_ms {
            continue;
        }
        validate_mask(mask, project_id, asset_paths, canvas)?;
        // Same absolute-time rule as the camera chains: a mask outside this
        // pass's window can never trigger, so its split/crop branch is dead
        // work — skip building it.
        if (mask.end_ms as f64) <= win_start_ms || (mask.start_ms as f64) >= win_end_ms {
            continue;
        }
        let x_raw = mask
            .rect
            .x
            .round()
            .clamp(0.0, canvas.width.saturating_sub(1) as f64) as u32;
        let y_raw = mask
            .rect
            .y
            .round()
            .clamp(0.0, canvas.height.saturating_sub(1) as f64) as u32;
        let right_raw = (mask.rect.x + mask.rect.width)
            .round()
            .clamp(1.0, canvas.width as f64) as u32;
        let bottom_raw = (mask.rect.y + mask.rect.height)
            .round()
            .clamp(1.0, canvas.height as f64) as u32;

        // Snap outward to even coordinates and dimensions within canvas bounds
        // to prevent YUV420 chroma subsampling truncation from leaving 1px unmasked gaps.
        let x = (x_raw / 2 * 2).min(canvas.width.saturating_sub(2));
        let y = (y_raw / 2 * 2).min(canvas.height.saturating_sub(2));
        let right = (right_raw.div_ceil(2) * 2).min(canvas.width);
        let bottom = (bottom_raw.div_ceil(2) * 2).min(canvas.height);
        let width = right.saturating_sub(x).max(2);
        let height = bottom.saturating_sub(y).max(2);

        let enable = format!(
            "between(t,{},{})",
            seconds(mask.start_ms),
            seconds(mask.end_ms)
        );
        let next_label = format!("mask_composite{index}");
        match mask.mode.as_str() {
            "redact" => {
                let color = safe_filter_color(&mask.redact_color);
                filters.push(format!(
                    "[{current_label}]drawbox=x={x}:y={y}:w={width}:h={height}:color={color}:t=fill:enable='{enable}'[{next_label}]"
                ));
            }
            "blur" | "pixelate" => {
                let base_label = format!("mask_base{index}");
                let source_label = format!("mask_source{index}");
                let filtered_label = format!("mask_filtered{index}");
                filters.push(format!(
                    "[{current_label}]split=2[{base_label}][{source_label}]"
                ));
                let mut region_filter =
                    format!("[{source_label}]crop=w={width}:h={height}:x={x}:y={y}");
                if mask.mode == "blur" {
                    let radius = mask.blur_radius.clamp(1.0, 128.0);
                    if radius > 3.0 {
                        // Multi-scale fast blur approximation: downscale, average blur, upscale.
                        // Up to 100x faster than software gblur and avoids starving hardware encoders.
                        let factor = ((radius / 4.0).round() as u32).clamp(2, 16);
                        let small_w = ((width / factor) / 2 * 2).max(2);
                        let small_h = ((height / factor) / 2 * 2).max(2);
                        region_filter.push_str(&format!(
                            ",scale=w={small_w}:h={small_h}:flags=bilinear,avgblur=sizeX=3:sizeY=3,scale=w={width}:h={height}:flags=bilinear"
                        ));
                    } else {
                        let r = (radius.round() as u32).max(1);
                        region_filter.push_str(&format!(",avgblur=sizeX={r}:sizeY={r}"));
                    }
                } else {
                    let pixel_size = mask.pixel_size.clamp(2, 128) as f64;
                    let small_width = (((width as f64) / pixel_size).round() as u32 / 2 * 2).max(2);
                    let small_height =
                        (((height as f64) / pixel_size).round() as u32 / 2 * 2).max(2);
                    region_filter.push_str(&format!(
                        ",scale=w={small_width}:h={small_height}:flags=neighbor,scale=w={width}:h={height}:flags=neighbor"
                    ));
                }
                region_filter.push_str(&format!("[{filtered_label}]"));
                filters.push(region_filter);
                filters.push(format!(
                    "[{base_label}][{filtered_label}]overlay=x={x}:y={y}:eof_action=pass:enable='{enable}':format=yuv420[{next_label}]"
                ));
            }
            _ => {
                return Err(InternalError::Media("mask mode is unsupported".into()).into());
            }
        }
        current_label = next_label;
    }

    // Overlay items (titles, annotations, images) composite above the camera
    // bubbles and privacy masks but below burned-in captions, matching the
    // editor preview stacking (z-35 above masks at z-30, below captions z-40).
    if let Some(items_plate) = items_plate_label {
        let enable_suffix = items_enable.unwrap_or_default();
        let (plate_x, plate_y) = items_plate_rect
            .map(|(x, y, _, _)| (x, y))
            .unwrap_or((0, 0));
        filters.push(format!(
            "[{current_label}]{items_plate}overlay=x={plate_x}:y={plate_y}:shortest=1:format=yuv420{enable_suffix}[with_items]"
        ));
        current_label = "with_items".to_string();
    }

    // Burned-in captions go through a single libass pass: one `subtitles`
    // filter over a generated .ass script instead of a drawtext chain per cue.
    if plan.caption_mode == "burn-in"
        && !plan.captions.is_empty()
        && plan
            .captions
            .iter()
            .any(|caption| overlaps_window(caption.start_ms, caption.end_ms))
    {
        let caption_dir = std::env::temp_dir().join(format!(
            "rf-captions-{}-{}",
            project_id,
            uuid::Uuid::new_v4()
        ));
        let script_path = captions::write_burn_in_assets(
            &caption_dir,
            &plan.captions,
            canvas.width,
            canvas.height,
        )?;
        // The script and embedded font share the directory, so one guard
        // removes everything once the encode finishes.
        temp_dir_guards.push(TempExportDir(caption_dir));
        filters.push(captions::subtitles_filter(
            &current_label,
            "with_captions",
            &script_path,
        ));
        current_label = "with_captions".to_string();
    }

    // ProRes masters carry 10-bit 4:2:2, so the graph emits that raster
    // directly instead of an 8-bit 4:2:0 pass the encoder would upconvert.
    let final_pix_fmt = if settings.codec == "prores" {
        "yuv422p10le"
    } else {
        match encoder {
            encoding::ExportEncoder::Qsv | encoding::ExportEncoder::Vaapi => "nv12",
            _ => "yuv420p",
        }
    };
    let final_label = "export_output";
    // Re-anchor to zero after the absolute-time window so each emitted file
    // is a normal 0-based stream (no-op suffix for a full pass).
    let reanchor = if abs_pts.is_empty() {
        ""
    } else {
        "setpts=PTS-STARTPTS,"
    };
    // `eof_action=repeat` overlays fed by infinite secondary loops keep
    // emitting clones of the last frame past the main stream's end; `-t` trims
    // them approximately, so a repeat landing exactly on a millisecond
    // boundary can leak through as a duplicated seam frame. Cap the windowed
    // pass at its exact frame count.
    let frame_cap = if pass.standalone {
        String::new()
    } else {
        format!("trim=end_frame={},", window.frame_count)
    };
    // License-driven output cap: when the resolved output is smaller than the
    // canvas (Free tier above 1080p), the composed stream is downscaled at the
    // final node — every pass (standalone, chunk intermediates, GIF/WebP)
    // emits the capped raster, so chunk concat still stream-copies.
    let (out_w, out_h) =
        export_output_dimensions(canvas.width, canvas.height, settings, output_cap);
    let output_scale = if (out_w, out_h) != (canvas.width, canvas.height) {
        format!("scale={out_w}:{out_h}:flags=lanczos,")
    } else {
        String::new()
    };
    // The optional fragments all end in a comma, so the chain must still
    // terminate on a real filter — a bare `[postscale]` (or `[prev]
    // [postscale]` when every fragment is empty) parses as a filterless
    // chain and fails with FFmpeg's "No such filter: ''".
    filters.push(format!(
        "[{current_label}]{reanchor}{frame_cap}{output_scale}null[postscale]"
    ));
    current_label = "postscale".to_string();

    // Keystroke overlay (Pro): keycap badges rasterized into their own plate
    // plane, composited topmost so Pro badges always sit
    // above every other layer, matching the editor preview's z-order. The
    // plate is canvas-sized, so under a license output cap it is scaled to the
    // delivered raster alongside everything else.
    if let Some(keys_plate) = keys_plate_label {
        let enable_suffix = keys_enable.unwrap_or_default();
        let (rect_x, rect_y, rect_w, rect_h) = keys_plate_rect.unwrap_or_default();
        // The plate stream carries absolute-shifted PTS like the other
        // plates, but this composite runs after the output stream's
        // PTS-STARTPTS re-anchor — reset the plate to the same 0-based clock.
        // Under a license output cap the badge plane is scaled to the capped
        // raster, so both the plate dims and its composite origin scale by
        // the output/canvas ratio.
        let keys_source = if (out_w, out_h) != (canvas.width, canvas.height) {
            let scaled_w = ((rect_w as u64 * out_w as u64) / canvas.width as u64).max(1);
            let scaled_h = ((rect_h as u64 * out_h as u64) / canvas.height as u64).max(1);
            filters.push(format!(
                "{keys_plate}setpts=PTS-STARTPTS,scale={scaled_w}:{scaled_h}:flags=lanczos[keys_plate_scaled]"
            ));
            "[keys_plate_scaled]".to_string()
        } else {
            filters.push(format!("{keys_plate}setpts=PTS-STARTPTS[keys_plate_t]"));
            "[keys_plate_t]".to_string()
        };
        let plate_x = (rect_x as u64 * out_w as u64) / canvas.width as u64;
        let plate_y = (rect_y as u64 * out_h as u64) / canvas.height as u64;
        filters.push(format!(
            "[{current_label}]{keys_source}overlay=x={plate_x}:y={plate_y}:shortest=1:format=yuv420{enable_suffix}[with_keys]"
        ));
        current_label = "with_keys".to_string();
    }

    filters.push(format!(
        "[{current_label}]format={final_pix_fmt}[{final_label}]"
    ));
    current_label = final_label.to_string();

    let duration_ms = plan.duration_ms.max(1);
    let is_gif = settings.container == "gif" || settings.preset.starts_with("gif-");
    let is_webp = settings.container == "webp" || settings.preset.starts_with("webp-");
    // Chunk passes render video-only: the mux stage splices in one continuous
    // audio render so no AAC priming discontinuity ever reaches a seam.
    let has_audio = pass.include_audio
        && !is_gif
        && !is_webp
        && append_audio_graph(
            &mut filters,
            plan,
            project_id,
            &input_indices,
            asset_paths,
            &shared.probe,
            duration_ms,
            &audio_seek_by_asset,
            &cancel,
        )?;

    let mut command = crate::process::create_command(ffmpeg_path);
    command
        .arg("-y")
        .args(["-hide_banner", "-loglevel", "error", "-threads", "0"])
        // Machine-readable progress blocks on stderr; the runner parses
        // `out_time=` from them and keeps them out of failure diagnostics.
        .args(["-progress", "pipe:2"]);
    // VAAPI is a device + encoder pair: point it at the render node the startup
    // probe validated. Must precede the inputs, and GIF/WebP renders ignore
    // `encoder` entirely, so they never open the device.
    if !is_gif && !is_webp {
        encoding::append_export_device_args(&mut command, encoder);
    }
    // Hardware decode keeps compressed frames off the CPU-side demux/decode
    // path when a hardware encoder is in use. `auto` picks any working
    // backend (D3D11VA/DXVA2/NVDEC on Windows, VideoToolbox on macOS, VAAPI on
    // Linux) and silently falls back to software when none applies, so it is
    // also safe on image/metadata inputs and GPU-less machines. Software
    // encodes keep a clean software command — including the hardware-retry
    // path, which re-enters here with `ExportEncoder::Software`.
    // Chunk passes cap the filter graph's thread pool so `workers` parallel
    // FFmpeg processes share the machine; standalone passes keep FFmpeg's
    // default threading.
    if pass.threads > 0 {
        command
            .arg("-filter_complex_threads")
            .arg(pass.threads.to_string());
    }
    tracing::debug!(
        project_id = %project_id,
        inputs = %input_specs
            .iter()
            .map(|spec| {
                let seeked = spec
                    .seek_s
                    .map(|seek| format!("@{seek:.3}+{}", spec.duration_s.unwrap_or(0.0)))
                    .unwrap_or_default();
                format!("{}{}", spec.key, seeked)
            })
            .collect::<Vec<_>>()
            .join(","),
        "export: composition pass inputs"
    );
    for spec in &input_specs {
        if let Some(seek_s) = spec.seek_s {
            command.args(["-ss", &fmt_secs(seek_s)]);
        }
        if let Some(duration_s) = spec.duration_s {
            command.args(["-t", &fmt_secs(duration_s)]);
        }
        if spec.hwaccel {
            command.args(["-hwaccel", "auto"]);
        }
        command
            .args(["-thread_queue_size", "128"])
            .arg("-i")
            .arg(&spec.path);
    }
    if let Some(frame_plan) = &cursor_plan {
        // The generated overlay stream is a transparent `yuva420p` rawvideo
        // feed over stdin; frame timestamps come from the declared rate.
        // Planes pack side-by-side at their own bounding rects, so the stream
        // is `sum(w)` wide and `max(h)` tall. Shipping alpha-carrying YUV
        // (rather than RGBA) skips the per-plane swscale the `overlay` filter
        // would otherwise insert, and moves 2.5 bytes per pixel instead of 4.
        let (plate_width, plate_height) = (frame_plan.stream_width, frame_plan.stream_height);
        let queue_size = stdin_thread_queue_size(cursor::yuva420p_len(plate_width, plate_height));
        command
            .args(["-f", "rawvideo", "-pix_fmt", "yuva420p"])
            .args(["-s", &format!("{}x{}", plate_width, plate_height)])
            .args(["-r", &canvas.fps.to_string()])
            .args(["-thread_queue_size", &queue_size.to_string()])
            .arg("-i")
            .arg("-");
    }
    if is_gif {
        let (gif_fps, dither_opt, max_width) = match settings.preset.as_str() {
            "gif-fast" => (15, "bayer:bayer_scale=4", Some(640)),
            "gif-high-quality" => (30, "floyd_steinberg", None),
            _ => (20, "bayer:bayer_scale=3", Some(960)),
        };
        let scale_filter = if let Some(max_w) = max_width {
            format!("scale='trunc(min(iw,{max_w})/2)*2':-2:flags=lanczos:threads=auto,")
        } else {
            String::new()
        };
        filters.push(format!(
            "[{current_label}]fps={gif_fps},{scale_filter}split[gif_v1][gif_v2];[gif_v1]palettegen=stats_mode=diff:reserve_transparent=0[gif_pal];[gif_v2][gif_pal]paletteuse=dither={dither_opt}[gif_out]"
        ));
        current_label = "gif_out".to_string();
    } else if is_webp {
        let (webp_fps, max_width) = match settings.preset.as_str() {
            "webp-fast" => (15, Some(800)),
            "webp-high-quality" | "webp-lossless" => (30, None),
            _ => (24, Some(1280)),
        };
        let scale_filter = if let Some(max_w) = max_width {
            format!("scale='trunc(min(iw,{max_w})/2)*2':-2:flags=lanczos:threads=auto,")
        } else {
            String::new()
        };
        filters.push(format!(
            "[{current_label}]fps={webp_fps},{scale_filter}format=yuv420p[webp_out]"
        ));
        current_label = "webp_out".to_string();
    }

    // VAAPI consumes hardware frames only, so the mapped label must carry
    // `vaapi` frames. Upload after every software stage — including the final
    // format conversion above — and only for the encode path: GIF/WebP append
    // their own palette/scale stages and never use `encoder`.
    if encoder == encoding::ExportEncoder::Vaapi && !is_gif && !is_webp {
        let (stage, label) = encoding::vaapi_export_upload(&current_label);
        filters.push(stage);
        current_label = label.to_string();
    }

    let filter_script_content = filters.join(";\n");
    let filter_script_path = std::env::temp_dir().join(format!(
        "rf-filter-complex-{}-{}.txt",
        project_id,
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&filter_script_path, filter_script_content.as_bytes())
        .map_err(|err| InternalError::Storage(format!("write filter complex script: {err}")))?;
    temp_mask_guards.push(TempMaskFile(filter_script_path.clone()));

    command
        .arg("-/filter_complex")
        .arg(&filter_script_path)
        .args(["-map", &format!("[{current_label}]")]);
    if is_gif || is_webp || !has_audio {
        command.arg("-an");
    } else {
        command.args(["-map", "[aout]"]);
    }
    if is_gif {
        command.args(["-c:v", "gif", "-loop", "0", "-f", "gif"]);
    } else if is_webp {
        let (lossless, quality, compression_level) = match settings.preset.as_str() {
            "webp-lossless" => ("1", "100", "4"),
            "webp-high-quality" => ("0", "90", "4"),
            "webp-fast" => ("0", "60", "2"),
            _ => ("0", "75", "4"),
        };
        command.args([
            "-c:v",
            "libwebp_anim",
            "-loop",
            "0",
            "-lossless",
            lossless,
            "-q:v",
            quality,
            "-compression_level",
            compression_level,
            "-f",
            "webp",
        ]);
    } else {
        encoding::append_export_video_args(
            &mut command,
            settings,
            encoder,
            canvas.fps,
            out_w,
            out_h,
        );
        if has_audio {
            command.args(export_audio_args(settings));
        }
        // Embedded chapters and faststart belong to the finished file only —
        // chunk intermediates defer both to the concat mux stage. `hvc1`
        // tags HEVC as Apple-player-compatible; chunk passes stay untagged
        // (mpegts has no brand concept) and the mux stage tags the result.
        if pass.standalone {
            command.args(hvc1_tag_args(settings));
            if let Some(idx) = chapters_input_index {
                command.args(["-map_chapters", &idx.to_string()]);
            }
            command.args(["-movflags", export_movflags(settings)]);
            if let Some(muxer) = export_forced_muxer(settings) {
                command.args(["-f", muxer]);
            }
        }
    }
    // Chunk intermediates are stream-copied slices — MPEG-TS for H.264/HEVC,
    // MOV for ProRes (TS cannot carry it) — and the concat list pins each
    // slice's exact frame-count duration.
    if !pass.standalone && !is_gif && !is_webp {
        let (_, muxer) = chunk_intermediate(settings);
        command.args(["-f", muxer]);
    }
    command.args(["-t", &win_len_s]);
    if pass.threads > 0 && encoder == encoding::ExportEncoder::Software {
        command.arg("-threads").arg(pass.threads.to_string());
    }
    command.arg(output_path);

    run_export_ffmpeg(
        &mut command,
        &cancel,
        halt,
        output_path,
        "timeline composition",
        Some(window.duration_ms),
        cursor_plan,
        Some(on_progress),
    )?;
    Ok(RenderOutcome {
        has_audio,
        ..Default::default()
    })
}

/// Audio is normalized to one canonical sample format so every piece, gap and
/// track can be joined by `concat`/`amix` without an implicit resample.
const AUDIO_SAMPLE_RATE: u32 = 48_000;
/// Fade applied on each side of a source discontinuity. Short enough to be
/// inaudible, long enough to kill the click of starting/stopping mid-waveform.
const AUDIO_DECLICK_S: f64 = 0.005;

fn audio_format_filter() -> String {
    format!("aformat=sample_fmts=fltp:sample_rates={AUDIO_SAMPLE_RATE}:channel_layouts=stereo")
}

fn audio_micros(seconds: f64) -> i64 {
    (seconds * 1_000_000.0).round() as i64
}

/// One audio segment resolved into the linear per-track graph.
struct AudioPiece {
    segment: RenderSegment,
    /// Resolved input specifier (`[2:a:0]`).
    input: String,
    /// Source range already rebased by the input `-ss` offset.
    trim_start_s: f64,
    trim_end_s: f64,
    output_start_ms: u64,
    output_end_ms: u64,
    volume: f64,
}

impl AudioPiece {
    fn duration_ms(&self) -> u64 {
        self.output_end_ms.saturating_sub(self.output_start_ms)
    }

    fn duration_s(&self) -> f64 {
        (self.duration_ms() as f64 / 1000.0).max(1e-3)
    }
}

fn audio_piece_is_source_continuous(left: &AudioPiece, right: &AudioPiece) -> bool {
    left.segment.asset_id == right.segment.asset_id
        && left.segment.stream_index == right.segment.stream_index
        && same_f64(left.trim_end_s, right.trim_start_s)
}

/// True when every source range in the track advances forward in output order:
/// `asegment` can then split one decode pass into the pieces it needs.
fn audio_pieces_route_cleanly(pieces: &[AudioPiece]) -> bool {
    let mut last_end: HashMap<(&str, Option<i32>), f64> = HashMap::new();
    for piece in pieces {
        let key = (piece.segment.asset_id.as_str(), piece.segment.stream_index);
        if let Some(previous_end) = last_end.get(&key) {
            if piece.trim_start_s + 1e-9 < *previous_end {
                return false;
            }
        }
        last_end.insert(key, piece.trim_end_s);
    }
    true
}

/// True when two pieces overlap in output time; such a track falls back to the
/// per-segment delay/mix graph because concatenation cannot express overlap.
fn audio_pieces_overlap(pieces: &[AudioPiece]) -> bool {
    pieces
        .windows(2)
        .any(|pair| pair[1].output_start_ms < pair[0].output_end_ms)
}

fn push_silence_gap(filters: &mut Vec<String>, duration_s: f64, label: &str) {
    filters.push(format!(
        "anullsrc=channel_layout=stereo:sample_rate={AUDIO_SAMPLE_RATE},atrim=duration={duration_s:.6},asetpts=PTS-STARTPTS[{label}]"
    ));
}

/// Resolve the per-piece declick flags: a fade is only needed when the source
/// is discontinuous (or silent) on that side.
fn audio_declick_flags(pieces: &[AudioPiece]) -> Vec<(bool, bool)> {
    pieces
        .iter()
        .enumerate()
        .map(|(index, piece)| {
            let previous_end = if index == 0 {
                None
            } else {
                pieces.get(index - 1).map(|previous| previous.output_end_ms)
            };
            let declick_in = match (index.checked_sub(1), previous_end) {
                (Some(previous_index), Some(previous_end)) => {
                    piece.output_start_ms > previous_end
                        || !audio_piece_is_source_continuous(&pieces[previous_index], piece)
                }
                _ => true,
            };
            let declick_out = match pieces.get(index + 1) {
                Some(next) => {
                    next.output_start_ms > piece.output_end_ms
                        || !audio_piece_is_source_continuous(piece, next)
                }
                None => true,
            };
            (declick_in, declick_out)
        })
        .collect()
}

/// Emit one piece's `asetpts → atempo → volume/fades → declick → exact length`
/// chain from an already-cut source label.
fn push_audio_piece_chain(
    filters: &mut Vec<String>,
    piece: &AudioPiece,
    source: &str,
    declick_in: bool,
    declick_out: bool,
    label: &str,
) {
    let duration_ms = piece.duration_ms().max(1);
    let duration_s = piece.duration_s();
    let mut chain = format!("{source}{},asetpts=PTS-STARTPTS", audio_format_filter());
    if (piece.segment.speed - 1.0).abs() > f64::EPSILON {
        chain.push_str(&atempo_filter(piece.segment.speed));
    }
    if let Some(custom_filter) = &piece.segment.audio_filter {
        chain.push_str(&format!(",{custom_filter}"));
    } else {
        chain.push_str(&format!(",volume={:.4}", piece.volume));
        if let Some(fade_in_ms) = piece.segment.fade_in_ms.filter(|value| *value > 0.0) {
            chain.push_str(&format!(",afade=t=in:st=0:d={:.6}", fade_in_ms / 1000.0));
        }
        if let Some(fade_out_ms) = piece.segment.fade_out_ms.filter(|value| *value > 0.0) {
            let fade_duration = fade_out_ms.min(duration_ms as f64);
            let fade_start = (duration_ms as f64 - fade_duration).max(0.0);
            chain.push_str(&format!(
                ",afade=t=out:st={:.6}:d={:.6}",
                fade_start / 1000.0,
                fade_duration / 1000.0
            ));
        }
    }
    let declick_s = AUDIO_DECLICK_S.min(duration_s / 4.0);
    if declick_s > 0.0 {
        if declick_in {
            chain.push_str(&format!(",afade=t=in:st=0:d={declick_s:.6}"));
        }
        if declick_out {
            chain.push_str(&format!(
                ",afade=t=out:st={:.6}:d={:.6}",
                (duration_s - declick_s).max(0.0),
                declick_s
            ));
        }
    }
    // `apad` + `atrim` pins the piece to exactly its output slot, so the
    // concatenated track cannot accumulate sample drift across hundreds of cuts.
    chain.push_str(&format!(
        ",apad=pad_dur={duration_s:.6},atrim=duration={duration_s:.6}[{label}]"
    ));
    filters.push(chain);
}

/// One `asegment` per input group, returning the source label of every piece.
/// Unused splits are drained to `anullsink` so FFmpeg never sees an unconnected
/// output.
fn build_asegment_audio_sources(
    filters: &mut Vec<String>,
    pieces: &[AudioPiece],
    label_seq: &mut usize,
) -> Vec<String> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, piece) in pieces.iter().enumerate() {
        match groups.iter_mut().find(|(input, _)| *input == piece.input) {
            Some((_, members)) => members.push(index),
            None => groups.push((piece.input.clone(), vec![index])),
        }
    }

    let mut sources = vec![String::new(); pieces.len()];
    for (input, members) in groups {
        let mut boundaries: Vec<i64> = members
            .iter()
            .flat_map(|&index| {
                [
                    audio_micros(pieces[index].trim_start_s),
                    audio_micros(pieces[index].trim_end_s),
                ]
            })
            .collect();
        boundaries.sort_unstable();
        boundaries.dedup();
        let output_base = *label_seq;
        *label_seq += boundaries.len() + 1;
        let outputs: Vec<String> = (0..=boundaries.len())
            .map(|index| format!("audio_split{output_base}_{index}"))
            .collect();
        let timestamps = boundaries
            .iter()
            .map(|value| format!("{:.6}", *value as f64 / 1_000_000.0))
            .collect::<Vec<_>>()
            .join("|");
        let mut split = format!("{input}asegment=timestamps={timestamps}");
        for output in &outputs {
            split.push_str(&format!("[{output}]"));
        }
        filters.push(split);

        let mut used = vec![false; outputs.len()];
        for &piece_index in &members {
            let start = audio_micros(pieces[piece_index].trim_start_s);
            let Some(boundary_index) = boundaries.binary_search(&start).ok() else {
                continue;
            };
            let output_index = boundary_index + 1;
            used[output_index] = true;
            sources[piece_index] = format!("[{}]", outputs[output_index]);
        }
        for (index, output) in outputs.iter().enumerate() {
            if !used[index] {
                filters.push(format!("[{output}]anullsink"));
            }
        }
    }
    sources
}

/// Per-piece `atrim` sources for a track whose source order is not monotonic.
fn build_atrim_audio_sources(
    filters: &mut Vec<String>,
    pieces: &[AudioPiece],
    label_seq: &mut usize,
) -> Vec<String> {
    pieces
        .iter()
        .map(|piece| {
            let label = format!("audio_trim{}", *label_seq);
            *label_seq += 1;
            filters.push(format!(
                "{}atrim=start={:.6}:end={:.6}[{label}]",
                piece.input, piece.trim_start_s, piece.trim_end_s
            ));
            format!("[{label}]")
        })
        .collect()
}

/// Join a track's pieces and gaps in output order and pin it to the export
/// duration.
fn assemble_audio_track(
    filters: &mut Vec<String>,
    pieces: &[AudioPiece],
    sources: &[String],
    declick: &[(bool, bool)],
    track_label: &str,
    duration_ms: u64,
    label_seq: &mut usize,
) {
    let duration_s = (duration_ms as f64 / 1000.0).max(0.001);
    let mut inputs: Vec<String> = Vec::new();
    let mut previous_end = 0u64;
    for (index, piece) in pieces.iter().enumerate() {
        if piece.output_start_ms > previous_end {
            let gap_s = (piece.output_start_ms - previous_end) as f64 / 1000.0;
            let gap_label = format!("audio_gap{}", *label_seq);
            *label_seq += 1;
            push_silence_gap(filters, gap_s, &gap_label);
            inputs.push(format!("[{gap_label}]"));
        }
        let (declick_in, declick_out) = declick.get(index).copied().unwrap_or((true, true));
        let label = format!("audio_piece{}", *label_seq);
        *label_seq += 1;
        push_audio_piece_chain(
            filters,
            piece,
            &sources[index],
            declick_in,
            declick_out,
            &label,
        );
        inputs.push(format!("[{label}]"));
        previous_end = previous_end.max(piece.output_end_ms);
    }

    let joined = if inputs.len() == 1 {
        inputs[0].clone()
    } else {
        let concat_label = format!("audio_concat_{track_label}");
        filters.push(format!(
            "{}concat=n={}:v=0:a=1[{concat_label}]",
            inputs.join(""),
            inputs.len()
        ));
        format!("[{concat_label}]")
    };
    filters.push(format!(
        "{joined}apad,atrim=duration={duration_s:.6}[{track_label}]"
    ));
}

/// Overlap-preserving fallback: per-segment `adelay` + the track's own `amix`.
fn assemble_overlapping_audio_track(
    filters: &mut Vec<String>,
    pieces: &[AudioPiece],
    sources: &[String],
    declick: &[(bool, bool)],
    track_label: &str,
    duration_ms: u64,
    label_seq: &mut usize,
) {
    let duration_s = (duration_ms as f64 / 1000.0).max(0.001);
    let mut delayed: Vec<String> = Vec::new();
    for (index, piece) in pieces.iter().enumerate() {
        let (declick_in, declick_out) = declick.get(index).copied().unwrap_or((true, true));
        let piece_label = format!("audio_overlap_piece{}", *label_seq);
        *label_seq += 1;
        push_audio_piece_chain(
            filters,
            piece,
            &sources[index],
            declick_in,
            declick_out,
            &piece_label,
        );
        let delayed_label = format!("audio_overlap_delay{}", *label_seq);
        *label_seq += 1;
        filters.push(format!(
            "[{piece_label}]adelay={}:all=1,apad=pad_dur={duration_s:.6}[{delayed_label}]",
            piece.output_start_ms
        ));
        delayed.push(format!("[{delayed_label}]"));
    }
    if delayed.is_empty() {
        return;
    }
    filters.push(format!(
        "{}amix=inputs={}:duration=longest:normalize=0,atrim=duration={duration_s:.6}[{track_label}]",
        delayed.join(""),
        delayed.len()
    ));
}

/// Append the audio graph to `filters` and return whether `[aout]` was emitted.
///
/// Each track is built linearly in output order: either one `asegment` decode
/// split into its pieces, per-piece `atrim`s for reordered clips, or the legacy
/// delay/mix only when pieces genuinely overlap. Pieces are joined by `concat`
/// (gaps become `anullsrc`) and the tracks are mixed once, so the graph is
/// O(tracks + pieces) instead of one full-length stream per segment.
///
/// Called by the standalone pass directly and, for chunked exports, by the
/// dedicated audio render in `render_timeline_chunked`, and by the GPU encode
/// sidecar — all three share this one implementation.
#[allow(clippy::too_many_arguments)]
fn append_audio_graph(
    filters: &mut Vec<String>,
    plan: &RenderPlan,
    project_id: &str,
    input_indices: &HashMap<String, usize>,
    asset_paths: &HashMap<String, PathBuf>,
    probe: &ProbeCache,
    duration_ms: u64,
    source_seek_s: &HashMap<String, f64>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<bool> {
    let audio_tracks = plan
        .audio_tracks
        .as_ref()
        .map(|tracks| tracks.iter().collect::<Vec<_>>())
        .unwrap_or_else(|| plan.audio.iter().collect::<Vec<_>>());
    let mut track_labels: Vec<String> = Vec::new();
    let mut label_seq = 0usize;

    for (track_index, track) in audio_tracks.iter().enumerate() {
        if track.muted {
            continue;
        }
        let fallback = RenderSegment {
            asset_id: track.asset_id.clone(),
            stream_index: track.stream_index,
            volume: Some(track.volume),
            speed: 1.0,
            fade_in_ms: None,
            fade_out_ms: None,
            volume_keyframes: None,
            audio_filter: None,
            source_in_ms: 0,
            source_out_ms: duration_ms,
            output_start_ms: 0,
            output_end_ms: duration_ms,
            source_width: None,
            source_height: None,
        };
        let uses_legacy_fallback = track.segments.is_empty();
        let mut segments = if uses_legacy_fallback {
            vec![fallback]
        } else {
            track.segments.clone()
        };
        segments.sort_by_key(|segment| (segment.output_start_ms, segment.output_end_ms));

        let mut pieces: Vec<AudioPiece> = Vec::with_capacity(segments.len());
        for segment in segments {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(InternalError::Media("export cancelled".into()).into());
            }
            validate_segment_known(&segment, project_id, asset_paths)?;
            if segment.output_end_ms <= segment.output_start_ms {
                continue;
            }
            let volume = segment.volume.unwrap_or(track.volume).clamp(0.0, 2.0);
            let input_index = *input_indices.get(&segment.asset_id).ok_or_else(|| {
                InternalError::Media("audio track references an unknown asset".into())
            })?;
            let asset_path = asset_paths.get(&segment.asset_id).ok_or_else(|| {
                InternalError::Media("audio track references an unknown asset".into())
            })?;
            let stream_index = if uses_legacy_fallback {
                segment.stream_index.or(track.stream_index)
            } else {
                segment.stream_index
            };
            let Some(input) = resolve_audio_stream_specifier(
                probe,
                asset_path,
                &segment.asset_id,
                input_index,
                stream_index,
            )?
            else {
                continue;
            };
            // An input-side `-ss` rebases the source timeline to zero, so every
            // trim timestamp shifts by the same seek.
            let seek_s = source_seek_s
                .get(&segment.asset_id)
                .copied()
                .unwrap_or(0.0)
                .max(0.0);
            let trim_start_s = (segment.source_in_ms as f64 / 1000.0 - seek_s).max(0.0);
            let trim_end_s =
                (segment.source_out_ms as f64 / 1000.0 - seek_s).max(trim_start_s + 0.001);
            pieces.push(AudioPiece {
                output_start_ms: segment.output_start_ms,
                output_end_ms: segment.output_end_ms,
                segment,
                input,
                trim_start_s,
                trim_end_s,
                volume,
            });
        }
        if pieces.is_empty() {
            continue;
        }

        let track_label = format!("audio_track{track_index}");
        let declick = audio_declick_flags(&pieces);
        let sources = if audio_pieces_overlap(&pieces) {
            let sources = build_atrim_audio_sources(filters, &pieces, &mut label_seq);
            assemble_overlapping_audio_track(
                filters,
                &pieces,
                &sources,
                &declick,
                &track_label,
                duration_ms,
                &mut label_seq,
            );
            track_labels.push(format!("[{track_label}]"));
            continue;
        } else if audio_pieces_route_cleanly(&pieces) {
            build_asegment_audio_sources(filters, &pieces, &mut label_seq)
        } else {
            build_atrim_audio_sources(filters, &pieces, &mut label_seq)
        };
        assemble_audio_track(
            filters,
            &pieces,
            &sources,
            &declick,
            &track_label,
            duration_ms,
            &mut label_seq,
        );
        track_labels.push(format!("[{track_label}]"));
    }

    let duration_s = (duration_ms as f64 / 1000.0).max(0.001);
    if track_labels.len() == 1 {
        filters.push(format!(
            "{}atrim=duration={duration_s:.6}[aout]",
            track_labels[0]
        ));
    } else if !track_labels.is_empty() {
        filters.push(format!(
            "{}amix=inputs={}:duration=longest:normalize=0,atrim=duration={duration_s:.6}[aout]",
            track_labels.join(""),
            track_labels.len(),
        ));
    }
    Ok(!track_labels.is_empty())
}

/// Per-asset `(seek_s, duration_s)` decode window for a dedicated audio pass.
///
/// Seeking the input past the head (`-ss`) is what actually saves work on a
/// long recording whose timeline starts near the end: `-t` alone still decodes
/// everything from 0 up to the bound. `append_audio_graph` subtracts the same
/// seek from every `atrim` timestamp so the graph sees rebased input times.
fn audio_input_windows(plan: &RenderPlan, duration_ms: u64) -> HashMap<String, (f64, f64)> {
    let mut spans: HashMap<String, (u64, u64)> = HashMap::new();
    let tracks: Vec<&RenderPlanAudio> = plan
        .audio_tracks
        .as_ref()
        .map(|tracks| tracks.iter().collect())
        .unwrap_or_else(|| plan.audio.iter().collect());
    for track in tracks {
        if track.muted {
            continue;
        }
        if track.segments.is_empty() {
            spans
                .entry(track.asset_id.clone())
                .and_modify(|span| span.1 = span.1.max(duration_ms))
                .or_insert((0, duration_ms));
            continue;
        }
        for segment in &track.segments {
            spans
                .entry(segment.asset_id.clone())
                .and_modify(|span| {
                    span.0 = span.0.min(segment.source_in_ms);
                    span.1 = span.1.max(segment.source_out_ms);
                })
                .or_insert((segment.source_in_ms, segment.source_out_ms));
        }
    }
    spans
        .into_iter()
        .map(|(asset_id, (in_ms, out_ms))| {
            let seek_s = floor_to_ms(in_ms as f64 / 1000.0 - SEEK_PREROLL_S).max(0.0);
            let duration_s = (out_ms as f64 / 1000.0 - seek_s + SEEK_TAIL_MARGIN_S).max(0.1);
            (asset_id, (seek_s, duration_s))
        })
        .collect()
}

/// One `-i` argument for the composition command: the file plus an optional
/// `-ss`/`-t` decode window and whether hardware decode applies.
struct InputSpec {
    key: String,
    path: PathBuf,
    seek_s: Option<f64>,
    duration_s: Option<f64>,
    hwaccel: bool,
}

/// One segment's demand on a source file, already cut to the pass window.
struct SourceRequest {
    asset_id: String,
    stream_index: Option<i32>,
    source_in_s: f64,
    source_out_s: f64,
}

/// Decode window of one `-ss`/`-t -i` input.
struct SourceWindow {
    asset_id: String,
    stream_index: Option<i32>,
    seek_s: f64,
    end_s: f64,
}

struct SegmentInputPlan {
    inputs: Vec<SourceWindow>,
    /// request index → `inputs` index.
    assignment: Vec<usize>,
}

/// Decode starts this far before the first needed frame so `-ss` always has
/// keyframe slack, and runs this far past the last one for decoder flush.
const SEEK_PREROLL_S: f64 = 0.5;
const SEEK_TAIL_MARGIN_S: f64 = 1.0;
/// Two requests on the same source fuse when the later one starts within this
/// gap of the earlier one's end — replaying a small span beats a second
/// demuxer/decoder on the file.
const COALESCE_GAP_S: f64 = 2.0;
/// Beyond this many seeked inputs the per-input demuxer/decoder cost loses to
/// simply decoding the whole asset once, so the caller falls back to the
/// legacy one-input-per-asset layout.
const MAX_SEEK_INPUTS: usize = 24;

/// Palette-quantized GIF encodes grow quadratically and animated WebP frames
/// are buffered for whole-animation compression; browsers also struggle with
/// long loops, so anything past this needs a Selected range export.
const MAX_ANIMATION_DURATION_MS: u64 = 60_000;

fn floor_to_ms(value: f64) -> f64 {
    (value * 1000.0).floor() / 1000.0
}

/// Group segment requests into `-ss`-seeked inputs. A request reuses the most
/// recently opened window of the same (asset, stream) only when it continues
/// forward within `COALESCE_GAP_S` — backward or reordered playback gets its
/// own input rather than in-graph buffering of a rewound stream. `None` when
/// the segment windows alone reach `MAX_SEEK_INPUTS` (the caller adds the
/// camera overlay count before deciding).
fn plan_segment_inputs(requests: &[SourceRequest]) -> Option<SegmentInputPlan> {
    let mut inputs: Vec<SourceWindow> = Vec::new();
    let mut assignment = Vec::with_capacity(requests.len());
    for request in requests {
        let reuse = inputs
            .iter()
            .rposition(|window| {
                window.asset_id == request.asset_id && window.stream_index == request.stream_index
            })
            .filter(|&index| {
                let gap = request.source_in_s - inputs[index].end_s;
                (-1e-6..=COALESCE_GAP_S).contains(&gap)
            });
        let window_index = match reuse {
            Some(index) => {
                inputs[index].end_s = inputs[index].end_s.max(request.source_out_s);
                index
            }
            None => {
                if inputs.len() >= MAX_SEEK_INPUTS {
                    return None;
                }
                inputs.push(SourceWindow {
                    asset_id: request.asset_id.clone(),
                    stream_index: request.stream_index,
                    seek_s: floor_to_ms(request.source_in_s - SEEK_PREROLL_S).max(0.0),
                    end_s: request.source_out_s,
                });
                inputs.len() - 1
            }
        };
        assignment.push(window_index);
    }
    Some(SegmentInputPlan { inputs, assignment })
}

/// Where a camera overlay's filter chain cuts into its source when the pass
/// window slices it: how much output time to drop from the head, how long the
/// clamped chain runs, and the source range it decodes.
#[derive(Clone, Copy)]
struct CameraClamp {
    /// Output-time seconds dropped from the overlay head (frame-grid aligned).
    cut_out_s: f64,
    /// Length of the clamped overlay chain, output seconds.
    chain_dur_s: f64,
    /// Source-second range the chain trims to (delay-corrected when cut).
    src_in_s: f64,
    src_out_s: f64,
}

/// Clamp a camera overlay to a composition window with ~1 s of decode padding
/// on both sides so boundary chunks still composite the bubble. `None` when
/// the overlay never intersects the window. `video_delay_s` is the asset's
/// `ProbeCache::video_start_delay_s`; like the segment rule it only applies
/// when the overlay's source_in precedes the first video frame, and only to a
/// real cut (a fresh STARTPTS anchor). A full-window pass yields
/// `cut_out_s = 0` and the overlay's whole duration — identical to the legacy
/// chain apart from the `-ss` input.
#[allow(clippy::too_many_arguments)]
fn camera_window_clamp(
    out_start_ms: u64,
    out_end_ms: u64,
    source_in_ms: u64,
    source_out_ms: u64,
    speed: f64,
    fps: f64,
    win_start_ms: f64,
    win_end_ms: f64,
    video_delay_s: f64,
) -> Option<CameraClamp> {
    if (out_end_ms as f64) <= win_start_ms || (out_start_ms as f64) >= win_end_ms {
        return None;
    }
    let fps = fps.max(1.0);
    let rel = ((win_start_ms - 1000.0 - out_start_ms as f64) / 1000.0).max(0.0);
    let cut_frames = (rel * fps).floor().max(0.0) as u64;
    let cut_out_s = cut_frames as f64 / fps;
    let clamped_end_ms = (out_end_ms as f64).min(win_end_ms + 1000.0);
    // Length on the canvas frame grid: the overlay's own start/end frame
    // indices, minus the frames the window cut from its head.
    let total_frames = output_frame_index(clamped_end_ms, fps)
        .saturating_sub(output_frame_index(out_start_ms as f64, fps));
    let chain_frames = total_frames.saturating_sub(cut_frames);
    if chain_frames == 0 {
        return None;
    }
    let chain_dur_s = chain_frames as f64 / fps;
    let mut src_in_s = source_in_ms as f64 / 1000.0 + cut_out_s * speed;
    if cut_out_s > 0.0 {
        src_in_s += (video_delay_s - source_in_ms as f64 / 1000.0).max(0.0);
    }
    let src_out_s = (source_out_ms as f64 / 1000.0).min(src_in_s + chain_dur_s * speed);
    Some(CameraClamp {
        cut_out_s,
        chain_dur_s,
        src_in_s,
        src_out_s,
    })
}

/// `source_in` for a segment cut mid-way into the pass window. When the
/// segment began before the video stream's first frame (B-frame delay), the
/// standalone pass's `STARTPTS` anchor seats that first frame at
/// `video_delay_s`, so a mid-segment cut must aim past the offset to land on
/// the same frame the unchunked render emits.
fn corrected_source_in_s(source_in_ms: u64, cut_in_s: f64, speed: f64, video_delay_s: f64) -> f64 {
    let base = source_in_ms as f64 / 1000.0;
    if cut_in_s <= 1e-9 {
        return base;
    }
    base + cut_in_s * speed + (video_delay_s - base).max(0.0)
}

/// Frame index of an output timestamp on the canvas grid. Segment lengths are
/// measured in frames (not milliseconds) so a cut that lands between two frame
/// boundaries can never accumulate drift against the audio track.
pub(crate) fn output_frame_index(ms: f64, fps: f64) -> u64 {
    if !ms.is_finite() || ms <= 0.0 || !fps.is_finite() || fps <= 0.0 {
        return 0;
    }
    (ms * fps / 1000.0).round().max(0.0) as u64
}

/// A segment's `[start, end)` within a composition window, in window-local
/// frames. Both ends clamp to the window, and the window's own last frame is
/// inclusive-by-count so a segment reaching the window end always covers the
/// final frame (`ceil(duration·fps)`).
pub(crate) fn window_frame_span(
    window: &CompositionWindow,
    fps: f64,
    start_ms: f64,
    end_ms: f64,
) -> Option<(u64, u64)> {
    let fps = fps.max(1.0);
    let win_start_ms = window.start_ms();
    let win_end_ms = window.end_ms();
    let window_end_frame = window.first_frame + window.frame_count;
    let start_frame = if start_ms <= win_start_ms + 1e-6 {
        window.first_frame
    } else {
        output_frame_index(start_ms, fps).clamp(window.first_frame, window_end_frame)
    };
    let end_frame = if end_ms >= win_end_ms - 1e-6 {
        window_end_frame
    } else {
        output_frame_index(end_ms, fps).clamp(window.first_frame, window_end_frame)
    };
    (end_frame > start_frame).then(|| {
        (
            start_frame - window.first_frame,
            end_frame - window.first_frame,
        )
    })
}

/// Stdin queue depth for the rawvideo plate feed: keep ~96 MiB of frames in
/// flight so producer stalls don't starve the encoder, bounded so a 4K
/// dual-plane feed stays reasonable.
fn stdin_thread_queue_size(frame_bytes: usize) -> usize {
    (96 * 1024 * 1024 / frame_bytes.max(1)).clamp(4, 32)
}

/// An intersecting segment within the pass window, in plan order.
struct SegmentJob {
    segment_index: usize,
    /// Index into the `SourceRequest`/`SegmentInputPlan::assignment` vectors.
    request_index: usize,
    clamped_start: f64,
    clamped_end: f64,
    cut_in_s: f64,
}

/// A run of output-contiguous camera overlays that share one source and every
/// visual property. Smart Cut turns one camera clip into hundreds of pieces;
/// compositing them as one track keeps a single decoder/chain (and one
/// compositor camera slot) instead of one per piece.
#[derive(Debug, Clone)]
pub(crate) struct CameraTrack {
    /// Overlay indices in plan order; output-contiguous with equal props.
    pub pieces: Vec<usize>,
    pub start_ms: u64,
    pub end_ms: u64,
}

impl CameraTrack {
    pub(crate) fn first_overlay(&self) -> usize {
        self.pieces[0]
    }

    pub(crate) fn is_renderable(&self, duration_ms: u64) -> bool {
        self.end_ms > 0 && self.start_ms < duration_ms
    }
}

/// A camera track's pieces that intersect one composition window, with their
/// clamped source ranges and the shared input/seek they decode from.
struct CameraTrackJob {
    track_index: usize,
    pieces: Vec<CameraPieceJob>,
    input_index: usize,
    seek_s: f64,
    /// Resolved cutout matte input (same seek window as the camera input).
    matte_input_index: Option<usize>,
    /// Matte seek offset and the camera stream's start delay, so matte trims
    /// stay aligned with the camera's container timestamps.
    matte_seek_s: f64,
    matte_delay_s: f64,
    /// Background-image input for `cutout.background = image`.
    bg_image_input_index: Option<usize>,
}

#[derive(Clone, Copy)]
struct CameraPieceJob {
    overlay_index: usize,
    clamp: CameraClamp,
}

/// Per-track camera-layout animation state (#5): the decode/geometry plane
/// sized to the union of the base rect and every pose keyframe (like the
/// compositor's `camera_decode_size`), plus which pose fields actually move so
/// a layout that only fades doesn't pay for an eval=frame rescale.
struct CameraLayoutAnim {
    plane_w: u32,
    plane_h: u32,
    rect_varies: bool,
    opacity_varies: bool,
    pose_first_ms: u64,
    pose_last_ms: u64,
}

/// Add the cutout matte and optional background image as graph inputs for one
/// camera track. Seeked layouts share the camera input's window; the legacy
/// whole-asset layout reads them unseeked.
#[allow(clippy::too_many_arguments)]
fn push_camera_ai_inputs(
    job: &mut CameraTrackJob,
    overlay: &RenderPlanOverlay,
    asset_paths: &HashMap<String, PathBuf>,
    input_specs: &mut Vec<InputSpec>,
    seek_s: Option<f64>,
    matte_seek_s: f64,
    matte_delay_s: f64,
    duration_s: Option<f64>,
    hwaccel: bool,
) {
    let Some(cutout) = overlay.cutout.as_ref() else {
        return;
    };
    if let Some(matte) = cutout.matte_path.as_deref() {
        job.matte_input_index = Some(input_specs.len());
        job.matte_seek_s = matte_seek_s;
        job.matte_delay_s = matte_delay_s;
        input_specs.push(InputSpec {
            key: format!("cam-matte:{}", job.track_index),
            path: PathBuf::from(matte),
            seek_s: seek_s.map(|_| matte_seek_s),
            duration_s,
            hwaccel,
        });
    }
    if cutout.background == "image" {
        if let Some(path) = cutout
            .image_asset_id
            .as_deref()
            .and_then(|asset_id| asset_paths.get(asset_id))
        {
            job.bg_image_input_index = Some(input_specs.len());
            input_specs.push(InputSpec {
                key: format!("cam-bg:{}", job.track_index),
                path: path.clone(),
                seek_s: None,
                duration_s: None,
                hwaccel: false,
            });
        }
    }
}

fn same_f64(a: f64, b: f64) -> bool {
    a.to_bits() == b.to_bits()
}

fn same_optional_f64(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (Some(left), Some(right)) => same_f64(left, right),
        (None, None) => true,
        _ => false,
    }
}

fn same_crop(a: Option<&RenderCrop>, b: Option<&RenderCrop>) -> bool {
    match (a, b) {
        (Some(left), Some(right)) => {
            left.x == right.x
                && left.y == right.y
                && left.width == right.width
                && left.height == right.height
        }
        (None, None) => true,
        _ => false,
    }
}

fn same_border_gradient(
    a: Option<&cursor::RenderBorderGradient>,
    b: Option<&cursor::RenderBorderGradient>,
) -> bool {
    match (a, b) {
        (Some(left), Some(right)) => {
            left.from == right.from && left.to == right.to && same_f64(left.angle, right.angle)
        }
        (None, None) => true,
        _ => false,
    }
}

/// Every visual property the compositor derives from an overlay. Pieces may
/// only share a camera track when all of these match, otherwise they would be
/// composited with the wrong rect/mask/border/shadow.
fn overlay_visual_matches(left: &RenderPlanOverlay, right: &RenderPlanOverlay) -> bool {
    same_f64(left.x, right.x)
        && same_f64(left.y, right.y)
        && same_f64(left.width, right.width)
        && same_f64(left.height, right.height)
        && same_f64(left.opacity, right.opacity)
        && same_crop(left.crop.as_ref(), right.crop.as_ref())
        && left.shape == right.shape
        && same_optional_f64(left.border_width, right.border_width)
        && left.border_color == right.border_color
        && same_optional_f64(left.border_opacity, right.border_opacity)
        && left.border_style == right.border_style
        && same_border_gradient(
            left.border_gradient.as_ref(),
            right.border_gradient.as_ref(),
        )
        && left.shadow_enabled == right.shadow_enabled
        && left.shadow_color == right.shadow_color
        && same_optional_f64(left.shadow_blur, right.shadow_blur)
        && same_optional_f64(left.shadow_offset_x, right.shadow_offset_x)
        && same_optional_f64(left.shadow_offset_y, right.shadow_offset_y)
        && left.preset == right.preset
        && left.role == right.role
        && left.fit == right.fit
        && same_optional_f64(left.radius, right.radius)
        && left.color == right.color
        && left.cutout == right.cutout
        && left.crop_keyframes == right.crop_keyframes
        // Animated layers carry absolute-time keyframes; two pieces of one clip
        // never share them, so comparing them keeps Smart Cut pieces of the same
        // animation in one track and different animations apart.
        && left.keyframes == right.keyframes
}

/// Group contiguous camera overlays into render tracks. Only visible,
/// positively-sized overlays take part; a run continues while the source and
/// every visual property match and the next piece starts exactly where the
/// previous one ended.
pub(crate) fn coalesce_camera_overlays(overlays: &[RenderPlanOverlay]) -> Vec<CameraTrack> {
    let mut tracks: Vec<CameraTrack> = Vec::new();
    for (index, overlay) in overlays.iter().enumerate() {
        if !overlay.visible || overlay.output_end_ms <= overlay.output_start_ms {
            continue;
        }
        let joins_previous = tracks.last().is_some_and(|track| {
            let previous = &overlays[*track.pieces.last().expect("camera track has a piece")];
            previous.output_end_ms == overlay.output_start_ms
                && previous.asset_id == overlay.asset_id
                && previous.stream_index == overlay.stream_index
                && overlay_visual_matches(previous, overlay)
        });
        if joins_previous {
            let track = tracks.last_mut().expect("camera track exists");
            track.pieces.push(index);
            track.end_ms = overlay.output_end_ms;
        } else {
            tracks.push(CameraTrack {
                pieces: vec![index],
                start_ms: overlay.output_start_ms,
                end_ms: overlay.output_end_ms,
            });
        }
    }
    tracks
}

/// True when a background plate path is one of ours (temp-dir +
/// `recordforge_bg_` name) rather than a user asset resolved into the plate —
/// only owned files get a cleanup guard.
/// True when the fitted screen rect covers the whole canvas for the entire
/// render — the background plate can never be visible, so generating it
/// (resvg rasterization, a PNG input, a looped plate stream, and a per-frame
/// overlay blend) is pure overhead. Only safe when coverage is provably
/// exact: letterboxed fits, mid-timeline gaps, side-by-side layout windows,
/// rounded corners, shadows, and dim/blur can all still reveal the
/// background, so each one vetoes the skip.
fn background_plate_unneeded(
    plan: &RenderPlan,
    canvas: &cursor::RenderCanvas,
    screen_rect: (f64, f64, f64, f64),
    is_side_by_side: bool,
    layout_varies: bool,
) -> bool {
    let (screen_x, screen_y, screen_w, screen_h) = screen_rect;
    screen_x.abs() < 0.5
        && screen_y.abs() < 0.5
        && screen_w >= canvas.width as f64 - 0.5
        && screen_h >= canvas.height as f64 - 0.5
        && !is_side_by_side
        && !layout_varies
        && !canvas.shadow
        && canvas.border_radius == 0
        && canvas.background_dim.unwrap_or(0.0) <= 0.0
        && canvas.background_blur.unwrap_or(0.0) <= 0.0
        && plan.gaps.is_empty()
}

fn is_owned_bg_plate(path: &Path) -> bool {
    path.starts_with(std::env::temp_dir())
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("recordforge_bg_"))
}

/// Sub-millisecond seconds used by windowed (chunked) filters, where cut
/// boundaries fall between millisecond marks.
fn fmt_secs(value: f64) -> String {
    format!("{:.6}", value)
}

/// Escape a path for the concat demuxer list file: the demuxer treats `\`
/// (escape char) and `'` (quoting) as special, so paths go in as forward-
/// slashes with embedded quotes escaped.
pub(crate) fn escape_concat_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .replace('\'', "\\'")
}

/// `-tag:v hvc1` marks HEVC output as compatible with players that reject the
/// `hev1` brand — applied to finished MP4 files only (the standalone pass and
/// the concat mux), never to chunk intermediates (mpegts has no brand).
pub(crate) fn hvc1_tag_args(settings: &ExportSettings) -> &'static [&'static str] {
    if settings.codec == "hevc" {
        &["-tag:v", "hvc1"]
    } else {
        &[]
    }
}

/// Concat list for chunk intermediates. `.ts` slices carry no reliable
/// duration metadata, so each entry pins `frames/fps` — keeps the demuxer's
/// timeline (and the muxed duration) exact across seams.
fn chunk_concat_list(entries: &[(PathBuf, u64)], fps: u64) -> String {
    entries
        .iter()
        .map(|(path, frames)| {
            format!(
                "file '{}'\nduration {:.6}",
                escape_concat_path(path),
                *frames as f64 / fps.max(1) as f64
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Frame-exact `[first_frame, end_frame)` ranges covering `total_frames`.
/// Every chunk except the last is exactly `chunk_frames` long, so the concat
/// reproduces the single-pass frame count precisely.
fn chunk_boundaries(total_frames: u64, chunk_frames: u64) -> Vec<(u64, u64)> {
    let mut boundaries = Vec::new();
    let mut start = 0;
    while start < total_frames {
        let end = (start + chunk_frames).min(total_frames);
        boundaries.push((start, end));
        start = end;
    }
    boundaries
}

/// Chunk-boundary snapping onto zoom-region edges is off by default: on the
/// 30 s benchmark matrix it added a chunk, ran slower than the uniform grid, and
/// moved frame boundaries enough to fail the pixel-parity gate. Zoom-free
/// chunks still skip `zoompan` without it. `RECORDFORGE_EXPORT_ZOOM_SNAP=1`
/// enables the experiment.
fn zoom_chunk_snapping_enabled() -> bool {
    std::env::var("RECORDFORGE_EXPORT_ZOOM_SNAP")
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Chunk boundaries with interior cuts nudged onto zoom-region edges.
///
/// Without snapping, any chunk that merely overlaps a zoom segment runs
/// `zoompan` for all of its frames. Snapping keeps zoomed and zoom-free frames
/// in separate passes, which is what lets the per-window zoom check drop the
/// stage. A boundary may move at most half a chunk length from its nominal
/// position, and chunks never shrink below one second (or the target length,
/// whichever is smaller), so the worker queue stays balanced.
/// First output frame after the last screen segment, when an overlay-only tail
/// follows it. `0` means the screen covers the whole plan.
fn freeze_tail_start_frame(plan: &RenderPlan, fps: u64) -> u64 {
    let last_screen_ms = plan
        .segments
        .iter()
        .map(|segment| segment.output_end_ms)
        .max()
        .unwrap_or(0);
    if last_screen_ms >= plan.duration_ms {
        return 0;
    }
    last_screen_ms
        .saturating_mul(fps)
        .saturating_add(999)
        .checked_div(1000)
        .unwrap_or(0)
}

/// A freeze-frame tail can only be produced by a window that also decodes the
/// last screen segment (the graph holds the final frame with `tpad=clone`).
/// Pure-tail chunks have no segment, so they would paint the background.
/// Merge the chunk holding the last screen frame with every later chunk.
fn merge_freeze_tail_boundaries(
    boundaries: Vec<(u64, u64)>,
    freeze_start_frame: u64,
    total_frames: u64,
) -> Vec<(u64, u64)> {
    if boundaries.len() < 2 || freeze_start_frame == 0 || freeze_start_frame >= total_frames {
        return boundaries;
    }
    let last_screen_frame = freeze_start_frame.saturating_sub(1);
    let Some(index) = boundaries
        .iter()
        .position(|(start, end)| *start <= last_screen_frame && last_screen_frame < *end)
    else {
        return boundaries;
    };
    let mut merged = boundaries[..=index].to_vec();
    merged[index].1 = total_frames;
    merged
}

fn chunk_boundaries_with_zoom(
    total_frames: u64,
    chunk_frames: u64,
    fps: u64,
    zoom_edges: &[u64],
) -> Vec<(u64, u64)> {
    if total_frames == 0 || chunk_frames == 0 {
        return chunk_boundaries(total_frames, chunk_frames);
    }
    if zoom_edges.is_empty() {
        return chunk_boundaries(total_frames, chunk_frames);
    }
    let min_chunk = fps.max(1).min(chunk_frames);
    let max_end_delta = (chunk_frames / 2).max(1);
    let mut boundaries = Vec::new();
    let mut start = 0;
    while start < total_frames {
        let desired = (start + chunk_frames).min(total_frames);
        let mut end = desired;
        if desired < total_frames {
            let earliest = start.saturating_add(min_chunk).min(total_frames);
            let latest = desired.saturating_add(max_end_delta).min(total_frames);
            if let Some(edge) = zoom_edges
                .iter()
                .copied()
                .filter(|edge| *edge >= earliest && *edge <= latest)
                .min_by_key(|edge| edge.abs_diff(desired))
            {
                end = edge;
            }
        }
        let end = end.max(start + 1).min(total_frames);
        boundaries.push((start, end));
        start = end;
    }
    boundaries
}

/// True when the export streams a cursor/items/keystroke plate per frame.
/// Those passes also run Rust raster producers on the CPU, so extra parallel
/// encoder sessions compete with them (see the NVENC worker cap).
fn plan_has_plate_work(plan: &RenderPlan, settings: &ExportSettings) -> bool {
    plan.cursor_effects.iter().any(|effect| effect.enabled)
        || plan.overlay_render_plan.is_some()
        || !plan.annotations.is_empty()
        || !plan.texts.is_empty()
        || !plan.images.is_empty()
        || settings
            .keystroke_overlay
            .as_ref()
            .is_some_and(|overlay| overlay.enabled && !plan.keystrokes.is_empty())
}

/// Intermediate container for chunk slices. MPEG-TS carries H.264/HEVC only,
/// and ProRes is intra-only, so MOV slices concat by stream copy exactly like
/// the TS slices do.
fn chunk_intermediate(settings: &ExportSettings) -> (&'static str, &'static str) {
    if settings.codec == "prores" {
        ("mov", "mov")
    } else {
        ("ts", "mpegts")
    }
}

/// Chunked rendering pays a fixed per-chunk cost — an extra FFmpeg process
/// and a re-decoded source prefix — and only wins when slices run side by
/// side. Short exports and low-core machines keep the single pass; GIF/WebP
/// presets stay single-pass because they stream through special muxer-level
/// filters that don't slice cleanly. ProRes chunks in MOV slices, which are
/// intra-only and therefore concat-exact.
fn should_render_chunked(plan: &RenderPlan, settings: &ExportSettings) -> bool {
    if settings.container == "gif" || settings.preset.starts_with("gif-") {
        return false;
    }
    if settings.container == "webp" || settings.preset.starts_with("webp-") {
        return false;
    }
    let Some(canvas) = plan.canvas.as_ref() else {
        return false;
    };
    if canvas.fps == 0 {
        return false;
    }
    if plan.duration_ms < 20_000 {
        return false;
    }
    std::thread::available_parallelism()
        .map(|count| count.get() >= 4)
        .unwrap_or(false)
}

/// Render the composition as parallel frame-exact chunks: each chunk runs its
/// own FFmpeg process with a `window`-shifted filter graph, audio renders
/// once as a single continuous track, and the slices are joined by a
/// stream-copying concat mux. The single pass is bottlenecked on serial
/// stages (zoompan, the overlay composites), so it leaves a hardware encoder
/// mostly idle — N chunk pipelines multiply throughput up to the worker
/// count without changing the emitted frames.
#[allow(clippy::too_many_arguments)]
fn render_timeline_chunked(
    ffmpeg_path: &str,
    output_path: &Path,
    plan: &RenderPlan,
    project_id: &str,
    asset_paths: &HashMap<String, PathBuf>,
    settings: &ExportSettings,
    encoder: encoding::ExportEncoder,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    on_progress: &(dyn Fn(f64) + Sync),
    resource_dir: Option<&Path>,
    shared: &CompositionShared,
    output_cap: Option<ExportOutputCap>,
) -> Result<RenderOutcome> {
    let canvas = plan
        .canvas
        .as_ref()
        .ok_or_else(|| InternalError::Media("render plan has no canvas".into()))?;
    let fps = canvas.fps.max(1) as u64;
    let total_frames = plan
        .duration_ms
        .saturating_mul(fps)
        .saturating_add(999)
        .checked_div(1000)
        .unwrap_or(1)
        .max(1);
    // Half the cores per pass keeps each process's encode/decode thread pools
    // from drowning the serial filter stages; ~2 chunks per worker absorbs
    // uneven slice costs. The cap scales with the machine — 4 leaves 16+
    // core boxes half idle. NVENC caps sessions by driver (8 since driver 551,
    // 12 since 591), but every extra FFmpeg process also competes with the
    // raster producers for CPU: on the baseline 6c/12t laptop, 12 NVENC chunks
    // across 6 workers ran 12% slower than 6 chunks across 3 whenever the
    // cursor/items plate was active. So the hardware cap only opens up to 8 for
    // plate-free exports; `RECORDFORGE_EXPORT_NVENC_CHUNK_WORKERS` overrides it.
    let cores = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4);
    let worker_cap = if encoder == encoding::ExportEncoder::Nvenc {
        env_usize("RECORDFORGE_EXPORT_NVENC_CHUNK_WORKERS").unwrap_or(
            if plan_has_plate_work(plan, settings) {
                3
            } else {
                8
            },
        )
    } else {
        8
    };
    let workers = env_usize("RECORDFORGE_EXPORT_CHUNK_WORKERS")
        .unwrap_or_else(|| (cores / 2).clamp(2, worker_cap));
    // Each pass caps its filter-graph and software-encoder threads to a fair
    // share of the machine; without it N parallel FFmpeg processes oversubscribe.
    let pass_threads = (cores / workers).max(2);
    let chunk_frames = env_usize("RECORDFORGE_EXPORT_CHUNK_FRAMES")
        .map(|frames| frames as u64)
        .unwrap_or_else(|| {
            total_frames
                .div_ceil((workers * 2) as u64)
                .max(fps.saturating_mul(2))
        });
    let zoom_edges = if zoom_chunk_snapping_enabled() {
        camera::zoom_region_frame_edges(&plan.zoom_segments, canvas.fps, total_frames)
    } else {
        Vec::new()
    };
    let boundaries = merge_freeze_tail_boundaries(
        chunk_boundaries_with_zoom(total_frames, chunk_frames, fps, &zoom_edges),
        freeze_tail_start_frame(plan, fps),
        total_frames,
    );
    if boundaries.len() <= 1 {
        return render_composition_window(
            ffmpeg_path,
            output_path,
            plan,
            project_id,
            asset_paths,
            settings,
            encoder,
            cancel,
            None,
            on_progress,
            resource_dir,
            shared,
            &CompositionWindow::full(plan),
            &CompositionPass::standalone(),
            output_cap,
        );
    }
    info!(
        %project_id,
        chunks = boundaries.len(),
        workers,
        total_frames,
        "export: rendering timeline in parallel chunks"
    );

    // Intermediates live in their own temp dir; the guard removes everything
    // on both the success and failure paths.
    let chunk_dir = std::env::temp_dir().join(format!(
        "recordforge_chunks_{}_{}",
        project_id,
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&chunk_dir)
        .map_err(|error| InternalError::Storage(format!("create chunk dir: {error}")))?;
    let _chunk_guard = TempExportDir(chunk_dir.clone());

    // Audio renders once as a single pass: muxing an intact AAC track avoids
    // the per-chunk priming gaps chunked audio would introduce at each seam.
    let audio_inputs = collect_input_assets(plan, asset_paths)?;
    let audio_input_indices: HashMap<String, usize> = audio_inputs
        .iter()
        .enumerate()
        .map(|(index, (asset_id, _))| (asset_id.clone(), index))
        .collect();
    let mut audio_filters = Vec::new();
    let audio_windows = audio_input_windows(plan, plan.duration_ms.max(1));
    let audio_seek_by_asset: HashMap<String, f64> = audio_windows
        .iter()
        .map(|(asset_id, (seek_s, _))| (asset_id.clone(), *seek_s))
        .collect();
    let has_audio = append_audio_graph(
        &mut audio_filters,
        plan,
        project_id,
        &audio_input_indices,
        asset_paths,
        &shared.probe,
        plan.duration_ms.max(1),
        &audio_seek_by_asset,
        &cancel,
    )?;
    // Each asset's decode is bounded to the window its segments actually read:
    // `-ss` skips a large unused head and `-t` caps the tail, so a 5-minute
    // timeline cut from the end of a 60-minute recording does not decode the
    // whole file first.
    // The audio intermediate matches the deliverable's codec: AAC in M4A for
    // H.264/HEVC, PCM in MOV for ProRes (PCM is not legal in MP4).
    let (chunk_ext, _) = chunk_intermediate(settings);
    let audio_path = chunk_dir.join(if settings.codec == "prores" {
        "audio.mov"
    } else {
        "audio.m4a"
    });
    let audio_filter_path = chunk_dir.join("audio-filter.txt");
    if has_audio {
        std::fs::write(&audio_filter_path, audio_filters.join(";\n"))
            .map_err(|error| InternalError::Storage(format!("write audio filters: {error}")))?;
    }
    // Embedded chapters are injected by the mux stage so they land exactly
    // once on the finished container.
    let chapters_path = chunk_dir.join("chapters.ffmeta");
    let has_chapters = (settings.chapter_mode == "embed" || settings.chapter_mode == "both")
        && !plan.chapters.is_empty();
    if has_chapters {
        std::fs::write(
            &chapters_path,
            generate_ffmetadata(project_id, &plan.chapters),
        )
        .map_err(|error| InternalError::Storage(format!("write chapters metadata: {error}")))?;
    }

    // Job queue: job 0 is the audio render when present, then one job per
    // chunk. Workers share `halt` — a failure or cancel stops every sibling
    // pass immediately rather than finishing dead work.
    let audio_job = has_audio;
    let job_count = boundaries.len() + usize::from(audio_job);
    let weights: Vec<f64> = boundaries
        .iter()
        .map(|(first, end)| (end - first) as f64)
        .collect();
    // The audio pass is a fraction of a video slice's work; give it a small
    // weight so progress stays roughly linear.
    let audio_weight = (total_frames as f64 * 0.05).max(1.0);
    let total_weight: f64 =
        weights.iter().sum::<f64>() + if audio_job { audio_weight } else { 0.0 };
    let next_job = std::sync::atomic::AtomicUsize::new(0);
    let halt = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let progress_parts = Mutex::new(vec![0f64; job_count]);
    let first_error: Mutex<Option<crate::errors::AppError>> = Mutex::new(None);

    let run_job = |job: usize| -> Result<()> {
        let report = |ratio: f64| {
            if let Ok(mut parts) = progress_parts.lock() {
                parts[job] = ratio;
                let mut sum = 0.0;
                for (index, weight) in weights.iter().enumerate() {
                    sum += parts[usize::from(audio_job) + index] * weight;
                }
                if audio_job {
                    sum += parts[0] * audio_weight;
                }
                on_progress(sum / total_weight);
            }
        };
        if audio_job && job == 0 {
            let mut command = crate::process::create_command(ffmpeg_path);
            command
                .arg("-y")
                .arg("-hide_banner")
                .arg("-loglevel")
                .arg("error")
                .arg("-threads")
                .arg("0")
                .arg("-progress")
                .arg("pipe:2")
                .arg("-thread_queue_size")
                .arg("128");
            for (asset_id, path) in &audio_inputs {
                // `-ss` skips the unused head and rebases the input timeline;
                // `append_audio_graph` subtracts the same seek from atrim.
                if let Some((seek_s, duration_s)) = audio_windows.get(asset_id) {
                    if *seek_s > 1e-9 {
                        command.args(["-ss", &fmt_secs(*seek_s)]);
                    }
                    command.args(["-t", &fmt_secs(*duration_s)]);
                }
                command.arg("-i").arg(path);
            }
            command
                .arg("-/filter_complex")
                .arg(&audio_filter_path)
                .args(["-map", "[aout]"])
                .args(export_audio_args(settings))
                .args([
                    "-f",
                    if settings.codec == "prores" {
                        "mov"
                    } else {
                        "mp4"
                    },
                ])
                .args(["-t", &seconds(plan.duration_ms)])
                .arg(&audio_path);
            run_export_ffmpeg(
                &mut command,
                &cancel,
                Some(&halt),
                &audio_path,
                "audio render",
                Some(plan.duration_ms),
                None,
                Some(&report),
            )
        } else {
            let chunk_index = job - usize::from(audio_job);
            let (first_frame, end_frame) = boundaries[chunk_index];
            let chunk_path = chunk_dir.join(format!("chunk_{chunk_index:05}.{chunk_ext}"));
            let window = CompositionWindow::from_frames(first_frame, end_frame - first_frame, fps);
            let pass = CompositionPass {
                standalone: false,
                include_audio: false,
                plate_divisor: workers,
                threads: pass_threads,
            };
            let chunk_started = std::time::Instant::now();
            render_composition_window(
                ffmpeg_path,
                &chunk_path,
                plan,
                project_id,
                asset_paths,
                settings,
                encoder,
                cancel.clone(),
                Some(&halt),
                &report,
                resource_dir,
                shared,
                &window,
                &pass,
                output_cap,
            )
            .map(|_| {
                info!(
                    %project_id,
                    chunk = chunk_index,
                    frames = end_frame - first_frame,
                    elapsed_ms = chunk_started.elapsed().as_millis() as u64,
                    "export: chunk pass finished"
                );
            })
        }
    };

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if cancel.load(std::sync::atomic::Ordering::Relaxed)
                    || halt.load(std::sync::atomic::Ordering::Relaxed)
                {
                    return;
                }
                let job = next_job.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if job >= job_count {
                    return;
                }
                if let Err(error) = run_job(job) {
                    let mut guard = first_error
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if guard.is_none() {
                        *guard = Some(error);
                    }
                    drop(guard);
                    halt.store(true, std::sync::atomic::Ordering::Relaxed);
                    return;
                }
            });
        }
    });

    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(InternalError::Media("export cancelled".into()).into());
    }
    if let Some(error) = first_error
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        return Err(error);
    }

    let list_path = chunk_dir.join("chunks.txt");
    let entries: Vec<(PathBuf, u64)> = boundaries
        .iter()
        .enumerate()
        .map(|(index, (first, end))| {
            (
                chunk_dir.join(format!("chunk_{index:05}.{chunk_ext}")),
                end - first,
            )
        })
        .collect();
    std::fs::write(&list_path, chunk_concat_list(&entries, fps))
        .map_err(|error| InternalError::Storage(format!("write concat list: {error}")))?;

    let mut mux = crate::process::create_command(ffmpeg_path);
    mux.arg("-y")
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .args(["-f", "concat", "-safe", "0", "-i"])
        .arg(&list_path);
    let mut mux_input_index = 1;
    if has_audio {
        mux.arg("-i").arg(&audio_path);
        mux_input_index += 1;
    }
    if has_chapters {
        mux.args(["-f", "ffmetadata", "-i"]).arg(&chapters_path);
    }
    mux.args(["-map", "0:v"]);
    if has_audio {
        mux.args(["-map", "1:a"]);
    }
    if has_chapters {
        mux.args(["-map_chapters", &mux_input_index.to_string()]);
    }
    mux.args(["-c", "copy", "-movflags", export_movflags(settings)]);
    mux.args(hvc1_tag_args(settings));
    if let Some(muxer) = export_forced_muxer(settings) {
        mux.args(["-f", muxer]);
    }
    mux.args(["-t", &seconds(plan.duration_ms)])
        .arg(output_path);
    on_progress(0.98);
    let mux_started = std::time::Instant::now();
    run_export_ffmpeg(
        &mut mux,
        &cancel,
        None,
        output_path,
        "concat mux",
        Some(plan.duration_ms),
        None,
        Some(&|_| on_progress(0.98)),
    )?;

    info!(
        %project_id,
        chunks = boundaries.len(),
        mux_ms = mux_started.elapsed().as_millis() as u64,
        "export: chunked render muxed"
    );
    Ok(RenderOutcome {
        has_audio,
        ..Default::default()
    })
}

/// Build one cursor renderer per enabled effect. Renderers are pure functions
/// of the output timestamp and the plan — they never read rendered video, which
/// is what allows the cursor layer to be composited in the same FFmpeg pass.
#[allow(clippy::too_many_arguments)]
fn build_cursor_renderers(
    plan: &RenderPlan,
    project_id: &str,
    asset_paths: &HashMap<String, PathBuf>,
    canvas: &cursor::RenderCanvas,
    screen_rect: (f64, f64, f64, f64),
    screen_windows: Option<Vec<cursor::ScreenRectWindow>>,
    shared: &CompositionShared,
    framing: Option<screen_framing::ScreenFramingTrack>,
) -> Result<Vec<(u64, u64, cursor::CursorRenderer)>> {
    let mut renderers = Vec::new();
    let mut requested = 0usize;
    for effect in plan
        .cursor_effects
        .iter()
        .filter(|effect| effect.enabled && effect.end_ms > effect.start_ms)
    {
        requested += 1;
        // The engine map lives in CompositionShared so chunk passes reuse the
        // same parsed telemetry and smoothing pipeline; a previously
        // diagnosed asset stays skipped (`None`).
        let engine = shared.cursor_engine(&effect.asset_id, || {
            load_cursor_engine(project_id, &effect.asset_id, asset_paths)
        })?;
        let Some(engine) = engine else {
            continue;
        };
        if engine
            .lock()
            .expect("cursor engine")
            .telemetry()
            .events
            .is_empty()
        {
            continue;
        }
        let settings = cursor_settings_for_effect(&canvas.cursor_settings, effect);
        let mut renderer = cursor::CursorRenderer::new_with_engine(
            settings,
            engine,
            &plan.segments,
            &plan.zoom_segments,
            canvas,
            Some(screen_rect),
            screen_windows.clone(),
        )
        .map_err(|error| InternalError::Media(format!("prepare cursor overlay: {error}")))?;
        renderer.set_framing_track(framing.clone());
        renderers.push((effect.start_ms, effect.end_ms, renderer));
    }
    if renderers.is_empty() && requested > 0 {
        tracing::warn!(%project_id, "cursor telemetry is unavailable; exporting without a cursor overlay");
    }
    Ok(renderers)
}

/// Load cursor telemetry once and build the shared engine for it.
/// `Ok(None)` means the asset is degraded enough to skip cursor rendering.
fn load_cursor_engine(
    project_id: &str,
    asset_id: &str,
    asset_paths: &HashMap<String, PathBuf>,
) -> Result<Option<Arc<Mutex<cursor_engine::CursorEngine>>>> {
    let telemetry_path = asset_paths.get(asset_id).ok_or_else(|| {
        InternalError::Permissions("cursor effect references a missing asset".into())
    })?;
    let work_dir = telemetry_path
        .parent()
        .ok_or_else(|| InternalError::Storage("cursor telemetry path has no parent".into()))?;
    let v2 = crate::capture::cursor::read_any_telemetry(work_dir).ok_or_else(|| {
        InternalError::Storage("cursor telemetry asset is missing or corrupt".into())
    })?;

    // Degraded telemetry should not crash the export. Position loss means
    // there is nothing to render; missing shapes/topology still allow the
    // configured preset cursor to be drawn.
    match v2.metadata.health {
        crate::capture::cursor::CursorTelemetryHealth::PositionUnavailable => {
            tracing::warn!(
                %project_id,
                %asset_id,
                "cursor position unavailable; exporting without cursor overlay"
            );
            return Ok(None);
        }
        crate::capture::cursor::CursorTelemetryHealth::ShapesUnavailable => {
            tracing::info!(
                %project_id,
                %asset_id,
                "cursor shape metadata unavailable; using preset fallback"
            );
        }
        _ => {}
    }

    let telemetry = cursor_engine::CursorTelemetryFile::from(&v2);
    if telemetry.events.is_empty() {
        return Ok(None);
    }
    let engine =
        cursor_engine::CursorEngine::new(telemetry, cursor_engine::CursorEngineOptions::default())
            .map_err(|error| InternalError::Media(format!("prepare cursor engine: {error}")))?;
    Ok(Some(Arc::new(Mutex::new(engine))))
}

/// Which logical planes the generated plate stream carries, packed
/// left-to-right in canonical order so the filter graph can crop each
/// `width`-wide slice and composite it at its stack position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlatePlane {
    /// Cursor effects — composited below the camera layer.
    Cursor,
    /// Overlay items (titles, annotations, images) — above masks, below captions.
    Items,
    /// Keystroke badges — topmost, composited after the watermark.
    Keys,
}

/// Preallocated state for streaming generated overlay frames into FFmpeg's
/// stdin. With more than one `planes` entry each frame packs the planes side
/// by side — canonical order Cursor|Items|Keys — so the filter graph can
/// composite them at different stack positions.
#[allow(dead_code)]
pub(crate) struct CursorFramePlan {
    fps: u32,
    /// Canvas-space rect each logical plane is rasterized and packed at —
    /// index-aligned with `planes`. Content can never appear outside a
    /// plane's rect (the cursor is clipped to the fitted screen rect, and
    /// items/keys rects come from a per-pass bounds sweep), so the stream
    /// ships only the rect pixels and the graph composites each plane back
    /// at its rect origin.
    plane_rects: Vec<(u32, u32, u32, u32)>,
    /// Each plane's `(x, y)` position inside the packed stream, index-aligned
    /// with `planes`. Planes tile along whichever axis shrinks the declared
    /// frame the most — side-by-side (`sum(w) × max(h)`) or stacked
    /// (`max(w) × sum(h)`).
    plane_offsets: Vec<(u32, u32)>,
    /// Declared rawvideo frame dimensions of the packed plane stream.
    stream_width: u32,
    stream_height: u32,
    /// Canvas size the renderers draw into before their plane's rect is
    /// cropped out.
    canvas_width: u32,
    canvas_height: u32,
    frame_count: u64,
    /// Absolute output index of the first frame this plan emits. Nonzero only
    /// for chunked renders, where each pass feeds the plate frames
    /// `[first_frame_index, first_frame_index + frame_count)` — renderer
    /// timestamps are absolute, so the offset is applied at render time.
    first_frame_index: u64,
    /// Per-frame cursor tile origin in canvas space, indexed by
    /// `frame_index - first_frame_index`. The plate is a fixed tile size and
    /// `sendcmd` moves `overlay@cursor` to each frame's origin.
    cursor_origins: Arc<Vec<(i32, i32)>>,
    /// `sendcmd` script moving `overlay@cursor`; `None` when the origin never
    /// changes (or the plane is absent).
    sendcmd_path: Option<PathBuf>,
    /// Owns the `sendcmd` script temp file for the plan's lifetime.
    _sendcmd_guard: Option<TempMaskFile>,
    /// Share of the machine this feed may use for producer workers and memory
    /// budgets. Chunked renders run several FFmpeg processes concurrently, so
    /// each divides its budgets by this factor; 1 is the single-pass default.
    parallel_divisor: usize,
    /// Logical planes packed into the stream, in canonical order. A single
    /// entry ships a plain plane; multiple entries pack side-by-side, each
    /// slice occupying its own `plane_rects` width.
    planes: Vec<PlatePlane>,
    renderers: Vec<(u64, u64, cursor::CursorRenderer)>,
    overlay_engine: Option<Arc<overlay_engine::OverlayEngine>>,
    keystroke_renderer: Option<keystrokes::KeystrokeRenderer>,
}

impl CursorFramePlan {
    /// The rect a plane occupies, or the full canvas when it has none.
    fn plane_rect(&self, kind: PlatePlane) -> Option<(u32, u32, u32, u32)> {
        self.planes
            .iter()
            .zip(self.plane_rects.iter())
            .find(|(plane, _)| **plane == kind)
            .map(|(_, rect)| *rect)
    }

    /// Packed `yuva420p` bytes per frame — the declared rawvideo frame size.
    fn frame_byte_len(&self) -> usize {
        cursor::yuva420p_len(self.stream_width, self.stream_height)
    }
}

/// Fill one packed stream frame with a fully transparent plate: black-level
/// luma/chroma and zero alpha (the blend is a no-op at alpha 0).
fn fill_transparent_plane(dst: &mut [u8], width: usize, height: usize) {
    let y_size = width * height;
    let c_size = (width / 2) * (height / 2);
    dst[..y_size].fill(16);
    dst[y_size..y_size + 2 * c_size].fill(128);
    dst[y_size + 2 * c_size..y_size + 2 * c_size + y_size].fill(0);
}

/// Align a canvas-space plane rect to the 4:2:0 chroma grid: floor the origin,
/// round the extent up, and clamp to even canvas dimensions. `crop` and
/// `overlay` address chroma planes at `x >> 1`, so an odd origin or extent
/// would smear the plane by one luma column/row.
fn even_plane_rect(
    rect: (u32, u32, u32, u32),
    canvas_w: u32,
    canvas_h: u32,
) -> (u32, u32, u32, u32) {
    let x0 = rect.0 & !1;
    let y0 = rect.1 & !1;
    let x1 = (rect.0.saturating_add(rect.2) + 1) & !1;
    let y1 = (rect.1.saturating_add(rect.3) + 1) & !1;
    let max_w = canvas_w.max(2) & !1;
    let max_h = canvas_h.max(2) & !1;
    (
        x0,
        y0,
        (x1.saturating_sub(x0)).max(2).min(max_w),
        (y1.saturating_sub(y0)).max(2).min(max_h),
    )
}

/// Lay out plane rects inside one stream frame, choosing the tiling axis
/// that wastes the least padding. Returns each plane's offset and the
/// stream's declared dimensions.
fn pack_plane_layout(plane_rects: &[(u32, u32, u32, u32)]) -> (Vec<(u32, u32)>, u32, u32) {
    let side_by_side_area = {
        let w: u64 = plane_rects.iter().map(|rect| rect.2 as u64).sum();
        let h: u64 = plane_rects
            .iter()
            .map(|rect| rect.3 as u64)
            .max()
            .unwrap_or(1);
        w * h
    };
    let stacked_area = {
        let w: u64 = plane_rects
            .iter()
            .map(|rect| rect.2 as u64)
            .max()
            .unwrap_or(1);
        let h: u64 = plane_rects.iter().map(|rect| rect.3 as u64).sum();
        w * h
    };
    let mut offsets = Vec::with_capacity(plane_rects.len());
    if side_by_side_area <= stacked_area {
        let mut x = 0u32;
        for rect in plane_rects {
            offsets.push((x, 0));
            x += rect.2;
        }
        let width = plane_rects.iter().map(|rect| rect.2).sum();
        let height = plane_rects.iter().map(|rect| rect.3).max().unwrap_or(1);
        (offsets, width, height.max(1))
    } else {
        let mut y = 0u32;
        for rect in plane_rects {
            offsets.push((0, y));
            y += rect.3;
        }
        let width = plane_rects.iter().map(|rect| rect.2).max().unwrap_or(1);
        let height = plane_rects.iter().map(|rect| rect.3).sum();
        (offsets, width.max(1), height)
    }
}

/// Format `sendcmd` lines that move named `crop` filters between face-tracked
/// source crops. Times are relative to the decoded chain (which starts at 0
/// after concat); keyframes are absolute output ms.
pub(crate) fn build_camera_crop_sendcmd(
    keyframes: &[RenderCropKeyframe],
    chain_start_ms: f64,
    filter_names: &[String],
) -> String {
    let mut script = String::new();
    let mut previous: Option<(i32, i32)> = None;
    for keyframe in keyframes {
        let time_s = (keyframe.time_ms as f64 - chain_start_ms) / 1000.0;
        if time_s < -1e-6 {
            continue;
        }
        let time_s = time_s.max(0.0) + 1e-4;
        if previous == Some((keyframe.x, keyframe.y)) {
            continue;
        }
        previous = Some((keyframe.x, keyframe.y));
        for name in filter_names {
            script.push_str(&format!("{time_s:.6} {name} x {};\n", keyframe.x));
            script.push_str(&format!("{time_s:.6} {name} y {};\n", keyframe.y));
        }
    }
    script
}

/// Format `sendcmd` lines that move `overlay@cursor` between per-frame tile
/// origins. Commands are absolute output seconds and only emitted when an axis
/// actually changes; a single position needs no script.
fn build_cursor_sendcmd_script(origins: &[(i32, i32)], first_frame: u64, fps: u32) -> String {
    let mut script = String::new();
    let mut previous: Option<(i32, i32)> = None;
    let mut written = 0usize;
    for (frame, origin) in origins.iter().enumerate() {
        let changed = previous.map(|prev| prev != *origin).unwrap_or(true);
        if !changed {
            continue;
        }
        // Command times are matched with `>=` against the plate frame PTS.
        // `frame_time_ms` rounding (and FFmpeg's CFR timestamp grid) can put
        // the formatted time a hair after the frame's actual PTS, which would
        // delay the move by one frame; 0.1 ms lands safely inside the frame.
        let time_s =
            (cursor::frame_time_ms(first_frame + frame as u64, fps) / 1000.0 - 0.000_1).max(0.0);
        if previous.is_none_or(|prev| prev.0 != origin.0) {
            script.push_str(&format!("{time_s:.6} overlay@cursor x {};\n", origin.0));
        }
        if previous.is_none_or(|prev| prev.1 != origin.1) {
            script.push_str(&format!("{time_s:.6} overlay@cursor y {};\n", origin.1));
        }
        previous = Some(*origin);
        written += 1;
    }
    if written <= 1 {
        script.clear();
    }
    script
}

/// Cursor plate layout. `Union` keeps one fixed tile covering every frame in
/// the pass (no `sendcmd`); `Sendcmd` moves a smaller tile per frame; `Full`
/// keeps the full fitted-screen plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorTileMode {
    Union,
    Sendcmd,
    Full,
}

/// Tiling shrinks the streamed cursor plane to its drawn bounds.
/// `RECORDFORGE_EXPORT_CURSOR_TILE=sendcmd|union|full` selects the layout.
/// The default is the fixed union tile: it is parity-exact, while the
/// per-frame `sendcmd` variant is faster but changes FFmpeg's composited cursor
/// shadow enough to fail the 50 dB gate (kept for investigation/opt-in).
fn cursor_tile_mode() -> CursorTileMode {
    match std::env::var("RECORDFORGE_EXPORT_CURSOR_TILE") {
        Ok(value) if value.eq_ignore_ascii_case("full") || value == "0" => CursorTileMode::Full,
        Ok(value) if value.eq_ignore_ascii_case("sendcmd") => CursorTileMode::Sendcmd,
        _ => CursorTileMode::Union,
    }
}

/// `RECORDFORGE_EXPORT_ZOOM_PIECES=0` restores the single-`zoompan` stage for
/// A/B parity checks; piecewise zoom is on by default.
fn zoom_pieces_enabled() -> bool {
    !matches!(
        std::env::var("RECORDFORGE_EXPORT_ZOOM_PIECES"),
        Ok(value) if value == "0" || value.eq_ignore_ascii_case("false")
    )
}

/// Build this pass's zoom stage into `filters`, emitting `output_label` as the
/// zoomed stream.
///
/// The window is classified into identity / steady / transition runs
/// (`camera::classify_zoom_pieces`): steady frames use a cached-context
/// `crop` + multithreaded `scale`, identity frames pass through, and only
/// animated frames keep `zoompan`. When classification is unavailable (too many
/// branches) the whole window falls back to a single `zoompan`, which is the
/// previous behavior.
#[allow(clippy::too_many_arguments)]
/// Zoom clarity (#3) on the compatibility renderer: a mild luma `unsharp` pass
/// for zoomed frames. `auto` (and an absent field on older plans) sharpens
/// gently, `strong` more, `off` returns `None` so the graph is untouched.
/// ADR 020 reports the difference from the GPU RCAS pass as `zoom-sharpening`.
fn compat_zoom_sharpening(canvas: &cursor::RenderCanvas) -> Option<String> {
    match canvas.zoom_sharpening.as_deref() {
        Some("off") => None,
        Some("strong") => Some("unsharp=5:5:1.1:5:5".into()),
        _ => Some("unsharp=5:5:0.6:5:5".into()),
    }
}

/// Dense framing pose timelines are capped before they become FFmpeg `if()`
/// expression trees (same budget as the camera-layout expressions).
const FRAMING_EXPR_MAX_POINTS: usize = 96;

/// `sendcmd` lines moving the named framing `crop@sf` filter to a new
/// even-aligned source rect (w/h are only settable through runtime commands).
/// The target must be the full filter spec `crop@sf`, and the `sendcmd` filter
/// sits *before* the crop in the chain so a command lands on the frame whose
/// PTS it precedes (verified against the pinned FFmpeg 9.0.1 sidecar).
fn framing_crop_sendcmd_line(time_s: f64, rect: (u32, u32, u32, u32)) -> String {
    let (x, y, w, h) = rect;
    format!(
        "{time_s:.6} crop@sf w {w};\n{time_s:.6} crop@sf h {h};\n{time_s:.6} crop@sf x {x};\n{time_s:.6} crop@sf y {y};\n"
    )
}

fn write_framing_sendcmd(
    project_id: &str,
    script: &str,
    temp_guards: &mut Vec<TempMaskFile>,
) -> Result<PathBuf> {
    let path = std::env::temp_dir().join(format!(
        "rf-sendcmd-framing-{}-{}.txt",
        project_id,
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&path, script.as_bytes())
        .map_err(|error| InternalError::Storage(format!("write framing crop script: {error}")))?;
    temp_guards.push(TempMaskFile(path.clone()));
    Ok(path)
}

/// Smart fill uniform full-canvas fill stage (ADR 024): crop the native-
/// resolution source stream to the per-frame framing source rect (even-aligned
/// integers pushed through a `sendcmd` script when the crop moves) and scale to
/// the canvas. The `[framed_plate]` output keeps the pass-local frame grid.
#[allow(clippy::too_many_arguments)]
fn push_framing_uniform_fill_stage(
    filters: &mut Vec<String>,
    input_label: &str,
    canvas: &cursor::RenderCanvas,
    window: &CompositionWindow,
    track: &screen_framing::ScreenFramingTrack,
    source_dims: (u32, u32),
    project_id: &str,
    temp_guards: &mut Vec<TempMaskFile>,
) -> Result<String> {
    let fps = canvas.fps.max(1);
    let crop_at = |frame: u64| -> (u32, u32, u32, u32) {
        let time_ms = cursor::frame_time_ms(window.first_frame + frame, fps);
        screen_framing::framing_source_crop_px(&track.pose_at(time_ms), source_dims)
    };
    let first = crop_at(0);
    let mut script = String::new();
    let mut previous = first;
    for frame in 1..window.frame_count {
        let rect = crop_at(frame);
        if rect == previous {
            continue;
        }
        previous = rect;
        // Commands are matched `>=` against the frame PTS; 0.1 ms inside the
        // frame lands safely before the frame it belongs to.
        let time_s = (frame as f64 / fps as f64 - 0.000_1).max(0.0);
        script.push_str(&framing_crop_sendcmd_line(time_s, rect));
    }
    let (x0, y0, w0, h0) = first;
    let output_label = "framed_plate";
    if script.is_empty() {
        filters.push(format!(
            "{input_label}crop={w0}:{h0}:{x0}:{y0}:exact=1,scale={}:{}:flags=bicubic:threads=auto,setsar=1[{output_label}]",
            canvas.width, canvas.height
        ));
    } else {
        let path = write_framing_sendcmd(project_id, &script, temp_guards)?;
        let escaped = captions::escape_filter_path(&path);
        filters.push(format!(
            "{input_label}sendcmd=f='{escaped}',crop@sf=w={w0}:h={h0}:x={x0}:y={y0}:exact=1,scale={}:{}:flags=bicubic:threads=auto,setsar=1[{output_label}]",
            canvas.width, canvas.height
        ));
    }
    Ok(format!("[{output_label}]"))
}

/// Smart fill mixed pass stage (ADR 024): the pass mixes fit gaps, lane-hide
/// transitions and/or split-slot fills, so the screen is composed per frame:
/// the native-resolution source is pinned to absolute time, cropped per frame,
/// scaled to the interpolated destination rect (`eval=frame` expressions from
/// the pose keyframes) and overlaid onto the canvas background. Emits
/// `[canvas_base]` directly; the static canvas frame chrome is reported as a
/// compatibility downgrade for mixed passes.
#[allow(clippy::too_many_arguments)]
fn push_framing_mixed_stage(
    filters: &mut Vec<String>,
    input_label: &str,
    plan: &RenderPlan,
    canvas: &cursor::RenderCanvas,
    window: &CompositionWindow,
    track: &screen_framing::ScreenFramingTrack,
    source_dims: (u32, u32),
    has_zoom: bool,
    abs_pts: &str,
    plan_duration: &str,
    zoom_sharpening: Option<&str>,
    bg_input_index: Option<usize>,
    background: &str,
    project_id: &str,
    temp_guards: &mut Vec<TempMaskFile>,
) -> Result<()> {
    let fps = canvas.fps.max(1);
    // 1. Pin the native-resolution source stream to absolute output time.
    filters.push(format!("{input_label}setpts=N{abs_pts}[framing_src_abs]"));
    // 2. Per-frame source crop (absolute command times, like the cursor tile).
    let crop_at = |frame: u64| -> (u32, u32, u32, u32) {
        let time_ms = cursor::frame_time_ms(window.first_frame + frame, fps);
        screen_framing::framing_source_crop_px(&track.pose_at(time_ms), source_dims)
    };
    let first = crop_at(0);
    let mut script = String::new();
    let mut previous = first;
    for frame in 1..window.frame_count {
        let rect = crop_at(frame);
        if rect == previous {
            continue;
        }
        previous = rect;
        let time_s =
            (cursor::frame_time_ms(window.first_frame + frame, fps) / 1000.0 - 0.000_1).max(0.0);
        script.push_str(&framing_crop_sendcmd_line(time_s, rect));
    }
    // 3. Destination rect expressions from the merged pose points.
    let points = screen_framing::framing_pose_points_for_pass(
        track,
        window.start_ms(),
        window.end_ms(),
        FRAMING_EXPR_MAX_POINTS,
    );
    let width_expr = screen_framing::even_framing_expr(&screen_framing::framing_lerp_expr(
        &points,
        |point| point.dest_width,
        "t",
    ));
    let height_expr = screen_framing::even_framing_expr(&screen_framing::framing_lerp_expr(
        &points,
        |point| point.dest_height,
        "t",
    ));
    let x_expr = screen_framing::framing_lerp_expr(&points, |point| point.dest_x, "t");
    let y_expr = screen_framing::framing_lerp_expr(&points, |point| point.dest_y, "t");
    let (x0, y0, w0, h0) = first;
    let crop_stage = if script.is_empty() {
        format!("crop@sf=w={w0}:h={h0}:x={x0}:y={y0}:exact=1")
    } else {
        let path = write_framing_sendcmd(project_id, &script, temp_guards)?;
        let escaped = captions::escape_filter_path(&path);
        format!("sendcmd=f='{escaped}',crop@sf=w={w0}:h={h0}:x={x0}:y={y0}:exact=1")
    };
    filters.push(format!(
        "[framing_src_abs]{crop_stage},scale=w='{width_expr}':h='{height_expr}':eval=frame:flags=bicubic:threads=auto,setsar=1[framing_scaled]"
    ));
    // 4. Canvas-sized background base (background plate or solid color).
    if let Some(bg_idx) = bg_input_index {
        filters.push(format!(
            "[{bg_idx}:v]format=yuv420p,setsar=1,loop=loop=-1:size=1:start=0,fps={},trim=duration={plan_duration},setpts=PTS-STARTPTS{abs_pts}[framing_bg]",
            canvas.fps
        ));
    } else {
        let mut solid = format!(
            "color=c={background}:s={}x{}:r={}:d={plan_duration}",
            canvas.width, canvas.height, canvas.fps
        );
        if !abs_pts.is_empty() {
            solid.push_str(&format!(",setpts=PTS{abs_pts}"));
        }
        let dim = canvas.background_dim.unwrap_or(0.0).clamp(0.0, 1.0);
        if dim > 0.0 {
            solid.push_str(&format!(
                ",drawbox=x=0:y=0:w={}:h={}:color=black@{dim:.3}:t=fill",
                canvas.width, canvas.height
            ));
        }
        solid.push_str("[framing_bg]");
        filters.push(solid);
    }
    // 5. Composite the framed screen onto the background, then apply any user
    // zoom segments on the canvas-space framed image.
    filters.push(format!(
        "[framing_bg][framing_scaled]overlay=x='{x_expr}':y='{y_expr}':eval=frame:shortest=1:format=yuv420[framing_composed]"
    ));
    if has_zoom {
        filters.push("[framing_composed]format=yuv420p[zoom_src]".to_string());
        push_zoom_stage(
            filters,
            "[zoom_src]",
            "canvas_base",
            plan,
            canvas,
            window.first_frame,
            window.frame_count,
            canvas.width as f64,
            canvas.height as f64,
            abs_pts,
            zoom_sharpening,
        );
    } else {
        filters.push("[framing_composed]setsar=1[canvas_base]".to_string());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn push_zoom_stage(
    filters: &mut Vec<String>,
    input_label: &str,
    output_label: &str,
    plan: &RenderPlan,
    canvas: &cursor::RenderCanvas,
    first_frame: u64,
    frame_count: u64,
    screen_w: f64,
    screen_h: f64,
    abs_pts: &str,
    sharpening: Option<&str>,
) {
    // Zoom/pan motion blur (M2 #1) rides the same crop expressions: each tap
    // is a `zoompan` branch sampling the shutter at a shifted `it`, then `mix`
    // averages them. `zoom`/`cx`/`cy` stay unwrapped so a tap can blend the
    // trajectory before the top-left clamp.
    let blur = camera::motion_blur_params(canvas);
    let independent_centers = blur.is_some_and(|params| params.needs_independent_centers());
    let (z_expr, cx_expr, cy_expr) = camera::build_zoompan_crop_expressions_with_options(
        plan,
        canvas,
        screen_w,
        screen_h,
        independent_centers,
    );
    let (x_expr, y_expr) = camera::wrap_zoompan_xy(&cx_expr, &cy_expr);
    let zoompan = format!(
        "zoompan=z='{z_expr}':x='{x_expr}':y='{y_expr}':d=1:s={screen_w:.0}x{screen_h:.0}:fps={},setsar=1",
        canvas.fps
    );
    let sharp_suffix = sharpening
        .map(|filter| format!(",{filter}"))
        .unwrap_or_default();
    // zoompan emits 0-based output PTS, so a shifted pass must restore the
    // absolute timeline for downstream composites.
    let reabs = if abs_pts.is_empty() {
        String::new()
    } else {
        format!(",setpts=PTS{abs_pts}")
    };

    let pieces = if zoom_pieces_enabled() {
        camera::classify_zoom_pieces(
            &plan.zoom_segments,
            canvas,
            first_frame,
            frame_count,
            screen_w,
            screen_h,
        )
    } else {
        None
    };
    let Some(pieces) = pieces else {
        let taps = blur
            .map(|params| {
                camera::motion_blur_window_taps(
                    &plan.zoom_segments,
                    canvas,
                    &params,
                    first_frame,
                    frame_count,
                    screen_w,
                    screen_h,
                )
                .min(camera::COMPAT_MAX_BLUR_TAPS)
            })
            .unwrap_or(1);
        if let Some(params) = blur.filter(|_| taps > 1) {
            push_blur_tap_chain(
                filters,
                "zw",
                input_label,
                (&z_expr, &cx_expr, &cy_expr),
                taps,
                &params,
                screen_w,
                screen_h,
                canvas.fps,
                &reabs,
                output_label,
            );
        } else {
            filters.push(format!(
                "{input_label}{zoompan}{sharp_suffix}{reabs}[{output_label}]"
            ));
        }
        return;
    };
    // Whole-window steady zoom: skip the split/concat bookkeeping entirely.
    // `crop`/`scale` keep the input timestamps, so no re-anchoring is needed.
    if let [piece] = pieces.as_slice() {
        if let camera::ZoomPieceKind::Hold { x, y, w, h } = piece.kind {
            filters.push(format!(
                "{input_label}crop={w}:{h}:{x}:{y},scale={screen_w:.0}:{screen_h:.0}:flags=bicubic:threads=auto{sharp_suffix},setsar=1[{output_label}]"
            ));
            return;
        }
    }

    let mut split = format!("{input_label}split={}", pieces.len());
    for index in 0..pieces.len() {
        split.push_str(&format!("[zs{index}]"));
    }
    filters.push(split);
    let mut branch_labels = String::new();
    for (index, piece) in pieces.iter().enumerate() {
        let start = piece.start_frame.saturating_sub(first_frame);
        let end = piece.end_frame.saturating_sub(first_frame);
        let label = format!("zo{index}");
        let transition_blur = match (&piece.kind, blur) {
            (camera::ZoomPieceKind::Transition, Some(params)) => {
                let taps = camera::motion_blur_window_taps(
                    &plan.zoom_segments,
                    canvas,
                    &params,
                    piece.start_frame,
                    piece.end_frame - piece.start_frame,
                    screen_w,
                    screen_h,
                )
                .min(camera::COMPAT_MAX_BLUR_TAPS);
                (taps > 1).then_some((params, taps))
            }
            _ => None,
        };
        if let Some((params, transition_taps)) = transition_blur {
            // Skip sharpening on motion-blurred branches (mirrors GPU shader).
            push_blur_tap_chain(
                filters,
                &format!("zb{index}"),
                &format!("[zs{index}]trim=start_frame={start}:end_frame={end},"),
                (&z_expr, &cx_expr, &cy_expr),
                transition_taps,
                &params,
                screen_w,
                screen_h,
                canvas.fps,
                "",
                &label,
            );
            branch_labels.push_str(&format!("[{label}]"));
            continue;
        }
        let body = match piece.kind {
            // Identity frames stay unsharpened so unzoomed regions in a zoomed
            // chunk match unzoomed chunks and the GPU compositor bit-for-bit.
            camera::ZoomPieceKind::Identity => format!(
                "trim=start_frame={start}:end_frame={end},setpts=PTS-STARTPTS,setsar=1"
            ),
            camera::ZoomPieceKind::Hold { x, y, w, h } => format!(
                "trim=start_frame={start}:end_frame={end},crop={w}:{h}:{x}:{y},scale={screen_w:.0}:{screen_h:.0}:flags=bicubic:threads=auto{sharp_suffix},setsar=1,setpts=PTS-STARTPTS"
            ),
            camera::ZoomPieceKind::Transition => {
                format!("trim=start_frame={start}:end_frame={end},{zoompan}{sharp_suffix}")
            }
        };
        filters.push(format!("[zs{index}]{body}[{label}]"));
        branch_labels.push_str(&format!("[{label}]"));
    }
    // `concat` re-bases its output to microseconds, so the last frame lands up
    // to 1 µs before the background/plate frame it pairs with and
    // `overlay=shortest=1` drops it. Re-grid the joined stream onto the canvas
    // frame grid (identical to `zoompan`'s output timing) and shift it back to
    // the pass's absolute timeline.
    let fps = canvas.fps.max(1);
    filters.push(format!(
        "{branch_labels}concat=n={}:v=1:a=0[zoom_joined]",
        pieces.len()
    ));
    filters.push(format!(
        "[zoom_joined]settb=1/{fps},setpts=N{abs_pts}[{output_label}]"
    ));
}

/// Compat zoom/pan motion blur (M2 #1): fan `input_chain` into `taps`
/// `zoompan` branches, each sampling the crop trajectory at a shutter offset
/// inside `±half_ms`, then average them with `mix`. `input_chain` already
/// includes any `trim` needed; `tail` carries the re-anchoring `setpts` when
/// the caller has one. Mirrors `gpu::motion_blur_strip`'s sweep math — the
/// shader reaches 16 taps while each compat tap is a full scale chain, so the
/// caller caps at `COMPAT_MAX_BLUR_TAPS`.
#[allow(clippy::too_many_arguments)]
fn push_blur_tap_chain(
    filters: &mut Vec<String>,
    tag: &str,
    input_chain: &str,
    crop_exprs: (&str, &str, &str),
    taps: u32,
    params: &camera::MotionBlurParams,
    screen_w: f64,
    screen_h: f64,
    fps: u32,
    tail: &str,
    output_label: &str,
) {
    let mut split = format!("{input_chain}split={taps}");
    for tap in 0..taps {
        split.push_str(&format!("[{tag}_s{tap}]"));
    }
    filters.push(split);
    for tap in 0..taps {
        let (z, x, y) = camera::zoom_blur_tap_exprs(
            crop_exprs.0,
            crop_exprs.1,
            crop_exprs.2,
            tap,
            taps,
            params,
        );
        filters.push(format!(
            "[{tag}_s{tap}]zoompan=z='{z}':x='{x}':y='{y}':d=1:s={screen_w:.0}x{screen_h:.0}:fps={fps},setsar=1[{tag}_t{tap}]"
        ));
    }
    let mut mix_inputs = String::new();
    for tap in 0..taps {
        mix_inputs.push_str(&format!("[{tag}_t{tap}]"));
    }
    // Tapered shutter weights match the GPU shader (`0.45 + 0.55 * sin(PI * t)`)
    // and avoid hard box-filter double edges; `mix` normalizes weights when
    // `scale` is left at its default (0).
    let weights = (0..taps)
        .map(|tap| format!("{:.4}", camera::motion_blur_tap_weight(tap, taps)))
        .collect::<Vec<_>>()
        .join(" ");
    filters.push(format!(
        "{mix_inputs}mix=inputs={taps}:weights='{weights}':duration=first{tail}[{output_label}]"
    ));
}

fn full_screen_cursor_tile(
    screen_rect: (f64, f64, f64, f64),
    frame_count: u64,
    fps: u32,
) -> CursorTilePlan {
    let (sx, sy, sw, sh) = screen_rect;
    let origin_x = (sx.round().max(0.0) as u32) & !1;
    let origin_y = (sy.round().max(0.0) as u32) & !1;
    let width = (((sw.round().max(1.0) as u32) + 1) & !1).max(2);
    let height = (((sh.round().max(1.0) as u32) + 1) & !1).max(2);
    CursorTilePlan {
        width,
        height,
        origins: Arc::new(vec![
            (origin_x as i32, origin_y as i32);
            frame_count.max(1) as usize
        ]),
        script: build_cursor_sendcmd_script(&[], 0, fps),
    }
}

/// Fixed tile size plus per-frame origins for the cursor plane, and the
/// `sendcmd` script that moves `overlay@cursor` between them.
struct CursorTilePlan {
    width: u32,
    height: u32,
    origins: Arc<Vec<(i32, i32)>>,
    script: String,
}

/// Sweep every frame in the pass, union the cursor bounds, and derive an even
/// tile origin per frame. The tile is the max local extent over the window;
/// origins are floored to even so the RGBA overlay stays on the chroma grid.
fn prepare_cursor_tile(
    renderers: &[(u64, u64, cursor::CursorRenderer)],
    first_frame: u64,
    frame_count: u64,
    fps: u32,
    canvas: &cursor::RenderCanvas,
    per_frame_origins: bool,
) -> CursorTilePlan {
    let mut origins = Vec::with_capacity(frame_count as usize);
    let mut max_width = 0u32;
    let mut max_height = 0u32;
    let mut union: Option<(u32, u32, u32, u32)> = None;
    if frame_count == 0 || renderers.is_empty() {
        // Even dimensions keep every packed plane on the 4:2:0 grid even when
        // the cursor never becomes visible in this window.
        return CursorTilePlan {
            width: 2,
            height: 2,
            origins: Arc::new(vec![(0, 0); frame_count.max(1) as usize]),
            script: String::new(),
        };
    }

    for frame in 0..frame_count {
        let frame_index = first_frame + frame;
        let output_ms = cursor::frame_time_ms(frame_index, fps);
        let bounds = renderers
            .iter()
            .find(|(start_ms, end_ms, _)| {
                output_ms >= *start_ms as f64 && output_ms < *end_ms as f64
            })
            .and_then(|(_, _, renderer)| renderer.frame_bounds(output_ms));
        let Some((x0, y0, x1, y1)) = bounds else {
            origins.push((0, 0));
            continue;
        };
        let origin_x = (x0.floor().max(0.0) as u32) & !1;
        let origin_y = (y0.floor().max(0.0) as u32) & !1;
        origins.push((origin_x as i32, origin_y as i32));
        let right = (x1.ceil().max(0.0) as u32).min(canvas.width);
        let bottom = (y1.ceil().max(0.0) as u32).min(canvas.height);
        max_width = max_width.max(right.saturating_sub(origin_x));
        max_height = max_height.max(bottom.saturating_sub(origin_y));
        union = Some(match union {
            Some((ux0, uy0, ux1, uy1)) => (
                ux0.min(origin_x),
                uy0.min(origin_y),
                ux1.max(right),
                uy1.max(bottom),
            ),
            None => (origin_x, origin_y, right, bottom),
        });
    }

    if !per_frame_origins {
        let Some((ux0, uy0, ux1, uy1)) = union else {
            return CursorTilePlan {
                width: 2,
                height: 2,
                origins: Arc::new(vec![(0, 0); frame_count.max(1) as usize]),
                script: String::new(),
            };
        };
        let origin_x = ux0 & !1;
        let origin_y = uy0 & !1;
        let width =
            (((ux1.saturating_sub(origin_x) + 2) + 1) & !1).clamp(2, canvas.width.max(2) & !1);
        let height =
            (((uy1.saturating_sub(origin_y) + 2) + 1) & !1).clamp(2, canvas.height.max(2) & !1);
        return CursorTilePlan {
            width,
            height,
            origins: Arc::new(vec![
                (origin_x as i32, origin_y as i32);
                frame_count as usize
            ]),
            script: String::new(),
        };
    }

    let width = (((max_width + 2) + 1) & !1).clamp(2, canvas.width.max(2) & !1);
    let height = (((max_height + 2) + 1) & !1).clamp(2, canvas.height.max(2) & !1);
    let script = build_cursor_sendcmd_script(&origins, first_frame, fps);
    CursorTilePlan {
        width,
        height,
        origins: Arc::new(origins),
        script,
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_cursor_frame_plan(
    canvas: &cursor::RenderCanvas,
    renderers: Vec<(u64, u64, cursor::CursorRenderer)>,
    plan: &RenderPlan,
    settings: &ExportSettings,
    asset_paths: &HashMap<String, PathBuf>,
    screen_rect: (f64, f64, f64, f64),
    shared: &CompositionShared,
    window_first_frame: u64,
    window_frame_count: u64,
) -> Result<CursorFramePlan> {
    // Validate the canvas pixmap can be allocated up front; each producer
    // worker allocates its own copy when feeding starts.
    if resvg::tiny_skia::Pixmap::new(canvas.width, canvas.height).is_none() {
        return Err(InternalError::Media("overlay frame is too large".into()).into());
    }

    // The prepared engine is identical for every chunk pass of this export
    // (same plan, same canvas, same image assets) — CompositionShared builds
    // and memoizes it once, including the plan deserialization itself.
    let overlay_engine = shared.overlay_engine(|| {
        let overlay_plan: Option<overlay_engine::OverlayRenderPlan> = if let Some(value) =
            &plan.overlay_render_plan
        {
            Some(serde_json::from_value(value.clone()).map_err(|error| {
                InternalError::Media(format!("overlay render plan is invalid: {error}"))
            })?)
        } else if !plan.annotations.is_empty() || !plan.texts.is_empty() || !plan.images.is_empty()
        {
            Some(annotations::build_overlay_render_plan_from_legacy(
                canvas.width,
                canvas.height,
                &plan.annotations,
                &plan.texts,
                &plan.images,
            ))
        } else {
            None
        };
        let Some(mut parsed_plan) = overlay_plan else {
            return Ok(None);
        };
        if parsed_plan.items.is_empty() {
            // An empty items list would only force a multi-plane stream to
            // carry a permanently transparent slice, so skip the engine too.
            return Ok(None);
        }
        parsed_plan.canvas = overlay_engine::OverlayCanvas {
            width: canvas.width,
            height: canvas.height,
        };
        let mut image_asset_ids = std::collections::BTreeSet::new();
        image_asset_ids.extend(plan.images.iter().map(|image| image.asset_id.clone()));
        image_asset_ids.extend(parsed_plan.assets.iter().map(|asset| asset.id.clone()));
        let mut engine = overlay_engine::OverlayEngine::from_render_plan(parsed_plan)
            .map_err(|error| InternalError::Media(format!("build overlay render plan: {error}")))?;
        for asset_id in image_asset_ids {
            let path = asset_paths.get(&asset_id).ok_or_else(|| {
                InternalError::Permissions("overlay references a missing image asset".into())
            })?;
            register_overlay_image_asset(&mut engine, &asset_id, path)?;
        }
        Ok(Some(engine))
    })?;

    // Keystroke badges (Pro): rasterized into their own topmost plate plane.
    // Events are source-timestamped; the renderer maps them through the same
    // render segments the cursor uses, so edits keep badges aligned.
    let keystroke_renderer = shared.keystroke_renderer(|| {
        let Some(overlay) = &settings.keystroke_overlay else {
            return None;
        };
        if !overlay.enabled || plan.keystrokes.is_empty() {
            return None;
        }
        match keystrokes::KeystrokeRenderer::new(
            overlay,
            &plan.keystroke_platform,
            &plan.keystrokes,
            plan.segments.clone(),
            (canvas.width, canvas.height),
        ) {
            Ok(renderer) => Some(renderer),
            Err(error) => {
                warn!(error = %error, "keystroke overlay disabled: renderer build failed");
                None
            }
        }
    });

    let mut planes: Vec<PlatePlane> = Vec::with_capacity(3);
    if !renderers.is_empty() {
        planes.push(PlatePlane::Cursor);
    }
    if overlay_engine.is_some() {
        planes.push(PlatePlane::Items);
    }
    if keystroke_renderer.is_some() {
        planes.push(PlatePlane::Keys);
    }

    let cursor_tile = if renderers.is_empty() {
        None
    } else {
        match cursor_tile_mode() {
            CursorTileMode::Full => Some(full_screen_cursor_tile(
                screen_rect,
                window_frame_count,
                canvas.fps,
            )),
            CursorTileMode::Union => Some(prepare_cursor_tile(
                &renderers,
                window_first_frame,
                window_frame_count,
                canvas.fps,
                canvas,
                false,
            )),
            CursorTileMode::Sendcmd => Some(prepare_cursor_tile(
                &renderers,
                window_first_frame,
                window_frame_count,
                canvas.fps,
                canvas,
                true,
            )),
        }
    };

    // Each plane ships only the rect its content can appear in: the cursor
    // clips to the fitted screen rect, while the items/keys rects come from a
    // bounds sweep over this pass's frames — cheap `evaluate` calls, no
    // raster. An empty sweep still carries a 1×1 plane so the packed stream
    // layout and crop labels stay stable.
    let plane_rects: Vec<(u32, u32, u32, u32)> = planes
        .iter()
        .map(|kind| {
            let rect = match kind {
                PlatePlane::Cursor => {
                    // The cursor ships only its animated tile; `sendcmd` moves
                    // the overlay to each frame's even origin. Tile size and
                    // origin are already chroma-aligned by `prepare_cursor_tile`.
                    cursor_tile.as_ref().map(|tile| {
                        let (origin_x, origin_y) = tile.origins.first().copied().unwrap_or((0, 0));
                        (
                            origin_x.max(0) as u32,
                            origin_y.max(0) as u32,
                            tile.width,
                            tile.height,
                        )
                    })
                }
                PlatePlane::Items => overlay_engine.as_ref().and_then(|engine| {
                    items_plane_rect(
                        engine,
                        window_first_frame,
                        window_frame_count,
                        canvas.fps,
                        canvas,
                    )
                }),
                PlatePlane::Keys => keystroke_renderer.as_ref().and_then(|renderer| {
                    renderer.bounds_in_range(
                        cursor::frame_time_ms(window_first_frame, canvas.fps),
                        cursor::frame_time_ms(window_first_frame + window_frame_count, canvas.fps),
                        1000.0 / canvas.fps as f64,
                    )
                }),
            };
            // Items/keys rects come from a float bounds sweep; snap them to
            // the 4:2:0 grid. An absent plane still occupies a transparent
            // 2×2 cell so the packed layout stays valid.
            let rect = rect.unwrap_or((0, 0, 2, 2));
            match kind {
                PlatePlane::Cursor => rect,
                _ => even_plane_rect(rect, canvas.width, canvas.height),
            }
        })
        .collect();
    let (plane_offsets, stream_width, stream_height) = pack_plane_layout(&plane_rects);
    let (sendcmd_path, sendcmd_guard) = cursor_tile
        .as_ref()
        .filter(|tile| !tile.script.is_empty())
        .and_then(|tile| {
            let path = std::env::temp_dir().join(format!(
                "rf-sendcmd-{}-{}.txt",
                plan.project_id,
                uuid::Uuid::new_v4()
            ));
            std::fs::write(&path, tile.script.as_bytes()).ok()?;
            Some((path.clone(), TempMaskFile(path)))
        })
        .map_or((None, None), |(path, guard)| (Some(path), Some(guard)));
    let cursor_origins = cursor_tile
        .as_ref()
        .map(|tile| Arc::clone(&tile.origins))
        .unwrap_or_else(|| Arc::new(vec![(0, 0); window_frame_count.max(1) as usize]));
    Ok(CursorFramePlan {
        fps: canvas.fps,
        plane_rects,
        plane_offsets,
        stream_width,
        stream_height,
        canvas_width: canvas.width,
        canvas_height: canvas.height,
        frame_count: window_frame_count,
        first_frame_index: window_first_frame,
        cursor_origins,
        sendcmd_path,
        _sendcmd_guard: sendcmd_guard,
        parallel_divisor: 1,
        planes,
        renderers,
        overlay_engine,
        keystroke_renderer,
    })
}

/// Union the evaluated items bounds across `[first_frame, +frame_count)` and
/// return a clamped integer rect — `None` when no item is active anywhere in
/// the window, in which case the caller ships a 1×1 transparent plane.
fn items_plane_rect(
    engine: &overlay_engine::OverlayEngine,
    first_frame: u64,
    frame_count: u64,
    fps: u32,
    canvas: &cursor::RenderCanvas,
) -> Option<(u32, u32, u32, u32)> {
    let mut acc: Option<(f64, f64, f64, f64)> = None;
    for frame in 0..frame_count {
        let time_ms = cursor::frame_time_ms(first_frame + frame, fps)
            .floor()
            .max(0.0) as u64;
        let Some(bounds) = engine.items_bounds(time_ms) else {
            continue;
        };
        acc = Some(match acc {
            Some((ax0, ay0, ax1, ay1)) => (
                ax0.min(bounds.0),
                ay0.min(bounds.1),
                ax1.max(bounds.2),
                ay1.max(bounds.3),
            ),
            None => bounds,
        });
    }
    let (x0, y0, x1, y1) = acc?;
    let rx0 = x0.floor().max(0.0).min(canvas.width as f64 - 1.0);
    let ry0 = y0.floor().max(0.0).min(canvas.height as f64 - 1.0);
    let rx1 = x1.ceil().min(canvas.width as f64).max(rx0 + 1.0);
    let ry1 = y1.ceil().min(canvas.height as f64).max(ry0 + 1.0);
    Some((
        rx0 as u32,
        ry0 as u32,
        (rx1 - rx0) as u32,
        (ry1 - ry0) as u32,
    ))
}

fn register_overlay_image_asset(
    engine: &mut overlay_engine::OverlayEngine,
    asset_id: &str,
    path: &Path,
) -> Result<()> {
    if crate::media::svg::is_svg_path(path) {
        let svg_bytes = crate::media::svg::read_safe_svg(path)
            .map_err(|error| InternalError::Media(format!("read overlay SVG: {error}")))?;
        engine
            .register_image_svg(asset_id, &svg_bytes)
            .map_err(|error| InternalError::Media(format!("decode overlay SVG: {error}")))?;
    } else {
        let bytes = std::fs::read(path)
            .map_err(|error| InternalError::Media(format!("read overlay image: {error}")))?;
        let png_bytes = if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("png"))
        {
            bytes
        } else {
            let image = image::load_from_memory(&bytes)
                .map_err(|error| InternalError::Media(format!("decode overlay image: {error}")))?;
            let mut encoded = std::io::Cursor::new(Vec::new());
            image
                .write_to(&mut encoded, image::ImageFormat::Png)
                .map_err(|error| InternalError::Media(format!("convert overlay image: {error}")))?;
            encoded.into_inner()
        };
        engine
            .register_image_png(asset_id, &png_bytes)
            .map_err(|error| InternalError::Media(format!("decode overlay image: {error}")))?;
    }
    Ok(())
}

/// Pack each plane's `yuva420p` pixels into the rawvideo stream at its layout
/// offset. `plane_sizes[i]`/`offsets[i]` are `(w, h)`/`(x, y)` in luma space
/// and must be even; each plane's full-resolution Y/A blocks land at the
/// offset, its quarter-size U/V blocks at half the offset. Regions outside
/// every plane stay transparent — a recycled buffer may carry a previous
/// frame's tail, so reset once up front.
fn pack_overlay_planes(
    dst: &mut [u8],
    plane_sizes: &[(usize, usize)],
    offsets: &[(u32, u32)],
    stream_width: usize,
    stream_height: usize,
    planes: &[Option<&[u8]>],
) {
    debug_assert_eq!(planes.len(), plane_sizes.len());
    debug_assert_eq!(planes.len(), offsets.len());
    let (cw, ch) = (stream_width / 2, stream_height / 2);
    let y_size = stream_width * stream_height;
    let c_size = cw * ch;
    fill_transparent_plane(dst, stream_width, stream_height);
    for (index, plane) in planes.iter().enumerate() {
        let (plane_w, plane_h) = plane_sizes[index];
        let Some(plane) = plane else { continue };
        debug_assert_eq!(
            plane.len(),
            cursor::yuva420p_len(plane_w as u32, plane_h as u32)
        );
        let (ox, oy) = (offsets[index].0 as usize, offsets[index].1 as usize);
        let (plane_cw, plane_ch) = (plane_w / 2, plane_h / 2);
        let plane_c_size = plane_cw * plane_ch;
        let y_end = plane_w * plane_h;
        for row in 0..plane_h {
            let dst_start = (oy + row) * stream_width + ox;
            dst[dst_start..dst_start + plane_w]
                .copy_from_slice(&plane[row * plane_w..(row + 1) * plane_w]);
            let alpha_start = y_size + 2 * c_size + dst_start;
            let src_alpha = y_end + plane_c_size * 2 + row * plane_w;
            dst[alpha_start..alpha_start + plane_w]
                .copy_from_slice(&plane[src_alpha..src_alpha + plane_w]);
        }
        let (chroma_x, chroma_y) = (ox / 2, oy / 2);
        for (plane_kind, base) in [(0usize, y_size), (1usize, y_size + c_size)] {
            let src_offset = y_end + plane_kind * plane_c_size;
            let dst_base = base + chroma_y * cw + chroma_x;
            for row in 0..plane_ch {
                let dst_start = dst_base + row * cw;
                let src_start = src_offset + row * plane_cw;
                dst[dst_start..dst_start + plane_cw]
                    .copy_from_slice(&plane[src_start..src_start + plane_cw]);
            }
        }
    }
}

/// One produced overlay frame: rasterized bytes, a fully transparent frame
/// (the writer holds a shared zero buffer), or a worker failure.
enum ProducedFrame {
    Bytes(Vec<u8>),
    Zero,
    Failed(String),
}

/// Per-plane raster nanoseconds for one produced frame, summed into the
/// feed's counters by the caller. `items` is only non-zero on frames whose
/// evaluated display list actually changed (the plane is cached otherwise),
/// so it measures real re-render work rather than per-frame evaluation.
#[derive(Default)]
struct PlaneRasterNanos {
    cursor: u64,
    items: u64,
    keys: u64,
}

/// Logical planes produced for one output frame. The items plane is `Arc`
/// because the cached render is shared across frames while the evaluated
/// display list is unchanged.
#[derive(Default)]
struct FramePlanes {
    cursor: Option<Vec<u8>>,
    items: Option<Arc<Vec<u8>>>,
    keys: Option<Vec<u8>>,
}

impl FramePlanes {
    /// Borrowed slices in the declared packing order for the plate stream.
    fn plane_slices<'a>(&'a self, kinds: &[PlatePlane]) -> Vec<Option<&'a [u8]>> {
        kinds
            .iter()
            .map(|kind| match kind {
                PlatePlane::Cursor => self.cursor.as_deref(),
                PlatePlane::Items => self.items.as_deref().map(|plane| plane.as_slice()),
                PlatePlane::Keys => self.keys.as_deref(),
            })
            .collect()
    }
}

/// Per-worker raster state. Cursor renderers are cloned per worker because
/// `CursorEngine` keeps a `RefCell` smoothing cache and tiny-skia pixmaps are
/// single-owner; the overlay engine is a pure `&self` reader so `Arc` shares
/// one instance across workers, while the keystroke renderer stays per-worker
/// for its own `RefCell` badge cache.
struct OverlayWorkerState {
    renderers: Vec<(u64, u64, cursor::CursorRenderer)>,
    overlay_engine: Option<Arc<overlay_engine::OverlayEngine>>,
    keystroke_renderer: Option<keystrokes::KeystrokeRenderer>,
    cursor_pixmap: resvg::tiny_skia::Pixmap,
    cursor_origins: Arc<Vec<(i32, i32)>>,
    first_frame_index: u64,
    canvas_width: u32,
    canvas_height: u32,
    /// Canvas-space rects each plane is rasterized at — the cursor renders its
    /// animated tile, while the items/keys pixmaps are allocated at their rect
    /// size and rendered with the rect origin offset.
    cursor_rect: Option<(u32, u32, u32, u32)>,
    items_rect: Option<(u32, u32, u32, u32)>,
    keys_rect: Option<(u32, u32, u32, u32)>,
    items_layer: Option<resvg::tiny_skia::Pixmap>,
    last_display_items: Option<Vec<overlay_engine::DisplayItem>>,
    /// Cached `yuva420p` render of the items plane while the evaluated display
    /// list is unchanged, shared across frames without re-rasterizing.
    cached_plane: Option<Arc<Vec<u8>>>,
    keys_pixmap: Option<resvg::tiny_skia::Pixmap>,
}

impl OverlayWorkerState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        renderers: Vec<(u64, u64, cursor::CursorRenderer)>,
        overlay_engine: Option<Arc<overlay_engine::OverlayEngine>>,
        keystroke_renderer: Option<keystrokes::KeystrokeRenderer>,
        width: u32,
        height: u32,
        cursor_origins: Arc<Vec<(i32, i32)>>,
        first_frame_index: u64,
        cursor_rect: Option<(u32, u32, u32, u32)>,
        items_rect: Option<(u32, u32, u32, u32)>,
        keys_rect: Option<(u32, u32, u32, u32)>,
    ) -> std::result::Result<Self, String> {
        // The cursor plane is a fixed animated tile, not the canvas.
        let (cursor_w, cursor_h) = cursor_rect
            .map(|(_, _, w, h)| (w, h))
            .unwrap_or((width, height));
        let cursor_pixmap = resvg::tiny_skia::Pixmap::new(cursor_w.max(1), cursor_h.max(1))
            .ok_or_else(|| "allocate cursor pixmap failed".to_string())?;
        Ok(Self {
            renderers,
            overlay_engine,
            keystroke_renderer,
            cursor_pixmap,
            cursor_origins,
            first_frame_index,
            canvas_width: width,
            canvas_height: height,
            cursor_rect,
            items_rect,
            keys_rect,
            items_layer: None,
            last_display_items: None,
            cached_plane: None,
            keys_pixmap: None,
        })
    }

    /// Canvas position of the cursor tip at `output_ms`, using the same
    /// effect-window lookup `render_planes` does. The GPU compositor feeds
    /// this to `resolve_loupe_at` so the Glass Loupe lens rides the exact
    /// rendered tip — never the cursor plate's top-left origin.
    fn cursor_canvas_point_at(&self, output_ms: f64) -> Option<(f64, f64)> {
        self.renderers
            .iter()
            .find(|(start_ms, end_ms, _)| {
                output_ms >= *start_ms as f64 && output_ms < *end_ms as f64
            })
            .and_then(|(_, _, renderer)| renderer.cursor_canvas_point(output_ms))
    }

    /// Unzoomed fitted-screen cursor position at `output_ms`, used by Glass
    /// Loupe so overlapping frame zooms still magnify the pixels under the pointer.
    fn cursor_unzoomed_canvas_point_at(&self, output_ms: f64) -> Option<(f64, f64)> {
        self.renderers
            .iter()
            .find(|(start_ms, end_ms, _)| {
                output_ms >= *start_ms as f64 && output_ms < *end_ms as f64
            })
            .and_then(|(_, _, renderer)| renderer.cursor_unzoomed_canvas_point(output_ms))
    }

    /// Render the logical frame planes for `frame_index`, reusing the cached
    /// items plane while the evaluated display list is unchanged. The cursor
    /// plane is per-frame telemetry and is re-rendered whenever an effect is
    /// active at the frame's exact CFR timestamp.
    fn render_planes(
        &mut self,
        frame_index: u64,
        fps: u32,
    ) -> std::result::Result<(FramePlanes, PlaneRasterNanos), String> {
        let mut timings = PlaneRasterNanos::default();
        let output_time_ms = cursor::frame_time_ms(frame_index, fps);
        let overlay_time_ms = output_time_ms.floor().max(0.0) as u64;

        if let Some(engine) = &self.overlay_engine {
            let items_started = std::time::Instant::now();
            let display_list = engine.evaluate(overlay_time_ms);
            if display_list.items.is_empty() {
                self.last_display_items = Some(Vec::new());
                self.cached_plane = None;
            } else if self.last_display_items.as_ref() != Some(&display_list.items) {
                let (rect_x, rect_y, rect_w, rect_h) = self.items_rect.unwrap_or((
                    0,
                    0,
                    self.canvas_width.max(1),
                    self.canvas_height.max(1),
                ));
                let layer = match &mut self.items_layer {
                    Some(layer) => layer,
                    None => {
                        self.items_layer = Some(
                            resvg::tiny_skia::Pixmap::new(rect_w, rect_h)
                                .ok_or_else(|| "allocate overlay pixmap failed".to_string())?,
                        );
                        self.items_layer
                            .as_mut()
                            .expect("items layer just assigned")
                    }
                };
                layer.fill(resvg::tiny_skia::Color::TRANSPARENT);
                engine
                    .render_to_pixmap_cropped(
                        overlay_time_ms,
                        layer,
                        (rect_x as f64, rect_y as f64),
                    )
                    .map_err(|error| format!("render overlay frame: {error}"))?;
                let mut plane = vec![0u8; cursor::yuva420p_len(rect_w, rect_h)];
                cursor::rgba_to_yuva420p(layer.data(), rect_w, rect_h, &mut plane);
                self.cached_plane = Some(Arc::new(plane));
                self.last_display_items = Some(display_list.items);
                timings.items = items_started.elapsed().as_nanos() as u64;
            }
        }
        let items_plane = self.cached_plane.clone();

        let cursor_started = std::time::Instant::now();
        let cursor_plane = match self.renderers.iter_mut().find(|(start_ms, end_ms, _)| {
            output_time_ms >= *start_ms as f64 && output_time_ms < *end_ms as f64
        }) {
            Some((_, _, renderer)) => {
                self.cursor_pixmap
                    .fill(resvg::tiny_skia::Color::TRANSPARENT);
                match self.cursor_rect {
                    Some((rx, ry, rw, rh)) => {
                        // Tile origins are canvas-space; the renderer maps
                        // canvas pixels into this small buffer.
                        let local = frame_index.saturating_sub(self.first_frame_index) as usize;
                        let (origin_x, origin_y) = self
                            .cursor_origins
                            .get(local)
                            .copied()
                            .unwrap_or((rx as i32, ry as i32));
                        renderer.render_frame_at_offset(
                            output_time_ms,
                            self.cursor_pixmap.data_mut(),
                            rw,
                            rh,
                            origin_x,
                            origin_y,
                        );
                        let mut plane = vec![0u8; cursor::yuva420p_len(rw, rh)];
                        cursor::rgba_to_yuva420p(self.cursor_pixmap.data(), rw, rh, &mut plane);
                        Some(plane)
                    }
                    None => {
                        let (rw, rh) = (self.cursor_pixmap.width(), self.cursor_pixmap.height());
                        renderer.render_frame_at(output_time_ms, self.cursor_pixmap.data_mut());
                        let mut plane = vec![0u8; cursor::yuva420p_len(rw, rh)];
                        cursor::rgba_to_yuva420p(self.cursor_pixmap.data(), rw, rh, &mut plane);
                        Some(plane)
                    }
                }
            }
            None => None,
        };
        timings.cursor = cursor_started.elapsed().as_nanos() as u64;

        // Keystroke badges draw at canvas scale into their own plane; the
        // renderer is a pure function of the output timestamp. Outside every
        // display window the plane is guaranteed transparent — skip the fill
        // and rasterization entirely.
        let keys_started = std::time::Instant::now();
        let keys_visible = self.keystroke_renderer.as_ref().is_some_and(|renderer| {
            renderer
                .output_windows()
                .iter()
                .any(|(start, end)| output_time_ms >= *start as f64 && output_time_ms < *end as f64)
        });
        let keys_plane = match &self.keystroke_renderer {
            Some(renderer) if keys_visible => {
                let (rect_x, rect_y, rect_w, rect_h) = self.keys_rect.unwrap_or((
                    0,
                    0,
                    self.canvas_width.max(1),
                    self.canvas_height.max(1),
                ));
                let pixmap = match &mut self.keys_pixmap {
                    Some(pixmap) => pixmap,
                    None => {
                        self.keys_pixmap = Some(
                            resvg::tiny_skia::Pixmap::new(rect_w, rect_h)
                                .ok_or_else(|| "allocate keys pixmap failed".to_string())?,
                        );
                        self.keys_pixmap
                            .as_mut()
                            .expect("keys pixmap just assigned")
                    }
                };
                pixmap.fill(resvg::tiny_skia::Color::TRANSPARENT);
                renderer.render_frame_at_offset(
                    output_time_ms,
                    pixmap,
                    (rect_x as f64, rect_y as f64),
                );
                let mut plane = vec![0u8; cursor::yuva420p_len(rect_w, rect_h)];
                cursor::rgba_to_yuva420p(pixmap.data(), rect_w, rect_h, &mut plane);
                Some(plane)
            }
            // Renderer exists but this frame sits outside every badge window.
            _ => None,
        };
        timings.keys = keys_started.elapsed().as_nanos() as u64;

        Ok((
            FramePlanes {
                cursor: cursor_plane,
                items: items_plane,
                keys: keys_plane,
            },
            timings,
        ))
    }
}

/// How many overlay raster workers to run beside the writer. Rendering is the
/// dominant producer cost (tiny-skia + full-canvas unpremultiply + pack), so
/// half the cores keeps the pipe fed without starving the FFmpeg filter graph.
fn producer_worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|count| (count.get() / 2).clamp(2, 8))
        .unwrap_or(2)
}

/// Stream every composited overlay frame into FFmpeg's stdin.
///
/// In dual-plane mode each frame is `2*width`×`height`: the left half carries
/// the cursor plane composited below camera overlays, the right half carries
/// the annotation/text/image plane composited above them. The overlay graph
/// uses shortest=1, so FFmpeg stops reading stdin as soon as the composed
/// video ends. Feeding ceil(duration*fps) frames can exceed that by one frame;
/// a closed pipe here means the consumer finished, and the exit-status check
/// in the runner decides whether the render actually failed.
///
/// Frames are rasterized on a bounded worker pool — a serial producer
/// (rasterize + unpremultiply + pack + pipe write per frame) is the export
/// pipeline's slowest stage and leaves the hardware encoder idle. The writer
/// reorders worker output so the rawvideo stream stays strictly CFR.
fn feed_cursor_frames(
    stdin: &mut std::process::ChildStdin,
    cursor: &mut CursorFramePlan,
    cancel: &Arc<std::sync::atomic::AtomicBool>,
    halt: Option<&Arc<std::sync::atomic::AtomicBool>>,
) -> Result<()> {
    let mut writer = std::io::BufWriter::with_capacity(256 * 1024, stdin);
    // Planes tile at their own (possibly cropped) sizes inside the declared
    // `stream_width × stream_height` rawvideo frame.
    let plane_sizes: Vec<(usize, usize)> = cursor
        .plane_rects
        .iter()
        .map(|rect| (rect.2 as usize, rect.3 as usize))
        .collect();
    let plane_offsets = cursor.plane_offsets.clone();
    let stream_width = cursor.stream_width as usize;
    let stream_height = cursor.stream_height as usize;
    let frame_byte_len = cursor.frame_byte_len();
    let mut zero_frame = vec![0u8; frame_byte_len];
    fill_transparent_plane(&mut zero_frame, stream_width, stream_height);
    let frame_count = cursor.frame_count;

    // Each worker keeps roughly five live frames (two pixmaps, the cursor
    // copy, the shared items plane, and the packed buffer); cap the pool so a
    // 4K dual-plane canvas stays near ~768 MiB of producer state. Chunked
    // renders share the machine across passes, so both budgets divide by the
    // plan's parallel factor.
    let divisor = cursor.parallel_divisor.max(1);
    let workers = (producer_worker_count() / divisor)
        .max(1)
        .min(((768usize * 1024 * 1024) / divisor / (frame_byte_len.max(1) * 5)).max(2));
    // Bounded in-flight window caps peak memory at ~256 MiB of finished frames
    // while keeping enough work queued to hide render-time variance.
    let window = ((256usize * 1024 * 1024) / divisor / frame_byte_len.max(1))
        .clamp(workers + 2, 64)
        .min(frame_count.max(1) as usize) as u64;
    if workers <= 1 || frame_count <= 1 {
        return feed_cursor_frames_sequential(
            &mut writer,
            cursor,
            cancel,
            halt,
            frame_byte_len,
            &zero_frame,
        );
    }

    struct Dispatch {
        next: u64,
        limit: u64,
    }
    let dispatch = Mutex::new(Dispatch {
        next: 0,
        limit: window,
    });
    let dispatch_changed = std::sync::Condvar::new();
    let abort = std::sync::atomic::AtomicBool::new(false);
    let (frame_tx, frame_rx) = std::sync::mpsc::channel::<(u64, ProducedFrame)>();
    // Finished buffers are recycled back to workers to avoid an 8-33 MiB
    // allocation + zeroing on every frame. Only the dual-plane branch below
    // pops them — on a single-plane stream pushing every finished frame
    // would grow the pool by one plate per frame until memory is exhausted.
    let free_buffers = Mutex::new(Vec::<Vec<u8>>::new());
    let multi_plane = cursor.planes.len() > 1;
    let halted = || halt.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed));
    // Producer-side timing split: `raster` accumulates per-worker render time;
    // the writer records how long it starved on the channel (producer-bound)
    // versus blocked on the pipe (consumer/FFmpeg-bound). The per-plane
    // counters break `raster` down by cursor/items/keys so the ablation
    // matrix can attribute producer cost to a feature.
    let raster_nanos = std::sync::atomic::AtomicU64::new(0);
    let cursor_nanos = std::sync::atomic::AtomicU64::new(0);
    let items_nanos = std::sync::atomic::AtomicU64::new(0);
    let keys_nanos = std::sync::atomic::AtomicU64::new(0);
    let pack_nanos = std::sync::atomic::AtomicU64::new(0);
    let mut recv_wait = Duration::ZERO;
    let mut write_time = Duration::ZERO;
    let mut bytes_written = 0u64;
    let mut zero_frames = 0u64;

    let result = std::thread::scope(|scope| -> Result<()> {
        for _ in 0..workers {
            let dispatch = &dispatch;
            let dispatch_changed = &dispatch_changed;
            let abort = &abort;
            let cancel = &*cancel;
            let frame_tx = frame_tx.clone();
            let free_buffers = &free_buffers;
            // The renderers/engine are cloned per worker here so the spawned
            // closure only moves owned `Send` state; `CursorEngine` is `!Sync`.
            let renderers = cursor.renderers.clone();
            let overlay_engine = cursor.overlay_engine.clone();
            let keystroke_renderer = cursor.keystroke_renderer.clone();
            let width = cursor.canvas_width;
            let height = cursor.canvas_height;
            let cursor_origins = Arc::clone(&cursor.cursor_origins);
            let cursor_rect = cursor.plane_rect(PlatePlane::Cursor);
            let items_rect = cursor.plane_rect(PlatePlane::Items);
            let keys_rect = cursor.plane_rect(PlatePlane::Keys);
            let fps = cursor.fps;
            let first_frame_index = cursor.first_frame_index;
            let planes = cursor.planes.clone();
            let plane_sizes = plane_sizes.clone();
            let plane_offsets = plane_offsets.clone();
            let raster_nanos = &raster_nanos;
            let cursor_nanos = &cursor_nanos;
            let items_nanos = &items_nanos;
            let keys_nanos = &keys_nanos;
            let pack_nanos = &pack_nanos;
            scope.spawn(move || {
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut state = match OverlayWorkerState::new(
                        renderers,
                        overlay_engine,
                        keystroke_renderer,
                        width,
                        height,
                        cursor_origins,
                        first_frame_index,
                        cursor_rect,
                        items_rect,
                        keys_rect,
                    ) {
                        Ok(state) => state,
                        Err(error) => {
                            let _ = frame_tx.send((0, ProducedFrame::Failed(error)));
                            return;
                        }
                    };
                    loop {
                        if cancel.load(std::sync::atomic::Ordering::Relaxed)
                            || abort.load(std::sync::atomic::Ordering::Relaxed)
                            || halt
                                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
                        {
                            return;
                        }
                        let frame_index = {
                            let mut guard = dispatch
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            loop {
                                if abort.load(std::sync::atomic::Ordering::Relaxed)
                                    || halt.is_some_and(|flag| {
                                        flag.load(std::sync::atomic::Ordering::Relaxed)
                                    })
                                    || guard.next >= frame_count
                                {
                                    return;
                                }
                                if guard.next < guard.limit {
                                    let index = guard.next;
                                    guard.next += 1;
                                    break index;
                                }
                                guard = dispatch_changed
                                    .wait(guard)
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                            }
                        };

                        let render_started = std::time::Instant::now();
                        let (produced, plane_nanos, pack_elapsed) = match state
                            .render_planes(frame_index + first_frame_index, fps)
                        {
                            Ok((frame, plane_nanos)) => {
                                let pack_started = std::time::Instant::now();
                                let produced = if multi_plane {
                                    let slices = frame.plane_slices(&planes);
                                    if slices.iter().all(Option::is_none) {
                                        ProducedFrame::Zero
                                    } else {
                                        let mut buffer = free_buffers
                                            .lock()
                                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                                            .pop()
                                            .unwrap_or_else(|| vec![0u8; frame_byte_len]);
                                        buffer.resize(frame_byte_len, 0);
                                        pack_overlay_planes(
                                            &mut buffer,
                                            &plane_sizes,
                                            &plane_offsets,
                                            stream_width,
                                            stream_height,
                                            &slices,
                                        );
                                        ProducedFrame::Bytes(buffer)
                                    }
                                } else {
                                    // Single-plane stream: hand the owned buffer
                                    // straight to the writer, no repack copy.
                                    let plane = match planes.first().copied() {
                                        Some(PlatePlane::Cursor) => frame.cursor,
                                        Some(PlatePlane::Items) => frame.items.map(arc_into_vec),
                                        Some(PlatePlane::Keys) => frame.keys,
                                        None => None,
                                    };
                                    match plane {
                                        Some(plane) => ProducedFrame::Bytes(plane),
                                        None => ProducedFrame::Zero,
                                    }
                                };
                                (produced, plane_nanos, pack_started.elapsed())
                            }
                            Err(error) => (
                                ProducedFrame::Failed(error),
                                PlaneRasterNanos::default(),
                                Duration::ZERO,
                            ),
                        };
                        let order = std::sync::atomic::Ordering::Relaxed;
                        raster_nanos.fetch_add(render_started.elapsed().as_nanos() as u64, order);
                        cursor_nanos.fetch_add(plane_nanos.cursor, order);
                        items_nanos.fetch_add(plane_nanos.items, order);
                        keys_nanos.fetch_add(plane_nanos.keys, order);
                        pack_nanos.fetch_add(pack_elapsed.as_nanos() as u64, order);

                        let is_failure = matches!(produced, ProducedFrame::Failed(_));
                        if frame_tx.send((frame_index, produced)).is_err() {
                            return;
                        }
                        if is_failure {
                            abort.store(true, std::sync::atomic::Ordering::Relaxed);
                            dispatch_changed.notify_all();
                            return;
                        }
                    }
                }));
                if run.is_err() {
                    let _ = frame_tx.send((
                        u64::MAX,
                        ProducedFrame::Failed("overlay worker panicked".to_string()),
                    ));
                }
            });
        }
        // The scope owns the receiver side; dropping our sender clone lets the
        // channel close once every worker exits. recycle_tx stays alive for the
        // writer loop below.
        drop(frame_tx);

        let mut expected = 0u64;
        let mut pending = std::collections::BTreeMap::new();
        let result: Result<()> = (|| {
            while expected < frame_count {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) || halted() {
                    return Err(InternalError::Media("export cancelled".into()).into());
                }
                let recv_started = std::time::Instant::now();
                let (frame_index, produced) = match frame_rx.recv() {
                    Ok(message) => {
                        recv_wait += recv_started.elapsed();
                        message
                    }
                    Err(_) => {
                        // Every sender is gone before all frames arrived: only
                        // an unreported worker exit can leave a permanent gap.
                        if expected < frame_count
                            && !cancel.load(std::sync::atomic::Ordering::Relaxed)
                            && !halted()
                        {
                            return Err(InternalError::Media(
                                "overlay frame producer terminated early".into(),
                            )
                            .into());
                        }
                        break;
                    }
                };
                match produced {
                    ProducedFrame::Failed(error) => {
                        abort.store(true, std::sync::atomic::Ordering::Relaxed);
                        dispatch_changed.notify_all();
                        return Err(InternalError::Media(error).into());
                    }
                    produced => {
                        pending.insert(frame_index, produced);
                    }
                }
                while let Some(produced) = pending.remove(&expected) {
                    if matches!(produced, ProducedFrame::Zero) {
                        zero_frames += 1;
                    }
                    let write_started = std::time::Instant::now();
                    let written = match &produced {
                        ProducedFrame::Zero => writer.write_all(&zero_frame),
                        ProducedFrame::Bytes(bytes) => writer.write_all(bytes),
                        ProducedFrame::Failed(_) => unreachable!("failures return early"),
                    };
                    write_time += write_started.elapsed();
                    bytes_written += frame_byte_len as u64;
                    if let Err(error) = written {
                        if is_pipe_closed(&error) {
                            return Ok(());
                        }
                        return Err(
                            InternalError::Media(format!("write overlay frame: {error}")).into(),
                        );
                    }
                    if let ProducedFrame::Bytes(bytes) = produced {
                        if multi_plane {
                            free_buffers
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .push(bytes);
                        }
                    }
                    expected += 1;
                    let mut guard = dispatch
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.limit = expected + window;
                    drop(guard);
                    dispatch_changed.notify_all();
                }
            }
            Ok(())
        })();
        // Wake waiting workers so the scope can join even on early exits
        // (cancel, pipe close, or failure).
        abort.store(true, std::sync::atomic::Ordering::Relaxed);
        dispatch_changed.notify_all();
        result
    });
    let _ = writer.flush();
    info!(
        frames = frame_count,
        workers,
        zero_frames,
        bytes_mib = bytes_written / (1024 * 1024),
        raster_ms = raster_nanos.load(std::sync::atomic::Ordering::Relaxed) / 1_000_000,
        cursor_ms = cursor_nanos.load(std::sync::atomic::Ordering::Relaxed) / 1_000_000,
        items_ms = items_nanos.load(std::sync::atomic::Ordering::Relaxed) / 1_000_000,
        keys_ms = keys_nanos.load(std::sync::atomic::Ordering::Relaxed) / 1_000_000,
        pack_ms = pack_nanos.load(std::sync::atomic::Ordering::Relaxed) / 1_000_000,
        starved_ms = recv_wait.as_millis() as u64,
        write_ms = write_time.as_millis() as u64,
        "export: plate feed finished"
    );
    result
}

fn arc_into_vec(plane: Arc<Vec<u8>>) -> Vec<u8> {
    match Arc::try_unwrap(plane) {
        Ok(bytes) => bytes,
        Err(shared) => (*shared).clone(),
    }
}

/// Serial producer used when the worker pool degenerates to a single thread.
fn feed_cursor_frames_sequential(
    writer: &mut std::io::BufWriter<&mut std::process::ChildStdin>,
    cursor: &mut CursorFramePlan,
    cancel: &Arc<std::sync::atomic::AtomicBool>,
    halt: Option<&Arc<std::sync::atomic::AtomicBool>>,
    frame_byte_len: usize,
    zero_frame: &[u8],
) -> Result<()> {
    let plane_sizes: Vec<(usize, usize)> = cursor
        .plane_rects
        .iter()
        .map(|rect| (rect.2 as usize, rect.3 as usize))
        .collect();
    let plane_offsets = cursor.plane_offsets.clone();
    let stream_width = cursor.stream_width as usize;
    let stream_height = cursor.stream_height as usize;
    let multi_plane = cursor.planes.len() > 1;
    let mut packed_frame = if multi_plane {
        vec![0u8; frame_byte_len]
    } else {
        Vec::new()
    };
    let mut state = OverlayWorkerState::new(
        cursor.renderers.clone(),
        cursor.overlay_engine.clone(),
        cursor.keystroke_renderer.clone(),
        cursor.canvas_width,
        cursor.canvas_height,
        Arc::clone(&cursor.cursor_origins),
        cursor.first_frame_index,
        cursor.plane_rect(PlatePlane::Cursor),
        cursor.plane_rect(PlatePlane::Items),
        cursor.plane_rect(PlatePlane::Keys),
    )
    .map_err(InternalError::Media)?;

    // Same producer breakdown as the parallel path: raster vs pipe write, so a
    // single-producer pass still shows where the feed time went.
    let mut raster = std::time::Duration::ZERO;
    let mut plane_nanos = PlaneRasterNanos::default();
    let mut pack_time = std::time::Duration::ZERO;
    let mut write_time = std::time::Duration::ZERO;
    let mut zero_frames = 0u64;
    for frame_index in 0..cursor.frame_count {
        if cancel.load(std::sync::atomic::Ordering::Relaxed)
            || halt.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        {
            return Err(InternalError::Media("export cancelled".into()).into());
        }
        let render_started = std::time::Instant::now();
        let (frame, frame_nanos) = state
            .render_planes(frame_index + cursor.first_frame_index, cursor.fps)
            .map_err(InternalError::Media)?;
        raster += render_started.elapsed();
        plane_nanos.cursor += frame_nanos.cursor;
        plane_nanos.items += frame_nanos.items;
        plane_nanos.keys += frame_nanos.keys;

        let pack_started = std::time::Instant::now();
        let frame: &[u8] = if multi_plane {
            let slices = frame.plane_slices(&cursor.planes);
            if slices.iter().all(Option::is_none) {
                zero_frame
            } else {
                pack_overlay_planes(
                    &mut packed_frame,
                    &plane_sizes,
                    &plane_offsets,
                    stream_width,
                    stream_height,
                    &slices,
                );
                packed_frame.as_slice()
            }
        } else {
            match cursor.planes.first().copied() {
                Some(PlatePlane::Cursor) => frame.cursor.as_deref(),
                Some(PlatePlane::Items) => frame.items.as_deref().map(|plane| plane.as_slice()),
                Some(PlatePlane::Keys) => frame.keys.as_deref(),
                None => None,
            }
            .unwrap_or(zero_frame)
        };
        pack_time += pack_started.elapsed();

        if std::ptr::eq(frame.as_ptr(), zero_frame.as_ptr()) {
            zero_frames += 1;
        }
        let write_started = std::time::Instant::now();
        if let Err(error) = writer.write_all(frame) {
            if is_pipe_closed(&error) {
                return Ok(());
            }
            return Err(InternalError::Media(format!("write overlay frame: {error}")).into());
        }
        write_time += write_started.elapsed();
    }
    let _ = writer.flush();
    info!(
        frames = cursor.frame_count,
        workers = 1,
        zero_frames,
        bytes_mib = cursor.frame_count * frame_byte_len as u64 / (1024 * 1024),
        raster_ms = raster.as_millis() as u64,
        cursor_ms = plane_nanos.cursor / 1_000_000,
        items_ms = plane_nanos.items / 1_000_000,
        keys_ms = plane_nanos.keys / 1_000_000,
        pack_ms = pack_time.as_millis() as u64,
        write_ms = write_time.as_millis() as u64,
        "export: plate feed finished"
    );
    Ok(())
}

fn cursor_settings_for_effect(
    base: &cursor::CursorSettings,
    effect: &RenderPlanCursorEffect,
) -> cursor::CursorSettings {
    let mut value = serde_json::to_value(base).unwrap_or_else(|_| serde_json::json!({}));
    if let (Some(base_object), Some(effect_object)) =
        (value.as_object_mut(), effect.settings.as_object())
    {
        for (key, setting) in effect_object {
            base_object.insert(key.clone(), setting.clone());
        }
    }
    if let Some(object) = value.as_object_mut() {
        object.insert("enabled".into(), serde_json::Value::Bool(effect.enabled));
        object.insert(
            "preset".into(),
            serde_json::Value::String(effect.preset_id.clone()),
        );
        object.insert("scale".into(), serde_json::Value::from(effect.scale));
        if effect.smoothing == "off" {
            object.insert("smoothMovement".into(), serde_json::Value::Bool(false));
        } else {
            object.insert("smoothMovement".into(), serde_json::Value::Bool(true));
            if effect.smoothing == "strong" {
                object.insert("smoothFactor".into(), serde_json::Value::from(0.12));
            }
        }
    }
    serde_json::from_value(value).unwrap_or_else(|_| base.clone())
}

/// Legacy intermediate path from the retired two-pass cursor render, kept only
/// so cleanup removes files left behind by older app versions.
fn cursor_partial_output_path(output_path: &Path) -> PathBuf {
    let stem = output_path
        .file_stem()
        .map(|value| value.to_string_lossy())
        .unwrap_or_else(|| "export".into());
    output_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{stem}.cursor.partial.mp4"))
}

fn collect_input_assets(
    plan: &RenderPlan,
    asset_paths: &HashMap<String, PathBuf>,
) -> Result<Vec<(String, PathBuf)>> {
    let mut asset_ids = std::collections::BTreeSet::new();
    asset_ids.extend(plan.segments.iter().map(|segment| segment.asset_id.clone()));
    asset_ids.extend(plan.overlays.iter().map(|overlay| overlay.asset_id.clone()));
    if let Some(tracks) = &plan.audio_tracks {
        for track in tracks {
            asset_ids.insert(track.asset_id.clone());
            asset_ids.extend(
                track
                    .segments
                    .iter()
                    .map(|segment| segment.asset_id.clone()),
            );
        }
    }
    if let Some(track) = &plan.audio {
        asset_ids.insert(track.asset_id.clone());
        asset_ids.extend(
            track
                .segments
                .iter()
                .map(|segment| segment.asset_id.clone()),
        );
    }
    for effect in plan.cursor_effects.iter().filter(|effect| effect.enabled) {
        let path = asset_paths.get(&effect.asset_id).ok_or_else(|| {
            InternalError::Permissions("cursor effect references a missing asset".into())
        })?;
        if !path.is_file() {
            return Err(InternalError::Storage("cursor effect asset is not a file".into()).into());
        }
    }

    asset_ids.retain(|id| {
        !id.starts_with("synth:") && !id.starts_with("synthetic:") && !id.starts_with("color:")
    });

    asset_ids
        .into_iter()
        .map(|asset_id| {
            let path = asset_paths.get(&asset_id).cloned().ok_or_else(|| {
                InternalError::Permissions(
                    "render plan references a missing or unauthorized asset".into(),
                )
            })?;
            if !path.is_file() {
                return Err(InternalError::Storage("render asset is not a file".into()).into());
            }
            Ok((asset_id, path))
        })
        .collect()
}

impl RenderPlan {
    pub fn validate(&self) -> Result<()> {
        if self.project_id.trim().is_empty() || self.duration_ms == 0 || self.segments.is_empty() {
            return Err(InternalError::Media(
                "render plan identity, duration, and segments are required".into(),
            )
            .into());
        }
        let canvas = self
            .canvas
            .as_ref()
            .ok_or_else(|| InternalError::Media("render plan canvas is required".into()))?;
        validate_canvas(canvas)?;

        let mut previous_end = 0;
        for segment in &self.segments {
            validate_segment(segment, &self.project_id)?;
            if segment.output_start_ms < previous_end {
                return Err(
                    InternalError::Media("render segments overlap in output time".into()).into(),
                );
            }
            previous_end = segment.output_end_ms;
            if !segment.speed.is_finite() || segment.speed <= 0.0 {
                return Err(InternalError::Media("render segment speed is invalid".into()).into());
            }
        }
        if previous_end > self.duration_ms {
            return Err(InternalError::Media("render segment exceeds plan duration".into()).into());
        }
        let mut expected_gaps = Vec::new();
        let mut cursor_ms = 0;
        for segment in &self.segments {
            if segment.output_start_ms > cursor_ms {
                expected_gaps.push((cursor_ms, segment.output_start_ms));
            }
            cursor_ms = segment.output_end_ms;
        }
        if cursor_ms < self.duration_ms {
            expected_gaps.push((cursor_ms, self.duration_ms));
        }
        if expected_gaps.len() != self.gaps.len()
            || expected_gaps
                .iter()
                .zip(&self.gaps)
                .any(|((start, end), gap)| *start != gap.start_ms || *end != gap.end_ms)
        {
            return Err(
                InternalError::Media("render gaps do not match output timing".into()).into(),
            );
        }
        for gap in &self.gaps {
            if gap.start_ms >= gap.end_ms || gap.end_ms > self.duration_ms {
                return Err(InternalError::Media("render gap range is invalid".into()).into());
            }
        }
        if self.caption_mode != "burn-in"
            && self.caption_mode != "sidecar"
            && self.caption_mode != "none"
        {
            return Err(InternalError::Media("caption export mode is unsupported".into()).into());
        }
        if self
            .overlays
            .iter()
            .any(|overlay| !overlay_values_are_finite(overlay))
            || self.masks.iter().any(|mask| !mask_values_are_finite(mask))
            || self
                .zoom_segments
                .iter()
                .any(|segment| !zoom_values_are_finite(segment))
        {
            return Err(
                InternalError::Media("render effect contains a non-finite value".into()).into(),
            );
        }
        for effect in self.cursor_effects.iter().filter(|effect| effect.enabled) {
            if !effect.scale.is_finite() || effect.scale <= 0.0 || effect.start_ms >= effect.end_ms
            {
                return Err(
                    InternalError::Media("cursor effect settings are invalid".into()).into(),
                );
            }
        }
        let audio_tracks = self
            .audio_tracks
            .as_ref()
            .into_iter()
            .flatten()
            .chain(self.audio.iter());
        for track in audio_tracks {
            if !track.volume.is_finite() || !(0.0..=2.0).contains(&track.volume) {
                return Err(InternalError::Media("audio track volume is invalid".into()).into());
            }
            for segment in &track.segments {
                validate_segment(segment, &self.project_id)?;
            }
        }
        if self
            .captions
            .iter()
            .any(|caption| caption.start_ms >= caption.end_ms || caption.end_ms > self.duration_ms)
            || self.chapters.iter().any(|chapter| {
                chapter.start_ms >= chapter.end_ms || chapter.end_ms > self.duration_ms
            })
            || self
                .masks
                .iter()
                .any(|mask| mask.start_ms >= mask.end_ms || mask.end_ms > self.duration_ms)
            || self.overlays.iter().any(|overlay| {
                overlay.source_in_ms >= overlay.source_out_ms
                    || overlay.output_start_ms >= overlay.output_end_ms
                    || overlay.output_end_ms > self.duration_ms
            })
            || self.zoom_segments.iter().any(|segment| {
                segment.start_ms >= segment.end_ms || segment.end_ms > self.duration_ms
            })
            || self
                .cursor_effects
                .iter()
                .any(|effect| effect.start_ms >= effect.end_ms || effect.end_ms > self.duration_ms)
        {
            return Err(
                InternalError::Media("render effect range exceeds plan duration".into()).into(),
            );
        }
        Ok(())
    }
}

pub(crate) fn validate_export_settings(settings: &ExportSettings, plan: &RenderPlan) -> Result<()> {
    // Container/codec pairs. ProRes is a MOV-only intermediate codec; the
    // animated containers keep their own muxers.
    let valid_container_codec = match settings.container.as_str() {
        "mp4" => matches!(settings.codec.as_str(), "h264" | "hevc"),
        "mov" => matches!(settings.codec.as_str(), "prores"),
        "gif" => matches!(settings.codec.as_str(), "gif" | "h264" | "hevc"),
        "webp" => matches!(settings.codec.as_str(), "webp" | "h264" | "hevc"),
        _ => false,
    };
    if !valid_container_codec {
        return Err(InternalError::Media("export codec or container is unsupported".into()).into());
    }
    if settings.codec == "prores"
        && !matches!(
            settings.prores_profile.as_str(),
            "proxy" | "lt" | "standard" | "hq"
        )
    {
        return Err(InternalError::Media("ProRes profile is unsupported".into()).into());
    }
    if !matches!(settings.encoder.as_str(), "auto" | "software") {
        return Err(InternalError::Media("export encoder preference is unsupported".into()).into());
    }
    if !matches!(settings.renderer.as_str(), "auto" | "gpu" | "compatibility") {
        return Err(
            InternalError::Media("export renderer preference is unsupported".into()).into(),
        );
    }
    if !matches!(
        settings.resolution.as_str(),
        "canvas" | "720p" | "1080p" | "1440p" | "2160p"
    ) {
        return Err(InternalError::Media("export resolution is unsupported".into()).into());
    }
    if !matches!(settings.frame_rate.as_str(), "project" | "24" | "30" | "60") {
        return Err(InternalError::Media("export frame rate is unsupported".into()).into());
    }
    if !matches!(
        settings.preset.as_str(),
        "default-mp4"
            | "fast-share"
            | "balanced"
            | "high-quality"
            | "smooth-60fps"
            | "ultra-4k"
            | "ultra-4k-60"
            | "vertical"
            | "square"
            | "selected-range"
            | "gif-balanced"
            | "gif-high-quality"
            | "gif-fast"
            | "webp-balanced"
            | "webp-high-quality"
            | "webp-fast"
            | "webp-lossless"
    ) {
        return Err(InternalError::Media("export preset is unsupported".into()).into());
    }
    if settings.caption_mode != plan.caption_mode {
        return Err(InternalError::Media(
            "export caption settings do not match the render plan".into(),
        )
        .into());
    }
    if !matches!(
        settings.chapter_mode.as_str(),
        "embed" | "sidecar" | "both" | "none"
    ) {
        return Err(InternalError::Media("export chapter mode is unsupported".into()).into());
    }
    let is_animation = settings.container == "gif"
        || settings.container == "webp"
        || settings.preset.starts_with("gif-")
        || settings.preset.starts_with("webp-");
    if !is_animation && settings.chapter_mode != plan.chapter_mode {
        return Err(InternalError::Media(
            "export chapter settings do not match the render plan".into(),
        )
        .into());
    }
    if let Some(range) = &settings.range {
        if range.end_ms <= range.start_ms {
            return Err(InternalError::Media("export range is invalid".into()).into());
        }
    }
    if settings.preset == "selected-range" && settings.range.is_none() {
        return Err(InternalError::Media("selected-range export requires a range".into()).into());
    }
    if is_animation && plan.duration_ms > MAX_ANIMATION_DURATION_MS {
        return Err(InternalError::Media(
            "Animated GIF/WebP exports are limited to 60 seconds. Use Selected range to export a shorter clip."
                .into(),
        )
        .into());
    }
    if settings.preset == "vertical"
        && plan
            .canvas
            .as_ref()
            .is_some_and(|canvas| canvas.width >= canvas.height)
    {
        return Err(InternalError::Media(
            "vertical export requires a vertical project canvas".into(),
        )
        .into());
    }
    if settings.preset == "square"
        && plan
            .canvas
            .as_ref()
            .is_some_and(|canvas| canvas.width != canvas.height)
    {
        return Err(
            InternalError::Media("square export requires a square project canvas".into()).into(),
        );
    }
    screen_framing::validate(plan.screen_framing.as_ref())?;
    Ok(())
}

fn audio_bitrate(settings: &ExportSettings) -> &'static str {
    if matches!(
        settings.preset.as_str(),
        "high-quality" | "ultra-4k" | "ultra-4k-60"
    ) {
        "192k"
    } else {
        "128k"
    }
}

/// Encoded-audio arguments for the deliverable. ProRes movies carry
/// uncompressed PCM so NLEs get an edit-friendly master; every other export
/// uses the preset's AAC bitrate.
pub(crate) fn export_audio_args(settings: &ExportSettings) -> Vec<String> {
    if settings.codec == "prores" {
        return vec!["-c:a".into(), "pcm_s16le".into()];
    }
    vec![
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        audio_bitrate(settings).into(),
    ]
}

/// MP4/MOV mux flags for the finished file. `write_colr` preserves the colour
/// tagging ProRes masters rely on when a grading app opens them.
pub(crate) fn export_movflags(settings: &ExportSettings) -> &'static str {
    if settings.codec == "prores" {
        "+faststart+write_colr"
    } else {
        "+faststart"
    }
}

/// Explicit muxer for ProRes. The temp partial path keeps the `.mp4`
/// extension (atomic replace only renames it), so the MOV muxer must be named
/// on the command line instead of inferred from the file name.
pub(crate) fn export_forced_muxer(settings: &ExportSettings) -> Option<&'static str> {
    (settings.codec == "prores").then_some("mov")
}

/// ProRes is intra-only, so the rate is fixed by profile and pixel rate.
/// Values are bits per pixel at any resolution (HQ ≈ 220 Mbps at 1080p30).
fn prores_bits_per_pixel(profile: &str) -> f64 {
    match profile {
        "proxy" => 0.94,
        "lt" => 1.77,
        "standard" => 2.64,
        _ => 3.54,
    }
}

/// Muxed-audio bitrate for the disk estimate (`pcm_s16le` stereo is 48 kHz
/// × 16-bit × 2 channels).
fn audio_bits_per_second(settings: &ExportSettings) -> f64 {
    if settings.codec == "prores" {
        48_000.0 * 16.0 * 2.0
    } else if audio_bitrate(settings) == "192k" {
        192_000.0
    } else {
        128_000.0
    }
}

/// Rough output-size bound for the disk preflight: delivered pixels × frame
/// rate × bits-per-pixel, plus the muxed audio stream. `bits_per_pixel` is
/// chosen by the caller for the artifact being sized (final MP4 vs MPEG-TS
/// chunks). The canvas frame rate has already been re-gridded for the
/// requested tier, and the raster is the delivered one (resolution tier applied).
fn estimate_export_bytes(plan: &RenderPlan, settings: &ExportSettings, bits_per_pixel: f64) -> u64 {
    let duration_s = plan.duration_ms as f64 / 1000.0;
    let (width, height, fps) = plan
        .canvas
        .as_ref()
        .map(|canvas| {
            let (width, height) =
                export_output_dimensions(canvas.width, canvas.height, settings, None);
            (width as f64, height as f64, canvas.fps.max(1) as f64)
        })
        .unwrap_or((1920.0, 1080.0, 30.0));
    let bits_per_pixel = if settings.codec == "prores" {
        prores_bits_per_pixel(&settings.prores_profile)
    } else {
        bits_per_pixel
    };
    let video_bytes = width * height * fps * bits_per_pixel * duration_s / 8.0;
    let audio_bps = if settings.container == "gif" || settings.container == "webp" {
        0.0
    } else {
        audio_bits_per_second(settings)
    };
    (video_bytes + audio_bps / 8.0 * duration_s) as u64
}

/// Preflight the output drive. The estimate is deliberately a low bound, so
/// this only ever trips when the disk is plainly too small.
fn ensure_export_disk_space(
    output_path: &Path,
    plan: &RenderPlan,
    settings: &ExportSettings,
) -> Result<()> {
    const MARGIN_BYTES: u64 = 64 * 1024 * 1024;
    let required = estimate_export_bytes(plan, settings, 0.01) + MARGIN_BYTES;
    match crate::media::disk::available_space(output_path) {
        Ok(free) if free < required => Err(InternalError::Storage(format!(
            "Not enough free disk space for this export: about {:.1} GB needed, {:.1} GB free.",
            required as f64 / 1024.0_f64.powi(3),
            free as f64 / 1024.0_f64.powi(3)
        ))
        .into()),
        Ok(_) => Ok(()),
        Err(error) => {
            warn!(error = %error, "could not check free disk space before export");
            Ok(())
        }
    }
}

/// Chunked mode writes one MPEG-TS intermediate per pass to the temp drive,
/// which may be a different volume than the output — check it can hold a more
/// generous estimate and fall back to a single pass when it cannot.
fn chunk_temp_space_ok(plan: &RenderPlan, settings: &ExportSettings) -> bool {
    let probe = std::env::temp_dir().join("recordforge-space-probe");
    match crate::media::disk::available_space(&probe) {
        Ok(free) => {
            let required = estimate_export_bytes(plan, settings, 0.05) + 256 * 1024 * 1024;
            if free >= required {
                return true;
            }
            info!(
                free,
                required, "insufficient temp space for chunked export, using single pass"
            );
            false
        }
        Err(error) => {
            warn!(error = %error, "could not check temp disk space for chunked export");
            true
        }
    }
}

fn atempo_filter(speed: f64) -> String {
    let mut remaining = speed;
    let mut filters = Vec::new();
    while remaining > 2.0 {
        filters.push("atempo=2.0".to_string());
        remaining /= 2.0;
    }
    while remaining < 0.5 {
        filters.push("atempo=0.5".to_string());
        remaining /= 0.5;
    }
    if (remaining - 1.0).abs() > f64::EPSILON {
        filters.push(format!("atempo={remaining:.6}"));
    }
    if filters.is_empty() {
        String::new()
    } else {
        format!(",{}", filters.join(","))
    }
}

/// True when a stdin write failed because the reader already exited. Windows
/// reports this as ERROR_BROKEN_PIPE (109) or ERROR_NO_DATA (232).
fn is_pipe_closed(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::BrokenPipe
        || matches!(error.raw_os_error(), Some(109) | Some(232))
}

/// Scrub filesystem paths out of an FFmpeg diagnostic line. Media paths must
/// never reach logs or user-facing errors, but the surrounding reason (for
/// example "Invalid argument" or "No such file or directory") is safe to keep.
fn redact_paths(line: &str) -> String {
    line.split_whitespace()
        .map(|token| {
            let cleaned = token.trim_matches(|c| c == '\'' || c == '"' || c == ',' || c == ')');
            let looks_like_path = cleaned.contains(":\\")
                || cleaned.contains(":/")
                || cleaned.starts_with('\\')
                || (cleaned.starts_with('/') && cleaned.len() > 1);
            if looks_like_path {
                "<path>"
            } else {
                token
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// FFmpeg reports ENOSPC in a few phrasings depending on which writer or muxer
/// trips over it — recognize them all so the user gets an actionable error.
fn is_disk_full_diagnostic(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("no space left on device")
        || lower.contains("not enough space on the disk")
        || lower.contains("disk full")
}

/// Extract the most actionable FFmpeg error detail from raw stderr with all
/// paths redacted, falling back to a generic message when stderr is empty.
fn ffmpeg_failure_detail(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    let lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(redact_paths)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if lines.is_empty() {
        return None;
    }
    // Filter out trailing generic muxer/conversion status lines to reveal the root cause line
    let meaningful_lines = lines
        .iter()
        .filter(|line| {
            !line.contains("Conversion failed")
                && !line.contains("Nothing was written into output file")
                && !line.starts_with("Error closing file")
        })
        .collect::<Vec<_>>();

    // FFmpeg prints the actionable line right before its errno-style summary —
    // e.g. "[AVFilterGraph] No such filter: 'x'" then "Error : Filter not
    // found" — so surface the last two lines; the tail alone hides the cause.
    let detail = match meaningful_lines.as_slice() {
        [.., prev, last] => format!("{prev} | {last}"),
        [last] => (*last).clone(),
        [] => String::new(),
    };
    if !detail.is_empty() {
        return Some(detail.chars().take(300).collect());
    }

    lines.last().map(|line| line.chars().take(300).collect())
}

/// True when a stderr line belongs to a `-progress` block rather than a
/// diagnostic message.
fn is_progress_line(line: &str) -> bool {
    const PROGRESS_KEYS: [&str; 10] = [
        "frame=",
        "fps=",
        "stream_",
        "bitrate=",
        "total_size=",
        "out_time",
        "dup_frames=",
        "drop_frames=",
        "speed=",
        "progress=",
    ];
    PROGRESS_KEYS.iter().any(|key| line.starts_with(key))
}

/// Run one FFmpeg export command.
///
/// Stderr is drained on a dedicated thread because `-progress pipe:2` emits a
/// continuous block stream that would otherwise fill the pipe and deadlock the
/// child; progress lines are reported through `on_progress` (as a 0..1 ratio
/// of expected duration) and non-progress lines are kept as diagnostics.
/// `halt` is an optional cooperative stop shared across sibling renders: a
/// chunked export sets it when any pass fails so the other FFmpeg processes
/// die immediately instead of finishing their slices.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_export_ffmpeg(
    command: &mut Command,
    cancel: &Arc<std::sync::atomic::AtomicBool>,
    halt: Option<&Arc<std::sync::atomic::AtomicBool>>,
    partial_path: &Path,
    stage: &str,
    expected_duration_ms: Option<u64>,
    mut cursor: Option<CursorFramePlan>,
    on_progress: Option<&(dyn Fn(f64) + Sync)>,
) -> Result<()> {
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    if cursor.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command
        .spawn()
        .map_err(|error| InternalError::Media(format!("start {stage}: {error}")))?;
    let pass_started = std::time::Instant::now();

    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| InternalError::Media(format!("{stage} stderr unavailable")))?;

    // Last `speed=` multiplier FFmpeg reported, captured off the progress
    // stream so pass logs can compare encode throughput across stages.
    let last_speed = Arc::new(Mutex::new(None::<f64>));

    // A scoped thread lets the drain borrow the progress callback while
    // guaranteeing it is joined before this function returns.
    std::thread::scope(|scope| -> Result<()> {
        let diagnostics = {
            let last_speed = Arc::clone(&last_speed);
            scope.spawn(move || {
                use std::io::BufRead;
                let reader = std::io::BufReader::new(stderr);
                let mut diagnostic = Vec::new();
                for line in reader.lines().map_while(|result| result.ok()) {
                    let trimmed = line.trim_end();
                    if is_progress_line(trimmed) {
                        if let Some(speed) = trimmed
                            .strip_prefix("speed=")
                            .and_then(|value| value.trim().strip_suffix('x'))
                            .and_then(|value| value.parse::<f64>().ok())
                        {
                            *last_speed
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(speed);
                        }
                        if let (Some(report), Some(duration_ms)) =
                            (on_progress, expected_duration_ms)
                        {
                            if let Some(time_ms) = crate::media::parse_ffmpeg_time(trimmed) {
                                if duration_ms > 0 {
                                    report((time_ms as f64 / duration_ms as f64).clamp(0.0, 1.0));
                                }
                            }
                        }
                    } else if !trimmed.is_empty() {
                        diagnostic.extend_from_slice(trimmed.as_bytes());
                        diagnostic.push(b'\n');
                    }
                }
                diagnostic
            })
        };

        let feed_started = std::time::Instant::now();
        let fed = match cursor.as_mut() {
            Some(cursor_plan) => match child.stdin.take() {
                Some(mut stdin) => feed_cursor_frames(&mut stdin, cursor_plan, cancel, halt),
                None => Err(InternalError::Media("cursor overlay stdin unavailable".into()).into()),
            },
            None => Ok(()),
        };
        let feed_elapsed = feed_started.elapsed();
        if let Err(error) = fed {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(partial_path);
            return Err(error);
        }
        drop(child.stdin.take());

        loop {
            let stopped = cancel.load(std::sync::atomic::Ordering::Relaxed)
                || halt.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed));
            if stopped {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(partial_path);
                return Err(InternalError::Media("export cancelled".into()).into());
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    let diagnostic = diagnostics.join().unwrap_or_default();
                    if status.success() {
                        let speed = last_speed
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .take();
                        info!(
                            stage,
                            elapsed_ms = pass_started.elapsed().as_millis() as u64,
                            feed_ms = feed_elapsed.as_millis() as u64,
                            ffmpeg_speed = speed,
                            "export: ffmpeg pass complete"
                        );
                        return Ok(());
                    }
                    let _ = std::fs::remove_file(partial_path);
                    let detail = ffmpeg_failure_detail(&diagnostic)
                        .unwrap_or_else(|| "no diagnostic output".into());
                    let stderr_text = String::from_utf8_lossy(&diagnostic);
                    // Media paths must never reach logs (AGENTS.md security rules).
                    let redacted_stderr = stderr_text
                        .lines()
                        .map(redact_paths)
                        .collect::<Vec<_>>()
                        .join("\n");
                    tracing::error!(stage, detail = %detail, stderr = %redacted_stderr, "ffmpeg export process failed");
                    if is_disk_full_diagnostic(&stderr_text) {
                        return Err(InternalError::Storage(
                            "The disk ran out of space during export. Free up space and retry."
                                .into(),
                        )
                        .into());
                    }
                    return Err(InternalError::Media(format!("{stage} failed: {detail}")).into());
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = std::fs::remove_file(partial_path);
                    return Err(InternalError::Media(format!("wait for {stage}: {error}")).into());
                }
            }
        }
    })
}

/// Test-facing validator: canvas-size expectations (no license cap).
#[cfg(test)]
fn validate_export_output(
    ffprobe_path: &Path,
    path: &Path,
    plan: &RenderPlan,
    settings: &ExportSettings,
    expect_audio: bool,
) -> Result<()> {
    validate_export_output_with_dims(ffprobe_path, path, plan, settings, expect_audio, None)
}

/// `validate_export_output` honoring the license output cap: `output_dims`
/// is the resolved raster the final filter node emits (canvas size when the
/// cap leaves it unchanged, `None` = canvas size).
fn validate_export_output_with_dims(
    ffprobe_path: &Path,
    path: &Path,
    plan: &RenderPlan,
    settings: &ExportSettings,
    expect_audio: bool,
    output_dims: Option<(u32, u32)>,
) -> Result<()> {
    let metadata =
        crate::media::probe::probe_media(&ffprobe_path.to_string_lossy(), path, &plan.project_id)
            .map_err(|_| InternalError::Media("probe rendered export failed".into()))?;
    let duration_delta = metadata.duration_ms.abs_diff(plan.duration_ms);
    if metadata.duration_ms > 0 && duration_delta > 250 {
        return Err(InternalError::Media(format!(
            "export duration failed validation (expected {} ms, rendered {} ms)",
            plan.duration_ms, metadata.duration_ms
        ))
        .into());
    }
    let video = metadata
        .streams
        .iter()
        .find(|stream| stream.kind == "video")
        .ok_or_else(|| InternalError::Media("export has no video stream".into()))?;
    let canvas = plan
        .canvas
        .as_ref()
        .ok_or_else(|| InternalError::Media("render canvas is required".into()))?;
    let is_gif = settings.container == "gif" || settings.preset.starts_with("gif-");
    let is_webp = settings.container == "webp" || settings.preset.starts_with("webp-");
    // `output_dims` reflects the license cap applied at the final filter
    // node; absent a cap it equals the canvas size.
    let (expected_w, expected_h) = output_dims.unwrap_or((canvas.width, canvas.height));
    if is_gif {
        let max_width = match settings.preset.as_str() {
            "gif-fast" => Some(640),
            "gif-high-quality" => None,
            _ => Some(960),
        };
        let expected_w = max_width
            .map(|m| (expected_w.min(m) / 2) * 2)
            .unwrap_or(expected_w);
        if video.width != Some(expected_w as i32)
            || video.height.is_none()
            || video.height.unwrap_or(0) <= 0
        {
            return Err(InternalError::Media("export dimensions failed validation".into()).into());
        }
    } else if is_webp {
        let max_width = match settings.preset.as_str() {
            "webp-fast" => Some(800),
            "webp-high-quality" | "webp-lossless" => None,
            _ => Some(1280),
        };
        let expected_w = max_width
            .map(|m| (expected_w.min(m) / 2) * 2)
            .unwrap_or(expected_w);
        if video.width != Some(expected_w as i32)
            || video.height.is_none()
            || video.height.unwrap_or(0) <= 0
        {
            return Err(InternalError::Media("export dimensions failed validation".into()).into());
        }
    } else if video.width != Some(expected_w as i32) || video.height != Some(expected_h as i32) {
        return Err(InternalError::Media("export dimensions failed validation".into()).into());
    }
    let expected_video_codec = if settings.container == "gif" || settings.codec == "gif" {
        "gif"
    } else if settings.container == "webp" || settings.codec == "webp" {
        "webp"
    } else if settings.codec == "prores" {
        "prores"
    } else if settings.codec == "hevc" {
        "hevc"
    } else {
        "h264"
    };
    if is_webp {
        if video.codec != "webp" && video.codec != "webp_anim" {
            return Err(InternalError::Media("export video codec failed validation".into()).into());
        }
    } else if video.codec != expected_video_codec {
        return Err(InternalError::Media("export video codec failed validation".into()).into());
    }
    if settings.container == "gif" || settings.container == "webp" {
        if metadata.has_audio {
            return Err(InternalError::Media(format!(
                "{} export must not contain audio",
                settings.container
            ))
            .into());
        }
        return Ok(());
    }
    if expect_audio != metadata.has_audio {
        return Err(InternalError::Media("export audio stream failed validation".into()).into());
    }
    let expected_audio_codec = if settings.codec == "prores" {
        "pcm_s16le"
    } else {
        "aac"
    };
    for stream in metadata
        .streams
        .iter()
        .filter(|stream| stream.kind == "audio")
    {
        if stream.codec != expected_audio_codec {
            return Err(InternalError::Media("export audio codec failed validation".into()).into());
        }
        if let Some(duration_ms) = stream.duration_ms {
            if duration_ms.abs_diff(plan.duration_ms) > 250 {
                return Err(
                    InternalError::Media("audio and video duration are misaligned".into()).into(),
                );
            }
        }
    }
    Ok(())
}

fn temporary_export_paths(output_path: &Path) -> Vec<PathBuf> {
    let partial = partial_output_path(output_path);
    vec![
        partial.clone(),
        cursor_partial_output_path(output_path),
        partial.with_extension("srt"),
        partial.with_extension("chapters.txt"),
        cursor_partial_output_path(&partial),
    ]
}

fn managed_export_paths(output_path: &Path, plan: &RenderPlan) -> Vec<PathBuf> {
    let mut paths = temporary_export_paths(output_path);
    paths.push(output_path.to_path_buf());
    if plan.caption_mode == "sidecar" {
        paths.push(output_path.with_extension("srt"));
    }
    if matches!(plan.chapter_mode.as_str(), "sidecar" | "both") && !plan.chapters.is_empty() {
        paths.push(output_path.with_extension("chapters.txt"));
    }
    paths
}

fn paths_refer_to_same_file(left: &Path, right: &Path) -> bool {
    let left = crate::path_policy::canonicalize_path(left)
        .unwrap_or_else(|_| crate::path_policy::normalize_path(left));
    let right = crate::path_policy::canonicalize_path(right)
        .unwrap_or_else(|_| crate::path_policy::normalize_path(right));
    #[cfg(windows)]
    {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

pub(crate) fn cleanup_export_files(output_path: &Path) {
    for path in temporary_export_paths(output_path) {
        let _ = std::fs::remove_file(path);
    }
}

fn update_progress(
    db: &Arc<Mutex<rusqlite::Connection>>,
    app: &tauri::AppHandle,
    job_id: &str,
    progress: f64,
    stage: &str,
    message: Option<&str>,
) -> Result<()> {
    let conn = db
        .lock()
        .map_err(|_| InternalError::Storage("database mutex poisoned".into()))?;
    crate::database::media::update_job_progress(&conn, job_id, progress, stage, message)?;
    let job = crate::database::media::get_job(&conn, job_id)?;
    drop(conn);
    emit_job_update(app, &job)
}

fn validate_canvas(canvas: &cursor::RenderCanvas) -> Result<()> {
    if canvas.width == 0
        || canvas.height == 0
        || canvas.fps == 0
        || canvas.width > 7_680
        || canvas.height > 4_320
        || canvas.fps > 240
    {
        return Err(InternalError::Media("render canvas dimensions are unsupported".into()).into());
    }
    if canvas.padding.saturating_mul(2) >= canvas.width.min(canvas.height) {
        return Err(
            InternalError::Media("render canvas padding leaves no content area".into()).into(),
        );
    }
    if canvas.border_radius > canvas.width.min(canvas.height) / 2 {
        return Err(InternalError::Media("render canvas border radius is too large".into()).into());
    }
    if canvas
        .background_blur
        .is_some_and(|b| !b.is_finite() || !(0.0..=200.0).contains(&b))
    {
        return Err(InternalError::Media("render canvas background blur is invalid".into()).into());
    }
    if canvas
        .background_dim
        .is_some_and(|d| !d.is_finite() || !(0.0..=1.0).contains(&d))
    {
        return Err(InternalError::Media("render canvas background dim is invalid".into()).into());
    }
    if let Some(ratio) = &canvas.aspect_ratio {
        if !matches!(ratio.as_str(), "16:9" | "9:16" | "1:1" | "5:4" | "4:5") {
            return Err(InternalError::Media(format!("unsupported aspect ratio: {ratio}")).into());
        }
    }
    if canvas
        .video_position_y
        .is_some_and(|y| !y.is_finite() || !(0.0..=1.0).contains(&y))
    {
        return Err(
            InternalError::Media("render canvas video position Y is invalid".into()).into(),
        );
    }
    if let Some(framing) = &canvas.screen_framing {
        if !matches!(framing.mode.as_str(), "auto" | "on" | "off") {
            return Err(InternalError::Media(format!(
                "unsupported screen framing mode: {}",
                framing.mode
            ))
            .into());
        }
        if !framing.intensity.is_finite() || !(1.0..=2.0).contains(&framing.intensity) {
            return Err(InternalError::Media("screen framing intensity is invalid".into()).into());
        }
    }
    Ok(())
}

fn safe_filter_color(value: &str) -> String {
    let trimmed = value.trim();
    // App-palette names resolve to the Tailwind accents the editor shows for
    // them — these deliberately shadow the CSS named colors below.
    match trimmed.to_ascii_lowercase().as_str() {
        "red" => return "#ef4444".into(),
        "blue" => return "#3b82f6".into(),
        "green" => return "#10b981".into(),
        "yellow" => return "#f59e0b".into(),
        "gray" | "grey" => return "#6b7280".into(),
        _ => {}
    }
    if let Some(color) = overlay_engine::parse_css_color(trimmed) {
        return color.to_hex_string();
    }
    // If the value contains a hex color (e.g. from linear-gradient(#1e1b4b, ...)), extract the first 6-digit hex
    if let Some(pos) = trimmed.find('#') {
        let candidate = &trimmed[pos..];
        if candidate.len() >= 7 && candidate[1..7].chars().all(|c| c.is_ascii_hexdigit()) {
            return candidate[..7].to_string();
        }
    }
    "#000000".into()
}
fn parse_color_hex(color: &str, default_alpha: f32) -> Color {
    let default_alpha = default_alpha.clamp(0.0, 1.0);
    // Bare `rrggbb`/`rrggbbaa` without the leading `#` — engine defaults like
    // loupe ring colors occasionally arrive that way.
    let parsed = overlay_engine::parse_css_color(color)
        .or_else(|| overlay_engine::parse_css_color(&format!("#{}", color.trim())));
    match parsed {
        Some(parsed) => {
            let alpha = (parsed.a * default_alpha).clamp(0.0, 1.0);
            Color::from_rgba(parsed.r, parsed.g, parsed.b, alpha).unwrap_or(Color::TRANSPARENT)
        }
        None => Color::from_rgba8(0, 0, 0, (default_alpha * 255.0).round() as u8),
    }
}

fn build_rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<SkiaPath> {
    let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);
    let mut pb = PathBuilder::new();
    if r <= 0.0 {
        pb.push_rect(Rect::from_xywh(x, y, w, h)?);
    } else {
        pb.move_to(x + r, y);
        pb.line_to(x + w - r, y);
        pb.quad_to(x + w, y, x + w, y + r);
        pb.line_to(x + w, y + h - r);
        pb.quad_to(x + w, y + h, x + w - r, y + h);
        pb.line_to(x + r, y + h);
        pb.quad_to(x, y + h, x, y + h - r);
        pb.line_to(x, y + r);
        pb.quad_to(x, y, x + r, y);
        pb.close();
    }
    pb.finish()
}

fn fast_blur_pixmap(pixmap: &mut Pixmap, radius: f32) {
    let r = radius.round().max(1.0) as usize;
    let w = pixmap.width() as usize;
    let h = pixmap.height() as usize;
    if w == 0 || h == 0 || r == 0 {
        return;
    }
    let data = pixmap.data_mut();
    for _ in 0..3 {
        let temp = data.to_vec();
        for y in 0..h {
            let row_offset = y * w * 4;
            for x in 0..w {
                let start_x = x.saturating_sub(r);
                let end_x = (x + r).min(w - 1);
                let count = (end_x - start_x + 1) as u32;
                let mut sum_r = 0u32;
                let mut sum_g = 0u32;
                let mut sum_b = 0u32;
                let mut sum_a = 0u32;
                for kx in start_x..=end_x {
                    let idx = row_offset + kx * 4;
                    sum_r += temp[idx] as u32;
                    sum_g += temp[idx + 1] as u32;
                    sum_b += temp[idx + 2] as u32;
                    sum_a += temp[idx + 3] as u32;
                }
                let out_idx = row_offset + x * 4;
                data[out_idx] = (sum_r / count) as u8;
                data[out_idx + 1] = (sum_g / count) as u8;
                data[out_idx + 2] = (sum_b / count) as u8;
                data[out_idx + 3] = (sum_a / count) as u8;
            }
        }
        let temp_v = data.to_vec();
        for x in 0..w {
            for y in 0..h {
                let start_y = y.saturating_sub(r);
                let end_y = (y + r).min(h - 1);
                let count = (end_y - start_y + 1) as u32;
                let mut sum_r = 0u32;
                let mut sum_g = 0u32;
                let mut sum_b = 0u32;
                let mut sum_a = 0u32;
                for ky in start_y..=end_y {
                    let idx = (ky * w + x) * 4;
                    sum_r += temp_v[idx] as u32;
                    sum_g += temp_v[idx + 1] as u32;
                    sum_b += temp_v[idx + 2] as u32;
                    sum_a += temp_v[idx + 3] as u32;
                }
                let out_idx = (y * w + x) * 4;
                data[out_idx] = (sum_r / count) as u8;
                data[out_idx + 1] = (sum_g / count) as u8;
                data[out_idx + 2] = (sum_b / count) as u8;
                data[out_idx + 3] = (sum_a / count) as u8;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_shadow_onto_pixmap(
    pixmap: &mut Pixmap,
    screen_x: f64,
    screen_y: f64,
    screen_w: f64,
    screen_h: f64,
    border_radius: u32,
    shadow_color: Option<&str>,
    shadow_blur: Option<f64>,
    shadow_offset_x: Option<f64>,
    shadow_offset_y: Option<f64>,
) {
    let canvas_w = pixmap.width();
    let canvas_h = pixmap.height();
    let blur = shadow_blur.unwrap_or(16.0).clamp(1.0, 64.0);
    let off_x = shadow_offset_x.unwrap_or(0.0);
    let off_y = shadow_offset_y.unwrap_or(blur / 2.0);
    let x = (screen_x + off_x) as f32;
    let y = (screen_y + off_y) as f32;
    let w = screen_w as f32;
    let h = screen_h as f32;
    let r = (border_radius as f32).min(w / 2.0).min(h / 2.0);

    let hex_color = shadow_color.unwrap_or("#000000");
    let color = parse_color_hex(hex_color, 0.4);

    let Some(path) = build_rounded_rect_path(x, y, w, h, r) else {
        return;
    };
    let Some(mut shadow_pixmap) = Pixmap::new(canvas_w, canvas_h) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    shadow_pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    fast_blur_pixmap(&mut shadow_pixmap, (blur / 2.0).clamp(1.0, 32.0) as f32);

    pixmap.draw_pixmap(
        0,
        0,
        shadow_pixmap.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
}

#[allow(clippy::too_many_arguments, dead_code)]
pub(crate) fn generate_shadow_plate_png(
    canvas_w: u32,
    canvas_h: u32,
    screen_x: f64,
    screen_y: f64,
    screen_w: f64,
    screen_h: f64,
    border_radius: u32,
    shadow_color: Option<&str>,
    shadow_blur: Option<f64>,
    shadow_offset_x: Option<f64>,
    shadow_offset_y: Option<f64>,
) -> Option<PathBuf> {
    let mut pixmap = Pixmap::new(canvas_w, canvas_h)?;
    render_shadow_onto_pixmap(
        &mut pixmap,
        screen_x,
        screen_y,
        screen_w,
        screen_h,
        border_radius,
        shadow_color,
        shadow_blur,
        shadow_offset_x,
        shadow_offset_y,
    );
    let temp_path = std::env::temp_dir().join(format!(
        "recordforge_bg_shadow_{}.png",
        uuid::Uuid::new_v4()
    ));
    pixmap.save_png(&temp_path).ok()?;
    Some(temp_path)
}

/// Border treatment selected by `borderStyle` (spec-010). Unknown values fall
/// back to `solid`, so a project written by a newer build still renders a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BorderStyle {
    Solid,
    Gradient,
    Double,
    Glass,
}

impl BorderStyle {
    pub(crate) fn from_name(name: Option<&str>) -> Self {
        match name.unwrap_or("solid") {
            "gradient" => Self::Gradient,
            "double" => Self::Double,
            "glass" => Self::Glass,
            _ => Self::Solid,
        }
    }

    /// Stable id shared with `composite.wgsl` (`FrameParams.border.y`).
    pub(crate) fn id(self) -> f32 {
        match self {
            Self::Solid => 0.0,
            Self::Gradient => 1.0,
            Self::Double => 2.0,
            Self::Glass => 3.0,
        }
    }
}

/// Stable description of everything that changes a painted border's pixels,
/// used inside plate cache keys.
pub(crate) fn border_paint_key(
    shape: &str,
    style: Option<&str>,
    color: Option<&str>,
    opacity: Option<f64>,
    gradient: Option<&cursor::RenderBorderGradient>,
) -> String {
    let ramp = gradient
        .map(|gradient| format!("{}>{}@{}", gradient.from, gradient.to, gradient.angle))
        .unwrap_or_default();
    format!(
        "{shape}:{}:{color:?}:{opacity:?}:{ramp}",
        BorderStyle::from_name(style).id()
    )
}

/// Append a rounded-rect subpath to an existing builder so a ring can be one
/// path with an even-odd hole.
fn append_rounded_rect(pb: &mut PathBuilder, x: f32, y: f32, w: f32, h: f32, radius: f32) {
    let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);
    if r <= 0.0 {
        if let Some(rect) = Rect::from_xywh(x, y, w, h) {
            pb.push_rect(rect);
        }
        return;
    }
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
}

fn append_ellipse(pb: &mut PathBuilder, cx: f32, cy: f32, rx: f32, ry: f32) {
    let k = 0.552_284_8;
    let kx = rx * k;
    let ky = ry * k;
    pb.move_to(cx, cy - ry);
    pb.cubic_to(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy);
    pb.cubic_to(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry);
    pb.cubic_to(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy);
    pb.cubic_to(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry);
    pb.close();
}

/// One ring band path: the shape inset by `lo` px with a hole inset by `hi` px.
#[allow(clippy::too_many_arguments)]
fn border_band_path(
    shape: &str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    lo: f32,
    hi: f32,
) -> Option<SkiaPath> {
    let mut pb = PathBuilder::new();
    if shape == "circle" {
        let cx = x + w / 2.0;
        let cy = y + h / 2.0;
        let rx = w / 2.0 - lo;
        let ry = h / 2.0 - lo;
        if rx <= 0.05 || ry <= 0.05 {
            return None;
        }
        append_ellipse(&mut pb, cx, cy, rx, ry);
        let inner = (hi - lo).max(0.0);
        if rx - inner > 0.05 && ry - inner > 0.05 {
            append_ellipse(&mut pb, cx, cy, rx - inner, ry - inner);
        }
    } else {
        let outer_w = w - lo * 2.0;
        let outer_h = h - lo * 2.0;
        if outer_w <= 0.1 || outer_h <= 0.1 {
            return None;
        }
        append_rounded_rect(&mut pb, x + lo, y + lo, outer_w, outer_h, radius - lo);
        let inner = (hi - lo).max(0.0);
        let inner_w = outer_w - inner * 2.0;
        let inner_h = outer_h - inner * 2.0;
        if inner_w > 0.1 && inner_h > 0.1 {
            append_rounded_rect(&mut pb, x + hi, y + hi, inner_w, inner_h, radius - hi);
        }
    }
    pb.finish()
}

#[allow(clippy::too_many_arguments)]
fn fill_border_band(
    pixmap: &mut Pixmap,
    shape: &str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    lo: f32,
    hi: f32,
    paint: &Paint,
) {
    let Some(path) = border_band_path(shape, x, y, w, h, radius, lo, hi) else {
        return;
    };
    pixmap.fill_path(&path, paint, FillRule::EvenOdd, Transform::identity(), None);
}

fn solid_border_paint(color: &str, opacity: f32) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color(parse_color_hex(&safe_filter_color(color), opacity));
    paint.anti_alias = true;
    paint
}

/// Linear ramp across the frame for `borderStyle: "gradient"`. The angle is
/// degrees clockwise from the top of the frame, matching the editor preview's
/// SVG `<linearGradient>`.
fn gradient_border_paint(
    gradient: &cursor::RenderBorderGradient,
    opacity: f32,
    w: f32,
    h: f32,
) -> Option<Paint<'static>> {
    let angle = gradient.angle.to_radians();
    let dir = (angle.sin(), -angle.cos());
    let dx = dir.0 as f32;
    let dy = dir.1 as f32;
    let half_len = 0.5 * (dx.abs() * w + dy.abs() * h);
    let center = (w / 2.0, h / 2.0);
    let start = Point::from_xy(center.0 - dx * half_len, center.1 - dy * half_len);
    let end = Point::from_xy(center.0 + dx * half_len, center.1 + dy * half_len);
    let stops = vec![
        GradientStop::new(
            0.0,
            parse_color_hex(&safe_filter_color(&gradient.from), opacity),
        ),
        GradientStop::new(
            1.0,
            parse_color_hex(&safe_filter_color(&gradient.to), opacity),
        ),
    ];
    let shader = LinearGradient::new(start, end, stops, SpreadMode::Pad, Transform::identity())?;
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Default::default()
    };
    Some(paint)
}

/// Paint one border treatment into `pixmap`. The visible rim is `width` px
/// thick, measured inward from the shape edge, so the canvas frame and the
/// camera bubble read the same way.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_border(
    pixmap: &mut Pixmap,
    shape: &str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    width: f64,
    style: Option<&str>,
    color: Option<&str>,
    opacity: Option<f64>,
    gradient: Option<&cursor::RenderBorderGradient>,
) {
    if width <= 0.0 || w <= 1.0 || h <= 1.0 {
        return;
    }
    let bw = (width.max(0.5) as f32).min(w / 2.0).min(h / 2.0);
    let alpha = opacity.unwrap_or(1.0).clamp(0.0, 1.0) as f32;
    let color = color.unwrap_or("#ffffff");
    match BorderStyle::from_name(style) {
        BorderStyle::Solid => {
            let paint = solid_border_paint(color, alpha);
            fill_border_band(pixmap, shape, x, y, w, h, radius, 0.0, bw, &paint);
        }
        BorderStyle::Gradient => {
            let paint = gradient
                .and_then(|gradient| gradient_border_paint(gradient, alpha, w, h))
                .unwrap_or_else(|| solid_border_paint(color, alpha));
            fill_border_band(pixmap, shape, x, y, w, h, radius, 0.0, bw, &paint);
        }
        BorderStyle::Double => {
            let paint = solid_border_paint(color, alpha);
            fill_border_band(pixmap, shape, x, y, w, h, radius, 0.0, bw * 0.55, &paint);
            fill_border_band(pixmap, shape, x, y, w, h, radius, bw * 0.72, bw, &paint);
        }
        BorderStyle::Glass => {
            let rim = solid_border_paint(color, alpha * 0.35);
            fill_border_band(pixmap, shape, x, y, w, h, radius, 0.0, bw, &rim);
            let mut highlight = Paint::default();
            highlight.set_color(Color::from_rgba8(
                255,
                255,
                255,
                (alpha * 0.55 * 255.0).round().clamp(0.0, 255.0) as u8,
            ));
            highlight.anti_alias = true;
            fill_border_band(pixmap, shape, x, y, w, h, radius, bw * 0.72, bw, &highlight);
        }
    }
}

/// Camera bubble border plate: one RGBA image the size of the overlay, painted
/// inside the bubble so the stroke never spills into the canvas.
#[allow(clippy::too_many_arguments)]
pub(crate) fn generate_camera_border_png(
    width: u32,
    height: u32,
    shape: &str,
    radius: Option<f64>,
    border_width: f64,
    border_color: Option<&str>,
    border_opacity: Option<f64>,
    border_style: Option<&str>,
    border_gradient: Option<&cursor::RenderBorderGradient>,
) -> std::result::Result<Vec<u8>, String> {
    let mut pixmap = Pixmap::new(width.max(1), height.max(1))
        .ok_or_else(|| "failed to allocate camera border pixmap".to_string())?;

    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    let radius = if shape == "rounded" {
        camera_corner_radius(radius, w as f64, h as f64)
    } else {
        0.0
    };
    paint_border(
        &mut pixmap,
        shape,
        0.0,
        0.0,
        w,
        h,
        radius,
        border_width,
        border_style,
        border_color,
        border_opacity,
        border_gradient,
    );

    pixmap
        .encode_png()
        .map_err(|e| format!("encode camera border png: {e}"))
}

/// Canvas frame border plate: one RGBA image the size of the screen rect,
/// painted inside the frame's rounded corners. Static per window, so the
/// compatibility renderer pays nothing per frame.
#[allow(clippy::too_many_arguments)]
pub(crate) fn generate_screen_border_png(
    width: u32,
    height: u32,
    radius: f64,
    border_width: f64,
    border_color: Option<&str>,
    border_opacity: Option<f64>,
    border_style: Option<&str>,
    border_gradient: Option<&cursor::RenderBorderGradient>,
) -> std::result::Result<Vec<u8>, String> {
    let mut pixmap = Pixmap::new(width.max(1), height.max(1))
        .ok_or_else(|| "failed to allocate screen border pixmap".to_string())?;
    paint_border(
        &mut pixmap,
        "rounded",
        0.0,
        0.0,
        width.max(1) as f32,
        height.max(1) as f32,
        radius.max(0.0) as f32,
        border_width,
        border_style,
        border_color,
        border_opacity,
        border_gradient,
    );
    pixmap
        .encode_png()
        .map_err(|e| format!("encode screen border png: {e}"))
}

/// Overlay the canvas border plate (one static RGBA ring, generated at the
/// screen rect) on the composed screen stream and return the new stream label.
fn push_screen_border_stage(
    filters: &mut Vec<String>,
    border_idx: usize,
    current_label: &str,
    screen_x: f64,
    screen_y: f64,
    plate_w: u32,
    plate_h: u32,
) -> String {
    filters.push(format!(
        "[{border_idx}:v]format=rgba,scale={plate_w}:{plate_h},setsar=1,loop=loop=-1:size=1:start=0[screen_border_loop];\
         [{current_label}][screen_border_loop]overlay=x={}:y={}:eof_action=repeat:format=auto[with_screen_border]",
        screen_x.round() as i64,
        screen_y.round() as i64,
    ));
    "with_screen_border".to_string()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn generate_camera_shadow_plate_png(
    canvas_w: u32,
    canvas_h: u32,
    overlay_x: f64,
    overlay_y: f64,
    overlay_w: f64,
    overlay_h: f64,
    shape: &str,
    radius: Option<f64>,
    shadow_color: Option<&str>,
    shadow_blur: Option<f64>,
    shadow_offset_x: Option<f64>,
    shadow_offset_y: Option<f64>,
) -> Option<(PathBuf, u32, u32)> {
    let mut pixmap = Pixmap::new(canvas_w, canvas_h)?;
    let off_x = shadow_offset_x.unwrap_or(0.0);
    let off_y = shadow_offset_y.unwrap_or(4.0);
    let x = (overlay_x + off_x) as f32;
    let y = (overlay_y + off_y) as f32;
    let w = overlay_w as f32;
    let h = overlay_h as f32;

    let hex_color = safe_filter_color(shadow_color.unwrap_or("#000000"));
    let color = parse_color_hex(&hex_color, 0.4);

    let path = camera_shadow_path(shape, x, y, w, h, radius)?;

    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    let blur_radius = camera_shadow_blur_radius(shadow_blur);
    fast_blur_pixmap(&mut pixmap, blur_radius);

    // The shadow's non-transparent pixels live inside the shape bounds plus
    // the blur support. Ship only that crop and composite it at its origin:
    // the camera bubble used to blend a full-canvas RGBA plate every frame
    // while it was visible.
    let (crop_x, crop_y, crop_w, crop_h) = camera_shadow_bounds(
        canvas_w,
        canvas_h,
        overlay_x + off_x,
        overlay_y + off_y,
        overlay_w,
        overlay_h,
        blur_radius,
    );
    let cropped = crop_pixmap(&pixmap, crop_x, crop_y, crop_w, crop_h)?;

    let temp_path = std::env::temp_dir().join(format!(
        "recordforge_cam_shadow_{}.png",
        uuid::Uuid::new_v4()
    ));
    cropped.save_png(&temp_path).ok()?;
    Some((temp_path, crop_x, crop_y))
}

/// Blur radius used by `fast_blur_pixmap` for a camera shadow, shared by the
/// plate renderer and its crop-bounds calculation.
fn camera_shadow_blur_radius(shadow_blur: Option<f64>) -> f32 {
    (shadow_blur.unwrap_or(16.0).clamp(1.0, 64.0) / 2.0).clamp(1.0, 32.0) as f32
}

/// Integer, even-aligned canvas rect covering a camera shadow plate: the
/// shape's bounds plus the three box-blur passes' support (`3 * radius`) and a
/// one-pixel safety margin for path anti-aliasing. Even edges keep the RGBA
/// overlay on the YUV chroma grid.
fn camera_shadow_bounds(
    canvas_w: u32,
    canvas_h: u32,
    overlay_x: f64,
    overlay_y: f64,
    overlay_w: f64,
    overlay_h: f64,
    blur_radius: f32,
) -> (u32, u32, u32, u32) {
    let canvas_w = canvas_w.max(1) as i64;
    let canvas_h = canvas_h.max(1) as i64;
    let support = 3 * blur_radius.round().max(1.0) as i64 + 1;
    let x0 = ((overlay_x.floor() as i64 - support).clamp(0, canvas_w - 1)) & !1;
    let y0 = ((overlay_y.floor() as i64 - support).clamp(0, canvas_h - 1)) & !1;
    let x1 = ((overlay_x + overlay_w).ceil() as i64 + support).clamp(x0 + 1, canvas_w);
    let y1 = ((overlay_y + overlay_h).ceil() as i64 + support).clamp(y0 + 1, canvas_h);
    // Even edges keep the RGBA overlay on the YUV chroma grid.
    let x1 = ((x1 + 1) & !1).clamp(x0 + 1, canvas_w);
    let y1 = ((y1 + 1) & !1).clamp(y0 + 1, canvas_h);
    (x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32)
}

fn camera_shadow_path(
    shape: &str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: Option<f64>,
) -> Option<tiny_skia::Path> {
    match shape {
        "circle" => {
            let rx = (w / 2.0).min(h / 2.0);
            let ry = rx;
            let cx = x + w / 2.0;
            let cy = y + h / 2.0;
            let k = 0.552_284_8;
            let kx = rx * k;
            let ky = ry * k;
            let mut pb = PathBuilder::new();
            pb.move_to(cx, cy - ry);
            pb.cubic_to(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy);
            pb.cubic_to(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry);
            pb.cubic_to(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy);
            pb.cubic_to(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry);
            pb.close();
            pb.finish()
        }
        "rounded" => {
            let r = camera_corner_radius(radius, w as f64, h as f64);
            build_rounded_rect_path(x, y, w, h, r)
        }
        _ => {
            let mut pb = PathBuilder::new();
            pb.move_to(x, y);
            pb.line_to(x + w, y);
            pb.line_to(x + w, y + h);
            pb.line_to(x, y + h);
            pb.close();
            pb.finish()
        }
    }
}

/// Copy an RGBA sub-rect out of a pixmap. Inputs are expected to be inside the
/// source bounds (the caller clamps them).
fn crop_pixmap(pixmap: &Pixmap, x: u32, y: u32, w: u32, h: u32) -> Option<Pixmap> {
    let mut out = Pixmap::new(w.max(1), h.max(1))?;
    let src_w = pixmap.width() as usize;
    let src = pixmap.data();
    let dst_w = out.width() as usize;
    let dst = out.data_mut();
    for row in 0..h as usize {
        let src_start = ((y as usize + row) * src_w + x as usize) * 4;
        let src_row = &src[src_start..src_start + dst_w * 4];
        let dst_start = row * dst_w * 4;
        dst[dst_start..dst_start + dst_w * 4].copy_from_slice(src_row);
    }
    Some(out)
}

/// Corner patches are an opt-in fast path for rounded canvases.
/// `RECORDFORGE_EXPORT_CORNER_PATCHES=1` enables it; the alphamerge mask stays
/// the default because the patch blend shifts the anti-aliased corner pixels by
/// ~1 code level, which the export parity gate (50 dB mean) rejects.
fn corner_patches_enabled() -> bool {
    std::env::var("RECORDFORGE_EXPORT_CORNER_PATCHES")
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Even, at-least-2px corner patch size for the canvas rounded corners. Even so
/// the four overlay positions stay on the YUV chroma grid.
fn canvas_corner_patch_size(
    canvas: &cursor::RenderCanvas,
    screen: (f64, f64, f64, f64),
) -> Option<u32> {
    let (_, _, screen_w, screen_h) = screen;
    let radius = (canvas.border_radius as f32)
        .min(screen_w as f32 / 2.0)
        .min(screen_h as f32 / 2.0);
    if radius <= 0.0 {
        return None;
    }
    let max = (screen_w.round().max(2.0) as u32)
        .min(screen_h.round().max(2.0) as u32)
        .max(2);
    let size = ((radius.ceil() as u32 + 2) / 2 * 2).clamp(2, max);
    Some(size)
}

/// Build a single PNG strip with the four rounded-corner patches for the fitted
/// screen rect: background pixels with alpha `1 - mask coverage`.
///
/// Overlaying an opaque screen and then painting these patches over its corners
/// produces `screen*a + bg*(1-a)` at every pixel — the same result as the
/// full-frame `format=rgba` + `alphamerge` screen stream, without two
/// full-frame swscale conversions per frame.
fn generate_canvas_corner_patches_png(
    canvas: &cursor::RenderCanvas,
    screen: (f64, f64, f64, f64),
    bg_plate: Option<&Path>,
) -> Option<Vec<u8>> {
    let (screen_x, screen_y, screen_w, screen_h) = screen;
    let corner = canvas_corner_patch_size(canvas, screen)?;
    let mask_w = screen_w.round().max(1.0) as u32;
    let mask_h = screen_h.round().max(1.0) as u32;
    let radius = (canvas.border_radius as f32)
        .min(screen_w as f32 / 2.0)
        .min(screen_h as f32 / 2.0);
    let mask = cursor::render_rounded_rect_mask_pixmap(mask_w, mask_h, radius)?;

    // The background under the corners comes from the already-composited plate
    // so gradient/image/blur/dim/shadow content is reproduced exactly.
    let background = bg_plate
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| Pixmap::decode_png(&bytes).ok());
    let fallback_color = parse_color_hex(&safe_filter_color(&canvas.background), 1.0).to_color_u8();

    let corner_usize = corner as usize;
    let strip_w = corner_usize * 4;
    let mut strip = Pixmap::new(strip_w as u32, corner)?;
    strip.fill(Color::TRANSPARENT);
    let mask_data = mask.data();
    let mask_stride = mask_w as usize;
    let bg_origin_x = screen_x.round() as i64;
    let bg_origin_y = screen_y.round() as i64;

    // TL, TR, BL, BR order matches the filter graph's crop offsets.
    let origins = [
        (0, 0),
        (mask_w.saturating_sub(corner), 0),
        (0, mask_h.saturating_sub(corner)),
        (mask_w.saturating_sub(corner), mask_h.saturating_sub(corner)),
    ];
    let strip_data = strip.data_mut();
    for (index, (src_x, src_y)) in origins.into_iter().enumerate() {
        for py in 0..corner {
            for px in 0..corner {
                let mask_idx = ((src_y + py) as usize * mask_stride + (src_x + px) as usize) * 4;
                let coverage = mask_data[mask_idx] as u16;
                let alpha = 255 - coverage;
                if alpha == 0 {
                    continue;
                }
                let (r, g, b) = if let Some(bg) = background.as_ref() {
                    let bg_x = bg_origin_x + (src_x + px) as i64;
                    let bg_y = bg_origin_y + (src_y + py) as i64;
                    if bg_x >= 0
                        && bg_y >= 0
                        && bg_x < bg.width() as i64
                        && bg_y < bg.height() as i64
                    {
                        let idx = ((bg_y as usize) * bg.width() as usize + bg_x as usize) * 4;
                        let data = bg.data();
                        (data[idx], data[idx + 1], data[idx + 2])
                    } else {
                        (
                            fallback_color.red(),
                            fallback_color.green(),
                            fallback_color.blue(),
                        )
                    }
                } else {
                    (
                        fallback_color.red(),
                        fallback_color.green(),
                        fallback_color.blue(),
                    )
                };
                // Pixmap data is premultiplied RGBA.
                let a = alpha as u32;
                let dst_idx = (py as usize * strip_w + index * corner_usize + px as usize) * 4;
                strip_data[dst_idx] = ((r as u32 * a) / 255) as u8;
                strip_data[dst_idx + 1] = ((g as u32 * a) / 255) as u8;
                strip_data[dst_idx + 2] = ((b as u32 * a) / 255) as u8;
                strip_data[dst_idx + 3] = alpha as u8;
            }
        }
    }
    strip.encode_png().ok()
}

fn parse_css_gradient_to_svg(gradient_str: &str, width: u32, height: u32) -> Option<String> {
    let trimmed = gradient_str.trim();
    if !trimmed.contains("-gradient(") {
        return None;
    }

    // Split top-level comma-separated gradient functions and base color
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut paren_depth: i32 = 0;
    for c in trimmed.chars() {
        match c {
            '(' => {
                paren_depth += 1;
                current.push(c);
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                current.push(c);
            }
            ',' if paren_depth == 0 => {
                parts.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(c),
        }
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }

    if parts.is_empty() {
        return None;
    }

    let mut defs_xml = String::new();
    let mut layers_xml = String::new();
    let mut base_fill: Option<String> = None;

    for (idx, part) in parts.iter().enumerate() {
        let p = part.trim();
        if p.starts_with("linear-gradient(") && p.ends_with(')') {
            let inner = &p[16..p.len() - 1].trim();
            if let Some((grad_def, rect_layer)) =
                parse_linear_gradient_layer(inner, &format!("grad_{idx}"))
            {
                defs_xml.push_str(&grad_def);
                layers_xml.push_str(&rect_layer);
            }
        } else if p.starts_with("radial-gradient(") && p.ends_with(')') {
            let inner = &p[16..p.len() - 1].trim();
            if let Some((grad_def, rect_layer)) =
                parse_radial_gradient_layer(inner, &format!("grad_{idx}"))
            {
                defs_xml.push_str(&grad_def);
                layers_xml.push_str(&rect_layer);
            }
        } else if p.starts_with('#') || p.starts_with("rgb(") || p.starts_with("rgba(") {
            base_fill = Some(p.to_string());
        }
    }

    if defs_xml.is_empty() && base_fill.is_none() {
        return None;
    }

    let base_rect = if let Some(fill) = base_fill {
        format!(r##"<rect width="100%" height="100%" fill="{fill}" />"##)
    } else {
        String::new()
    };

    Some(format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}">
  <defs>
    {defs_xml}
  </defs>
  {base_rect}
  {layers_xml}
</svg>"##
    ))
}

fn parse_linear_gradient_layer(inner: &str, grad_id: &str) -> Option<(String, String)> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut paren_depth: i32 = 0;
    for c in inner.chars() {
        match c {
            '(' => {
                paren_depth += 1;
                current.push(c);
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                current.push(c);
            }
            ',' if paren_depth == 0 => {
                parts.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(c),
        }
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }

    if parts.is_empty() {
        return None;
    }

    let first = parts[0].trim().to_lowercase();
    let (angle_deg, stops_start_idx) = if first.ends_with("deg") {
        let deg: f64 = first
            .trim_end_matches("deg")
            .trim()
            .parse()
            .unwrap_or(180.0);
        (deg, 1)
    } else if first == "to bottom" {
        (180.0, 1)
    } else if first == "to top" {
        (0.0, 1)
    } else if first == "to right" {
        (90.0, 1)
    } else if first == "to left" {
        (270.0, 1)
    } else if first == "to bottom right" || first == "to right bottom" {
        (135.0, 1)
    } else if first == "to bottom left" || first == "to left bottom" {
        (225.0, 1)
    } else if first == "to top right" || first == "to right top" {
        (45.0, 1)
    } else if first == "to top left" || first == "to left top" {
        (315.0, 1)
    } else {
        (180.0, 0)
    };

    let rad = (angle_deg - 90.0) * std::f64::consts::PI / 180.0;
    let x1 = 50.0 - 50.0 * rad.cos();
    let y1 = 50.0 - 50.0 * rad.sin();
    let x2 = 50.0 + 50.0 * rad.cos();
    let y2 = 50.0 + 50.0 * rad.sin();

    let stop_parts = &parts[stops_start_idx..];
    if stop_parts.is_empty() {
        return None;
    }

    let stops_xml = parse_gradient_stops(stop_parts);
    let def = format!(
        r##"<linearGradient id="{grad_id}" x1="{x1:.2}%" y1="{y1:.2}%" x2="{x2:.2}%" y2="{y2:.2}%">{stops_xml}</linearGradient>"##
    );
    let rect = format!(r##"<rect width="100%" height="100%" fill="url(#{grad_id})" />"##);
    Some((def, rect))
}

fn parse_radial_gradient_layer(inner: &str, grad_id: &str) -> Option<(String, String)> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut paren_depth: i32 = 0;
    for c in inner.chars() {
        match c {
            '(' => {
                paren_depth += 1;
                current.push(c);
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                current.push(c);
            }
            ',' if paren_depth == 0 => {
                parts.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(c),
        }
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }

    if parts.is_empty() {
        return None;
    }

    let first = parts[0].trim().to_lowercase();
    let (cx, cy, r, stops_start_idx) = if first.starts_with("at ") || first.contains("at ") {
        let pos_str = if let Some((_, pos)) = first.split_once("at ") {
            pos.trim()
        } else {
            "50% 50%"
        };
        let coords: Vec<&str> = pos_str.split_whitespace().collect();
        let x_pct = coords.first().unwrap_or(&"50%").trim();
        let y_pct = coords.get(1).unwrap_or(&"50%").trim();
        (x_pct.to_string(), y_pct.to_string(), "65%".to_string(), 1)
    } else {
        ("50%".to_string(), "50%".to_string(), "65%".to_string(), 0)
    };

    let stop_parts = &parts[stops_start_idx..];
    if stop_parts.is_empty() {
        return None;
    }

    let stops_xml = parse_gradient_stops(stop_parts);
    let def = format!(
        r##"<radialGradient id="{grad_id}" cx="{cx}" cy="{cy}" r="{r}">{stops_xml}</radialGradient>"##
    );
    let rect = format!(r##"<rect width="100%" height="100%" fill="url(#{grad_id})" />"##);
    Some((def, rect))
}

fn parse_gradient_stops(stop_parts: &[String]) -> String {
    let mut stops_xml = String::new();
    let total_stops = stop_parts.len();
    for (i, stop_str) in stop_parts.iter().enumerate() {
        let stop_trimmed = stop_str.trim();
        let (color, offset) = if let Some((c, off)) = stop_trimmed.rsplit_once(' ') {
            if off.ends_with('%') {
                (c.trim(), off.trim().to_string())
            } else if off.ends_with("px") && off == "0px" {
                (c.trim(), "0%".to_string())
            } else {
                let pct = (i as f64 / (total_stops - 1).max(1) as f64) * 100.0;
                (stop_trimmed, format!("{pct:.1}%"))
            }
        } else {
            let pct = (i as f64 / (total_stops - 1).max(1) as f64) * 100.0;
            (stop_trimmed, format!("{pct:.1}%"))
        };

        let (hex_color, opacity) = match overlay_engine::parse_css_color(color) {
            Some(parsed) => {
                let [r, g, b, a] = parsed.to_rgba8();
                (format!("#{r:02x}{g:02x}{b:02x}"), a as f64 / 255.0)
            }
            // Unparseable stops pass through so usvg can still try them.
            None => (color.to_string(), 1.0),
        };

        stops_xml.push_str(&format!(
            r##"<stop offset="{offset}" stop-color="{hex_color}" stop-opacity="{opacity}" />"##
        ));
    }
    stops_xml
}

pub(crate) fn generate_background_plate_png(
    background: &str,
    width: u32,
    height: u32,
) -> Option<PathBuf> {
    let svg = parse_css_gradient_to_svg(background, width, height)?;
    let options = resvg::usvg::Options {
        fontdb: overlay_engine::get_shared_font_database(),
        ..Default::default()
    };
    let tree = resvg::usvg::Tree::from_str(&svg, &options).ok()?;
    let mut pixmap = Pixmap::new(width, height)?;
    resvg::render(&tree, Transform::identity(), &mut pixmap.as_mut());
    let temp_path =
        std::env::temp_dir().join(format!("recordforge_bg_grad_{}.png", uuid::Uuid::new_v4()));
    pixmap.save_png(&temp_path).ok()?;
    Some(temp_path)
}

fn decode_percent_encoded(input: &str) -> String {
    let mut result = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    result.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        result.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&result).to_string()
}

fn normalize_file_path_str(input: &str) -> String {
    let mut path = input.trim();
    // Normalize Windows drive paths with leading slash, e.g. "/C:/Users" or "\C:\Users" -> "C:/Users"
    if path.len() >= 3
        && (path.starts_with('/') || path.starts_with('\\'))
        && path.as_bytes()[1].is_ascii_alphabetic()
        && path.as_bytes()[2] == b':'
    {
        path = &path[1..];
    }
    path.to_string()
}

fn rasterize_svg_bytes_to_png(svg_bytes: &[u8], width: u32, height: u32) -> Option<PathBuf> {
    let svg_str = std::str::from_utf8(svg_bytes).ok()?;
    let options = resvg::usvg::Options {
        fontdb: overlay_engine::get_shared_font_database(),
        ..Default::default()
    };
    let tree = resvg::usvg::Tree::from_str(svg_str, &options).ok()?;
    let mut pixmap = Pixmap::new(width, height)?;
    resvg::render(&tree, Transform::identity(), &mut pixmap.as_mut());
    let temp_path =
        std::env::temp_dir().join(format!("recordforge_bg_svg_{}.png", uuid::Uuid::new_v4()));
    pixmap.save_png(&temp_path).ok()?;
    Some(temp_path)
}

fn find_candidate_file_in_dir(
    dir: &Path,
    candidate_names: &[String],
    max_depth: usize,
) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    for name in candidate_names {
        let direct = dir.join(name);
        if direct.is_file() {
            return Some(direct);
        }
    }
    if max_depth == 0 {
        return None;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(filename) = path.file_name().and_then(|f| f.to_str()) {
                    for candidate in candidate_names {
                        let cand_name = Path::new(candidate)
                            .file_name()
                            .and_then(|f| f.to_str())
                            .unwrap_or(candidate.as_str());
                        if filename.eq_ignore_ascii_case(cand_name) {
                            return Some(path);
                        }
                    }
                }
            } else if path.is_dir() {
                let dir_name = path.file_name().and_then(|f| f.to_str()).unwrap_or("");
                if !dir_name.starts_with('.') && dir_name != "node_modules" && dir_name != "target"
                {
                    if let Some(found) =
                        find_candidate_file_in_dir(&path, candidate_names, max_depth - 1)
                    {
                        return Some(found);
                    }
                }
            }
        }
    }
    None
}

#[allow(dead_code)]
pub(crate) fn resolve_background_image(
    background: &str,
    asset_paths: &HashMap<String, PathBuf>,
) -> Option<PathBuf> {
    resolve_background_image_with_resource_dir(background, asset_paths, None)
}

pub(crate) fn resolve_background_image_with_resource_dir(
    background: &str,
    asset_paths: &HashMap<String, PathBuf>,
    resource_dir: Option<&Path>,
) -> Option<PathBuf> {
    resolve_background_image_with_dimensions(background, asset_paths, resource_dir, 1920, 1080)
}

pub(crate) fn resolve_background_image_with_dimensions(
    background: &str,
    asset_paths: &HashMap<String, PathBuf>,
    resource_dir: Option<&Path>,
    width: u32,
    height: u32,
) -> Option<PathBuf> {
    let trimmed = background.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('#')
        || trimmed.starts_with("rgb(")
        || trimmed.starts_with("rgba(")
        || trimmed.starts_with("hsl(")
        || trimmed.starts_with("hsla(")
    {
        return None;
    }

    let target_w = if width > 0 { width } else { 1920 };
    let target_h = if height > 0 { height } else { 1080 };

    // Try generating CSS gradients (linear, radial, mesh) to a temporary PNG
    if trimmed.contains("-gradient(") {
        if let Some(grad_path) = generate_background_plate_png(trimmed, target_w, target_h) {
            return Some(grad_path);
        }
        return None;
    }

    let mut path_str = if trimmed.starts_with("url(") && trimmed.ends_with(')') {
        let inner = &trimmed[4..trimmed.len() - 1].trim();
        inner.trim_matches(|c| c == '"' || c == '\'').trim()
    } else {
        trimmed
    };
    path_str = path_str.trim_matches(|c| c == '"' || c == '\'').trim();

    if path_str.starts_with("data:image/") {
        if let Some((mime, rest)) = path_str.split_once(',') {
            let is_base64 = mime.contains(";base64");
            let is_svg = mime.contains("svg") || path_str.contains("<svg");

            let bytes = if is_base64 {
                use base64::Engine;
                let trimmed_data = rest.trim();
                base64::engine::general_purpose::STANDARD
                    .decode(trimmed_data)
                    .or_else(|_| {
                        base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed_data)
                    })
                    .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(trimmed_data))
                    .or_else(|_| {
                        base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(trimmed_data)
                    })
                    .ok()
            } else {
                Some(rest.as_bytes().to_vec())
            };

            if let Some(bytes) = bytes {
                if is_svg || bytes.starts_with(b"<svg") || bytes.starts_with(b"<?xml") {
                    return rasterize_svg_bytes_to_png(&bytes, target_w, target_h);
                } else {
                    let ext = if mime.contains("jpeg")
                        || mime.contains("jpg")
                        || bytes.starts_with(b"\xFF\xD8\xFF")
                    {
                        "jpg"
                    } else if mime.contains("webp")
                        || (bytes.len() >= 12
                            && &bytes[0..4] == b"RIFF"
                            && &bytes[8..12] == b"WEBP")
                    {
                        "webp"
                    } else if mime.contains("gif") || bytes.starts_with(b"GIF8") {
                        "gif"
                    } else {
                        "png"
                    };
                    let temp_path = std::env::temp_dir().join(format!(
                        "recordforge_bg_{}.{}",
                        uuid::Uuid::new_v4(),
                        ext
                    ));
                    if std::fs::write(&temp_path, bytes).is_ok() {
                        return Some(temp_path);
                    }
                }
            }
        }
    }

    if let Some(idx) = path_str.find("://") {
        let scheme = &path_str[..idx];
        let after_scheme = &path_str[idx + 3..];
        if scheme.eq_ignore_ascii_case("file") {
            let without_host = if let Some(slash_idx) = after_scheme.find('/') {
                &after_scheme[slash_idx..]
            } else {
                after_scheme
            };
            path_str = without_host;
        } else if let Some(slash_idx) = after_scheme.find('/') {
            path_str = &after_scheme[slash_idx..];
        }
    }
    if let Some(idx) = path_str.find('?') {
        path_str = &path_str[..idx];
    }
    if let Some(idx) = path_str.find('#') {
        path_str = &path_str[..idx];
    }

    let decoded = decode_percent_encoded(path_str);
    let normalized = normalize_file_path_str(&decoded);
    let clean_str = normalized.as_str();

    if let Some(path) = asset_paths.get(clean_str) {
        if path.is_file() {
            return Some(path.clone());
        }
    }
    if let Some(path) = asset_paths.get(path_str) {
        if path.is_file() {
            return Some(path.clone());
        }
    }
    if let Some(path) = asset_paths.get(trimmed) {
        if path.is_file() {
            return Some(path.clone());
        }
    }

    let direct = PathBuf::from(clean_str);
    if direct.is_file() {
        if direct
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
        {
            if let Ok(bytes) = std::fs::read(&direct) {
                if let Some(png_path) = rasterize_svg_bytes_to_png(&bytes, target_w, target_h) {
                    return Some(png_path);
                }
            }
        }
        return Some(direct);
    }

    let raw_direct = PathBuf::from(path_str);
    if raw_direct.is_file() {
        return Some(raw_direct);
    }

    let filename = direct
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or(clean_str);
    let trimmed_leading = clean_str.trim_start_matches(['/', '\\']);

    let mut candidate_names = vec![filename.to_string(), trimmed_leading.to_string()];
    if !filename.contains('.') {
        candidate_names.push(format!("{filename}.jpg"));
        candidate_names.push(format!("{filename}.jpeg"));
        candidate_names.push(format!("{filename}.png"));
        candidate_names.push(format!("{filename}.webp"));
    }

    let mut search_dirs = Vec::new();
    if let Some(res) = resource_dir {
        search_dirs.push(res.join("backgrounds"));
        search_dirs.push(res.join("public").join("backgrounds"));
        search_dirs.push(res.join("assets").join("backgrounds"));
        search_dirs.push(res.join("dist").join("backgrounds"));
        search_dirs.push(res.join("_up_").join("public").join("backgrounds"));
        search_dirs.push(
            res.join("_up_")
                .join("_up_")
                .join("_up_")
                .join("assets")
                .join("backgrounds"),
        );
        search_dirs.push(res.join("_up_").join("assets").join("backgrounds"));
        search_dirs.push(res.join("_up_").join("dist").join("backgrounds"));
        search_dirs.push(res.to_path_buf());
    }

    let mut base_roots = Vec::new();
    if let Some(res) = resource_dir {
        base_roots.push(res.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        let mut cur = Some(cwd.as_path());
        let mut depth = 0;
        while let Some(dir) = cur {
            base_roots.push(dir.to_path_buf());
            cur = dir.parent();
            depth += 1;
            if depth >= 5 {
                break;
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent();
        let mut depth = 0;
        while let Some(dir) = cur {
            base_roots.push(dir.to_path_buf());
            cur = dir.parent();
            depth += 1;
            if depth >= 6 {
                break;
            }
        }
    }
    for asset_path in asset_paths.values() {
        if let Some(parent) = asset_path.parent() {
            base_roots.push(parent.to_path_buf());
        }
    }

    for root in &base_roots {
        search_dirs.push(root.join("public").join("backgrounds"));
        search_dirs.push(
            root.join("apps")
                .join("desktop")
                .join("public")
                .join("backgrounds"),
        );
        search_dirs.push(
            root.join("apps")
                .join("desktop")
                .join("dist")
                .join("backgrounds"),
        );
        search_dirs.push(root.join("dist").join("backgrounds"));
        search_dirs.push(root.join("assets").join("backgrounds"));
        search_dirs.push(root.join("resources").join("backgrounds"));
        search_dirs.push(root.join("backgrounds"));
        search_dirs.push(root.join("_up_").join("public").join("backgrounds"));
        search_dirs.push(
            root.join("_up_")
                .join("_up_")
                .join("_up_")
                .join("assets")
                .join("backgrounds"),
        );
        search_dirs.push(root.join("public"));
        search_dirs.push(root.join("dist"));
        search_dirs.push(root.join("assets"));
    }

    for dir in &search_dirs {
        for name in &candidate_names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                if candidate
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
                {
                    if let Ok(bytes) = std::fs::read(&candidate) {
                        if let Some(png_path) =
                            rasterize_svg_bytes_to_png(&bytes, target_w, target_h)
                        {
                            return Some(png_path);
                        }
                    }
                }
                return Some(candidate);
            }
        }
    }

    // Fallback: recursive directory scan in resource_dir and base_roots (up to depth 4)
    if let Some(res) = resource_dir {
        if let Some(candidate) = find_candidate_file_in_dir(res, &candidate_names, 4) {
            if candidate
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
            {
                if let Ok(bytes) = std::fs::read(&candidate) {
                    if let Some(png_path) = rasterize_svg_bytes_to_png(&bytes, target_w, target_h) {
                        return Some(png_path);
                    }
                }
            }
            return Some(candidate);
        }
    }

    for root in &base_roots {
        if let Some(candidate) = find_candidate_file_in_dir(root, &candidate_names, 4) {
            if candidate
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
            {
                if let Ok(bytes) = std::fs::read(&candidate) {
                    if let Some(png_path) = rasterize_svg_bytes_to_png(&bytes, target_w, target_h) {
                        return Some(png_path);
                    }
                }
            }
            return Some(candidate);
        }
    }

    None
}

/// Pre-render and composite the complete background canvas plate in Rust at exact
/// target dimensions (width x height), including fitting/cropping source images,
/// background blur, background dim, and screen drop shadow.
///
/// This completely eliminates:
/// 1. FFmpeg upscaling 16:9 background images to 3.4K/6.8K on vertical or square canvases.
/// 2. Redundant secondary 60-FPS RGBA video streams for shadows (`shadow_loop`).
/// 3. Multi-pass software overlay blending between background and shadow.
pub(crate) fn prepare_canvas_background_plate(
    canvas: &cursor::RenderCanvas,
    screen_rect: (f64, f64, f64, f64),
    asset_paths: &HashMap<String, PathBuf>,
    resource_dir: Option<&Path>,
) -> Option<PathBuf> {
    let (screen_x, screen_y, screen_w, screen_h) = screen_rect;
    let width = canvas.width;
    let height = canvas.height;
    let trimmed = canvas.background.trim();

    let is_solid_color = trimmed.is_empty() || overlay_engine::parse_css_color(trimmed).is_some();

    // If it's a solid color and there is no shadow, no border radius, and no dim/blur:
    // return None so direct padding can be used in FFmpeg without any plate files or overlays.
    if is_solid_color
        && !canvas.shadow
        && canvas.border_radius == 0
        && canvas.background_dim.unwrap_or(0.0) <= 0.0
        && canvas.background_blur.unwrap_or(0.0) <= 0.0
    {
        return None;
    }

    let mut pixmap = if is_solid_color {
        let mut p = Pixmap::new(width, height)?;
        let color_str = if trimmed.is_empty() {
            "#000000"
        } else {
            trimmed
        };
        let hex = safe_filter_color(color_str);
        let color = parse_color_hex(&hex, 1.0);
        p.fill(color);
        p
    } else if trimmed.contains("-gradient(") {
        let svg = parse_css_gradient_to_svg(trimmed, width, height)?;
        let options = resvg::usvg::Options {
            fontdb: overlay_engine::get_shared_font_database(),
            ..Default::default()
        };
        let tree = resvg::usvg::Tree::from_str(&svg, &options).ok()?;
        let mut p = Pixmap::new(width, height)?;
        resvg::render(&tree, Transform::identity(), &mut p.as_mut());
        p
    } else {
        let resolved_file = resolve_background_image_with_dimensions(
            trimmed,
            asset_paths,
            resource_dir,
            width,
            height,
        )?;
        let is_temp_svg = resolved_file
            .file_name()
            .and_then(|f| f.to_str())
            .is_some_and(|n| n.starts_with("recordforge_bg_svg_"));
        if is_temp_svg {
            let bytes = std::fs::read(&resolved_file).ok()?;
            Pixmap::decode_png(&bytes).ok()?
        } else {
            let dynamic_img = image::open(&resolved_file).ok().or_else(|| {
                let bytes = std::fs::read(&resolved_file).ok()?;
                image::load_from_memory(&bytes).ok()
            })?;
            let fit_mode = canvas.background_fit.as_deref().unwrap_or("cover");
            let resized = match fit_mode {
                "contain" | "fit" => {
                    let aspect_img = dynamic_img.width() as f64 / dynamic_img.height() as f64;
                    let aspect_canvas = width as f64 / height as f64;
                    let (new_w, new_h) = if aspect_img > aspect_canvas {
                        (width, ((width as f64 / aspect_img).round() as u32).max(1))
                    } else {
                        (((height as f64 * aspect_img).round() as u32).max(1), height)
                    };
                    let scaled =
                        dynamic_img.resize(new_w, new_h, image::imageops::FilterType::Triangle);
                    let mut base = image::RgbaImage::new(width, height);
                    let offset_x = (width.saturating_sub(new_w)) / 2;
                    let offset_y = (height.saturating_sub(new_h)) / 2;
                    image::imageops::overlay(
                        &mut base,
                        &scaled.to_rgba8(),
                        offset_x as i64,
                        offset_y as i64,
                    );
                    image::DynamicImage::ImageRgba8(base)
                }
                "fill" => {
                    dynamic_img.resize_exact(width, height, image::imageops::FilterType::Triangle)
                }
                _ => {
                    dynamic_img.resize_to_fill(width, height, image::imageops::FilterType::Triangle)
                }
            };
            let mut png_bytes = std::io::Cursor::new(Vec::new());
            resized
                .write_to(&mut png_bytes, image::ImageFormat::Png)
                .ok()?;
            Pixmap::decode_png(png_bytes.get_ref()).ok()?
        }
    };

    let bg_blur = canvas.background_blur.unwrap_or(0.0).clamp(0.0, 100.0);
    if bg_blur > 0.0 {
        fast_blur_pixmap(&mut pixmap, (bg_blur.round() as f32).clamp(1.0, 50.0));
    }

    let bg_dim = canvas.background_dim.unwrap_or(0.0).clamp(0.0, 1.0);
    if bg_dim > 0.0 {
        let dim_color = Color::from_rgba(0.0, 0.0, 0.0, bg_dim as f32).unwrap_or(Color::BLACK);
        let mut paint = Paint::default();
        paint.set_color(dim_color);
        paint.anti_alias = false;
        if let Some(rect) = Rect::from_xywh(0.0, 0.0, width as f32, height as f32) {
            pixmap.fill_rect(rect, &paint, Transform::identity(), None);
        }
    }

    if canvas.shadow {
        render_shadow_onto_pixmap(
            &mut pixmap,
            screen_x,
            screen_y,
            screen_w,
            screen_h,
            canvas.border_radius,
            canvas.shadow_color.as_deref(),
            canvas.shadow_blur,
            canvas.shadow_offset_x,
            canvas.shadow_offset_y,
        );
    }

    let temp_path =
        std::env::temp_dir().join(format!("recordforge_bg_plate_{}.png", uuid::Uuid::new_v4()));
    pixmap.save_png(&temp_path).ok()?;
    Some(temp_path)
}

fn validate_segment_known(
    segment: &RenderSegment,
    project_id: &str,
    asset_paths: &HashMap<String, PathBuf>,
) -> Result<()> {
    if !asset_paths.contains_key(&segment.asset_id) {
        return Err(InternalError::Permissions(
            "render plan references a missing or unauthorized asset".into(),
        )
        .into());
    }
    validate_segment(segment, project_id)
}

fn validate_mask(
    mask: &RenderPlanMask,
    _project_id: &str,
    asset_paths: &HashMap<String, PathBuf>,
    canvas: &cursor::RenderCanvas,
) -> Result<()> {
    if let Some(asset_id) = mask.asset_id.as_ref() {
        if !asset_paths.contains_key(asset_id) {
            return Err(InternalError::Permissions(
                "privacy mask references an unknown asset".into(),
            )
            .into());
        }
    }
    if !matches!(mask.mode.as_str(), "blur" | "pixelate" | "redact")
        || mask.rect.width <= 0.0
        || mask.rect.height <= 0.0
        || mask.rect.x < 0.0
        || mask.rect.y < 0.0
        || mask.rect.x >= canvas.width as f64
        || mask.rect.y >= canvas.height as f64
        || mask.rect.x + mask.rect.width > canvas.width as f64 + 0.5
        || mask.rect.y + mask.rect.height > canvas.height as f64 + 0.5
    {
        return Err(InternalError::Media("privacy mask rectangle is invalid".into()).into());
    }
    if !mask.blur_radius.is_finite() || !(1.0..=128.0).contains(&mask.blur_radius) {
        return Err(InternalError::Media("privacy mask blur radius is unsupported".into()).into());
    }
    if !(2..=128).contains(&mask.pixel_size) {
        return Err(InternalError::Media("privacy mask pixel size is unsupported".into()).into());
    }
    Ok(())
}

fn overlay_values_are_finite(overlay: &RenderPlanOverlay) -> bool {
    [
        overlay.source_in_ms as f64,
        overlay.source_out_ms as f64,
        overlay.output_start_ms as f64,
        overlay.output_end_ms as f64,
        overlay.speed,
        overlay.x,
        overlay.y,
        overlay.width,
        overlay.height,
        overlay.opacity,
    ]
    .iter()
    .all(|value| value.is_finite())
        && overlay.color.as_ref().is_none_or(|color| {
            [
                color.exposure,
                color.contrast,
                color.saturation,
                color.temperature,
                color.tint,
                color.lut_intensity,
            ]
            .iter()
            .all(|value| value.is_finite())
        })
        && overlay.cutout.as_ref().is_none_or(|cutout| {
            cutout.blur_radius.is_finite()
                && cutout.edge_softness.is_finite()
                && cutout.edge_shrink.is_finite()
                && matches!(
                    cutout.background.as_str(),
                    "none" | "blur" | "color" | "image"
                )
        })
        && overlay.crop_keyframes.iter().all(|keyframe| {
            keyframe.width >= 2 && keyframe.height >= 2 && keyframe.x >= 0 && keyframe.y >= 0
        })
}

fn mask_values_are_finite(mask: &RenderPlanMask) -> bool {
    [
        mask.start_ms as f64,
        mask.end_ms as f64,
        mask.rect.x,
        mask.rect.y,
        mask.rect.width,
        mask.rect.height,
        mask.blur_radius,
        mask.pixel_size as f64,
    ]
    .iter()
    .all(|value| value.is_finite())
}

fn zoom_target_values_are_valid(target: &RenderCropFloat) -> bool {
    [target.x, target.y, target.width, target.height]
        .iter()
        .all(|value| value.is_finite())
        && target.width > 0.0
        && target.height > 0.0
}

fn zoom_motion_point_values_are_valid(point: &RenderPlanZoomMotionPoint) -> bool {
    point.x.is_finite() && point.y.is_finite()
}

fn zoom_motion_plan_is_valid(
    motion_plan: &RenderPlanZoomMotionPlan,
    segment: &RenderPlanZoomSegment,
) -> bool {
    if motion_plan.version != cursor_engine::CUBIC_BEZIER_MOTION_PLAN_VERSION
        || motion_plan.kind != cursor_engine::CUBIC_BEZIER_MOTION_PLAN_KIND
        || motion_plan.segments.is_empty()
    {
        return false;
    }

    let mut previous_end = segment.start_ms;
    for motion_segment in &motion_plan.segments {
        if motion_segment.start_ms != previous_end
            || motion_segment.end_ms <= motion_segment.start_ms
            || motion_segment.end_ms > segment.end_ms
            || !zoom_motion_point_values_are_valid(&motion_segment.start)
            || !zoom_motion_point_values_are_valid(&motion_segment.control1)
            || !zoom_motion_point_values_are_valid(&motion_segment.control2)
            || !zoom_motion_point_values_are_valid(&motion_segment.end)
        {
            return false;
        }
        previous_end = motion_segment.end_ms;
    }

    previous_end == segment.end_ms
}

fn zoom_values_are_finite(segment: &RenderPlanZoomSegment) -> bool {
    let base_values_are_valid = [
        segment.start_ms as f64,
        segment.end_ms as f64,
        segment.scale,
    ]
    .iter()
    .all(|value| value.is_finite())
        && (1.0..=8.0).contains(&segment.scale)
        && zoom_target_values_are_valid(&segment.target);
    if !base_values_are_valid {
        return false;
    }

    if let Some(from_scale) = segment.from_scale {
        if !from_scale.is_finite() || !(1.0..=8.0).contains(&from_scale) {
            return false;
        }
    }
    if let Some(from_target) = &segment.from_target {
        if !zoom_target_values_are_valid(from_target) {
            return false;
        }
    }
    if let Some(motion_plan) = &segment.motion_plan {
        if !zoom_motion_plan_is_valid(motion_plan, segment) {
            return false;
        }
    }

    let Some(keyframes) = segment.keyframes.as_ref() else {
        return true;
    };
    keyframes.windows(2).all(|window| {
        let previous = &window[0];
        let current = &window[1];
        previous.time_ms < current.time_ms
            && previous.time_ms >= segment.start_ms
            && current.time_ms <= segment.end_ms
            && zoom_target_values_are_valid(&previous.target)
            && zoom_target_values_are_valid(&current.target)
    }) && keyframes.iter().all(|keyframe| {
        keyframe.time_ms >= segment.start_ms
            && keyframe.time_ms <= segment.end_ms
            && zoom_target_values_are_valid(&keyframe.target)
    })
}

fn validate_overlay(
    overlay: &RenderPlanOverlay,
    _project_id: &str,
    asset_paths: &HashMap<String, PathBuf>,
    canvas: &cursor::RenderCanvas,
) -> Result<()> {
    if !asset_paths.contains_key(&overlay.asset_id) {
        return Err(InternalError::Permissions(
            "camera overlay references an unknown asset".into(),
        )
        .into());
    }
    if overlay.source_in_ms >= overlay.source_out_ms
        || overlay.output_start_ms >= overlay.output_end_ms
        || overlay.width <= 0.0
        || overlay.height <= 0.0
        || overlay.opacity < 0.0
        || overlay.opacity > 1.0
        || !overlay.speed.is_finite()
        || overlay.speed <= 0.0
        || overlay.x < 0.0
        || overlay.y < 0.0
        || overlay.x + overlay.width > canvas.width as f64 + 0.5
        || overlay.y + overlay.height > canvas.height as f64 + 0.5
    {
        return Err(InternalError::Media("camera overlay transform is invalid".into()).into());
    }
    if let Some(crop) = &overlay.crop {
        if crop.x < 0 || crop.y < 0 || crop.width <= 0 || crop.height <= 0 {
            return Err(InternalError::Media("camera overlay crop is invalid".into()).into());
        }
    }
    Ok(())
}

fn validate_asset(asset_id: &str) -> Result<()> {
    if asset_id.trim().is_empty() {
        return Err(InternalError::Media("render plan asset id is empty".into()).into());
    }
    Ok(())
}

fn validate_segment(segment: &RenderSegment, _project_id: &str) -> Result<()> {
    validate_asset(&segment.asset_id)?;
    if segment.source_in_ms >= segment.source_out_ms {
        return Err(
            InternalError::Media("render segment has an invalid source range".into()).into(),
        );
    }
    if segment.output_end_ms <= segment.output_start_ms {
        return Err(
            InternalError::Media("render segment has an invalid output range".into()).into(),
        );
    }
    if !segment.speed.is_finite() || segment.speed <= 0.0 {
        return Err(InternalError::Media("render segment has an invalid speed".into()).into());
    }
    if segment
        .volume
        .is_some_and(|value| !value.is_finite() || !(0.0..=2.0).contains(&value))
        || segment
            .fade_in_ms
            .is_some_and(|value| !value.is_finite() || value < 0.0)
        || segment
            .fade_out_ms
            .is_some_and(|value| !value.is_finite() || value < 0.0)
    {
        return Err(
            InternalError::Media("render segment audio settings are invalid".into()).into(),
        );
    }
    if let Some(stream_index) = segment.stream_index {
        if stream_index < 0 {
            return Err(
                InternalError::Media("render segment has an invalid stream index".into()).into(),
            );
        }
    }
    Ok(())
}

fn resolve_video_stream_specifier(
    probe: &ProbeCache,
    asset_path: &Path,
    asset_id: &str,
    input_index: usize,
    stream_index: Option<i32>,
) -> Result<String> {
    let Some(metadata) = probe.metadata(asset_path, asset_id) else {
        return Ok(stream_index.map_or_else(
            || format!("[{input_index}:v:0]"),
            |index| format!("[{input_index}:{index}]"),
        ));
    };
    let metadata = metadata.map_err(|_| {
        InternalError::Media("probe render asset for stream selection failed".into())
    })?;
    let video_streams = metadata
        .streams
        .iter()
        .filter(|stream| stream.kind == "video")
        .collect::<Vec<_>>();
    if let Some(index) = stream_index {
        if video_streams.iter().any(|stream| stream.index == index) {
            return Ok(format!("[{input_index}:{index}]"));
        }
        let is_webcam = asset_id.contains(":webcam:")
            || asset_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("webcam.mp4"));
        if is_webcam && !video_streams.is_empty() {
            return Ok(format!("[{input_index}:{}]", video_streams[0].index));
        }
        return Err(InternalError::Media(
            "the selected video stream is missing from its asset".into(),
        )
        .into());
    }
    video_streams
        .first()
        .map(|stream| format!("[{input_index}:{}]", stream.index))
        .ok_or_else(|| InternalError::Media("render asset has no video stream".into()).into())
}

/// Decoded frame size of the camera stream an overlay draws — the coordinate
/// space every camera crop rect (manual or face-tracked) is expressed in.
/// The camera-AI matte is stored at a downscaled working size, so the export
/// prescales it back to these dims before applying source-space crops.
/// `None` when probing is off or the stream carries no dimensions.
pub(crate) fn camera_stream_dimensions(
    probe: &ProbeCache,
    asset_path: &Path,
    asset_id: &str,
    stream_index: Option<i32>,
) -> Option<(u32, u32)> {
    let metadata = probe.metadata(asset_path, asset_id)?.ok()?;
    let video_streams = metadata
        .streams
        .iter()
        .filter(|stream| stream.kind == "video")
        .collect::<Vec<_>>();
    // Same selection as `resolve_video_stream_specifier`: the requested
    // stream when it exists, otherwise the file's first video stream —
    // which is also what a standalone webcam decode ends up reading.
    let stream = stream_index
        .and_then(|index| video_streams.iter().copied().find(|s| s.index == index))
        .or_else(|| video_streams.first().copied())?;
    match (stream.width, stream.height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => {
            Some((width as u32, height as u32))
        }
        _ => None,
    }
}

fn resolve_audio_stream_specifier(
    probe: &ProbeCache,
    asset_path: &Path,
    asset_id: &str,
    input_index: usize,
    stream_index: Option<i32>,
) -> Result<Option<String>> {
    let Some(metadata) = probe.metadata(asset_path, asset_id) else {
        return Ok(Some(stream_index.map_or_else(
            || format!("[{input_index}:a:0]"),
            |index| format!("[{input_index}:{index}]"),
        )));
    };
    let metadata = metadata.map_err(|_| {
        InternalError::Media("probe render asset for stream selection failed".into())
    })?;
    let audio_streams = metadata
        .streams
        .iter()
        .filter(|stream| stream.kind == "audio")
        .collect::<Vec<_>>();
    if let Some(index) = stream_index {
        if audio_streams.iter().any(|stream| stream.index == index) {
            return Ok(Some(format!("[{input_index}:{index}]")));
        }
        let is_standalone = asset_id.contains(":microphone:")
            || asset_id.contains(":system_audio:")
            || asset_id.contains(":audio:")
            || asset_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".wav") || n.ends_with(".mp3") || n.ends_with(".m4a"));
        if is_standalone && !audio_streams.is_empty() {
            return Ok(Some(format!("[{input_index}:{}]", audio_streams[0].index)));
        }
        return Err(InternalError::Media(
            "the selected audio stream is missing from its asset".into(),
        )
        .into());
    }
    Ok(audio_streams
        .first()
        .map(|stream| format!("[{input_index}:{}]", stream.index)))
}

pub(crate) fn seconds(milliseconds: u64) -> String {
    format!("{:.3}", milliseconds as f64 / 1000.0)
}

/// Enumerate the `[start_ms, end_ms)` windows in which the generated overlay
/// items plane can contain visible content. Returns None when the typed render
/// plan cannot be parsed — the caller then leaves the plate ungated so unknown
/// content can never be clipped by a stale window.
fn collect_overlay_item_windows(plan: &RenderPlan) -> Option<Vec<(u64, u64)>> {
    if let Some(value) = &plan.overlay_render_plan {
        return serde_json::from_value::<overlay_engine::OverlayRenderPlan>(value.clone())
            .ok()
            .map(|overlay_plan| {
                overlay_plan
                    .items
                    .iter()
                    .map(|item| item.timing())
                    .collect()
            });
    }
    Some(
        plan.annotations
            .iter()
            .map(|item| (item.start_ms, item.end_ms))
            .chain(plan.texts.iter().map(|item| (item.start_ms, item.end_ms)))
            .chain(plan.images.iter().map(|item| (item.start_ms, item.end_ms)))
            .collect(),
    )
}

/// Merge `[start_ms, end_ms)` windows into a minimal `enable` expression for a
/// generated-plate `overlay` filter so FFmpeg skips blending while the plate
/// is fully transparent. Returns None when the union covers the whole export
/// (gating would add an expression for no benefit). An empty union yields the
/// constant `0`, which disables the blend for the entire stream.
fn plate_enable_expr(windows: Vec<(u64, u64)>, duration_ms: u64) -> Option<String> {
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(windows.len());
    let mut windows: Vec<(u64, u64)> = windows
        .into_iter()
        .filter(|(start, end)| end > start)
        .collect();
    windows.sort_unstable();
    for (start, end) in windows {
        match merged.last_mut() {
            Some((_, prev_end)) if start <= *prev_end => *prev_end = (*prev_end).max(end),
            _ => merged.push((start, end)),
        }
    }
    if merged.is_empty() {
        return Some("0".into());
    }
    // A long expression per frame costs more than it saves; collapse dense
    // timelines into a single wide window.
    const MAX_ENABLE_WINDOWS: usize = 8;
    if merged.len() > MAX_ENABLE_WINDOWS {
        merged = vec![(merged[0].0, merged[merged.len() - 1].1)];
    }
    if merged.len() == 1 && merged[0].0 == 0 && merged[0].1 >= duration_ms {
        return None;
    }
    Some(
        merged
            .iter()
            .map(|(start, end)| format!("between(t,{},{})", seconds(*start), seconds(*end)))
            .collect::<Vec<_>>()
            .join("+"),
    )
}

fn write_caption_sidecar(output_path: &Path, captions: &[RenderPlanCaption]) -> Result<PathBuf> {
    captions::write_sidecar(output_path, captions)
}

pub(crate) fn partial_output_path(output_path: &Path) -> PathBuf {
    let stem = output_path
        .file_stem()
        .map(|value| value.to_string_lossy())
        .unwrap_or_else(|| "export".into());
    output_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{stem}.partial.mp4"))
}

fn emit_job_update(app: &tauri::AppHandle, job: &MediaJob) -> Result<()> {
    // Avoid emitting on a very tight loop by yielding briefly.
    std::thread::sleep(Duration::from_millis(1));
    EventPublisher::new(app).media_job_update(job)
}

#[allow(dead_code)]
fn emit_progress(
    app: &tauri::AppHandle,
    job: &MediaJob,
    progress: f64,
    stage: &str,
    message: Option<&str>,
) -> Result<()> {
    let updated = MediaJob {
        progress,
        stage: stage.into(),
        message: message.map(|s| s.into()),
        updated_at: chrono::Utc::now().to_rfc3339(),
        ..job.clone()
    };
    emit_job_update(app, &updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_pipe_closed_matches_broken_pipe_errors() {
        assert!(is_pipe_closed(&std::io::Error::from_raw_os_error(109)));
        assert!(is_pipe_closed(&std::io::Error::from_raw_os_error(232)));
        assert!(is_pipe_closed(&std::io::Error::from(
            std::io::ErrorKind::BrokenPipe
        )));
        assert!(!is_pipe_closed(&std::io::Error::from_raw_os_error(5)));
    }

    #[test]
    fn redact_paths_scrubs_windows_and_posix_paths() {
        let line =
            "No such file or directory: 'C:\\Users\\me\\Videos\\rec.mp4' (read from /tmp/out)";
        assert_eq!(
            redact_paths(line),
            "No such file or directory: <path> (read from <path>"
        );
        assert_eq!(redact_paths("Invalid argument"), "Invalid argument");
    }

    #[test]
    fn ffmpeg_failure_detail_surfaces_the_parser_line_before_the_summary() {
        // FFmpeg's last line is an errno-style summary ("Error : Filter not
        // found"); the actionable line sits right before it.
        let stderr = b"[AVFilterGraph] No such filter: 'bogus'\nError : Filter not found\n";
        assert_eq!(
            ffmpeg_failure_detail(stderr).as_deref(),
            Some("[AVFilterGraph] No such filter: 'bogus' | Error : Filter not found")
        );
        assert_eq!(ffmpeg_failure_detail(b"\n \n"), None);
        let single = b"only one line\n";
        assert_eq!(
            ffmpeg_failure_detail(single).as_deref(),
            Some("only one line")
        );
    }

    #[test]
    fn chunk_boundaries_cover_all_frames_exactly() {
        let boundaries = chunk_boundaries(1000, 300);
        assert_eq!(
            boundaries,
            vec![(0, 300), (300, 600), (600, 900), (900, 1000)]
        );
        // Contiguous and non-overlapping: concatenating emits every frame once.
        for pair in boundaries.windows(2) {
            assert_eq!(pair[0].1, pair[1].0);
        }
        assert_eq!(
            boundaries
                .iter()
                .map(|(start, end)| end - start)
                .sum::<u64>(),
            1000
        );
        assert_eq!(chunk_boundaries(100, 500), vec![(0, 100)]);
        assert!(chunk_boundaries(0, 100).is_empty());
    }

    #[test]
    fn audio_input_windows_seek_past_the_unused_head() {
        let segment = |source_in_ms: u64, source_out_ms: u64, output_end_ms: u64| RenderSegment {
            asset_id: "mic".into(),
            stream_index: Some(0),
            volume: Some(1.0),
            fade_in_ms: None,
            fade_out_ms: None,
            volume_keyframes: None,
            audio_filter: None,
            speed: 1.0,
            source_in_ms,
            source_out_ms,
            output_start_ms: 0,
            output_end_ms,
            source_width: None,
            source_height: None,
        };
        let plan = RenderPlan {
            screen_framing: None,
            project_id: "audio-window".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 5_000,
            segments: vec![RenderSegment {
                asset_id: "screen".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 5_000,
                output_start_ms: 0,
                output_end_ms: 5_000,
                source_width: None,
                source_height: None,
            }],
            gaps: Vec::new(),
            overlays: Vec::new(),
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "embed".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: None,
            audio: None,
            audio_tracks: Some(vec![RenderPlanAudio {
                asset_id: "mic".into(),
                stream_index: Some(0),
                role: Some("microphone".into()),
                muted: false,
                volume: 1.0,
                segments: vec![segment(1_200_000, 1_500_000, 5_000)],
            }]),
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };
        let windows = audio_input_windows(&plan, 5_000);
        let (seek_s, duration_s) = windows.get("mic").copied().unwrap();
        // 1200 s - 0.5 s preroll, then the tail margin past the last read.
        assert!((seek_s - 1_199.5).abs() < 1e-9);
        assert!((duration_s - 301.5).abs() < 1e-9);

        // A muted track contributes no decode window.
        let mut muted = plan;
        muted.audio_tracks.as_mut().unwrap()[0].muted = true;
        assert!(audio_input_windows(&muted, 5_000).is_empty());
    }

    #[test]
    fn cursor_sendcmd_script_emits_only_changes_at_absolute_times() {
        let script = build_cursor_sendcmd_script(
            &[(10, 20), (10, 20), (12, 20), (12, 24), (12, 24)],
            150,
            30,
        );
        assert_eq!(
            script,
            "4.999900 overlay@cursor x 10;\n\
             4.999900 overlay@cursor y 20;\n\
             5.066567 overlay@cursor x 12;\n\
             5.099900 overlay@cursor y 24;\n"
        );
        // A fixed origin needs no commands; the overlay's x/y args place it.
        assert!(build_cursor_sendcmd_script(&[(8, 8), (8, 8)], 0, 30).is_empty());
    }

    #[test]
    fn chunk_boundaries_without_zoom_match_plain_boundaries() {
        assert_eq!(
            chunk_boundaries_with_zoom(900, 75, 30, &[]),
            chunk_boundaries(900, 75)
        );
    }

    #[test]
    fn chunk_boundaries_snap_to_zoom_region_edges() {
        // Zoom from 4 s to 9 s at 30 fps = frames 120..270.
        let boundaries = chunk_boundaries_with_zoom(900, 75, 30, &[120, 270]);
        // Contiguous, exact coverage.
        assert_eq!(boundaries.first(), Some(&(0, 75)));
        for pair in boundaries.windows(2) {
            assert_eq!(pair[0].1, pair[1].0);
        }
        assert_eq!(
            boundaries
                .iter()
                .map(|(start, end)| end - start)
                .sum::<u64>(),
            900
        );
        assert_eq!(boundaries.last(), Some(&(870, 900)));
        // Boundaries land on the zoom edges, so no chunk mixes zoomed and
        // zoom-free frames across an edge.
        assert!(boundaries.iter().any(|(_, end)| *end == 120));
        assert!(boundaries.iter().any(|(_, end)| *end == 270));
        for (start, end) in &boundaries {
            let inside_zoom = *start >= 120 && *end <= 270;
            let outside_zoom = *end <= 120 || *start >= 270;
            assert!(
                inside_zoom || outside_zoom,
                "chunk {start}..{end} straddles a zoom edge"
            );
        }
    }

    #[test]
    fn chunk_boundaries_never_shrink_below_one_second() {
        // An edge one frame after a chunk start must not create a 1-frame pass.
        let boundaries = chunk_boundaries_with_zoom(300, 75, 30, &[31, 32, 220]);
        for (index, (start, end)) in boundaries.iter().enumerate() {
            if index + 1 < boundaries.len() {
                assert!(end - start >= 30, "chunk {start}..{end} is too short");
            }
        }
        assert_eq!(
            boundaries
                .iter()
                .map(|(start, end)| end - start)
                .sum::<u64>(),
            300
        );
    }

    #[test]
    fn freeze_tail_merges_pure_tail_chunks_into_the_last_screen_chunk() {
        // 30 s at 30 fps, 2.5 s chunks; the screen ends at 3 s (frame 90).
        let boundaries = merge_freeze_tail_boundaries(chunk_boundaries(900, 75), 90, 900);
        assert_eq!(boundaries, vec![(0, 75), (75, 900)]);
    }

    #[test]
    fn freeze_tail_boundary_on_an_exact_chunk_edge_extends_the_previous_chunk() {
        // 3 s screen, 1 s chunks: frame 90 starts a pure-tail chunk, so the
        // chunk ending at 90 must absorb it.
        let boundaries = merge_freeze_tail_boundaries(chunk_boundaries(300, 30), 90, 300);
        assert_eq!(boundaries, vec![(0, 30), (30, 60), (60, 300)]);
    }

    #[test]
    fn freeze_tail_does_nothing_without_a_tail() {
        let boundaries = chunk_boundaries(300, 75);
        assert_eq!(
            merge_freeze_tail_boundaries(boundaries.clone(), 0, 300),
            boundaries
        );
    }

    #[test]
    fn freeze_tail_start_frame_tracks_the_last_segment_end() {
        let mut plan = valid_plan();
        plan.duration_ms = 6_000;
        assert_eq!(freeze_tail_start_frame(&plan, 30), 90);
        plan.duration_ms = 3_000;
        assert_eq!(freeze_tail_start_frame(&plan, 30), 0);
    }

    #[test]
    fn composition_window_from_frames_maps_to_absolute_seconds() {
        let window = CompositionWindow::from_frames(180, 180, 30);
        assert_eq!(window.first_frame, 180);
        assert!((window.start_s - 6.0).abs() < 1e-9);
        assert!((window.end_s - 12.0).abs() < 1e-9);
        assert_eq!(window.duration_ms, 6000);
    }

    fn source_request(asset: &str, stream: Option<i32>, in_s: f64, out_s: f64) -> SourceRequest {
        SourceRequest {
            asset_id: asset.to_string(),
            stream_index: stream,
            source_in_s: in_s,
            source_out_s: out_s,
        }
    }

    #[test]
    fn plan_segment_inputs_coalesces_forward_gaps() {
        let plan = plan_segment_inputs(&[
            source_request("screen", Some(0), 60.0, 120.0),
            // 1 s gap ≤ COALESCE_GAP_S: reuses the open window, extends its end.
            source_request("screen", Some(0), 121.0, 180.0),
        ])
        .expect("plan");
        assert_eq!(plan.inputs.len(), 1);
        assert_eq!(plan.assignment, vec![0, 0]);
        assert!((plan.inputs[0].seek_s - 59.5).abs() < 1e-9);
        assert!((plan.inputs[0].end_s - 180.0).abs() < 1e-9);
    }

    #[test]
    fn plan_segment_inputs_splits_on_gap_reorder_overlap_and_stream() {
        // Gap beyond COALESCE_GAP_S opens a new input.
        let plan = plan_segment_inputs(&[
            source_request("screen", None, 10.0, 20.0),
            source_request("screen", None, 25.0, 30.0),
        ])
        .expect("plan");
        assert_eq!(plan.inputs.len(), 2);
        assert_eq!(plan.assignment, vec![0, 1]);

        // Reordered (backward) playback gets its own input.
        let plan = plan_segment_inputs(&[
            source_request("screen", None, 100.0, 200.0),
            source_request("screen", None, 50.0, 60.0),
        ])
        .expect("plan");
        assert_eq!(plan.inputs.len(), 2);

        // Overlapping an open window's end also opens a new input.
        let plan = plan_segment_inputs(&[
            source_request("screen", None, 10.0, 20.0),
            source_request("screen", None, 15.0, 25.0),
        ])
        .expect("plan");
        assert_eq!(plan.inputs.len(), 2);

        // A different stream on the same asset never shares a window.
        let plan = plan_segment_inputs(&[
            source_request("screen", Some(0), 10.0, 20.0),
            source_request("screen", Some(1), 12.0, 18.0),
        ])
        .expect("plan");
        assert_eq!(plan.inputs.len(), 2);
    }

    #[test]
    fn plan_segment_inputs_clamps_seek_to_zero_and_caps_inputs() {
        // source_in below the preroll seeks from the file start.
        let plan = plan_segment_inputs(&[source_request("screen", None, 0.2, 5.0)]).expect("plan");
        assert_eq!(plan.inputs[0].seek_s, 0.0);

        let requests: Vec<SourceRequest> = (0..=MAX_SEEK_INPUTS)
            .map(|index| {
                source_request(
                    "screen",
                    None,
                    index as f64 * 10.0,
                    index as f64 * 10.0 + 5.0,
                )
            })
            .collect();
        assert!(plan_segment_inputs(&requests).is_none());
    }

    #[test]
    fn cut_segment_source_in_adds_video_start_delay() {
        // B-frame-delayed source (video starts 66.7 ms in): a cut at 15 s aims
        // 66.7 ms past so the chunk lands on the standalone pass's frame.
        assert!((corrected_source_in_s(0, 15.0, 1.0, 0.0667) - 15.0667).abs() < 1e-4);
        // An uncut segment is unchanged.
        assert_eq!(corrected_source_in_s(60_000, 0.0, 1.0, 0.0667), 60.0);
        // When the segment starts after the delay, nothing is added.
        assert!((corrected_source_in_s(1_000, 15.0, 1.0, 0.0667) - 16.0).abs() < 1e-9);
        // Speed scales the cut but not the delay term.
        assert!((corrected_source_in_s(0, 10.0, 2.0, 0.0667) - 20.0667).abs() < 1e-4);
    }

    #[test]
    fn camera_window_clamp_full_window_matches_the_unchanged_chain() {
        let clamp = camera_window_clamp(0, 120_000, 0, 120_000, 1.0, 30.0, 0.0, 120_000.0, 0.0)
            .expect("clamped");
        assert_eq!(clamp.cut_out_s, 0.0);
        assert!((clamp.chain_dur_s - 120.0).abs() < 1e-9);
        assert_eq!(clamp.src_in_s, 0.0);
        assert_eq!(clamp.src_out_s, 120.0);
    }

    #[test]
    fn camera_window_clamp_cuts_to_the_chunk_window() {
        // Window starts at 60 s, overlay begins at 1234 ms: rel = 57.766 s →
        // cut snaps down to the frame grid.
        let clamp = camera_window_clamp(
            1234, 120_000, 5_000, 125_000, 1.0, 30.0, 60_000.0, 90_000.0, 0.0667,
        )
        .expect("clamped");
        let expected_cut = (57.766_f64 * 30.0_f64).floor() / 30.0;
        assert!((clamp.cut_out_s - expected_cut).abs() < 1e-9);
        let cut_abs_s = 1.234 + clamp.cut_out_s;
        assert!(cut_abs_s <= 59.0 + 1e-9);
        assert!(cut_abs_s >= 58.0);
        // Chain length is frame-snapped: overlay start frame 37 through the
        // window's 91 s frame, minus the 1732 cut frames = 961 frames.
        let expected_chain = 961.0 / 30.0;
        assert!((clamp.chain_dur_s - expected_chain).abs() < 1e-9);
        // source_in starts well past the first video frame, so no delay
        // correction applies to the cut.
        assert!((clamp.src_in_s - (5.0 + expected_cut)).abs() < 1e-9);
        assert!((clamp.src_out_s - (clamp.src_in_s + clamp.chain_dur_s)).abs() < 1e-9);

        // A source_in at the stream start does absorb the B-frame delay:
        // the standalone chain's first frame sits at 0.0667 s, so a cut must
        // aim past it.
        let clamp = camera_window_clamp(
            1234, 120_000, 0, 125_000, 1.0, 30.0, 60_000.0, 90_000.0, 0.0667,
        )
        .expect("clamped");
        assert!((clamp.src_in_s - (expected_cut + 0.0667)).abs() < 1e-9);
    }

    #[test]
    fn camera_window_clamp_disjoint_window_returns_none() {
        assert!(
            camera_window_clamp(0, 10_000, 0, 10_000, 1.0, 30.0, 60_000.0, 90_000.0, 0.0).is_none()
        );
        assert!(camera_window_clamp(
            90_000, 120_000, 0, 30_000, 1.0, 30.0, 60_000.0, 90_000.0, 0.0
        )
        .is_none());
    }

    #[test]
    fn window_frame_spans_telescope_to_the_window_frame_count() {
        // Off-grid cuts: 1000 ms is frame 30, 2017 ms is frame 61 (round 60.51),
        // and the tail reaches the end of a 91-frame window.
        let window = CompositionWindow::from_frames(0, 91, 30);
        let mut filled = 0u64;
        for (start_ms, end_ms) in [(0u64, 1_000u64), (1_050, 2_017), (2_500, 3_034)] {
            let (start, end) =
                window_frame_span(&window, 30.0, start_ms as f64, end_ms as f64).expect("span");
            assert!(
                start >= filled,
                "segment starts before the previous fill end"
            );
            filled = end;
        }
        assert_eq!(filled, 91);

        // A mid-timeline chunk keeps the same guarantee at its own offsets.
        let chunk = CompositionWindow::from_frames(150, 40, 30);
        let (start, end) = window_frame_span(&chunk, 30.0, 4_900.0, 6_000.0).expect("head");
        assert_eq!((start, end), (0, 30));
        let (start, end) = window_frame_span(&chunk, 30.0, 6_000.0, 6_400.0).expect("tail");
        assert_eq!((start, end), (30, 40));
    }

    fn camera_test_overlay(output_start_ms: u64, output_end_ms: u64) -> RenderPlanOverlay {
        RenderPlanOverlay {
            asset_id: "cam".into(),
            id: None,
            radius: None,
            fit: None,
            role: None,
            keyframes: Vec::new(),
            stream_index: Some(0),
            source_in_ms: output_start_ms,
            source_out_ms: output_end_ms,
            output_start_ms,
            output_end_ms,
            speed: 1.0,
            x: 40.0,
            y: 40.0,
            width: 320.0,
            height: 240.0,
            crop: None,
            opacity: 1.0,
            visible: true,
            shape: "rectangle".into(),
            border_width: None,
            border_color: None,
            border_opacity: None,
            border_style: None,
            border_gradient: None,
            shadow_enabled: None,
            shadow_color: None,
            shadow_blur: None,
            shadow_offset_x: None,
            shadow_offset_y: None,
            preset: None,
            ..Default::default()
        }
    }

    #[test]
    fn camera_coalescing_merges_identical_contiguous_pieces() {
        let overlays = vec![
            camera_test_overlay(0, 1_000),
            camera_test_overlay(1_000, 2_000),
            camera_test_overlay(2_000, 3_000),
        ];
        let tracks = coalesce_camera_overlays(&overlays);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].pieces, vec![0, 1, 2]);
        assert_eq!((tracks[0].start_ms, tracks[0].end_ms), (0, 3_000));
    }

    #[test]
    fn camera_coalescing_splits_on_transform_gap_or_source_change() {
        // A different rect breaks the run.
        let mut moved = camera_test_overlay(1_000, 2_000);
        moved.x = 80.0;
        let tracks = coalesce_camera_overlays(&[
            camera_test_overlay(0, 1_000),
            moved,
            camera_test_overlay(2_000, 3_000),
        ]);
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].pieces, vec![0]);
        assert_eq!(tracks[1].pieces, vec![1]);
        assert_eq!(tracks[2].pieces, vec![2]);

        // A hole in output time breaks the run.
        let tracks = coalesce_camera_overlays(&[
            camera_test_overlay(0, 1_000),
            camera_test_overlay(1_500, 2_500),
        ]);
        assert_eq!(tracks.len(), 2);

        // A different asset breaks the run.
        let mut other_source = camera_test_overlay(1_000, 2_000);
        other_source.asset_id = "cam-2".into();
        let tracks = coalesce_camera_overlays(&[camera_test_overlay(0, 1_000), other_source]);
        assert_eq!(tracks.len(), 2);
    }

    fn audio_test_segment(
        asset: &str,
        source_in_ms: u64,
        source_out_ms: u64,
        output_start_ms: u64,
        output_end_ms: u64,
    ) -> RenderSegment {
        RenderSegment {
            asset_id: asset.into(),
            stream_index: Some(0),
            volume: Some(1.0),
            fade_in_ms: None,
            fade_out_ms: None,
            volume_keyframes: None,
            audio_filter: None,
            speed: 1.0,
            source_in_ms,
            source_out_ms,
            output_start_ms,
            output_end_ms,
            source_width: None,
            source_height: None,
        }
    }

    fn audio_test_track(asset: &str, segments: Vec<RenderSegment>) -> RenderPlanAudio {
        RenderPlanAudio {
            asset_id: asset.into(),
            stream_index: Some(0),
            role: None,
            muted: false,
            volume: 1.0,
            segments,
        }
    }

    fn audio_test_graph(plan: &RenderPlan, assets: &[&str]) -> String {
        let mut root = valid_plan();
        root.duration_ms = plan.duration_ms;
        root.audio_tracks = plan.audio_tracks.clone();
        let input_indices: HashMap<String, usize> = assets
            .iter()
            .enumerate()
            .map(|(index, asset)| ((*asset).to_string(), index))
            .collect();
        let asset_paths: HashMap<String, PathBuf> = assets
            .iter()
            .map(|asset| {
                (
                    (*asset).to_string(),
                    PathBuf::from(format!("C:/tmp/{asset}.wav")),
                )
            })
            .collect();
        let mut filters = Vec::new();
        append_audio_graph(
            &mut filters,
            &root,
            "project-1",
            &input_indices,
            &asset_paths,
            &ProbeCache::new(None),
            root.duration_ms.max(1),
            &HashMap::new(),
            &std::sync::atomic::AtomicBool::new(false),
        )
        .expect("audio graph");
        filters.join(";\n")
    }

    #[test]
    fn audio_graph_routes_forward_segments_through_asegment() {
        let plan = RenderPlan {
            screen_framing: None,
            duration_ms: 4_000,
            audio_tracks: Some(vec![
                audio_test_track(
                    "mic",
                    vec![
                        audio_test_segment("mic", 10_000, 11_000, 0, 1_000),
                        audio_test_segment("mic", 12_000, 13_000, 1_000, 2_000),
                        audio_test_segment("mic", 14_000, 15_500, 2_500, 4_000),
                    ],
                ),
                audio_test_track(
                    "music",
                    vec![audio_test_segment("music", 0, 4_000, 0, 4_000)],
                ),
            ]),
            ..valid_plan()
        };
        let graph = audio_test_graph(&plan, &["mic", "music"]);

        // Linear per-track routing: one `asegment` split and one piece concat
        // per track, one `amix` for the two tracks — never a full-length stream
        // per segment.
        assert_eq!(graph.matches("asegment=timestamps=").count(), 2);
        assert!(!graph.contains("adelay="));
        assert!(graph.contains("amix=inputs=2:duration=longest:normalize=0"));
        // Three mic pieces with one gap between them; the single-piece music
        // track needs no concat.
        assert!(graph.contains("concat=n=4:v=0:a=1"));
        // Every splice side that is discontinuous (or silent) is declicked.
        assert!(graph.contains("afade=t=in:st=0:d=0.005000"));
        assert!(graph.contains("afade=t=out:st="));
    }

    #[test]
    fn audio_graph_falls_back_to_atrim_for_reordered_segments() {
        let plan = RenderPlan {
            screen_framing: None,
            duration_ms: 2_000,
            audio_tracks: Some(vec![audio_test_track(
                "mic",
                vec![
                    audio_test_segment("mic", 10_000, 11_000, 0, 1_000),
                    audio_test_segment("mic", 5_000, 6_000, 1_000, 2_000),
                ],
            )]),
            ..valid_plan()
        };
        let graph = audio_test_graph(&plan, &["mic"]);
        assert!(!graph.contains("asegment="));
        assert_eq!(graph.matches("atrim=start=").count(), 2);
        assert!(graph.contains("concat=n=2:v=0:a=1"));
    }

    #[test]
    fn audio_graph_keeps_the_delay_mix_only_for_overlapping_segments() {
        let plan = RenderPlan {
            screen_framing: None,
            duration_ms: 3_000,
            audio_tracks: Some(vec![audio_test_track(
                "mic",
                vec![
                    audio_test_segment("mic", 0, 2_000, 0, 2_000),
                    audio_test_segment("mic", 1_000, 3_000, 1_000, 3_000),
                ],
            )]),
            ..valid_plan()
        };
        let graph = audio_test_graph(&plan, &["mic"]);
        assert!(graph.contains("adelay="));
        assert!(graph.contains("amix=inputs=2:duration=longest:normalize=0"));
        assert!(!graph.contains("asegment="));
    }

    #[test]
    fn stdin_queue_sizing_scales_with_frame_bytes() {
        // 1080p single-plane RGBA.
        assert_eq!(stdin_thread_queue_size(1920 * 1080 * 4), 12);
        // 1080p dual-plane (cursor + items packed side by side).
        assert_eq!(stdin_thread_queue_size(3840 * 1080 * 4), 6);
        // 4K dual-plane clamps to the floor.
        assert_eq!(stdin_thread_queue_size(7680 * 2160 * 4), 4);
    }

    #[test]
    fn chunk_concat_list_writes_per_chunk_durations() {
        let list = chunk_concat_list(
            &[
                (PathBuf::from("C:/tmp/chunk_00000.ts"), 300),
                (PathBuf::from("C:/tmp/chunk_00001.ts"), 100),
            ],
            30,
        );
        assert_eq!(
            list,
            "file 'C:/tmp/chunk_00000.ts'\nduration 10.000000\nfile 'C:/tmp/chunk_00001.ts'\nduration 3.333333"
        );
    }

    #[test]
    fn hvc1_tag_applies_only_to_hevc() {
        let hevc = ExportSettings {
            preset: "balanced".into(),
            codec: "hevc".into(),
            encoder: "software".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "none".into(),
            chapter_mode: "none".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };
        assert_eq!(hvc1_tag_args(&hevc), &["-tag:v", "hvc1"]);
        let h264 = ExportSettings {
            codec: "h264".into(),
            keystroke_overlay: None,
            ..hevc
        };
        assert!(hvc1_tag_args(&h264).is_empty());
    }

    fn test_media_metadata(
        streams: Vec<(&str, Option<u64>)>,
    ) -> crate::database::media::MediaMetadata {
        use crate::database::media::{MediaFormat, MediaMetadata, MediaStream};
        MediaMetadata {
            recording_id: "test".into(),
            path: "asset.mp4".into(),
            duration_ms: 0,
            width: Some(1920),
            height: Some(1080),
            fps: Some(30.0),
            has_audio: false,
            video_codec: None,
            audio_codec: None,
            bitrate_kbps: None,
            streams: streams
                .iter()
                .enumerate()
                .map(|(index, (kind, start_ms))| MediaStream {
                    index: index as i32,
                    kind: kind.to_string(),
                    codec: String::new(),
                    title: None,
                    start_ms: *start_ms,
                    duration_ms: None,
                    codec_long_name: None,
                    width: None,
                    height: None,
                    fps: None,
                    bitrate_kbps: None,
                    sample_rate: None,
                    channels: None,
                    channel_layout: None,
                    language: None,
                })
                .collect(),
            format: MediaFormat::default(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn probe_cache_probes_once_per_path_across_threads() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cache = ProbeCache::with_prober({
            let calls = Arc::clone(&calls);
            move |_, _| {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(test_media_metadata(vec![
                    ("video", Some(0)),
                    ("audio", Some(0)),
                ]))
            }
        });
        let path = Path::new("C:/media/screen.mp4");
        for _ in 0..3 {
            assert!(cache.metadata(path, "screen").expect("enabled").is_ok());
        }
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    assert!(cache.metadata(path, "screen").expect("enabled").is_ok());
                });
            }
        });
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);

        let disabled = ProbeCache::new(None);
        assert!(disabled.metadata(path, "screen").is_none());
    }

    #[test]
    fn probe_cache_video_start_delay_from_stream_offsets() {
        let cache = ProbeCache::with_prober(|_, _| {
            Ok(test_media_metadata(vec![
                ("video", Some(67)),
                ("audio", Some(0)),
            ]))
        });
        let path = Path::new("C:/media/screen.mp4");
        assert!((cache.video_start_delay_s(path, "screen") - 0.067).abs() < 1e-3);
        let disabled = ProbeCache::new(None);
        assert_eq!(disabled.video_start_delay_s(path, "screen"), 0.0);
    }

    #[test]
    fn camera_stream_dimensions_selects_camera_coordinate_space() {
        use crate::database::media::{MediaFormat, MediaMetadata, MediaStream};
        fn stream(index: i32, kind: &str, width: Option<i32>, height: Option<i32>) -> MediaStream {
            MediaStream {
                index,
                kind: kind.into(),
                codec: String::new(),
                title: None,
                start_ms: Some(0),
                duration_ms: None,
                codec_long_name: None,
                width,
                height,
                fps: None,
                bitrate_kbps: None,
                sample_rate: None,
                channels: None,
                channel_layout: None,
                language: None,
            }
        }
        fn metadata(streams: Vec<MediaStream>) -> MediaMetadata {
            MediaMetadata {
                recording_id: "test".into(),
                path: "asset.mp4".into(),
                duration_ms: 0,
                width: None,
                height: None,
                fps: None,
                has_audio: true,
                video_codec: None,
                audio_codec: None,
                bitrate_kbps: None,
                streams,
                format: MediaFormat::default(),
                updated_at: String::new(),
            }
        }
        let path = Path::new("C:/media/camera.mp4");

        // Embedded camera stream: the requested index wins so crop rects stay
        // in that stream's pixel space.
        let embedded = ProbeCache::with_prober(|_, _| {
            Ok(metadata(vec![
                stream(0, "video", Some(1920), Some(1080)),
                stream(1, "audio", None, None),
                stream(2, "video", Some(640), Some(480)),
            ]))
        });
        assert_eq!(
            camera_stream_dimensions(&embedded, path, "camera", Some(2)),
            Some((640, 480))
        );
        assert_eq!(
            camera_stream_dimensions(&embedded, path, "camera", None),
            Some((1920, 1080))
        );

        // Standalone webcam: the synthetic project stream index (e.g. 3) is
        // absent from the file, so the decode — and the prescale — fall back
        // to the file's only video stream.
        let standalone = ProbeCache::with_prober(|_, _| {
            Ok(metadata(vec![
                stream(0, "video", Some(1280), Some(720)),
                stream(1, "audio", None, None),
            ]))
        });
        assert_eq!(
            camera_stream_dimensions(&standalone, path, "camera", Some(3)),
            Some((1280, 720))
        );

        // Missing dims and disabled probing both degrade to None (no
        // prescale — the legacy behaviour for crop-free overlays).
        let dimless =
            ProbeCache::with_prober(|_, _| Ok(metadata(vec![stream(0, "video", None, None)])));
        assert_eq!(
            camera_stream_dimensions(&dimless, path, "camera", Some(0)),
            None
        );
        let disabled = ProbeCache::new(None);
        assert_eq!(
            camera_stream_dimensions(&disabled, path, "camera", Some(0)),
            None
        );
    }

    #[test]
    fn plate_cache_generates_once_and_guards_owned_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let owned_path = dir.path().join("owned.png");
        let kept_path = dir.path().join("kept.png");
        std::fs::write(&kept_path, b"plate").expect("write kept plate");
        let calls = std::sync::atomic::AtomicUsize::new(0);
        {
            let cache = PlateCache::new();
            for _ in 0..2 {
                let path = cache
                    .get_or_create("bg", || {
                        calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        std::fs::write(&owned_path, b"plate").expect("write owned plate");
                        Ok(Some((owned_path.clone(), true)))
                    })
                    .expect("create plate");
                assert_eq!(path.as_deref(), Some(owned_path.as_path()));
            }
            let kept = cache
                .get_or_create("asset", || Ok(Some((kept_path.clone(), false))))
                .expect("create plate");
            assert_eq!(kept.as_deref(), Some(kept_path.as_path()));
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(!owned_path.exists(), "owned plate deleted with the cache");
        assert!(kept_path.exists(), "non-owned plate survives the cache");
    }

    /// `ExportSettings` with every serde default — the shape a minimal plan
    /// payload deserializes into.
    fn default_export_settings() -> ExportSettings {
        serde_json::from_str::<ExportSettings>("{}").expect("empty settings deserialize")
    }

    fn settings_with(resolution: &str, frame_rate: &str) -> ExportSettings {
        let mut settings = default_export_settings();
        settings.resolution = resolution.into();
        settings.frame_rate = frame_rate.into();
        settings
    }

    fn valid_plan() -> RenderPlan {
        RenderPlan {
            screen_framing: None,
            project_id: "project-1".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 3_000,
            segments: vec![
                RenderSegment {
                    asset_id: "asset-screen".into(),
                    stream_index: Some(0),
                    volume: None,
                    fade_in_ms: None,
                    fade_out_ms: None,
                    volume_keyframes: None,
                    audio_filter: None,
                    speed: 1.0,
                    source_in_ms: 0,
                    source_out_ms: 1_000,
                    output_start_ms: 0,
                    output_end_ms: 1_000,
                    source_width: None,
                    source_height: None,
                },
                RenderSegment {
                    asset_id: "asset-screen".into(),
                    stream_index: Some(0),
                    volume: None,
                    fade_in_ms: None,
                    fade_out_ms: None,
                    volume_keyframes: None,
                    audio_filter: None,
                    speed: 2.0,
                    source_in_ms: 2_000,
                    source_out_ms: 4_000,
                    output_start_ms: 2_000,
                    output_end_ms: 3_000,
                    source_width: None,
                    source_height: None,
                },
            ],
            gaps: vec![RenderPlanGap {
                start_ms: 1_000,
                end_ms: 2_000,
            }],
            overlays: Vec::new(),
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "embed".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 1_920,
                height: 1_080,
                fps: 30,
                ..Default::default()
            }),
            audio: None,
            audio_tracks: Some(Vec::new()),
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        }
    }

    /// A loupe zoom segment — the shape `toZoomSegments` emits for a Glass
    /// Loupe, and the simplest plan that always drops an effect on the
    /// compatibility renderer.
    fn loupe_zoom_segment() -> RenderPlanZoomSegment {
        RenderPlanZoomSegment {
            style: Some("loupe".into()),
            loupe: None,
            id: "loupe".into(),
            start_ms: 500,
            end_ms: 1_500,
            target: RenderCropFloat {
                x: 480.0,
                y: 270.0,
                width: 960.0,
                height: 540.0,
            },
            scale: 2.0,
            easing: "linear".into(),
            transition_in_ms: 0,
            transition_out_ms: 0,
            enabled: true,
            mode: "manual".into(),
            source: "manual".into(),
            preset: "product-demo".into(),
            follow_deadzone_percent: None,
            follow_smoothing_alpha: None,
            label: None,
            from_target: None,
            from_scale: None,
            keyframes: None,
            motion_plan: None,
        }
    }

    #[test]
    fn compat_render_notes_explain_a_degraded_renderer_choice() {
        let mut plan = valid_plan();
        // A frame zoom still degrades on compat (`zoom-detail`: it samples the
        // canvas-resolution stream); loupe and zoom/pan blur are drawn now.
        plan.zoom_segments = vec![RenderPlanZoomSegment {
            style: None,
            ..loupe_zoom_segment()
        }];
        let settings = default_export_settings();

        // An explicit `compatibility` preference carries no reason: the notes
        // list only the dropped effects, as before.
        let notes = compat_render_notes(&plan, &settings, None);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].effect, "zoom-detail");

        // An `auto`/`gpu` decision that landed on the compatibility renderer
        // names itself first so the user sees *why* the effect degraded.
        let notes = compat_render_notes(
            &plan,
            &settings,
            Some("plan needs features the GPU compositor does not support yet: x".into()),
        );
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].effect, "renderer");
        assert!(notes[0].reason.contains("compatibility renderer"));
        assert_eq!(notes[1].effect, "zoom-detail");
    }

    #[test]
    fn compat_render_notes_skips_renderer_reason_when_nothing_dropped() {
        let plan = valid_plan();
        let settings = default_export_settings();
        // A passthrough plan loses nothing on the compatibility path, so the
        // renderer reason alone must not manufacture a "simplification".
        let notes = compat_render_notes(
            &plan,
            &settings,
            Some("auto keeps passthrough-only exports on the in-process FFmpeg pipeline".into()),
        );
        assert!(notes.is_empty());
    }

    #[test]
    fn piecewise_zoom_graph_skips_zoompan_for_a_step_zoom() {
        let mut plan = valid_plan();
        plan.zoom_segments = vec![RenderPlanZoomSegment {
            style: None,
            loupe: None,
            id: "step".into(),
            start_ms: 1_000,
            end_ms: 3_000,
            target: RenderCropFloat {
                x: 480.0,
                y: 270.0,
                width: 960.0,
                height: 540.0,
            },
            scale: 2.0,
            easing: "linear".into(),
            transition_in_ms: 0,
            transition_out_ms: 0,
            enabled: true,
            mode: "manual".into(),
            source: "auto".into(),
            preset: "product-demo".into(),
            follow_deadzone_percent: None,
            follow_smoothing_alpha: None,
            label: None,
            from_target: None,
            from_scale: None,
            keyframes: None,
            motion_plan: None,
        }];
        let canvas = plan.canvas.clone().expect("canvas");
        let mut filters = Vec::new();
        push_zoom_stage(
            &mut filters,
            "[zoom_src]",
            "canvas_base",
            &plan,
            &canvas,
            0,
            120,
            1_920.0,
            1_080.0,
            "",
            None,
        );
        let graph = filters.join(";\n");
        assert!(graph.contains("split=3"), "{graph}");
        assert!(
            !graph.contains("zoompan="),
            "a step zoom has no animated frames: {graph}"
        );
        assert!(graph.contains("crop=960:540:480:270"), "{graph}");
        assert!(graph.contains("scale=1920:1080:flags=bicubic"), "{graph}");
        assert!(graph.contains("concat=n=3:v=1:a=0"), "{graph}");
        assert!(
            graph.contains("settb=1/30,setpts=N"),
            "concat output must be re-gridded onto the canvas frame grid: {graph}"
        );
        assert!(graph.trim_end().ends_with("[canvas_base]"), "{graph}");
    }

    #[test]
    fn piecewise_zoom_graph_keeps_animated_phases_on_zoompan() {
        let mut plan = valid_plan();
        plan.zoom_segments = vec![RenderPlanZoomSegment {
            style: None,
            loupe: None,
            id: "eased".into(),
            start_ms: 1_000,
            end_ms: 3_000,
            target: RenderCropFloat {
                x: 480.0,
                y: 270.0,
                width: 960.0,
                height: 540.0,
            },
            scale: 2.0,
            easing: "cinematic".into(),
            transition_in_ms: 500,
            transition_out_ms: 500,
            enabled: true,
            mode: "manual".into(),
            source: "auto".into(),
            preset: "product-demo".into(),
            follow_deadzone_percent: None,
            follow_smoothing_alpha: None,
            label: None,
            from_target: None,
            from_scale: None,
            keyframes: None,
            motion_plan: None,
        }];
        let canvas = plan.canvas.clone().expect("canvas");
        let mut filters = Vec::new();
        push_zoom_stage(
            &mut filters,
            "[zoom_src]",
            "canvas_base",
            &plan,
            &canvas,
            0,
            120,
            1_920.0,
            1_080.0,
            "",
            None,
        );
        let graph = filters.join(";\n");
        assert!(graph.contains("zoompan="), "{graph}");
        assert!(graph.contains("crop=960:540:480:270"), "{graph}");
        assert!(graph.contains("concat=n="), "{graph}");
    }

    #[test]
    fn piecewise_zoom_graph_skips_the_split_for_a_whole_window_hold() {
        let mut plan = valid_plan();
        plan.zoom_segments = vec![RenderPlanZoomSegment {
            style: None,
            loupe: None,
            id: "steady".into(),
            start_ms: 0,
            end_ms: 10_000,
            target: RenderCropFloat {
                x: 480.0,
                y: 270.0,
                width: 960.0,
                height: 540.0,
            },
            scale: 2.0,
            easing: "linear".into(),
            transition_in_ms: 0,
            transition_out_ms: 0,
            enabled: true,
            mode: "manual".into(),
            source: "auto".into(),
            preset: "product-demo".into(),
            follow_deadzone_percent: None,
            follow_smoothing_alpha: None,
            label: None,
            from_target: None,
            from_scale: None,
            keyframes: None,
            motion_plan: None,
        }];
        let canvas = plan.canvas.clone().expect("canvas");
        let mut filters = Vec::new();
        // A shifted (chunked) pass: `crop`/`scale` keep the absolute PTS the
        // caller already applied, so no second `setpts` may appear.
        push_zoom_stage(
            &mut filters,
            "[zoom_src]",
            "canvas_base",
            &plan,
            &canvas,
            0,
            150,
            1_920.0,
            1_080.0,
            "+4.000000/TB",
            None,
        );
        let graph = filters.join(";\n");
        assert!(graph.contains("crop=960:540:480:270"), "{graph}");
        assert!(!graph.contains("split="), "{graph}");
        assert!(!graph.contains("zoompan="), "{graph}");
        assert!(!graph.contains("setpts"), "{graph}");
        assert!(graph.trim_end().ends_with("[canvas_base]"), "{graph}");
    }

    #[test]
    fn validates_project_scoped_timing_and_gaps() {
        assert!(valid_plan().validate().is_ok());
        let mut invalid = valid_plan();
        invalid.gaps[0].end_ms = 2_500;
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn accepts_a_trailing_gap_for_an_overlay_end_card_tail() {
        let mut plan = valid_plan();
        // The compatibility graph holds the last screen frame across a
        // trailing gap instead of painting the background, so the plan is
        // valid even when overlays outlive the screen segments.
        plan.duration_ms = 6_000;
        plan.gaps.push(RenderPlanGap {
            start_ms: 3_000,
            end_ms: 6_000,
        });
        assert!(plan.validate().is_ok());
    }

    #[test]
    fn parses_the_shared_render_plan_fixture() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../tooling/golden-fixtures/render-plan.json");
        let json = std::fs::read_to_string(path).expect("shared render plan fixture");
        let plan: RenderPlan = serde_json::from_str(&json).expect("serde render plan fixture");
        assert_eq!(plan.project_id, "project-phase8");
        assert!(plan.validate().is_ok());
    }

    #[test]
    fn accepts_the_unified_overlay_render_plan_field() {
        let mut raw = serde_json::to_value(valid_plan()).expect("serialize render plan");
        raw["overlayRenderPlan"] = serde_json::json!({
            "version": 1,
            "canvas": { "width": 1920, "height": 1080 },
            "items": [],
            "assets": [],
            "fonts": []
        });

        let parsed: RenderPlan = serde_json::from_value(raw).expect("unified overlay plan");
        assert!(parsed.overlay_render_plan.is_some());
    }

    #[test]
    fn test_render_plan_deserialization_with_overlays_and_enabled_field() {
        let mut raw = serde_json::to_value(valid_plan()).expect("serialize render plan");
        raw["annotations"] = serde_json::json!([
            {
                "id": "ann-1",
                "startMs": 0,
                "endMs": 1000,
                "annotationType": "rounded-rect",
                "x": 10.0,
                "y": 20.0,
                "width": 100.0,
                "height": 50.0,
                "strokeColor": "#38bdf8",
                "strokeWidth": 2.0,
                "strokeStyle": "solid",
                "fillColor": "#38bdf8",
                "fillOpacity": 0.2,
                "cornerRadius": 8.0,
                "arrowEndHead": "arrow",
                "arrowStartHead": "none",
                "shadowEnabled": false,
                "shadowColor": "black",
                "shadowBlur": 0.0,
                "textColor": "#ffffff",
                "fontSize": 14.0,
                "animationIn": "fade",
                "animationOut": "fade",
                "enabled": true
            }
        ]);
        raw["texts"] = serde_json::json!([
            {
                "id": "txt-1",
                "startMs": 0,
                "endMs": 1000,
                "presetId": "title-modern",
                "category": "title",
                "primaryText": "Test Title",
                "x": 10.0,
                "y": 20.0,
                "width": 100.0,
                "height": 50.0,
                "alignment": "left",
                "fontFamily": "sans",
                "fontSize": 32.0,
                "fontWeight": "700",
                "textColor": "#ffffff",
                "secondaryTextColor": "#94a3b8",
                "accentColor": "#38bdf8",
                "backdropStyle": "glass",
                "backdropColor": "#0f172a",
                "backdropOpacity": 0.8,
                "backdropBlur": 16.0,
                "backdropBorderRadius": 12.0,
                "backdropPaddingX": 24.0,
                "backdropPaddingY": 16.0,
                "shadowEnabled": false,
                "shadowColor": "black",
                "shadowBlur": 0.0,
                "animationIn": "fade",
                "animationOut": "fade",
                "enabled": true
            }
        ]);
        raw["images"] = serde_json::json!([
            {
                "id": "img-1",
                "assetId": "asset-image-1",
                "startMs": 0,
                "endMs": 1000,
                "x": 10.0,
                "y": 20.0,
                "width": 100.0,
                "height": 50.0,
                "opacity": 1.0,
                "borderRadius": 4.0,
                "borderWidth": 1.0,
                "borderColor": "#ffffff",
                "shadowEnabled": false,
                "shadowColor": "black",
                "shadowBlur": 0.0,
                "fit": "contain",
                "animationIn": "fade",
                "animationOut": "fade",
                "enabled": true
            }
        ]);

        let parsed: RenderPlan =
            serde_json::from_value(raw).expect("deserialization of RenderPlan with overlays");
        assert_eq!(parsed.annotations.len(), 1);
        assert!(parsed.annotations[0].enabled);
        assert_eq!(parsed.texts.len(), 1);
        assert!(parsed.texts[0].enabled);
        assert_eq!(parsed.images.len(), 1);
        assert!(parsed.images[0].enabled);
    }

    #[test]
    fn uses_shared_zoom_easing_names_and_exclusive_segment_end() {
        let progress = zoom_easing_expression("p", "cinematic");
        assert!(progress.contains("3-2*"));
        let (z_expr, x_expr, y_expr) = build_zoompan_expressions(
            &RenderPlan {
                screen_framing: None,
                zoom_segments: vec![RenderPlanZoomSegment {
                    style: None,
                    loupe: None,
                    id: "zoom".into(),
                    start_ms: 0,
                    end_ms: 1_000,
                    target: RenderCropFloat {
                        x: 100.0,
                        y: 100.0,
                        width: 960.0,
                        height: 540.0,
                    },
                    scale: 1.5,
                    easing: "cinematic".into(),
                    transition_in_ms: 300,
                    transition_out_ms: 300,
                    enabled: true,
                    mode: "auto".into(),
                    source: "click".into(),
                    preset: "product-demo".into(),
                    follow_deadzone_percent: None,
                    follow_smoothing_alpha: None,
                    label: None,
                    from_target: None,
                    from_scale: None,
                    keyframes: None,
                    motion_plan: None,
                }],
                ..valid_plan()
            },
            &cursor::RenderCanvas {
                width: 1_920,
                height: 1_080,
                fps: 30,
                ..Default::default()
            },
            1920.0,
            1080.0,
        );
        assert!(z_expr.contains("lt(it,1)"));
        assert!(z_expr.contains("/max(1,min(1920,("));
        assert!(x_expr.contains("max(0,min(iw-iw/zoom"));
        assert!(y_expr.contains("max(0,min(ih-ih/zoom"));
    }

    #[test]
    fn derives_video_zoom_scale_from_the_authoritative_crop() {
        let crop = RenderCropFloat {
            x: 320.0,
            y: 190.0,
            width: 960.0,
            height: 700.0,
        };

        assert!((effective_zoom_scale(1_920.0, &crop) - 2.0).abs() < 0.000_001);
        let canonical = clamped_zoom_crop(1_920, 1_080, 48, &crop, 1.5);
        assert!((canonical.height - 540.0).abs() < 0.000_001);
    }

    #[test]
    fn clamps_zoom_crop_to_padded_content_area() {
        let (z_expr, x_expr, y_expr) = build_zoompan_expressions(
            &RenderPlan {
                screen_framing: None,
                zoom_segments: vec![RenderPlanZoomSegment {
                    style: None,
                    loupe: None,
                    id: "zoom".into(),
                    start_ms: 0,
                    end_ms: 1_000,
                    target: RenderCropFloat {
                        x: 0.0,
                        y: 0.0,
                        width: 4_000.0,
                        height: 2_000.0,
                    },
                    scale: 1.5,
                    easing: "linear".into(),
                    transition_in_ms: 300,
                    transition_out_ms: 300,
                    enabled: true,
                    mode: "auto".into(),
                    source: "click".into(),
                    preset: "product-demo".into(),
                    follow_deadzone_percent: None,
                    follow_smoothing_alpha: None,
                    label: None,
                    from_target: None,
                    from_scale: None,
                    keyframes: None,
                    motion_plan: None,
                }],
                ..valid_plan()
            },
            &cursor::RenderCanvas {
                width: 1_920,
                height: 1_080,
                fps: 30,
                padding: 48,
                border_radius: 12,
                ..Default::default()
            },
            1824.0,
            984.0,
        );
        assert!(!z_expr.is_empty());
        assert!(!x_expr.is_empty());
        assert!(!y_expr.is_empty());
    }

    #[test]
    fn builds_atempo_chain_for_extreme_speed_changes() {
        let filter = atempo_filter(4.0);
        assert_eq!(filter, ",atempo=2.0,atempo=2.000000");
    }

    #[test]
    fn keeps_partial_paths_separate_from_published_paths() {
        let output = Path::new("C:/exports/demo.mp4");
        assert_ne!(partial_output_path(output), output);
        assert!(partial_output_path(output)
            .to_string_lossy()
            .contains("partial"));
    }

    #[test]
    fn cursor_partial_path_is_distinct_from_video_partial_path() {
        let output = Path::new("C:/exports/demo.mp4");
        let video_partial = partial_output_path(output);
        let cursor_partial = cursor_partial_output_path(output);
        assert_ne!(video_partial, cursor_partial);
        assert!(cursor_partial.to_string_lossy().contains("partial"));
        assert!(cursor_partial.to_string_lossy().contains("cursor"));
    }

    #[test]
    fn cleanup_export_files_removes_cursor_partial_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = dir.path().join("demo.mp4");
        let cursor_partial = cursor_partial_output_path(&output);
        std::fs::write(&cursor_partial, b"partial").expect("write partial");
        assert!(cursor_partial.exists());

        cleanup_export_files(&output);

        assert!(!cursor_partial.exists());
    }

    #[test]
    fn detects_export_partial_path_collisions_with_project_assets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = dir.path().join("demo.mp4");
        let asset = partial_output_path(&output);
        std::fs::write(&asset, b"project asset").expect("write project asset");

        assert!(managed_export_paths(&output, &valid_plan())
            .iter()
            .any(|path| paths_refer_to_same_file(&asset, path)));
        assert_eq!(std::fs::read(&asset).unwrap(), b"project asset");
    }

    #[test]
    fn validates_60fps_and_4k_export_presets() {
        let plan = valid_plan();
        for preset in ["smooth-60fps", "ultra-4k", "ultra-4k-60"] {
            let settings = ExportSettings {
                preset: preset.into(),
                codec: "h264".into(),
                encoder: "auto".into(),
                container: "mp4".into(),
                resolution: "canvas".into(),
                frame_rate: "project".into(),
                prores_profile: "hq".into(),
                caption_mode: "burn-in".into(),
                chapter_mode: "embed".into(),
                range: None,
                keystroke_overlay: None,
                renderer: "auto".into(),
            };
            assert!(validate_export_settings(&settings, &plan).is_ok());
        }
        let settings_4k = ExportSettings {
            preset: "ultra-4k".into(),
            codec: "h264".into(),
            encoder: "software".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };
        assert_eq!(audio_bitrate(&settings_4k), "192k");
    }

    #[test]
    fn validates_encoder_preference_and_defaults_missing_fields() {
        let plan = valid_plan();
        let mut settings = ExportSettings {
            preset: "default-mp4".into(),
            codec: "h264".into(),
            encoder: "nvenc".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };
        assert!(validate_export_settings(&settings, &plan).is_err());
        settings.encoder = "auto".into();
        assert!(validate_export_settings(&settings, &plan).is_ok());

        // Settings persisted by older app versions deserialize with the auto
        // encoder preference applied.
        let legacy = serde_json::json!({
            "preset": "default-mp4",
            "codec": "h264",
            "container": "mp4",
            "captionMode": "burn-in"
        });
        let parsed: ExportSettings = serde_json::from_value(legacy).expect("legacy settings");
        assert_eq!(parsed.encoder, "auto");
    }

    #[test]
    fn progress_lines_are_recognized_and_parsed() {
        assert!(is_progress_line("out_time=00:00:01.500000"));
        assert!(is_progress_line("progress=continue"));
        assert!(!is_progress_line("[libx264] something failed"));
        assert!(!is_progress_line(
            "C:/recordings/demo.mp4: Invalid argument"
        ));
    }

    #[test]
    fn pack_overlay_planes_places_left_and_right_halves() {
        // 2×2 planes packed into a 4×2 `yuva420p` frame: left=cursor,
        // right=items. Each plane is Y(4) U(1) V(1) A(4).
        let left = vec![1u8; 10];
        let right = vec![2u8; 10];
        let mut dst = vec![0u8; cursor::yuva420p_len(4, 2)];
        pack_overlay_planes(
            &mut dst,
            &[(2, 2), (2, 2)],
            &[(0, 0), (2, 0)],
            4,
            2,
            &[Some(&left), Some(&right)],
        );
        let y_size = 4 * 2;
        let c_size = 2;
        // Luma: left plane's Y at x0..2, right plane's Y at x2..4.
        assert_eq!(&dst[0..y_size], &[1, 1, 2, 2, 1, 1, 2, 2]);
        // Chroma: one 2×1 block per plane, so U/V are the plane's own blocks.
        assert_eq!(&dst[y_size..y_size + c_size], &[1, 2]);
        assert_eq!(&dst[y_size + c_size..y_size + 2 * c_size], &[1, 2]);
        // Alpha: full resolution, same layout as luma.
        let alpha = y_size + 2 * c_size;
        assert_eq!(&dst[alpha..alpha + y_size], &[1, 1, 2, 2, 1, 1, 2, 2]);
    }

    #[test]
    fn pack_overlay_planes_fills_missing_side_with_transparency() {
        // Only the right plane is present; the left stays at the transparent
        // plate's black level / neutral chroma / zero alpha.
        let right = vec![7u8; 10];
        let mut dst = vec![9u8; cursor::yuva420p_len(4, 2)];
        pack_overlay_planes(
            &mut dst,
            &[(2, 2), (2, 2)],
            &[(0, 0), (2, 0)],
            4,
            2,
            &[None, Some(&right)],
        );
        let y_size = 4 * 2;
        let c_size = 2;
        assert_eq!(&dst[0..y_size], &[16, 16, 7, 7, 16, 16, 7, 7]);
        assert_eq!(&dst[y_size..y_size + c_size], &[128, 7]);
        assert_eq!(&dst[y_size + c_size..y_size + 2 * c_size], &[128, 7]);
        let alpha = y_size + 2 * c_size;
        assert_eq!(&dst[alpha..alpha + y_size], &[0, 0, 7, 7, 0, 0, 7, 7]);
    }

    #[test]
    fn pack_overlay_planes_handles_uneven_plane_heights() {
        // Planes pack at their own rects: a tall left plane beside a short
        // right plane leaves the second row's right slot transparent.
        let left = vec![3u8; cursor::yuva420p_len(2, 4)];
        let right = vec![8u8; cursor::yuva420p_len(2, 2)];
        let mut dst = vec![0u8; cursor::yuva420p_len(4, 4)];
        pack_overlay_planes(
            &mut dst,
            &[(2, 4), (2, 2)],
            &[(0, 0), (2, 0)],
            4,
            4,
            &[Some(&left), Some(&right)],
        );
        let y_size = 4 * 4;
        let c_size = 2 * 2;
        assert_eq!(
            &dst[0..y_size],
            &[3, 3, 8, 8, 3, 3, 8, 8, 3, 3, 16, 16, 3, 3, 16, 16]
        );
        assert_eq!(&dst[y_size..y_size + c_size], &[3, 8, 3, 128]);
        assert_eq!(&dst[y_size + c_size..y_size + 2 * c_size], &[3, 8, 3, 128]);
        let alpha = y_size + 2 * c_size;
        assert_eq!(
            &dst[alpha..alpha + y_size],
            &[3, 3, 8, 8, 3, 3, 8, 8, 3, 3, 0, 0, 3, 3, 0, 0]
        );
    }

    #[test]
    fn plate_enable_expr_merges_and_collapses_windows() {
        // Overlapping windows merge into a union expression.
        assert_eq!(
            plate_enable_expr(vec![(1_000, 2_000), (500, 1_200), (4_000, 5_000)], 10_000),
            Some("between(t,0.500,2.000)+between(t,4.000,5.000)".to_string())
        );
        // A union covering the whole export is left ungated.
        assert_eq!(plate_enable_expr(vec![(0, 10_000)], 10_000), None);
        // No visible content anywhere disables the blend entirely.
        assert_eq!(plate_enable_expr(Vec::new(), 10_000), Some("0".to_string()));
        // Dense timelines collapse into one wide window instead of a huge
        // per-frame expression.
        assert_eq!(
            plate_enable_expr(
                (0..12).map(|i| (i * 1_000, i * 1_000 + 500)).collect(),
                60_000,
            ),
            Some("between(t,0.000,11.500)".to_string())
        );
    }

    #[test]
    fn collect_overlay_item_windows_enumerates_typed_and_legacy_items() {
        // A typed render plan contributes its item windows.
        let mut plan = valid_plan();
        plan.overlay_render_plan = Some(serde_json::json!({
            "version": 1,
            "canvas": { "width": 1920, "height": 1080 },
            "items": [
                {
                    "kind": "annotation",
                    "id": "ann-rect",
                    "startMs": 500,
                    "endMs": 3000,
                    "transform": {
                        "x": 100.0, "y": 100.0, "width": 300.0, "height": 200.0,
                        "rotation": 0.0, "anchorX": 0.5, "anchorY": 0.5,
                        "zIndex": 10, "opacity": 1.0
                    },
                    "enabled": true,
                    "annotationType": "rounded-rect",
                    "strokeColor": "#38bdf8",
                    "strokeWidth": 4.0,
                    "strokeStyle": "solid",
                    "fillColor": "#38bdf8",
                    "fillOpacity": 0.2,
                    "cornerRadius": 16.0,
                    "arrowEndHead": "none",
                    "arrowStartHead": "none",
                    "shadowEnabled": false,
                    "shadowColor": "black",
                    "shadowBlur": 0.0,
                    "textColor": "#ffffff",
                    "fontSize": 16.0
                }
            ],
            "assets": [],
            "fonts": []
        }));
        assert_eq!(
            collect_overlay_item_windows(&plan),
            Some(vec![(500, 3_000)])
        );
        // Legacy items are enumerated when no typed plan exists.
        let mut legacy = valid_plan();
        legacy.texts = serde_json::from_value(serde_json::json!([
            {
                "id": "txt-1",
                "startMs": 200,
                "endMs": 800,
                "presetId": "title-modern",
                "category": "title",
                "primaryText": "Test",
                "x": 10.0,
                "y": 20.0,
                "width": 100.0,
                "height": 50.0,
                "alignment": "left",
                "fontFamily": "sans",
                "fontSize": 32.0,
                "fontWeight": "700",
                "textColor": "#ffffff",
                "secondaryTextColor": "#94a3b8",
                "accentColor": "#38bdf8",
                "backdropStyle": "glass",
                "backdropColor": "#0f172a",
                "backdropOpacity": 0.8,
                "backdropBlur": 16.0,
                "backdropBorderRadius": 12.0,
                "backdropPaddingX": 24.0,
                "backdropPaddingY": 16.0,
                "shadowEnabled": false,
                "shadowColor": "black",
                "shadowBlur": 0.0,
                "animationIn": "fade",
                "animationOut": "fade",
                "enabled": true
            }
        ]))
        .expect("legacy text");
        assert_eq!(
            collect_overlay_item_windows(&legacy),
            Some(vec![(200, 800)])
        );
        // An unparseable render plan reports unknown windows so callers do not
        // gate the plate behind a stale expression.
        let mut invalid = valid_plan();
        invalid.overlay_render_plan = Some(serde_json::json!({ "broken": true }));
        assert_eq!(collect_overlay_item_windows(&invalid), None);
    }

    #[test]
    fn prepare_cursor_frame_plan_initializes_overlay_engine_with_unified_plan() {
        let mut plan = valid_plan();
        plan.overlay_render_plan = Some(serde_json::json!({
            "version": 1,
            "canvas": { "width": 1920, "height": 1080 },
            "items": [
                {
                    "kind": "annotation",
                    "id": "ann-rect",
                    "startMs": 500,
                    "endMs": 3000,
                    "transform": {
                        "x": 100.0,
                        "y": 100.0,
                        "width": 300.0,
                        "height": 200.0,
                        "rotation": 0.0,
                        "anchorX": 0.5,
                        "anchorY": 0.5,
                        "zIndex": 10,
                        "opacity": 1.0
                    },
                    "animation": {
                        "inType": "fade",
                        "outType": "fade",
                        "inDurationMs": 300,
                        "outDurationMs": 300,
                        "easing": "expo-out"
                    },
                    "enabled": true,
                    "annotationType": "rounded-rect",
                    "strokeColor": "#38bdf8",
                    "strokeWidth": 4.0,
                    "strokeStyle": "solid",
                    "fillColor": "#38bdf8",
                    "fillOpacity": 0.2,
                    "cornerRadius": 16.0,
                    "arrowEndHead": "none",
                    "arrowStartHead": "none",
                    "shadowEnabled": true,
                    "shadowColor": "rgba(0,0,0,0.5)",
                    "shadowBlur": 10.0,
                    "textColor": "#ffffff",
                    "fontSize": 16.0
                },
                {
                    "kind": "text",
                    "id": "text-title",
                    "startMs": 1000,
                    "endMs": 4000,
                    "transform": {
                        "x": 200.0,
                        "y": 400.0,
                        "width": 500.0,
                        "height": 150.0,
                        "rotation": 0.0,
                        "anchorX": 0.5,
                        "anchorY": 0.5,
                        "zIndex": 20,
                        "opacity": 1.0
                    },
                    "animation": {
                        "inType": "fade",
                        "outType": "fade",
                        "inDurationMs": 300,
                        "outDurationMs": 300,
                        "easing": "expo-out"
                    },
                    "enabled": true,
                    "presetId": "glass-title",
                    "category": "title",
                    "primaryText": "Export Parity Title",
                    "secondaryText": "Rendered with overlay engine",
                    "tagText": "LIVE",
                    "alignment": "left",
                    "fontFamily": "sans",
                    "fontSize": 32.0,
                    "fontWeight": "700",
                    "textColor": "#ffffff",
                    "secondaryTextColor": "#94a3b8",
                    "accentColor": "#38bdf8",
                    "backdropStyle": "glass",
                    "backdropColor": "#0f172a",
                    "backdropOpacity": 0.8,
                    "backdropBlur": 16.0,
                    "backdropBorderRadius": 12.0,
                    "backdropPaddingX": 20.0,
                    "backdropPaddingY": 16.0,
                    "shadowEnabled": true,
                    "shadowColor": "rgba(0,0,0,0.5)",
                    "shadowBlur": 8.0
                }
            ],
            "assets": [],
            "fonts": []
        }));

        let canvas = cursor::RenderCanvas {
            width: 1920,
            height: 1080,
            fps: 30,
            ..Default::default()
        };
        let asset_paths = HashMap::new();
        let shared = CompositionShared::new(None);
        let frame_plan = prepare_cursor_frame_plan(
            &canvas,
            Vec::new(),
            &plan,
            &default_export_settings(),
            &asset_paths,
            (0.0, 0.0, canvas.width as f64, canvas.height as f64),
            &shared,
            0,
            150,
        )
        .expect("prepare frame plan succeeds");

        assert!(frame_plan.overlay_engine.is_some());
        let engine = frame_plan.overlay_engine.unwrap();
        let mut pixmap = tiny_skia::Pixmap::new(1920, 1080).unwrap();
        engine
            .render_to_pixmap(1500, &mut pixmap)
            .expect("render overlay frame");
        let has_content = pixmap.data().as_chunks::<4>().0.iter().any(|p| p[3] > 0);
        assert!(
            has_content,
            "rendered frame contains active overlay content"
        );
    }

    #[test]
    fn prepare_cursor_frame_plan_loads_svg_and_png_image_assets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let svg_path = dir.path().join("logo.svg");
        let png_path = dir.path().join("badge.png");

        std::fs::write(
            &svg_path,
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50"><rect width="100" height="50" fill="#38bdf8"/></svg>"##,
        )
        .expect("write SVG");

        // Generate minimal valid PNG
        let mut sample_pixmap = tiny_skia::Pixmap::new(60, 60).unwrap();
        sample_pixmap.fill(tiny_skia::Color::from_rgba8(255, 0, 0, 255));
        let png_bytes = sample_pixmap.encode_png().expect("encode PNG");
        std::fs::write(&png_path, png_bytes).expect("write PNG");

        let mut plan = valid_plan();
        plan.overlay_render_plan = Some(serde_json::json!({
            "version": 1,
            "canvas": { "width": 1920, "height": 1080 },
            "items": [
                {
                    "kind": "image",
                    "id": "img-svg",
                    "startMs": 0,
                    "endMs": 5000,
                    "transform": {
                        "x": 50.0,
                        "y": 50.0,
                        "width": 200.0,
                        "height": 100.0,
                        "rotation": 0.0,
                        "anchorX": 0.5,
                        "anchorY": 0.5,
                        "zIndex": 10,
                        "opacity": 1.0
                    },
                    "animation": {
                        "inType": "fade",
                        "outType": "fade",
                        "inDurationMs": 300,
                        "outDurationMs": 300,
                        "easing": "expo-out"
                    },
                    "enabled": true,
                    "assetId": "asset-svg",
                    "fit": "contain",
                    "borderRadius": 8.0,
                    "borderWidth": 2.0,
                    "borderColor": "#ffffff",
                    "shadowEnabled": false,
                    "shadowColor": "#000000",
                    "shadowBlur": 0.0
                },
                {
                    "kind": "image",
                    "id": "img-png",
                    "startMs": 0,
                    "endMs": 5000,
                    "transform": {
                        "x": 300.0,
                        "y": 50.0,
                        "width": 120.0,
                        "height": 120.0,
                        "rotation": 0.0,
                        "anchorX": 0.5,
                        "anchorY": 0.5,
                        "zIndex": 20,
                        "opacity": 1.0
                    },
                    "animation": {
                        "inType": "fade",
                        "outType": "fade",
                        "inDurationMs": 300,
                        "outDurationMs": 300,
                        "easing": "expo-out"
                    },
                    "enabled": true,
                    "assetId": "asset-png",
                    "fit": "cover",
                    "borderRadius": 12.0,
                    "borderWidth": 1.0,
                    "borderColor": "#38bdf8",
                    "shadowEnabled": true,
                    "shadowColor": "rgba(0,0,0,0.5)",
                    "shadowBlur": 8.0
                }
            ],
            "assets": [
                { "id": "asset-svg", "kind": "image" },
                { "id": "asset-png", "kind": "image" }
            ],
            "fonts": []
        }));

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-svg".into(), svg_path);
        asset_paths.insert("asset-png".into(), png_path);

        let canvas = cursor::RenderCanvas {
            width: 1920,
            height: 1080,
            fps: 30,
            ..Default::default()
        };
        let shared = CompositionShared::new(None);
        let frame_plan = prepare_cursor_frame_plan(
            &canvas,
            Vec::new(),
            &plan,
            &default_export_settings(),
            &asset_paths,
            (0.0, 0.0, canvas.width as f64, canvas.height as f64),
            &shared,
            0,
            150,
        )
        .expect("prepare frame plan succeeds");

        assert!(frame_plan.overlay_engine.is_some());
        let engine = frame_plan.overlay_engine.unwrap();
        assert_eq!(engine.images().len(), 2);

        let mut pixmap = tiny_skia::Pixmap::new(1920, 1080).unwrap();
        engine
            .render_to_pixmap(1000, &mut pixmap)
            .expect("render image overlays");
        let has_content = pixmap.data().as_chunks::<4>().0.iter().any(|p| p[3] > 0);
        assert!(has_content, "rendered image overlay frame contains pixels");
    }

    #[test]
    fn test_resolve_background_image_formats() {
        let mut asset_paths = HashMap::new();
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("custom-bg.jpg");
        std::fs::write(&file_path, b"fake jpg content").unwrap();
        asset_paths.insert("asset-bg-1".into(), file_path.clone());

        // Solid colors return None
        assert!(resolve_background_image("#1e1b4b", &asset_paths).is_none());

        // Radial gradients generate a rendered background plate file
        let resolved_radial =
            resolve_background_image("radial-gradient(circle, #fff, #000)", &asset_paths);
        assert!(resolved_radial.is_some());
        if let Some(path) = resolved_radial {
            assert!(path.is_file());
            let _ = std::fs::remove_file(path);
        }

        // Linear gradients generate a rendered background plate file
        let resolved_gradient =
            resolve_background_image("linear-gradient(135deg, #111 0%, #222 100%)", &asset_paths);
        assert!(resolved_gradient.is_some());
        if let Some(path) = resolved_gradient {
            assert!(path.is_file());
            let _ = std::fs::remove_file(path);
        }

        // Asset ID lookup returns file path
        let resolved_asset = resolve_background_image("asset-bg-1", &asset_paths);
        assert_eq!(resolved_asset, Some(file_path.clone()));

        // Direct file path returns file path
        let resolved_direct = resolve_background_image(file_path.to_str().unwrap(), &asset_paths);
        assert_eq!(resolved_direct, Some(file_path.clone()));

        // Windows drive path with leading slash, e.g. /C:/path
        let slash_path = format!("/{}", file_path.to_str().unwrap().replace('\\', "/"));
        let resolved_slash = resolve_background_image(&slash_path, &asset_paths);
        assert!(
            resolved_slash.is_some(),
            "Path with leading slash should resolve: {}",
            slash_path
        );

        // file:/// URI scheme
        let file_uri = format!("file:///{}", file_path.to_str().unwrap().replace('\\', "/"));
        let resolved_file_uri = resolve_background_image(&file_uri, &asset_paths);
        assert!(
            resolved_file_uri.is_some(),
            "file:/// URI scheme should resolve: {}",
            file_uri
        );

        // asset://localhost/ URI scheme
        let asset_uri = format!(
            "asset://localhost/{}",
            file_path.to_str().unwrap().replace('\\', "/")
        );
        let resolved_asset_uri = resolve_background_image(&asset_uri, &asset_paths);
        assert!(
            resolved_asset_uri.is_some(),
            "asset:// URI scheme should resolve: {}",
            asset_uri
        );

        // Percent-encoded URI scheme
        let encoded_path = format!(
            "file:///{}",
            file_path
                .to_str()
                .unwrap()
                .replace('\\', "/")
                .replace(':', "%3A")
                .replace(' ', "%20")
        );
        let resolved_encoded = resolve_background_image(&encoded_path, &asset_paths);
        assert!(
            resolved_encoded.is_some(),
            "Percent-encoded URI should resolve: {}",
            encoded_path
        );

        // Base64 data URL decodes to a file
        let data_url = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let resolved_data = resolve_background_image(data_url, &asset_paths);
        assert!(resolved_data.is_some());
        let written_path = resolved_data.unwrap();
        assert!(written_path.is_file());
        let _ = std::fs::remove_file(written_path);

        // SVG data URL rasterizes to a PNG
        let svg_data_url = "data:image/svg+xml;utf8,<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"100\" height=\"100\"><rect width=\"100\" height=\"100\" fill=\"#6366f1\"/></svg>";
        let resolved_svg = resolve_background_image(svg_data_url, &asset_paths);
        assert!(
            resolved_svg.is_some(),
            "SVG data URL should rasterize to PNG"
        );
        if let Some(path) = resolved_svg {
            assert!(path.is_file());
            let _ = std::fs::remove_file(path);
        }

        // Custom resource_dir lookup (direct subfolder)
        let res_dir = tempfile::tempdir().unwrap();
        let res_bg = res_dir.path().join("backgrounds").join("packaged-bg.jpg");
        std::fs::create_dir_all(res_bg.parent().unwrap()).unwrap();
        std::fs::write(&res_bg, b"packaged bg content").unwrap();
        let resolved_res = resolve_background_image_with_resource_dir(
            "/backgrounds/packaged-bg.jpg",
            &asset_paths,
            Some(res_dir.path()),
        );
        assert_eq!(resolved_res, Some(res_bg));

        // Tauri v2 _up_ resource bundle lookup (e.g. _up_/public/backgrounds/bg-up.jpg)
        let res_up_dir = tempfile::tempdir().unwrap();
        let res_up_bg = res_up_dir
            .path()
            .join("_up_")
            .join("public")
            .join("backgrounds")
            .join("bg-up.jpg");
        std::fs::create_dir_all(res_up_bg.parent().unwrap()).unwrap();
        std::fs::write(&res_up_bg, b"tauri up bg content").unwrap();
        let resolved_up = resolve_background_image_with_resource_dir(
            "/backgrounds/bg-up.jpg",
            &asset_paths,
            Some(res_up_dir.path()),
        );
        assert_eq!(
            resolved_up,
            Some(res_up_bg),
            "Tauri _up_ packaged background should resolve"
        );

        // Deeply nested resource directory lookup
        let res_nested_dir = tempfile::tempdir().unwrap();
        let res_nested_bg = res_nested_dir
            .path()
            .join("deeply")
            .join("nested")
            .join("folder")
            .join("nested-bg.jpg");
        std::fs::create_dir_all(res_nested_bg.parent().unwrap()).unwrap();
        std::fs::write(&res_nested_bg, b"nested bg content").unwrap();
        let resolved_nested = resolve_background_image_with_resource_dir(
            "nested-bg.jpg",
            &asset_paths,
            Some(res_nested_dir.path()),
        );
        assert_eq!(
            resolved_nested,
            Some(res_nested_bg),
            "Nested packaged background should resolve via recursive scan"
        );

        // JPEG base64 data URL writes a file with .jpg extension
        let jpeg_data_url = "data:image/jpeg;base64,/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAP//////////////////////////////////////////////////////////////////////////////////////wgALCAABAAEBAREA/8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABPxA=";
        let resolved_jpeg = resolve_background_image(jpeg_data_url, &asset_paths);
        assert!(resolved_jpeg.is_some());
        let jpeg_file = resolved_jpeg.unwrap();
        assert!(jpeg_file.is_file());
        assert_eq!(jpeg_file.extension().and_then(|e| e.to_str()), Some("jpg"));
        let _ = std::fs::remove_file(jpeg_file);

        // Curated preset background paths and URLs resolve
        let resolved_preset = resolve_background_image("/backgrounds/bg-1.jpg", &asset_paths);
        assert!(
            resolved_preset.is_some(),
            "preset /backgrounds/bg-1.jpg should resolve to a valid file"
        );
        let resolved_url = resolve_background_image("url('/backgrounds/bg-1.jpg')", &asset_paths);
        assert!(
            resolved_url.is_some(),
            "url('/backgrounds/bg-1.jpg') should resolve to a valid file"
        );
        let resolved_quoted = resolve_background_image("\"/backgrounds/bg-1.jpg\"", &asset_paths);
        assert!(
            resolved_quoted.is_some(),
            "quoted \"/backgrounds/bg-1.jpg\" should resolve to a valid file"
        );
        let resolved_id = resolve_background_image("bg-1", &asset_paths);
        assert!(
            resolved_id.is_some(),
            "preset ID bg-1 should resolve to a valid file"
        );
    }

    #[test]
    fn test_video_screen_rect_aspect_ratios() {
        // 16:9 canvas (1920x1080) with 16:9 source (1920x1080) and 0 padding
        // For 16:9, video is always centered even if video_position_y is specified
        let canvas_16_9 = cursor::RenderCanvas {
            width: 1920,
            height: 1080,
            padding: 0,
            aspect_ratio: Some("16:9".into()),
            video_position_y: Some(0.0), // Ignored for 16:9
            ..Default::default()
        };
        let rect = video_screen_rect(&canvas_16_9, Some((1920, 1080)), None);
        assert_eq!(rect, (0.0, 0.0, 1920.0, 1080.0));

        // 9:16 vertical canvas (1080x1920) with 16:9 source (1920x1080)
        // Source 1920x1080 fit into 1080x1920: scale = 1080/1920 = 0.5625 -> snapped to even 1080 x 608
        // Slack = 1920 - 608 = 1312
        let mut canvas_9_16 = cursor::RenderCanvas {
            width: 1080,
            height: 1920,
            padding: 0,
            aspect_ratio: Some("9:16".into()),
            video_position_y: Some(0.5), // Center
            ..Default::default()
        };
        let rect_9_16_center = video_screen_rect(&canvas_9_16, Some((1920, 1080)), None);
        assert_eq!(rect_9_16_center, (0.0, 656.0, 1080.0, 608.0));

        canvas_9_16.video_position_y = Some(0.0); // Top
        let rect_9_16_top = video_screen_rect(&canvas_9_16, Some((1920, 1080)), None);
        assert_eq!(rect_9_16_top, (0.0, 0.0, 1080.0, 608.0));

        canvas_9_16.video_position_y = Some(1.0); // Bottom
        let rect_9_16_bottom = video_screen_rect(&canvas_9_16, Some((1920, 1080)), None);
        assert_eq!(rect_9_16_bottom, (0.0, 1312.0, 1080.0, 608.0));

        // 1:1 square canvas (1080x1080) with 16:9 source (1920x1080) and 40px padding
        // Content area: 1000 x 1000. Source fit: 1000 x 562. Slack = 1000 - 562 = 438
        let mut canvas_1_1 = cursor::RenderCanvas {
            width: 1080,
            height: 1080,
            padding: 40,
            aspect_ratio: Some("1:1".into()),
            video_position_y: Some(0.5),
            ..Default::default()
        };
        let rect_1_1 = video_screen_rect(&canvas_1_1, Some((1920, 1080)), None);
        assert_eq!(rect_1_1, (40.0, 258.0, 1000.0, 562.0));

        canvas_1_1.video_position_y = Some(0.0); // Top
        let rect_1_1_top = video_screen_rect(&canvas_1_1, Some((1920, 1080)), None);
        assert_eq!(rect_1_1_top, (40.0, 40.0, 1000.0, 562.0));

        canvas_1_1.video_position_y = Some(1.0); // Bottom
        let rect_1_1_bottom = video_screen_rect(&canvas_1_1, Some((1920, 1080)), None);
        assert_eq!(rect_1_1_bottom, (40.0, 478.0, 1000.0, 562.0));

        // 5:4 canvas (1350x1080) with 16:9 source (1920x1080) and 0 padding
        // Source fit: 1350 x 758. Slack = 1080 - 758 = 322
        let mut canvas_5_4 = cursor::RenderCanvas {
            width: 1350,
            height: 1080,
            padding: 0,
            aspect_ratio: Some("5:4".into()),
            video_position_y: Some(0.5),
            ..Default::default()
        };
        let rect_5_4_center = video_screen_rect(&canvas_5_4, Some((1920, 1080)), None);
        assert_eq!(rect_5_4_center, (0.0, 160.0, 1350.0, 758.0));

        canvas_5_4.video_position_y = Some(0.0); // Top
        let rect_5_4_top = video_screen_rect(&canvas_5_4, Some((1920, 1080)), None);
        assert_eq!(rect_5_4_top, (0.0, 0.0, 1350.0, 758.0));

        canvas_5_4.video_position_y = Some(1.0); // Bottom
        let rect_5_4_bottom = video_screen_rect(&canvas_5_4, Some((1920, 1080)), None);
        assert_eq!(rect_5_4_bottom, (0.0, 322.0, 1350.0, 758.0));

        // 4:5 canvas (1080x1350) with 16:9 source (1920x1080) and 0 padding
        // Source fit: 1080 x 608. Slack = 1350 - 608 = 742
        let mut canvas_4_5 = cursor::RenderCanvas {
            width: 1080,
            height: 1350,
            padding: 0,
            aspect_ratio: Some("4:5".into()),
            video_position_y: Some(0.5),
            ..Default::default()
        };
        let rect_4_5_center = video_screen_rect(&canvas_4_5, Some((1920, 1080)), None);
        assert_eq!(rect_4_5_center, (0.0, 370.0, 1080.0, 608.0));

        canvas_4_5.video_position_y = Some(0.0); // Top
        let rect_4_5_top = video_screen_rect(&canvas_4_5, Some((1920, 1080)), None);
        assert_eq!(rect_4_5_top, (0.0, 0.0, 1080.0, 608.0));

        canvas_4_5.video_position_y = Some(1.0); // Bottom
        let rect_4_5_bottom = video_screen_rect(&canvas_4_5, Some((1920, 1080)), None);
        assert_eq!(rect_4_5_bottom, (0.0, 742.0, 1080.0, 608.0));

        // 16:9 canvas (1920x1080) with 16:9 source in side-by-side mode (76% screen width)
        let rect_sbs = video_screen_rect(
            &canvas_16_9,
            Some((1920, 1080)),
            Some(legacy_side_by_side_slot(&canvas_16_9)),
        );
        assert_eq!(rect_sbs.0, 0.0);
        assert_eq!(rect_sbs.2, 1458.0);
        assert_eq!(rect_sbs.3, 820.0);
        assert_eq!(rect_sbs.1, 130.0);
    }

    #[test]
    fn camera_corner_radius_prefers_the_plan_value() {
        // Plan px radius is authoritative — including a non-0.12 value, an
        // explicit zero (no floor), and a clamp at the frame half-extent.
        assert_eq!(camera_corner_radius(Some(10.0), 240.0, 240.0), 10.0);
        assert_eq!(camera_corner_radius(Some(0.0), 240.0, 240.0), 0.0);
        assert_eq!(camera_corner_radius(Some(500.0), 240.0, 240.0), 120.0);
        // Old plans keep the fraction with its 4px floor.
        assert_eq!(
            camera_corner_radius(None, 240.0, 240.0),
            (240.0_f32 * 0.12).max(4.0)
        );
        assert_eq!(camera_corner_radius(None, 20.0, 20.0), 4.0);

        // The mask takes the same decision: plan radius (non-0.12) drives the
        // ratio, a pose radius wins while the rect varies, and only plan-less
        // overlays see the floored fraction.
        let mut overlay = RenderPlanOverlay {
            shape: "rounded".into(),
            width: 240.0,
            height: 240.0,
            radius: Some(24.0),
            ..Default::default()
        };
        assert_eq!(camera_mask_radius(&[], false, &overlay, 240, 240), 24.0);
        overlay.radius = None;
        assert_eq!(
            camera_mask_radius(&[], false, &overlay, 240, 240),
            (240.0_f32 * 0.12).max(4.0)
        );
        overlay.radius = Some(0.0);
        assert_eq!(camera_mask_radius(&[], false, &overlay, 240, 240), 0.0);

        // The generated border changes when the plan radius changes…
        let plan_radius = generate_camera_border_png(
            240,
            240,
            "rounded",
            Some(10.0),
            4.0,
            Some("#ffffff"),
            Some(1.0),
            Some("solid"),
            None,
        )
        .expect("plan-radius border");
        let legacy = generate_camera_border_png(
            240,
            240,
            "rounded",
            None,
            4.0,
            Some("#ffffff"),
            Some(1.0),
            Some("solid"),
            None,
        )
        .expect("legacy border");
        assert_ne!(plan_radius, legacy);
        // …and a plan radius equal to the derived one is byte-identical.
        let matching = generate_camera_border_png(
            240,
            240,
            "rounded",
            Some(240.0 * 0.12),
            4.0,
            Some("#ffffff"),
            Some(1.0),
            Some("solid"),
            None,
        )
        .expect("matching border");
        assert_eq!(matching, legacy);

        // The shadow plate's rounded path follows the plan radius too.
        let shadow_plan = generate_camera_shadow_plate_png(
            1920,
            1080,
            100.0,
            100.0,
            240.0,
            240.0,
            "rounded",
            Some(10.0),
            Some("#000000"),
            Some(16.0),
            None,
            None,
        )
        .expect("plan-radius shadow");
        let shadow_legacy = generate_camera_shadow_plate_png(
            1920,
            1080,
            100.0,
            100.0,
            240.0,
            240.0,
            "rounded",
            None,
            Some("#000000"),
            Some(16.0),
            None,
            None,
        )
        .expect("legacy shadow");
        let plan_bytes = std::fs::read(&shadow_plan.0).expect("read plan shadow");
        let legacy_bytes = std::fs::read(&shadow_legacy.0).expect("read legacy shadow");
        assert_ne!(plan_bytes, legacy_bytes);
        let _ = std::fs::remove_file(&shadow_plan.0);
        let _ = std::fs::remove_file(&shadow_legacy.0);
    }

    /// ADR 023 fixture parity: `mode == "split"` cases from the TS resolver
    /// must mark the overlay side-by-side and fit the screen inside the
    /// emitted slot; every other mode must not.
    #[test]
    fn camera_frame_fixture_split_cases_drive_side_by_side() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../tooling/fixtures/camera-fixtures/camera-frame-resolve.json");
        let text = std::fs::read_to_string(&path).expect("read camera-frame fixture");
        let fixture: serde_json::Value = serde_json::from_str(&text).expect("parse fixture");
        let cases = fixture["cases"].as_array().expect("cases array");
        assert!(cases.len() >= 20);
        let mut split_cases = 0_usize;
        for case in cases {
            let name = case["name"].as_str().unwrap_or("?");
            let expected = &case["expected"];
            let mode = expected["mode"].as_str().unwrap_or("overlay");
            let canvas_json = &case["input"]["canvas"];
            let canvas = cursor::RenderCanvas {
                width: canvas_json["width"].as_u64().expect("canvas width") as u32,
                height: canvas_json["height"].as_u64().expect("canvas height") as u32,
                fps: 30,
                padding: canvas_json["padding"].as_f64().unwrap_or(0.0) as u32,
                aspect_ratio: canvas_json["aspectRatio"].as_str().map(String::from),
                ..Default::default()
            };
            let screen = &expected["screen"];
            let slot = RenderPlanScreenSlot {
                x: screen["x"].as_f64().expect("screen x"),
                y: screen["y"].as_f64().expect("screen y"),
                width: screen["width"].as_f64().expect("screen w"),
                height: screen["height"].as_f64().expect("screen h"),
            };
            let rect = &expected["rect"];
            let overlay = RenderPlanOverlay {
                x: rect["x"].as_f64().unwrap_or(0.0),
                y: rect["y"].as_f64().unwrap_or(0.0),
                width: rect["width"].as_f64().unwrap_or(1.0),
                height: rect["height"].as_f64().unwrap_or(1.0),
                mode: Some(mode.to_string()),
                screen: Some(slot),
                visible: true,
                ..Default::default()
            };
            if mode == "split" {
                split_cases += 1;
                assert!(
                    overlay_is_side_by_side(&overlay),
                    "split case {name} must flag side-by-side"
                );
                let source = case["input"]["source"].as_object().map(|source| {
                    (
                        source["width"].as_u64().expect("source w") as u32,
                        source["height"].as_u64().expect("source h") as u32,
                    )
                });
                let (x, y, w, h) = video_screen_rect(
                    &canvas,
                    source,
                    Some((slot.x, slot.y, slot.width, slot.height)),
                );
                // The fitted stream lies inside the emitted slot (±2 px for
                // the YUV even-rounding on each edge).
                assert!(
                    x >= slot.x - 2.0
                        && y >= slot.y - 2.0
                        && x + w <= slot.x + slot.width + 2.0
                        && y + h <= slot.y + slot.height + 2.0,
                    "split case {name}: fitted rect ({x},{y},{w},{h}) escapes slot {slot:?}"
                );
            } else {
                assert!(
                    !overlay_is_side_by_side(&overlay),
                    "non-split case {name} must not flag side-by-side"
                );
            }
        }
        assert!(
            split_cases >= 4,
            "expected several split cases, got {split_cases}"
        );
    }

    #[test]
    fn background_plate_skips_only_for_provably_full_bleed_renders() {
        // Camera-defaults render: 1280x720 source at padding 0 on a 1280x720
        // canvas — the video covers every pixel, so even a gradient
        // background plate is invisible.
        let canvas = cursor::RenderCanvas {
            width: 1280,
            height: 720,
            fps: 30,
            background: "linear-gradient(135deg, #10b981, #3b82f6)".into(),
            ..Default::default()
        };
        let mut plan = valid_plan();
        plan.gaps.clear();
        assert!(background_plate_unneeded(
            &plan,
            &canvas,
            (0.0, 0.0, 1280.0, 720.0),
            false,
            false,
        ));

        // Letterboxed fits leave background visible.
        assert!(!background_plate_unneeded(
            &plan,
            &canvas,
            (0.0, 10.0, 1280.0, 700.0),
            false,
            false,
        ));
        // Mid-timeline gaps reveal the background.
        let mut gapped = plan.clone();
        gapped.gaps.push(RenderPlanGap {
            start_ms: 1_000,
            end_ms: 2_000,
        });
        assert!(!background_plate_unneeded(
            &gapped,
            &canvas,
            (0.0, 0.0, 1280.0, 720.0),
            false,
            false,
        ));
        // Rounded corners, shadows, dim/blur, and moving layouts can all
        // expose background pixels even at a full-canvas rect.
        for (radius, shadow, dim, sbs, varies) in [
            (24, false, 0.0, false, false),
            (0, true, 0.0, false, false),
            (0, false, 0.2, false, false),
            (0, false, 0.0, true, false),
            (0, false, 0.0, false, true),
        ] {
            let mut cornered = canvas.clone();
            cornered.border_radius = radius;
            cornered.shadow = shadow;
            cornered.background_dim = (dim > 0.0).then_some(dim);
            assert!(
                !background_plate_unneeded(
                    &plan,
                    &cornered,
                    (0.0, 0.0, 1280.0, 720.0),
                    sbs,
                    varies,
                ),
                "radius={radius} shadow={shadow} dim={dim} sbs={sbs} varies={varies} must keep the plate"
            );
        }
    }

    /// Regression: deleting a middle camera piece must not leave a static
    /// camera slot in the export. Preview expands the screen over the freed
    /// area for that window only; the export has to do the same — screen at
    /// the full-area rect inside the gap, side-by-side elsewhere.
    #[test]
    fn test_side_by_side_camera_gap_expands_screen_in_gap() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-sbs-gap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let screen_path = temp_dir.join("screen.mp4");
        let camera_path = temp_dir.join("camera.mp4");
        let out_path = temp_dir.join("out_sbs_gap.mp4");

        for (args, path) in [
            (
                vec!["testsrc2=size=1280x720:rate=24:duration=6".to_string()],
                &screen_path,
            ),
            (
                vec!["testsrc=size=640x960:rate=24:duration=6".to_string()],
                &camera_path,
            ),
        ] {
            let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
                .args(["-y", "-f", "lavfi", "-i"])
                .args(&args)
                .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
                .arg(path)
                .status()
                .unwrap();
            assert!(status.success(), "generate test media");
        }

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-screen".to_string(), screen_path);
        asset_paths.insert("asset-camera".to_string(), camera_path);

        // Camera present [0,2s) and [4,6s) — the [2,4s) window is the user's
        // deleted piece. Geometry mirrors the side-by-side preset for a
        // 1280x720 canvas with 40px padding (76% screen + 2% gap).
        let overlay = |source_in, source_out, out_start, out_end| RenderPlanOverlay {
            asset_id: "asset-camera".into(),
            id: None,
            radius: None,
            fit: None,
            role: None,
            keyframes: Vec::new(),
            stream_index: Some(0),
            source_in_ms: source_in,
            source_out_ms: source_out,
            output_start_ms: out_start,
            output_end_ms: out_end,
            speed: 1.0,
            x: 976.0,
            y: 175.0,
            width: 264.0,
            height: 370.0,
            crop: None,
            opacity: 1.0,
            visible: true,
            shape: "rectangle".into(),
            border_width: Some(0.0),
            border_color: None,
            border_opacity: None,
            border_style: None,
            border_gradient: None,
            shadow_enabled: Some(false),
            shadow_color: None,
            shadow_blur: None,
            shadow_offset_x: None,
            shadow_offset_y: None,
            preset: Some("side-by-side".into()),
            ..Default::default()
        };

        let plan = RenderPlan {
            screen_framing: None,
            project_id: "test-sbs-gap".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 6000,
            segments: vec![RenderSegment {
                asset_id: "asset-screen".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 6000,
                output_start_ms: 0,
                output_end_ms: 6000,
                source_width: Some(1280),
                source_height: Some(720),
            }],
            gaps: Vec::new(),
            overlays: vec![overlay(0, 2000, 0, 2000), overlay(4000, 6000, 4000, 6000)],
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "embed".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 1280,
                height: 720,
                fps: 24,
                padding: 40,
                background: "#ff0000".into(),
                ..Default::default()
            }),
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "auto".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };

        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            "test-sbs-gap",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(
            res.is_ok(),
            "side-by-side gap render failed: {:?}",
            res.err()
        );
        assert!(out_path.is_file());

        let frame_at = |at_s: &str| -> Vec<u8> {
            let output = crate::process::create_command(&*ffmpeg.to_string_lossy())
                .args(["-y", "-ss", at_s, "-i"])
                .arg(&out_path)
                .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
                .output()
                .unwrap();
            assert!(output.status.success(), "extract frame at {at_s}");
            assert_eq!(output.stdout.len(), 1280 * 720 * 3);
            output.stdout
        };
        let px = |frame: &[u8], x: usize, y: usize| -> (u8, u8, u8) {
            let i = (y * 1280 + x) * 3;
            (frame[i], frame[i + 1], frame[i + 2])
        };
        let is_red_bg = |(r, g, b): (u8, u8, u8)| r > 200 && g < 70 && b < 70;

        let sbs_frame = frame_at("1");
        // Inside a side-by-side window the strip between the screen's right
        // edge (~952px) and the camera slot (~976px) stays background.
        assert!(
            is_red_bg(px(&sbs_frame, 962, 360)),
            "background strip between screen and camera expected during side-by-side"
        );

        let gap_frame = frame_at("3");
        // The deleted window: the former camera slot must now show video, not
        // the frozen-looking empty background the buggy export produced.
        assert!(
            !is_red_bg(px(&gap_frame, 1100, 360)),
            "screen video should cover the former camera slot during the gap"
        );
        assert!(
            !is_red_bg(px(&gap_frame, 962, 360)),
            "screen video should also cover the inter-slot strip during the gap"
        );

        // After the gap the side-by-side layout is restored.
        let after_frame = frame_at("5");
        assert!(
            is_red_bg(px(&after_frame, 962, 360)),
            "side-by-side layout should be restored after the gap"
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_validate_canvas_aspect_ratio_and_video_position_y() {
        let mut canvas = cursor::RenderCanvas {
            width: 1920,
            height: 1080,
            fps: 30,
            ..Default::default()
        };
        for valid_ratio in &["16:9", "9:16", "1:1", "5:4", "4:5"] {
            canvas.aspect_ratio = Some((*valid_ratio).into());
            assert!(validate_canvas(&canvas).is_ok());
        }

        canvas.aspect_ratio = Some("4:3".into());
        assert!(validate_canvas(&canvas).is_err());
        canvas.aspect_ratio = Some("21:9".into());
        assert!(validate_canvas(&canvas).is_err());
        canvas.aspect_ratio = Some("custom".into());
        assert!(validate_canvas(&canvas).is_err());
        canvas.aspect_ratio = Some("16:9".into());

        canvas.video_position_y = Some(0.0);
        assert!(validate_canvas(&canvas).is_ok());
        canvas.video_position_y = Some(0.5);
        assert!(validate_canvas(&canvas).is_ok());
        canvas.video_position_y = Some(1.0);
        assert!(validate_canvas(&canvas).is_ok());

        canvas.video_position_y = Some(-0.1);
        assert!(validate_canvas(&canvas).is_err());
        canvas.video_position_y = Some(1.05);
        assert!(validate_canvas(&canvas).is_err());
        canvas.video_position_y = Some(f64::NAN);
        assert!(validate_canvas(&canvas).is_err());
    }

    #[test]
    fn test_validate_canvas_screen_framing() {
        let mut canvas = cursor::RenderCanvas {
            width: 1920,
            height: 1080,
            fps: 30,
            ..Default::default()
        };
        assert!(validate_canvas(&canvas).is_ok());
        for mode in &["auto", "on", "off"] {
            canvas.screen_framing = Some(cursor::RenderScreenFramingSettings {
                mode: (*mode).into(),
                intensity: 1.5,
            });
            assert!(validate_canvas(&canvas).is_ok());
        }
        canvas.screen_framing = Some(cursor::RenderScreenFramingSettings {
            mode: "always".into(),
            intensity: 1.5,
        });
        assert!(validate_canvas(&canvas).is_err());
        for intensity in [0.5, 2.5, f64::NAN] {
            canvas.screen_framing = Some(cursor::RenderScreenFramingSettings {
                mode: "auto".into(),
                intensity,
            });
            assert!(validate_canvas(&canvas).is_err());
        }
    }

    #[test]
    fn test_validate_canvas_blur_and_dim() {
        let mut canvas = cursor::RenderCanvas {
            width: 1920,
            height: 1080,
            fps: 30,
            ..Default::default()
        };
        assert!(validate_canvas(&canvas).is_ok());

        canvas.background_blur = Some(24.0);
        canvas.background_dim = Some(0.35);
        assert!(validate_canvas(&canvas).is_ok());

        canvas.background_blur = Some(-5.0);
        assert!(validate_canvas(&canvas).is_err());

        canvas.background_blur = Some(250.0);
        assert!(validate_canvas(&canvas).is_err());

        canvas.background_blur = Some(20.0);
        canvas.background_dim = Some(1.5);
        assert!(validate_canvas(&canvas).is_err());
    }

    #[test]
    fn test_mask_generation_and_alphamerge() {
        // Rounded rectangle mask generation generates non-empty valid PNG bytes
        let mask_png = cursor::generate_rounded_rect_mask_png(1920, 1080, 24.0);
        assert!(mask_png.is_ok());
        let png_bytes = mask_png.unwrap();
        assert!(!png_bytes.is_empty());
        assert_eq!(&png_bytes[0..8], b"\x89PNG\r\n\x1a\n");

        // Circle mask generation generates non-empty valid PNG bytes
        let circle_png = cursor::generate_circle_mask_png(300, 300);
        assert!(circle_png.is_ok());
        let circle_bytes = circle_png.unwrap();
        assert!(!circle_bytes.is_empty());
        assert_eq!(&circle_bytes[0..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn test_generate_ffmetadata_and_escaping() {
        let chapters = vec![
            RenderPlanChapter {
                id: "c1".into(),
                title: "Intro = Section; #1 \\ Test".into(),
                start_ms: 0,
                end_ms: 5000,
            },
            RenderPlanChapter {
                id: "c2".into(),
                title: "Part 2\nDetails".into(),
                start_ms: 5000,
                end_ms: 15000,
            },
        ];
        let meta = generate_ffmetadata("My Project #1", &chapters);
        assert!(meta.starts_with(";FFMETADATA1\n"));
        assert!(meta.contains("title=My Project \\#1"));
        assert!(meta.contains("[CHAPTER]"));
        assert!(meta.contains("START=0\nEND=5000\ntitle=Intro \\= Section\\; \\#1 \\\\ Test"));
        assert!(meta.contains("START=5000\nEND=15000\ntitle=Part 2\\\nDetails"));
    }

    #[test]
    fn test_generate_youtube_chapters() {
        let chapters = vec![
            RenderPlanChapter {
                id: "c1".into(),
                title: "Intro".into(),
                start_ms: 0,
                end_ms: 75000,
            },
            RenderPlanChapter {
                id: "c2".into(),
                title: "Feature Demo".into(),
                start_ms: 75000,
                end_ms: 180000,
            },
        ];
        let yt = generate_youtube_chapters(&chapters);
        assert_eq!(yt, "00:00 Intro\n01:15 Feature Demo");

        let long_chapters = vec![
            RenderPlanChapter {
                id: "c1".into(),
                title: "Start".into(),
                start_ms: 0,
                end_ms: 3600000,
            },
            RenderPlanChapter {
                id: "c2".into(),
                title: "One hour in".into(),
                start_ms: 3725000,
                end_ms: 4000000,
            },
        ];
        let long_yt = generate_youtube_chapters(&long_chapters);
        assert_eq!(long_yt, "00:00:00 Start\n01:02:05 One hour in");
    }

    #[test]
    fn test_validate_plan_with_chapters() {
        let mut plan = valid_plan();
        plan.chapters = vec![
            RenderPlanChapter {
                id: "c1".into(),
                title: "Intro".into(),
                start_ms: 0,
                end_ms: 1500,
            },
            RenderPlanChapter {
                id: "c2".into(),
                title: "Outro".into(),
                start_ms: 1500,
                end_ms: 3000,
            },
        ];
        assert!(plan.validate().is_ok());

        // Invalid: end_ms > duration_ms
        plan.chapters[1].end_ms = 4000;
        assert!(plan.validate().is_err());

        // Invalid: start_ms >= end_ms
        plan.chapters[1].start_ms = 4000;
        plan.chapters[1].end_ms = 3000;
        assert!(plan.validate().is_err());
    }

    #[test]
    fn test_capped_output_dimensions() {
        let cap = Some(ExportOutputCap::FULL_HD);

        // 4K / 1440p 16:9 canvases fit exactly inside 1080p
        assert_eq!(capped_output_dimensions(3840, 2160, cap), (1920, 1080));
        assert_eq!(capped_output_dimensions(2560, 1440, cap), (1920, 1080));
        // Vertical canvases keep their aspect ratio
        assert_eq!(capped_output_dimensions(1080, 1920, cap), (608, 1080));
        // Odd source dims round to even encoder-safe values
        let (w, h) = capped_output_dimensions(2555, 1438, cap);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        assert!(w <= 1920 && h <= 1080);
        // Already-inside sizes pass through untouched, and no cap is a no-op
        assert_eq!(capped_output_dimensions(1920, 1080, cap), (1920, 1080));
        assert_eq!(capped_output_dimensions(3840, 2160, None), (3840, 2160));
    }

    #[test]
    fn resolution_tiers_scale_down_but_never_up() {
        // A 1080p canvas offers 720p; 1080p is identity and larger tiers clamp.
        assert_eq!(
            export_output_dimensions(1920, 1080, &settings_with("720p", "project"), None),
            (1280, 720)
        );
        assert_eq!(
            export_output_dimensions(1920, 1080, &settings_with("1080p", "project"), None),
            (1920, 1080)
        );
        assert_eq!(
            export_output_dimensions(1920, 1080, &settings_with("1440p", "project"), None),
            (1920, 1080)
        );
        assert_eq!(
            export_output_dimensions(1920, 1080, &settings_with("2160p", "project"), None),
            (1920, 1080)
        );
        // Vertical canvases keep their aspect ratio (720p = 720 short edge).
        assert_eq!(
            export_output_dimensions(1080, 1920, &settings_with("720p", "project"), None),
            (720, 1280)
        );
        // The license cap still applies to the tiered raster.
        assert_eq!(
            export_output_dimensions(
                3840,
                2160,
                &settings_with("2160p", "project"),
                Some(ExportOutputCap::FULL_HD)
            ),
            (1920, 1080)
        );
        // Animated containers keep the canvas raster — their preset scales it.
        let mut gif = settings_with("720p", "project");
        gif.container = "gif".into();
        assert_eq!(
            export_output_dimensions(1920, 1080, &gif, None),
            (1920, 1080)
        );
    }

    #[test]
    fn frame_rate_tiers_regrid_the_canvas() {
        let mut plan = valid_plan();
        assert_eq!(plan.canvas.as_ref().expect("canvas").fps, 30);
        apply_output_frame_rate(&mut plan, &settings_with("canvas", "60"));
        assert_eq!(plan.canvas.as_ref().expect("canvas").fps, 60);
        apply_output_frame_rate(&mut plan, &settings_with("canvas", "24"));
        assert_eq!(plan.canvas.as_ref().expect("canvas").fps, 24);
        // `project` keeps whatever grid the plan already has.
        apply_output_frame_rate(&mut plan, &settings_with("canvas", "project"));
        assert_eq!(plan.canvas.as_ref().expect("canvas").fps, 24);

        // Animated exports keep their preset rate.
        let mut gif = settings_with("canvas", "60");
        gif.container = "gif".into();
        let mut gif_plan = valid_plan();
        apply_output_frame_rate(&mut gif_plan, &gif);
        assert_eq!(gif_plan.canvas.as_ref().expect("canvas").fps, 30);
    }

    #[test]
    fn chunk_intermediates_follow_the_delivery_codec() {
        let mp4 = settings_with("canvas", "project");
        assert_eq!(chunk_intermediate(&mp4), ("ts", "mpegts"));

        let mut prores = mp4.clone();
        prores.codec = "prores".into();
        prores.container = "mov".into();
        assert_eq!(chunk_intermediate(&prores), ("mov", "mov"));
    }

    #[test]
    fn prores_settings_require_a_mov_container() {
        let plan = valid_plan();
        let mut prores = settings_with("canvas", "project");
        prores.codec = "prores".into();
        prores.container = "mov".into();
        assert!(validate_export_settings(&prores, &plan).is_ok());

        let mut bad_profile = prores.clone();
        bad_profile.prores_profile = "ultra".into();
        assert!(validate_export_settings(&bad_profile, &plan).is_err());

        let mut wrong_container = prores.clone();
        wrong_container.container = "mp4".into();
        assert!(validate_export_settings(&wrong_container, &plan).is_err());

        let mut mov_h264 = settings_with("canvas", "project");
        mov_h264.container = "mov".into();
        assert!(validate_export_settings(&mov_h264, &plan).is_err());
    }

    #[test]
    fn prores_delivery_uses_pcm_audio_and_mov_flags() {
        let mut prores = settings_with("canvas", "project");
        prores.codec = "prores".into();
        prores.container = "mov".into();
        assert_eq!(export_audio_args(&prores), vec!["-c:a", "pcm_s16le"]);
        assert_eq!(export_movflags(&prores), "+faststart+write_colr");
        assert_eq!(export_forced_muxer(&prores), Some("mov"));

        let mp4 = settings_with("canvas", "project");
        assert_eq!(export_audio_args(&mp4), vec!["-c:a", "aac", "-b:a", "128k"]);
        assert_eq!(export_movflags(&mp4), "+faststart");
        assert_eq!(export_forced_muxer(&mp4), None);
    }

    #[test]
    fn prores_disk_estimate_scales_with_the_profile() {
        let mut plan = valid_plan();
        plan.duration_ms = 60_000;
        let mp4 = settings_with("canvas", "project");
        let mut hq = mp4.clone();
        hq.codec = "prores".into();
        hq.container = "mov".into();
        let mut proxy = hq.clone();
        proxy.prores_profile = "proxy".into();

        let hq_bytes = estimate_export_bytes(&plan, &hq, 0.01);
        let proxy_bytes = estimate_export_bytes(&plan, &proxy, 0.01);
        let mp4_bytes = estimate_export_bytes(&plan, &mp4, 0.01);
        // HQ ≈ 3.5 bpp, proxy ≈ 0.9 bpp, and both dwarf a compressed MP4 bound.
        assert!(hq_bytes > proxy_bytes);
        assert!(proxy_bytes > mp4_bytes);
    }

    #[test]
    fn frame_spans_use_cumulative_rounding_at_any_grid() {
        // Segment edges round on the cumulative timeline, so re-gridding a
        // cut-heavy plan can never accumulate per-segment drift.
        assert_eq!(output_frame_index(1000.0 / 3.0, 24.0), 8);
        assert_eq!(output_frame_index(2000.0 / 3.0, 24.0), 16);
        assert_eq!(output_frame_index(1000.0, 24.0), 24);
        assert_eq!(output_frame_index(500.0, 24.0), 12);
        assert_eq!(output_frame_index(1000.0, 60.0), 60);
        assert_eq!(output_frame_index(1000.0 / 3.0, 60.0), 20);
    }

    #[test]
    fn test_validate_export_settings_chapter_modes() {
        let plan = valid_plan();
        for mode in ["embed", "sidecar", "both", "none"] {
            let mut p = plan.clone();
            p.chapter_mode = mode.into();
            let settings = ExportSettings {
                preset: "default-mp4".into(),
                codec: "h264".into(),
                encoder: "auto".into(),
                container: "mp4".into(),
                resolution: "canvas".into(),
                frame_rate: "project".into(),
                prores_profile: "hq".into(),
                caption_mode: "burn-in".into(),
                chapter_mode: mode.into(),
                range: None,
                keystroke_overlay: None,
                renderer: "auto".into(),
            };
            assert!(validate_export_settings(&settings, &p).is_ok());
        }

        let mut p = plan.clone();
        p.chapter_mode = "embed".into();
        let settings = ExportSettings {
            preset: "default-mp4".into(),
            codec: "h264".into(),
            encoder: "auto".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "invalid_mode".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };
        assert!(validate_export_settings(&settings, &p).is_err());
    }

    #[test]
    fn test_validate_export_settings_gif() {
        let plan = valid_plan();
        for preset in ["gif-balanced", "gif-high-quality", "gif-fast"] {
            let mut p = plan.clone();
            p.chapter_mode = "none".into();
            let settings = ExportSettings {
                preset: preset.into(),
                codec: "gif".into(),
                encoder: "auto".into(),
                container: "gif".into(),
                resolution: "canvas".into(),
                frame_rate: "project".into(),
                prores_profile: "hq".into(),
                caption_mode: "burn-in".into(),
                chapter_mode: "none".into(),
                range: None,
                keystroke_overlay: None,
                renderer: "auto".into(),
            };
            assert!(validate_export_settings(&settings, &p).is_ok());
        }

        // GIF gracefully handles embed chapter mode without failing validation
        let mut p = plan.clone();
        p.chapter_mode = "none".into();
        let settings = ExportSettings {
            preset: "gif-balanced".into(),
            codec: "gif".into(),
            encoder: "auto".into(),
            container: "gif".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };
        assert!(validate_export_settings(&settings, &p).is_ok());

        // GIF can use sidecar chapter mode
        let mut p_sidecar = plan.clone();
        p_sidecar.chapter_mode = "sidecar".into();
        let settings_sidecar = ExportSettings {
            preset: "gif-balanced".into(),
            codec: "gif".into(),
            encoder: "auto".into(),
            container: "gif".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "sidecar".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };
        assert!(validate_export_settings(&settings_sidecar, &p_sidecar).is_ok());
    }

    #[test]
    fn test_validate_export_settings_webp() {
        let plan = valid_plan();
        for preset in [
            "webp-balanced",
            "webp-high-quality",
            "webp-fast",
            "webp-lossless",
        ] {
            let mut p = plan.clone();
            p.chapter_mode = "none".into();
            let settings = ExportSettings {
                preset: preset.into(),
                codec: "webp".into(),
                encoder: "auto".into(),
                container: "webp".into(),
                resolution: "canvas".into(),
                frame_rate: "project".into(),
                prores_profile: "hq".into(),
                caption_mode: "burn-in".into(),
                chapter_mode: "none".into(),
                range: None,
                keystroke_overlay: None,
                renderer: "auto".into(),
            };
            assert!(validate_export_settings(&settings, &p).is_ok());
        }

        // WebP gracefully handles embed chapter mode without failing validation
        let mut p = plan.clone();
        p.chapter_mode = "none".into();
        let settings = ExportSettings {
            preset: "webp-balanced".into(),
            codec: "webp".into(),
            encoder: "auto".into(),
            container: "webp".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };
        assert!(validate_export_settings(&settings, &p).is_ok());

        // WebP can use sidecar chapter mode
        let mut p_sidecar = plan.clone();
        p_sidecar.chapter_mode = "sidecar".into();
        let settings_sidecar = ExportSettings {
            preset: "webp-balanced".into(),
            codec: "webp".into(),
            encoder: "auto".into(),
            container: "webp".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "sidecar".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };
        assert!(validate_export_settings(&settings_sidecar, &p_sidecar).is_ok());
    }

    #[test]
    fn test_validate_export_settings_gif_duration_cap() {
        let mut plan = valid_plan();
        plan.chapter_mode = "none".into();
        let gif_settings = ExportSettings {
            preset: "gif-balanced".into(),
            codec: "gif".into(),
            encoder: "auto".into(),
            container: "gif".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "none".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };
        plan.duration_ms = 60_000;
        assert!(validate_export_settings(&gif_settings, &plan).is_ok());
        plan.duration_ms = 60_001;
        assert!(validate_export_settings(&gif_settings, &plan).is_err());
        // The cap only applies to GIF — a long mp4 is unaffected.
        let mp4_settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "auto".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };
        plan.duration_ms = 120_000;
        plan.chapter_mode = "embed".into();
        assert!(validate_export_settings(&mp4_settings, &plan).is_ok());
    }

    #[test]
    fn estimate_export_bytes_counts_pixels_and_audio() {
        let mut plan = valid_plan();
        plan.duration_ms = 60_000;
        let settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "auto".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };
        // 1920*1080*30 * 0.01 bpp * 60 s / 8 + 128k/8 * 60 s.
        let expected = (1920.0 * 1080.0 * 30.0 * 0.01 * 60.0 / 8.0 + 128_000.0 / 8.0 * 60.0) as u64;
        assert_eq!(estimate_export_bytes(&plan, &settings, 0.01), expected);
        // Animations mux no audio.
        let gif_settings = ExportSettings {
            preset: "gif-balanced".into(),
            container: "gif".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            keystroke_overlay: None,
            ..settings
        };
        let video_only = (1920.0 * 1080.0 * 30.0 * 0.01 * 60.0 / 8.0) as u64;
        assert_eq!(
            estimate_export_bytes(&plan, &gif_settings, 0.01),
            video_only
        );
    }

    #[test]
    fn is_disk_full_diagnostic_matches_ffmpeg_phrasings() {
        assert!(is_disk_full_diagnostic(
            "av_interleaved_write_frame(): No space left on device"
        ));
        assert!(is_disk_full_diagnostic(
            "Error writing trailer: Not enough space on the disk"
        ));
        assert!(is_disk_full_diagnostic("write failed: DISK FULL"));
        assert!(!is_disk_full_diagnostic("Invalid argument"));
        assert!(!is_disk_full_diagnostic("Conversion failed!"));
    }

    #[test]
    fn sweep_stale_temp_files_removes_only_old_prefixed_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stale = dir.path().join("recordforge_chunks_abcd");
        let fresh = dir.path().join("rf-mask-xyz.png");
        let other = dir.path().join("unrelated-old-file.txt");
        std::fs::write(&stale, b"x").expect("write");
        std::fs::write(&fresh, b"x").expect("write");
        std::fs::write(&other, b"x").expect("write");
        let two_hours_ago = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
        for path in [&stale, &other] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .expect("open")
                .set_modified(two_hours_ago)
                .expect("mtime");
        }

        assert_eq!(
            sweep_stale_temp_files(dir.path(), Duration::from_secs(60 * 60)),
            1
        );
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(other.exists());
    }

    #[test]
    fn sweep_stale_temp_files_removes_prefixed_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stale_dir = dir.path().join("recordforge_chunks_0123");
        std::fs::create_dir_all(&stale_dir).expect("mkdir");
        std::fs::write(stale_dir.join("chunk_00000.ts"), b"x").expect("write");
        assert_eq!(sweep_stale_temp_files(dir.path(), Duration::ZERO), 1);
        assert!(!stale_dir.exists());
    }

    #[test]
    fn test_temp_mask_file_cleanup() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let mask_path = temp_dir.path().join("rf-mask-test.png");

        std::fs::write(&mask_path, b"test-mask-data").expect("write temp mask file");
        assert!(mask_path.exists());

        {
            let _guard = TempMaskFile(mask_path.clone());
            assert!(mask_path.exists());
        }
        // Guard drop should remove the temp file
        assert!(!mask_path.exists());
    }

    #[test]
    fn test_zoompan_expressions_compactness_for_many_segments() {
        let mut zoom_segments = Vec::new();
        for i in 0..30 {
            zoom_segments.push(RenderPlanZoomSegment {
                style: None,
                loupe: None,
                id: format!("zoom-{i}"),
                start_ms: i * 2000,
                end_ms: i * 2000 + 1500,
                target: RenderCropFloat {
                    x: 100.0 + (i as f64 * 10.0),
                    y: 100.0 + (i as f64 * 5.0),
                    width: 960.0,
                    height: 540.0,
                },
                scale: 1.5,
                easing: "smooth".into(),
                transition_in_ms: 300,
                transition_out_ms: 300,
                enabled: true,
                mode: "auto".into(),
                source: "click".into(),
                preset: "product-demo".into(),
                follow_deadzone_percent: None,
                follow_smoothing_alpha: None,
                label: None,
                from_target: None,
                from_scale: None,
                keyframes: None,
                motion_plan: None,
            });
        }
        let plan = RenderPlan {
            screen_framing: None,
            zoom_segments,
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
            ..valid_plan()
        };
        let canvas = cursor::RenderCanvas {
            width: 1920,
            height: 1080,
            fps: 30,
            ..Default::default()
        };

        let (z_expr, x_expr, y_expr) = build_zoompan_expressions(&plan, &canvas, 1920.0, 1080.0);

        let total_filter_len = z_expr.len() + x_expr.len() + y_expr.len();
        // Ensure that 30 dynamic zoom segments total well under the Windows
        // 32,767 char limit.
        assert!(
            total_filter_len < 30_000,
            "Total zoompan expressions length ({total_filter_len}) must be well below 30KB"
        );
    }

    #[test]
    fn test_zoompan_motion_plan_keeps_all_adaptive_segments() {
        let motion_segments = (0..32)
            .map(|index| {
                let start = index as f64 * 20.0;
                let end = (index + 1) as f64 * 20.0;
                RenderPlanZoomMotionSegment {
                    start_ms: index * 100,
                    end_ms: (index + 1) * 100,
                    start: RenderPlanZoomMotionPoint { x: start, y: start },
                    control1: RenderPlanZoomMotionPoint {
                        x: start + 5.0,
                        y: start + 2.0,
                    },
                    control2: RenderPlanZoomMotionPoint {
                        x: end - 5.0,
                        y: end - 2.0,
                    },
                    end: RenderPlanZoomMotionPoint { x: end, y: end },
                }
            })
            .collect();
        let plan = RenderPlan {
            screen_framing: None,
            zoom_segments: vec![RenderPlanZoomSegment {
                style: None,
                loupe: None,
                id: "zoom-motion-plan".into(),
                start_ms: 0,
                end_ms: 3_200,
                target: RenderCropFloat {
                    x: 0.0,
                    y: 0.0,
                    width: 960.0,
                    height: 540.0,
                },
                scale: 2.0,
                easing: "linear".into(),
                transition_in_ms: 0,
                transition_out_ms: 0,
                enabled: true,
                mode: "follow-cursor".into(),
                source: "auto".into(),
                preset: "product-demo".into(),
                follow_deadzone_percent: None,
                follow_smoothing_alpha: None,
                label: None,
                from_target: None,
                from_scale: None,
                keyframes: None,
                motion_plan: Some(RenderPlanZoomMotionPlan {
                    version: 1,
                    kind: "cubic-bezier".into(),
                    segments: motion_segments,
                }),
            }],
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
            ..valid_plan()
        };
        let canvas = cursor::RenderCanvas {
            width: 1920,
            height: 1080,
            fps: 30,
            ..Default::default()
        };

        let (_, x_expr, y_expr) = build_zoompan_expressions(&plan, &canvas, 1920.0, 1080.0);

        assert_eq!(x_expr.matches("gte(it,").count(), 32);
        assert_eq!(y_expr.matches("gte(it,").count(), 32);
        assert!(x_expr.contains("lt(it,0.1)"));
    }

    #[test]
    fn test_zoompan_with_dense_keyframes_renders_successfully() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-zoom-dense-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let screen_path = temp_dir.join("screen.mp4");
        let out_path = temp_dir.join("out_zoom_dense.mp4");

        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=640x480:rate=10",
                "-t",
                "2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&screen_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate screen test video");

        let mut keyframes = Vec::new();
        for i in 0..100 {
            keyframes.push(RenderPlanZoomKeyframe {
                time_ms: i * 20,
                target: RenderCropFloat {
                    x: 50.0 + (i as f64 * 2.0),
                    y: 50.0 + (i as f64 * 1.5),
                    width: 320.0,
                    height: 240.0,
                },
            });
        }

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-screen".to_string(), screen_path);

        let plan = RenderPlan {
            screen_framing: None,
            project_id: "test-zoom-dense-project".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 2000,
            segments: vec![RenderSegment {
                asset_id: "asset-screen".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 2000,
                output_start_ms: 0,
                output_end_ms: 2000,
                source_width: Some(640),
                source_height: Some(480),
            }],
            gaps: Vec::new(),
            overlays: Vec::new(),
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "embed".into(),
            masks: Vec::new(),
            zoom_segments: vec![RenderPlanZoomSegment {
                style: None,
                loupe: None,
                id: "zoom-dense-1".into(),
                start_ms: 200,
                end_ms: 1800,
                target: RenderCropFloat {
                    x: 100.0,
                    y: 100.0,
                    width: 320.0,
                    height: 240.0,
                },
                scale: 1.5,
                easing: "smooth".into(),
                transition_in_ms: 200,
                transition_out_ms: 200,
                enabled: true,
                mode: "follow-cursor".into(),
                source: "auto".into(),
                preset: "product-demo".into(),
                follow_deadzone_percent: None,
                follow_smoothing_alpha: None,
                label: None,
                from_target: None,
                from_scale: None,
                keyframes: Some(keyframes),
                motion_plan: None,
            }],
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 640,
                height: 480,
                fps: 10,
                ..Default::default()
            }),
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "auto".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };

        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            "test-zoom-dense-project",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(
            res.is_ok(),
            "zoompan with dense keyframes failed: {:?}",
            res.err()
        );
        assert!(out_path.is_file(), "exported composition should exist");
    }

    #[test]
    fn test_render_timeline_composition_gif_end_to_end() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir = std::env::temp_dir().join(format!("rf-test-gif-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let screen_path = temp_dir.join("screen.mp4");
        let out_path = temp_dir.join("out_demo.gif");

        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=10",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&screen_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate screen test video");

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-screen".to_string(), screen_path);

        let plan = RenderPlan {
            screen_framing: None,
            project_id: "test-gif-project".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 1000,
            segments: vec![RenderSegment {
                asset_id: "asset-screen".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                source_width: Some(320),
                source_height: Some(240),
            }],
            gaps: Vec::new(),
            overlays: Vec::new(),
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "none".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 320,
                height: 240,
                fps: 10,
                ..Default::default()
            }),
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let settings = ExportSettings {
            preset: "gif-balanced".into(),
            codec: "gif".into(),
            encoder: "auto".into(),
            container: "gif".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "none".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };

        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            "test-gif-project",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(res.is_ok(), "render gif failed: {:?}", res.err());
        assert!(out_path.is_file(), "exported gif should exist");

        let validation = validate_export_output(
            &ffprobe,
            &out_path,
            &plan,
            &settings,
            res.expect("rendered").has_audio,
        );
        assert!(
            validation.is_ok(),
            "validate gif failed: {:?}",
            validation.err()
        );
    }

    #[test]
    fn test_render_timeline_composition_aspect_ratios_end_to_end() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-aspect-ratios-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let screen_path = temp_dir.join("screen_16_9.mp4");

        // Generate a 1-second 16:9 test video (320x180)
        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x180:rate=10",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&screen_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate 16:9 source test video");

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-screen".to_string(), screen_path);

        let test_cases = [
            ("9:16", 180, 320),
            ("1:1", 240, 240),
            ("5:4", 300, 240),
            ("4:5", 240, 300),
        ];

        for (ratio, w, h) in test_cases {
            let out_path = temp_dir.join(format!("out_{}.mp4", ratio.replace(':', "_")));
            let plan = RenderPlan {
                screen_framing: None,
                project_id: format!("test-ratio-{}", ratio),
                camera_layouts: Vec::new(),
                layer_order: Vec::new(),
                duration_ms: 500,
                segments: vec![RenderSegment {
                    asset_id: "asset-screen".into(),
                    stream_index: Some(0),
                    volume: None,
                    fade_in_ms: None,
                    fade_out_ms: None,
                    volume_keyframes: None,
                    audio_filter: None,
                    speed: 1.0,
                    source_in_ms: 0,
                    source_out_ms: 500,
                    output_start_ms: 0,
                    output_end_ms: 500,
                    source_width: Some(320),
                    source_height: Some(180),
                }],
                overlays: Vec::new(),
                zoom_segments: Vec::new(),
                cursor_effects: Vec::new(),
                overlay_render_plan: None,
                canvas: Some(cursor::RenderCanvas {
                    width: w,
                    height: h,
                    fps: 10,
                    aspect_ratio: Some(ratio.into()),
                    background: "#070b14".into(),
                    video_position_y: Some(0.5),
                    ..Default::default()
                }),
                audio: None,
                audio_tracks: None,
                annotations: Vec::new(),
                texts: Vec::new(),
                images: Vec::new(),
                masks: Vec::new(),
                gaps: Vec::new(),
                captions: Vec::new(),
                caption_mode: "burn-in".into(),
                chapters: Vec::new(),
                chapter_mode: "none".into(),
                keystrokes: Vec::new(),
                keystroke_platform: "unknown".into(),
            };

            let settings = ExportSettings {
                preset: "balanced".into(),
                codec: "h264".into(),
                encoder: "auto".into(),
                container: "mp4".into(),
                resolution: "canvas".into(),
                frame_rate: "project".into(),
                prores_profile: "hq".into(),
                caption_mode: "burn-in".into(),
                chapter_mode: "none".into(),
                range: None,
                keystroke_overlay: None,
                renderer: "auto".into(),
            };

            let res = render_timeline_composition(
                &ffmpeg.to_string_lossy(),
                &out_path,
                &plan,
                &plan.project_id,
                &asset_paths,
                &settings,
                encoding::ExportEncoder::Software,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                &|_| {},
                None,
                Some(&ffprobe),
            );
            assert!(
                res.is_ok(),
                "render aspect ratio {} failed: {:?}",
                ratio,
                res.err()
            );
            assert!(
                out_path.is_file(),
                "exported mp4 for {} should exist",
                ratio
            );

            let validation = validate_export_output(
                &ffprobe,
                &out_path,
                &plan,
                &settings,
                res.expect("rendered").has_audio,
            );
            assert!(
                validation.is_ok(),
                "validate mp4 for {} failed: {:?}",
                ratio,
                validation.err()
            );
        }

        // Also test non-16:9 with gradient background plate (tests resolution match & no infinite -loop 1 queue)
        {
            let out_path = temp_dir.join("out_9_16_gradient.mp4");
            let plan = RenderPlan {
                screen_framing: None,
                project_id: "test-ratio-9-16-gradient".into(),
                camera_layouts: Vec::new(),
                layer_order: Vec::new(),
                duration_ms: 500,
                segments: vec![RenderSegment {
                    asset_id: "asset-screen".into(),
                    stream_index: Some(0),
                    volume: None,
                    fade_in_ms: None,
                    fade_out_ms: None,
                    volume_keyframes: None,
                    audio_filter: None,
                    speed: 1.0,
                    source_in_ms: 0,
                    source_out_ms: 500,
                    output_start_ms: 0,
                    output_end_ms: 500,
                    source_width: Some(320),
                    source_height: Some(180),
                }],
                overlays: Vec::new(),
                zoom_segments: Vec::new(),
                cursor_effects: Vec::new(),
                overlay_render_plan: None,
                canvas: Some(cursor::RenderCanvas {
                    width: 180,
                    height: 320,
                    fps: 10,
                    aspect_ratio: Some("9:16".into()),
                    background: "linear-gradient(135deg, #1e1e2f 0%, #2a2a40 100%)".into(),
                    video_position_y: Some(0.5),
                    ..Default::default()
                }),
                audio: None,
                audio_tracks: None,
                annotations: Vec::new(),
                texts: Vec::new(),
                images: Vec::new(),
                masks: Vec::new(),
                gaps: Vec::new(),
                captions: Vec::new(),
                caption_mode: "burn-in".into(),
                chapters: Vec::new(),
                chapter_mode: "none".into(),
                keystrokes: Vec::new(),
                keystroke_platform: "unknown".into(),
            };

            let settings = ExportSettings {
                preset: "balanced".into(),
                codec: "h264".into(),
                encoder: "auto".into(),
                container: "mp4".into(),
                resolution: "canvas".into(),
                frame_rate: "project".into(),
                prores_profile: "hq".into(),
                caption_mode: "burn-in".into(),
                chapter_mode: "none".into(),
                range: None,
                keystroke_overlay: None,
                renderer: "auto".into(),
            };

            let res = render_timeline_composition(
                &ffmpeg.to_string_lossy(),
                &out_path,
                &plan,
                &plan.project_id,
                &asset_paths,
                &settings,
                encoding::ExportEncoder::Software,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                &|_| {},
                None,
                Some(&ffprobe),
            );
            assert!(
                res.is_ok(),
                "render aspect ratio 9:16 with gradient failed: {:?}",
                res.err()
            );
            assert!(
                out_path.is_file(),
                "exported mp4 for 9:16 gradient should exist"
            );
            let validation = validate_export_output(
                &ffprobe,
                &out_path,
                &plan,
                &settings,
                res.expect("rendered").has_audio,
            );
            assert!(
                validation.is_ok(),
                "validate mp4 for 9:16 gradient failed: {:?}",
                validation.err()
            );
        }

        // Also test non-16:9 with zoompan direct padding
        {
            let out_path = temp_dir.join("out_9_16_zoom.mp4");
            let plan = RenderPlan {
                screen_framing: None,
                project_id: "test-ratio-9-16-zoom".into(),
                camera_layouts: Vec::new(),
                layer_order: Vec::new(),
                duration_ms: 500,
                segments: vec![RenderSegment {
                    asset_id: "asset-screen".into(),
                    stream_index: Some(0),
                    volume: None,
                    fade_in_ms: None,
                    fade_out_ms: None,
                    volume_keyframes: None,
                    audio_filter: None,
                    speed: 1.0,
                    source_in_ms: 0,
                    source_out_ms: 500,
                    output_start_ms: 0,
                    output_end_ms: 500,
                    source_width: Some(320),
                    source_height: Some(180),
                }],
                overlays: Vec::new(),
                zoom_segments: vec![RenderPlanZoomSegment {
                    style: None,
                    loupe: None,
                    id: "zoom-1".into(),
                    start_ms: 0,
                    end_ms: 500,
                    target: RenderCropFloat {
                        x: 0.0,
                        y: 0.0,
                        width: 160.0,
                        height: 90.0,
                    },
                    scale: 1.5,
                    from_scale: None,
                    from_target: None,
                    transition_in_ms: 100,
                    transition_out_ms: 100,
                    easing: "ease-in-out".into(),
                    enabled: true,
                    mode: "fixed".into(),
                    source: "manual".into(),
                    preset: "custom".into(),
                    follow_deadzone_percent: None,
                    follow_smoothing_alpha: None,
                    label: None,
                    keyframes: None,
                    motion_plan: None,
                }],
                cursor_effects: Vec::new(),
                overlay_render_plan: None,
                canvas: Some(cursor::RenderCanvas {
                    width: 180,
                    height: 320,
                    fps: 10,
                    aspect_ratio: Some("9:16".into()),
                    background: "#070b14".into(),
                    video_position_y: Some(0.5),
                    ..Default::default()
                }),
                audio: None,
                audio_tracks: None,
                annotations: Vec::new(),
                texts: Vec::new(),
                images: Vec::new(),
                masks: Vec::new(),
                gaps: Vec::new(),
                captions: Vec::new(),
                caption_mode: "burn-in".into(),
                chapters: Vec::new(),
                chapter_mode: "none".into(),
                keystrokes: Vec::new(),
                keystroke_platform: "unknown".into(),
            };

            let settings = ExportSettings {
                preset: "balanced".into(),
                codec: "h264".into(),
                encoder: "auto".into(),
                container: "mp4".into(),
                resolution: "canvas".into(),
                frame_rate: "project".into(),
                prores_profile: "hq".into(),
                caption_mode: "burn-in".into(),
                chapter_mode: "none".into(),
                range: None,
                keystroke_overlay: None,
                renderer: "auto".into(),
            };

            let res = render_timeline_composition(
                &ffmpeg.to_string_lossy(),
                &out_path,
                &plan,
                &plan.project_id,
                &asset_paths,
                &settings,
                encoding::ExportEncoder::Software,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                &|_| {},
                None,
                Some(&ffprobe),
            );
            assert!(
                res.is_ok(),
                "render aspect ratio 9:16 with zoom failed: {:?}",
                res.err()
            );
            assert!(
                out_path.is_file(),
                "exported mp4 for 9:16 zoom should exist"
            );
            let validation = validate_export_output(
                &ffprobe,
                &out_path,
                &plan,
                &settings,
                res.expect("rendered").has_audio,
            );
            assert!(
                validation.is_ok(),
                "validate mp4 for 9:16 zoom failed: {:?}",
                validation.err()
            );
        }

        // Also test non-16:9 with canvas shadow and rounded border
        {
            let out_path = temp_dir.join("out_9_16_shadow_border.mp4");
            let plan = RenderPlan {
                screen_framing: None,
                project_id: "test-ratio-9-16-shadow-border".into(),
                camera_layouts: Vec::new(),
                layer_order: Vec::new(),
                duration_ms: 500,
                segments: vec![RenderSegment {
                    asset_id: "asset-screen".into(),
                    stream_index: Some(0),
                    volume: None,
                    fade_in_ms: None,
                    fade_out_ms: None,
                    volume_keyframes: None,
                    audio_filter: None,
                    speed: 1.0,
                    source_in_ms: 0,
                    source_out_ms: 500,
                    output_start_ms: 0,
                    output_end_ms: 500,
                    source_width: Some(320),
                    source_height: Some(180),
                }],
                overlays: Vec::new(),
                zoom_segments: Vec::new(),
                cursor_effects: Vec::new(),
                overlay_render_plan: None,
                canvas: Some(cursor::RenderCanvas {
                    width: 180,
                    height: 320,
                    fps: 10,
                    aspect_ratio: Some("9:16".into()),
                    background: "#070b14".into(),
                    padding: 8,
                    border_radius: 6,
                    shadow: true,
                    shadow_color: Some("#000000".into()),
                    shadow_blur: Some(12.0),
                    shadow_offset_x: Some(0.0),
                    shadow_offset_y: Some(4.0),
                    video_position_y: Some(0.5),
                    ..Default::default()
                }),
                audio: None,
                audio_tracks: None,
                annotations: Vec::new(),
                texts: Vec::new(),
                images: Vec::new(),
                masks: Vec::new(),
                gaps: Vec::new(),
                captions: Vec::new(),
                caption_mode: "burn-in".into(),
                chapters: Vec::new(),
                chapter_mode: "none".into(),
                keystrokes: Vec::new(),
                keystroke_platform: "unknown".into(),
            };

            let settings = ExportSettings {
                preset: "balanced".into(),
                codec: "h264".into(),
                encoder: "auto".into(),
                container: "mp4".into(),
                resolution: "canvas".into(),
                frame_rate: "project".into(),
                prores_profile: "hq".into(),
                caption_mode: "burn-in".into(),
                chapter_mode: "none".into(),
                range: None,
                keystroke_overlay: None,
                renderer: "auto".into(),
            };

            let res = render_timeline_composition(
                &ffmpeg.to_string_lossy(),
                &out_path,
                &plan,
                &plan.project_id,
                &asset_paths,
                &settings,
                encoding::ExportEncoder::Software,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                &|_| {},
                None,
                Some(&ffprobe),
            );
            assert!(
                res.is_ok(),
                "render aspect ratio 9:16 with shadow and border failed: {:?}",
                res.err()
            );
            assert!(
                out_path.is_file(),
                "exported mp4 for 9:16 shadow border should exist"
            );
            let validation = validate_export_output(
                &ffprobe,
                &out_path,
                &plan,
                &settings,
                res.expect("rendered").has_audio,
            );
            assert!(
                validation.is_ok(),
                "validate mp4 for 9:16 shadow border failed: {:?}",
                validation.err()
            );
        }

        // Also test non-16:9 with image background asset
        {
            let img_path = temp_dir.join("bg_wallpaper.png");
            let img_pixmap = tiny_skia::Pixmap::new(320, 180).unwrap();
            img_pixmap.save_png(&img_path).unwrap();
            let mut test_asset_paths = asset_paths.clone();
            test_asset_paths.insert("asset-bg-wall".to_string(), img_path.clone());

            let out_path = temp_dir.join("out_9_16_image_bg.mp4");
            let plan = RenderPlan {
                screen_framing: None,
                project_id: "test-ratio-9-16-image-bg".into(),
                camera_layouts: Vec::new(),
                layer_order: Vec::new(),
                duration_ms: 500,
                segments: vec![RenderSegment {
                    asset_id: "asset-screen".into(),
                    stream_index: Some(0),
                    volume: None,
                    fade_in_ms: None,
                    fade_out_ms: None,
                    volume_keyframes: None,
                    audio_filter: None,
                    speed: 1.0,
                    source_in_ms: 0,
                    source_out_ms: 500,
                    output_start_ms: 0,
                    output_end_ms: 500,
                    source_width: Some(320),
                    source_height: Some(180),
                }],
                overlays: Vec::new(),
                zoom_segments: Vec::new(),
                cursor_effects: Vec::new(),
                overlay_render_plan: None,
                canvas: Some(cursor::RenderCanvas {
                    width: 180,
                    height: 320,
                    fps: 10,
                    aspect_ratio: Some("9:16".into()),
                    background: "asset-bg-wall".into(),
                    background_fit: Some("cover".into()),
                    background_blur: Some(10.0),
                    background_dim: Some(0.2),
                    video_position_y: Some(0.5),
                    ..Default::default()
                }),
                audio: None,
                audio_tracks: None,
                annotations: Vec::new(),
                texts: Vec::new(),
                images: Vec::new(),
                masks: Vec::new(),
                gaps: Vec::new(),
                captions: Vec::new(),
                caption_mode: "burn-in".into(),
                chapters: Vec::new(),
                chapter_mode: "none".into(),
                keystrokes: Vec::new(),
                keystroke_platform: "unknown".into(),
            };

            let settings = ExportSettings {
                preset: "balanced".into(),
                codec: "h264".into(),
                encoder: "auto".into(),
                container: "mp4".into(),
                resolution: "canvas".into(),
                frame_rate: "project".into(),
                prores_profile: "hq".into(),
                caption_mode: "burn-in".into(),
                chapter_mode: "none".into(),
                range: None,
                keystroke_overlay: None,
                renderer: "auto".into(),
            };

            let res = render_timeline_composition(
                &ffmpeg.to_string_lossy(),
                &out_path,
                &plan,
                &plan.project_id,
                &test_asset_paths,
                &settings,
                encoding::ExportEncoder::Software,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                &|_| {},
                None,
                Some(&ffprobe),
            );
            assert!(
                res.is_ok(),
                "render aspect ratio 9:16 with image bg failed: {:?}",
                res.err()
            );
            assert!(
                out_path.is_file(),
                "exported mp4 for 9:16 image bg should exist"
            );
            let validation = validate_export_output(
                &ffprobe,
                &out_path,
                &plan,
                &settings,
                res.expect("rendered").has_audio,
            );
            assert!(
                validation.is_ok(),
                "validate mp4 for 9:16 image bg failed: {:?}",
                validation.err()
            );
        }

        // Also run camera overlay alignment with shadow to ensure camera shadow loop elimination works
        test_camera_overlay_odd_dimensions_alignment();

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_render_timeline_composition_webp_end_to_end() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir = std::env::temp_dir().join(format!("rf-test-webp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let screen_path = temp_dir.join("screen.mp4");
        let out_path = temp_dir.join("out_demo.webp");

        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=10",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&screen_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate screen test video");

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-screen".to_string(), screen_path);

        let plan = RenderPlan {
            screen_framing: None,
            project_id: "test-webp-project".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 1000,
            segments: vec![RenderSegment {
                asset_id: "asset-screen".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                source_width: Some(320),
                source_height: Some(240),
            }],
            gaps: Vec::new(),
            overlays: Vec::new(),
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapter_mode: "none".into(),
            chapters: Vec::new(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 320,
                height: 240,
                fps: 10,
                ..Default::default()
            }),
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let settings = ExportSettings {
            preset: "webp-balanced".into(),
            codec: "webp".into(),
            encoder: "auto".into(),
            container: "webp".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "none".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };

        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            "test-webp-project",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(res.is_ok(), "render webp failed: {:?}", res.err());
        assert!(out_path.is_file(), "exported webp should exist");

        let validation = validate_export_output(
            &ffprobe,
            &out_path,
            &plan,
            &settings,
            res.expect("rendered").has_audio,
        );
        assert!(
            validation.is_ok(),
            "validate webp failed: {:?}",
            validation.err()
        );
    }

    #[test]
    fn test_render_timeline_composition_gif_downscale_validation() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-gif-downscale-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let screen_path = temp_dir.join("screen.mp4");
        let out_path = temp_dir.join("output_downscaled.gif");

        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=1280x720:rate=10",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&screen_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate screen test video");

        let mut asset_paths = HashMap::new();
        asset_paths.insert("screen-1".into(), screen_path);

        let plan = RenderPlan {
            screen_framing: None,
            project_id: "test-gif-downscale".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 1000,
            segments: vec![RenderSegment {
                asset_id: "screen-1".into(),
                stream_index: Some(0),
                volume: None,
                speed: 1.0,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                source_width: Some(1280),
                source_height: Some(720),
            }],
            gaps: Vec::new(),
            overlays: Vec::new(),
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "none".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 1280,
                height: 720,
                fps: 10,
                ..Default::default()
            }),
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let settings = ExportSettings {
            preset: "gif-fast".into(),
            codec: "gif".into(),
            encoder: "auto".into(),
            container: "gif".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "none".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };

        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            "test-gif-downscale",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(res.is_ok(), "render gif downscaled failed: {:?}", res.err());
        assert!(out_path.is_file(), "exported downscaled gif should exist");

        let validation = validate_export_output(
            &ffprobe,
            &out_path,
            &plan,
            &settings,
            res.expect("rendered").has_audio,
        );
        assert!(
            validation.is_ok(),
            "validate downscaled gif failed: {:?}",
            validation.err()
        );
    }

    #[test]
    fn test_temp_filter_complex_script_lifecycle() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let script_path = temp_dir.path().join("rf-filter-complex-test.txt");

        let large_filter_content = "color=c=black:s=1920x1080:r=30:d=10[v0];\n".repeat(2000);
        assert!(
            large_filter_content.len() > 32_767,
            "Filter content should exceed Windows 32KB command line limit"
        );

        std::fs::write(&script_path, large_filter_content.as_bytes())
            .expect("write filter complex script");
        assert!(script_path.exists());

        {
            let _guard = TempMaskFile(script_path.clone());
            assert!(script_path.exists());
        }
        // Guard drop should remove the temp filter complex script
        assert!(!script_path.exists());
    }

    #[test]
    fn test_camera_border_generation_all_shapes() {
        for shape in ["rectangle", "rounded", "circle"] {
            let border_bytes = generate_camera_border_png(
                320,
                240,
                shape,
                None,
                3.0,
                Some("#38bdf8"),
                Some(0.9),
                Some("solid"),
                None,
            );
            assert!(
                border_bytes.is_ok(),
                "Border generation failed for shape {shape}"
            );
            let png_bytes = border_bytes.unwrap();
            assert!(!png_bytes.is_empty());
            assert_eq!(&png_bytes[0..8], b"\x89PNG\r\n\x1a\n");
        }
    }

    #[test]
    fn canvas_border_stage_sits_on_the_screen_stream() {
        let mut filters = Vec::new();
        let label = push_screen_border_stage(&mut filters, 7, "composed", 24.0, 12.0, 1_872, 1_056);
        assert_eq!(label, "with_screen_border");
        let graph = filters.join(";\n");
        assert!(
            graph.contains("[7:v]format=rgba,scale=1872:1056"),
            "{graph}"
        );
        assert!(
            graph.contains("[composed][screen_border_loop]overlay=x=24:y=12"),
            "{graph}"
        );
    }

    #[test]
    fn border_styles_paint_a_visible_ring() {
        // Every treatment must leave ink, and the gradient ramp must actually
        // vary across the frame (a solid fallback would paint one colour).
        for style in ["solid", "gradient", "double", "glass"] {
            let mut pixmap = Pixmap::new(64, 64).expect("pixmap");
            let gradient = cursor::RenderBorderGradient {
                from: "#ff0000".into(),
                to: "#0000ff".into(),
                angle: 135.0,
            };
            paint_border(
                &mut pixmap,
                "rounded",
                0.0,
                0.0,
                64.0,
                64.0,
                12.0,
                6.0,
                Some(style),
                Some("#ffffff"),
                Some(1.0),
                Some(&gradient),
            );
            let (texels, _) = pixmap.data().as_chunks::<4>();
            let painted = texels.iter().filter(|texel| texel[3] > 0).count();
            assert!(painted > 0, "style {style} painted nothing");
        }

        let mut solid = Pixmap::new(64, 64).expect("pixmap");
        paint_border(
            &mut solid,
            "rounded",
            0.0,
            0.0,
            64.0,
            64.0,
            12.0,
            6.0,
            Some("solid"),
            Some("#ffffff"),
            Some(1.0),
            None,
        );
        // A solid ring paints the same colour on both edges of the frame.
        let row = 32 * 64;
        let left = solid.data()[(row + 1) * 4..(row + 2) * 4].to_vec();
        let right = solid.data()[(row + 62) * 4..(row + 63) * 4].to_vec();
        assert!(left[3] > 0, "solid ring must cover the frame edge");
        assert_eq!(left, right, "solid ring should be uniform around the frame");
        let mut gradient = Pixmap::new(64, 64).expect("pixmap");
        let ramp = cursor::RenderBorderGradient {
            from: "#ff0000".into(),
            to: "#0000ff".into(),
            angle: 90.0,
        };
        paint_border(
            &mut gradient,
            "rounded",
            0.0,
            0.0,
            64.0,
            64.0,
            12.0,
            6.0,
            Some("gradient"),
            Some("#ffffff"),
            Some(1.0),
            Some(&ramp),
        );
        // 90° runs left → right: the left rim is red-ish, the right rim blue-ish.
        let row = 32 * 64;
        let left = &gradient.data()[(row + 1) * 4..(row + 2) * 4];
        let right = &gradient.data()[(row + 62) * 4..(row + 63) * 4];
        assert!(
            left[3] > 0 && right[3] > 0,
            "gradient ring must cover both edges"
        );
        assert!(
            left[0] > right[0],
            "gradient left edge should be warmer than the right edge"
        );
    }

    #[test]
    fn test_camera_shadow_plate_generation_all_shapes() {
        for shape in ["rectangle", "rounded", "circle"] {
            let shadow_path = generate_camera_shadow_plate_png(
                1920,
                1080,
                100.0,
                100.0,
                320.0,
                240.0,
                shape,
                None,
                Some("#000000"),
                Some(16.0),
                Some(4.0),
                Some(8.0),
            );
            assert!(
                shadow_path.is_some(),
                "Shadow plate generation failed for shape {shape}"
            );
            let (path, origin_x, origin_y) = shadow_path.unwrap();
            assert!(path.exists());
            // The plate is cropped to the shadow's blur bounds, not the canvas.
            let bytes = std::fs::read(&path).unwrap();
            let pixmap = Pixmap::decode_png(&bytes).unwrap();
            assert!(pixmap.width() < 1920 && pixmap.height() < 1080);
            assert_eq!(origin_x % 2, 0);
            assert_eq!(origin_y % 2, 0);
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn canvas_corner_patches_invert_the_rounded_mask() {
        let canvas = cursor::RenderCanvas {
            width: 640,
            height: 360,
            padding: 20,
            background: "#112233".into(),
            border_radius: 24,
            ..Default::default()
        };
        let screen = (80.0, 40.0, 480.0, 270.0);
        // Background plate with position-dependent colors so a mis-cropped or
        // mirrored patch cannot pass by accident.
        let mut bg = Pixmap::new(canvas.width, canvas.height).unwrap();
        for y in 0..canvas.height {
            for x in 0..canvas.width {
                let idx = ((y * canvas.width + x) * 4) as usize;
                let data = bg.data_mut();
                data[idx] = (x % 256) as u8;
                data[idx + 1] = (y % 256) as u8;
                data[idx + 2] = 77;
                data[idx + 3] = 255;
            }
        }
        let bg_path =
            std::env::temp_dir().join(format!("rf-test-corner-bg-{}.png", uuid::Uuid::new_v4()));
        bg.save_png(&bg_path).unwrap();

        let bytes = generate_canvas_corner_patches_png(&canvas, screen, Some(&bg_path)).unwrap();
        let strip = Pixmap::decode_png(&bytes).unwrap();
        let corner = canvas_corner_patch_size(&canvas, screen).unwrap() as usize;
        assert_eq!(strip.width() as usize, corner * 4);
        assert_eq!(strip.height() as usize, corner);
        let mask_w = screen.2.round() as usize;
        let mask_h = screen.3.round() as usize;
        let mask = cursor::render_rounded_rect_mask_pixmap(
            mask_w as u32,
            mask_h as u32,
            canvas.border_radius as f32,
        )
        .unwrap();
        let mask_data = mask.data();
        let strip_data = strip.data();
        let origins = [
            (0usize, 0usize),
            (mask_w - corner, 0),
            (0, mask_h - corner),
            (mask_w - corner, mask_h - corner),
        ];
        for (index, (src_x, src_y)) in origins.into_iter().enumerate() {
            for py in 0..corner {
                for px in 0..corner {
                    let coverage = mask_data[((src_y + py) * mask_w + src_x + px) * 4] as u32;
                    let alpha = 255 - coverage;
                    let idx = (py * corner * 4 + index * corner + px) * 4;
                    assert_eq!(strip_data[idx + 3] as u32, alpha, "alpha at corner {index}");
                    if alpha > 0 {
                        let bg_x = screen.0 as usize + src_x + px;
                        let bg_y = screen.1 as usize + src_y + py;
                        let bg_idx = (bg_y * canvas.width as usize + bg_x) * 4;
                        for (channel, offset) in [(0usize, 0usize), (1, 1), (2, 2)] {
                            let expected = (bg.data()[bg_idx + offset] as u32 * alpha) / 255;
                            assert_eq!(
                                strip_data[idx + channel] as u32,
                                expected,
                                "channel {channel} at corner {index} ({px},{py})"
                            );
                        }
                    }
                }
            }
        }
        let _ = std::fs::remove_file(&bg_path);
    }

    #[test]
    fn camera_shadow_bounds_cover_the_blurred_shape() {
        // Circle at (100,100) 320x240, offset (4,8), blur 16 → radius 8,
        // support 3*8+1 = 25. Bounds are floor/ceil then even-aligned.
        let (x, y, w, h) = camera_shadow_bounds(1920, 1080, 104.0, 108.0, 320.0, 240.0, 8.0);
        assert_eq!((x, y), (78, 82));
        assert_eq!((x + w, y + h), (450, 374));
        // Degenerate/oversized shadows clamp to the canvas without panicking.
        let (x, y, w, h) = camera_shadow_bounds(1920, 1080, -500.0, -500.0, 4000.0, 3000.0, 32.0);
        assert_eq!((x, y), (0, 0));
        assert_eq!((w, h), (1920, 1080));
        // An off-canvas shadow still returns an in-bounds rect (no clamp panic
        // when the even-aligned origin reaches the canvas edge).
        let (x, y, w, h) = camera_shadow_bounds(1920, 1080, 5000.0, 5000.0, 320.0, 240.0, 8.0);
        assert!(x + w <= 1920 && y + h <= 1080 && w >= 1 && h >= 1);
    }

    #[test]
    fn test_render_timeline_composition_end_to_end() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-export-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let video_path = temp_dir.join("test_screen.mp4");
        let out_path = temp_dir.join("test_out.mp4");

        // Generate a 1-second test video with video stream 0 and audio stream 1
        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=320x240:r=10",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=mono",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-c:a",
                "aac",
            ])
            .arg(&video_path)
            .status()
            .unwrap();
        assert!(status.success(), "failed to generate test video");

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-screen".to_string(), video_path.clone());

        let plan = RenderPlan {
            screen_framing: None,
            project_id: "test-project-1".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 1000,
            segments: vec![RenderSegment {
                asset_id: "asset-screen".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                source_width: Some(320),
                source_height: Some(240),
            }],
            gaps: Vec::new(),
            overlays: Vec::new(),
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "embed".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 320,
                height: 240,
                fps: 10,
                ..Default::default()
            }),
            audio: None,
            audio_tracks: Some(vec![RenderPlanAudio {
                asset_id: "asset-screen".into(),
                stream_index: Some(1),
                role: Some("primary".into()),
                muted: false,
                volume: 1.0,
                segments: vec![RenderSegment {
                    asset_id: "asset-screen".into(),
                    stream_index: Some(1),
                    volume: Some(1.0),
                    fade_in_ms: None,
                    fade_out_ms: None,
                    volume_keyframes: None,
                    audio_filter: None,
                    speed: 1.0,
                    source_in_ms: 0,
                    source_out_ms: 1000,
                    output_start_ms: 0,
                    output_end_ms: 1000,
                    source_width: None,
                    source_height: None,
                }],
            }]),
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "auto".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };
        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            "test-project-1",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(
            res.is_ok(),
            "audio+video composition failed: {:?}",
            res.err()
        );

        let mut plan_with_missing_stream = plan.clone();
        plan_with_missing_stream.segments[0].stream_index = Some(99);
        let missing_stream_error = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &temp_dir.join("test_out_missing_stream.mp4"),
            &plan_with_missing_stream,
            "test-project-1",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        )
        .expect_err("missing explicit video stream should fail before FFmpeg");
        assert!(missing_stream_error
            .to_string()
            .contains("selected video stream is missing"));

        let mut plan_with_missing_audio_stream = plan.clone();
        plan_with_missing_audio_stream
            .audio_tracks
            .as_mut()
            .unwrap()[0]
            .segments[0]
            .stream_index = Some(99);
        let missing_audio_stream_error = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &temp_dir.join("test_out_missing_audio_stream.mp4"),
            &plan_with_missing_audio_stream,
            "test-project-1",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        )
        .expect_err("missing explicit audio stream should fail before FFmpeg");
        assert!(missing_audio_stream_error
            .to_string()
            .contains("selected audio stream is missing"));

        let mut plan_with_invalid_overlay = plan.clone();
        plan_with_invalid_overlay.overlay_render_plan =
            Some(serde_json::json!({ "invalid": true }));
        let invalid_overlay_error = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &temp_dir.join("test_out_invalid_overlay.mp4"),
            &plan_with_invalid_overlay,
            "test-project-1",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        )
        .expect_err("invalid overlay plans should not be silently dropped");
        assert!(invalid_overlay_error
            .to_string()
            .contains("overlay render plan is invalid"));

        let mut plan_with_empty_video_packets = plan.clone();
        plan_with_empty_video_packets.segments[0].source_in_ms = 2_000;
        plan_with_empty_video_packets.segments[0].source_out_ms = 3_000;
        let out_with_empty_video_packets = temp_dir.join("test_out_empty_video_packets.mp4");
        let res_with_empty_video_packets = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_with_empty_video_packets,
            &plan_with_empty_video_packets,
            "test-project-1",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(
            res_with_empty_video_packets.is_ok(),
            "composition with an empty source range failed: {:?}",
            res_with_empty_video_packets.err()
        );
        assert!(
            out_with_empty_video_packets.is_file(),
            "composition with an empty source range should still publish video"
        );
        let empty_video_metadata = crate::media::probe::probe_media(
            &ffprobe.to_string_lossy(),
            &out_with_empty_video_packets,
            "test-project-1",
        )
        .expect("probe composition with an empty source range");
        assert_eq!(empty_video_metadata.duration_ms, 1_000);
        assert!(
            empty_video_metadata
                .streams
                .iter()
                .any(|stream| stream.kind == "video"),
            "composition with an empty source range should include video packets"
        );

        // Case 1: Video-only input with empty audio_tracks
        let video_only_path = temp_dir.join("test_screen_video_only.mp4");
        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=320x240:r=10",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-an",
            ])
            .arg(&video_only_path)
            .status()
            .unwrap();
        assert!(status.success(), "failed to generate video-only test video");

        let mut asset_paths_video_only = HashMap::new();
        asset_paths_video_only.insert("asset-screen".to_string(), video_only_path.clone());

        let mut plan_video_only = plan.clone();
        // Test with audio_tracks: Some(vec![])
        plan_video_only.audio_tracks = Some(Vec::new());
        plan_video_only.audio = None;
        let out_video_only = temp_dir.join("test_out_video_only.mp4");
        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_video_only,
            &plan_video_only,
            "test-project-1",
            &asset_paths_video_only,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(
            res.is_ok(),
            "video-only with empty audio_tracks failed: {:?}",
            res.err()
        );

        // Test with audio fallback referencing video-only asset
        let mut plan_fallback = plan.clone();
        plan_fallback.audio_tracks = None;
        plan_fallback.audio = Some(RenderPlanAudio {
            asset_id: "asset-screen".into(),
            stream_index: None,
            role: None,
            muted: false,
            volume: 1.0,
            segments: Vec::new(),
        });
        let out_fallback = temp_dir.join("test_out_fallback.mp4");
        let _res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_fallback,
            &plan_fallback,
            "test-project-1",
            &asset_paths_video_only,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        // Case 2: Render with image background, padding, border radius, blur, dim, and shadow
        let bg_dir = temp_dir.join("_up_").join("public").join("backgrounds");
        std::fs::create_dir_all(&bg_dir).unwrap();
        let test_bg_file = bg_dir.join("bg-1.jpg");
        let bg_gen_status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=purple:s=640x480:r=1",
                "-vframes",
                "1",
            ])
            .arg(&test_bg_file)
            .status()
            .unwrap();
        assert!(
            bg_gen_status.success(),
            "failed to generate test background image"
        );

        let mut plan_bg = plan.clone();
        plan_bg.canvas = Some(cursor::RenderCanvas {
            width: 320,
            height: 240,
            fps: 10,
            background: "/backgrounds/bg-1.jpg".into(),
            padding: 16,
            border_radius: 8,
            shadow: true,
            shadow_color: Some("#000000".into()),
            shadow_blur: Some(6.0),
            shadow_offset_x: Some(2.0),
            shadow_offset_y: Some(4.0),
            background_blur: Some(4.0),
            background_dim: Some(0.15),
            ..Default::default()
        });
        let out_bg = temp_dir.join("test_out_image_bg.mp4");
        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_bg,
            &plan_bg,
            "test-project-1",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            Some(&temp_dir),
            Some(&ffprobe),
        );
        assert!(
            res.is_ok(),
            "render with image background plate failed: {:?}",
            res.err()
        );
        assert!(
            out_bg.is_file(),
            "output video with background image exists"
        );
        assert!(
            std::fs::metadata(&out_bg).unwrap().len() > 0,
            "output video with background image is not empty"
        );

        // Case 3: Render with image background using contain fit mode (uncropped image with ambient blurred underlay)
        let mut plan_contain = plan_bg.clone();
        if let Some(canvas_mut) = plan_contain.canvas.as_mut() {
            canvas_mut.background_fit = Some("contain".into());
        }
        let out_contain = temp_dir.join("test_out_image_bg_contain.mp4");
        let res_contain = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_contain,
            &plan_contain,
            "test-project-1",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            Some(&temp_dir),
            Some(&ffprobe),
        );
        assert!(
            res_contain.is_ok(),
            "render with contain image background plate failed: {:?}",
            res_contain.err()
        );
        assert!(
            out_contain.is_file(),
            "output video with contain background image exists"
        );
        assert!(
            std::fs::metadata(&out_contain).unwrap().len() > 0,
            "output video with contain background image is not empty"
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// Overlay items must composite ABOVE the camera layer in export, matching
    /// the editor preview stacking order (camera z-30, items z-35). Regresses
    /// the bug where the shared overlay plate sat under camera bubbles.
    #[test]
    fn test_render_timeline_composition_stacks_items_above_camera() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-layering-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let screen_path = temp_dir.join("screen.mp4");
        let camera_path = temp_dir.join("camera.mp4");
        let out_path = temp_dir.join("test_out_layering.mp4");

        for (path, color) in [(&screen_path, "blue"), (&camera_path, "red")] {
            let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
                .args([
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c={color}:s=320x240:r=10"),
                    "-t",
                    "1",
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                    "-an",
                ])
                .arg(path)
                .status()
                .unwrap();
            assert!(status.success(), "failed to generate test video");
        }

        // Minimal V1 cursor telemetry so the overlay stream takes the packed
        // dual-plane path (cursor plane + items plane in one feed).
        std::fs::write(
            temp_dir.join("cursor_telemetry.json"),
            r#"{
                "schemaVersion": 1,
                "recordingId": "rec-layering",
                "sourceWidth": 320,
                "sourceHeight": 240,
                "sampleRateHz": 60,
                "events": [
                    {"tMs": 0, "x": 24.0, "y": 24.0, "clicked": false, "button": "none", "visible": true},
                    {"tMs": 500, "x": 40.0, "y": 40.0, "clicked": false, "button": "none", "visible": true},
                    {"tMs": 900, "x": 60.0, "y": 60.0, "clicked": false, "button": "none", "visible": true}
                ]
            }"#,
        )
        .unwrap();

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-screen".to_string(), screen_path.clone());
        asset_paths.insert("asset-camera".to_string(), camera_path.clone());
        asset_paths.insert("asset-cursor".to_string(), screen_path.clone());

        let plan = RenderPlan {
            screen_framing: None,
            project_id: "test-layering".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 1000,
            segments: vec![RenderSegment {
                asset_id: "asset-screen".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                source_width: Some(320),
                source_height: Some(240),
            }],
            gaps: Vec::new(),
            // Camera bubble covering the whole canvas: anything stacked under
            // it is invisible, anything above it wins the frame.
            overlays: vec![RenderPlanOverlay {
                asset_id: "asset-camera".into(),
                id: None,
                radius: None,
                fit: None,
                role: None,
                keyframes: Vec::new(),
                stream_index: None,
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                speed: 1.0,
                x: 0.0,
                y: 0.0,
                width: 320.0,
                height: 240.0,
                crop: None,
                opacity: 1.0,
                visible: true,
                shape: "rectangle".into(),
                border_width: Some(0.0),
                border_color: Some("#ffffff".into()),
                border_opacity: Some(1.0),
                border_style: None,
                border_gradient: None,
                shadow_enabled: Some(false),
                shadow_color: Some("#000000".into()),
                shadow_blur: Some(0.0),
                shadow_offset_x: Some(0.0),
                shadow_offset_y: Some(0.0),
                preset: None,
                ..Default::default()
            }],
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "embed".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: vec![RenderPlanCursorEffect {
                id: "cursor-fx".into(),
                asset_id: "asset-cursor".into(),
                start_ms: 0,
                end_ms: 1000,
                enabled: true,
                preset_id: "recorded-system".into(),
                scale: 1.0,
                smoothing: "off".into(),
                settings: serde_json::json!({}),
            }],
            // Opaque green annotation sitting inside the camera bubble.
            overlay_render_plan: Some(serde_json::json!({
                "version": 1,
                "canvas": { "width": 320, "height": 240 },
                "items": [
                    {
                        "kind": "annotation",
                        "id": "ann-block",
                        "startMs": 0,
                        "endMs": 1000,
                        "transform": {
                            "x": 120.0,
                            "y": 80.0,
                            "width": 80.0,
                            "height": 60.0,
                            "rotation": 0.0,
                            "anchorX": 0.5,
                            "anchorY": 0.5,
                            "zIndex": 10,
                            "opacity": 1.0
                        },
                        "animation": {
                            "inType": "none",
                            "outType": "none",
                            "inDurationMs": 0,
                            "outDurationMs": 0,
                            "easing": "linear"
                        },
                        "enabled": true,
                        "annotationType": "rect",
                        "strokeColor": "#00ff00",
                        "strokeWidth": 0.0,
                        "strokeStyle": "solid",
                        "fillColor": "#00ff00",
                        "fillOpacity": 1.0,
                        "cornerRadius": 0.0,
                        "arrowEndHead": "none",
                        "arrowStartHead": "none",
                        "shadowEnabled": false,
                        "shadowColor": "#000000",
                        "shadowBlur": 0.0,
                        "textColor": "#ffffff",
                        "fontSize": 16.0
                    }
                ],
                "assets": [],
                "fonts": []
            })),
            canvas: Some(cursor::RenderCanvas {
                width: 320,
                height: 240,
                fps: 10,
                ..Default::default()
            }),
            audio: None,
            audio_tracks: Some(Vec::new()),
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "auto".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };

        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            "test-layering",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(res.is_ok(), "layered composition failed: {:?}", res.err());
        assert!(out_path.is_file(), "exported composition should exist");

        // Decode the middle frame and compare dominant channels: the
        // annotation region must be green (items above the red camera feed)
        // while a camera-only corner stays red (camera above the blue screen).
        let frame_path = temp_dir.join("frame.png");
        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-i",
                out_path.to_str().unwrap(),
                "-vf",
                "select=eq(n\\,5)",
                "-vframes",
                "1",
            ])
            .arg(&frame_path)
            .status()
            .unwrap();
        assert!(status.success(), "failed to extract frame");
        let frame = image::open(&frame_path).expect("open frame").to_rgba8();
        let annotation_px = frame.get_pixel(160, 110);
        assert!(
            annotation_px[1] > annotation_px[0] + 40 && annotation_px[1] > annotation_px[2] + 40,
            "overlay item should render above the camera layer, got {annotation_px:?}"
        );
        let camera_px = frame.get_pixel(300, 220);
        assert!(
            camera_px[0] > camera_px[1] + 40 && camera_px[0] > camera_px[2] + 40,
            "camera feed should still cover the screen layer, got {camera_px:?}"
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn prepare_cursor_frame_plan_loads_jpeg_webp_gif_bmp_image_assets() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Generate a uniform red 20x20 RGBA sample that can be saved to all
        // the raster formats the UI allows for overlay images.
        let red_pixel = image::Rgba([255u8, 0, 0, 255]);
        let rgba_buffer = image::RgbaImage::from_pixel(20, 20, red_pixel);
        let sample = image::DynamicImage::ImageRgba8(rgba_buffer);

        let mut asset_paths = HashMap::new();
        let mut add = |asset_id: &str, path: PathBuf, format: image::ImageFormat| {
            sample
                .save_with_format(&path, format)
                .expect("write test overlay image");
            asset_paths.insert(asset_id.into(), path);
        };

        add(
            "asset-jpg",
            dir.path().join("sticker.jpg"),
            image::ImageFormat::Jpeg,
        );
        add(
            "asset-webp",
            dir.path().join("sticker.webp"),
            image::ImageFormat::WebP,
        );
        add(
            "asset-gif",
            dir.path().join("sticker.gif"),
            image::ImageFormat::Gif,
        );
        add(
            "asset-bmp",
            dir.path().join("sticker.bmp"),
            image::ImageFormat::Bmp,
        );

        let mut plan = valid_plan();
        plan.overlay_render_plan = Some(serde_json::json!({
            "version": 1,
            "canvas": { "width": 200, "height": 60 },
            "items": [
                {
                    "kind": "image",
                    "id": "img-jpg",
                    "startMs": 0,
                    "endMs": 1000,
                    "transform": {
                        "x": 10.0,
                        "y": 10.0,
                        "width": 20.0,
                        "height": 20.0,
                        "rotation": 0.0,
                        "anchorX": 0.0,
                        "anchorY": 0.0,
                        "zIndex": 1,
                        "opacity": 1.0
                    },
                    "animation": {
                        "inType": "fade",
                        "outType": "fade",
                        "inDurationMs": 0,
                        "outDurationMs": 0,
                        "easing": "linear"
                    },
                    "enabled": true,
                    "assetId": "asset-jpg",
                    "fit": "contain",
                    "borderRadius": 0.0,
                    "borderWidth": 0.0,
                    "borderColor": "#ffffff",
                    "shadowEnabled": false,
                    "shadowColor": "#000000",
                    "shadowBlur": 0.0
                },
                {
                    "kind": "image",
                    "id": "img-webp",
                    "startMs": 0,
                    "endMs": 1000,
                    "transform": {
                        "x": 50.0,
                        "y": 10.0,
                        "width": 20.0,
                        "height": 20.0,
                        "rotation": 0.0,
                        "anchorX": 0.0,
                        "anchorY": 0.0,
                        "zIndex": 2,
                        "opacity": 1.0
                    },
                    "animation": {
                        "inType": "fade",
                        "outType": "fade",
                        "inDurationMs": 0,
                        "outDurationMs": 0,
                        "easing": "linear"
                    },
                    "enabled": true,
                    "assetId": "asset-webp",
                    "fit": "contain",
                    "borderRadius": 0.0,
                    "borderWidth": 0.0,
                    "borderColor": "#ffffff",
                    "shadowEnabled": false,
                    "shadowColor": "#000000",
                    "shadowBlur": 0.0
                },
                {
                    "kind": "image",
                    "id": "img-gif",
                    "startMs": 0,
                    "endMs": 1000,
                    "transform": {
                        "x": 90.0,
                        "y": 10.0,
                        "width": 20.0,
                        "height": 20.0,
                        "rotation": 0.0,
                        "anchorX": 0.0,
                        "anchorY": 0.0,
                        "zIndex": 3,
                        "opacity": 1.0
                    },
                    "animation": {
                        "inType": "fade",
                        "outType": "fade",
                        "inDurationMs": 0,
                        "outDurationMs": 0,
                        "easing": "linear"
                    },
                    "enabled": true,
                    "assetId": "asset-gif",
                    "fit": "contain",
                    "borderRadius": 0.0,
                    "borderWidth": 0.0,
                    "borderColor": "#ffffff",
                    "shadowEnabled": false,
                    "shadowColor": "#000000",
                    "shadowBlur": 0.0
                },
                {
                    "kind": "image",
                    "id": "img-bmp",
                    "startMs": 0,
                    "endMs": 1000,
                    "transform": {
                        "x": 130.0,
                        "y": 10.0,
                        "width": 20.0,
                        "height": 20.0,
                        "rotation": 0.0,
                        "anchorX": 0.0,
                        "anchorY": 0.0,
                        "zIndex": 4,
                        "opacity": 1.0
                    },
                    "animation": {
                        "inType": "fade",
                        "outType": "fade",
                        "inDurationMs": 0,
                        "outDurationMs": 0,
                        "easing": "linear"
                    },
                    "enabled": true,
                    "assetId": "asset-bmp",
                    "fit": "contain",
                    "borderRadius": 0.0,
                    "borderWidth": 0.0,
                    "borderColor": "#ffffff",
                    "shadowEnabled": false,
                    "shadowColor": "#000000",
                    "shadowBlur": 0.0
                }
            ],
            "assets": [
                { "id": "asset-jpg", "kind": "image" },
                { "id": "asset-webp", "kind": "image" },
                { "id": "asset-gif", "kind": "image" },
                { "id": "asset-bmp", "kind": "image" }
            ],
            "fonts": []
        }));

        let canvas = cursor::RenderCanvas {
            width: 200,
            height: 60,
            fps: 30,
            ..Default::default()
        };
        let shared = CompositionShared::new(None);
        let frame_plan = prepare_cursor_frame_plan(
            &canvas,
            Vec::new(),
            &plan,
            &default_export_settings(),
            &asset_paths,
            (0.0, 0.0, canvas.width as f64, canvas.height as f64),
            &shared,
            0,
            30,
        )
        .expect("prepare frame plan succeeds");

        assert!(frame_plan.overlay_engine.is_some());
        let engine = frame_plan.overlay_engine.unwrap();
        assert_eq!(
            engine.images().len(),
            4,
            "all non-PNG overlay image assets should be decoded"
        );

        let mut pixmap = tiny_skia::Pixmap::new(200, 60).unwrap();
        engine
            .render_to_pixmap(100, &mut pixmap)
            .expect("render image overlays");
        let has_content = pixmap.data().as_chunks::<4>().0.iter().any(|p| p[3] > 0);
        assert!(has_content, "rendered image overlay frame contains pixels");
    }

    #[test]
    fn test_render_standalone_webcam_overlay_with_synthetic_stream_index() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-webcam-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let screen_path = temp_dir.join("screen.mp4");
        let webcam_path = temp_dir.join("webcam.mp4");
        let out_path = temp_dir.join("out_webcam_test.mp4");

        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=10",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&screen_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate screen test video");

        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&webcam_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate webcam test video");

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-screen".to_string(), screen_path);
        asset_paths.insert("rec-1:webcam:2".to_string(), webcam_path);

        let plan = RenderPlan {
            screen_framing: None,
            project_id: "test-webcam-project".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 1000,
            segments: vec![RenderSegment {
                asset_id: "asset-screen".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                source_width: Some(320),
                source_height: Some(240),
            }],
            gaps: Vec::new(),
            overlays: vec![RenderPlanOverlay {
                asset_id: "rec-1:webcam:2".into(),
                id: None,
                radius: None,
                fit: None,
                role: None,
                keyframes: Vec::new(),
                stream_index: Some(2), // synthetic project stream index
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                speed: 1.0,
                x: 10.0,
                y: 10.0,
                width: 100.0,
                height: 80.0,
                crop: None,
                opacity: 1.0,
                visible: true,
                shape: "rectangle".into(),
                border_width: Some(0.0),
                border_color: Some("#ffffff".into()),
                border_opacity: Some(1.0),
                border_style: None,
                border_gradient: None,
                shadow_enabled: Some(false),
                shadow_color: Some("#000000".into()),
                shadow_blur: Some(0.0),
                shadow_offset_x: Some(0.0),
                shadow_offset_y: Some(0.0),
                preset: None,
                ..Default::default()
            }],
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "embed".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 320,
                height: 240,
                fps: 10,
                ..Default::default()
            }),
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "auto".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };

        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            "test-webcam-project",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(
            res.is_ok(),
            "webcam overlay composition with synthetic stream index failed: {:?}",
            res.err()
        );
        assert!(out_path.is_file(), "exported composition should exist");
    }

    #[test]
    fn test_render_standalone_webcam_with_audio_and_chapters() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-webcam-full-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let screen_path = temp_dir.join("screen.mp4");
        let webcam_path = temp_dir.join("webcam.mp4");
        let mic_path = temp_dir.join("microphone.wav");
        let out_path = temp_dir.join("out_webcam_full_test.mp4");

        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=10",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&screen_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate screen test video");

        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&webcam_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate webcam test video");

        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:duration=1",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&mic_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate audio wav");

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-screen".to_string(), screen_path);
        asset_paths.insert("rec-1:webcam:2".to_string(), webcam_path);
        asset_paths.insert("rec-1:microphone:1".to_string(), mic_path);

        let plan = RenderPlan {
            screen_framing: None,
            project_id: "test-webcam-full-project".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 1000,
            segments: vec![RenderSegment {
                asset_id: "asset-screen".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                source_width: Some(320),
                source_height: Some(240),
            }],
            gaps: Vec::new(),
            overlays: vec![RenderPlanOverlay {
                asset_id: "rec-1:webcam:2".into(),
                id: None,
                radius: None,
                fit: None,
                role: None,
                keyframes: Vec::new(),
                stream_index: Some(2),
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                speed: 1.0,
                x: 10.0,
                y: 10.0,
                width: 100.0,
                height: 80.0,
                crop: None,
                opacity: 1.0,
                visible: true,
                shape: "circle".into(),
                border_width: Some(2.0),
                border_color: Some("#ffffff".into()),
                border_opacity: Some(1.0),
                border_style: None,
                border_gradient: None,
                shadow_enabled: Some(true),
                shadow_color: Some("#000000".into()),
                shadow_blur: Some(10.0),
                shadow_offset_x: Some(0.0),
                shadow_offset_y: Some(4.0),
                preset: None,
                ..Default::default()
            }],
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: vec![
                RenderPlanChapter {
                    id: "ch-1".into(),
                    title: "Intro".into(),
                    start_ms: 0,
                    end_ms: 500,
                },
                RenderPlanChapter {
                    id: "ch-2".into(),
                    title: "Demo".into(),
                    start_ms: 500,
                    end_ms: 1000,
                },
            ],
            chapter_mode: "embed".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 640,
                height: 480,
                padding: 16,
                background: "#1e1e1e".into(),
                border_radius: 8,
                shadow: true,
                shadow_color: Some("#000000".into()),
                shadow_blur: Some(16.0),
                shadow_offset_x: Some(0.0),
                shadow_offset_y: Some(8.0),
                fps: 10,
                ..Default::default()
            }),
            audio: None,
            audio_tracks: Some(vec![RenderPlanAudio {
                asset_id: "rec-1:microphone:1".into(),
                stream_index: Some(1),
                role: Some("microphone".into()),
                volume: 1.0,
                muted: false,
                segments: vec![RenderSegment {
                    asset_id: "rec-1:microphone:1".into(),
                    stream_index: Some(1),
                    volume: Some(1.0),
                    fade_in_ms: None,
                    fade_out_ms: None,
                    volume_keyframes: None,
                    audio_filter: None,
                    speed: 1.0,
                    source_in_ms: 0,
                    source_out_ms: 1000,
                    output_start_ms: 0,
                    output_end_ms: 1000,
                    source_width: None,
                    source_height: None,
                }],
            }]),
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "auto".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };

        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            "test-webcam-full-project",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(
            res.is_ok(),
            "full composition with webcam, audio, chapters, and canvas failed: {:?}",
            res.err()
        );
        assert!(out_path.is_file(), "exported composition should exist");
    }

    #[test]
    fn test_safe_filter_color_resolution() {
        assert_eq!(safe_filter_color("black"), "#000000");
        assert_eq!(safe_filter_color("BLACK"), "#000000");
        assert_eq!(safe_filter_color("white"), "#ffffff");
        assert_eq!(safe_filter_color("red"), "#ef4444");
        assert_eq!(safe_filter_color("blue"), "#3b82f6");
        assert_eq!(safe_filter_color("green"), "#10b981");
        assert_eq!(safe_filter_color("yellow"), "#f59e0b");
        assert_eq!(safe_filter_color("gray"), "#6b7280");
        assert_eq!(safe_filter_color("grey"), "#6b7280");
        assert_eq!(safe_filter_color("transparent"), "#00000000");
        assert_eq!(safe_filter_color("#123456"), "#123456");
        assert_eq!(safe_filter_color("#12345678"), "#12345678");
        assert_eq!(safe_filter_color("unknown_color"), "#000000");
    }

    #[test]
    fn test_safe_filter_color_css_syntaxes() {
        // Functional colors the preview accepts must not collapse to black.
        assert_eq!(safe_filter_color("rgb(190, 242, 100)"), "#bef264");
        assert_eq!(safe_filter_color("rgba(255,255,255,0.85)"), "#ffffffd9");
        assert_eq!(safe_filter_color("rgb(0 0 0 / 0.45)"), "#00000073");
        assert_eq!(safe_filter_color("hsl(120 100% 25%)"), "#008000");
        assert_eq!(safe_filter_color("rgb(52, 211, 153)"), "#34d399");
        assert_eq!(safe_filter_color("#bef"), "#bbeeff");
        // Gradient strings still contribute their first hex stop.
        assert_eq!(
            safe_filter_color("linear-gradient(135deg, #10b981 0%, #6366f1 100%)"),
            "#10b981"
        );
    }

    #[test]
    fn test_parse_color_hex_css_syntaxes() {
        let lime = parse_color_hex("rgb(190, 242, 100)", 1.0);
        assert_eq!(
            [lime.red(), lime.green(), lime.blue()],
            [190.0 / 255.0, 242.0 / 255.0, 100.0 / 255.0]
        );
        // Embedded alpha composes with the caller's default alpha.
        let translucent = parse_color_hex("rgba(255,255,255,0.85)", 1.0);
        assert!((translucent.alpha() - 0.85).abs() < 0.01);
        let halved = parse_color_hex("rgba(255,255,255,0.85)", 0.5);
        assert!((halved.alpha() - 0.425).abs() < 0.01);
        let named = parse_color_hex("lime", 1.0);
        assert_eq!(named.green(), 1.0);
    }

    #[test]
    fn test_camera_border_png_preserves_functional_border_color() {
        let png = generate_camera_border_png(
            64,
            64,
            "rect",
            None,
            6.0,
            Some("rgb(190, 242, 100)"),
            Some(1.0),
            Some("solid"),
            None,
        )
        .expect("border png");
        let pixmap = Pixmap::decode_png(&png).expect("decode border png");
        let pixel = pixmap.pixel(3, 32).expect("border band pixel");
        assert_eq!(pixel.alpha(), 255);
        assert!(pixel.red().abs_diff(190) <= 4, "red: {}", pixel.red());
        assert!(pixel.green().abs_diff(242) <= 4, "green: {}", pixel.green());
        assert!(pixel.blue().abs_diff(100) <= 4, "blue: {}", pixel.blue());
    }

    #[test]
    fn test_privacy_mask_export_end_to_end() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir = std::env::temp_dir().join(format!("rf-mask-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        struct CleanupDir(PathBuf);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = CleanupDir(temp_dir.clone());

        let screen_path = temp_dir.join("screen.mp4");
        let out_path = temp_dir.join("out_mask_test.mp4");

        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=10",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&screen_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate screen test video");

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-screen".to_string(), screen_path);

        // Include all 3 modes (redact, blur, pixelate) with odd coordinates to verify outward even snapping
        let plan = RenderPlan {
            screen_framing: None,
            project_id: "test-mask-export-project".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 1000,
            segments: vec![RenderSegment {
                asset_id: "asset-screen".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                source_width: Some(320),
                source_height: Some(240),
            }],
            gaps: Vec::new(),
            overlays: Vec::new(),
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "embed".into(),
            masks: vec![
                RenderPlanMask {
                    id: "mask-redact".into(),
                    asset_id: None,
                    start_ms: 0,
                    end_ms: 1000,
                    mode: "redact".into(),
                    rect: RenderCropFloat {
                        x: 15.0,      // odd coordinate
                        y: 15.0,      // odd coordinate
                        width: 81.0,  // odd dimension
                        height: 41.0, // odd dimension
                    },
                    blur_radius: 24.0,
                    pixel_size: 16,
                    redact_color: "black".into(),
                    enabled: true,
                },
                RenderPlanMask {
                    id: "mask-blur".into(),
                    asset_id: None,
                    start_ms: 0,
                    end_ms: 1000,
                    mode: "blur".into(),
                    rect: RenderCropFloat {
                        x: 100.0,
                        y: 20.0,
                        width: 80.0,
                        height: 50.0,
                    },
                    blur_radius: 16.0,
                    pixel_size: 16,
                    redact_color: "black".into(),
                    enabled: true,
                },
                RenderPlanMask {
                    id: "mask-pixelate".into(),
                    asset_id: None,
                    start_ms: 0,
                    end_ms: 1000,
                    mode: "pixelate".into(),
                    rect: RenderCropFloat {
                        x: 191.0,     // odd coordinate
                        y: 31.0,      // odd coordinate
                        width: 81.0,  // odd dimension
                        height: 51.0, // odd dimension
                    },
                    blur_radius: 24.0,
                    pixel_size: 8,
                    redact_color: "black".into(),
                    enabled: true,
                },
            ],
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 320,
                height: 240,
                fps: 10,
                ..Default::default()
            }),
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "auto".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };

        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            "test-mask-export-project",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(
            res.is_ok(),
            "export composition with redact, blur, and pixelate masks failed: {:?}",
            res.err()
        );
        assert!(
            out_path.is_file(),
            "exported composition with masks should exist and be created"
        );
        assert!(
            out_path.metadata().unwrap().len() > 0,
            "exported video must not be empty"
        );
    }

    #[test]
    fn test_camera_overlay_odd_dimensions_alignment() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-cam-align-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::create_dir_all(&temp_dir);

        let screen_path = temp_dir.join("screen.mp4");
        let camera_path = temp_dir.join("camera.mp4");
        let out_path = temp_dir.join("aligned_out.mp4");

        // 1-second screen source (320x180)
        let s1 = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x180:rate=10",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&screen_path)
            .status()
            .unwrap();
        assert!(s1.success(), "create screen source");

        // 1-second camera source (320x240)
        let s2 = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=10",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&camera_path)
            .status()
            .unwrap();
        assert!(s2.success(), "create camera source");

        let mut asset_paths = HashMap::new();
        asset_paths.insert("screen-asset".to_string(), screen_path);
        asset_paths.insert("camera-asset".to_string(), camera_path);

        // Canvas 4:5 (240x300) with two overlays having ODD dimensions and float coordinates
        let plan = RenderPlan {
            screen_framing: None,
            project_id: "test-cam-align".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 1000,
            segments: vec![RenderSegment {
                asset_id: "screen-asset".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                source_width: Some(320),
                source_height: Some(180),
            }],
            overlays: vec![
                RenderPlanOverlay {
                    asset_id: "camera-asset".into(),
                    id: None,
                    radius: None,
                    fit: None,
                    role: None,
                    keyframes: Vec::new(),
                    stream_index: Some(0),
                    source_in_ms: 0,
                    source_out_ms: 500,
                    output_start_ms: 0,
                    output_end_ms: 500,
                    speed: 1.0,
                    x: 21.5,
                    y: 35.5,
                    width: 75.0,  // ODD dimension
                    height: 75.0, // ODD dimension
                    shape: "rounded".into(),
                    opacity: 1.0,
                    border_color: Some("#ffffff".into()),
                    border_width: Some(2.0),
                    border_opacity: Some(1.0),
                    border_style: None,
                    border_gradient: None,
                    shadow_enabled: Some(true),
                    shadow_color: Some("#000000".into()),
                    shadow_blur: Some(8.0),
                    shadow_offset_x: Some(0.0),
                    shadow_offset_y: Some(4.0),
                    crop: None,
                    visible: true,
                    preset: None,
                    ..Default::default()
                },
                RenderPlanOverlay {
                    asset_id: "camera-asset".into(),
                    id: None,
                    radius: None,
                    fit: None,
                    role: None,
                    keyframes: Vec::new(),
                    stream_index: Some(0),
                    source_in_ms: 500,
                    source_out_ms: 1000,
                    output_start_ms: 500,
                    output_end_ms: 1000,
                    speed: 1.0,
                    x: 37.3,
                    y: 49.7,
                    width: 81.0,  // ODD dimension
                    height: 81.0, // ODD dimension
                    shape: "circle".into(),
                    opacity: 1.0,
                    border_color: Some("#3884f3".into()),
                    border_width: Some(3.0),
                    border_opacity: Some(0.5),
                    border_style: None,
                    border_gradient: None,
                    shadow_enabled: Some(true),
                    shadow_color: Some("#000000".into()),
                    shadow_blur: Some(12.0),
                    shadow_offset_x: Some(0.0),
                    shadow_offset_y: Some(6.0),
                    crop: None,
                    visible: true,
                    preset: None,
                    ..Default::default()
                },
            ],
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 240,
                height: 300,
                fps: 10,
                aspect_ratio: Some("4:5".into()),
                background: "#070b14".into(),
                padding: 10,
                border_radius: 8,
                shadow: true,
                video_position_y: Some(0.5),
                ..Default::default()
            }),
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            masks: Vec::new(),
            gaps: Vec::new(),
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "none".into(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "auto".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "none".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };

        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            &plan.project_id,
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(
            res.is_ok(),
            "render with odd overlay dimensions: {:?}",
            res.err()
        );
        assert!(out_path.is_file(), "output video exists");

        let validation = validate_export_output(
            &ffprobe,
            &out_path,
            &plan,
            &settings,
            res.expect("rendered").has_audio,
        );
        assert!(validation.is_ok(), "validation: {:?}", validation.err());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_camera_overlay_renders_throughout_duration() {
        use image::GenericImageView;

        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };

        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-cam-render-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::create_dir_all(&temp_dir);

        let screen_path = temp_dir.join("screen.mp4");
        let camera_path = temp_dir.join("camera.mp4");
        let out_path = temp_dir.join("out.mp4");
        let frame_path = temp_dir.join("extracted_frame.png");

        // 1-second solid black screen source (320x240)
        let s1 = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=320x240:r=10:d=1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&screen_path)
            .status()
            .unwrap();
        assert!(s1.success(), "create screen source");

        // 1-second solid red camera source (100x100)
        let s2 = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=100x100:r=10:d=1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&camera_path)
            .status()
            .unwrap();
        assert!(s2.success(), "create camera source");

        let mut asset_paths = HashMap::new();
        asset_paths.insert("screen-asset".to_string(), screen_path);
        asset_paths.insert("camera-asset".to_string(), camera_path);

        let plan = RenderPlan {
            screen_framing: None,
            project_id: "test-cam-render".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 1000,
            segments: vec![RenderSegment {
                asset_id: "screen-asset".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                source_width: Some(320),
                source_height: Some(240),
            }],
            overlays: vec![RenderPlanOverlay {
                asset_id: "camera-asset".into(),
                id: None,
                radius: None,
                fit: None,
                role: None,
                keyframes: Vec::new(),
                stream_index: Some(0),
                source_in_ms: 0,
                source_out_ms: 1000,
                output_start_ms: 0,
                output_end_ms: 1000,
                speed: 1.0,
                x: 50.0,
                y: 50.0,
                width: 100.0,
                height: 100.0,
                shape: "circle".into(),
                opacity: 1.0,
                border_color: Some("#ffffff".into()),
                border_width: Some(2.0),
                border_opacity: Some(1.0),
                border_style: None,
                border_gradient: None,
                shadow_enabled: Some(true),
                shadow_color: Some("#000000".into()),
                shadow_blur: Some(8.0),
                shadow_offset_x: Some(0.0),
                shadow_offset_y: Some(4.0),
                crop: None,
                visible: true,
                preset: None,
                ..Default::default()
            }],
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 320,
                height: 240,
                fps: 10,
                aspect_ratio: None,
                background: "#000000".into(),
                ..Default::default()
            }),
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            masks: Vec::new(),
            gaps: Vec::new(),
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "none".into(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "auto".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "none".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "auto".into(),
        };

        let res = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            &plan.project_id,
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(res.is_ok(), "render camera overlay: {:?}", res.err());
        assert!(out_path.is_file(), "output video exists");

        // Extract a frame at t=0.5s (500ms into the 1s export)
        let extract = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args(["-y", "-ss", "0.5", "-i"])
            .arg(&out_path)
            .args(["-vframes", "1"])
            .arg(&frame_path)
            .status()
            .unwrap();
        assert!(extract.success(), "extract frame at 0.5s");
        assert!(frame_path.is_file(), "frame extracted");

        let img = image::open(&frame_path).expect("open extracted frame");
        // Check pixel at the center of the camera circle: (x = 50 + 50 = 100, y = 50 + 50 = 100)
        let pixel = img.get_pixel(100, 100);
        // Red camera video should produce a high red channel (>= 150) and low blue channel (< 80)
        assert!(
            pixel[0] > 150 && pixel[2] < 80,
            "Center of camera overlay at 0.5s should show camera video (red), but got RGBA: {:?}",
            pixel
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_smart_cut_dense_offgrid_export_is_frame_exact() {
        use std::process::Command;

        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(p) => p,
            Err(_) => return,
        };
        let ffmpeg = ffmpeg.to_string_lossy().to_string();
        let ffprobe = ffprobe.to_string_lossy().to_string();

        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-smartcut-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let screen_path = temp_dir.join("screen.mp4");
        let camera_path = temp_dir.join("camera.mp4");
        let mic_path = temp_dir.join("mic.wav");
        let system_path = temp_dir.join("system.wav");
        let out_path = temp_dir.join("out.mp4");

        let make = |args: &[&str], path: &Path| {
            let status = Command::new(&ffmpeg)
                .args(["-y", "-hide_banner", "-loglevel", "error"])
                .args(args)
                .arg(path)
                .status()
                .expect("run ffmpeg");
            assert!(status.success(), "create fixture {:?}", path);
        };
        make(
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=320x240:r=30:d=12",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ],
            &screen_path,
        );
        make(
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=160x120:r=30:d=12",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ],
            &camera_path,
        );
        make(
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=12",
                "-ac",
                "2",
            ],
            &mic_path,
        );
        make(
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=660:sample_rate=48000:duration=12",
                "-ac",
                "2",
            ],
            &system_path,
        );

        // 40 Smart-Cut-style pieces with off-grid lengths and source holes.
        let mut segments = Vec::new();
        let mut overlays = Vec::new();
        let mut mic_segments = Vec::new();
        let mut system_segments = Vec::new();
        let mut output_ms = 0u64;
        for index in 0..40u64 {
            let duration_ms = 197 + (index % 5);
            let source_in_ms = index * 300;
            let source_out_ms = source_in_ms + duration_ms;
            let output_start_ms = output_ms;
            let output_end_ms = output_ms + duration_ms;
            output_ms = output_end_ms;
            let segment = |asset: &str, out_start: u64, out_end: u64| RenderSegment {
                asset_id: asset.into(),
                stream_index: Some(0),
                volume: Some(1.0),
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms,
                source_out_ms,
                output_start_ms: out_start,
                output_end_ms: out_end,
                source_width: Some(320),
                source_height: Some(240),
            };
            segments.push(segment("screen-asset", output_start_ms, output_end_ms));
            mic_segments.push(segment("mic-asset", output_start_ms, output_end_ms));
            system_segments.push(segment("system-asset", output_start_ms, output_end_ms));
            overlays.push(RenderPlanOverlay {
                asset_id: "camera-asset".into(),
                id: None,
                radius: None,
                fit: None,
                role: None,
                keyframes: Vec::new(),
                stream_index: Some(0),
                source_in_ms,
                source_out_ms,
                output_start_ms,
                output_end_ms,
                speed: 1.0,
                x: 20.0,
                y: 20.0,
                width: 120.0,
                height: 90.0,
                crop: None,
                opacity: 1.0,
                visible: true,
                shape: "rectangle".into(),
                border_width: None,
                border_color: None,
                border_opacity: None,
                border_style: None,
                border_gradient: None,
                shadow_enabled: None,
                shadow_color: None,
                shadow_blur: None,
                shadow_offset_x: None,
                shadow_offset_y: None,
                preset: None,
                ..Default::default()
            });
        }
        let plan = RenderPlan {
            screen_framing: None,
            project_id: "dense-smart-cut".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: output_ms,
            segments,
            gaps: Vec::new(),
            overlays,
            captions: Vec::new(),
            caption_mode: "none".into(),
            chapters: Vec::new(),
            chapter_mode: "none".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(cursor::RenderCanvas {
                width: 320,
                height: 240,
                fps: 30,
                ..Default::default()
            }),
            audio: None,
            audio_tracks: Some(vec![
                RenderPlanAudio {
                    asset_id: "mic-asset".into(),
                    stream_index: Some(0),
                    role: Some("microphone".into()),
                    muted: false,
                    volume: 1.0,
                    segments: mic_segments,
                },
                RenderPlanAudio {
                    asset_id: "system-asset".into(),
                    stream_index: Some(0),
                    role: Some("system_audio".into()),
                    muted: false,
                    volume: 1.0,
                    segments: system_segments,
                },
            ]),
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };

        let asset_paths = HashMap::from([
            ("screen-asset".to_string(), screen_path),
            ("camera-asset".to_string(), camera_path),
            ("mic-asset".to_string(), mic_path),
            ("system-asset".to_string(), system_path),
        ]);
        let settings = ExportSettings {
            preset: "speed".into(),
            codec: "h264".into(),
            encoder: "software".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "none".into(),
            chapter_mode: "none".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "compatibility".into(),
        };
        let res = render_timeline_composition(
            &ffmpeg,
            &out_path,
            &plan,
            &plan.project_id,
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(Path::new(&ffprobe)),
        );
        assert!(res.is_ok(), "dense export: {:?}", res.err());

        let probe = crate::media::probe::probe_media(&ffprobe, &out_path, &plan.project_id)
            .expect("probe output");
        let video = probe
            .streams
            .iter()
            .find(|stream| stream.kind == "video")
            .expect("video stream");
        let audio = probe
            .streams
            .iter()
            .find(|stream| stream.kind == "audio")
            .expect("audio stream");
        let expected_frames = plan.duration_ms.saturating_mul(30).div_ceil(1000);
        let frame_probe = Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-count_frames",
                "-show_entries",
                "stream=nb_read_frames",
                "-of",
                "csv=p=0",
            ])
            .arg(&out_path)
            .output()
            .expect("count output frames");
        let decoded_frames: u64 = String::from_utf8_lossy(&frame_probe.stdout)
            .trim()
            .parse()
            .expect("frame count");
        assert_eq!(decoded_frames, expected_frames, "video frame count");
        let video_ms = video.duration_ms.unwrap_or(0);
        let audio_ms = audio.duration_ms.unwrap_or(0);
        let frame_ms = 1000.0 / 30.0;
        assert!(
            (video_ms as f64 - plan.duration_ms as f64).abs() <= frame_ms,
            "video duration {video_ms} vs {}",
            plan.duration_ms
        );
        assert!(
            (audio_ms as f64 - video_ms as f64).abs() <= frame_ms,
            "audio/video duration skew {audio_ms} vs {video_ms}"
        );

        // The GPU compositor gets the same plan: camera pieces must coalesce
        // into one decode process/slot and the frame count must stay identical.
        let gpu_settings = ExportSettings {
            preset: "speed".into(),
            codec: "h264".into(),
            encoder: "software".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "none".into(),
            chapter_mode: "none".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "gpu".into(),
        };
        let gpu_out_path = temp_dir.join("out-gpu.mp4");
        let gpu_res = render_timeline_composition(
            &ffmpeg,
            &gpu_out_path,
            &plan,
            &plan.project_id,
            &asset_paths,
            &gpu_settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(Path::new(&ffprobe)),
        );
        match gpu_res {
            Ok(_) => {
                let gpu_frames = Command::new(&ffprobe)
                    .args([
                        "-v",
                        "error",
                        "-select_streams",
                        "v:0",
                        "-count_frames",
                        "-show_entries",
                        "stream=nb_read_frames",
                        "-of",
                        "csv=p=0",
                    ])
                    .arg(&gpu_out_path)
                    .output()
                    .expect("count GPU output frames");
                let decoded: u64 = String::from_utf8_lossy(&gpu_frames.stdout)
                    .trim()
                    .parse()
                    .expect("GPU frame count");
                assert_eq!(decoded, expected_frames, "GPU video frame count");
            }
            Err(error) => {
                // No working adapter in this environment: the compatibility
                // path above is still authoritative for the frame contract.
                eprintln!("GPU dense export skipped: {error}");
            }
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    fn layout_keyframe(time_ms: u64, x: f64, y: f64, w: f64, h: f64) -> RenderLayoutKeyframe {
        RenderLayoutKeyframe {
            time_ms,
            x,
            y,
            width: w,
            height: h,
            radius: 0.0,
            opacity: 1.0,
        }
    }

    #[test]
    fn camera_layout_pose_flattens_and_sorts_windows() {
        let plan = RenderPlan {
            screen_framing: None,
            project_id: "pose".into(),
            duration_ms: 10_000,
            segments: Vec::new(),
            gaps: Vec::new(),
            overlays: Vec::new(),
            captions: Vec::new(),
            caption_mode: "none".into(),
            chapters: Vec::new(),
            chapter_mode: "none".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            camera_layouts: vec![
                RenderPlanCameraLayout {
                    id: "later".into(),
                    start_ms: 5_000,
                    end_ms: 7_000,
                    camera: vec![layout_keyframe(6_000, 0.0, 0.0, 100.0, 100.0)],
                    screen: None,
                    source: None,
                },
                RenderPlanCameraLayout {
                    id: "earlier".into(),
                    start_ms: 1_000,
                    end_ms: 3_000,
                    camera: vec![
                        layout_keyframe(2_000, 10.0, 10.0, 50.0, 50.0),
                        layout_keyframe(1_000, 0.0, 0.0, 100.0, 100.0),
                    ],
                    screen: None,
                    source: None,
                },
            ],
            layer_order: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: None,
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "windows".into(),
        };
        let pose = camera_layout_pose(&plan);
        assert_eq!(
            pose.iter()
                .map(|keyframe| keyframe.time_ms)
                .collect::<Vec<_>>(),
            vec![1_000, 2_000, 6_000]
        );
    }

    #[test]
    fn decimate_layout_keyframes_bounds_and_keeps_endpoints() {
        let keyframes: Vec<RenderLayoutKeyframe> = (0..500)
            .map(|index| layout_keyframe(index * 80, 0.0, 0.0, 10.0, 10.0))
            .collect();
        let decimated = decimate_layout_keyframes(&keyframes, 96);
        assert!(decimated.len() <= 96);
        assert_eq!(decimated.first().unwrap().time_ms, 0);
        assert_eq!(decimated.last().unwrap().time_ms, 499 * 80);
        // A short track is returned untouched.
        let short = &keyframes[..40];
        assert_eq!(decimate_layout_keyframes(short, 96).as_slice(), short);
    }

    #[test]
    fn camera_pose_expr_interpolates_inside_span_and_returns_base_outside() {
        // Two keyframes moving x 0→100 over 1–2 s; outside the flattened span
        // the expression must fall back to the base transform.
        let pose = vec![
            layout_keyframe(1_000, 0.0, 0.0, 10.0, 10.0),
            layout_keyframe(2_000, 100.0, 0.0, 10.0, 10.0),
        ];
        let expr = camera_pose_expr(&pose, |keyframe| keyframe.x, 42.0, "t");
        assert!(expr.starts_with("if(between(t,1.000,2.000),"));
        assert!(expr.ends_with(",42.0000)"));
        // The nested lerp carries both endpoints' times and the slope.
        assert!(expr.contains("lt(t,2.000)"));
        assert!(expr.contains("(t-1.000)"));
    }

    #[test]
    fn camera_pose_expr_uses_requested_time_variable() {
        // geq names its timestamp `T`, scale/overlay name it `t` — the same
        // expression must compile under either variable.
        let pose = vec![
            layout_keyframe(0, 0.0, 0.0, 10.0, 10.0),
            layout_keyframe(1_000, 50.0, 0.0, 10.0, 10.0),
        ];
        let expr = camera_pose_expr(&pose, |keyframe| keyframe.opacity, 1.0, "T");
        assert!(expr.contains("between(T,"));
        assert!(!expr.contains("(t,"));
    }

    #[test]
    fn screen_layout_expr_lets_the_last_window_win() {
        // `screen_layout_rect_at` resolves the active window with `rfind`, so
        // the latest overlapping window must sit outermost in the if-chain.
        let later = RenderPlanCameraLayout {
            id: "b".into(),
            start_ms: 2_000,
            end_ms: 4_000,
            camera: Vec::new(),
            screen: Some(vec![
                layout_keyframe(2_000, 0.0, 0.0, 100.0, 100.0),
                layout_keyframe(4_000, 0.0, 0.0, 200.0, 200.0),
            ]),
            source: None,
        };
        let earlier = RenderPlanCameraLayout {
            id: "a".into(),
            start_ms: 0,
            end_ms: 3_000,
            camera: Vec::new(),
            screen: Some(vec![
                layout_keyframe(0, 0.0, 0.0, 500.0, 500.0),
                layout_keyframe(3_000, 0.0, 0.0, 500.0, 500.0),
            ]),
            source: None,
        };
        let layouts: Vec<&RenderPlanCameraLayout> = vec![&earlier, &later];
        let expr = screen_layout_expr(&layouts, |keyframe| keyframe.width, "7.00", "t");
        // Outermost gate belongs to `later` ([2,4)); inside its keyframe span
        // it lerps, outside it defers to the earlier window or the default.
        assert!(expr.starts_with("if(gte(t,2.000)*lt(t,4.000),"));
        assert!(expr.contains("if(gte(t,0.000)*lt(t,3.000),"));
        assert!(expr.ends_with(",7.00))"));
    }

    #[test]
    fn screen_pose_rect_at_lerps_and_misses_outside_span() {
        let keyframes = vec![
            layout_keyframe(1_000, 0.0, 0.0, 100.0, 100.0),
            layout_keyframe(2_000, 50.0, 10.0, 200.0, 300.0),
        ];
        let (x, y, w, h) = screen_pose_rect_at(&keyframes, 1_500.0).unwrap();
        assert_eq!((x, y, w, h), (25.0, 5.0, 150.0, 200.0));
        assert_eq!(
            screen_pose_rect_at(&keyframes, 2_500.0),
            None,
            "frames past the last keyframe fall back to the base rect"
        );
        assert_eq!(screen_pose_rect_at(&keyframes, 500.0), None);
        // Exact endpoints return the keyframe rects.
        assert_eq!(
            screen_pose_rect_at(&keyframes, 2_000.0),
            Some((50.0, 10.0, 200.0, 300.0))
        );
    }

    #[test]
    fn even_layout_expr_forces_even_dimensions() {
        let expr = even_layout_expr("if(t,101,51)");
        assert_eq!(expr, "max(2,floor((if(t,101,51))/2)*2)");
    }

    fn framing_test_keyframe(
        time_ms: u64,
        source_x: f64,
        source_width: f64,
        dest: (f64, f64, f64, f64),
    ) -> RenderPlanScreenFramingKeyframe {
        RenderPlanScreenFramingKeyframe {
            time_ms,
            source_x,
            source_y: 0.0,
            source_width,
            source_height: 1.0,
            dest_x: dest.0,
            dest_y: dest.1,
            dest_width: dest.2,
            dest_height: dest.3,
        }
    }

    fn framing_test_canvas() -> cursor::RenderCanvas {
        cursor::RenderCanvas {
            width: 1080,
            height: 1920,
            fps: 10,
            ..Default::default()
        }
    }

    #[test]
    fn framing_uniform_fill_stage_crops_and_scales_with_sendcmd_when_moving() {
        let canvas = framing_test_canvas();
        let window = CompositionWindow::from_frames(0, 20, 10);
        let cover_width = (1080.0 * 9.0 / 16.0) / 1920.0;
        let fill = (0.0, 0.0, 1080.0, 1920.0);
        let track = screen_framing::ScreenFramingTrack {
            framing: RenderPlanScreenFraming {
                windows: vec![RenderPlanScreenFramingWindow {
                    start_ms: 0,
                    end_ms: 2_000,
                    mode: "fill".into(),
                    keyframes: vec![
                        framing_test_keyframe(0, 0.05, cover_width, fill),
                        framing_test_keyframe(2_000, 0.55, cover_width, fill),
                    ],
                }],
            },
            fit_rect: (0.0, 656.0, 1080.0, 608.0),
        };
        let mut filters = Vec::new();
        let mut guards = Vec::new();
        let out = push_framing_uniform_fill_stage(
            &mut filters,
            "[src]",
            &canvas,
            &window,
            &track,
            (1920, 1080),
            "framing-test",
            &mut guards,
        )
        .expect("framing stage");
        assert_eq!(out, "[framed_plate]");
        assert_eq!(filters.len(), 1);
        let filter = &filters[0];
        // sendcmd sits before the crop so a command lands on its own frame.
        assert!(filter.starts_with("[src]sendcmd=f='"));
        assert!(filter.contains("crop@sf=w="));
        assert!(filter.contains(":exact=1,scale=1080:1920:flags=bicubic"));
        assert!(filter.ends_with("[framed_plate]"));
        assert_eq!(guards.len(), 1);
        let script = std::fs::read_to_string(&guards[0].0).expect("script readable");
        assert!(script.contains("crop@sf w "));
        assert!(script.contains("crop@sf h "));
        assert!(script.contains("crop@sf x "));
        assert!(script.contains("crop@sf y "));
        // The crop follows the cursor across the frames: several moves.
        assert!(script.lines().count() >= 8);
    }

    #[test]
    fn framing_uniform_fill_stage_uses_a_plain_crop_when_static() {
        let canvas = framing_test_canvas();
        let window = CompositionWindow::from_frames(0, 20, 10);
        let fill = (0.0, 0.0, 1080.0, 1920.0);
        let track = screen_framing::ScreenFramingTrack {
            framing: RenderPlanScreenFraming {
                windows: vec![RenderPlanScreenFramingWindow {
                    start_ms: 0,
                    end_ms: 2_000,
                    mode: "fill".into(),
                    keyframes: vec![
                        framing_test_keyframe(0, 0.3, 0.316, fill),
                        framing_test_keyframe(2_000, 0.3, 0.316, fill),
                    ],
                }],
            },
            fit_rect: (0.0, 656.0, 1080.0, 608.0),
        };
        let mut filters = Vec::new();
        let mut guards = Vec::new();
        let out = push_framing_uniform_fill_stage(
            &mut filters,
            "[src]",
            &canvas,
            &window,
            &track,
            (1920, 1080),
            "framing-test",
            &mut guards,
        )
        .expect("framing stage");
        assert_eq!(out, "[framed_plate]");
        assert!(guards.is_empty(), "a static crop needs no sendcmd script");
        assert!(filters[0].starts_with("[src]crop="));
        assert!(!filters[0].contains("sendcmd"));
        assert!(filters[0].contains("scale=1080:1920"));
    }

    #[test]
    fn framing_mixed_stage_composes_the_scaled_screen_over_the_background() {
        let canvas = framing_test_canvas();
        let window = CompositionWindow::from_frames(0, 10, 10);
        let plan = valid_plan();
        let track = screen_framing::ScreenFramingTrack {
            framing: RenderPlanScreenFraming {
                windows: vec![RenderPlanScreenFramingWindow {
                    start_ms: 0,
                    end_ms: 1_000,
                    mode: "transition".into(),
                    keyframes: vec![
                        framing_test_keyframe(0, 0.0, 1.0, (0.0, 656.0, 1080.0, 608.0)),
                        framing_test_keyframe(1_000, 0.05, 0.3164, (0.0, 0.0, 1080.0, 1920.0)),
                    ],
                }],
            },
            fit_rect: (0.0, 656.0, 1080.0, 608.0),
        };
        let mut filters = Vec::new();
        let mut guards = Vec::new();
        push_framing_mixed_stage(
            &mut filters,
            "[framing_src_grid]",
            &plan,
            &canvas,
            &window,
            &track,
            (1920, 1080),
            false,
            "",
            "1.000000",
            None,
            None,
            "#000000",
            "framing-test",
            &mut guards,
        )
        .expect("mixed framing stage");
        let graph = filters.join("\n");
        assert!(graph.contains("[framing_src_grid]setpts=N[framing_src_abs]"));
        assert!(
            graph.contains("scale=w='max(2,floor((if(lt(t,"),
            "graph was:\n{graph}"
        );
        assert!(graph.contains(":eval=frame:flags=bicubic"));
        assert!(graph.contains("overlay=x='if(lt(t,"));
        assert!(graph.contains("color=c=#000000:s=1080x1920"));
        assert!(graph.contains("[framing_composed]setsar=1[canvas_base]"));
        // The source crop moves along the transition (sendcmd script written).
        assert_eq!(guards.len(), 1);
        let script = std::fs::read_to_string(&guards[0].0).expect("script readable");
        assert!(script.contains("crop@sf w "));
    }

    #[test]
    fn framing_mixed_stage_applies_user_zoom_on_the_canvas_plate() {
        let canvas = framing_test_canvas();
        let window = CompositionWindow::from_frames(0, 10, 10);
        let mut plan = valid_plan();
        plan.zoom_segments = vec![RenderPlanZoomSegment {
            id: "zoom-1".into(),
            start_ms: 0,
            end_ms: 1_000,
            target: RenderCropFloat {
                x: 0.0,
                y: 0.0,
                width: 540.0,
                height: 960.0,
            },
            scale: 2.0,
            easing: "linear".into(),
            transition_in_ms: 0,
            transition_out_ms: 0,
            enabled: true,
            mode: "manual".into(),
            source: "manual".into(),
            preset: "manual-only".into(),
            follow_deadzone_percent: None,
            follow_smoothing_alpha: None,
            label: None,
            from_target: None,
            from_scale: None,
            keyframes: None,
            motion_plan: None,
            style: None,
            loupe: None,
        }];
        let fill = (0.0, 0.0, 1080.0, 1920.0);
        let track = screen_framing::ScreenFramingTrack {
            framing: RenderPlanScreenFraming {
                windows: vec![RenderPlanScreenFramingWindow {
                    start_ms: 0,
                    end_ms: 1_000,
                    mode: "fill".into(),
                    keyframes: vec![
                        framing_test_keyframe(0, 0.3, 0.316, fill),
                        framing_test_keyframe(1_000, 0.3, 0.316, fill),
                    ],
                }],
            },
            fit_rect: (0.0, 656.0, 1080.0, 608.0),
        };
        let mut filters = Vec::new();
        let mut guards = Vec::new();
        push_framing_mixed_stage(
            &mut filters,
            "[framing_src_grid]",
            &plan,
            &canvas,
            &window,
            &track,
            (1920, 1080),
            true,
            "",
            "1.000000",
            None,
            None,
            "#000000",
            "framing-test",
            &mut guards,
        )
        .expect("mixed framing stage");
        let graph = filters.join("\n");
        assert!(graph.contains("[framing_composed]format=yuv420p[zoom_src]"));
        assert!(graph.contains("[canvas_base]"));
        assert!(!graph.contains("[framing_composed]setsar=1[canvas_base]"));
    }

    /// End-to-end compatibility render of a smart-fill (ADR 024) project: a
    /// 16:9 recording on a 9:16 canvas must fill the whole canvas with the
    /// centred cover crop (the green middle band of the three-band source),
    /// not letterbox the recording over the background.
    #[test]
    fn test_smart_fill_compat_renders_full_bleed_cover() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(path) => path,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(path) => path,
            Err(_) => return,
        };
        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-smart-fill-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let screen_path = temp_dir.join("screen.mp4");
        let source_filter = "color=c=black:s=640x360:r=10:d=1,\
drawbox=x=0:y=0:w=214:h=360:color=red:t=fill,\
drawbox=x=214:y=0:w=212:h=360:color=green:t=fill,\
drawbox=x=426:y=0:w=214:h=360:color=blue:t=fill";
        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args(["-y", "-f", "lavfi", "-i", source_filter])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&screen_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate smart fill test media");

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-screen".to_string(), screen_path);

        let canvas = cursor::RenderCanvas {
            width: 360,
            height: 640,
            fps: 10,
            background: "#000000".into(),
            ..Default::default()
        };
        let cover_width = (360.0 * 9.0 / 16.0) / 640.0;
        let cover_x = (1.0 - cover_width) / 2.0;
        let fill = (0.0, 0.0, 360.0, 640.0);
        let framing = RenderPlanScreenFraming {
            windows: vec![RenderPlanScreenFramingWindow {
                start_ms: 0,
                end_ms: 1_000,
                mode: "fill".into(),
                keyframes: vec![
                    RenderPlanScreenFramingKeyframe {
                        time_ms: 0,
                        source_x: cover_x,
                        source_y: 0.0,
                        source_width: cover_width,
                        source_height: 1.0,
                        dest_x: fill.0,
                        dest_y: fill.1,
                        dest_width: fill.2,
                        dest_height: fill.3,
                    },
                    RenderPlanScreenFramingKeyframe {
                        time_ms: 1_000,
                        source_x: cover_x,
                        source_y: 0.0,
                        source_width: cover_width,
                        source_height: 1.0,
                        dest_x: fill.0,
                        dest_y: fill.1,
                        dest_width: fill.2,
                        dest_height: fill.3,
                    },
                ],
            }],
        };
        let make_plan = |screen_framing: Option<RenderPlanScreenFraming>| RenderPlan {
            screen_framing,
            project_id: "test-smart-fill".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 1_000,
            segments: vec![RenderSegment {
                asset_id: "asset-screen".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 1_000,
                output_start_ms: 0,
                output_end_ms: 1_000,
                source_width: Some(640),
                source_height: Some(360),
            }],
            gaps: Vec::new(),
            overlays: Vec::new(),
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "embed".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(canvas.clone()),
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };
        let settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "software".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "compatibility".into(),
        };
        let extract_frame = |output_path: &std::path::Path| -> Vec<u8> {
            let output = crate::process::create_command(&*ffmpeg.to_string_lossy())
                .args(["-y", "-ss", "0.5", "-i"])
                .arg(output_path)
                .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
                .output()
                .unwrap();
            assert!(output.status.success(), "extract smart fill frame");
            assert_eq!(output.stdout.len(), 360 * 640 * 3);
            output.stdout
        };
        let is_green = |pixel: (u8, u8, u8)| pixel.1 > 90 && pixel.0 < 80 && pixel.2 < 80;

        let filled_path = temp_dir.join("smart_fill.mp4");
        let result = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &filled_path,
            &make_plan(Some(framing)),
            "test-smart-fill",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(
            result.is_ok(),
            "smart fill render failed: {:?}",
            result.err()
        );
        let filled = extract_frame(&filled_path);
        for (x, y) in [(5usize, 5usize), (180, 40), (180, 320), (350, 630)] {
            let i = (y * 360 + x) * 3;
            let pixel = (filled[i], filled[i + 1], filled[i + 2]);
            assert!(
                is_green(pixel),
                "smart fill should cover ({x},{y}) with the centred green band, got {pixel:?}"
            );
        }

        // Same plan without framing stays letterboxed: the top-left corner is
        // the black canvas background, not the screen.
        let fit_path = temp_dir.join("smart_fit.mp4");
        let result = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &fit_path,
            &make_plan(None),
            "test-smart-fill",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(
            result.is_ok(),
            "legacy fit render failed: {:?}",
            result.err()
        );
        let fit = extract_frame(&fit_path);
        let corner = (fit[0], fit[1], fit[2]);
        assert!(
            !is_green(corner),
            "legacy fit should leave the canvas background at the corner, got {corner:?}"
        );
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// End-to-end compatibility render of a mixed smart-fill pass: the first
    /// second fills the canvas (cover crop), the second falls back to the
    /// legacy fitted letterbox. Exercises the mixed stage's per-frame crop
    /// `sendcmd`, `eval=frame` destination expressions and background composite.
    #[test]
    fn test_smart_fill_mixed_pass_switches_between_fill_and_fit() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(path) => path,
            Err(_) => return,
        };
        let ffprobe = match crate::media::resolve_executable("ffprobe") {
            Ok(path) => path,
            Err(_) => return,
        };
        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-smart-mixed-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let screen_path = temp_dir.join("screen.mp4");
        let source_filter = "color=c=black:s=640x360:r=10:d=2,\
drawbox=x=0:y=0:w=214:h=360:color=red:t=fill,\
drawbox=x=214:y=0:w=212:h=360:color=green:t=fill,\
drawbox=x=426:y=0:w=214:h=360:color=blue:t=fill";
        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args(["-y", "-f", "lavfi", "-i", source_filter])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&screen_path)
            .status()
            .unwrap();
        assert!(status.success(), "generate mixed smart fill test media");

        let mut asset_paths = HashMap::new();
        asset_paths.insert("asset-screen".to_string(), screen_path);
        let canvas = cursor::RenderCanvas {
            width: 360,
            height: 640,
            fps: 10,
            background: "#000000".into(),
            ..Default::default()
        };
        let cover_width = (360.0 * 9.0 / 16.0) / 640.0;
        let cover_x = (1.0 - cover_width) / 2.0;
        let fill = (0.0, 0.0, 360.0, 640.0);
        let fill_keyframe = |time_ms: u64| RenderPlanScreenFramingKeyframe {
            time_ms,
            source_x: cover_x,
            source_y: 0.0,
            source_width: cover_width,
            source_height: 1.0,
            dest_x: fill.0,
            dest_y: fill.1,
            dest_width: fill.2,
            dest_height: fill.3,
        };
        let plan = RenderPlan {
            screen_framing: Some(RenderPlanScreenFraming {
                windows: vec![RenderPlanScreenFramingWindow {
                    start_ms: 0,
                    end_ms: 1_000,
                    mode: "fill".into(),
                    keyframes: vec![fill_keyframe(0), fill_keyframe(1_000)],
                }],
            }),
            project_id: "test-smart-mixed".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 2_000,
            segments: vec![RenderSegment {
                asset_id: "asset-screen".into(),
                stream_index: Some(0),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                volume_keyframes: None,
                audio_filter: None,
                speed: 1.0,
                source_in_ms: 0,
                source_out_ms: 2_000,
                output_start_ms: 0,
                output_end_ms: 2_000,
                source_width: Some(640),
                source_height: Some(360),
            }],
            gaps: Vec::new(),
            overlays: Vec::new(),
            captions: Vec::new(),
            caption_mode: "burn-in".into(),
            chapters: Vec::new(),
            chapter_mode: "embed".into(),
            masks: Vec::new(),
            zoom_segments: Vec::new(),
            cursor_effects: Vec::new(),
            overlay_render_plan: None,
            canvas: Some(canvas),
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        };
        let settings = ExportSettings {
            preset: "balanced".into(),
            codec: "h264".into(),
            encoder: "software".into(),
            container: "mp4".into(),
            resolution: "canvas".into(),
            frame_rate: "project".into(),
            prores_profile: "hq".into(),
            caption_mode: "burn-in".into(),
            chapter_mode: "embed".into(),
            range: None,
            keystroke_overlay: None,
            renderer: "compatibility".into(),
        };
        let out_path = temp_dir.join("smart_mixed.mp4");
        let result = render_timeline_composition(
            &ffmpeg.to_string_lossy(),
            &out_path,
            &plan,
            "test-smart-mixed",
            &asset_paths,
            &settings,
            encoding::ExportEncoder::Software,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &|_| {},
            None,
            Some(&ffprobe),
        );
        assert!(
            result.is_ok(),
            "mixed smart fill render failed: {:?}",
            result.err()
        );
        let frame_at = |at_s: &str| -> Vec<u8> {
            let output = crate::process::create_command(&*ffmpeg.to_string_lossy())
                .args(["-y", "-ss", at_s, "-i"])
                .arg(&out_path)
                .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
                .output()
                .unwrap();
            assert!(output.status.success(), "extract mixed smart fill frame");
            assert_eq!(output.stdout.len(), 360 * 640 * 3);
            output.stdout
        };
        let pixel = |frame: &[u8], x: usize, y: usize| -> (u8, u8, u8) {
            let i = (y * 360 + x) * 3;
            (frame[i], frame[i + 1], frame[i + 2])
        };
        let is_green = |p: (u8, u8, u8)| p.1 > 90 && p.0 < 80 && p.2 < 80;
        let is_dark = |p: (u8, u8, u8)| p.0 < 50 && p.1 < 50 && p.2 < 50;

        let filled = frame_at("0.5");
        assert!(
            is_green(pixel(&filled, 5, 5)),
            "fill frame corner should be green"
        );
        assert!(
            is_green(pixel(&filled, 180, 320)),
            "fill frame centre should be green"
        );

        let fitted = frame_at("1.6");
        assert!(
            is_dark(pixel(&fitted, 5, 5)),
            "fit frame corner should be the black background, got {:?}",
            pixel(&fitted, 5, 5)
        );
        assert!(
            is_green(pixel(&fitted, 180, 320)),
            "fit frame centre should still show the centred green band, got {:?}",
            pixel(&fitted, 180, 320)
        );
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
