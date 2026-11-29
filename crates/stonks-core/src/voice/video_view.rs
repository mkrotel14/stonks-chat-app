use std::sync::Arc;

use futures_util::StreamExt;
use livekit::{
    prelude::*,
    webrtc::{
        prelude::{VideoFormatType, VideoRotation},
        video_frame::native::VideoFrameBufferExt,
        video_stream::native::NativeVideoStream,
    },
};
use tokio::{sync::watch, task::JoinHandle};

/// Latest decoded remote video frame. Pixels are tightly packed RGBA8, top row first.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub participant_id: String,
    pub track_sid: String,
    pub width: u32,
    pub height: u32,
    pub rotation_degrees: u16,
    pub rgba: Arc<[u8]>,
}

pub(super) type FrameSender = watch::Sender<Option<Arc<VideoFrame>>>;

fn preferred_video<K: Ord>(publications: impl Iterator<Item = (bool, K)>) -> Option<(bool, K)> {
    // Prefer a live publication, but keep a subscription through a mute when
    // there is no live alternative. The decoder stays stopped until unmute.
    publications.min()
}

fn subscription_update(wanted: bool, desired: bool, attached: bool) -> Option<bool> {
    // An SFU response to an earlier subscribe can attach a track after local
    // intent has already been cleared. Retire that track too.
    (wanted != desired || (!wanted && attached)).then_some(wanted)
}

pub(super) struct Viewing {
    pub target: Option<String>,
    state: FrameSender,
    source: TrackSource,
    task: Option<(TrackSid, JoinHandle<()>)>,
}

impl Viewing {
    pub fn new(state: FrameSender, source: TrackSource) -> Self {
        Self {
            target: None,
            state,
            source,
            task: None,
        }
    }

    pub async fn reconcile(&mut self, room: &Room, connected: bool) {
        self.reconcile_published(room, connected, None).await;
    }

    pub async fn reconcile_published(
        &mut self,
        room: &Room,
        connected: bool,
        published: Option<&TrackSid>,
    ) {
        let mut next = None;
        for participant in room.remote_participants().into_values() {
            let id = participant.identity().to_string();
            let publications = participant.track_publications();
            let videos = publications
                .values()
                .filter(|p| p.source() == self.source && p.kind() == TrackKind::Video);
            let selected = if connected && self.target.as_deref() == Some(id.as_str()) {
                preferred_video(videos.clone().map(|p| (p.is_muted(), p.sid())))
            } else {
                None
            };
            for p in videos {
                let sid = p.sid();
                let wanted = selected
                    .as_ref()
                    .is_some_and(|(_, selected)| selected == &sid);
                let track = p.track();
                // On TrackPublished the signaling callback is wired. Reassert
                // intent if an earlier scan raced ahead of that callback.
                if wanted && track.is_none() && published == Some(&sid) {
                    p.set_subscribed(true);
                } else if let Some(subscribed) =
                    subscription_update(wanted, p.is_desired(), track.is_some())
                {
                    p.set_subscribed(subscribed);
                }
                if wanted && !p.is_muted() {
                    if let Some(RemoteTrack::Video(track)) = track {
                        next = Some((id.clone(), sid, track));
                    }
                }
            }
        }
        if let Some((sid, job)) = &self.task {
            if !job.is_finished()
                && next
                    .as_ref()
                    .is_some_and(|(_, next_sid, _)| sid == next_sid)
            {
                return;
            }
        }
        self.stop().await;
        if let Some((id, sid, track)) = next {
            let track_sid = sid.to_string();
            let source = self.source;
            super::diagnostics::record(format_args!("video.sink_attached source={source:?}"));
            let state = self.state.clone();
            // Attach the sink during reconciliation, not when the decoder task
            // eventually gets polled. A quiet screen may produce few frames.
            let mut stream = NativeVideoStream::new(track.rtc_track());
            self.task = Some((
                sid,
                tokio::spawn(async move {
                    let mut first = true;
                    while let Some(frame) = stream.next().await {
                        let (width, height) = (frame.buffer.width(), frame.buffer.height());
                        if !(2..=8192).contains(&width) || !(2..=8192).contains(&height) {
                            continue;
                        }
                        let scale = (1920.0 / f64::from(width))
                            .min(1080.0 / f64::from(height))
                            .min(1.0);
                        let w = ((f64::from(width) * scale) as u32).max(2) & !1;
                        let h = ((f64::from(height) * scale) as u32).max(2) & !1;
                        let mut i420 = frame.buffer.to_i420();
                        let i420 = if (w, h) == (width, height) {
                            i420
                        } else {
                            i420.scale(w as i32, h as i32)
                        };
                        let mut rgba = vec![0; (w * h * 4) as usize];
                        i420.to_argb(VideoFormatType::ABGR, &mut rgba, w * 4, w as i32, h as i32);
                        let rotation_degrees = match frame.rotation {
                            VideoRotation::VideoRotation0 => 0,
                            VideoRotation::VideoRotation90 => 90,
                            VideoRotation::VideoRotation180 => 180,
                            VideoRotation::VideoRotation270 => 270,
                        };
                        if first {
                            super::diagnostics::record(format_args!(
                                "video.first_frame source={source:?}"
                            ));
                            first = false;
                        }
                        state.send_replace(Some(Arc::new(VideoFrame {
                            participant_id: id.clone(),
                            track_sid: track_sid.clone(),
                            width: w,
                            height: h,
                            rotation_degrees,
                            rgba: rgba.into(),
                        })));
                    }
                    super::diagnostics::record(format_args!(
                        "video.stream_ended source={source:?} received_frame={}",
                        !first
                    ));
                    state.send_replace(None);
                }),
            ));
        }
    }

    pub async fn stop(&mut self) {
        if let Some((_, task)) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
        if self.state.borrow().is_some() {
            self.state.send_replace(None);
        }
    }
}

impl Drop for Viewing {
    fn drop(&mut self) {
        if let Some((_, task)) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{preferred_video, subscription_update};

    #[test]
    fn muted_publication_does_not_hide_a_live_sibling() {
        let videos = [(false, "TR_c"), (true, "TR_a"), (false, "TR_b")];
        assert_eq!(preferred_video(videos.into_iter()), Some((false, "TR_b")));
        assert_eq!(
            preferred_video(videos.into_iter().rev()),
            Some((false, "TR_b"))
        );
        assert_eq!(
            preferred_video([(true, "TR_a")].into_iter()),
            Some((true, "TR_a"))
        );
        assert_eq!(preferred_video::<&str>(std::iter::empty()), None);
    }

    #[test]
    fn stale_attachment_is_released_even_after_intent_was_cleared() {
        assert_eq!(subscription_update(false, false, true), Some(false));
        assert_eq!(subscription_update(false, true, false), Some(false));
        assert_eq!(subscription_update(false, false, false), None);
        assert_eq!(subscription_update(true, false, false), Some(true));
        assert_eq!(subscription_update(true, true, false), None);
        assert_eq!(subscription_update(true, true, true), None);
    }
}
