//! GPU exposure preview on the existing embedded-JPEG texture.
#[cfg(not(any(windows, target_os = "macos")))]
#[path = "exposure_preview_gl.rs"]
mod backend;
#[cfg(not(any(windows, target_os = "macos")))]
pub use backend::Preview;

#[cfg(any(windows, target_os = "macos"))]
pub use crate::raw_preview::Preview;
