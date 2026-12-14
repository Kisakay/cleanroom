//! Import, Deduplicate, Storage and Tools pages.

use eframe::egui;

use super::common::Shared;

mod background;
mod importer;
mod remote;
mod review;
mod servers;
mod storage;
mod tools;

pub use importer::{Cleanup, Importer};
pub use remote::RemotePage;
pub use review::ReviewPage;
pub use servers::ServersPage;
pub use storage::StoragePage;
pub use tools::ToolsPage;

/// Common contract of the main window's pages.
pub trait Page {
    /// A new library was chosen (or the library from the last launch).
    fn set_library(&mut self, ctx: &egui::Context, shared: &mut Shared);
    /// Called every frame, whether the page is visible or not: reads task events, timers...
    fn tick(&mut self, ctx: &egui::Context, shared: &mut Shared);
    /// Draws the page (only when it is displayed).
    fn show(&mut self, ui: &mut egui::Ui, shared: &mut Shared);
    /// A background task is running.
    fn busy(&self) -> bool;
    /// Asks the running task to stop.
    fn cancel(&self);
}
