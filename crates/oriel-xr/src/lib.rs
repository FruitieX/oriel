//! The VR viewer: a computer's displays as screens floating in the room,
//! used with the keyboard and mouse connected to the headset. Made for the
//! Steam Frame; works with any OpenXR runtime on Linux that takes Vulkan.
//!
//! - [`layout`]: where the screens are, and how the pointer gets from one to
//!   another.
//! - [`desk`]: what input does: the pointer, shortcuts, moving screens.
//! - `input`: reads keyboards and mice (evdev).
//! - `xr`: the OpenXR session and its GPU device, shared with wgpu.
//! - `quad`: pictures for the OpenXR compositor.
//! - `ui`: the menu and messages.
//! - `app`: the frame loop and the connection.
#![cfg(target_os = "linux")]

mod app;
mod config;
mod controllers;
pub mod desk;
mod input;
pub mod layout;
mod quad;
mod runtime;
mod ui;
mod xr;

pub use app::{Options, run};
