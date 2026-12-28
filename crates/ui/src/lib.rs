//! Pure-Rust mascot HUD (Wayland layer-shell / GNOME overlay, WGSL wgpu + tiny-skia fallback) and shared UI state.

pub mod avatar;
pub mod hud_state;
pub mod renderer;

mod hud_wayland;
pub use hud_wayland::{HudOptions, run_hud};
