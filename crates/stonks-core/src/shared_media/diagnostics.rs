//! In-memory diagnostics for optional media tools. No raw subprocess output is retained.
use std::{
    collections::VecDeque,
    fmt::Write,
    sync::{LazyLock, Mutex},
};

#[cfg(all(
    feature = "native-voice",
    any(target_os = "linux", target_os = "windows")
))]
use std::{
    fmt,
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(any(
    test,
    all(
        feature = "native-voice",
        any(target_os = "linux", target_os = "windows")
    )
))]
const CAPACITY: usize = 256;
static LOG: LazyLock<Mutex<Log>> = LazyLock::new(|| Mutex::new(Log::default()));

#[derive(Default)]
struct Log {
    entries: VecDeque<String>,
    dropped: usize,
}

impl Log {
    #[cfg(any(
        test,
        all(
            feature = "native-voice",
            any(target_os = "linux", target_os = "windows")
        )
    ))]
    fn push(&mut self, entry: String) {
        if self.entries.len() == CAPACITY {
            self.entries.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.entries.push_back(entry);
    }

    fn export(&self) -> String {
        if self.entries.is_empty() {
            return String::new();
        }
        let mut text = format!(
            "Shared Media diagnostics (UTC Unix milliseconds)\nEarlier entries discarded: {}\n",
            self.dropped
        );
        for entry in &self.entries {
            let _ = writeln!(text, "{entry}");
        }
        text
    }
}

/// Only record fixed event names, classifications, or non-sensitive numeric state.
/// Never pass command arguments, raw errors, subprocess output, or media metadata.
#[cfg(all(
    feature = "native-voice",
    any(target_os = "linux", target_os = "windows")
))]
pub(crate) fn record(event: fmt::Arguments<'_>) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    if let Ok(mut log) = LOG.lock() {
        log.push(format!("{} {event}", now.as_millis()));
    }
}

pub fn export() -> String {
    LOG.lock()
        .unwrap_or_else(|error| error.into_inner())
        .export()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_is_empty_until_events_and_retains_only_recent_entries() {
        let mut log = Log::default();
        assert!(log.export().is_empty());
        for i in 0..=CAPACITY {
            log.push(format!("event={i}"));
        }
        let text = log.export();
        assert!(text.contains("discarded: 1\nevent=1\n"));
        assert!(text.ends_with(&format!("event={CAPACITY}\n")));
        assert!(!text.contains("event=0\n"));
    }
}
