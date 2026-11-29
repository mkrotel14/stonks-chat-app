//! Bounded, process-local voice diagnostics. Nothing is written until export.
use std::{
    collections::VecDeque,
    fmt::{self, Write},
    sync::{LazyLock, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use super::VoiceError;

const CAPACITY: usize = 1024;
static LOG: LazyLock<Mutex<Log>> = LazyLock::new(|| Mutex::new(Log::default()));

#[derive(Default)]
struct Log {
    entries: VecDeque<String>,
    dropped: usize,
}

impl Log {
    fn push(&mut self, entry: String) {
        if self.entries.len() == CAPACITY {
            self.entries.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.entries.push_back(entry);
    }

    fn export(&self) -> String {
        let mut output = format!("Voice diagnostics (timestamps: UTC Unix milliseconds)\nEarlier entries discarded: {}\n", self.dropped);
        for entry in &self.entries {
            let _ = writeln!(output, "{entry}");
        }
        output
    }
}

/// Record only event names and diagnostic state, never identifiers, payloads,
/// arbitrary error strings, URLs, or media content.
pub fn record(event: fmt::Arguments<'_>) {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    if let Ok(mut log) = LOG.lock() {
        log.push(format!("{time} {event}"));
    }
}

pub fn export() -> String {
    LOG.lock()
        .unwrap_or_else(|error| error.into_inner())
        .export()
}

pub fn error_kind(error: &VoiceError) -> &'static str {
    match error {
        VoiceError::InvalidChannel => "invalid_channel",
        VoiceError::ConnectDenied => "join_denied",
        VoiceError::SpeakDenied => "speak_denied",
        VoiceError::DataPublishDenied => "data_publish_denied",
        VoiceError::InvalidAwayNote => "invalid_away_note",
        VoiceError::AwayNotePublish => "away_note_publish_failed",
        VoiceError::Authentication(_) => "authentication_failed",
        VoiceError::Credentials(_) => "credentials_failed",
        VoiceError::Connection => "connection_failed",
        VoiceError::Publish => "microphone_publish_failed",
        VoiceError::Capture => "capture_failed",
        VoiceError::Playback => "playback_failed",
        VoiceError::RoomDisconnected(_) => "livekit_disconnected",
        VoiceError::RoomWorkerFailed => "room_worker_panicked",
        VoiceError::Disconnected => "disconnected",
        VoiceError::Close => "close_failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_keeps_only_recent_entries_in_order() {
        let mut log = Log::default();
        for entry in 0..=CAPACITY {
            log.push(format!("event={entry}"));
        }
        assert_eq!(log.entries.len(), CAPACITY);
        let output = log.export();
        assert!(output.contains("discarded: 1\nevent=1\n"));
        assert!(output.ends_with(&format!("event={CAPACITY}\n")));
        assert!(!output.contains("event=0\n"));
    }

    #[test]
    fn errors_with_details_use_a_fixed_category() {
        assert_eq!(
            error_kind(&VoiceError::Credentials("private details".into())),
            "credentials_failed"
        );
    }
}
