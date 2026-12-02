//! Input injection with Quartz events, posted where the keyboard's and
//! mouse's own come in. They need the Accessibility permission; without it
//! macOS drops them silently (see `mac::missing_permissions`).

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use objc2_app_kit::NSEvent;
use objc2_core_foundation::{CFRetained, CGPoint, CGRect};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventType, CGMouseButton, CGScrollEventUnit,
};
use oriel_proto::{InputEvent, MouseButton, keys};

use super::{Injector, repeat::Repeat};
use crate::{capture::Geometry, mac};

/// How far one wheel notch (120) scrolls, in points. Applications that count
/// lines get one for every ten.
const NOTCH: i32 = 40;

/// Clicks this close together can be a double click, in points.
const CLICK_DISTANCE: f64 = 5.0;

pub struct EventInjector {
    source: CFRetained<CGEventSource>,
    keys: HashSet<u16>,
    buttons: Vec<MouseButton>,
    repeat: Repeat,
    /// Parts of a point not scrolled yet (times 120).
    wheel: (i32, i32),
    /// The last press: its button, when, where, and which of a series.
    click: Option<(MouseButton, Instant, CGPoint, i64)>,
}

/// The repeat delay and interval set in System Settings.
fn repeat_timing() -> (Duration, Duration) {
    let seconds = |s: f64, default: f64| {
        Duration::from_secs_f64(if s.is_finite() && s > 0.0 { s } else { default })
    };
    (
        seconds(NSEvent::keyRepeatDelay(), 0.5),
        // At "off" it is hours.
        seconds(NSEvent::keyRepeatInterval(), 1.0 / 30.0),
    )
}

/// A modifier's flag, and the one that says which side (`IOLLEvent.h`).
fn modifier(usage: u16) -> Option<(CGEventFlags, u64)> {
    Some(match usage {
        keys::CONTROL_LEFT => (CGEventFlags::MaskControl, 0x0001),
        keys::SHIFT_LEFT => (CGEventFlags::MaskShift, 0x0002),
        keys::SHIFT_RIGHT => (CGEventFlags::MaskShift, 0x0004),
        keys::META_LEFT => (CGEventFlags::MaskCommand, 0x0008),
        keys::META_RIGHT => (CGEventFlags::MaskCommand, 0x0010),
        keys::ALT_LEFT => (CGEventFlags::MaskAlternate, 0x0020),
        keys::ALT_RIGHT => (CGEventFlags::MaskAlternate, 0x0040),
        keys::CONTROL_RIGHT => (CGEventFlags::MaskControl, 0x2000),
        _ => return None,
    })
}

/// The flags Apple's keyboards set for a key besides the modifiers.
fn key_flags(usage: u16) -> CGEventFlags {
    match usage {
        keys::ARROW_RIGHT..=keys::ARROW_UP => {
            CGEventFlags::MaskNumericPad | CGEventFlags::MaskSecondaryFn
        }
        keys::NUM_LOCK..=keys::NUMPAD_DECIMAL | keys::NUMPAD_EQUAL => CGEventFlags::MaskNumericPad,
        keys::F1..=keys::PAGE_DOWN | keys::F13..=keys::F24 => CGEventFlags::MaskSecondaryFn,
        _ => CGEventFlags::empty(),
    }
}

fn mac_button(button: MouseButton) -> (CGMouseButton, [CGEventType; 3]) {
    use CGEventType as T;
    let other = [T::OtherMouseDown, T::OtherMouseUp, T::OtherMouseDragged];
    match button {
        MouseButton::Left => (
            CGMouseButton(0),
            [T::LeftMouseDown, T::LeftMouseUp, T::LeftMouseDragged],
        ),
        MouseButton::Right => (
            CGMouseButton(1),
            [T::RightMouseDown, T::RightMouseUp, T::RightMouseDragged],
        ),
        MouseButton::Middle => (CGMouseButton(2), other),
        MouseButton::Back => (CGMouseButton(3), other),
        MouseButton::Forward => (CGMouseButton(4), other),
    }
}

fn contains(r: &CGRect, p: CGPoint) -> bool {
    p.x >= r.origin.x
        && p.y >= r.origin.y
        && p.x < r.origin.x + r.size.width
        && p.y < r.origin.y + r.size.height
}

/// Keep a pointer moving from `from` to `to` on the displays.
fn keep_on(displays: &[CGRect], from: CGPoint, to: CGPoint) -> CGPoint {
    if displays.iter().any(|d| contains(d, to)) {
        return to;
    }
    let Some(d) = displays
        .iter()
        .find(|d| contains(d, from))
        .or(displays.first())
    else {
        return to;
    };
    CGPoint {
        x: to
            .x
            .clamp(d.origin.x, d.origin.x + (d.size.width - 1.0).max(0.0)),
        y: to
            .y
            .clamp(d.origin.y, d.origin.y + (d.size.height - 1.0).max(0.0)),
    }
}

/// Whole units of `sum` (in 120ths of a notch), leaving the rest.
fn take_scroll(sum: &mut i32, delta: i32) -> i32 {
    *sum += delta * NOTCH;
    let whole = *sum / 120;
    *sum -= whole * 120;
    whole
}

impl EventInjector {
    pub fn new() -> Result<Self> {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .context("cannot create an event source")?;
        // Else the Mac's own mouse and keyboard stall after each event.
        CGEventSource::set_local_events_suppression_interval(Some(&source), 0.0);
        Ok(Self {
            source,
            keys: HashSet::new(),
            buttons: Vec::new(),
            repeat: Repeat::default(),
            wheel: (0, 0),
            click: None,
        })
    }

    fn post(&self, event: &CGEvent) {
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(event));
    }

    /// The flags of the modifiers held, and Caps Lock's.
    fn flags(&self) -> CGEventFlags {
        let caps = CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState)
            & CGEventFlags::MaskAlphaShift;
        self.keys
            .iter()
            .filter_map(|&usage| modifier(usage))
            .fold(caps | CGEventFlags::MaskNonCoalesced, |flags, (f, side)| {
                flags | f | CGEventFlags::from_bits_retain(side)
            })
    }

    fn pointer(&self) -> CGPoint {
        let event = CGEvent::new(Some(&self.source));
        CGEvent::location(event.as_deref())
    }

    fn mouse(
        &self,
        kind: CGEventType,
        at: CGPoint,
        button: CGMouseButton,
    ) -> Result<CFRetained<CGEvent>> {
        let event = CGEvent::new_mouse_event(Some(&self.source), kind, at, button)
            .context("cannot create a mouse event")?;
        CGEvent::set_flags(Some(&event), self.flags());
        Ok(event)
    }

    /// Move the pointer to `to`; `delta` is the movement games see.
    fn move_to(&self, to: CGPoint, delta: (i64, i64)) -> Result<()> {
        // With a button held it is a drag.
        let (button, kind) = match self.buttons.first() {
            Some(&b) => {
                let (button, [_, _, dragged]) = mac_button(b);
                (button, dragged)
            }
            None => (CGMouseButton(0), CGEventType::MouseMoved),
        };
        let event = self.mouse(kind, to, button)?;
        for (field, value) in [
            (CGEventField::MouseEventDeltaX, delta.0),
            (CGEventField::MouseEventDeltaY, delta.1),
        ] {
            CGEvent::set_integer_value_field(Some(&event), field, value);
        }
        self.post(&event);
        Ok(())
    }

    fn button(&mut self, button: MouseButton, down: bool) -> Result<()> {
        self.buttons.retain(|&b| b != button);
        let at = self.pointer();
        if down {
            let now = Instant::now();
            // macOS leaves counting clicks to whoever makes the events.
            let count = match self.click {
                Some((b, when, place, count))
                    if b == button
                        && now.duration_since(when).as_secs_f64()
                            < NSEvent::doubleClickInterval()
                        && (place.x - at.x).hypot(place.y - at.y) < CLICK_DISTANCE =>
                {
                    count + 1
                }
                _ => 1,
            };
            self.click = Some((button, now, at, count));
            self.buttons.push(button);
        }
        let (number, [pressed, released, _]) = mac_button(button);
        let event = self.mouse(if down { pressed } else { released }, at, number)?;
        let count = match self.click {
            Some((b, _, _, count)) if b == button => count,
            _ => 1,
        };
        CGEvent::set_integer_value_field(Some(&event), CGEventField::MouseEventClickState, count);
        self.post(&event);
        Ok(())
    }

    fn key(&mut self, usage: u16, down: bool, repeated: bool) -> Result<()> {
        if usage == keys::CAPS_LOCK {
            return if down && !repeated {
                mac::toggle_caps_lock()
            } else {
                Ok(())
            };
        }
        let Some(code) = keys::hid_to_mac(usage, mac::iso_keyboard()) else {
            return Ok(());
        };
        if down {
            self.keys.insert(usage);
            self.repeat.down(usage, Instant::now(), repeat_timing);
        } else {
            self.keys.remove(&usage);
            self.repeat.up(usage);
        }
        let event = CGEvent::new_keyboard_event(Some(&self.source), code, down)
            .context("cannot create a key event")?;
        if modifier(usage).is_some() {
            CGEvent::set_type(Some(&event), CGEventType::FlagsChanged);
        }
        CGEvent::set_flags(Some(&event), self.flags() | key_flags(usage));
        if repeated {
            CGEvent::set_integer_value_field(
                Some(&event),
                CGEventField::KeyboardEventAutorepeat,
                1,
            );
        }
        self.post(&event);
        Ok(())
    }

    /// Type text whatever the keyboard layout; Enter, Tab and Backspace as
    /// keys.
    fn text(&mut self, text: &str) -> Result<()> {
        for c in text.chars() {
            let key = match c {
                '\n' | '\r' => Some(keys::ENTER),
                '\t' => Some(keys::TAB),
                '\u{8}' => Some(keys::BACKSPACE),
                _ => None,
            };
            for down in [true, false] {
                if let Some(usage) = key {
                    self.key(usage, down, false)?;
                    continue;
                }
                let event = CGEvent::new_keyboard_event(Some(&self.source), 0, down)
                    .context("cannot create a key event")?;
                let mut units = [0u16; 2];
                let units = c.encode_utf16(&mut units);
                // SAFETY: as long as it says.
                unsafe {
                    CGEvent::keyboard_set_unicode_string(
                        Some(&event),
                        units.len() as _,
                        units.as_ptr(),
                    )
                };
                // A held Shift must not turn the character into a shortcut.
                CGEvent::set_flags(Some(&event), CGEventFlags::MaskNonCoalesced);
                self.post(&event);
            }
        }
        Ok(())
    }
}

impl Injector for EventInjector {
    fn next_tick(&self) -> Option<Instant> {
        self.repeat.next()
    }

    fn tick(&mut self) {
        if let Some(usage) = self.repeat.due(Instant::now())
            && let Err(e) = self.key(usage, true, true)
        {
            tracing::debug!("key repeat failed: {e:#}");
            self.repeat.stop();
        }
    }

    fn inject(&mut self, event: InputEvent, geometry: Geometry) -> Result<()> {
        match event {
            InputEvent::MouseMove { x, y, .. } => {
                // Surface pixels to desktop points: `geometry` has the
                // display's corner in points.
                let scale = mac::bounds()
                    .into_iter()
                    .find(|b| {
                        (b.origin.x as i32, b.origin.y as i32) == (geometry.left, geometry.top)
                    })
                    .map_or(1.0, |b| geometry.width as f64 / b.size.width.max(1.0));
                let to = CGPoint {
                    x: geometry.left as f64 + x as f64 / scale,
                    y: geometry.top as f64 + y as f64 / scale,
                };
                let from = self.pointer();
                let delta = ((to.x - from.x) as i64, (to.y - from.y) as i64);
                self.move_to(to, delta)
            }
            InputEvent::MouseMotion { dx, dy } => {
                let from = self.pointer();
                let to = CGPoint {
                    x: from.x + dx as f64,
                    y: from.y + dy as f64,
                };
                self.move_to(keep_on(&mac::bounds(), from, to), (dx as i64, dy as i64))
            }
            InputEvent::MouseButton { button, down } => self.button(button, down),
            InputEvent::MouseWheel { dx, dy } => {
                let (x, y) = (
                    take_scroll(&mut self.wheel.0, dx),
                    take_scroll(&mut self.wheel.1, dy),
                );
                if (x, y) == (0, 0) {
                    return Ok(());
                }
                // Positive is up and left here, up and right from the client.
                let event = CGEvent::new_scroll_wheel_event2(
                    Some(&self.source),
                    CGScrollEventUnit::Pixel,
                    2,
                    y,
                    -x,
                    0,
                )
                .context("cannot create a scroll event")?;
                CGEvent::set_flags(Some(&event), self.flags());
                self.post(&event);
                Ok(())
            }
            InputEvent::Key { usage, down } => self.key(usage, down, false),
            InputEvent::ReleaseAll => {
                for usage in self.keys.clone() {
                    let _ = self.key(usage, false, false);
                }
                for button in self.buttons.clone() {
                    let _ = self.button(button, false);
                }
                Ok(())
            }
            InputEvent::Text { text } => self.text(&text),
            InputEvent::KeysHeld { usages } => {
                self.repeat.held(&usages, Instant::now());
                Ok(())
            }
            InputEvent::SecureAttention => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::CGSize;

    use super::*;

    #[test]
    fn scrolls_in_fractions_of_a_notch() {
        let mut rest = 0;
        assert_eq!(take_scroll(&mut rest, 120), NOTCH);
        let total: i32 = (0..120).map(|_| take_scroll(&mut rest, 1)).sum();
        assert_eq!(total, NOTCH);
        assert_eq!(take_scroll(&mut rest, -120), -NOTCH);
    }

    #[test]
    fn relative_motion_stays_on_the_displays() {
        let rect = |x, y, w, h| CGRect {
            origin: CGPoint { x, y },
            size: CGSize {
                width: w,
                height: h,
            },
        };
        let displays = [rect(0.0, 0.0, 100.0, 100.0), rect(100.0, 0.0, 50.0, 50.0)];
        let at = |x, y| CGPoint { x, y };
        assert_eq!(
            keep_on(&displays, at(90.0, 10.0), at(120.0, 10.0)),
            at(120.0, 10.0)
        );
        assert_eq!(
            keep_on(&displays, at(90.0, 90.0), at(120.0, 90.0)),
            at(99.0, 90.0)
        );
        assert_eq!(
            keep_on(&displays, at(5.0, 5.0), at(-20.0, 5.0)),
            at(0.0, 5.0)
        );
    }

    /// The pointer goes where it is told (needs the permission).
    #[test]
    fn moves_the_pointer() {
        if !objc2_core_graphics::CGPreflightPostEventAccess() {
            eprintln!("skipping: no permission to post events");
            return;
        }
        let (bounds, (width, height)) = mac::layout(mac::display(None).unwrap()).unwrap();
        let geometry = Geometry {
            left: bounds.origin.x as i32,
            top: bounds.origin.y as i32,
            width,
            height,
            session: 0,
        };
        let mut injector = EventInjector::new().unwrap();
        let scale = width as f64 / bounds.size.width;
        let mut go = |event| {
            injector.inject(event, geometry).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            injector.pointer()
        };
        let p = go(InputEvent::MouseMove {
            surface: 1,
            x: 200,
            y: 300,
        });
        assert_eq!(
            (p.x.round(), p.y.round()),
            ((200.0 / scale).round(), (300.0 / scale).round())
        );
        let q = go(InputEvent::MouseMotion { dx: 25, dy: -10 });
        assert_eq!(((q.x - p.x).round(), (q.y - p.y).round()), (25.0, -10.0));
    }
}
