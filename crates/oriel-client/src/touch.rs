//! Touch screens: gestures become mouse input, and two fingers zoom and pan
//! the picture locally (the host never sees the zoom).
//!
//! What one finger does depends on the [`Scheme`]:
//!
//! - Direct: tap to left click where tapped, drag with the left button held.
//! - Scroll: tap to left click where tapped, drag to scroll what is under
//!   the finger, hold and then drag for the left button.
//! - Touchpad: the finger moves the pointer from wherever it is, tap to
//!   left click there, tap and then drag for the left button.
//!
//! In all of them a long press or a two-finger tap right clicks, a
//! three-finger tap middle clicks and three fingers scroll. Two fingers
//! pinch to zoom and move to pan, or scroll while the whole picture is in
//! view. On the touchpad they do one or the other, and always scroll rather
//! than pan: the view follows the pointer.

use std::time::{Duration, Instant};

use oriel_proto::MouseButton;

use crate::render::Viewport;

const LONG_PRESS: Duration = Duration::from_millis(500);
/// A two-finger tap is quicker than this.
const MULTI_TAP: Duration = Duration::from_millis(300);
/// Touchpad: a finger back this soon after a tap drags. The tap's button is
/// held until then, so the host sees one press and not a double click.
const TAP_DRAG: Duration = Duration::from_millis(180);
/// Touchpad: a finger down for longer than this is aiming, not tapping, and
/// moves the pointer with (almost) no slop.
const AIMING: Duration = Duration::from_millis(150);
/// Touchpad: how long to measure the finger's speed over.
const SPEED_WINDOW_MS: f32 = 16.0;
/// Scrolling goes on after a flick, slowing down by 1/e in this long.
const FLING_SLOWS_MS: f32 = 325.0;
const FLING_TICK: Duration = Duration::from_millis(8);
/// Fingers that rested this long before lifting did not flick.
const FLING_FRESH: Duration = Duration::from_millis(60);
pub const MAX_ZOOM: f32 = 8.0;

/// What touches do (see the module's description).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Direct,
    Scroll,
    Touchpad,
}

impl Scheme {
    pub fn parse(key: &str) -> Self {
        match key {
            "touchpad" => Self::Touchpad,
            "scroll" => Self::Scroll,
            _ => Self::Direct,
        }
    }
}

/// Pointer acceleration on the touchpad, for a finger moving at `speed`
/// (points per millisecond): slow is precise, fast crosses the screen.
pub fn gain(speed: f32) -> f32 {
    (0.5 + speed).min(2.5)
}

/// What a gesture asks for; positions in window pixels.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    MoveTo(f32, f32),
    /// Tell the finger something happened: held long enough, or a drag began.
    Haptic,
    /// Touchpad: move the pointer by this much finger motion, made at
    /// `speed` pixels per millisecond.
    MoveBy {
        moved: (f32, f32),
        speed: f32,
    },
    Button(MouseButton, bool),
    /// Scroll by this many pixels of finger motion (positive: fingers moved
    /// down, i.e. towards the top of the content).
    Scroll(f32, f32),
    /// Two fingers moved: centre now, how far it moved, and the change in
    /// their distance (1: none).
    Pinch {
        mid: (f32, f32),
        moved: (f32, f32),
        scale: f32,
    },
}

/// Scrolling (or panning) that goes on by itself.
#[derive(Debug, Clone, Copy)]
struct Fling {
    /// Pixels per millisecond.
    velocity: (f32, f32),
    at: Instant,
    /// Where the fingers were, if two of them panned or scrolled.
    pair: Option<(f32, f32)>,
}

/// Which one of the two the fingers on a touchpad do.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Pair {
    Undecided,
    Scroll,
    Zoom,
}

#[derive(Debug, Clone, Copy)]
struct Finger {
    id: u64,
    start: (f32, f32),
    pos: (f32, f32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Idle,
    /// One finger down, not yet a tap, drag or long press.
    Pending {
        since: Instant,
    },
    Dragging,
    /// Scroll scheme: one finger scrolls.
    Scrolling,
    /// Scroll scheme: held for a long press; drags once it moves, right
    /// clicks when lifted.
    Held,
    /// Touchpad: moving the pointer.
    Moving,
    /// Touchpad: tapped, no finger down, the left button still held.
    Tapped {
        since: Instant,
    },
    /// Touchpad: a finger back after a tap: a drag, or a double click.
    Again,
    /// Two or more fingers. `moved` once they went past the slop.
    Multi {
        since: Instant,
        most: usize,
        moved: bool,
    },
    /// Handled (a long press); ignore until every finger is up.
    Done,
}

pub struct Gestures {
    fingers: Vec<Finger>,
    mode: Mode,
    scheme: Scheme,
    pair: Pair,
    /// Touchpad: how fast the finger goes (pixels per millisecond,
    /// smoothed), and since when and how far it moved after that was
    /// measured.
    speed: f32,
    measured: Option<Instant>,
    travelled: f32,
    /// The same for scrolling, in both directions.
    flick: (f32, f32),
    flick_measured: Option<Instant>,
    flick_travelled: (f32, f32),
    fling: Option<Fling>,
    /// The finger came down to stop a fling: it does not click.
    caught: bool,
    /// A long press is due; it waits for touches that are still queued.
    due: bool,
    /// A mouse button is held by other means: a finger on the touchpad only
    /// moves the pointer.
    steady: bool,
    /// Movement below this (pixels) is still a tap.
    slop: f32,
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

fn mid(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)
}

impl Gestures {
    pub fn new(slop: f32, scheme: Scheme) -> Self {
        Self {
            fingers: Vec::new(),
            mode: Mode::Idle,
            scheme,
            pair: Pair::Undecided,
            speed: 0.0,
            measured: None,
            travelled: 0.0,
            flick: (0.0, 0.0),
            flick_measured: None,
            flick_travelled: (0.0, 0.0),
            fling: None,
            caught: false,
            due: false,
            steady: false,
            slop,
        }
    }

    pub fn scheme(&self) -> Scheme {
        self.scheme
    }

    /// Change the scheme, ending the gesture in progress.
    pub fn set_scheme(&mut self, scheme: Scheme) -> Vec<Action> {
        if self.scheme == scheme {
            return Vec::new();
        }
        self.scheme = scheme;
        self.cancel()
    }

    /// Whether a mouse button is held by other means (see `steady`).
    pub fn set_steady(&mut self, on: bool) {
        self.steady = on;
        if on && self.scheme == Scheme::Touchpad && matches!(self.mode, Mode::Pending { .. }) {
            self.mode = Mode::Moving;
        }
    }

    /// The left button is held by the gesture.
    fn holding(&self) -> bool {
        matches!(
            self.mode,
            Mode::Dragging | Mode::Tapped { .. } | Mode::Again
        )
    }

    /// Touchpad: the finger moved by `moved`.
    fn move_by(&mut self, moved: (f32, f32), now: Instant) -> Action {
        // Measured over a while: events queued behind a slow frame arrive
        // all at once.
        self.travelled += dist(moved, (0.0, 0.0));
        let ms = self
            .measured
            .map_or(0.0, |t| now.duration_since(t).as_secs_f32() * 1000.0);
        if ms >= SPEED_WINDOW_MS {
            self.speed += (self.travelled / ms - self.speed) * 0.6;
            self.measured = Some(now);
            self.travelled = 0.0;
        }
        Action::MoveBy {
            moved,
            speed: self.speed,
        }
    }

    /// Scrolled by `by`: remember how fast.
    fn scrolled(&mut self, by: (f32, f32), now: Instant) {
        self.flick_travelled.0 += by.0;
        self.flick_travelled.1 += by.1;
        let since = *self.flick_measured.get_or_insert(now);
        let ms = now.duration_since(since).as_secs_f32() * 1000.0;
        if ms >= SPEED_WINDOW_MS {
            let blend = |v: f32, d: f32| v + (d / ms - v) * 0.6;
            self.flick.0 = blend(self.flick.0, self.flick_travelled.0);
            self.flick.1 = blend(self.flick.1, self.flick_travelled.1);
            self.flick_measured = Some(now);
            self.flick_travelled = (0.0, 0.0);
        }
    }

    /// The fingers that scrolled lift: go on if they were fast.
    fn let_go(&mut self, pair: Option<(f32, f32)>, now: Instant) {
        let fresh = self
            .flick_measured
            .take()
            .is_some_and(|t| now.duration_since(t) < FLING_FRESH);
        let velocity = std::mem::take(&mut self.flick);
        self.flick_travelled = (0.0, 0.0);
        if fresh && dist(velocity, (0.0, 0.0)) > self.slop / 60.0 {
            self.fling = Some(Fling {
                velocity,
                at: now,
                pair,
            });
        }
    }

    /// Stop scrolling by itself.
    pub fn stop_fling(&mut self) {
        self.fling = None;
    }

    fn fling_on(&mut self, now: Instant) -> Option<Action> {
        let f = self.fling.as_mut()?;
        let ms = now.saturating_duration_since(f.at).as_secs_f32() * 1000.0;
        if ms < FLING_TICK.as_secs_f32() * 1000.0 {
            return None;
        }
        let slowed = (-ms / FLING_SLOWS_MS).exp();
        let by = |v: f32| v * FLING_SLOWS_MS * (1.0 - slowed);
        let moved = (by(f.velocity.0), by(f.velocity.1));
        f.velocity = (f.velocity.0 * slowed, f.velocity.1 * slowed);
        f.at = now;
        let action = match f.pair {
            Some(mid) => Action::Pinch {
                mid,
                moved,
                scale: 1.0,
            },
            None => Action::Scroll(moved.0, moved.1),
        };
        if dist(f.velocity, (0.0, 0.0)) < self.slop / 800.0 {
            self.fling = None;
        }
        Some(action)
    }

    pub fn active(&self) -> bool {
        !self.fingers.is_empty()
    }

    /// When `tick` has something to do (a pending long press, or a tap's
    /// button to release).
    pub fn deadline(&self) -> Option<Instant> {
        let mode = match self.mode {
            Mode::Pending { since } if !self.caught => Some(since + LONG_PRESS),
            Mode::Tapped { since } => Some(since + TAP_DRAG),
            _ => None,
        };
        let fling = self.fling.map(|f| f.at + FLING_TICK);
        [mode, fling].into_iter().flatten().min()
    }

    pub fn down(&mut self, id: u64, pos: (f32, f32), now: Instant) -> Vec<Action> {
        let mut out = Vec::new();
        self.fingers.retain(|f| f.id != id);
        self.fingers.push(Finger {
            id,
            start: pos,
            pos,
        });
        let flung = self.fling.take().is_some();
        self.flick = (0.0, 0.0);
        self.flick_measured = Some(now);
        self.flick_travelled = (0.0, 0.0);
        if self.fingers.len() == 1 {
            self.caught = flung;
            self.speed = 0.0;
            self.measured = Some(now);
            self.travelled = 0.0;
            self.due = false;
        }
        match (self.mode, self.fingers.len()) {
            (Mode::Idle, 1) if self.steady && self.scheme == Scheme::Touchpad => {
                self.mode = Mode::Moving;
            }
            (Mode::Idle, 1) => self.mode = Mode::Pending { since: now },
            (Mode::Tapped { .. }, 1) => self.mode = Mode::Again,
            (
                Mode::Pending { .. }
                | Mode::Dragging
                | Mode::Scrolling
                | Mode::Held
                | Mode::Moving
                | Mode::Tapped { .. }
                | Mode::Again,
                _,
            ) => {
                if self.holding() {
                    out.push(Action::Button(MouseButton::Left, false));
                }
                self.pair = Pair::Undecided;
                self.mode = Mode::Multi {
                    since: now,
                    most: self.fingers.len(),
                    moved: self.caught
                        || matches!(self.mode, Mode::Dragging | Mode::Scrolling | Mode::Moving),
                };
                for f in &mut self.fingers {
                    f.start = f.pos;
                }
            }
            (Mode::Multi { since, moved, most }, n) => {
                self.mode = Mode::Multi {
                    since,
                    moved,
                    most: most.max(n),
                }
            }
            _ => {}
        }
        out
    }

    pub fn moved(&mut self, id: u64, pos: (f32, f32), now: Instant) -> Vec<Action> {
        let mut out = Vec::new();
        let Some(i) = self.fingers.iter().position(|f| f.id == id) else {
            return out;
        };
        let before: Vec<(f32, f32)> = self.fingers.iter().map(|f| f.pos).collect();
        self.fingers[i].pos = pos;
        let step = (pos.0 - before[i].0, pos.1 - before[i].1);
        match self.mode {
            Mode::Pending { since } if self.scheme == Scheme::Touchpad => {
                let slop = if now.duration_since(since) < AIMING {
                    self.slop
                } else {
                    self.slop / 3.0
                };
                if dist(self.fingers[0].start, pos) > slop {
                    self.mode = Mode::Moving;
                    // From here on, without a jump by the slop.
                    out.push(self.move_by(step, now));
                }
            }
            Mode::Moving => out.push(self.move_by(step, now)),
            Mode::Again => {
                if dist(self.fingers[0].start, pos) > self.slop / 3.0 {
                    self.mode = Mode::Dragging;
                    out.push(Action::Haptic);
                    out.push(self.move_by(step, now));
                }
            }
            Mode::Dragging if self.scheme == Scheme::Touchpad => {
                out.push(self.move_by(step, now));
            }
            Mode::Pending { .. } if self.scheme == Scheme::Scroll => {
                let f = self.fingers[0];
                if dist(f.start, f.pos) > self.slop {
                    // The host scrolls what is under its pointer.
                    out.push(Action::MoveTo(f.start.0, f.start.1));
                    out.push(Action::Scroll(step.0, step.1));
                    self.scrolled(step, now);
                    self.mode = Mode::Scrolling;
                }
            }
            Mode::Scrolling => {
                out.push(Action::Scroll(step.0, step.1));
                self.scrolled(step, now);
            }
            Mode::Pending { .. } | Mode::Held => {
                let f = self.fingers[0];
                if dist(f.start, f.pos) > self.slop {
                    out.push(Action::MoveTo(f.start.0, f.start.1));
                    out.push(Action::Button(MouseButton::Left, true));
                    out.push(Action::MoveTo(pos.0, pos.1));
                    self.mode = Mode::Dragging;
                }
            }
            Mode::Dragging => out.push(Action::MoveTo(pos.0, pos.1)),
            Mode::Multi { since, most, moved } => {
                let gone = self
                    .fingers
                    .iter()
                    .any(|f| dist(f.start, f.pos) > self.slop);
                self.mode = Mode::Multi {
                    since,
                    most,
                    moved: moved || gone,
                };
                if !(moved || gone) || self.fingers.len() < 2 {
                    return out;
                }
                let (a0, b0) = (before[0], before[1]);
                let (a1, b1) = (self.fingers[0].pos, self.fingers[1].pos);
                let (m0, m1) = (mid(a0, b0), mid(a1, b1));
                let delta = (m1.0 - m0.0, m1.1 - m0.1);
                self.scrolled(delta, now);
                let (a, b) = (self.fingers[0], self.fingers[1]);
                let spread = (dist(a.pos, b.pos) - dist(a.start, b.start)).abs();
                if self.fingers.len() >= 3 {
                    out.push(Action::Scroll(delta.0, delta.1));
                } else if self.scheme == Scheme::Touchpad && self.pair != Pair::Zoom {
                    // Fingers are reported one after the other, so moving
                    // together also spreads them a little at first.
                    if self.pair == Pair::Undecided && spread > self.slop * 2.0 {
                        self.pair = Pair::Zoom;
                    } else if self.pair == Pair::Undecided
                        && dist(mid(a.start, b.start), m1) > self.slop
                    {
                        self.pair = Pair::Scroll;
                    }
                    if self.pair == Pair::Scroll {
                        out.push(Action::Scroll(delta.0, delta.1));
                    }
                } else {
                    if spread > self.slop * 2.0 {
                        self.pair = Pair::Zoom;
                    }
                    let scale = dist(a1, b1) / dist(a0, b0).max(1.0);
                    out.push(Action::Pinch {
                        mid: m1,
                        moved: delta,
                        scale,
                    });
                }
            }
            Mode::Idle | Mode::Done | Mode::Tapped { .. } => {}
        }
        out
    }

    pub fn up(&mut self, id: u64, now: Instant) -> Vec<Action> {
        let mut out = Vec::new();
        let Some(i) = self.fingers.iter().position(|f| f.id == id) else {
            return out;
        };
        let finger = self.fingers.remove(i);
        match self.mode {
            Mode::Scrolling => self.let_go(None, now),
            // The first of the two that scrolled lifts.
            Mode::Multi { moved: true, .. } if self.fingers.len() == 1 => {
                let other = self.fingers[0].pos;
                match (self.scheme, self.pair) {
                    (_, Pair::Zoom) => {}
                    (Scheme::Touchpad, Pair::Undecided) => {}
                    (Scheme::Touchpad, _) => self.let_go(None, now),
                    _ => self.let_go(Some(mid(finger.pos, other)), now),
                }
            }
            // It only stopped the scrolling.
            Mode::Pending { .. } | Mode::Held if self.caught => {}
            Mode::Pending { .. } if self.scheme == Scheme::Touchpad => {
                out.push(Action::Button(MouseButton::Left, true));
                self.mode = Mode::Tapped { since: now };
                return out;
            }
            // Another tap: a double click, which may go on to a drag.
            Mode::Again => {
                out.push(Action::Button(MouseButton::Left, false));
                out.push(Action::Button(MouseButton::Left, true));
                self.mode = Mode::Tapped { since: now };
                return out;
            }
            Mode::Held => {
                out.push(Action::MoveTo(finger.start.0, finger.start.1));
                out.push(Action::Button(MouseButton::Right, true));
                out.push(Action::Button(MouseButton::Right, false));
            }
            Mode::Pending { .. } => {
                out.push(Action::MoveTo(finger.start.0, finger.start.1));
                out.push(Action::Button(MouseButton::Left, true));
                out.push(Action::Button(MouseButton::Left, false));
            }
            Mode::Dragging => {
                if self.scheme != Scheme::Touchpad {
                    out.push(Action::MoveTo(finger.pos.0, finger.pos.1));
                }
                out.push(Action::Button(MouseButton::Left, false));
            }
            // A quick tap with two or three fingers.
            Mode::Multi { since, most, moved }
                if self.fingers.is_empty()
                    && !moved
                    && matches!(most, 2 | 3)
                    && now.duration_since(since) < MULTI_TAP =>
            {
                let button = if most == 2 {
                    MouseButton::Right
                } else {
                    MouseButton::Middle
                };
                out.push(Action::Button(button, true));
                out.push(Action::Button(button, false));
            }
            _ => {}
        }
        if self.fingers.is_empty() {
            self.mode = Mode::Idle;
        } else if !matches!(self.mode, Mode::Multi { .. }) {
            self.mode = Mode::Done;
        }
        out
    }

    /// Cancel everything (the system took the touches).
    pub fn cancel(&mut self) -> Vec<Action> {
        let out = if self.holding() {
            vec![Action::Button(MouseButton::Left, false)]
        } else {
            Vec::new()
        };
        self.fingers.clear();
        self.fling = None;
        self.mode = Mode::Idle;
        out
    }

    /// A finger held still long enough is a right click, and a tap on the
    /// touchpad that no drag follows ends. Flicked scrolling goes on here
    /// too.
    pub fn tick(&mut self, now: Instant) -> Vec<Action> {
        let mut out: Vec<Action> = self.fling_on(now).into_iter().collect();
        out.extend(self.hold(now));
        out
    }

    fn hold(&mut self, now: Instant) -> Vec<Action> {
        if let Mode::Tapped { since } = self.mode
            && now.duration_since(since) >= TAP_DRAG
        {
            self.mode = Mode::Idle;
            return vec![Action::Button(MouseButton::Left, false)];
        }
        if let Mode::Pending { since } = self.mode
            && !self.caught
            && now.duration_since(since) >= LONG_PRESS
            && let Some(f) = self.fingers.first()
        {
            // After a slow frame the finger may have moved or lifted without
            // us having heard yet: decide the next time around.
            if !std::mem::replace(&mut self.due, true) {
                return Vec::new();
            }
            if self.scheme == Scheme::Scroll {
                self.mode = Mode::Held;
                return vec![Action::Haptic];
            }
            self.mode = Mode::Done;
            let mut out = vec![
                Action::Haptic,
                Action::Button(MouseButton::Right, true),
                Action::Button(MouseButton::Right, false),
            ];
            if self.scheme == Scheme::Direct {
                out.insert(0, Action::MoveTo(f.pos.0, f.pos.1));
            }
            return out;
        }
        Vec::new()
    }
}

/// The local zoom and pan of the picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    /// 1: the whole picture fits the window.
    pub zoom: f32,
    /// The picture's centre, offset from the window's centre (pixels).
    pub offset: (f32, f32),
}

impl Default for View {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            offset: (0.0, 0.0),
        }
    }
}

impl View {
    /// Where the picture goes: `fit` (the letterboxed picture) zoomed and
    /// moved, kept covering the window where it is larger than it.
    pub fn apply(&self, fit: Viewport, window: (f32, f32)) -> Viewport {
        let (w, h) = (fit.w * self.zoom, fit.h * self.zoom);
        let place = |size: f32, win: f32, offset: f32| {
            let x = (win - size) / 2.0 + offset;
            if size <= win {
                (win - size) / 2.0
            } else {
                x.clamp(win - size, 0.0)
            }
        };
        Viewport {
            x: place(w, window.0, self.offset.0),
            y: place(h, window.1, self.offset.1),
            w,
            h,
        }
    }

    /// Zoom about `mid` by `scale` and move by `moved`. Returns the part of
    /// `moved` the picture could not follow (it was already at its edge).
    pub fn pinch(
        &mut self,
        fit: Viewport,
        window: (f32, f32),
        mid: (f32, f32),
        moved: (f32, f32),
        scale: f32,
    ) -> (f32, f32) {
        let before = self.apply(fit, window);
        let zoom = (self.zoom * scale).clamp(1.0, MAX_ZOOM);
        let k = zoom / self.zoom;
        // Keep the point under the fingers under them.
        let x = mid.0 - (mid.0 - before.x) * k + moved.0;
        let y = mid.1 - (mid.1 - before.y) * k + moved.1;
        let (w, h) = (fit.w * zoom, fit.h * zoom);
        self.zoom = zoom;
        self.offset = (x + w / 2.0 - window.0 / 2.0, y + h / 2.0 - window.1 / 2.0);
        let after = self.apply(fit, window);
        // Store the clamped position, so moving back works at once.
        self.offset = (
            after.x + w / 2.0 - window.0 / 2.0,
            after.y + h / 2.0 - window.1 / 2.0,
        );
        (x - after.x, y - after.y)
    }

    /// Pan as little as needed to show `point` (as fractions of the
    /// picture), away from the window's edges.
    pub fn reveal(&mut self, fit: Viewport, window: (f32, f32), point: (f32, f32)) {
        let vp = self.apply(fit, window);
        let pan = |start: f32, size: f32, win: f32, at: f32| {
            let p = start + at * size;
            let margin = win * 0.15;
            let start = start + p.clamp(margin, win - margin) - p;
            start + size / 2.0 - win / 2.0
        };
        self.offset = (
            pan(vp.x, vp.w, window.0, point.0),
            pan(vp.y, vp.h, window.1, point.1),
        );
        // Store the clamped position, as in `pinch`.
        let after = self.apply(fit, window);
        self.offset = (
            after.x + after.w / 2.0 - window.0 / 2.0,
            after.y + after.h / 2.0 - window.1 / 2.0,
        );
    }

    pub fn zoomed(&self) -> bool {
        self.zoom > 1.001
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn tap_clicks_where_tapped() {
        let t0 = Instant::now();
        let mut g = Gestures::new(10.0, Scheme::Direct);
        assert!(g.down(1, (100.0, 50.0), t0).is_empty());
        assert!(g.moved(1, (103.0, 52.0), t0).is_empty());
        assert_eq!(
            g.up(1, at(t0, 100)),
            vec![
                Action::MoveTo(100.0, 50.0),
                Action::Button(MouseButton::Left, true),
                Action::Button(MouseButton::Left, false),
            ]
        );
        assert!(!g.active());
    }

    #[test]
    fn drag_holds_the_button() {
        let t0 = Instant::now();
        let mut g = Gestures::new(10.0, Scheme::Direct);
        g.down(1, (0.0, 0.0), t0);
        assert_eq!(
            g.moved(1, (30.0, 0.0), t0),
            vec![
                Action::MoveTo(0.0, 0.0),
                Action::Button(MouseButton::Left, true),
                Action::MoveTo(30.0, 0.0),
            ]
        );
        assert_eq!(g.moved(1, (40.0, 5.0), t0), vec![Action::MoveTo(40.0, 5.0)]);
        assert_eq!(
            g.up(1, at(t0, 900)),
            vec![
                Action::MoveTo(40.0, 5.0),
                Action::Button(MouseButton::Left, false)
            ]
        );
    }

    #[test]
    fn long_press_right_clicks_once() {
        let t0 = Instant::now();
        let mut g = Gestures::new(10.0, Scheme::Direct);
        g.down(1, (5.0, 5.0), t0);
        assert!(g.tick(at(t0, 200)).is_empty());
        assert!(g.tick(at(t0, 600)).is_empty());
        assert_eq!(g.tick(at(t0, 601)).len(), 4);
        assert!(g.tick(at(t0, 700)).is_empty());
        assert!(g.moved(1, (50.0, 50.0), t0).is_empty());
        assert!(g.up(1, at(t0, 800)).is_empty());
    }

    #[test]
    fn two_finger_tap_right_clicks_and_pinch_does_not_click() {
        let t0 = Instant::now();
        let mut g = Gestures::new(10.0, Scheme::Direct);
        g.down(1, (0.0, 0.0), t0);
        g.down(2, (100.0, 0.0), at(t0, 20));
        g.up(1, at(t0, 120));
        assert_eq!(
            g.up(2, at(t0, 130)),
            vec![
                Action::Button(MouseButton::Right, true),
                Action::Button(MouseButton::Right, false)
            ]
        );

        g.down(1, (0.0, 0.0), t0);
        g.down(2, (100.0, 0.0), t0);
        let a = g.moved(2, (200.0, 0.0), t0);
        assert!(
            matches!(a[..], [Action::Pinch { scale, .. }] if (scale - 2.0).abs() < 0.01),
            "{a:?}"
        );
        g.up(1, at(t0, 100));
        assert!(g.up(2, at(t0, 110)).is_empty());
        // The finger left behind does not start a drag.
        g.down(1, (0.0, 0.0), at(t0, 200));
        g.down(2, (10.0, 0.0), at(t0, 210));
        g.up(2, at(t0, 600));
        assert!(g.moved(1, (80.0, 80.0), t0).is_empty());
    }

    #[test]
    fn three_fingers_scroll() {
        let t0 = Instant::now();
        let mut g = Gestures::new(10.0, Scheme::Direct);
        g.down(1, (0.0, 0.0), t0);
        g.down(2, (50.0, 0.0), t0);
        g.down(3, (100.0, 0.0), t0);
        g.moved(1, (0.0, 20.0), t0);
        let a = g.moved(2, (50.0, 20.0), t0);
        assert!(
            matches!(a[..], [Action::Scroll(_, dy)] if dy > 0.0),
            "{a:?}"
        );
    }

    const PRESS: Action = Action::Button(MouseButton::Left, true);
    const RELEASE: Action = Action::Button(MouseButton::Left, false);

    fn is_move(actions: &[Action], by: (f32, f32)) -> bool {
        matches!(actions, [Action::MoveBy { moved, .. }] if *moved == by)
    }

    #[test]
    fn touchpad_moves_the_pointer_without_buttons() {
        let t0 = Instant::now();
        let mut g = Gestures::new(12.0, Scheme::Touchpad);
        g.down(1, (100.0, 100.0), t0);
        // Within a tap's slop, then past it: no jump by the slop.
        assert!(g.moved(1, (110.0, 100.0), at(t0, 10)).is_empty());
        assert!(is_move(&g.moved(1, (115.0, 100.0), at(t0, 20)), (5.0, 0.0)));
        assert!(is_move(
            &g.moved(1, (115.0, 90.0), at(t0, 30)),
            (0.0, -10.0)
        ));
        assert!(g.tick(at(t0, 900)).is_empty());
        assert!(g.up(1, at(t0, 1000)).is_empty());
        // Aiming: small motion counts once the finger rested.
        g.down(1, (0.0, 0.0), at(t0, 2000));
        assert_eq!(g.moved(1, (5.0, 0.0), at(t0, 2200)).len(), 1);
    }

    #[test]
    fn late_events_neither_long_press_nor_race() {
        let t0 = Instant::now();
        let mut g = Gestures::new(12.0, Scheme::Touchpad);
        g.down(1, (0.0, 0.0), t0);
        // A slow frame: the long press is due, the motion only comes now.
        assert!(g.tick(at(t0, 600)).is_empty());
        let mut fastest = 0.0f32;
        for i in 1..=10 {
            for a in g.moved(1, (i as f32 * 20.0, 0.0), at(t0, 600)) {
                let Action::MoveBy { speed, .. } = a else {
                    panic!("{a:?}");
                };
                fastest = fastest.max(speed);
            }
        }
        // 200 pixels in 600 ms, though the events came together.
        assert!(fastest < 0.34, "{fastest}");
        assert!(g.tick(at(t0, 700)).is_empty());
    }

    #[test]
    fn touchpad_taps_click_where_the_pointer_is() {
        let t0 = Instant::now();
        let mut g = Gestures::new(12.0, Scheme::Touchpad);
        g.down(1, (100.0, 100.0), t0);
        assert_eq!(g.up(1, at(t0, 50)), vec![PRESS]);
        assert!(g.tick(at(t0, 100)).is_empty());
        assert!(g.deadline().is_some());
        assert_eq!(g.tick(at(t0, 300)), vec![RELEASE]);
        assert_eq!(g.deadline(), None);

        // Twice: a double click.
        g.down(1, (0.0, 0.0), at(t0, 1000));
        assert_eq!(g.up(1, at(t0, 1050)), vec![PRESS]);
        g.down(2, (0.0, 0.0), at(t0, 1100));
        assert_eq!(g.up(2, at(t0, 1150)), vec![RELEASE, PRESS]);
        assert_eq!(g.tick(at(t0, 1400)), vec![RELEASE]);
    }

    #[test]
    fn touchpad_tap_and_drag_is_one_press() {
        let t0 = Instant::now();
        let mut g = Gestures::new(12.0, Scheme::Touchpad);
        g.down(1, (0.0, 0.0), t0);
        assert_eq!(g.up(1, at(t0, 50)), vec![PRESS]);
        g.down(1, (0.0, 0.0), at(t0, 120));
        // The button stays held past the tap's end.
        assert!(g.tick(at(t0, 900)).is_empty());
        let a = g.moved(1, (20.0, 0.0), at(t0, 910));
        assert_eq!(a[0], Action::Haptic);
        assert!(is_move(&a[1..], (20.0, 0.0)));
        assert_eq!(g.up(1, at(t0, 1000)), vec![RELEASE]);
        assert!(g.tick(at(t0, 2000)).is_empty());

        // A second finger or a cancelled touch lets go as well.
        g.down(1, (0.0, 0.0), at(t0, 3000));
        g.up(1, at(t0, 3050));
        g.down(1, (0.0, 0.0), at(t0, 3100));
        assert_eq!(g.down(2, (50.0, 0.0), at(t0, 3110)), vec![RELEASE]);
        g.cancel();
        g.down(1, (0.0, 0.0), at(t0, 4000));
        g.up(1, at(t0, 4050));
        assert_eq!(g.set_scheme(Scheme::Direct), vec![RELEASE]);
    }

    #[test]
    fn touchpad_fingers_scroll_or_zoom() {
        let t0 = Instant::now();
        let mut g = Gestures::new(10.0, Scheme::Touchpad);
        // One above the other, moving fast: finger 1 is reported first.
        g.down(1, (0.0, 0.0), t0);
        g.down(2, (0.0, 100.0), t0);
        assert!(g.moved(1, (0.0, 18.0), t0).is_empty());
        assert_eq!(g.moved(2, (0.0, 118.0), t0), vec![Action::Scroll(0.0, 9.0)]);
        // It goes on scrolling, however the fingers drift.
        assert_eq!(
            g.moved(2, (0.0, 218.0), t0),
            vec![Action::Scroll(0.0, 50.0)]
        );
        g.up(1, at(t0, 900));
        g.up(2, at(t0, 900));

        g.down(1, (0.0, 0.0), t0);
        g.down(2, (100.0, 0.0), t0);
        g.moved(2, (130.0, 0.0), t0);
        let a = g.moved(2, (260.0, 0.0), t0);
        assert!(
            matches!(a[..], [Action::Pinch { scale, .. }] if (scale - 2.0).abs() < 0.01),
            "{a:?}"
        );
    }

    #[test]
    fn three_finger_tap_middle_clicks() {
        let t0 = Instant::now();
        let mut g = Gestures::new(10.0, Scheme::Touchpad);
        for id in 1..=3 {
            g.down(id, (id as f32 * 50.0, 0.0), t0);
        }
        g.up(1, at(t0, 80));
        g.up(2, at(t0, 80));
        assert_eq!(
            g.up(3, at(t0, 90)),
            vec![
                Action::Button(MouseButton::Middle, true),
                Action::Button(MouseButton::Middle, false)
            ]
        );
    }

    #[test]
    fn scroll_scheme_scrolls_and_drags_after_a_hold() {
        let t0 = Instant::now();
        let mut g = Gestures::new(10.0, Scheme::Scroll);
        g.down(1, (50.0, 50.0), t0);
        assert_eq!(
            g.moved(1, (50.0, 70.0), at(t0, 20)),
            vec![Action::MoveTo(50.0, 50.0), Action::Scroll(0.0, 20.0)]
        );
        assert_eq!(
            g.moved(1, (50.0, 75.0), at(t0, 30)),
            vec![Action::Scroll(0.0, 5.0)]
        );
        assert!(g.up(1, at(t0, 40)).is_empty());
        g.stop_fling();

        g.down(1, (5.0, 5.0), at(t0, 1000));
        assert!(g.tick(at(t0, 1600)).is_empty());
        assert_eq!(g.tick(at(t0, 1601)), vec![Action::Haptic]);
        assert_eq!(
            g.moved(1, (45.0, 5.0), at(t0, 1700)),
            vec![Action::MoveTo(5.0, 5.0), PRESS, Action::MoveTo(45.0, 5.0)]
        );
        assert_eq!(g.up(1, at(t0, 1800)).last(), Some(&RELEASE));

        // Held and lifted: a right click.
        g.down(1, (5.0, 5.0), at(t0, 3000));
        g.tick(at(t0, 3600));
        g.tick(at(t0, 3601));
        assert_eq!(g.up(1, at(t0, 3700)).len(), 3);
    }

    /// Scroll by a finger at 1 pixel per millisecond and lift it.
    fn flick(g: &mut Gestures, t0: Instant, rest: u64) -> Instant {
        g.down(1, (50.0, 0.0), t0);
        for i in 1..=10u64 {
            g.moved(1, (50.0, i as f32 * 20.0), at(t0, i * 20));
        }
        let up = at(t0, 200 + rest);
        g.up(1, up);
        up
    }

    #[test]
    fn a_flick_scrolls_on_and_a_touch_stops_it() {
        let t0 = Instant::now();
        let mut g = Gestures::new(12.0, Scheme::Scroll);
        let up = flick(&mut g, t0, 0);
        let mut total = 0.0;
        let mut last = f32::MAX;
        let mut t = up;
        while let Some(due) = g.deadline() {
            t = due;
            for a in g.tick(t) {
                let Action::Scroll(x, y) = a else {
                    panic!("{a:?}");
                };
                assert_eq!(x, 0.0);
                assert!(y > 0.0 && y <= last, "slows down: {y} after {last}");
                last = y;
                total += y;
            }
        }
        // All of it: speed times the time constant.
        assert!((250.0..330.0).contains(&total), "{total}");
        assert!(t.duration_since(up) < Duration::from_secs(3));

        // A tap stops it without clicking, even held.
        flick(&mut g, at(t0, 10_000), 0);
        assert!(g.deadline().is_some());
        g.down(1, (0.0, 0.0), at(t0, 10_300));
        assert_eq!(g.deadline(), None);
        assert!(g.tick(at(t0, 11_000)).is_empty());
        assert!(g.up(1, at(t0, 11_010)).is_empty());
        // The next one clicks.
        g.down(1, (0.0, 0.0), at(t0, 12_000));
        assert_eq!(g.up(1, at(t0, 12_010)).len(), 3);

        // A finger that rested first does not flick.
        flick(&mut g, at(t0, 20_000), 200);
        assert_eq!(g.deadline(), None);
    }

    #[test]
    fn with_a_button_held_the_touchpad_only_moves() {
        let t0 = Instant::now();
        let mut g = Gestures::new(12.0, Scheme::Touchpad);
        g.set_steady(true);
        g.down(1, (0.0, 0.0), t0);
        // Neither a long press nor a tap, and no slop.
        assert_eq!(g.deadline(), None);
        assert!(g.tick(at(t0, 900)).is_empty());
        assert!(is_move(&g.moved(1, (2.0, 0.0), at(t0, 910)), (2.0, 0.0)));
        assert!(g.up(1, at(t0, 950)).is_empty());
        g.set_steady(false);
        g.down(1, (0.0, 0.0), at(t0, 2000));
        assert_eq!(g.up(1, at(t0, 2050)), vec![PRESS]);
    }

    #[test]
    fn two_finger_flicks() {
        let t0 = Instant::now();
        for scheme in [Scheme::Direct, Scheme::Touchpad] {
            let mut g = Gestures::new(12.0, scheme);
            g.down(1, (0.0, 0.0), t0);
            g.down(2, (100.0, 0.0), t0);
            for i in 1..=10u64 {
                g.moved(1, (0.0, i as f32 * 20.0), at(t0, i * 20));
                g.moved(2, (100.0, i as f32 * 20.0), at(t0, i * 20));
            }
            g.up(1, at(t0, 205));
            g.up(2, at(t0, 210));
            let a = g.tick(at(t0, 221));
            match (scheme, &a[..]) {
                (Scheme::Touchpad, [Action::Scroll(_, y)]) => assert!(*y > 5.0),
                // Pans when zoomed in.
                (_, [Action::Pinch { moved, scale, .. }]) => {
                    assert!(moved.1 > 5.0 && *scale == 1.0);
                }
                _ => panic!("{a:?}"),
            }
        }
    }

    #[test]
    fn view_follows_the_pointer() {
        let fit = Viewport {
            x: 0.0,
            y: 0.0,
            w: 1000.0,
            h: 500.0,
        };
        let window = (1000.0, 500.0);
        let mut v = View {
            zoom: 2.0,
            offset: (0.0, 0.0),
        };
        let before = v;
        v.reveal(fit, window, (0.5, 0.5));
        assert_eq!(v, before);
        // Near the right edge of the window: just inside the margin.
        v.reveal(fit, window, (0.8, 0.5));
        let r = v.apply(fit, window);
        assert!((r.x + 0.8 * r.w - 850.0).abs() < 0.01, "{r:?}");
        // The picture's corner: no further than its edges.
        v.reveal(fit, window, (1.0, 1.0));
        let r = v.apply(fit, window);
        assert_eq!((r.x, r.y), (-1000.0, -500.0));
        // Nothing to pan when it all fits.
        let mut v = View::default();
        v.reveal(fit, window, (0.0, 0.0));
        assert_eq!(v.apply(fit, window), fit);
    }

    #[test]
    fn view_zooms_about_the_fingers_and_stays_on_screen() {
        let fit = Viewport {
            x: 0.0,
            y: 300.0,
            w: 1000.0,
            h: 500.0,
        };
        let window = (1000.0, 1100.0);
        let mut v = View::default();
        assert_eq!(v.apply(fit, window), fit);
        // Zoom 2x about a point on the picture: that point stays put.
        v.pinch(fit, window, (250.0, 425.0), (0.0, 0.0), 2.0);
        let r = v.apply(fit, window);
        assert_eq!((r.w, r.h), (2000.0, 1000.0));
        assert!((r.x - -250.0).abs() < 0.01, "{r:?}");
        // Taller than before but not than the window: centred vertically.
        assert!((r.y - 50.0).abs() < 0.01, "{r:?}");
        // Panning past the edge stops there and reports the rest.
        let rest = v.pinch(fit, window, (500.0, 500.0), (1000.0, 0.0), 1.0);
        assert_eq!(v.apply(fit, window).x, 0.0);
        assert!((rest.0 - 750.0).abs() < 0.01, "{rest:?}");
        // Zooming out never goes below fitting.
        v.pinch(fit, window, (500.0, 500.0), (0.0, 0.0), 0.1);
        assert_eq!(v.apply(fit, window), fit);
        assert!(!v.zoomed());
    }
}
