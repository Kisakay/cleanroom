//! Small helpers shared by the pages: one-off computations off the UI thread, link with the import.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;

use anyhow::Result;
use eframe::egui;

use cleanroom_core::sorter::{PhotoSorter, SorterOptions};
use crate::ui::common::{Shared, TaskContext};

/// Result of a computation run in a thread, polled every frame.
pub struct Background<T> {
    receiver: Option<Receiver<T>>,
}

impl<T> Default for Background<T> {
    fn default() -> Self {
        Self { receiver: None }
    }
}

impl<T: Send + 'static> Background<T> {
    /// Runs `work` in a thread; false if a computation is already running.
    pub fn spawn(&mut self, ctx: &egui::Context, work: impl FnOnce() -> T + Send + 'static) -> bool {
        if self.receiver.is_some() {
            return false;
        }
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new().name("cleanroom-page".into()).spawn(move || {
            let _ = sender.send(work());
            ctx.request_repaint();
        });
        if spawned.is_ok() {
            self.receiver = Some(receiver);
            true
        } else {
            false
        }
    }

    /// Some(result) exactly once, when the computation is done.
    pub fn poll(&mut self) -> Option<T> {
        let receiver = self.receiver.as_ref()?;
        match receiver.try_recv() {
            Ok(value) => {
                self.receiver = None;
                Some(value)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                // The thread panicked: stop waiting.
                self.receiver = None;
                None
            }
        }
    }

    pub fn running(&self) -> bool {
        self.receiver.is_some()
    }
}

/// Sorter opened in a task thread, wired to its progress, cancellation and pause.
pub fn task_sorter(library: &Path, task: &TaskContext, sensitivity: &str) -> Result<PhotoSorter> {
    PhotoSorter::with_options(library, SorterOptions {
        callback: task.callback.clone(),
        cancel: task.cancel.clone(),
        pause: task.pause.clone(),
        sensitivity: sensitivity.to_string(),
        ..SorterOptions::default()
    })
}

/// Saved sensitivity, normalized to a known value.
pub fn sensitivity(shared: &Shared) -> String {
    let value = shared.config.get_or("sensitivity", "normal");
    if cleanroom_core::sorter::SENSITIVITY_LABELS.iter().any(|(key, _)| *key == value) { value } else { "normal".into() }
}

// --------------------------------------------------------------------------- link with the import

/// An import (or a cleanup started from "Import") is running: the other pages wait.
static IMPORT_BUSY: AtomicBool = AtomicBool::new(false);

pub fn import_busy() -> bool {
    IMPORT_BUSY.load(Ordering::Relaxed)
}

pub fn set_import_busy(busy: bool) {
    IMPORT_BUSY.store(busy, Ordering::Relaxed);
}

/// "Import" page actions triggered from another page (Storage).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImporterAction {
    ClearDuplicates,
    CleanSource,
}

static IMPORTER_ACTIONS: Mutex<Vec<ImporterAction>> = Mutex::new(Vec::new());

pub fn request_importer(action: ImporterAction) {
    IMPORTER_ACTIONS.lock().unwrap_or_else(|e| e.into_inner()).push(action);
}

pub fn take_importer_actions() -> Vec<ImporterAction> {
    std::mem::take(&mut *IMPORTER_ACTIONS.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Simple horizontal bar (usage statistics).
pub fn bar(ui: &mut egui::Ui, fraction: f32, width: f32, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 10.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, crate::ui::common::theme().panel_2);
    let mut filled = rect;
    filled.set_width(rect.width() * fraction.clamp(0.0, 1.0));
    if filled.width() > 0.0 {
        painter.rect_filled(filled, 3.0, color);
    }
}
