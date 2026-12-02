#[cfg(target_os = "android")]
mod android_camera;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod camera_settings;
mod imaging_document;
mod lut_catalog;
#[cfg(target_os = "ios")]
mod native_preview;
mod nearby_discovery;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod photo_look;
#[cfg(any(target_os = "ios", test))]
mod preview_histogram;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod thumbnail;

#[cfg(not(target_os = "android"))]
use camera_apple::AppleCameraBackend;
#[cfg(target_os = "ios")]
use camera_apple::IosPreviewHost as PlatformPreviewHost;
#[cfg(target_os = "macos")]
use camera_apple::MacPreviewHost as PlatformPreviewHost;
#[cfg(any(target_os = "macos", target_os = "ios"))]
use camera_apple::{ActiveCameraFormat, AppleCaptureSession, PreviewRect};
#[cfg(not(target_os = "android"))]
use camera_core::CameraBackend;
use camera_core::{
    AssetState, CameraAuthorizationStatus, CameraCapabilities, CameraController, CameraDevice,
    CameraMode, CameraState, CaptureOrientation, CapturedAsset, CapturedMediaType, MediaIndex,
    MediaIndexEntry, RecoverableCleanupCandidate,
};
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
use camera_core::{CaptureMetadata, RationalRate, SelectedCaptureFormat, probe_media_resource};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use camera_settings::{StoredCameraFormat, load_format, save_format};
use imaging_core::SignalDomain;
use nearby_discovery::{
    NearbyDiscoverySnapshot, NearbyDiscoveryState, StartNearbyDiscoveryRequest,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{Emitter, Manager};

struct AppState {
    imaging_document: Arc<Mutex<Option<imaging_document::ImagingDocument>>>,
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    renderer: Arc<photo_look::PhotoRenderer>,
    camera: Mutex<CameraController>,
    #[cfg(not(target_os = "android"))]
    backend: Arc<dyn CameraBackend>,
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    preview: Mutex<Option<PreviewRuntime>>,
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
    pending_movie: Mutex<Option<PendingMovie>>,
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
struct PreviewRuntime {
    #[cfg(target_os = "ios")]
    gpu_preview: native_preview::Worker,
    session: Arc<AppleCaptureSession>,
    host: PlatformPreviewHost,
    device_id: String,
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
struct PendingMovie {
    policy: imaging_document::CapturePolicy,
    id: String,
    temporary: std::path::PathBuf,
    destination: std::path::PathBuf,
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    capture: CaptureMetadata,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            imaging_document: Arc::new(Mutex::new(None)),
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            renderer: Arc::new(photo_look::PhotoRenderer::default()),
            camera: Mutex::new(CameraController::default()),
            #[cfg(not(target_os = "android"))]
            backend: Arc::new(AppleCameraBackend),
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            preview: Mutex::new(None),
            #[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
            pending_movie: Mutex::new(None),
        }
    }
}

#[cfg(target_os = "ios")]
static VPX_PRESENT: std::sync::OnceLock<unsafe extern "C" fn(bool) -> bool> =
    std::sync::OnceLock::new();

#[cfg(target_os = "ios")]
#[unsafe(no_mangle)]
pub extern "C" fn ufc_vpx_register(
    present: unsafe extern "C" fn(bool) -> bool,
    frame: camera_apple::VPXVideoCallback,
) {
    let _ = VPX_PRESENT.set(present);
    camera_apple::register_vpx_video_callback(frame);
}

#[cfg(target_os = "ios")]
#[tauri::command]
fn open_vpx_panel(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    tracking: bool,
) -> Result<(), String> {
    if tracking
        && state
            .camera
            .lock()
            .map_err(|_| "camera state lock poisoned")?
            .state()
            != CameraState::Idle
    {
        return Err("Close the Camera preview before using ARKit".into());
    }
    let present = *VPX_PRESENT.get().ok_or("VPX panel is unavailable")?;
    app.run_on_main_thread(move || {
        if !unsafe { present(tracking) } {
            eprintln!("VPX Studio panel could not be presented");
        }
    })
    .map_err(|error| error.to_string())
}

#[tauri::command]
fn get_imaging_document(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    legacy_lut: Option<String>,
    legacy_monitoring: Option<imaging_document::MonitoringSettings>,
    legacy_capture_policy: Option<imaging_document::CapturePolicy>,
    legacy_shutter_sound: Option<String>,
) -> Result<imaging_document::ImagingDocument, String> {
    let mut document = state
        .imaging_document
        .lock()
        .map_err(|_| "imaging document lock poisoned")?;
    if document.is_none() {
        let path = app
            .path()
            .app_data_dir()
            .map_err(|e| e.to_string())?
            .join("imaging-document.json");
        *document = Some(match imaging_document::load(&path)? {
            Some(saved) => saved,
            None => {
                let selected = legacy_lut.unwrap_or_else(|| "none".into());
                // Invalid legacy IDs must not prevent a first launch.
                let selected = if lut_catalog::payload(&luts_directory(&app)?, &selected).is_ok() {
                    selected
                } else {
                    "none".into()
                };
                imaging_document::save_selection(
                    &path,
                    &imaging_document::ImagingDocument::default(),
                    selected,
                    0,
                )?
            }
        });
    }
    if document
        .as_ref()
        .is_some_and(|snapshot| snapshot.monitoring.is_none())
    {
        let settings = legacy_monitoring
            .filter(|s| s.validate().is_ok())
            .unwrap_or_default();
        let current = document.as_ref().ok_or("imaging document unavailable")?;
        let path = app
            .path()
            .app_data_dir()
            .map_err(|e| e.to_string())?
            .join("imaging-document.json");
        let next = imaging_document::save_monitoring(
            &path,
            current,
            imaging_document::MonitoringPatch {
                color_space: Some(settings.color_space),
                look_enabled: Some(settings.look_enabled),
                guide_style: Some(settings.guide_style),
                peaking_color: Some(settings.peaking_color),
            },
            current.revision,
        )?;
        *document = Some(next);
    }
    if document
        .as_ref()
        .is_some_and(|snapshot| snapshot.capture_policy.is_none())
    {
        let current = document.as_ref().ok_or("imaging document unavailable")?;
        let path = app
            .path()
            .app_data_dir()
            .map_err(|e| e.to_string())?
            .join("imaging-document.json");
        *document = Some(imaging_document::save_capture_policy(
            &path,
            current,
            legacy_capture_policy.unwrap_or_default(),
            current.revision,
        )?);
    }
    if document
        .as_ref()
        .is_some_and(|snapshot| snapshot.shutter_sound.is_none())
    {
        let sound = legacy_shutter_sound
            .and_then(|value| {
                serde_json::from_value::<imaging_document::ShutterSound>(serde_json::Value::String(
                    value,
                ))
                .ok()
            })
            .unwrap_or_default();
        let current = document.as_ref().ok_or("imaging document unavailable")?;
        let path = app
            .path()
            .app_data_dir()
            .map_err(|e| e.to_string())?
            .join("imaging-document.json");
        *document = Some(imaging_document::save_shutter_sound(
            &path,
            current,
            sound,
            current.revision,
        )?);
    }
    document
        .clone()
        .ok_or_else(|| "imaging document unavailable".into())
}

#[tauri::command]
fn set_shutter_sound(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    sound: imaging_document::ShutterSound,
    expected_revision: u64,
) -> Result<imaging_document::ImagingDocument, String> {
    let mut document = state
        .imaging_document
        .lock()
        .map_err(|_| "imaging document lock poisoned")?;
    let current = document
        .as_ref()
        .ok_or("imaging document not initialized")?;
    let path = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("imaging-document.json");
    let next = imaging_document::save_shutter_sound(&path, current, sound, expected_revision)?;
    *document = Some(next.clone());
    let _ = app.emit("imaging-document-changed", &next);
    Ok(next)
}

#[tauri::command]
fn set_capture_policy(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    policy: imaging_document::CapturePolicy,
    expected_revision: u64,
) -> Result<imaging_document::ImagingDocument, String> {
    let mut document = state
        .imaging_document
        .lock()
        .map_err(|_| "imaging document lock poisoned")?;
    let current = document
        .as_ref()
        .ok_or("imaging document not initialized")?;
    let path = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("imaging-document.json");
    let next = imaging_document::save_capture_policy(&path, current, policy, expected_revision)?;
    *document = Some(next.clone());
    let _ = app.emit("imaging-document-changed", &next);
    Ok(next)
}

fn capture_settings_snapshot(
    state: &AppState,
) -> Result<imaging_document::CaptureSettings, String> {
    state
        .imaging_document
        .lock()
        .map_err(|_| "imaging document lock poisoned")?
        .as_ref()
        .ok_or("imaging document not initialized")?
        .freeze_capture()
}

#[derive(Serialize)]
struct CaptureReceipt {
    #[serde(flatten)]
    asset: CapturedAsset,
    capture_policy: imaging_document::CapturePolicy,
    auto_transfer: AutoTransferOutcome,
    shutter_sound: Option<imaging_document::ShutterSound>,
}

#[derive(Default, Serialize)]
struct AutoTransferOutcome {
    moved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

async fn complete_capture(
    app: &tauri::AppHandle,
    asset: CapturedAsset,
    policy: imaging_document::CapturePolicy,
    shutter_sound: Option<imaging_document::ShutterSound>,
) -> CaptureReceipt {
    // Called only after validation and manifest finalization. Export errors must
    // not turn a successfully saved capture into a capture failure.
    let auto_transfer = if policy.move_to_photos {
        match export_media_to_library_and_delete(app.clone(), asset.id.clone()).await {
            Ok(()) => AutoTransferOutcome {
                moved: true,
                error: None,
            },
            Err(error) => AutoTransferOutcome {
                moved: false,
                error: Some(error),
            },
        }
    } else {
        AutoTransferOutcome::default()
    };
    CaptureReceipt {
        asset,
        capture_policy: policy,
        auto_transfer,
        shutter_sound,
    }
}

#[tauri::command]
fn set_monitoring_settings(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    patch: imaging_document::MonitoringPatch,
    expected_revision: u64,
) -> Result<imaging_document::ImagingDocument, String> {
    let mut document = state
        .imaging_document
        .lock()
        .map_err(|_| "imaging document lock poisoned")?;
    let current = document
        .as_ref()
        .ok_or("imaging document not initialized")?;
    let path = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("imaging-document.json");
    let next = imaging_document::save_monitoring(&path, current, patch, expected_revision)?;
    *document = Some(next.clone());
    let _ = app.emit("imaging-document-changed", &next);
    Ok(next)
}

#[tauri::command]
fn set_imaging_lut(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    selected_lut: String,
    expected_revision: u64,
) -> Result<imaging_document::ImagingDocument, String> {
    // Validate managed LUT data, never accept an arbitrary filesystem path.
    lut_catalog::payload(&luts_directory(&app)?, &selected_lut)?;
    let mut document = state
        .imaging_document
        .lock()
        .map_err(|_| "imaging document lock poisoned")?;
    let current = document
        .as_ref()
        .ok_or("imaging document not initialized")?;
    let path = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("imaging-document.json");
    let next = imaging_document::save_selection(&path, current, selected_lut, expected_revision)?;
    *document = Some(next.clone());
    // Persistence succeeded. A missing window listener must not report a failed save.
    let _ = app.emit("imaging-document-changed", &next);
    Ok(next)
}

#[derive(Serialize)]
struct CameraStatus {
    state: CameraState,
    mode: CameraMode,
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
#[tauri::command]
fn get_renderer_status(
    state: tauri::State<'_, AppState>,
) -> Result<Option<imaging_gpu::RendererStats>, String> {
    state.renderer.status()
}

#[derive(Serialize)]
struct CameraDiscovery {
    authorization: CameraAuthorizationStatus,
    devices: Vec<CameraDevice>,
}

#[derive(Serialize)]
struct ImagingPipelineContract {
    schema_version: u32,
    domains: Vec<SignalDomain>,
}

#[derive(Serialize)]
struct CaptureOutputPreset {
    id: &'static str,
    media_type: &'static str,
    container: &'static str,
    video_codec: Option<&'static str>,
    audio_codec: Option<&'static str>,
    estimated_bytes_per_unit: u64,
}

#[derive(Serialize)]
struct CaptureOutputPresets {
    still: Vec<CaptureOutputPreset>,
    video: Vec<CaptureOutputPreset>,
}

#[derive(Serialize)]
struct CaptureStorageStatus {
    path: std::path::PathBuf,
    available_bytes: u64,
    total_bytes: u64,
    photo_ready: bool,
    video_ready: bool,
}

const PHOTO_ESTIMATED_BYTES: u64 = 8 * 1024 * 1024;
const VIDEO_MINIMUM_ESTIMATED_BYTES: u64 = 120 * 1024 * 1024;
const CAPTURE_STORAGE_RESERVE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct PreviewViewport {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Serialize)]
struct PreviewStatus {
    running: bool,
    device_id: String,
    active_format: Option<PreviewFormat>,
    format_restored: bool,
    settings_warning: Option<String>,
    orientation: CaptureOrientation,
}

#[derive(Serialize)]
struct CameraRuntimeHealth {
    preview_attached: bool,
    session_running: bool,
    recording_pending: bool,
}

#[derive(Serialize)]
struct CameraMonitorSnapshot {
    native_lut_presented: bool,
    histogram_source: &'static str,
    red: Vec<u32>,
    green: Vec<u32>,
    blue: Vec<u32>,
    audio_db: Vec<f32>,
    frame_received: bool,
    preview_width: u32,
    preview_height: u32,
    preview_rgb_base64: String,
}

#[derive(Default, Serialize)]
struct NativePreviewStatus {
    frames_received: u64,
    frames_replaced: u64,
    cpu_rgb_generated: u64,
    gpu_presented: u64,
    gpu_ready: bool,
    gpu_histograms: u64,
    gpu_histogram_ready: bool,
    gpu_error: Option<String>,
}

#[tauri::command]
fn get_native_preview_status(state: tauri::State<'_, AppState>) -> NativePreviewStatus {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    if let Ok(preview) = state.preview.lock() {
        if let Some(runtime) = preview.as_ref() {
            let (frames_received, frames_replaced, cpu_rgb_generated) =
                runtime.session.native_frames().counters();
            let result = NativePreviewStatus {
                frames_received,
                frames_replaced,
                cpu_rgb_generated,
                ..Default::default()
            };
            #[cfg(target_os = "ios")]
            let result = {
                let mut result = result;
                result.gpu_presented = runtime
                    .gpu_preview
                    .status
                    .presented
                    .load(std::sync::atomic::Ordering::Relaxed);
                result.gpu_ready = runtime
                    .gpu_preview
                    .status
                    .ready
                    .load(std::sync::atomic::Ordering::Acquire);
                result.gpu_error = runtime
                    .gpu_preview
                    .status
                    .error
                    .lock()
                    .ok()
                    .and_then(|e| e.clone());
                result.gpu_histograms = runtime
                    .gpu_preview
                    .status
                    .histogram_updates
                    .load(std::sync::atomic::Ordering::Relaxed);
                let revision = state
                    .imaging_document
                    .lock()
                    .ok()
                    .and_then(|doc| doc.as_ref().map(|d| d.revision));
                result.gpu_histogram_ready = result.gpu_ready
                    && runtime
                        .gpu_preview
                        .status
                        .histogram
                        .lock()
                        .ok()
                        .is_some_and(|h| {
                            h.as_ref()
                                .and_then(|h| h.current(revision, std::time::Instant::now()))
                                .is_some()
                        });
                result
            };
            return result;
        }
    }
    NativePreviewStatus::default()
}

#[tauri::command]
fn get_camera_monitor_snapshot(
    state: tauri::State<'_, AppState>,
    include_preview: bool,
    allow_native_lut: Option<bool>,
    native_zebra: Option<bool>,
    native_focus: Option<bool>,
) -> CameraMonitorSnapshot {
    #[cfg(not(target_os = "ios"))]
    let native_lut_presented = false;
    #[cfg(target_os = "ios")]
    let native_lut_presented = {
        let mut native_lut_presented = false;
        if let Ok(preview) = state.preview.lock() {
            if let Some(runtime) = preview.as_ref() {
                let zebra = native_zebra.unwrap_or(false);
                let focus = native_focus.unwrap_or(false);
                let (supported, revision) = state
                    .imaging_document
                    .lock()
                    .ok()
                    .and_then(|doc| {
                        doc.as_ref().and_then(|d| {
                            d.monitoring
                                .as_ref()
                                .map(|m| (m.look_enabled || zebra || focus, d.revision))
                        })
                    })
                    .unwrap_or((false, 0));
                let enabled = allow_native_lut.unwrap_or(false) && supported;
                runtime
                    .gpu_preview
                    .status
                    .focus
                    .store(focus, std::sync::atomic::Ordering::Release);
                runtime
                    .gpu_preview
                    .status
                    .zebra
                    .store(zebra, std::sync::atomic::Ordering::Release);
                runtime.gpu_preview.status.request(enabled);
                native_lut_presented = enabled
                    && runtime
                        .gpu_preview
                        .status
                        .presented_focus
                        .load(std::sync::atomic::Ordering::Acquire)
                        == focus
                    && runtime
                        .gpu_preview
                        .status
                        .presented_revision
                        .load(std::sync::atomic::Ordering::Acquire)
                        == revision
                    && runtime
                        .gpu_preview
                        .status
                        .presented_zebra
                        .load(std::sync::atomic::Ordering::Acquire)
                        == zebra
                    && runtime
                        .gpu_preview
                        .status
                        .ready
                        .load(std::sync::atomic::Ordering::Acquire);
            }
        }
        native_lut_presented
    };
    #[cfg(not(target_os = "ios"))]
    let _ = (allow_native_lut, native_zebra, native_focus);
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let snapshot = state
            .preview
            .lock()
            .ok()
            .and_then(|preview| {
                preview.as_ref().map(|runtime| {
                    runtime
                        .session
                        .monitor_snapshot(include_preview && !native_lut_presented)
                })
            })
            .unwrap_or_default();
        #[cfg(target_os = "ios")]
        let (snapshot, histogram_source) = {
            let mut snapshot = snapshot;
            let mut histogram_source = "camera-source";
            if native_lut_presented {
                if let Ok(preview) = state.preview.lock() {
                    if let Some(runtime) = preview.as_ref() {
                        let revision = state
                            .imaging_document
                            .lock()
                            .ok()
                            .and_then(|doc| doc.as_ref().map(|doc| doc.revision));
                        if let Ok(histogram) = runtime.gpu_preview.status.histogram.lock() {
                            if let Some(bins) = histogram
                                .as_ref()
                                .and_then(|h| h.current(revision, std::time::Instant::now()))
                            {
                                snapshot.red = bins[..32].to_vec();
                                snapshot.green = bins[32..64].to_vec();
                                snapshot.blue = bins[64..].to_vec();
                                snapshot.frame_received = true;
                                histogram_source = "native-post-lut";
                            }
                        }
                    }
                }
            }
            (snapshot, histogram_source)
        };
        #[cfg(not(target_os = "ios"))]
        let histogram_source = "camera-source";
        return CameraMonitorSnapshot {
            native_lut_presented,
            histogram_source,
            red: snapshot.red,
            green: snapshot.green,
            blue: snapshot.blue,
            audio_db: snapshot.audio_db,
            frame_received: snapshot.frame_received,
            preview_width: snapshot.preview_width,
            preview_height: snapshot.preview_height,
            preview_rgb_base64: {
                use base64::Engine as _;
                base64::engine::general_purpose::STANDARD.encode(snapshot.preview_rgb)
            },
        };
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        let _ = state;
        CameraMonitorSnapshot {
            native_lut_presented: false,
            histogram_source: "camera-source",
            red: vec![],
            green: vec![],
            blue: vec![],
            audio_db: vec![],
            frame_received: false,
            preview_width: 0,
            preview_height: 0,
            preview_rgb_base64: String::new(),
        }
    }
}

#[tauri::command]
fn get_camera_runtime_health(state: tauri::State<'_, AppState>) -> CameraRuntimeHealth {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let preview = state.preview.lock().ok();
        let runtime = preview.as_ref().and_then(|slot| slot.as_ref());
        return CameraRuntimeHealth {
            preview_attached: runtime.is_some(),
            session_running: runtime.is_some_and(|runtime| runtime.session.is_running()),
            recording_pending: state
                .pending_movie
                .lock()
                .map(|pending| pending.is_some())
                .unwrap_or(false),
        };
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        let _ = state;
        CameraRuntimeHealth {
            preview_attached: false,
            session_running: false,
            recording_pending: false,
        }
    }
}

#[derive(Serialize)]
struct PreviewFormat {
    width: u32,
    height: u32,
    fps: f64,
    settings_persisted: bool,
    settings_warning: Option<String>,
}

#[cfg(target_os = "android")]
impl From<android_camera::PreviewFormatResponse> for PreviewFormat {
    fn from(value: android_camera::PreviewFormatResponse) -> Self {
        Self {
            width: value.width,
            height: value.height,
            fps: value.fps,
            settings_persisted: value.settings_persisted,
            settings_warning: value.settings_warning,
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
impl From<PreviewViewport> for PreviewRect {
    fn from(value: PreviewViewport) -> Self {
        Self {
            x: value.x,
            y: value.y,
            width: value.width,
            height: value.height,
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
impl From<ActiveCameraFormat> for PreviewFormat {
    fn from(value: ActiveCameraFormat) -> Self {
        Self {
            width: value.width,
            height: value.height,
            fps: value.fps,
            settings_persisted: true,
            settings_warning: None,
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn settings_path(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|error| format!("failed to resolve app data directory: {error}"))?
        .join("settings")
        .join("camera-format-v1.json"))
}

fn captures_directory(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|error| format!("failed to resolve app data directory: {error}"))?
        .join("captures"))
}

fn luts_directory(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|error| format!("failed to resolve app data directory: {error}"))?
        .join("luts"))
}

#[tauri::command]
fn get_lut_catalog(app: tauri::AppHandle) -> Result<lut_catalog::LutCatalog, String> {
    lut_catalog::catalog(&luts_directory(&app)?)
}

#[tauri::command]
fn import_lut(
    app: tauri::AppHandle,
    file_name: String,
    content: String,
) -> Result<lut_catalog::LutEntry, String> {
    lut_catalog::import(&luts_directory(&app)?, &file_name, &content)
}

#[tauri::command]
fn get_lut_payload(app: tauri::AppHandle, id: String) -> Result<lut_catalog::LutPayload, String> {
    lut_catalog::payload(&luts_directory(&app)?, &id)
}

#[tauri::command]
fn get_capture_output_presets() -> CaptureOutputPresets {
    CaptureOutputPresets {
        still: vec![CaptureOutputPreset {
            id: "jpeg_high",
            media_type: "photo",
            container: "jpeg",
            video_codec: None,
            audio_codec: None,
            estimated_bytes_per_unit: PHOTO_ESTIMATED_BYTES,
        }],
        video: vec![CaptureOutputPreset {
            id: "h264_aac_balanced",
            media_type: "video",
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            container: "quicktime",
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            container: "mp4",
            video_codec: Some("h264"),
            audio_codec: Some("aac"),
            estimated_bytes_per_unit: VIDEO_MINIMUM_ESTIMATED_BYTES,
        }],
    }
}

#[cfg(unix)]
fn filesystem_capacity(path: &std::path::Path) -> Result<(u64, u64), String> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let encoded = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| "capture storage path contains an interior NUL byte".to_string())?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `encoded` is NUL-terminated and `stats` points to writable storage.
    let result = unsafe { libc::statvfs(encoded.as_ptr(), stats.as_mut_ptr()) };
    if result != 0 {
        return Err(format!(
            "failed to inspect capture storage: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: statvfs returned success and initialized the output structure.
    let stats = unsafe { stats.assume_init() };
    let block_size = stats.f_frsize as u64;
    Ok((
        (stats.f_bavail as u64).saturating_mul(block_size),
        (stats.f_blocks as u64).saturating_mul(block_size),
    ))
}

#[tauri::command]
fn get_capture_storage_status(app: tauri::AppHandle) -> Result<CaptureStorageStatus, String> {
    let path = captures_directory(&app)?;
    std::fs::create_dir_all(&path)
        .map_err(|error| format!("failed to create capture storage: {error}"))?;
    #[cfg(unix)]
    let (available_bytes, total_bytes) = filesystem_capacity(&path)?;
    #[cfg(not(unix))]
    let (available_bytes, total_bytes) = (0, 0);
    #[cfg(unix)]
    let (photo_ready, video_ready) = (
        capture_capacity_ready(available_bytes, PHOTO_ESTIMATED_BYTES),
        capture_capacity_ready(available_bytes, VIDEO_MINIMUM_ESTIMATED_BYTES),
    );
    #[cfg(not(unix))]
    let (photo_ready, video_ready) = (true, true);
    Ok(CaptureStorageStatus {
        path,
        available_bytes,
        total_bytes,
        photo_ready,
        video_ready,
    })
}

fn capture_capacity_ready(available_bytes: u64, estimated_output_bytes: u64) -> bool {
    available_bytes >= CAPTURE_STORAGE_RESERVE_BYTES.saturating_add(estimated_output_bytes)
}

fn ensure_capture_capacity(
    path: &std::path::Path,
    estimated_output_bytes: u64,
) -> Result<(), String> {
    #[cfg(unix)]
    let (available_bytes, _) = filesystem_capacity(path)?;
    #[cfg(not(unix))]
    let available_bytes = u64::MAX;
    if !capture_capacity_ready(available_bytes, estimated_output_bytes) {
        return Err(format!(
            "capture storage is too low: {} bytes available; {} bytes required including safety reserve",
            available_bytes,
            CAPTURE_STORAGE_RESERVE_BYTES.saturating_add(estimated_output_bytes)
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn start_apple_storage_monitor(
    app: tauri::AppHandle,
    session: Arc<AppleCaptureSession>,
    pending_id: String,
    captures: std::path::PathBuf,
) {
    tauri::async_runtime::spawn_blocking(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let state = app.state::<AppState>();
            let is_current_recording = state
                .pending_movie
                .lock()
                .map(|pending| pending.as_ref().is_some_and(|movie| movie.id == pending_id))
                .unwrap_or(false)
                && state
                    .camera
                    .lock()
                    .map(|camera| camera.state() == CameraState::Recording)
                    .unwrap_or(false);
            if !is_current_recording {
                break;
            }
            let Ok((available_bytes, _)) = filesystem_capacity(&captures) else {
                continue;
            };
            if !capture_capacity_ready(available_bytes, VIDEO_MINIMUM_ESTIMATED_BYTES) {
                let _ = session.request_recording_stop();
                break;
            }
        }
    });
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
fn finalize_captured_asset(
    temporary: &std::path::Path,
    destination: &std::path::Path,
    asset: &CapturedAsset,
) -> Result<(), String> {
    std::fs::rename(temporary, destination)
        .map_err(|error| format!("failed to finalize validated media: {error}"))?;
    let captures = destination
        .parent()
        .ok_or("finalized media path has no captures directory")?;
    if let Err(error) = MediaIndex::new(captures).persist_finalized(asset) {
        let rollback = std::fs::rename(destination, temporary);
        return Err(match rollback {
            Ok(()) => format!(
                "failed to persist media manifest; resource was returned to incomplete storage: {error}"
            ),
            Err(rollback_error) => format!(
                "failed to persist media manifest ({error}) and failed to roll resource back ({rollback_error})"
            ),
        });
    }
    Ok(())
}

#[tauri::command]
async fn get_media_index(app: tauri::AppHandle) -> Result<Vec<MediaIndexEntry>, String> {
    let index = MediaIndex::new(captures_directory(&app)?);
    let entries = index.list().map_err(|error| error.to_string())?;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    if let Ok(cache) = app.path().app_cache_dir() {
        let _ = tauri::async_runtime::spawn_blocking(move || {
            if let Ok(sources) = index.finalized_photo_paths() {
                thumbnail::retain_sources(&sources, &cache.join("media-thumbnails-v1"))
            } else {
                // Never prune against an incomplete catalogue snapshot.
                Ok(())
            }
        })
        .await;
    }
    Ok(entries)
}

#[derive(Serialize)]
struct PhotoPreviewPayload {
    id: String,
    mime_type: String,
    data_base64: String,
}

#[derive(Serialize)]
struct BulkPhotoMigrationResult {
    exported: usize,
    deleted: usize,
}

fn finalized_media_path(
    app: &tauri::AppHandle,
    id: &str,
) -> Result<(CapturedMediaType, std::path::PathBuf), String> {
    let captures = captures_directory(app)?;
    let index = MediaIndex::new(&captures);
    let entry = index
        .list()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| "media entry was not found".to_string())?;
    if entry.state != AssetState::Finalized {
        return Err("only finalized media can be exported".into());
    }
    let path = index
        .finalized_original_path(id)
        .map_err(|error| error.to_string())?;
    Ok((entry.media_type, path))
}

fn finalized_photo_path(app: &tauri::AppHandle, id: &str) -> Result<std::path::PathBuf, String> {
    let (media_type, path) = finalized_media_path(app, id)?;
    if media_type != CapturedMediaType::Photo {
        return Err("only finalized photos can be exported".into());
    }
    Ok(path)
}

#[tauri::command]
async fn get_media_photo_preview(
    app: tauri::AppHandle,
    id: String,
) -> Result<PhotoPreviewPayload, String> {
    use base64::Engine as _;

    let resource = finalized_photo_path(&app, &id)?;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let cache = app
            .path()
            .app_cache_dir()
            .map_err(|e| e.to_string())?
            .join("media-thumbnails-v1");
        let bytes =
            tauri::async_runtime::spawn_blocking(move || thumbnail::load(&resource, &cache))
                .await
                .map_err(|e| e.to_string())??;
        return Ok(PhotoPreviewPayload {
            id,
            mime_type: "image/jpeg".into(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        });
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        const MAX_PREVIEW_SOURCE_BYTES: u64 = 64 * 1024 * 1024;
        let container = resource
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mime_type = match container.as_str() {
            "jpeg" | "jpg" => "image/jpeg",
            "png" => "image/png",
            "heif" | "heic" => "image/heic",
            _ => return Err(format!("photo container is not previewable: {container}")),
        };
        let metadata = std::fs::metadata(&resource)
            .map_err(|error| format!("failed to inspect photo preview: {error}"))?;
        if metadata.len() == 0 || metadata.len() > MAX_PREVIEW_SOURCE_BYTES {
            return Err("photo preview source exceeds the supported size".into());
        }
        let bytes = std::fs::read(&resource)
            .map_err(|error| format!("failed to read photo preview: {error}"))?;
        Ok(PhotoPreviewPayload {
            id,
            mime_type: mime_type.into(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        })
    }
}

#[tauri::command]
async fn delete_media_entry(
    app: tauri::AppHandle,
    id: String,
) -> Result<Vec<MediaIndexEntry>, String> {
    let index = MediaIndex::new(captures_directory(&app)?);
    index
        .delete_finalized(&id)
        .map_err(|error| error.to_string())?;
    get_media_index(app).await
}

#[tauri::command]
async fn export_photo_to_library(app: tauri::AppHandle, id: String) -> Result<(), String> {
    let path = finalized_photo_path(&app, &id)?;
    #[cfg(target_os = "ios")]
    {
        return tauri::async_runtime::spawn_blocking(move || save_photo_to_ios_library(&path))
            .await
            .map_err(|error| format!("photo export task failed: {error}"))?;
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = path;
        Err("saving to Apple Photos is available only on iOS".into())
    }
}

#[tauri::command]
async fn export_media_to_library_and_delete(
    app: tauri::AppHandle,
    id: String,
) -> Result<(), String> {
    let (media_type, path) = finalized_media_path(&app, &id)?;
    let index = MediaIndex::new(captures_directory(&app)?);
    #[cfg(target_os = "ios")]
    {
        tauri::async_runtime::spawn_blocking(move || save_media_to_ios_library(&path, media_type))
            .await
            .map_err(|error| format!("media export task failed: {error}"))??;
        // Never remove the app original until Photos has committed its copy.
        index.delete_finalized(&id).map_err(|error| {
            format!("media was exported, but the app copy could not be deleted: {error}")
        })?;
        return Ok(());
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = (media_type, path, index);
        Err("automatic transfer to Apple Photos is available only on iOS".into())
    }
}

#[tauri::command]
async fn export_all_photos_and_delete(
    app: tauri::AppHandle,
) -> Result<BulkPhotoMigrationResult, String> {
    let index = MediaIndex::new(captures_directory(&app)?);
    let ids = index
        .list()
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|entry| {
            entry.state == AssetState::Finalized && entry.media_type == CapturedMediaType::Photo
        })
        .map(|entry| entry.id)
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return Ok(BulkPhotoMigrationResult {
            exported: 0,
            deleted: 0,
        });
    }
    let paths = ids
        .iter()
        .map(|id| {
            index
                .finalized_original_path(id)
                .map_err(|error| error.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    #[cfg(target_os = "ios")]
    {
        let exported = paths.len();
        tauri::async_runtime::spawn_blocking(move || {
            for path in &paths {
                save_photo_to_ios_library(path)?;
            }
            Ok::<(), String>(())
        })
        .await
        .map_err(|error| format!("bulk photo export task failed: {error}"))??;
        // Deletion starts only after Photos accepted every asset.
        index.delete_finalized_many(&ids).map_err(|error| {
            format!("all photos were exported, but app cleanup stopped: {error}")
        })?;
        return Ok(BulkPhotoMigrationResult {
            exported,
            deleted: ids.len(),
        });
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = paths;
        Err("bulk migration to Apple Photos is available only on iOS".into())
    }
}

#[cfg(target_os = "ios")]
fn save_photo_to_ios_library(path: &std::path::Path) -> Result<(), String> {
    save_media_to_ios_library(path, CapturedMediaType::Photo)
}

#[cfg(target_os = "ios")]
fn save_media_to_ios_library(
    path: &std::path::Path,
    media_type: CapturedMediaType,
) -> Result<(), String> {
    use block2::RcBlock;
    use objc2_foundation::{NSString, NSURL};
    use objc2_photos::{
        PHAccessLevel, PHAssetCreationRequest, PHAuthorizationStatus, PHPhotoLibrary,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    use std::time::Duration;

    let mut status =
        unsafe { PHPhotoLibrary::authorizationStatusForAccessLevel(PHAccessLevel::AddOnly) };
    if status == PHAuthorizationStatus::NotDetermined {
        let (sender, receiver) = mpsc::sync_channel(1);
        let handler = RcBlock::new(move |authorization: PHAuthorizationStatus| {
            let _ = sender.send(authorization);
        });
        unsafe {
            PHPhotoLibrary::requestAuthorizationForAccessLevel_handler(
                PHAccessLevel::AddOnly,
                &handler,
            );
        }
        status = receiver
            .recv_timeout(Duration::from_secs(60))
            .map_err(|_| "photo library permission request timed out".to_string())?;
    }
    if status != PHAuthorizationStatus::Authorized && status != PHAuthorizationStatus::Limited {
        return Err("photo library add permission was denied or restricted".into());
    }

    let path = path
        .to_str()
        .ok_or_else(|| "photo path is not valid UTF-8".to_string())?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(path));
    let request_created = Arc::new(AtomicBool::new(false));
    let request_created_in_block = Arc::clone(&request_created);
    let changes = RcBlock::new(move || unsafe {
        let request = match media_type {
            CapturedMediaType::Photo => {
                PHAssetCreationRequest::creationRequestForAssetFromImageAtFileURL(&url)
            }
            CapturedMediaType::Video => {
                PHAssetCreationRequest::creationRequestForAssetFromVideoAtFileURL(&url)
            }
        };
        if request.is_some() {
            request_created_in_block.store(true, Ordering::Release);
        }
    });
    let library = unsafe { PHPhotoLibrary::sharedPhotoLibrary() };
    unsafe { library.performChangesAndWait_error(RcBlock::as_ptr(&changes)) }
        .map_err(|error| error.localizedDescription().to_string())?;
    if !request_created.load(Ordering::Acquire) {
        return Err("Photos could not create an asset from this media file".into());
    }
    Ok(())
}

#[tauri::command]
fn reconcile_media_index(app: tauri::AppHandle) -> Result<Vec<MediaIndexEntry>, String> {
    MediaIndex::new(captures_directory(&app)?)
        .reconcile_orphans()
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn cleanup_media_entry(app: tauri::AppHandle, id: String) -> Result<Vec<MediaIndexEntry>, String> {
    let index = MediaIndex::new(captures_directory(&app)?);
    index
        .cleanup_recoverable(&id)
        .map_err(|error| error.to_string())?;
    index.list().map_err(|error| error.to_string())
}

const RECOVERABLE_RETENTION_DAYS: u64 = 7;

#[tauri::command]
fn get_recoverable_cleanup_candidates(
    app: tauri::AppHandle,
) -> Result<Vec<RecoverableCleanupCandidate>, String> {
    MediaIndex::new(captures_directory(&app)?)
        .cleanup_candidates(
            SystemTime::now(),
            std::time::Duration::from_secs(RECOVERABLE_RETENTION_DAYS * 24 * 60 * 60),
        )
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn cleanup_media_entries(
    app: tauri::AppHandle,
    ids: Vec<String>,
) -> Result<Vec<MediaIndexEntry>, String> {
    let index = MediaIndex::new(captures_directory(&app)?);
    index
        .cleanup_recoverable_many(&ids)
        .map_err(|error| error.to_string())?;
    index.list().map_err(|error| error.to_string())
}

#[tauri::command]
fn reinspect_media_entry(
    app: tauri::AppHandle,
    id: String,
) -> Result<Vec<MediaIndexEntry>, String> {
    MediaIndex::new(captures_directory(&app)?)
        .reinspect_recoverable(&id)
        .map_err(|error| error.to_string())
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn selected_capture_format(format: ActiveCameraFormat) -> SelectedCaptureFormat {
    const RATE_SCALE: u64 = 1_000_000;
    let numerator = (format.fps * RATE_SCALE as f64).round().max(1.0) as u64;
    SelectedCaptureFormat {
        width: format.width,
        height: format.height,
        fps: RationalRate {
            numerator,
            denominator: RATE_SCALE,
        },
    }
}

#[cfg(target_os = "android")]
fn capture_metadata_from_resource(
    device_id: &str,
    resource: &camera_core::MediaResource,
    requested: Option<android_camera::PreviewFormatResponse>,
) -> CaptureMetadata {
    const RATE_SCALE: u64 = 1_000_000;
    let selected_format = requested.map_or_else(
        || SelectedCaptureFormat {
            width: resource.pixel_width,
            height: resource.pixel_height,
            fps: resource.frame_rate.clone().unwrap_or(RationalRate {
                numerator: 30,
                denominator: 1,
            }),
        },
        |format| SelectedCaptureFormat {
            width: format.width,
            height: format.height,
            fps: RationalRate {
                numerator: (format.fps * RATE_SCALE as f64).round().max(1.0) as u64,
                denominator: RATE_SCALE,
            },
        },
    );
    CaptureMetadata {
        device_id: device_id.to_owned(),
        selected_format,
    }
}

#[tauri::command]
fn get_camera_status(state: tauri::State<'_, AppState>) -> Result<CameraStatus, String> {
    let camera = state
        .camera
        .lock()
        .map_err(|_| "camera state lock poisoned")?;
    Ok(CameraStatus {
        state: camera.state(),
        mode: camera.mode(),
    })
}

#[cfg(not(target_os = "android"))]
fn discovery(backend: &dyn CameraBackend) -> Result<CameraDiscovery, String> {
    let authorization = backend.authorization_status();
    let devices = backend.devices().map_err(|error| error.to_string())?;
    Ok(CameraDiscovery {
        authorization,
        devices,
    })
}

#[tauri::command]
fn get_camera_discovery(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<CameraDiscovery, String> {
    #[cfg(target_os = "android")]
    {
        let _ = state;
        let result = android_camera::discovery(&app)?;
        return Ok(CameraDiscovery {
            authorization: result.authorization,
            devices: result.devices,
        });
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        discovery(state.backend.as_ref())
    }
}

#[tauri::command]
fn get_camera_capabilities(
    device_id: String,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<CameraCapabilities, String> {
    #[cfg(target_os = "android")]
    {
        let _ = state;
        return android_camera::capabilities(&app, &device_id);
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        state
            .backend
            .capabilities(&device_id)
            .map_err(|error| error.to_string())
    }
}

#[tauri::command]
async fn apply_camera_format(
    width: u32,
    height: u32,
    fps: u32,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<PreviewFormat, String> {
    #[cfg(target_os = "android")]
    {
        if state
            .camera
            .lock()
            .map_err(|_| "camera state lock poisoned")?
            .state()
            != CameraState::Previewing
        {
            return Err("camera format can only change while previewing".into());
        }
        let active = android_camera::apply_format(&app, width, height, fps).await?;
        return Ok(active.into());
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        if state
            .camera
            .lock()
            .map_err(|_| "camera state lock poisoned")?
            .state()
            != CameraState::Previewing
        {
            return Err("camera format can only change while previewing".into());
        }
        let (session, device_id) = {
            let preview = state
                .preview
                .lock()
                .map_err(|_| "preview state lock poisoned")?;
            let runtime = preview.as_ref().ok_or("camera preview is not running")?;
            (Arc::clone(&runtime.session), runtime.device_id.clone())
        };
        let active = tauri::async_runtime::spawn_blocking(move || {
            session.set_active_format(width, height, fps)
        })
        .await
        .map_err(|error| format!("camera format task failed: {error}"))?
        .map_err(|error| error.to_string())?;
        let mut response: PreviewFormat = active.into();
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            let settings_result = settings_path(&app).and_then(|path| {
                save_format(&path, &device_id, StoredCameraFormat { width, height, fps })
            });
            response.settings_persisted = settings_result.is_ok();
            response.settings_warning = settings_result.err();
        }
        return Ok(response);
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    {
        let _ = (width, height, fps, app, state);
        Err("camera format selection is not implemented on this platform yet".into())
    }
}

#[tauri::command]
async fn set_camera_shutter(
    seconds: f64,
    state: tauri::State<'_, AppState>,
) -> Result<f64, String> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let session = {
            let preview = state
                .preview
                .lock()
                .map_err(|_| "preview state lock poisoned")?;
            Arc::clone(
                &preview
                    .as_ref()
                    .ok_or("camera preview is not running")?
                    .session,
            )
        };
        return tauri::async_runtime::spawn_blocking(move || session.set_shutter_seconds(seconds))
            .await
            .map_err(|error| format!("camera shutter task failed: {error}"))?
            .map_err(|error| error.to_string());
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        let _ = (seconds, state);
        Err("manual shutter is not implemented on this platform".into())
    }
}

#[tauri::command]
async fn set_camera_white_balance(
    kelvin: f32,
    state: tauri::State<'_, AppState>,
) -> Result<f32, String> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let session = {
            let preview = state
                .preview
                .lock()
                .map_err(|_| "preview state lock poisoned")?;
            Arc::clone(
                &preview
                    .as_ref()
                    .ok_or("camera preview is not running")?
                    .session,
            )
        };
        return tauri::async_runtime::spawn_blocking(move || {
            session.set_white_balance_kelvin(kelvin)
        })
        .await
        .map_err(|error| format!("camera white balance task failed: {error}"))?
        .map_err(|error| error.to_string());
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        let _ = (kelvin, state);
        Err("manual white balance is not implemented on this platform".into())
    }
}

#[tauri::command]
async fn set_camera_iso(iso: f32, state: tauri::State<'_, AppState>) -> Result<f32, String> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let session = {
            let preview = state
                .preview
                .lock()
                .map_err(|_| "preview state lock poisoned")?;
            Arc::clone(
                &preview
                    .as_ref()
                    .ok_or("camera preview is not running")?
                    .session,
            )
        };
        return tauri::async_runtime::spawn_blocking(move || session.set_iso(iso))
            .await
            .map_err(|error| format!("camera ISO task failed: {error}"))?
            .map_err(|error| error.to_string());
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        let _ = (iso, state);
        Err("manual ISO is not implemented on this platform".into())
    }
}

#[tauri::command]
async fn set_camera_zoom(factor: f32, state: tauri::State<'_, AppState>) -> Result<f32, String> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let session = {
            let preview = state
                .preview
                .lock()
                .map_err(|_| "preview state lock poisoned")?;
            Arc::clone(
                &preview
                    .as_ref()
                    .ok_or("camera preview is not running")?
                    .session,
            )
        };
        return tauri::async_runtime::spawn_blocking(move || session.set_zoom_factor(factor))
            .await
            .map_err(|error| format!("camera zoom task failed: {error}"))?
            .map_err(|error| error.to_string());
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        let _ = (factor, state);
        Err("continuous camera zoom is not implemented on this platform".into())
    }
}

#[tauri::command]
async fn request_camera_authorization(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<CameraDiscovery, String> {
    #[cfg(target_os = "android")]
    {
        let _ = state;
        let result = android_camera::request_authorization(&app).await?;
        return Ok(CameraDiscovery {
            authorization: result.authorization,
            devices: result.devices,
        });
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        let backend = Arc::clone(&state.backend);
        tauri::async_runtime::spawn_blocking(move || {
            backend
                .request_authorization()
                .map_err(|error| error.to_string())?;
            discovery(backend.as_ref())
        })
        .await
        .map_err(|error| format!("camera authorization task failed: {error}"))?
    }
}

#[tauri::command]
fn get_microphone_authorization(app: tauri::AppHandle) -> CameraAuthorizationStatus {
    #[cfg(target_os = "android")]
    {
        return android_camera::microphone_authorization(&app)
            .unwrap_or(CameraAuthorizationStatus::Unavailable);
    }
    #[cfg(not(target_os = "android"))]
    let _ = app;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        return AppleCameraBackend.microphone_authorization_status();
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    CameraAuthorizationStatus::Unavailable
}

#[tauri::command]
async fn request_microphone_authorization(
    app: tauri::AppHandle,
) -> Result<CameraAuthorizationStatus, String> {
    #[cfg(target_os = "android")]
    {
        return android_camera::request_microphone_authorization(&app).await;
    }
    #[cfg(not(target_os = "android"))]
    let _ = app;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        return tauri::async_runtime::spawn_blocking(|| {
            AppleCameraBackend
                .request_microphone_authorization()
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| format!("microphone authorization task failed: {error}"))?;
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    Err("microphone authorization is unavailable on this platform".into())
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
async fn attach_preview_host(
    window: &tauri::WebviewWindow,
    session: Arc<AppleCaptureSession>,
    viewport: PreviewViewport,
) -> Result<PlatformPreviewHost, String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    window
        .with_webview(move |webview| {
            // Attach to WKWebView rather than the window content view. Tauri
            // resizes content-view children to the full window during layout,
            // while WebKit leaves this explicitly framed overlay unchanged.
            #[cfg(target_os = "macos")]
            let result = session.attach_to_ns_view(webview.inner(), viewport.into());
            #[cfg(target_os = "ios")]
            let result = session.attach_to_ui_view(webview.inner(), viewport.into());
            let result = result.map_err(|error| error.to_string());
            let _ = sender.send(result);
        })
        .map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || receiver.recv())
        .await
        .map_err(|error| format!("preview attachment task failed: {error}"))?
        .map_err(|_| "preview attachment channel closed".to_string())?
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
async fn stop_preview_runtime(
    window: &tauri::WebviewWindow,
    runtime: PreviewRuntime,
) -> Result<(), String> {
    #[cfg(target_os = "ios")]
    tauri::async_runtime::spawn_blocking(move || runtime.gpu_preview.stop())
        .await
        .map_err(|e| e.to_string())?;
    let (sender, receiver) = std::sync::mpsc::channel();
    window
        .run_on_main_thread(move || {
            let result = runtime.host.detach().map_err(|error| error.to_string());
            let _ = sender.send((runtime.session, result));
        })
        .map_err(|error| error.to_string())?;
    let (session, detach_result) = tauri::async_runtime::spawn_blocking(move || receiver.recv())
        .await
        .map_err(|error| format!("preview detach task failed: {error}"))?
        .map_err(|_| "preview detach channel closed".to_string())?;
    detach_result?;
    tauri::async_runtime::spawn_blocking(move || session.stop())
        .await
        .map_err(|error| format!("camera stop task failed: {error}"))?;
    Ok(())
}

#[tauri::command]
async fn start_camera_preview(
    device_id: String,
    viewport: PreviewViewport,
    orientation: CaptureOrientation,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> Result<PreviewStatus, String> {
    #[cfg(target_os = "android")]
    {
        state
            .camera
            .lock()
            .map_err(|_| "camera state lock poisoned")?
            .transition(CameraState::Starting)
            .map_err(|error| error.to_string())?;
        let result = android_camera::start_preview(
            window.app_handle(),
            &device_id,
            android_camera::PreviewViewport {
                x: viewport.x,
                y: viewport.y,
                width: viewport.width,
                height: viewport.height,
            },
        )
        .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                let _ = state
                    .camera
                    .lock()
                    .map_err(|_| "camera state lock poisoned")?
                    .transition(CameraState::Failed);
                return Err(error);
            }
        };
        let applied_orientation =
            android_camera::set_orientation(window.app_handle(), orientation)?;
        state
            .camera
            .lock()
            .map_err(|_| "camera state lock poisoned")?
            .transition(CameraState::Previewing)
            .map_err(|error| error.to_string())?;
        return Ok(PreviewStatus {
            running: result.running,
            device_id: result.device_id,
            active_format: result.active_format.map(Into::into),
            format_restored: result.format_restored,
            settings_warning: result.settings_warning,
            orientation: applied_orientation,
        });
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        if state
            .camera
            .lock()
            .map_err(|_| "camera state lock poisoned")?
            .state()
            == CameraState::Recording
        {
            return Err("cannot replace camera preview while recording".into());
        }
        let previous = state
            .preview
            .lock()
            .map_err(|_| "preview state lock poisoned")?
            .take();
        if let Some(previous) = previous {
            stop_preview_runtime(&window, previous).await?;
            let mut camera = state
                .camera
                .lock()
                .map_err(|_| "camera state lock poisoned")?;
            if camera.state() == CameraState::Previewing {
                camera
                    .transition(CameraState::Stopping)
                    .and_then(|_| camera.transition(CameraState::Idle))
                    .map_err(|error| error.to_string())?;
            }
        }

        state
            .camera
            .lock()
            .map_err(|_| "camera state lock poisoned")?
            .transition(CameraState::Starting)
            .map_err(|error| error.to_string())?;

        let requested_id = device_id.clone();
        let session = tauri::async_runtime::spawn_blocking(move || {
            let session = AppleCaptureSession::new(&requested_id)?;
            // Audio metering needs a live audio connection before recording.
            // Lack of microphone authorization must not block still preview.
            let _ = session.enable_audio_input();
            Ok::<_, camera_core::CameraError>(Arc::new(session))
        })
        .await
        .map_err(|error| format!("camera configuration task failed: {error}"))?
        .map_err(|error| error.to_string())?;

        let host = match attach_preview_host(&window, Arc::clone(&session), viewport).await {
            Ok(host) => host,
            Err(error) => {
                let _ = state
                    .camera
                    .lock()
                    .map_err(|_| "camera state lock poisoned")?
                    .transition(CameraState::Failed);
                return Err(error);
            }
        };
        let start_session = Arc::clone(&session);
        tauri::async_runtime::spawn_blocking(move || start_session.start())
            .await
            .map_err(|error| format!("camera start task failed: {error}"))?;
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let (stored_format, mut settings_warning) = match settings_path(window.app_handle())
            .and_then(|path| load_format(&path, &device_id))
        {
            Ok(format) => (format, None),
            Err(error) => (None, Some(error)),
        };
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let mut format_restored = false;
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let active_format = if let Some(stored) = stored_format {
            let restore_session = Arc::clone(&session);
            match tauri::async_runtime::spawn_blocking(move || {
                restore_session.set_active_format(stored.width, stored.height, stored.fps)
            })
            .await
            .map_err(|error| format!("camera format restore task failed: {error}"))?
            {
                Ok(active) => {
                    format_restored = true;
                    active
                }
                Err(error) => {
                    settings_warning =
                        Some(format!("stored camera format was not restored: {error}"));
                    session.active_format()
                }
            }
        } else {
            session.active_format()
        };
        let orientation_session = Arc::clone(&session);
        let orientation = tauri::async_runtime::spawn_blocking(move || {
            orientation_session.set_capture_orientation(orientation)
        })
        .await
        .map_err(|error| format!("camera orientation task failed: {error}"))?
        .map_err(|error| error.to_string())?;

        state
            .camera
            .lock()
            .map_err(|_| "camera state lock poisoned")?
            .transition(CameraState::Previewing)
            .map_err(|error| error.to_string())?;
        #[cfg(target_os = "ios")]
        let gpu_preview = native_preview::Worker::start(
            window.clone(),
            host,
            session.clone(),
            state.renderer.clone(),
            state.imaging_document.clone(),
            luts_directory(window.app_handle()),
        );
        *state
            .preview
            .lock()
            .map_err(|_| "preview state lock poisoned")? = Some(PreviewRuntime {
            #[cfg(target_os = "ios")]
            gpu_preview,
            session,
            host,
            device_id: device_id.clone(),
        });
        state.renderer.activate();
        return Ok(PreviewStatus {
            running: true,
            device_id,
            active_format: Some(active_format.into()),
            format_restored,
            settings_warning,
            orientation,
        });
    }

    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    {
        let _ = (device_id, viewport, orientation, window, state);
        Err("native preview is not implemented on this platform yet".into())
    }
}

#[tauri::command]
async fn set_camera_orientation(
    orientation: CaptureOrientation,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<CaptureOrientation, String> {
    #[cfg(target_os = "android")]
    {
        let _ = state;
        return android_camera::set_orientation(&app, orientation);
    }
    #[cfg(not(target_os = "android"))]
    let _ = app;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let session = {
            let preview = state
                .preview
                .lock()
                .map_err(|_| "preview state lock poisoned")?;
            let Some(runtime) = preview.as_ref() else {
                return Err("camera preview is not running".into());
            };
            Arc::clone(&runtime.session)
        };
        return tauri::async_runtime::spawn_blocking(move || {
            session.set_capture_orientation(orientation)
        })
        .await
        .map_err(|error| format!("camera orientation task failed: {error}"))?
        .map_err(|error| error.to_string());
    }

    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    {
        let _ = (orientation, state);
        Err("camera orientation is not implemented on this platform yet".into())
    }
}

#[tauri::command]
fn resize_camera_preview(
    viewport: PreviewViewport,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        let _ = state;
        return android_camera::resize_preview(
            window.app_handle(),
            android_camera::PreviewViewport {
                x: viewport.x,
                y: viewport.y,
                width: viewport.width,
                height: viewport.height,
            },
        );
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let preview = state
            .preview
            .lock()
            .map_err(|_| "preview state lock poisoned")?;
        let Some(runtime) = preview.as_ref() else {
            return Ok(());
        };
        let session = Arc::clone(&runtime.session);
        let host = runtime.host;
        window
            .run_on_main_thread(move || {
                #[cfg(target_os = "macos")]
                let result = session.resize_ns_view(host, viewport.into());
                #[cfg(target_os = "ios")]
                let result = session.resize_ui_view(host, viewport.into());
                let _ = result;
            })
            .map_err(|error| error.to_string())?;
        return Ok(());
    }

    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    {
        let _ = (viewport, window, state);
        Ok(())
    }
}

#[tauri::command]
async fn stop_camera_preview(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        android_camera::stop_preview(window.app_handle())?;
        let mut camera = state
            .camera
            .lock()
            .map_err(|_| "camera state lock poisoned")?;
        if camera.state() == CameraState::Previewing {
            camera
                .transition(CameraState::Stopping)
                .and_then(|_| camera.transition(CameraState::Idle))
                .map_err(|error| error.to_string())?;
        }
        return Ok(());
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        if state
            .camera
            .lock()
            .map_err(|_| "camera state lock poisoned")?
            .state()
            == CameraState::Recording
        {
            return Err("stop video recording before closing the preview".into());
        }
        let renderer = Arc::clone(&state.renderer);
        // Cache cleanup must not block the WebView/main thread or prevent camera stop.
        let _ = tauri::async_runtime::spawn_blocking(move || renderer.release_images()).await;
        let runtime = state
            .preview
            .lock()
            .map_err(|_| "preview state lock poisoned")?
            .take();
        if let Some(runtime) = runtime {
            stop_preview_runtime(&window, runtime).await?;
            let mut camera = state
                .camera
                .lock()
                .map_err(|_| "camera state lock poisoned")?;
            if camera.state() == CameraState::Previewing {
                camera
                    .transition(CameraState::Stopping)
                    .and_then(|_| camera.transition(CameraState::Idle))
                    .map_err(|error| error.to_string())?;
            }
        }
        return Ok(());
    }

    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    {
        let _ = (window, state);
        Ok(())
    }
}

#[tauri::command]
async fn capture_photo(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<CaptureReceipt, String> {
    let settings = capture_settings_snapshot(&state)?;
    let policy = settings.policy;
    let shutter_sound = settings.shutter_sound;
    #[cfg(target_os = "android")]
    {
        {
            let camera = state
                .camera
                .lock()
                .map_err(|_| "camera state lock poisoned")?;
            if camera.state() != CameraState::Previewing {
                return Err("camera preview is not ready".into());
            }
            if camera.mode() != CameraMode::Still {
                return Err("photo capture requires still mode".into());
            }
        }
        let captures = captures_directory(&app)?;
        ensure_capture_capacity(&captures, PHOTO_ESTIMATED_BYTES)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("system clock error: {error}"))?;
        let id = format!("UFC-{}-{:09}", now.as_secs(), now.subsec_nanos());
        let destination = captures.join(format!("{id}.jpg"));
        let temporary = captures.join(".incomplete").join(format!("{id}.jpg"));
        let output = android_camera::capture_photo(&app, &temporary).await?;
        if output.path != temporary {
            return Err("photo output completed at an unexpected path".into());
        }
        let probe_path = output.path;
        let device_id = output.device_id;
        let active_format = output.active_format;
        let destination_for_asset = destination.clone();
        let asset_id = id.clone();
        let asset_result = tauri::async_runtime::spawn_blocking(move || {
            let resource = probe_media_resource(&probe_path, CapturedMediaType::Photo)?;
            let capture = capture_metadata_from_resource(&device_id, &resource, active_format);
            CapturedAsset::from_probed_resource(
                asset_id,
                CapturedMediaType::Photo,
                resource,
                destination_for_asset,
                capture,
            )
        })
        .await
        .map_err(|error| format!("photo validation task failed: {error}"))?;
        let asset = match asset_result {
            Ok(asset) => asset,
            Err(error) => {
                let message = error.to_string();
                let _ = MediaIndex::new(&captures).record_failed(
                    id,
                    CapturedMediaType::Photo,
                    &temporary,
                    &message,
                );
                return Err(message);
            }
        };
        finalize_captured_asset(&temporary, &destination, &asset)?;
        return Ok(complete_capture(&app, asset, policy, Some(shutter_sound)).await);
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        // Resolve and freeze the selected table before the exposure starts.
        let lut_id = settings.selected_lut;
        let look = match Some(lut_id.as_str()).filter(|id| *id != "none") {
            Some(id) => Some((
                id.to_owned(),
                lut_catalog::payload(&luts_directory(&app)?, id)?,
            )),
            None => None,
        };
        {
            let camera = state
                .camera
                .lock()
                .map_err(|_| "camera state lock poisoned")?;
            if camera.state() != CameraState::Previewing {
                return Err("camera preview is not ready".into());
            }
            if camera.mode() != CameraMode::Still {
                return Err("photo capture requires still mode".into());
            }
        }

        let (session, device_id, active_format) = {
            let preview = state
                .preview
                .lock()
                .map_err(|_| "preview state lock poisoned")?;
            let runtime = preview.as_ref().ok_or("camera preview is not running")?;
            (
                Arc::clone(&runtime.session),
                runtime.device_id.clone(),
                runtime.session.active_format(),
            )
        };
        let captures = captures_directory(&app)?;
        ensure_capture_capacity(&captures, PHOTO_ESTIMATED_BYTES)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("system clock error: {error}"))?;
        let id = format!("UFC-{}-{:09}", now.as_secs(), now.subsec_nanos());
        let destination = captures.join(format!("{id}.jpg"));
        let temporary = captures.join(".incomplete").join(format!("{id}.jpg"));
        let temporary_for_capture = temporary.clone();
        let path = tauri::async_runtime::spawn_blocking(move || {
            session.capture_photo(
                temporary_for_capture,
                shutter_sound == imaging_document::ShutterSound::Silent,
            )
        })
        .await
        .map_err(|error| format!("photo capture task failed: {error}"))?
        .map_err(|error| error.to_string())?;
        let capture = CaptureMetadata {
            device_id,
            selected_format: selected_capture_format(active_format),
        };
        let destination_for_asset = destination.clone();
        let failure_id = id.clone();
        let renderer = Arc::clone(&state.renderer);
        let asset_result = tauri::async_runtime::spawn_blocking(move || {
            let mut applied_lut = None;
            if let Some((lut_id, lut)) = look {
                let rendered = path.with_extension("look.jpg");
                if rendered.exists() {
                    return Err(camera_core::CameraError(
                        "look output already exists; capture retained".into(),
                    ));
                }
                let result = renderer
                    .render(&path, &rendered, &lut)
                    .and_then(|_| {
                        probe_media_resource(&rendered, CapturedMediaType::Photo)
                            .map(|_| ())
                            .map_err(|e| e.to_string())
                    })
                    .and_then(|_| {
                        std::fs::File::open(&rendered)
                            .and_then(|file| file.sync_all())
                            .map_err(|e| e.to_string())
                    });
                if let Err(error) = result {
                    let _ = std::fs::remove_file(&rendered);
                    return Err(camera_core::CameraError(format!(
                        "photo LUT render failed; unprocessed capture retained: {error}"
                    )));
                }
                std::fs::rename(&rendered, &path)
                    .map_err(|e| camera_core::CameraError(e.to_string()))?;
                applied_lut = Some(lut.provenance(&lut_id));
            }
            let mut resource = probe_media_resource(&path, CapturedMediaType::Photo)?;
            resource.color.applied_lut = applied_lut;
            CapturedAsset::from_probed_resource(
                id,
                CapturedMediaType::Photo,
                resource,
                destination_for_asset,
                capture,
            )
        })
        .await
        .map_err(|error| format!("photo validation task failed: {error}"))?;
        let asset = match asset_result {
            Ok(asset) => asset,
            Err(error) => {
                let message = error.to_string();
                let _ = MediaIndex::new(&captures).record_failed(
                    failure_id,
                    CapturedMediaType::Photo,
                    &temporary,
                    &message,
                );
                return Err(message);
            }
        };
        finalize_captured_asset(&temporary, &destination, &asset)?;
        return Ok(complete_capture(&app, asset, policy, Some(shutter_sound)).await);
    }

    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    {
        let _ = (app, state);
        Err("photo capture is not implemented on this platform yet".into())
    }
}

#[tauri::command]
async fn start_video_recording(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let policy = capture_settings_snapshot(&state)?.policy;
    #[cfg(target_os = "android")]
    {
        {
            let camera = state
                .camera
                .lock()
                .map_err(|_| "camera state lock poisoned")?;
            if camera.state() != CameraState::Previewing {
                return Err("camera preview is not ready".into());
            }
            if camera.mode() != CameraMode::Video {
                return Err("video recording requires video mode".into());
            }
        }
        if android_camera::microphone_authorization(&app)? != CameraAuthorizationStatus::Authorized
        {
            return Err("microphone access is not authorized".into());
        }
        let captures = captures_directory(&app)?;
        ensure_capture_capacity(&captures, VIDEO_MINIMUM_ESTIMATED_BYTES)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("system clock error: {error}"))?;
        let id = format!("UFC-{}-{:09}", now.as_secs(), now.subsec_nanos());
        let filename = format!("{id}.mp4");
        let temporary = captures.join(".incomplete").join(&filename);
        let destination = captures.join(filename);
        android_camera::start_video(
            &app,
            &temporary,
            true,
            CAPTURE_STORAGE_RESERVE_BYTES.saturating_add(VIDEO_MINIMUM_ESTIMATED_BYTES),
        )
        .await?;
        state
            .camera
            .lock()
            .map_err(|_| "camera state lock poisoned")?
            .transition(CameraState::Recording)
            .map_err(|error| error.to_string())?;
        *state
            .pending_movie
            .lock()
            .map_err(|_| "movie state lock poisoned")? = Some(PendingMovie {
            policy,
            id,
            temporary,
            destination,
        });
        return Ok(());
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        {
            let camera = state
                .camera
                .lock()
                .map_err(|_| "camera state lock poisoned")?;
            if camera.state() != CameraState::Previewing {
                return Err("camera preview is not ready".into());
            }
            if camera.mode() != CameraMode::Video {
                return Err("video recording requires video mode".into());
            }
        }
        if AppleCameraBackend.microphone_authorization_status()
            != CameraAuthorizationStatus::Authorized
        {
            return Err("microphone access is not authorized".into());
        }
        let (session, device_id, active_format) = {
            let preview = state
                .preview
                .lock()
                .map_err(|_| "preview state lock poisoned")?;
            let runtime = preview.as_ref().ok_or("camera preview is not running")?;
            (
                Arc::clone(&runtime.session),
                runtime.device_id.clone(),
                runtime.session.active_format(),
            )
        };
        let captures = captures_directory(&app)?;
        ensure_capture_capacity(&captures, VIDEO_MINIMUM_ESTIMATED_BYTES)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("system clock error: {error}"))?;
        let id = format!("UFC-{}-{:09}", now.as_secs(), now.subsec_nanos());
        let monitor_id = id.clone();
        let filename = format!("{id}.mov");
        let temporary = captures.join(".incomplete").join(&filename);
        let destination = captures.join(filename);
        let recording_session = Arc::clone(&session);
        let temporary_for_task = temporary.clone();
        tauri::async_runtime::spawn_blocking(move || {
            recording_session.enable_audio_input()?;
            recording_session.start_recording(temporary_for_task)
        })
        .await
        .map_err(|error| format!("video recording start task failed: {error}"))?
        .map_err(|error| error.to_string())?;
        state
            .camera
            .lock()
            .map_err(|_| "camera state lock poisoned")?
            .transition(CameraState::Recording)
            .map_err(|error| error.to_string())?;
        *state
            .pending_movie
            .lock()
            .map_err(|_| "movie state lock poisoned")? = Some(PendingMovie {
            policy,
            id,
            temporary,
            destination,
            capture: CaptureMetadata {
                device_id,
                selected_format: selected_capture_format(active_format),
            },
        });
        start_apple_storage_monitor(app, session, monitor_id, captures);
        return Ok(());
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    {
        let _ = (app, state);
        Err("video recording is not implemented on this platform yet".into())
    }
}

#[tauri::command]
async fn stop_video_recording(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<CaptureReceipt, String> {
    #[cfg(target_os = "android")]
    {
        {
            let mut camera = state
                .camera
                .lock()
                .map_err(|_| "camera state lock poisoned")?;
            if camera.state() != CameraState::Recording {
                return Err("video recording is not active".into());
            }
            camera
                .transition(CameraState::Stopping)
                .map_err(|error| error.to_string())?;
        }
        let result: Result<CaptureReceipt, String> = async {
            let pending = state
                .pending_movie
                .lock()
                .map_err(|_| "movie state lock poisoned")?
                .take()
                .ok_or("movie destination is unavailable")?;
            let output = android_camera::stop_video(&app).await?;
            if output.path != pending.temporary {
                return Err("movie output completed at an unexpected path".into());
            }
            let probe_path = pending.temporary.clone();
            let destination_for_asset = pending.destination.clone();
            let asset_id = pending.id.clone();
            let device_id = output.device_id;
            let active_format = output.active_format;
            let asset_result = tauri::async_runtime::spawn_blocking(move || {
                let resource = probe_media_resource(&probe_path, CapturedMediaType::Video)?;
                let capture = capture_metadata_from_resource(&device_id, &resource, active_format);
                CapturedAsset::from_probed_resource(
                    asset_id,
                    CapturedMediaType::Video,
                    resource,
                    destination_for_asset,
                    capture,
                )
            })
            .await
            .map_err(|error| format!("movie validation task failed: {error}"))?;
            let asset = match asset_result {
                Ok(asset) => asset,
                Err(error) => {
                    let message = error.to_string();
                    let captures = pending
                        .destination
                        .parent()
                        .ok_or("movie destination has no captures directory")?;
                    let _ = MediaIndex::new(captures).record_failed(
                        pending.id,
                        CapturedMediaType::Video,
                        &pending.temporary,
                        &message,
                    );
                    return Err(message);
                }
            };
            finalize_captured_asset(&pending.temporary, &pending.destination, &asset)?;
            state
                .camera
                .lock()
                .map_err(|_| "camera state lock poisoned")?
                .transition(CameraState::Previewing)
                .map_err(|error| error.to_string())?;
            Ok(complete_capture(&app, asset, pending.policy, None).await)
        }
        .await;
        if result.is_err() {
            if let Ok(mut camera) = state.camera.lock() {
                let _ = camera.transition(CameraState::Failed);
            }
        }
        return result;
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let _ = app;
        {
            let mut camera = state
                .camera
                .lock()
                .map_err(|_| "camera state lock poisoned")?;
            if camera.state() != CameraState::Recording {
                return Err("video recording is not active".into());
            }
            camera
                .transition(CameraState::Stopping)
                .map_err(|error| error.to_string())?;
        }
        let result: Result<CaptureReceipt, String> = async {
            let pending = state
                .pending_movie
                .lock()
                .map_err(|_| "movie state lock poisoned")?
                .take()
                .ok_or("movie destination is unavailable")?;
            let session = {
                let preview = state
                    .preview
                    .lock()
                    .map_err(|_| "preview state lock poisoned")?;
                Arc::clone(
                    &preview
                        .as_ref()
                        .ok_or("camera preview is not running")?
                        .session,
                )
            };
            let temporary = tauri::async_runtime::spawn_blocking(move || session.stop_recording())
                .await
                .map_err(|error| format!("video recording stop task failed: {error}"))?
                .map_err(|error| error.to_string())?;
            if temporary != pending.temporary {
                return Err("movie output completed at an unexpected path".into());
            }
            let probe_path = pending.temporary.clone();
            let destination_for_asset = pending.destination.clone();
            let asset_id = pending.id.clone();
            let capture = pending.capture.clone();
            let asset_result = tauri::async_runtime::spawn_blocking(move || {
                let resource = probe_media_resource(&probe_path, CapturedMediaType::Video)?;
                CapturedAsset::from_probed_resource(
                    asset_id,
                    CapturedMediaType::Video,
                    resource,
                    destination_for_asset,
                    capture,
                )
            })
            .await
            .map_err(|error| format!("movie validation task failed: {error}"))?;
            let asset = match asset_result {
                Ok(asset) => asset,
                Err(error) => {
                    let message = error.to_string();
                    let captures = pending
                        .destination
                        .parent()
                        .ok_or("movie destination has no captures directory")?;
                    let _ = MediaIndex::new(captures).record_failed(
                        pending.id,
                        CapturedMediaType::Video,
                        &pending.temporary,
                        &message,
                    );
                    return Err(message);
                }
            };
            finalize_captured_asset(&pending.temporary, &pending.destination, &asset)?;
            state
                .camera
                .lock()
                .map_err(|_| "camera state lock poisoned")?
                .transition(CameraState::Previewing)
                .map_err(|error| error.to_string())?;
            Ok(complete_capture(&app, asset, pending.policy, None).await)
        }
        .await;
        if result.is_err() {
            if let Ok(mut camera) = state.camera.lock() {
                let _ = camera.transition(CameraState::Failed);
            }
        }
        return result;
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    {
        let _ = (app, state);
        Err("video recording is not implemented on this platform yet".into())
    }
}

#[tauri::command]
fn select_camera_mode(mode: CameraMode, state: tauri::State<'_, AppState>) -> Result<(), String> {
    state
        .camera
        .lock()
        .map_err(|_| "camera state lock poisoned")?
        .select_mode(mode)
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn get_imaging_pipeline_contract() -> ImagingPipelineContract {
    ImagingPipelineContract {
        schema_version: 1,
        domains: vec![
            SignalDomain::SceneLight,
            SignalDomain::OpticalImage,
            SignalDomain::FilmLatentImage,
            SignalDomain::FilmDensity,
            SignalDomain::SensorRaw,
            SignalDomain::SceneLinear,
            SignalDomain::DisplayLinear,
            SignalDomain::DisplayEncoded,
        ],
    }
}

#[tauri::command]
fn start_nearby_discovery(
    request: StartNearbyDiscoveryRequest,
    state: tauri::State<'_, NearbyDiscoveryState>,
) -> Result<NearbyDiscoverySnapshot, String> {
    state.start(request)
}

#[tauri::command]
fn get_nearby_discovery(
    state: tauri::State<'_, NearbyDiscoveryState>,
) -> Result<NearbyDiscoverySnapshot, String> {
    state.snapshot()
}

#[tauri::command]
fn stop_nearby_discovery(
    state: tauri::State<'_, NearbyDiscoveryState>,
) -> Result<NearbyDiscoverySnapshot, String> {
    state.stop()
}

#[derive(Deserialize)]
struct PrepareNearbyApprovalRequest {
    peer_ephemeral_id: String,
    asset_id: String,
}

fn now_unix_ms() -> Result<u64, String> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system clock is before the Unix epoch")?
        .as_millis();
    u64::try_from(millis).map_err(|_| "system clock is outside supported range".into())
}

#[tauri::command]
fn prepare_nearby_approval(
    request: PrepareNearbyApprovalRequest,
    app: tauri::AppHandle,
    state: tauri::State<'_, NearbyDiscoveryState>,
) -> Result<NearbyDiscoverySnapshot, String> {
    let entry = MediaIndex::new(captures_directory(&app)?)
        .list()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|entry| entry.id == request.asset_id)
        .ok_or_else(|| "selected media asset was not found".to_owned())?;
    let asset = entry
        .asset
        .as_ref()
        .ok_or_else(|| "only finalized media can be shared".to_owned())?;
    state.prepare_approval(&request.peer_ephemeral_id, asset, now_unix_ms()?)
}

#[tauri::command]
fn approve_nearby_transfer(
    confirmation_code: String,
    state: tauri::State<'_, NearbyDiscoveryState>,
) -> Result<NearbyDiscoverySnapshot, String> {
    state.approve(&confirmation_code, now_unix_ms()?)
}

#[tauri::command]
fn cancel_nearby_approval(
    state: tauri::State<'_, NearbyDiscoveryState>,
) -> Result<NearbyDiscoverySnapshot, String> {
    state.cancel_approval()
}

#[tauri::command]
fn connect_nearby_transfer(
    state: tauri::State<'_, NearbyDiscoveryState>,
) -> Result<NearbyDiscoverySnapshot, String> {
    state.connect_outgoing()
}

#[tauri::command]
fn run_nearby_secure_transfer(
    app: tauri::AppHandle,
    state: tauri::State<'_, NearbyDiscoveryState>,
) -> Result<NearbyDiscoverySnapshot, String> {
    let captures = captures_directory(&app)?;
    let (available_bytes, _) = filesystem_capacity(&captures)?;
    state.run_secure_transfer(&captures, available_bytes)
}

#[tauri::command]
fn cancel_nearby_secure_transfer(
    state: tauri::State<'_, NearbyDiscoveryState>,
) -> Result<NearbyDiscoverySnapshot, String> {
    state.request_transfer_cancel()
}

#[tauri::command]
fn discard_nearby_partial(
    app: tauri::AppHandle,
    state: tauri::State<'_, NearbyDiscoveryState>,
) -> Result<NearbyDiscoverySnapshot, String> {
    let captures = captures_directory(&app)?;
    state.discard_failed_partial(&captures)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(target_os = "android")]
    let builder = builder.plugin(android_camera::init());
    builder
        .manage(AppState::default())
        .manage(NearbyDiscoveryState::default())
        .setup(|app| {
            // Keep each configured window a standalone WebviewWindow.
            let config = app
                .config()
                .app
                .windows
                .iter()
                .find(|config| config.label == "main")
                .ok_or("missing main WebviewWindow configuration")?;
            tauri::WebviewWindowBuilder::from_config(app, config)?.build()?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            #[cfg(target_os = "ios")]
            open_vpx_panel,
            get_imaging_document,
            set_imaging_lut,
            set_monitoring_settings,
            set_capture_policy,
            set_shutter_sound,
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            get_renderer_status,
            get_camera_status,
            get_camera_runtime_health,
            get_camera_monitor_snapshot,
            get_native_preview_status,
            get_camera_discovery,
            get_camera_capabilities,
            apply_camera_format,
            set_camera_shutter,
            set_camera_white_balance,
            set_camera_iso,
            set_camera_zoom,
            request_camera_authorization,
            get_microphone_authorization,
            request_microphone_authorization,
            start_camera_preview,
            resize_camera_preview,
            set_camera_orientation,
            stop_camera_preview,
            capture_photo,
            start_video_recording,
            stop_video_recording,
            select_camera_mode,
            get_imaging_pipeline_contract,
            get_capture_output_presets,
            get_lut_catalog,
            import_lut,
            get_lut_payload,
            get_capture_storage_status,
            get_media_index,
            get_media_photo_preview,
            delete_media_entry,
            export_photo_to_library,
            export_media_to_library_and_delete,
            export_all_photos_and_delete,
            reconcile_media_index,
            cleanup_media_entry,
            get_recoverable_cleanup_candidates,
            cleanup_media_entries,
            reinspect_media_entry,
            start_nearby_discovery,
            get_nearby_discovery,
            stop_nearby_discovery,
            prepare_nearby_approval,
            approve_nearby_transfer,
            cancel_nearby_approval,
            connect_nearby_transfer,
            run_nearby_secure_transfer,
            cancel_nearby_secure_transfer,
            discard_nearby_partial
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Universal Film Camera");
}

#[cfg(all(test, unix))]
mod storage_tests {
    use super::*;

    #[test]
    fn capture_capacity_preserves_reserve_at_the_exact_boundary() {
        let required = CAPTURE_STORAGE_RESERVE_BYTES + PHOTO_ESTIMATED_BYTES;
        assert!(!capture_capacity_ready(required - 1, PHOTO_ESTIMATED_BYTES));
        assert!(capture_capacity_ready(required, PHOTO_ESTIMATED_BYTES));
    }

    #[test]
    fn filesystem_capacity_reports_available_space_for_capture_directory() {
        let path = std::env::temp_dir().join(format!(
            "ufc-storage-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        let (available, total) = filesystem_capacity(&path).unwrap();
        assert!(available > 0);
        assert!(total >= available);
        std::fs::remove_dir(path).unwrap();
    }
}
