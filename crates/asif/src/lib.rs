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
pub use create::{CREATE_ITERATIONS, CreateOptions, create, create_encrypted};
pub use entry::{ChunkState, sector_state};
pub use error::Error;
pub use geometry::{Geometry, Slot};
pub use header::Header;
pub use image::{Image, open_image};
pub use storage::{AnyStorage, FileStorage, Storage};
