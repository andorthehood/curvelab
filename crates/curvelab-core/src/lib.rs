//! The CurveLab image pipeline, shared by the CLI and future editor.
pub mod diagnostics;
pub mod dng;
pub mod embedded;
pub mod fitting;
pub mod geometry;
mod gradients;
mod heal;
pub mod jpeg;
pub mod lightroom;
pub mod registration;
pub mod renderer;
mod retouch;
mod saved_patch;
mod tiff_image;
