//! A synthetic source for developing and testing without a real desktop:
//! an animated pattern that also draws the input it receives (pointer,
//! clicks, keys). F9 toggles a "game has captured the mouse" state. There
//! are two displays side by side, and as many virtual ones as asked for;
//! each has its own colour.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use oriel_proto::{CursorShape, DisplayInfo, keys};

use super::{Capturer, Geometry, Target, TestState};
use crate::cursor::{self, CursorPos};

pub const WIDTH: u32 = 1920;
pub const HEIGHT: u32 = 1080;
const FPS: u32 = 60;
const DISPLAYS: u32 = 2;
/// Where the virtual displays start on the made-up desktop, and how far
/// apart they are.
const VIRTUAL_LEFT: i32 = 100_000;
const VIRTUAL_STEP: i32 = 20_000;

#[derive(Debug, Default)]
pub struct State {
    /// On the desktop, with every display on it.
    pub mouse: (i32, i32),
    /// The display the mouse is on.
    pub over: Geometry,
    pub buttons: u8,
    pub keys_down: Vec<u16>,
    pub captured: bool,
    pub wheel: i32,
    pub input_events: u64,
}

impl State {
    /// `on` is the display a position is on.
    pub fn apply(&mut self, event: oriel_proto::InputEvent, on: Geometry) {
        use oriel_proto::InputEvent::*;
        self.input_events += 1;
        tracing::debug!(?event, "input");
        match event {
            MouseMove { x, y, .. } => {
                self.over = on;
                self.move_to(on.left + x, on.top + y);
            }
            MouseMotion { dx, dy } => {
                if self.over.width == 0 {
                    self.over = on;
                }
                self.move_to(self.mouse.0 + dx, self.mouse.1 + dy);
            }
            MouseButton { button, down } => {
                let bit = 1 << button as u8;
                if down {
                    self.buttons |= bit
                } else {
                    self.buttons &= !bit
                }
            }
            MouseWheel { dy, .. } => self.wheel += dy,
            Key { usage, down } => {
                if down && !self.keys_down.contains(&usage) {
                    self.keys_down.push(usage);
                    if usage == keys::F1 + 8 {
                        // F9
                        self.captured = !self.captured;
                    }
                } else if !down {
                    self.keys_down.retain(|k| *k != usage);
                }
            }
            ReleaseAll => {
                self.buttons = 0;
                self.keys_down.clear();
            }
            SecureAttention => {}
            Text { text } => tracing::info!(text, "typed"),
            KeysHeld { .. } => {}
        }
    }

    /// The mouse is on this display (on the first until it has moved).
    fn is_over(&self, display: Geometry) -> bool {
        if self.over.width == 0 {
            display.left == 0
        } else {
            self.over.left == display.left
        }
    }

    fn move_to(&mut self, x: i32, y: i32) {
        let clamp = |v: i32, from: i32, size: u32| v.clamp(from, from + size.max(1) as i32 - 1);
        self.mouse = (
            clamp(x, self.over.left, self.over.width),
            clamp(y, self.over.top, self.over.height),
        );
    }
}

pub fn displays() -> Vec<DisplayInfo> {
    (0..DISPLAYS)
        .map(|id| DisplayInfo {
            id,
            name: if id == 0 {
                "Test pattern".into()
            } else {
                format!("Test pattern {}", id + 1)
            },
            width: WIDTH,
            height: HEIGHT,
            refresh_hz: FPS,
            primary: id == 0,
            modes: Vec::new(),
        })
        .collect()
}

pub struct TestPattern {
    state: TestState,
    geometry: Geometry,
    /// Blue level, different on each display.
    tint: u32,
    pixels: Vec<u32>,
    start: Instant,
    next: Instant,
    shape_sent: bool,
}

impl TestPattern {
    pub fn new(target: Target, state: TestState) -> Result<Self> {
        let (left, width, height, index) = match target {
            Target::Display(id) => {
                let id = id.unwrap_or(0);
                if id >= DISPLAYS {
                    bail!("no display {id}");
                }
                ((id * WIDTH) as i32, WIDTH, HEIGHT, id)
            }
            Target::Virtual(mode, number) => (
                VIRTUAL_LEFT + number as i32 * VIRTUAL_STEP,
                mode.width.clamp(64, 8192),
                mode.height.clamp(64, 8192),
                DISPLAYS + number,
            ),
        };
        Ok(Self {
            state,
            geometry: Geometry {
                left,
                top: 0,
                width,
                height,
                session: 0,
            },
            tint: [0x60, 0xe0, 0x00, 0xa0, 0x30, 0xc0][index as usize % 6],
            pixels: vec![0; (width * height) as usize],
            start: Instant::now(),
            next: Instant::now(),
            shape_sent: false,
        })
    }

    fn render(&mut self) {
        let t = self.start.elapsed().as_secs_f32();
        let s = self.state.lock();
        let (w, h) = (self.geometry.width as usize, self.geometry.height as usize);
        let shift = (t * 120.0) as usize;
        for y in 0..h {
            let row = &mut self.pixels[y * w..(y + 1) * w];
            let g = (y * 255 / h) as u32;
            for (x, px) in row.iter_mut().enumerate() {
                let r = (((x + shift) % w) * 255 / w) as u32;
                let grid = if x % 120 == 0 || y % 120 == 0 {
                    0x40
                } else {
                    0
                };
                *px = 0xFF00_0000
                    | ((r + grid).min(255) << 16)
                    | ((g + grid).min(255) << 8)
                    | self.tint;
            }
        }
        // A bar sweeping once per second makes dropped frames visible.
        let bar_x = ((t.fract()) * w as f32) as usize;
        fill(
            &mut self.pixels,
            w,
            bar_x.saturating_sub(8),
            0,
            16,
            h,
            0xFFFF_FFFF,
        );
        // Pressed keys light up a row of squares.
        for (i, _) in s.keys_down.iter().enumerate() {
            fill(&mut self.pixels, w, 40 + i * 50, 40, 40, 40, 0xFFFF_D000);
        }
        // Buttons: left/right/middle squares.
        for b in 0..3 {
            let color = if s.buttons & (1 << b) != 0 {
                0xFF00_FF00
            } else {
                0xFF30_3030
            };
            fill(&mut self.pixels, w, 40 + b * 50, 100, 40, 40, color);
        }
        if s.captured {
            fill(&mut self.pixels, w, 40, 160, 190, 20, 0xFFFF_0000);
        }
        // Crosshair where the host thinks the pointer is.
        if !s.is_over(self.geometry) {
            return;
        }
        let (mx, my) = (
            (s.mouse.0 - self.geometry.left) as usize,
            (s.mouse.1 - self.geometry.top) as usize,
        );
        fill(
            &mut self.pixels,
            w,
            mx.saturating_sub(20),
            my,
            41,
            1,
            0xFFFF_00FF,
        );
        fill(
            &mut self.pixels,
            w,
            mx,
            my.saturating_sub(20),
            1,
            41,
            0xFFFF_00FF,
        );
    }
}

fn fill(px: &mut [u32], fw: usize, x: usize, y: usize, w: usize, h: usize, color: u32) {
    let fh = px.len() / fw;
    for row in y.min(fh)..(y + h).min(fh) {
        let start = row * fw + x.min(fw);
        let end = row * fw + (x + w).min(fw);
        px[start..end].fill(color);
    }
}

impl Capturer for TestPattern {
    fn size(&self) -> (u32, u32) {
        (self.geometry.width, self.geometry.height)
    }

    fn geometry(&self) -> Geometry {
        self.geometry
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<bool> {
        let now = Instant::now();
        if self.next > now {
            let wait = self.next - now;
            if wait > timeout {
                std::thread::sleep(timeout);
                return Ok(false);
            }
            std::thread::sleep(wait);
        }
        self.next = self.next.max(now - Duration::from_secs(1)) + Duration::from_secs(1) / FPS;
        self.render();
        Ok(true)
    }

    fn cpu_frame(&mut self) -> Result<(&[u8], usize)> {
        let bytes = unsafe {
            std::slice::from_raw_parts(self.pixels.as_ptr() as *const u8, self.pixels.len() * 4)
        };
        Ok((bytes, self.geometry.width as usize * 4))
    }

    fn cursor(&mut self) -> CursorPos {
        let s = self.state.lock();
        CursorPos {
            visible: !s.captured && s.is_over(self.geometry),
            captured: s.captured,
            x: s.mouse.0 - self.geometry.left,
            y: s.mouse.1 - self.geometry.top,
        }
    }

    fn cursor_shape(&mut self) -> Option<CursorShape> {
        if self.shape_sent {
            return None;
        }
        self.shape_sent = true;
        Some(cursor::arrow())
    }
}
