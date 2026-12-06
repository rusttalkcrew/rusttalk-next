//! Camera selection and capture for native video tracks (V4L2 on Linux, Media Foundation on
//! Windows, AVFoundation on macOS). Frames are converted to I420 on a capture thread and fed
//! to a LiveKit source.

use std::{
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::screen::rgba_to_i420;
use anyhow::{Context, Result, anyhow, ensure};
use livekit::webrtc::{
    video_frame::{I420Buffer, VideoBuffer, VideoFrame, VideoRotation},
    video_source::{VideoResolution, native::NativeVideoSource},
};
use nokhwa::{
    Buffer,
    pixel_format::RgbAFormat,
    utils::{ApiBackend, CameraFormat, CameraIndex, CameraInfo, FrameFormat},
};
#[cfg(not(target_os = "linux"))]
use nokhwa::{
    Camera,
    utils::{RequestedFormat, RequestedFormatType},
};

#[cfg(target_os = "linux")]
#[path = "camera/linux.rs"]
mod linux;

/// Resolution choices offered to people. The camera's closest mode is used.
pub const HEIGHTS: [u32; 3] = [480, 720, 1080];
pub const FRAME_RATES: [u32; 2] = [15, 30];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CameraDevice {
    pub name: String,
    /// The physical device: the system's unique ID (Windows, macOS) or its sysfs device
    /// (Linux). A list index can point at another device once one is unplugged.
    id: String,
    /// Nodes of this device, lowest first. Linux also lists a USB webcam's metadata-only
    /// node; `start` tries each until one delivers video.
    indexes: Vec<CameraIndex>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CameraOptions {
    pub height: u32,
    pub fps: u32,
}

impl Default for CameraOptions {
    fn default() -> Self {
        Self {
            height: 720,
            fps: 30,
        }
    }
}

impl CameraOptions {
    pub(crate) fn validate(self) -> Result<()> {
        ensure!(HEIGHTS.contains(&self.height), "invalid camera resolution");
        ensure!(FRAME_RATES.contains(&self.fps), "invalid camera frame rate");
        Ok(())
    }
}

// Nokhwa initializes COM only on the first thread that touches Media Foundation.
#[cfg(windows)]
fn init_com() {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
    // Same apartment as nokhwa's own call; S_FALSE on a thread that already has it.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
}

#[cfg(not(windows))]
fn init_com() {}

/// macOS asks the person for camera access once; AVFoundation lists no cameras and opens
/// none until they allow it. Waits for their answer.
#[cfg(target_os = "macos")]
fn camera_access() -> Result<()> {
    if nokhwa::nokhwa_check() {
        return Ok(());
    }
    let (answer, answered) = mpsc::sync_channel(1);
    nokhwa::nokhwa_initialize(move |granted| {
        let _ = answer.try_send(granted);
    });
    let granted = answered
        .recv_timeout(Duration::from_secs(120))
        .unwrap_or(false);
    ensure!(
        granted,
        "camera access is off for RustTalk; allow it in System Settings, Privacy & Security, Camera"
    );
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn camera_access() -> Result<()> {
    Ok(())
}

/// Cameras with their system names, one entry per physical device in device order.
/// Blocks briefly; call off the UI thread.
pub fn list_cameras() -> Result<Vec<CameraDevice>> {
    camera_access()?;
    let found = std::thread::spawn(|| {
        init_com();
        nokhwa::query(ApiBackend::Auto)
    })
    .join()
    .map_err(|_| anyhow!("camera listing panicked"))??;
    Ok(group(found, node_id))
}

/// The physical device behind a node. Windows and macOS give each device a unique ID;
/// V4L2 gives none, so Linux uses the sysfs device the node belongs to, which a webcam's
/// video and metadata nodes share (`sysfs_id`). Without one (a virtual camera), its
/// place and name, so at least a camera of another name never passes for it.
fn node_id(info: &CameraInfo) -> String {
    #[cfg(target_os = "linux")]
    if let Ok(n) = info.index().as_index()
        && let Ok(path) = std::fs::canonicalize(format!("/sys/class/video4linux/video{n}/device"))
    {
        return sysfs_id(&path);
    }
    #[cfg(not(target_os = "linux"))]
    if !info.misc().is_empty() {
        return info.misc();
    }
    format!("{} {}", info.index(), info.human_name())
}

/// A device's sysfs interface `path` is its place on the bus, which another device
/// plugged into the same port takes over. So the USB device's vendor, product and,
/// where it has one, serial number go with it: a different model, or the same model
/// with another serial, is never taken for this one.
#[cfg(any(target_os = "linux", test))]
fn sysfs_id(path: &std::path::Path) -> String {
    let mut id = path.to_string_lossy().into_owned();
    let usb = path.parent();
    for file in ["idVendor", "idProduct", "serial"] {
        let value = usb.and_then(|usb| std::fs::read_to_string(usb.join(file)).ok());
        if let Some(value) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            id.push('#');
            id.push_str(value);
        }
    }
    id
}

/// How long one wait for a frame lasts before checking whether to stop.
#[cfg(target_os = "linux")]
const FRAME_WAIT: Duration = Duration::from_millis(250);

/// An opened camera node. On Linux it is a V4L2 stream whose read has a timeout;
/// elsewhere nokhwa's blocking read, with the device hold released on Stop so a
/// stuck read can be abandoned.
enum Node {
    #[cfg(target_os = "linux")]
    V4l2(linux::LinuxCamera),
    #[cfg(not(target_os = "linux"))]
    Nokhwa(Camera),
}

impl Node {
    fn open(index: CameraIndex) -> Result<Self> {
        #[cfg(target_os = "linux")]
        return Ok(Self::V4l2(linux::LinuxCamera::new(&index)?));
        #[cfg(not(target_os = "linux"))]
        return Ok(Self::Nokhwa(Camera::new(
            index,
            RequestedFormat::new::<RgbAFormat>(FIRST_REQUEST),
        )?));
    }

    fn info(&self) -> &CameraInfo {
        match self {
            #[cfg(target_os = "linux")]
            Self::V4l2(camera) => camera.info(),
            #[cfg(not(target_os = "linux"))]
            Self::Nokhwa(camera) => camera.info(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn formats(&mut self) -> Result<Vec<CameraFormat>> {
        match self {
            #[cfg(target_os = "linux")]
            Self::V4l2(camera) => camera.formats(),
            #[cfg(not(target_os = "linux"))]
            Self::Nokhwa(camera) => Ok(camera.compatible_camera_formats()?),
        }
    }

    fn format(&self) -> CameraFormat {
        match self {
            #[cfg(target_os = "linux")]
            Self::V4l2(camera) => camera.format(),
            #[cfg(not(target_os = "linux"))]
            Self::Nokhwa(camera) => camera.camera_format(),
        }
    }

    fn set_format(&mut self, format: CameraFormat) -> Result<()> {
        match self {
            #[cfg(target_os = "linux")]
            Self::V4l2(camera) => camera.set_format(format),
            #[cfg(not(target_os = "linux"))]
            Self::Nokhwa(camera) => {
                camera.set_camera_requset(RequestedFormat::with_formats(
                    RequestedFormatType::Exact(format),
                    &[format.format()],
                ))?;
                Ok(())
            }
        }
    }

    fn open_stream(&mut self) -> Result<()> {
        match self {
            #[cfg(target_os = "linux")]
            Self::V4l2(camera) => camera.open_stream(),
            #[cfg(not(target_os = "linux"))]
            Self::Nokhwa(camera) => Ok(camera.open_stream()?),
        }
    }

    /// The next frame, or `None` once stopped. On Linux a read that times out
    /// returns here so the stop flag is checked even when no frame arrives.
    fn frame(&mut self, stopped: &AtomicBool) -> Result<Option<Buffer>> {
        match self {
            #[cfg(target_os = "linux")]
            Self::V4l2(camera) => camera.frame(stopped),
            #[cfg(not(target_os = "linux"))]
            Self::Nokhwa(camera) => {
                if stopped.load(Ordering::Relaxed) {
                    Ok(None)
                } else {
                    Ok(Some(camera.frame()?))
                }
            }
        }
    }

    fn stop_stream(&mut self) {
        match self {
            #[cfg(target_os = "linux")]
            Self::V4l2(camera) => camera.stop_stream(),
            #[cfg(not(target_os = "linux"))]
            Self::Nokhwa(camera) => {
                if let Err(error) = camera.stop_stream() {
                    tracing::warn!(%error, "could not stop camera");
                }
            }
        }
    }
}

fn group(mut found: Vec<CameraInfo>, id_of: impl Fn(&CameraInfo) -> String) -> Vec<CameraDevice> {
    // V4L2 lists /dev/video* in directory order.
    found.sort_by_key(|info| info.index().as_index().unwrap_or(u32::MAX));
    let mut cameras: Vec<CameraDevice> = Vec::new();
    for info in found {
        let id = id_of(&info);
        // Open by the unique ID where the system takes one, never by a place in its list.
        let index = if cfg!(any(windows, target_os = "macos")) && !info.misc().is_empty() {
            CameraIndex::String(info.misc())
        } else {
            info.index().clone()
        };
        match cameras.iter_mut().find(|camera| camera.id == id) {
            Some(camera) => camera.indexes.push(index),
            None => cameras.push(CameraDevice {
                name: info.human_name(),
                id,
                indexes: vec![index],
            }),
        }
    }
    // Two identical cards would look the same in a list, and a pick saved by name
    // would open the first: number the others.
    let mut seen: Vec<String> = Vec::new();
    for camera in &mut cameras {
        let same = seen.iter().filter(|name| **name == camera.name).count();
        seen.push(camera.name.clone());
        if same > 0 {
            camera.name = format!("{} ({})", camera.name, same + 1);
        }
    }
    cameras
}

/// Devices this app has open, by ID, with the flag that stops their user.
static HELD: Mutex<Vec<(String, Arc<AtomicBool>)>> = Mutex::new(Vec::new());
static RELEASED: Condvar = Condvar::new();

/// How long opening a device waits for its previous user to let go: a read can't be
/// interrupted, so a stopped device stays open until its current read returns.
const RELEASE_WAIT: Duration = Duration::from_secs(3);

/// This app's hold on a device, dropped after the device is closed.
struct Hold(String);

impl Hold {
    fn take(id: &str, stop: &Arc<AtomicBool>) -> Result<Self> {
        let held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        ensure!(
            !held
                .iter()
                .any(|(h, stopping)| h == id && !stopping.load(Ordering::Relaxed)),
            "the device is already in use in this call"
        );
        let (mut held, waited) = RELEASED
            .wait_timeout_while(held, RELEASE_WAIT, |held| held.iter().any(|(h, _)| h == id))
            .unwrap_or_else(PoisonError::into_inner);
        ensure!(
            !waited.timed_out(),
            "the device is still closing; try again in a moment"
        );
        held.push((id.to_owned(), stop.clone()));
        Ok(Self(id.to_owned()))
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = held.iter().position(|(h, _)| *h == self.0) {
            held.swap_remove(at);
        }
        RELEASED.notify_all();
    }
}

/// The worker's hold, released by the stop side too. A read that never returns
/// (nokhwa on Windows and macOS) then cannot keep the next open waiting for it.
#[derive(Default)]
struct HoldSlot {
    hold: Mutex<Option<Hold>>,
    released: AtomicBool,
}

impl HoldSlot {
    fn put(&self, hold: Hold) {
        let mut slot = self.hold.lock().unwrap_or_else(PoisonError::into_inner);
        if self.released.load(Ordering::Relaxed) {
            return;
        }
        *slot = Some(hold);
    }

    fn release(&self) {
        self.released.store(true, Ordering::Relaxed);
        let mut slot = self.hold.lock().unwrap_or_else(PoisonError::into_inner);
        slot.take();
    }
}

impl Drop for HoldSlot {
    fn drop(&mut self) {
        self.hold.get_mut().expect("hold lock").take();
    }
}

/// Releases the device hold when the capture worker ends, however it ends.
struct ReleaseHold<'a>(&'a HoldSlot);

impl Drop for ReleaseHold<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl CameraDevice {
    /// Open in this app and not being stopped, such as the camera on in the call.
    pub fn in_use(&self) -> bool {
        let held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        held.iter()
            .any(|(h, stopping)| *h == self.id && !stopping.load(Ordering::Relaxed))
    }
}

/// Open one node of `device` in the mode closest to `wanted`, then make sure it is
/// still that device before any frame is read.
fn open_node(
    device: &str,
    index: CameraIndex,
    wanted: CameraOptions,
) -> Result<(Node, Vec<CameraFormat>)> {
    #[cfg(target_os = "macos")]
    let formats =
        settable(nokhwa_bindings_macos::AVCaptureDevice::new(&index)?.supported_formats()?);
    let mut camera = Node::open(index)?;
    ensure!(
        node_id(camera.info()) == device,
        "another device took this one's place"
    );
    #[cfg(not(target_os = "macos"))]
    let formats = camera.formats()?;
    let format = pick(&formats, wanted).context("device offers no usable mode")?;
    camera.set_format(format)?;
    camera.open_stream()?;
    Ok((camera, formats))
}

// shortcut: nokhwa 0.10's AVFoundation backend has three bugs worked around here. Its
// mode list (`compatible_camera_formats`) filters out the camera's own pixel format and is
// always empty, so modes come from its bindings instead. It lists both ends of each frame
// rate range but can only set the top one, so a 15 fps choice runs at the range's top. And
// with no request it opens the first listed mode, a range bottom, which fails. Replace it
// with direct AVFoundation calls if a camera still misbehaves.
#[cfg(target_os = "macos")]
const FIRST_REQUEST: RequestedFormatType = RequestedFormatType::AbsoluteHighestFrameRate;
#[cfg(all(not(target_os = "macos"), not(target_os = "linux")))]
const FIRST_REQUEST: RequestedFormatType = RequestedFormatType::None;

/// The fastest rate of each size and pixel format: the top of its range, which is the only
/// rate nokhwa can set on macOS.
#[cfg(target_os = "macos")]
fn settable(formats: Vec<CameraFormat>) -> Vec<CameraFormat> {
    let fastest = |of: &CameraFormat| {
        formats
            .iter()
            .filter(|f| f.resolution() == of.resolution() && f.format() == of.format())
            .map(CameraFormat::frame_rate)
            .max()
    };
    formats
        .iter()
        .copied()
        .filter(|f| fastest(f) == Some(f.frame_rate()))
        .collect()
}

/// The closest mode in height, then one that reaches the frame rate, then the one closest
/// to 16:9. Uncompressed wins ties.
fn pick(formats: &[CameraFormat], options: CameraOptions) -> Option<CameraFormat> {
    formats.iter().copied().min_by_key(|format| {
        let resolution = format.resolution();
        (
            resolution.height_y.abs_diff(options.height),
            options.fps.saturating_sub(format.frame_rate()),
            format.frame_rate().abs_diff(options.fps),
            resolution.width_x.abs_diff(resolution.height_y * 16 / 9),
            format.format() == FrameFormat::MJPEG,
        )
    })
}

pub type RgbaImage = image::RgbaImage;

fn to_rgba(frame: &Buffer) -> Result<RgbaImage> {
    Ok(match frame.source_frame_format() {
        // Pure-Rust JPEG; nokhwa's own MJPEG decoder needs a C library.
        FrameFormat::MJPEG => {
            image::load_from_memory_with_format(frame.buffer(), image::ImageFormat::Jpeg)?
                .into_rgba8()
        }
        _ => frame.decode_image::<RgbAFormat>()?,
    })
}

fn to_i420(frame: &Buffer) -> Result<(I420Buffer, RgbaImage)> {
    let rgba = to_rgba(frame)?;
    Ok((
        rgba_to_i420(rgba.width(), rgba.height(), rgba.as_raw())?,
        rgba,
    ))
}

/// A running camera. Dropping it stops capture and releases the device.
pub struct CameraCapture {
    pub source: NativeVideoSource,
    /// Width, height and frame rate the camera delivers.
    pub mode: (u32, u32, u32),
    /// Entries of `HEIGHTS` this camera offers.
    pub heights: Vec<u32>,
    preview: Arc<Mutex<Option<RgbaImage>>>,
    stop: Arc<AtomicBool>,
    hold: Arc<HoldSlot>,
    thread: Option<JoinHandle<()>>,
}

impl CameraCapture {
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Stop capture without waiting. The device hold is released now, so a stuck
    /// read on Windows or macOS cannot keep the next open waiting for it. On Linux
    /// the worker also ends within one frame timeout.
    pub fn stop(mut self) -> JoinHandle<()> {
        self.stop.store(true, Ordering::Relaxed);
        self.hold.release();
        self.thread.take().expect("capture thread")
    }

    /// The newest frame since the last call, for a local preview.
    pub fn take_preview(&self) -> Option<RgbaImage> {
        self.preview.lock().ok()?.take()
    }
}

impl Drop for CameraCapture {
    fn drop(&mut self) {
        // The thread exits after its current frame; joining would block the caller.
        self.stop.store(true, Ordering::Relaxed);
        self.hold.release();
    }
}

/// First frame size, delivered mode, and offered `HEIGHTS`.
type Opened = (VideoResolution, (u32, u32, u32), Vec<u32>);

/// Open a camera in the closest supported mode and wait for its first frame. Blocks for up
/// to 8 seconds: call off the UI thread, inside a Tokio runtime context (LiveKit's source
/// needs one).
pub fn start(device: CameraDevice, options: CameraOptions) -> Result<CameraCapture> {
    options.validate()?;
    camera_access()?;
    let (ready, opened) = mpsc::sync_channel::<Result<Opened>>(1);
    let (give, take) = mpsc::sync_channel::<NativeVideoSource>(1);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let preview = Arc::new(Mutex::new(None));
    let latest = preview.clone();
    let hold = Arc::new(HoldSlot::default());
    let slot = hold.clone();
    let thread = std::thread::Builder::new()
        .name("camera".into())
        .spawn(move || {
            init_com();
            let held = match Hold::take(&device.id, &stopped) {
                Ok(hold) => hold,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            slot.put(held);
            let _release = ReleaseHold(&slot);
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            let open = |index: CameraIndex| -> Result<(Node, I420Buffer, Opened)> {
                let (mut camera, formats) = open_node(&device.id, index, options)?;
                let Some(first) = camera.frame(&stopped)? else {
                    anyhow::bail!("stopped before the first camera frame");
                };
                let (first, rgba) = to_i420(&first)?;
                *latest.lock().expect("preview lock") = Some(rgba);
                let size = VideoResolution {
                    width: first.width(),
                    height: first.height(),
                };
                let format = camera.format();
                let heights = HEIGHTS
                    .into_iter()
                    .filter(|h| formats.iter().any(|f| f.resolution().height_y == *h))
                    .collect();
                let mode = (format.width(), format.height(), format.frame_rate());
                Ok((camera, first, (size, mode, heights)))
            };
            let mut opened = Err(anyhow!("camera has no device node"));
            for index in device.indexes.clone() {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                opened = open(index);
                match &opened {
                    Ok(_) => break,
                    Err(error) => {
                        tracing::debug!(error = %format_args!("{error:#}"), "camera node unusable")
                    }
                }
            }
            let (mut camera, first, opened) = match opened {
                Ok(opened) => opened,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            if ready.send(Ok(opened)).is_err() {
                return;
            }
            let Ok(source) = take.recv() else {
                return;
            };
            source.capture_frame(&VideoFrame::new(VideoRotation::VideoRotation0, first));
            let mut failures = 0;
            loop {
                let frame = match camera.frame(&stopped) {
                    Ok(Some(frame)) => frame,
                    Ok(None) => break,
                    Err(error) if failures < 30 => {
                        failures += 1;
                        tracing::debug!(%error, "skipped camera frame");
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "camera capture ended");
                        break;
                    }
                };
                match to_i420(&frame) {
                    Ok((frame, rgba)) => {
                        failures = 0;
                        source
                            .capture_frame(&VideoFrame::new(VideoRotation::VideoRotation0, frame));
                        if let Ok(mut slot) = latest.lock() {
                            *slot = Some(rgba);
                        }
                    }
                    // Webcams send the odd corrupt frame; only a run of them ends capture.
                    Err(error) if failures < 30 => {
                        failures += 1;
                        tracing::debug!(%error, "skipped camera frame");
                    }
                    Err(error) => {
                        tracing::warn!(%error, "camera capture ended");
                        break;
                    }
                }
            }
            camera.stop_stream();
        })?;
    let (size, mode, heights) = match opened.recv_timeout(Duration::from_secs(8)) {
        Ok(opened) => opened?,
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            anyhow::bail!("camera thread ended before supplying video")
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            stop.store(true, Ordering::Relaxed);
            hold.release();
            anyhow::bail!("timed out waiting for the first camera frame")
        }
    };
    let source = NativeVideoSource::new(size, false);
    give.send(source.clone())?;
    Ok(CameraCapture {
        source,
        mode,
        heights,
        preview,
        stop,
        hold,
        thread: Some(thread),
    })
}

impl CameraDevice {
    /// A device by name only, for tests of other crates: it never opens.
    pub fn named(name: &str) -> Self {
        Self {
            name: name.into(),
            id: name.into(),
            indexes: Vec::new(),
        }
    }
}

/// A camera or capture card shared as a screen: its thread, stopped when dropped.
pub(crate) struct DeviceShare {
    stop: Arc<AtomicBool>,
    hold: Arc<HoldSlot>,
    thread: JoinHandle<()>,
    last_frame: Arc<Mutex<Instant>>,
}

/// A device that sends no frame for this long ends its share: on Windows and macOS
/// a read can't time out, so a capture card that lost its signal would otherwise
/// look live forever.
const STALL: Duration = Duration::from_secs(10);

impl DeviceShare {
    pub(crate) fn is_finished(&self) -> bool {
        self.thread.is_finished()
            || self
                .last_frame
                .lock()
                .is_ok_and(|last| last.elapsed() > STALL)
    }
}

impl Drop for DeviceShare {
    fn drop(&mut self) {
        // Release the hold now; on Windows and macOS the worker may stay in its read
        // until that device returns, but it no longer keeps the next open waiting.
        self.stop.store(true, Ordering::Relaxed);
        self.hold.release();
    }
}

/// Open `device` in the mode closest to the screen share's options (capture cards
/// offer 60 FPS, so these are not limited to the camera's choices) and send its
/// frames as screen frames, in RGBA. The first frame comes later; an error ends `frames`.
pub(crate) fn share_as_screen(
    device: CameraDevice,
    options: crate::screen::ScreenOptions,
) -> Result<(
    String,
    tokio::sync::watch::Receiver<Option<crate::screen::BgraFrame>>,
    DeviceShare,
)> {
    camera_access()?;
    let wanted = CameraOptions {
        height: options.max_height.unwrap_or(2160),
        fps: options.fps,
    };
    let (output, frames) = tokio::sync::watch::channel(None);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let last_frame = Arc::new(Mutex::new(Instant::now()));
    let latest = last_frame.clone();
    let hold = Arc::new(HoldSlot::default());
    let slot = hold.clone();
    let name = device.name.clone();
    let thread = std::thread::Builder::new()
        .name("device share".into())
        .spawn(move || {
            init_com();
            let held = match Hold::take(&device.id, &stopped) {
                Ok(hold) => hold,
                Err(error) => {
                    tracing::warn!(error = %format_args!("{error:#}"), "could not open the device to share");
                    return;
                }
            };
            slot.put(held);
            let _release = ReleaseHold(&slot);
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            let mut camera = None;
            let mut last = None;
            for index in device.indexes {
                match open_node(&device.id, index, wanted) {
                    Ok((opened, _)) => {
                        camera = Some(opened);
                        break;
                    }
                    Err(error) => {
                        tracing::debug!(error = %format_args!("{error:#}"), "device node unusable");
                        last = Some(error);
                    }
                }
            }
            let Some(mut camera) = camera else {
                let error = last.map(|e| format!("{e:#}")).unwrap_or_default();
                tracing::warn!(%error, "could not open the device to share");
                return;
            };
            let mut failures = 0;
            loop {
                if output.is_closed() {
                    break;
                }
                let frame = match camera.frame(&stopped) {
                    Ok(Some(frame)) => frame,
                    Ok(None) => break,
                    Err(error) if failures < 30 => {
                        failures += 1;
                        tracing::debug!(%error, "skipped device frame");
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "device share ended");
                        break;
                    }
                };
                match to_rgba(&frame) {
                    Ok(rgba) => {
                        failures = 0;
                        if let Ok(mut last) = latest.lock() {
                            *last = Instant::now();
                        }
                        let (width, height) = rgba.dimensions();
                        let _ = output.send(Some(crate::screen::BgraFrame {
                            width,
                            height,
                            pixels: rgba.into_raw(),
                        }));
                    }
                    Err(error) if failures < 30 => {
                        failures += 1;
                        tracing::debug!(%error, "skipped device frame");
                    }
                    Err(error) => {
                        tracing::warn!(%error, "device share ended");
                        break;
                    }
                }
            }
            camera.stop_stream();
        })?;
    Ok((
        name,
        frames,
        DeviceShare {
            stop,
            hold,
            thread,
            last_frame,
        },
    ))
}

#[cfg(test)]
mod tests {
    use nokhwa::utils::Resolution;

    use super::*;

    #[test]
    fn groups_nodes_by_physical_device() {
        let node = |name, index| CameraInfo::new(name, "", "", CameraIndex::Index(index));
        // Two identical cards stay apart; a webcam's metadata node joins its video node.
        let usb = |info: &CameraInfo| match info.index().as_index().unwrap() {
            0 | 3 => "usb-1".to_owned(),
            n => format!("usb-{n}"),
        };
        let cameras = group(
            vec![
                node("Cam", 3),
                node("Other", 2),
                node("Cam", 0),
                node("Cam", 5),
            ],
            usb,
        );
        let listed: Vec<_> = cameras
            .iter()
            .map(|camera| (camera.name.as_str(), camera.indexes.clone()))
            .collect();
        let index = CameraIndex::Index;
        assert_eq!(
            listed,
            [
                ("Cam", vec![index(0), index(3)]),
                ("Other", vec![index(2)]),
                ("Cam (2)", vec![index(5)])
            ]
        );
    }

    /// Two cameras swapped on one USB port share a sysfs place; their serial numbers,
    /// or a different model, still tell them apart.
    #[test]
    fn a_camera_on_the_same_port_is_told_apart() {
        let root = std::env::temp_dir().join(format!("rusttalk-sysfs-{}", std::process::id()));
        let usb = root.join("1-2");
        let interface = usb.join("1-2:1.0");
        std::fs::create_dir_all(&interface).unwrap();
        let plug = |vendor: &str, product: &str, serial: Option<&str>| {
            std::fs::write(usb.join("idVendor"), format!("{vendor}\n")).unwrap();
            std::fs::write(usb.join("idProduct"), format!("{product}\n")).unwrap();
            match serial {
                Some(serial) => std::fs::write(usb.join("serial"), serial).unwrap(),
                None => drop(std::fs::remove_file(usb.join("serial"))),
            }
            sysfs_id(&interface)
        };
        let first = plug("046d", "085e", Some("A1"));
        assert_eq!(
            first,
            plug("046d", "085e", Some("A1")),
            "the same camera again"
        );
        assert_ne!(first, plug("046d", "085e", Some("B2")), "another serial");
        assert_ne!(first, plug("1e4e", "0110", None), "another model");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_device_opens_again_once_released() {
        let id = "hold test device";
        let device = CameraDevice::named(id);
        let stop = Arc::new(AtomicBool::new(false));
        let first = Hold::take(id, &stop).unwrap();
        assert!(device.in_use());
        // In use and not stopping: refused at once.
        assert!(Hold::take(id, &Arc::default()).is_err());
        // Stopping: no longer offered, and opening waits for the release.
        stop.store(true, Ordering::Relaxed);
        assert!(!device.in_use());
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(first);
        });
        let second = Hold::take(id, &Arc::default()).unwrap();
        release.join().unwrap();
        assert!(device.in_use());
        drop(second);
        assert!(!device.in_use());
    }

    /// A worker stuck in a read that never returns still lets go on Stop: its hold
    /// lives in the shared slot the stop side can release.
    #[test]
    fn a_stalled_worker_lets_go_on_stop() {
        let id = "stalled test device";
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let slot = Arc::new(HoldSlot::default());
        let worker_slot = slot.clone();
        let (blocked, is_blocked) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let hold = Hold::take(id, &stopped).unwrap();
            worker_slot.put(hold);
            blocked.send(()).unwrap();
            // Stands in for a frame read that never returns.
            let _ = resumed.recv();
        });
        is_blocked.recv().unwrap();
        assert!(CameraDevice::named(id).in_use());
        stop.store(true, Ordering::Relaxed);
        slot.release();
        let started = Instant::now();
        let again = Hold::take(id, &Arc::default());
        assert!(again.is_ok(), "the stalled worker let go");
        assert!(started.elapsed() < Duration::from_millis(500));
        resume.send(()).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn picks_the_closest_mode() {
        let mode = |w, h, format, fps| CameraFormat::new(Resolution::new(w, h), format, fps);
        let formats = [
            mode(640, 480, FrameFormat::YUYV, 30),
            mode(1280, 720, FrameFormat::YUYV, 10),
            mode(1280, 720, FrameFormat::MJPEG, 30),
            mode(1920, 1080, FrameFormat::MJPEG, 30),
            mode(1440, 1080, FrameFormat::YUYV, 30),
        ];
        let want = |height, fps| pick(&formats, CameraOptions { height, fps }).unwrap();
        assert_eq!(want(720, 30), formats[2]);
        assert_eq!(want(720, 15), formats[2]);
        assert_eq!(want(480, 15), formats[0]);
        assert_eq!(want(1080, 15), formats[3]);
        let wide = [formats[4], formats[3]];
        assert_eq!(
            pick(
                &wide,
                CameraOptions {
                    height: 1080,
                    fps: 30
                }
            ),
            Some(formats[3])
        );
        let slow = [formats[1]];
        assert_eq!(pick(&slow, CameraOptions::default()), Some(formats[1]));
        assert_eq!(pick(&[], CameraOptions::default()), None);
        assert!(
            CameraOptions {
                height: 360,
                fps: 30
            }
            .validate()
            .is_err()
        );
        assert!(
            CameraOptions {
                height: 720,
                fps: 60
            }
            .validate()
            .is_err()
        );
    }
}
