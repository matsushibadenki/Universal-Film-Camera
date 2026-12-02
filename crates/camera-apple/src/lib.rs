//! Apple camera discovery and authorization boundary.
//!
//! AVFoundation session objects and native input leases remain in Rust.
//! The legacy WebView effects fallback still requests small RGB preview samples.

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod native_frame;

#[cfg(target_os = "ios")]
pub type VPXVideoCallback = unsafe extern "C" fn(*const std::ffi::c_void, *const std::ffi::c_void);

#[cfg(target_os = "ios")]
static VPX_VIDEO_CALLBACK: std::sync::OnceLock<VPXVideoCallback> = std::sync::OnceLock::new();

#[cfg(target_os = "ios")]
pub fn register_vpx_video_callback(callback: VPXVideoCallback) {
    let _ = VPX_VIDEO_CALLBACK.set(callback);
}

use camera_core::{
    AudioCapability, CameraBackend, CameraCapabilities, CameraConfig, CameraDevice, CameraError,
    CameraMode, CameraSession, CaptureCodec, CaptureContainer, CaptureOutputCapability,
};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use camera_core::{
    CameraAuthorizationStatus, CameraFormatCapability, CameraZoomCapability, CaptureOrientation,
};

#[derive(Debug, Default)]
pub struct AppleCameraBackend;

#[derive(Debug, Clone, Copy)]
pub struct PreviewRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct ActiveCameraFormat {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
#[allow(deprecated)]
mod platform {
    use super::*;
    use block2::RcBlock;
    use dispatch2::{DispatchQueue, DispatchQueueAttr};
    use objc2::rc::Retained;
    use objc2::runtime::{Bool, ProtocolObject};
    use objc2::sel;
    use objc2::{AnyThread, DefinedClass, define_class, msg_send};
    use objc2_av_foundation::{
        AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice,
        AVCaptureDeviceDiscoverySession, AVCaptureDeviceInput, AVCaptureDevicePosition,
        AVCaptureDeviceTypeBuiltInTelephotoCamera, AVCaptureDeviceTypeBuiltInUltraWideCamera,
        AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDeviceTypeExternalUnknown,
        AVCaptureExposureMode, AVCaptureFileOutput, AVCaptureFileOutputRecordingDelegate,
        AVCaptureFocusMode, AVCaptureMovieFileOutput, AVCaptureOutput, AVCapturePhoto,
        AVCapturePhotoCaptureDelegate, AVCapturePhotoOutput, AVCapturePhotoSettings,
        AVCaptureSession, AVCaptureSessionPreset640x480, AVCaptureSessionPreset1280x720,
        AVCaptureSessionPreset1920x1080, AVCaptureSessionPresetInputPriority,
        AVCaptureVideoDataOutput, AVCaptureVideoDataOutputSampleBufferDelegate,
        AVCaptureVideoPreviewLayer, AVCaptureWhiteBalanceMode,
        AVCaptureWhiteBalanceTemperatureAndTintValues, AVLayerVideoGravityResizeAspectFill,
        AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo,
    };
    #[cfg(target_os = "ios")]
    use objc2_av_foundation::{
        AVCaptureDeviceTypeBuiltInDualCamera, AVCaptureDeviceTypeBuiltInDualWideCamera,
        AVCaptureDeviceTypeBuiltInTripleCamera, AVCaptureDeviceTypeBuiltInTrueDepthCamera,
    };
    use objc2_core_media::{
        CMSampleBuffer, CMTimeGetSeconds, CMTimeMakeWithSeconds,
        CMVideoFormatDescriptionGetDimensions,
    };
    use objc2_core_video::{
        CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane,
        CVPixelBufferGetBytesPerRow, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight,
        CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
        CVPixelBufferGetWidthOfPlane, CVPixelBufferIsPlanar, CVPixelBufferLockBaseAddress,
        CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
    };
    use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString, NSURL};
    use std::{
        collections::{BTreeMap, BTreeSet},
        fs,
        io::Write,
        path::{Path, PathBuf},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        time::Duration,
    };

    #[derive(Debug, Clone)]
    pub struct CameraMonitorSnapshot {
        pub red: Vec<u32>,
        pub green: Vec<u32>,
        pub blue: Vec<u32>,
        pub audio_db: Vec<f32>,
        pub frame_received: bool,
        pub preview_width: u32,
        pub preview_height: u32,
        pub preview_rgb: Vec<u8>,
    }

    impl Default for CameraMonitorSnapshot {
        fn default() -> Self {
            Self {
                red: vec![0; 32],
                green: vec![0; 32],
                blue: vec![0; 32],
                audio_db: Vec::new(),
                frame_received: false,
                preview_width: 0,
                preview_height: 0,
                preview_rgb: Vec::new(),
            }
        }
    }

    struct VideoMonitorDelegateIvars {
        #[cfg(target_os = "ios")]
        session: Option<objc2::rc::Weak<AVCaptureSession>>,
        snapshot: Arc<Mutex<CameraMonitorSnapshot>>,
        frames: Arc<crate::native_frame::NativeFrameMailbox>,
        preview_requested: Arc<AtomicBool>,
    }

    define_class!(
        #[unsafe(super = NSObject)]
        #[ivars = VideoMonitorDelegateIvars]
        struct VideoMonitorDelegate;

        unsafe impl NSObjectProtocol for VideoMonitorDelegate {}

        unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for VideoMonitorDelegate {
            #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
            unsafe fn capture_output(
                &self,
                _output: &AVCaptureOutput,
                sample_buffer: &CMSampleBuffer,
                _connection: &AVCaptureConnection,
            ) {
                let Some(buffer) = (unsafe { sample_buffer.image_buffer() }) else {
                    return;
                };
                #[cfg(target_os = "ios")]
                if let (Some(callback), Some(session)) = (
                    VPX_VIDEO_CALLBACK.get(),
                    self.ivars()
                        .session
                        .as_ref()
                        .and_then(objc2::rc::Weak::load),
                ) {
                    if let Some(clock) = unsafe { session.synchronizationClock() } {
                        // Both CoreMedia objects are borrowed for this synchronous call.
                        unsafe {
                            callback(
                                (sample_buffer as *const CMSampleBuffer).cast(),
                                (&*clock as *const objc2_core_media::CMClock).cast(),
                            )
                        };
                    }
                }
                self.process_buffer(buffer);
            }
        }
    );

    impl VideoMonitorDelegate {
        fn process_buffer(
            &self,
            buffer: objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
        ) {
            self.ivars().frames.publish(buffer.clone());
            // A WebView effects consumer requests one CPU sample at a time.
            // Clean native preview never allocates/converts this RGB image.
            let include_preview = self.ivars().preview_requested.swap(false, Ordering::AcqRel);
            let flags = CVPixelBufferLockFlags::ReadOnly;
            if unsafe { CVPixelBufferLockBaseAddress(&buffer, flags) } != 0 {
                return;
            }
            let planar = CVPixelBufferIsPlanar(&buffer);
            let width = if planar {
                CVPixelBufferGetWidthOfPlane(&buffer, 0)
            } else {
                CVPixelBufferGetWidth(&buffer)
            };
            let height = if planar {
                CVPixelBufferGetHeightOfPlane(&buffer, 0)
            } else {
                CVPixelBufferGetHeight(&buffer)
            };
            let row_bytes = if planar {
                CVPixelBufferGetBytesPerRowOfPlane(&buffer, 0)
            } else {
                CVPixelBufferGetBytesPerRow(&buffer)
            };
            let base = if planar {
                CVPixelBufferGetBaseAddressOfPlane(&buffer, 0)
            } else {
                CVPixelBufferGetBaseAddress(&buffer)
            } as *const u8;
            let is_bgra = CVPixelBufferGetPixelFormatType(&buffer) == kCVPixelFormatType_32BGRA;
            let mut red = vec![0u32; 32];
            let mut green = vec![0u32; 32];
            let mut blue = vec![0u32; 32];
            const PREVIEW_WIDTH: usize = 360;
            let preview_height = if include_preview && width > 0 {
                (PREVIEW_WIDTH * height / width).max(1)
            } else {
                0
            };
            let mut preview_rgb = vec![0u8; PREVIEW_WIDTH * preview_height * 3];
            if !base.is_null() && width > 0 && height > 0 {
                let step_x = (width / 160).max(1);
                let step_y = (height / 90).max(1);
                for y in (0..height).step_by(step_y) {
                    let row = unsafe { base.add(y * row_bytes) };
                    for x in (0..width).step_by(step_x) {
                        if is_bgra {
                            let pixel = unsafe { row.add(x * 4) };
                            blue[usize::from(unsafe { *pixel }) >> 3] += 1;
                            green[usize::from(unsafe { *pixel.add(1) }) >> 3] += 1;
                            red[usize::from(unsafe { *pixel.add(2) }) >> 3] += 1;
                        } else {
                            let bin = usize::from(unsafe { *row.add(x) }) >> 3;
                            red[bin] += 1;
                            green[bin] += 1;
                            blue[bin] += 1;
                        }
                    }
                }
                for target_y in 0..preview_height {
                    let source_y = target_y * height / preview_height;
                    for target_x in 0..PREVIEW_WIDTH {
                        let source_x = target_x * width / PREVIEW_WIDTH;
                        let destination = (target_y * PREVIEW_WIDTH + target_x) * 3;
                        if is_bgra {
                            let pixel = unsafe { base.add(source_y * row_bytes + source_x * 4) };
                            preview_rgb[destination] = unsafe { *pixel.add(2) };
                            preview_rgb[destination + 1] = unsafe { *pixel.add(1) };
                            preview_rgb[destination + 2] = unsafe { *pixel };
                        } else {
                            let y_value = unsafe { *base.add(source_y * row_bytes + source_x) };
                            let (cb, cr) = if CVPixelBufferIsPlanar(&buffer)
                                && CVPixelBufferGetWidthOfPlane(&buffer, 1) > 0
                            {
                                let chroma =
                                    CVPixelBufferGetBaseAddressOfPlane(&buffer, 1) as *const u8;
                                let chroma_row = CVPixelBufferGetBytesPerRowOfPlane(&buffer, 1);
                                let uv = unsafe {
                                    chroma.add((source_y / 2) * chroma_row + (source_x / 2) * 2)
                                };
                                (unsafe { *uv }, unsafe { *uv.add(1) })
                            } else {
                                (128, 128)
                            };
                            let y = (f32::from(y_value) - 16.0).max(0.0) * 1.164;
                            let cb = f32::from(cb) - 128.0;
                            let cr = f32::from(cr) - 128.0;
                            preview_rgb[destination] = (y + 1.596 * cr).clamp(0.0, 255.0) as u8;
                            preview_rgb[destination + 1] =
                                (y - 0.392 * cb - 0.813 * cr).clamp(0.0, 255.0) as u8;
                            preview_rgb[destination + 2] = (y + 2.017 * cb).clamp(0.0, 255.0) as u8;
                        }
                    }
                }
            }
            let _ = unsafe { CVPixelBufferUnlockBaseAddress(&buffer, flags) };
            if let Ok(mut snapshot) = self.ivars().snapshot.lock() {
                snapshot.red = red;
                snapshot.green = green;
                snapshot.blue = blue;
                snapshot.frame_received = true;
                if include_preview {
                    self.ivars().frames.record_cpu_rgb();
                    snapshot.preview_width = PREVIEW_WIDTH as u32;
                    snapshot.preview_height = preview_height as u32;
                    snapshot.preview_rgb = preview_rgb;
                }
            }
        }
        fn new(
            snapshot: Arc<Mutex<CameraMonitorSnapshot>>,
            frames: Arc<crate::native_frame::NativeFrameMailbox>,
            preview_requested: Arc<AtomicBool>,
            #[cfg(target_os = "ios")] session: Option<objc2::rc::Weak<AVCaptureSession>>,
        ) -> Retained<Self> {
            let this = Self::alloc().set_ivars(VideoMonitorDelegateIvars {
                #[cfg(target_os = "ios")]
                session,
                snapshot,
                frames,
                preview_requested,
            });
            unsafe { msg_send![super(this), init] }
        }
    }

    #[derive(Debug)]
    struct PhotoCaptureState {
        sender: Option<mpsc::Sender<Result<Vec<u8>, CameraError>>>,
        result: Option<Result<Vec<u8>, CameraError>>,
    }

    #[derive(Debug)]
    struct PhotoCaptureDelegateIvars {
        state: Mutex<PhotoCaptureState>,
    }

    fn describe_photo_error(error: &NSError) -> String {
        format!(
            "{} (domain={}, code={})",
            error.localizedDescription(),
            error.domain(),
            error.code()
        )
    }

    define_class!(
        // SAFETY: NSObject has no additional subclassing requirements. The
        // Rust ivars contain only a synchronized one-shot result sender.
        #[unsafe(super = NSObject)]
        #[ivars = PhotoCaptureDelegateIvars]
        struct PhotoCaptureDelegate;

        // SAFETY: NSObjectProtocol has no additional safety requirements.
        unsafe impl NSObjectProtocol for PhotoCaptureDelegate {}

        // SAFETY: The selector and parameter types match
        // AVCapturePhotoCaptureDelegate exactly. AVFoundation invokes this on
        // its callback queue, so the sender is protected by a Mutex.
        unsafe impl AVCapturePhotoCaptureDelegate for PhotoCaptureDelegate {
            #[unsafe(method(captureOutput:didFinishProcessingPhoto:error:))]
            fn did_finish_processing_photo(
                &self,
                _output: &AVCapturePhotoOutput,
                photo: &AVCapturePhoto,
                error: Option<&NSError>,
            ) {
                let result = if let Some(error) = error {
                    let description = describe_photo_error(error);
                    eprintln!("[camera-apple] photo processing failed: {description}");
                    Err(CameraError(description))
                } else {
                    unsafe { photo.fileDataRepresentation() }
                        .map(|data| data.to_vec())
                        .ok_or_else(|| CameraError("photo data representation was empty".into()))
                };
                if let Ok(mut state) = self.ivars().state.lock() {
                    state.result = Some(result);
                }
            }

            #[unsafe(method(captureOutput:didFinishCaptureForResolvedSettings:error:))]
            fn did_finish_capture(
                &self,
                _output: &AVCapturePhotoOutput,
                _resolved_settings: &objc2_av_foundation::AVCaptureResolvedPhotoSettings,
                error: Option<&NSError>,
            ) {
                if let Ok(mut state) = self.ivars().state.lock() {
                    let result = if let Some(error) = error {
                        let description = describe_photo_error(error);
                        eprintln!("[camera-apple] photo capture failed: {description}");
                        Err(CameraError(description))
                    } else {
                        state.result.take().unwrap_or_else(|| {
                            Err(CameraError(
                                "photo capture completed without image data".into(),
                            ))
                        })
                    };
                    if let Some(sender) = state.sender.take() {
                        let _ = sender.send(result);
                    }
                }
            }
        }
    );

    impl PhotoCaptureDelegate {
        fn new(sender: mpsc::Sender<Result<Vec<u8>, CameraError>>) -> Retained<Self> {
            let this = Self::alloc().set_ivars(PhotoCaptureDelegateIvars {
                state: Mutex::new(PhotoCaptureState {
                    sender: Some(sender),
                    result: None,
                }),
            });
            // SAFETY: NSObject's init signature is valid for this subclass.
            unsafe { msg_send![super(this), init] }
        }
    }

    #[derive(Debug)]
    enum MovieRecordingEvent {
        Started,
        Finished(Result<(), CameraError>),
    }

    #[derive(Debug)]
    struct MovieRecordingDelegateIvars {
        sender: mpsc::Sender<MovieRecordingEvent>,
    }

    define_class!(
        // SAFETY: NSObject has no additional subclassing requirements. The
        // delegate only forwards lifecycle events through a Rust channel.
        #[unsafe(super = NSObject)]
        #[ivars = MovieRecordingDelegateIvars]
        struct MovieRecordingDelegate;

        // SAFETY: NSObjectProtocol has no additional safety requirements.
        unsafe impl NSObjectProtocol for MovieRecordingDelegate {}

        // SAFETY: Both selectors and signatures match
        // AVCaptureFileOutputRecordingDelegate. Callbacks may arrive on an
        // arbitrary AVFoundation queue, and mpsc::Sender is thread-safe.
        unsafe impl AVCaptureFileOutputRecordingDelegate for MovieRecordingDelegate {
            #[unsafe(method(captureOutput:didStartRecordingToOutputFileAtURL:fromConnections:))]
            fn did_start_recording(
                &self,
                _output: &AVCaptureFileOutput,
                _file_url: &NSURL,
                _connections: &NSArray<objc2_av_foundation::AVCaptureConnection>,
            ) {
                let _ = self.ivars().sender.send(MovieRecordingEvent::Started);
            }

            #[unsafe(method(captureOutput:didFinishRecordingToOutputFileAtURL:fromConnections:error:))]
            fn did_finish_recording(
                &self,
                _output: &AVCaptureFileOutput,
                _output_file_url: &NSURL,
                _connections: &NSArray<objc2_av_foundation::AVCaptureConnection>,
                error: Option<&NSError>,
            ) {
                let result = error
                    .map(|error| CameraError(error.localizedDescription().to_string()))
                    .map_or(Ok(()), Err);
                let _ = self
                    .ivars()
                    .sender
                    .send(MovieRecordingEvent::Finished(result));
            }
        }
    );

    impl MovieRecordingDelegate {
        fn new(sender: mpsc::Sender<MovieRecordingEvent>) -> Retained<Self> {
            let this = Self::alloc().set_ivars(MovieRecordingDelegateIvars { sender });
            // SAFETY: NSObject's init signature is valid for this subclass.
            unsafe { msg_send![super(this), init] }
        }
    }

    struct MovieRecording {
        _delegate: Retained<MovieRecordingDelegate>,
        receiver: mpsc::Receiver<MovieRecordingEvent>,
        destination: PathBuf,
        stop_requested: Arc<AtomicBool>,
    }

    pub struct AppleCaptureSession {
        session: objc2::rc::Retained<AVCaptureSession>,
        video_device: objc2::rc::Retained<AVCaptureDevice>,
        photo_output: objc2::rc::Retained<AVCapturePhotoOutput>,
        movie_output: objc2::rc::Retained<AVCaptureMovieFileOutput>,
        _video_data_output: objc2::rc::Retained<AVCaptureVideoDataOutput>,
        _monitor_delegate: objc2::rc::Retained<VideoMonitorDelegate>,
        _monitor_queue: dispatch2::DispatchRetained<DispatchQueue>,
        monitor_snapshot: Arc<Mutex<CameraMonitorSnapshot>>,
        native_frames: Arc<crate::native_frame::NativeFrameMailbox>,
        preview_requested: Arc<AtomicBool>,
        preview_layer: objc2::rc::Retained<AVCaptureVideoPreviewLayer>,
        operation_lock: std::sync::Mutex<()>,
        orientation: std::sync::Mutex<CaptureOrientation>,
        photo_output_added: std::sync::Mutex<bool>,
        audio_input_added: std::sync::Mutex<bool>,
        recording: std::sync::Mutex<Option<MovieRecording>>,
    }

    // SAFETY: AVFoundation capture sessions are designed to be configured and
    // started from a dedicated serial queue. `operation_lock` serializes every
    // blocking session mutation exposed by this type, while preview-layer and
    // AppKit view mutations are guarded by `MainThreadMarker` in their methods.
    unsafe impl Send for AppleCaptureSession {}
    unsafe impl Sync for AppleCaptureSession {}

    impl AppleCaptureSession {
        pub fn new(device_id: &str) -> Result<Self, CameraError> {
            let unique_id = NSString::from_str(device_id);
            // SAFETY: The unique ID is copied for the duration of the class
            // method and the returned device is retained.
            let device = unsafe { AVCaptureDevice::deviceWithUniqueID(&unique_id) }
                .ok_or_else(|| CameraError(format!("camera device not found: {device_id}")))?;
            // SAFETY: AVFoundation validates device availability and returns
            // an NSError rather than leaving a partially initialized input.
            let input = unsafe { AVCaptureDeviceInput::deviceInputWithDevice_error(&device) }
                .map_err(|error| CameraError(error.localizedDescription().to_string()))?;
            // SAFETY: AVCaptureSession is an AnyThread Objective-C class.
            let session = unsafe { AVCaptureSession::new() };
            let photo_output = unsafe { AVCapturePhotoOutput::new() };
            let movie_output = unsafe { AVCaptureMovieFileOutput::new() };
            let video_data_output = unsafe { AVCaptureVideoDataOutput::new() };
            unsafe { video_data_output.setAlwaysDiscardsLateVideoFrames(true) };
            let monitor_snapshot = Arc::new(Mutex::new(CameraMonitorSnapshot::default()));
            let native_frames = Arc::new(crate::native_frame::NativeFrameMailbox::default());
            let preview_requested = Arc::new(AtomicBool::new(false));
            let monitor_delegate = VideoMonitorDelegate::new(
                Arc::clone(&monitor_snapshot),
                Arc::clone(&native_frames),
                Arc::clone(&preview_requested),
                #[cfg(target_os = "ios")]
                Some(objc2::rc::Weak::new(&session)),
            );
            let monitor_queue = DispatchQueue::new(
                "app.universalfilm.camera.monitor",
                DispatchQueueAttr::SERIAL,
            );
            unsafe {
                video_data_output.setSampleBufferDelegate_queue(
                    Some(ProtocolObject::from_ref(&*monitor_delegate)),
                    Some(&monitor_queue),
                );
            }
            unsafe {
                session.beginConfiguration();
                if !session.canAddInput(&input) {
                    session.commitConfiguration();
                    return Err(CameraError(
                        "camera input is not compatible with the session".into(),
                    ));
                }
                session.addInput(&input);
                if !session.canAddOutput(&photo_output) {
                    session.commitConfiguration();
                    return Err(CameraError(
                        "photo output is not compatible with the session".into(),
                    ));
                }
                session.addOutput(&photo_output);
                if !session.canAddOutput(&movie_output) {
                    session.commitConfiguration();
                    return Err(CameraError(
                        "movie output is not compatible with the session".into(),
                    ));
                }
                session.addOutput(&movie_output);
                if !session.canAddOutput(&video_data_output) {
                    session.commitConfiguration();
                    return Err(CameraError(
                        "video monitoring output is not compatible with the session".into(),
                    ));
                }
                session.addOutput(&video_data_output);
                session.commitConfiguration();
            }
            // SAFETY: The preview layer retains the configured session.
            let preview_layer = unsafe { AVCaptureVideoPreviewLayer::layerWithSession(&session) };
            let gravity = unsafe { AVLayerVideoGravityResizeAspectFill }
                .expect("AVLayerVideoGravityResizeAspectFill must be available");
            unsafe { preview_layer.setVideoGravity(gravity) };
            Ok(Self {
                session,
                video_device: device,
                photo_output,
                movie_output,
                _video_data_output: video_data_output,
                _monitor_delegate: monitor_delegate,
                _monitor_queue: monitor_queue,
                monitor_snapshot,
                native_frames,
                preview_requested,
                preview_layer,
                operation_lock: std::sync::Mutex::new(()),
                orientation: std::sync::Mutex::new(CaptureOrientation::default()),
                photo_output_added: std::sync::Mutex::new(true),
                audio_input_added: std::sync::Mutex::new(false),
                recording: std::sync::Mutex::new(None),
            })
        }

        pub fn start(&self) {
            let _guard = self
                .operation_lock
                .lock()
                .expect("capture session lock poisoned");
            // SAFETY: Configuration was committed in `new`; this blocking
            // method is called from a Tauri blocking worker.
            unsafe { self.session.startRunning() };
        }

        pub fn stop(&self) {
            let _guard = self
                .operation_lock
                .lock()
                .expect("capture session lock poisoned");
            // SAFETY: AVFoundation permits stopping an idle or running session.
            unsafe { self.session.stopRunning() };
            self.native_frames.clear();
            self.preview_requested.store(false, Ordering::Release);
            if let Ok(mut snapshot) = self.monitor_snapshot.lock() {
                snapshot.preview_rgb = Vec::new();
                snapshot.preview_width = 0;
                snapshot.preview_height = 0;
            }
        }

        pub fn is_running(&self) -> bool {
            unsafe { self.session.isRunning() }
        }

        pub fn monitor_snapshot(&self, include_preview: bool) -> CameraMonitorSnapshot {
            self.preview_requested
                .store(include_preview, Ordering::Release);
            let mut snapshot = self.monitor_snapshot.lock().map_or_else(
                |_| CameraMonitorSnapshot::default(),
                |mut value| {
                    if !include_preview {
                        value.preview_rgb = Vec::new();
                        value.preview_width = 0;
                        value.preview_height = 0;
                    }
                    CameraMonitorSnapshot {
                        red: value.red.clone(),
                        green: value.green.clone(),
                        blue: value.blue.clone(),
                        audio_db: value.audio_db.clone(),
                        frame_received: value.frame_received,
                        preview_width: value.preview_width,
                        preview_height: value.preview_height,
                        preview_rgb: if include_preview {
                            value.preview_rgb.clone()
                        } else {
                            Vec::new()
                        },
                    }
                },
            );
            if let Some(connection) = unsafe {
                self.movie_output
                    .connectionWithMediaType(audio_media_type())
            } {
                snapshot.audio_db = unsafe { connection.audioChannels() }
                    .iter()
                    .map(|channel| unsafe { channel.averagePowerLevel() })
                    .collect();
            }
            snapshot
        }

        /// Rust/GPU consumers only: never expose these leases via IPC.
        pub fn native_frames(&self) -> &Arc<crate::native_frame::NativeFrameMailbox> {
            &self.native_frames
        }

        pub fn active_format(&self) -> ActiveCameraFormat {
            // SAFETY: The session retains the device and has completed its
            // configuration before this query. Format objects are immutable.
            let format = unsafe { self.video_device.activeFormat() };
            let description = unsafe { format.formatDescription() };
            let dimensions = unsafe { CMVideoFormatDescriptionGetDimensions(&description) };
            let duration = unsafe { self.video_device.activeVideoMinFrameDuration() };
            let fps = if duration.value > 0 && duration.timescale > 0 {
                f64::from(duration.timescale) / duration.value as f64
            } else {
                unsafe { format.videoSupportedFrameRateRanges() }
                    .firstObject()
                    .map(|range| unsafe { range.maxFrameRate() })
                    .unwrap_or(0.0)
            };
            ActiveCameraFormat {
                width: dimensions.width.max(0) as u32,
                height: dimensions.height.max(0) as u32,
                fps,
            }
        }

        pub fn set_shutter_seconds(&self, seconds: f64) -> Result<f64, CameraError> {
            if !seconds.is_finite() || seconds <= 0.0 {
                return Err(CameraError("shutter duration must be positive".into()));
            }
            let _guard = self
                .operation_lock
                .lock()
                .map_err(|_| CameraError("capture session lock poisoned".into()))?;
            if !unsafe {
                self.video_device
                    .isExposureModeSupported(AVCaptureExposureMode::Custom)
            } {
                return Err(CameraError(
                    "manual shutter is not supported by this lens".into(),
                ));
            }
            unsafe { self.video_device.lockForConfiguration() }
                .map_err(|error| CameraError(error.localizedDescription().to_string()))?;
            let duration = unsafe { CMTimeMakeWithSeconds(seconds, 1_000_000_000) };
            let iso = unsafe { self.video_device.ISO() };
            unsafe {
                self.video_device
                    .setExposureModeCustomWithDuration_ISO_completionHandler(duration, iso, None);
                self.video_device.unlockForConfiguration();
            }
            Ok(seconds)
        }

        pub fn set_iso(&self, requested_iso: f32) -> Result<f32, CameraError> {
            if !requested_iso.is_finite() || requested_iso <= 0.0 {
                return Err(CameraError("ISO must be positive".into()));
            }
            let _guard = self
                .operation_lock
                .lock()
                .map_err(|_| CameraError("capture session lock poisoned".into()))?;
            if !unsafe {
                self.video_device
                    .isExposureModeSupported(AVCaptureExposureMode::Custom)
            } {
                return Err(CameraError(
                    "manual ISO is not supported by this lens".into(),
                ));
            }
            let format = unsafe { self.video_device.activeFormat() };
            let iso = requested_iso.clamp(unsafe { format.minISO() }, unsafe { format.maxISO() });
            unsafe { self.video_device.lockForConfiguration() }
                .map_err(|error| CameraError(error.localizedDescription().to_string()))?;
            let duration = unsafe { self.video_device.exposureDuration() };
            unsafe {
                self.video_device
                    .setExposureModeCustomWithDuration_ISO_completionHandler(duration, iso, None);
                self.video_device.unlockForConfiguration();
            }
            Ok(iso)
        }

        pub fn set_zoom_factor(&self, requested_factor: f32) -> Result<f32, CameraError> {
            if !requested_factor.is_finite() || requested_factor <= 0.0 {
                return Err(CameraError("zoom factor must be positive".into()));
            }
            let _guard = self
                .operation_lock
                .lock()
                .map_err(|_| CameraError("capture session lock poisoned".into()))?;
            if unsafe { self.video_device.position() } != AVCaptureDevicePosition::Back {
                return Err(CameraError(
                    "continuous zoom is available only for the rear camera".into(),
                ));
            }
            let multiplier = display_zoom_multiplier(&self.video_device);
            let minimum = unsafe { self.video_device.minAvailableVideoZoomFactor() } as f32;
            let maximum = unsafe { self.video_device.maxAvailableVideoZoomFactor() } as f32;
            if !minimum.is_finite() || !maximum.is_finite() || maximum <= minimum {
                return Err(CameraError("continuous zoom is not available".into()));
            }
            // The system may present a virtual camera's native factor 1.0 as
            // 0.5×. IPC uses that user-facing scale; AVFoundation receives the
            // corresponding native factor.
            let factor = (requested_factor / multiplier).clamp(minimum, maximum);
            unsafe { self.video_device.lockForConfiguration() }
                .map_err(|error| CameraError(error.localizedDescription().to_string()))?;
            unsafe {
                // A short native ramp keeps frequent range-input updates fluid
                // without snapping the preview between magnifications.
                self.video_device
                    .rampToVideoZoomFactor_withRate(factor.into(), 6.0);
                self.video_device.unlockForConfiguration();
            }
            Ok(factor * multiplier)
        }

        pub fn set_white_balance_kelvin(&self, kelvin: f32) -> Result<f32, CameraError> {
            if !kelvin.is_finite() || !(2_000.0..=10_000.0).contains(&kelvin) {
                return Err(CameraError(
                    "white balance must be between 2000K and 10000K".into(),
                ));
            }
            let _guard = self
                .operation_lock
                .lock()
                .map_err(|_| CameraError("capture session lock poisoned".into()))?;
            if !unsafe {
                self.video_device
                    .isWhiteBalanceModeSupported(AVCaptureWhiteBalanceMode::Locked)
            } || !unsafe {
                self.video_device
                    .isLockingWhiteBalanceWithCustomDeviceGainsSupported()
            } {
                return Err(CameraError(
                    "manual white balance is not supported by this lens".into(),
                ));
            }
            let values = AVCaptureWhiteBalanceTemperatureAndTintValues {
                temperature: kelvin,
                tint: 0.0,
            };
            let mut gains = unsafe {
                self.video_device
                    .deviceWhiteBalanceGainsForTemperatureAndTintValues(values)
            };
            let max_gain = unsafe { self.video_device.maxWhiteBalanceGain() };
            gains.redGain = gains.redGain.clamp(1.0, max_gain);
            gains.greenGain = gains.greenGain.clamp(1.0, max_gain);
            gains.blueGain = gains.blueGain.clamp(1.0, max_gain);
            unsafe { self.video_device.lockForConfiguration() }
                .map_err(|error| CameraError(error.localizedDescription().to_string()))?;
            unsafe {
                self.video_device
                    .setWhiteBalanceModeLockedWithDeviceWhiteBalanceGains_completionHandler(
                        gains, None,
                    );
                self.video_device.unlockForConfiguration();
            }
            Ok(kelvin)
        }

        pub fn set_active_format(
            &self,
            width: u32,
            height: u32,
            requested_fps: u32,
        ) -> Result<ActiveCameraFormat, CameraError> {
            let _guard = self
                .operation_lock
                .lock()
                .map_err(|_| CameraError("capture session lock poisoned".into()))?;
            if self
                .recording
                .lock()
                .map_err(|_| CameraError("movie recording lock poisoned".into()))?
                .is_some()
            {
                return Err(CameraError("cannot change format while recording".into()));
            }

            self.set_active_format_locked(width, height, requested_fps)
        }

        fn set_active_format_locked(
            &self,
            width: u32,
            height: u32,
            requested_fps: u32,
        ) -> Result<ActiveCameraFormat, CameraError> {
            let requested = f64::from(requested_fps);
            let mut candidate = None;
            for format in unsafe { self.video_device.formats() }.iter() {
                let description = unsafe { format.formatDescription() };
                let dimensions = unsafe { CMVideoFormatDescriptionGetDimensions(&description) };
                if dimensions.width != width as i32 || dimensions.height != height as i32 {
                    continue;
                }
                for range in unsafe { format.videoSupportedFrameRateRanges() }.iter() {
                    let min = unsafe { range.minFrameRate() };
                    let max = unsafe { range.maxFrameRate() };
                    let Some(actual) = clamped_supported_frame_rate(min, max, requested) else {
                        continue;
                    };
                    let score = (max - actual).abs();
                    if candidate
                        .as_ref()
                        .is_none_or(|(_, _, best_score)| score < *best_score)
                    {
                        candidate = Some((format.clone(), actual, score));
                    }
                }
            }
            let (format, actual_fps, _) = candidate.ok_or_else(|| {
                CameraError(format!(
                    "unsupported camera format: {width}x{height} at {requested_fps} fps"
                ))
            })?;

            let input_priority = unsafe { AVCaptureSessionPresetInputPriority };
            let concrete_preset = match (width, height) {
                (640, 480) => Some(unsafe { AVCaptureSessionPreset640x480 }),
                (1280, 720) => Some(unsafe { AVCaptureSessionPreset1280x720 }),
                (1920, 1080) => Some(unsafe { AVCaptureSessionPreset1920x1080 }),
                _ => None,
            }
            .filter(|preset| unsafe { self.session.canSetSessionPreset(preset) });
            let selected_preset = concrete_preset.or_else(|| {
                unsafe { self.session.canSetSessionPreset(input_priority) }
                    .then_some(input_priority)
            });
            // Output settings may renegotiate the graph. Apply them before
            // making the device format the final source-of-truth mutation.
            if concrete_preset.is_some() {
                self.configure_movie_output(actual_fps)?;
            }
            if let Some(preset) = selected_preset {
                unsafe {
                    self.session.beginConfiguration();
                    self.session.setSessionPreset(preset);
                    self.session.commitConfiguration();
                }
            }
            if let Err(error) = unsafe { self.video_device.lockForConfiguration() } {
                return Err(CameraError(error.localizedDescription().to_string()));
            }
            // SAFETY: `actual_fps` is positive and finite because it was
            // clamped to a device-reported frame-rate range.
            let duration = unsafe { CMTimeMakeWithSeconds(1.0 / actual_fps, 60_000) };
            unsafe {
                self.video_device.setActiveFormat(&format);
                self.video_device.setActiveVideoMinFrameDuration(duration);
                self.video_device.setActiveVideoMaxFrameDuration(duration);
                self.video_device.unlockForConfiguration();
            }
            let orientation = *self
                .orientation
                .lock()
                .map_err(|_| CameraError("capture orientation lock poisoned".into()))?;
            self.apply_orientation_locked(orientation)?;
            self.native_frames.clear();
            Ok(self.active_format())
        }

        pub fn set_capture_orientation(
            &self,
            orientation: CaptureOrientation,
        ) -> Result<CaptureOrientation, CameraError> {
            let orientation = CaptureOrientation::new(
                orientation.rotation_degrees,
                orientation.preview_mirrored,
                orientation.capture_mirrored,
            )?;
            let _guard = self
                .operation_lock
                .lock()
                .map_err(|_| CameraError("capture session lock poisoned".into()))?;
            if self
                .recording
                .lock()
                .map_err(|_| CameraError("movie recording lock poisoned".into()))?
                .is_some()
            {
                return Err(CameraError(
                    "cannot change capture orientation while recording".into(),
                ));
            }
            self.apply_orientation_locked(orientation)?;
            *self
                .orientation
                .lock()
                .map_err(|_| CameraError("capture orientation lock poisoned".into()))? =
                orientation;
            Ok(orientation)
        }

        pub fn capture_orientation(&self) -> CaptureOrientation {
            *self
                .orientation
                .lock()
                .expect("capture orientation lock poisoned")
        }

        fn apply_orientation_locked(
            &self,
            orientation: CaptureOrientation,
        ) -> Result<(), CameraError> {
            let preview = unsafe { self.preview_layer.connection() }
                .ok_or_else(|| CameraError("preview layer has no video connection".into()))?;
            apply_connection_orientation(
                &preview,
                orientation.rotation_degrees,
                orientation.preview_mirrored,
                "preview",
            )?;

            // The monitor frames feed the web overlay used for focus peaking
            // and zebra. They must use the exact same rotation and mirroring
            // as AVCaptureVideoPreviewLayer or the analysis will be drawn in
            // a different coordinate system from the visible camera image.
            let monitor = unsafe {
                self._video_data_output
                    .connectionWithMediaType(video_media_type())
            }
            .ok_or_else(|| CameraError("monitor output has no video connection".into()))?;
            apply_connection_orientation(
                &monitor,
                orientation.rotation_degrees,
                orientation.preview_mirrored,
                "monitor",
            )?;

            let photo_added = *self
                .photo_output_added
                .lock()
                .map_err(|_| CameraError("photo output state lock poisoned".into()))?;
            if photo_added {
                let photo = unsafe {
                    self.photo_output
                        .connectionWithMediaType(video_media_type())
                }
                .ok_or_else(|| CameraError("photo output has no video connection".into()))?;
                apply_connection_orientation(
                    &photo,
                    orientation.rotation_degrees,
                    orientation.capture_mirrored,
                    "photo",
                )?;
            }

            let movie = unsafe {
                self.movie_output
                    .connectionWithMediaType(video_media_type())
            }
            .ok_or_else(|| CameraError("movie output has no video connection".into()))?;
            apply_connection_orientation(
                &movie,
                orientation.rotation_degrees,
                orientation.capture_mirrored,
                "movie",
            )
        }

        fn configure_movie_output(&self, fps: f64) -> Result<(), CameraError> {
            let connection = unsafe {
                self.movie_output
                    .connectionWithMediaType(video_media_type())
            }
            .ok_or_else(|| CameraError("movie output has no video connection".into()))?;
            unsafe {
                self.movie_output
                    .setOutputSettings_forConnection(None, &connection);
            }
            let duration = unsafe { CMTimeMakeWithSeconds(1.0 / fps, 60_000) };
            if unsafe { connection.isVideoMinFrameDurationSupported() } {
                unsafe { connection.setVideoMinFrameDuration(duration) };
            }
            if unsafe { connection.isVideoMaxFrameDurationSupported() } {
                unsafe { connection.setVideoMaxFrameDuration(duration) };
            }
            Ok(())
        }

        pub fn shutter_sound_suppression_supported(&self) -> bool {
            shutter_sound_suppression_supported(&self.photo_output)
        }

        pub fn capture_photo(
            &self,
            destination: PathBuf,
            suppress_shutter_sound: bool,
        ) -> Result<PathBuf, CameraError> {
            let _guard = self
                .operation_lock
                .lock()
                .map_err(|_| CameraError("capture session lock poisoned".into()))?;
            if !self.is_running() {
                return Err(CameraError("camera preview is not running".into()));
            }
            self.ensure_photo_output_locked()?;

            let (sender, receiver) = mpsc::channel();
            let delegate = PhotoCaptureDelegate::new(sender);
            let settings = unsafe { AVCapturePhotoSettings::photoSettings() };
            #[cfg(not(target_os = "ios"))]
            let _ = suppress_shutter_sound;
            #[cfg(target_os = "ios")]
            if suppress_shutter_sound && self.shutter_sound_suppression_supported() {
                unsafe { settings.setShutterSoundSuppressionEnabled(true) };
            }
            unsafe {
                self.photo_output.capturePhotoWithSettings_delegate(
                    &settings,
                    ProtocolObject::from_ref(&*delegate),
                );
            }
            let bytes = receiver
                .recv_timeout(Duration::from_secs(30))
                .map_err(|_| CameraError("photo capture timed out".into()))??;
            write_photo_atomically(&destination, &bytes)?;
            Ok(destination)
        }

        pub fn enable_audio_input(&self) -> Result<(), CameraError> {
            let _guard = self
                .operation_lock
                .lock()
                .map_err(|_| CameraError("capture session lock poisoned".into()))?;
            let mut added = self
                .audio_input_added
                .lock()
                .map_err(|_| CameraError("audio input lock poisoned".into()))?;
            if *added {
                return Ok(());
            }
            if microphone_authorization_status() != CameraAuthorizationStatus::Authorized {
                return Err(CameraError("microphone access is not authorized".into()));
            }
            let device = unsafe { AVCaptureDevice::defaultDeviceWithMediaType(audio_media_type()) }
                .ok_or_else(|| CameraError("default microphone was not found".into()))?;
            let input = unsafe { AVCaptureDeviceInput::deviceInputWithDevice_error(&device) }
                .map_err(|error| CameraError(error.localizedDescription().to_string()))?;
            unsafe {
                self.session.beginConfiguration();
                if !self.session.canAddInput(&input) {
                    self.session.commitConfiguration();
                    return Err(CameraError(
                        "microphone input is not compatible with the session".into(),
                    ));
                }
                self.session.addInput(&input);
                self.session.commitConfiguration();
            }
            *added = true;
            Ok(())
        }

        pub fn start_recording(&self, destination: PathBuf) -> Result<(), CameraError> {
            let _guard = self
                .operation_lock
                .lock()
                .map_err(|_| CameraError("capture session lock poisoned".into()))?;
            if !self.is_running() {
                return Err(CameraError("camera preview is not running".into()));
            }
            self.prepare_video_output_locked()?;
            let mut recording = self
                .recording
                .lock()
                .map_err(|_| CameraError("recording state lock poisoned".into()))?;
            if recording.is_some() || unsafe { self.movie_output.isRecording() } {
                return Err(CameraError("video recording is already active".into()));
            }
            let parent = destination
                .parent()
                .ok_or_else(|| CameraError("movie destination has no parent directory".into()))?;
            fs::create_dir_all(parent).map_err(|error| {
                CameraError(format!("failed to create movie directory: {error}"))
            })?;
            if destination.exists() {
                return Err(CameraError("movie destination already exists".into()));
            }
            let path = destination
                .to_str()
                .ok_or_else(|| CameraError("movie destination is not valid UTF-8".into()))?;
            let url = NSURL::fileURLWithPath(&NSString::from_str(path));
            let (sender, receiver) = mpsc::channel();
            let delegate = MovieRecordingDelegate::new(sender);
            unsafe {
                self.movie_output
                    .startRecordingToOutputFileURL_recordingDelegate(
                        &url,
                        ProtocolObject::from_ref(&*delegate),
                    );
            }
            match receiver.recv_timeout(Duration::from_secs(10)) {
                Ok(MovieRecordingEvent::Started) => {
                    *recording = Some(MovieRecording {
                        _delegate: delegate,
                        receiver,
                        destination,
                        stop_requested: Arc::new(AtomicBool::new(false)),
                    });
                    Ok(())
                }
                Ok(MovieRecordingEvent::Finished(result)) => result
                    .and_then(|_| Err(CameraError("recording finished before it started".into()))),
                Err(_) => Err(CameraError("video recording did not start in time".into())),
            }
        }

        fn prepare_video_output_locked(&self) -> Result<(), CameraError> {
            let active = self.active_format();
            let mut photo_added = self
                .photo_output_added
                .lock()
                .map_err(|_| CameraError("photo output state lock poisoned".into()))?;
            if *photo_added {
                unsafe {
                    self.session.beginConfiguration();
                    self.session.removeOutput(&self.photo_output);
                    self.session.commitConfiguration();
                }
                *photo_added = false;
            }
            drop(photo_added);
            self.set_active_format_locked(
                active.width,
                active.height,
                active.fps.round().max(1.0) as u32,
            )?;
            Ok(())
        }

        fn ensure_photo_output_locked(&self) -> Result<(), CameraError> {
            let active = self.active_format();
            let mut photo_added = self
                .photo_output_added
                .lock()
                .map_err(|_| CameraError("photo output state lock poisoned".into()))?;
            if !*photo_added {
                unsafe {
                    self.session.beginConfiguration();
                    if !self.session.canAddOutput(&self.photo_output) {
                        self.session.commitConfiguration();
                        return Err(CameraError(
                            "photo output cannot be restored to the session".into(),
                        ));
                    }
                    self.session.addOutput(&self.photo_output);
                    self.session.commitConfiguration();
                }
                *photo_added = true;
                drop(photo_added);
                self.set_active_format_locked(
                    active.width,
                    active.height,
                    active.fps.round().max(1.0) as u32,
                )?;
            }
            Ok(())
        }

        pub fn stop_recording(&self) -> Result<PathBuf, CameraError> {
            let _guard = self
                .operation_lock
                .lock()
                .map_err(|_| CameraError("capture session lock poisoned".into()))?;
            let runtime = self
                .recording
                .lock()
                .map_err(|_| CameraError("recording state lock poisoned".into()))?
                .take()
                .ok_or_else(|| CameraError("video recording is not active".into()))?;
            if !runtime.stop_requested.swap(true, Ordering::AcqRel) {
                unsafe { self.movie_output.stopRecording() };
            }
            loop {
                match runtime.receiver.recv_timeout(Duration::from_secs(30)) {
                    Ok(MovieRecordingEvent::Started) => continue,
                    Ok(MovieRecordingEvent::Finished(result)) => {
                        result?;
                        let size = fs::metadata(&runtime.destination)
                            .map_err(|error| {
                                CameraError(format!("recorded movie is unavailable: {error}"))
                            })?
                            .len();
                        if size == 0 {
                            return Err(CameraError("recorded movie is empty".into()));
                        }
                        return Ok(runtime.destination);
                    }
                    Err(_) => return Err(CameraError("video recording stop timed out".into())),
                }
            }
        }

        pub fn request_recording_stop(&self) -> Result<bool, CameraError> {
            let recording = self
                .recording
                .lock()
                .map_err(|_| CameraError("recording state lock poisoned".into()))?;
            let Some(runtime) = recording.as_ref() else {
                return Ok(false);
            };
            if !runtime.stop_requested.swap(true, Ordering::AcqRel) {
                unsafe { self.movie_output.stopRecording() };
            }
            Ok(true)
        }

        #[cfg(target_os = "macos")]
        pub fn attach_to_ns_view(
            &self,
            parent_view: *mut core::ffi::c_void,
            rect: PreviewRect,
        ) -> Result<MacPreviewHost, CameraError> {
            use objc2::MainThreadMarker;
            use objc2_app_kit::NSView;
            use objc2_foundation::{NSPoint, NSRect, NSSize};

            let mtm = MainThreadMarker::new().ok_or_else(|| {
                CameraError("preview view must be attached on the main thread".into())
            })?;
            if parent_view.is_null() {
                return Err(CameraError("Tauri window returned a null NSView".into()));
            }
            // SAFETY: Tauri owns this content view for the life of the window;
            // the caller invokes us synchronously on the main thread.
            let parent = unsafe { &*(parent_view.cast::<NSView>()) };
            let rect = compensate_for_window_chrome(parent, rect);
            let y = if parent.isFlipped() {
                rect.y
            } else {
                parent.bounds().size.height - rect.y - rect.height
            };
            let frame = NSRect::new(
                NSPoint::new(rect.x, y),
                NSSize::new(rect.width, rect.height),
            );
            let host = NSView::initWithFrame(mtm.alloc(), frame);
            host.setWantsLayer(true);
            let bounds = host.bounds();
            self.preview_layer.setFrame(bounds);
            self.preview_layer.setMasksToBounds(true);
            host.layer()
                .ok_or_else(|| CameraError("preview host did not create a CALayer".into()))?
                .addSublayer(&self.preview_layer);
            parent.addSubview(&host);
            Ok(MacPreviewHost {
                view: objc2::rc::Retained::into_raw(host) as usize,
            })
        }

        #[cfg(target_os = "macos")]
        pub fn resize_ns_view(
            &self,
            host: MacPreviewHost,
            rect: PreviewRect,
        ) -> Result<(), CameraError> {
            use objc2::MainThreadMarker;
            use objc2_app_kit::NSView;
            use objc2_foundation::{NSPoint, NSRect, NSSize};

            MainThreadMarker::new().ok_or_else(|| {
                CameraError("preview view must be resized on the main thread".into())
            })?;
            let view = unsafe { &*(host.view as *mut NSView) };
            let parent = unsafe { view.superview() }
                .ok_or_else(|| CameraError("preview host is detached".into()))?;
            let rect = compensate_for_window_chrome(&parent, rect);
            let y = if parent.isFlipped() {
                rect.y
            } else {
                parent.bounds().size.height - rect.y - rect.height
            };
            view.setFrame(NSRect::new(
                NSPoint::new(rect.x, y),
                NSSize::new(rect.width, rect.height),
            ));
            self.preview_layer.setFrame(view.bounds());
            Ok(())
        }

        #[cfg(target_os = "ios")]
        pub fn attach_to_ui_view(
            &self,
            parent_view: *mut core::ffi::c_void,
            rect: PreviewRect,
        ) -> Result<IosPreviewHost, CameraError> {
            use objc2::MainThreadMarker;
            use objc2_core_foundation::{CGPoint, CGRect, CGSize};
            use objc2_ui_kit::{UIColor, UIView};

            let mtm = MainThreadMarker::new().ok_or_else(|| {
                CameraError("preview view must be attached on the main thread".into())
            })?;
            if parent_view.is_null() {
                return Err(CameraError("Tauri returned a null WKWebView".into()));
            }
            // SAFETY: WKWebView inherits UIView. Tauri owns the parent for the
            // window lifetime and invokes this closure on UIKit's main thread.
            let parent = unsafe { &*(parent_view.cast::<UIView>()) };
            let container = parent
                .superview()
                .ok_or_else(|| CameraError("WKWebView has no UIKit container".into()))?;
            let webview_frame = CGRect::new(
                CGPoint::new(rect.x, rect.y),
                CGSize::new(rect.width, rect.height),
            );
            let frame = constrain_frame_to_webview_safe_area(
                parent,
                &container,
                parent.convertRect_toView(webview_frame, Some(&container)),
            );
            let host = UIView::initWithFrame(mtm.alloc(), frame);
            host.setClipsToBounds(true);
            self.preview_layer.setFrame(host.bounds());
            self.preview_layer.setMasksToBounds(true);
            host.layer().addSublayer(&self.preview_layer);
            let metal_layer = objc2_quartz_core::CAMetalLayer::new();
            objc2_quartz_core::CATransaction::begin();
            objc2_quartz_core::CATransaction::setDisableActions(true);
            metal_layer.setFrame(host.bounds());
            metal_layer.setMasksToBounds(true);
            metal_layer.setHidden(true);
            let scale = parent.layer().contentsScale().max(1.0);
            metal_layer.setContentsScale(scale);
            metal_layer.setDrawableSize(CGSize::new(
                frame.size.width * scale,
                frame.size.height * scale,
            ));
            let color_space = unsafe {
                objc2_core_graphics::CGColorSpace::with_name(Some(
                    objc2_core_graphics::kCGColorSpaceSRGB,
                ))
            };
            if color_space.is_none() {
                objc2_quartz_core::CATransaction::commit();
                return Err(CameraError("sRGB preview color space unavailable".into()));
            }
            metal_layer.setColorspace(color_space.as_deref());
            host.layer().addSublayer(&metal_layer);
            objc2_quartz_core::CATransaction::commit();
            // The camera belongs behind WKWebView. The Web surface makes only
            // its preview rectangle transparent, so guides and menus remain
            // interactive and render above the native video layer.
            parent.setOpaque(false);
            parent.setBackgroundColor(Some(&UIColor::clearColor()));
            // WKWebView paints through its UIScrollView. Clearing only the
            // outer WKWebView leaves that scroll surface opaque and hides a
            // sibling preview layer placed behind it.
            let scroll_view: Retained<UIView> = unsafe { msg_send![parent, scrollView] };
            scroll_view.setOpaque(false);
            scroll_view.setBackgroundColor(Some(&UIColor::clearColor()));
            container.insertSubview_belowSubview(&host, parent);
            Ok(IosPreviewHost {
                view: objc2::rc::Retained::into_raw(host) as usize,
                webview: parent_view as usize,
                metal_layer: objc2::rc::Retained::into_raw(metal_layer) as usize,
            })
        }

        #[cfg(target_os = "ios")]
        pub fn resize_ui_view(
            &self,
            host: IosPreviewHost,
            rect: PreviewRect,
        ) -> Result<(), CameraError> {
            use objc2::MainThreadMarker;
            use objc2_core_foundation::{CGPoint, CGRect, CGSize};
            use objc2_ui_kit::UIView;

            MainThreadMarker::new().ok_or_else(|| {
                CameraError("preview view must be resized on the main thread".into())
            })?;
            // SAFETY: The retained UIView pointer remains valid until the
            // consuming detach operation balances the retain.
            let view = unsafe { &*(host.view as *mut UIView) };
            let container = view
                .superview()
                .ok_or_else(|| CameraError("preview host is detached".into()))?;
            let webview = unsafe { &*(host.webview as *mut UIView) };
            let webview_frame = CGRect::new(
                CGPoint::new(rect.x, rect.y),
                CGSize::new(rect.width, rect.height),
            );
            let frame = constrain_frame_to_webview_safe_area(
                webview,
                &container,
                webview.convertRect_toView(webview_frame, Some(&container)),
            );
            view.setFrame(frame);
            self.preview_layer.setFrame(view.bounds());
            let metal = unsafe { &*(host.metal_layer as *const objc2_quartz_core::CAMetalLayer) };
            objc2_quartz_core::CATransaction::begin();
            objc2_quartz_core::CATransaction::setDisableActions(true);
            metal.setFrame(view.bounds());
            let scale = metal.contentsScale();
            metal.setDrawableSize(CGSize::new(
                frame.size.width * scale,
                frame.size.height * scale,
            ));
            objc2_quartz_core::CATransaction::commit();
            Ok(())
        }
    }

    fn apply_connection_orientation(
        connection: &AVCaptureConnection,
        rotation_degrees: u16,
        mirrored: bool,
        label: &str,
    ) -> Result<(), CameraError> {
        let angle = f64::from(rotation_degrees);
        if !unsafe { connection.isVideoRotationAngleSupported(angle) } {
            return Err(CameraError(format!(
                "{label} connection does not support {rotation_degrees}-degree rotation"
            )));
        }
        unsafe { connection.setVideoRotationAngle(angle) };
        if unsafe { connection.isVideoMirroringSupported() } {
            unsafe {
                connection.setAutomaticallyAdjustsVideoMirroring(false);
                connection.setVideoMirrored(mirrored);
            }
        } else if mirrored {
            return Err(CameraError(format!(
                "{label} connection does not support mirroring"
            )));
        }
        Ok(())
    }

    fn write_photo_atomically(destination: &Path, bytes: &[u8]) -> Result<(), CameraError> {
        let parent = destination
            .parent()
            .ok_or_else(|| CameraError("photo destination has no parent directory".into()))?;
        fs::create_dir_all(parent)
            .map_err(|error| CameraError(format!("failed to create capture directory: {error}")))?;
        let temporary = destination.with_extension("jpg.partial");
        let mut file = fs::File::create(&temporary)
            .map_err(|error| CameraError(format!("failed to create photo file: {error}")))?;
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|error| CameraError(format!("failed to write photo file: {error}")))?;
        fs::rename(&temporary, destination)
            .map_err(|error| CameraError(format!("failed to finalize photo file: {error}")))?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::{SystemTime, UNIX_EPOCH};

        #[test]
        fn atomic_photo_write_finalizes_without_partial_file() {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let destination = std::env::temp_dir().join(format!(
                "universal-film-camera-{}-{unique}.jpg",
                std::process::id()
            ));
            let partial = destination.with_extension("jpg.partial");
            write_photo_atomically(&destination, b"jpeg-fixture").unwrap();
            assert_eq!(fs::read(&destination).unwrap(), b"jpeg-fixture");
            assert!(!partial.exists());
            fs::remove_file(destination).unwrap();
        }
    }

    #[cfg(target_os = "macos")]
    fn compensate_for_window_chrome(
        parent: &objc2_app_kit::NSView,
        rect: PreviewRect,
    ) -> PreviewRect {
        // WKWebView reports DOM coordinates in its layout viewport, while its
        // native AppKit host spans the decorated window. AppKit is the source
        // of truth here because the title-bar height is not reliably exposed
        // through `window.outerHeight - window.innerHeight` in Tauri/WKWebView.
        let window_chrome_height = parent
            .window()
            .map(|window| {
                let window_height = window.frame().size.height;
                let content_height = window.contentLayoutRect().size.height;
                (window_height - content_height).max(0.0)
            })
            .unwrap_or(0.0);
        let chrome_height = window_chrome_height.max(parent.safeAreaInsets().top);
        PreviewRect {
            y: rect.y + chrome_height,
            ..rect
        }
    }

    #[cfg(target_os = "macos")]
    #[derive(Debug, Clone, Copy)]
    pub struct MacPreviewHost {
        view: usize,
    }

    #[cfg(target_os = "macos")]
    impl MacPreviewHost {
        pub fn detach(self) -> Result<(), CameraError> {
            use objc2::MainThreadMarker;
            use objc2_app_kit::NSView;
            MainThreadMarker::new().ok_or_else(|| {
                CameraError("preview view must be detached on the main thread".into())
            })?;
            // SAFETY: `view` comes from `Retained::into_raw` exactly once;
            // consuming this handle balances that retain after removal.
            let view = unsafe { objc2::rc::Retained::<NSView>::from_raw(self.view as *mut NSView) }
                .ok_or_else(|| CameraError("preview host pointer was null".into()))?;
            view.removeFromSuperview();
            Ok(())
        }
    }

    #[cfg(target_os = "ios")]
    fn constrain_frame_to_webview_safe_area(
        webview: &objc2_ui_kit::UIView,
        container: &objc2_ui_kit::UIView,
        frame: objc2_core_foundation::CGRect,
    ) -> objc2_core_foundation::CGRect {
        use objc2_core_foundation::{CGPoint, CGRect, CGSize};

        let bounds = webview.bounds();
        let insets = webview.safeAreaInsets();
        let safe_local = CGRect::new(
            CGPoint::new(bounds.origin.x + insets.left, bounds.origin.y + insets.top),
            CGSize::new(
                (bounds.size.width - insets.left - insets.right).max(0.0),
                (bounds.size.height - insets.top - insets.bottom).max(0.0),
            ),
        );
        let safe_frame = webview.convertRect_toView(safe_local, Some(container));
        let min_x = frame.origin.x.max(safe_frame.origin.x);
        let min_y = frame.origin.y.max(safe_frame.origin.y);
        let max_x =
            (frame.origin.x + frame.size.width).min(safe_frame.origin.x + safe_frame.size.width);
        let max_y =
            (frame.origin.y + frame.size.height).min(safe_frame.origin.y + safe_frame.size.height);
        CGRect::new(
            CGPoint::new(min_x, min_y),
            CGSize::new((max_x - min_x).max(0.0), (max_y - min_y).max(0.0)),
        )
    }

    #[cfg(target_os = "ios")]
    #[derive(Debug, Clone, Copy)]
    pub struct IosPreviewHost {
        view: usize,
        webview: usize,
        pub metal_layer: usize,
    }

    #[cfg(target_os = "ios")]
    impl IosPreviewHost {
        /// Hide before retagging so an old drawable is never shown with a new tag.
        pub fn set_gpu_display_p3(&self, display_p3: bool) -> Result<(), CameraError> {
            objc2::MainThreadMarker::new()
                .ok_or_else(|| CameraError("Metal color space requires main thread".into()))?;
            let name = unsafe {
                if display_p3 {
                    objc2_core_graphics::kCGColorSpaceDisplayP3
                } else {
                    objc2_core_graphics::kCGColorSpaceSRGB
                }
            };
            let color = objc2_core_graphics::CGColorSpace::with_name(Some(name))
                .ok_or_else(|| CameraError("Metal output color space unavailable".into()))?;
            let layer = unsafe { &*(self.metal_layer as *const objc2_quartz_core::CAMetalLayer) };
            layer.setHidden(true);
            layer.setColorspace(Some(&color));
            Ok(())
        }
        pub fn set_gpu_visible(&self, visible: bool) -> Result<(), CameraError> {
            objc2::MainThreadMarker::new()
                .ok_or_else(|| CameraError("Metal visibility requires main thread".into()))?;
            let layer = unsafe { &*(self.metal_layer as *const objc2_quartz_core::CAMetalLayer) };
            layer.setHidden(!visible);
            Ok(())
        }
        pub fn detach(self) -> Result<(), CameraError> {
            use objc2::MainThreadMarker;
            use objc2_ui_kit::UIView;

            MainThreadMarker::new().ok_or_else(|| {
                CameraError("preview view must be detached on the main thread".into())
            })?;
            // SAFETY: `view` was created by `Retained::into_raw` exactly once.
            let view = unsafe { objc2::rc::Retained::<UIView>::from_raw(self.view as *mut UIView) }
                .ok_or_else(|| CameraError("preview host pointer was null".into()))?;
            view.removeFromSuperview();
            let _layer = unsafe {
                objc2::rc::Retained::<objc2_quartz_core::CAMetalLayer>::from_raw(
                    self.metal_layer as *mut _,
                )
            };
            Ok(())
        }
    }

    fn video_media_type() -> &'static AVMediaType {
        // SAFETY: AVFoundation initializes this exported constant when the
        // framework is loaded on every supported Apple target.
        unsafe { AVMediaTypeVideo }.expect("AVMediaTypeVideo must be available")
    }

    fn audio_media_type() -> &'static AVMediaType {
        // SAFETY: AVFoundation initializes this exported constant when the
        // framework is loaded on every supported Apple target.
        unsafe { AVMediaTypeAudio }.expect("AVMediaTypeAudio must be available")
    }

    fn shutter_sound_suppression_supported(output: &AVCapturePhotoOutput) -> bool {
        #[cfg(target_os = "ios")]
        {
            // The selector is available from iOS 18. Guard it at runtime so
            // the iOS 14 deployment target remains safe. AVFoundation returns
            // false in jurisdictions where shutter sound cannot be disabled.
            if !output.respondsToSelector(sel!(isShutterSoundSuppressionSupported)) {
                return false;
            }
            unsafe { output.isShutterSoundSuppressionSupported() }
        }
        #[cfg(not(target_os = "ios"))]
        {
            let _ = output;
            false
        }
    }

    fn authorization_status_for(media_type: &AVMediaType) -> CameraAuthorizationStatus {
        // SAFETY: The media type is a framework-owned static and the class
        // method has no object-lifetime preconditions.
        let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) };
        match status {
            AVAuthorizationStatus::NotDetermined => CameraAuthorizationStatus::NotDetermined,
            AVAuthorizationStatus::Restricted => CameraAuthorizationStatus::Restricted,
            AVAuthorizationStatus::Denied => CameraAuthorizationStatus::Denied,
            AVAuthorizationStatus::Authorized => CameraAuthorizationStatus::Authorized,
            _ => CameraAuthorizationStatus::Unavailable,
        }
    }

    fn authorization_status() -> CameraAuthorizationStatus {
        authorization_status_for(video_media_type())
    }

    fn microphone_authorization_status() -> CameraAuthorizationStatus {
        authorization_status_for(audio_media_type())
    }

    fn request_authorization_for(
        media_type: &'static AVMediaType,
    ) -> Result<CameraAuthorizationStatus, CameraError> {
        let current = authorization_status_for(media_type);
        if current != CameraAuthorizationStatus::NotDetermined {
            return Ok(current);
        }
        let (sender, receiver) = mpsc::channel();
        let handler = RcBlock::new(move |granted: Bool| {
            let _ = sender.send(granted.as_bool());
        });
        // SAFETY: The copied block owns the sender until AVFoundation invokes
        // it. UI work is not performed on the callback queue.
        unsafe {
            AVCaptureDevice::requestAccessForMediaType_completionHandler(media_type, &handler)
        };
        receiver
            .recv_timeout(Duration::from_secs(120))
            .map(|granted| {
                if granted {
                    CameraAuthorizationStatus::Authorized
                } else {
                    CameraAuthorizationStatus::Denied
                }
            })
            .map_err(|_| CameraError("media authorization request timed out".into()))
    }

    impl AppleCameraBackend {
        pub fn microphone_authorization_status(&self) -> CameraAuthorizationStatus {
            microphone_authorization_status()
        }

        pub fn request_microphone_authorization(
            &self,
        ) -> Result<CameraAuthorizationStatus, CameraError> {
            request_authorization_for(audio_media_type())
        }
    }

    fn discovery_session() -> objc2::rc::Retained<AVCaptureDeviceDiscoverySession> {
        #[cfg(target_os = "ios")]
        #[allow(deprecated)]
        let device_types = NSArray::from_slice(&[
            // Prefer the most capable virtual rear camera. Physical cameras
            // remain discoverable as explicit fixed-lens modes.
            unsafe { AVCaptureDeviceTypeBuiltInTripleCamera },
            unsafe { AVCaptureDeviceTypeBuiltInDualWideCamera },
            unsafe { AVCaptureDeviceTypeBuiltInDualCamera },
            unsafe { AVCaptureDeviceTypeBuiltInWideAngleCamera },
            unsafe { AVCaptureDeviceTypeBuiltInUltraWideCamera },
            unsafe { AVCaptureDeviceTypeBuiltInTelephotoCamera },
            unsafe { AVCaptureDeviceTypeBuiltInTrueDepthCamera },
            unsafe { AVCaptureDeviceTypeExternalUnknown },
        ]);
        #[cfg(target_os = "macos")]
        #[allow(deprecated)]
        let device_types = NSArray::from_slice(&[
            unsafe { AVCaptureDeviceTypeBuiltInWideAngleCamera },
            unsafe { AVCaptureDeviceTypeBuiltInUltraWideCamera },
            unsafe { AVCaptureDeviceTypeBuiltInTelephotoCamera },
            unsafe { AVCaptureDeviceTypeExternalUnknown },
        ]);
        // SAFETY: The device type array contains AVFoundation constants and
        // the returned discovery session owns its criteria.
        unsafe {
            AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
                &device_types,
                Some(video_media_type()),
                AVCaptureDevicePosition::Unspecified,
            )
        }
    }

    fn position(value: AVCaptureDevicePosition) -> camera_core::CameraPosition {
        match value {
            AVCaptureDevicePosition::Front => camera_core::CameraPosition::Front,
            AVCaptureDevicePosition::Back => camera_core::CameraPosition::Back,
            AVCaptureDevicePosition::Unspecified => camera_core::CameraPosition::External,
            _ => camera_core::CameraPosition::Unspecified,
        }
    }

    fn display_zoom_multiplier(device: &AVCaptureDevice) -> f32 {
        if !device.respondsToSelector(sel!(displayVideoZoomFactorMultiplier)) {
            return 1.0;
        }
        let multiplier = unsafe { device.displayVideoZoomFactorMultiplier() } as f32;
        if multiplier.is_finite() && multiplier > 0.0 {
            multiplier
        } else {
            1.0
        }
    }

    fn device_with_id(device_id: &str) -> Result<Retained<AVCaptureDevice>, CameraError> {
        let unique_id = NSString::from_str(device_id);
        unsafe { AVCaptureDevice::deviceWithUniqueID(&unique_id) }
            .ok_or_else(|| CameraError(format!("camera device not found: {device_id}")))
    }

    fn supported_integer_frame_rates(min: f64, max: f64) -> impl Iterator<Item = u32> {
        const STANDARD_RATES: [u32; 10] = [15, 23, 24, 25, 30, 48, 50, 60, 120, 240];
        STANDARD_RATES
            .into_iter()
            .filter(move |rate| f64::from(*rate) >= min - 0.11 && f64::from(*rate) <= max + 0.11)
    }

    fn clamped_supported_frame_rate(min: f64, max: f64, requested: f64) -> Option<f64> {
        (requested >= min - 0.11 && requested <= max + 0.11).then(|| requested.clamp(min, max))
    }

    impl CameraBackend for AppleCameraBackend {
        fn authorization_status(&self) -> CameraAuthorizationStatus {
            authorization_status()
        }

        fn request_authorization(&self) -> Result<CameraAuthorizationStatus, CameraError> {
            request_authorization_for(video_media_type())
        }

        fn devices(&self) -> Result<Vec<CameraDevice>, CameraError> {
            if authorization_status() != CameraAuthorizationStatus::Authorized {
                return Ok(Vec::new());
            }
            // SAFETY: The session retains the immutable NSArray for this call;
            // each property result is returned retained by objc2 bindings.
            let devices = unsafe { discovery_session().devices() };
            let mut entries = devices
                .iter()
                .map(|device| {
                    let constituent_count = unsafe { device.constituentDevices() }.count();
                    let is_wide_angle = unsafe { device.deviceType() }
                        .isEqualToString(unsafe { AVCaptureDeviceTypeBuiltInWideAngleCamera });
                    (
                        CameraDevice {
                            id: unsafe { device.uniqueID() }.to_string(),
                            label: unsafe { device.localizedName() }.to_string(),
                            position: position(unsafe { device.position() }),
                            is_virtual: constituent_count > 1,
                            is_default: false,
                        },
                        constituent_count,
                        is_wide_angle,
                    )
                })
                .collect::<Vec<_>>();
            let default_index = entries
                .iter()
                .enumerate()
                .filter(|(_, (device, _, _))| {
                    device.position == camera_core::CameraPosition::Back && device.is_virtual
                })
                .max_by_key(|(_, (_, count, _))| *count)
                .map(|(index, _)| index)
                .or_else(|| {
                    entries.iter().position(|(device, _, is_wide)| {
                        device.position == camera_core::CameraPosition::Back && *is_wide
                    })
                })
                .or_else(|| {
                    entries.iter().position(|(device, _, _)| {
                        device.position == camera_core::CameraPosition::Back
                    })
                });
            if let Some(index) = default_index {
                entries[index].0.is_default = true;
            }
            // AVFoundation can expose Triple, Dual Wide, and Dual virtual
            // devices at the same time. They represent overlapping automatic
            // groups, so expose only the best default virtual device while
            // retaining every physical lens as an explicit fixed mode.
            entries.retain(|(device, _, _)| !device.is_virtual || device.is_default);
            Ok(entries.into_iter().map(|(device, _, _)| device).collect())
        }

        fn capabilities(&self, device_id: &str) -> Result<CameraCapabilities, CameraError> {
            if authorization_status() != CameraAuthorizationStatus::Authorized {
                return Err(CameraError("camera access is not authorized".into()));
            }
            let device = device_with_id(device_id)?;
            let mut resolutions = BTreeSet::new();
            let mut frame_rates = BTreeSet::new();
            let mut format_rates = BTreeMap::<(u32, u32), BTreeSet<u32>>::new();
            let mut min_iso = f32::MAX;
            let mut max_iso = f32::MIN;
            let formats = unsafe { device.formats() };
            for format in formats.iter() {
                let description = unsafe { format.formatDescription() };
                let dimensions = unsafe { CMVideoFormatDescriptionGetDimensions(&description) };
                if dimensions.width > 0 && dimensions.height > 0 {
                    let resolution = (dimensions.width as u32, dimensions.height as u32);
                    resolutions.insert(resolution);
                    format_rates.entry(resolution).or_default();
                }
                for range in unsafe { format.videoSupportedFrameRateRanges() }.iter() {
                    let range_min = unsafe { range.minFrameRate() };
                    let range_max = unsafe { range.maxFrameRate() };
                    let normalized =
                        supported_integer_frame_rates(range_min, range_max).collect::<Vec<_>>();
                    frame_rates.extend(normalized.iter().copied());
                    if dimensions.width > 0 && dimensions.height > 0 {
                        format_rates
                            .entry((dimensions.width as u32, dimensions.height as u32))
                            .or_default()
                            .extend(normalized);
                    }
                    for endpoint in [range_min, range_max] {
                        if endpoint.is_finite() && endpoint > 0.0 {
                            let endpoint = endpoint.round() as u32;
                            frame_rates.insert(endpoint);
                            if dimensions.width > 0 && dimensions.height > 0 {
                                format_rates
                                    .entry((dimensions.width as u32, dimensions.height as u32))
                                    .or_default()
                                    .insert(endpoint);
                            }
                        }
                    }
                }
                min_iso = min_iso.min(unsafe { format.minISO() });
                max_iso = max_iso.max(unsafe { format.maxISO() });
            }
            let manual_shutter =
                unsafe { device.isExposureModeSupported(AVCaptureExposureMode::Custom) };
            let aperture = unsafe { device.lensAperture() };
            let shutter_seconds = unsafe { CMTimeGetSeconds(device.exposureDuration()) };
            let manual_white_balance = unsafe {
                device.isWhiteBalanceModeSupported(AVCaptureWhiteBalanceMode::Locked)
                    && device.isLockingWhiteBalanceWithCustomDeviceGainsSupported()
            };
            let white_balance = unsafe {
                device
                    .temperatureAndTintValuesForDeviceWhiteBalanceGains(
                        device.deviceWhiteBalanceGains(),
                    )
                    .temperature
            };
            let photo_output = unsafe { AVCapturePhotoOutput::new() };
            let zoom_multiplier = display_zoom_multiplier(&device);
            let zoom_minimum =
                unsafe { device.minAvailableVideoZoomFactor() } as f32 * zoom_multiplier;
            let zoom_maximum =
                unsafe { device.maxAvailableVideoZoomFactor() } as f32 * zoom_multiplier;
            let zoom_current = unsafe { device.videoZoomFactor() } as f32 * zoom_multiplier;
            let automatic_lens_switching = unsafe { device.isVirtualDevice() };
            let switch_over_factors = if automatic_lens_switching {
                unsafe { device.virtualDeviceSwitchOverVideoZoomFactors() }
                    .iter()
                    .map(|factor| factor.doubleValue() as f32 * zoom_multiplier)
                    .filter(|factor| factor.is_finite())
                    .collect()
            } else {
                Vec::new()
            };
            let zoom = (unsafe { device.position() } == AVCaptureDevicePosition::Back
                && zoom_minimum.is_finite()
                && zoom_maximum.is_finite()
                && zoom_current.is_finite()
                && zoom_maximum > zoom_minimum)
                .then_some(CameraZoomCapability {
                    minimum_factor: zoom_minimum,
                    maximum_factor: zoom_maximum,
                    current_factor: zoom_current.clamp(zoom_minimum, zoom_maximum),
                    automatic_lens_switching,
                    switch_over_factors,
                });
            Ok(CameraCapabilities {
                supports_still: true,
                supports_video: true,
                supports_audio: true,
                shutter_sound_suppression_supported: shutter_sound_suppression_supported(
                    &photo_output,
                ),
                resolutions: resolutions.into_iter().collect(),
                frame_rates: frame_rates.into_iter().collect(),
                formats: format_rates
                    .into_iter()
                    .map(|((width, height), frame_rates)| CameraFormatCapability {
                        width,
                        height,
                        frame_rates: frame_rates.into_iter().collect(),
                    })
                    .collect(),
                manual_iso: (manual_shutter && min_iso.is_finite() && max_iso.is_finite())
                    .then_some((min_iso, max_iso)),
                manual_shutter,
                manual_focus: unsafe { device.isFocusModeSupported(AVCaptureFocusMode::Locked) },
                lens_label: Some(unsafe { device.localizedName() }.to_string()),
                lens_aperture: (aperture.is_finite() && aperture > 0.0).then_some(aperture),
                current_shutter_seconds: (shutter_seconds.is_finite() && shutter_seconds > 0.0)
                    .then_some(shutter_seconds),
                current_iso: Some(unsafe { device.ISO() }),
                manual_white_balance,
                current_white_balance_kelvin: (white_balance.is_finite() && white_balance > 0.0)
                    .then_some(white_balance),
                zoom,
                raw_photo: false,
                log_video: false,
                hdr_video: false,
                output_formats: vec![
                    CaptureOutputCapability {
                        id: "jpeg_high".into(),
                        mode: CameraMode::Still,
                        container: CaptureContainer::Jpeg,
                        video_or_still_codec: CaptureCodec::Jpeg,
                        bit_depths: vec![8],
                        bitrate_range_bps: None,
                        audio: None,
                    },
                    CaptureOutputCapability {
                        id: "h264_aac_balanced".into(),
                        mode: CameraMode::Video,
                        container: CaptureContainer::QuickTime,
                        video_or_still_codec: CaptureCodec::H264,
                        bit_depths: vec![8],
                        bitrate_range_bps: Some((8_000_000, 80_000_000)),
                        audio: Some(AudioCapability {
                            codec: CaptureCodec::Aac,
                            sample_rates_hz: vec![48_000],
                            channel_counts: vec![1, 2],
                            bitrate_range_bps: Some((64_000, 320_000)),
                        }),
                    },
                ],
            })
        }

        fn open(&self, _config: CameraConfig) -> Result<Box<dyn CameraSession>, CameraError> {
            Err(CameraError(
                "Apple capture lifecycle is currently exposed through native Tauri commands".into(),
            ))
        }
    }

    #[cfg(test)]
    mod capability_tests {
        use super::{clamped_supported_frame_rate, supported_integer_frame_rates};

        #[test]
        fn maps_fractional_ranges_to_standard_ui_rates() {
            assert_eq!(
                supported_integer_frame_rates(23.976, 59.94).collect::<Vec<_>>(),
                vec![24, 25, 30, 48, 50, 60]
            );
        }

        #[test]
        fn clamps_display_rate_to_fractional_device_limit() {
            assert_eq!(clamped_supported_frame_rate(1.0, 59.94, 60.0), Some(59.94));
            assert_eq!(clamped_supported_frame_rate(1.0, 59.94, 61.0), None);
        }
    }

    #[cfg(test)]
    mod native_preview_tests {
        use super::*;

        #[test]
        fn clean_preview_skips_rgb_and_demand_samples_remain_available() {
            let mut raw = std::ptr::null_mut();
            assert_eq!(
                unsafe {
                    objc2_core_video::CVPixelBufferCreate(
                        None,
                        4,
                        4,
                        kCVPixelFormatType_32BGRA,
                        None,
                        std::ptr::NonNull::from(&mut raw),
                    )
                },
                0
            );
            let buffer = unsafe {
                objc2_core_foundation::CFRetained::from_raw(std::ptr::NonNull::new(raw).unwrap())
            };
            let flags = CVPixelBufferLockFlags::empty();
            assert_eq!(unsafe { CVPixelBufferLockBaseAddress(&buffer, flags) }, 0);
            unsafe {
                std::ptr::write_bytes(
                    CVPixelBufferGetBaseAddress(&buffer).cast::<u8>(),
                    127,
                    CVPixelBufferGetBytesPerRow(&buffer) * 4,
                )
            };
            assert_eq!(unsafe { CVPixelBufferUnlockBaseAddress(&buffer, flags) }, 0);
            let snapshot = Arc::new(Mutex::new(CameraMonitorSnapshot::default()));
            let frames = Arc::new(crate::native_frame::NativeFrameMailbox::default());
            let demand = Arc::new(AtomicBool::new(false));
            let delegate = VideoMonitorDelegate::new(
                snapshot.clone(),
                frames.clone(),
                demand.clone(),
                #[cfg(target_os = "ios")]
                None,
            );
            for _ in 0..100 {
                delegate.process_buffer(buffer.clone());
            }
            assert_eq!(frames.counters(), (100, 99, 0));
            assert!(snapshot.lock().unwrap().preview_rgb.is_empty());
            assert_eq!(snapshot.lock().unwrap().red.iter().sum::<u32>(), 16);
            demand.store(true, Ordering::Release);
            delegate.process_buffer(buffer.clone());
            let previous = snapshot.lock().unwrap().preview_rgb.clone();
            assert!(!previous.is_empty());
            assert!(previous.iter().all(|value| *value == 127));
            for _ in 0..20 {
                delegate.process_buffer(buffer.clone());
            }
            assert_eq!(frames.counters().2, 1);
            assert_eq!(snapshot.lock().unwrap().preview_rgb, previous);
            demand.store(true, Ordering::Release);
            delegate.process_buffer(buffer);
            assert_eq!(frames.counters().2, 2);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use platform::{AppleCaptureSession, CameraMonitorSnapshot};

#[cfg(target_os = "macos")]
pub use platform::MacPreviewHost;

#[cfg(target_os = "ios")]
pub use platform::IosPreviewHost;

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
impl CameraBackend for AppleCameraBackend {
    fn devices(&self) -> Result<Vec<CameraDevice>, CameraError> {
        Ok(Vec::new())
    }

    fn capabilities(&self, _device_id: &str) -> Result<CameraCapabilities, CameraError> {
        Err(CameraError("Apple camera backend is unavailable".into()))
    }

    fn open(&self, _config: CameraConfig) -> Result<Box<dyn CameraSession>, CameraError> {
        Err(CameraError("Apple camera backend is unavailable".into()))
    }
}
