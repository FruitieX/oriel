//! Hardware decoding through V4L2's stateful decoder interface, as on ARM
//! machines (the Steam Frame's Qualcomm decoder). FFmpeg's wrapper for it
//! only hands out frames in CPU memory, so this talks to the kernel itself:
//! each access unit goes into a bitstream ("OUTPUT") buffer, and the decoded
//! picture comes back in a "CAPTURE" buffer that was exported as a DMA-BUF
//! once, when it was allocated.
//!
//! The kernel's documentation calls the sequence followed here "Memory-to-
//! Memory Stateful Video Decoder Interface".

use std::{
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    ptr,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use oriel_proto::Codec;

use crate::{
    decoder::{DmabufFrame, DmabufPlane},
    formats::ColorMatrix,
};

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*s)
}

const NV12: u32 = fourcc(b"NV12");

const CAPTURE: u32 = 9; // V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE
const OUTPUT: u32 = 10; // V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE
const MEMORY_MMAP: u32 = 1;
const CAP_M2M_MPLANE: u32 = 0x4000;
const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
const BUF_FLAG_ERROR: u32 = 0x40;
const BUF_FLAG_LAST: u32 = 0x10_0000;
const EVENT_SOURCE_CHANGE: u32 = 5;
const SEL_TGT_COMPOSE: u32 = 0x100;
const CID_MIN_BUFFERS_FOR_CAPTURE: u32 = 0x0098_0927;

/// Bitstream buffers. Decoding is in lockstep, so few are in use.
const OUTPUT_BUFFERS: u32 = 4;
/// Pictures that may be held (shown, or about to be) while decoding goes on.
const HELD_PICTURES: u32 = 10;
/// How long one picture may take. The first also has buffers allocated.
const PICTURE_TIMEOUT: Duration = Duration::from_millis(150);
const FIRST_TIMEOUT: Duration = Duration::from_millis(1500);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PlaneFormat {
    sizeimage: u32,
    bytesperline: u32,
    reserved: [u16; 6],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    colorspace: u32,
    plane_fmt: [PlaneFormat; 8],
    num_planes: u8,
    flags: u8,
    ycbcr_enc: u8,
    quantization: u8,
    xfer_func: u8,
    reserved: [u8; 7],
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct Format {
    kind: u32,
    _align: u32,
    pix: PixFormat,
    _rest: [u8; 8],
}

impl Format {
    fn new(kind: u32) -> Self {
        Self {
            kind,
            _align: 0,
            pix: PixFormat::default(),
            _rest: [0; 8],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RequestBuffers {
    count: u32,
    kind: u32,
    memory: u32,
    capabilities: u32,
    flags: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Plane {
    bytesused: u32,
    length: u32,
    /// A union; the memory offset for mmap.
    m: u64,
    data_offset: u32,
    reserved: [u32; 11],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Buffer {
    index: u32,
    kind: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    _pad: u32,
    tv_sec: i64,
    tv_usec: i64,
    timecode: [u32; 4],
    sequence: u32,
    memory: u32,
    planes: *mut Plane,
    length: u32,
    reserved2: u32,
    request_fd: u32,
    _pad2: u32,
}

impl Buffer {
    fn new(kind: u32, index: u32, plane: &mut Plane) -> Self {
        Self {
            index,
            kind,
            bytesused: 0,
            flags: 0,
            field: 1, // V4L2_FIELD_NONE
            _pad: 0,
            tv_sec: 0,
            tv_usec: 0,
            timecode: [0; 4],
            sequence: 0,
            memory: MEMORY_MMAP,
            planes: plane,
            length: 1,
            reserved2: 0,
            request_fd: 0,
            _pad2: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ExportBuffer {
    kind: u32,
    index: u32,
    plane: u32,
    flags: u32,
    fd: i32,
    reserved: [u32; 11],
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct Event {
    kind: u32,
    _align: u32,
    data: [u8; 64],
    pending: u32,
    sequence: u32,
    timestamp: [i64; 2],
    id: u32,
    reserved: [u32; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EventSubscription {
    kind: u32,
    id: u32,
    flags: u32,
    reserved: [u32; 5],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Selection {
    kind: u32,
    target: u32,
    flags: u32,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    reserved: [u32; 9],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FormatDescription {
    index: u32,
    kind: u32,
    flags: u32,
    description: [u8; 32],
    pixelformat: u32,
    mbus_code: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Control {
    id: u32,
    value: i32,
}

const _: () = {
    assert!(size_of::<PixFormat>() == 192);
    assert!(size_of::<Format>() == 208);
    assert!(size_of::<RequestBuffers>() == 20);
    assert!(size_of::<Plane>() == 64);
    assert!(size_of::<Buffer>() == 88);
    assert!(size_of::<ExportBuffer>() == 64);
    assert!(size_of::<Event>() == 136);
    assert!(size_of::<EventSubscription>() == 32);
    assert!(size_of::<Selection>() == 64);
    assert!(size_of::<Capability>() == 104);
    assert!(size_of::<FormatDescription>() == 64);
};

const READ: u32 = 2;
const WRITE: u32 = 1;

struct Device(File);

impl Device {
    fn open(path: &Path) -> Result<Self> {
        Ok(Self(
            File::options()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(path)
                .with_context(|| format!("open {}", path.display()))?,
        ))
    }

    /// # Safety
    /// `T` must be what the request number `nr` takes.
    unsafe fn ioctl<T>(&self, dir: u32, nr: u32, arg: &mut T) -> io::Result<()> {
        let request = dir << 30 | (size_of::<T>() as u32) << 16 | (b'V' as u32) << 8 | nr;
        loop {
            // SAFETY: the caller's, and `arg` is valid for reads and writes.
            let ret =
                unsafe { libc::ioctl(self.0.as_raw_fd(), request as _, arg as *mut T as *mut _) };
            if ret >= 0 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    fn capability(&self) -> io::Result<Capability> {
        let mut cap = Capability::default();
        unsafe { self.ioctl(READ, 0, &mut cap)? };
        Ok(cap)
    }

    /// The formats a queue takes.
    fn formats(&self, kind: u32) -> Vec<u32> {
        let mut out = Vec::new();
        for index in 0..64 {
            let mut d = FormatDescription {
                index,
                kind,
                flags: 0,
                description: [0; 32],
                pixelformat: 0,
                mbus_code: 0,
                reserved: [0; 3],
            };
            if unsafe { self.ioctl(READ | WRITE, 2, &mut d) }.is_err() {
                break;
            }
            out.push(d.pixelformat);
        }
        out
    }

    fn format(&self, kind: u32) -> Result<Format> {
        let mut f = Format::new(kind);
        unsafe { self.ioctl(READ | WRITE, 4, &mut f) }.context("read the format")?;
        Ok(f)
    }

    fn set_format(&self, f: &mut Format) -> Result<()> {
        unsafe { self.ioctl(READ | WRITE, 5, f) }.context("set the format")
    }

    fn request_buffers(&self, kind: u32, count: u32) -> Result<u32> {
        let mut r = RequestBuffers {
            count,
            kind,
            memory: MEMORY_MMAP,
            ..Default::default()
        };
        unsafe { self.ioctl(READ | WRITE, 8, &mut r) }
            .with_context(|| format!("allocate {count} buffers"))?;
        Ok(r.count)
    }

    fn queue(&self, buffer: &mut Buffer) -> io::Result<()> {
        unsafe { self.ioctl(READ | WRITE, 15, buffer) }
    }

    fn queue_capture(&self, index: u32) -> io::Result<()> {
        let mut plane = Plane::default();
        self.queue(&mut Buffer::new(CAPTURE, index, &mut plane))
    }

    /// A finished buffer, if there is one.
    fn dequeue(&self, kind: u32) -> io::Result<Option<Buffer>> {
        let mut plane = Plane::default();
        let mut b = Buffer::new(kind, 0, &mut plane);
        let result = unsafe { self.ioctl(READ | WRITE, 17, &mut b) };
        b.bytesused = plane.bytesused;
        b.planes = ptr::null_mut();
        match result {
            Ok(()) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn stream(&self, kind: u32, on: bool) -> Result<()> {
        let mut kind = kind as i32;
        unsafe { self.ioctl(WRITE, if on { 18 } else { 19 }, &mut kind) }
            .with_context(|| format!("switch streaming {}", if on { "on" } else { "off" }))
    }

    /// Whether an event says that the stream's format changed.
    fn source_changed(&self) -> bool {
        let mut changed = false;
        loop {
            let mut e = Event {
                kind: 0,
                _align: 0,
                data: [0; 64],
                pending: 0,
                sequence: 0,
                timestamp: [0; 2],
                id: 0,
                reserved: [0; 8],
            };
            if unsafe { self.ioctl(READ, 89, &mut e) }.is_err() {
                return changed;
            }
            changed |= e.kind == EVENT_SOURCE_CHANGE;
        }
    }

    /// Wait for a finished buffer or an event.
    fn wait(&self, timeout: Duration) {
        let mut p = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN | libc::POLLOUT | libc::POLLPRI,
            revents: 0,
        };
        unsafe { libc::poll(&mut p, 1, timeout.as_millis().max(1) as i32) };
        // An error means neither queue has work, not that there will not
        // be any; and bitstream buffers that are done end the wait too.
        if p.revents & (libc::POLLIN | libc::POLLPRI) == 0 {
            std::thread::sleep(Duration::from_micros(200));
        }
    }
}

/// A bitstream buffer, mapped.
struct Bitstream {
    data: *mut u8,
    len: usize,
    queued: bool,
}

impl Drop for Bitstream {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.data.cast(), self.len) };
    }
}

/// The pictures of one allocation.
struct Pictures {
    device: Arc<Device>,
    /// The exported buffers with their memory's inodes.
    buffers: Vec<(OwnedFd, u64)>,
    /// Which are lent out; `None` once the allocation is replaced (the
    /// memory lives on as long as someone has it open).
    lent: parking_lot::Mutex<Option<Vec<bool>>>,
    layout: Layout,
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Layout {
    width: u32,
    height: u32,
    pitch: u32,
    chroma_offset: u32,
    matrix: ColorMatrix,
    full_range: bool,
    /// What the driver allocated for, to notice a change.
    coded: (u32, u32, u32),
}

/// A picture lent to the renderer; the decoder gets it back when dropped.
struct Lent {
    pictures: Arc<Pictures>,
    index: u32,
}

impl Drop for Lent {
    fn drop(&mut self) {
        let mut lent = self.pictures.lent.lock();
        if let Some(lent) = lent.as_mut() {
            lent[self.index as usize] = false;
            if let Err(e) = self.pictures.device.queue_capture(self.index) {
                tracing::debug!("cannot return a picture to the decoder: {e}");
            }
        }
    }
}

pub struct V4l2Decoder {
    device: Arc<Device>,
    bitstream: Vec<Bitstream>,
    pictures: Option<Arc<Pictures>>,
    /// The stream's format changed: new pictures once the old are through.
    changed: bool,
    /// Numbers the access units, to tell whose picture came out.
    sequence: i64,
    description: String,
}

// The mappings are only used through `&mut self`.
unsafe impl Send for V4l2Decoder {}

/// The decoder device. `ORIEL_V4L2_DEVICE` picks another.
fn device_path() -> Option<PathBuf> {
    let path = match std::env::var_os("ORIEL_V4L2_DEVICE") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from("/dev/video-dec0"),
    };
    path.exists().then_some(path)
}

impl V4l2Decoder {
    /// `None` without such a decoder, or one for this codec.
    pub fn open(codec: Codec, width: u32, height: u32) -> Option<Result<Self>> {
        let format = match codec {
            Codec::H264 => fourcc(b"H264"),
            Codec::Hevc => fourcc(b"HEVC"),
            Codec::Av1 => fourcc(b"AV01"),
            Codec::PyroWave => return None,
        };
        let path = device_path()?;
        let device = match Device::open(&path) {
            Ok(d) => d,
            Err(e) => return Some(Err(e)),
        };
        if !device.formats(OUTPUT).contains(&format) {
            tracing::info!("{} does not decode {}", path.display(), codec.name());
            return None;
        }
        Some(Self::start(device, format, width, height).map(|mut d| {
            d.description = format!("{} (V4L2)", codec.name());
            d
        }))
    }

    fn start(device: Device, format: u32, width: u32, height: u32) -> Result<Self> {
        let cap = device.capability().context("not a V4L2 device")?;
        let caps = if cap.capabilities & CAP_DEVICE_CAPS != 0 {
            cap.device_caps
        } else {
            cap.capabilities
        };
        if caps & CAP_M2M_MPLANE == 0 {
            bail!("not a video decoder");
        }
        let mut f = Format::new(OUTPUT);
        f.pix.width = width;
        f.pix.height = height;
        f.pix.pixelformat = format;
        f.pix.field = 1;
        f.pix.num_planes = 1;
        // A whole access unit has to fit; keyframes of noise at high
        // bitrates come near the size of the picture.
        f.pix.plane_fmt[0].sizeimage = (width * height).max(2 << 20);
        device.set_format(&mut f)?;
        if f.pix.pixelformat != format {
            bail!("the decoder does not take this codec");
        }
        let mut sub = EventSubscription {
            kind: EVENT_SOURCE_CHANGE,
            ..Default::default()
        };
        unsafe { device.ioctl(WRITE, 90, &mut sub) }.context("subscribe to format changes")?;

        let mut decoder = Self {
            device: Arc::new(device),
            bitstream: Vec::new(),
            pictures: None,
            changed: false,
            sequence: 0,
            description: String::new(),
        };
        let device = &decoder.device;
        let count = device.request_buffers(OUTPUT, OUTPUT_BUFFERS)?;
        for index in 0..count {
            let mut plane = Plane::default();
            let mut b = Buffer::new(OUTPUT, index, &mut plane);
            unsafe { device.ioctl(READ | WRITE, 9, &mut b) }.context("query a buffer")?;
            let data = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    plane.length as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    device.0.as_raw_fd(),
                    // The union's mem_offset.
                    (plane.m & 0xffff_ffff) as libc::off_t,
                )
            };
            if data == libc::MAP_FAILED {
                return Err(io::Error::last_os_error()).context("map a bitstream buffer");
            }
            decoder.bitstream.push(Bitstream {
                data: data.cast(),
                len: plane.length as usize,
                queued: false,
            });
        }
        decoder.device.stream(OUTPUT, true)?;
        Ok(decoder)
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    /// Decode one access unit and wait for its picture. `None` when it is
    /// not through in time (the next call returns the newest then).
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<DmabufFrame>> {
        let started = Instant::now();
        let timeout = if self.pictures.is_none() {
            FIRST_TIMEOUT
        } else {
            PICTURE_TIMEOUT
        };
        self.submit(data, started + timeout)?;
        let mut newest = None;
        let mut done = false;
        loop {
            if self.device.source_changed() {
                self.changed = true;
            }
            let mut drained = false;
            while self.pictures.is_some() {
                match self.device.dequeue(CAPTURE) {
                    Ok(Some(b)) => {
                        drained |= b.flags & BUF_FLAG_LAST != 0;
                        let frame = self.take(&b);
                        if b.bytesused == 0 && b.flags & BUF_FLAG_LAST != 0 {
                            // Only marks the end; back with it.
                            continue;
                        }
                        if b.flags & BUF_FLAG_ERROR != 0 {
                            bail!("the decoder reports a broken picture");
                        }
                        done = b.tv_sec == self.sequence;
                        newest = Some(frame);
                        if done && !self.changed {
                            return Ok(newest);
                        }
                    }
                    Ok(None) => break,
                    // After the last picture before a change.
                    Err(e) if e.raw_os_error() == Some(libc::EPIPE) => {
                        drained = true;
                        break;
                    }
                    Err(e) => return Err(e).context("take a decoded picture"),
                }
            }
            if self.changed && (self.pictures.is_none() || drained) {
                self.changed = false;
                self.reallocate()?;
                if done {
                    return Ok(newest);
                }
                continue;
            }
            let left = (started + timeout).saturating_duration_since(Instant::now());
            if left.is_zero() {
                if newest.is_none() {
                    tracing::debug!("no picture after {timeout:?}");
                }
                return Ok(newest);
            }
            self.device.wait(left);
        }
    }

    /// Queue an access unit for decoding.
    fn submit(&mut self, data: &[u8], deadline: Instant) -> Result<()> {
        let index = loop {
            while let Some(b) = self
                .device
                .dequeue(OUTPUT)
                .context("take back a bitstream buffer")?
            {
                self.bitstream[b.index as usize].queued = false;
            }
            if let Some(i) = self.bitstream.iter().position(|b| !b.queued) {
                break i;
            }
            if Instant::now() > deadline {
                bail!("the decoder takes no more data");
            }
            self.device.wait(Duration::from_millis(1));
        };
        let buffer = &mut self.bitstream[index];
        if data.len() > buffer.len {
            bail!("a frame of {} bytes is too large", data.len());
        }
        // SAFETY: mapped for `len` bytes, and not with the driver now.
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), buffer.data, data.len()) };
        self.sequence += 1;
        let mut plane = Plane {
            bytesused: data.len() as u32,
            length: buffer.len as u32,
            ..Default::default()
        };
        let mut b = Buffer::new(OUTPUT, index as u32, &mut plane);
        // Comes out again with the picture.
        b.tv_sec = self.sequence;
        self.device.queue(&mut b).context("queue a frame")?;
        self.bitstream[index].queued = true;
        Ok(())
    }

    /// Make a frame of a dequeued picture.
    fn take(&self, b: &Buffer) -> DmabufFrame {
        let pictures = self.pictures.as_ref().expect("pictures are allocated");
        if let Some(lent) = pictures.lent.lock().as_mut() {
            lent[b.index as usize] = true;
        }
        let l = pictures.layout;
        let (fd, inode) = &pictures.buffers[b.index as usize];
        let plane = |offset| DmabufPlane {
            fd: fd.as_raw_fd(),
            offset,
            pitch: l.pitch as u64,
            modifier: 0, // linear
        };
        DmabufFrame::new(
            Box::new(Lent {
                pictures: pictures.clone(),
                index: b.index,
            }),
            b.index as usize,
            *inode,
            (l.width, l.height),
            [plane(0), plane(l.chroma_offset as u64)],
            l.matrix,
            l.full_range,
        )
    }

    /// Allocate pictures for the stream's format, or go on with those there
    /// are if they still fit.
    fn reallocate(&mut self) -> Result<()> {
        if let Some(pictures) = &self.pictures {
            self.device.stream(CAPTURE, false)?;
            let f = self.device.format(CAPTURE)?;
            if f.pix.pixelformat == NV12 && self.layout(&f) == pictures.layout {
                let lent = pictures.lent.lock();
                for (i, lent) in lent.iter().flatten().enumerate() {
                    if !lent {
                        self.device
                            .queue_capture(i as u32)
                            .context("queue a picture")?;
                    }
                }
                drop(lent);
                return self.device.stream(CAPTURE, true);
            }
            *pictures.lent.lock() = None;
            self.pictures = None;
            self.device.request_buffers(CAPTURE, 0)?;
        }
        // Only without buffers can it be changed; the driver may have chosen
        // another than NV12 for the new stream.
        let mut f = self.device.format(CAPTURE)?;
        if f.pix.pixelformat != NV12 {
            f.pix.pixelformat = NV12;
            f.pix.num_planes = 1;
            f.pix.plane_fmt = Default::default();
            self.device.set_format(&mut f)?;
        }
        if f.pix.pixelformat != NV12 || f.pix.num_planes != 1 {
            bail!(
                "the decoder has no NV12 output (but {:?})",
                f.pix.pixelformat.to_le_bytes().map(|b| b as char)
            );
        }
        let layout = self.layout(&f);
        let mut min = Control {
            id: CID_MIN_BUFFERS_FOR_CAPTURE,
            value: 0,
        };
        if unsafe { self.device.ioctl(READ | WRITE, 27, &mut min) }.is_err() {
            min.value = 4;
        }
        let count = self.device.request_buffers(
            CAPTURE,
            (min.value.clamp(1, 20) as u32 + HELD_PICTURES).min(32),
        )?;
        let mut buffers = Vec::new();
        for index in 0..count {
            let mut e = ExportBuffer {
                kind: CAPTURE,
                index,
                flags: (libc::O_CLOEXEC | libc::O_RDWR) as u32,
                ..Default::default()
            };
            unsafe { self.device.ioctl(READ | WRITE, 16, &mut e) }.context("export a picture")?;
            // SAFETY: a new descriptor, ours.
            let fd = unsafe { OwnedFd::from_raw_fd(e.fd as RawFd) };
            let file = File::from(fd);
            let inode = file.metadata().map_or(0, |m| m.ino());
            buffers.push((OwnedFd::from(file), inode));
        }
        for index in 0..count {
            self.device
                .queue_capture(index)
                .context("queue a picture")?;
        }
        self.device.stream(CAPTURE, true)?;
        tracing::debug!(count, ?layout, "allocated pictures");
        self.pictures = Some(Arc::new(Pictures {
            device: self.device.clone(),
            lent: parking_lot::Mutex::new(Some(vec![false; buffers.len()])),
            buffers,
            layout,
        }));
        Ok(())
    }

    /// The pictures' layout in an NV12 format.
    fn layout(&self, f: &Format) -> Layout {
        let pitch = f.pix.plane_fmt[0].bytesperline;
        let mut crop = Selection {
            kind: 1, // not the multi-planar one, says the documentation
            target: SEL_TGT_COMPOSE,
            ..Default::default()
        };
        let (mut width, mut height) = (f.pix.width, f.pix.height);
        if unsafe { self.device.ioctl(READ | WRITE, 94, &mut crop) }.is_ok()
            && crop.width > 0
            && crop.height > 0
            && (crop.left, crop.top) == (0, 0)
        {
            (width, height) = (crop.width.min(width), crop.height.min(height));
        }
        let matrix = match (f.pix.ycbcr_enc, f.pix.colorspace) {
            (1, _) => ColorMatrix::Bt601,
            (2, _) => ColorMatrix::Bt709,
            (6 | 7, _) => ColorMatrix::Bt2020,
            (_, 1 | 5 | 6) => ColorMatrix::Bt601,
            (_, 10) => ColorMatrix::Bt2020,
            _ if height > 576 => ColorMatrix::Bt709,
            _ => ColorMatrix::Bt601,
        };
        Layout {
            width,
            height,
            pitch,
            chroma_offset: pitch * f.pix.height,
            matrix,
            full_range: f.pix.quantization == 1,
            coded: (f.pix.width, f.pix.height, f.pix.plane_fmt[0].sizeimage),
        }
    }
}

impl Drop for V4l2Decoder {
    fn drop(&mut self) {
        if let Some(pictures) = &self.pictures {
            *pictures.lent.lock() = None;
        }
        let _ = self.device.stream(CAPTURE, false);
        let _ = self.device.stream(OUTPUT, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Through the kernel's virtual codec (see `nix/v4l2-test.nix`, which
    /// runs this in a virtual machine); skipped without it. The stream has a
    /// change of size in the middle, and its luma is known.
    #[test]
    fn virtual_codec() {
        let (Ok(device), Ok(stream)) = (
            std::env::var("ORIEL_TEST_VICODEC"),
            std::env::var("ORIEL_TEST_FWHT"),
        ) else {
            eprintln!("skipping: no virtual codec");
            return;
        };
        let device = Device::open(Path::new(&device)).unwrap();
        let mut decoder = V4l2Decoder::start(device, fourcc(b"FWHT"), 640, 480).unwrap();
        // Frames as `v4l2-ctl --stream-to-hdr` writes them, behind the size,
        // luma and width expected, in text: "<width> <luma> <file>".
        let mut held = std::collections::VecDeque::new();
        let mut count = 0;
        for line in std::fs::read_to_string(stream).unwrap().lines() {
            let mut words = line.split(' ');
            let width: u32 = words.next().unwrap().parse().unwrap();
            let luma: f32 = words.next().unwrap().parse().unwrap();
            let file = std::fs::read(words.next().unwrap()).unwrap();
            let mut rest = &file[..];
            while !rest.is_empty() {
                assert_eq!(&rest[..4], b"rdhV", "frame header");
                let len = u32::from_be_bytes(rest[4..8].try_into().unwrap()) as usize;
                let frame = decoder.decode(&rest[8..8 + len]).unwrap();
                rest = &rest[8 + len..];
                let frame = frame.expect("a picture for every frame");
                assert_eq!(frame.width, width);
                let mean = mean_luma(&frame);
                assert!((mean - luma).abs() < 3.0, "luma {mean}, not {luma}");
                // As the renderer does.
                held.push_back(frame);
                if held.len() > 4 {
                    held.pop_front();
                }
                count += 1;
            }
        }
        assert!(count > 100);
        drop(decoder);
        // Still readable without the decoder.
        mean_luma(&held[0]);
    }

    fn mean_luma(frame: &DmabufFrame) -> f32 {
        let plane = &frame.planes[0];
        let len = (plane.pitch * frame.height as u64) as usize;
        unsafe {
            let map = libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                plane.fd,
                0,
            );
            assert_ne!(map, libc::MAP_FAILED);
            let data = std::slice::from_raw_parts(map as *const u8, len);
            let sum: u64 = data.iter().map(|&b| b as u64).sum();
            libc::munmap(map, len);
            sum as f32 / len as f32
        }
    }
}
