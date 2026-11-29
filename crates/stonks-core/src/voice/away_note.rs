use std::time::Duration;

use livekit::prelude::*;

use super::{VoiceError, VoicePhase, VoiceSnapshot, AWAY_NOTE_MAX_CHARS};

pub(super) const TOPIC: &str = "stonks.away-note.v1";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Packet<'a> {
    Set(Option<&'a str>),
    Sync,
}

impl<'a> Packet<'a> {
    fn encode(self) -> Vec<u8> {
        match self {
            Self::Set(note) => [b"N", note.unwrap_or_default().as_bytes()].concat(),
            Self::Sync => vec![b'S'],
        }
    }

    pub(super) fn decode(bytes: &'a [u8]) -> Option<Self> {
        match bytes {
            b"S" => Some(Self::Sync),
            [b'N', text @ ..] if text.len() <= 4 * AWAY_NOTE_MAX_CHARS => {
                if text.is_empty() {
                    return Some(Self::Set(None));
                }
                let text = std::str::from_utf8(text).ok()?;
                valid(text).then_some(Self::Set(Some(text)))
            }
            _ => None,
        }
    }
}

fn valid(text: &str) -> bool {
    !text.is_empty()
        && text == text.trim()
        && text.chars().count() <= AWAY_NOTE_MAX_CHARS
        && !text.chars().any(char::is_control)
}

pub(super) fn normalize(note: Option<String>) -> Result<Option<String>, VoiceError> {
    let Some(note) = note.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if !valid(note) {
        return Err(VoiceError::InvalidAwayNote);
    }
    Ok(Some(note.to_owned()))
}

pub(super) fn update(state: &mut VoiceSnapshot, id: &str, note: Option<&str>) -> bool {
    if state.away_notes.get(id).map(String::as_str) == note {
        return false;
    }
    match note {
        Some(note) => {
            state.away_notes.insert(id.to_owned(), note.to_owned());
        }
        None => {
            state.away_notes.remove(id);
        }
    }
    true
}

pub(super) fn can_publish(room: &Room) -> bool {
    room.local_participant()
        .permission()
        .is_some_and(|grant| grant.can_publish_data)
}

pub(super) async fn publish(
    room: &Room,
    phase: VoicePhase,
    packet: Packet<'_>,
    destination: Option<ParticipantIdentity>,
) -> Result<(), VoiceError> {
    if phase != VoicePhase::Connected {
        return Err(VoiceError::Disconnected);
    }
    if !can_publish(room) {
        return Err(VoiceError::DataPublishDenied);
    }
    match tokio::time::timeout(
        Duration::from_secs(1),
        room.local_participant().publish_data(DataPacket {
            payload: packet.encode(),
            topic: Some(TOPIC.into()),
            reliable: true,
            destination_identities: destination.into_iter().collect(),
        }),
    )
    .await
    {
        Ok(Ok(())) => Ok(()),
        _ => Err(VoiceError::AwayNotePublish),
    }
}

pub(super) async fn resync(room: &Room, state: &VoiceSnapshot, local_id: &str) {
    if !state.can_publish_data {
        return;
    }
    if let Some(note) = state.away_notes.get(local_id) {
        let _ = publish(room, state.phase, Packet::Set(Some(note)), None).await;
    }
    let _ = publish(room, state.phase, Packet::Sync, None).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_local_input_and_round_trips_unicode() {
        let text = "🙂".repeat(AWAY_NOTE_MAX_CHARS);
        let note = normalize(Some(format!(" {text} "))).unwrap();
        assert_eq!(note.as_deref(), Some(text.as_str()));
        let packet = Packet::Set(note.as_deref());
        assert_eq!(
            Packet::decode(&packet.encode()),
            Some(Packet::Set(Some(&text)))
        );
        assert_eq!(normalize(Some("   ".into())), Ok(None));
        assert_eq!(
            normalize(Some(format!("{text}a"))),
            Err(VoiceError::InvalidAwayNote)
        );
    }

    #[test]
    fn decodes_clear_and_sync_but_rejects_invalid_input() {
        assert_eq!(Packet::decode(b"N"), Some(Packet::Set(None)));
        assert_eq!(Packet::decode(b"S"), Some(Packet::Sync));
        for bytes in [
            b"".as_slice(),
            b"Sdata",
            b"N\xff",
            b"Nnote\ntext",
            b"N note",
            b"N123456789012345678901",
        ] {
            assert_eq!(Packet::decode(bytes), None);
        }
    }
}
