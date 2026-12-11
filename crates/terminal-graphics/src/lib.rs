//! Kitty graphics and tmux viewer discovery for terminal applications.

pub mod kitty;
pub mod tmux;

#[cfg(feature = "raster")]
pub mod raster;
