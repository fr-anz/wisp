//! Native ScreenCast + RemoteDesktop portal capture via zbus 5 and lazy dlopen PipeWire.

pub mod dmabuf;
pub mod frame_slot;
mod pipewire_video;
pub mod portal_dbus;
mod worker;

pub use worker::run_capture_worker;
