//! What input does. The pointer lives here and moves at once; the host is
//! told where it is. Everything but this module's results goes through
//! [`Desk::motion`] and its siblings, from the input thread (keyboard and
//! mouse) or the frame loop (controllers).

use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use glam::{Vec2, Vec3};
use oriel_proto::{CursorState, InputEvent, MouseButton, SurfaceId, keys};

use crate::layout::{self, MAX_DISTANCE, MAX_WIDTH, MIN_DISTANCE, MIN_WIDTH, Placement, Screen};

/// How long the pointer stays visible after moving, whatever the host says:
/// its word about the screen just entered is still on the way.
const SHOW_AFTER_MOVE: Duration = Duration::from_millis(400);

/// The menu's size in egui points.
pub const MENU: Vec2 = Vec2::new(760.0, 640.0);

/// What a key combination or the menu asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Menu,
    Recentre,
    Passthrough,
    /// Put the screens back in a row.
    Row,
    AddScreen,
    /// Remove the screen the pointer is on.
    RemoveScreen,
    Disconnect,
    /// Screens were moved.
    Moved,
}

/// The shortcuts, all with Ctrl+Alt+Shift: key, command, and what the help
/// says.
pub const SHORTCUTS: [(u16, &str, Command, &str); 7] = [
    (keys::A + 12, "M", Command::Menu, "Menu"),
    (
        keys::A + 2,
        "C",
        Command::Recentre,
        "Centre the screens on where you look",
    ),
    (
        keys::A + 15,
        "P",
        Command::Passthrough,
        "Show or hide the room",
    ),
    (
        keys::A + 11,
        "L",
        Command::Row,
        "Line the screens up in a row",
    ),
    (keys::A + 13, "N", Command::AddScreen, "Add a screen"),
    (
        keys::A + 22,
        "W",
        Command::RemoveScreen,
        "Remove the screen under the pointer",
    ),
    (keys::A + 16, "Q", Command::Disconnect, "Disconnect"),
];

/// What came of an input.
#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    /// For the host.
    Host(InputEvent),
    Command(Command),
}

#[derive(Debug, Clone)]
pub struct Panel {
    pub surface: SurfaceId,
    pub screen: Screen,
    /// The host's cursor, if it is on this display.
    pub cursor: Option<CursorState>,
}

pub struct Desk {
    pub panels: Vec<Panel>,
    /// The panel the pointer is on, and where (pixels).
    on: usize,
    at: Vec2,
    moved: Option<Instant>,
    /// Multiplier for mouse movement.
    pub speed: f32,
    /// Multiplier for the wheel.
    pub scroll: f32,
    /// The pointer on the menu (points), while it is open.
    menu: Option<Vec2>,
    /// For the menu.
    pub ui_events: Vec<egui::Event>,
    keys: BTreeSet<u16>,
    buttons: Vec<MouseButton>,
    /// Ctrl+Alt+Shift is held: the mouse moves screens.
    arranging: bool,
    /// What the mouse does with the screen under the pointer.
    grab: Option<Grab>,
    /// Keys whose release the host must not see, as it did not see the
    /// press.
    swallowed: BTreeSet<u16>,
    last_motion: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Grab {
    Move,
    Resize,
    /// By a controller: the screen keeps this many degrees to the ray.
    Ray(Vec2),
}

impl Default for Desk {
    fn default() -> Self {
        Self {
            panels: Vec::new(),
            on: 0,
            at: Vec2::ZERO,
            moved: None,
            speed: 1.0,
            scroll: 1.0,
            menu: None,
            ui_events: Vec::new(),
            keys: BTreeSet::new(),
            buttons: Vec::new(),
            arranging: false,
            grab: None,
            swallowed: BTreeSet::new(),
            last_motion: None,
        }
    }
}

/// Where the pointer is to be drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pointer {
    Hidden,
    /// On a panel (index, pixels).
    Panel(usize, Vec2),
    /// On the menu (points).
    Menu(Vec2),
}

impl Desk {
    pub fn pointer(&self) -> Pointer {
        if let Some(at) = self.menu {
            return Pointer::Menu(at);
        }
        let Some(panel) = self.panels.get(self.on) else {
            return Pointer::Hidden;
        };
        let recent = self.moved.is_some_and(|t| t.elapsed() < SHOW_AFTER_MOVE);
        let hidden = self.captured() || panel.cursor.is_some_and(|c| !c.visible) && !recent;
        if hidden && !self.arranging {
            return Pointer::Hidden;
        }
        Pointer::Panel(self.on, self.at)
    }

    /// The panel the pointer is on.
    pub fn current(&self) -> Option<usize> {
        (self.on < self.panels.len()).then_some(self.on)
    }

    pub fn arranging(&self) -> bool {
        self.arranging || self.grab.is_some()
    }

    pub fn menu_open(&self) -> bool {
        self.menu.is_some()
    }

    /// When the mouse last moved.
    pub fn mouse_used(&self) -> Option<Instant> {
        self.last_motion
    }

    pub fn keys_down(&self) -> Vec<u16> {
        self.keys.iter().copied().collect()
    }

    /// A program on the host has taken the mouse.
    fn captured(&self) -> bool {
        self.panels
            .iter()
            .any(|p| p.cursor.is_some_and(|c| c.captured))
    }

    pub fn open_menu(&mut self, open: bool) -> Vec<Out> {
        if open == self.menu.is_some() {
            return Vec::new();
        }
        self.menu = open.then_some(MENU / 2.0);
        self.grab = None;
        self.arranging = false;
        self.ui_events.clear();
        if open {
            self.ui_events
                .push(egui::Event::PointerMoved(pos(MENU / 2.0)));
            self.release()
        } else {
            Vec::new()
        }
    }

    /// Let go of everything on the host.
    fn release(&mut self) -> Vec<Out> {
        let had = !self.keys.is_empty() || !self.buttons.is_empty();
        self.swallowed.append(&mut self.keys);
        self.buttons.clear();
        if had {
            vec![Out::Host(InputEvent::ReleaseAll)]
        } else {
            Vec::new()
        }
    }

    /// The headset shows something else, or devices went away.
    pub fn reset(&mut self) -> Vec<Out> {
        let out = self.release();
        self.swallowed.clear();
        self.arranging = false;
        self.grab = None;
        out
    }

    pub fn add(&mut self, panel: Panel) {
        self.panels.push(panel);
        if self.panels.len() == 1 {
            self.on = 0;
            self.at = Vec2::new(
                self.panels[0].screen.pixels.0 as f32,
                self.panels[0].screen.pixels.1 as f32,
            ) / 2.0;
        }
    }

    pub fn remove(&mut self, surface: SurfaceId) {
        let Some(i) = self.panels.iter().position(|p| p.surface == surface) else {
            return;
        };
        self.panels.remove(i);
        self.grab = None;
        if self.on == i {
            self.on = 0;
            self.at = Vec2::ZERO;
        } else if self.on > i {
            self.on -= 1;
        }
        if let Some(p) = self.panels.get(self.on) {
            self.at = p.screen.clamp(self.at);
        }
    }

    pub fn clear(&mut self) {
        self.panels.clear();
        self.keys.clear();
        self.buttons.clear();
        self.swallowed.clear();
        self.grab = None;
        self.on = 0;
    }

    pub fn panel_mut(&mut self, surface: SurfaceId) -> Option<&mut Panel> {
        self.panels.iter_mut().find(|p| p.surface == surface)
    }

    /// The host started showing `pixels` there.
    pub fn resized(&mut self, surface: SurfaceId, pixels: (u32, u32)) {
        let Some(i) = self.panels.iter().position(|p| p.surface == surface) else {
            return;
        };
        let screen = &mut self.panels[i].screen;
        let old = screen.pixels;
        screen.pixels = pixels;
        if i == self.on && old != pixels {
            self.at *= Vec2::new(
                pixels.0 as f32 / old.0.max(1) as f32,
                pixels.1 as f32 / old.1.max(1) as f32,
            );
            self.at = self.panels[i].screen.clamp(self.at);
        }
    }

    pub fn set_row(&mut self) {
        let row = layout::row(self.panels.len());
        for (panel, placement) in self.panels.iter_mut().zip(row) {
            panel.screen.placement = placement;
        }
    }

    pub fn placements(&self) -> Vec<Placement> {
        self.panels.iter().map(|p| p.screen.placement).collect()
    }

    fn move_event(&self) -> Out {
        let panel = &self.panels[self.on];
        let at = panel.screen.clamp(self.at);
        Out::Host(InputEvent::MouseMove {
            surface: panel.surface,
            x: at.x as i32,
            y: at.y as i32,
        })
    }

    /// The mouse moved by this many counts.
    pub fn motion(&mut self, dx: i32, dy: i32) -> Vec<Out> {
        let counts = Vec2::new(dx as f32, dy as f32);
        let now = Instant::now();
        let since = self
            .last_motion
            .replace(now)
            .map_or(0.02, |t| now.duration_since(t).as_secs_f32())
            .clamp(0.001, 0.02);
        if let Some(at) = &mut self.menu {
            *at = (*at + counts * self.speed * 0.6).clamp(Vec2::ZERO, MENU - 1.0);
            let moved = egui::Event::PointerMoved(pos(*at));
            self.ui_events.push(moved);
            return Vec::new();
        }
        if self.panels.is_empty() {
            return Vec::new();
        }
        self.on = self.on.min(self.panels.len() - 1);
        self.moved = Some(now);
        let placement = &mut self.panels[self.on].screen.placement;
        match self.grab {
            Some(Grab::Move) => {
                let step = counts * self.speed * 0.04;
                placement.yaw = layout::wrap(placement.yaw + step.x);
                placement.pitch = (placement.pitch - step.y).clamp(-80.0, 80.0);
                return Vec::new();
            }
            Some(Grab::Resize) => {
                placement.width = (placement.width * ((counts.x - counts.y) * 0.0015).exp())
                    .clamp(MIN_WIDTH, MAX_WIDTH);
                return Vec::new();
            }
            Some(Grab::Ray(_)) | None => {}
        }
        if self.captured() && !self.arranging {
            return vec![Out::Host(InputEvent::MouseMotion { dx, dy })];
        }
        // The same hand movement is the same angle on every screen, however
        // many pixels it has there; fast movements go further.
        let screen = &self.panels[self.on].screen;
        let per_pixel = (screen.scale() / screen.placement.distance).to_degrees();
        let rate = counts.length() / since / 1000.0;
        let step = counts * self.speed * 0.022 * (0.7 + 0.25 * rate).min(2.5);
        let screens: Vec<Screen> = self.panels.iter().map(|p| p.screen).collect();
        (self.on, self.at) = layout::travel(&screens, self.on, self.at + step / per_pixel);
        if self.arranging {
            return Vec::new();
        }
        vec![self.move_event()]
    }

    pub fn button(&mut self, button: MouseButton, down: bool) -> Vec<Out> {
        if let Some(at) = self.menu {
            let button = match button {
                MouseButton::Left => egui::PointerButton::Primary,
                MouseButton::Right => egui::PointerButton::Secondary,
                MouseButton::Middle => egui::PointerButton::Middle,
                _ => return Vec::new(),
            };
            self.ui_events.push(egui::Event::PointerButton {
                pos: pos(at),
                button,
                pressed: down,
                modifiers: self.modifiers(),
            });
            return Vec::new();
        }
        if self.panels.is_empty() {
            return Vec::new();
        }
        if self.arranging && down {
            self.grab = match button {
                MouseButton::Left => Some(Grab::Move),
                MouseButton::Right => Some(Grab::Resize),
                _ => None,
            };
            return Vec::new();
        }
        if !down && self.grab.take().is_some() {
            return vec![Out::Command(Command::Moved)];
        }
        if down {
            if !self.buttons.contains(&button) {
                self.buttons.push(button);
            }
        } else {
            let before = self.buttons.len();
            self.buttons.retain(|b| *b != button);
            // Pressed elsewhere (on the menu, or before it opened).
            if self.buttons.len() == before {
                return Vec::new();
            }
        }
        vec![Out::Host(InputEvent::MouseButton { button, down })]
    }

    /// Wheel movement in 1/120 of a notch, up and right positive.
    pub fn wheel(&mut self, dx: i32, dy: i32) -> Vec<Out> {
        if self.menu.is_some() {
            self.ui_events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(dx as f32, dy as f32) / 120.0,
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: self.modifiers(),
            });
            return Vec::new();
        }
        if self.arranging() {
            if let Some(panel) = self.panels.get_mut(self.on) {
                let p = &mut panel.screen.placement;
                p.distance = (p.distance * (dy as f32 / 120.0 * 0.06).exp())
                    .clamp(MIN_DISTANCE, MAX_DISTANCE);
                return vec![Out::Command(Command::Moved)];
            }
            return Vec::new();
        }
        if self.panels.is_empty() {
            return Vec::new();
        }
        let scaled = |v: i32| (v as f32 * self.scroll).round() as i32;
        vec![Out::Host(InputEvent::MouseWheel {
            dx: scaled(dx),
            dy: scaled(dy),
        })]
    }

    fn holds(&self, keys: &[u16]) -> bool {
        keys.iter()
            .any(|k| self.keys.contains(k) || self.swallowed.contains(k))
    }

    fn modifiers(&self) -> egui::Modifiers {
        let ctrl = self.holds(&[keys::CONTROL_LEFT, keys::CONTROL_RIGHT]);
        egui::Modifiers {
            alt: self.holds(&[keys::ALT_LEFT, keys::ALT_RIGHT]),
            ctrl,
            shift: self.holds(&[keys::SHIFT_LEFT, keys::SHIFT_RIGHT]),
            mac_cmd: false,
            command: ctrl,
        }
    }

    /// A key, by its USB HID usage.
    pub fn key(&mut self, usage: u16, down: bool) -> Vec<Out> {
        let mut out = Vec::new();
        // The host has seen it go down.
        let mut known = false;
        if down {
            self.keys.insert(usage);
        } else {
            self.swallowed.remove(&usage);
            known = self.keys.remove(&usage);
        }
        let m = self.modifiers();
        let chord = m.ctrl && m.alt && m.shift;
        if down
            && chord
            && let Some((_, _, command, _)) = SHORTCUTS.iter().find(|(k, ..)| *k == usage)
        {
            self.keys.remove(&usage);
            self.swallowed.insert(usage);
            out.extend(self.release());
            if self.grab.take().is_some() {
                out.push(Out::Command(Command::Moved));
            }
            out.push(Out::Command(*command));
            return out;
        }
        if self.menu.is_some() {
            self.keys.remove(&usage);
            self.ui_events.push(egui::Event::ModifiersChanged(m));
            if down {
                // For the modifiers.
                self.swallowed.insert(usage);
                if usage == keys::ESCAPE {
                    out.push(Out::Command(Command::Menu));
                    return out;
                }
                if let Some(text) = typed(usage, m.shift).filter(|_| !m.ctrl && !m.alt) {
                    self.ui_events.push(egui::Event::Text(text.to_string()));
                }
            }
            if let Some(key) = egui_key(usage) {
                self.ui_events.push(egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: down,
                    repeat: false,
                    modifiers: m,
                });
            }
            return out;
        }
        if chord && !self.arranging && !self.panels.is_empty() {
            // The host saw the first two go down.
            out.extend(self.release());
            self.arranging = true;
            return out;
        }
        if self.arranging {
            if !chord {
                self.arranging = false;
                if self.grab.take().is_some() {
                    out.push(Out::Command(Command::Moved));
                }
            }
            if down {
                self.keys.remove(&usage);
                self.swallowed.insert(usage);
            }
            return out;
        }
        if (down || known) && !self.panels.is_empty() {
            out.push(Out::Host(InputEvent::Key { usage, down }));
        }
        out
    }

    /// A controller points from `origin` (in the screens' space).
    pub fn ray(&mut self, origin: Vec3, direction: Vec3) -> Vec<Out> {
        if self.panels.is_empty() || self.menu.is_some() {
            return Vec::new();
        }
        if let Some(Grab::Ray(offset)) = self.grab {
            let p = &mut self.panels[self.on].screen.placement;
            let (yaw, pitch) = layout::angles(direction);
            p.yaw = layout::wrap(yaw + offset.x);
            p.pitch = (pitch + offset.y).clamp(-80.0, 80.0);
            return Vec::new();
        }
        let hit = self
            .panels
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.screen.hit(origin, direction).map(|(px, d)| (i, px, d)))
            .min_by(|a, b| a.2.total_cmp(&b.2));
        let Some((on, at, _)) = hit else {
            return Vec::new();
        };
        self.moved = Some(Instant::now());
        (self.on, self.at) = (on, at);
        vec![self.move_event()]
    }

    /// The controller's ray hits the menu there (points).
    pub fn menu_ray(&mut self, at: Vec2) {
        if let Some(m) = &mut self.menu {
            *m = at.clamp(Vec2::ZERO, MENU - 1.0);
            let moved = egui::Event::PointerMoved(pos(*m));
            self.ui_events.push(moved);
        }
    }

    /// The controller takes hold of the screen it points at, or lets go.
    pub fn ray_grab(&mut self, direction: Vec3, hold: bool) -> Vec<Out> {
        if !hold {
            return match self.grab {
                Some(Grab::Ray(_)) => {
                    self.grab = None;
                    vec![Out::Command(Command::Moved)]
                }
                _ => Vec::new(),
            };
        }
        if let (None, Some(panel)) = (self.grab, self.panels.get(self.on))
            && self.menu.is_none()
        {
            let (yaw, pitch) = layout::angles(direction);
            let p = panel.screen.placement;
            self.grab = Some(Grab::Ray(Vec2::new(
                layout::wrap(p.yaw - yaw),
                p.pitch - pitch,
            )));
        }
        Vec::new()
    }
}

fn pos(v: Vec2) -> egui::Pos2 {
    egui::pos2(v.x, v.y)
}

/// The character a key types in the menu, on a US keyboard: enough for
/// addresses and PINs.
fn typed(usage: u16, shift: bool) -> Option<char> {
    let c = match usage {
        keys::A..=keys::Z => (b'a' + (usage - keys::A) as u8) as char,
        keys::DIGIT0 => '0',
        keys::DIGIT1..=keys::DIGIT0 => (b'1' + (usage - keys::DIGIT1) as u8) as char,
        keys::NUMPAD0 => '0',
        keys::NUMPAD1..=keys::NUMPAD9 => (b'1' + (usage - keys::NUMPAD1) as u8) as char,
        keys::NUMPAD_DECIMAL | keys::PERIOD => '.',
        keys::SEMICOLON => ':',
        keys::MINUS if shift => '_',
        keys::MINUS | keys::NUMPAD_SUBTRACT => '-',
        keys::SPACE => ' ',
        keys::BRACKET_LEFT => '[',
        keys::BRACKET_RIGHT => ']',
        _ => return None,
    };
    Some(if shift { c.to_ascii_uppercase() } else { c })
}

fn egui_key(usage: u16) -> Option<egui::Key> {
    use egui::Key;
    Some(match usage {
        keys::ENTER | keys::NUMPAD_ENTER => Key::Enter,
        keys::TAB => Key::Tab,
        keys::BACKSPACE => Key::Backspace,
        keys::DELETE => Key::Delete,
        keys::HOME => Key::Home,
        keys::END => Key::End,
        keys::ARROW_LEFT => Key::ArrowLeft,
        keys::ARROW_RIGHT => Key::ArrowRight,
        keys::ARROW_UP => Key::ArrowUp,
        keys::ARROW_DOWN => Key::ArrowDown,
        keys::SPACE => Key::Space,
        keys::A => Key::A,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: u16 = keys::A + 12;

    fn desk(count: usize) -> Desk {
        let mut desk = Desk::default();
        for (i, placement) in layout::row(count).into_iter().enumerate() {
            desk.add(Panel {
                surface: i as u32 + 1,
                screen: Screen {
                    placement,
                    pixels: (1920, 1080),
                },
                cursor: None,
            });
        }
        desk
    }

    fn chord(desk: &mut Desk, down: bool) -> Vec<Out> {
        [keys::CONTROL_LEFT, keys::ALT_LEFT, keys::SHIFT_LEFT]
            .into_iter()
            .flat_map(|k| desk.key(k, down))
            .collect()
    }

    fn key(usage: u16, down: bool) -> Out {
        Out::Host(InputEvent::Key { usage, down })
    }

    #[test]
    fn the_mouse_goes_across_the_screens() {
        let mut d = desk(2);
        let mut surfaces = BTreeSet::new();
        let mut last = None;
        for _ in 0..2000 {
            for out in d.motion(8, 0) {
                if let Out::Host(InputEvent::MouseMove { surface, x, y }) = out {
                    assert!((0..1920).contains(&x) && (0..1080).contains(&y));
                    surfaces.insert(surface);
                    last = Some((surface, x));
                }
            }
        }
        assert_eq!(surfaces, BTreeSet::from([1, 2]));
        assert_eq!(last, Some((2, 1919)));
        assert!(matches!(d.pointer(), Pointer::Panel(1, _)));
    }

    #[test]
    fn keys_and_buttons_go_to_the_host() {
        let mut d = desk(1);
        assert_eq!(d.key(keys::A, true), [key(keys::A, true)]);
        assert_eq!(d.keys_down(), [keys::A]);
        assert_eq!(d.key(keys::A, false), [key(keys::A, false)]);
        assert_eq!(d.button(MouseButton::Left, true).len(), 1);
        assert_eq!(d.button(MouseButton::Left, false).len(), 1);
        assert_eq!(d.wheel(0, 120).len(), 1);
        // A release without its press.
        assert_eq!(d.key(keys::A, false), []);
        assert_eq!(d.button(MouseButton::Left, false), []);
    }

    #[test]
    fn the_menu_shortcut_leaves_nothing_pressed() {
        let mut d = desk(1);
        let before = chord(&mut d, true);
        assert_eq!(
            before,
            [
                key(keys::CONTROL_LEFT, true),
                key(keys::ALT_LEFT, true),
                Out::Host(InputEvent::ReleaseAll)
            ]
        );
        assert_eq!(d.key(M, true), [Out::Command(Command::Menu)]);
        assert_eq!(d.open_menu(true), []);
        // Nothing of what follows reaches the host.
        assert_eq!(d.key(M, false), []);
        assert_eq!(chord(&mut d, false), []);
        d.ui_events.clear();
        assert_eq!(d.key(keys::DIGIT1 + 2, true), []);
        assert_eq!(d.key(keys::DIGIT1 + 2, false), []);
        assert!(d.ui_events.contains(&egui::Event::Text("3".into())));
        assert_eq!(d.motion(5, 5), []);
        assert_eq!(d.button(MouseButton::Left, true), []);
        assert!(matches!(d.pointer(), Pointer::Menu(_)));
        // Closed with the button still down: the release is not for the host.
        d.open_menu(false);
        assert_eq!(d.button(MouseButton::Left, false), []);
        assert_eq!(d.key(keys::A, true), [key(keys::A, true)]);
    }

    #[test]
    fn dragging_moves_a_screen() {
        let mut d = desk(2);
        chord(&mut d, true);
        assert!(d.arranging());
        let before = d.placements();
        // Without a button the pointer moves, but the host is not told.
        assert_eq!(d.motion(10, 0), []);
        assert_eq!(d.placements(), before);
        assert_eq!(d.button(MouseButton::Left, true), []);
        assert_eq!(d.motion(100, -50), []);
        let after = d.placements();
        assert!(after[0].yaw > before[0].yaw && after[0].pitch > before[0].pitch);
        assert_eq!(after[1], before[1]);
        assert_eq!(
            d.button(MouseButton::Left, false),
            [Out::Command(Command::Moved)]
        );
        d.button(MouseButton::Right, true);
        d.motion(100, 0);
        assert!(d.placements()[0].width > before[0].width);
        d.button(MouseButton::Right, false);
        assert_eq!(d.wheel(0, 120), [Out::Command(Command::Moved)]);
        assert!(d.placements()[0].distance > before[0].distance);
        // Letting go ends it, and the host sees no stray releases.
        assert_eq!(chord(&mut d, false), []);
        assert!(!d.arranging());
        assert_eq!(d.motion(1, 0).len(), 1);
    }

    #[test]
    fn letting_go_of_the_keys_drops_the_screen() {
        let mut d = desk(1);
        chord(&mut d, true);
        d.button(MouseButton::Left, true);
        d.motion(50, 0);
        assert_eq!(
            d.key(keys::SHIFT_LEFT, false),
            [Out::Command(Command::Moved)]
        );
        // The button comes up later.
        assert_eq!(d.button(MouseButton::Left, false), []);
    }

    #[test]
    fn games_get_the_movement() {
        let mut d = desk(1);
        d.panels[0].cursor = Some(CursorState {
            surface: 1,
            visible: false,
            captured: true,
            shape: 0,
            x: 0,
            y: 0,
        });
        assert_eq!(
            d.motion(7, -3),
            [Out::Host(InputEvent::MouseMotion { dx: 7, dy: -3 })]
        );
        assert_eq!(d.pointer(), Pointer::Hidden);
    }

    #[test]
    fn a_controller_points_and_carries() {
        let mut d = desk(2);
        let target = d.panels[1].screen.point(Vec2::new(480.0, 270.0));
        let out = d.ray(Vec3::ZERO, target.normalize());
        assert!(
            matches!(out[..], [Out::Host(InputEvent::MouseMove { surface: 2, x, y })]
            if (x - 480).abs() <= 1 && (y - 270).abs() <= 1)
        );
        let before = d.placements()[1];
        d.ray_grab(target.normalize(), true);
        d.ray(
            Vec3::ZERO,
            layout::direction(
                layout::angles(target).0 + 10.0,
                layout::angles(target).1 + 5.0,
            ),
        );
        let after = d.placements()[1];
        assert!((after.yaw - before.yaw - 10.0).abs() < 0.01);
        assert!((after.pitch - before.pitch - 5.0).abs() < 0.01);
        assert_eq!(
            d.ray_grab(Vec3::NEG_Z, false),
            [Out::Command(Command::Moved)]
        );
        // Past everything.
        assert_eq!(d.ray(Vec3::ZERO, Vec3::Y), []);
    }

    #[test]
    fn removing_a_screen_moves_the_pointer_off_it() {
        let mut d = desk(3);
        d.ray(
            Vec3::ZERO,
            d.panels[2].screen.placement.centre().normalize(),
        );
        assert_eq!(d.current(), Some(2));
        d.remove(2);
        assert_eq!(d.current(), Some(1));
        assert_eq!(d.panels[1].surface, 3);
        d.remove(3);
        assert_eq!(d.current(), Some(0));
        d.remove(1);
        assert_eq!(d.current(), None);
        assert_eq!(d.pointer(), Pointer::Hidden);
        assert_eq!(d.motion(1, 1), []);
        assert_eq!(d.key(keys::A, true), []);
    }
}
