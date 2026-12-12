pub mod raster;
#[cfg(feature = "gpu")]
pub mod shm;
#[cfg(feature = "gpu")]
pub mod som_overlay;
pub mod visual_diff;

#[cfg(feature = "gpu")]
pub const VIEWPORT_WGSL: &str = include_str!("shaders/viewport.wgsl");
#[cfg(feature = "gpu")]
pub const SOM_OVERLAY_WGSL: &str = include_str!("shaders/som_overlay.wgsl");
