pub mod raster;
pub mod shm;
pub mod som_overlay;

pub const VIEWPORT_WGSL: &str = include_str!("shaders/viewport.wgsl");
pub const SOM_OVERLAY_WGSL: &str = include_str!("shaders/som_overlay.wgsl");
