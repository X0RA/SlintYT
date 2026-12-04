//! Profile pictures, downloaded the first time the UI draws one.
//!
//! Rows only carry the avatar URL. The UI asks for the image through
//! `avatar-image(url, epoch)`, and each finished download bumps the epoch so
//! every avatar binding re-reads the cache.
use super::*;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    time::Instant,
};

const LIMIT: usize = 512;
const RETRY_AFTER: Duration = Duration::from_secs(30);

struct LruCache<V> {
    entries: HashMap<String, (V, u64)>,
    tick: u64,
    limit: usize,
}

impl<V> LruCache<V> {
    fn new(limit: usize) -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
            limit,
        }
    }

    fn get(&mut self, key: &str) -> Option<&V> {
        let tick = self.next_tick();
        let entry = self.entries.get_mut(key)?;
        entry.1 = tick;
        Some(&entry.0)
    }

    fn insert(&mut self, key: String, value: V) {
        let tick = self.next_tick();
        if !self.entries.contains_key(&key)
            && self.entries.len() >= self.limit
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, seen))| *seen)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(key, (value, tick));
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }
}

struct Avatars {
    images: LruCache<slint::Image>,
    // Downloads currently in flight.
    requested: HashSet<String>,
    // Recently failed URLs, retried after RETRY_AFTER so transient outages recover.
    failed: HashMap<String, Instant>,
    // Whether a cooldown wakeup is already scheduled to re-evaluate visible bindings.
    retry_scheduled: bool,
    // Channel ID to avatar URL, for rows such as playlist entries that arrive without one.
    channels: LruCache<String>,
}

impl Default for Avatars {
    fn default() -> Self {
        Self {
            images: LruCache::new(LIMIT),
            requested: HashSet::new(),
            failed: HashMap::new(),
            retry_scheduled: false,
            channels: LruCache::new(LIMIT * 4),
        }
    }
}

impl Avatars {
    fn can_request(&mut self, url: &str, now: Instant) -> bool {
        if let Some(&at) = self.failed.get(url) {
            if now.saturating_duration_since(at) < RETRY_AFTER {
                return false;
            }
            self.failed.remove(url);
        }
        self.requested.insert(url.to_owned())
    }

    fn record_failure(&mut self, url: String, now: Instant) {
        self.requested.remove(&url);
        if !self.failed.contains_key(&url) && self.failed.len() >= LIMIT {
            self.failed
                .retain(|_, at| now.saturating_duration_since(*at) < RETRY_AFTER);
            if self.failed.len() >= LIMIT
                && let Some(oldest) = self
                    .failed
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(k, _)| k.clone())
            {
                self.failed.remove(&oldest);
            }
        }
        self.failed.insert(url, now);
    }
}

thread_local! {
    static AVATARS: RefCell<Avatars> = RefCell::default();
}

thread_local! {
    static EPOCH_TIMER: slint::Timer = slint::Timer::default();
    static EPOCH_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn bump_avatar_epoch_coalesced(app: &AppWindow) {
    EPOCH_PENDING.with(|pending| {
        if !pending.replace(true) {
            let weak = app.as_weak();
            EPOCH_TIMER.with(|timer| {
                timer.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(33),
                    move || {
                        EPOCH_PENDING.with(|p| p.set(false));
                        if let Some(app) = weak.upgrade() {
                            let state = app.global::<AppState>();
                            state.set_avatar_epoch(state.get_avatar_epoch().wrapping_add(1));
                        }
                    },
                );
            });
        }
    });
}

pub(super) fn wire(app: &AppWindow, runtime: tokio::runtime::Handle) {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client with no redirects");
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
    let weak = app.as_weak();
    app.global::<AppState>()
        .on_avatar_image(move |url, _epoch| {
            if url.is_empty() {
                return slint::Image::default();
            }
            AVATARS.with_borrow_mut(|avatars| {
                if let Some(image) = avatars.images.get(url.as_str()) {
                    return image.clone();
                }
                if avatars.can_request(url.as_str(), Instant::now()) {
                    let (weak, http, semaphore, retry_runtime, url) = (
                        weak.clone(),
                        http.clone(),
                        semaphore.clone(),
                        runtime.clone(),
                        url.to_string(),
                    );
                    runtime.spawn(async move {
                        let Ok(_permit) = semaphore.acquire_owned().await else {
                            return;
                        };
                        let result = youtube::download_thumbnail(&http, &url).await;
                        let retry_weak = weak.clone();
                        update(&weak, move |app| {
                            let (loaded, schedule_retry) =
                                AVATARS.with_borrow_mut(|avatars| match result {
                                    Ok(pixels) => {
                                        avatars.requested.remove(&url);
                                        avatars.failed.remove(&url);
                                        avatars.images.insert(url, thumbnail_image(&pixels));
                                        (true, false)
                                    }
                                    Err(_) => {
                                        avatars.record_failure(url, Instant::now());
                                        let schedule = !avatars.retry_scheduled;
                                        if schedule {
                                            avatars.retry_scheduled = true;
                                        }
                                        (false, schedule)
                                    }
                                });
                            if loaded {
                                bump_avatar_epoch_coalesced(&app);
                            } else if schedule_retry {
                                retry_runtime.spawn(async move {
                                    tokio::time::sleep(RETRY_AFTER).await;
                                    update(&retry_weak, move |app| {
                                        AVATARS.with_borrow_mut(|avatars| {
                                            avatars.retry_scheduled = false;
                                        });
                                        let state = app.global::<AppState>();
                                        state.set_avatar_epoch(
                                            state.get_avatar_epoch().wrapping_add(1),
                                        );
                                    });
                                });
                            }
                        });
                    });
                }
                slint::Image::default()
            })
        });
}

/// Forgets every downloaded avatar, for Settings → Storage. Channel avatar
/// URLs are kept, so rows can download them again. Runs on the UI thread.
pub(super) fn clear() {
    AVATARS.with_borrow_mut(|avatars| {
        avatars.images = LruCache::new(LIMIT);
        avatars.failed.clear();
    });
}

/// Remembers a channel's avatar, or fills in one seen earlier when the row has none.
pub(super) fn channel_avatar(channel_id: &str, avatar: String) -> String {
    if channel_id.is_empty() {
        return avatar;
    }
    AVATARS.with_borrow_mut(|avatars| {
        if avatar.is_empty() {
            return avatars
                .channels
                .get(channel_id)
                .cloned()
                .unwrap_or_default();
        }
        avatars.channels.insert(channel_id.into(), avatar.clone());
        avatar
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_cache_evicts_least_recently_used_entry() {
        let mut cache = LruCache::new(2);
        cache.insert("a".into(), 1);
        cache.insert("b".into(), 2);
        assert_eq!(cache.get("a"), Some(&1));
        cache.insert("c".into(), 3);
        assert_eq!(cache.get("a"), Some(&1));
        assert_eq!(cache.get("b"), None);
        assert_eq!(cache.get("c"), Some(&3));
    }

    #[test]
    fn failed_downloads_retry_after_cooldown() {
        let mut avatars = Avatars::default();
        let start = Instant::now();
        assert!(avatars.can_request("https://example.com/a.png", start));
        assert!(!avatars.can_request("https://example.com/a.png", start));
        avatars.record_failure("https://example.com/a.png".into(), start);
        assert!(!avatars.can_request("https://example.com/a.png", start + Duration::from_secs(5)));
        assert!(avatars.can_request("https://example.com/a.png", start + RETRY_AFTER));
    }
}
