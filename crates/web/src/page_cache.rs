//! Rendered public status pages, kept for a few seconds.
//!
//! An outage is when a status page gets its visitors, and building one
//! reads every listed monitor's bars and incidents. So visitors within
//! [`FRESH`] share one build, compressed once, and only one request at a
//! time builds a page: the storage pool stays free for the checks.
//!
//! The page's own row, and the URL of the theme it shows, are read on every
//! request and are part of what is compared, so publishing, unpublishing,
//! editing and theming a page show at once. Everything else (a status, an
//! incident, a note) shows within [`FRESH`], on top of the 30 seconds
//! browsers and shared caches may keep a page.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use uptimefish_api::ApiError;
use uptimefish_storage::{StatusPage, StatusPageId};

use crate::error::WebError;
use crate::gzip;

/// How long a built page is served as it is.
const FRESH: Duration = Duration::from_secs(5);
/// How old a page may be when building a newer one fails. Not for a database
/// that is away: then reading the page's row fails first.
const STALE: Duration = Duration::from_secs(30);
/// Most bytes kept, over all pages. A page of 300 monitors is about 4 MB.
const MAX_BYTES: usize = 32 << 20;

/// A page's bytes, plain and compressed.
#[derive(Debug, Clone)]
pub(crate) struct Rendered {
    pub html: Bytes,
    pub gzip: Bytes,
}

impl Rendered {
    pub(crate) fn new(html: String) -> Self {
        Self {
            gzip: gzip::compress(html.as_bytes(), gzip::FAST).into(),
            html: html.into(),
        }
    }

    fn len(&self) -> usize {
        self.html.len() + self.gzip.len()
    }
}

/// What a page is built from that is read on every request.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Source {
    pub page: StatusPage,
    /// The theme's stylesheet, whose URL answers only while it is current.
    pub theme_css: Option<String>,
}

#[derive(Debug)]
struct Entry {
    source: Source,
    built: Instant,
    body: Rendered,
}

#[derive(Debug, Default)]
struct Slot {
    entry: Mutex<Option<Entry>>,
    /// The last build that failed, for the requests that waited for it.
    failed: Mutex<Option<(Instant, ApiError)>>,
    /// Held by the request that builds the page.
    building: tokio::sync::Mutex<()>,
}

impl Slot {
    /// The page as built at most `max_age` ago, from this same source.
    fn get(&self, source: &Source, max_age: Duration) -> Option<Rendered> {
        let entry = self.entry.lock().unwrap_or_else(PoisonError::into_inner);
        entry
            .as_ref()
            .filter(|entry| entry.built.elapsed() < max_age && entry.source == *source)
            .map(|entry| entry.body.clone())
    }

    fn put(&self, source: Source, body: Rendered) {
        *self.entry.lock().unwrap_or_else(PoisonError::into_inner) = Some(Entry {
            source,
            built: Instant::now(),
            body,
        });
    }

    /// Why a build failed, if one did since `asked`.
    fn failed_since(&self, asked: Instant) -> Option<ApiError> {
        let failed = self.failed.lock().unwrap_or_else(PoisonError::into_inner);
        failed
            .as_ref()
            .filter(|(at, _)| *at >= asked)
            .map(|(_, error)| error.clone())
    }

    fn fail(&self, error: ApiError) {
        *self.failed.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), error));
    }

    /// When the page was built and its size, if there is one to serve.
    fn kept(&self) -> Option<(Instant, usize)> {
        let entry = self.entry.lock().unwrap_or_else(PoisonError::into_inner);
        entry
            .as_ref()
            .filter(|entry| entry.built.elapsed() < STALE)
            .map(|entry| (entry.built, entry.body.len()))
    }
}

/// A page, and whether it is served at a custom hostname's root, where its
/// links differ.
type Key = (StatusPageId, bool);

/// Shared by every clone.
#[derive(Debug, Clone, Default)]
pub(crate) struct PageCache {
    slots: Arc<Mutex<HashMap<Key, Arc<Slot>>>>,
}

impl PageCache {
    /// The page, from the last few seconds or from `build`.
    pub(crate) async fn get_or_build(
        &self,
        source: &Source,
        at_root: bool,
        build: impl Future<Output = Result<Rendered, WebError>>,
    ) -> Result<Rendered, WebError> {
        let asked = Instant::now();
        let slot = self.slot((source.page.id, at_root));
        if let Some(body) = slot.get(source, FRESH) {
            return Ok(body);
        }
        let _building = slot.building.lock().await;
        // Built, or failed, while this request waited. Trying again after a
        // failure would leave the last of many visitors waiting for each.
        if let Some(body) = slot.get(source, FRESH) {
            return Ok(body);
        }
        let error = match slot.failed_since(asked) {
            Some(error) => error.into(),
            None => match build.await {
                Ok(body) => {
                    slot.put(source.clone(), body.clone());
                    self.tidy();
                    return Ok(body);
                }
                Err(error) => {
                    tracing::warn!(%error, page = source.page.id.get(), "could not build a status page");
                    slot.fail(match &error {
                        WebError::Api(error) => error.clone(),
                        WebError::Render(_) => ApiError::internal(),
                    });
                    error
                }
            },
        };
        slot.get(source, STALE).ok_or(error)
    }

    fn slot(&self, key: Key) -> Arc<Slot> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(slots.entry(key).or_default())
    }

    /// Drops the pages too old to serve, then the oldest past [`MAX_BYTES`].
    fn tidy(&self) {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let mut kept: Vec<(Instant, usize, Key)> = slots
            .iter()
            .filter_map(|(key, slot)| slot.kept().map(|(built, len)| (built, len, *key)))
            .collect();
        kept.sort_unstable_by_key(|&(built, ..)| std::cmp::Reverse(built));
        let mut total = 0;
        let keep: HashSet<Key> = kept
            .into_iter()
            .take_while(|&(_, len, _)| {
                total += len;
                total <= MAX_BYTES
            })
            .map(|(.., key)| key)
            .collect();
        // One without a page to serve stays while a request builds it.
        slots.retain(|key, slot| {
            keep.contains(key) || (Arc::strong_count(slot) > 1 && slot.kept().is_none())
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use uptimefish_core::Timestamp;
    use uptimefish_storage::{AccountId, BarWindow, PageLook};

    use super::*;

    fn page(id: u64, title: &str) -> Source {
        let page = StatusPage {
            id: StatusPageId(id),
            account: AccountId(1),
            slug: "acme".into(),
            title: title.into(),
            description: String::new(),
            published: true,
            custom_hostname: None,
            bar_window: BarWindow::Hours24,
            look: PageLook::Fish,
            subscriptions_enabled: false,
            use_theme: false,
            created_at: Timestamp::from_unix_millis(0),
            updated_at: Timestamp::from_unix_millis(0),
        };
        Source {
            page,
            theme_css: None,
        }
    }

    /// Ages the page's entry by `by`.
    fn age(cache: &PageCache, source: &Source, by: Duration) {
        let slot = cache.slot((source.page.id, false));
        let mut entry = slot.entry.lock().unwrap();
        let entry = entry.as_mut().unwrap();
        entry.built = entry.built.checked_sub(by).unwrap();
    }

    #[tokio::test]
    async fn visitors_share_a_build() {
        let cache = PageCache::default();
        let page = page(1, "Acme");
        let builds = AtomicU32::new(0);
        let build = async || {
            let n = builds.fetch_add(1, Ordering::Relaxed) + 1;
            tokio::task::yield_now().await;
            Ok(Rendered::new(format!("build {n}")))
        };
        // The first visitors arrive together: one builds, the rest wait.
        let (a, b, c) = tokio::join!(
            cache.get_or_build(&page, false, build()),
            cache.get_or_build(&page, false, build()),
            cache.get_or_build(&page, false, build()),
        );
        for body in [a, b, c] {
            assert_eq!(body.unwrap().html, "build 1");
        }
        // A custom hostname's page has other links.
        let root = cache.get_or_build(&page, true, build()).await.unwrap();
        assert_eq!(root.html, "build 2");

        age(&cache, &page, FRESH);
        let next = cache.get_or_build(&page, false, build()).await.unwrap();
        assert_eq!(next.html, "build 3");
    }

    #[tokio::test]
    async fn an_edited_page_shows_at_once() {
        let cache = PageCache::default();
        let build = async |text: &str| Ok(Rendered::new(text.to_owned()));
        cache
            .get_or_build(&page(1, "Acme"), false, build("old"))
            .await
            .unwrap();
        let edited = cache
            .get_or_build(&page(1, "Acme status"), false, build("new"))
            .await
            .unwrap();
        assert_eq!(edited.html, "new");
        // So does another theme, as the old one's stylesheet is gone.
        let mut themed = page(1, "Acme status");
        themed.theme_css = Some("/theme/1/new.css".into());
        let themed = cache
            .get_or_build(&themed, false, build("themed"))
            .await
            .unwrap();
        assert_eq!(themed.html, "themed");
    }

    /// Requests that waited for a build get its page, however recent the one
    /// before it, or its failure: none starts another.
    #[tokio::test]
    async fn waiting_visitors_share_how_the_build_ended() {
        let cache = PageCache::default();
        let page = page(1, "Acme");
        let builds = AtomicU32::new(0);
        let build = async |fails: bool| {
            let n = builds.fetch_add(1, Ordering::Relaxed) + 1;
            tokio::task::yield_now().await;
            if fails {
                Err(WebError::from(ApiError::internal()))
            } else {
                Ok(Rendered::new(format!("build {n}")))
            }
        };
        let (a, b, c) = tokio::join!(
            cache.get_or_build(&page, false, build(true)),
            cache.get_or_build(&page, false, build(true)),
            cache.get_or_build(&page, false, build(true)),
        );
        assert!(a.is_err() && b.is_err() && c.is_err());
        assert_eq!(builds.load(Ordering::Relaxed), 1);

        // The next visitor tries again.
        let next = cache.get_or_build(&page, false, build(false)).await;
        assert_eq!(next.unwrap().html, "build 2");

        age(&cache, &page, FRESH);
        let (a, b) = tokio::join!(
            cache.get_or_build(&page, false, build(false)),
            cache.get_or_build(&page, false, build(false)),
        );
        assert_eq!(a.unwrap().html, "build 3");
        assert_eq!(b.unwrap().html, "build 3", "not the page before it");
    }

    #[tokio::test]
    async fn a_failed_build_serves_the_last_page_for_a_while() {
        let cache = PageCache::default();
        let page = page(1, "Acme");
        let fail = async || Err(WebError::not_found());
        assert!(cache.get_or_build(&page, false, fail()).await.is_err());
        cache
            .get_or_build(&page, false, async { Ok(Rendered::new("good".into())) })
            .await
            .unwrap();
        age(&cache, &page, FRESH);
        let body = cache.get_or_build(&page, false, fail()).await.unwrap();
        assert_eq!(body.html, "good");
        age(&cache, &page, STALE);
        assert!(cache.get_or_build(&page, false, fail()).await.is_err());
    }

    #[tokio::test]
    async fn old_and_surplus_pages_are_dropped() {
        let cache = PageCache::default();
        let add = async |id: u64, bytes: usize| {
            let body = Rendered {
                html: vec![b' '; bytes].into(),
                gzip: Bytes::new(),
            };
            let page = page(id, "Acme");
            let got = cache.get_or_build(&page, false, async { Ok(body) }).await;
            assert_eq!(got.unwrap().html.len(), bytes);
        };
        let kept = || {
            let slots = cache.slots.lock().unwrap();
            let mut ids: Vec<u64> = slots.keys().map(|(id, _)| id.get()).collect();
            ids.sort_unstable();
            ids
        };
        add(1, 100).await;
        add(2, 100).await;
        age(&cache, &page(1, "Acme"), STALE);
        add(3, 100).await;
        assert_eq!(kept(), [2, 3]);

        age(&cache, &page(2, "Acme"), FRESH);
        add(4, MAX_BYTES - 100).await;
        assert_eq!(kept(), [3, 4]);
        add(5, MAX_BYTES + 1).await;
        assert!(
            kept().is_empty(),
            "a page over the limit is served, not kept"
        );
    }
}
