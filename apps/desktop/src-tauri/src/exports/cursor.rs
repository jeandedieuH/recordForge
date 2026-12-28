use std::collections::HashMap;
use std::sync::Arc;

use cursor_engine::CursorTelemetryFile;

use resvg::tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};
use resvg::usvg;

use super::camera::{self, ZoomTransformState};
use super::screen_framing::{evaluate_screen_framing, ScreenFramingPose, ScreenFramingTrack};
use super::{RenderPlanZoomSegment, RenderSegment};

// Re-export the canonical cursor settings so the renderer and engine share the
// same type and defaults.
pub use cursor_engine::CursorSettings;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct RenderCanvas {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    #[serde(default = "default_canvas_background")]
    pub background: String,
    #[serde(default)]
    pub padding: u32,
    #[serde(default)]
    pub border_radius: u32,
    #[serde(default)]
    pub shadow: bool,
    #[serde(default)]
    pub shadow_color: Option<String>,
    #[serde(default)]
    pub shadow_blur: Option<f64>,
    #[serde(default)]
    pub shadow_offset_x: Option<f64>,
    #[serde(default)]
    pub shadow_offset_y: Option<f64>,
    #[serde(default)]
    pub background_blur: Option<f64>,
    #[serde(default)]
    pub background_dim: Option<f64>,
    #[serde(default)]
    pub background_fit: Option<String>,
    #[serde(default)]
    pub aspect_ratio: Option<String>,
    #[serde(default)]
    pub video_position_y: Option<f64>,
    /// Smart fill screen framing settings (ADR 024). Absent = Auto; the resolved
    /// framing keyframes live on the render plan.
    #[serde(default)]
    pub screen_framing: Option<RenderScreenFramingSettings>,
    /// Frame border (spec-010 canvas styling). `border_style` selects the
    /// treatment, `border_gradient` carries the ramp for `gradient`.
    #[serde(default)]
    pub border_width: Option<f64>,
    #[serde(default)]
    pub border_color: Option<String>,
    #[serde(default)]
    pub border_opacity: Option<f64>,
    #[serde(default)]
    pub border_style: Option<String>,
    #[serde(default)]
    pub border_gradient: Option<RenderBorderGradient>,
    /// Zoom clarity (ADR 020): `off` | `auto` | `strong`. Governs the RCAS
    /// sharpening applied when a zoom crop is upscaled past the source.
    #[serde(default)]
    pub zoom_sharpening: Option<String>,
    /// Motion blur shutters for cursor / zoom / pan (Pro, ADR 020).
    #[serde(default)]
    pub motion_blur: Option<RenderMotionBlur>,
    pub cursor_settings: CursorSettings,
}

/// Smart fill screen framing settings (ADR 024) carried on the canvas.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct RenderScreenFramingSettings {
    pub mode: String,
    pub intensity: f64,
}

impl Default for RenderScreenFramingSettings {
    fn default() -> Self {
        Self {
            mode: "auto".into(),
            intensity: 1.5,
        }
    }
}

/// Per-motion-source shutter strengths (`0` = off, `1` = 60 ms reference exposure).
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct RenderMotionBlur {
    pub enabled: bool,
    pub cursor: f64,
    pub zoom: f64,
    pub pan: f64,
}

impl RenderMotionBlur {
    /// True when the plan asks for any non-zero blur shutter.
    pub fn is_active(&self) -> bool {
        self.enabled && (self.cursor > 0.0 || self.zoom > 0.0 || self.pan > 0.0)
    }
}

/// Two-colour ramp for a `gradient` border. `angle` is degrees clockwise from
/// the top of the frame (135° runs top-left → bottom-right).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderBorderGradient {
    pub from: String,
    pub to: String,
    #[serde(default = "default_border_gradient_angle")]
    pub angle: f64,
}

fn default_border_gradient_angle() -> f64 {
    135.0
}

fn default_canvas_background() -> String {
    "linear-gradient(135deg, #10b981 0%, #06b6d4 50%, #3b82f6 100%)".into()
}

#[derive(Debug, Clone, Copy)]
struct Rgba {
    red: u8,
    green: u8,
    blue: u8,
    alpha: f32,
}

impl Rgba {
    fn with_alpha(self, alpha: f64) -> Self {
        Self {
            alpha: (self.alpha * alpha as f32).clamp(0.0, 1.0),
            ..self
        }
    }
}

/// Destination buffer for one cursor raster. `origin` is the canvas-space
/// position of the buffer's (0,0); full-canvas rendering uses (0,0), while the
/// tiled export path renders only the cursor's bounds into a small buffer.
struct DrawTarget<'a> {
    frame: &'a mut [u8],
    stride_w: u32,
    height: u32,
    canvas_w: u32,
    canvas_h: u32,
    origin_x: i32,
    origin_y: i32,
}

impl<'a> DrawTarget<'a> {
    #[cfg(test)]
    fn full_canvas(frame: &'a mut [u8], canvas_w: u32, canvas_h: u32) -> Self {
        Self {
            frame,
            stride_w: canvas_w,
            height: canvas_h,
            canvas_w,
            canvas_h,
            origin_x: 0,
            origin_y: 0,
        }
    }

    fn tile(
        frame: &'a mut [u8],
        width: u32,
        height: u32,
        canvas_w: u32,
        canvas_h: u32,
        origin_x: i32,
        origin_y: i32,
    ) -> Self {
        Self {
            frame,
            stride_w: width,
            height,
            canvas_w,
            canvas_h,
            origin_x,
            origin_y,
        }
    }
}

/// A pixel-aligned rectangle used to clip all cursor drawing to the fitted
/// recorded video screen. Respects canvas border_radius for rounded video corners.
#[derive(Debug, Clone, Copy)]
struct ClipRect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    border_radius: u32,
}

impl ClipRect {
    fn contains(&self, px: i32, py: i32) -> bool {
        if px < self.x as i32
            || px >= (self.x + self.w) as i32
            || py < self.y as i32
            || py >= (self.y + self.h) as i32
        {
            return false;
        }
        if self.border_radius == 0 {
            return true;
        }
        let r = self.border_radius.min(self.w / 2).min(self.h / 2) as i32;
        if r <= 0 {
            return true;
        }
        let left = self.x as i32;
        let right = (self.x + self.w) as i32 - 1;
        let top = self.y as i32;
        let bottom = (self.y + self.h) as i32 - 1;

        if px < left + r && py < top + r {
            let dx = (left + r) - px;
            let dy = (top + r) - py;
            return dx * dx + dy * dy <= r * r;
        }
        if px > right - r && py < top + r {
            let dx = px - (right - r);
            let dy = (top + r) - py;
            return dx * dx + dy * dy <= r * r;
        }
        if px < left + r && py > bottom - r {
            let dx = (left + r) - px;
            let dy = py - (bottom - r);
            return dx * dx + dy * dy <= r * r;
        }
        if px > right - r && py > bottom - r {
            let dx = px - (right - r);
            let dy = py - (bottom - r);
            return dx * dx + dy * dy <= r * r;
        }
        true
    }
}

/// Integer blit box and phase for one cursor asset at a canvas position.
struct CursorDrawGeometry {
    scale_bin: u32,
    x0: i32,
    y0: i32,
    width: u32,
    height: u32,
    phase_x: u8,
    phase_y: u8,
}

/// A software-rasterized cursor ready to be composited onto the export frame.
/// The quarter-pixel phase is baked into `data`; the float hotspot lives in
/// `draw_cursor`, so blitting only needs an integer origin.
#[derive(Debug, Clone)]
struct RasterizedCursor {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

/// One entry of the bounded raster LRU — a cursor bitmap pre-shifted by a
/// quarter-pixel phase so subpixel positions do not re-rasterize.
#[derive(Debug, Clone)]
struct RasterCacheEntry {
    asset_id: String,
    scale_bin: u32,
    phase_x: u8,
    phase_y: u8,
    cursor: Arc<RasterizedCursor>,
}

/// One sub-frame pose along the cursor's shutter window, ready for linear
/// premultiplied shutter accumulation.
#[derive(Debug, Clone, Copy)]
struct CursorMotionSample {
    x: f64,
    y: f64,
    scale: f64,
    /// Normalized shutter weight (`sum(weights) == 1.0`).
    weight: f32,
}

const RASTER_CACHE_CAPACITY: usize = 256;

/// Hash of every cursor setting that changes the generated SVG document — the
/// usvg tree is shared per (asset id, style hash), not per scale.
fn cursor_style_hash(settings: &CursorSettings) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    settings.fill_color.hash(&mut hasher);
    settings.stroke_color.hash(&mut hasher);
    settings.stroke_width.to_bits().hash(&mut hasher);
    settings.fill_opacity.to_bits().hash(&mut hasher);
    settings.stroke_opacity.to_bits().hash(&mut hasher);
    settings.shadow_enabled.hash(&mut hasher);
    settings.shadow_color.hash(&mut hasher);
    settings.shadow_blur.to_bits().hash(&mut hasher);
    settings.shadow_offset_x.to_bits().hash(&mut hasher);
    settings.shadow_offset_y.to_bits().hash(&mut hasher);
    settings.shadow_opacity.to_bits().hash(&mut hasher);
    hasher.finish()
}

/// One fitted screen rect and the absolute output window it applies to —
/// exported layouts switch between the full area and the side-by-side slot as
/// camera overlays come and go, and the cursor mapping must follow.
#[derive(Debug, Clone, Copy)]
pub struct ScreenRectWindow {
    pub start_ms: u64,
    pub end_ms: u64,
    pub rect: (f64, f64, f64, f64),
}

/// Resolved clip rect + telemetry fit scale for one layout window.
/// `rect` is the unrounded display rect the zoompan output surface is drawn
/// into — equal to the surface rect except inside layout windows (e.g.
/// side-by-side) where the graph rescales it.
#[derive(Debug, Clone, Copy)]
struct ScreenRectEntry {
    start_ms: f64,
    end_ms: f64,
    clip: ClipRect,
    fit_scale: f64,
    rect: (f64, f64, f64, f64),
}

#[derive(Debug, Clone)]
pub struct CursorRenderer {
    settings: CursorSettings,
    /// Shared per-telemetry engine — several export ranges of one capture
    /// reuse the same normalized event pipeline. `Mutex` because the engine's
    /// interior smoothing cache (`RefCell`) is not `Sync`.
    pub(crate) engine: Arc<std::sync::Mutex<cursor_engine::CursorEngine>>,
    /// Telemetry source dimensions, cached at construction so per-frame
    /// mapping does not take the engine lock.
    telemetry_source_w: f64,
    telemetry_source_h: f64,
    /// Captured cursor shapes for recorded/optimized shape resolution.
    telemetry_shapes: Vec<cursor_engine::CursorShapeInfo>,
    segments: Vec<RenderSegment>,
    zoom_segments: Vec<RenderPlanZoomSegment>,
    canvas_width: u32,
    canvas_height: u32,
    canvas_padding: u32,
    /// Canvas frame rate, used to size the cursor's shutter window.
    fps: u32,
    /// Motion-blur shutters from the canvas settings (M2 #1). `None` or a zero
    /// cursor shutter keeps the single-pose path, so a plan without blur pays
    /// nothing.
    motion_blur: Option<RenderMotionBlur>,
    /// The recorded video screen in full-canvas coordinates. Cursor drawing is
    /// clipped to this rectangle unless a zoom effect expands the view to the
    /// full canvas.
    video_screen: ClipRect,
    /// Unrounded canvas rect for `video_screen`; used for the zoompan surface
    /// registration where pixel-exact float math matters.
    video_screen_rect: (f64, f64, f64, f64),
    /// Pixel dimensions of the zoompan output surface (`s=` argument): the
    /// rounded primary screen rect, or the full canvas for fullscreen exports.
    zoompan_out_w: f64,
    zoompan_out_h: f64,
    /// Pixel dimensions of the stream entering the zoom stage (`screen_w ×
    /// screen_h` on compat and 1× GPU; detail-plane `content_w × content_h` on
    /// GPU when zoom clarity is active). Used by `map_source_point` so the
    /// integer crop matches the exact surface being zoomed.
    zoom_input_w: f64,
    zoom_input_h: f64,
    /// `settings.scale` clamped once; the per-frame scale multiplies it by the
    /// active window's fit scale so the cursor resizes with the video slot.
    cursor_scale_factor: f64,
    /// Telemetry→pixel fit scale for `video_screen`, kept for the
    /// single-rect fast path and the no-window fallback.
    base_fit_scale: f64,
    /// Sorted, non-overlapping absolute output windows for renders whose
    /// layout changes over time; empty keeps the single `video_screen` rect.
    video_screen_windows: Vec<ScreenRectEntry>,
    /// Style hash of the cursor settings baked into the SVG document (fill,
    /// stroke, opacities, shadow). Constant per renderer.
    style_hash: u64,
    /// Shadow padding in viewBox units, sized for the blur extent and offset
    /// so the shadow never clips at any render scale.
    shadow_pad_vb: f64,
    /// Parsed usvg trees keyed by (asset id, style hash) — parsing is the
    /// expensive step; scales and phases reuse the same tree.
    tree_cache: HashMap<(String, u64), usvg::Tree>,
    /// Bounded LRU of rendered rasters keyed by (asset, scale bin, quarter-px
    /// phase). Insertion order doubles as recency order (back = newest).
    raster_cache: Vec<RasterCacheEntry>,
    /// Reusable linear premultiplied RGBA accumulation buffer for cursor motion
    /// blur so moving frames avoid per-frame heap allocations.
    blur_accum: Vec<f32>,
    /// Smart fill framing track (ADR 024): when present, source points map
    /// through the framing pose (source sub-rect → canvas dest rect) instead of
    /// the fitted screen rect, matching the canvas-sized framed plate.
    framing: Option<ScreenFramingTrack>,
}

/// Screen placement the cursor maps through at one output time.
#[derive(Debug, Clone)]
enum CursorScreenPose {
    /// Legacy fitted screen rect (or a camera-layout / side-by-side window).
    Fit {
        clip: ClipRect,
        fit_scale: f64,
        rect: (f64, f64, f64, f64),
    },
    /// Smart fill: pose destination rect in canvas px + source sub-rect.
    Framed {
        clip: ClipRect,
        pose: ScreenFramingPose,
    },
}

impl CursorScreenPose {
    fn clip(&self) -> ClipRect {
        match self {
            CursorScreenPose::Fit { clip, .. } => *clip,
            CursorScreenPose::Framed { clip, .. } => *clip,
        }
    }
}

impl CursorRenderer {
    /// Map a telemetry source point through the exact integer crop zoompan
    /// applies (truncate + chroma snap), so the cursor stays pixel-registered
    /// with the zoomed video. Returns the canvas position and the
    /// output-pixels-per-input-pixel ratio for cursor artwork scaling.
    ///
    /// sws_scale is center-aligned: an input pixel center at `p` lands at
    /// `((p - crop_origin) + 0.5) * out / crop_size - 0.5` on the zoompan
    /// output surface.
    fn map_source_point(
        &self,
        transform: &ZoomTransformState,
        source_x: f64,
        source_y: f64,
        screen: &CursorScreenPose,
    ) -> (f64, f64, f64) {
        let (clip, rect, fit_scale) = match screen {
            CursorScreenPose::Fit {
                clip,
                fit_scale,
                rect,
            } => (*clip, *rect, *fit_scale),
            CursorScreenPose::Framed { pose, .. } => {
                return self.map_source_point_framed(transform, source_x, source_y, pose);
            }
        };
        let source_w = self.telemetry_source_w.max(1.0);
        let source_h = self.telemetry_source_h.max(1.0);

        // No zoom activity: keep the aspect-fitted placement unchanged.
        if transform.scale <= 1.0001 && transform.progress < 1e-4 {
            let (x, y) = self.fit_source_point_in(source_x, source_y, clip);
            return (x, y, fit_scale);
        }

        // First aspect-fit telemetry into the stream surface that actually
        // enters the zoom stage (matching FFmpeg's `scale=...:decrease,pad=...`
        // and GPU decode). Keeping the letterbox offset avoids a sudden jump
        // when zoom starts on a source whose aspect differs from `screen_rect`.
        let in_w = self.zoom_input_w.max(1.0);
        let in_h = self.zoom_input_h.max(1.0);
        let in_fit_scale = (in_w / source_w).min(in_h / source_h);
        let in_offset_x = (in_w - source_w * in_fit_scale) / 2.0;
        let in_offset_y = (in_h - source_h * in_fit_scale) / 2.0;

        let (ix, iy, iw, ih) = camera::zoompan_integer_crop(
            (
                transform.crop_x,
                transform.crop_y,
                transform.crop_w,
                transform.crop_h,
            ),
            in_w,
            in_h,
            self.canvas_width as f64,
            self.canvas_height as f64,
            // format=yuv420p is inserted before every zoompan in the graph, so
            // the chroma snap is always one pixel in each axis.
            1,
            1,
        );
        let px = (in_offset_x + source_x.clamp(0.0, source_w) * in_fit_scale).clamp(0.0, in_w);
        let py = (in_offset_y + source_y.clamp(0.0, source_h) * in_fit_scale).clamp(0.0, in_h);
        let surface_x = ((px - ix as f64) + 0.5) * self.zoompan_out_w / iw.max(1) as f64 - 0.5;
        let surface_y = ((py - iy as f64) + 0.5) * self.zoompan_out_h / ih.max(1) as f64 - 0.5;
        // The base window draws the surface 1:1 at its float origin; layout
        // windows (side-by-side) rescale it into a smaller rect.
        let display_scale_x = if (rect.2 - self.zoompan_out_w).abs() > 0.5 {
            rect.2 / self.zoompan_out_w
        } else {
            1.0
        };
        let display_scale_y = if (rect.3 - self.zoompan_out_h).abs() > 0.5 {
            rect.3 / self.zoompan_out_h
        } else {
            1.0
        };
        (
            rect.0 + surface_x * display_scale_x,
            rect.1 + surface_y * display_scale_y,
            in_fit_scale * display_scale_x * self.zoompan_out_w / iw.max(1) as f64,
        )
    }

    /// Smart fill mapping: telemetry source px → normalized source → framing
    /// pose (dest rect in canvas px) → optional canvas-space zoom crop. The
    /// framed plate spans the whole canvas, so the zoom input surface is the
    /// canvas itself.
    fn map_source_point_framed(
        &self,
        transform: &ZoomTransformState,
        source_x: f64,
        source_y: f64,
        pose: &ScreenFramingPose,
    ) -> (f64, f64, f64) {
        let source_w = self.telemetry_source_w.max(1.0);
        let source_h = self.telemetry_source_h.max(1.0);
        let normalized_x = (source_x / source_w).clamp(0.0, 1.0);
        let normalized_y = (source_y / source_h).clamp(0.0, 1.0);
        let frame_width = pose.source.width.max(1e-9);
        let frame_height = pose.source.height.max(1e-9);
        let u = (normalized_x - pose.source.x) / frame_width;
        let v = (normalized_y - pose.source.y) / frame_height;
        let canvas_x = pose.dest.x + u * pose.dest.width;
        let canvas_y = pose.dest.y + v * pose.dest.height;
        // Canvas pixels per telemetry source pixel on the unzoomed framed plate.
        let plate_scale = (pose.dest.width / frame_width) / source_w;

        // No zoom activity: the framed plate is drawn at its pose destination.
        if transform.scale <= 1.0001 && transform.progress < 1e-4 {
            return (canvas_x, canvas_y, plate_scale);
        }

        let in_w = self.canvas_width as f64;
        let in_h = self.canvas_height as f64;
        let (ix, iy, iw, ih) = camera::zoompan_integer_crop(
            (
                transform.crop_x,
                transform.crop_y,
                transform.crop_w,
                transform.crop_h,
            ),
            in_w,
            in_h,
            self.canvas_width as f64,
            self.canvas_height as f64,
            1,
            1,
        );
        let px = canvas_x.clamp(0.0, in_w);
        let py = canvas_y.clamp(0.0, in_h);
        let surface_x = ((px - ix as f64) + 0.5) * self.zoompan_out_w / iw.max(1) as f64 - 0.5;
        let surface_y = ((py - iy as f64) + 0.5) * self.zoompan_out_h / ih.max(1) as f64 - 0.5;
        (
            surface_x,
            surface_y,
            plate_scale * self.zoompan_out_w / iw.max(1) as f64,
        )
    }

    /// Unzoomed canvas point for the current placement (framed poses map
    /// through the pose; fit poses use the fitted rect).
    fn unzoomed_canvas_point(
        &self,
        source_x: f64,
        source_y: f64,
        screen: &CursorScreenPose,
    ) -> (f64, f64) {
        match screen {
            CursorScreenPose::Fit { clip, .. } => {
                self.fit_source_point_in(source_x, source_y, *clip)
            }
            CursorScreenPose::Framed { pose, .. } => {
                let source_w = self.telemetry_source_w.max(1.0);
                let source_h = self.telemetry_source_h.max(1.0);
                let normalized_x = (source_x / source_w).clamp(0.0, 1.0);
                let normalized_y = (source_y / source_h).clamp(0.0, 1.0);
                let u = (normalized_x - pose.source.x) / pose.source.width.max(1e-9);
                let v = (normalized_y - pose.source.y) / pose.source.height.max(1e-9);
                (
                    pose.dest.x + u * pose.dest.width,
                    pose.dest.y + v * pose.dest.height,
                )
            }
        }
    }

    /// Override the pixel dimensions of the stream entering the zoom stage
    /// (used by the GPU compositor when a zoom-clarity detail plane is active).
    pub(crate) fn set_zoom_input_size(&mut self, width: f64, height: f64) {
        self.zoom_input_w = width.max(1.0);
        self.zoom_input_h = height.max(1.0);
    }
}

impl CursorRenderer {
    #[cfg(test)]
    pub fn new(
        settings: CursorSettings,
        telemetry: CursorTelemetryFile,
        segments: &[RenderSegment],
        canvas: &RenderCanvas,
    ) -> Result<Self, String> {
        Self::new_with_zoom(settings, telemetry, segments, &[], canvas, None, None)
    }

    #[cfg(test)]
    pub fn new_with_zoom(
        settings: CursorSettings,
        telemetry: CursorTelemetryFile,
        segments: &[RenderSegment],
        zoom_segments: &[RenderPlanZoomSegment],
        canvas: &RenderCanvas,
        screen_rect: Option<(f64, f64, f64, f64)>,
        screen_windows: Option<Vec<ScreenRectWindow>>,
    ) -> Result<Self, String> {
        let options = cursor_engine::CursorEngineOptions::default();
        let engine = cursor_engine::CursorEngine::new(telemetry, options)
            .map_err(|e| format!("failed to build cursor engine: {e}"))?;
        Self::new_with_engine(
            settings,
            Arc::new(std::sync::Mutex::new(engine)),
            segments,
            zoom_segments,
            canvas,
            screen_rect,
            screen_windows,
        )
    }

    /// Build a renderer over an existing engine so several cursor ranges of
    /// one capture share a single smoothed event pipeline.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_engine(
        settings: CursorSettings,
        engine: Arc<std::sync::Mutex<cursor_engine::CursorEngine>>,
        segments: &[RenderSegment],
        zoom_segments: &[RenderPlanZoomSegment],
        canvas: &RenderCanvas,
        screen_rect: Option<(f64, f64, f64, f64)>,
        screen_windows: Option<Vec<ScreenRectWindow>>,
    ) -> Result<Self, String> {
        if canvas.width == 0 || canvas.height == 0 {
            return Err("cursor canvas dimensions must be positive".into());
        }
        let telemetry = engine.lock().expect("cursor engine").telemetry().clone();
        if telemetry.source_width == 0.0 || telemetry.source_height == 0.0 {
            return Err("cursor telemetry dimensions must be positive".into());
        }
        if segments.is_empty() {
            return Err("cursor renderer requires at least one video segment".into());
        }

        let (video_screen, video_screen_rect) = if let Some((sx, sy, sw, sh)) = screen_rect {
            (
                ClipRect {
                    x: sx.round().max(0.0) as u32,
                    y: sy.round().max(0.0) as u32,
                    w: sw.round().max(1.0) as u32,
                    h: sh.round().max(1.0) as u32,
                    border_radius: canvas.border_radius,
                },
                (sx, sy, sw, sh),
            )
        } else {
            let padding = canvas.padding as f64;
            let content_width = (canvas.width as f64 - padding * 2.0).max(1.0);
            let content_height = (canvas.height as f64 - padding * 2.0).max(1.0);
            let fit_scale = (content_width / telemetry.source_width)
                .min(content_height / telemetry.source_height);
            let fit_width = telemetry.source_width * fit_scale;
            let fit_height = telemetry.source_height * fit_scale;
            let position_y = if canvas.aspect_ratio.as_deref() == Some("16:9") {
                0.5
            } else {
                canvas.video_position_y.unwrap_or(0.5).clamp(0.0, 1.0)
            };
            let clip = ClipRect {
                x: (padding + (content_width - fit_width) / 2.0).floor() as u32,
                y: (padding + (content_height - fit_height) * position_y).floor() as u32,
                w: fit_width.floor().max(1.0) as u32,
                h: fit_height.floor().max(1.0) as u32,
                border_radius: canvas.border_radius,
            };
            (
                clip,
                (clip.x as f64, clip.y as f64, clip.w as f64, clip.h as f64),
            )
        };

        let source_w = telemetry.source_width.max(1.0);
        let source_h = telemetry.source_height.max(1.0);
        let base_fit_scale =
            (video_screen.w as f64 / source_w).min(video_screen.h as f64 / source_h);
        // The DPI size model scales `settings.scale` by the captured display
        // DPI/geometry; legacy keeps it a pure absolute multiplier.
        let cursor_scale_factor = settings.scale.clamp(0.2, 5.0)
            * cursor_engine::cursor_size_factor(&settings, &telemetry);
        let mut video_screen_windows: Vec<ScreenRectEntry> = screen_windows
            .unwrap_or_default()
            .into_iter()
            .filter(|window| window.end_ms > window.start_ms)
            .map(|window| {
                let (rx, ry, rw, rh) = window.rect;
                let clip = ClipRect {
                    x: rx.round().max(0.0) as u32,
                    y: ry.round().max(0.0) as u32,
                    w: rw.round().max(1.0) as u32,
                    h: rh.round().max(1.0) as u32,
                    border_radius: canvas.border_radius,
                };
                ScreenRectEntry {
                    start_ms: window.start_ms as f64,
                    end_ms: window.end_ms as f64,
                    clip,
                    fit_scale: (clip.w as f64 / source_w).min(clip.h as f64 / source_h),
                    rect: (rx, ry, rw, rh),
                }
            })
            .collect();
        video_screen_windows.sort_by(|left, right| left.start_ms.total_cmp(&right.start_ms));

        // The zoompan output surface equals the rounded primary screen rect
        // (`s=` is an integer size); fullscreen exports pass the canvas rect,
        // which then equals the canvas size exactly.
        let zoompan_out_w = video_screen_rect.2.round().max(1.0);
        let zoompan_out_h = video_screen_rect.3.round().max(1.0);

        let style_hash = cursor_style_hash(&settings);
        // feDropShadow offsets/stdDeviation are userSpaceOnUse (viewBox units);
        // pad enough to cover the shadow at any render scale.
        let shadow_pad_vb = if settings.shadow_enabled
            && settings.shadow_opacity > 0.0
            && (settings.shadow_blur.abs() > f64::EPSILON
                || settings.shadow_offset_x.abs() > f64::EPSILON
                || settings.shadow_offset_y.abs() > f64::EPSILON)
        {
            settings
                .shadow_offset_x
                .abs()
                .max(settings.shadow_offset_y.abs())
                + settings.shadow_blur.max(0.0) * 2.0
                + 1.0
        } else {
            0.0
        };

        Ok(Self {
            settings,
            engine,
            telemetry_source_w: source_w,
            telemetry_source_h: source_h,
            telemetry_shapes: telemetry.shapes.clone(),
            segments: segments.to_vec(),
            zoom_segments: zoom_segments.to_vec(),
            canvas_width: canvas.width,
            canvas_height: canvas.height,
            canvas_padding: canvas.padding,
            fps: canvas.fps.max(1),
            motion_blur: canvas.motion_blur,
            video_screen,
            video_screen_rect,
            zoompan_out_w,
            zoompan_out_h,
            zoom_input_w: zoompan_out_w,
            zoom_input_h: zoompan_out_h,
            cursor_scale_factor,
            base_fit_scale,
            video_screen_windows,
            style_hash,
            shadow_pad_vb,
            tree_cache: HashMap::new(),
            raster_cache: Vec::new(),
            blur_accum: Vec::new(),
            framing: None,
        })
    }

    /// Bind the smart fill framing track (ADR 024). The framed pass composites
    /// the screen at canvas resolution, so the zoom stage surface is the whole
    /// canvas and source points map through the per-frame framing pose.
    pub(crate) fn set_framing_track(&mut self, track: Option<ScreenFramingTrack>) {
        if track.is_some() {
            self.zoompan_out_w = self.canvas_width as f64;
            self.zoompan_out_h = self.canvas_height as f64;
            self.zoom_input_w = self.canvas_width as f64;
            self.zoom_input_h = self.canvas_height as f64;
        }
        self.framing = track;
    }

    /// Screen placement active at an absolute output timestamp — the framing
    /// pose when a smart fill track is bound, else the layout window / primary
    /// fitted rect.
    fn screen_entry_at(&self, output_ms: f64) -> CursorScreenPose {
        if let Some(track) = &self.framing {
            // Only frames inside a framing window use the pose; frames between
            // windows keep the legacy fitted/layout placement (the plan only
            // covers fill windows, not the fit gaps between them).
            if let Some(pose) = evaluate_screen_framing(&track.framing, output_ms) {
                let clip = ClipRect {
                    x: pose.dest.x.round().max(0.0) as u32,
                    y: pose.dest.y.round().max(0.0) as u32,
                    w: pose.dest.width.round().max(1.0) as u32,
                    h: pose.dest.height.round().max(1.0) as u32,
                    border_radius: self.video_screen.border_radius,
                };
                return CursorScreenPose::Framed { clip, pose };
            }
        }
        self.video_screen_windows
            .iter()
            .find(|entry| output_ms >= entry.start_ms && output_ms < entry.end_ms)
            .map(|entry| CursorScreenPose::Fit {
                clip: entry.clip,
                fit_scale: entry.fit_scale,
                rect: entry.rect,
            })
            .unwrap_or(CursorScreenPose::Fit {
                clip: self.video_screen,
                fit_scale: self.base_fit_scale,
                rect: self.video_screen_rect,
            })
    }

    /// Shutter fraction for cursor motion blur, or `None` when blur is off or
    /// its cursor shutter is zero — the zero-cost path.
    fn cursor_blur_shutter(&self) -> Option<f64> {
        let blur = self.motion_blur.as_ref().filter(|blur| blur.is_active())?;
        (blur.cursor > 0.0).then(|| blur.cursor.clamp(0.0, 1.0))
    }

    /// Source milliseconds per output millisecond at this PTS (clip speed).
    fn source_ms_per_output_ms(&self, output_ms: f64) -> f64 {
        let Some(start) = source_time_for_output(&self.segments, output_ms) else {
            return 1.0;
        };
        let Some(next) = source_time_for_output(&self.segments, output_ms + 1.0) else {
            return 1.0;
        };
        let rate = next - start;
        if rate.is_finite() && rate > 0.0 {
            rate
        } else {
            1.0
        }
    }

    /// Evaluate the sub-frame zoom transform at normalized shutter coordinate
    /// `u` (`-1..+1`) so cursor motion blur stays registered to a zooming or
    /// panning screen underneath when zoom/pan blur is also active.
    fn subframe_zoom_transform(
        &self,
        output_ms: f64,
        base: &ZoomTransformState,
        u: f64,
    ) -> ZoomTransformState {
        if self.zoom_segments.is_empty() || u.abs() < 1e-9 {
            return *base;
        }
        let Some(blur) = self.motion_blur.as_ref().filter(|blur| blur.is_active()) else {
            return *base;
        };
        let zoom_shutter = blur.zoom.clamp(0.0, 1.0);
        let pan_shutter = blur.pan.clamp(0.0, 1.0);
        if zoom_shutter <= 0.0 && pan_shutter <= 0.0 {
            return *base;
        }
        let base_ms = camera::motion_blur_shutter_base_ms(self.fps);
        let half_zoom_ms = base_ms * zoom_shutter / 2.0;
        let half_pan_ms = base_ms * pan_shutter / 2.0;
        if (half_zoom_ms - half_pan_ms).abs() < 1e-6 {
            return self.resolve_zoom_transform_at((output_ms + u * half_zoom_ms).max(0.0));
        }
        let z_state = if half_zoom_ms > 0.0 {
            self.resolve_zoom_transform_at((output_ms + u * half_zoom_ms).max(0.0))
        } else {
            *base
        };
        let p_state = if half_pan_ms > 0.0 {
            self.resolve_zoom_transform_at((output_ms + u * half_pan_ms).max(0.0))
        } else {
            *base
        };
        let cw = self.canvas_width.max(1) as f64;
        let ch = self.canvas_height.max(1) as f64;
        let crop_w = z_state.crop_w.clamp(1.0, cw);
        let crop_h = z_state.crop_h.clamp(1.0, ch);
        let cx = p_state.crop_x + p_state.crop_w * 0.5;
        let cy = p_state.crop_y + p_state.crop_h * 0.5;
        let crop_x = (cx - crop_w * 0.5).clamp(0.0, (cw - crop_w).max(0.0));
        let crop_y = (cy - crop_h * 0.5).clamp(0.0, (ch - crop_h).max(0.0));
        ZoomTransformState {
            progress: z_state.progress.max(p_state.progress),
            scale: z_state.scale,
            crop_x,
            crop_y,
            crop_w,
            crop_h,
        }
    }

    /// Canvas poses the cursor sweeps through across its shutter window, oldest
    /// first, with normalized tapered shutter weights (`sum == 1.0`).
    ///
    /// An empty vec means the motion is sub-pixel, so the caller draws the
    /// single sharp pose (zero cost when nothing moves).
    #[allow(clippy::too_many_arguments)]
    fn cursor_motion_poses(
        &self,
        output_ms: f64,
        source_time_ms: f64,
        transform: &ZoomTransformState,
        screen: &CursorScreenPose,
        click_scale: f64,
    ) -> Vec<CursorMotionSample> {
        /// Midpoint probes used to measure the curved shutter arc length.
        const PROBE: usize = 5;
        /// Cap on accumulated shutter samples: 32 keeps wide 60 ms cinema trails
        /// silky even on fast across-screen flicks while reusing the cache.
        const MAX_SAMPLES: usize = 32;
        /// Minimum total canvas sweep (px) before motion blur engages.
        const MIN_SWEEP_PX: f64 = 1.0;
        /// Target spacing between consecutive shutter poses (px).
        const STEP_PX: f64 = 1.25;

        let Some(shutter) = self.cursor_blur_shutter() else {
            return Vec::new();
        };
        let exposure_source_ms =
            camera::motion_blur_shutter_base_ms(self.fps) * self.source_ms_per_output_ms(output_ms);
        let map_samples = |samples: &[(f64, f64)]| -> Vec<CursorMotionSample> {
            let count = samples.len();
            let raw_weights: Vec<f64> = (0..count)
                .map(|index| camera::motion_blur_tap_weight(index as u32, count as u32))
                .collect();
            let weight_sum: f64 = raw_weights.iter().sum::<f64>().max(1e-9);
            samples
                .iter()
                .enumerate()
                .map(|(index, (source_x, source_y))| {
                    let progress = (index as f64 + 0.5) / count.max(1) as f64;
                    let u = -1.0 + 2.0 * progress;
                    let sub_transform = self.subframe_zoom_transform(output_ms, transform, u);
                    let (x, y, zoom_px_scale) =
                        self.map_source_point(&sub_transform, *source_x, *source_y, screen);
                    CursorMotionSample {
                        x,
                        y,
                        scale: self.cursor_scale_factor * zoom_px_scale * click_scale,
                        weight: (raw_weights[index] / weight_sum) as f32,
                    }
                })
                .collect()
        };

        let probe = self
            .engine
            .lock()
            .expect("cursor engine")
            .evaluate_motion_samples(
                source_time_ms,
                exposure_source_ms,
                shutter,
                PROBE,
                &self.settings,
            );
        let probed = map_samples(&probe);
        // Midpoint samples span `(PROBE - 1) / PROBE` of the shutter width;
        // scale up to estimate full shutter sweep.
        let probed_arc: f64 = probed
            .windows(2)
            .map(|pair| ((pair[1].x - pair[0].x).powi(2) + (pair[1].y - pair[0].y).powi(2)).sqrt())
            .sum();
        let sweep = probed_arc * (PROBE as f64 / (PROBE - 1) as f64);
        if sweep < MIN_SWEEP_PX {
            return Vec::new();
        }
        let samples = ((sweep / STEP_PX).ceil() as usize).clamp(3, MAX_SAMPLES);
        if samples == PROBE {
            return probed;
        }
        let resampled = self
            .engine
            .lock()
            .expect("cursor engine")
            .evaluate_motion_samples(
                source_time_ms,
                exposure_source_ms,
                shutter,
                samples,
                &self.settings,
            );
        map_samples(&resampled)
    }

    /// Resolve the effective asset id for a cursor frame, honoring the user's
    /// shape mode preference. Recorded shape ids are mapped through the shared
    /// shape table, which also resolves V2 hash ids via `telemetry_shapes`.
    fn resolve_cursor_shape_id(&self, frame_shape_id: &str) -> String {
        if frame_shape_id.is_empty() || self.settings.shape_mode == "preset" {
            return self.settings.preset.clone();
        }

        let mapped =
            cursor_engine::assets::resolve_cursor_shape_id(frame_shape_id, &self.telemetry_shapes);
        if cursor_engine::assets::resolve_cursor_asset(&mapped).is_some() {
            return mapped;
        }

        warn_unmapped_cursor_kind(frame_shape_id, &self.telemetry_shapes);
        self.settings.preset.clone()
    }

    /// Map source coordinates from telemetry into the pixel boundaries of the
    /// fitted video screen on the canvas.
    #[cfg(test)]
    fn fit_source_point(&self, source_x: f64, source_y: f64) -> (f64, f64) {
        self.fit_source_point_in(source_x, source_y, self.video_screen)
    }

    /// Same mapping against an explicit screen rect — layout-varying renders
    /// resolve the rect per frame instead of keying off `video_screen`.
    fn fit_source_point_in(&self, source_x: f64, source_y: f64, screen: ClipRect) -> (f64, f64) {
        let source_w = self.telemetry_source_w.max(1.0);
        let source_h = self.telemetry_source_h.max(1.0);
        let clamped_x = source_x.clamp(0.0, source_w);
        let clamped_y = source_y.clamp(0.0, source_h);
        let scale = (screen.w as f64 / source_w).min(screen.h as f64 / source_h);
        let offset_x = (screen.w as f64 - source_w * scale) / 2.0;
        let offset_y = (screen.h as f64 - source_h * scale) / 2.0;
        (
            screen.x as f64 + offset_x + clamped_x * scale,
            screen.y as f64 + offset_y + clamped_y * scale,
        )
    }

    /// Render at the exact fractional presentation timestamp assigned to a
    /// CFR frame so cursor evaluation shares the video frame PTS.
    pub fn render_frame_at(&mut self, output_ms: f64, frame: &mut [u8]) {
        self.render_frame_at_offset(
            output_ms,
            frame,
            self.canvas_width,
            self.canvas_height,
            0,
            0,
        );
    }

    /// Render into a buffer that covers only `origin`-anchored canvas pixels.
    /// The tiled export path uses this to rasterize a cursor-sized plate
    /// instead of a full canvas.
    #[allow(clippy::too_many_arguments)]
    pub fn render_frame_at_offset(
        &mut self,
        output_ms: f64,
        frame: &mut [u8],
        width: u32,
        height: u32,
        origin_x: i32,
        origin_y: i32,
    ) {
        let expected_len = width as usize * height as usize * 4;
        if width == 0
            || height == 0
            || frame.len() != expected_len
            || !output_ms.is_finite()
            || output_ms < 0.0
        {
            return;
        }
        let mut target = DrawTarget::tile(
            frame,
            width,
            height,
            self.canvas_width,
            self.canvas_height,
            origin_x,
            origin_y,
        );

        let source_time_ms = match source_time_for_output(&self.segments, output_ms) {
            Some(time) => time,
            None => return,
        };
        if !self.settings.enabled {
            return;
        }

        let cursor_frame = self
            .engine
            .lock()
            .expect("cursor engine")
            .evaluate(source_time_ms, &self.settings);
        if !cursor_frame.visible {
            return;
        }

        let transform = self.resolve_zoom_transform_at(output_ms);
        let screen = self.screen_entry_at(output_ms);
        let clip = screen.clip();
        let (x, y, zoom_px_scale) = self.map_source_point(
            &transform,
            cursor_frame.source_x,
            cursor_frame.source_y,
            &screen,
        );
        // Cursor artwork scales with the quantized zoom (output px per input
        // px), matching what zoompan does to the video.
        let effective_cursor_scale = self.cursor_scale_factor * zoom_px_scale;

        if self.settings.spotlight_mode {
            self.render_spotlight(&mut target, x, y, effective_cursor_scale, &clip);
        }

        if self.settings.click_feedback != "none" {
            for click in &cursor_frame.active_clicks {
                let (cx, cy, _) =
                    self.map_source_point(&transform, click.source_x, click.source_y, &screen);
                self.render_click_feedback(
                    &mut target,
                    cx,
                    cy,
                    click,
                    effective_cursor_scale,
                    &clip,
                );
            }
        }

        if !cursor_frame.icon_visible {
            return;
        }

        let shape_id = self.resolve_cursor_shape_id(&cursor_frame.shape_id);
        // Apply the idle fade opacity computed by the canonical engine. The
        // cached asset is rendered at full opacity and modulated per-frame.
        let glyph_scale = effective_cursor_scale * cursor_frame.click_scale;
        // Cursor motion blur: integrate weighted shutter poses linearly in
        // premultiplied RGBA so overlapping regions keep 100% core opacity
        // instead of washing out under repeated Porter-Duff blits.
        let poses = self.cursor_motion_poses(
            output_ms,
            source_time_ms,
            &transform,
            &screen,
            cursor_frame.click_scale,
        );
        if poses.is_empty() {
            self.draw_cursor(
                &mut target,
                x,
                y,
                cursor_frame.opacity,
                &shape_id,
                glyph_scale,
                &clip,
            );
        } else {
            self.draw_cursor_motion_blur(
                &mut target,
                &poses,
                cursor_frame.opacity,
                &shape_id,
                &clip,
            );
        }
    }

    /// Resolve zoom at a fractional output PTS so the cursor and video use the
    /// same transition progress between integer millisecond boundaries.
    /// The camera math lives in `camera` so the filter-graph expressions and
    /// this evaluator cannot drift apart.
    pub fn resolve_zoom_transform_at(&self, output_ms: f64) -> ZoomTransformState {
        camera::evaluate_zoom_transform(
            &self.zoom_segments,
            self.canvas_width,
            self.canvas_height,
            self.canvas_padding,
            output_ms,
        )
    }

    /// Map a telemetry source point to canvas coordinates at `output_ms`
    /// through the primary screen rect (test helper).
    #[cfg(test)]
    fn map_source_at(&self, output_ms: f64, source_x: f64, source_y: f64) -> (f64, f64) {
        let transform = self.resolve_zoom_transform_at(output_ms);
        let screen = CursorScreenPose::Fit {
            clip: self.video_screen,
            fit_scale: self.base_fit_scale,
            rect: self.video_screen_rect,
        };
        let (x, y, _) = self.map_source_point(&transform, source_x, source_y, &screen);
        (x, y)
    }

    /// Canvas position of the cursor tip at `output_ms`, or `None` when the
    /// cursor is not drawn there. The (x, y) is the exact point
    /// `map_source_point` feeds the rasterizer for this frame — the rendered
    /// pointer tip, not the cursor plate's top-left origin — so the Glass
    /// Loupe lens rides the same position the export draws.
    pub(crate) fn cursor_canvas_point(&self, output_ms: f64) -> Option<(f64, f64)> {
        if !self.settings.enabled || !output_ms.is_finite() || output_ms < 0.0 {
            return None;
        }
        let source_time_ms = source_time_for_output(&self.segments, output_ms)?;
        let cursor_frame = self
            .engine
            .lock()
            .expect("cursor engine")
            .evaluate(source_time_ms, &self.settings);
        if !cursor_frame.visible {
            return None;
        }
        let transform = self.resolve_zoom_transform_at(output_ms);
        let screen = self.screen_entry_at(output_ms);
        let (x, y, _) = self.map_source_point(
            &transform,
            cursor_frame.source_x,
            cursor_frame.source_y,
            &screen,
        );
        Some((x, y))
    }

    /// Unzoomed canvas position of the cursor tip on the fitted screen at
    /// `output_ms`, or `None` when the cursor is hidden. Used by Glass Loupe
    /// when a frame zoom overlaps the lens so the lens samples the actual
    /// unzoomed screen region beneath the cursor while floating over the
    /// zoomed pointer tip (`cursor_canvas_point`).
    pub(crate) fn cursor_unzoomed_canvas_point(&self, output_ms: f64) -> Option<(f64, f64)> {
        if !self.settings.enabled || !output_ms.is_finite() || output_ms < 0.0 {
            return None;
        }
        let source_time_ms = source_time_for_output(&self.segments, output_ms)?;
        let cursor_frame = self
            .engine
            .lock()
            .expect("cursor engine")
            .evaluate(source_time_ms, &self.settings);
        if !cursor_frame.visible {
            return None;
        }
        let screen = self.screen_entry_at(output_ms);
        Some(self.unzoomed_canvas_point(cursor_frame.source_x, cursor_frame.source_y, &screen))
    }

    /// Focus-spotlight dim: the screen area outside a feathered hole around the
    /// cursor. The dim color is always black — `shadow_color` must not tint it.
    /// Coverage is sampled at pixel centers so the hole edge is antialiased.
    fn render_spotlight(
        &self,
        target: &mut DrawTarget,
        x: f64,
        y: f64,
        cursor_scale: f64,
        clip: &ClipRect,
    ) {
        let dim_alpha = self.settings.spotlight_dim_opacity.clamp(0.0, 1.0);
        if dim_alpha <= 0.0 {
            return;
        }
        // The spotlight radius scales with the cursor so it stays proportional
        // to the fitted video, matching the preview overlay.
        let radius = self.settings.spotlight_radius.max(0.0) * cursor_scale;
        let feather = (0.12 * radius).max(1.5);
        let dim = Rgba::opaque(0, 0, 0);

        let end_x = clip.x.saturating_add(clip.w).min(target.canvas_w);
        let end_y = clip.y.saturating_add(clip.h).min(target.canvas_h);
        for py in clip.y..end_y {
            for px in clip.x..end_x {
                if !clip.contains(px as i32, py as i32) {
                    continue;
                }
                let dx = px as f64 + 0.5 - x;
                let dy = py as f64 + 0.5 - y;
                let distance = (dx * dx + dy * dy).sqrt();
                // Linear falloff over the feathered edge; fully dim outside.
                let coverage = ((distance - radius) / feather).clamp(0.0, 1.0);
                if coverage <= 0.0 {
                    continue;
                }
                blend_pixel(
                    target,
                    px as i32,
                    py as i32,
                    dim.with_alpha(dim_alpha * coverage),
                    clip,
                );
            }
        }
    }

    /// Click feedback geometry shared with the preview overlay:
    /// `r = D/2 * (0.25 + 0.75 * expand)` at `alpha = 0.75 * fade`, where D is
    /// the click size scaled by the same factor as the cursor artwork.
    fn render_click_feedback(
        &self,
        target: &mut DrawTarget,
        x: f64,
        y: f64,
        click: &cursor_engine::CursorClickEffect,
        cursor_scale: f64,
        clip: &ClipRect,
    ) {
        let click_size = self.settings.click_size.max(10.0) * cursor_scale;
        let radius = (click_size / 2.0 * (0.25 + 0.75 * click.expand)).max(1.0);
        let alpha = 0.75 * click.fade;
        if alpha <= 0.0 {
            return;
        }
        let color = parse_color(&self.settings.click_color, Rgba::opaque(96, 165, 250));

        match self.settings.click_feedback.as_str() {
            // Core disc at 0.55r plus a quadratic halo out to r at half alpha.
            "spotlight" => fill_spotlight_glow(target, x, y, radius, color, alpha, clip),
            "pulse" => fill_disc(target, x, y, radius, color, alpha, clip),
            "ripple" => draw_ring_aa(
                target,
                x,
                y,
                radius,
                (0.08 * click_size).max(1.0),
                color,
                alpha,
                clip,
            ),
            _ => {}
        }
    }

    /// Resolve the exact integer blit box for a cursor asset at a position.
    /// Shared by rasterization and the tile-bounds sweep so they cannot drift.
    fn cursor_draw_geometry(
        &self,
        shape_id: &str,
        x: f64,
        y: f64,
        cursor_scale: f64,
    ) -> CursorDrawGeometry {
        let asset = cursor_engine::assets::resolve_cursor_asset_or_default(shape_id);
        let scale_bin = (cursor_scale.max(0.005) * 200.0).round().max(1.0) as u32;
        let scale = scale_bin as f64 / 200.0;
        let (vb_x, vb_y, vb_w, vb_h) = cursor_view_box(asset);
        let pad = self.shadow_pad_vb;
        let scale_x = asset.width * scale / vb_w;
        let scale_y = asset.height * scale / vb_h;
        let hotspot_x = (asset.hotspot_x - vb_x + pad) * scale_x;
        let hotspot_y = (asset.hotspot_y - vb_y + pad) * scale_y;
        let origin_x = x - hotspot_x;
        let origin_y = y - hotspot_y;
        let (x0, phase_x) = quantize_phase(origin_x);
        let (y0, phase_y) = quantize_phase(origin_y);
        let width = (((vb_w + pad * 2.0) * scale_x).ceil() as u32 + 1).max(1);
        let height = (((vb_h + pad * 2.0) * scale_y).ceil() as u32 + 1).max(1);
        CursorDrawGeometry {
            scale_bin,
            x0,
            y0,
            width,
            height,
            phase_x,
            phase_y,
        }
    }

    /// Conservative canvas-space bounds of everything this renderer draws at
    /// `output_ms`, or `None` when nothing is visible.
    ///
    /// Spotlight mode dims the entire fitted screen, so it returns the full
    /// clip rect and the export keeps the full-size cursor plane. Otherwise the
    /// bounds union the cursor sprite (including its shadow padding) and every
    /// active click effect.
    pub(crate) fn frame_bounds(&self, output_ms: f64) -> Option<(f64, f64, f64, f64)> {
        if !self.settings.enabled || !output_ms.is_finite() || output_ms < 0.0 {
            return None;
        }
        let source_time_ms = source_time_for_output(&self.segments, output_ms)?;
        let cursor_frame = self
            .engine
            .lock()
            .expect("cursor engine")
            .evaluate(source_time_ms, &self.settings);
        if !cursor_frame.visible {
            return None;
        }

        let transform = self.resolve_zoom_transform_at(output_ms);
        let screen = self.screen_entry_at(output_ms);
        let clip = screen.clip();
        if self.settings.spotlight_mode {
            return Some((
                clip.x as f64,
                clip.y as f64,
                (clip.x + clip.w) as f64,
                (clip.y + clip.h) as f64,
            ));
        }

        let (x, y, zoom_px_scale) = self.map_source_point(
            &transform,
            cursor_frame.source_x,
            cursor_frame.source_y,
            &screen,
        );
        let effective_cursor_scale = self.cursor_scale_factor * zoom_px_scale;
        // Start inverted so a hidden glyph cannot seed bounds at the pointer;
        // only geometry that will actually be rasterized may union into them.
        let mut x0 = f64::INFINITY;
        let mut y0 = f64::INFINITY;
        let mut x1 = f64::NEG_INFINITY;
        let mut y1 = f64::NEG_INFINITY;

        if cursor_frame.icon_visible {
            let shape_id = self.resolve_cursor_shape_id(&cursor_frame.shape_id);
            let geometry = self.cursor_draw_geometry(
                &shape_id,
                x,
                y,
                effective_cursor_scale * cursor_frame.click_scale,
            );
            x0 = geometry.x0 as f64;
            y0 = geometry.y0 as f64;
            x1 = x0 + geometry.width as f64;
            y1 = y0 + geometry.height as f64;

            // Blurred shutter poses sweep beyond the sharp pose; widen the plate so
            // the blur trail is never clipped at the tile edge.
            for pose in self.cursor_motion_poses(
                output_ms,
                source_time_ms,
                &transform,
                &screen,
                cursor_frame.click_scale,
            ) {
                let ghost = self.cursor_draw_geometry(&shape_id, pose.x, pose.y, pose.scale);
                x0 = x0.min(ghost.x0 as f64);
                y0 = y0.min(ghost.y0 as f64);
                x1 = x1.max(ghost.x0 as f64 + ghost.width as f64);
                y1 = y1.max(ghost.y0 as f64 + ghost.height as f64);
            }
        }

        if self.settings.click_feedback != "none" {
            for click in &cursor_frame.active_clicks {
                let (cx, cy, _) =
                    self.map_source_point(&transform, click.source_x, click.source_y, &screen);
                let click_size = self.settings.click_size.max(10.0) * effective_cursor_scale;
                let radius = click_size / 2.0 * (0.25 + 0.75 * click.expand);
                // 1px AA + the widest ripple stroke are inside this margin.
                let reach = radius.max(1.0) + click_size * 0.1 + 1.0;
                x0 = x0.min(cx - reach);
                y0 = y0.min(cy - reach);
                x1 = x1.max(cx + reach);
                y1 = y1.max(cy + reach);
            }
        }

        if !x0.is_finite() || !x1.is_finite() {
            return None;
        }

        // Drawing is clipped to the fitted screen and the canvas.
        x0 = x0.max(clip.x as f64).max(0.0);
        y0 = y0.max(clip.y as f64).max(0.0);
        x1 = x1
            .min((clip.x + clip.w) as f64)
            .min(self.canvas_width as f64);
        y1 = y1
            .min((clip.y + clip.h) as f64)
            .min(self.canvas_height as f64);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some((x0, y0, x1, y1))
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_cursor(
        &mut self,
        target: &mut DrawTarget,
        x: f64,
        y: f64,
        opacity: f64,
        shape_id: &str,
        cursor_scale: f64,
        clip: &ClipRect,
    ) {
        let asset = cursor_engine::assets::resolve_cursor_asset_or_default(shape_id);
        let geometry = self.cursor_draw_geometry(shape_id, x, y, cursor_scale);
        let scale_bin = geometry.scale_bin;
        let (x0, y0) = (geometry.x0, geometry.y0);
        let (phase_x, phase_y) = (geometry.phase_x, geometry.phase_y);

        let cursor_index = match self.raster_index(asset, scale_bin, phase_x, phase_y) {
            Ok(index) => index,
            Err(error) => {
                tracing::warn!(%error, asset_id = %asset.id, "failed to rasterize cursor asset; skipping cursor");
                return;
            }
        };
        self.blit_cursor(
            target,
            &self.raster_cache[cursor_index].cursor,
            x0,
            y0,
            opacity,
            clip,
        );
    }

    /// Integrate a sequence of weighted shutter poses linearly in premultiplied
    /// RGBA and composite the resulting motion-blurred cursor ONCE onto `target`.
    ///
    /// Why linear premultiplied accumulation instead of repeated Porter-Duff
    /// `source-over` blits with `alpha / N`: Porter-Duff compounds transmission
    /// `(1 - 1/N)^N -> 1/e`, erasing ~35% of the cursor's core opacity even
    /// where all poses overlap. Linear integration conserves energy (`sum(w) = 1`)
    /// so overlapping pixels stay 100% opaque and trailing edges feather smoothly.
    fn draw_cursor_motion_blur(
        &mut self,
        target: &mut DrawTarget,
        poses: &[CursorMotionSample],
        opacity: f64,
        shape_id: &str,
        clip: &ClipRect,
    ) {
        let opacity = opacity.clamp(0.0, 1.0) as f32;
        if opacity <= 0.0 || poses.is_empty() {
            return;
        }
        let asset = cursor_engine::assets::resolve_cursor_asset_or_default(shape_id);
        let mut resolved: Vec<(Arc<RasterizedCursor>, i32, i32, f32)> =
            Vec::with_capacity(poses.len());
        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_x = i32::MIN;
        let mut max_y = i32::MIN;

        for pose in poses {
            let geometry = self.cursor_draw_geometry(shape_id, pose.x, pose.y, pose.scale);
            let cursor_index = match self.raster_index(
                asset,
                geometry.scale_bin,
                geometry.phase_x,
                geometry.phase_y,
            ) {
                Ok(index) => index,
                Err(error) => {
                    tracing::warn!(%error, asset_id = %asset.id, "failed to rasterize cursor asset for motion blur");
                    return;
                }
            };
            let raster = Arc::clone(&self.raster_cache[cursor_index].cursor);
            min_x = min_x.min(geometry.x0);
            min_y = min_y.min(geometry.y0);
            max_x = max_x.max(geometry.x0 + raster.width as i32);
            max_y = max_y.max(geometry.y0 + raster.height as i32);
            resolved.push((raster, geometry.x0, geometry.y0, pose.weight));
        }

        // Clamp the accumulation buffer to the visible intersection of the
        // canvas, the screen clip rect, and the current tile target.
        let clip_x0 = (clip.x as i32).max(0).max(target.origin_x);
        let clip_y0 = (clip.y as i32).max(0).max(target.origin_y);
        let clip_x1 = ((clip.x + clip.w) as i32)
            .min(self.canvas_width as i32)
            .min(target.origin_x + target.stride_w as i32);
        let clip_y1 = ((clip.y + clip.h) as i32)
            .min(self.canvas_height as i32)
            .min(target.origin_y + target.height as i32);

        let bx0 = min_x.max(clip_x0);
        let by0 = min_y.max(clip_y0);
        let bx1 = max_x.min(clip_x1);
        let by1 = max_y.min(clip_y1);
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }
        let bw = (bx1 - bx0) as usize;
        let bh = (by1 - by0) as usize;
        let required = bw * bh * 4;
        self.blur_accum.clear();
        self.blur_accum.resize(required, 0.0);

        for (raster, x0, y0, weight) in &resolved {
            let rw = raster.width as i32;
            let rh = raster.height as i32;
            let sx0 = (bx0 - *x0).max(0);
            let sy0 = (by0 - *y0).max(0);
            let sx1 = (bx1 - *x0).min(rw);
            let sy1 = (by1 - *y0).min(rh);
            if sx0 >= sx1 || sy0 >= sy1 {
                continue;
            }
            for sy in sy0..sy1 {
                let dst_y = (*y0 + sy - by0) as usize;
                let src_row = sy as usize * raster.width as usize;
                let dst_row = dst_y * bw;
                for sx in sx0..sx1 {
                    let src_idx = (src_row + sx as usize) * 4;
                    let src_alpha = raster.data[src_idx + 3];
                    if src_alpha == 0 {
                        continue;
                    }
                    let wa = (src_alpha as f32 / 255.0) * *weight;
                    let dst_idx = (dst_row + (*x0 + sx - bx0) as usize) * 4;
                    self.blur_accum[dst_idx] += raster.data[src_idx] as f32 * wa;
                    self.blur_accum[dst_idx + 1] += raster.data[src_idx + 1] as f32 * wa;
                    self.blur_accum[dst_idx + 2] += raster.data[src_idx + 2] as f32 * wa;
                    self.blur_accum[dst_idx + 3] += wa;
                }
            }
        }

        for row in 0..bh {
            let fy = by0 + row as i32;
            let row_offset = row * bw;
            for col in 0..bw {
                let idx = (row_offset + col) * 4;
                let accum_a = self.blur_accum[idx + 3];
                if accum_a <= 1e-4 {
                    continue;
                }
                let inv_a = 1.0 / accum_a;
                let color = Rgba {
                    red: (self.blur_accum[idx] * inv_a).clamp(0.0, 255.0).round() as u8,
                    green: (self.blur_accum[idx + 1] * inv_a).clamp(0.0, 255.0).round() as u8,
                    blue: (self.blur_accum[idx + 2] * inv_a).clamp(0.0, 255.0).round() as u8,
                    alpha: (accum_a * opacity).clamp(0.0, 1.0),
                };
                blend_pixel(target, bx0 + col as i32, fy, color, clip);
            }
        }
    }

    /// Fetch (or render and cache) the quarter-phase raster for an asset at a
    /// scale bin, returning its index in the LRU. Hits move to the back;
    /// misses evict the front once past `RASTER_CACHE_CAPACITY`.
    fn raster_index(
        &mut self,
        asset: &cursor_engine::assets::CursorAsset,
        scale_bin: u32,
        phase_x: u8,
        phase_y: u8,
    ) -> Result<usize, String> {
        if let Some(index) = self.raster_cache.iter().position(|entry| {
            entry.asset_id == asset.id
                && entry.scale_bin == scale_bin
                && entry.phase_x == phase_x
                && entry.phase_y == phase_y
        }) {
            let entry = self.raster_cache.remove(index);
            self.raster_cache.push(entry);
            return Ok(self.raster_cache.len() - 1);
        }

        let cursor = Arc::new(self.render_cursor_raster(asset, scale_bin, phase_x, phase_y)?);
        self.raster_cache.push(RasterCacheEntry {
            asset_id: asset.id.clone(),
            scale_bin,
            phase_x,
            phase_y,
            cursor,
        });
        if self.raster_cache.len() > RASTER_CACHE_CAPACITY {
            self.raster_cache.remove(0);
        }
        Ok(self.raster_cache.len() - 1)
    }

    fn blit_cursor(
        &self,
        target: &mut DrawTarget,
        cursor: &RasterizedCursor,
        x0: i32,
        y0: i32,
        opacity: f64,
        clip: &ClipRect,
    ) {
        let opacity = opacity.clamp(0.0, 1.0) as f32;
        if opacity <= 0.0 {
            return;
        }
        for row in 0..cursor.height as i32 {
            let fy = y0 + row;
            if fy < 0 || fy >= self.canvas_height as i32 {
                continue;
            }
            for col in 0..cursor.width as i32 {
                let fx = x0 + col;
                if fx < 0 || fx >= self.canvas_width as i32 || !clip.contains(fx, fy) {
                    continue;
                }
                let src = (row as usize * cursor.width as usize + col as usize) * 4;
                let alpha = cursor.data[src + 3] as f32 / 255.0 * opacity;
                if alpha <= 0.0 {
                    continue;
                }
                let color = Rgba {
                    red: cursor.data[src],
                    green: cursor.data[src + 1],
                    blue: cursor.data[src + 2],
                    alpha,
                };
                blend_pixel(target, fx, fy, color, clip);
            }
        }
    }

    /// Parse the shared SVG cursor asset once per (asset, style hash). The
    /// document is built in viewBox units so a single tree can be rendered at
    /// any scale/phase transform.
    fn cursor_tree(
        &mut self,
        asset: &cursor_engine::assets::CursorAsset,
    ) -> Result<&usvg::Tree, String> {
        let key = (asset.id.clone(), self.style_hash);
        if !self.tree_cache.contains_key(&key) {
            let (vb_x, vb_y, vb_w, vb_h) = cursor_view_box(asset);
            let pad_vb = self.shadow_pad_vb;
            let svg = build_cursor_svg(
                asset,
                &self.settings,
                pad_vb > 0.0,
                pad_vb,
                vb_w + pad_vb * 2.0,
                vb_h + pad_vb * 2.0,
                vb_x,
                vb_y,
                vb_w,
                vb_h,
            );
            let options = usvg::Options::default();
            let tree = usvg::Tree::from_str(&svg, &options)
                .map_err(|error| format!("failed to parse cursor SVG: {error}"))?;
            self.tree_cache.insert(key.clone(), tree);
        }
        Ok(self.tree_cache.get(&key).expect("just inserted"))
    }

    /// Render the cached tree at a scale bin plus a quarter-pixel phase shift.
    /// The phase offset is baked into the pixmap so blitting stays integer.
    fn render_cursor_raster(
        &mut self,
        asset: &cursor_engine::assets::CursorAsset,
        scale_bin: u32,
        phase_x: u8,
        phase_y: u8,
    ) -> Result<RasterizedCursor, String> {
        let scale = scale_bin as f64 / 200.0;
        let (_vb_x, _vb_y, vb_w, vb_h) = cursor_view_box(asset);
        let pad_vb = self.shadow_pad_vb;
        let scale_x = asset.width * scale / vb_w;
        let scale_y = asset.height * scale / vb_h;

        let width = (((vb_w + pad_vb * 2.0) * scale_x).ceil() as u32 + 1).max(1);
        let height = (((vb_h + pad_vb * 2.0) * scale_y).ceil() as u32 + 1).max(1);
        let Some(mut pixmap) = Pixmap::new(width, height) else {
            return Err("failed to allocate cursor pixmap".into());
        };

        // Scale then translate by the phase fraction in output pixels: the
        // matrix is sx*x + tx directly, avoiding concat-order ambiguity.
        let transform = Transform::from_row(
            scale_x as f32,
            0.0,
            0.0,
            scale_y as f32,
            phase_x as f32 / 4.0,
            phase_y as f32 / 4.0,
        );
        let tree = self.cursor_tree(asset)?;
        resvg::render(tree, transform, &mut pixmap.as_mut());

        let mut data = pixmap.data().to_vec();
        unpremultiply_rgba(&mut data);

        Ok(RasterizedCursor {
            width,
            height,
            data,
        })
    }
}

/// Convert a captured V2 telemetry struct straight into the engine's input
/// type — no JSON roundtrip. The layouts are intentionally parallel; fields
/// the engine does not model (e.g. `buttonsUnavailable`) degrade to the
/// closest supported value.
impl From<&crate::capture::cursor_v2::CursorTelemetryFileV2> for CursorTelemetryFile {
    fn from(v2: &crate::capture::cursor_v2::CursorTelemetryFileV2) -> Self {
        use crate::capture::cursor_v2::CursorTelemetryHealth as V2Health;
        let metadata = &v2.metadata;
        let health = match metadata.health {
            V2Health::Healthy => cursor_engine::CursorTelemetryHealth::Healthy,
            V2Health::ShapesUnavailable => cursor_engine::CursorTelemetryHealth::ShapesUnavailable,
            V2Health::PositionUnavailable => {
                cursor_engine::CursorTelemetryHealth::PositionUnavailable
            }
            // Buttons/topology loss does not block rendering; positions are
            // still valid, so degrade to healthy.
            V2Health::ButtonsUnavailable | V2Health::TopologyUnavailable => {
                cursor_engine::CursorTelemetryHealth::Healthy
            }
        };
        Self {
            schema_version: metadata.schema_version,
            asset_id: metadata.asset_id.clone(),
            recording_id: metadata.recording_id.clone(),
            source_width: metadata.source_width as f64,
            source_height: metadata.source_height as f64,
            capture_bounds: Some(cursor_engine::CursorCaptureBounds {
                x: metadata.capture_bounds.x as f64,
                y: metadata.capture_bounds.y as f64,
                width: metadata.capture_bounds.width as f64,
                height: metadata.capture_bounds.height as f64,
            }),
            coordinate_transform: cursor_engine::CursorCoordinateTransform {
                a00: metadata.coordinate_transform.a00,
                a01: metadata.coordinate_transform.a01,
                a10: metadata.coordinate_transform.a10,
                a11: metadata.coordinate_transform.a11,
                b0: metadata.coordinate_transform.b0,
                b1: metadata.coordinate_transform.b1,
            },
            topology: metadata.topology.as_ref().map(|topology| {
                cursor_engine::CursorTopologyInfo {
                    scale_factor: topology.scale_factor,
                }
            }),
            shapes: metadata
                .shapes
                .iter()
                .map(|shape| cursor_engine::CursorShapeInfo {
                    shape_id: shape.shape_id.clone(),
                    hotspot_x: shape.hotspot_x,
                    hotspot_y: shape.hotspot_y,
                    width: shape.width,
                    height: shape.height,
                    kind: shape.kind.clone(),
                })
                .collect(),
            click_window_ms: metadata.click_window_ms,
            health,
            event_count: metadata.event_count,
            index: metadata
                .index
                .iter()
                .map(|entry| cursor_engine::CursorEventIndexEntry {
                    event_index: entry.event_index,
                    t_ms: entry.t_ms,
                    file_offset: entry.file_offset,
                })
                .collect(),
            event_file: metadata.event_file.clone(),
            timebase: cursor_engine::CursorTelemetryTimebase {
                unit: cursor_engine::CursorTimebaseUnit::Ms,
                ticks_per_second: metadata.timebase.ticks_per_second,
            },
            sample_rate_hz: metadata.sample_rate_hz as f64,
            events: v2
                .events
                .iter()
                .map(|event| cursor_engine::CursorEvent {
                    t_ms: event.t_ms,
                    raw_x: Some(event.raw_x as f64),
                    raw_y: Some(event.raw_y as f64),
                    source_x: Some(event.source_x),
                    source_y: Some(event.source_y),
                    x: event.source_x,
                    y: event.source_y,
                    buttons: cursor_engine::CursorButtonState {
                        left: event.buttons.left,
                        right: event.buttons.right,
                        middle: event.buttons.middle,
                        x1: event.buttons.x1,
                        x2: event.buttons.x2,
                    },
                    button_event: Some(event.button_event.clone()),
                    button: None,
                    clicked: false,
                    visible: event.visible,
                    shape_id: Some(event.shape_id.clone()),
                    shape_changed: event.shape_changed,
                })
                .collect(),
        }
    }
}

/// Log once per unmapped cursor kind so new OS cursors surface in diagnostics
/// instead of silently rendering as the default arrow.
fn warn_unmapped_cursor_kind(shape_id: &str, shapes: &[cursor_engine::CursorShapeInfo]) {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};

    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

    let kind = shapes
        .iter()
        .find(|shape| shape.shape_id == shape_id)
        .map(|shape| shape.kind.clone())
        .unwrap_or_else(|| shape_id.to_string());
    let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut seen) = seen.lock() {
        if seen.insert(kind.clone()) {
            tracing::warn!(
                cursor_kind = %kind,
                "unmapped cursor shape; falling back to the default pointer"
            );
        }
    }
}

/// Parse the asset's viewBox into (x, y, w, h), falling back to the declared
/// asset extents.
fn cursor_view_box(asset: &cursor_engine::assets::CursorAsset) -> (f64, f64, f64, f64) {
    let view_box: Vec<f64> = asset
        .view_box
        .split_whitespace()
        .filter_map(|part| part.parse().ok())
        .collect();
    match view_box.as_slice() {
        &[x, y, w, h] if w > 0.0 && h > 0.0 => (x, y, w, h),
        _ => (0.0, 0.0, asset.width, asset.height),
    }
}

/// Split a float origin into an integer blit origin plus a quarter-pixel
/// phase index (0..=3), so the rendered raster covers the subpixel offset.
fn quantize_phase(origin: f64) -> (i32, u8) {
    let mut integer = origin.floor() as i32;
    let mut phase = ((origin - integer as f64) * 4.0).round() as i32;
    if phase == 4 {
        integer += 1;
        phase = 0;
    }
    (integer, phase as u8)
}

/// Substitutes the shared asset template tokens and builds a full SVG document.
/// When shadow is enabled a `<feDropShadow>` filter is injected so the cached
/// pixmap already contains the shadow, matching the preview overlay.
#[allow(clippy::too_many_arguments)]
fn build_cursor_svg(
    asset: &cursor_engine::assets::CursorAsset,
    settings: &CursorSettings,
    shadow: bool,
    pad_vb: f64,
    width: f64,
    height: f64,
    vb_x: f64,
    vb_y: f64,
    vb_w: f64,
    vb_h: f64,
) -> String {
    let fill = resolve_svg_color(&settings.fill_color, "#3b82f6");
    let stroke = resolve_svg_color(&settings.stroke_color, "#ffffff");
    let stroke_width = settings.stroke_width;

    let mut markup = asset.svg.clone();
    markup = markup.replace(
        "{Math.max(2, strokeWidth)}",
        &stroke_width.max(2.0).to_string(),
    );
    markup = markup.replace(
        "{strokeWidth || 1.5}",
        &if stroke_width > 0.0 {
            stroke_width
        } else {
            1.5
        }
        .to_string(),
    );
    markup = markup.replace("{strokeWidth}", &stroke_width.to_string());
    markup = markup.replace("{fill}", &fill);
    markup = markup.replace("{stroke}", &stroke);
    markup = markup.replace("{fillOpacity}", &settings.fill_opacity.to_string());
    markup = markup.replace("{strokeOpacity}", &settings.stroke_opacity.to_string());

    let view_box = format!(
        "{} {} {} {}",
        vb_x - pad_vb,
        vb_y - pad_vb,
        vb_w + pad_vb * 2.0,
        vb_h + pad_vb * 2.0
    );

    if shadow {
        let shadow_color = resolve_svg_color(&settings.shadow_color, "#000000");
        let std_deviation = (settings.shadow_blur / 2.0).max(0.0);
        // The filter region is expanded in view-box units to avoid clipping the
        // blurred shadow. pad_vb is already sized for the shadow extent.
        let filter_x = vb_x - pad_vb * 2.0;
        let filter_y = vb_y - pad_vb * 2.0;
        let filter_w = vb_w + pad_vb * 4.0;
        let filter_h = vb_h + pad_vb * 4.0;
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="{view_box}" width="{width}" height="{height}">
<defs>
<filter id="cursor-shadow" x="{filter_x}" y="{filter_y}" width="{filter_w}" height="{filter_h}" filterUnits="userSpaceOnUse">
<feDropShadow dx="{dx}" dy="{dy}" stdDeviation="{std_deviation}" flood-color="{shadow_color}" flood-opacity="{shadow_opacity}"/>
</filter>
</defs>
<g filter="url(#cursor-shadow)">{markup}</g>
</svg>"#,
            dx = settings.shadow_offset_x,
            dy = settings.shadow_offset_y,
            shadow_opacity = settings.shadow_opacity,
        )
    } else {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="{view_box}" width="{width}" height="{height}">{markup}</svg>"#
        )
    }
}

/// Returns a `#rrggbb` string for SVG substitution; `fallback` is used when the
/// value isn't a parseable CSS color (e.g. a `var(--...)` token).
fn resolve_svg_color(value: &str, fallback: &str) -> String {
    overlay_engine::parse_css_color(value)
        .map(|color| color.to_hex_string())
        .unwrap_or_else(|| fallback.into())
}

fn inv_alpha_lut() -> &'static [f32; 256] {
    static INV_ALPHA: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    INV_ALPHA.get_or_init(|| {
        let mut lut = [0.0f32; 256];
        for (a, val) in lut.iter_mut().enumerate().take(255).skip(1) {
            *val = 255.0 / a as f32;
        }
        lut[255] = 1.0;
        lut
    })
}

/// tiny-skia / resvg store pixels as premultiplied RGBA. The export frame uses
/// straight-alpha RGBA, so convert once when the cursor asset is cached or in-place per frame.
pub(crate) fn unpremultiply_rgba(data: &mut [u8]) {
    let inv_lut = inv_alpha_lut();
    for pixel in data.as_chunks_mut::<4>().0 {
        let alpha = pixel[3] as usize;
        if alpha > 0 && alpha < 255 {
            let inv = inv_lut[alpha];
            pixel[0] = (pixel[0] as f32 * inv).min(255.0) as u8;
            pixel[1] = (pixel[1] as f32 * inv).min(255.0) as u8;
            pixel[2] = (pixel[2] as f32 * inv).min(255.0) as u8;
        }
    }
}

/// Bytes in one `yuva420p` plane of `width`×`height`: full-resolution luma and
/// alpha plus 2×2-subsampled chroma (2.5 bytes per pixel instead of RGBA's 4).
pub(crate) fn yuva420p_len(width: u32, height: u32) -> usize {
    let (w, h) = (width as usize, height as usize);
    let chroma = (w / 2) * (h / 2);
    w * h * 2 + chroma * 2
}

/// BT.601 limited-range RGB→YUV tables in 16.16 fixed point, split per channel
/// so a pixel costs three table lookups and two adds instead of six multiplies.
struct Bt601Tables {
    y_r: [i32; 256],
    y_g: [i32; 256],
    y_b: [i32; 256],
    u_r: [i32; 256],
    u_g: [i32; 256],
    u_b: [i32; 256],
    v_r: [i32; 256],
    v_g: [i32; 256],
    v_b: [i32; 256],
}

fn bt601_tables() -> &'static Bt601Tables {
    static TABLES: std::sync::OnceLock<Bt601Tables> = std::sync::OnceLock::new();
    TABLES.get_or_init(|| {
        let mut tables = Bt601Tables {
            y_r: [0; 256],
            y_g: [0; 256],
            y_b: [0; 256],
            u_r: [0; 256],
            u_g: [0; 256],
            u_b: [0; 256],
            v_r: [0; 256],
            v_g: [0; 256],
            v_b: [0; 256],
        };
        const SCALE: f64 = 65536.0;
        // swscale's BT.601 coefficients scaled to the 219/224 limited ranges.
        let y = [0.256_788_2, 0.504_129_4, 0.097_905_9];
        let u = [-0.148_223_5, -0.290_992_2, 0.439_215_7];
        let v = [0.439_215_7, -0.367_788_2, -0.071_427_5];
        for value in 0..256 {
            let level = value as f64;
            tables.y_r[value] = (level * y[0] * SCALE).round() as i32;
            tables.y_g[value] = (level * y[1] * SCALE).round() as i32;
            tables.y_b[value] = (level * y[2] * SCALE).round() as i32;
            tables.u_r[value] = (level * u[0] * SCALE).round() as i32;
            tables.u_g[value] = (level * u[1] * SCALE).round() as i32;
            tables.u_b[value] = (level * u[2] * SCALE).round() as i32;
            tables.v_r[value] = (level * v[0] * SCALE).round() as i32;
            tables.v_g[value] = (level * v[1] * SCALE).round() as i32;
            tables.v_b[value] = (level * v[2] * SCALE).round() as i32;
        }
        tables
    })
}

/// Convert a premultiplied RGBA plane into the `yuva420p` layout FFmpeg's
/// `overlay` blends directly: full-resolution Y and A plus 2×2-subsampled U/V
/// in BT.601 limited range.
///
/// This folds the previously separate unpremultiply pass into the conversion
/// and lets the export ship 2.5 bytes per pixel instead of 4 — the overlay
/// filter then no longer auto-inserts a per-plane swscale RGBA→YUVA420P.
/// Dimensions must be even (callers align plane rects to the chroma grid).
pub(crate) fn rgba_to_yuva420p(src: &[u8], width: u32, height: u32, dst: &mut [u8]) {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
        return;
    }
    if src.len() < w * h * 4 || dst.len() < yuva420p_len(width, height) {
        return;
    }
    let tables = bt601_tables();
    let inv_lut = inv_alpha_lut();
    let y_size = w * h;
    let (cw, ch) = (w / 2, h / 2);
    let c_size = cw * ch;
    let (y_plane, rest) = dst.split_at_mut(y_size);
    let (u_plane, rest) = rest.split_at_mut(c_size);
    let (v_plane, a_plane) = rest.split_at_mut(c_size);

    for row in 0..ch {
        for col in 0..cw {
            let mut u_sum = 0i32;
            let mut v_sum = 0i32;
            for dy in 0..2 {
                let src_row = &src[((row * 2 + dy) * w + col * 2) * 4..][..8];
                for dx in 0..2 {
                    let pixel = &src_row[dx * 4..dx * 4 + 4];
                    let alpha = pixel[3] as usize;
                    let (red, green, blue) = if alpha > 0 && alpha < 255 {
                        let inv = inv_lut[alpha];
                        (
                            (pixel[0] as f32 * inv).min(255.0) as u8,
                            (pixel[1] as f32 * inv).min(255.0) as u8,
                            (pixel[2] as f32 * inv).min(255.0) as u8,
                        )
                    } else {
                        (pixel[0], pixel[1], pixel[2])
                    };
                    let (r, g, b) = (red as usize, green as usize, blue as usize);
                    let index = (row * 2 + dy) * w + col * 2 + dx;
                    // 16 + the 219-scaled luma, rounded to the nearest level.
                    y_plane[index] =
                        ((tables.y_r[r] + tables.y_g[g] + tables.y_b[b] + (16 << 16) + (1 << 15))
                            >> 16)
                            .clamp(16, 235) as u8;
                    a_plane[index] = swscale_alpha(pixel[3]);
                    u_sum += tables.u_r[r] + tables.u_g[g] + tables.u_b[b];
                    v_sum += tables.v_r[r] + tables.v_g[g] + tables.v_b[b];
                }
            }
            // Average the four 16.16 chroma samples in the block, then offset
            // into the limited 16..240 chroma range.
            let chroma_index = row * cw + col;
            u_plane[chroma_index] = chroma_level(u_sum);
            v_plane[chroma_index] = chroma_level(v_sum);
        }
    }
}

/// Round one 2×2 chroma block sum (four 16.16 samples) into 8-bit U/V.
fn chroma_level(sum: i32) -> u8 {
    // `sum` is at a (4 * 65536) scale. Adding half a level before the
    // arithmetic shift rounds half up for either sign; 128 then centers the
    // limited-range chroma plane.
    (((128 << 18) + sum + (1 << 17)) >> 18).clamp(16, 240) as u8
}

/// swscale's alpha transfer for RGBA→YUVA420P: it scales by 255/254 with a
/// fixed 126/254 bias, so 128 becomes 129 while 127 stays 127. Matching it
/// keeps the blend weight (and therefore every semi-transparent pixel) equal
/// to the RGBA transport this replaced.
fn swscale_alpha(alpha: u8) -> u8 {
    (((alpha as u32) * 255 + 126) / 254).min(255) as u8
}

/// Generates a grayscale anti-aliased rounded rectangle mask PNG for fast hardware/SIMD compositing with alphamerge.
pub fn generate_rounded_rect_mask_png(
    width: u32,
    height: u32,
    radius: f32,
) -> Result<Vec<u8>, String> {
    let pixmap = render_rounded_rect_mask_pixmap(width, height, radius)
        .ok_or_else(|| "failed to allocate mask pixmap".to_string())?;
    pixmap
        .encode_png()
        .map_err(|e| format!("encode mask png: {e}"))
}

/// Grayscale rounded-rect coverage mask (white inside, black outside) shared
/// by the alphamerge PNG and the canvas corner-patch renderer.
pub(crate) fn render_rounded_rect_mask_pixmap(
    width: u32,
    height: u32,
    radius: f32,
) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new(width.max(1), height.max(1))?;
    pixmap.fill(Color::BLACK);

    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);

    let mut pb = PathBuilder::new();
    if r <= 0.0 {
        pb.move_to(0.0, 0.0);
        pb.line_to(w, 0.0);
        pb.line_to(w, h);
        pb.line_to(0.0, h);
        pb.close();
    } else {
        pb.move_to(r, 0.0);
        pb.line_to(w - r, 0.0);
        pb.quad_to(w, 0.0, w, r);
        pb.line_to(w, h - r);
        pb.quad_to(w, h, w - r, h);
        pb.line_to(r, h);
        pb.quad_to(0.0, h, 0.0, h - r);
        pb.line_to(0.0, r);
        pb.quad_to(0.0, 0.0, r, 0.0);
        pb.close();
    }

    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(Color::WHITE);
        paint.anti_alias = true;
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    Some(pixmap)
}

/// Generates a grayscale anti-aliased circle mask PNG for fast hardware/SIMD compositing with alphamerge.
pub fn generate_circle_mask_png(width: u32, height: u32) -> Result<Vec<u8>, String> {
    let mut pixmap = Pixmap::new(width.max(1), height.max(1))
        .ok_or_else(|| "failed to allocate circle mask pixmap".to_string())?;
    pixmap.fill(Color::BLACK);

    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    let rx = (w / 2.0).min(h / 2.0);
    let ry = rx;
    let cx = w / 2.0;
    let cy = h / 2.0;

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

    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(Color::WHITE);
        paint.anti_alias = true;
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    pixmap
        .encode_png()
        .map_err(|e| format!("encode circle mask png: {e}"))
}

/// Return the exact presentation timestamp for a CFR output frame.
///
/// Keeping this as a rational calculation until the last possible boundary
/// prevents the per-frame floor in the old feeder from accumulating a visible
/// cursor lag over long exports.
pub(crate) fn frame_time_ms(frame_index: u64, fps: u32) -> f64 {
    if fps == 0 {
        return 0.0;
    }
    frame_index as f64 * 1_000.0 / fps as f64
}

/// Map an output presentation timestamp to the source timestamp for the active
/// segment. The result remains fractional so the cursor engine can interpolate
/// at the same PTS that FFmpeg assigns to the overlay frame.
pub(crate) fn source_time_for_output(segments: &[RenderSegment], output_ms: f64) -> Option<f64> {
    if !output_ms.is_finite() || output_ms < 0.0 {
        return None;
    }
    let segment = segments.iter().find(|segment| {
        output_ms >= segment.output_start_ms as f64 && output_ms < segment.output_end_ms as f64
    })?;
    let output_duration = segment
        .output_end_ms
        .saturating_sub(segment.output_start_ms) as f64;
    let source_duration = segment.source_out_ms.saturating_sub(segment.source_in_ms) as f64;
    if output_duration <= 0.0 || source_duration <= 0.0 {
        return None;
    }
    let elapsed = (output_ms - segment.output_start_ms as f64).clamp(0.0, output_duration);
    let ratio = source_duration / output_duration;
    Some((segment.source_in_ms as f64 + elapsed * ratio).min(segment.source_out_ms as f64))
}

fn parse_color(value: &str, fallback: Rgba) -> Rgba {
    match overlay_engine::parse_css_color(value) {
        Some(color) => {
            let [red, green, blue, _] = color.to_rgba8();
            Rgba {
                red,
                green,
                blue,
                alpha: color.a.clamp(0.0, 1.0),
            }
        }
        None => fallback,
    }
}

impl Rgba {
    const fn opaque(red: u8, green: u8, blue: u8) -> Self {
        Self {
            red,
            green,
            blue,
            alpha: 1.0,
        }
    }
}

fn blend_pixel(target: &mut DrawTarget, x: i32, y: i32, color: Rgba, clip: &ClipRect) {
    if x < 0 || y < 0 || x >= target.canvas_w as i32 || !clip.contains(x, y) {
        return;
    }
    let tx = x - target.origin_x;
    let ty = y - target.origin_y;
    if tx < 0 || ty < 0 || tx >= target.stride_w as i32 || ty >= target.height as i32 {
        return;
    }
    let index = (ty as usize * target.stride_w as usize + tx as usize) * 4;
    let frame = &mut *target.frame;
    if index + 3 >= frame.len() {
        return;
    }
    let source_alpha = color.alpha.clamp(0.0, 1.0);
    let destination_alpha = frame[index + 3] as f32 / 255.0;
    let output_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
    if output_alpha <= f32::EPSILON {
        return;
    }
    frame[index] = ((color.red as f32 * source_alpha
        + frame[index] as f32 * destination_alpha * (1.0 - source_alpha))
        / output_alpha) as u8;
    frame[index + 1] = ((color.green as f32 * source_alpha
        + frame[index + 1] as f32 * destination_alpha * (1.0 - source_alpha))
        / output_alpha) as u8;
    frame[index + 2] = ((color.blue as f32 * source_alpha
        + frame[index + 2] as f32 * destination_alpha * (1.0 - source_alpha))
        / output_alpha) as u8;
    frame[index + 3] = (output_alpha * 255.0).round() as u8;
}

/// Antialiased disc coverage for a pixel center at `distance` from a disc of
/// `radius`: fully covered below `radius - 0.5`, a 1px linear edge band, and
/// zero beyond `radius + 0.5`.
fn disc_coverage(distance: f64, radius: f64) -> f64 {
    (radius + 0.5 - distance).clamp(0.0, 1.0)
}

#[allow(clippy::too_many_arguments)]
fn fill_disc(
    target: &mut DrawTarget,
    cx: f64,
    cy: f64,
    radius: f64,
    color: Rgba,
    alpha: f64,
    clip: &ClipRect,
) {
    let outer = radius + 0.5;
    let min_x = (cx - outer).floor().max(0.0) as u32;
    let max_x = (cx + outer).ceil().min(target.canvas_w as f64) as u32;
    let min_y = (cy - outer).floor().max(0.0) as u32;
    let max_y = (cy + outer).ceil().min(target.canvas_h as f64) as u32;
    for py in min_y..max_y {
        for px in min_x..max_x {
            if !clip.contains(px as i32, py as i32) {
                continue;
            }
            let dx = px as f64 + 0.5 - cx;
            let dy = py as f64 + 0.5 - cy;
            let coverage = disc_coverage((dx * dx + dy * dy).sqrt(), radius);
            if coverage <= 0.0 {
                continue;
            }
            blend_pixel(
                target,
                px as i32,
                py as i32,
                color.with_alpha(alpha * coverage),
                clip,
            );
        }
    }
}

/// Spotlight click style: a solid core disc at `0.55r` and a halo out to `r`
/// whose alpha falls off quadratically to zero at half strength.
#[allow(clippy::too_many_arguments)]
fn fill_spotlight_glow(
    target: &mut DrawTarget,
    cx: f64,
    cy: f64,
    radius: f64,
    color: Rgba,
    alpha: f64,
    clip: &ClipRect,
) {
    let core = radius * 0.55;
    let outer = radius + 0.5;
    let min_x = (cx - outer).floor().max(0.0) as u32;
    let max_x = (cx + outer).ceil().min(target.canvas_w as f64) as u32;
    let min_y = (cy - outer).floor().max(0.0) as u32;
    let max_y = (cy + outer).ceil().min(target.canvas_h as f64) as u32;
    for py in min_y..max_y {
        for px in min_x..max_x {
            if !clip.contains(px as i32, py as i32) {
                continue;
            }
            let dx = px as f64 + 0.5 - cx;
            let dy = py as f64 + 0.5 - cy;
            let distance = (dx * dx + dy * dy).sqrt();
            let edge = disc_coverage(distance, radius);
            if edge <= 0.0 {
                continue;
            }
            let pixel_alpha = if distance <= core {
                // AA on the core/halo boundary keeps a continuous edge.
                alpha * edge
            } else {
                let t = ((distance - core) / (radius - core).max(f64::EPSILON)).clamp(0.0, 1.0);
                alpha * 0.5 * (1.0 - t) * (1.0 - t) * edge
            };
            if pixel_alpha <= 0.0 {
                continue;
            }
            blend_pixel(
                target,
                px as i32,
                py as i32,
                color.with_alpha(pixel_alpha),
                clip,
            );
        }
    }
}

/// Ring (ripple) with a `thickness`-wide stroke centered on `radius`, sampled
/// analytically at pixel centers for 1px antialiased edges.
#[allow(clippy::too_many_arguments)]
fn draw_ring_aa(
    target: &mut DrawTarget,
    cx: f64,
    cy: f64,
    radius: f64,
    thickness: f64,
    color: Rgba,
    alpha: f64,
    clip: &ClipRect,
) {
    let half_stroke = thickness / 2.0;
    let outer = radius + half_stroke + 0.5;
    let min_x = (cx - outer).floor().max(0.0) as u32;
    let max_x = (cx + outer).ceil().min(target.canvas_w as f64) as u32;
    let min_y = (cy - outer).floor().max(0.0) as u32;
    let max_y = (cy + outer).ceil().min(target.canvas_h as f64) as u32;
    for py in min_y..max_y {
        for px in min_x..max_x {
            if !clip.contains(px as i32, py as i32) {
                continue;
            }
            let dx = px as f64 + 0.5 - cx;
            let dy = py as f64 + 0.5 - cy;
            let distance = (dx * dx + dy * dy).sqrt();
            // A stroke centered on `radius` covers |d - radius| < half + AA.
            let coverage = (half_stroke + 0.5 - (distance - radius).abs()).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                continue;
            }
            blend_pixel(
                target,
                px as i32,
                py as i32,
                color.with_alpha(alpha * coverage),
                clip,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exports::{
        RenderCropFloat, RenderPlanScreenFraming, RenderPlanScreenFramingKeyframe,
        RenderPlanScreenFramingWindow,
    };

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct FractionalParityFixture {
        canvas: RenderCanvas,
        screen_rect: GoldenScreenRect,
        telemetry: CursorTelemetryFile,
        segments: Vec<RenderSegment>,
        zoom_segments: Vec<RenderPlanZoomSegment>,
        frames: Vec<GoldenFrame>,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenScreenRect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenFrame {
        time_ms: f64,
        expected: GoldenFrameExpectation,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenFrameExpectation {
        source_time_ms: f64,
        source_point: GoldenPoint,
        zoom: GoldenZoom,
        cursor_point: GoldenPoint,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenPoint {
        x: f64,
        y: f64,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenZoom {
        progress: f64,
        scale: f64,
        crop: GoldenCrop,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenCrop {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    fn fractional_parity_fixture() -> FractionalParityFixture {
        serde_json::from_str(include_str!(
            "../../../../../tooling/golden-fixtures/preview-rust-fractional-frame.json"
        ))
        .expect("fractional preview/Rust golden fixture is valid")
    }

    fn assert_within_half_pixel(label: &str, actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() <= 0.5,
            "{label}: expected {expected}, got {actual}"
        );
    }

    fn make_v2_telemetry() -> CursorTelemetryFile {
        CursorTelemetryFile {
            schema_version: 2,
            asset_id: "cursor-events:recording".into(),
            recording_id: "recording".into(),
            source_width: 100.0,
            source_height: 100.0,
            sample_rate_hz: 60.0,
            capture_bounds: Some(cursor_engine::CursorCaptureBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            }),
            coordinate_transform: cursor_engine::CursorCoordinateTransform::default(),
            topology: None,
            shapes: Vec::new(),
            click_window_ms: 350,
            health: cursor_engine::CursorTelemetryHealth::Healthy,
            event_count: 2,
            index: Vec::new(),
            event_file: "cursor_events.bin".into(),
            timebase: cursor_engine::CursorTelemetryTimebase::default(),
            events: vec![
                cursor_engine::CursorEvent {
                    t_ms: 0,
                    x: 10.0,
                    y: 20.0,
                    visible: true,
                    ..Default::default()
                },
                cursor_engine::CursorEvent {
                    t_ms: 100,
                    x: 40.0,
                    y: 50.0,
                    button: Some("left".into()),
                    button_event: Some("down".into()),
                    clicked: true,
                    visible: true,
                    ..Default::default()
                },
            ],
        }
        .normalize()
    }

    fn segments() -> Vec<RenderSegment> {
        vec![RenderSegment {
            asset_id: "recording".into(),
            stream_index: None,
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
        }]
    }

    #[test]
    fn maps_output_time_to_source_time_for_a_segment() {
        assert_eq!(source_time_for_output(&segments(), 500.0), Some(500.0));
    }

    #[test]
    fn maps_exact_fractional_frame_pts_without_flooring_time() {
        let mut scaled = segments();
        scaled[0].source_out_ms = 2_000;

        let frame_time_ms = frame_time_ms(1, 30);
        let source_time = source_time_for_output(&scaled, frame_time_ms).expect("active segment");

        assert!((frame_time_ms - (1_000.0 / 30.0)).abs() < 0.000_001);
        assert!((source_time - (2_000.0 / 30.0)).abs() < 0.000_001);
    }

    #[test]
    fn framing_track_maps_source_points_through_the_pose_and_clips_to_the_dest() {
        let canvas = test_canvas(200, 200, 0);
        let mut renderer = CursorRenderer::new(
            CursorSettings::default(),
            make_v2_telemetry(),
            &segments(),
            &canvas,
        )
        .expect("cursor renderer");
        let keyframe = |time_ms: u64| RenderPlanScreenFramingKeyframe {
            time_ms,
            source_x: 0.25,
            source_y: 0.0,
            source_width: 0.5,
            source_height: 1.0,
            dest_x: 20.0,
            dest_y: 30.0,
            dest_width: 100.0,
            dest_height: 110.0,
        };
        let framing = RenderPlanScreenFraming {
            windows: vec![RenderPlanScreenFramingWindow {
                start_ms: 0,
                end_ms: 400,
                mode: "fill".into(),
                keyframes: vec![keyframe(0), keyframe(400)],
            }],
        };
        renderer.set_framing_track(Some(ScreenFramingTrack {
            framing,
            fit_rect: (0.0, 0.0, 200.0, 200.0),
        }));
        let transform = renderer.resolve_zoom_transform_at(100.0);
        let screen = renderer.screen_entry_at(100.0);
        match &screen {
            CursorScreenPose::Framed { clip, .. } => {
                assert_eq!((clip.x, clip.y, clip.w, clip.h), (20, 30, 100, 110));
            }
            CursorScreenPose::Fit { .. } => panic!("expected a framed cursor screen"),
        }
        let (x, y, scale) = renderer.map_source_point(&transform, 10.0, 20.0, &screen);
        // u = (0.10 - 0.25) / 0.5 = -0.3 → x = 20 - 30 = -10; v = 0.20 → y = 30 + 22 = 52.
        assert!((x - (-10.0)).abs() < 1e-6);
        assert!((y - 52.0).abs() < 1e-6);
        // 100 canvas px / (0.5 crop · 100 telemetry px) = 2 px per source px.
        assert!((scale - 2.0).abs() < 1e-6);

        // Outside the framing window the cursor falls back to the legacy fit
        // placement (legacy frames are rendered outside the framing chain).
        let fit_screen = renderer.screen_entry_at(500.0);
        match &fit_screen {
            CursorScreenPose::Fit { clip, .. } => {
                assert_eq!((clip.x, clip.y, clip.w, clip.h), (0, 0, 200, 200));
            }
            CursorScreenPose::Framed { .. } => panic!("expected the legacy fit fallback"),
        }
        let (fx, fy, fscale) = renderer.map_source_point(&transform, 10.0, 20.0, &fit_screen);
        assert!((fx - 20.0).abs() < 1e-6);
        assert!((fy - 40.0).abs() < 1e-6);
        assert!((fscale - 2.0).abs() < 1e-6);
    }

    fn test_canvas(width: u32, height: u32, padding: u32) -> RenderCanvas {
        RenderCanvas {
            width,
            height,
            padding,
            ..Default::default()
        }
    }

    #[test]
    fn parses_css_colors_for_svg_and_raster_paths() {
        // Look presets store functional colors (e.g. "Neon Pop"'s
        // `rgb(190, 242, 100)`); the old hex-only parsers silently fell back
        // to the blue accent.
        assert_eq!(
            resolve_svg_color("rgb(190, 242, 100)", "#3b82f6"),
            "#bef264"
        );
        assert_eq!(resolve_svg_color("#bef264", "#3b82f6"), "#bef264");
        assert_eq!(resolve_svg_color("white", "#3b82f6"), "#ffffff");
        assert_eq!(resolve_svg_color("hsl(120 100% 25%)", "#3b82f6"), "#008000");
        assert_eq!(
            resolve_svg_color("rgba(255,255,255,0.85)", "#3b82f6"),
            "#ffffffd9"
        );
        assert_eq!(resolve_svg_color("garbage(", "#3b82f6"), "#3b82f6");

        let lime = parse_color("rgb(190, 242, 100)", Rgba::opaque(0, 0, 0));
        assert_eq!((lime.red, lime.green, lime.blue), (190, 242, 100));
        assert_eq!(lime.alpha, 1.0);
        let translucent = parse_color("rgba(255,255,255,0.85)", Rgba::opaque(0, 0, 0));
        assert_eq!(
            (translucent.red, translucent.green, translucent.blue),
            (255, 255, 255)
        );
        assert!((translucent.alpha - 0.85).abs() < 0.01);
        let fallback = parse_color("var(--accent)", Rgba::opaque(96, 165, 250));
        assert_eq!(
            (fallback.red, fallback.green, fallback.blue),
            (96, 165, 250)
        );
    }

    #[test]
    fn renders_a_non_empty_cursor_frame() {
        let mut renderer = CursorRenderer::new(
            CursorSettings::default(),
            make_v2_telemetry(),
            &segments(),
            &test_canvas(100, 100, 0),
        )
        .expect("valid cursor renderer");
        let mut frame = vec![0; 100 * 100 * 4];
        renderer.render_frame_at(100.0, &mut frame);
        assert!(frame.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 0));
    }

    #[test]
    fn frame_bounds_cover_every_drawn_pixel() {
        let mut renderer = CursorRenderer::new(
            CursorSettings {
                click_feedback: "ripple".into(),
                click_size: 40.0,
                ..Default::default()
            },
            make_v2_telemetry(),
            &segments(),
            &test_canvas(200, 200, 0),
        )
        .expect("valid cursor renderer");
        let mut frame = vec![0; 200 * 200 * 4];
        renderer.render_frame_at(100.0, &mut frame);
        let (bx0, by0, bx1, by1) = renderer.frame_bounds(100.0).expect("cursor visible");
        let mut found: Option<(u32, u32, u32, u32)> = None;
        for y in 0..200u32 {
            for x in 0..200u32 {
                let index = ((y * 200 + x) * 4) as usize;
                if frame[index + 3] == 0 {
                    continue;
                }
                found = Some(match found {
                    Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                    None => (x, y, x, y),
                });
            }
        }
        let (x0, y0, x1, y1) = found.expect("drawn cursor");
        assert!(
            bx0 <= x0 as f64
                && by0 <= y0 as f64
                && bx1 >= x1 as f64 + 1.0
                && by1 >= y1 as f64 + 1.0,
            "bounds {bx0},{by0}..{bx1},{by1} miss drawn pixels {x0},{y0}..{x1},{y1}"
        );
    }

    #[test]
    fn rgba_to_yuva420p_matches_swscale_bt601_levels() {
        // Reference values from FFmpeg 9.0.1 `format=yuva420p` on solid
        // colours (see docs/benchmarks/phase-2-results.md).
        let colours: [[u8; 3]; 4] = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];
        let (width, height) = (8u32, 2u32);
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        for (block, colour) in colours.iter().enumerate() {
            for dy in 0..2u32 {
                for dx in 0..2u32 {
                    let x = block as u32 * 2 + dx;
                    let index = ((dy * width + x) * 4) as usize;
                    rgba[index] = colour[0];
                    rgba[index + 1] = colour[1];
                    rgba[index + 2] = colour[2];
                    rgba[index + 3] = 255;
                }
            }
        }
        let mut plane = vec![0u8; yuva420p_len(width, height)];
        rgba_to_yuva420p(&rgba, width, height, &mut plane);

        let y_size = (width * height) as usize;
        let c_size = ((width / 2) * (height / 2)) as usize;
        let a_offset = y_size + c_size * 2;
        assert_eq!(plane[0], 81);
        assert_eq!(plane[y_size], 90);
        assert_eq!(plane[y_size + c_size], 240);
        assert_eq!(plane[2], 145);
        assert_eq!(plane[y_size + 1], 54);
        assert_eq!(plane[y_size + c_size + 1], 34);
        assert_eq!(plane[4], 41);
        assert_eq!(plane[y_size + 2], 240);
        assert_eq!(plane[y_size + c_size + 2], 110);
        assert_eq!(plane[6], 235);
        assert_eq!(plane[y_size + 3], 128);
        assert_eq!(plane[y_size + c_size + 3], 128);
        assert!(plane[a_offset..].iter().all(|alpha| *alpha == 255));
    }

    #[test]
    fn rgba_to_yuva420p_unpremultiplies_and_keeps_transparency_neutral() {
        // Premultiplied 50% white with alpha 128 must unpremultiply to white
        // before the colour conversion; a fully transparent pixel stays at the
        // neutral black level for both luma and chroma.
        let (width, height) = (4u32, 2u32);
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        for pixel in 0..(width * height) as usize {
            let premultiplied = if pixel % 2 == 0 {
                [128, 128, 128, 128]
            } else {
                [0, 0, 0, 0]
            };
            rgba[pixel * 4..pixel * 4 + 4].copy_from_slice(&premultiplied);
        }
        let mut plane = vec![0u8; yuva420p_len(width, height)];
        rgba_to_yuva420p(&rgba, width, height, &mut plane);

        let y_size = (width * height) as usize;
        let c_size = ((width / 2) * (height / 2)) as usize;
        let a_offset = y_size + c_size * 2;
        assert_eq!(plane[0], 235, "premultiplied white unpremultiplies first");
        assert_eq!(plane[1], 16, "transparent pixel keeps the black level");
        assert_eq!(plane[a_offset], 129, "matches swscale's alpha transfer");
        assert_eq!(plane[a_offset + 1], 0);
        assert!(plane[y_size..y_size + c_size]
            .iter()
            .all(|chroma| *chroma == 128));
    }

    #[test]
    fn swscale_alpha_scales_by_255_over_254() {
        // Reference values captured from FFmpeg 9.0.1 RGBA→YUVA420P (the whole
        // 0..=255 table matches this formula).
        assert_eq!(swscale_alpha(0), 0);
        assert_eq!(swscale_alpha(1), 1);
        assert_eq!(swscale_alpha(64), 64);
        assert_eq!(swscale_alpha(127), 127);
        assert_eq!(swscale_alpha(128), 129);
        assert_eq!(swscale_alpha(129), 130);
        assert_eq!(swscale_alpha(200), 201);
        assert_eq!(swscale_alpha(254), 255);
        assert_eq!(swscale_alpha(255), 255);
    }

    #[test]
    fn tile_render_is_pixel_identical_to_the_full_canvas_crop() {
        let mut renderer = CursorRenderer::new(
            CursorSettings {
                click_feedback: "ripple".into(),
                click_size: 40.0,
                shadow_enabled: true,
                shadow_blur: 12.0,
                shadow_offset_x: 3.0,
                shadow_offset_y: 4.0,
                shadow_opacity: 0.6,
                ..Default::default()
            },
            make_v2_telemetry(),
            &segments(),
            &test_canvas(200, 200, 0),
        )
        .expect("valid cursor renderer");
        let time_ms = 100.0;
        let mut full = vec![0; 200 * 200 * 4];
        renderer.render_frame_at(time_ms, &mut full);
        let (bx0, by0, bx1, by1) = renderer.frame_bounds(time_ms).expect("cursor visible");
        let origin_x = (bx0.floor().max(0.0) as u32) & !1;
        let origin_y = (by0.floor().max(0.0) as u32) & !1;
        let tile_w = (((bx1.ceil().max(0.0) as u32).saturating_sub(origin_x) + 2) + 1) & !1;
        let tile_h = (((by1.ceil().max(0.0) as u32).saturating_sub(origin_y) + 2) + 1) & !1;
        let mut tile = vec![0; (tile_w * tile_h * 4) as usize];
        renderer.render_frame_at_offset(
            time_ms,
            &mut tile,
            tile_w,
            tile_h,
            origin_x as i32,
            origin_y as i32,
        );
        for row in 0..tile_h {
            for col in 0..tile_w {
                let tile_index = ((row * tile_w + col) * 4) as usize;
                let canvas_x = origin_x + col;
                let canvas_y = origin_y + row;
                if canvas_x >= 200 || canvas_y >= 200 {
                    // Transparent canvas overflow.
                    assert_eq!(&tile[tile_index..tile_index + 4], &[0, 0, 0, 0]);
                    continue;
                }
                let full_index = ((canvas_y * 200 + canvas_x) * 4) as usize;
                assert_eq!(
                    &tile[tile_index..tile_index + 4],
                    &full[full_index..full_index + 4],
                    "tile pixel {col},{row} differs from the full-canvas crop"
                );
            }
        }
    }

    #[test]
    fn press_animation_scales_the_rendered_cursor_sprite() {
        // Dense 8 ms stationary telemetry at (500, 400) with a left press at
        // 1000..1090; the press spring shrinks the sprite to ~0.80 while held
        // and overshoots to ~1.04 on release.
        let mut times: Vec<u64> = (0..=3_000).step_by(8).collect();
        times.push(1_090);
        times.sort_unstable();
        let events: Vec<cursor_engine::CursorEvent> = times
            .into_iter()
            .map(|t_ms| {
                let (button_event, left) = if t_ms == 1_000 {
                    ("left-down", true)
                } else if t_ms == 1_090 {
                    ("left-up", false)
                } else if (1_000..1_090).contains(&t_ms) {
                    ("left-held", true)
                } else {
                    ("none", false)
                };
                cursor_engine::CursorEvent {
                    t_ms,
                    x: 500.0,
                    y: 400.0,
                    visible: true,
                    buttons: cursor_engine::CursorButtonState {
                        left,
                        ..Default::default()
                    },
                    button_event: Some(button_event.into()),
                    ..Default::default()
                }
            })
            .collect();
        let telemetry = CursorTelemetryFile {
            schema_version: 2,
            asset_id: "cursor-events:recording".into(),
            recording_id: "recording".into(),
            source_width: 1920.0,
            source_height: 1080.0,
            sample_rate_hz: 120.0,
            capture_bounds: Some(cursor_engine::CursorCaptureBounds {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            }),
            coordinate_transform: cursor_engine::CursorCoordinateTransform::default(),
            topology: None,
            shapes: Vec::new(),
            click_window_ms: 350,
            health: cursor_engine::CursorTelemetryHealth::Healthy,
            event_count: events.len() as u64,
            index: Vec::new(),
            event_file: "cursor_events.bin".into(),
            timebase: cursor_engine::CursorTelemetryTimebase::default(),
            events,
        };

        let mut press_segments = segments();
        press_segments[0].source_out_ms = 3_000;
        press_segments[0].output_end_ms = 3_000;

        let settings = CursorSettings {
            click_feedback: "none".into(),
            shadow_enabled: false,
            smooth_movement: false,
            scale: 3.0,
            ..Default::default()
        };

        let canvas = test_canvas(960, 540, 0);
        let mut renderer = CursorRenderer::new(settings, telemetry, &press_segments, &canvas)
            .expect("valid cursor renderer");

        // Alpha coverage plus the bbox edge nearest the tip (hotspot): the
        // arrow's tip corner must stay pinned while the sprite scales around
        // it.
        let alpha_metrics = |renderer: &mut CursorRenderer, output_ms: f64| -> (f64, u32, u32) {
            let mut frame = vec![0u8; 960 * 540 * 4];
            renderer.render_frame_at(output_ms, &mut frame);
            let (mut area, mut min_x, mut min_y) = (0.0, u32::MAX, u32::MAX);
            for py in 0..540u32 {
                for px in 0..960u32 {
                    if frame[(py * 960 + px) as usize * 4 + 3] > 0 {
                        area += 1.0;
                        min_x = min_x.min(px);
                        min_y = min_y.min(py);
                    }
                }
            }
            (area, min_x, min_y)
        };

        // Reference area 10 ms before the press (scale 1.0).
        let (baseline, base_min_x, base_min_y) = alpha_metrics(&mut renderer, 990.0);
        assert!(baseline > 0.0);
        // Held at the release edge: ~0.80 linear -> ~0.64 area.
        let (pressed_area, pressed_min_x, pressed_min_y) = alpha_metrics(&mut renderer, 1_090.0);
        let pressed = pressed_area / baseline;
        assert!(
            (0.55..=0.75).contains(&pressed),
            "pressed area ratio {pressed}"
        );
        // Release overshoot peaks ~+147 ms after the press end at ~1.041.
        let (rebound_area, rebound_min_x, rebound_min_y) = alpha_metrics(&mut renderer, 1_237.0);
        let rebound = rebound_area / baseline;
        assert!(rebound > 1.03, "rebound area ratio {rebound}");
        // Long settled: identical raster to the reference frame.
        let (settled_area, settled_min_x, settled_min_y) = alpha_metrics(&mut renderer, 1_900.0);
        let settled = settled_area / baseline;
        assert!(
            (0.97..=1.03).contains(&settled),
            "settled area ratio {settled}"
        );
        // The tip never wanders: the bbox edge at the hotspot stays within
        // 1 px of the reference even while the sprite shrinks and overshoots
        // (stroke extent scales sub-pixel).
        for (name, min_x, min_y) in [
            ("pressed", pressed_min_x, pressed_min_y),
            ("rebound", rebound_min_x, rebound_min_y),
            ("settled", settled_min_x, settled_min_y),
        ] {
            assert!(
                min_x.abs_diff(base_min_x) <= 1 && min_y.abs_diff(base_min_y) <= 1,
                "{name} tip anchor: bbox min ({min_x},{min_y}) vs ({base_min_x},{base_min_y})"
            );
        }
    }

    #[test]
    fn rasterized_cursor_uses_asset_hotspot_and_fill_color() {
        let settings = CursorSettings {
            preset: "recorded-system".into(),
            fill_color: "#ff0000".into(),
            stroke_color: "#ffffff".into(),
            shadow_enabled: false,
            scale: 2.0,
            ..Default::default()
        };

        let mut renderer = CursorRenderer::new(
            settings,
            make_v2_telemetry(),
            &segments(),
            &test_canvas(100, 100, 0),
        )
        .expect("valid cursor renderer");
        let mut frame = vec![0; 100 * 100 * 4];
        // Time 0 places the cursor at the first telemetry sample (10, 20).
        renderer.render_frame_at(0.0, &mut frame);

        let mut found = false;
        for index in (0..frame.len()).step_by(4) {
            let pixel = &frame[index..index + 4];
            // The recorded cursor arrow is filled with the configured red.
            if pixel[3] > 200 && pixel[0] > 200 && pixel[1] < 50 && pixel[2] < 50 {
                found = true;
                break;
            }
        }
        assert!(
            found,
            "expected a solid red cursor pixel in the rendered frame"
        );
    }

    #[test]
    fn spotlight_click_effect_draws_a_radial_glow_beyond_the_core() {
        let settings = CursorSettings {
            click_feedback: "spotlight".into(),
            click_color: "#00ff00".into(),
            click_size: 40.0,
            ..Default::default()
        };

        let mut renderer = CursorRenderer::new(
            settings,
            make_v2_telemetry(),
            &segments(),
            &test_canvas(100, 100, 0),
        )
        .expect("valid cursor renderer");
        let mut frame = vec![0; 100 * 100 * 4];
        // The second telemetry sample is a left-click at (40, 50) and time 100,
        // which is the start of the click effect (progress 0, full intensity).
        renderer.render_frame_at(100.0, &mut frame);

        let mut core_pixel_count = 0;
        let mut glow_pixel_count = 0;
        for py in 0..100u32 {
            for px in 0..100u32 {
                let dx = px as f64 - 40.0;
                let dy = py as f64 - 50.0;
                let distance = (dx * dx + dy * dy).sqrt();
                let index = (py as usize * 100 + px as usize) * 4;
                let pixel = &frame[index..index + 4];
                if pixel[3] > 10 && pixel[1] > 100 {
                    if distance <= 5.0 {
                        core_pixel_count += 1;
                    } else if distance <= 12.0 {
                        glow_pixel_count += 1;
                    }
                }
            }
        }
        assert!(core_pixel_count > 0, "expected a solid spotlight core");
        assert!(
            glow_pixel_count > 0,
            "expected a spotlight glow outside the core"
        );
    }

    #[test]
    fn matches_shared_cursor_fixture_metadata_and_aspect_fit() {
        let fixture = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../tooling/fixtures/editor-fixtures/cursor-telemetry.json"
        ));
        let telemetry = serde_json::from_str::<CursorTelemetryFile>(fixture)
            .expect("shared cursor fixture should parse")
            .normalize();
        assert_eq!(telemetry.schema_version, 2);
        assert_eq!(telemetry.asset_id, "asset-cursor-events");
        let renderer = CursorRenderer::new(
            CursorSettings::default(),
            telemetry,
            &segments(),
            &test_canvas(1_920, 1_080, 0),
        )
        .expect("valid cursor renderer");
        let engine = renderer.engine.lock().expect("cursor engine");
        let frame = engine.evaluate(0.0, &renderer.settings);
        assert!(frame.visible);
        let point = engine.fit(frame.source_x, frame.source_y, 1_920.0, 1_080.0, 0.0);
        assert!((point.x - 352.5).abs() < 0.01);
        assert!((point.y - 135.0).abs() < 0.01);
    }

    #[test]
    fn does_not_render_hidden_cursor_events() {
        let mut data = make_v2_telemetry();
        data.events[1].visible = false;
        let mut renderer = CursorRenderer::new(
            CursorSettings::default(),
            data,
            &segments(),
            &test_canvas(100, 100, 0),
        )
        .expect("valid cursor renderer");
        let mut frame = vec![0; 100 * 100 * 4];
        renderer.render_frame_at(100.0, &mut frame);
        assert!(frame.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0));
    }

    fn app_drawn_hidden_telemetry(with_click: bool) -> CursorTelemetryFile {
        let mut data = make_v2_telemetry();
        data.events = vec![
            cursor_engine::CursorEvent {
                t_ms: 0,
                x: 40.0,
                y: 50.0,
                visible: false,
                shape_id: Some("unknown".into()),
                ..Default::default()
            },
            cursor_engine::CursorEvent {
                t_ms: 16,
                x: 42.0,
                y: 50.0,
                visible: false,
                shape_id: Some("unknown".into()),
                ..Default::default()
            },
            cursor_engine::CursorEvent {
                t_ms: 32,
                x: 44.0,
                y: 50.0,
                visible: false,
                shape_id: Some("unknown".into()),
                clicked: with_click,
                button: with_click.then(|| "left".into()),
                button_event: Some(if with_click { "left-down" } else { "none" }.into()),
                buttons: cursor_engine::CursorButtonState {
                    left: with_click,
                    ..Default::default()
                },
                ..Default::default()
            },
        ];
        data.event_count = data.events.len() as u64;
        data.normalize()
    }

    fn count_pixels(frame: &[u8], mut matches: impl FnMut(&[u8]) -> bool) -> usize {
        frame
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| matches(pixel.as_slice()))
            .count()
    }

    #[test]
    fn app_drawn_hidden_pointer_draws_clicks_but_no_glyph_by_default() {
        let settings = CursorSettings {
            click_feedback: "ripple".into(),
            click_color: "#00ff00".into(),
            fill_color: "#ff0000".into(),
            shadow_enabled: false,
            smooth_movement: false,
            ..Default::default()
        };
        let mut renderer = CursorRenderer::new(
            settings,
            app_drawn_hidden_telemetry(true),
            &segments(),
            &test_canvas(100, 100, 0),
        )
        .expect("valid cursor renderer");
        let mut frame = vec![0; 100 * 100 * 4];
        renderer.render_frame_at(100.0, &mut frame);

        let ring_pixels = count_pixels(&frame, |pixel| {
            pixel[3] > 0 && pixel[1] > 60 && pixel[0] < 120
        });
        let glyph_fill_pixels = count_pixels(&frame, |pixel| {
            pixel[3] > 0 && pixel[0] > 120 && pixel[1] < 100
        });
        assert!(ring_pixels > 0, "click ring should still render");
        assert_eq!(
            glyph_fill_pixels, 0,
            "the crosshair glyph must stay hidden by default"
        );
        assert!(renderer.frame_bounds(100.0).is_some());
    }

    #[test]
    fn app_drawn_hidden_pointer_draws_crosshair_glyph_when_enabled() {
        let settings = CursorSettings {
            click_feedback: "none".into(),
            fill_color: "#ff0000".into(),
            shadow_enabled: false,
            smooth_movement: false,
            show_over_app_pointer: true,
            ..Default::default()
        };
        let mut renderer = CursorRenderer::new(
            settings,
            app_drawn_hidden_telemetry(true),
            &segments(),
            &test_canvas(100, 100, 0),
        )
        .expect("valid cursor renderer");
        let mut frame = vec![0; 100 * 100 * 4];
        renderer.render_frame_at(100.0, &mut frame);

        let glyph_fill_pixels = count_pixels(&frame, |pixel| {
            pixel[3] > 0 && pixel[0] > 120 && pixel[1] < 100
        });
        assert!(
            glyph_fill_pixels > 0,
            "crosshair fill should render when show_over_app_pointer is on"
        );
    }

    #[test]
    fn app_drawn_hidden_pointer_has_no_frame_bounds_without_clicks_or_glyph() {
        let settings = CursorSettings {
            click_feedback: "ripple".into(),
            smooth_movement: false,
            ..Default::default()
        };
        let renderer = CursorRenderer::new(
            settings,
            app_drawn_hidden_telemetry(false),
            &segments(),
            &test_canvas(100, 100, 0),
        )
        .expect("valid cursor renderer");

        assert_eq!(renderer.frame_bounds(100.0), None);
    }

    #[test]
    fn app_drawn_hidden_pointer_frame_bounds_contain_click_pixels() {
        let settings = CursorSettings {
            click_feedback: "ripple".into(),
            click_size: 40.0,
            smooth_movement: false,
            ..Default::default()
        };
        let mut renderer = CursorRenderer::new(
            settings,
            app_drawn_hidden_telemetry(true),
            &segments(),
            &test_canvas(100, 100, 0),
        )
        .expect("valid cursor renderer");
        let mut frame = vec![0; 100 * 100 * 4];
        renderer.render_frame_at(100.0, &mut frame);
        let (bx0, by0, bx1, by1) = renderer.frame_bounds(100.0).expect("active click bounds");

        let mut drawn: Option<(u32, u32, u32, u32)> = None;
        for y in 0..100u32 {
            for x in 0..100u32 {
                let index = ((y * 100 + x) * 4) as usize;
                if frame[index + 3] == 0 {
                    continue;
                }
                drawn = Some(match drawn {
                    Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                    None => (x, y, x, y),
                });
            }
        }
        let (x0, y0, x1, y1) = drawn.expect("click pixels");
        assert!(
            bx0 <= x0 as f64
                && by0 <= y0 as f64
                && bx1 >= x1 as f64 + 1.0
                && by1 >= y1 as f64 + 1.0,
            "bounds {bx0},{by0}..{bx1},{by1} miss drawn pixels {x0},{y0}..{x1},{y1}"
        );
    }

    #[test]
    fn apply_zoom_clamps_target_to_padded_content_area() {
        let zoom = RenderPlanZoomSegment {
            style: None,
            loupe: None,
            id: "zoom".into(),
            start_ms: 0,
            end_ms: 1_000,
            target: RenderCropFloat {
                x: 0.0,
                y: 0.0,
                width: 200.0,
                height: 200.0,
            },
            scale: 2.0,
            easing: "linear".into(),
            transition_in_ms: 300,
            transition_out_ms: 300,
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
        };
        let renderer = CursorRenderer::new_with_zoom(
            CursorSettings::default(),
            make_v2_telemetry(),
            &segments(),
            &[zoom],
            &test_canvas(200, 200, 20),
            None,
            None,
        )
        .expect("valid cursor renderer");

        // In the 3-phase lifecycle, 500ms is in the sustained hold phase.
        // Canvas 200x200 (padding 20) -> fitted screen rect (20,20,160,160);
        // source 100x100 is pre-scaled to 160x160 before zoompan (matching
        // exports/mod.rs & gpu/decode.rs). Target (0,0,200,200) at scale 2 ->
        // crop (50,50,100,100), zoom = 2 -> integer crop on 160x160: w = 80,
        // dx = 40 (even). Source (60,60) -> px = 96 -> ((96-40)+0.5)*160/80
        // - 0.5 = 112.5 -> canvas 20 + 112.5 = 132.5.
        let (x, y) = renderer.map_source_at(500.0, 60.0, 60.0);
        assert!((x - 132.5).abs() < 0.1, "expected 132.5, got {x}");
        assert!((y - 132.5).abs() < 0.1, "expected 132.5, got {y}");

        // After the segment ends the cursor uses the aspect-fit path:
        // 20 + 60 * 1.6 = 116.0.
        let (no_zoom_x, no_zoom_y) = renderer.map_source_at(1_001.0, 60.0, 60.0);
        assert!((no_zoom_x - 116.0).abs() < 0.01);
        assert!((no_zoom_y - 116.0).abs() < 0.01);
    }

    #[test]
    fn apply_zoom_interpolates_keyframes_accurately() {
        let zoom = RenderPlanZoomSegment {
            style: None,
            loupe: None,
            id: "zoom-follow".into(),
            start_ms: 0,
            end_ms: 1_000,
            target: RenderCropFloat {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            scale: 2.0,
            easing: "linear".into(),
            transition_in_ms: 0,
            transition_out_ms: 0,
            enabled: true,
            mode: "follow-cursor".into(),
            source: "manual".into(),
            preset: "manual-only".into(),
            follow_deadzone_percent: None,
            follow_smoothing_alpha: None,
            label: None,
            from_target: None,
            from_scale: None,
            keyframes: Some(vec![
                crate::exports::RenderPlanZoomKeyframe {
                    time_ms: 0,
                    target: RenderCropFloat {
                        x: 0.0,
                        y: 0.0,
                        width: 100.0,
                        height: 100.0,
                    },
                },
                crate::exports::RenderPlanZoomKeyframe {
                    time_ms: 1_000,
                    target: RenderCropFloat {
                        x: 100.0,
                        y: 100.0,
                        width: 100.0,
                        height: 100.0,
                    },
                },
            ]),
            motion_plan: None,
        };
        let renderer = CursorRenderer::new_with_zoom(
            CursorSettings::default(),
            make_v2_telemetry(),
            &segments(),
            &[zoom],
            &test_canvas(200, 200, 0),
            None,
            None,
        )
        .expect("valid cursor renderer");

        let transform_mid = renderer.resolve_zoom_transform_at(500.0);
        assert!((transform_mid.crop_x - 50.0).abs() < 0.1);
        assert!((transform_mid.crop_y - 50.0).abs() < 0.1);
        assert!((transform_mid.scale - 2.0).abs() < 0.1);
    }

    #[test]
    fn apply_zoom_interpolates_compact_motion_plan_accurately() {
        let zoom = RenderPlanZoomSegment {
            style: None,
            loupe: None,
            id: "zoom-motion".into(),
            start_ms: 0,
            end_ms: 1_000,
            target: RenderCropFloat {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            scale: 2.0,
            easing: "linear".into(),
            transition_in_ms: 0,
            transition_out_ms: 0,
            enabled: true,
            mode: "follow-cursor".into(),
            source: "manual".into(),
            preset: "manual-only".into(),
            follow_deadzone_percent: None,
            follow_smoothing_alpha: None,
            label: None,
            from_target: None,
            from_scale: None,
            keyframes: None,
            motion_plan: Some(crate::exports::RenderPlanZoomMotionPlan {
                version: 1,
                kind: "cubic-bezier".into(),
                segments: vec![crate::exports::RenderPlanZoomMotionSegment {
                    start_ms: 0,
                    end_ms: 1_000,
                    start: crate::exports::RenderPlanZoomMotionPoint { x: 50.0, y: 50.0 },
                    control1: crate::exports::RenderPlanZoomMotionPoint { x: 50.0, y: 50.0 },
                    control2: crate::exports::RenderPlanZoomMotionPoint { x: 150.0, y: 150.0 },
                    end: crate::exports::RenderPlanZoomMotionPoint { x: 150.0, y: 150.0 },
                }],
            }),
        };
        let renderer = CursorRenderer::new_with_zoom(
            CursorSettings::default(),
            make_v2_telemetry(),
            &segments(),
            &[zoom],
            &test_canvas(200, 200, 0),
            None,
            None,
        )
        .expect("valid cursor renderer");

        let transform_mid = renderer.resolve_zoom_transform_at(500.0);
        assert!((transform_mid.crop_x - 50.0).abs() < 0.1);
        assert!((transform_mid.crop_y - 50.0).abs() < 0.1);
        assert!((transform_mid.scale - 2.0).abs() < 0.1);
    }

    #[test]
    fn apply_zoom_pans_seamlessly_from_previous_segment() {
        let zoom1 = RenderPlanZoomSegment {
            style: None,
            loupe: None,
            id: "zoom-1".into(),
            start_ms: 0,
            end_ms: 1_000,
            target: RenderCropFloat {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            scale: 2.0,
            easing: "linear".into(),
            transition_in_ms: 200,
            transition_out_ms: 200,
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
        };
        let zoom2 = RenderPlanZoomSegment {
            style: None,
            loupe: None,
            id: "zoom-2".into(),
            start_ms: 1_000,
            end_ms: 2_000,
            target: RenderCropFloat {
                x: 100.0,
                y: 100.0,
                width: 100.0,
                height: 100.0,
            },
            scale: 2.0,
            easing: "linear".into(),
            transition_in_ms: 400,
            transition_out_ms: 200,
            enabled: true,
            mode: "manual".into(),
            source: "manual".into(),
            preset: "manual-only".into(),
            follow_deadzone_percent: None,
            follow_smoothing_alpha: None,
            label: None,
            from_target: Some(RenderCropFloat {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            }),
            from_scale: Some(2.0),
            keyframes: None,
            motion_plan: None,
        };
        let renderer = CursorRenderer::new_with_zoom(
            CursorSettings::default(),
            make_v2_telemetry(),
            &segments(),
            &[zoom1, zoom2],
            &test_canvas(200, 200, 0),
            None,
            None,
        )
        .expect("valid cursor renderer");

        // At 1200ms (halfway through 400ms transition), crop should be at (50, 50) with scale 2.0 (never dropping to 1.0)
        let transform = renderer.resolve_zoom_transform_at(1200.0);
        assert!((transform.crop_x - 50.0).abs() < 0.1);
        assert!((transform.crop_y - 50.0).abs() < 0.1);
        assert!((transform.scale - 2.0).abs() < 0.1);
    }

    #[test]
    fn matches_typescript_preview_golden_frames_at_fractional_timestamps() {
        let fixture = fractional_parity_fixture();
        let settings = fixture.canvas.cursor_settings.clone();
        let screen_rect = (
            fixture.screen_rect.x,
            fixture.screen_rect.y,
            fixture.screen_rect.width,
            fixture.screen_rect.height,
        );
        let source_w = fixture.telemetry.source_width;
        let source_h = fixture.telemetry.source_height;
        let mut renderer = CursorRenderer::new_with_zoom(
            settings.clone(),
            fixture.telemetry,
            &fixture.segments,
            &fixture.zoom_segments,
            &fixture.canvas,
            Some(screen_rect),
            None,
        )
        .expect("valid fractional preview/Rust parity renderer");

        for golden in fixture.frames {
            assert!(
                golden.time_ms.fract().abs() > f64::EPSILON,
                "golden frame timestamp must remain fractional: {}",
                golden.time_ms
            );
            let source_time = source_time_for_output(&fixture.segments, golden.time_ms)
                .expect("golden frame must map to a source timestamp");
            let cursor_frame = renderer
                .engine
                .lock()
                .expect("cursor engine")
                .evaluate(source_time, &settings);
            let expected = &golden.expected;

            assert!((cursor_frame.source_time_ms - expected.source_time_ms).abs() < 0.000_001);
            assert_within_half_pixel(
                "cursor source x",
                cursor_frame.source_x,
                expected.source_point.x,
            );
            assert_within_half_pixel(
                "cursor source y",
                cursor_frame.source_y,
                expected.source_point.y,
            );

            let transform = renderer.resolve_zoom_transform_at(golden.time_ms);
            assert!((transform.progress - expected.zoom.progress).abs() < 0.000_001);
            assert!((transform.scale - expected.zoom.scale).abs() < 0.000_001);
            assert_within_half_pixel("zoom crop x", transform.crop_x, expected.zoom.crop.x);
            assert_within_half_pixel("zoom crop y", transform.crop_y, expected.zoom.crop.y);
            assert_within_half_pixel(
                "zoom crop width",
                transform.crop_w,
                expected.zoom.crop.width,
            );
            assert_within_half_pixel(
                "zoom crop height",
                transform.crop_h,
                expected.zoom.crop.height,
            );

            // The export cursor is registered to zoompan's integer crop, so
            // it can differ from the float-crop preview mapping by the crop
            // quantization: the origin shifts down by <2 input px (truncate +
            // chroma snap) and the size truncates by <1 input px. Bound the
            // error at ~3 input px expressed in output px.
            let (_, _, int_w, int_h) = camera::zoompan_integer_crop(
                (
                    transform.crop_x,
                    transform.crop_y,
                    transform.crop_w,
                    transform.crop_h,
                ),
                source_w,
                source_h,
                fixture.canvas.width as f64,
                fixture.canvas.height as f64,
                1,
                1,
            );
            let quantize_bound_x = 3.0 * fixture.screen_rect.width / int_w.max(1) as f64 + 0.5;
            let quantize_bound_y = 3.0 * fixture.screen_rect.height / int_h.max(1) as f64 + 0.5;
            let cursor_point = renderer.map_source_at(
                golden.time_ms,
                cursor_frame.source_x,
                cursor_frame.source_y,
            );
            assert!(
                (cursor_point.0 - expected.cursor_point.x).abs() <= quantize_bound_x,
                "cursor x {} vs golden {} exceeds zoompan quantization bound {quantize_bound_x}",
                cursor_point.0,
                expected.cursor_point.x,
            );
            assert!(
                (cursor_point.1 - expected.cursor_point.y).abs() <= quantize_bound_y,
                "cursor y {} vs golden {} exceeds zoompan quantization bound {quantize_bound_y}",
                cursor_point.1,
                expected.cursor_point.y,
            );

            let mut frame =
                vec![0; fixture.canvas.width as usize * fixture.canvas.height as usize * 4];
            renderer.render_frame_at(golden.time_ms, &mut frame);
            assert!(
                frame.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 0),
                "fractional golden frame at {}ms should contain cursor pixels",
                golden.time_ms
            );
        }
    }

    #[test]
    fn side_by_side_places_cursor_strictly_inside_left_screen_bounds() {
        // Canvas: 1920x1080 with 40px padding.
        // Side-by-side screen is placed on the left: target_w = (1920 - 80)*0.76 = 1398, x = 40.
        // Screen bounds: x: 40, y: 40 + (1000 - 786)/2 = 147, w: 1398, h: 786.
        let screen_rect = (40.0, 147.0, 1398.0, 786.0);
        let mut telemetry = make_v2_telemetry();
        // Telemetry point at bottom-right corner of recorded source:
        telemetry.events = vec![cursor_engine::CursorEvent {
            t_ms: 0,
            x: 100.0,
            y: 100.0,
            visible: true,
            shape_id: Some("arrow".into()),
            ..Default::default()
        }];

        let mut renderer = CursorRenderer::new_with_zoom(
            CursorSettings::default(),
            telemetry,
            &segments(),
            &[],
            &test_canvas(1920, 1080, 40),
            Some(screen_rect),
            None,
        )
        .expect("valid side-by-side renderer");

        let (px, py) = renderer.fit_source_point(100.0, 100.0);
        // Source is 100x100 (1:1). Target screen is 1398x786 (16:9).
        // Fit scale = 786 / 100 = 7.86, fit_width = 786. Offset_x = (1398 - 786) / 2 = 306.0.
        // Mapped x = 40 + 306 + 100 * 7.86 = 1132.0.
        // Mapped y = 147 + 0 + 100 * 7.86 = 933.0.
        assert!(
            (px - 1132.0).abs() < 1.0,
            "expected px near 1132.0, got {px}"
        );
        assert!((py - 933.0).abs() < 1.0, "expected py near 933.0, got {py}");

        // Now test 16:9 source (1920x1080)
        let mut telemetry_16_9 = make_v2_telemetry();
        telemetry_16_9.source_width = 1920.0;
        telemetry_16_9.source_height = 1080.0;
        let renderer_16_9 = CursorRenderer::new_with_zoom(
            CursorSettings::default(),
            telemetry_16_9,
            &segments(),
            &[],
            &test_canvas(1920, 1080, 40),
            Some(screen_rect),
            None,
        )
        .expect("valid 16:9 side-by-side renderer");
        let (px_16_9, py_16_9) = renderer_16_9.fit_source_point(1920.0, 1080.0);
        // For 16:9 source matching 16:9 screen rect, (1920, 1080) maps exactly to (40 + 1398 = 1438, 147 + 786 = 933)
        assert!(
            (px_16_9 - 1438.0).abs() < 1.0,
            "expected px_16_9 near 1438.0, got {px_16_9}"
        );
        assert!(
            (py_16_9 - 933.0).abs() < 1.0,
            "expected py_16_9 near 933.0, got {py_16_9}"
        );

        // Render frame: no pixels should bleed beyond the screen rect,
        // and absolutely no pixels should be in the right camera half (x > 1470).
        let mut frame = vec![0; 1920 * 1080 * 4];
        renderer.render_frame_at(0.0, &mut frame);

        let mut right_side_pixels = 0;
        for py in 0..1080u32 {
            for px in 1470..1920u32 {
                let idx = (py as usize * 1920 + px as usize) * 4;
                if frame[idx + 3] > 0 {
                    right_side_pixels += 1;
                }
            }
        }
        assert_eq!(
            right_side_pixels, 0,
            "cursor rendered pixels on the camera/right side of the canvas in side-by-side mode"
        );
    }

    #[test]
    fn renders_different_cursor_types_per_frame() {
        let mut telemetry = make_v2_telemetry();
        telemetry.events = vec![
            cursor_engine::CursorEvent {
                t_ms: 0,
                x: 50.0,
                y: 50.0,
                visible: true,
                shape_id: Some("arrow".into()),
                ..Default::default()
            },
            cursor_engine::CursorEvent {
                t_ms: 200,
                x: 50.0,
                y: 50.0,
                visible: true,
                shape_id: Some("ibeam".into()),
                ..Default::default()
            },
            cursor_engine::CursorEvent {
                t_ms: 400,
                x: 50.0,
                y: 50.0,
                visible: true,
                shape_id: Some("hand".into()),
                ..Default::default()
            },
        ];
        let settings = CursorSettings {
            shape_mode: "optimized".into(),
            ..Default::default()
        };

        let mut renderer =
            CursorRenderer::new(settings, telemetry, &segments(), &test_canvas(100, 100, 0))
                .expect("valid cursor renderer");

        let mut frame_arrow = vec![0; 100 * 100 * 4];
        renderer.render_frame_at(0.0, &mut frame_arrow);

        let mut frame_ibeam = vec![0; 100 * 100 * 4];
        renderer.render_frame_at(200.0, &mut frame_ibeam);

        let mut frame_hand = vec![0; 100 * 100 * 4];
        renderer.render_frame_at(400.0, &mut frame_hand);

        // All 3 frames should have non-empty cursor content
        assert!(frame_arrow.iter().any(|&b| b > 0));
        assert!(frame_ibeam.iter().any(|&b| b > 0));
        assert!(frame_hand.iter().any(|&b| b > 0));

        // And the rendered pixel buffers must differ between cursor shapes
        assert_ne!(
            frame_arrow, frame_ibeam,
            "arrow and ibeam should render different pixels"
        );
        assert_ne!(
            frame_ibeam, frame_hand,
            "ibeam and hand should render different pixels"
        );

        // The tree cache should hold all 3 resolved assets
        for asset_id in ["shape-arrow", "shape-ibeam", "shape-hand"] {
            assert!(
                renderer.tree_cache.keys().any(|(id, _)| id == asset_id),
                "expected a parsed tree for {asset_id}"
            );
        }
    }

    #[test]
    fn spring_easing_is_normalized_with_bounded_overshoot() {
        assert!((camera::ease_progress(0.0, "spring")).abs() < 1e-9);
        assert!((camera::ease_progress(1.0, "spring") - 1.0).abs() < 1e-9);

        let mut max = 0.0f64;
        for i in 0..=500 {
            max = max.max(camera::ease_progress(i as f64 / 500.0, "spring"));
        }
        assert!(max > 1.0, "a real spring must overshoot the endpoint");
        assert!(max <= 1.03, "spring overshoot {max} exceeds 3%");
    }

    #[test]
    fn snappy_zoom_out_decelerates_into_the_end() {
        let zoom_segments = vec![RenderPlanZoomSegment {
            style: None,
            loupe: None,
            id: "snappy-out".into(),
            start_ms: 0,
            end_ms: 1_000,
            target: RenderCropFloat {
                x: 480.0,
                y: 270.0,
                width: 960.0,
                height: 540.0,
            },
            scale: 2.0,
            easing: "snappy".into(),
            transition_in_ms: 200,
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
        }];
        let renderer = CursorRenderer::new_with_zoom(
            CursorSettings::default(),
            make_v2_telemetry(),
            &segments(),
            &zoom_segments,
            &test_canvas(1_920, 1_080, 0),
            None,
            None,
        )
        .expect("valid snappy-out renderer");

        // Out-phase spans elapsed 700..1000ms: snappy must start steep and end
        // nearly flat, like a real ease-out camera move.
        let progress_at = |t: f64| renderer.resolve_zoom_transform_at(t).progress;
        let drop_near_start = progress_at(700.0) - progress_at(710.0);
        let drop_near_end = progress_at(990.0) - progress_at(1_000.0);
        assert!(
            drop_near_start > 0.05,
            "out phase must start steep: {drop_near_start}"
        );
        assert!(
            drop_near_end < drop_near_start * 0.01,
            "out phase must end nearly flat: {drop_near_end} vs start {drop_near_start}"
        );
        assert_eq!(progress_at(1_000.0), 0.0);
    }

    #[test]
    fn ripple_ring_has_antialiased_edge_pixels() {
        let settings = CursorSettings {
            click_feedback: "ripple".into(),
            click_color: "#ff0000".into(),
            ..Default::default()
        };
        let renderer = CursorRenderer::new(
            settings,
            make_v2_telemetry(),
            &segments(),
            &test_canvas(200, 200, 0),
        )
        .expect("valid cursor renderer");
        let click = cursor_engine::CursorClickEffect {
            button: cursor_engine::CursorButton::Left,
            start_ms: 0,
            source_x: 50.0,
            source_y: 50.0,
            progress: 0.5,
            intensity: 0.5,
            expand: 1.0 - 0.5_f64.powi(3),
            fade: 0.25,
        };
        let clip = renderer.video_screen;
        let mut frame = vec![0u8; 200 * 200 * 4];
        {
            let mut target = DrawTarget::full_canvas(&mut frame, 200, 200);
            renderer.render_click_feedback(&mut target, 100.0, 100.0, &click, 1.0, &clip);
        }

        // Coverage at pixel centers yields fractional alpha at the ring edges.
        let fractional = frame
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 10 && p[3] < 240)
            .count();
        assert!(
            fractional > 0,
            "ripple ring should have antialiased (fractional alpha) edge pixels"
        );
    }

    #[test]
    fn spotlight_dim_is_black_even_with_colored_shadow() {
        let settings = CursorSettings {
            spotlight_mode: true,
            spotlight_dim_opacity: 0.6,
            // A non-black shadow color must not leak into the dim layer.
            shadow_color: "#ff00ff".into(),
            ..Default::default()
        };
        let renderer = CursorRenderer::new(
            settings,
            make_v2_telemetry(),
            &segments(),
            &test_canvas(200, 200, 0),
        )
        .expect("valid cursor renderer");
        let clip = renderer.video_screen;
        let mut frame = vec![0u8; 200 * 200 * 4];
        {
            let mut target = DrawTarget::full_canvas(&mut frame, 200, 200);
            renderer.render_spotlight(&mut target, 150.0, 100.0, 1.0, &clip);
        }

        // A pixel far from the hole is fully dimmed with pure black.
        let index = (10 * 200 + 10) * 4;
        assert_eq!(
            &frame[index..index + 3],
            &[0, 0, 0],
            "spotlight dim must be black, not shadow_color"
        );
        assert!(frame[index + 3] > 100, "dim pixel should be mostly opaque");
        // Feather band pixels carry partial alpha.
        let feathered = frame
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 10 && p[3] < 100)
            .count();
        assert!(
            feathered > 0,
            "spotlight hole edge should have a feathered gradient"
        );
    }

    #[test]
    fn renderers_share_one_engine_per_telemetry() {
        let engine = Arc::new(std::sync::Mutex::new(
            cursor_engine::CursorEngine::new(
                make_v2_telemetry(),
                cursor_engine::CursorEngineOptions::default(),
            )
            .expect("engine"),
        ));
        let canvas = test_canvas(200, 200, 0);
        let first = CursorRenderer::new_with_engine(
            CursorSettings::default(),
            engine.clone(),
            &segments(),
            &[],
            &canvas,
            None,
            None,
        )
        .expect("first renderer");
        let second = CursorRenderer::new_with_engine(
            CursorSettings::default(),
            engine.clone(),
            &segments(),
            &[],
            &canvas,
            None,
            None,
        )
        .expect("second renderer");
        assert_eq!(Arc::strong_count(&engine), 3);
        assert!(Arc::ptr_eq(&first.engine, &second.engine));
    }

    #[test]
    fn quarter_pixel_phases_keep_subpixel_cursor_positions() {
        let mut renderer = CursorRenderer::new(
            CursorSettings::default(),
            make_v2_telemetry(),
            &segments(),
            &test_canvas(200, 200, 0),
        )
        .expect("valid cursor renderer");
        let clip = renderer.video_screen;
        let scale = renderer.cursor_scale_factor * renderer.base_fit_scale;

        let mut frame_a = vec![0; 200 * 200 * 4];
        {
            let mut target = DrawTarget::full_canvas(&mut frame_a, 200, 200);
            renderer.draw_cursor(&mut target, 50.0, 50.0, 1.0, "", scale, &clip);
        }
        let mut frame_b = vec![0; 200 * 200 * 4];
        {
            let mut target = DrawTarget::full_canvas(&mut frame_b, 200, 200);
            renderer.draw_cursor(&mut target, 50.25, 50.0, 1.0, "", scale, &clip);
        }
        assert_ne!(
            frame_a, frame_b,
            "0.25px offset must change the rendered cursor"
        );

        // Repeating a position hits the raster cache without growth.
        let cached = renderer.raster_cache.len();
        let mut frame_c = vec![0; 200 * 200 * 4];
        {
            let mut target = DrawTarget::full_canvas(&mut frame_c, 200, 200);
            renderer.draw_cursor(&mut target, 50.0, 50.0, 1.0, "", scale, &clip);
        }
        assert_eq!(renderer.raster_cache.len(), cached);
        assert_eq!(frame_a, frame_c, "same phase must reuse the same raster");

        // The LRU is bounded at RASTER_CACHE_CAPACITY: fill it with cheap
        // synthetic entries, then a real rasterization must evict the oldest.
        let asset = cursor_engine::assets::resolve_cursor_asset_or_default("arrow");
        renderer.raster_cache.clear();
        for index in 0..RASTER_CACHE_CAPACITY {
            renderer.raster_cache.push(RasterCacheEntry {
                asset_id: format!("filler-{index}"),
                scale_bin: 1,
                phase_x: 0,
                phase_y: 0,
                cursor: Arc::new(RasterizedCursor {
                    width: 1,
                    height: 1,
                    data: vec![0; 4],
                }),
            });
        }
        renderer
            .raster_index(asset, 999, 0, 0)
            .expect("rasterize over-capacity entry");
        assert_eq!(renderer.raster_cache.len(), RASTER_CACHE_CAPACITY);
        assert_eq!(renderer.raster_cache[0].asset_id, "filler-1");
    }

    /// FFmpeg-backed registration test: render a known bright square through
    /// the real zoompan filter string built by `camera::build_zoompan_expressions`
    /// and measure where it lands; the cursor mapping must place a source
    /// point at the same output position (within 0.75 px).
    #[test]
    fn zoompan_integer_crop_registration_matches_ffmpeg() {
        let ffmpeg = match crate::media::resolve_executable("ffmpeg") {
            Ok(path) => path,
            Err(_) => return, // sidecar unavailable; skip
        };

        // Source: 256x144 black video with an 8x8 white square whose pixel
        // center is at (124, 64) in input space.
        let src_w = 256.0f64;
        let src_h = 144.0f64;
        let out_w = 128u32;
        let out_h = 72u32;
        let square_center = (124.0f64, 64.0f64);

        // Slow pan: zoom from the full 128x72 canvas to a 2x crop centered on
        // the square's unzoomed display position (124*0.5, 64*0.5) = (62,32)
        // over the first 1.2s, then hold.
        let zoom = RenderPlanZoomSegment {
            style: None,
            loupe: None,
            id: "zoom-reg".into(),
            start_ms: 0,
            end_ms: 2_000,
            target: RenderCropFloat {
                x: 30.0,
                y: 14.0,
                width: 64.0,
                height: 36.0,
            },
            scale: 2.0,
            easing: "linear".into(),
            transition_in_ms: 1_200,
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
        };
        let plan = crate::exports::RenderPlan {
            screen_framing: None,
            zoom_segments: vec![zoom.clone()],
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
            ..tests_plan()
        };
        // canvas = output frame dims; zoompan input = the 256x144 source.
        let canvas = RenderCanvas {
            width: out_w,
            height: out_h,
            fps: 30,
            ..Default::default()
        };
        let (z_expr, x_expr, y_expr) =
            camera::build_zoompan_expressions(&plan, &canvas, src_w, src_h);
        let filter = format!(
            "drawbox=x=120:y=60:w=8:h=8:c=white:t=fill,format=yuv420p,zoompan=z='{z_expr}':x='{x_expr}':y='{y_expr}':d=1:s={out_w}x{out_h}:fps=30"
        );

        let temp_dir =
            std::env::temp_dir().join(format!("rf-test-zoomreg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let raw_path = temp_dir.join("frames.gray");
        let status = crate::process::create_command(&*ffmpeg.to_string_lossy())
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=256x144:r=30:d=2",
                "-vf",
                &filter,
                "-f",
                "rawvideo",
                "-pix_fmt",
                "gray",
            ])
            .arg(&raw_path)
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "zoompan render failed: {}",
            String::from_utf8_lossy(&status.stderr)
                .chars()
                .rev()
                .take(2_000)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        );
        let frames = std::fs::read(&raw_path).unwrap();
        let frame_len = out_w as usize * out_h as usize;
        assert_eq!(frames.len() % frame_len, 0, "rawvideo frame alignment");
        let frame_count = frames.len() / frame_len;

        let mut telemetry = make_v2_telemetry();
        telemetry.source_width = src_w;
        telemetry.source_height = src_h;
        telemetry.capture_bounds = Some(cursor_engine::CursorCaptureBounds {
            x: 0.0,
            y: 0.0,
            width: src_w,
            height: src_h,
        });
        let mut renderer = CursorRenderer::new_with_zoom(
            CursorSettings::default(),
            telemetry,
            &segments(),
            &[zoom],
            &RenderCanvas {
                width: out_w,
                height: out_h,
                fps: 30,
                ..Default::default()
            },
            Some((0.0, 0.0, out_w as f64, out_h as f64)),
            None,
        )
        .expect("registration renderer");
        // This synthetic filter feeds raw `src_w x src_h` straight into zoompan
        // (matching a 2x GPU detail plane rather than a pre-scaled 1x stream).
        renderer.set_zoom_input_size(src_w, src_h);

        let mut max_error = 0.0f64;
        for frame_index in [3usize, 12, 24, 36, 48] {
            if frame_index >= frame_count {
                continue;
            }
            let t_ms = frame_index as f64 * 1_000.0 / 30.0;
            // Luminance-weighted centroid = where the square actually landed.
            // Subtracting a base level keeps bicubic edge pixels proportional
            // instead of clipping them asymmetrically.
            let frame = &frames[frame_index * frame_len..(frame_index + 1) * frame_len];
            let (mut sum_x, mut sum_y, mut weight) = (0.0f64, 0.0f64, 0.0f64);
            for (i, value) in frame.iter().enumerate() {
                let w = f64::from(value.saturating_sub(48));
                if w > 0.0 {
                    sum_x += (i % out_w as usize) as f64 * w;
                    sum_y += (i / out_w as usize) as f64 * w;
                    weight += w;
                }
            }
            assert!(weight > 0.0, "no bright pixels in frame {frame_index}");
            let (measured_x, measured_y) = (sum_x / weight, sum_y / weight);

            let (expected_x, expected_y) =
                renderer.map_source_at(t_ms, square_center.0, square_center.1);
            let error =
                ((expected_x - measured_x).powi(2) + (expected_y - measured_y).powi(2)).sqrt();
            max_error = max_error.max(error);
            assert!(
                error <= 0.75,
                "frame {frame_index} (t={t_ms}ms): measured ({measured_x},{measured_y}) vs cursor-mapped ({expected_x},{expected_y}), error {error}px"
            );
        }
        // Surface the measured worst-case for the report.
        eprintln!("zoompan registration max error: {max_error:.4}px");
    }

    fn tests_plan() -> crate::exports::RenderPlan {
        crate::exports::RenderPlan {
            screen_framing: None,
            project_id: "cursor-reg-test".into(),
            camera_layouts: Vec::new(),
            layer_order: Vec::new(),
            duration_ms: 2_000,
            segments: segments(),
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
            canvas: Some(RenderCanvas {
                width: 128,
                height: 72,
                fps: 30,
                ..Default::default()
            }),
            audio: None,
            audio_tracks: None,
            annotations: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            keystrokes: Vec::new(),
            keystroke_platform: "unknown".into(),
        }
    }

    #[test]
    fn cursor_motion_blur_preserves_core_opacity_and_expands_bounds() {
        // Fast horizontal sweep across 200px in 200ms (1000 px/s) at 30 fps
        // with a 360° cursor shutter (~33px sweep per frame).
        let events: Vec<cursor_engine::CursorEvent> = (0..=20)
            .map(|i| {
                let x = 100.0 + i as f64 * 20.0;
                cursor_engine::CursorEvent {
                    t_ms: i * 20,
                    source_x: Some(x),
                    source_y: Some(200.0),
                    x,
                    y: 200.0,
                    visible: true,
                    button_event: Some("none".into()),
                    ..Default::default()
                }
            })
            .collect();
        let telemetry = CursorTelemetryFile {
            schema_version: 2,
            asset_id: "src".into(),
            recording_id: "blur-test".into(),
            source_width: 640.0,
            source_height: 480.0,
            sample_rate_hz: 50.0,
            capture_bounds: Some(cursor_engine::CursorCaptureBounds {
                x: 0.0,
                y: 0.0,
                width: 640.0,
                height: 480.0,
            }),
            coordinate_transform: cursor_engine::CursorCoordinateTransform::default(),
            topology: None,
            shapes: Vec::new(),
            click_window_ms: 350,
            health: cursor_engine::CursorTelemetryHealth::Healthy,
            event_count: events.len() as u64,
            index: Vec::new(),
            event_file: "cursor_events.bin".into(),
            timebase: cursor_engine::CursorTelemetryTimebase::default(),
            events,
        }
        .normalize();

        let seg = RenderSegment {
            asset_id: "src".into(),
            stream_index: None,
            volume: None,
            fade_in_ms: None,
            fade_out_ms: None,
            volume_keyframes: None,
            audio_filter: None,
            speed: 1.0,
            source_in_ms: 0,
            source_out_ms: 400,
            output_start_ms: 0,
            output_end_ms: 400,
            source_width: None,
            source_height: None,
        };
        let settings = CursorSettings {
            smooth_movement: false,
            scale: 1.5,
            shadow_opacity: 0.0,
            ..CursorSettings::default()
        };
        let canvas_blur = RenderCanvas {
            width: 640,
            height: 480,
            fps: 30,
            motion_blur: Some(RenderMotionBlur {
                enabled: true,
                cursor: 1.0,
                zoom: 0.0,
                pan: 0.0,
            }),
            ..Default::default()
        };
        let mut renderer_blur = CursorRenderer::new_with_zoom(
            settings.clone(),
            telemetry.clone(),
            std::slice::from_ref(&seg),
            &[],
            &canvas_blur,
            Some((0.0, 0.0, 640.0, 480.0)),
            None,
        )
        .unwrap();

        let canvas_sharp = RenderCanvas {
            width: 640,
            height: 480,
            fps: 30,
            motion_blur: None,
            ..Default::default()
        };
        let renderer_sharp = CursorRenderer::new_with_zoom(
            settings,
            telemetry,
            &[seg],
            &[],
            &canvas_sharp,
            Some((0.0, 0.0, 640.0, 480.0)),
            None,
        )
        .unwrap();

        // Bounds expand horizontally compared to the sharp cursor.
        let sharp_bounds = renderer_sharp.frame_bounds(200.0).unwrap();
        let blur_bounds = renderer_blur.frame_bounds(200.0).unwrap();
        assert!(
            (blur_bounds.2 - blur_bounds.0) > (sharp_bounds.2 - sharp_bounds.0) + 15.0,
            "motion blur bounds should widen across the shutter trail: {blur_bounds:?} vs {sharp_bounds:?}"
        );

        // Linear accumulation preserves full alpha (> 250) when samples overlap
        // identically (zero Porter-Duff wash-out).
        let mut frame = vec![0u8; 640 * 480 * 4];
        let clip = ClipRect {
            x: 0,
            y: 0,
            w: 640,
            h: 480,
            border_radius: 0,
        };
        let overlapping: Vec<CursorMotionSample> = (0..12)
            .map(|_| CursorMotionSample {
                x: 200.0,
                y: 200.0,
                scale: 1.5,
                weight: 1.0 / 12.0,
            })
            .collect();
        {
            let mut target = DrawTarget::full_canvas(&mut frame, 640, 480);
            renderer_blur.draw_cursor_motion_blur(&mut target, &overlapping, 1.0, "arrow", &clip);
        }
        let max_alpha = frame
            .as_chunks::<4>()
            .0
            .iter()
            .map(|px| px[3])
            .max()
            .unwrap_or(0);
        assert_eq!(
            max_alpha, 255,
            "overlapping motion-blur samples must keep 100% opaque core (no Porter-Duff wash-out)"
        );
    }

    #[test]
    fn cursor_zoom_mapping_stays_continuous_across_aspect_mismatched_source() {
        // 16:10 (1600x1000) source fitted into a 16:9 (1920x1080) canvas has
        // horizontal pillarboxes: fit = 1.08, fitted = 1728x1080, offset_x = 96.
        let zoom = RenderPlanZoomSegment {
            style: None,
            loupe: None,
            id: "zoom-mismatch".into(),
            start_ms: 0,
            end_ms: 1_000,
            target: RenderCropFloat {
                x: 480.0,
                y: 270.0,
                width: 960.0,
                height: 540.0,
            },
            scale: 2.0,
            easing: "linear".into(),
            transition_in_ms: 500,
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
        };
        let mut telemetry = make_v2_telemetry();
        telemetry.source_width = 1600.0;
        telemetry.source_height = 1000.0;
        telemetry.capture_bounds = Some(cursor_engine::CursorCaptureBounds {
            x: 0.0,
            y: 0.0,
            width: 1600.0,
            height: 1000.0,
        });
        telemetry.events = vec![
            cursor_engine::CursorEvent {
                t_ms: 0,
                source_x: Some(200.0),
                source_y: Some(500.0),
                x: 200.0,
                y: 500.0,
                visible: true,
                ..Default::default()
            },
            cursor_engine::CursorEvent {
                t_ms: 1_000,
                source_x: Some(200.0),
                source_y: Some(500.0),
                x: 200.0,
                y: 500.0,
                visible: true,
                ..Default::default()
            },
        ];
        let telemetry = telemetry.normalize();

        let renderer = CursorRenderer::new_with_zoom(
            CursorSettings {
                smooth_movement: false,
                ..CursorSettings::default()
            },
            telemetry,
            &segments(),
            &[zoom],
            &RenderCanvas {
                width: 1920,
                height: 1080,
                fps: 60,
                ..Default::default()
            },
            Some((0.0, 0.0, 1920.0, 1080.0)),
            None,
        )
        .expect("renderer");

        // At t = 0ms (scale = 1.0) vs t = 1ms (scale = 1.0014), cursor must not
        // teleport across the 96px pillarbox offset.
        let (x0, y0) = renderer.map_source_at(0.0, 200.0, 500.0);
        let (x1, y1) = renderer.map_source_at(1.0, 200.0, 500.0);
        assert!(
            (x0 - (96.0 + 200.0 * 1.08)).abs() < 0.01,
            "unzoomed pillarboxed x should be 312.0, got {x0}"
        );
        assert!(
            (x1 - x0).abs() < 2.0 && (y1 - y0).abs() < 2.0,
            "cursor teleported on zoom onset: ({x0}, {y0}) -> ({x1}, {y1})"
        );

        // During hold (t = 700ms, 2x zoom centred on canvas), unzoomed canvas
        // point still returns the unzoomed screen position (312, 540) for Glass
        // Loupe sampling while the zoomed cursor point moves outward.
        let unzoomed = renderer.cursor_unzoomed_canvas_point(700.0).unwrap();
        let zoomed = renderer.cursor_canvas_point(700.0).unwrap();
        assert!((unzoomed.0 - 312.0).abs() < 0.5, "unzoomed {unzoomed:?}");
        assert!((unzoomed.1 - 540.0).abs() < 0.5, "unzoomed {unzoomed:?}");
        assert!(
            (zoomed.0 - unzoomed.0).abs() > 100.0,
            "zoomed cursor should shift under 2x frame zoom: {zoomed:?} vs {unzoomed:?}"
        );
    }
}
