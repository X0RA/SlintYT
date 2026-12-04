//! Twitch videos watched or bookmarked here, channels followed, and recent
//! searches. Twitch has no account in the app, so all of it stays on this
//! computer, in one file in the config folder.
use crate::twitch::SearchResult;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

/// Videos only watched, and not bookmarked, are forgotten oldest first past this.
const WATCHED_LIMIT: usize = 1000;
/// Starting over is more useful than resuming a few seconds in, or at the credits.
const RESUME_AFTER: f64 = 10.;
const RESUME_BEFORE_END: f64 = 30.;
const SEARCH_LIMIT: usize = 12;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    pub video: SearchResult,
    /// Seconds into the video, and its length as the player measured it.
    pub position: f64,
    pub length: f64,
    pub watched_at: u64,
    pub bookmarked_at: Option<u64>,
}

impl Entry {
    fn length(&self) -> f64 {
        if self.length > 0. {
            self.length
        } else {
            self.video.seconds as f64
        }
    }
}

/// A followed channel, as its page showed it when it was followed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Follow {
    pub login: String,
    pub name: String,
    pub picture: String,
    pub followed_at: u64,
    /// The newest video ID when the channel was last opened. Twitch's video
    /// IDs only grow, so larger ones are new. None until first checked.
    pub seen: Option<u64>,
}

/// `mode` follows the search radio: 0 for videos, 1 for users.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecentSearch {
    pub query: String,
    pub mode: i32,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    videos: BTreeMap<String, Entry>,
    follows: BTreeMap<String, Follow>,
    searches: Vec<RecentSearch>,
}

#[derive(Default)]
pub struct Library {
    path: Option<PathBuf>,
    videos: BTreeMap<String, Entry>,
    follows: BTreeMap<String, Follow>,
    searches: Vec<RecentSearch>,
}

static LIBRARY: LazyLock<Mutex<Library>> = LazyLock::new(|| {
    Mutex::new(
        crate::config::Store::new()
            .map(|store| Library::load(store.directory().join("twitch-library.json")))
            .unwrap_or_default(),
    )
});

/// The library shared by the Twitch pages and the player.
pub fn shared() -> std::sync::MutexGuard<'static, Library> {
    LIBRARY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Accepts the player's `twitch:123` as well as a bare `123`.
fn key(id: &str) -> Option<&str> {
    let id = id.strip_prefix("twitch:").unwrap_or(id);
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

struct WriteJob {
    path: PathBuf,
    saved: Saved,
    reply: Option<std::sync::mpsc::SyncSender<Result<()>>>,
}

enum WriterMsg {
    Write(WriteJob),
    Flush(std::sync::mpsc::SyncSender<()>),
}

static WRITER: std::sync::OnceLock<std::sync::mpsc::Sender<WriterMsg>> = std::sync::OnceLock::new();

fn writer_tx() -> &'static std::sync::mpsc::Sender<WriterMsg> {
    WRITER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<WriterMsg>();
        let _ = std::thread::Builder::new()
            .name("twitch-library-writer".into())
            .spawn(move || {
                let mut pending: Option<WriterMsg> = None;
                loop {
                    let msg = match pending.take() {
                        Some(msg) => msg,
                        None => match rx.recv() {
                            Ok(msg) => msg,
                            Err(_) => break,
                        },
                    };
                    match msg {
                        WriterMsg::Flush(done) => {
                            let _ = done.send(());
                        }
                        WriterMsg::Write(mut job) => {
                            // Coalesce consecutive background saves for the same path,
                            // preserving FIFO order with synchronous saves, flushes, and other paths.
                            if job.reply.is_none() {
                                while let Ok(newer) = rx.try_recv() {
                                    match newer {
                                        WriterMsg::Write(next_job)
                                            if next_job.reply.is_none()
                                                && next_job.path == job.path =>
                                        {
                                            job = next_job;
                                        }
                                        other => {
                                            pending = Some(other);
                                            break;
                                        }
                                    }
                                }
                            }
                            let result = write(&job.path, &job.saved);
                            if let Some(reply) = job.reply {
                                let _ = reply.send(result);
                            }
                        }
                    }
                }
            });
        tx
    })
}

/// Waits for any queued background saves to finish before process exit.
pub fn flush() {
    let Some(tx) = WRITER.get() else {
        return;
    };
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
    if tx.send(WriterMsg::Flush(done_tx)).is_ok() {
        let _ = done_rx.recv_timeout(std::time::Duration::from_secs(5));
    }
}

impl Library {
    /// A missing or unreadable file starts an empty library. If an existing
    /// file is corrupt, backs it up before starting fresh so data is not
    /// silently lost on the next save.
    pub fn load(path: PathBuf) -> Self {
        let saved = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Saved>(&bytes) {
                Ok(saved) => saved,
                Err(err) => {
                    eprintln!("Twitch library at {} is unreadable: {err}", path.display());
                    if !bytes.is_empty() {
                        let backup = path.with_extension("corrupt.json");
                        if !backup.exists() {
                            let _ = fs::copy(&path, &backup);
                        }
                    }
                    Saved::default()
                }
            },
            Err(_) => Saved::default(),
        };
        Self {
            path: Some(path),
            videos: saved
                .videos
                .into_iter()
                .filter(|(id, _)| key(id).is_some())
                .collect(),
            follows: saved
                .follows
                .into_iter()
                .filter(|(login, _)| valid_login(login))
                .collect(),
            searches: saved.searches,
        }
    }

    /// Keeps a video's title, picture and so on for the bookmarks list. Its
    /// progress and bookmark are left alone.
    pub fn remember(&mut self, mut video: SearchResult) {
        let Some(id) = key(&video.id).map(str::to_owned) else {
            return;
        };
        video.id = id.clone();
        let entry = self.videos.entry(id).or_default();
        // A user's video list leaves out the channel, which search includes.
        if video.subtitle.is_empty() {
            video.subtitle = std::mem::take(&mut entry.video.subtitle);
        }
        entry.video = video;
    }

    pub fn known(&self, id: &str) -> bool {
        key(id).is_some_and(|id| self.videos.contains_key(id))
    }

    /// Returns whether anything changed, so unchanged ticks skip the disk.
    pub fn record(&mut self, id: &str, position: f64, length: f64, now: u64) -> bool {
        let Some(entry) = key(id).and_then(|id| self.videos.get_mut(id)) else {
            return false;
        };
        if !position.is_finite() || position < 0. {
            return false;
        }
        let length = if length.is_finite() && length > 0. {
            length
        } else {
            entry.length
        };
        if (entry.position - position).abs() < 1. && entry.length == length {
            return false;
        }
        entry.position = position;
        entry.length = length;
        entry.watched_at = now;
        true
    }

    /// Returns whether the video is bookmarked now, or None for a video this
    /// library has never seen.
    pub fn toggle_bookmark(&mut self, id: &str, now: u64) -> Option<bool> {
        let entry = self.videos.get_mut(key(id)?)?;
        entry.bookmarked_at = match entry.bookmarked_at {
            Some(_) => None,
            None => Some(now),
        };
        Some(entry.bookmarked_at.is_some())
    }

    /// Forgets every saved position, keeping bookmarks, follows and searches.
    /// Returns whether anything changed.
    pub fn clear_progress(&mut self) -> bool {
        // Entries stay in memory, so a video playing now keeps recording;
        // saving drops the ones that are neither watched nor bookmarked.
        let mut changed = false;
        for entry in self.videos.values_mut() {
            if entry.watched_at > 0 || entry.position > 0. {
                entry.position = 0.;
                entry.watched_at = 0;
                changed = true;
            }
        }
        changed
    }

    pub fn bookmarked(&self, id: &str) -> bool {
        self.entry(id).is_some_and(|e| e.bookmarked_at.is_some())
    }

    /// Percent watched, or 0 for a video never played here.
    pub fn progress(&self, id: &str) -> f32 {
        self.entry(id)
            .filter(|e| e.watched_at > 0 && e.length() > 0.)
            .map_or(0., |e| {
                (e.position / e.length() * 100.).clamp(0., 100.) as f32
            })
    }

    /// Where to pick a video back up, unless it barely started or was finished.
    pub fn resume(&self, id: &str) -> Option<f64> {
        let entry = self.entry(id)?;
        let length = entry.length();
        (entry.position >= RESUME_AFTER
            && (length <= 0. || entry.position < length - RESUME_BEFORE_END))
            .then_some(entry.position)
    }

    pub fn bookmarks(&self) -> Vec<Entry> {
        self.videos
            .values()
            .filter(|e| e.bookmarked_at.is_some())
            .cloned()
            .collect()
    }

    /// Watched VODs, most recently watched first.
    pub fn watched(&self) -> Vec<Entry> {
        let mut entries: Vec<_> = self
            .videos
            .values()
            .filter(|e| e.watched_at > 0)
            .cloned()
            .collect();
        entries.sort_by_key(|e| std::cmp::Reverse(e.watched_at));
        entries
    }

    fn entry(&self, id: &str) -> Option<&Entry> {
        self.videos.get(key(id)?)
    }

    /// Returns whether the channel is followed now.
    pub fn toggle_follow(&mut self, mut follow: Follow, now: u64) -> bool {
        if !valid_login(&follow.login) {
            return false;
        }
        if self.follows.remove(&follow.login).is_some() {
            return false;
        }
        follow.followed_at = now;
        follow.seen = None;
        self.follows.insert(follow.login.clone(), follow);
        true
    }

    /// Restores a follow entry after a failed save rollback.
    pub fn restore_follow(&mut self, login: &str, previous: Option<Follow>) {
        match previous {
            Some(follow) if valid_login(&follow.login) => {
                self.follows.insert(follow.login.clone(), follow);
            }
            _ => {
                self.follows.remove(login);
            }
        }
    }

    pub fn following(&self, login: &str) -> bool {
        self.follows.contains_key(login)
    }

    pub fn follow(&self, login: &str) -> Option<&Follow> {
        self.follows.get(login)
    }

    pub fn follows(&self) -> Vec<Follow> {
        self.follows.values().cloned().collect()
    }

    /// Records the newest video as seen. Returns whether anything changed.
    pub fn mark_seen(&mut self, login: &str, newest: u64) -> bool {
        match self.follows.get_mut(login) {
            Some(follow) if follow.seen < Some(newest) => {
                follow.seen = Some(newest);
                true
            }
            _ => false,
        }
    }

    /// A repeated search moves to the front instead of appearing twice.
    pub fn add_search(&mut self, query: &str, mode: i32) {
        let query = query.trim();
        if query.is_empty() {
            return;
        }
        self.searches
            .retain(|s| s.mode != mode || !s.query.eq_ignore_ascii_case(query));
        self.searches.insert(
            0,
            RecentSearch {
                query: query.into(),
                mode,
            },
        );
        self.searches.truncate(SEARCH_LIMIT);
    }

    pub fn remove_search(&mut self, index: usize) {
        if index < self.searches.len() {
            self.searches.remove(index);
        }
    }

    pub fn clear_searches(&mut self) {
        self.searches.clear();
    }

    pub fn searches(&self) -> &[RecentSearch] {
        &self.searches
    }

    pub fn save(&mut self) -> Result<()> {
        let Some((path, saved)) = self.snapshot_for_save() else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        writer_tx()
            .send(WriterMsg::Write(WriteJob {
                path,
                saved,
                reply: Some(reply_tx),
            }))
            .map_err(|_| anyhow::anyhow!("Could not save your Twitch library."))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("Could not save your Twitch library."))?
    }

    /// Queues a serialized write on the dedicated background writer thread so UI
    /// timers never block on JSON serialization or `fsync`, while staying ordered
    /// with synchronous `save()` calls.
    pub fn save_in_background(&mut self) {
        let Some((path, saved)) = self.snapshot_for_save() else {
            return;
        };
        let _ = writer_tx().send(WriterMsg::Write(WriteJob {
            path,
            saved,
            reply: None,
        }));
    }

    fn snapshot_for_save(&mut self) -> Option<(PathBuf, Saved)> {
        self.prune();
        let path = self.path.clone()?;
        let videos = self
            .videos
            .iter()
            .filter(|(_, e)| e.bookmarked_at.is_some() || e.watched_at > 0)
            .map(|(id, e)| (id.clone(), e.clone()))
            .collect();
        Some((
            path,
            Saved {
                videos,
                follows: self.follows.clone(),
                searches: self.searches.clone(),
            },
        ))
    }

    /// Drops the oldest watched videos past the cap. Unwatched in-memory entries
    /// stay until recorded or dropped on reload so playback isn't forgotten before
    /// its first progress tick.
    fn prune(&mut self) {
        let mut watched: Vec<_> = self
            .videos
            .iter()
            .filter(|(_, e)| e.bookmarked_at.is_none() && e.watched_at > 0)
            .map(|(id, e)| (e.watched_at, id.clone()))
            .collect();
        if watched.len() > WATCHED_LIMIT {
            watched.sort();
            for (_, id) in &watched[..watched.len() - WATCHED_LIMIT] {
                self.videos.remove(id);
            }
        }
    }
}

/// Twitch logins are short and only use letters, digits and underscores.
fn valid_login(login: &str) -> bool {
    (1..=25).contains(&login.len())
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// How many of a channel's newest video IDs are newer than the one last seen.
pub fn new_videos(ids: &[u64], seen: Option<u64>) -> usize {
    seen.map_or(0, |seen| ids.iter().filter(|id| **id > seen).count())
}

fn write(path: &Path, saved: &Saved) -> Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("Could not create the SlintYT config folder.")?;
    }
    let bytes = serde_json::to_vec(saved)?;
    let stem = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("twitch");
    let pid = std::process::id();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_file_name(format!("{stem}.{pid}.{seq}.json.tmp"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .context("Could not save your Twitch library.")?;
    if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&temporary);
        return Err(err).context("Could not save your Twitch library.");
    }
    drop(file);
    if let Err(err) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(err).context("Could not save your Twitch library.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(id: &str, seconds: u64) -> SearchResult {
        SearchResult {
            id: id.into(),
            title: format!("VOD {id}"),
            subtitle: "Runner".into(),
            seconds,
            ..SearchResult::default()
        }
    }

    #[test]
    fn progress_and_bookmarks_survive_a_reload() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("nested/twitch-library.json");
        let mut library = Library::load(path.clone());
        library.remember(video("1", 3600));
        library.remember(video("2", 600));
        library.remember(video("3", 600));
        assert!(library.record("twitch:1", 1800., 3600., 10));
        assert!(!library.record("1", 1800.4, 3600., 11));
        assert_eq!(library.toggle_bookmark("2", 20), Some(true));
        assert_eq!(library.toggle_bookmark("9", 20), None);
        library.save().unwrap();
        let library = Library::load(path);
        assert_eq!(library.progress("twitch:1"), 50.);
        assert_eq!(library.resume("1"), Some(1800.));
        assert!(library.bookmarked("2") && !library.bookmarked("1"));
        // Only looked up, so it was not kept.
        assert!(!library.known("3"));
        assert_eq!(library.bookmarks().len(), 1);
    }

    #[test]
    fn clearing_progress_keeps_bookmarks_and_follows() {
        let mut library = Library::default();
        library.remember(video("1", 3600));
        library.remember(video("2", 600));
        library.record("1", 1800., 3600., 10);
        library.record("2", 300., 600., 10);
        library.toggle_bookmark("2", 20);
        assert!(library.toggle_follow(
            Follow {
                login: "runner".into(),
                ..Follow::default()
            },
            30
        ));
        assert!(library.clear_progress());
        assert!(!library.clear_progress());
        assert_eq!(library.progress("1"), 0.);
        assert_eq!(library.resume("2"), None);
        assert!(library.bookmarked("2"));
        assert!(library.following("runner"));
        // A video still playing can keep recording.
        assert!(library.record("1", 60., 3600., 40));
    }

    #[test]
    fn resumes_only_between_the_start_and_the_end() {
        let mut library = Library::default();
        library.remember(video("1", 3600));
        assert_eq!(library.resume("1"), None);
        library.record("1", 5., 0., 1);
        assert_eq!(library.resume("1"), None);
        library.record("1", 120., 0., 2);
        assert_eq!(library.resume("1"), Some(120.));
        library.record("1", 3590., 3600., 3);
        assert_eq!(library.resume("1"), None);
        assert!(library.progress("1") > 99.);
        assert!(!library.record("1", f64::NAN, 3600., 4));
    }

    #[test]
    fn remembering_again_keeps_progress_and_the_channel() {
        let mut library = Library::default();
        library.remember(video("1", 3600));
        library.record("1", 60., 3600., 1);
        library.toggle_bookmark("1", 2);
        let mut again = video("1", 3600);
        again.subtitle.clear();
        again.title = "Renamed".into();
        library.remember(again);
        let entry = &library.bookmarks()[0];
        assert_eq!(
            (entry.video.title.as_str(), entry.video.subtitle.as_str()),
            ("Renamed", "Runner")
        );
        assert_eq!(entry.position, 60.);
        library.remember(video("abc", 1));
        assert!(!library.known("abc"));
    }

    fn follow(login: &str) -> Follow {
        Follow {
            login: login.into(),
            name: login.to_uppercase(),
            ..Follow::default()
        }
    }

    #[test]
    fn follows_and_searches_survive_a_reload() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("twitch-library.json");
        let mut library = Library::load(path.clone());
        assert!(library.toggle_follow(follow("runner"), 5));
        assert!(!library.toggle_follow(follow("bad login"), 5));
        assert!(library.toggle_follow(follow("other"), 6));
        assert!(!library.toggle_follow(follow("other"), 7));
        assert!(library.mark_seen("runner", 100));
        assert!(!library.mark_seen("runner", 90));
        assert!(!library.mark_seen("nobody", 100));
        library.add_search("speedrun", 0);
        library.add_search("runner", 1);
        library.add_search("  SPEEDRUN ", 0);
        library.add_search("", 0);
        library.save().unwrap();
        let library = Library::load(path);
        assert!(library.following("runner") && !library.following("other"));
        let runner = &library.follows()[0];
        assert_eq!((runner.followed_at, runner.seen), (5, Some(100)));
        let searches: Vec<_> = library
            .searches()
            .iter()
            .map(|s| (s.query.as_str(), s.mode))
            .collect();
        assert_eq!(searches, [("SPEEDRUN", 0), ("runner", 1)]);
    }

    #[test]
    fn searches_are_capped_and_can_be_removed() {
        let mut library = Library::default();
        for i in 0..SEARCH_LIMIT + 3 {
            library.add_search(&format!("q{i}"), 0);
        }
        assert_eq!(library.searches().len(), SEARCH_LIMIT);
        assert_eq!(
            library.searches()[0].query,
            format!("q{}", SEARCH_LIMIT + 2)
        );
        library.remove_search(0);
        library.remove_search(99);
        assert_eq!(library.searches().len(), SEARCH_LIMIT - 1);
        library.clear_searches();
        assert!(library.searches().is_empty());
    }

    #[test]
    fn counts_videos_newer_than_the_last_one_seen() {
        let ids = [105, 104, 100, 99];
        assert_eq!(new_videos(&ids, Some(100)), 2);
        assert_eq!(new_videos(&ids, Some(105)), 0);
        assert_eq!(new_videos(&ids, None), 0);
    }

    #[test]
    fn remembered_video_survives_save_before_first_progress_write() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("twitch-library.json");
        let mut library = Library::load(path.clone());
        library.remember(video("42", 600));
        // An unrelated save before the first progress tick must not drop the in-memory entry.
        library.save().unwrap();
        assert!(library.known("42"));
        assert!(!Library::load(path.clone()).known("42"));
        assert!(library.record("twitch:42", 30., 600., 100));
        library.save().unwrap();
        let reloaded = Library::load(path);
        assert_eq!(reloaded.resume("42"), Some(30.));
    }

    #[test]
    fn restore_follow_preserves_followed_at_and_seen() {
        let mut library = Library::default();
        assert!(library.toggle_follow(follow("runner"), 42));
        assert!(library.mark_seen("runner", 9001));
        let previous = library.follow("runner").cloned();
        assert!(!library.toggle_follow(follow("runner"), 99));
        assert!(!library.following("runner"));
        library.restore_follow("runner", previous);
        let restored = library.follow("runner").unwrap();
        assert_eq!((restored.followed_at, restored.seen), (42, Some(9001)));
        library.restore_follow("runner", None);
        assert!(!library.following("runner"));
    }

    #[test]
    fn forgets_the_oldest_watched_videos_but_never_bookmarks() {
        let mut library = Library::default();
        for i in 0..WATCHED_LIMIT as u64 + 2 {
            let id = (i + 1).to_string();
            library.remember(video(&id, 600));
            library.record(&id, 60., 600., i + 1);
        }
        library.toggle_bookmark("1", 5);
        library.save().unwrap();
        assert!(library.known("1"));
        assert!(!library.known("2"));
        assert!(library.known("3"));
        assert_eq!(library.videos.len(), WATCHED_LIMIT + 1);
    }
}
