//! Linux capture: frames from a PipeWire screen cast stream (BGRx), with the
//! cursor as stream metadata. Where the GPU can encode from them, frames are
//! DMA-BUFs that never leave it; elsewhere they come in shared memory.

use std::{
    cell::RefCell,
    collections::HashMap,
    os::fd::BorrowedFd,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use oriel_media::{CapturedDmabuf, DmabufReader, HwDevice};
use oriel_proto::CursorShape;
use parking_lot::{Condvar, Mutex};
use pipewire as pw;
use pw::spa;

use super::{Capturer, Geometry};
use crate::{
    cursor::{self, CursorPos},
    gnome::GnomeSession,
};

/// Set when frames on the GPU turned out not to encode after all: captures
/// opened from then on use shared memory.
static GPU_FRAMES_FAILED: AtomicBool = AtomicBool::new(false);

/// For the PipeWire thread.
enum Msg {
    /// The frame in this buffer is no longer needed ([`CapturedDmabuf::id`]).
    Release(u64),
    Quit,
}

/// A captured frame in GPU memory. The compositor does not draw into its
/// buffer again until this is dropped.
struct GpuFrame {
    buf: Arc<CapturedDmabuf>,
    thread: pw::channel::Sender<Msg>,
}

impl Drop for GpuFrame {
    fn drop(&mut self) {
        let _ = self.thread.send(Msg::Release(self.buf.id));
    }
}

#[derive(Default)]
struct Latest {
    seq: u64,
    /// The frame, when it is in GPU memory; else it is in `data`.
    gpu: Option<GpuFrame>,
    data: Vec<u8>,
    stride: usize,
    size: (u32, u32),
    cursor: CursorPos,
    shape: Option<CursorShape>,
    shape_id: u32,
    error: Option<String>,
}

type Shared = Arc<(Mutex<Latest>, Condvar)>;

pub struct PipeWireCapturer {
    session: Arc<GnomeSession>,
    shared: Shared,
    seen: u64,
    /// The frame to encode, on the GPU or in memory.
    gpu: Option<GpuFrame>,
    frame: Vec<u8>,
    stride: usize,
    size: (u32, u32),
    /// Frames come in GPU memory.
    on_gpu: bool,
    /// Copies them out for encoders that cannot take them there.
    reader: Option<DmabufReader>,
    thread_tx: pw::channel::Sender<Msg>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PipeWireCapturer {
    pub fn open(target: super::Target) -> Result<Self> {
        let session = GnomeSession::shared(target)?;
        let mode = match target {
            super::Target::Virtual(mode, _) => Some(mode),
            super::Target::Display(_) => None,
        };
        let shared: Shared = Default::default();
        let modifiers = if GPU_FRAMES_FAILED.load(Ordering::Relaxed) {
            &[]
        } else {
            oriel_media::dmabuf_modifiers()
        };
        let (thread_tx, thread_rx) = pw::channel::channel::<Msg>();
        let node_id = session.node_id;
        let thread_shared = shared.clone();
        let frames_tx = thread_tx.clone();
        let thread = std::thread::Builder::new()
            .name("oriel-pipewire".into())
            .spawn(move || {
                let result = run_stream(
                    node_id,
                    mode,
                    modifiers,
                    thread_shared.clone(),
                    frames_tx,
                    thread_rx,
                );
                if let Err(e) = result {
                    tracing::error!("PipeWire capture failed: {e:#}");
                    let (latest, cv) = &*thread_shared;
                    latest.lock().error = Some(format!("{e:#}"));
                    cv.notify_all();
                }
            })?;
        let mut capturer = Self {
            session,
            shared,
            seen: 0,
            gpu: None,
            frame: Vec::new(),
            stride: 0,
            size: (0, 0),
            on_gpu: false,
            reader: None,
            thread_tx,
            thread: Some(thread),
        };
        // Learn the size from the first frame, but leave the frame for the
        // pipeline (a static desktop may not send another).
        {
            let (latest, cv) = &*capturer.shared;
            let mut l = latest.lock();
            let deadline = Instant::now() + Duration::from_secs(5);
            while l.seq == 0 && l.error.is_none() {
                if cv.wait_until(&mut l, deadline).timed_out() {
                    bail!("no frames from the PipeWire stream");
                }
            }
            if let Some(e) = &l.error {
                bail!("{e}");
            }
            capturer.size = l.size;
            capturer.on_gpu = l.gpu.is_some();
        }
        Ok(capturer)
    }
}

impl Drop for PipeWireCapturer {
    fn drop(&mut self) {
        let _ = self.thread_tx.send(Msg::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Capturer for PipeWireCapturer {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn geometry(&self) -> Geometry {
        Geometry {
            width: self.size.0,
            height: self.size.1,
            ..self.session.geometry
        }
    }

    fn hw_device(&self) -> HwDevice {
        if self.on_gpu {
            HwDevice::Dmabuf
        } else {
            HwDevice::None
        }
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<bool> {
        let (latest, cv) = &*self.shared;
        let mut l = latest.lock();
        if l.seq == self.seen && l.error.is_none() {
            cv.wait_for(&mut l, timeout);
        }
        if let Some(e) = &l.error {
            bail!("{e}");
        }
        if l.seq == self.seen {
            return Ok(false);
        }
        self.seen = l.seq;
        // Size changes need a new encoder: report as a capture restart.
        if self.size != (0, 0) && self.size != l.size {
            bail!("screen size changed");
        }
        // So does a change of memory.
        if self.on_gpu != l.gpu.is_some() {
            bail!("the compositor changed how it passes frames");
        }
        self.size = l.size;
        self.stride = l.stride;
        if self.on_gpu {
            self.gpu = l.gpu.take();
        } else {
            std::mem::swap(&mut self.frame, &mut l.data);
        }
        Ok(true)
    }

    fn dmabuf(&mut self) -> Result<&CapturedDmabuf> {
        let frame = self.gpu.as_ref().context("no frame yet")?;
        frame.buf.wait_rendered(RENDER_TIMEOUT)?;
        Ok(&frame.buf)
    }

    fn gpu_frames_failed(&mut self) -> bool {
        self.on_gpu && !GPU_FRAMES_FAILED.swap(true, Ordering::Relaxed)
    }

    fn cpu_frame(&mut self) -> Result<(&[u8], usize)> {
        if let Some(frame) = &self.gpu {
            frame.buf.wait_rendered(RENDER_TIMEOUT)?;
            if self.reader.is_none() {
                self.reader = Some(DmabufReader::new(self.size.0, self.size.1)?);
            }
            let reader = self.reader.as_mut().context("no reader")?;
            return reader.read(&frame.buf);
        }
        if self.frame.is_empty() {
            bail!("no frame yet");
        }
        Ok((&self.frame, self.stride))
    }

    fn keep_alive(&self) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        Some(self.session.clone())
    }

    fn cursor(&mut self) -> CursorPos {
        self.shared.0.lock().cursor
    }

    fn cursor_shape(&mut self) -> Option<CursorShape> {
        self.shared.0.lock().shape.take()
    }
}

/// How long the compositor may take to finish a frame it has handed over.
const RENDER_TIMEOUT: Duration = Duration::from_millis(200);

/// Metadata size for a cursor bitmap of up to `n`×`n` pixels.
const fn cursor_meta_size(n: usize) -> usize {
    size_of::<spa::sys::spa_meta_cursor>() + size_of::<spa::sys::spa_meta_bitmap>() + n * n * 4
}

/// Room for cursors up to 384×384 (Mutter's largest, at high scales).
const CURSOR_META_SIZE: usize = cursor_meta_size(384);

/// The stream's DMA-BUFs (PipeWire thread only).
#[derive(Default)]
struct GpuBuffers {
    known: HashMap<*mut pw::sys::pw_buffer, Arc<CapturedDmabuf>>,
}

impl GpuBuffers {
    /// The buffer behind `raw`, whose frame starts at `offset`.
    unsafe fn get(
        &mut self,
        raw: *mut pw::sys::pw_buffer,
        data: &spa::sys::spa_data,
        info: &spa::param::video::VideoInfoRaw,
    ) -> Result<Arc<CapturedDmabuf>> {
        let (chunk, size) = (unsafe { &*data.chunk }, info.size());
        let offset = data.mapoffset + chunk.offset;
        let stride = chunk.stride.max(0) as u32;
        if let Some(buf) = self.known.get(&raw)
            && (buf.offset, buf.stride) == (offset, stride)
            && (buf.width, buf.height) == (size.width, size.height)
        {
            return Ok(buf.clone());
        }
        let buf = Arc::new(CapturedDmabuf::new(
            unsafe { BorrowedFd::borrow_raw(data.fd as i32) },
            (size.width, size.height),
            offset,
            stride,
            info.modifier(),
        )?);
        self.known.insert(raw, buf.clone());
        Ok(buf)
    }
}

/// Capture node `node_id`. For a virtual monitor, `mode` fixes its size and
/// refresh rate (Mutter sizes the monitor from the negotiated format).
/// Frames in GPU memory with one of `modifiers` are preferred.
fn run_stream(
    node_id: u32,
    mode: Option<oriel_proto::VirtualMode>,
    modifiers: &[u64],
    shared: Shared,
    frames_tx: pw::channel::Sender<Msg>,
    messages: pw::channel::Receiver<Msg>,
) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None).context("connect to PipeWire")?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "oriel-capture",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let buffers = Rc::new(RefCell::new(GpuBuffers::default()));
    let ml = mainloop.clone();
    let released = buffers.clone();
    let raw_stream = stream.as_raw_ptr();
    // Detached before `stream` goes.
    let _messages = messages.attach(mainloop.loop_(), move |msg| match msg {
        Msg::Quit => ml.quit(),
        // Buffers may have been replaced since.
        Msg::Release(id) => {
            let buffers = released.borrow();
            if let Some((&raw, _)) = buffers.known.iter().find(|(_, b)| b.id == id) {
                unsafe { pw::sys::pw_stream_queue_buffer(raw_stream, raw) };
            }
        }
    });

    let format_info = Arc::new(Mutex::new(spa::param::video::VideoInfoRaw::default()));
    let fmt = format_info.clone();
    let process_shared = shared.clone();
    let removed = buffers.clone();
    let _listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(|_, _, old, new| {
            tracing::info!(?old, ?new, "PipeWire stream state");
        })
        .param_changed(move |stream, _, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let mut info = fmt.lock();
            if info.parse(param).is_err() {
                return;
            }
            tracing::info!(
                format = ?info.format(),
                width = info.size().width,
                height = info.size().height,
                modifier = on_gpu(&info).then(|| format!("{:#x}", info.modifier())),
                "PipeWire stream format"
            );
            // Ask for the cursor as metadata.
            let meta = pod_bytes(spa::pod::Value::Object(spa::pod::Object {
                type_: spa::sys::SPA_TYPE_OBJECT_ParamMeta,
                id: spa::sys::SPA_PARAM_Meta,
                properties: vec![
                    spa::pod::Property::new(
                        spa::sys::SPA_PARAM_META_type,
                        spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_Cursor)),
                    ),
                    // A range, as gnome-remote-desktop asks: a fixed size
                    // that differs from what Mutter offers is refused, and
                    // then no cursor arrives at all.
                    spa::pod::Property::new(
                        spa::sys::SPA_PARAM_META_size,
                        spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                            spa::utils::ChoiceFlags::empty(),
                            spa::utils::ChoiceEnum::Range {
                                default: CURSOR_META_SIZE as i32,
                                min: cursor_meta_size(1) as i32,
                                max: CURSOR_META_SIZE as i32,
                            },
                        ))),
                    ),
                ],
            }));
            let buffers = pod_bytes(spa::pod::Value::Object(spa::pod::Object {
                type_: spa::sys::SPA_TYPE_OBJECT_ParamBuffers,
                id: spa::sys::SPA_PARAM_Buffers,
                properties: buffer_properties(on_gpu(&info)),
            }));
            let mut params = [
                spa::pod::Pod::from_bytes(&meta).unwrap(),
                spa::pod::Pod::from_bytes(&buffers).unwrap(),
            ];
            if let Err(e) = stream.update_params(&mut params) {
                tracing::warn!("cannot request cursor metadata: {e}");
            }
        })
        .remove_buffer(move |_, _, raw| {
            removed.borrow_mut().known.remove(&raw);
        })
        .process(move |stream, _| unsafe {
            let raw = stream.dequeue_raw_buffer();
            if raw.is_null() {
                return;
            }
            let info = *format_info.lock();
            let mut buffers = buffers.borrow_mut();
            // A kept frame is queued again once it is released.
            if !read_buffer(&process_shared, raw, &info, &mut buffers, &frames_tx) {
                stream.queue_raw_buffer(raw);
            }
        })
        .register()?;

    let format = |modifiers| match mode {
        Some(mode) => virtual_format(mode, modifiers),
        None => monitor_format(modifiers),
    };
    // In order of preference.
    let mut formats = Vec::new();
    if !modifiers.is_empty() {
        formats.push(format(modifiers));
    }
    formats.push(format(&[]));
    let mut params: Vec<_> = formats
        .iter()
        .map(|f| spa::pod::Pod::from_bytes(f).unwrap())
        .collect();
    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    mainloop.run();
    Ok(())
}

/// Whether a negotiated format means frames in GPU memory.
fn on_gpu(info: &spa::param::video::VideoInfoRaw) -> bool {
    info.flags().bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER != 0
}

/// What kind of buffers to ask for, and how many.
fn buffer_properties(on_gpu: bool) -> Vec<spa::pod::Property> {
    let types = if on_gpu {
        1 << spa::sys::SPA_DATA_DmaBuf
    } else {
        (1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr)
    };
    let mut properties = vec![spa::pod::Property::new(
        spa::sys::SPA_PARAM_BUFFERS_dataType,
        spa::pod::Value::Int(types),
    )];
    if on_gpu {
        // Up to three are held here: the frame being encoded, the next one,
        // and one on its way back.
        properties.push(spa::pod::Property::new(
            spa::sys::SPA_PARAM_BUFFERS_buffers,
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Range {
                    default: 8,
                    min: 5,
                    max: 16,
                },
            ))),
        ));
    }
    properties
}

/// `format`, in GPU memory with one of `modifiers` if there are any.
fn with_modifiers(mut format: spa::pod::Object, modifiers: &[u64]) -> Vec<u8> {
    if let Some(&first) = modifiers.first() {
        // The compositor picks one that it can draw to.
        let mut modifier = spa::pod::Property::new(
            spa::sys::SPA_FORMAT_VIDEO_modifier,
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Long(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Enum {
                    default: first as i64,
                    alternatives: modifiers.iter().map(|&m| m as i64).collect(),
                },
            ))),
        );
        modifier.flags = spa::pod::PropertyFlags::from_bits_retain(
            spa::sys::SPA_POD_PROP_FLAG_MANDATORY | spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE,
        );
        // Right after the format itself, as compositors expect.
        format.properties.insert(3, modifier);
    }
    pod_bytes(spa::pod::Value::Object(format))
}

/// A virtual monitor's format: exactly this size and rate.
fn virtual_format(mode: oriel_proto::VirtualMode, modifiers: &[u64]) -> Vec<u8> {
    let format = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            spa::param::video::VideoFormat::BGRx,
            spa::param::video::VideoFormat::BGRx,
            spa::param::video::VideoFormat::BGRA,
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Rectangle,
            spa::utils::Rectangle {
                width: mode.width,
                height: mode.height
            }
        ),
        // Variable frame rate (as Mutter offers it); the maximum becomes
        // the monitor's refresh rate.
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Fraction,
            spa::utils::Fraction { num: 0, denom: 1 }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoMaxFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction {
                num: mode.refresh_hz,
                denom: 1
            },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction {
                num: mode.refresh_hz,
                denom: 1
            }
        ),
    );
    with_modifiers(format, modifiers)
}

/// A monitor's format: whatever size it has, any rate.
fn monitor_format(modifiers: &[u64]) -> Vec<u8> {
    let format = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            spa::param::video::VideoFormat::BGRx,
            spa::param::video::VideoFormat::BGRx,
            spa::param::video::VideoFormat::BGRA,
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle {
                width: 1920,
                height: 1080
            },
            spa::utils::Rectangle {
                width: 1,
                height: 1
            },
            spa::utils::Rectangle {
                width: 8192,
                height: 8192
            }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction {
                num: 1000,
                denom: 1
            }
        ),
    );
    with_modifiers(format, modifiers)
}

fn pod_bytes(value: spa::pod::Value) -> Vec<u8> {
    spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &value)
        .expect("serialize pod")
        .0
        .into_inner()
}

/// Take a buffer's frame and cursor into `shared`. Returns whether the
/// frame stays in the buffer, which must not be queued again yet then.
unsafe fn read_buffer(
    shared: &Shared,
    raw: *mut pw::sys::pw_buffer,
    info: &spa::param::video::VideoInfoRaw,
    buffers: &mut GpuBuffers,
    frames_tx: &pw::channel::Sender<Msg>,
) -> bool {
    unsafe {
        let buf = (*raw).buffer;
        if buf.is_null() {
            return false;
        }
        let (latest, cv) = &**shared;
        let mut l = latest.lock();

        // Cursor metadata.
        let cursor = spa::sys::spa_buffer_find_meta_data(
            buf,
            spa::sys::SPA_META_Cursor,
            size_of::<spa::sys::spa_meta_cursor>(),
        ) as *const spa::sys::spa_meta_cursor;
        if !cursor.is_null() {
            let c = &*cursor;
            if c.id != 0 {
                l.cursor = CursorPos {
                    visible: true,
                    captured: false,
                    x: c.position.x,
                    y: c.position.y,
                };
                if c.bitmap_offset as usize >= size_of::<spa::sys::spa_meta_cursor>() {
                    let bitmap = (cursor as *const u8).add(c.bitmap_offset as usize)
                        as *const spa::sys::spa_meta_bitmap;
                    let b = &*bitmap;
                    let (w, h) = (b.size.width, b.size.height);
                    if w > 0 && h > 0 && w <= 384 && h <= 384 {
                        let pixels = (bitmap as *const u8).add(b.offset as usize);
                        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
                        let bgra = b.format == spa::sys::SPA_VIDEO_FORMAT_BGRA;
                        for y in 0..h as usize {
                            let row = std::slice::from_raw_parts(
                                pixels.add(y * b.stride as usize),
                                w as usize * 4,
                            );
                            for px in row.as_chunks::<4>().0 {
                                if bgra {
                                    rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                                } else {
                                    rgba.extend_from_slice(px);
                                }
                            }
                        }
                        let shape = cursor::make_shape(
                            w,
                            h,
                            c.hotspot.x.max(0) as u32,
                            c.hotspot.y.max(0) as u32,
                            rgba,
                        );
                        l.shape_id = c.id;
                        l.shape = Some(shape);
                    }
                }
            } else {
                l.cursor.visible = false;
            }
        }

        // Video frame (absent when only the cursor moved).
        if (*buf).n_datas == 0 {
            return false;
        }
        let data = &*(*buf).datas;
        let chunk = &*data.chunk;
        static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 5 {
            tracing::debug!(
                data_type = data.type_,
                mapped = !data.data.is_null(),
                size = chunk.size,
                offset = chunk.offset,
                stride = chunk.stride,
                flags = chunk.flags,
                "PipeWire buffer"
            );
        }
        if chunk.size == 0 || chunk.flags & spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32 != 0 {
            return false;
        }
        let (w, h) = (info.size().width, info.size().height);
        if data.type_ == spa::sys::SPA_DATA_DmaBuf {
            let buf = match buffers.get(raw, data, info) {
                Ok(buf) => buf,
                Err(e) => {
                    l.error = Some(format!("cannot use the compositor's frame: {e:#}"));
                    cv.notify_all();
                    return false;
                }
            };
            // Releases the frame before, if it was not picked up.
            l.gpu = Some(GpuFrame {
                buf,
                thread: frames_tx.clone(),
            });
            l.size = (w, h);
            l.seq += 1;
            drop(l);
            cv.notify_all();
            return true;
        }
        if data.data.is_null() {
            return false;
        }
        let stride = if chunk.stride > 0 {
            chunk.stride as usize
        } else {
            w as usize * 4
        };
        let len = stride * h as usize;
        if (chunk.size as usize) < len {
            return false;
        }
        let src =
            std::slice::from_raw_parts((data.data as *const u8).add(chunk.offset as usize), len);
        l.gpu = None;
        l.data.clear();
        l.data.extend_from_slice(src);
        l.stride = stride;
        l.size = (w, h);
        l.seq += 1;
        drop(l);
        cv.notify_all();
        false
    }
}
