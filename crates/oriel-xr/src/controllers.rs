//! VR controllers, which are optional: the trigger clicks where one points,
//! squeezing carries the screen around, and the stick scrolls. A controller
//! only takes over the pointer when its trigger or grip is used, so one
//! lying on the table stays out of the way; the mouse takes it back.

use std::time::Instant;

use anyhow::Result;
use glam::{Quat, Vec2, Vec3};
use openxr as xr;

use crate::{
    desk::{Command, Desk, MENU, Out},
    quad::Place,
    xr::{Session, Xr},
};

/// How far trigger and grip go before they count as pressed, and back.
const PRESS: f32 = 0.6;
const LET_GO: f32 = 0.4;
/// Wheel units a second with the stick all the way.
const SCROLL: f32 = 1500.0;

struct Hand {
    path: xr::Path,
    space: xr::Space,
    trigger: bool,
    grip: bool,
}

pub struct Controllers {
    set: xr::ActionSet,
    trigger: xr::Action<f32>,
    grip: xr::Action<f32>,
    stick: xr::Action<xr::Vector2f>,
    menu: xr::Action<bool>,
    hands: [Hand; 2],
    /// The hand that has the pointer, since when.
    active: Option<(usize, Instant)>,
    updated: Instant,
    scroll: Vec2,
}

impl Controllers {
    pub fn new(x: &Xr) -> Result<Self> {
        let i = &x.instance;
        let set = i.create_action_set("oriel", "oriel", 0)?;
        let paths = [
            i.string_to_path("/user/hand/left")?,
            i.string_to_path("/user/hand/right")?,
        ];
        let aim = set.create_action::<xr::Posef>("point", "Point", &paths)?;
        let trigger = set.create_action::<f32>("click", "Click", &paths)?;
        let grip = set.create_action::<f32>("carry", "Move a screen", &paths)?;
        let stick = set.create_action::<xr::Vector2f>("scroll", "Scroll", &paths)?;
        let menu = set.create_action::<bool>("menu", "Menu", &paths)?;
        // Profile, then the inputs it has for trigger, grip, stick and menu
        // (by hand where they differ).
        type Menus = [&'static str; 2];
        let mut profiles: Vec<(&str, &str, &str, &str, Menus)> = vec![
            (
                "khr/simple_controller",
                "select/click",
                "",
                "",
                ["menu/click"; 2],
            ),
            (
                "oculus/touch_controller",
                "trigger/value",
                "squeeze/value",
                "thumbstick",
                ["menu/click", "b/click"],
            ),
            (
                "valve/index_controller",
                "trigger/value",
                "squeeze/value",
                "thumbstick",
                ["b/click"; 2],
            ),
        ];
        if x.frame_controllers {
            profiles.push((
                "valve/frame_controller",
                "trigger/value",
                "squeeze/value",
                "thumbstick",
                ["view/click", "menu/click"],
            ));
        }
        for (profile, t, g, s, m) in profiles {
            let mut bindings = Vec::new();
            for (hand, m) in ["left", "right"].into_iter().zip(m) {
                let path =
                    |input: &str| i.string_to_path(&format!("/user/hand/{hand}/input/{input}"));
                bindings.push(xr::Binding::new(&aim, path("aim/pose")?));
                bindings.push(xr::Binding::new(&trigger, path(t)?));
                bindings.push(xr::Binding::new(&menu, path(m)?));
                if !g.is_empty() {
                    bindings.push(xr::Binding::new(&grip, path(g)?));
                }
                if !s.is_empty() {
                    bindings.push(xr::Binding::new(&stick, path(s)?));
                }
            }
            let name = i.string_to_path(&format!("/interaction_profiles/{profile}"))?;
            if let Err(e) = i.suggest_interaction_profile_bindings(name, &bindings) {
                tracing::debug!(profile, "controller not supported: {e}");
            }
        }
        x.session.attach_action_sets(&[&set])?;
        let hand = |path| -> Result<Hand> {
            Ok(Hand {
                path,
                space: aim.create_space(&x.session, path, xr::Posef::IDENTITY)?,
                trigger: false,
                grip: false,
            })
        };
        Ok(Self {
            trigger,
            grip,
            stick,
            menu,
            hands: [hand(paths[0])?, hand(paths[1])?],
            set,
            active: None,
            updated: Instant::now(),
            scroll: Vec2::ZERO,
        })
    }

    /// Read them and act. `origin` is where the screens are arranged around,
    /// in `space`; the menu's place is in `space`.
    pub fn update(
        &mut self,
        session: &Session,
        space: &xr::Space,
        time: xr::Time,
        origin: (Vec3, Quat),
        menu: Place,
        desk: &mut Desk,
    ) -> Result<Vec<Out>> {
        let mut out = Vec::new();
        session.sync_actions(&[xr::ActiveActionSet::new(&self.set)])?;
        let elapsed = self.updated.elapsed().as_secs_f32().min(0.1);
        self.updated = Instant::now();
        // The mouse was used since.
        if let (Some((_, since)), Some(mouse)) = (self.active, desk.mouse_used())
            && mouse > since
            && !self.hands.iter().any(|h| h.trigger || h.grip)
        {
            self.active = None;
        }
        for index in 0..self.hands.len() {
            let path = self.hands[index].path;
            let menu_button = self.menu.state(session, path)?;
            if menu_button.changed_since_last_sync && menu_button.current_state {
                out.push(Out::Command(Command::Menu));
            }
            let pressed = |action: &xr::Action<f32>, was: bool| -> Result<bool> {
                let s = action.state(session, path)?;
                Ok(s.is_active && s.current_state > if was { LET_GO } else { PRESS })
            };
            let trigger = pressed(&self.trigger, self.hands[index].trigger)?;
            let grip = pressed(&self.grip, self.hands[index].grip)?;
            let hand = &mut self.hands[index];
            let trigger_changed = trigger != std::mem::replace(&mut hand.trigger, trigger);
            let grip_changed = grip != std::mem::replace(&mut hand.grip, grip);
            if trigger_changed && trigger || grip_changed && grip {
                self.active = Some((index, Instant::now()));
            }
            if self.active.is_none_or(|(i, _)| i != index) {
                // Let go of what it held when the other took over.
                if trigger_changed && !trigger {
                    out.extend(desk.button(oriel_proto::MouseButton::Left, false));
                }
                continue;
            }
            let located = self.hands[index].space.locate(space, time)?;
            if located.location_flags.contains(
                xr::SpaceLocationFlags::POSITION_VALID | xr::SpaceLocationFlags::ORIENTATION_VALID,
            ) {
                let (at, rotation) = pose(&located.pose);
                let direction = rotation * Vec3::NEG_Z;
                if desk.menu_open() {
                    if let Some(hit) = menu.hit(at, direction) {
                        desk.menu_ray(hit * MENU);
                    }
                } else {
                    let inverse = origin.1.inverse();
                    let (at, direction) = (inverse * (at - origin.0), inverse * direction);
                    out.extend(desk.ray(at, direction));
                    if grip_changed {
                        out.extend(desk.ray_grab(direction, grip));
                    }
                }
            }
            if trigger_changed {
                out.extend(desk.button(oriel_proto::MouseButton::Left, trigger));
            }
            let stick = self.stick.state(session, path)?;
            if stick.is_active {
                let v = Vec2::new(stick.current_state.x, stick.current_state.y);
                if v.length() > 0.2 {
                    self.scroll += v * SCROLL * elapsed;
                    let whole = self.scroll.trunc();
                    self.scroll -= whole;
                    if whole != Vec2::ZERO {
                        out.extend(desk.wheel(whole.x as i32, whole.y as i32));
                    }
                } else {
                    self.scroll = Vec2::ZERO;
                }
            }
        }
        Ok(out)
    }
}

pub fn pose(p: &xr::Posef) -> (Vec3, Quat) {
    let (o, v) = (p.orientation, p.position);
    (
        Vec3::new(v.x, v.y, v.z),
        Quat::from_xyzw(o.x, o.y, o.z, o.w).normalize(),
    )
}
