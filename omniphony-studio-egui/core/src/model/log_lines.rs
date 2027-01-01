//! The lines of the log overlay.

use std::time::Instant;

/// `LOG_ENTRY_LIMIT` of `src/log.js`.
pub(crate) const LOG_ENTRY_LIMIT: usize = 120;

/// One rendered log line. `src/log.js` keeps the newest 120 and prefixes the
/// target in brackets unless the message already carries one.
#[derive(Clone, Debug)]
pub struct LogLine {
    pub level: LogLevel,
    pub target: String,
    pub message: String,
    pub at: Instant,
}

impl LogLine {
    /// `buildRenderedMessage`: `[target] message`, unless the message already
    /// starts with a bracket or there is no target.
    pub fn rendered(&self) -> String {
        if self.message.starts_with('[') || self.target.is_empty() {
            self.message.clone()
        } else {
            format!("[{}] {}", self.target, self.message)
        }
    }
}

/// The levels `log.js` renders. Anything else it receives becomes `Info`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "error" => LogLevel::Error,
            "warn" => LogLevel::Warn,
            "debug" => LogLevel::Debug,
            "trace" => LogLevel::Trace,
            _ => LogLevel::Info,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LogLevel::Error => "error",
            LogLevel::Warn => "warn",
            LogLevel::Info => "info",
            LogLevel::Debug => "debug",
            LogLevel::Trace => "trace",
        }
    }
}
