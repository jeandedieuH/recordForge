//! Native Windows WASAPI capture for microphone and system-audio tracks.
//!
//! System audio is captured from a render endpoint with the WASAPI loopback
//! stream flag. Microphones use the normal WASAPI capture direction. Both
//! paths write independent WAV assets using the requested sample format so
//! FFmpeg never needs a DirectShow audio device or a virtual Stereo Mix device.

use crate::capture::traits::{AudioCaptureTiming, TimelineAnchor};
use crate::errors::Result;
#[cfg(any(windows, test))]
use std::fs::OpenOptions;
#[cfg(any(windows, test))]
use std::io::BufWriter;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(any(windows, test))]
use std::sync::mpsc::Receiver;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::wav::{
    align_wav_to_duration, finalize_wav, write_wav_header, AudioSampleFormat, DEFAULT_CHANNELS,
    DEFAULT_SAMPLE_RATE,
};
#[cfg(any(windows, test))]
use super::wav::{append_silence_until, frames_for_duration, loopback_packet_start_frames};

#[cfg(windows)]
use wasapi::{
    deinitialize, initialize_mta, Device, DeviceEnumerator, Direction, SampleType, StreamMode,
    WaveFormat,
};

#[cfg(windows)]
const AUDIO_BUFFER_DURATION_HNS: i64 = 2_000_000;
#[cfg(windows)]
const AUDIO_EVENT_TIMEOUT_MS: u32 = 100;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(any(windows, test))]
const WRITER_CHANNEL_CAPACITY: usize = 256;
#[cfg(any(windows, test))]
const RECYCLE_CHANNEL_CAPACITY: usize = 64;
#[cfg(any(windows, test))]
const WAV_BUF_WRITER_BYTES: usize = 256 * 1024;
#[cfg(any(windows, test))]
const WAV_PERIODIC_FLUSH_BYTES: u64 = 192_000;

pub type WasapiSampleFormat = AudioSampleFormat;

#[cfg(windows)]
trait WasapiSampleTypeExt {
    fn wasapi_sample_type(self) -> SampleType;
}

#[cfg(windows)]
impl WasapiSampleTypeExt for AudioSampleFormat {
    fn wasapi_sample_type(self) -> SampleType {
        match self {
            Self::Pcm16 => SampleType::Int,
            Self::Float32 => SampleType::Float,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WasapiDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_loopback: bool,
}

/// Enumerate active WASAPI capture endpoints and render endpoints that can be
/// used for loopback. Render endpoints are exposed as system-audio choices.
pub fn enumerate_wasapi_devices() -> Result<Vec<WasapiDeviceInfo>> {
    #[cfg(windows)]
    {
        let worker = thread::Builder::new()
            .name("recordforge-wasapi-enumeration".into())
            .spawn(enumerate_windows_devices)
            .map_err(|error| {
                crate::errors::InternalError::Capture(format!(
                    "start WASAPI device enumeration: {error}"
                ))
            })?;

        worker.join().map_err(|_| {
            crate::errors::InternalError::Capture(
                "WASAPI device enumeration thread panicked".into(),
            )
        })?
    }

    #[cfg(not(windows))]
    {
        tracing::warn!("WASAPI device enumeration is only implemented on Windows");
        Ok(Vec::new())
    }
}

#[cfg(windows)]
fn enumerate_windows_devices() -> Result<Vec<WasapiDeviceInfo>> {
    if let Err(error) = initialize_mta().ok() {
        return Err(crate::errors::InternalError::Capture(format!(
            "initialize WASAPI COM: {error}"
        ))
        .into());
    }

    let result = enumerate_windows_devices_inner();
    deinitialize();
    result
}

#[cfg(windows)]
fn enumerate_windows_devices_inner() -> Result<Vec<WasapiDeviceInfo>> {
    let enumerator = DeviceEnumerator::new().map_err(|error| {
        crate::errors::InternalError::Capture(format!("create WASAPI device enumerator: {error}"))
    })?;

    let default_capture_id = enumerator
        .get_default_device(&Direction::Capture)
        .ok()
        .and_then(|device| device.get_id().ok());
    let default_render_id = enumerator
        .get_default_device(&Direction::Render)
        .ok()
        .and_then(|device| device.get_id().ok());

    let capture_devices = enumerator
        .get_device_collection(&Direction::Capture)
        .map_err(|error| {
            crate::errors::InternalError::Capture(format!(
                "enumerate WASAPI capture endpoints: {error}"
            ))
        })?;
    let render_devices = enumerator
        .get_device_collection(&Direction::Render)
        .map_err(|error| {
            crate::errors::InternalError::Capture(format!(
                "enumerate WASAPI render endpoints: {error}"
            ))
        })?;

    let mut devices = Vec::new();
    for device_result in &capture_devices {
        let device = device_result.map_err(|error| {
            crate::errors::InternalError::Capture(format!("read WASAPI capture endpoint: {error}"))
        })?;
        let id = device.get_id().map_err(|error| {
            crate::errors::InternalError::Capture(format!(
                "read WASAPI capture endpoint id: {error}"
            ))
        })?;
        let name = device
            .get_friendlyname()
            .ok()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "Microphone".into());

        devices.push(WasapiDeviceInfo {
            is_default: default_capture_id.as_deref() == Some(id.as_str()),
            id,
            name,
            is_loopback: false,
        });
    }

    for device_result in &render_devices {
        let device = device_result.map_err(|error| {
            crate::errors::InternalError::Capture(format!("read WASAPI render endpoint: {error}"))
        })?;
        let id = device.get_id().map_err(|error| {
            crate::errors::InternalError::Capture(format!(
                "read WASAPI render endpoint id: {error}"
            ))
        })?;
        let friendly_name = device
            .get_friendlyname()
            .ok()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "Default output".into());

        devices.push(WasapiDeviceInfo {
            is_default: default_render_id.as_deref() == Some(id.as_str()),
            id,
            name: format!("System Audio (WASAPI Loopback) - {friendly_name}"),
            is_loopback: true,
        });
    }

    tracing::info!(
        count = devices.len(),
        "enumerated native WASAPI audio devices"
    );
    Ok(devices)
}

/// The direction used to open the endpoint. Render endpoints become loopback
/// capture clients while capture endpoints remain ordinary microphone inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WasapiCaptureKind {
    Microphone,
    SystemLoopback,
}

#[derive(Debug, Clone)]
pub struct WasapiCaptureOptions {
    pub device_id: Option<String>,
    pub kind: WasapiCaptureKind,
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: WasapiSampleFormat,
    pub output_path: PathBuf,
    pub timeline_origin: Instant,
    pub timeline_origin_qpc_100ns: Option<u64>,
}

impl WasapiCaptureOptions {
    pub fn microphone(device_id: Option<String>, output_path: PathBuf) -> Self {
        Self {
            device_id,
            kind: WasapiCaptureKind::Microphone,
            sample_rate: DEFAULT_SAMPLE_RATE,
            channels: DEFAULT_CHANNELS,
            // Request integer PCM for the microphone. This keeps the capture
            // path in the format used by the Windows recording endpoint and
            // avoids a driver-specific float conversion before encoding.
            sample_format: WasapiSampleFormat::Pcm16,
            output_path,
            timeline_origin: Instant::now(),
            timeline_origin_qpc_100ns: None,
        }
    }

    pub fn system_loopback(device_id: Option<String>, output_path: PathBuf) -> Self {
        Self {
            device_id,
            kind: WasapiCaptureKind::SystemLoopback,
            sample_rate: DEFAULT_SAMPLE_RATE,
            channels: DEFAULT_CHANNELS,
            sample_format: WasapiSampleFormat::Pcm16,
            output_path,
            timeline_origin: Instant::now(),
            timeline_origin_qpc_100ns: None,
        }
    }

    /// Set the common video-origin clock used to timestamp this audio track.
    pub fn with_timeline_origin(mut self, timeline_origin: Instant) -> Self {
        self.timeline_origin = timeline_origin;
        self.timeline_origin_qpc_100ns = None;
        self
    }

    pub fn with_timeline_anchor(mut self, timeline_origin: TimelineAnchor) -> Self {
        self.timeline_origin = timeline_origin.instant;
        self.timeline_origin_qpc_100ns = timeline_origin.qpc_100ns;
        self
    }
}

#[derive(Debug, Clone, Copy)]
struct WasapiWorkerResult {
    bytes_written: u64,
    timing: Option<AudioCaptureTiming>,
}

/// A running audio capture worker writing one independent WAV track.
#[derive(Debug)]
pub struct WasapiCaptureSession {
    output_path: PathBuf,
    started_at: Instant,
    sample_rate: u32,
    channels: u16,
    sample_format: WasapiSampleFormat,
    stop_requested: Arc<AtomicBool>,
    /// Peak amplitude since the last `level()` read as `f32` bits, shared
    /// with the UI meter. The worker `fetch_max`es per packet; the read
    /// `swap`s it back to 0 — allocation-free and lock-free on both ends.
    level_bits: Arc<AtomicU32>,
    worker: Option<JoinHandle<std::result::Result<WasapiWorkerResult, String>>>,
    timing: Option<AudioCaptureTiming>,
}

impl WasapiCaptureSession {
    pub fn start(options: WasapiCaptureOptions) -> Result<Self> {
        if options.sample_rate == 0 || options.channels == 0 {
            return Err(crate::errors::InternalError::Capture(
                "Audio sample rate and channel count must be positive".into(),
            )
            .into());
        }

        if let Some(parent) = options.output_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                crate::errors::InternalError::Storage(format!(
                    "create audio output directory: {error}"
                ))
            })?;
        }

        let output_path = options.output_path.clone();
        let sample_rate = options.sample_rate;
        let channels = options.channels;
        let sample_format = options.sample_format;
        let stop_requested = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_requested);
        let level_bits = Arc::new(AtomicU32::new(0f32.to_bits()));
        #[cfg(windows)]
        let worker_level = Arc::clone(&level_bits);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);

        #[cfg(windows)]
        let worker = thread::Builder::new()
            .name(format!(
                "recordforge-wasapi-{}",
                match options.kind {
                    WasapiCaptureKind::Microphone => "microphone",
                    WasapiCaptureKind::SystemLoopback => "system-loopback",
                }
            ))
            .spawn(move || capture_worker(options, worker_stop, ready_tx, worker_level))
            .map_err(|error| {
                crate::errors::InternalError::Capture(format!(
                    "start WASAPI capture worker: {error}"
                ))
            })?;

        #[cfg(not(windows))]
        let worker = thread::Builder::new()
            .name(format!(
                "recordforge-audio-{}",
                match options.kind {
                    WasapiCaptureKind::Microphone => "microphone",
                    WasapiCaptureKind::SystemLoopback => "system-loopback",
                }
            ))
            .spawn(move || cross_platform_capture_worker(options, worker_stop, ready_tx))
            .map_err(|error| {
                crate::errors::InternalError::Capture(format!(
                    "start audio capture worker: {error}"
                ))
            })?;

        let started_at = match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(started_at)) => started_at,
            Ok(Err(error)) => {
                let _ = worker.join();
                return Err(crate::errors::InternalError::Capture(error).into());
            }
            Err(RecvTimeoutError::Timeout) => {
                stop_requested.store(true, Ordering::Release);
                let _ = worker.join();
                return Err(crate::errors::InternalError::Capture(
                    "Audio capture did not start within five seconds".into(),
                )
                .into());
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                return Err(crate::errors::InternalError::Capture(
                    "Audio capture worker exited before startup".into(),
                )
                .into());
            }
        };

        tracing::info!(path = %output_path.display(), "started audio capture");
        Ok(Self {
            output_path,
            started_at,
            sample_rate,
            channels,
            sample_format,
            stop_requested,
            level_bits,
            worker: Some(worker),
            timing: None,
        })
    }

    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    pub fn started_at(&self) -> Instant {
        self.started_at
    }

    pub fn timing(&self) -> Option<AudioCaptureTiming> {
        self.timing
    }

    /// Signal the capture worker thread to stop reading audio samples immediately,
    /// without blocking to join the thread yet.
    pub fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::Release);
    }

    /// Stop the worker, patch the WAV sizes, and return the number of audio
    /// payload bytes written.
    pub fn stop(&mut self) -> Result<u64> {
        let Some(worker) = self.worker.take() else {
            return Ok(0);
        };
        self.stop_requested.store(true, Ordering::Release);
        let result = worker.join().map_err(|_| {
            crate::errors::InternalError::Capture("Audio capture worker panicked".into())
        })?;
        let result = result.map_err(crate::errors::InternalError::Capture)?;
        self.timing = result.timing;
        Ok(result.bytes_written)
    }

    /// Make the finalized track exactly as long as the segment's video clock.
    /// This removes tail samples captured while FFmpeg flushes and adds silence
    /// when a driver stopped returning packets before the video ended.
    pub fn align_to_duration(&self, duration: Duration) -> Result<u64> {
        self.align_to_timeline(Duration::ZERO, duration)
    }

    /// Align the track to the segment's rendered video timeline. `head_trim`
    /// removes the startup window before the first captured video frame (where
    /// the worker wrote leading silence); `duration` is the video stream's
    /// actual length, and the track is padded or trimmed to match it.
    pub fn align_to_timeline(&self, head_trim: Duration, duration: Duration) -> Result<u64> {
        align_wav_to_duration(
            &self.output_path,
            self.sample_rate,
            self.channels,
            self.sample_format,
            head_trim,
            duration,
        )
        .map_err(|error| {
            crate::errors::InternalError::Capture(format!("align audio track: {error}")).into()
        })
    }
}

impl super::super::traits::AudioTrack for WasapiCaptureSession {
    fn started_at(&self) -> Instant {
        self.started_at()
    }

    fn request_stop(&self) {
        self.request_stop();
    }

    fn stop(&mut self) -> Result<u64> {
        self.stop()
    }

    fn timing(&self) -> Option<AudioCaptureTiming> {
        self.timing()
    }

    fn level(&self) -> Option<f32> {
        // Level metering is a WASAPI-only feature for now; the
        // CoreAudio/Linux paths keep the trait's `None` default.
        if cfg!(windows) {
            Some(f32::from_bits(self.level_bits.swap(0, Ordering::Relaxed)))
        } else {
            None
        }
    }

    fn align_to_timeline(&self, head_trim: Duration, duration: Duration) -> Result<u64> {
        self.align_to_timeline(head_trim, duration)
    }

    fn output_path(&self) -> &Path {
        self.output_path()
    }
}

impl Drop for WasapiCaptureSession {
    fn drop(&mut self) {
        if self.worker.is_some() {
            if let Err(error) = self.stop() {
                tracing::warn!(error = ?error, path = %self.output_path.display(), "failed to stop audio capture during cleanup");
            }
        }
    }
}

#[cfg(not(windows))]
fn cross_platform_capture_worker(
    options: WasapiCaptureOptions,
    stop_requested: Arc<AtomicBool>,
    ready_tx: SyncSender<std::result::Result<Instant, String>>,
) -> std::result::Result<WasapiWorkerResult, String> {
    let mut file = match std::fs::File::create(&options.output_path) {
        Ok(f) => f,
        Err(e) => {
            let err = format!("create audio file {}: {e}", options.output_path.display());
            let _ = ready_tx.send(Err(err.clone()));
            return Err(err);
        }
    };

    if let Err(e) = write_wav_header(
        &mut file,
        options.sample_rate,
        options.channels,
        options.sample_format,
    ) {
        let err = format!("write wav header: {e}");
        let _ = ready_tx.send(Err(err.clone()));
        return Err(err);
    }

    let started_at = Instant::now();
    let _ = ready_tx.send(Ok(started_at));

    let frame_size = options.channels as usize * options.sample_format.bytes_per_sample() as usize;
    let chunk_frames = (options.sample_rate / 100).max(1) as usize;
    let chunk_bytes = chunk_frames * frame_size;
    let silence_buffer = vec![0u8; chunk_bytes];
    let mut total_bytes: u64 = 0;

    while !stop_requested.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
        if file.write_all(&silence_buffer).is_ok() {
            total_bytes += chunk_bytes as u64;
        }
    }

    let bytes_written =
        finalize_wav(&mut file, total_bytes).map_err(|error| format!("finalize WAV: {error}"))?;
    Ok(WasapiWorkerResult {
        bytes_written,
        timing: None,
    })
}

/// Resolve a persisted endpoint id to a live device by scanning the active
/// device collection. `DeviceEnumerator::get_device` is avoided on purpose: in
/// wasapi 0.23.0 it builds the `PCWSTR` from a temporary `HSTRING` that is
/// dropped before `IMMDeviceEnumerator::GetDevice` runs, so the lookup reads
/// freed memory and returns a dead endpoint object — `GetState` reports
/// `NotPresent`, `GetDataFlow` reports `Render` for every device, and
/// `Activate` fails with `E_FILE_NOT_FOUND`. Devices obtained from
/// `IMMDeviceCollection` are fully usable, and matching by `get_id()` gives the
/// same endpoint `GetDevice` was meant to open.
#[cfg(windows)]
fn resolve_endpoint_by_id(
    enumerator: &DeviceEnumerator,
    direction: &Direction,
    device_id: &str,
) -> std::result::Result<Option<Device>, String> {
    let collection = enumerator
        .get_device_collection(direction)
        .map_err(|error| error.to_string())?;
    for device_result in &collection {
        let device = device_result.map_err(|error| error.to_string())?;
        if device.get_id().map_err(|error| error.to_string())? == device_id {
            return Ok(Some(device));
        }
    }
    Ok(None)
}

#[cfg(windows)]
struct AudioThreadPriorityGuard {
    previous_priority: i32,
    applied: bool,
}

#[cfg(windows)]
impl AudioThreadPriorityGuard {
    fn elevate() -> Self {
        use windows::Win32::System::Threading::{
            GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
        };
        const THREAD_PRIORITY_ERROR_RETURN: i32 = i32::MAX;

        unsafe {
            let thread = GetCurrentThread();
            let previous_priority = GetThreadPriority(thread);
            if previous_priority == THREAD_PRIORITY_ERROR_RETURN {
                return Self {
                    previous_priority: 0,
                    applied: false,
                };
            }
            let applied = SetThreadPriority(thread, THREAD_PRIORITY_HIGHEST).is_ok();
            Self {
                previous_priority,
                applied,
            }
        }
    }
}

#[cfg(windows)]
impl Drop for AudioThreadPriorityGuard {
    fn drop(&mut self) {
        if self.applied {
            use windows::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY,
            };

            unsafe {
                let _ =
                    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY(self.previous_priority));
            }
        }
    }
}

#[cfg(any(windows, test))]
struct AsyncWavWriter {
    data_tx: Option<SyncSender<Vec<u8>>>,
    recycle_rx: Receiver<Vec<u8>>,
    handle: Option<JoinHandle<std::result::Result<std::fs::File, String>>>,
}

#[cfg(any(windows, test))]
impl AsyncWavWriter {
    fn spawn(file: std::fs::File, thread_name: &str) -> std::result::Result<Self, String> {
        let (data_tx, data_rx) = mpsc::sync_channel::<Vec<u8>>(WRITER_CHANNEL_CAPACITY);
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(RECYCLE_CHANNEL_CAPACITY);

        let handle = thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                let mut writer = BufWriter::with_capacity(WAV_BUF_WRITER_BYTES, file);
                let mut unflushed_bytes: u64 = 0;

                while let Ok(mut chunk) = data_rx.recv() {
                    if !chunk.is_empty() {
                        if let Err(error) = writer.write_all(&chunk) {
                            return Err(format!("write WASAPI audio packet: {error}"));
                        }
                        unflushed_bytes = unflushed_bytes.saturating_add(chunk.len() as u64);
                        if unflushed_bytes >= WAV_PERIODIC_FLUSH_BYTES {
                            let _ = writer.flush();
                            unflushed_bytes = 0;
                        }
                    }
                    chunk.clear();
                    let _ = recycle_tx.try_send(chunk);
                }

                writer
                    .flush()
                    .map_err(|error| format!("flush WASAPI WAV: {error}"))?;
                writer
                    .into_inner()
                    .map_err(|error| format!("recover WASAPI WAV file: {}", error.error()))
            })
            .map_err(|error| format!("spawn WASAPI WAV writer: {error}"))?;

        Ok(Self {
            data_tx: Some(data_tx),
            recycle_rx,
            handle: Some(handle),
        })
    }

    fn take_buffer(&self, len: usize) -> Vec<u8> {
        let mut buf = self.recycle_rx.try_recv().unwrap_or_default();
        buf.resize(len, 0);
        buf
    }

    fn write_chunk(&self, buf: Vec<u8>) -> std::result::Result<(), String> {
        let Some(tx) = self.data_tx.as_ref() else {
            return Err("WASAPI WAV writer closed".into());
        };
        tx.send(buf)
            .map_err(|_| "WASAPI WAV writer stopped unexpectedly".into())
    }

    fn send_silence_frames(
        &self,
        data_bytes: &mut u64,
        target_frames: u64,
        block_align: usize,
    ) -> std::result::Result<(), String> {
        if block_align == 0 {
            return Err("WAV block alignment must be positive".into());
        }
        let current_frames = *data_bytes / block_align as u64;
        let mut remaining_frames = target_frames.saturating_sub(current_frames);
        while remaining_frames > 0 {
            let frames = remaining_frames.min(super::wav::SILENCE_CHUNK_FRAMES as u64) as usize;
            let bytes = frames
                .checked_mul(block_align)
                .ok_or_else(|| "WAV silence payload size overflow".to_string())?;
            let mut buf = self.take_buffer(bytes);
            buf.fill(0);
            self.write_chunk(buf)?;
            *data_bytes = data_bytes
                .checked_add(bytes as u64)
                .ok_or_else(|| "WAV payload size overflow".to_string())?;
            remaining_frames -= frames as u64;
        }
        Ok(())
    }

    fn finish(mut self) -> std::result::Result<std::fs::File, String> {
        self.data_tx.take();
        let handle = self
            .handle
            .take()
            .ok_or_else(|| "WASAPI WAV writer handle missing".to_string())?;
        handle
            .join()
            .map_err(|_| "WASAPI WAV writer thread panicked".to_string())?
    }
}

/// Compute how many silence frames to insert when a microphone packet arrives
/// with `DATA_DISCONTINUITY` and valid QPC timestamps. Small jitter (< 20 ms)
/// yields `Some(0)`; implausible gaps (> 5 s) or regressions yield `None` so
/// the caller marks the discontinuity unrecoverable.
#[cfg(any(windows, test))]
fn mic_discontinuity_silence_frames(
    expected_qpc_100ns: Option<u64>,
    packet_qpc_100ns: u64,
    sample_rate: u32,
) -> Option<u64> {
    const MIN_FILL_GAP_HNS: u64 = 200_000; // 20 ms
    const MAX_FILL_GAP_HNS: u64 = 50_000_000; // 5 s

    if sample_rate == 0 {
        return None;
    }
    let expected = expected_qpc_100ns?;
    let gap_hns = packet_qpc_100ns.checked_sub(expected)?;
    if gap_hns < MIN_FILL_GAP_HNS {
        return Some(0);
    }
    if gap_hns > MAX_FILL_GAP_HNS {
        return None;
    }
    let frames = u128::from(gap_hns).saturating_mul(u128::from(sample_rate)) / 10_000_000;
    u64::try_from(frames).ok()
}

#[cfg(windows)]
fn capture_worker(
    options: WasapiCaptureOptions,
    stop_requested: Arc<AtomicBool>,
    ready_tx: SyncSender<std::result::Result<Instant, String>>,
    level_bits: Arc<AtomicU32>,
) -> std::result::Result<WasapiWorkerResult, String> {
    if let Err(error) = initialize_mta().ok() {
        return signal_start_error(&ready_tx, format!("initialize WASAPI COM: {error}"));
    }

    let result = capture_worker_inner(options, stop_requested, ready_tx, level_bits);
    deinitialize();
    result
}

/// Peak absolute amplitude of a PCM buffer normalized to 0..1 — the meter
/// level reported for the most recent capture buffer. `chunks_exact` keeps
/// the scan free of allocation and per-sample bounds checks.
#[cfg(windows)]
fn peak_amplitude(pcm: &[u8], format: AudioSampleFormat) -> f32 {
    match format {
        AudioSampleFormat::Pcm16 => pcm
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| i16::from_le_bytes(*bytes) as i32)
            .map(i32::unsigned_abs)
            .max()
            .map(|peak| (peak as f32 / i16::MAX as f32).min(1.0))
            .unwrap_or(0.0),
        AudioSampleFormat::Float32 => pcm
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes).abs())
            .fold(0.0f32, f32::max)
            .min(1.0),
    }
}

#[cfg(windows)]
fn capture_worker_inner(
    options: WasapiCaptureOptions,
    stop_requested: Arc<AtomicBool>,
    ready_tx: SyncSender<std::result::Result<Instant, String>>,
    level_bits: Arc<AtomicU32>,
) -> std::result::Result<WasapiWorkerResult, String> {
    let _priority_guard = AudioThreadPriorityGuard::elevate();
    let enumerator = DeviceEnumerator::new().map_err(|error| error.to_string());
    let enumerator = match enumerator {
        Ok(enumerator) => enumerator,
        Err(error) => {
            return signal_start_error(&ready_tx, format!("create WASAPI enumerator: {error}"))
        }
    };

    let endpoint_direction = match options.kind {
        WasapiCaptureKind::Microphone => Direction::Capture,
        WasapiCaptureKind::SystemLoopback => Direction::Render,
    };
    let device = match options.device_id.as_deref() {
        Some(device_id)
            if device_id != "default"
                && device_id != "system-loopback"
                && !device_id.trim().is_empty() =>
        {
            match resolve_endpoint_by_id(&enumerator, &endpoint_direction, device_id) {
                Ok(Some(dev)) => Ok(dev),
                Ok(None) => {
                    tracing::warn!(
                        device_id,
                        "saved WASAPI endpoint is no longer present; falling back to default device"
                    );
                    enumerator
                        .get_default_device(&endpoint_direction)
                        .map_err(|error| error.to_string())
                }
                Err(err) => {
                    tracing::warn!(
                        %err,
                        device_id,
                        "failed to open specific WASAPI endpoint; falling back to default device"
                    );
                    enumerator
                        .get_default_device(&endpoint_direction)
                        .map_err(|error| error.to_string())
                }
            }
        }
        _ => enumerator
            .get_default_device(&endpoint_direction)
            .map_err(|error| error.to_string()),
    };
    let device = match device {
        Ok(device) if device.get_direction() == endpoint_direction => device,
        Ok(_) => {
            tracing::warn!(
                "selected WASAPI endpoint direction mismatch; falling back to default device"
            );
            match enumerator.get_default_device(&endpoint_direction) {
                Ok(default_dev) => default_dev,
                Err(err) => {
                    return signal_start_error(
                        &ready_tx,
                        format!("open default WASAPI {} endpoint: {err}", endpoint_direction),
                    );
                }
            }
        }
        Err(error) => {
            return signal_start_error(
                &ready_tx,
                format!("open WASAPI {} endpoint: {error}", endpoint_direction),
            )
        }
    };

    let mut audio_client = match device.get_iaudioclient() {
        Ok(client) => client,
        Err(error) => {
            return signal_start_error(&ready_tx, format!("create WASAPI audio client: {error}"))
        }
    };
    let format = WaveFormat::new(
        usize::from(options.sample_format.bits_per_sample()),
        usize::from(options.sample_format.bits_per_sample()),
        &options.sample_format.wasapi_sample_type(),
        options.sample_rate as usize,
        options.channels as usize,
        None,
    );
    let block_align = format.get_blockalign() as usize;
    if block_align == 0 {
        return signal_start_error(
            &ready_tx,
            "WASAPI returned an invalid block alignment".into(),
        );
    }

    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: AUDIO_BUFFER_DURATION_HNS,
    };
    if let Err(error) = audio_client.initialize_client(&format, &Direction::Capture, &mode) {
        return signal_start_error(
            &ready_tx,
            format!("initialize WASAPI capture stream: {error}"),
        );
    }
    let capture_event = match audio_client.set_get_eventhandle() {
        Ok(handle) => handle,
        Err(error) => {
            return signal_start_error(&ready_tx, format!("create WASAPI capture event: {error}"))
        }
    };
    let capture_client = match audio_client.get_audiocaptureclient() {
        Ok(client) => client,
        Err(error) => {
            return signal_start_error(&ready_tx, format!("get WASAPI capture buffer: {error}"))
        }
    };

    let mut file = match OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&options.output_path)
    {
        Ok(file) => file,
        Err(error) => {
            return signal_start_error(
                &ready_tx,
                format!(
                    "open WASAPI WAV output {}: {error}",
                    options.output_path.display()
                ),
            )
        }
    };
    if let Err(error) = write_wav_header(
        &mut file,
        options.sample_rate,
        options.channels,
        options.sample_format,
    ) {
        return signal_start_error(&ready_tx, format!("write WASAPI WAV header: {error}"));
    }

    if let Err(error) = audio_client.start_stream() {
        return signal_start_error(&ready_tx, format!("start WASAPI capture stream: {error}"));
    }

    let capture_started_at = Instant::now();
    let stream_offset_frames = frames_for_duration(
        capture_started_at.saturating_duration_since(options.timeline_origin),
        options.sample_rate,
    );
    if ready_tx.send(Ok(capture_started_at)).is_err() {
        let _ = audio_client.stop_stream();
        return Err("WASAPI capture startup acknowledgement was dropped".into());
    }

    let mut data_bytes = 0u64;
    if let Err(error) = append_silence_until(
        &mut file,
        &mut data_bytes,
        stream_offset_frames,
        block_align,
    ) {
        let _ = audio_client.stop_stream();
        let _ = finalize_wav(&mut file, data_bytes);
        return Err(format!("write WASAPI startup silence: {error}"));
    }
    let writer_name = match options.kind {
        WasapiCaptureKind::Microphone => "recordforge-wasapi-writer-mic",
        WasapiCaptureKind::SystemLoopback => "recordforge-wasapi-writer-sys",
    };
    let wav_writer = match AsyncWavWriter::spawn(file, writer_name) {
        Ok(writer) => writer,
        Err(error) => {
            let _ = audio_client.stop_stream();
            return Err(error);
        }
    };
    let mut data_frames = data_bytes / block_align as u64;
    let is_system_loopback = options.kind == WasapiCaptureKind::SystemLoopback;
    let mut captured_frames = 0u64;
    let mut first_packet_qpc_100ns = None;
    let mut last_packet_qpc_100ns = None;
    let mut last_packet_frames = 0u32;
    let mut expected_next_qpc_100ns = None;
    let mut timestamp_errors = 0u32;
    let mut discontinuities = 0u32;

    let capture_result = 'capture: loop {
        if stop_requested.load(Ordering::Acquire) {
            break Ok(());
        }

        match capture_event.wait_for_event(AUDIO_EVENT_TIMEOUT_MS) {
            Ok(()) | Err(wasapi::WasapiError::EventTimeout) => {}
            Err(error) => break Err(format!("wait for WASAPI capture event: {error}")),
        }

        loop {
            if stop_requested.load(Ordering::Acquire) {
                break 'capture Ok(());
            }

            let packet_frames = match capture_client.get_next_packet_size() {
                Ok(Some(frames)) if frames > 0 => frames,
                Ok(_) => break,
                Err(error) => break 'capture Err(format!("read WASAPI packet size: {error}")),
            };

            let capacity = match (packet_frames as usize).checked_mul(block_align) {
                Some(capacity) => capacity,
                None => break 'capture Err("WASAPI packet buffer size overflow".into()),
            };
            let mut packet = wav_writer.take_buffer(capacity);
            let (frames_read, buffer_info) = match capture_client.read_from_device(&mut packet) {
                Ok(result) => result,
                Err(error) => break 'capture Err(format!("read WASAPI audio packet: {error}")),
            };
            let timestamp_valid =
                !(buffer_info.flags.timestamp_error || buffer_info.timestamp == 0);
            if !timestamp_valid {
                timestamp_errors = timestamp_errors.saturating_add(1);
            } else {
                first_packet_qpc_100ns.get_or_insert(buffer_info.timestamp);
                last_packet_qpc_100ns = Some(buffer_info.timestamp);
                last_packet_frames = frames_read;
            }
            if buffer_info.flags.data_discontinuity && captured_frames > 0 {
                if is_system_loopback || !timestamp_valid {
                    discontinuities = discontinuities.saturating_add(1);
                } else if let Some(missing_frames) = mic_discontinuity_silence_frames(
                    expected_next_qpc_100ns,
                    buffer_info.timestamp,
                    options.sample_rate,
                ) {
                    if missing_frames > 0 {
                        if let Err(error) = wav_writer.send_silence_frames(
                            &mut data_bytes,
                            data_frames.saturating_add(missing_frames),
                            block_align,
                        ) {
                            break 'capture Err(error);
                        }
                        captured_frames = captured_frames.saturating_add(missing_frames);
                        data_frames = data_bytes / block_align as u64;
                        tracing::warn!(
                            missing_frames,
                            "filled WASAPI microphone discontinuity gap with silence"
                        );
                    }
                } else {
                    discontinuities = discontinuities.saturating_add(1);
                }
            }

            // Loopback can stop delivering packets while the output endpoint is
            // silent. Restore that missing interval from a bounded device
            // position/wall-clock estimate, but never trim packets: microphone
            // positions can jitter and removing those samples creates artifacts.
            if is_system_loopback {
                let elapsed_frames =
                    frames_for_duration(capture_started_at.elapsed(), options.sample_rate);
                let packet_start_frames = loopback_packet_start_frames(
                    stream_offset_frames,
                    buffer_info.index,
                    elapsed_frames,
                    data_frames,
                    options.sample_rate,
                );
                if packet_start_frames > data_frames {
                    if let Err(error) = wav_writer.send_silence_frames(
                        &mut data_bytes,
                        packet_start_frames,
                        block_align,
                    ) {
                        break 'capture Err(error);
                    }
                }
            }

            let payload_len = match (frames_read as usize).checked_mul(block_align) {
                Some(payload_len) => payload_len,
                None => break 'capture Err("WASAPI audio payload size overflow".into()),
            };
            if buffer_info.flags.silent {
                packet[..payload_len].fill(0);
            }
            // Meter level accumulates the peak ACROSS packets since the last
            // read: the UI samples ~8x slower than packets arrive, so a
            // last-packet store would drop ~90% of the signal and under-read.
            // `fetch_max` on the f32 bits is exact — non-negative floats
            // order identically as bits and `peak_amplitude` never yields
            // NaN.
            level_bits.fetch_max(
                peak_amplitude(&packet[..payload_len], options.sample_format).to_bits(),
                Ordering::Relaxed,
            );
            packet.truncate(payload_len);
            if let Err(error) = wav_writer.write_chunk(packet) {
                break 'capture Err(error);
            }
            let written_bytes = payload_len as u64;
            data_bytes = match data_bytes.checked_add(written_bytes) {
                Some(data_bytes) => data_bytes,
                None => break 'capture Err("WASAPI WAV payload size overflow".into()),
            };
            captured_frames = captured_frames.saturating_add(u64::from(frames_read));
            data_frames = data_bytes / block_align as u64;
            if timestamp_valid && frames_read > 0 {
                let packet_duration_hns = u128::from(frames_read)
                    .saturating_mul(10_000_000)
                    .checked_div(u128::from(options.sample_rate))
                    .unwrap_or(0) as u64;
                expected_next_qpc_100ns =
                    Some(buffer_info.timestamp.saturating_add(packet_duration_hns));
            }

            if buffer_info.flags.data_discontinuity {
                tracing::debug!(
                    path = %options.output_path.display(),
                    packet_index = buffer_info.index,
                    "WASAPI reported an audio data discontinuity"
                );
            }
        }
    };

    let writer_result = wav_writer.finish();
    let stop_result = audio_client
        .stop_stream()
        .map_err(|error| format!("stop WASAPI capture stream: {error}"));
    let mut file = match writer_result {
        Ok(file) => file,
        Err(writer_error) => {
            return Err(capture_result.err().unwrap_or(writer_error));
        }
    };
    if let Err(error) = capture_result {
        let _ = finalize_wav(&mut file, data_bytes);
        return Err(error);
    }
    if let Err(error) = stop_result {
        let _ = finalize_wav(&mut file, data_bytes);
        return Err(error);
    }

    let bytes_written = finalize_wav(&mut file, data_bytes)
        .map_err(|error| format!("finalize WASAPI WAV: {error}"))?;
    let timing = if is_system_loopback {
        None
    } else {
        options
            .timeline_origin_qpc_100ns
            .zip(first_packet_qpc_100ns)
            .zip(last_packet_qpc_100ns)
            .map(
                |((timeline_origin_qpc_100ns, first_packet_qpc_100ns), last_packet_qpc_100ns)| {
                    AudioCaptureTiming {
                        sample_rate: options.sample_rate,
                        synthetic_leading_frames: stream_offset_frames,
                        captured_frames,
                        timeline_origin_qpc_100ns,
                        first_packet_qpc_100ns,
                        last_packet_qpc_100ns,
                        last_packet_frames,
                        timestamp_errors,
                        discontinuities,
                    }
                },
            )
    };

    Ok(WasapiWorkerResult {
        bytes_written,
        timing,
    })
}

#[cfg(windows)]
fn signal_start_error(
    ready_tx: &SyncSender<std::result::Result<Instant, String>>,
    error: String,
) -> std::result::Result<WasapiWorkerResult, String> {
    let _ = ready_tx.send(Err(error.clone()));
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::audio::wav::{repair_wav_header_if_needed, WAV_HEADER_SIZE};
    use std::io::{Read, Seek, SeekFrom};

    #[test]
    fn repairs_unfinalized_wav_header() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join("unfinalized.wav");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .expect("open temporary WAV");

        write_wav_header(&mut file, 48000, 2, WasapiSampleFormat::Pcm16).expect("write header");
        // Simulate writing 1000 bytes of PCM audio without calling finalize_wav
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(&vec![0x7fu8; 1000]).unwrap();
        file.flush().unwrap();
        drop(file);

        let repaired_len = repair_wav_header_if_needed(&path).expect("repair header");
        assert_eq!(repaired_len, 1044);

        let mut read_file = std::fs::File::open(&path).unwrap();
        let mut header = [0u8; 44];
        read_file.read_exact(&mut header).unwrap();

        let riff_size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        let data_size = u32::from_le_bytes([header[40], header[41], header[42], header[43]]);
        assert_eq!(data_size, 1000);
        assert_eq!(riff_size, 1036);
    }

    #[test]
    fn uses_a_plausible_loopback_device_position() {
        assert_eq!(loopback_packet_start_frames(100, 500, 450, 100, 1_000), 600);
    }

    #[test]
    fn loopback_packet_position_preserves_idle_leading_silence() {
        let sample_rate = 100;
        let block_align = 2;
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join("loopback-offset.wav");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .expect("open temporary WAV");
        write_wav_header(&mut file, sample_rate, 1, WasapiSampleFormat::Pcm16)
            .expect("write WAV header");

        let stream_offset_frames = frames_for_duration(Duration::from_secs(1), sample_rate);
        // A broken loopback position must not cause an unbounded silence write.
        let packet_index = u64::MAX;
        let elapsed_frames = frames_for_duration(Duration::from_secs(2), sample_rate);
        let packet_start_frames = loopback_packet_start_frames(
            stream_offset_frames,
            packet_index,
            elapsed_frames,
            stream_offset_frames,
            sample_rate,
        );
        assert_eq!(
            packet_start_frames,
            frames_for_duration(Duration::from_secs(3), sample_rate)
        );
        let mut data_bytes = 0;
        append_silence_until(
            &mut file,
            &mut data_bytes,
            stream_offset_frames,
            block_align,
        )
        .expect("write startup silence");
        append_silence_until(&mut file, &mut data_bytes, packet_start_frames, block_align)
            .expect("write idle loopback silence");
        file.write_all(&[1u8; 2]).expect("write audio packet");
        data_bytes += block_align as u64;
        finalize_wav(&mut file, data_bytes).expect("finalize WAV");

        file.seek(SeekFrom::Start(WAV_HEADER_SIZE))
            .expect("seek to data");
        let mut payload = vec![0u8; (packet_start_frames as usize + 1) * block_align];
        file.read_exact(&mut payload).expect("read WAV payload");

        let packet_offset = packet_start_frames as usize * block_align;
        assert!(payload[..packet_offset].iter().all(|byte| *byte == 0));
        assert_eq!(
            &payload[packet_offset..packet_offset + block_align],
            &[1u8; 2]
        );
    }

    #[test]
    fn aligns_wav_payload_to_video_duration() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join("aligned.wav");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .expect("open temporary WAV");
        write_wav_header(&mut file, 100, 1, WasapiSampleFormat::Pcm16).expect("write WAV header");
        file.write_all(&[1u8; 2 * 300]).expect("write audio frames");
        finalize_wav(&mut file, 2 * 300).expect("finalize WAV");
        drop(file);

        align_wav_to_duration(
            &path,
            100,
            1,
            WasapiSampleFormat::Pcm16,
            Duration::ZERO,
            Duration::from_secs(1),
        )
        .expect("align WAV to video duration");

        let metadata = std::fs::metadata(&path).expect("read aligned WAV metadata");
        assert_eq!(metadata.len(), WAV_HEADER_SIZE + 100 * 2);
    }

    #[test]
    fn aligns_wav_head_trim_to_video_startup_gap() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join("head-trimmed.wav");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .expect("open temporary WAV");
        write_wav_header(&mut file, 100, 1, WasapiSampleFormat::Pcm16).expect("write WAV header");
        // 1.5 seconds: [0, 0.5) is startup silence, then a marker frame followed
        // by content. Trimming the startup window must keep the marker at
        // position zero and pad the tail out to the 2-second video length.
        file.write_all(&[0u8; 2 * 50])
            .expect("write startup silence");
        file.write_all(&[7u8; 2]).expect("write marker frame");
        file.write_all(&[1u8; 2 * 99]).expect("write audio frames");
        finalize_wav(&mut file, 2 * 150).expect("finalize WAV");
        drop(file);

        align_wav_to_duration(
            &path,
            100,
            1,
            WasapiSampleFormat::Pcm16,
            Duration::from_millis(500),
            Duration::from_secs(2),
        )
        .expect("align WAV with head trim");

        let mut file = OpenOptions::new()
            .read(true)
            .open(&path)
            .expect("reopen trimmed WAV");
        let metadata = file.metadata().expect("read trimmed WAV metadata");
        assert_eq!(metadata.len(), WAV_HEADER_SIZE + 2 * 200);
        file.seek(SeekFrom::Start(WAV_HEADER_SIZE))
            .expect("seek to data");
        let mut first = [0u8; 2];
        file.read_exact(&mut first).expect("read first frame");
        assert_eq!(first, [7u8; 2]);
        file.seek(SeekFrom::Start(WAV_HEADER_SIZE + 2 * 199))
            .expect("seek to last frame");
        let mut tail = [0u8; 2];
        file.read_exact(&mut tail).expect("read padded silence");
        assert_eq!(tail, [0u8; 2]);
    }

    #[test]
    fn pads_idle_capture_to_video_duration() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join("idle.wav");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .expect("open temporary WAV");
        write_wav_header(&mut file, 100, 1, WasapiSampleFormat::Pcm16).expect("write WAV header");
        file.write_all(&[1u8; 2]).expect("write one audio frame");
        finalize_wav(&mut file, 2).expect("finalize WAV");
        drop(file);

        align_wav_to_duration(
            &path,
            100,
            1,
            WasapiSampleFormat::Pcm16,
            Duration::ZERO,
            Duration::from_secs(1),
        )
        .expect("pad idle capture to video duration");

        let mut file = OpenOptions::new()
            .read(true)
            .open(&path)
            .expect("reopen padded WAV");
        file.seek(SeekFrom::Start(WAV_HEADER_SIZE + 2))
            .expect("seek past audio frame");
        let mut tail = vec![0u8; 99 * 2];
        file.read_exact(&mut tail).expect("read padded silence");
        assert!(tail.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn uses_pcm16_microphone_and_loopback_defaults() {
        let microphone = WasapiCaptureOptions::microphone(None, PathBuf::from("mic.wav"));
        let system = WasapiCaptureOptions::system_loopback(None, PathBuf::from("system.wav"));

        assert_eq!(microphone.channels, DEFAULT_CHANNELS);
        assert_eq!(system.channels, DEFAULT_CHANNELS);
        assert_eq!(microphone.sample_format, WasapiSampleFormat::Pcm16);
        assert_eq!(system.sample_format, WasapiSampleFormat::Pcm16);
        assert_eq!(microphone.sample_rate, DEFAULT_SAMPLE_RATE);
        assert_eq!(system.sample_rate, DEFAULT_SAMPLE_RATE);
    }

    #[test]
    fn microphone_capture_does_not_default_to_float_samples() {
        let microphone = WasapiCaptureOptions::microphone(None, PathBuf::from("mic.wav"));
        let debug = format!("{microphone:?}");

        assert!(debug.contains("sample_format: Pcm16"));
    }

    #[test]
    fn writes_a_pcm16_stereo_wav_header() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join("audio.wav");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)
            .expect("open temporary WAV");

        write_wav_header(
            &mut file,
            DEFAULT_SAMPLE_RATE,
            DEFAULT_CHANNELS,
            WasapiSampleFormat::Pcm16,
        )
        .expect("write WAV header");
        file.write_all(&[0u8; 4]).expect("write one audio frame");
        finalize_wav(&mut file, 4).expect("finalize WAV");

        file.seek(SeekFrom::Start(0)).expect("rewind WAV");
        let mut header = [0u8; 44];
        file.read_exact(&mut header).expect("read WAV header");

        assert_eq!(&header[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(header[4..8].try_into().unwrap()), 40);
        assert_eq!(&header[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes(header[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(header[22..24].try_into().unwrap()), 2);
        assert_eq!(
            u32::from_le_bytes(header[24..28].try_into().unwrap()),
            48_000
        );
        assert_eq!(
            u32::from_le_bytes(header[28..32].try_into().unwrap()),
            192_000
        );
        assert_eq!(u16::from_le_bytes(header[32..34].try_into().unwrap()), 4);
        assert_eq!(u16::from_le_bytes(header[34..36].try_into().unwrap()), 16);
        assert_eq!(&header[36..40], b"data");
        assert_eq!(u32::from_le_bytes(header[40..44].try_into().unwrap()), 4);
    }

    #[test]
    fn writes_a_float32_wav_header() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join("mic.wav");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)
            .expect("open temporary WAV");

        write_wav_header(
            &mut file,
            DEFAULT_SAMPLE_RATE,
            DEFAULT_CHANNELS,
            WasapiSampleFormat::Float32,
        )
        .expect("write WAV header");
        file.write_all(&[0u8; 8]).expect("write one audio frame");
        finalize_wav(&mut file, 8).expect("finalize WAV");

        file.seek(SeekFrom::Start(0)).expect("rewind WAV");
        let mut header = [0u8; 44];
        file.read_exact(&mut header).expect("read WAV header");

        assert_eq!(u16::from_le_bytes(header[20..22].try_into().unwrap()), 3);
        assert_eq!(u16::from_le_bytes(header[22..24].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(header[32..34].try_into().unwrap()), 8);
        assert_eq!(u16::from_le_bytes(header[34..36].try_into().unwrap()), 32);
    }

    #[test]
    fn pads_loopback_silence_before_and_after_audio_packet() {
        let sample_rate = 100;
        let block_align = 2;
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join("loopback.wav");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)
            .expect("open temporary WAV");
        write_wav_header(&mut file, sample_rate, 1, WasapiSampleFormat::Pcm16)
            .expect("write WAV header");

        let mut data_bytes = 0;
        let first_packet_frame = frames_for_duration(Duration::from_secs(2), sample_rate);
        append_silence_until(&mut file, &mut data_bytes, first_packet_frame, block_align)
            .expect("write leading silence");
        file.write_all(&[1u8; 2]).expect("write audio packet");
        data_bytes += block_align as u64;

        let final_frame_target = frames_for_duration(Duration::from_secs(3), sample_rate);
        append_silence_until(&mut file, &mut data_bytes, final_frame_target, block_align)
            .expect("write trailing silence");
        finalize_wav(&mut file, data_bytes).expect("finalize WAV");

        let payload_len = final_frame_target as usize * block_align;
        file.seek(SeekFrom::Start(WAV_HEADER_SIZE))
            .expect("seek to data");
        let mut payload = vec![0u8; payload_len];
        file.read_exact(&mut payload).expect("read WAV payload");

        let packet_offset = first_packet_frame as usize * block_align;
        assert!(payload[..packet_offset].iter().all(|byte| *byte == 0));
        assert_eq!(
            &payload[packet_offset..packet_offset + block_align],
            &[1u8; 2]
        );
        assert!(payload[packet_offset + block_align..]
            .iter()
            .all(|byte| *byte == 0));
    }

    /// Live regression check for the persisted-device-selection bug: every
    /// endpoint id emitted by enumeration must resolve through
    /// `resolve_endpoint_by_id` into a device that actually activates an
    /// audio client. wasapi 0.23.0's `DeviceEnumerator::get_device` returns
    /// dead endpoint objects (GetState = NotPresent, Activate =
    /// E_FILE_NOT_FOUND), which made saved microphone selections fall back to
    /// the default device and dropped selected loopback endpoints entirely.
    /// Run with:
    ///   cargo test -j 1 resolve_endpoint_by_id -- --ignored --nocapture
    #[test]
    fn mic_discontinuity_recovery_computes_silence_frames_and_rejects_glitches() {
        let expected = 10_000_000u64;
        // Small jitter (< 20 ms) requires no silence insertion.
        assert_eq!(
            mic_discontinuity_silence_frames(Some(expected), expected + 150_000, 48_000),
            Some(0)
        );
        // 50 ms gap at 48 kHz = 2,400 frames.
        assert_eq!(
            mic_discontinuity_silence_frames(Some(expected), expected + 500_000, 48_000),
            Some(2_400)
        );
        // > 5 s jump is treated as an unrecoverable clock anomaly.
        assert_eq!(
            mic_discontinuity_silence_frames(Some(expected), expected + 50_000_001, 48_000),
            None
        );
        // Regressing QPC timestamp is rejected.
        assert_eq!(
            mic_discontinuity_silence_frames(Some(expected), expected - 1, 48_000),
            None
        );
        assert_eq!(
            mic_discontinuity_silence_frames(None, expected, 48_000),
            None
        );
    }

    #[test]
    fn async_wav_writer_writes_chunks_and_silence_then_finalizes() {
        let directory = tempfile::tempdir().expect("create temp dir");
        let path = directory.path().join("async.wav");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .expect("open wav");
        write_wav_header(&mut file, 48_000, 2, WasapiSampleFormat::Pcm16).expect("header");

        let writer = AsyncWavWriter::spawn(file, "test-wav-writer").expect("spawn writer");
        let mut data_bytes = 0u64;
        writer
            .send_silence_frames(&mut data_bytes, 100, 4)
            .expect("write silence");
        assert_eq!(data_bytes, 400);

        let mut chunk = writer.take_buffer(8);
        chunk.fill(0x2a);
        writer.write_chunk(chunk).expect("write chunk");
        data_bytes += 8;

        let mut file = writer.finish().expect("finish writer");
        let total = finalize_wav(&mut file, data_bytes).expect("finalize wav");
        assert_eq!(total, WAV_HEADER_SIZE + 408);
        drop(file);

        let bytes = std::fs::read(&path).expect("read written wav");
        assert_eq!(bytes.len(), (WAV_HEADER_SIZE + 408) as usize);
        assert!(
            bytes[WAV_HEADER_SIZE as usize..WAV_HEADER_SIZE as usize + 400]
                .iter()
                .all(|b| *b == 0)
        );
        assert_eq!(&bytes[WAV_HEADER_SIZE as usize + 400..], &[0x2au8; 8]);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a Windows desktop session with audio endpoints"]
    fn resolve_endpoint_by_id_returns_activatable_devices() {
        initialize_mta()
            .ok()
            .expect("initialize COM for endpoint resolution");
        let enumerator = DeviceEnumerator::new().expect("create device enumerator");

        for direction in [Direction::Capture, Direction::Render] {
            let collection = enumerator
                .get_device_collection(&direction)
                .expect("enumerate endpoints");
            let mut verified = 0usize;
            for device_result in &collection {
                let device = device_result.expect("read endpoint");
                let id = device.get_id().expect("read endpoint id");
                let resolved = resolve_endpoint_by_id(&enumerator, &direction, &id)
                    .expect("resolve endpoint by id")
                    .expect("enumerated endpoint id must resolve");
                assert_eq!(resolved.get_id().expect("resolved endpoint id"), id);
                assert_eq!(resolved.get_direction(), direction);
                resolved
                    .get_iaudioclient()
                    .expect("resolved endpoint must activate an audio client");
                verified += 1;
            }
            eprintln!("{direction:?}: verified {verified} activatable endpoints");
        }
        deinitialize();
    }
}
