//! Pure-Rust mascot HUD (Wayland layer-shell / GNOME overlay, WGSL wgpu + tiny-skia fallback) and shared UI state.

pub mod app;
pub use app::run_app;
pub mod app_backend;
mod app_instance;
pub mod app_system;
pub mod avatar;
pub mod hud_state;
pub mod keyring;
pub mod renderer;

mod hud_wayland;
pub use hud_wayland::{HudOptions, run_hud};
