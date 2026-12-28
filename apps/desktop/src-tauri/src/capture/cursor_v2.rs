//! Cursor Telemetry V2 capture, storage, and migration.
//!
//! V2 replaces the fixed 60 Hz sample-at-time-offset model with a versioned,
//! session-clock-synchronized telemetry asset. It captures physical pixel
//! coordinates, an explicit affine source transform, display topology and DPI,
//! cursor shape identity and hotspot, and independent button edge events.
//!
//! Storage is split for compactness and recovery:
//! - `cursor_telemetry.json` — metadata, shape table, transform, topology,
//!   health, and a chunk index.
//! - `cursor_events.bin` — fixed-size binary event records for fast seeking.
//!
//! V1 JSON telemetry is read transparently and can be migrated to V2 on demand.

use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// Magic bytes at the start of a V2 binary event file.
const V2_EVENT_MAGIC: &[u8; 4] = b"RFCT";
const V2_EVENT_FILE_VERSION: u32 = 1;
const V2_SCHEMA_VERSION: u32 = 2;
const V1_SCHEMA_VERSION: u32 = 1;

/// Number of events per chunk index entry. A 60-minute 60 Hz recording has
/// ~216,000 events; an entry every 1024 events produces ~211 index entries.
const INDEX_STRIDE: usize = 1024;

/// Target sample interval for ~120 Hz capture. The actual interval is timed
/// using high-resolution multimedia timers; each event carries an authoritative
/// session-clock timestamp.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(8);

/// Periodic checkpoint interval during live recording. Long enough to avoid
/// stalling SSDs/AV scanners on every frame batch while bounding crash loss.
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(5);

/// Default click effect window in milliseconds. Kept in V2 for consumer parity.
const DEFAULT_CLICK_WINDOW_MS: u64 = 350;

#[cfg(target_os = "windows")]
struct HighResolutionTimerGuard;

#[cfg(target_os = "windows")]
impl HighResolutionTimerGuard {
    fn new() -> Self {
        use windows::Win32::Media::timeBeginPeriod;
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self
    }
}

#[cfg(target_os = "windows")]
impl Drop for HighResolutionTimerGuard {
    fn drop(&mut self) {
        use windows::Win32::Media::timeEndPeriod;
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}

// ---------------------------------------------------------------------------
// V2 data types
// ---------------------------------------------------------------------------

/// Affine transform from capture physical pixels to source output pixels.
///
/// Source coordinates are derived as:
///   source_x = a00 * raw_x + a01 * raw_y + b0
///   source_y = a10 * raw_x + a11 * raw_y + b1
///
/// For a standard screen recording this collapses to a uniform scale plus
/// translation, but the full 2x3 matrix handles rotated tablets, mixed-DPI
/// multi-monitor edges, and future source transforms without a schema change.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CursorCoordinateTransform {
    pub a00: f64,
    pub a01: f64,
    pub a10: f64,
    pub a11: f64,
    pub b0: f64,
    pub b1: f64,
}

impl Default for CursorCoordinateTransform {
    fn default() -> Self {
        Self {
            a00: 1.0,
            a01: 0.0,
            a10: 0.0,
            a11: 1.0,
            b0: 0.0,
            b1: 0.0,
        }
    }
}

impl CursorCoordinateTransform {
    /// Build a simple scale-and-offset transform from capture bounds and source size.
    pub fn from_bounds(
        capture_bounds: &CursorCaptureBounds,
        source_width: u32,
        source_height: u32,
        dpi_scale: &CursorDpiScale,
    ) -> Self {
        let scale_x = if capture_bounds.width == 0 {
            1.0
        } else {
            source_width as f64 / capture_bounds.width as f64 * dpi_scale.x
        };
        let scale_y = if capture_bounds.height == 0 {
            1.0
        } else {
            source_height as f64 / capture_bounds.height as f64 * dpi_scale.y
        };
        Self {
            a00: scale_x,
            a01: 0.0,
            a10: 0.0,
            a11: scale_y,
            b0: -(capture_bounds.x as f64) * scale_x,
            b1: -(capture_bounds.y as f64) * scale_y,
        }
    }

    /// Apply the transform to a raw physical pixel point.
    pub fn apply(&self, x: i32, y: i32) -> (f64, f64) {
        let x = x as f64;
        let y = y as f64;
        (
            self.a00 * x + self.a01 * y + self.b0,
            self.a10 * x + self.a11 * y + self.b1,
        )
    }

    /// Recover the uniform DPI scale for a simple scale-and-offset transform.
    ///
    /// Returns `None` if the transform has off-diagonal terms that cannot be
    /// expressed as a simple DPI scale. This is used for V1 compatibility.
    pub fn dpi_scale_from_bounds(
        &self,
        source_width: u32,
        source_height: u32,
        capture_bounds: &CursorCaptureBounds,
    ) -> Option<CursorDpiScale> {
        if self.a01 != 0.0 || self.a10 != 0.0 {
            return None;
        }
        let capture_width = capture_bounds.width as f64;
        let capture_height = capture_bounds.height as f64;
        if capture_width == 0.0 || capture_height == 0.0 || source_width == 0 || source_height == 0
        {
            return None;
        }
        Some(CursorDpiScale {
            x: self.a00 * capture_width / source_width as f64,
            y: self.a11 * capture_height / source_height as f64,
        })
    }
}

/// Display topology where the cursor was captured.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CursorTopology {
    pub display_id: String,
    pub display_bounds: CursorCaptureBounds,
    pub is_primary: bool,
    pub orientation: u32,
    pub scale_factor: f64,
    pub dpi_x: f64,
    pub dpi_y: f64,
}

/// A captured cursor shape plus whether the underlying bitmap is actually
/// visible. An all-transparent system cursor means the application paints its
/// own pointer (common in CAD tools), so the overlay must not draw a second one.
#[derive(Debug, Clone)]
struct CapturedCursorShape {
    info: CursorShapeInfo,
    visible: bool,
}

impl CapturedCursorShape {
    fn visible(info: CursorShapeInfo) -> Self {
        Self {
            info,
            visible: true,
        }
    }
}

/// Cursor shape metadata. The `shape_id` is a stable-ish hash derived from the
/// current system cursor icon; `hotspot` is the click point within the icon.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CursorShapeInfo {
    pub shape_id: String,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub width: u32,
    pub height: u32,
    pub kind: String,
}

/// Independent button states with per-button edge detection.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CursorButtonState {
    pub left: bool,
    pub right: bool,
    pub middle: bool,
    pub x1: bool,
    pub x2: bool,
}

impl CursorButtonState {
    /// Returns true if any button is currently pressed.
    pub fn any_down(&self) -> bool {
        self.left || self.right || self.middle || self.x1 || self.x2
    }

    /// Returns the first pressed button, or "none" if no button is pressed.
    pub fn primary_button(&self) -> &'static str {
        if self.left {
            "left"
        } else if self.right {
            "right"
        } else if self.middle {
            "middle"
        } else if self.x1 {
            "x1"
        } else if self.x2 {
            "x2"
        } else {
            "none"
        }
    }
}

/// Health of the cursor telemetry stream at capture time.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum CursorTelemetryHealth {
    #[default]
    Healthy,
    /// Cursor position could not be read; telemetry is unavailable.
    PositionUnavailable,
    /// Button state could not be read; positions are captured but clicks are not.
    ButtonsUnavailable,
    /// Shape information could not be captured; fallback to a single default pointer.
    ShapesUnavailable,
    /// DPI/scale information could not be captured; using default 1.0.
    TopologyUnavailable,
}

/// Capture bounds for the recorded region, in virtual-desktop physical pixels.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CursorCaptureBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// DPI scale applied to raw physical pixels before the source fit.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CursorDpiScale {
    pub x: f64,
    pub y: f64,
}

impl Default for CursorDpiScale {
    fn default() -> Self {
        Self { x: 1.0, y: 1.0 }
    }
}

/// Timebase for event timestamps.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CursorTelemetryTimebase {
    pub unit: String,
    pub ticks_per_second: u64,
}

impl Default for CursorTelemetryTimebase {
    fn default() -> Self {
        Self {
            unit: "ms".into(),
            ticks_per_second: 1_000,
        }
    }
}

/// A single V2 cursor telemetry event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CursorTelemetryEventV2 {
    pub t_ms: u64,
    /// Physical pixel on the virtual desktop.
    pub raw_x: i32,
    pub raw_y: i32,
    /// Pre-transformed source coordinate (matches the output frame).
    pub source_x: f64,
    pub source_y: f64,
    pub buttons: CursorButtonState,
    /// One of: none, left-down, left-up, right-down, right-up, middle-down,
    /// middle-up, x1-down, x1-up, x2-down, x2-up, left-held, etc.
    pub button_event: String,
    pub visible: bool,
    pub shape_id: String,
    /// True when this sample is the first after the system cursor shape changed.
    pub shape_changed: bool,
}

impl CursorTelemetryEventV2 {
    /// True if this event represents a click edge (any button down).
    pub fn is_click_edge(&self) -> bool {
        self.button_event.ends_with("-down")
    }

    /// True if the event is any held sample while at least one button is pressed.
    pub fn is_held(&self) -> bool {
        self.button_event.ends_with("-held")
    }
}

/// One chunk index entry for fast time-based seeking in the binary event file.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CursorEventIndexEntry {
    pub event_index: u64,
    pub t_ms: u64,
    pub file_offset: u64,
}

/// V2 telemetry metadata, written to `cursor_telemetry.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CursorTelemetryMetadata {
    pub schema_version: u32,
    pub asset_id: String,
    pub recording_id: String,
    pub source_width: u32,
    pub source_height: u32,
    pub capture_bounds: CursorCaptureBounds,
    pub coordinate_transform: CursorCoordinateTransform,
    pub topology: Option<CursorTopology>,
    pub shapes: Vec<CursorShapeInfo>,
    pub timebase: CursorTelemetryTimebase,
    pub sample_rate_hz: u32,
    pub click_window_ms: u64,
    pub health: CursorTelemetryHealth,
    pub event_count: u64,
    pub index: Vec<CursorEventIndexEntry>,
    /// Path to the binary event file, relative to the recording work directory.
    pub event_file: String,
}

impl CursorTelemetryMetadata {
    pub fn new(
        recording_id: String,
        source_width: u32,
        source_height: u32,
        capture_bounds: CursorCaptureBounds,
    ) -> Self {
        Self {
            schema_version: V2_SCHEMA_VERSION,
            asset_id: format!("cursor-events:{recording_id}"),
            recording_id,
            source_width,
            source_height,
            capture_bounds,
            coordinate_transform: CursorCoordinateTransform::from_bounds(
                &capture_bounds,
                source_width,
                source_height,
                &CursorDpiScale::default(),
            ),
            topology: None,
            shapes: Vec::new(),
            timebase: CursorTelemetryTimebase::default(),
            sample_rate_hz: 120,
            click_window_ms: DEFAULT_CLICK_WINDOW_MS,
            health: CursorTelemetryHealth::Healthy,
            event_count: 0,
            index: Vec::new(),
            event_file: "cursor_events.bin".into(),
        }
    }

    /// Update the affine transform from capture bounds and an explicit DPI scale.
    pub fn set_dpi_scale(&mut self, dpi_scale: &CursorDpiScale) {
        self.coordinate_transform = CursorCoordinateTransform::from_bounds(
            &self.capture_bounds,
            self.source_width,
            self.source_height,
            dpi_scale,
        );
    }

    /// Resolve the absolute path to the binary event file inside `work_dir`.
    pub fn event_path(&self, work_dir: &Path) -> PathBuf {
        work_dir.join(&self.event_file)
    }
}

/// Complete in-memory V2 telemetry asset (metadata + events).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CursorTelemetryFileV2 {
    #[serde(flatten)]
    pub metadata: CursorTelemetryMetadata,
    pub events: Vec<CursorTelemetryEventV2>,
}

// ---------------------------------------------------------------------------
// V1 data types (for migration)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorTelemetryEventV1 {
    pub t_ms: u64,
    pub x: f64,
    pub y: f64,
    pub clicked: bool,
    pub button: String,
    #[serde(default = "default_v1_button_event")]
    pub button_event: String,
    pub visible: bool,
}

fn default_v1_button_event() -> String {
    "none".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorTelemetryFileV1 {
    #[serde(default = "default_v1_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub asset_id: String,
    pub recording_id: String,
    pub source_width: u32,
    pub source_height: u32,
    #[serde(default)]
    pub capture_bounds: Option<CursorCaptureBounds>,
    #[serde(default)]
    pub dpi_scale: Option<CursorDpiScale>,
    #[serde(default)]
    pub timebase: Option<CursorTelemetryTimebase>,
    #[serde(default = "default_sample_rate")]
    pub sample_rate_hz: u32,
    pub events: Vec<CursorTelemetryEventV1>,
}

fn default_v1_schema_version() -> u32 {
    V1_SCHEMA_VERSION
}

fn default_sample_rate() -> u32 {
    60
}

impl CursorTelemetryFileV1 {
    /// Normalize a possibly legacy V1 file so every expected field is present.
    pub fn normalize(mut self) -> Self {
        if self.schema_version == 0 {
            self.schema_version = V1_SCHEMA_VERSION;
        }
        if self.asset_id.is_empty() {
            self.asset_id = format!("cursor-events:{}", self.recording_id);
        }
        if self.capture_bounds.is_none() {
            self.capture_bounds = Some(CursorCaptureBounds {
                x: 0,
                y: 0,
                width: self.source_width,
                height: self.source_height,
            });
        }
        if self.dpi_scale.is_none() {
            self.dpi_scale = Some(CursorDpiScale::default());
        }
        if self.timebase.is_none() {
            self.timebase = Some(CursorTelemetryTimebase::default());
        }
        self.events.sort_by_key(|event| event.t_ms);
        self
    }
}

// ---------------------------------------------------------------------------
// Migration
// ---------------------------------------------------------------------------

/// Migrate a V1 telemetry file into a V2 in-memory representation.
///
/// V1 did not record shape, topology, or independent button edges, so those
/// fields are filled with safe defaults. Button events are reconstructed from
/// the `button` and `button_event` fields using a one-sample lookbehind.
pub fn migrate_v1_to_v2(v1: CursorTelemetryFileV1) -> CursorTelemetryFileV2 {
    let v1 = v1.normalize();
    let capture_bounds = v1.capture_bounds.unwrap_or(CursorCaptureBounds {
        x: 0,
        y: 0,
        width: v1.source_width,
        height: v1.source_height,
    });
    let dpi_scale = v1.dpi_scale.unwrap_or_default();

    let mut metadata = CursorTelemetryMetadata::new(
        v1.recording_id,
        v1.source_width,
        v1.source_height,
        capture_bounds,
    );
    metadata.asset_id = v1.asset_id;
    metadata.sample_rate_hz = v1.sample_rate_hz;
    metadata.set_dpi_scale(&dpi_scale);
    metadata.health = CursorTelemetryHealth::ShapesUnavailable;

    let transform = metadata.coordinate_transform;
    let mut previous: Option<&CursorTelemetryEventV1> = None;
    let mut previous_buttons = CursorButtonState::default();

    let events: Vec<CursorTelemetryEventV2> = v1
        .events
        .iter()
        .map(|event| {
            let raw_x = event.x as i32;
            let raw_y = event.y as i32;
            let (source_x, source_y) = transform.apply(raw_x, raw_y);

            let buttons = CursorButtonState {
                left: event.button == "left" && (event.clicked || event.button_event != "none"),
                right: event.button == "right" && (event.clicked || event.button_event != "none"),
                middle: event.button == "middle" && (event.clicked || event.button_event != "none"),
                x1: false,
                x2: false,
            };

            let button_event = if previous.is_none() {
                if buttons.any_down() {
                    format!("{}-down", buttons.primary_button())
                } else {
                    "none".into()
                }
            } else {
                derive_button_event(&previous_buttons, &buttons)
            };

            previous = Some(event);
            previous_buttons = buttons;

            CursorTelemetryEventV2 {
                t_ms: event.t_ms,
                raw_x,
                raw_y,
                source_x,
                source_y,
                buttons,
                button_event,
                visible: event.visible,
                shape_id: "default".into(),
                shape_changed: false,
            }
        })
        .collect();

    CursorTelemetryFileV2 { metadata, events }
}

fn derive_button_event(previous: &CursorButtonState, current: &CursorButtonState) -> String {
    let buttons = [
        (previous.left, current.left, "left"),
        (previous.right, current.right, "right"),
        (previous.middle, current.middle, "middle"),
        (previous.x1, current.x1, "x1"),
        (previous.x2, current.x2, "x2"),
    ];

    // Prefer edge transitions in the standard button order, then held states,
    // then no event. This avoids reporting a held button when another button
    // was the one that actually changed.
    for (was_down, is_down, name) in buttons {
        if !was_down && is_down {
            return format!("{name}-down");
        }
    }
    for (was_down, is_down, name) in buttons {
        if was_down && !is_down {
            return format!("{name}-up");
        }
    }
    for (was_down, is_down, name) in buttons {
        if was_down && is_down {
            return format!("{name}-held");
        }
    }
    "none".into()
}

// ---------------------------------------------------------------------------
// Binary event file format
//
// Layout:
//   4  magic "RFCT"
//   4  file version (u32 little-endian)
//   8  event count (u64 little-endian)
//   N  event records (fixed 32 bytes each)
//
// Event record (32 bytes, little-endian):
//   8  t_ms (u64)
//   4  raw_x (i32)
//   4  raw_y (i32)
//   8  source_x (f64)
//   4  source_y (f64)
//   1  button_flags
//   1  button_event_kind (stored hint; read derives the event from adjacent button states)
//   1  visible
//   1  shape_index
//
// button_flags bits: 0=left, 1=right, 2=middle, 3=x1, 4=x2
// button_event_kind: 0=none, 1=down, 2=up, 3=held
// ---------------------------------------------------------------------------

const EVENT_RECORD_SIZE: usize = 32;

fn encode_button_flags(buttons: &CursorButtonState) -> u8 {
    (buttons.left as u8)
        | ((buttons.right as u8) << 1)
        | ((buttons.middle as u8) << 2)
        | ((buttons.x1 as u8) << 3)
        | ((buttons.x2 as u8) << 4)
}

fn decode_button_flags(flags: u8) -> CursorButtonState {
    CursorButtonState {
        left: (flags & 1) != 0,
        right: (flags & 2) != 0,
        middle: (flags & 4) != 0,
        x1: (flags & 8) != 0,
        x2: (flags & 16) != 0,
    }
}

fn encode_button_event(event: &str) -> u8 {
    if event.ends_with("-down") {
        1
    } else if event.ends_with("-up") {
        2
    } else if event.ends_with("-held") {
        3
    } else {
        0
    }
}

fn shape_index_for_event(shape_id: &str, shapes: &[CursorShapeInfo]) -> u8 {
    shapes
        .iter()
        .position(|shape| shape.shape_id == shape_id)
        .map(|index| index.min(u8::MAX as usize) as u8)
        .unwrap_or(u8::MAX)
}

fn shape_id_for_index(index: u8, shapes: &[CursorShapeInfo]) -> String {
    shapes
        .get(index as usize)
        .map(|shape| shape.shape_id.clone())
        .unwrap_or_else(|| "unknown".into())
}

fn write_event_record<W: Write>(
    writer: &mut W,
    event: &CursorTelemetryEventV2,
    shapes: &[CursorShapeInfo],
) -> std::io::Result<()> {
    let mut buf = [0u8; EVENT_RECORD_SIZE];
    let bytes = event.t_ms.to_le_bytes();
    buf[0..8].copy_from_slice(&bytes);
    let bytes = event.raw_x.to_le_bytes();
    buf[8..12].copy_from_slice(&bytes);
    let bytes = event.raw_y.to_le_bytes();
    buf[12..16].copy_from_slice(&bytes);
    let bytes = event.source_x.to_le_bytes();
    buf[16..24].copy_from_slice(&bytes);
    // source_y is split across the remaining bytes; we only have 4 bytes left in
    // the 28..32 range, so store it as f32 to fit the 32-byte record.
    // The evaluator will promote it back to f64 with negligible precision loss
    // for screen-video coordinates.
    let source_y_f32 = event.source_y as f32;
    let bytes = source_y_f32.to_le_bytes();
    buf[24..28].copy_from_slice(&bytes);
    buf[28] = encode_button_flags(&event.buttons);
    buf[29] = encode_button_event(&event.button_event);
    buf[30] = if event.visible { 1 } else { 0 };
    buf[31] = shape_index_for_event(&event.shape_id, shapes);
    writer.write_all(&buf)
}

fn read_event_record(
    data: &[u8],
    offset: usize,
    previous_buttons: &CursorButtonState,
    shapes: &[CursorShapeInfo],
) -> Option<CursorTelemetryEventV2> {
    if offset + EVENT_RECORD_SIZE > data.len() {
        return None;
    }
    let slice = &data[offset..offset + EVENT_RECORD_SIZE];
    let t_ms = u64::from_le_bytes(slice[0..8].try_into().ok()?);
    let raw_x = i32::from_le_bytes(slice[8..12].try_into().ok()?);
    let raw_y = i32::from_le_bytes(slice[12..16].try_into().ok()?);
    let source_x = f64::from_le_bytes(slice[16..24].try_into().ok()?);
    let source_y = f32::from_le_bytes(slice[24..28].try_into().ok()?);
    let buttons = decode_button_flags(slice[28]);
    // button_event is derived from adjacent button states, not the stored
    // button_event_kind. This preserves the correct button name across up
    // events where the current frame has no button pressed.
    let button_event = derive_button_event(previous_buttons, &buttons);
    let visible = slice[30] != 0;
    let shape_id = shape_id_for_index(slice[31], shapes);
    Some(CursorTelemetryEventV2 {
        t_ms,
        raw_x,
        raw_y,
        source_x,
        source_y: source_y as f64,
        buttons,
        button_event,
        visible,
        shape_id,
        shape_changed: false,
    })
}

// ---------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------

/// Persist a V2 telemetry asset to disk.
///
/// Writes the metadata JSON and the binary event file atomically. Returns the
/// metadata that was written (with an updated index and event count).
pub fn write_v2_telemetry(
    work_dir: &Path,
    telemetry: &CursorTelemetryFileV2,
) -> Result<CursorTelemetryMetadata, String> {
    if !work_dir.exists() {
        return Err(format!(
            "work directory does not exist: {}",
            work_dir.display()
        ));
    }

    let mut metadata = telemetry.metadata.clone();
    metadata.event_count = telemetry.events.len() as u64;

    // Build the binary event file.
    let event_path = metadata.event_path(work_dir);
    let temp_event_path = event_path.with_extension("bin.tmp");
    let mut event_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temp_event_path)
        .map_err(|e| format!("open event file: {e}"))?;

    event_file
        .write_all(V2_EVENT_MAGIC)
        .map_err(|e| format!("write event magic: {e}"))?;
    event_file
        .write_all(&V2_EVENT_FILE_VERSION.to_le_bytes())
        .map_err(|e| format!("write event version: {e}"))?;
    event_file
        .write_all(&metadata.event_count.to_le_bytes())
        .map_err(|e| format!("write event count: {e}"))?;

    let mut index = Vec::with_capacity((metadata.event_count as usize / INDEX_STRIDE).max(1));
    let mut offset: u64 = (V2_EVENT_MAGIC.len() + 4 + 8) as u64;

    for (i, event) in telemetry.events.iter().enumerate() {
        if i % INDEX_STRIDE == 0 {
            index.push(CursorEventIndexEntry {
                event_index: i as u64,
                t_ms: event.t_ms,
                file_offset: offset,
            });
        }
        write_event_record(&mut event_file, event, &metadata.shapes)
            .map_err(|e| format!("write event record: {e}"))?;
        offset += EVENT_RECORD_SIZE as u64;
    }

    event_file
        .flush()
        .map_err(|e| format!("flush event file: {e}"))?;
    drop(event_file);

    super::disk::sync_file(&temp_event_path).map_err(|e| format!("sync event file: {e}"))?;
    super::disk::atomic_replace(&temp_event_path, &event_path)
        .map_err(|e| format!("publish event file: {e}"))?;

    metadata.index = index;

    // Write the metadata JSON.
    let meta_path = work_dir.join("cursor_telemetry.json");
    let temp_meta_path = meta_path.with_extension("json.tmp");
    let json =
        serde_json::to_string_pretty(&metadata).map_err(|e| format!("serialize metadata: {e}"))?;
    std::fs::write(&temp_meta_path, json).map_err(|e| format!("write metadata temp: {e}"))?;
    super::disk::sync_file(&temp_meta_path).map_err(|e| format!("sync metadata: {e}"))?;
    super::disk::atomic_replace(&temp_meta_path, &meta_path)
        .map_err(|e| format!("publish metadata: {e}"))?;

    Ok(metadata)
}

/// Incremental append-only writer for the V2 binary event stream.
///
/// Each checkpoint appends only the records produced since the last one,
/// flushes/syncs, THEN updates the header `event_count` in place — the count
/// is the commit point, so a torn trailing record after a crash is ignored by
/// readers that honor it. This replaces the old O(total events) rewrite of
/// `write_v2_telemetry` on every one-second checkpoint.
struct IncrementalTelemetryWriter {
    file: File,
    /// Records that were fully appended AND committed via the header count.
    committed_count: u64,
    /// Byte offset of the next record to append.
    offset: u64,
    /// Chunk index entries appended per `INDEX_STRIDE`.
    index: Vec<CursorEventIndexEntry>,
}

impl IncrementalTelemetryWriter {
    /// Create the live event file and write the header with a zero commit
    /// count. Writes go straight to `event_path` — crash recovery is the whole
    /// point, so there is no temp+rename step.
    fn create(event_path: &Path) -> Result<Self, String> {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(event_path)
            .map_err(|e| format!("open event file: {e}"))?;
        file.write_all(V2_EVENT_MAGIC)
            .and_then(|()| file.write_all(&V2_EVENT_FILE_VERSION.to_le_bytes()))
            .and_then(|()| file.write_all(&0u64.to_le_bytes()))
            .map_err(|e| format!("write event header: {e}"))?;
        Ok(Self {
            file,
            committed_count: 0,
            offset: (V2_EVENT_MAGIC.len() + 4 + 8) as u64,
            index: Vec::new(),
        })
    }

    /// Append every event past `committed_count`, optionally sync data, then
    /// bump the header count — that final in-place write is the commit point.
    fn checkpoint(
        &mut self,
        events: &[CursorTelemetryEventV2],
        metadata: &CursorTelemetryMetadata,
        durable: bool,
    ) -> Result<u64, String> {
        if (events.len() as u64) < self.committed_count {
            return Err("event log shrank below the committed count".into());
        }
        let pending_count = events.len().saturating_sub(self.committed_count as usize);
        if pending_count > 0 {
            self.file
                .seek(SeekFrom::Start(self.offset))
                .map_err(|e| format!("seek event file: {e}"))?;
            let mut batch = Vec::with_capacity(pending_count * EVENT_RECORD_SIZE);
            for (i, event) in events
                .iter()
                .enumerate()
                .skip(self.committed_count as usize)
            {
                if i % INDEX_STRIDE == 0 {
                    self.index.push(CursorEventIndexEntry {
                        event_index: i as u64,
                        t_ms: event.t_ms,
                        file_offset: self.offset,
                    });
                }
                write_event_record(&mut batch, event, &metadata.shapes)
                    .map_err(|e| format!("write event record: {e}"))?;
                self.offset += EVENT_RECORD_SIZE as u64;
            }
            self.file
                .write_all(&batch)
                .map_err(|e| format!("write event batch: {e}"))?;
        }
        self.file
            .flush()
            .map_err(|e| format!("flush event records: {e}"))?;
        if durable {
            self.file
                .sync_data()
                .map_err(|e| format!("sync event records: {e}"))?;
        }

        // Commit: the count update is the last write, so readers either see
        // all of this checkpoint's records or none of them.
        let count = events.len() as u64;
        self.file
            .seek(SeekFrom::Start(8))
            .map_err(|e| format!("seek event count: {e}"))?;
        self.file
            .write_all(&count.to_le_bytes())
            .and_then(|()| self.file.flush())
            .map_err(|e| format!("commit event count: {e}"))?;
        if durable {
            self.file
                .sync_data()
                .map_err(|e| format!("sync event count: {e}"))?;
        }
        self.committed_count = count;
        Ok(count)
    }
}

/// Atomically rewrite the small metadata JSON (shapes, health, index entries).
/// Same temp+sync+rename protocol as `write_v2_telemetry`.
fn write_v2_metadata(work_dir: &Path, metadata: &CursorTelemetryMetadata) -> Result<(), String> {
    let meta_path = work_dir.join("cursor_telemetry.json");
    let temp_meta_path = meta_path.with_extension("json.tmp");
    let json =
        serde_json::to_string_pretty(metadata).map_err(|e| format!("serialize metadata: {e}"))?;
    std::fs::write(&temp_meta_path, json).map_err(|e| format!("write metadata temp: {e}"))?;
    super::disk::sync_file(&temp_meta_path).map_err(|e| format!("sync metadata: {e}"))?;
    super::disk::atomic_replace(&temp_meta_path, &meta_path)
        .map_err(|e| format!("publish metadata: {e}"))?;
    Ok(())
}

/// Checkpoint helper for the capture loop: append new events, commit the
/// header count, and publish updated metadata JSON when requested.
fn checkpoint_v2_telemetry(
    writer: &mut IncrementalTelemetryWriter,
    work_dir: &Path,
    metadata: &CursorTelemetryMetadata,
    events: &[CursorTelemetryEventV2],
    write_metadata: bool,
    durable: bool,
) -> Result<(), String> {
    let committed = writer.checkpoint(events, metadata, durable)?;
    if write_metadata {
        let mut metadata = metadata.clone();
        metadata.event_count = committed;
        metadata.index = writer.index.clone();
        write_v2_metadata(work_dir, &metadata)?;
    }
    Ok(())
}

/// Read a V2 telemetry asset from disk.
pub fn read_v2_telemetry(work_dir: &Path) -> Option<CursorTelemetryFileV2> {
    let meta_path = work_dir.join("cursor_telemetry.json");
    let text = std::fs::read_to_string(&meta_path).ok()?;
    let mut metadata: CursorTelemetryMetadata = serde_json::from_str(&text).ok()?;

    // If the event file was moved or renamed, fall back to the default name.
    if metadata.schema_version != V2_SCHEMA_VERSION {
        return None;
    }

    let event_path = metadata.event_path(work_dir);
    let mut event_file = std::fs::File::open(&event_path).ok()?;
    let mut data = Vec::new();
    event_file.read_to_end(&mut data).ok()?;

    if data.len() < V2_EVENT_MAGIC.len() + 4 + 8 {
        return None;
    }
    if &data[0..4] != V2_EVENT_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(data[4..8].try_into().ok()?);
    if version != V2_EVENT_FILE_VERSION {
        return None;
    }
    let event_count = u64::from_le_bytes(data[8..16].try_into().ok()?) as usize;

    let mut events = Vec::with_capacity(event_count);
    let mut previous_buttons = CursorButtonState::default();
    for i in 0..event_count {
        let offset = 16 + i * EVENT_RECORD_SIZE;
        let event = read_event_record(&data, offset, &previous_buttons, &metadata.shapes)?;
        previous_buttons = event.buttons;
        events.push(event);
    }

    // Recompute shape_changed flags by comparing adjacent shape IDs.
    for i in (1..events.len()).rev() {
        if events[i].shape_id != events[i - 1].shape_id {
            events[i].shape_changed = true;
        }
    }

    metadata.event_count = events.len() as u64;
    Some(CursorTelemetryFileV2 { metadata, events })
}

/// Read any cursor telemetry file (V1 JSON or V2 metadata+binary) and return
/// a normalized V2 in-memory representation.
pub fn read_any_telemetry(work_dir: &Path) -> Option<CursorTelemetryFileV2> {
    if let Some(v2) = read_v2_telemetry(work_dir) {
        return Some(v2);
    }

    let v1_path = work_dir.join("cursor_telemetry.json");
    let text = std::fs::read_to_string(&v1_path).ok()?;
    let v1: CursorTelemetryFileV1 = serde_json::from_str(&text).ok()?;
    Some(migrate_v1_to_v2(v1))
}

/// Shift timestamps for the current capture segment earlier by `shift_ms`.
///
/// Cursor samples are stored in one session timeline, but each pause/resume
/// segment has its own FFmpeg startup window. Only events at or after
/// `segment_start_ms` belong to the segment being aligned; earlier events must
/// never be shifted again or the cursor will drift progressively after resume.
/// Events that still fall inside the segment's startup window are discarded.
fn shift_telemetry_clock_in_segment(
    work_dir: &Path,
    segment_start_ms: u64,
    segment_end_ms: Option<u64>,
    shift_ms: u64,
) -> Result<(), String> {
    if shift_ms == 0 && segment_end_ms.is_none() {
        return Ok(());
    }
    let Some(mut telemetry) = read_any_telemetry(work_dir) else {
        return Ok(());
    };

    let mut shifted_events = Vec::with_capacity(telemetry.events.len());
    let mut dropped = 0usize;
    for mut event in telemetry.events {
        if event.t_ms < segment_start_ms {
            shifted_events.push(event);
            continue;
        }

        // A first-segment event must not become negative. For resumed
        // segments, allow the first shifted sample to land exactly on the
        // prior segment's join timestamp (`segment_start_ms - 1`).
        let shifted_time = event.t_ms.saturating_sub(shift_ms);
        let before_segment_video = if segment_start_ms == 0 {
            event.t_ms < shift_ms
        } else {
            shifted_time < segment_start_ms.saturating_sub(1)
        };
        let after_segment_video = segment_end_ms.is_some_and(|end| shifted_time > end);
        if before_segment_video || after_segment_video {
            dropped += 1;
            continue;
        }
        event.t_ms = shifted_time;
        shifted_events.push(event);
    }

    if dropped > 0 {
        info!(
            dropped,
            segment_start_ms,
            shift_ms,
            "dropped cursor events outside the aligned segment video window"
        );
    }
    telemetry.events = shifted_events;
    write_v2_telemetry(work_dir, &telemetry).map(|_| ())
}

/// Shift timestamps for a segment while preserving earlier session history.
pub fn shift_telemetry_clock_from(
    work_dir: &Path,
    segment_start_ms: u64,
    shift_ms: u64,
) -> Result<(), String> {
    shift_telemetry_clock_in_segment(work_dir, segment_start_ms, None, shift_ms)
}

/// Align one segment's timestamps to its actual video start and end.
pub fn align_telemetry_segment(
    work_dir: &Path,
    segment_start_ms: u64,
    segment_duration_ms: u64,
    shift_ms: u64,
) -> Result<(), String> {
    let segment_end_ms = segment_start_ms.saturating_add(segment_duration_ms);
    shift_telemetry_clock_in_segment(work_dir, segment_start_ms, Some(segment_end_ms), shift_ms)
}

/// Shift the first segment's timestamps for compatibility with older callers.
pub fn shift_telemetry_clock(work_dir: &Path, shift_ms: u64) -> Result<(), String> {
    shift_telemetry_clock_from(work_dir, 0, shift_ms)
}

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CursorCaptureMode {
    /// Capture full V2 telemetry.
    Full,
    /// Capture V2 but with shape information disabled.
    NoShapes,
    /// Capture positions only; skip cursor entirely.
    Disabled,
}

#[derive(Debug)]
pub struct CursorTrackerV2 {
    stop_signal: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl CursorTrackerV2 {
    /// Start capturing cursor telemetry for a recording session.
    ///
    /// `timeline_origin` is the monotonic origin captured immediately before
    /// the screen FFmpeg process starts. Cursor timestamps are session-clock
    /// offsets from that origin plus `time_offset_ms`; finalization removes the
    /// measured per-segment startup window before publishing the telemetry.
    /// This keeps pause/resume segments on one session timeline without relying
    /// on wall-clock or tracker-local timestamps.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        recording_id: String,
        work_dir: PathBuf,
        bounds: CursorCaptureBounds,
        source_width: u32,
        source_height: u32,
        timeline_origin: Instant,
        time_offset_ms: u64,
        mode: CursorCaptureMode,
    ) -> Self {
        let stop_signal = Arc::new(AtomicBool::new(false));
        let stop_signal_clone = stop_signal.clone();

        let handle = thread::spawn(move || {
            #[cfg(target_os = "windows")]
            let _timer_guard = HighResolutionTimerGuard::new();

            let existing = read_any_telemetry(&work_dir);

            let (mut metadata, mut events, mut previous_buttons, mut previous_shape_id) =
                if let Some(v2) = existing {
                    let previous = v2.events.last().cloned();
                    let previous_buttons = previous
                        .as_ref()
                        .map_or(CursorButtonState::default(), |event| event.buttons);
                    let previous_shape_id =
                        previous.map_or("default".into(), |event| event.shape_id);
                    (v2.metadata, v2.events, previous_buttons, previous_shape_id)
                } else {
                    let metadata = CursorTelemetryMetadata::new(
                        recording_id.clone(),
                        source_width,
                        source_height,
                        bounds,
                    );
                    (
                        metadata,
                        Vec::with_capacity(3600),
                        CursorButtonState::default(),
                        "default".into(),
                    )
                };

            // Keep source coordinates in the encoded profile's space. A window
            // can move or resize between pause/resume segments, so each new
            // tracker must publish the transform for its current bounds while
            // preserving the stable source dimensions used by prior events.
            let topology = probe_cursor_topology(bounds.x, bounds.y);
            let dpi_scale = topology
                .as_ref()
                .map_or_else(CursorDpiScale::default, |topology| CursorDpiScale {
                    x: topology.dpi_x / 96.0,
                    y: topology.dpi_y / 96.0,
                });
            metadata.source_width = source_width;
            metadata.source_height = source_height;
            metadata.capture_bounds = bounds;
            metadata.coordinate_transform = CursorCoordinateTransform::from_bounds(
                &bounds,
                source_width,
                source_height,
                &dpi_scale,
            );
            if topology.is_some() {
                metadata.topology = topology;
            } else if metadata.topology.is_none() {
                metadata.health = CursorTelemetryHealth::TopologyUnavailable;
            }

            // Health handshake: verify we can read the cursor state.
            let health = check_cursor_capture_health();
            if health == CursorTelemetryHealth::PositionUnavailable {
                metadata.health = health;
                if let Err(error) = write_v2_telemetry(
                    &work_dir,
                    &CursorTelemetryFileV2 {
                        metadata,
                        events: vec![],
                    },
                ) {
                    error!(error = %error, "failed to write degraded cursor metadata");
                }
                warn!("cursor position unavailable; telemetry disabled");
                return;
            }
            if metadata.health == CursorTelemetryHealth::Healthy
                && health != CursorTelemetryHealth::Healthy
            {
                metadata.health = health;
            }

            if mode == CursorCaptureMode::Disabled {
                metadata.health = CursorTelemetryHealth::PositionUnavailable;
                let _ = write_v2_telemetry(
                    &work_dir,
                    &CursorTelemetryFileV2 {
                        metadata,
                        events: vec![],
                    },
                );
                return;
            }

            // Append-only event writer: each checkpoint adds only the new
            // records and commits the header count in place. Falls back to the
            // full rewrite if the live file cannot be opened.
            let mut incremental_writer = match IncrementalTelemetryWriter::create(
                &metadata.event_path(&work_dir),
            ) {
                Ok(writer) => Some(writer),
                Err(error) => {
                    warn!(error = %error, "incremental cursor telemetry writer unavailable; falling back to full rewrites");
                    None
                }
            };

            let mut last_checkpoint = Instant::now();
            let mut metadata_published = false;
            let mut last_published_shapes_len = 0usize;
            // Schedule against a monotonic deadline instead of sleeping for a
            // fixed interval after each sample. This prevents capture work and
            // disk checkpoints from slowly lowering the effective polling rate.
            let mut next_sample_at = Instant::now();
            let mut shape_registry: std::collections::HashMap<String, CursorShapeInfo> = metadata
                .shapes
                .iter()
                .map(|shape| (shape.shape_id.clone(), shape.clone()))
                .collect();

            info!(mode = ?mode, "cursor telemetry v2 tracking started");

            while !stop_signal_clone.load(Ordering::Relaxed) {
                let now = Instant::now();
                if now < next_sample_at {
                    thread::sleep(next_sample_at.duration_since(now));
                    continue;
                }

                let t_ms = elapsed_ms(timeline_origin, time_offset_ms);
                let (raw_x, raw_y, mut visible) = capture_cursor_position();

                let (shape_id, shape_changed) = if mode == CursorCaptureMode::NoShapes {
                    ("default".into(), false)
                } else {
                    match capture_cursor_shape(&mut shape_registry, &metadata.shapes) {
                        Some(captured) => {
                            let shape = captured.info;
                            // A blank OS cursor means the app paints its own
                            // pointer, so the recording must not draw a custom one.
                            if !captured.visible {
                                visible = false;
                            }
                            let changed = shape.shape_id != previous_shape_id;
                            if changed {
                                if !shape_registry.contains_key(&shape.shape_id) {
                                    shape_registry.insert(shape.shape_id.clone(), shape.clone());
                                    metadata.shapes.push(shape.clone());
                                }
                                previous_shape_id = shape.shape_id.clone();
                            }
                            (shape.shape_id, changed)
                        }
                        None => {
                            // A hidden cursor legitimately has no shape handle;
                            // only a visible cursor failing shape capture is unhealthy.
                            if visible && metadata.health == CursorTelemetryHealth::Healthy {
                                metadata.health = CursorTelemetryHealth::ShapesUnavailable;
                            }
                            ("default".into(), false)
                        }
                    }
                };

                let buttons = capture_button_state();
                let button_event = derive_button_event(&previous_buttons, &buttons);
                previous_buttons = buttons;

                let (source_x, source_y) = metadata.coordinate_transform.apply(raw_x, raw_y);

                events.push(CursorTelemetryEventV2 {
                    t_ms,
                    raw_x,
                    raw_y,
                    source_x,
                    source_y,
                    buttons,
                    button_event,
                    visible,
                    shape_id,
                    shape_changed,
                });

                if last_checkpoint.elapsed() >= CHECKPOINT_INTERVAL {
                    let write_metadata =
                        !metadata_published || metadata.shapes.len() != last_published_shapes_len;
                    let result = match incremental_writer.as_mut() {
                        Some(writer) => checkpoint_v2_telemetry(
                            writer,
                            &work_dir,
                            &metadata,
                            &events,
                            write_metadata,
                            false,
                        ),
                        None => write_v2_telemetry(
                            &work_dir,
                            &CursorTelemetryFileV2 {
                                metadata: metadata.clone(),
                                events: events.clone(),
                            },
                        )
                        .map(|_| ()),
                    };
                    if let Err(error) = result {
                        error!(error = %error, "failed to checkpoint cursor telemetry");
                    } else if write_metadata {
                        metadata_published = true;
                        last_published_shapes_len = metadata.shapes.len();
                    }
                    last_checkpoint = Instant::now();
                }

                next_sample_at = next_sample_at
                    .checked_add(SAMPLE_INTERVAL)
                    .unwrap_or_else(Instant::now);
                let after_sample = Instant::now();
                if next_sample_at <= after_sample {
                    next_sample_at = after_sample + SAMPLE_INTERVAL;
                }
            }

            let event_count = events.len() as u64;
            let result = match incremental_writer.as_mut() {
                // The live file already holds every committed record; the
                // final checkpoint appends the tail and commits the count,
                // leaving a file byte-identical in format to a full write.
                Some(writer) => {
                    checkpoint_v2_telemetry(writer, &work_dir, &metadata, &events, true, true)
                }
                None => write_v2_telemetry(
                    &work_dir,
                    &CursorTelemetryFileV2 {
                        metadata: metadata.clone(),
                        events,
                    },
                )
                .map(|_| ()),
            };
            if let Err(error) = result {
                error!(error = %error, "failed to publish cursor telemetry");
            } else {
                info!(event_count, "saved cursor telemetry v2");
            }
        });

        Self {
            stop_signal,
            handle: Some(handle),
        }
    }

    pub fn stop(&mut self) {
        self.stop_signal.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CursorTrackerV2 {
    fn drop(&mut self) {
        self.stop();
    }
}

fn elapsed_ms(origin: Instant, time_offset_ms: u64) -> u64 {
    let now = Instant::now();
    let elapsed = if now >= origin {
        now.duration_since(origin).as_millis() as u64
    } else {
        // origin is in the future (should not happen for a started capture)
        0
    };
    time_offset_ms.saturating_add(elapsed)
}

/// Health check performed before recording starts.
pub fn check_cursor_capture_health() -> CursorTelemetryHealth {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut pt = windows::Win32::Foundation::POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return CursorTelemetryHealth::PositionUnavailable;
        }
        CursorTelemetryHealth::Healthy
    }
    #[cfg(not(target_os = "windows"))]
    {
        CursorTelemetryHealth::Healthy
    }
}

// ---------------------------------------------------------------------------
// OS-specific capture helpers
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
fn capture_cursor_position() -> (i32, i32, bool) {
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorInfo, CURSORINFO};

    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };

    // SetCursor(NULL) leaves the visibility flag set on some systems but shows
    // nothing on screen, so a null handle is hidden too.
    let visible = unsafe { GetCursorInfo(&mut info) }.is_ok()
        && info.flags.0 != 0
        && info.hCursor.0 as usize != 0;

    // Cursor position from CURSORINFO is in screen (physical) pixels.
    let x = info.ptScreenPos.x;
    let y = info.ptScreenPos.y;

    (x, y, visible)
}

#[cfg(target_os = "macos")]
fn capture_cursor_position() -> (i32, i32, bool) {
    // CGEvent.location arrives in Quartz point space (top-left origin);
    // `cursor_position_physical` re-scales through the containing display so
    // the result is global physical pixels like the Windows path.
    let (x, y) = super::macos_native::cursor_position_physical().unwrap_or((0, 0));
    (x, y, super::macos_native::cursor_visible())
}

#[cfg(target_os = "linux")]
fn capture_cursor_position() -> (i32, i32, bool) {
    // Wayland: cursor arrives as SPA_META_Cursor stream metadata.
    if let Some(snapshot) = get_pipewire_cursor_metadata() {
        if snapshot.active {
            return (snapshot.x, snapshot.y, true);
        }
    }
    // X11: the XFixes cursor image already carries the pointer's root
    // coordinates, so one query covers position and shape.
    if let Some((x, y)) = linux_x11_cursor_position() {
        return (x, y, true);
    }
    (0, 0, true)
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn capture_cursor_position() -> (i32, i32, bool) {
    (0, 0, true)
}

// ---------------------------------------------------------------------------
// PipeWire stream buffer metadata support (Wayland desktop sharing)
// ---------------------------------------------------------------------------

/// Layout of `struct spa_meta_cursor` from PipeWire's `spa/buffer/meta.h`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SpaMetaCursor {
    pub id: i32,
    pub flags: u32,
    pub x: i32,
    pub y: i32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub width: u32,
    pub height: u32,
    pub offset: u32,
}

/// Coarse ink-distribution features of a captured cursor bitmap.
///
/// Wayland delivers cursor bitmaps without a name, so these features are the
/// only signal available for shape classification. `bbox` and `centroid` are
/// fractions of the bitmap; `edge`, `corner` and `center` are relative to the
/// ink bounding box so the classifier is insensitive to padding/inset artwork.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CursorShapeFeatures {
    /// Ink pixels divided by the bitmap area.
    pub ink_ratio: f32,
    /// Ink bounding box as `[x, y, width, height]` fractions of the bitmap.
    pub bbox: [f32; 4],
    /// Ink centroid as `[x, y]` fractions of the bitmap.
    pub centroid: [f32; 2],
    /// Ink coverage of the bbox's top, bottom, left and right edges.
    pub edge: [f32; 4],
    /// Ink fill of the bbox's NW, NE, SW and SE quadrants.
    pub corner: [f32; 4],
    /// Ink fill of the bbox's central quarter.
    pub center: f32,
}

/// Shared snapshot of cursor state delivered by a PipeWire screen capture stream.
#[derive(Clone, Debug, PartialEq)]
pub struct PipeWireCursorSnapshot {
    pub active: bool,
    pub x: i32,
    pub y: i32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub width: u32,
    pub height: u32,
    pub shape_name: Option<String>,
    pub bitmap_hash: u64,
    /// Pixel-derived shape features; `None` when the bitmap is unavailable.
    pub shape_features: Option<CursorShapeFeatures>,
    pub cursor_mode: Option<crate::capture::linux_portal::PortalCursorMode>,
    pub updated_at_ms: u64,
}

static PIPEWIRE_CURSOR: RwLock<Option<PipeWireCursorSnapshot>> = RwLock::new(None);

/// Update cursor metadata from an active PipeWire stream frame buffer.
pub fn update_pipewire_cursor_metadata(snapshot: PipeWireCursorSnapshot) {
    if let Ok(mut lock) = PIPEWIRE_CURSOR.write() {
        *lock = Some(snapshot);
    }
}

/// Retrieve the latest cursor snapshot emitted by the PipeWire stream, if any.
pub fn get_pipewire_cursor_metadata() -> Option<PipeWireCursorSnapshot> {
    if let Ok(lock) = PIPEWIRE_CURSOR.read() {
        lock.clone()
    } else {
        None
    }
}

/// Reset PipeWire cursor state (e.g. when recording stops or restarts).
pub fn clear_pipewire_cursor_metadata() {
    if let Ok(mut lock) = PIPEWIRE_CURSOR.write() {
        *lock = None;
    }
}

/// Parse a raw buffer containing PipeWire `SPA_META_Cursor` metadata.
pub fn parse_pipewire_spa_meta_cursor(raw: &[u8]) -> Option<PipeWireCursorSnapshot> {
    if raw.len() < std::mem::size_of::<SpaMetaCursor>() {
        return None;
    }

    let mut meta = SpaMetaCursor::default();
    // SAFETY: raw buffer has at least size_of::<SpaMetaCursor>() bytes
    unsafe {
        std::ptr::copy_nonoverlapping(
            raw.as_ptr(),
            &mut meta as *mut SpaMetaCursor as *mut u8,
            std::mem::size_of::<SpaMetaCursor>(),
        );
    }

    let mut bitmap_hash = 0u64;
    let mut shape_features = None;
    let offset = meta.offset as usize;
    let pixel_bytes = (meta.width as usize)
        .saturating_mul(meta.height as usize)
        .saturating_mul(4);

    if offset > 0 && offset.saturating_add(pixel_bytes) <= raw.len() && pixel_bytes > 0 {
        let pixels = &raw[offset..offset + pixel_bytes];
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        pixels.hash(&mut hasher);
        bitmap_hash = hasher.finish();
        shape_features = cursor_shape_features(
            pixels,
            meta.width,
            meta.height,
            (meta.width as usize).saturating_mul(4),
        );
    }

    Some(PipeWireCursorSnapshot {
        active: true,
        x: meta.x,
        y: meta.y,
        hotspot_x: meta.hotspot_x,
        hotspot_y: meta.hotspot_y,
        width: meta.width,
        height: meta.height,
        shape_name: None,
        bitmap_hash,
        shape_features,
        cursor_mode: Some(crate::capture::linux_portal::PortalCursorMode::Metadata),
        updated_at_ms: 0,
    })
}

#[cfg(target_os = "windows")]
fn capture_button_state() -> CursorButtonState {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
    };

    let is_down = |vk: i32| -> bool { unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 } };

    CursorButtonState {
        left: is_down(VK_LBUTTON.0 as i32),
        right: is_down(VK_RBUTTON.0 as i32),
        middle: is_down(VK_MBUTTON.0 as i32),
        x1: is_down(VK_XBUTTON1.0 as i32),
        x2: is_down(VK_XBUTTON2.0 as i32),
    }
}

#[cfg(target_os = "macos")]
fn capture_button_state() -> CursorButtonState {
    // CGEventSourceButtonState(HIDSystemState, button) — button ordinals match
    // CGMouseButton (0=left … 4=x2).
    let (left, right, middle, x1, x2) = super::macos_native::mouse_button_state();
    CursorButtonState {
        left,
        right,
        middle,
        x1,
        x2,
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn capture_button_state() -> CursorButtonState {
    CursorButtonState::default()
}

// Custom cursors are expensive to inspect (GDI DIB + `DrawIconEx`), so their
// shape and visibility are cached per handle for the capture thread.
#[cfg(target_os = "windows")]
thread_local! {
    static CUSTOM_CURSOR_CACHE: std::cell::RefCell<
        std::collections::HashMap<usize, CapturedCursorShape>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Capture the current cursor shape and hotspot.
///
/// On Windows this uses `GetCursorInfo` plus `GetIconInfo`, and inspects the
/// cursor bitmap so custom (unnamed) cursors are classified by their actual
/// artwork rather than size alone.
#[cfg(target_os = "windows")]
fn capture_cursor_shape(
    cache: &mut std::collections::HashMap<String, CursorShapeInfo>,
    _known: &[CursorShapeInfo],
) -> Option<CapturedCursorShape> {
    use windows::Win32::Graphics::Gdi::{GetObjectW, BITMAP};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorInfo, GetIconInfo, CURSORINFO, ICONINFO,
    };

    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetCursorInfo(&mut info) }.ok()?;

    let hcursor = info.hCursor;
    let handle = hcursor.0 as usize;

    // Standard system cursors are long-lived shared handles, so their geometry
    // is cached by handle.
    let system_kind = system_cursor_kind_for_handle(handle);
    if system_kind.is_some() {
        let cache_key = format!("win-handle-{handle:x}");
        if let Some(cached) = cache.get(&cache_key) {
            return Some(CapturedCursorShape::visible(cached.clone()));
        }
    } else if let Some(cached) =
        CUSTOM_CURSOR_CACHE.with(|cache| cache.borrow().get(&handle).cloned())
    {
        return Some(cached);
    }

    let mut icon_info = ICONINFO::default();
    // SAFETY: `GetIconInfo` fills the provided struct and returns a bool.
    unsafe { GetIconInfo(hcursor.into(), &mut icon_info) }.ok()?;

    // Query the mask bitmap to get the real cursor dimensions. For monochrome
    // cursors the mask height is doubled (AND mask on top, XOR mask below).
    let mut bitmap = BITMAP::default();
    let (width, height) = if !icon_info.hbmMask.is_invalid() {
        // SAFETY: hbmMask is a valid bitmap handle returned by GetIconInfo.
        let written = unsafe {
            GetObjectW(
                icon_info.hbmMask.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bitmap as *mut _ as *mut _),
            )
        };
        if written > 0 {
            let actual_height = if icon_info.hbmColor.is_invalid() {
                // Monochrome cursor: mask contains two stacked bitmaps.
                bitmap.bmHeight / 2
            } else {
                bitmap.bmHeight
            };
            (bitmap.bmWidth as u32, actual_height as u32)
        } else {
            (32, 32)
        }
    } else {
        (32, 32)
    };

    // Clean up the bitmap handles returned by GetIconInfo to avoid GDI leaks.
    // SAFETY: the handles were returned by GetIconInfo and must be deleted.
    unsafe {
        if !icon_info.hbmMask.is_invalid() {
            let _ = windows::Win32::Graphics::Gdi::DeleteObject(icon_info.hbmMask.into());
        }
        if !icon_info.hbmColor.is_invalid() {
            let _ = windows::Win32::Graphics::Gdi::DeleteObject(icon_info.hbmColor.into());
        }
    }

    let hotspot_x = icon_info.xHotspot as i32;
    let hotspot_y = icon_info.yHotspot as i32;

    // Geometry alone cannot tell a pickbox/crosshair from a wait cursor, and an
    // all-transparent (blank) cursor means the application paints its own
    // pointer — in both cases the bitmap is the only reliable signal.
    let (kind, visible) = match system_kind {
        Some(kind) => (kind.to_string(), true),
        None => {
            let features = cursor_icon_features(hcursor, width, height);
            let visible = features
                .as_ref()
                .is_none_or(|features| features.ink_ratio > 0.0);
            let kind = features
                .as_ref()
                .and_then(classify_cursor_kind_from_features)
                .unwrap_or_else(|| {
                    classify_cursor_kind_by_geometry(width, height, hotspot_x, hotspot_y)
                });
            (kind, visible)
        }
    };

    // Use the real dimensions and hotspot in the shape ID so distinct cursor
    // silhouettes are tracked separately.
    let shape = CapturedCursorShape {
        info: CursorShapeInfo {
            shape_id: format!("{width}x{height}-{hotspot_x}-{hotspot_y}-{handle}"),
            hotspot_x,
            hotspot_y,
            width,
            height,
            kind,
        },
        visible,
    };

    if system_kind.is_some() {
        cache.insert(format!("win-handle-{handle:x}"), shape.info.clone());
    } else {
        CUSTOM_CURSOR_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            // Apps that create a cursor per frame would otherwise grow this
            // without bound; 256 distinct handles is far beyond normal use.
            if cache.len() >= 256 {
                cache.clear();
            }
            cache.insert(handle, shape.clone());
        });
    }
    Some(shape)
}

/// Composite a Windows cursor into a 32-bit top-down DIB and derive its ink
/// features. Handles colour, monochrome and masked cursors through `DrawIconEx`.
#[cfg(target_os = "windows")]
fn cursor_icon_features(
    hcursor: windows::Win32::UI::WindowsAndMessaging::HCURSOR,
    width: u32,
    height: u32,
) -> Option<CursorShapeFeatures> {
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DrawIconEx, DI_NORMAL, HICON};

    // Cursor bitmaps are small; refuse anything implausible to bound the buffer.
    if width == 0 || height == 0 || width > 256 || height > 256 {
        return None;
    }
    let (width_i32, height_i32) = (width as i32, height as i32);
    let bitmap_info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width_i32,
            // Negative height requests a top-down DIB.
            biHeight: -height_i32,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let memory_dc = unsafe { CreateCompatibleDC(None) };
    if memory_dc.is_invalid() {
        return None;
    }
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let dib = unsafe {
        CreateDIBSection(
            Some(memory_dc),
            &bitmap_info,
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )
    };
    let Ok(dib) = dib else {
        unsafe {
            let _ = DeleteDC(memory_dc);
        }
        return None;
    };
    let previous = unsafe { SelectObject(memory_dc, HGDIOBJ(dib.0)) };

    let drawn = unsafe {
        DrawIconEx(
            memory_dc,
            0,
            0,
            HICON(hcursor.0),
            width_i32,
            height_i32,
            0,
            None,
            DI_NORMAL,
        )
    };

    let features = if drawn.is_ok() && !bits.is_null() {
        let len = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        // SAFETY: `CreateDIBSection` returned a buffer of `width * height * 4`
        // bytes and it stays alive until `DeleteObject` below.
        let pixels = unsafe { std::slice::from_raw_parts(bits as *const u8, len) };
        cursor_shape_features(pixels, width, height, width as usize * 4)
    } else {
        None
    };

    unsafe {
        let _ = SelectObject(memory_dc, previous);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(memory_dc);
    }
    features
}

#[cfg(target_os = "macos")]
fn capture_cursor_shape(
    _registry: &mut std::collections::HashMap<String, CursorShapeInfo>,
    _known: &[CursorShapeInfo],
) -> Option<CapturedCursorShape> {
    macos_capture_cursor_shape().map(CapturedCursorShape::visible)
}

#[cfg(target_os = "macos")]
fn macos_capture_cursor_shape() -> Option<CursorShapeInfo> {
    use std::ffi::{c_char, c_void, CStr};
    use std::sync::OnceLock;

    #[repr(C)]
    #[derive(Copy, Clone, Debug)]
    struct NSPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Debug)]
    struct NSSize {
        width: f64,
        height: f64,
    }

    type FnMsgSendPoint = unsafe extern "C" fn(*mut c_void, *mut c_void) -> NSPoint;
    type FnMsgSendSize = unsafe extern "C" fn(*mut c_void, *mut c_void) -> NSSize;
    type FnMsgSendBool = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> bool;

    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend(receiver: *mut c_void, op: *mut c_void, ...) -> *mut c_void;
    }

    unsafe {
        let nscursor_cls = objc_getClass(c"NSCursor".as_ptr());
        if nscursor_cls.is_null() {
            return None;
        }

        let sel_current_system = sel_registerName(c"currentSystemCursor".as_ptr());
        let sel_current = sel_registerName(c"currentCursor".as_ptr());
        let mut cursor = objc_msgSend(nscursor_cls, sel_current_system);
        if cursor.is_null() {
            cursor = objc_msgSend(nscursor_cls, sel_current);
        }
        if cursor.is_null() {
            return None;
        }

        // Cache selectors and singleton cursor pointers
        struct MacosCursorPointers {
            arrow: usize,
            ibeam: usize,
            vertical_ibeam: usize,
            pointing_hand: usize,
            closed_hand: usize,
            open_hand: usize,
            crosshair: usize,
            resize_left_right: usize,
            resize_up_down: usize,
            resize_left: usize,
            resize_right: usize,
            resize_up: usize,
            resize_down: usize,
            operation_not_allowed: usize,
            disappearing_item: usize,
            contextual_menu: usize,
            drag_link: usize,
            drag_copy: usize,
        }

        static POINTERS: OnceLock<MacosCursorPointers> = OnceLock::new();
        let pointers = POINTERS.get_or_init(|| {
            let get_ptr = |sel_name: &CStr| -> usize {
                let sel = sel_registerName(sel_name.as_ptr());
                objc_msgSend(nscursor_cls, sel) as usize
            };
            // Guarded variant for class methods that do not exist on every
            // supported macOS version (e.g. IBeamCursorForVerticalLayout is
            // macOS 14+): messaging an unrecognized selector would raise an
            // Objective-C exception, so check respondsToSelector: first and
            // fall back to 0 (which never matches a live cursor address).
            let responds_sel = sel_registerName(c"respondsToSelector:".as_ptr());
            let responds: FnMsgSendBool =
                std::mem::transmute::<*const (), FnMsgSendBool>(objc_msgSend as *const ());
            let get_ptr_if_responds = |sel_name: &CStr| -> usize {
                let sel = sel_registerName(sel_name.as_ptr());
                if responds(nscursor_cls, responds_sel, sel) {
                    objc_msgSend(nscursor_cls, sel) as usize
                } else {
                    0
                }
            };
            MacosCursorPointers {
                arrow: get_ptr(c"arrowCursor"),
                ibeam: get_ptr(c"IBeamCursor"),
                vertical_ibeam: get_ptr_if_responds(c"IBeamCursorForVerticalLayout"),
                pointing_hand: get_ptr(c"pointingHandCursor"),
                closed_hand: get_ptr(c"closedHandCursor"),
                open_hand: get_ptr(c"openHandCursor"),
                crosshair: get_ptr(c"crosshairCursor"),
                resize_left_right: get_ptr(c"resizeLeftRightCursor"),
                resize_up_down: get_ptr(c"resizeUpDownCursor"),
                resize_left: get_ptr_if_responds(c"resizeLeftCursor"),
                resize_right: get_ptr_if_responds(c"resizeRightCursor"),
                resize_up: get_ptr_if_responds(c"resizeUpCursor"),
                resize_down: get_ptr_if_responds(c"resizeDownCursor"),
                operation_not_allowed: get_ptr(c"operationNotAllowedCursor"),
                disappearing_item: get_ptr(c"disappearingItemCursor"),
                contextual_menu: get_ptr_if_responds(c"contextualMenuCursor"),
                drag_link: get_ptr_if_responds(c"dragLinkCursor"),
                drag_copy: get_ptr_if_responds(c"dragCopyCursor"),
                // Only documented NSCursor class methods are probed here.
                // Undocumented/private selectors (e.g. `_helpCursor`,
                // `busyButClickableCursor`) can exist yet raise an
                // NSException when invoked — Rust cannot catch foreign
                // exceptions, so one bad probe aborts the whole process.
            }
        });

        let cursor_addr = cursor as usize;
        let kind = if cursor_addr == pointers.arrow {
            "arrow"
        } else if cursor_addr == pointers.ibeam {
            "ibeam"
        } else if cursor_addr == pointers.vertical_ibeam {
            "vertical-text"
        } else if cursor_addr == pointers.pointing_hand {
            "hand"
        } else if cursor_addr == pointers.closed_hand {
            "grabbing"
        } else if cursor_addr == pointers.open_hand {
            "grab"
        } else if cursor_addr == pointers.crosshair {
            "crosshair"
        } else if cursor_addr == pointers.resize_left_right {
            "resize-horizontal"
        } else if cursor_addr == pointers.resize_up_down {
            "resize-vertical"
        } else if cursor_addr == pointers.resize_left {
            "w-resize"
        } else if cursor_addr == pointers.resize_right {
            "e-resize"
        } else if cursor_addr == pointers.resize_up {
            "n-resize"
        } else if cursor_addr == pointers.resize_down {
            "s-resize"
        } else if cursor_addr == pointers.drag_link {
            "alias"
        } else if cursor_addr == pointers.drag_copy {
            "copy"
        } else if cursor_addr == pointers.contextual_menu {
            "context-menu"
        } else if cursor_addr == pointers.operation_not_allowed
            || cursor_addr == pointers.disappearing_item
        {
            "unavailable"
        } else {
            // Check hotSpot and image size for custom cursors
            let sel_hotspot = sel_registerName(c"hotSpot".as_ptr());
            let sel_image = sel_registerName(c"image".as_ptr());
            let sel_size = sel_registerName(c"size".as_ptr());

            let msg_send_point: FnMsgSendPoint =
                std::mem::transmute::<*const (), FnMsgSendPoint>(objc_msgSend as *const ());
            let hotspot = msg_send_point(cursor, sel_hotspot);

            let image = objc_msgSend(cursor, sel_image);
            let size = if !image.is_null() {
                let msg_send_size: FnMsgSendSize =
                    std::mem::transmute::<*const (), FnMsgSendSize>(objc_msgSend as *const ());
                msg_send_size(image, sel_size)
            } else {
                NSSize {
                    width: 32.0,
                    height: 32.0,
                }
            };

            let w = size.width.max(1.0) as u32;
            let h = size.height.max(1.0) as u32;
            let hx = hotspot.x as i32;
            let hy = hotspot.y as i32;
            let classified = classify_cursor_kind_by_geometry(w, h, hx, hy);
            return Some(CursorShapeInfo {
                shape_id: format!("macos-{w}x{h}-{hx}-{hy}-{cursor_addr}"),
                hotspot_x: hx,
                hotspot_y: hy,
                width: w,
                height: h,
                kind: classified,
            });
        };

        let sel_hotspot = sel_registerName(c"hotSpot".as_ptr());
        let msg_send_point: FnMsgSendPoint =
            std::mem::transmute::<*const (), FnMsgSendPoint>(objc_msgSend as *const ());
        let hotspot = msg_send_point(cursor, sel_hotspot);

        Some(CursorShapeInfo {
            shape_id: format!("macos-{kind}-{cursor_addr}"),
            hotspot_x: hotspot.x as i32,
            hotspot_y: hotspot.y as i32,
            width: 32,
            height: 32,
            kind: kind.into(),
        })
    }
}

#[cfg(target_os = "linux")]
fn capture_cursor_shape(
    _registry: &mut std::collections::HashMap<String, CursorShapeInfo>,
    _known: &[CursorShapeInfo],
) -> Option<CapturedCursorShape> {
    linux_capture_cursor_shape()
}

#[cfg(target_os = "linux")]
fn linux_capture_cursor_shape() -> Option<CapturedCursorShape> {
    // 1. Check active PipeWire stream metadata first (Wayland portal desktop sharing)
    if let Some(snapshot) = get_pipewire_cursor_metadata() {
        if snapshot.active
            && (snapshot.width > 0 || snapshot.hotspot_x > 0 || snapshot.hotspot_y > 0)
        {
            let width = snapshot.width.max(1);
            let height = snapshot.height.max(1);
            let hx = snapshot.hotspot_x;
            let hy = snapshot.hotspot_y;

            let kind = snapshot
                .shape_name
                .as_deref()
                .and_then(normalize_named_cursor_kind)
                // Wayland delivers no cursor name, so the captured bitmap's ink
                // distribution is the only signal available.
                .or_else(|| {
                    snapshot
                        .shape_features
                        .as_ref()
                        .and_then(classify_cursor_kind_from_features)
                })
                .unwrap_or_else(|| classify_cursor_kind_by_geometry(width, height, hx, hy));

            let shape_id = if snapshot.bitmap_hash != 0 {
                format!(
                    "pipewire-{width}x{height}-{hx}-{hy}-{:x}",
                    snapshot.bitmap_hash
                )
            } else {
                format!("pipewire-{kind}-{width}x{height}-{hx}-{hy}")
            };

            // A fully transparent bitmap means the compositor/app paints its own
            // pointer, so the overlay must not add a second one.
            let visible = snapshot
                .shape_features
                .as_ref()
                .is_none_or(|features| features.ink_ratio > 0.0);

            return Some(CapturedCursorShape {
                info: CursorShapeInfo {
                    shape_id,
                    hotspot_x: hx,
                    hotspot_y: hy,
                    width,
                    height,
                    kind,
                },
                visible,
            });
        }
    }

    // 2. Fall back to X11 XFixes query
    linux_capture_x11_cursor_shape().map(CapturedCursorShape::visible)
}

/// Shared dlopen handles for the X11+XFixes queries used by both the cursor
/// position poll and the cursor shape lookup on Linux.
#[cfg(target_os = "linux")]
mod linux_x11 {
    use std::ffi::{c_char, c_int, c_ulong, c_void};
    use std::sync::OnceLock;

    #[repr(C)]
    pub struct XFixesCursorImage {
        pub x: i16,
        pub y: i16,
        pub width: u16,
        pub height: u16,
        pub xhot: u16,
        pub yhot: u16,
        pub cursor_serial: c_ulong,
        pub pixels: *mut c_ulong,
        pub atom: c_ulong,
        pub name: *const c_char,
    }

    pub type FnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    pub type FnXCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;
    pub type FnXFree = unsafe extern "C" fn(*mut c_void) -> c_int;
    pub type FnXFixesGetCursorImage = unsafe extern "C" fn(*mut c_void) -> *mut XFixesCursorImage;

    pub struct X11Functions {
        pub open_display: FnXOpenDisplay,
        pub close_display: FnXCloseDisplay,
        pub free: FnXFree,
        pub get_cursor_image: FnXFixesGetCursorImage,
    }

    /// Lazily dlopen libX11/libXfixes and resolve the symbols we need. Returns
    /// `None` on systems without X11 libraries (pure-Wayland minimal installs)
    /// so callers degrade to the PipeWire metadata path.
    pub fn handles() -> Option<&'static X11Functions> {
        static X11: OnceLock<Option<X11Functions>> = OnceLock::new();
        X11.get_or_init(|| unsafe {
            extern "C" {
                fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
                fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
            }
            const RTLD_LAZY: c_int = 1;

            let lib_x11 = dlopen(c"libX11.so.6".as_ptr(), RTLD_LAZY);
            let lib_x11 = if lib_x11.is_null() {
                dlopen(c"libX11.so".as_ptr(), RTLD_LAZY)
            } else {
                lib_x11
            };
            if lib_x11.is_null() {
                return None;
            }

            let lib_xfixes = dlopen(c"libXfixes.so.3".as_ptr(), RTLD_LAZY);
            let lib_xfixes = if lib_xfixes.is_null() {
                dlopen(c"libXfixes.so".as_ptr(), RTLD_LAZY)
            } else {
                lib_xfixes
            };
            if lib_xfixes.is_null() {
                return None;
            }

            let sym_open = dlsym(lib_x11, c"XOpenDisplay".as_ptr());
            let sym_close = dlsym(lib_x11, c"XCloseDisplay".as_ptr());
            let sym_free = dlsym(lib_x11, c"XFree".as_ptr());
            let sym_get_cursor = dlsym(lib_xfixes, c"XFixesGetCursorImage".as_ptr());

            if sym_open.is_null()
                || sym_close.is_null()
                || sym_free.is_null()
                || sym_get_cursor.is_null()
            {
                return None;
            }

            Some(X11Functions {
                open_display: std::mem::transmute::<*mut c_void, FnXOpenDisplay>(sym_open),
                close_display: std::mem::transmute::<*mut c_void, FnXCloseDisplay>(sym_close),
                free: std::mem::transmute::<*mut c_void, FnXFree>(sym_free),
                get_cursor_image: std::mem::transmute::<*mut c_void, FnXFixesGetCursorImage>(
                    sym_get_cursor,
                ),
            })
        })
        .as_ref()
    }
}

/// Pointer position in root coordinates via `XFixesGetCursorImage` — the image
/// struct carries the hotspot's screen position, so the same query that reads
/// the shape also locates the pointer without an XQueryPointer round-trip.
#[cfg(target_os = "linux")]
fn linux_x11_cursor_position() -> Option<(i32, i32)> {
    let fns = linux_x11::handles()?;
    unsafe {
        let display = (fns.open_display)(std::ptr::null());
        if display.is_null() {
            return None;
        }
        let img_ptr = (fns.get_cursor_image)(display);
        if img_ptr.is_null() {
            (fns.close_display)(display);
            return None;
        }
        let (x, y) = ((*img_ptr).x as i32, (*img_ptr).y as i32);
        (fns.free)(img_ptr.cast());
        (fns.close_display)(display);
        Some((x, y))
    }
}

#[cfg(target_os = "linux")]
fn linux_capture_x11_cursor_shape() -> Option<CursorShapeInfo> {
    use std::ffi::{c_void, CStr};

    let fns = linux_x11::handles()?;

    unsafe {
        let display = (fns.open_display)(std::ptr::null());
        if display.is_null() {
            return None;
        }

        let img_ptr = (fns.get_cursor_image)(display);
        if img_ptr.is_null() {
            (fns.close_display)(display);
            return None;
        }

        let img = &*img_ptr;
        let width = img.width as u32;
        let height = img.height as u32;
        let hotspot_x = img.xhot as i32;
        let hotspot_y = img.yhot as i32;
        let serial = img.cursor_serial;

        let kind = if img.name.is_null() {
            classify_cursor_kind_by_geometry(width, height, hotspot_x, hotspot_y)
        } else {
            let name_str = CStr::from_ptr(img.name).to_string_lossy();
            normalize_named_cursor_kind(&name_str).unwrap_or_else(|| {
                classify_cursor_kind_by_geometry(width, height, hotspot_x, hotspot_y)
            })
        };

        (fns.free)(img_ptr as *mut c_void);
        (fns.close_display)(display);

        Some(CursorShapeInfo {
            shape_id: format!("linux-{width}x{height}-{hotspot_x}-{hotspot_y}-{serial}"),
            hotspot_x,
            hotspot_y,
            width: width.max(1),
            height: height.max(1),
            kind,
        })
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn capture_cursor_shape(
    _registry: &mut std::collections::HashMap<String, CursorShapeInfo>,
    _known: &[CursorShapeInfo],
) -> Option<CapturedCursorShape> {
    None
}

/// On Windows, identify a standard system cursor by comparing the live handle
/// against the cached handles loaded with `LoadCursorW`. This is the most
/// reliable way to classify standard cursors without parsing bitmaps.
#[cfg(target_os = "windows")]
fn system_cursor_kind_for_handle(handle: usize) -> Option<&'static str> {
    system_cursor_kinds()
        .iter()
        .find(|(system, _)| *system == handle)
        .map(|(_, kind)| *kind)
}

#[cfg(target_os = "windows")]
fn system_cursor_kinds() -> &'static [(usize, &'static str)] {
    use std::sync::OnceLock;
    use windows::Win32::UI::WindowsAndMessaging::{
        LoadCursorW, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO,
        IDC_PERSON, IDC_PIN, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE,
        IDC_UPARROW, IDC_WAIT,
    };

    static CURSORS: OnceLock<Vec<(usize, &'static str)>> = OnceLock::new();
    CURSORS.get_or_init(|| {
        // IDC_PIN/IDC_PERSON exist from Windows 8; the pen cursor (32631) has
        // no WinUser.h identifier but is part of the standard cursor scheme.
        let ids: &[(windows::core::PCWSTR, &str)] = &[
            (IDC_ARROW, "arrow"),
            (IDC_HAND, "hand"),
            (IDC_IBEAM, "ibeam"),
            (IDC_CROSS, "crosshair"),
            (IDC_WAIT, "wait"),
            (IDC_APPSTARTING, "progress"),
            (IDC_HELP, "help"),
            (IDC_SIZEALL, "move"),
            (IDC_SIZENWSE, "resize-diagonal-1"),
            (IDC_SIZENESW, "resize-diagonal-2"),
            (IDC_SIZEWE, "resize-horizontal"),
            (IDC_SIZENS, "resize-vertical"),
            (IDC_UPARROW, "up-arrow"),
            (IDC_NO, "unavailable"),
            (IDC_PIN, "pin"),
            (IDC_PERSON, "person"),
            (windows::core::PCWSTR(32631u16 as _), "pen"),
        ];
        ids.iter()
            .filter_map(|(id, kind)| {
                // SAFETY: loading a system cursor by ID is a safe Win32 call.
                unsafe { LoadCursorW(None, *id) }
                    .ok()
                    .map(|handle| (handle.0 as usize, *kind))
            })
            .collect()
    })
}

/// Geometry-based fallback for cursors that are not standard system cursors.
fn classify_cursor_kind_by_geometry(
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
) -> String {
    if width == 0 || height == 0 {
        return "arrow".into();
    }
    let center_x = width as f64 / 2.0;
    let center_y = height as f64 / 2.0;
    let distance_from_center =
        ((hotspot_x as f64 - center_x).abs()).max((hotspot_y as f64 - center_y).abs());
    let aspect = width as f64 / height as f64;
    let size = width.max(height) as i32;

    // Narrow tall cursor: I-beam text selector (typically 6-12px wide, aspect <= 0.45)
    if aspect <= 0.45 {
        return "ibeam".into();
    }
    // Very wide cursor: horizontal resize
    if aspect > 2.2 {
        return "resize-horizontal".into();
    }
    // Moderately tall cursor with centered hotspot: vertical resize with arrowheads (aspect 0.45..0.85)
    if aspect <= 0.85 && distance_from_center < 4.0 {
        return "resize-vertical".into();
    }

    // Centred hotspot: in practice this is a CAD/precision crosshair or a
    // pickbox (AutoCAD, Revit, …). Standard wait/resize/move cursors arrive via
    // the OS cursor table or the cursor's name, so a centred custom cursor is
    // far more likely to be a crosshair than an hourglass.
    if distance_from_center < 4.0 {
        return "crosshair".into();
    }

    // Hotspot in the upper-left quadrant usually indicates an arrow or hand.
    let in_upper_left = hotspot_x < (width as i32 / 2) && hotspot_y < (height as i32 / 2);
    if in_upper_left {
        let is_squareish = (width as i32 - height as i32).abs() <= 6;
        // Pointing hands have the index fingertip offset inward (typically x: 20%-45% of width)
        let is_hand_hotspot = hotspot_x >= (width as i32 / 6).max(3);
        if is_squareish && size >= 20 && is_hand_hotspot {
            return "hand".into();
        }
        return "arrow".into();
    }

    // Diagonal resize checks
    if hotspot_x < 5 && hotspot_y < 5 && (width as i32 - height as i32).abs() <= 4 {
        return "resize-diagonal-1".into();
    }
    if hotspot_x >= (width as i32 - 5) && hotspot_y < 5 && (width as i32 - height as i32).abs() <= 4
    {
        return "resize-diagonal-2".into();
    }

    "arrow".into()
}

/// Map a named cursor (Wayland `cursor-shape-v1`, XFixes, or an Xcursor theme
/// name) to a telemetry kind. Names the shared shape map does not know return
/// `None` so the caller can fall back to geometry/bitmap classification.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn normalize_named_cursor_kind(name: &str) -> Option<String> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let mapped = cursor_engine::assets::resolve_cursor_shape_id(&lower, &[]);
    if mapped == lower {
        None
    } else {
        Some(lower)
    }
}

/// Derive coarse ink-distribution features from a captured cursor bitmap.
///
/// The bitmap is expected to be 4 bytes per pixel (RGBA/BGRA/ARGB); a pixel is
/// treated as ink when any channel is non-zero, which works for both
/// premultiplied alpha and `x` formats.
pub(crate) fn cursor_shape_features(
    pixels: &[u8],
    width: u32,
    height: u32,
    stride: usize,
) -> Option<CursorShapeFeatures> {
    if width < 4 || height < 4 {
        return None;
    }
    let width = width as usize;
    let height = height as usize;
    let row_bytes = width.checked_mul(4)?;
    if stride < row_bytes {
        return None;
    }
    if pixels.len() < stride.checked_mul(height)? {
        return None;
    }

    let is_ink = |x: usize, y: usize| -> bool {
        let offset = y * stride + x * 4;
        let px = &pixels[offset..offset + 4];
        px[0] | px[1] | px[2] | px[3] != 0
    };

    // Pass 1: total ink, bounding box and centroid.
    let mut ink = 0u32;
    let (mut min_x, mut max_x) = (width, 0usize);
    let (mut min_y, mut max_y) = (height, 0usize);
    let (mut sum_x, mut sum_y) = (0u64, 0u64);
    for y in 0..height {
        for x in 0..width {
            if !is_ink(x, y) {
                continue;
            }
            ink += 1;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            sum_x += x as u64;
            sum_y += y as u64;
        }
    }

    if ink == 0 {
        return Some(CursorShapeFeatures::default());
    }

    // Pass 2: edge, corner and centre coverage relative to the ink bbox.
    let bbox_w = max_x - min_x + 1;
    let bbox_h = max_y - min_y + 1;
    let mid_x = min_x + bbox_w / 2;
    let mid_y = min_y + bbox_h / 2;
    let quarter_x0 = min_x + bbox_w / 4;
    let quarter_x1 = max_x + 1 - bbox_w / 4;
    let quarter_y0 = min_y + bbox_h / 4;
    let quarter_y1 = max_y + 1 - bbox_h / 4;

    let mut edge = [0u32; 4];
    let mut corner = [0u32; 4];
    let mut center = 0u32;
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            if !is_ink(x, y) {
                continue;
            }
            if y == min_y {
                edge[0] += 1;
            }
            if y == max_y {
                edge[1] += 1;
            }
            if x == min_x {
                edge[2] += 1;
            }
            if x == max_x {
                edge[3] += 1;
            }
            match (x < mid_x, y < mid_y) {
                (true, true) => corner[0] += 1,
                (false, true) => corner[1] += 1,
                (true, false) => corner[2] += 1,
                (false, false) => corner[3] += 1,
            }
            if x >= quarter_x0 && x < quarter_x1 && y >= quarter_y0 && y < quarter_y1 {
                center += 1;
            }
        }
    }

    let fraction = |count: u32, total: usize| count as f32 / total.max(1) as f32;
    let corner_cells = ((bbox_w / 2).max(1) * (bbox_h / 2).max(1)) as f32;
    let center_cells = ((quarter_x1 - quarter_x0).max(1) * (quarter_y1 - quarter_y0).max(1)) as f32;

    Some(CursorShapeFeatures {
        ink_ratio: ink as f32 / (width * height) as f32,
        bbox: [
            min_x as f32 / width as f32,
            min_y as f32 / height as f32,
            bbox_w as f32 / width as f32,
            bbox_h as f32 / height as f32,
        ],
        centroid: [
            sum_x as f32 / ink as f32 / width as f32,
            sum_y as f32 / ink as f32 / height as f32,
        ],
        edge: [
            fraction(edge[0], bbox_w),
            fraction(edge[1], bbox_w),
            fraction(edge[2], bbox_h),
            fraction(edge[3], bbox_h),
        ],
        corner: [
            corner[0] as f32 / corner_cells,
            corner[1] as f32 / corner_cells,
            corner[2] as f32 / corner_cells,
            corner[3] as f32 / corner_cells,
        ],
        center: center as f32 / center_cells,
    })
}

/// Classify a cursor from bitmap features. Returns `None` when the features are
/// not decisive, so the caller can fall back to the hotspot/size heuristic (and
/// ultimately to the neutral pointer).
///
/// The rules are deliberately conservative: a wrong glyph is worse than the
/// default pointer, especially on Wayland where every cursor takes this path.
/// Edge/corner/centre values are relative to the ink bounding box.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn classify_cursor_kind_from_features(features: &CursorShapeFeatures) -> Option<String> {
    if features.ink_ratio <= 0.0 {
        return None;
    }

    let bbox_w = features.bbox[2].max(1e-3);
    let bbox_h = features.bbox[3].max(1e-3);
    let aspect = bbox_w / bbox_h;
    let horizontal = (features.edge[2] + features.edge[3]) * 0.5;
    let vertical = (features.edge[0] + features.edge[1]) * 0.5;
    let [nw, ne, sw, se] = features.corner;
    let diagonal_1 = (nw + se) * 0.5;
    let diagonal_2 = (ne + sw) * 0.5;
    let all_corners = (nw + ne + sw + se) * 0.25;

    // A solid square/rect is a pickbox or selection box (CAD tools), not a
    // spinner; check it before the generic "dense glyph" rule.
    let solid_rect = features.center > 0.9 && features.edge.iter().all(|edge| *edge > 0.9);
    if solid_rect {
        return Some("crosshair".into());
    }

    // Filled glyphs (busy disc, hourglass body) cover most of the frame.
    if features.ink_ratio > 0.45 {
        return Some("wait".into());
    }

    // Everything below assumes artwork centred in its bitmap. Off-centre ink
    // is a pointer, hand or pen, which the hotspot heuristic classifies better.
    let centered =
        (features.centroid[0] - 0.5).abs() < 0.15 && (features.centroid[1] - 0.5).abs() < 0.15;
    if !centered {
        return None;
    }

    // I-beam: narrow, with serifs spanning both ends of the ink bbox.
    if aspect <= 0.6 && features.edge[0] > 0.65 && features.edge[1] > 0.65 {
        return Some("ibeam".into());
    }

    // Single-axis resizers: arrowheads span the full left+right (or top+bottom)
    // edges while the perpendicular edges are only partially covered by the
    // stem. Requiring near-full coverage keeps hands and 4-way moves out.
    if features.edge[2] > 0.8 && features.edge[3] > 0.8 && vertical < 0.8 {
        return Some("resize-horizontal".into());
    }
    if features.edge[0] > 0.8 && features.edge[1] > 0.8 && horizontal < 0.8 {
        return Some("resize-vertical".into());
    }

    // Four-way move: thick ink reaches every corner and every edge.
    if all_corners > 0.45 && horizontal > 0.25 && vertical > 0.25 {
        return Some("move".into());
    }
    if diagonal_1 > 0.45 && diagonal_2 < 0.2 {
        return Some("resize-diagonal-1".into());
    }
    if diagonal_2 > 0.45 && diagonal_1 < 0.2 {
        return Some("resize-diagonal-2".into());
    }

    // Thin arms crossing both axes, spanning the bitmap, with no corner ink.
    if horizontal > 0.05
        && vertical > 0.05
        && features.ink_ratio < 0.2
        && all_corners < 0.2
        && bbox_w > 0.6
        && bbox_h > 0.6
    {
        return Some("crosshair".into());
    }

    None
}

/// Probe the display topology at the given virtual-desktop point.
#[cfg(target_os = "windows")]
pub fn probe_cursor_topology(x: i32, y: i32) -> Option<CursorTopology> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MONITOR_DPI_TYPE};

    let pt = POINT { x, y };
    // SAFETY: MonitorFromPoint returns an HMONITOR for the given point.
    let hmonitor = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };

    if hmonitor.is_invalid() {
        return None;
    }

    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmonitor, &mut info) }.as_bool() {
        return None;
    }

    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    // GetDpiForMonitor returns 0/false on failure; we keep the default 96.
    // SAFETY: `hmonitor` is valid and the out pointers are valid u32s.
    let _ = unsafe { GetDpiForMonitor(hmonitor, MONITOR_DPI_TYPE(0), &mut dpi_x, &mut dpi_y) };

    let scale_factor = (dpi_x as f64 / 96.0).clamp(0.5, 4.0);

    Some(CursorTopology {
        display_id: format!("monitor-{:?}", hmonitor.0),
        display_bounds: CursorCaptureBounds {
            x: info.rcMonitor.left,
            y: info.rcMonitor.top,
            width: (info.rcMonitor.right - info.rcMonitor.left).max(1) as u32,
            height: (info.rcMonitor.bottom - info.rcMonitor.top).max(1) as u32,
        },
        is_primary: (info.dwFlags & 1) != 0,
        orientation: 0, // Windows does not expose rotation through this API without DXGI
        scale_factor,
        dpi_x: dpi_x as f64,
        dpi_y: dpi_y as f64,
    })
}

#[cfg(not(target_os = "windows"))]
pub fn probe_cursor_topology(_x: i32, _y: i32) -> Option<CursorTopology> {
    Some(CursorTopology {
        display_id: "default-display".into(),
        display_bounds: CursorCaptureBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        is_primary: true,
        orientation: 0,
        scale_factor: 1.0,
        dpi_x: 96.0,
        dpi_y: 96.0,
    })
}

/// Enumerate all connected display topologies. Useful for multi-monitor context
/// and for validating that the capture bounds fit inside a known display.
pub fn enumerate_topologies() -> Vec<CursorTopology> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::{LPARAM, RECT};
        use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};

        let mut topologies: Vec<CursorTopology> = Vec::new();

        unsafe extern "system" fn callback(
            hmonitor: HMONITOR,
            _hdc: HDC,
            _rect: *mut RECT,
            lparam: LPARAM,
        ) -> windows::core::BOOL {
            let topologies = &mut *(lparam.0 as *mut Vec<CursorTopology>);
            if let Some(topology) = probe_cursor_topology_from_hmonitor(hmonitor) {
                topologies.push(topology);
            }
            windows::core::BOOL(1)
        }

        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(callback),
                LPARAM(&mut topologies as *mut _ as isize),
            );
        }

        topologies
    }
    #[cfg(not(target_os = "windows"))]
    {
        vec![CursorTopology {
            display_id: "default-display".into(),
            display_bounds: CursorCaptureBounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            is_primary: true,
            orientation: 0,
            scale_factor: 1.0,
            dpi_x: 96.0,
            dpi_y: 96.0,
        }]
    }
}

#[cfg(target_os = "windows")]
unsafe fn probe_cursor_topology_from_hmonitor(
    hmonitor: windows::Win32::Graphics::Gdi::HMONITOR,
) -> Option<CursorTopology> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MONITOR_DPI_TYPE};

    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !GetMonitorInfoW(hmonitor, &mut info).as_bool() {
        return None;
    }

    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    let _ = GetDpiForMonitor(hmonitor, MONITOR_DPI_TYPE(0), &mut dpi_x, &mut dpi_y);
    let scale_factor = (dpi_x as f64 / 96.0).clamp(0.5, 4.0);

    Some(CursorTopology {
        display_id: format!("monitor-{:?}", hmonitor.0),
        display_bounds: CursorCaptureBounds {
            x: info.rcMonitor.left,
            y: info.rcMonitor.top,
            width: (info.rcMonitor.right - info.rcMonitor.left).max(1) as u32,
            height: (info.rcMonitor.bottom - info.rcMonitor.top).max(1) as u32,
        },
        is_primary: (info.dwFlags & 1) != 0,
        orientation: 0,
        scale_factor,
        dpi_x: dpi_x as f64,
        dpi_y: dpi_y as f64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinate_transform_from_bounds() {
        let bounds = CursorCaptureBounds {
            x: 100,
            y: 50,
            width: 1920,
            height: 1080,
        };
        let dpi = CursorDpiScale { x: 1.5, y: 1.5 };
        let transform = CursorCoordinateTransform::from_bounds(&bounds, 1920, 1080, &dpi);
        assert!((transform.a00 - 1.5).abs() < f64::EPSILON);
        assert!((transform.b0 - (-150.0)).abs() < 0.001);
        assert_eq!(transform.apply(100, 50), (0.0, 0.0));
    }

    #[test]
    fn coordinate_transform_maps_capture_bounds_to_encoded_dimensions() {
        let bounds = CursorCaptureBounds {
            x: -100,
            y: 50,
            width: 3840,
            height: 2160,
        };
        let transform =
            CursorCoordinateTransform::from_bounds(&bounds, 1920, 1080, &CursorDpiScale::default());

        assert_eq!(transform.apply(-100, 50), (0.0, 0.0));
        assert!((transform.apply(3_740, 2_210).0 - 1_920.0).abs() < 0.001);
        assert!((transform.apply(3_740, 2_210).1 - 1_080.0).abs() < 0.001);
    }

    #[test]
    fn button_event_derivation() {
        let mut previous = CursorButtonState::default();
        let current = CursorButtonState {
            left: true,
            ..Default::default()
        };
        assert_eq!(derive_button_event(&previous, &current), "left-down");

        previous = current;
        let current = CursorButtonState {
            left: true,
            ..Default::default()
        };
        assert_eq!(derive_button_event(&previous, &current), "left-held");

        previous = current;
        let current = CursorButtonState::default();
        assert_eq!(derive_button_event(&previous, &current), "left-up");
    }

    #[test]
    fn v1_to_v2_migration_preserves_coordinates() {
        let v1 = CursorTelemetryFileV1 {
            schema_version: 1,
            asset_id: "cursor-events:rec".into(),
            recording_id: "rec".into(),
            source_width: 1920,
            source_height: 1080,
            capture_bounds: Some(CursorCaptureBounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }),
            dpi_scale: Some(CursorDpiScale { x: 1.0, y: 1.0 }),
            timebase: None,
            sample_rate_hz: 60,
            events: vec![
                CursorTelemetryEventV1 {
                    t_ms: 0,
                    x: 100.0,
                    y: 200.0,
                    clicked: false,
                    button: "none".into(),
                    button_event: "none".into(),
                    visible: true,
                },
                CursorTelemetryEventV1 {
                    t_ms: 16,
                    x: 120.0,
                    y: 220.0,
                    clicked: true,
                    button: "left".into(),
                    button_event: "down".into(),
                    visible: true,
                },
            ],
        };

        let v2 = migrate_v1_to_v2(v1);
        assert_eq!(v2.metadata.schema_version, V2_SCHEMA_VERSION);
        assert_eq!(v2.events.len(), 2);
        assert_eq!(v2.events[0].raw_x, 100);
        assert_eq!(v2.events[0].source_x, 100.0);
        assert_eq!(v2.events[1].button_event, "left-down");
        assert!(v2.events[1].buttons.left);
    }

    #[test]
    fn binary_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut metadata = CursorTelemetryMetadata::new(
            "rec".into(),
            1920,
            1080,
            CursorCaptureBounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        );
        metadata.shapes.push(CursorShapeInfo {
            shape_id: "arrow".into(),
            hotspot_x: 0,
            hotspot_y: 0,
            width: 32,
            height: 32,
            kind: "arrow".into(),
        });

        let events = vec![
            CursorTelemetryEventV2 {
                t_ms: 0,
                raw_x: 100,
                raw_y: 200,
                source_x: 100.0,
                source_y: 200.0,
                buttons: CursorButtonState::default(),
                button_event: "none".into(),
                visible: true,
                shape_id: "arrow".into(),
                shape_changed: false,
            },
            CursorTelemetryEventV2 {
                t_ms: 16,
                raw_x: 120,
                raw_y: 220,
                source_x: 120.0,
                source_y: 220.0,
                buttons: CursorButtonState {
                    left: true,
                    ..Default::default()
                },
                button_event: "left-down".into(),
                visible: true,
                shape_id: "arrow".into(),
                shape_changed: false,
            },
        ];

        let telemetry = CursorTelemetryFileV2 { metadata, events };
        let written = write_v2_telemetry(dir.path(), &telemetry).expect("write");
        assert_eq!(written.event_count, 2);
        assert!(!written.index.is_empty());

        let read = read_v2_telemetry(dir.path()).expect("read");
        assert_eq!(read.events.len(), 2);
        assert_eq!(read.events[1].button_event, "left-down");
        assert!((read.events[1].source_y - 220.0).abs() < 0.01);
    }

    #[test]
    fn shift_clock_moves_events_and_drops_pre_video_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let metadata = CursorTelemetryMetadata::new(
            "rec".into(),
            1920,
            1080,
            CursorCaptureBounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        );
        let event = |t_ms: u64| CursorTelemetryEventV2 {
            t_ms,
            raw_x: 100,
            raw_y: 200,
            source_x: 100.0,
            source_y: 200.0,
            buttons: CursorButtonState::default(),
            button_event: "none".into(),
            visible: true,
            shape_id: "arrow".into(),
            shape_changed: false,
        };
        let telemetry = CursorTelemetryFileV2 {
            metadata,
            events: vec![event(100), event(400), event(900)],
        };
        write_v2_telemetry(dir.path(), &telemetry).expect("write");

        shift_telemetry_clock(dir.path(), 400).expect("shift");

        let shifted = read_v2_telemetry(dir.path()).expect("read");
        assert_eq!(
            shifted
                .events
                .iter()
                .map(|event| event.t_ms)
                .collect::<Vec<_>>(),
            vec![0, 500]
        );
        assert_eq!(shifted.metadata.event_count, 2);
        assert!(shifted.metadata.index.iter().all(|entry| entry.t_ms <= 500));

        // A zero shift is a no-op and must not touch the files.
        shift_telemetry_clock(dir.path(), 0).expect("zero shift");
        let reread = read_v2_telemetry(dir.path()).expect("reread");
        assert_eq!(reread.events.len(), 2);
    }

    #[test]
    fn shift_clock_preserves_prior_segments_when_aligning_a_later_segment() {
        let dir = tempfile::tempdir().expect("tempdir");
        let metadata = CursorTelemetryMetadata::new(
            "rec".into(),
            1920,
            1080,
            CursorCaptureBounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        );
        let event = |t_ms: u64| CursorTelemetryEventV2 {
            t_ms,
            raw_x: 100,
            raw_y: 200,
            source_x: 100.0,
            source_y: 200.0,
            buttons: CursorButtonState::default(),
            button_event: "none".into(),
            visible: true,
            shape_id: "arrow".into(),
            shape_changed: false,
        };
        write_v2_telemetry(
            dir.path(),
            &CursorTelemetryFileV2 {
                metadata,
                events: vec![
                    event(100),
                    event(900),
                    event(1_400),
                    event(1_900),
                    event(2_300),
                ],
            },
        )
        .expect("write");

        align_telemetry_segment(dir.path(), 1_000, 500, 400).expect("align later segment");

        let shifted = read_v2_telemetry(dir.path()).expect("read");
        assert_eq!(
            shifted
                .events
                .iter()
                .map(|event| event.t_ms)
                .collect::<Vec<_>>(),
            vec![100, 900, 1_000, 1_500]
        );
    }

    #[test]
    fn v1_json_read_and_migration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let v1 = CursorTelemetryFileV1 {
            schema_version: 1,
            asset_id: "".into(),
            recording_id: "rec".into(),
            source_width: 100,
            source_height: 80,
            capture_bounds: None,
            dpi_scale: None,
            timebase: None,
            sample_rate_hz: 60,
            events: vec![CursorTelemetryEventV1 {
                t_ms: 0,
                x: 10.0,
                y: 20.0,
                clicked: false,
                button: "none".into(),
                button_event: "none".into(),
                visible: true,
            }],
        };
        std::fs::write(
            dir.path().join("cursor_telemetry.json"),
            serde_json::to_string(&v1).unwrap(),
        )
        .unwrap();

        let v2 = read_any_telemetry(dir.path()).expect("read");
        assert_eq!(v2.metadata.schema_version, V2_SCHEMA_VERSION);
        assert_eq!(v2.events.len(), 1);
        assert_eq!(v2.events[0].raw_x, 10);
    }

    #[test]
    fn geometry_classification() {
        assert_eq!(classify_cursor_kind_by_geometry(10, 32, 5, 16), "ibeam");
        assert_eq!(
            classify_cursor_kind_by_geometry(32, 12, 16, 6),
            "resize-horizontal"
        );
        assert_eq!(
            classify_cursor_kind_by_geometry(20, 32, 10, 16),
            "resize-vertical"
        );
        // Centred custom cursors are treated as precision crosshairs/pickboxes
        // (CAD apps); standard wait cursors are identified by handle/name.
        assert_eq!(
            classify_cursor_kind_by_geometry(32, 32, 16, 16),
            "crosshair"
        );
        assert_eq!(classify_cursor_kind_by_geometry(18, 18, 9, 9), "crosshair");
        assert_eq!(classify_cursor_kind_by_geometry(32, 32, 10, 2), "hand");
        assert_eq!(classify_cursor_kind_by_geometry(32, 32, 1, 1), "arrow");
        assert_eq!(
            classify_cursor_kind_by_geometry(32, 32, 30, 2),
            "resize-diagonal-2"
        );
    }

    #[test]
    fn named_cursor_kinds_use_the_shared_shape_map() {
        assert_eq!(
            normalize_named_cursor_kind("Pointer").as_deref(),
            Some("pointer")
        );
        assert_eq!(
            normalize_named_cursor_kind(" col-resize ").as_deref(),
            Some("col-resize")
        );
        assert_eq!(
            normalize_named_cursor_kind("h_double_arrow").as_deref(),
            Some("h_double_arrow")
        );
        assert_eq!(
            normalize_named_cursor_kind("pencil").as_deref(),
            Some("pencil")
        );
        assert_eq!(
            normalize_named_cursor_kind("center_ptr").as_deref(),
            Some("center_ptr")
        );
        assert_eq!(normalize_named_cursor_kind("some-app-cursor"), None);
        assert_eq!(normalize_named_cursor_kind("   "), None);
    }

    fn ink_bitmap(width: usize, height: usize, ink: impl Fn(usize, usize) -> bool) -> Vec<u8> {
        let mut pixels = vec![0u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                if ink(x, y) {
                    let offset = (y * width + x) * 4;
                    pixels[offset + 3] = 255;
                }
            }
        }
        pixels
    }

    #[test]
    fn bitmap_features_identify_an_ibeam() {
        // Serifs at the top/bottom plus a central stem.
        let pixels = ink_bitmap(24, 24, |x, y| {
            let serif = (y == 2 || y == 21) && (7..=17).contains(&x);
            let stem = (11..=13).contains(&x) && (2..=21).contains(&y);
            serif || stem
        });
        let features = cursor_shape_features(&pixels, 24, 24, 24 * 4).expect("features");
        assert!(features.ink_ratio > 0.0);
        assert!(features.bbox[2] < 0.6);
        assert_eq!(
            classify_cursor_kind_from_features(&features).as_deref(),
            Some("ibeam")
        );
    }

    #[test]
    fn bitmap_features_identify_a_horizontal_resize() {
        let pixels = ink_bitmap(24, 24, |x, y| {
            let left_head = x <= 6 && (6..=17).contains(&y);
            let right_head = x >= 17 && (6..=17).contains(&y);
            let shaft = (11..=12).contains(&y);
            left_head || right_head || shaft
        });
        let features = cursor_shape_features(&pixels, 24, 24, 24 * 4).expect("features");
        assert_eq!(
            classify_cursor_kind_from_features(&features).as_deref(),
            Some("resize-horizontal")
        );
    }

    #[test]
    fn bitmap_features_identify_a_crosshair() {
        let pixels = ink_bitmap(24, 24, |x, y| (x == 11 || x == 12) || (y == 11 || y == 12));
        let features = cursor_shape_features(&pixels, 24, 24, 24 * 4).expect("features");
        assert_eq!(
            classify_cursor_kind_from_features(&features).as_deref(),
            Some("crosshair")
        );
    }

    #[test]
    fn bitmap_features_leave_off_centre_pointers_undecided() {
        // An arrow occupies the top-left of its bitmap with a diagonal body.
        let pixels = ink_bitmap(24, 24, |x, y| y <= x + 2 && x <= 12 && y <= 18);
        let features = cursor_shape_features(&pixels, 24, 24, 24 * 4).expect("features");
        assert_eq!(classify_cursor_kind_from_features(&features), None);
    }

    #[test]
    fn bitmap_features_identify_a_solid_pickbox() {
        // A filled square fills its bounds on every edge and the centre.
        let solid = CursorShapeFeatures {
            ink_ratio: 0.8,
            bbox: [0.1, 0.1, 0.8, 0.8],
            centroid: [0.5, 0.5],
            edge: [1.0, 1.0, 1.0, 1.0],
            corner: [1.0, 1.0, 1.0, 1.0],
            center: 1.0,
        };
        assert_eq!(
            classify_cursor_kind_from_features(&solid).as_deref(),
            Some("crosshair")
        );
    }

    #[test]
    fn feature_classifier_is_conservative() {
        let empty = CursorShapeFeatures::default();
        assert_eq!(classify_cursor_kind_from_features(&empty), None);

        let filled = CursorShapeFeatures {
            ink_ratio: 0.6,
            ..Default::default()
        };
        assert_eq!(
            classify_cursor_kind_from_features(&filled).as_deref(),
            Some("wait")
        );

        // A hand-like blob is centred and dense but has no dominant axis.
        let hand = CursorShapeFeatures {
            ink_ratio: 0.3,
            bbox: [0.15, 0.1, 0.7, 0.8],
            centroid: [0.5, 0.55],
            edge: [0.35, 0.9, 0.5, 0.5],
            corner: [0.25, 0.25, 0.55, 0.55],
            center: 0.6,
        };
        assert_eq!(classify_cursor_kind_from_features(&hand), None);
    }

    #[test]
    fn pipewire_cursor_metadata() {
        // 1. Buffer too small returns None
        assert_eq!(parse_pipewire_spa_meta_cursor(&[0u8; 10]), None);

        // 2. Build synthetic SPA_META_Cursor buffer
        let mut buffer = vec![0u8; std::mem::size_of::<SpaMetaCursor>() + 64];
        let meta = SpaMetaCursor {
            id: 1,
            flags: 0,
            x: 250,
            y: 400,
            hotspot_x: 3,
            hotspot_y: 3,
            width: 24,
            height: 24,
            offset: 0,
        };
        unsafe {
            std::ptr::copy_nonoverlapping(
                &meta as *const SpaMetaCursor as *const u8,
                buffer.as_mut_ptr(),
                std::mem::size_of::<SpaMetaCursor>(),
            );
        }

        let parsed = parse_pipewire_spa_meta_cursor(&buffer).expect("valid parse");
        assert!(parsed.active);
        assert_eq!(parsed.x, 250);
        assert_eq!(parsed.y, 400);
        assert_eq!(parsed.hotspot_x, 3);
        assert_eq!(parsed.hotspot_y, 3);
        assert_eq!(parsed.width, 24);
        assert_eq!(parsed.height, 24);

        // 3. Test state registry update and retrieval
        clear_pipewire_cursor_metadata();
        assert_eq!(get_pipewire_cursor_metadata(), None);

        update_pipewire_cursor_metadata(parsed);
        let retrieved = get_pipewire_cursor_metadata().expect("retrieved");
        assert_eq!(retrieved.x, 250);
        assert_eq!(retrieved.y, 400);
        assert_eq!(
            retrieved.cursor_mode,
            Some(crate::capture::linux_portal::PortalCursorMode::Metadata)
        );

        // Verify geometry classification works directly with PipeWire stream dimensions
        assert_eq!(
            classify_cursor_kind_by_geometry(
                retrieved.width,
                retrieved.height,
                retrieved.hotspot_x,
                retrieved.hotspot_y
            ),
            "arrow"
        );

        clear_pipewire_cursor_metadata();
        assert_eq!(get_pipewire_cursor_metadata(), None);
    }

    fn checkpoint_event(t_ms: u64) -> CursorTelemetryEventV2 {
        CursorTelemetryEventV2 {
            t_ms,
            raw_x: (t_ms % 500) as i32,
            raw_y: (t_ms % 300) as i32,
            source_x: (t_ms % 500) as f64,
            source_y: (t_ms % 300) as f64,
            buttons: CursorButtonState::default(),
            button_event: "none".into(),
            visible: true,
            shape_id: "arrow".into(),
            shape_changed: false,
        }
    }

    fn checkpoint_metadata() -> CursorTelemetryMetadata {
        let mut metadata = CursorTelemetryMetadata::new(
            "rec".into(),
            1920,
            1080,
            CursorCaptureBounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        );
        metadata.shapes.push(CursorShapeInfo {
            shape_id: "arrow".into(),
            hotspot_x: 0,
            hotspot_y: 0,
            width: 32,
            height: 32,
            kind: "arrow".into(),
        });
        metadata
    }

    #[test]
    fn incremental_writer_matches_full_write_output() {
        let incremental_dir = tempfile::tempdir().expect("tempdir");
        let full_dir = tempfile::tempdir().expect("tempdir");

        let metadata = checkpoint_metadata();
        let events: Vec<CursorTelemetryEventV2> =
            (0..5).map(|i| checkpoint_event(i * 16)).collect();

        // Two checkpoints (3 + 2 events) then the final flush.
        let event_path = metadata.event_path(incremental_dir.path());
        let mut writer = IncrementalTelemetryWriter::create(&event_path).expect("create writer");
        checkpoint_v2_telemetry(
            &mut writer,
            incremental_dir.path(),
            &metadata,
            &events[..3],
            false,
            false,
        )
        .expect("checkpoint 1");
        checkpoint_v2_telemetry(
            &mut writer,
            incremental_dir.path(),
            &metadata,
            &events,
            true,
            true,
        )
        .expect("checkpoint 2");
        drop(writer);

        // Reference: one full write of the same events.
        let telemetry = CursorTelemetryFileV2 {
            metadata,
            events: events.clone(),
        };
        write_v2_telemetry(full_dir.path(), &telemetry).expect("full write");

        let incremental_bytes = std::fs::read(&event_path).expect("incremental file");
        let full_bytes =
            std::fs::read(full_dir.path().join("cursor_events.bin")).expect("full file");
        assert_eq!(
            incremental_bytes, full_bytes,
            "incremental event file must be byte-identical to a full write"
        );

        let decoded = read_v2_telemetry(incremental_dir.path()).expect("decode");
        assert_eq!(decoded.events, events);
        assert_eq!(decoded.metadata.event_count, events.len() as u64);
        assert!(!decoded.metadata.index.is_empty());
    }

    #[test]
    fn reader_ignores_torn_trailing_record_past_committed_count() {
        let dir = tempfile::tempdir().expect("tempdir");
        let metadata = checkpoint_metadata();
        let events: Vec<CursorTelemetryEventV2> =
            (0..4).map(|i| checkpoint_event(i * 16)).collect();
        write_v2_telemetry(
            dir.path(),
            &CursorTelemetryFileV2 {
                metadata: metadata.clone(),
                events: events.clone(),
            },
        )
        .expect("write");

        // Simulate a crash mid-checkpoint: the header count stays at 2 while a
        // torn partial record follows two committed ones.
        let event_path = metadata.event_path(dir.path());
        let mut bytes = std::fs::read(&event_path).expect("read event file");
        bytes[8..16].copy_from_slice(&2u64.to_le_bytes());
        bytes.truncate(16 + 3 * EVENT_RECORD_SIZE + 7); // record 3 torn mid-write
        std::fs::write(&event_path, &bytes).expect("tamper");

        let decoded = read_v2_telemetry(dir.path()).expect("decode torn file");
        assert_eq!(
            decoded.events.len(),
            2,
            "reader must stop at the committed header count"
        );
        assert_eq!(decoded.events, events[..2].to_vec());
    }

    #[test]
    fn checkpoints_append_only_new_records() {
        let dir = tempfile::tempdir().expect("tempdir");
        let metadata = checkpoint_metadata();
        let event_path = metadata.event_path(dir.path());
        let mut writer = IncrementalTelemetryWriter::create(&event_path).expect("create");

        let header_len = (V2_EVENT_MAGIC.len() + 4 + 8) as u64;
        let first: Vec<CursorTelemetryEventV2> =
            (0..10).map(|i| checkpoint_event(i * 16)).collect();
        checkpoint_v2_telemetry(&mut writer, dir.path(), &metadata, &first, false, false)
            .expect("cp1");
        let len_after_first = std::fs::metadata(&event_path).unwrap().len();
        assert_eq!(
            len_after_first,
            header_len + 10 * EVENT_RECORD_SIZE as u64,
            "first checkpoint must write exactly the new records"
        );

        let second: Vec<CursorTelemetryEventV2> =
            (10..13).map(|i| checkpoint_event(i * 16)).collect();
        let mut all = first.clone();
        all.extend(second.iter().cloned());
        checkpoint_v2_telemetry(&mut writer, dir.path(), &metadata, &all, true, true).expect("cp2");
        let len_after_second = std::fs::metadata(&event_path).unwrap().len();
        assert_eq!(
            len_after_second - len_after_first,
            3 * EVENT_RECORD_SIZE as u64,
            "checkpoint growth must be proportional to new events only"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_cursor_bitmap_yields_ink_features() {
        use windows::Win32::UI::WindowsAndMessaging::{LoadCursorW, IDC_ARROW};

        let arrow = unsafe { LoadCursorW(None, IDC_ARROW) }.expect("arrow cursor");
        let features = cursor_icon_features(arrow, 32, 32).expect("arrow bitmap features");
        assert!(
            features.ink_ratio > 0.0,
            "arrow cursor must contain ink pixels"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_blank_cursor_is_detected() {
        use windows::Win32::UI::WindowsAndMessaging::{CreateCursor, DestroyCursor};

        // A fully transparent monochrome cursor (AND mask all ones, XOR all
        // zeroes) models the blank cursor AutoCAD sets while it paints its own
        // crosshair.
        let width = 16usize;
        let height = 16usize;
        let row_bytes = width / 8;
        let and_mask = vec![0xFFu8; row_bytes * height];
        let xor_mask = vec![0u8; row_bytes * height];
        let cursor = unsafe {
            CreateCursor(
                None,
                0,
                0,
                width as i32,
                height as i32,
                and_mask.as_ptr().cast(),
                xor_mask.as_ptr().cast(),
            )
        }
        .expect("blank cursor");

        let features =
            cursor_icon_features(cursor, width as u32, height as u32).expect("blank features");
        assert_eq!(features.ink_ratio, 0.0);
        assert_eq!(classify_cursor_kind_from_features(&features), None);

        unsafe {
            let _ = DestroyCursor(cursor);
        }
    }
}
