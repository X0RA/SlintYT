//! Playback-driven chat. UI state is owned by the event loop; requests are cancellable.
use super::*;
use crate::{
    ChatImage, ChatRow,
    player::resolve::{twitch_id, twitch_live_login},
    twitch::{
        Client,
        chat::{Comment, WINDOW},
        emotes::{self, EmoteSet},
        live_chat::{self, LiveEvent, LiveMessage},
    },
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    rc::Rc,
    sync::mpsc,
    time::Instant,
};

const MAX_ROWS: usize = 400;
const KEEP_BACK_WINDOWS: u64 = 2;
const MAX_CACHED_WINDOWS: usize = 16;
const MAX_TICK_ELAPSED: Duration = Duration::from_secs(30);

struct Reply {
    epoch: u64,
    start: u64,
    result: anyhow::Result<Vec<Comment>>,
    complete: bool,
}

struct EmoteReply {
    epoch: u64,
    emotes: EmoteSet,
}

#[derive(Clone, Default, PartialEq, Eq)]
enum ChatMode {
    #[default]
    None,
    Vod(String),
    Live(String),
}

#[derive(Default)]
struct Timeline {
    mode: ChatMode,
    epoch: u64,
    first: u64,
    position: f64,
    last_tick: Option<Instant>,
    windows: BTreeMap<u64, Vec<Comment>>,
    complete: HashSet<u64>,
    job: Option<tokio::task::JoinHandle<()>>,
    live_rx: Option<mpsc::Receiver<LiveEvent>>,
    emotes: Option<EmoteSet>,
    emotes_job: Option<tokio::task::JoinHandle<()>>,
    emotes_epoch: u64,
    emotes_loaded: bool,
    third_party_enabled: bool,
    shown: Vec<String>,
    retry: bool,
    older: bool,
}
impl Timeline {
    fn cancel(&mut self) {
        if let Some(job) = self.job.take() {
            job.abort();
        }
        self.live_rx = None;
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn cancel_emotes(&mut self) {
        if let Some(job) = self.emotes_job.take() {
            job.abort();
        }
        self.emotes = None;
        self.emotes_loaded = false;
        self.emotes_epoch = self.emotes_epoch.wrapping_add(1);
    }
}
impl Drop for Timeline {
    fn drop(&mut self) {
        self.cancel();
        self.cancel_emotes();
    }
}

pub(super) fn wire(app: &AppWindow, runtime: tokio::runtime::Handle) {
    let client = Client::new().map(Arc::new);
    let timeline = Rc::new(RefCell::new(Timeline::default()));
    let state = app.global::<AppState>();
    let data = timeline.clone();
    state.on_chat_retry(move || data.borrow_mut().retry = true);
    let data = timeline.clone();
    state.on_chat_earlier(move || data.borrow_mut().older = true);
    let (send, receive) = mpsc::channel::<Reply>();
    let (emote_send, emote_receive) = mpsc::channel::<EmoteReply>();
    let weak = app.as_weak();
    let timer = Rc::new(slint::Timer::default());
    let keep = timer.clone();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(250),
        move || {
            let Some(app) = weak.upgrade() else {
                keep.stop();
                return;
            };
            let ui = app.global::<AppState>();
            let mut data = timeline.borrow_mut();
            let active = ui.get_player_open() && ui.get_player_twitch();
            let raw_id = ui.get_player_video_id();
            let next_mode = if !active {
                ChatMode::None
            } else if let Some(login) = twitch_live_login(&raw_id) {
                ChatMode::Live(login.to_owned())
            } else if let Some(video) = twitch_id(&raw_id) {
                ChatMode::Vod(video.to_owned())
            } else {
                ChatMode::None
            };
            let third_party = ui.get_twitch_third_party_emotes();
            if data.third_party_enabled != third_party {
                data.third_party_enabled = third_party;
                if matches!(data.mode, ChatMode::Live(_)) {
                    data.cancel();
                } else if matches!(data.mode, ChatMode::Vod(_)) {
                    data.cancel_emotes();
                    data.shown.clear();
                }
            }
            if data.mode != next_mode {
                data.cancel();
                data.cancel_emotes();
                data.mode = next_mode;
                data.windows.clear();
                data.complete.clear();
                data.shown.clear();
                data.position = -100.;
                data.last_tick = None;
                data.older = false;
                ui.set_chat_live(matches!(data.mode, ChatMode::Live(_)));
                ui.set_chat_rows(ModelRc::default());
                ui.set_chat_error("".into());
                ui.set_chat_busy(false);
                ui.set_chat_follow(true);
                ui.set_chat_has_earlier(false);
                if matches!(data.mode, ChatMode::None) {
                    ui.set_chat_open(false);
                }
            }
            if matches!(data.mode, ChatMode::None) || !ui.get_chat_open() || ui.get_player_pip() {
                data.cancel();
                ui.set_chat_busy(false);
                return;
            }
            let client = match &client {
                Ok(c) => c.clone(),
                Err(e) => {
                    ui.set_chat_error(format!("{e:#}").into());
                    return;
                }
            };
            if let ChatMode::Live(login) = data.mode.clone() {
                if data.retry {
                    data.retry = false;
                    data.cancel();
                    ui.set_chat_error("".into());
                }
                if data.job.is_none() && ui.get_chat_error().is_empty() {
                    let (live_tx, live_rx) = mpsc::channel();
                    data.live_rx = Some(live_rx);
                    data.job =
                        Some(runtime.spawn(live_chat::run(client, login, third_party, live_tx)));
                    ui.set_chat_busy(true);
                }
                let events: Vec<LiveEvent> = data
                    .live_rx
                    .as_ref()
                    .map(|rx| rx.try_iter().collect())
                    .unwrap_or_default();
                for event in events {
                    match event {
                        LiveEvent::Connected => {
                            ui.set_chat_busy(false);
                            ui.set_chat_error("".into());
                        }
                        LiveEvent::Error(e) => {
                            ui.set_chat_error(e.into());
                            ui.set_chat_busy(false);
                        }
                        LiveEvent::Message(msg) => {
                            let chat_row = live_row(&msg);
                            if let Some(model) = ui
                                .get_chat_rows()
                                .as_any()
                                .downcast_ref::<VecModel<ChatRow>>()
                            {
                                model.push(chat_row);
                                while model.row_count() > MAX_ROWS {
                                    model.remove(0);
                                }
                            } else {
                                ui.set_chat_rows(ModelRc::new(VecModel::from(vec![chat_row])));
                            }
                        }
                    }
                }
                ui.set_chat_has_earlier(false);
                return;
            }
            let ChatMode::Vod(video) = data.mode.clone() else {
                return;
            };
            for reply in emote_receive.try_iter() {
                if reply.epoch == data.emotes_epoch {
                    data.emotes_job = None;
                    data.emotes = Some(reply.emotes);
                    data.shown.clear();
                }
            }
            if third_party && !data.emotes_loaded && data.emotes_job.is_none() {
                data.emotes_loaded = true;
                let (client, video, epoch, tx) = (
                    client.clone(),
                    video.clone(),
                    data.emotes_epoch,
                    emote_send.clone(),
                );
                data.emotes_job = Some(runtime.spawn(async move {
                    let owner_id =
                        tokio::time::timeout(Duration::from_secs(5), client.video_owner_id(&video))
                            .await
                            .ok()
                            .and_then(Result::ok);
                    let emotes = emotes::fetch_channel_emotes(owner_id.as_deref()).await;
                    let _ = tx.send(EmoteReply { epoch, emotes });
                }));
            }
            let now = Instant::now();
            let elapsed = data.last_tick.map(|t| now.saturating_duration_since(t));
            let position = f64::from(ui.get_player_position()).max(0.);
            let speed = f64::from(ui.get_player_speed());
            let current = position as u64 / WINDOW * WINDOW;
            let seek = is_seek(data.position, position, elapsed, speed);
            if seek {
                data.cancel();
                data.first = current.saturating_sub(WINDOW);
                data.shown.clear();
                ui.set_chat_rows(ModelRc::default());
                ui.set_chat_follow(true);
                ui.set_chat_error("".into());
                ui.set_chat_reset(ui.get_chat_reset().wrapping_add(1));
            }
            data.position = position;
            data.last_tick = Some(now);
            if data.retry {
                data.retry = false;
                ui.set_chat_error("".into());
            }
            let min_first = current.saturating_sub((MAX_CACHED_WINDOWS as u64 - 2) * WINDOW);
            if data.older {
                data.older = false;
                data.first = data.first.saturating_sub(WINDOW).max(min_first);
                ui.set_chat_follow(false);
                ui.set_chat_error("".into());
            }
            let ahead = if position as u64 % WINDOW > WINDOW - 30 {
                current + WINDOW
            } else {
                current
            };
            let follow = ui.get_chat_follow();
            if follow {
                data.first = data
                    .first
                    .max(current.saturating_sub(KEEP_BACK_WINDOWS * WINDOW));
            } else {
                data.first = data.first.max(min_first);
            }
            let data = &mut *data;
            let first = data.first;
            let keep_end = ahead + WINDOW;
            data.windows
                .retain(|&start, _| start >= first && start <= keep_end);
            data.complete
                .retain(|&start| start >= first && start <= keep_end);
            for reply in receive.try_iter() {
                if reply.epoch != data.epoch {
                    continue;
                }
                if reply.complete {
                    data.job = None;
                }
                match reply.result {
                    Ok(rows) => {
                        if reply.start >= data.first && reply.start <= keep_end {
                            if reply.complete {
                                data.complete.insert(reply.start);
                            }
                            data.windows.insert(reply.start, rows);
                        }
                    }
                    Err(e) => ui.set_chat_error(format!("{e:#}").into()),
                }
            }
            let mut comments = visible(&data.windows, data.first, position);
            if follow && comments.len() > MAX_ROWS {
                comments.drain(..comments.len() - MAX_ROWS);
            }
            let emotes_ref = data.emotes.as_ref();
            match diff_rows(&comments, &data.shown) {
                RowDiff::Unchanged => {}
                RowDiff::Patch {
                    drop_front,
                    prepend,
                    append_from,
                } => {
                    if let Some(model) = ui
                        .get_chat_rows()
                        .as_any()
                        .downcast_ref::<VecModel<ChatRow>>()
                    {
                        for _ in 0..drop_front {
                            model.remove(0);
                        }
                        // Single-row notifications keep Slint's anchor intact even
                        // when the prefix is larger than the visible row offset.
                        for comment in comments[..prepend].iter().rev() {
                            model.insert(0, row(comment, emotes_ref));
                        }
                        for comment in &comments[append_from..] {
                            model.push(row(comment, emotes_ref));
                        }
                        if drop_front > 0 {
                            data.shown.drain(..drop_front);
                        }
                        if prepend > 0 {
                            data.shown
                                .splice(0..0, comments[..prepend].iter().map(|c| c.id.clone()));
                        }
                        data.shown
                            .extend(comments[append_from..].iter().map(|c| c.id.clone()));
                    } else {
                        let rows: Vec<_> = comments.iter().map(|c| row(c, emotes_ref)).collect();
                        ui.set_chat_rows(ModelRc::new(VecModel::from(rows)));
                        data.shown = comments.iter().map(|c| c.id.clone()).collect();
                    }
                }
                RowDiff::Replace => {
                    let rows: Vec<_> = comments.iter().map(|c| row(c, emotes_ref)).collect();
                    ui.set_chat_rows(ModelRc::new(VecModel::from(rows)));
                    data.shown = comments.iter().map(|c| c.id.clone()).collect();
                }
            }
            ui.set_chat_has_earlier(data.first > min_first);
            let missing = std::iter::once(current)
                .chain((data.first..=ahead).step_by(WINDOW as usize))
                .find(|s| !data.complete.contains(s));
            if data.job.is_none()
                && ui.get_chat_error().is_empty()
                && let Some(start) = missing
            {
                let (epoch, send) = (data.epoch, send.clone());
                data.job = Some(runtime.spawn(async move {
                    let result = client
                        .chat_window(&video, start, |rows| {
                            if start < current {
                                return;
                            }
                            let _ = send.send(Reply {
                                epoch,
                                start,
                                result: Ok(rows.to_vec()),
                                complete: false,
                            });
                        })
                        .await;
                    let _ = send.send(Reply {
                        epoch,
                        start,
                        result,
                        complete: true,
                    });
                }));
            }
            ui.set_chat_busy(data.job.is_some());
        },
    );
}

fn is_seek(prev_position: f64, position: f64, elapsed: Option<Duration>, speed: f64) -> bool {
    let Some(elapsed) = elapsed else {
        return true;
    };
    if position < prev_position - 0.5 {
        return true;
    }
    let expected = elapsed.min(MAX_TICK_ELAPSED).as_secs_f64() * speed.clamp(1., 4.);
    position - prev_position > expected + 5.
}

#[derive(Debug, PartialEq, Eq)]
enum RowDiff {
    Unchanged,
    Patch {
        drop_front: usize,
        prepend: usize,
        append_from: usize,
    },
    Replace,
}

// Locate retained contiguous rows so only newly added or trimmed rows touch the model.
fn diff_rows(comments: &[&Comment], shown: &[String]) -> RowDiff {
    if comments.len() == shown.len()
        && comments
            .iter()
            .zip(shown)
            .all(|(comment, id)| comment.id == *id)
    {
        return RowDiff::Unchanged;
    }
    if shown.is_empty() {
        return RowDiff::Patch {
            drop_front: 0,
            prepend: 0,
            append_from: 0,
        };
    }
    if let Some(offset) = comments.iter().position(|c| c.id == shown[0])
        && comments
            .get(offset..offset + shown.len())
            .is_some_and(|slice| slice.iter().zip(shown).all(|(c, id)| c.id == *id))
    {
        return RowDiff::Patch {
            drop_front: 0,
            prepend: offset,
            append_from: offset + shown.len(),
        };
    }
    if let Some(first) = comments.first()
        && let Some(drop_front) = shown.iter().position(|id| *id == first.id)
        && drop_front > 0
    {
        let kept = shown.len() - drop_front;
        if comments.len() >= kept
            && comments[..kept]
                .iter()
                .zip(&shown[drop_front..])
                .all(|(c, id)| c.id == *id)
        {
            return RowDiff::Patch {
                drop_front,
                prepend: 0,
                append_from: kept,
            };
        }
    }
    RowDiff::Replace
}

fn visible(windows: &BTreeMap<u64, Vec<Comment>>, first: u64, position: f64) -> Vec<&Comment> {
    let current = position.max(0.) as u64 / WINDOW * WINDOW;
    if first > current {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    windows
        .range(first..=current)
        .flat_map(|(_, rows)| rows)
        .filter(|row| row.content_offset_seconds <= position && seen.insert(row.id.as_str()))
        .collect()
}

fn parse_color(hex: Option<&str>) -> slint::Color {
    hex.and_then(|s| u32::from_str_radix(s.strip_prefix('#')?, 16).ok())
        .map(|v| {
            slint::Color::from_rgb_u8(
                ((v >> 16) as u8).max(80),
                ((v >> 8) as u8).max(80),
                (v as u8).max(80),
            )
        })
        .unwrap_or(slint::Color::from_rgb_u8(191, 148, 255))
}

fn live_row(msg: &LiveMessage) -> ChatRow {
    let text = if msg.is_action {
        format!("* {}", msg.text)
    } else {
        msg.text.clone()
    };
    ChatRow {
        id: msg.id.as_str().into(),
        author: msg.author.as_str().into(),
        color: parse_color(msg.color.as_deref()),
        time: msg.time.as_str().into(),
        text: text.into(),
        badge_images: ModelRc::new(VecModel::from(
            msg.badges
                .iter()
                .filter(|b| !b.image_url.is_empty())
                .map(|b| ChatImage {
                    label: b.set_id.as_str().into(),
                    url: b.image_url.as_str().into(),
                })
                .collect::<Vec<_>>(),
        )),
        badges: msg
            .badges
            .iter()
            .filter(|b| b.image_url.is_empty())
            .map(|b| b.set_id.as_str())
            .collect::<Vec<_>>()
            .join(" · ")
            .into(),
        emotes: ModelRc::new(VecModel::from(
            msg.emotes
                .iter()
                .map(|e| ChatImage {
                    label: e.label.as_str().into(),
                    url: e.url.as_str().into(),
                })
                .collect::<Vec<_>>(),
        )),
    }
}

fn row(comment: &Comment, third_party: Option<&EmoteSet>) -> ChatRow {
    let author = comment
        .commenter
        .as_ref()
        .map(|c| c.display_name.as_str())
        .unwrap_or("Unknown user");
    let seconds = comment.content_offset_seconds.max(0.) as u64;
    let mut native_labels = HashSet::new();
    let mut images: Vec<_> = comment
        .message
        .fragments
        .iter()
        .filter_map(|f| {
            let emote = f.emote.as_ref()?;
            if !emote
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return None;
            }
            let label = f.text.as_deref().unwrap_or("Emote");
            native_labels.insert(label.to_owned());
            Some(ChatImage {
                label: label.into(),
                url: format!(
                    "https://static-cdn.jtvnw.net/emoticons/v2/{}/static/dark/2.0",
                    emote.id
                )
                .into(),
            })
        })
        .collect();
    let text: String = comment
        .message
        .fragments
        .iter()
        .filter_map(|f| f.text.as_deref())
        .collect();
    if let Some(set) = third_party {
        for (label, url) in set.scan_text(&text, &native_labels) {
            images.push(ChatImage {
                label: label.into(),
                url: url.into(),
            });
        }
    }
    let color = parse_color(comment.message.user_color.as_deref());
    ChatRow {
        id: comment.id.as_str().into(),
        author: author.into(),
        color,
        time: format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
        .into(),
        text: text.into(),
        badge_images: ModelRc::new(VecModel::from(
            comment
                .message
                .user_badges
                .iter()
                .filter(|b| !b.image_url.is_empty())
                .map(|b| ChatImage {
                    label: b.set_id.as_str().into(),
                    url: b.image_url.as_str().into(),
                })
                .collect::<Vec<_>>(),
        )),
        badges: comment
            .message
            .user_badges
            .iter()
            .filter(|b| b.image_url.is_empty())
            .map(|b| b.set_id.as_str())
            .collect::<Vec<_>>()
            .join(" · ")
            .into(),
        emotes: ModelRc::new(VecModel::from(images)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn comment(id: &str, seconds: f64) -> Comment {
        serde_json::from_value(serde_json::json!({"id":id,"contentOffsetSeconds":seconds,"createdAt":"2026-11-08T00:00:00Z","commenter":null,"message":{"fragments":[],"userBadges":[]}})).unwrap()
    }
    #[test]
    fn history_updates_retain_existing_rows() {
        let ids = |values: &[&str]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let rows = |values: &[&str]| values.iter().map(|v| comment(v, 0.)).collect::<Vec<_>>();
        let shown = ids(&["b", "c"]);

        let same = rows(&["b", "c"]);
        let same_refs: Vec<_> = same.iter().collect();
        assert_eq!(diff_rows(&same_refs, &shown), RowDiff::Unchanged);

        let both = rows(&["a", "b", "c", "d"]);
        let both_refs: Vec<_> = both.iter().collect();
        assert_eq!(
            diff_rows(&both_refs, &shown),
            RowDiff::Patch {
                drop_front: 0,
                prepend: 1,
                append_from: 3,
            }
        );

        let append = rows(&["b", "c", "d"]);
        let append_refs: Vec<_> = append.iter().collect();
        assert_eq!(
            diff_rows(&append_refs, &shown),
            RowDiff::Patch {
                drop_front: 0,
                prepend: 0,
                append_from: 2,
            }
        );

        let rolling = rows(&["c", "d"]);
        let rolling_refs: Vec<_> = rolling.iter().collect();
        assert_eq!(
            diff_rows(&rolling_refs, &shown),
            RowDiff::Patch {
                drop_front: 1,
                prepend: 0,
                append_from: 1,
            }
        );

        let disjoint = rows(&["a", "b", "d"]);
        let disjoint_refs: Vec<_> = disjoint.iter().collect();
        assert_eq!(diff_rows(&disjoint_refs, &shown), RowDiff::Replace);

        let initial = rows(&["a"]);
        let initial_refs: Vec<_> = initial.iter().collect();
        assert_eq!(
            diff_rows(&initial_refs, &[]),
            RowDiff::Patch {
                drop_front: 0,
                prepend: 0,
                append_from: 0,
            }
        );
    }

    #[test]
    fn seek_detection_allows_high_speed_playback_and_ui_stalls() {
        // First tick always initializes the window.
        assert!(is_seek(-100., 0., None, 1.));
        // Backward jump is a seek.
        assert!(is_seek(50., 49., Some(Duration::from_millis(250)), 1.));
        // Normal 3x playback during a 2.5s UI stall advances 7.5s without resetting.
        assert!(!is_seek(10., 17.5, Some(Duration::from_millis(2500)), 3.));
        // Explicit +10s skip during a 250ms tick at 3x is detected as a seek.
        assert!(is_seek(10., 20., Some(Duration::from_millis(250)), 3.));
    }

    #[test]
    fn playback_hides_future_messages_and_rewinds_cached_history() {
        let windows = BTreeMap::from([
            (
                0,
                vec![comment("a", 2.), comment("b", 49.), comment("b", 49.)],
            ),
            (WINDOW, vec![comment("c", 125.)]),
        ]);
        assert_eq!(
            visible(&windows, 0, 50.)
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(visible(&windows, 0, 130.).len(), 3);
        assert_eq!(visible(&windows, 0, 3.).len(), 1);
        assert!(visible(&windows, WINDOW, 3.).is_empty());
    }
}
