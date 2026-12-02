//! System sound on macOS through ScreenCaptureKit, which needs no permission
//! besides the one for the screen, and muting the Mac's own speakers.

use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use crossbeam_channel::Sender;
use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectHasProperty, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectSetPropertyData, kAudioDevicePropertyMute,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
};
use objc2_core_media::{CMAudioFormatDescriptionGetStreamBasicDescription, CMSampleBuffer, CMTime};
use oriel_sck::bindings::{SCStreamConfiguration, SCStreamOutputType};

use crate::{CHANNELS, Converter, SAMPLE_RATE};

/// Captures what the Mac plays until dropped, restarting when macOS stops
/// it: the sound comes with a display's stream, and displays come and go
/// (closing the lid takes the built-in one away, an extra one may follow).
pub struct ScreenAudio {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ScreenAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Capture what the Mac plays, on whichever device. Fails only without the
/// permission; with no display yet, the sound starts once there is one.
pub fn capture_output(tx: Sender<Vec<f32>>) -> Result<ScreenAudio> {
    const RETRY: Duration = Duration::from_secs(1);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let (first_tx, first_rx) = std::sync::mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("oriel-audio-screen".into())
        .spawn(move || {
            let stopped = Arc::new(AtomicBool::new(false));
            let mut stream = match open(tx.clone(), stopped.clone()) {
                Ok(s) => {
                    let _ = first_tx.send(Ok(()));
                    Some(s)
                }
                Err(e) if !oriel_sck::permitted() => {
                    let _ = first_tx.send(Err(e));
                    return;
                }
                Err(e) => {
                    tracing::warn!("no sound until there is a display: {e:#}");
                    let _ = first_tx.send(Ok(()));
                    None
                }
            };
            let mut failures = 0u32;
            let mut tried = Instant::now();
            while !thread_stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                if stream.is_some() && !stopped.load(Ordering::Relaxed) {
                    continue;
                }
                if tried.elapsed() < RETRY {
                    continue;
                }
                drop(stream.take());
                stopped.store(false, Ordering::Relaxed);
                tried = Instant::now();
                match open(tx.clone(), stopped.clone()) {
                    Ok(s) => {
                        failures = 0;
                        stream = Some(s);
                    }
                    Err(e) => {
                        failures += 1;
                        if failures == 1 {
                            tracing::debug!("cannot restart the sound capture yet: {e:#}");
                        }
                    }
                }
            }
        })
        .context("cannot start the sound thread")?;
    first_rx
        .recv()
        .context("the sound thread ended")?
        .map(|()| ScreenAudio {
            stop,
            thread: Some(thread),
        })
}

/// One stream of the sound, on the first display there is. `stopped` is set
/// when macOS ends it.
fn open(tx: Sender<Vec<f32>>, stopped: Arc<AtomicBool>) -> Result<oriel_sck::Stream> {
    let display = oriel_sck::display(None)?;
    // SAFETY: plain properties.
    let config = unsafe {
        let config = SCStreamConfiguration::new();
        config.setCapturesAudio(true);
        config.setExcludesCurrentProcessAudio(true);
        config.setSampleRate(SAMPLE_RATE as isize);
        config.setChannelCount(CHANNELS as isize);
        // There is no stream without a picture: the smallest, rarely.
        config.setWidth(2);
        config.setHeight(2);
        config.setMinimumFrameInterval(CMTime::new(10, 1));
        config
    };
    let converter = parking_lot::Mutex::new(None);
    let stream = oriel_sck::Stream::start(
        &display,
        &config,
        SCStreamOutputType::Audio,
        move |sample| {
            // SAFETY: a valid sample buffer from ScreenCaptureKit.
            match unsafe { samples(sample) } {
                Ok((rate, channels, samples)) => {
                    let mut converter = converter.lock();
                    let format = (rate, channels);
                    if converter.as_ref().is_none_or(|(f, _)| *f != format) {
                        *converter = Some((format, Converter::new(rate, channels)));
                    }
                    let Some((_, converter)) = &mut *converter else {
                        return;
                    };
                    let _ = tx.try_send(converter.convert(&samples));
                }
                Err(e) => tracing::debug!("cannot use captured sound: {e:#}"),
            }
        },
        move |e| {
            tracing::warn!("macOS stopped the sound capture: {e}");
            stopped.store(true, Ordering::Relaxed);
        },
    )?;
    tracing::info!("capturing system audio with ScreenCaptureKit");
    Ok(stream)
}

/// The sound in a sample: its rate, channels and interleaved samples.
unsafe fn samples(sample: &CMSampleBuffer) -> Result<(u32, usize, Vec<f32>)> {
    const IS_FLOAT: u32 = 1;
    const NON_INTERLEAVED: u32 = 1 << 5;
    // SAFETY: the format lives as long as the sample.
    unsafe {
        let format = sample.format_description().context("no format")?;
        let format = CMAudioFormatDescriptionGetStreamBasicDescription(&format)
            .as_ref()
            .context("not sound")?;
        let (flags, bits) = (format.mFormatFlags, format.mBitsPerChannel);
        let channels = format.mChannelsPerFrame as usize;
        if flags & IS_FLOAT == 0 || bits != 32 || channels == 0 {
            bail!("unexpected sound format ({flags:#x}, {bits} bits, {channels} channels)");
        }
        let block = sample.data_buffer().context("no data")?;
        let mut data = vec![0f32; block.data_length() / 4];
        let result = block.copy_data_bytes(
            0,
            data.len() * 4,
            NonNull::new(data.as_mut_ptr().cast::<c_void>()).context("no data")?,
        );
        if result != 0 {
            bail!("cannot read the sound ({result})");
        }
        if flags & NON_INTERLEAVED != 0 {
            data = interleave(&data, channels);
        }
        Ok((format.mSampleRate as u32, channels, data))
    }
}

/// One channel after the other to one frame after the other.
fn interleave(planar: &[f32], channels: usize) -> Vec<f32> {
    let frames = planar.len() / channels;
    (0..frames)
        .flat_map(|i| (0..channels).map(move |c| planar[c * frames + i]))
        .collect()
}

const DEFAULT_OUTPUT: AudioObjectPropertyAddress = AudioObjectPropertyAddress {
    mSelector: kAudioHardwarePropertyDefaultOutputDevice,
    mScope: kAudioObjectPropertyScopeGlobal,
    mElement: kAudioObjectPropertyElementMain,
};
const MUTE: AudioObjectPropertyAddress = AudioObjectPropertyAddress {
    mSelector: kAudioDevicePropertyMute,
    mScope: kAudioObjectPropertyScopeOutput,
    mElement: kAudioObjectPropertyElementMain,
};

fn get(object: AudioObjectID, address: &AudioObjectPropertyAddress) -> Result<u32> {
    let (mut value, mut size) = (0u32, 4u32);
    // SAFETY: both properties are 32 bits.
    let result = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(address),
            0,
            ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    };
    if result != 0 {
        bail!("cannot read an audio property ({result})");
    }
    Ok(value)
}

/// The Mac's default output, muted while this lives. ScreenCaptureKit takes
/// the sound before that.
pub struct Mute {
    device: AudioObjectID,
    before: u32,
}

impl Mute {
    pub fn default_output() -> Result<Self> {
        let device = get(kAudioObjectSystemObject as AudioObjectID, &DEFAULT_OUTPUT)
            .context("no sound output")?;
        // SAFETY: a plain query.
        if !unsafe { AudioObjectHasProperty(device, NonNull::from(&MUTE)) } {
            bail!("this output has no mute switch");
        }
        let mute = Self {
            device,
            before: get(device, &MUTE)?,
        };
        mute.set(1)?;
        Ok(mute)
    }

    fn set(&self, on: u32) -> Result<()> {
        // SAFETY: the property is 32 bits.
        let result = unsafe {
            AudioObjectSetPropertyData(
                self.device,
                NonNull::from(&MUTE),
                0,
                ptr::null(),
                4,
                NonNull::from(&on).cast(),
            )
        };
        if result != 0 {
            bail!("cannot mute the output ({result})");
        }
        Ok(())
    }
}

impl Drop for Mute {
    fn drop(&mut self) {
        let _ = self.set(self.before);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn interleaves() {
        assert_eq!(
            super::interleave(&[1.0, 2.0, 3.0, 10.0, 20.0, 30.0], 2),
            [1.0, 10.0, 2.0, 20.0, 3.0, 30.0]
        );
    }
}
