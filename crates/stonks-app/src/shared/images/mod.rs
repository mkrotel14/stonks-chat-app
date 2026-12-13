//! Account-scoped image cache. Completed textures survive channel navigation;
//! pending work follows active surfaces. Four workers, bounded decoded LRU,
//! explicit retries and identity-checked completions keep memory/work bounded.
use crate::runtime::spawn_core;
use crate::session::Session;
use futures_util::future::{AbortHandle, Abortable};
use gpui_kit::{Context, Entity, EventEmitter, RenderImage, Subscription, Task};
use std::{collections::HashSet, sync::Arc};
use stonks_core::{http::HttpPolicy, media};

mod cache;
mod decode;
use cache::Cache;
pub use cache::ImageLoadState;

/// Local selection previews share the bounded animation decoder. Only frames
/// cross back to GPUI; callers construct RenderImage on the UI executor.
pub(crate) async fn preview_frames(bytes: Vec<u8>, edge: u32) -> Option<Vec<image::Frame>> {
    spawn_core(async move {
        tokio::task::spawn_blocking(move || {
            decode::decode(&bytes, edge).map(|decoded| decoded.frames)
        })
        .await
        .ok()
        .flatten()
    })
    .await
}

pub fn attachment_url(file: &stonks_core::messages::models::TimelineAttachment) -> Option<&str> {
    if matches!(file.content_type.as_str(), "image/gif" | "image/webp") {
        file.original_url.as_deref().or(file.url.as_deref())
    } else {
        file.url.as_deref().or(file.original_url.as_deref())
    }
}

const MAX_ENTRIES: usize = 256;
const MAX_PENDING: usize = 16;
const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;

struct Cancel(AbortHandle);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.abort();
    }
}
struct Work {
    _cancel: Cancel,
    _task: Task<()>,
}

pub(crate) enum ImageChange {
    Reset,
    // `get` can fall back to any cached edge of the same URL.
    Urls(Vec<String>),
    // None means the bounded set of waiting URLs overflowed.
    RetryAvailable(Option<Vec<String>>),
}

pub struct Images {
    policy: Arc<HttpPolicy>,
    cache: Cache<Arc<RenderImage>, Work>,
    reads: Option<HashSet<(String, u32)>>,
    waiting_urls: Option<HashSet<String>>,
    workers: Arc<tokio::sync::Semaphore>,
    _session: Subscription,
}

impl EventEmitter<ImageChange> for Images {}

fn identity(session: &Session) -> Option<(String, String)> {
    session
        .snapshot
        .as_ref()
        .zip(session.server.as_ref())
        .map(|(snapshot, server)| {
            (
                server.deployment_url.clone(),
                snapshot.current_user.id.clone(),
            )
        })
}
fn key(url: &str, edge: u32) -> String {
    format!("{edge}:{url}")
}

impl Images {
    pub fn new(policy: Arc<HttpPolicy>, session: &Entity<Session>, cx: &mut Context<Self>) -> Self {
        let mut cache = Cache::new(MAX_ENTRIES, MAX_CACHE_BYTES, MAX_PENDING);
        cache.activate(identity(session.read(cx)));
        let observe = cx.observe(session, |this, session, cx| {
            if this.cache.activate(identity(session.read(cx))) {
                this.waiting_urls = Some(HashSet::new());
                cx.emit(ImageChange::Reset);
                cx.notify();
            }
        });
        Self {
            policy,
            cache,
            reads: None,
            waiting_urls: Some(HashSet::new()),
            workers: Arc::new(tokio::sync::Semaphore::new(4)),
            _session: observe,
        }
    }

    /// Active scopes protect their cache entries preferentially and own pending
    /// requests. Completed entries remain reusable after a scope navigates away.
    pub fn set_sources(
        &mut self,
        scope: &'static str,
        sources: impl IntoIterator<Item = (String, u32)>,
    ) {
        self.cache.set_sources(
            scope,
            sources.into_iter().map(|(url, edge)| key(&url, edge)),
        );
    }

    /// Unmount a surface without walking pending entries on subsequent draws.
    pub(crate) fn clear_sources(&mut self, scope: &'static str) {
        self.cache.clear_sources(scope);
    }

    pub(crate) fn has_source(&self, scope: &'static str, url: &str, edge: u32) -> bool {
        self.cache.has_source(scope, &key(url, edge))
    }

    // A synchronous row-render callback may update this entity any number of
    // times. Capture its reads without holding an entity borrow across it.
    pub(crate) fn begin_reads(&mut self) {
        assert!(self.reads.is_none(), "nested image read capture");
        self.reads = Some(HashSet::new());
    }

    pub(crate) fn end_reads(&mut self) -> HashSet<(String, u32)> {
        self.reads.take().expect("active image read capture")
    }

    fn emit_changes(&mut self, cx: &mut Context<Self>) {
        let mut urls: Vec<_> = self
            .cache
            .take_changed_keys()
            .into_iter()
            .filter_map(|key| key.split_once(':').map(|(_, url)| url.to_owned()))
            .collect();
        if !urls.is_empty() {
            urls.sort_unstable();
            urls.dedup();
            cx.emit(ImageChange::Urls(urls));
        }
    }

    fn wake_waiting(&mut self, cx: &mut Context<Self>) {
        match self.waiting_urls.replace(HashSet::new()) {
            Some(urls) if urls.is_empty() => {}
            urls => cx.emit(ImageChange::RetryAvailable(
                urls.map(|urls| urls.into_iter().collect()),
            )),
        }
    }

    pub fn state(&self, url: Option<&str>, edge: u32) -> ImageLoadState {
        url.map_or(ImageLoadState::Missing, |url| {
            self.cache.state(&key(url, edge))
        })
    }

    /// A warm hit returns the same decoded texture synchronously, without a
    /// request, decode job, loading frame or replacement image identity.
    pub fn get(
        &mut self,
        url: Option<&str>,
        edge: u32,
        cx: &mut Context<Self>,
    ) -> Option<Arc<RenderImage>> {
        let url = url?;
        if let Some(reads) = &mut self.reads {
            reads.insert((url.to_owned(), edge));
        }
        let key = key(url, edge);
        if let Some(image) = self.cache.get(&key) {
            return Some(image);
        }
        let fallback = self.cache.get_matching(|key| {
            key.split_once(':')
                .is_some_and(|(_, cached_url)| cached_url == url)
        });
        if self.cache.state(&key) != ImageLoadState::Missing {
            return fallback;
        }
        let ticket = self.cache.reserve(key);
        // Reservation can evict a usable same-URL fallback or a failed entry
        // even before the new request completes.
        self.emit_changes(cx);
        let Some(ticket) = ticket else {
            if self.cache.is_active() {
                if let Some(urls) = &mut self.waiting_urls {
                    urls.insert(url.to_owned());
                    if urls.len() > MAX_ENTRIES {
                        self.waiting_urls = None;
                    }
                }
            }
            return fallback;
        };
        let policy = self.policy.clone();
        let workers = self.workers.clone();
        let request_url = url.to_owned();
        let (abort, registration) = AbortHandle::new_pair();
        let completion = ticket.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = spawn_core(Abortable::new(
                async move {
                    let permit = workers.acquire_owned().await.ok()?;
                    let bytes = media::fetch_image(&policy, &request_url).await.ok()?;
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        decode::decode(&bytes, edge)
                    })
                    .await
                    .ok()
                    .flatten()
                },
                registration,
            ))
            .await
            .ok()
            .flatten();
            this.update(cx, |this, cx| {
                let result = result
                    .map(|decoded| (Arc::new(RenderImage::new(decoded.frames)), decoded.bytes));
                if this.cache.complete(&completion, result) {
                    this.emit_changes(cx);
                    this.wake_waiting(cx);
                    cx.notify();
                }
            })
            .ok();
        });
        self.cache.attach(
            &ticket,
            Work {
                _cancel: Cancel(abort),
                _task: task,
            },
        );
        fallback
    }

    pub fn failed(&self, url: Option<&str>, edge: u32) -> bool {
        self.state(url, edge) == ImageLoadState::Failed
    }
    pub fn retry(&mut self, url: &str, edge: u32, cx: &mut Context<Self>) {
        let key = key(url, edge);
        let was_pending = self.cache.state(&key) == ImageLoadState::Loading;
        self.cache.retry(key);
        self.emit_changes(cx);
        if was_pending {
            self.wake_waiting(cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::decode::decode;
    use std::io::Cursor;
    #[test]
    fn decodes_bgra_and_rejects_invalid_data() {
        let mut bytes = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(2, 1, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let decoded = decode(bytes.get_ref(), 1280).unwrap();
        assert_eq!(
            decoded.frames[0].buffer().get_pixel(0, 0).0,
            [0, 0, 255, 255]
        );
        assert_eq!(decoded.bytes, 8);
        assert!(decode(b"not an image", 1280).is_none());
    }
    #[test]
    fn bounds_decoded_dimensions_and_thumbnail_size() {
        let mut bytes = Cursor::new(Vec::new());
        image::RgbaImage::new(5000, 1)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        assert!(decode(bytes.get_ref(), 80).is_none());
        let mut bytes = Cursor::new(Vec::new());
        image::RgbaImage::new(200, 100)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let decoded = decode(bytes.get_ref(), 80).unwrap();
        assert_eq!(decoded.frames[0].buffer().dimensions(), (80, 40));
        assert_eq!(decoded.bytes, 80 * 40 * 4);
    }
}
