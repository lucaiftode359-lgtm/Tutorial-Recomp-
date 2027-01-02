//! Minimal stderr logger behind the `log` facade. Set `TUTORIAL_LOG` to change the level.

use log::{Level, LevelFilter, Log, Metadata, Record};

struct StderrLogger;

impl Log for StderrLogger {
    fn enabled(&self, meta: &Metadata) -> bool {
        // Third-party crates (wgpu, naga) are limited to warnings and errors.
        meta.level() <= log::max_level()
            && (meta.target().starts_with("tutorial") || meta.level() <= Level::Warn)
    }

    fn log(&self, record: &Record) {
        if self.enabled(record.metadata()) {
            eprintln!("[{} {}] {}", record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

/// Installs the logger. Later calls do nothing.
pub fn init() {
    let level = std::env::var("TUTORIAL_LOG")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(LevelFilter::Info);
    if log::set_logger(&StderrLogger).is_ok() {
        log::set_max_level(level);
    }
}