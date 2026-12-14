//! Cleanroom: local gallery and photo/video sorter.
#![allow(clippy::type_complexity)]
#![allow(clippy::chunks_exact_to_as_chunks)]

pub mod cli;
pub mod core;
pub mod ui;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
