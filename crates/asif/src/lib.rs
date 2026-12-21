//! Reader and writer for Apple Sparse Image Format (ASIF) disk images.
#![forbid(unsafe_code)]

mod error;
mod geometry;
mod header;
mod storage;

pub use error::Error;
pub use geometry::{Geometry, Slot};
pub use header::Header;
pub use storage::{FileStorage, Storage};
