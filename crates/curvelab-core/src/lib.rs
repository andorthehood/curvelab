//! The CurveLab image pipeline, shared by the CLI and future editor.
pub mod bezier;
pub mod color;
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
pub mod scan;
pub mod settings;
mod tiff_image;
mod tiff_xmp;
