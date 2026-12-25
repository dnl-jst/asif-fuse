//! Reader and writer for Apple Sparse Image Format (ASIF) disk images.
#![forbid(unsafe_code)]

mod check;
mod create;
pub mod encrypted;
mod entry;
mod error;
mod geometry;
mod header;
mod image;
mod storage;
mod write;

pub use check::Report;
pub use create::{CreateOptions, create};
pub use entry::{ChunkState, sector_state};
pub use error::Error;
pub use geometry::{Geometry, Slot};
pub use header::Header;
pub use image::Image;
pub use storage::{AnyStorage, FileStorage, Storage};
