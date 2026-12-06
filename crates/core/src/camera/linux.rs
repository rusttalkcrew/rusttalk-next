//! V4L2 capture with a read timeout, so a stopped or stalled device releases its
//! handle. nokhwa's V4L2 backend cannot set the stream timeout, so this reads the
//! device directly and returns the same `Buffer` the rest of the camera code uses.

use std::{
    ffi::c_void,
    io, mem, ptr, slice,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use nokhwa::{
    Buffer,
    utils::{CameraFormat, CameraIndex, CameraInfo, FrameFormat, Resolution},
};
use v4l::{
    Device, Format, FourCC,
    buffer::Type,
    device::Handle,
    fraction::Fraction,
    frameinterval::FrameIntervalEnum,
    framesize::FrameSizeEnum,
    memory::Memory,
    v4l_sys::{v4l2_buffer, v4l2_requestbuffers},
    v4l2::{self, vidioc},
    video::{Capture, capture::Parameters},
};

use super::FRAME_WAIT;

/// A V4L2 device and its open stream. The stream owns a reference to the device's
/// file handle, so stopping it always closes our own fd, never another thread's.
pub(super) struct LinuxCamera {
    device: Arc<Mutex<Device>>,
    stream: Option<MmapStream>,
    format: CameraFormat,
    info: CameraInfo,
    stride: u32,
}

impl LinuxCamera {
    pub(super) fn new(index: &CameraIndex) -> Result<Self> {
        let number = index.as_index().context("V4L2 needs a device number")?;
        let device = Device::new(number as usize).context("open the camera device")?;
        let current = device.format().context("read the camera format")?;
        let caps = device.query_caps().context("read the camera name")?;
        let fps = device
            .params()
            .ok()
            .and_then(|params| fps_from_interval(params.interval))
            .unwrap_or(30);
        let format = camera_format(&current, fps)?;
        // nokhwa lists cameras by their sysfs name. A virtual camera has no sysfs
        // device link, so its id falls back to that name; the name read here must match.
        let name = std::fs::read_to_string(format!("/sys/class/video4linux/video{number}/name"))
            .ok()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| caps.card.clone());
        let info = CameraInfo::new(&name, &caps.driver, "", index.clone());
        Ok(Self {
            device: Arc::new(Mutex::new(device)),
            stream: None,
            format,
            info,
            stride: current.stride,
        })
    }

    pub(super) fn info(&self) -> &CameraInfo {
        &self.info
    }

    pub(super) fn format(&self) -> CameraFormat {
        self.format
    }

    pub(super) fn formats(&mut self) -> Result<Vec<CameraFormat>> {
        let device = self.device.lock().unwrap_or_else(PoisonError::into_inner);
        let default_fps = device
            .params()
            .ok()
            .and_then(|params| fps_from_interval(params.interval))
            .unwrap_or(30);
        let mut formats = Vec::new();
        for description in device.enum_formats().context("list camera formats")? {
            let Some(format) = fourcc_to_format(description.fourcc) else {
                continue;
            };
            for frame_size in device
                .enum_framesizes(description.fourcc)
                .context("list camera sizes")?
            {
                for (width, height) in sizes(frame_size.size) {
                    let rates = device
                        .enum_frameintervals(description.fourcc, width, height)
                        .map(|intervals| {
                            let mut rates = Vec::new();
                            for interval in intervals {
                                match interval.interval {
                                    FrameIntervalEnum::Discrete(time) => {
                                        rates.extend(fps_from_interval(time));
                                    }
                                    // The ends are the fastest and slowest rates offered.
                                    FrameIntervalEnum::Stepwise(step) => {
                                        rates.extend(fps_from_interval(step.min));
                                        rates.extend(fps_from_interval(step.max));
                                    }
                                }
                            }
                            rates.sort_unstable();
                            rates.dedup();
                            rates
                        })
                        .unwrap_or_default();
                    if rates.is_empty() {
                        formats.push(CameraFormat::new(
                            Resolution::new(width, height),
                            format,
                            default_fps,
                        ));
                    } else {
                        for fps in rates {
                            formats.push(CameraFormat::new(
                                Resolution::new(width, height),
                                format,
                                fps,
                            ));
                        }
                    }
                }
            }
        }
        formats.sort_by_key(|format| {
            (
                format.resolution().width_x,
                format.resolution().height_y,
                format.frame_rate(),
                format.format(),
            )
        });
        formats.dedup();
        Ok(formats)
    }

    pub(super) fn set_format(&mut self, wanted: CameraFormat) -> Result<()> {
        let fourcc = format_to_fourcc(wanted.format()).context("unsupported camera format")?;
        let device = self.device.lock().unwrap_or_else(PoisonError::into_inner);
        let actual = device
            .set_format(&Format::new(
                wanted.resolution().width_x,
                wanted.resolution().height_y,
                fourcc,
            ))
            .context("set the camera format")?;
        // The driver may keep its own rate; report the one it will actually use.
        let fps = device
            .set_params(&Parameters::with_fps(wanted.frame_rate()))
            .ok()
            .and_then(|params| fps_from_interval(params.interval))
            .unwrap_or(wanted.frame_rate());
        self.format = camera_format(&actual, fps)?;
        self.stride = actual.stride;
        Ok(())
    }

    pub(super) fn open_stream(&mut self) -> Result<()> {
        let device = self.device.lock().unwrap_or_else(PoisonError::into_inner);
        let mut stream = MmapStream::new(&device).context("open camera stream")?;
        stream.start().context("start camera stream")?;
        self.stream = Some(stream);
        Ok(())
    }

    /// The next frame, or `None` once `stopped`. A timed-out read returns to this
    /// loop, so Stop is seen even when the device sends no frames.
    pub(super) fn frame(&mut self, stopped: &AtomicBool) -> Result<Option<Buffer>> {
        let format = self.format;
        let stride = self.stride;
        loop {
            if stopped.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let Some(stream) = self.stream.as_mut() else {
                bail!("camera stream is not open");
            };
            match stream.dequeue(FRAME_WAIT) {
                Ok((index, used)) => {
                    let bytes = tighten(stream.buffer(index), used, format, stride);
                    stream.queue(index).context("queue camera frame")?;
                    return Ok(Some(Buffer::new(
                        format.resolution(),
                        &bytes,
                        format.format(),
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::TimedOut => continue,
                Err(error) => return Err(error).context("read a camera frame"),
            }
        }
    }

    pub(super) fn stop_stream(&mut self) {
        self.stream = None;
    }
}

/// `PROT_READ | PROT_WRITE` and `MAP_SHARED`, from Linux's mmap(2).
const PROT_READ_WRITE: std::os::raw::c_int = 0x1 | 0x2;
const MAP_SHARED: std::os::raw::c_int = 0x1;
/// `POLLIN`, from Linux's poll(2).
const POLLIN: i16 = 0x1;
/// Enough buffers to keep the device busy while one frame is copied.
const BUFFERS: u32 = 4;

/// Direct mmap capture that queues and dequeues by hand. v4l's own `next` queues a
/// buffer again after a timed-out read, while the kernel still holds it; the kernel
/// then rejects every later read. Here a timeout only retries the dequeue, and a
/// buffer goes back into the queue only after it came out.
struct MmapStream {
    handle: Arc<Handle>,
    buffers: Vec<(*mut u8, usize)>,
    streaming: bool,
}

impl MmapStream {
    fn new(device: &Device) -> io::Result<Self> {
        let handle = device.handle();
        let fd = handle.fd();
        let mut request = v4l2_requestbuffers {
            count: BUFFERS,
            type_: Type::VideoCapture as u32,
            memory: Memory::Mmap as u32,
            ..unsafe { mem::zeroed() }
        };
        unsafe {
            v4l2::ioctl(
                fd,
                vidioc::VIDIOC_REQBUFS,
                &mut request as *mut _ as *mut c_void,
            )?;
        }
        let mut stream = Self {
            handle,
            buffers: Vec::with_capacity(request.count as usize),
            streaming: false,
        };
        for index in 0..request.count {
            let mut buffer = v4l2_buffer {
                index,
                type_: Type::VideoCapture as u32,
                memory: Memory::Mmap as u32,
                ..unsafe { mem::zeroed() }
            };
            unsafe {
                v4l2::ioctl(
                    fd,
                    vidioc::VIDIOC_QUERYBUF,
                    &mut buffer as *mut _ as *mut c_void,
                )?;
            }
            let length = buffer.length as usize;
            let mapped = unsafe {
                v4l2::mmap(
                    ptr::null_mut(),
                    length,
                    PROT_READ_WRITE,
                    MAP_SHARED,
                    fd,
                    buffer.m.offset as _,
                )?
            };
            stream.buffers.push((mapped as *mut u8, length));
        }
        if stream.buffers.is_empty() {
            return Err(io::Error::other("the camera offers no buffers"));
        }
        Ok(stream)
    }

    fn start(&mut self) -> io::Result<()> {
        for index in 0..self.buffers.len() {
            self.queue(index)?;
        }
        let mut kind = Type::VideoCapture as u32;
        unsafe {
            v4l2::ioctl(
                self.handle.fd(),
                vidioc::VIDIOC_STREAMON,
                &mut kind as *mut _ as *mut c_void,
            )?;
        }
        self.streaming = true;
        Ok(())
    }

    fn queue(&mut self, index: usize) -> io::Result<()> {
        let mut buffer = v4l2_buffer {
            index: index as u32,
            type_: Type::VideoCapture as u32,
            memory: Memory::Mmap as u32,
            ..unsafe { mem::zeroed() }
        };
        unsafe {
            v4l2::ioctl(
                self.handle.fd(),
                vidioc::VIDIOC_QBUF,
                &mut buffer as *mut _ as *mut c_void,
            )
        }
    }

    /// The next filled buffer, waiting at most `timeout`. A timeout leaves every
    /// queued buffer where it is, so the next call can simply dequeue again.
    fn dequeue(&mut self, timeout: Duration) -> io::Result<(usize, usize)> {
        if self.handle.poll(POLLIN, timeout.as_millis() as i32)? == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "VIDIOC_DQBUF"));
        }
        let mut buffer = v4l2_buffer {
            type_: Type::VideoCapture as u32,
            memory: Memory::Mmap as u32,
            ..unsafe { mem::zeroed() }
        };
        unsafe {
            v4l2::ioctl(
                self.handle.fd(),
                vidioc::VIDIOC_DQBUF,
                &mut buffer as *mut _ as *mut c_void,
            )?;
        }
        Ok((buffer.index as usize, buffer.bytesused as usize))
    }

    fn buffer(&self, index: usize) -> &[u8] {
        let (pointer, length) = self.buffers[index];
        unsafe { slice::from_raw_parts(pointer, length) }
    }

    fn stop(&mut self) {
        if self.streaming {
            self.streaming = false;
            let mut kind = Type::VideoCapture as u32;
            unsafe {
                let _ = v4l2::ioctl(
                    self.handle.fd(),
                    vidioc::VIDIOC_STREAMOFF,
                    &mut kind as *mut _ as *mut c_void,
                );
            }
        }
        for (pointer, length) in self.buffers.drain(..) {
            unsafe {
                let _ = v4l2::munmap(pointer as *mut c_void, length);
            }
        }
        let mut request = v4l2_requestbuffers {
            count: 0,
            type_: Type::VideoCapture as u32,
            memory: Memory::Mmap as u32,
            ..unsafe { mem::zeroed() }
        };
        unsafe {
            let _ = v4l2::ioctl(
                self.handle.fd(),
                vidioc::VIDIOC_REQBUFS,
                &mut request as *mut _ as *mut c_void,
            );
        }
    }
}

impl Drop for MmapStream {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Resolutions worth listing for a size range. A continuous range can name millions
/// of width × height pairs, and each pair costs two ioctls. The app only offers a few
/// heights, so sample those with a 16:9 width and add the range's own ends.
fn sizes(size: FrameSizeEnum) -> Vec<(u32, u32)> {
    match size {
        FrameSizeEnum::Discrete(size) => vec![(size.width, size.height)],
        FrameSizeEnum::Stepwise(range) => {
            let mut sizes = Vec::new();
            for height in [480, 720, 1080, 2160] {
                let height = align(
                    height,
                    range.min_height,
                    range.max_height,
                    range.step_height,
                );
                let width = align(
                    height * 16 / 9,
                    range.min_width,
                    range.max_width,
                    range.step_width,
                );
                sizes.push((width, height));
            }
            sizes.push((range.min_width, range.min_height));
            sizes.push((range.max_width, range.max_height));
            sizes.sort_unstable();
            sizes.dedup();
            sizes
        }
    }
}

/// Clamp `value` to a range and round it down to a step the device accepts.
fn align(value: u32, min: u32, max: u32, step: u32) -> u32 {
    let step = step.max(1);
    let value = value.clamp(min, max);
    min + (value - min) / step * step
}

/// Copy a frame into its tightly packed bytes: V4L2 pads each row to `stride`.
fn tighten(data: &[u8], used: usize, format: CameraFormat, stride: u32) -> Vec<u8> {
    let used = used.min(data.len());
    let resolution = format.resolution();
    let width = resolution.width_x as usize;
    let height = resolution.height_y as usize;
    let row_bytes = match format.format() {
        FrameFormat::MJPEG => return data[..used].to_vec(),
        FrameFormat::YUYV => width * 2,
        FrameFormat::RAWRGB | FrameFormat::RAWBGR => width * 3,
        FrameFormat::NV12 | FrameFormat::GRAY => width,
    };
    if stride as usize <= row_bytes {
        return data[..used].to_vec();
    }
    // NV12 keeps its chroma rows after the luma rows, so it has height + height/2.
    let rows = if format.format() == FrameFormat::NV12 {
        height + height / 2
    } else {
        height
    };
    let mut packed = Vec::with_capacity(row_bytes * rows);
    for line in 0..rows {
        let start = line * stride as usize;
        let end = (start + row_bytes).min(used);
        if start >= end {
            break;
        }
        packed.extend_from_slice(&data[start..end]);
    }
    packed
}

fn camera_format(format: &Format, fps: u32) -> Result<CameraFormat> {
    let frame = fourcc_to_format(format.fourcc)
        .ok_or_else(|| anyhow!("camera format {} is not supported", format.fourcc))?;
    Ok(CameraFormat::new(
        Resolution::new(format.width, format.height),
        frame,
        fps.max(1),
    ))
}

fn fps_from_interval(interval: Fraction) -> Option<u32> {
    (interval.numerator > 0)
        .then(|| ((interval.denominator + interval.numerator / 2) / interval.numerator).max(1))
}

fn fourcc_to_format(fourcc: FourCC) -> Option<FrameFormat> {
    match &fourcc.repr {
        b"YUYV" => Some(FrameFormat::YUYV),
        b"MJPG" => Some(FrameFormat::MJPEG),
        b"GRAY" => Some(FrameFormat::GRAY),
        b"RGB3" => Some(FrameFormat::RAWRGB),
        b"BGR3" => Some(FrameFormat::RAWBGR),
        b"NV12" => Some(FrameFormat::NV12),
        _ => None,
    }
}

fn format_to_fourcc(format: FrameFormat) -> Option<FourCC> {
    Some(match format {
        FrameFormat::MJPEG => FourCC::new(b"MJPG"),
        FrameFormat::YUYV => FourCC::new(b"YUYV"),
        FrameFormat::GRAY => FourCC::new(b"GRAY"),
        FrameFormat::RAWRGB => FourCC::new(b"RGB3"),
        FrameFormat::RAWBGR => FourCC::new(b"BGR3"),
        FrameFormat::NV12 => FourCC::new(b"NV12"),
    })
}

#[cfg(test)]
mod tests {
    use v4l::framesize::Stepwise;

    use super::*;

    #[test]
    fn a_continuous_size_range_is_sampled_not_listed_whole() {
        let range = Stepwise {
            min_width: 160,
            max_width: 1920,
            step_width: 1,
            min_height: 120,
            max_height: 1080,
            step_height: 1,
        };
        let sizes = sizes(FrameSizeEnum::Stepwise(range));
        assert!(sizes.len() <= 6);
        assert!(sizes.contains(&(1280, 720)));
        assert!(sizes.contains(&(1920, 1080)));
        assert!(sizes.contains(&(160, 120)));
    }

    #[test]
    fn nv12_chroma_rows_lose_their_padding() {
        let format = CameraFormat::new(Resolution::new(4, 2), FrameFormat::NV12, 30);
        let data: Vec<u8> = (0..18).collect();
        let packed = tighten(&data, data.len(), format, 6);
        assert_eq!(packed, [0, 1, 2, 3, 6, 7, 8, 9, 12, 13, 14, 15]);
    }

    #[test]
    fn a_driver_fraction_reports_whole_fps() {
        assert_eq!(fps_from_interval(Fraction::new(1, 30)), Some(30));
        assert_eq!(fps_from_interval(Fraction::new(1001, 30000)), Some(30));
        assert_eq!(fps_from_interval(Fraction::new(0, 1)), None);
    }
}
