//! Timeline media interactions and playback ownership.
use super::super::super::media::image_viewer::ImageFrame;
use super::super::{OpenImage, ViewerImage};
use super::embeds;
use gpui_kit::{canvas, App, Canvas, ClickEvent, ObjectFit, RenderImage, Styled, Window};
use std::{cell::Cell, collections::HashSet, rc::Rc, sync::Arc};
use stonks_core::messages::models::{TimelineAttachment, TimelineEmbed, TimelineMessage};

pub(super) fn thumbnail_opening(
    target: Option<ViewerImage>,
    thumbnail: Option<Arc<RenderImage>>,
    fit: ObjectFit,
    open: &OpenImage,
) -> (
    Option<Canvas<()>>,
    impl Fn(&ClickEvent, &mut Window, &mut App),
) {
    // The probe and handler belong to this exact thumbnail instance, not its URL
    // or the recycled list index. The canvas adds no hitbox or layout footprint.
    let frame = Rc::new(Cell::new(None));
    let probe = thumbnail
        .as_ref()
        .filter(|_| target.is_some())
        .map(|image| {
            let pixels = image.size(0);
            let frame = frame.clone();
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    frame.set(ImageFrame::fitted(
                        bounds,
                        window.content_mask().bounds,
                        &fit,
                        pixels,
                    ));
                },
            )
            .absolute()
            .inset_0()
        });
    let open = open.clone();
    let activate = move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
        if let Some(mut target) = target.clone() {
            if let Some(thumbnail) = thumbnail.clone() {
                target = target.with_thumbnail(thumbnail, frame.get());
            }
            cx.stop_propagation();
            open(target, window, cx);
        }
    };
    (probe, activate)
}

#[derive(Default)]
pub(super) struct PlayableKeys {
    saved: Option<(PlayableInputs, Rc<HashSet<String>>)>,
}

struct PlayableInputs {
    messages: Vec<PlayableMessage>,
    display_embeds: bool,
    revealed: HashSet<String>,
}

// Only retain fields that affect player keys, not whole messages or poster URLs.
struct PlayableMessage {
    id: String,
    content: Option<String>,
    attachments: Vec<(String, bool, bool)>,
    embeds: Vec<(bool, Option<String>)>,
}

fn attachment_input(file: &TimelineAttachment) -> (&str, bool, bool) {
    (
        &file.id,
        file.filename.starts_with("SPOILER_"),
        matches!(file.kind.as_str(), "Audio" | "Video")
            && (file.original_url.is_some() || file.url.is_some()),
    )
}

fn embed_input(embed: &TimelineEmbed) -> (bool, Option<&str>) {
    (embed.kind != "None", embed.url.as_deref())
}

impl PlayableMessage {
    fn new(message: &TimelineMessage) -> Self {
        Self {
            id: message.id.clone(),
            content: message.content.clone(),
            attachments: message
                .attachments
                .iter()
                .map(attachment_input)
                .map(|(id, spoiler, playable)| (id.to_owned(), spoiler, playable))
                .collect(),
            embeds: message
                .embeds
                .iter()
                .map(embed_input)
                .map(|(visible, url)| (visible, url.map(str::to_owned)))
                .collect(),
        }
    }

    fn matches(&self, message: &TimelineMessage) -> bool {
        self.id == message.id
            && self.content == message.content
            && self
                .attachments
                .iter()
                .map(|(id, spoiler, playable)| (id.as_str(), *spoiler, *playable))
                .eq(message.attachments.iter().map(attachment_input))
            && self
                .embeds
                .iter()
                .map(|(visible, url)| (*visible, url.as_deref()))
                .eq(message.embeds.iter().map(embed_input))
    }
}

impl PlayableKeys {
    pub(super) fn update(
        &mut self,
        messages: &[TimelineMessage],
        display_embeds: bool,
        revealed: &HashSet<String>,
    ) -> Rc<HashSet<String>> {
        // Inline text spoilers use markdown run keys, not attachment keys.
        let revealed = revealed.iter().filter(|key| key.starts_with("media-"));
        if let Some((inputs, keys)) = &self.saved {
            if inputs.display_embeds == display_embeds
                && inputs.messages.len() == messages.len()
                && revealed.clone().try_fold(0, |count, key| {
                    inputs.revealed.contains(key).then_some(count + 1)
                }) == Some(inputs.revealed.len())
                && inputs
                    .messages
                    .iter()
                    .zip(messages)
                    .all(|(previous, message)| previous.matches(message))
            {
                return keys.clone();
            }
        }
        let inputs = PlayableInputs {
            messages: messages.iter().map(PlayableMessage::new).collect(),
            display_embeds,
            revealed: revealed.cloned().collect(),
        };
        let keys = Rc::new(playable_keys(messages, display_embeds, &inputs.revealed));
        self.saved = Some((inputs, keys.clone()));
        keys
    }
}

fn playable_keys(
    messages: &[TimelineMessage],
    display_embeds: bool,
    revealed: &HashSet<String>,
) -> HashSet<String> {
    messages
        .iter()
        .flat_map(|message| {
            let attachments = message
                .attachments
                .iter()
                .map(attachment_input)
                .filter(|(id, spoiler, playable)| {
                    *playable
                        && (!spoiler || revealed.contains(&format!("media-{}-{id}", message.id)))
                })
                .map(|(id, _, _)| format!("{}-attachment-{id}", message.id));

            let content = (display_embeds
                && !message
                    .embeds
                    .iter()
                    .map(embed_input)
                    .any(|(visible, url)| {
                        visible && url == message.content.as_deref().map(str::trim)
                    })
                && embeds::content_playable(message.content.as_deref()))
            .then(|| format!("{}-content", message.id));
            attachments.chain(content)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use stonks_core::messages::models::{TimelineAttachment, TimelineEmbed};
    fn keys(messages: &[TimelineMessage], display_embeds: bool) -> HashSet<String> {
        playable_keys(messages, display_embeds, &HashSet::new())
    }
    fn message() -> TimelineMessage {
        TimelineMessage {
            id: "message".into(),
            channel_id: "channel".into(),
            author_id: "author".into(),
            author_name: "Author".into(),
            author_avatar_url: None,
            content: Some("https://example.com/video.mp4".into()),
            edited_at: None,
            attachments: vec![TimelineAttachment {
                id: "audio".into(),
                filename: "sound.mp3".into(),
                content_type: "audio/mpeg".into(),
                size: 1,
                kind: "Audio".into(),
                width: None,
                height: None,
                url: Some("https://example.com/sound.mp3".into()),
                original_url: None,
            }],
            embeds: vec![],
            reply_ids: vec![],
            reactions: vec![],
            pinned: false,
            system: false,
            system_type: None,
            system_finished_at: None,
        }
    }
    #[test]
    fn playable_cache_reuses_keys_until_their_inputs_change() {
        let mut cache = PlayableKeys::default();
        let mut history = vec![message()];
        let mut revealed = HashSet::new();
        let original = cache.update(&history, true, &revealed);
        assert_eq!(original.len(), 2);
        history[0].pinned = true;
        revealed.insert("message.0".into());
        assert!(Rc::ptr_eq(
            &original,
            &cache.update(&history, true, &revealed)
        ));

        let no_embeds = cache.update(&history, false, &revealed);
        assert_eq!(
            *no_embeds,
            HashSet::from(["message-attachment-audio".into()])
        );
        history[0].attachments[0].filename = "SPOILER_sound.mp3".into();
        assert!(cache.update(&history, false, &revealed).is_empty());
        revealed.insert("media-message-audio".into());
        assert_eq!(*cache.update(&history, false, &revealed), *no_embeds);
        revealed.remove("media-message-audio");
        assert!(cache.update(&history, false, &revealed).is_empty());

        assert!(cache
            .update(&history, true, &revealed)
            .contains("message-content"));
        // MessageAppend can suppress an inline player without changing the message
        // count, id, or content. Removing the embed restores the playable key.
        let embed_url = history[0].content.clone();
        history[0].embeds.push(TimelineEmbed {
            kind: "Video".into(),
            title: None,
            description: None,
            url: embed_url,
            site_name: None,
            image_url: None,
            video_url: None,
            icon_url: None,
            special_type: None,
            special_id: None,
        });
        assert!(cache.update(&history, true, &revealed).is_empty());
        history[0].embeds.clear();
        assert!(cache
            .update(&history, true, &revealed)
            .contains("message-content"));
        history[0].content = Some("edited".into());
        assert!(cache.update(&history, true, &revealed).is_empty());
        history[0] = message();
        history[0].id = "replacement".into();
        assert!(cache
            .update(&history, true, &revealed)
            .contains("replacement-content"));
        assert!(cache.update(&[], true, &revealed).is_empty());
    }

    #[test]
    fn deletion_edits_and_embed_preferences_release_hidden_players() {
        let mut item = message();
        assert_eq!(keys(&[item.clone()], true).len(), 2);
        assert_eq!(
            keys(&[item.clone()], false),
            HashSet::from(["message-attachment-audio".into()])
        );
        item.content = Some("edited into plain text".into());
        assert!(!keys(&[item.clone()], true).contains("message-content"));
        item.attachments[0].kind = "File".into();
        assert!(keys(&[item], true).is_empty());
        assert!(keys(&[], true).is_empty());
        let mut concealed = message();
        concealed.content = None;
        concealed.attachments[0].filename = "SPOILER_sound.mp3".into();
        assert!(keys(&[concealed.clone()], true).is_empty());
        assert_eq!(
            playable_keys(
                &[concealed],
                true,
                &HashSet::from(["media-message-audio".into()])
            ),
            HashSet::from(["message-attachment-audio".into()])
        );
    }
    #[test]
    fn matching_browser_embed_suppresses_duplicate_inline_player() {
        let mut item = message();
        item.attachments.clear();
        item.embeds.push(TimelineEmbed {
            kind: "Video".into(),
            title: None,
            description: None,
            url: item.content.clone(),
            site_name: None,
            image_url: None,
            video_url: item.content.clone(),
            icon_url: None,
            special_type: None,
            special_id: None,
        });
        assert!(keys(&[item.clone()], true).is_empty());
        item.embeds.clear();
        assert_eq!(
            keys(&[item], true),
            HashSet::from(["message-content".into()])
        );
    }
}
