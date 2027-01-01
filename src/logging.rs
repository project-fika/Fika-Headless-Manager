use console::style;
use indicatif::ProgressBar;
use std::sync::{Arc, Mutex};

/// Lightweight colored console logger that cooperates with active `indicatif` progress bars
/// so warning/error lines never corrupt in-progress spinners or download bars.
#[derive(Clone, Default)]
pub struct ConsoleLogger {
    active_bar: Arc<Mutex<Option<ProgressBar>>>,
}

impl ConsoleLogger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_progress_bar(&self, pb: Option<ProgressBar>) {
        if let Ok(mut guard) = self.active_bar.lock() {
            *guard = pb;
        }
    }

    fn emit(&self, formatted: String) {
        if let Ok(guard) = self.active_bar.lock()
            && let Some(pb) = guard.as_ref()
        {
            pb.println(formatted);
            return;
        }
        println!("{formatted}");
    }

    pub fn info(&self, msg: impl AsRef<str>) {
        self.emit(style(msg.as_ref()).white().to_string());
    }

    pub fn warn(&self, msg: impl AsRef<str>) {
        self.emit(style(msg.as_ref()).yellow().to_string());
    }

    pub fn error(&self, msg: impl AsRef<str>) {
        self.emit(style(msg.as_ref()).red().to_string());
    }

    #[allow(dead_code)]
    pub fn debug(&self, msg: impl AsRef<str>) {
        self.emit(style(msg.as_ref()).dim().to_string());
    }
}
