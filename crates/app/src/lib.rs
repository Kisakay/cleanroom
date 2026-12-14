//! Cleanroom: local gallery and photo/video sorter.

pub use cleanroom_cli as cli;
pub use cleanroom_core as core;
pub mod ui;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
