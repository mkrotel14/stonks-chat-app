//! Timeline media interactions and playback ownership.
use super::super::super::media::image_viewer::ImageFrame;
use super::super::{OpenImage, ViewerImage};
use super::embeds;
use gpui_kit::{canvas, App, Canvas, ClickEvent, ObjectFit, RenderImage, Styled, Window};
use std::{cell::Cell, collections::HashSet, rc::Rc, sync::Arc};
use stonks_core::messages::models::TimelineMessage;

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

pub(super) fn playable_keys(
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
                .filter(|file| {
                    (!file.filename.starts_with("SPOILER_")
                        || revealed.contains(&format!("media-{}-{}", message.id, file.id)))
                        && matches!(file.kind.as_str(), "Audio" | "Video")
                        && file
                            .original_url
                            .as_deref()
                            .or(file.url.as_deref())
                            .is_some()
                })
                .map(|file| format!("{}-attachment-{}", message.id, file.id));

            let duplicate = message.embeds.iter().any(|embed| {
                embed.kind != "None"
                    && embed.url.as_deref() == message.content.as_deref().map(str::trim)
            });
            let content = (display_embeds
                && !duplicate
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
