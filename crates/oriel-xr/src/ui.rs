//! The menu and messages: egui drawn into pictures for the compositor.

use std::time::{Duration, Instant};

use anyhow::Result;
use egui::{Color32, RichText, vec2};
use glam::Vec2;
use oriel_client::{connection::Reach, theme};
use oriel_proto::{DisplayInfo, MAX_SURFACES, SurfaceId, VirtualMode};

use crate::{
    config::{Config, SIZES, Source},
    desk::{MENU, SHORTCUTS},
    input::Devices,
    quad::{Blitter, Capture, Picture, clear},
    xr::Xr,
};

/// Pixels per point: the menu is seen from close by.
const DENSITY: f32 = 2.0;

/// An egui surface.
pub struct Surface {
    ctx: egui::Context,
    renderer: egui_wgpu::Renderer,
    pub picture: Picture,
    size: Vec2,
    started: Instant,
    redraw_at: Option<Instant>,
}

impl Surface {
    /// `size` in points.
    pub fn new(xr: &Xr, size: Vec2) -> Result<Self> {
        let ctx = egui::Context::default();
        theme::style(&ctx);
        let pixels = (size * DENSITY).as_uvec2();
        Ok(Self {
            ctx,
            renderer: egui_wgpu::Renderer::new(
                &xr.device,
                xr.format,
                egui_wgpu::RendererOptions::default(),
            ),
            picture: Picture::new(xr, (pixels.x, pixels.y), true)?,
            size,
            started: Instant::now(),
            redraw_at: None,
        })
    }

    /// Run the UI if something happened or it is due, and draw it.
    pub fn update(
        &mut self,
        xr: &Xr,
        blitter: &Blitter,
        events: Vec<egui::Event>,
        capture: Option<&mut Option<Capture>>,
        ui: impl FnMut(&mut egui::Ui),
    ) -> Result<()> {
        let due = self.redraw_at.is_none_or(|t| t <= Instant::now());
        if events.is_empty() && !due && capture.is_none() {
            return Ok(());
        }
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                vec2(self.size.x, self.size.y),
            )),
            time: Some(self.started.elapsed().as_secs_f64()),
            events,
            focused: true,
            ..Default::default()
        };
        input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(DENSITY);
        let mut output = self.ctx.run_ui(input, ui);
        // At least a few times a second, for what others change.
        let delay = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map_or(Duration::MAX, |v| v.repaint_delay)
            .min(Duration::from_millis(250));
        self.redraw_at = Some(Instant::now() + delay);
        for (id, deltas) in &output.textures_delta.set {
            for delta in deltas {
                self.renderer
                    .update_texture(&xr.device, &xr.queue, *id, delta);
            }
        }
        let shapes = std::mem::take(&mut output.shapes);
        let primitives = self.ctx.tessellate(shapes, output.pixels_per_point);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: self.picture.size.into(),
            pixels_per_point: output.pixels_per_point,
        };
        let renderer = &mut self.renderer;
        self.picture.draw(xr, blitter, capture, |view, encoder| {
            let buffers =
                renderer.update_buffers(&xr.device, &xr.queue, encoder, &primitives, &screen);
            let mut pass = clear(encoder, view, wgpu::Color::TRANSPARENT).forget_lifetime();
            renderer.render(&mut pass, &primitives, &screen);
            buffers
        })?;
        for id in &output.textures_delta.free {
            self.renderer.free_texture(id);
        }
        output.textures_delta.clear();
        Ok(())
    }
}

/// What the menu shows of the app.
pub struct View<'a> {
    pub hosts: &'a [(String, Option<Reach>)],
    pub connected: Option<Connected<'a>>,
    /// Connecting, or what went wrong.
    pub status: Option<&'a str>,
    pub busy: bool,
    pub devices: &'a Devices,
    pub passthrough: bool,
}

pub struct Connected<'a> {
    pub name: &'a str,
    pub screens: Vec<(SurfaceId, Source, (u32, u32))>,
    pub displays: &'a [DisplayInfo],
    pub virtual_displays: bool,
    /// The host can stream more than one display.
    pub several: bool,
    pub stats: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Close,
    Connect(String),
    Disconnect,
    Quit,
    Pair {
        address: String,
        pin: String,
    },
    Add(Source),
    Remove(SurfaceId),
    Show(SurfaceId, Source),
    Recentre,
    Row,
    /// The settings changed.
    Save,
}

/// What is typed into the menu.
#[derive(Default)]
pub struct Form {
    adding: bool,
    address: String,
    pin: String,
    help: bool,
}

impl Form {
    pub fn paired(&mut self) {
        *self = Self::default();
    }
}

pub fn menu(
    ui: &mut egui::Ui,
    view: &View,
    form: &mut Form,
    config: &mut Config,
    actions: &mut Vec<Action>,
) {
    let frame = theme::dialog_frame().shadow(egui::Shadow::NONE);
    frame.show(ui, |ui| {
        ui.set_min_size(vec2(MENU.x - 42.0, MENU.y - 42.0));
        ui.set_max_width(MENU.x - 42.0);
        let (title, subtitle) = match &view.connected {
            Some(c) => (c.name, Some(c.stats.as_str())),
            None => ("oriel", None),
        };
        if theme::title_bar(ui, title, subtitle) {
            actions.push(if view.connected.is_some() {
                Action::Close
            } else {
                Action::Quit
            });
        }
        if let Some(status) = view.status {
            ui.horizontal(|ui| {
                if view.busy {
                    ui.spinner();
                }
                ui.add(egui::Label::new(RichText::new(status).color(theme::AMBER)).wrap());
            });
        }
        ui.add_space(6.0);
        egui::ScrollArea::vertical()
            .max_height(MENU.y - 190.0)
            .auto_shrink(false)
            .show(ui, |ui| {
                if form.help {
                    help(ui);
                } else if let Some(c) = &view.connected {
                    screens(ui, c, actions);
                    settings(ui, view, config, actions);
                } else {
                    computers(ui, view, form, actions);
                }
            });
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.horizontal(|ui| {
                if view.connected.is_some() {
                    if ui
                        .add(theme::primary_button("Back to the screens"))
                        .clicked()
                    {
                        actions.push(Action::Close);
                    }
                    if ui.add(theme::danger_button("Disconnect")).clicked() {
                        actions.push(Action::Disconnect);
                    }
                }
                if ui
                    .button(if form.help { "Back" } else { "Shortcuts" })
                    .clicked()
                {
                    form.help = !form.help;
                }
                if ui.button("Quit").clicked() {
                    actions.push(Action::Quit);
                }
            });
            ui.add_space(4.0);
            input_devices(ui, view.devices);
        });
    });
}

fn input_devices(ui: &mut egui::Ui, devices: &Devices) {
    let text = match (devices.keyboards.is_empty(), devices.mice.is_empty()) {
        (false, false) => format!(
            "Keyboard: {} · Mouse: {}",
            devices.keyboards.join(", "),
            devices.mice.join(", ")
        ),
        (false, true) => "No mouse found. Pair one in the headset's Bluetooth settings.".into(),
        (true, false) => "No keyboard found. Pair one in the headset's Bluetooth settings.".into(),
        (true, true) if devices.denied => {
            "oriel may not read the keyboard and mouse: your user needs to be in the \"input\" \
             group."
                .into()
        }
        (true, true) => {
            "No keyboard or mouse found. Pair them in the headset's Bluetooth settings.".into()
        }
    };
    theme::note(ui, &text);
}

fn computers(ui: &mut egui::Ui, view: &View, form: &mut Form, actions: &mut Vec<Action>) {
    theme::section_title(ui, "Computers");
    if view.hosts.is_empty() {
        theme::note(
            ui,
            "None yet. On the computer, start oriel, turn on sharing and allow pairing; it \
             shows a PIN.",
        );
    }
    for (name, reach) in view.hosts {
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(12.0, 28.0), egui::Sense::hover());
            let color = match reach {
                Some(Reach::Online) => theme::GREEN,
                Some(Reach::Changed) => theme::AMBER,
                Some(Reach::Offline) => theme::RED,
                None => theme::MUTED,
            };
            ui.painter().circle_filled(rect.center(), 5.0, color);
            let button =
                egui::Button::new(RichText::new(name).size(18.0)).min_size(vec2(320.0, 40.0));
            if ui.add_enabled(!view.busy, button).clicked() {
                actions.push(Action::Connect(name.clone()));
            }
        });
    }
    ui.add_space(10.0);
    if !form.adding {
        if ui.button("Add a computer").clicked() {
            form.adding = true;
        }
        return;
    }
    theme::section_title(ui, "Add a computer");
    egui::Grid::new("pair").num_columns(2).show(ui, |ui| {
        ui.label("Address");
        ui.add(
            egui::TextEdit::singleline(&mut form.address)
                .hint_text("192.0.2.10")
                .desired_width(280.0),
        );
        ui.end_row();
        ui.label("PIN it shows");
        let pin = ui.add(
            egui::TextEdit::singleline(&mut form.pin)
                .hint_text("6 digits")
                .desired_width(120.0),
        );
        ui.end_row();
        let complete = !form.address.trim().is_empty() && form.pin.trim().len() >= 6;
        let enter = pin.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        ui.label("");
        ui.horizontal(|ui| {
            let pair = ui.add_enabled(complete && !view.busy, theme::primary_button("Pair"));
            if pair.clicked() || (enter && complete && !view.busy) {
                actions.push(Action::Pair {
                    address: form.address.trim().into(),
                    pin: form.pin.trim().into(),
                });
            }
            if ui.button("Cancel").clicked() {
                form.adding = false;
            }
        });
        ui.end_row();
    });
}

fn screens(ui: &mut egui::Ui, c: &Connected, actions: &mut Vec<Action>) {
    theme::section_title(ui, "Screens");
    for (surface, source, size) in &c.screens {
        ui.horizontal(|ui| {
            let mut chosen = *source;
            egui::ComboBox::from_id_salt(("screen", surface))
                .width(330.0)
                .selected_text(source_name(*source, c.displays))
                .show_ui(ui, |ui| {
                    for option in options(c, *surface) {
                        ui.selectable_value(&mut chosen, option, source_name(option, c.displays));
                    }
                });
            if chosen != *source {
                actions.push(Action::Show(*surface, chosen));
            }
            if size.0 > 0 {
                ui.label(RichText::new(format!("{}×{}", size.0, size.1)).color(theme::MUTED));
            }
            if *surface != oriel_proto::MAIN_SURFACE && ui.button("Remove").clicked() {
                actions.push(Action::Remove(*surface));
            }
        });
    }
    ui.horizontal(|ui| {
        if !c.several {
            theme::note(
                ui,
                "Update oriel on that computer to show more than one screen.",
            );
        } else if c.screens.len() < MAX_SURFACES as usize {
            egui::ComboBox::from_id_salt("add")
                .width(200.0)
                .selected_text("Add a screen…")
                .show_ui(ui, |ui| {
                    for option in options(c, SurfaceId::MAX) {
                        if ui
                            .selectable_label(false, source_name(option, c.displays))
                            .clicked()
                        {
                            actions.push(Action::Add(option));
                        }
                    }
                });
        }
        if ui.button("Line up").clicked() {
            actions.push(Action::Row);
        }
        if ui.button("Centre here").clicked() {
            actions.push(Action::Recentre);
        }
    });
    theme::note(
        ui,
        "Hold Ctrl+Alt+Shift and drag a screen to move it. With the right button it changes \
         size, and the wheel brings it closer.",
    );
    ui.add_space(10.0);
}

/// What a surface can show: displays no other one shows, and virtual ones.
fn options(c: &Connected, surface: SurfaceId) -> Vec<Source> {
    let primary = c.displays.iter().find(|d| d.primary).map(|d| d.id);
    let taken: Vec<Source> = c
        .screens
        .iter()
        .filter(|(id, ..)| *id != surface)
        .map(|(_, source, _)| *source)
        .collect();
    let mut out: Vec<Source> = c
        .displays
        .iter()
        .map(|d| {
            if Some(d.id) == primary {
                Source::Main
            } else {
                Source::Display(d.id)
            }
        })
        .filter(|s| !taken.contains(s))
        .collect();
    if c.virtual_displays {
        out.extend(SIZES.iter().map(|&(width, height, _)| {
            Source::Virtual(VirtualMode {
                width,
                height,
                refresh_hz: 60,
            })
        }));
    }
    // What it shows now, also if it is of no listed size.
    if let Some((_, now, _)) = c.screens.iter().find(|(id, ..)| *id == surface)
        && !out.contains(now)
    {
        out.insert(0, *now);
    }
    out
}

/// What to add without asking.
pub fn next_source(c: &Connected) -> Option<Source> {
    let options = options(c, SurfaceId::MAX);
    options
        .iter()
        .find(|s| !matches!(s, Source::Virtual(_)))
        .or_else(|| {
            options
                .iter()
                .find(|s| matches!(s, Source::Virtual(m) if m.width == 2560))
        })
        .copied()
}

fn source_name(source: Source, displays: &[DisplayInfo]) -> String {
    let named = |d: Option<&DisplayInfo>, or: &str| {
        d.map_or_else(|| or.to_string(), |d| format!("Display: {}", d.name))
    };
    match source {
        Source::Main => named(displays.iter().find(|d| d.primary), "Main display"),
        Source::Display(id) => named(
            displays.iter().find(|d| d.id == id),
            &format!("Display {}", id + 1),
        ),
        Source::Virtual(m) => {
            let size = SIZES
                .iter()
                .find(|s| (s.0, s.1) == (m.width, m.height))
                .map_or_else(|| format!("{}×{}", m.width, m.height), |s| s.2.to_string());
            format!("New screen, {size}")
        }
    }
}

fn settings(ui: &mut egui::Ui, view: &View, config: &mut Config, actions: &mut Vec<Action>) {
    theme::section_title(ui, "Settings");
    let before = config.clone();
    if view.passthrough {
        ui.checkbox(&mut config.passthrough, "Show the room around the screens");
    }
    ui.checkbox(
        &mut config.smooth,
        "Smooth small text (off: sharper, but may shimmer)",
    );
    ui.checkbox(
        &mut config.reconnect,
        "Connect to this computer when oriel starts",
    );
    ui.horizontal(|ui| {
        ui.label("Pointer speed");
        ui.add(
            egui::Slider::new(&mut config.pointer_speed, 0.2..=4.0)
                .logarithmic(true)
                .max_decimals(1),
        );
    });
    if *config != before {
        actions.push(Action::Save);
    }
}

fn help(ui: &mut egui::Ui) {
    theme::section_title(ui, "Hold Ctrl+Alt+Shift and press");
    let row = |ui: &mut egui::Ui, key: &str, what: &str| {
        ui.label(RichText::new(key).strong().color(Color32::WHITE));
        ui.label(what);
        ui.end_row();
    };
    egui::Grid::new("shortcuts")
        .num_columns(2)
        .spacing(vec2(24.0, 8.0))
        .show(ui, |ui| {
            for (_, key, _, what) in SHORTCUTS {
                row(ui, key, what);
            }
            row(ui, "Drag", "Move the screen under the pointer");
            row(ui, "Right drag", "Make it larger or smaller");
            row(ui, "Wheel", "Bring it closer or push it away");
        });
    ui.add_space(10.0);
    theme::section_title(ui, "With a controller (optional)");
    egui::Grid::new("controllers")
        .num_columns(2)
        .spacing(vec2(24.0, 8.0))
        .show(ui, |ui| {
            row(ui, "Trigger", "Click where it points");
            row(
                ui,
                "Grip",
                "Carry a screen; the stick then changes its distance",
            );
            row(ui, "Stick", "Scroll");
            row(ui, "Menu, View", "This menu");
        });
}

/// A short message.
pub fn message(ui: &mut egui::Ui, text: &str) {
    ui.vertical_centered(|ui| {
        theme::dialog_frame()
            .shadow(egui::Shadow::NONE)
            .inner_margin(16)
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(RichText::new(text).size(18.0).color(Color32::WHITE)).wrap(),
                );
            });
    });
}
