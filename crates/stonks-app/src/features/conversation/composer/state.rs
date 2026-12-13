//! Composer transitions independent of GPUI, transport and wall-clock time.
use super::attachments::{Attachment, PickedAttachment, MAX_ATTACHMENTS};
use super::mentions::{self, DraftMention};
use std::{collections::HashMap, ops::Range};
use stonks_core::voice::MediaMode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReplyDraft {
    pub id: String,
    pub author: String,
    pub excerpt: Option<String>,
}

#[derive(Default)]
struct Draft {
    text: String,
    mentions: Vec<DraftMention>,
    revision: u64,
    error: Option<String>,
    reply: Option<ReplyDraft>,
    files: Vec<PickedAttachment>,
    picker_error: Option<String>,
    media: Option<u64>,
}

#[derive(Clone)]
pub struct Attempt {
    pub channel: String,
    pub content: String,
    pub reply_to: Option<String>,
    pub key: String,
    pub nonce: String,
    pub files: Vec<Attachment>,
    pub uploaded: Vec<String>,
}

pub(super) struct MediaAttempt {
    pub channel: String,
    pub mode: MediaMode,
    pub url: String,
    id: u64,
    revision: u64,
    navigation: u64,
}

#[derive(Default)]
pub struct ComposerState {
    active: Option<String>,
    drafts: HashMap<String, Draft>,
    navigation: u64,
    next_attempt: u64,
}

impl ComposerState {
    pub fn active_channel(&self) -> Option<&str> {
        self.active.as_deref()
    }
    pub fn value(&self) -> &str {
        self.active
            .as_ref()
            .and_then(|id| self.drafts.get(id))
            .map_or("", |draft| draft.text.as_str())
    }
    pub(super) fn reply(&self) -> Option<&ReplyDraft> {
        self.active
            .as_ref()
            .and_then(|id| self.drafts.get(id))
            .and_then(|draft| draft.reply.as_ref())
    }

    pub(super) fn set_reply(&mut self, reply: Option<ReplyDraft>) -> bool {
        let Some(channel) = self.active.as_ref() else {
            return false;
        };
        if self.reply() == reply.as_ref() {
            return false;
        }
        let draft = self.drafts.entry(channel.clone()).or_default();
        draft.reply = reply;
        draft.revision = draft.revision.wrapping_add(1);
        true
    }

    pub(super) fn error(&self) -> Option<&str> {
        self.active_draft()?.error.as_deref()
    }
    fn active_draft(&self) -> Option<&Draft> {
        self.drafts.get(self.active.as_ref()?)
    }
    fn active_draft_mut(&mut self) -> Option<&mut Draft> {
        Some(self.drafts.entry(self.active.clone()?).or_default())
    }
    pub fn sending_here(&self) -> bool {
        self.active_draft()
            .is_some_and(|draft| draft.media.is_some())
    }
    pub fn can_send(&self) -> bool {
        self.active.is_some()
            && !self.sending_here()
            && (!self.value().trim().is_empty() || !self.files().is_empty())
    }
    pub(super) fn files(&self) -> &[PickedAttachment] {
        self.active_draft().map_or(&[], |draft| &draft.files)
    }
    pub(super) fn navigation(&self) -> u64 {
        self.navigation
    }
    pub(super) fn picker_error(&self) -> Option<&str> {
        self.active_draft()?.picker_error.as_deref()
    }
    pub(super) fn finish_pick(
        &mut self,
        navigation: u64,
        result: Result<Vec<PickedAttachment>, String>,
    ) {
        if navigation != self.navigation {
            return;
        }
        let Some(draft) = self.active_draft_mut() else {
            return;
        };
        match result {
            Ok(files) => {
                let available = MAX_ATTACHMENTS.saturating_sub(draft.files.len());
                let old_len = draft.files.len();
                draft.files.extend(files.into_iter().take(available));
                if old_len != draft.files.len() {
                    draft.revision = draft.revision.wrapping_add(1);
                    draft.picker_error = None;
                }
            }
            Err(error) => draft.picker_error = Some(error),
        }
    }
    pub(super) fn remove_file(&mut self, id: u64) {
        let Some(draft) = self.active_draft_mut() else {
            return;
        };
        let old_len = draft.files.len();
        draft.files.retain(|file| file.payload.id != id);
        if old_len != draft.files.len() {
            draft.revision = draft.revision.wrapping_add(1);
            draft.picker_error = None;
        }
    }
    pub(super) fn set_spoiler(&mut self, id: u64, spoiler: bool) {
        let Some(draft) = self.active_draft_mut() else {
            return;
        };
        if let Some(file) = draft.files.iter_mut().find(|file| file.payload.id == id) {
            if file.payload.spoiler != spoiler {
                file.payload.spoiler = spoiler;
                file.revealed = false;
                draft.revision = draft.revision.wrapping_add(1);
            }
        }
    }

    pub(super) fn reveal_file(&mut self, id: u64) {
        if let Some(file) = self
            .active_draft_mut()
            .and_then(|draft| draft.files.iter_mut().find(|file| file.payload.id == id))
        {
            file.revealed = true;
        }
    }

    pub fn edit(&mut self, text: String) {
        let Some(channel) = self.active.as_ref() else {
            return;
        };
        let draft = self.drafts.entry(channel.clone()).or_default();
        if draft.text != text {
            draft.revision = draft.revision.wrapping_add(1);
            mentions::reconcile(&draft.text, &text, &mut draft.mentions);
            draft.text = text;
            draft.error = None;
        }
    }

    pub(super) fn draft_mentions(&self) -> &[DraftMention] {
        self.active_draft().map_or(&[], |draft| &draft.mentions)
    }

    pub(super) fn insert_mention(
        &mut self,
        text: String,
        replaced: Range<usize>,
        inserted_len: usize,
        mention: Option<DraftMention>,
    ) {
        let Some(draft) = self.active_draft_mut() else {
            return;
        };
        mentions::replace_ranges(&mut draft.mentions, replaced, inserted_len);
        if let Some(mention) = mention {
            let index = draft
                .mentions
                .partition_point(|other| other.range.start < mention.range.start);
            draft.mentions.insert(index, mention);
        }
        draft.text = text;
        draft.revision = draft.revision.wrapping_add(1);
    }

    /// `current_text` accounts for edits still queued by the input widget.
    pub fn activate(&mut self, channel: Option<String>, current_text: String) {
        self.edit(current_text);
        if self.active != channel {
            self.navigation = self.navigation.wrapping_add(1);
        }
        self.active = channel;
    }

    pub(super) fn begin_media(&mut self, content: &str) -> Option<MediaAttempt> {
        if !self.can_send() || !self.files().is_empty() {
            return None;
        }
        let (mode, url) = media_command(content)?;
        let channel = self.active.clone()?;
        let draft = self.drafts.get_mut(&channel)?;
        self.next_attempt = self.next_attempt.wrapping_add(1);
        draft.media = Some(self.next_attempt);
        draft.error = None;
        Some(MediaAttempt {
            channel,
            mode,
            url: url.to_owned(),
            id: self.next_attempt,
            revision: draft.revision,
            navigation: self.navigation,
        })
    }

    pub(super) fn complete_media(
        &mut self,
        attempt: MediaAttempt,
        result: Option<Result<(), String>>,
    ) -> bool {
        let Some(draft) = self.drafts.get_mut(&attempt.channel) else {
            return false;
        };
        if draft.media != Some(attempt.id) {
            return false;
        }
        draft.media = None;
        if self.navigation != attempt.navigation || draft.revision != attempt.revision {
            return false;
        }
        match result {
            Some(Ok(())) => {
                draft.text.clear();
                draft.mentions.clear();
                draft.reply = None;
                draft.revision = draft.revision.wrapping_add(1);
                true
            }
            Some(Err(error)) => {
                draft.error = Some(error);
                false
            }
            None => false,
        }
    }

    #[cfg(test)]
    pub fn begin(&mut self, key: impl FnOnce() -> String) -> Option<Attempt> {
        self.begin_with_content(self.value().trim().to_owned(), key)
    }

    pub fn begin_with_content(
        &mut self,
        content: String,
        key: impl FnOnce() -> String,
    ) -> Option<Attempt> {
        if !self.can_send() || (content.trim().is_empty() && self.files().is_empty()) {
            return None;
        }
        let channel = self.active.clone()?;
        let draft = self.drafts.get_mut(&channel)?;
        if draft.files.is_empty() && media_command(&content).is_some() {
            return None;
        }
        let key = key();
        let attempt = Attempt {
            channel,
            content: content.trim_end().to_owned(),
            reply_to: draft.reply.take().map(|reply| reply.id),
            nonce: key.clone(),
            key,
            files: std::mem::take(&mut draft.files)
                .into_iter()
                .map(|file| file.payload)
                .collect(),
            uploaded: Vec::new(),
        };
        draft.text.clear();
        draft.mentions.clear();
        draft.error = None;
        draft.picker_error = None;
        draft.revision = draft.revision.wrapping_add(1);
        Some(attempt)
    }

    /// Logout/deployment changes must not retain another account's drafts.
    pub fn reset(&mut self) {
        self.active = None;
        self.drafts.clear();
        self.navigation = self.navigation.wrapping_add(1);
    }
}

// Classify sources like Tauri's musicCommandUrl; the queue validates them.
fn media_command(content: &str) -> Option<(MediaMode, &str)> {
    fn whitespace(c: char) -> bool {
        (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
    }
    let (command, argument) = content.split_once(whitespace)?;
    let mode = if command.eq_ignore_ascii_case("@music") {
        MediaMode::Music
    } else if command.eq_ignore_ascii_case("@video") {
        MediaMode::Video
    } else {
        return None;
    };
    let argument = argument.trim_matches(whitespace);
    if argument.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    let argument = ['"', '\'']
        .into_iter()
        .find_map(|quote| argument.strip_prefix(quote)?.strip_suffix(quote))
        .map_or(argument, |unquoted| unquoted.trim_matches(whitespace));
    let lower = argument.to_ascii_lowercase();
    if let Some(url) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    {
        return (!url.is_empty() && !url.contains(whitespace)).then_some((mode, argument));
    }
    let path = lower.strip_prefix('/').or_else(|| match lower.as_bytes() {
        [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic() => Some(&lower[3..]),
        _ => None,
    });
    let extensions: &[&str] = match mode {
        MediaMode::Music => &[".mp3", ".wav", ".flac", ".ogg", ".oga", ".m4a", ".aac"],
        MediaMode::Video => &[
            ".mp4", ".m4v", ".mkv", ".webm", ".mov", ".avi", ".mpg", ".mpeg", ".ogv",
        ],
    };
    path.is_some_and(|path| {
        extensions
            .iter()
            .any(|&ext| path.strip_suffix(ext).is_some_and(|stem| !stem.is_empty()))
    })
    .then_some((mode, argument))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn active(channel: &str, text: &str) -> ComposerState {
        let mut state = ComposerState::default();
        state.activate(Some(channel.into()), String::new());
        state.edit(text.into());
        state
    }
    #[test]
    fn ordinary_sends_take_the_draft_immediately_and_allow_the_next_message() {
        let mut state = active("a", "first");
        let first = state.begin(|| "a-key".into()).unwrap();
        assert_eq!(state.value(), "");
        assert!(!state.sending_here());
        assert!(state.begin(|| panic!("empty draft")).is_none());
        state.edit("second".into());
        let second = state.begin(|| "b-key".into()).unwrap();
        assert_eq!(
            (first.content.as_str(), second.content.as_str()),
            ("first", "second")
        );
        assert_ne!(first.key, second.key);
        state.edit("untouched draft".into());
        state.activate(Some("b".into()), "untouched draft".into());
        assert_eq!(state.value(), "");
        state.activate(Some("a".into()), String::new());
        assert_eq!(state.value(), "untouched draft");
    }

    #[test]
    fn send_keeps_serialized_content_and_separates_the_reply_from_the_next_draft() {
        let mut state = active("a", " :wave: ");
        state.set_reply(Some(reply("old")));
        let attempt = state
            .begin_with_content(":emoji-id:".into(), || "first".into())
            .unwrap();
        assert_eq!(attempt.content, ":emoji-id:");
        assert_eq!(attempt.reply_to.as_deref(), Some("old"));
        assert!(state.reply().is_none());
        state.set_reply(Some(reply("new")));
        assert_eq!(attempt.reply_to.as_deref(), Some("old"));
        assert_eq!(state.reply(), Some(&reply("new")));
    }

    fn reply(id: &str) -> ReplyDraft {
        ReplyDraft {
            id: id.into(),
            author: "Author".into(),
            excerpt: None,
        }
    }

    #[test]
    fn replies_follow_channel_drafts_and_are_discarded_on_reset() {
        let mut state = active("a", "hello");
        state.set_reply(Some(reply("a-target")));
        state.activate(Some("b".into()), "hello".into());
        assert!(state.reply().is_none());
        state.set_reply(Some(reply("b-target")));
        assert!(state.begin(|| "blank".into()).is_none());
        state.activate(Some("a".into()), String::new());
        assert_eq!(state.reply(), Some(&reply("a-target")));
        let attempt = state.begin(|| "sent".into()).unwrap();
        assert_eq!(attempt.reply_to.as_deref(), Some("a-target"));
        assert!(state.reply().is_none());
        state.activate(Some("b".into()), String::new());
        assert_eq!(state.reply(), Some(&reply("b-target")));
        state.reset();
        state.activate(Some("b".into()), String::new());
        assert!(state.reply().is_none());
    }

    fn picked(id: u64) -> PickedAttachment {
        PickedAttachment {
            payload: Attachment {
                id,
                filename: "sample.txt".into(),
                bytes: [42].into(),
                spoiler: false,
            },
            preview: None,
            revealed: false,
        }
    }

    #[test]
    fn music_classification_matches_tauri_command_scope() {
        for content in [
            "@Music https://example.test/song.mp3  ",
            "@mUsIc\t' HTTP://example.test/stream '",
            "@Music\n/home/user/song.FLAC",
            "@Music \"/home/user/song with spaces.mp3\"",
            "@Music C:\\Music\\song.mp3",
            "@Music z:/song.oga",
        ] {
            assert!(
                matches!(media_command(content), Some((MediaMode::Music, _))),
                "{content:?}"
            );
        }
        for content in [
            " @Music https://example.test/track",
            "@Music",
            "@Music https://",
            "@Music https://example.test/a b",
            "@Music https://example.test/track\ncomment",
            "@Music /home/user/song\nwith newline.mp3",
            "@Music /.mp3",
            "@Music /home/user/video.mp4",
            "@Music relative.mp3",
            "@Music not-a-url",
        ] {
            assert!(media_command(content).is_none(), "{content:?}");
        }
    }

    #[test]
    fn video_classification_preserves_the_source_and_uses_video_extensions() {
        for (content, source) in [
            (
                "@vIdEo\t' HTTP://example.test/stream '  ",
                "HTTP://example.test/stream",
            ),
            (
                "@Video https://example.test/watch",
                "https://example.test/watch",
            ),
            ("@Video\n/home/user/clip.MKV", "/home/user/clip.MKV"),
            (
                "@Video \"/home/user/clip with spaces.webm\"",
                "/home/user/clip with spaces.webm",
            ),
            ("@Video C:\\Videos\\clip.mp4", "C:\\Videos\\clip.mp4"),
            ("@Video z:/clip.ogv", "z:/clip.ogv"),
        ] {
            assert_eq!(media_command(content), Some((MediaMode::Video, source)));
        }
        for content in [
            " @Video https://example.test/watch",
            "Watch @Video https://example.test/watch",
            "@Videos https://example.test/watch",
            "@Video",
            "@Video https://",
            "@Video https://example.test/a b",
            "@Video https://example.test/watch\ncomment",
            "@Video relative.mp4",
            "@Video /home/user/song.mp3",
            "@Video file:///home/user/clip.mp4",
        ] {
            assert!(media_command(content).is_none(), "{content:?}");
            let mut state = active("a", content);
            assert!(state.begin_media(content).is_none());
            assert!(state
                .begin_with_content(content.into(), || "chat-key".into())
                .is_some());
        }
    }

    #[test]
    fn media_failure_preserves_draft_and_never_begins_chat_send() {
        for (command, mode) in [
            ("@Music https://example.test/track  ", MediaMode::Music),
            ("@Video https://example.test/track  ", MediaMode::Video),
        ] {
            let mut state = active("a", command);
            state.set_reply(Some(reply("target")));
            assert!(state
                .begin_with_content(command.into(), || panic!("must not allocate a send key"))
                .is_none());
            let attempt = state.begin_media(command).unwrap();
            assert_eq!(attempt.mode, mode);
            assert_eq!(attempt.url, "https://example.test/track");
            assert!(state.sending_here());
            assert!(state.begin_media(command).is_none());
            assert!(!state.complete_media(attempt, Some(Err("failed".into()))));
            assert!(!state.sending_here());
            assert!(state.error() == Some("failed"));
            assert_eq!(state.value(), command);
            assert_eq!(state.reply(), Some(&reply("target")));

            state.finish_pick(state.navigation(), Ok(vec![picked(1)]));
            assert!(state.begin_media(command).is_none());
            let attempt = state
                .begin_with_content(command.into(), || "chat-key".into())
                .unwrap();
            assert_eq!(attempt.content, command.trim_end());
            assert_eq!(attempt.files.len(), 1);
            assert!(state.error().is_none());
        }
    }

    #[test]
    fn media_completion_applies_only_to_the_current_unchanged_draft() {
        for command in [
            "@Music https://example.test/track",
            "@Video https://example.test/watch",
        ] {
            let mut state = active("a", command);
            let attempt = state.begin_media(command).unwrap();
            state.activate(Some("b".into()), command.into());
            state.activate(Some("a".into()), String::new());
            assert!(!state.complete_media(attempt, Some(Ok(()))));
            assert_eq!(state.value(), command);
            for result in [Ok(()), Err("late error".into())] {
                let attempt = state.begin_media(command).unwrap();
                state.edit("new draft".into());
                assert!(!state.complete_media(attempt, Some(result)));
                assert_eq!(state.value(), "new draft");
                assert!(state.error().is_none());
                state.edit(command.into());
            }
            let attempt = state.begin_media(command).unwrap();
            assert!(!state.complete_media(attempt, None));
            assert_eq!(state.value(), command);
            let attempt = state.begin_media(command).unwrap();
            assert!(state.complete_media(attempt, Some(Ok(()))));
            assert_eq!(state.value(), "");
        }
    }

    #[test]
    fn picker_is_bounded_and_late_results_cannot_cross_navigation_or_reset() {
        let mut state = active("a", "");
        let original = state.navigation();
        state.finish_pick(original, Ok((1..=7).map(picked).collect()));
        assert_eq!(state.files().len(), MAX_ATTACHMENTS);
        state.remove_file(2);
        state.activate(Some("b".into()), String::new());
        state.finish_pick(original, Err("stale".into()));
        assert!(state.picker_error().is_none());
        assert!(state.files().is_empty());
        state.activate(Some("a".into()), String::new());
        state.finish_pick(original, Ok(vec![picked(8)]));
        assert_eq!(state.files().len(), MAX_ATTACHMENTS - 1);
        assert!(state.files().iter().all(|file| file.payload.id != 2));
        let before_reset = state.navigation();
        state.reset();
        state.activate(Some("a".into()), String::new());
        state.finish_pick(before_reset, Ok(vec![picked(9)]));
        assert!(state.files().is_empty());
    }

    #[test]
    fn attachments_move_to_the_request_and_a_new_draft_can_add_more() {
        let mut state = active("a", "");
        state.finish_pick(state.navigation(), Ok(vec![picked(1)]));
        state.set_spoiler(1, true);
        let attempt = state.begin(|| "first".into()).unwrap();
        assert!(attempt.content.is_empty());
        assert_eq!(attempt.files.len(), 1);
        assert!(attempt.files[0].spoiler);
        assert!(state.files().is_empty());
        state.finish_pick(state.navigation(), Ok(vec![picked(2)]));
        assert_eq!(state.files()[0].payload.id, 2);
        assert_eq!(attempt.files[0].id, 1);
    }
}
