//! ScreenCaptureKit streams (macOS), which both the screen and the system's
//! sound are captured with.
#![cfg(target_os = "macos")]

use std::{sync::mpsc, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::{
    AllocAnyThread, DefinedClass, define_class, msg_send,
    rc::Retained,
    runtime::{NSObject, NSObjectProtocol, ProtocolObject},
};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamOutput, SCStreamOutputType,
};

pub use objc2_screen_capture_kit as bindings;

/// How long macOS may take to answer.
const TIMEOUT: Duration = Duration::from_secs(10);

/// Moves an object to the waiting thread.
struct Sendable<T>(T);
// SAFETY: ScreenCaptureKit's objects may be used from any thread, and each is
// handed over, not shared.
unsafe impl<T> Send for Sendable<T> {}

/// Whether macOS lets this process record the screen and sound.
pub fn permitted() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Ask the user for permission to record the screen (macOS shows its prompt
/// once; after that it only lists the app in System Settings).
pub fn request_permission() -> bool {
    CGRequestScreenCaptureAccess()
}

pub const PERMISSION_HELP: &str = "allow oriel under System Settings → Privacy & Security → \
                                   Screen & System Audio Recording, then start it again";

/// The display with this `CGDirectDisplayID`, or any of them.
pub fn display(id: Option<u32>) -> Result<Retained<SCDisplay>> {
    if !permitted() && !request_permission() {
        bail!("macOS does not let oriel record the screen: {PERMISSION_HELP}");
    }
    let (tx, rx) = mpsc::channel();
    let done = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            // SAFETY: valid or null for the call's duration.
            let result = match unsafe { Retained::retain(content) } {
                Some(content) => Ok(Sendable(content)),
                None => Err(unsafe { describe(error) }),
            };
            let _ = tx.send(result);
        },
    );
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&done) };
    let content = rx
        .recv_timeout(TIMEOUT)
        .context("macOS did not list the displays")?
        .map_err(|e| anyhow!("cannot list the displays: {e}"))?
        .0;
    // SAFETY: plain properties.
    unsafe {
        content
            .displays()
            .iter()
            .find(|d| id.is_none_or(|id| d.displayID() == id))
            .context("macOS does not offer this display for recording")
    }
}

unsafe fn describe(error: *mut NSError) -> String {
    match unsafe { error.as_ref() } {
        Some(e) => e.localizedDescription().to_string(),
        None => "unknown error".into(),
    }
}

type OnSample = Box<dyn Fn(&CMSampleBuffer) + Send + Sync>;
type OnStop = Box<dyn Fn(String) + Send + Sync>;

struct Handlers {
    kind: SCStreamOutputType,
    sample: OnSample,
    stop: OnStop,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements.
    #[unsafe(super(NSObject))]
    #[name = "OrielStreamOutput"]
    #[ivars = Handlers]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn sample(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            let handlers = self.ivars();
            if kind == handlers.kind {
                (handlers.sample)(sample);
            }
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            (self.ivars().stop)(error.localizedDescription().to_string());
        }
    }
);

/// A running stream; it ends when this is dropped.
pub struct Stream {
    stream: Retained<SCStream>,
    _output: Retained<Output>,
    _queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: see `Sendable`; the handlers are `Send + Sync`.
unsafe impl Send for Stream {}

impl Stream {
    /// Capture `display` (or with [`SCStreamOutputType::Audio`], the sound).
    /// `sample` gets what is captured, on a queue of its own; `stop` is
    /// called when macOS ends the stream.
    pub fn start(
        display: &SCDisplay,
        config: &SCStreamConfiguration,
        kind: SCStreamOutputType,
        sample: impl Fn(&CMSampleBuffer) + Send + Sync + 'static,
        stop: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self> {
        let output = Output::alloc().set_ivars(Handlers {
            kind,
            sample: Box::new(sample),
            stop: Box::new(stop),
        });
        // SAFETY: `init` of NSObject; then plain ScreenCaptureKit calls with
        // valid objects.
        unsafe {
            let output: Retained<Output> = msg_send![super(output), init];
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                display,
                &NSArray::new(),
            );
            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                config,
                Some(ProtocolObject::from_ref(&*output)),
            );
            let queue = DispatchQueue::new("org.fruitiex.oriel.capture", DispatchQueueAttr::SERIAL);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    kind,
                    Some(&queue),
                )
                .map_err(|e| anyhow!("{}", e.localizedDescription()))?;
            let (tx, rx) = mpsc::channel();
            let started = RcBlock::new(move |error: *mut NSError| {
                let result = if error.is_null() {
                    Ok(())
                } else {
                    Err(describe(error))
                };
                let _ = tx.send(result);
            });
            stream.startCaptureWithCompletionHandler(Some(&started));
            // Stops the stream if this fails.
            let stream = Self {
                stream,
                _output: output,
                _queue: queue,
            };
            rx.recv_timeout(TIMEOUT)
                .context("macOS did not start the capture")?
                .map_err(|e| anyhow!("macOS refused to capture: {e}"))?;
            Ok(stream)
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Wait, so the next stream starts with this one gone.
        let (tx, rx) = mpsc::channel();
        let stopped = RcBlock::new(move |_error: *mut NSError| {
            let _ = tx.send(());
        });
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&stopped)) };
        let _ = rx.recv_timeout(Duration::from_secs(2));
    }
}
