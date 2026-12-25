mod commands;
mod controls;
mod gl;
#[cfg(target_os = "linux")]
mod linux_inhibitor;
pub(crate) mod media_keys;
mod native;
pub(crate) mod progress;
mod quality;
mod queue;
mod render;
pub(crate) mod resolve;
mod sleep_inhibitor;
#[cfg(test)]
mod smoke;
mod sponsorblock;
pub(crate) mod storyboard;
mod subtitles;
#[cfg(target_os = "linux")]
mod wayland_inhibitor;

use crate::{AppState, AppWindow};
use commands::Command;
use libmpv2::Mpv;
use slint::ComponentHandle;
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use tokio::{runtime::Handle, task::JoinHandle};

/// Settings → Watch status → Sync progress to YouTube. When off, videos still
/// read their saved position but never report playback.
static SYNC_PROGRESS: AtomicBool = AtomicBool::new(true);

pub fn set_sync_progress(enabled: bool) {
    SYNC_PROGRESS.store(enabled, Ordering::Relaxed);
}

/// Applies Settings → Video engine before mpv initializes. `vo`, `ytdl`,
/// `terminal` and `load-scripts` are fixed and never taken from the user.
fn engine_options(
    init: &libmpv2::MpvInitializer,
    engine: &crate::config::EngineSettings,
) -> libmpv2::Result<()> {
    init.set_option("hwdec", engine.hwdec.mpv())?;
    let bytes = format!("{}MiB", engine.buffer_mb);
    init.set_option("demuxer-max-bytes", bytes.as_str())?;
    let back = format!("{}MiB", (engine.buffer_mb / 3).max(16));
    init.set_option("demuxer-max-back-bytes", back.as_str())?;
    init.set_option("config", if engine.load_mpv_conf { "yes" } else { "no" })?;
    for (key, value) in engine.extra_options() {
        // An option mpv does not know is skipped rather than failing startup.
        let _ = init.set_option(key.as_str(), value.as_str());
    }
    Ok(())
}

pub struct Playback {
    sponsor_settings: Mutex<crate::config::SponsorBlockSettings>,
    sponsor: Mutex<sponsorblock::Session>,
    preferences: Arc<RwLock<crate::playback_settings::Preferences>>,
    automatic_selection: Mutex<crate::playback_settings::StreamSelection>,
    engine: Option<Arc<Mpv>>,
    inhibitor: Arc<sleep_inhibitor::SleepInhibitor>,
    progress: RwLock<Option<Arc<progress::Client>>>,
    report_tasks: progress::Tasks,
    progress_recover: RwLock<Option<progress::Recover>>,
    progress_changed: tokio::sync::watch::Sender<u64>,
    cookies: RwLock<Option<Arc<str>>>,
    task: Mutex<Option<JoinHandle<()>>>,
    subtitle_task: Mutex<Option<JoinHandle<()>>>,
    standby: Mutex<Option<resolve::Standby>>,
    prefetch_task: Mutex<Option<JoinHandle<()>>>,
    prefetch_attempt: Mutex<Option<std::time::Instant>>,
    recovery: Mutex<resolve::Mode>,
    requested_position: Mutex<f32>,
    requested_subtitle: Mutex<Option<String>>,
    epoch: Arc<AtomicU64>,
    commands: Option<std::sync::mpsc::Sender<Command>>,
    ready: Arc<AtomicBool>,
    runtime: Handle,
    current: Mutex<(String, String)>,
    selected: Mutex<Option<String>>,
    choices: RwLock<Vec<quality::Quality>>,
    subtitle_choices: RwLock<Vec<subtitles::Track>>,
    cache: Arc<Mutex<quality::Cache>>,
    queue: Mutex<queue::Queue>,
    frame_step: Arc<AtomicBool>,
    preview: Mutex<storyboard::Preview>,
    preview_levels: Mutex<Vec<Arc<storyboard::Storyboard>>>,
    preview_http: Option<reqwest::Client>,
    /// A start position for the next `play` of this ID, from a pasted link.
    pending_start: Mutex<Option<(String, f32)>>,
}

#[derive(Default)]
struct Start {
    new_video: bool,
    quality: Option<String>,
    subtitle: Option<String>,
    position: f32,
    paused: bool,
    refresh: bool,
    restore: bool,
    recovery: resolve::Mode,
}

fn selected_subtitle(owner: &Playback) -> Option<String> {
    // Preserve intent even if a stream fails while its subtitle is downloading.
    owner.requested_subtitle.lock().unwrap().clone()
}

fn show_subtitles(
    app: &AppWindow,
    owner: &Arc<Playback>,
    tracks: Vec<subtitles::Track>,
    selected: Option<&str>,
    epoch: u64,
) {
    let index = selected
        .and_then(|key| tracks.iter().position(|t| t.key == key))
        .map_or(0, |i| i as i32 + 1);
    *owner.requested_subtitle.lock().unwrap() =
        (index > 0).then(|| tracks[index as usize - 1].key.clone());
    let mut labels = vec![slint::SharedString::from("Off")];
    labels.extend(
        tracks
            .iter()
            .map(|t| slint::SharedString::from(t.label.as_str())),
    );
    let state = app.global::<AppState>();
    state.set_player_subtitles(slint::ModelRc::new(slint::VecModel::from(labels)));
    state.set_player_subtitle_index(index);
    state.set_player_subtitle_note(if tracks.is_empty() {
        "No subtitles available.".into()
    } else {
        "".into()
    });
    *owner.subtitle_choices.write().unwrap() = tracks;
    if index == 0 || !state.get_player_error().is_empty() {
        state.set_player_subtitles_loading(false);
    } else {
        owner.load_subtitle(app, index, epoch);
    }
}

fn show_qualities(app: &AppWindow, owner: &Arc<Playback>, catalogue: quality::Catalogue) {
    controls::show_chapters(app, &catalogue.chapters);
    *owner.preview_levels.lock().unwrap() = catalogue.storyboards.clone();
    owner.pick_preview(app);
    let selected = owner.selected.lock().unwrap().clone();
    let index = selected
        .as_ref()
        .and_then(|key| catalogue.options.iter().position(|q| &q.key == key))
        .map_or(0, |i| i as i32 + 1);
    let state = app.global::<AppState>();
    // Twitch only offers H.264, so its default only depends on the height.
    let automatic = if state.get_player_twitch() {
        match owner.automatic_selection.lock().unwrap().max_height {
            Some(height) => format!("Up to {height}p"),
            None => "Best available".into(),
        }
    } else {
        "Preferred quality and codec".into()
    };
    let mut labels = vec![slint::SharedString::from("Use playback settings")];
    let mut details = vec![slint::SharedString::from(automatic)];
    for option in &catalogue.options {
        labels.push(option.title.as_str().into());
        details.push(
            match (option.detail.as_str(), option.unavailable.is_empty()) {
                (detail, true) => detail.into(),
                ("", false) => "Unavailable".into(),
                (detail, false) => format!("{detail} · unavailable").into(),
            },
        );
    }
    let available = std::iter::once(true)
        .chain(
            catalogue
                .options
                .iter()
                .map(|choice| choice.media.is_some()),
        )
        .collect::<Vec<_>>();
    state.set_player_quality_available(slint::ModelRc::new(slint::VecModel::from(available)));
    *owner.choices.write().unwrap() = catalogue.options;
    state.set_player_qualities(slint::ModelRc::new(slint::VecModel::from(labels)));
    state.set_player_quality_details(slint::ModelRc::new(slint::VecModel::from(details)));
    state.set_player_quality_index(index);
    state.set_player_quality_note(catalogue.note.into());
    state.set_player_qualities_loading(false);
}

impl Drop for Playback {
    fn drop(&mut self) {
        if let Some(worker) = self.inhibitor.begin_shutdown() {
            let _ = worker.join();
        }
        if let Some(task) = self.task.get_mut().unwrap().take() {
            task.abort();
        }
        if let Some(task) = self.prefetch_task.get_mut().unwrap().take() {
            task.abort();
        }
        if let Some(task) = self.subtitle_task.get_mut().unwrap().take() {
            task.abort();
        }
        self.preview.get_mut().unwrap().clear();
        if let Some(commands) = &self.commands {
            let _ = commands.send(Command::Shutdown(None));
        }
    }
}

impl Playback {
    pub fn set_session(&self, session: &crate::youtube::Session, recover: progress::Recover) {
        self.set_cookies(session.playback_cookies());
        self.prepare_lookup();
        *self.progress.write().unwrap() = session.progress.clone();
        self.set_progress_recoverer(Some(recover));
    }

    fn prepare_lookup(&self) {
        let mut standby = self.standby.lock().unwrap();
        if self.engine.is_some() && standby.is_none() && self.cookies.read().unwrap().is_some() {
            let selection = self.preferences.read().unwrap().selection();
            *standby = Some(resolve::Standby::new(&self.runtime, selection));
        }
    }

    /// Same-account recovery must not interrupt a video opened while the feed
    /// was refreshing. Existing reporters pick up the replacement credentials.
    pub fn refresh_session(&self, session: &crate::youtube::Session, recover: progress::Recover) {
        self.cancel_prefetch();
        self.cache.lock().unwrap().clear();
        *self.cookies.write().unwrap() = Some(session.playback_cookies());
        let mut progress = self.progress.write().unwrap();
        if let (Some(current), Some(refreshed)) = (progress.as_ref(), session.progress.as_ref()) {
            current.refresh_from(refreshed);
        } else {
            *progress = session.progress.clone();
        }
        drop(progress);
        self.set_progress_recoverer(Some(recover));
        self.progress_changed
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    fn set_progress_recoverer(&self, recover: Option<progress::Recover>) {
        if let Some(client) = self.progress.read().unwrap().as_ref() {
            client.set_recoverer(recover.clone());
        }
        *self.progress_recover.write().unwrap() = recover;
    }

    pub async fn shutdown(&self) {
        self.standby.lock().unwrap().take();
        if let Some(worker) = self.inhibitor.begin_shutdown() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = worker.join();
            })
            .await;
        }
        self.sponsor.lock().unwrap().reset_epoch();
        self.cancel_prefetch();
        if let Some(task) = self.subtitle_task.lock().unwrap().take() {
            task.abort();
        }
        if let Some(task) = self.task.lock().unwrap().take() {
            task.abort();
        }
        if let Some(commands) = &self.commands {
            let (done, wait) = tokio::sync::oneshot::channel();
            if commands.send(Command::Shutdown(Some(done))).is_ok() {
                let _ = wait.await;
            }
        }
        let tasks = std::mem::take(&mut *self.report_tasks.lock().unwrap());
        for task in tasks {
            let _ = task.await;
        }
    }

    /// Forgets the account entirely, used when its saved profile is removed.
    pub fn clear_session(&self) {
        self.standby.lock().unwrap().take();
        self.cancel();
        self.inhibitor.release();
        self.forget_preview();
        self.set_progress_recoverer(None);
        *self.progress.write().unwrap() = None;
        self.cache.lock().unwrap().clear();
        self.subtitle_choices.write().unwrap().clear();
        *self.cookies.write().unwrap() = None;
    }

    pub fn set_cookies(&self, cookies: Arc<str>) {
        self.cancel();
        self.inhibitor.release();
        self.forget_preview();
        self.set_progress_recoverer(None);
        *self.progress.write().unwrap() = None;
        self.cache.lock().unwrap().clear();
        self.subtitle_choices.write().unwrap().clear();
        *self.cookies.write().unwrap() = Some(cookies);
    }

    fn cancel(&self) {
        self.sponsor.lock().unwrap().reset_epoch();
        self.cancel_prefetch();
        if let Some(task) = self.subtitle_task.lock().unwrap().take() {
            task.abort();
        }
        self.preview.lock().unwrap().pause();
        let epoch = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(task) = self.task.lock().unwrap().take() {
            task.abort();
        }
        if let Some(commands) = &self.commands {
            let _ = commands.send(Command::Stop(epoch));
        }
    }

    fn reset_preview(app: &AppWindow) {
        let state = app.global::<AppState>();
        state.set_player_preview_ready(false);
        state.set_player_preview_image(slint::Image::default());
    }

    /// Loads the level the settings ask for, or nothing when previews are off.
    fn pick_preview(self: &Arc<Self>, app: &AppWindow) {
        let preferences = self.preferences.read().unwrap().clone();
        let state = app.global::<AppState>();
        let is_live = resolve::twitch_live_login(&state.get_player_video_id()).is_some();
        let board = if preferences.previews && !is_live {
            let rank = if state.get_player_twitch() {
                preferences.twitch_preview_rank()
            } else {
                preferences.preview_rank()
            };
            storyboard::pick(&self.preview_levels.lock().unwrap(), rank)
        } else {
            None
        };
        let position = state.get_player_position();
        let update = self.preview.lock().unwrap().set_storyboard(board, position);
        self.apply_preview(app, update);
    }

    fn forget_preview(&self) {
        self.preview.lock().unwrap().clear();
        self.preview_levels.lock().unwrap().clear();
    }

    /// Never logs download errors, which include the signed URL.
    fn apply_preview(self: &Arc<Self>, app: &AppWindow, update: storyboard::Update) {
        let state = app.global::<AppState>();
        match update.view {
            storyboard::View::Wait => {}
            storyboard::View::Hide => state.set_player_preview_ready(false),
            storyboard::View::Show { frame, sheet } => {
                if let Some(sheet) = sheet {
                    state.set_player_preview_image(slint::Image::from_rgba8(sheet));
                }
                state.set_player_preview_clip_x(frame.x as i32);
                state.set_player_preview_clip_y(frame.y as i32);
                state.set_player_preview_clip_width(frame.width as i32);
                state.set_player_preview_clip_height(frame.height as i32);
                state.set_player_preview_ready(true);
            }
        }
        for job in update.jobs {
            let (owner, weak) = (Arc::downgrade(self), app.as_weak());
            let (ticket, page, task) = match job {
                storyboard::Job::Fetch { ticket, page, url } => {
                    let http = self.preview_http.clone();
                    let task = self.runtime.spawn(async move {
                        let bytes = match http {
                            Some(http) => crate::youtube::download_sheet(&http, &url).await.ok(),
                            None => None,
                        };
                        let _ = weak.upgrade_in_event_loop(move |app| {
                            if let Some(owner) = owner.upgrade() {
                                let update =
                                    owner.preview.lock().unwrap().fetched(ticket, page, bytes);
                                owner.apply_preview(&app, update);
                            }
                        });
                    });
                    (ticket, page, task)
                }
                storyboard::Job::Decode {
                    ticket,
                    page,
                    bytes,
                    limit,
                } => {
                    let task = self.runtime.spawn_blocking(move || {
                        let sheet =
                            crate::youtube::decode_sheet(&bytes, limit)
                                .ok()
                                .map(|pixels| {
                                    slint::SharedPixelBuffer::clone_from_slice(
                                        &pixels.bytes,
                                        pixels.width,
                                        pixels.height,
                                    )
                                });
                        let _ = weak.upgrade_in_event_loop(move |app| {
                            if let Some(owner) = owner.upgrade() {
                                let update =
                                    owner.preview.lock().unwrap().decoded(ticket, page, sheet);
                                owner.apply_preview(&app, update);
                            }
                        });
                    });
                    (ticket, page, task)
                }
            };
            self.preview.lock().unwrap().started(ticket, page, task);
        }
    }

    fn cancel_prefetch(&self) {
        *self.prefetch_attempt.lock().unwrap() = None;
        if let Some(task) = self.prefetch_task.lock().unwrap().take() {
            task.abort();
        }
    }

    fn prefetch_next(self: &Arc<Self>, app: &AppWindow) {
        let state = app.global::<AppState>();
        let preferences = self.preferences.read().unwrap().clone();
        if !preferences.prefetch
            || !state.get_player_open()
            || state.get_player_loading()
            || !state.get_player_error().is_empty()
            || state.get_playlist_shuffle()
            || state.get_player_paused()
            || state.get_player_buffering()
            || state.get_player_ended()
            || !prefetch_due(
                state.get_player_position(),
                state.get_player_duration(),
                state.get_player_speed(),
            )
        {
            return;
        }
        let id = {
            let queue = self.queue.lock().unwrap();
            let Some(index) = queue.next(false, 0) else {
                return;
            };
            queue.entries[index].id.clone()
        };
        let selection = preferences.selection();
        let key = selection.cache_key();
        if self.cache.lock().unwrap().automatic(&id, &key).is_some() {
            return;
        }
        let mut task = self.prefetch_task.lock().unwrap();
        if task.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let Some(cookies) = self.cookies.read().unwrap().clone() else {
            return;
        };
        let mut attempt = self.prefetch_attempt.lock().unwrap();
        if attempt.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(60)) {
            return;
        }
        *attempt = Some(std::time::Instant::now());
        let cache = self.cache.clone();
        let generation = cache.lock().unwrap().generation;
        // Only the next sequential playlist entry. No stream checks, media
        // requests, progress reporting, or subtitle downloads are made here.
        *task = Some(self.runtime.spawn(async move {
            if let Ok(lookup) =
                resolve::resolve(None, &id, &cookies, &selection, resolve::Mode::Normal).await
            {
                cache.lock().unwrap().store(
                    generation,
                    &id,
                    Some((key, lookup.media)),
                    lookup.catalogue.ok(),
                );
            }
        }));
    }

    fn recover(self: &Arc<Self>, app: &AppWindow) -> bool {
        let Some(mode) = self.recovery.lock().unwrap().next() else {
            return false;
        };
        let state = app.global::<AppState>();
        let (id, title) = self.current.lock().unwrap().clone();
        if !resolve::playable_id(&id) || !state.get_player_open() {
            return false;
        }
        let quality = self.selected.lock().unwrap().clone();
        let position = if state.get_player_loading() {
            *self.requested_position.lock().unwrap()
        } else {
            state.get_player_position()
        };
        self.load(
            app,
            id,
            title,
            Start {
                quality,
                subtitle: selected_subtitle(self),
                position,
                paused: state.get_player_paused(),
                refresh: true,
                recovery: mode,
                ..Default::default()
            },
        );
        true
    }

    fn load_subtitle(self: &Arc<Self>, app: &AppWindow, index: i32, epoch: u64) {
        let track = if index == 0 {
            None
        } else {
            let choices = self.subtitle_choices.read().unwrap();
            let Some(track) = choices.get(index as usize - 1) else {
                return;
            };
            Some(track.clone())
        };
        if let Some(task) = self.subtitle_task.lock().unwrap().take() {
            task.abort();
        }
        let state = app.global::<AppState>();
        let Some(commands) = self.commands.clone() else {
            state.set_player_subtitles_loading(false);
            state.set_player_subtitle_note("Could not load subtitles. Please retry.".into());
            return;
        };
        *self.requested_subtitle.lock().unwrap() = track.as_ref().map(|track| track.key.clone());
        let previous_index = state.get_player_subtitle_index();
        state.set_player_subtitles_loading(true);
        state.set_player_subtitle_note("".into());
        let cookies = self.cookies.read().unwrap().clone().unwrap_or_default();
        let current = self.epoch.clone();
        let weak = app.as_weak();
        *self.subtitle_task.lock().unwrap() = Some(self.runtime.spawn(async move {
            let result = match track {
                Some(track) => subtitles::prepare(track, &cookies).await.map(Some),
                None => Ok(None),
            };
            if current.load(Ordering::Acquire) != epoch {
                return;
            }
            if let Ok(track) = result
                && commands
                    .send(Command::Subtitle {
                        epoch,
                        track,
                        index,
                    })
                    .is_ok()
            {
                return;
            }
            commands::publish(
                &weak,
                current,
                epoch,
                commands::Update::Subtitle {
                    index: previous_index,
                    note: "Could not load subtitles. Try another track or refresh streams.".into(),
                },
            );
        }));
    }

    fn sync_queue(&self, app: &AppWindow) {
        use slint::{ModelRc, VecModel};
        let queue = self.queue.lock().unwrap();
        let rows = queue
            .entries
            .iter()
            .map(queue::Entry::to_video_data)
            .collect::<Vec<_>>();
        let index = queue.current.map_or(-1, |i| i as i32);
        drop(queue);
        let state = app.global::<AppState>();
        state.set_queue_items(ModelRc::new(VecModel::from(rows)));
        state.set_queue_index(index);
    }

    fn play(self: &Arc<Self>, app: &AppWindow, id: String, title: String, entry: Option<usize>) {
        use slint::{Model, ModelRc, VecModel};
        let state = app.global::<AppState>();
        state.set_player_minimized(false);
        {
            let mut queue = self.queue.lock().unwrap();
            queue.current = entry;
            queue.waiting_for_page = false;
        }
        self.sync_queue(app);
        if state.get_view_kind() == 4
            && entry.is_some_and(|index| {
                index + 2 >= state.get_videos().row_count() || state.get_playlist_shuffle()
            })
            && state.get_has_more()
            && !state.get_busy()
            && !state.get_refreshing()
        {
            state.invoke_reload(true);
        }
        state.set_player_playlist_index(entry.map_or(-1, |i| i as i32));
        let mut trail = if state.get_player_open() {
            state.get_breadcrumbs().iter().collect::<Vec<_>>()
        } else {
            state.set_player_origin(match state.get_view_kind() {
                _ if state.get_twitch_open() && state.get_twitch_user_open() => {
                    state.get_twitch_user_name()
                }
                _ if state.get_twitch_open() => "Twitch".into(),
                9 => "Bookmarks".into(),
                1 => "History".into(),
                4 => state.get_page_title(),
                5 | 6 => "Subscriptions".into(),
                8 => state.get_channel_name(),
                _ => "Home".into(),
            });
            Vec::new()
        };
        if let Some(last) = trail.last_mut() {
            last.position = state.get_player_position();
        }
        trail.push(crate::Breadcrumb {
            id: id.clone().into(),
            title: title.clone().into(),
            position: 0.,
            playlist_index: entry.map_or(-1, |i| i as i32),
        });
        state.set_breadcrumbs(ModelRc::new(VecModel::from(trail)));
        state.set_player_video_id(id.clone().into());
        state.set_scroll_reset(state.get_scroll_reset() + 1);
        // A pasted link's timestamp replaces the saved resume position.
        let pending = self
            .pending_start
            .lock()
            .unwrap()
            .take()
            .filter(|(pending, _)| *pending == id)
            .map(|(_, position)| position);
        self.load(
            app,
            id.clone(),
            title,
            Start {
                new_video: true,
                restore: pending.is_none(),
                position: pending.unwrap_or(0.),
                ..Default::default()
            },
        );
        state.invoke_load_video_details(id.into());
    }

    /// Plays a video from a pasted link, starting at `position` seconds when
    /// it is above zero. Twitch IDs use the `twitch:` prefix.
    pub fn play_at(self: &Arc<Self>, app: &AppWindow, id: String, title: String, position: f32) {
        self.set_pending_start(&id, position);
        self.play(app, id, title, None);
    }

    /// Makes the next `play` of `id` start at `position`, for callers that
    /// start playback through a UI callback such as `twitch-play`.
    pub fn set_pending_start(&self, id: &str, position: f32) {
        *self.pending_start.lock().unwrap() =
            (position.is_finite() && position > 0.).then(|| (id.to_owned(), position));
    }

    /// Applies the live parts of Settings → Video engine to the running
    /// player. `load_mpv_conf` and extra options need a restart.
    pub fn apply_engine(&self, engine: &crate::config::EngineSettings) {
        let Some(commands) = &self.commands else {
            return;
        };
        let _ = commands.send(Command::SetProperty(
            "hwdec".into(),
            engine.hwdec.mpv().into(),
        ));
        let _ = commands.send(Command::SetProperty(
            "demuxer-max-bytes".into(),
            format!("{}MiB", engine.buffer_mb),
        ));
        let _ = commands.send(Command::SetProperty(
            "demuxer-max-back-bytes".into(),
            format!("{}MiB", (engine.buffer_mb / 3).max(16)),
        ));
        let _ = commands.send(Command::SetLogLevel(engine.log_level.mpv()));
    }

    fn load(self: &Arc<Self>, app: &AppWindow, id: String, title: String, start: Start) {
        self.cancel();
        *self.recovery.lock().unwrap() = start.recovery;
        *self.requested_position.lock().unwrap() = start.position;
        *self.requested_subtitle.lock().unwrap() = start.subtitle.clone();
        let state = app.global::<AppState>();
        let preferences = self.preferences.read().unwrap().clone();
        // Twitch has no account session here, so its progress is kept locally
        // and there's no YouTube history or metadata.
        let twitch_vod = resolve::twitch_id(&id).is_some();
        let twitch_live = resolve::twitch_live_login(&id).is_some();
        let twitch = resolve::is_twitch(&id);
        let restore = start.restore && preferences.resume && !twitch;
        let local_resume = (twitch_vod && start.restore && preferences.resume)
            .then(|| crate::twitch_library::shared().resume(&id))
            .flatten();
        state.set_player_twitch(twitch);
        state.set_player_chapters(Default::default());
        state.set_player_segments(Default::default());
        state.set_player_skip_label("".into());
        state.set_player_undo_label("".into());
        state.set_player_stats_text("".into());
        state.set_player_osd("".into());
        if start.new_video {
            state.invoke_player_set_loop(false);
        }
        let speed = if start.new_video {
            preferences.speed
        } else {
            state.get_player_speed()
        };
        if start.new_video {
            *self.automatic_selection.lock().unwrap() = if twitch {
                preferences.twitch_selection()
            } else {
                preferences.selection()
            };
        }
        let mut selection = self.automatic_selection.lock().unwrap().clone();
        if let Some(key) = &start.quality {
            let Some(format) = quality::manual_selection(key) else {
                fail(
                    app,
                    "This format cannot be selected. Choose another quality.",
                );
                return;
            };
            selection.format = format;
        }
        state.set_player_speed(speed);
        state.set_player_open(true);
        state.set_player_title(title.clone().into());
        state.set_player_error("".into());
        state.set_player_progress_note("".into());
        state.set_player_loading(true);
        state.set_player_current_quality("".into());
        state.set_player_buffering(false);
        state.set_player_ended(false);
        state.set_player_paused(start.paused);
        state.set_player_position(start.position);
        self.subtitle_choices.write().unwrap().clear();
        state.set_player_subtitles(slint::ModelRc::new(slint::VecModel::from(vec![
            slint::SharedString::from("Off"),
        ])));
        state.set_player_subtitle_index(0);
        state.set_player_subtitle_note("".into());
        state.set_player_subtitles_loading(true);
        if start.new_video {
            self.forget_preview();
            self.preview.lock().unwrap().leave();
            Self::reset_preview(app);
        }
        if start.new_video || start.position == 0. || twitch_live {
            state.set_player_duration(0.);
        }
        media_keys::refresh(app);
        sleep_inhibitor::refresh(app);
        *self.selected.lock().unwrap() = start.quality.clone();
        if start.refresh {
            self.cache.lock().unwrap().invalidate(&id);
        }
        if let Some(catalogue) = self.cache.lock().unwrap().catalogue(&id) {
            show_qualities(app, self, catalogue);
        } else {
            self.choices.write().unwrap().clear();
            state.set_player_qualities(slint::ModelRc::new(slint::VecModel::from(vec![
                slint::SharedString::from("Use playback settings"),
            ])));
            state.set_player_quality_details(slint::ModelRc::new(slint::VecModel::from(vec![
                slint::SharedString::from("Loading the format list…"),
            ])));
            state.set_player_quality_index(0);
            state.set_player_quality_note("".into());
            state.set_player_qualities_loading(true);
        }
        *self.current.lock().unwrap() = (id.clone(), title);
        let Some(commands) = self.commands.clone() else {
            fail(app, "The embedded mpv player could not be initialized.");
            return;
        };
        let cookies = if twitch {
            Arc::from("")
        } else {
            let Some(cookies) = self.cookies.read().unwrap().clone() else {
                fail(app, "Connect your browser profile before playing a video.");
                return;
            };
            cookies
        };
        if !resolve::playable_id(&id) {
            fail(app, "This video has an invalid ID.");
            return;
        }
        sponsorblock::refresh(self, app);
        let epoch = self.epoch.load(Ordering::Relaxed);
        let weak = app.as_weak();
        let ready = self.ready.clone();
        let owner = Arc::downgrade(self);
        let cache = self.cache.clone();
        let generation = cache.lock().unwrap().generation;
        let selection_key = selection.cache_key();
        let progress_client = if twitch {
            None
        } else {
            self.progress.read().unwrap().clone()
        };
        let current_epoch = self.epoch.clone();
        let mut progress_changes = self.progress_changed.subscribe();
        let lookup_revision = AtomicU64::new(*progress_changes.borrow());
        *self.task.lock().unwrap() = Some(self.runtime.spawn(async move {
            let metadata = async {
                Some(match &progress_client {
                    Some(client) => client.info(&id, restore).await,
                    None => Err(progress::Unavailable::NoClient),
                })
            };
            let streams = async {
                if let Some(key) = &start.quality {
                    let catalogue = cache.lock().unwrap().catalogue(&id);
                    if let Some(catalogue) = catalogue {
                        return catalogue
                            .options
                            .iter()
                            .find(|q| &q.key == key)
                            .ok_or_else(|| anyhow::anyhow!("This quality is no longer available."))?
                            .media
                            .clone()
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "This format cannot be played. Choose another quality."
                                )
                            });
                    }
                } else if let Some(media) = cache.lock().unwrap().automatic(&id, &selection_key) {
                    return Ok(media);
                }
                let automatic =
                    start.quality.is_none() && start.recovery == resolve::Mode::Normal && !twitch;
                let standby = if automatic {
                    owner
                        .upgrade()
                        .and_then(|player| player.standby.lock().unwrap().take())
                } else {
                    None
                };
                let lookup =
                    resolve::resolve(standby, &id, &cookies, &selection, start.recovery).await;
                if automatic && let Some(player) = owner.upgrade() {
                    player.prepare_lookup();
                }
                let lookup = lookup?;
                if let Ok(catalogue) = &lookup.catalogue {
                    let catalogue = catalogue.clone();
                    let formats_owner = owner.clone();
                    let _ = weak.upgrade_in_event_loop(move |app| {
                        if let Some(owner) = formats_owner.upgrade()
                            && commands::accepts(
                                owner.epoch.load(Ordering::Acquire),
                                epoch,
                                app.global::<AppState>().get_player_open(),
                            )
                        {
                            show_qualities(&app, &owner, catalogue);
                        }
                    });
                }
                cache.lock().unwrap().store(
                    generation,
                    &id,
                    start
                        .quality
                        .is_none()
                        .then(|| (selection_key.clone(), lookup.media.clone())),
                    lookup.catalogue.ok(),
                );
                Ok(lookup.media)
            };
            let mut metadata = Box::pin(metadata);
            let (result, info, pending_metadata) =
                startup(streams, metadata.as_mut(), restore).await;
            let position = if restore {
                info.as_ref()
                    .and_then(|info| info.as_ref().ok())
                    .and_then(|info| info.resume)
                    .unwrap_or(0.) as f32
            } else if let Some(position) = local_resume {
                position as f32
            } else {
                start.position
            };
            // Attach through one path after Load, including an early success.
            let tracking = None;
            // Only automatic picks for a new video report a codec fallback.
            let codec_notice = match &result {
                Ok(media) if start.new_video && start.quality.is_none() && !twitch => {
                    preferences.codec_fallback(&media.vcodec)
                }
                _ => None,
            };
            // Loading before RenderingSetup can make mpv reject its video output.
            for _ in 0..100 {
                if ready.load(Ordering::Acquire) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let playable = result.is_ok();
            let playback_owner = owner.clone();
            let playback_commands = commands.clone();
            let _ = weak.upgrade_in_event_loop(move |app| {
                let Some(owner) = playback_owner.upgrade() else {
                    return;
                };
                if owner.epoch.load(Ordering::Relaxed) != epoch
                    || !app.global::<AppState>().get_player_open()
                {
                    return;
                }
                if !ready.load(Ordering::Acquire) {
                    fail(
                        &app,
                        "Video rendering is unavailable. This player requires OpenGL.",
                    );
                    return;
                }
                *owner.requested_position.lock().unwrap() = position;
                match result {
                    Ok(media) => {
                        app.global::<AppState>().set_player_position(position);
                        let loaded = media.source().and_then(|source| {
                            playback_commands
                                .send(Command::Load {
                                    epoch,
                                    source,
                                    user_agent: media.user_agent,
                                    referer: media.referer,
                                    position: f64::from(position),
                                    tracking,
                                    paused: start.paused,
                                    speed: app.global::<AppState>().get_player_speed(),
                                })
                                .map_err(|_| anyhow::anyhow!("Playback worker stopped"))
                        });
                        if loaded.is_err() {
                            fail(&app, "Could not start this video. Please retry.");
                        } else if let Some(notice) = codec_notice {
                            app.global::<AppState>().set_toast(notice.into());
                        }
                    }
                    Err(error) => {
                        // A failed public recovery can still try validated
                        // signed-in streams (e.g. an account-only video).
                        if start.recovery != resolve::Mode::Public || !owner.recover(&app) {
                            fail(&app, &error.to_string());
                        }
                    }
                }
            });
            let tracking_owner = owner.clone();
            let menus = async {
                if !playable {
                    return;
                }
                let cached = cache.lock().unwrap().catalogue(&id);
                let catalogue = match cached {
                    Some(catalogue) => Ok(catalogue),
                    None => resolve::catalogue(&id, &cookies, start.recovery).await,
                };
                if let Ok(catalogue) = &catalogue {
                    cache
                        .lock()
                        .unwrap()
                        .store(generation, &id, None, Some(catalogue.clone()));
                }
                let _ = weak.upgrade_in_event_loop(move |app| {
                    let Some(owner) = owner.upgrade() else {
                        return;
                    };
                    if owner.epoch.load(Ordering::Acquire) != epoch
                        || !app.global::<AppState>().get_player_open()
                    {
                        return;
                    }
                    match catalogue {
                        Ok(catalogue) => {
                            let tracks = catalogue.subtitles.clone();
                            show_qualities(&app, &owner, catalogue);
                            let selected = if start.new_video {
                                subtitles::preferred(&tracks, preferences.subtitles)
                                    .map(|t| t.key.clone())
                            } else {
                                start.subtitle
                            };
                            show_subtitles(&app, &owner, tracks, selected.as_deref(), epoch);
                        }
                        Err(error) => {
                            app.global::<AppState>().set_player_subtitles_loading(false);
                            app.global::<AppState>().set_player_subtitle_note(
                                "Subtitle lookup failed. Refresh streams to retry.".into(),
                            );
                            app.global::<AppState>().set_player_qualities_loading(false);
                            app.global::<AppState>()
                                .set_player_quality_note(error.to_string().into());
                        }
                    }
                });
            };
            let tracking = async {
                if !playable || twitch || !SYNC_PROGRESS.load(Ordering::Relaxed) {
                    return;
                }
                let mut outcome = if pending_metadata {
                    metadata.await
                } else {
                    info
                }
                .unwrap_or(Err(progress::Unavailable::NoClient));
                let mut client = progress_client.clone();
                let mut budget = progress::RetryBudget::default();
                loop {
                    let Some(owner) = tracking_owner.upgrade() else {
                        return;
                    };
                    if progress_changes.has_changed().unwrap_or(false) {
                        lookup_revision
                            .store(*progress_changes.borrow_and_update(), Ordering::Release);
                        let current = owner.progress.read().unwrap().clone();
                        outcome = match current {
                            Some(client) => client.info(&id, false).await,
                            None => Err(progress::Unavailable::NoClient),
                        };
                    }
                    let active = || current_epoch.load(Ordering::Acquire) == epoch;
                    let result = progress::attach_with_retry(
                        outcome,
                        || async {
                            lookup_revision
                                .store(*owner.progress_changed.borrow(), Ordering::Release);
                            let current = owner.progress.read().unwrap().clone();
                            match current {
                                Some(client) => client.info(&id, false).await,
                                None => Err(progress::Unavailable::NoClient),
                            }
                        },
                        || async {
                            let recover = owner.progress_recover.read().unwrap().clone();
                            match recover {
                                Some(recover) => recover().await,
                                None => Err(crate::youtube::recovery::Failure::Browser),
                            }
                        },
                        active,
                        [
                            std::time::Duration::from_secs(2),
                            std::time::Duration::from_secs(6),
                        ],
                        &mut budget,
                    )
                    .await;
                    let Some(result) = result else {
                        return;
                    };
                    if progress_changes.has_changed().unwrap_or(false) {
                        if *progress_changes.borrow() != lookup_revision.load(Ordering::Acquire) {
                            outcome = result;
                            continue;
                        }
                        progress_changes.borrow_and_update();
                    }
                    // Always pair newly fetched metadata with the current client.
                    client = owner.progress.read().unwrap().clone().or(client);
                    match result {
                        Ok(info) => {
                            let tracking = client.zip(Some(info)).map(Box::new);
                            let _ = weak.upgrade_in_event_loop(move |app| {
                                if commands::accepts(
                                    current_epoch.load(Ordering::Acquire),
                                    epoch,
                                    app.global::<AppState>().get_player_open(),
                                ) {
                                    let _ = commands.send(Command::Tracking { epoch, tracking });
                                }
                            });
                            return;
                        }
                        Err(reason) => commands::publish(
                            &weak,
                            current_epoch.clone(),
                            epoch,
                            commands::Update::ProgressUnavailable(reason),
                        ),
                    }
                    // A later feed refresh can revive a stranded pending tracker.
                    // No timed retries after exhaustion; only verified new credentials.
                    drop(owner);
                    if progress_changes.changed().await.is_err() || !active() {
                        return;
                    }
                    // changed() marks the version seen; force a fresh lookup.
                    lookup_revision.store(*progress_changes.borrow(), Ordering::Release);
                    let Some(owner) = tracking_owner.upgrade() else {
                        return;
                    };
                    let current = owner.progress.read().unwrap().clone();
                    outcome = match current {
                        Some(client) => client.info(&id, false).await,
                        None => Err(progress::Unavailable::NoClient),
                    };
                }
            };
            tokio::join!(menus, tracking);
        }));
    }
}

/// Use wall-clock remaining time so slow playback cannot outlast the cache TTL.
fn prefetch_due(position: f32, duration: f32, speed: f32) -> bool {
    position.is_finite()
        && position >= 0.
        && duration.is_finite()
        && duration > position
        && speed.is_finite()
        && speed > 0.
        && (duration - position) / speed <= 120.
}

/// Poll both operations concurrently, but only resume makes metadata a gate.
async fn startup<T, M>(
    streams: impl std::future::Future<Output = T>,
    mut metadata: std::pin::Pin<&mut impl std::future::Future<Output = Option<M>>>,
    restore: bool,
) -> (T, Option<M>, bool) {
    if restore {
        let (streams, metadata) = tokio::join!(streams, metadata);
        return (streams, metadata, false);
    }
    tokio::pin!(streams);
    tokio::select! {
        result = &mut streams => (result, None, true),
        info = &mut metadata => (streams.await, info, false),
    }
}

fn fail(app: &AppWindow, message: &str) {
    let state = app.global::<AppState>();
    state.set_player_loading(false);
    state.set_player_buffering(false);
    state.set_player_subtitles_loading(false);
    state.set_player_qualities_loading(false);
    state.set_player_error(message.into());
    media_keys::refresh(app);
    sleep_inhibitor::refresh(app);
}

pub fn install(app: &AppWindow, runtime: Handle) -> Arc<Playback> {
    let settings = crate::config::Store::new()
        .and_then(|s| s.load_settings())
        .unwrap_or_default();
    set_sync_progress(settings.watch.sync_progress);
    commands::set_log_level(settings.engine.log_level.mpv());
    let engine_settings = settings.engine.clone();
    let engine = Mpv::with_initializer(|init| {
        engine_options(&init, &engine_settings)?;
        init.set_option("vo", "libmpv")?;
        init.set_option("terminal", "no")?;
        init.set_option("load-scripts", "no")?;
        init.set_option("ytdl", "no")?;
        init.set_option("keep-open", "yes")?;
        init.set_option("sub-auto", "no")?;
        init.set_option("network-timeout", 20.)?;
        init.set_option("volume-max", "150")?;
        init.set_option("volume", 70.)?;
        Ok(())
    })
    .ok()
    .map(Arc::new);
    let epoch = Arc::new(AtomicU64::new(0));
    media_keys::init(runtime.clone());
    let inhibitor = sleep_inhibitor::install(app);
    let report_tasks = progress::Tasks::default();
    let commands = engine.as_ref().map(|engine| {
        commands::start(
            app,
            engine.clone(),
            epoch.clone(),
            runtime.clone(),
            report_tasks.clone(),
        )
    });
    let player = Arc::new(Playback {
        sponsor: Mutex::default(),
        sponsor_settings: Mutex::new(
            crate::config::Store::new()
                .and_then(|s| s.load_settings())
                .map(|s| s.sponsorblock)
                .unwrap_or_default(),
        ),
        preview: Mutex::default(),
        preview_levels: Mutex::default(),
        pending_start: Mutex::new(None),
        // Like feed thumbnails, sheets are public images fetched without cookies.
        preview_http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .ok(),
        preferences: crate::playback_settings::wire(app),
        automatic_selection: Mutex::new(
            crate::playback_settings::Preferences::default().selection(),
        ),
        engine,
        inhibitor,
        progress: RwLock::new(None),
        progress_recover: RwLock::new(None),
        progress_changed: tokio::sync::watch::channel(0).0,
        report_tasks,
        cookies: RwLock::new(None),
        task: Mutex::new(None),
        subtitle_task: Mutex::new(None),
        standby: Mutex::new(None),
        prefetch_task: Mutex::new(None),
        prefetch_attempt: Mutex::new(None),
        recovery: Mutex::new(resolve::Mode::Normal),
        requested_position: Mutex::new(0.),
        requested_subtitle: Mutex::new(None),
        epoch,
        commands,
        ready: Arc::new(AtomicBool::new(false)),
        runtime,
        current: Mutex::new((String::new(), String::new())),
        selected: Mutex::new(None),
        choices: RwLock::new(Vec::new()),
        subtitle_choices: RwLock::new(Vec::new()),
        cache: Arc::new(Mutex::new(quality::Cache::default())),
        queue: Mutex::default(),
        frame_step: Arc::new(AtomicBool::new(false)),
    });
    controls::wire(&player, app);
    sponsorblock::wire(&player, app);
    if let Some(engine) = &player.engine {
        register_renderer(
            app,
            engine.clone(),
            player.ready.clone(),
            player.inhibitor.clone(),
            player.commands.clone(),
            player.epoch.clone(),
        );
    }
    let state = app.global::<AppState>();
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_recover_stream(move || weak.upgrade().is_some_and(|app| owner.recover(&app)));
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_prefetch_check(move || {
        if let Some(app) = weak.upgrade() {
            owner.prefetch_next(&app);
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_playback_prefetch_changed(move || {
        owner.cancel_prefetch();
        if let Some(app) = weak.upgrade() {
            owner.prefetch_next(&app);
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_playback_previews_changed(move || {
        if let Some(app) = weak.upgrade() {
            Playback::reset_preview(&app);
            owner.pick_preview(&app);
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_play_video(move |id, title| {
        if let Some(app) = weak.upgrade() {
            owner.play(&app, id.to_string(), title.to_string(), None);
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_playlist_page_finished(move |success| {
        use slint::Model;
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<AppState>();
        if ui.get_view_kind() != 4 || ui.get_player_playlist_index() < 0 {
            return;
        }
        let mut queue = owner.queue.lock().unwrap();
        if success {
            queue.append_page(ui.get_videos().iter().map(queue::Entry::from));
        }
        let waiting = std::mem::take(&mut queue.waiting_for_page);
        drop(queue);
        owner.sync_queue(&app);
        if waiting {
            if success {
                ui.invoke_player_next();
            } else {
                ui.set_toast("Could not load the next playlist page".into());
            }
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_play_playlist_entry(move |index| {
        use slint::Model;
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<AppState>();
        if ui.get_view_kind() != 4 || index < 0 {
            return;
        }
        let entries = ui
            .get_videos()
            .iter()
            .map(queue::Entry::from)
            .collect::<Vec<_>>();
        let Some(row) = entries.get(index as usize).cloned() else {
            return;
        };
        owner.queue.lock().unwrap().entries = entries;
        owner.play(&app, row.id, row.title, Some(index as usize));
    });
    let weak = app.as_weak();
    state.on_play_playlist(move || {
        use slint::Model;
        if let Some(app) = weak.upgrade() {
            let ui = app.global::<AppState>();
            let rows = ui.get_videos();
            let count = rows.row_count();
            if count > 0 {
                let index = if ui.get_playlist_shuffle() {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .subsec_nanos() as usize
                        % count
                } else {
                    0
                };
                ui.invoke_play_playlist_entry(index as i32);
            }
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_next(move || {
        use slint::Model;
        if let Some(app) = weak.upgrade() {
            let ui = app.global::<AppState>();
            let has_queue_cursor = owner.queue.lock().unwrap().current.is_some();
            if has_queue_cursor {
                let next = {
                    let queue = owner.queue.lock().unwrap();
                    let random = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .subsec_nanos() as usize;
                    queue
                        .next(ui.get_playlist_shuffle(), random)
                        .map(|index| (index, queue.entries[index].clone()))
                };
                if let Some((index, row)) = next {
                    let playlist_entry = (ui.get_player_playlist_index() >= 0).then_some(index);
                    owner.play(&app, row.id, row.title, Some(index));
                    if playlist_entry.is_none() {
                        ui.set_player_playlist_index(-1);
                    }
                } else if ui.get_view_kind() == 4
                    && ui.get_player_playlist_index() >= 0
                    && ui.get_has_more()
                {
                    owner.queue.lock().unwrap().waiting_for_page = true;
                    if !ui.get_busy() && !ui.get_refreshing() {
                        ui.invoke_reload(true);
                    }
                } else {
                    ui.set_toast("No next video available".into());
                }
            } else if ui.get_player_twitch() {
                // Twitch videos without a queue do not fall back to YouTube recommendations.
            } else if let Some(row) = ui.get_recommendations().row_data(0) {
                ui.invoke_play_video(row.id, row.title);
            } else {
                ui.set_toast("No next video available".into());
            }
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_prev(move || {
        if let Some(app) = weak.upgrade() {
            let ui = app.global::<AppState>();
            let prev = {
                let queue = owner.queue.lock().unwrap();
                queue
                    .prev()
                    .map(|index| (index, queue.entries[index].clone()))
            };
            if let Some((index, row)) = prev {
                let was_playlist = ui.get_player_playlist_index() >= 0;
                owner.play(&app, row.id, row.title, Some(index));
                if !was_playlist {
                    ui.set_player_playlist_index(-1);
                }
            } else if ui.get_player_position() > 5. || ui.get_player_twitch() {
                ui.invoke_player_seek(0.);
            } else if slint::Model::row_count(&ui.get_breadcrumbs()) >= 2 {
                ui.invoke_player_breadcrumb(-1);
            } else {
                ui.invoke_player_seek(0.);
            }
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_queue_add(move |video, play_next| {
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<AppState>();
        let entry = queue::Entry::from(video);
        let title = entry.title.clone();
        let start_now = {
            let mut queue = owner.queue.lock().unwrap();
            // If playing a single video without a queue cursor, seed the queue with it first.
            if ui.get_player_open() && queue.current.is_none() {
                let (cur_id, cur_title) = owner.current.lock().unwrap().clone();
                if !cur_id.is_empty() {
                    queue.entries.clear();
                    queue.entries.push(queue::Entry {
                        id: cur_id,
                        title: cur_title,
                        channel: ui.get_player_channel().to_string(),
                        ..Default::default()
                    });
                    queue.current = Some(0);
                }
            }
            if play_next {
                queue
                    .play_next(entry)
                    .map(|idx| (idx, queue.entries[idx].clone()))
            } else {
                queue.enqueue(entry);
                None
            }
        };
        owner.sync_queue(&app);
        if let Some((idx, row)) = start_now {
            owner.play(&app, row.id, row.title, Some(idx));
            ui.set_player_playlist_index(-1);
        } else {
            ui.set_toast(
                if play_next {
                    format!("Playing next: {title}")
                } else {
                    format!("Added to queue: {title}")
                }
                .into(),
            );
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_queue_play(move |index| {
        let Some(app) = weak.upgrade() else { return };
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let row = owner.queue.lock().unwrap().entries.get(index).cloned();
        if let Some(row) = row {
            let ui = app.global::<AppState>();
            let was_playlist = ui.get_player_playlist_index() >= 0;
            owner.play(&app, row.id, row.title, Some(index));
            if !was_playlist {
                ui.set_player_playlist_index(-1);
            }
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_queue_remove(move |index| {
        let Some(app) = weak.upgrade() else { return };
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let ui = app.global::<AppState>();
        let was_playlist = ui.get_player_playlist_index() >= 0;
        let (removed_active, next_entry, new_current) = {
            let mut queue = owner.queue.lock().unwrap();
            let was_active = queue.current == Some(index);
            if queue.remove(index).is_none() {
                return;
            }
            let next = if was_active {
                queue.current.and_then(|i| queue.entries.get(i).cloned())
            } else {
                None
            };
            (was_active, next, queue.current)
        };
        if was_playlist {
            ui.set_player_playlist_index(new_current.map_or(-1, |i| i as i32));
        }
        owner.sync_queue(&app);
        if removed_active {
            if let Some(item) = next_entry {
                owner.play(&app, item.id, item.title, new_current);
                if !was_playlist {
                    ui.set_player_playlist_index(-1);
                }
            } else {
                ui.invoke_player_close();
            }
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_queue_reorder(move |from, to| {
        let Some(app) = weak.upgrade() else { return };
        let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) else {
            return;
        };
        let ui = app.global::<AppState>();
        let was_playlist = ui.get_player_playlist_index() >= 0;
        let new_current = {
            let mut queue = owner.queue.lock().unwrap();
            if !queue.move_item(from, to) {
                return;
            }
            queue.current
        };
        if was_playlist {
            ui.set_player_playlist_index(new_current.map_or(-1, |i| i as i32));
        }
        owner.sync_queue(&app);
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_queue_clear(move || {
        let Some(app) = weak.upgrade() else { return };
        owner.queue.lock().unwrap().clear_upcoming();
        owner.sync_queue(&app);
    });
    let weak = app.as_weak();
    state.on_player_minimize(move || {
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<AppState>();
        if !ui.get_player_open() {
            return;
        }
        if ui.get_player_fullscreen() {
            app.window().set_fullscreen(false);
            ui.set_player_fullscreen(false);
        }
        if ui.get_player_pip() {
            ui.invoke_player_toggle_pip();
        }
        ui.set_player_sidebar_open(false);
        ui.set_queue_panel_open(false);
        ui.set_player_minimized(true);
    });
    let weak = app.as_weak();
    state.on_player_expand(move || {
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<AppState>();
        if ui.get_player_open() {
            ui.set_player_minimized(false);
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_breadcrumb(move |index| {
        use slint::{Model, ModelRc, VecModel};
        if let Some(app) = weak.upgrade() {
            let ui = app.global::<AppState>();
            let mut trail = ui.get_breadcrumbs().iter().collect::<Vec<_>>();
            let target = if index == -1 {
                trail.len() as i32 - 2
            } else {
                index
            };
            if target < 0 {
                ui.invoke_player_close();
                return;
            }
            if let Some(row) = trail.get(target as usize).cloned() {
                trail.truncate(target as usize + 1);
                ui.set_breadcrumbs(ModelRc::new(VecModel::from(trail)));
                ui.set_player_video_id(row.id.clone());
                let valid_index = {
                    let mut queue = owner.queue.lock().unwrap();
                    let idx = usize::try_from(row.playlist_index).ok().filter(|&i| {
                        queue
                            .entries
                            .get(i)
                            .is_some_and(|e| e.id == row.id.as_str())
                    });
                    queue.current = idx;
                    queue.waiting_for_page = false;
                    idx
                };
                let is_playlist_crumb = ui.get_view_kind() == 4
                    && valid_index.is_some_and(|i| {
                        ui.get_videos().row_data(i).is_some_and(|v| v.id == row.id)
                    });
                ui.set_player_playlist_index(if is_playlist_crumb {
                    valid_index.map_or(-1, |i| i as i32)
                } else {
                    -1
                });
                owner.sync_queue(&app);
                ui.set_scroll_reset(ui.get_scroll_reset() + 1);
                owner.load(
                    &app,
                    row.id.to_string(),
                    row.title.to_string(),
                    Start {
                        new_video: true,
                        position: row.position,
                        ..Default::default()
                    },
                );
                ui.invoke_load_video_details(row.id);
            }
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_set_speed(move |speed| {
        if speed.is_finite()
            && (0.25..=3.).contains(&speed)
            && let (Some(app), Some(commands)) = (weak.upgrade(), &owner.commands)
        {
            app.global::<AppState>().set_player_speed(speed);
            let _ = commands.send(Command::Speed(owner.epoch.load(Ordering::Acquire), speed));
        }
    });
    let owner = player.clone();
    state.on_player_frame_step(move |back| {
        // Skip while the previous step is still in progress, so holding the key
        // runs as fast as mpv can step and stops as soon as it is released.
        if let Some(commands) = &owner.commands
            && !owner.frame_step.swap(true, Ordering::AcqRel)
        {
            let _ = commands.send(Command::FrameStep(
                owner.epoch.load(Ordering::Acquire),
                back,
                owner.frame_step.clone(),
            ));
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_toggle_mute(move || {
        if let (Some(app), Some(commands)) = (weak.upgrade(), &owner.commands) {
            let ui = app.global::<AppState>();
            let muted = !ui.get_player_muted();
            ui.set_player_muted(muted);
            let _ = commands.send(Command::Mute(owner.epoch.load(Ordering::Acquire), muted));
        }
    });
    let weak = app.as_weak();
    let old_size = std::cell::Cell::new(slint::PhysicalSize::new(1440, 900));
    let old_maximized = std::cell::Cell::new(false);
    state.on_player_toggle_pip(move || {
        if let Some(app) = weak.upgrade() {
            let ui = app.global::<AppState>();
            let pip = !ui.get_player_pip();
            ui.set_player_pip(pip);
            if pip {
                old_size.set(app.window().size());
                old_maximized.set(app.window().is_maximized());
                app.window().set_maximized(false);
                app.window().set_fullscreen(false);
                ui.set_player_fullscreen(false);
                let weak = app.as_weak();
                slint::Timer::single_shot(std::time::Duration::from_millis(100), move || {
                    if let Some(app) = weak.upgrade()
                        && app.global::<AppState>().get_player_pip()
                    {
                        app.window().set_size(slint::LogicalSize::new(640., 360.));
                    }
                });
            } else {
                app.window().set_size(old_size.get());
                app.window().set_maximized(old_maximized.get());
            }
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_retry(move || {
        if let Some(app) = weak.upgrade() {
            let (id, title) = owner.current.lock().unwrap().clone();
            let state = app.global::<AppState>();
            let quality = owner.selected.lock().unwrap().clone();
            let (position, restore) = if state.get_player_duration() == 0. {
                let pos = *owner.requested_position.lock().unwrap();
                (pos, pos == 0.)
            } else {
                (state.get_player_position(), false)
            };
            owner.load(
                &app,
                id,
                title,
                Start {
                    new_video: false,
                    quality,
                    subtitle: selected_subtitle(&owner),
                    position,
                    paused: state.get_player_paused(),
                    refresh: true,
                    restore,
                    recovery: resolve::Mode::Normal,
                },
            );
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_select_quality(move |index| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let state = app.global::<AppState>();
        if !state.get_player_open() || state.get_player_loading() || index < 0 {
            return;
        }
        let quality = if index == 0 {
            None
        } else {
            let choices = owner.choices.read().unwrap();
            let Some(choice) = choices.get(index as usize - 1) else {
                return;
            };
            if choice.media.is_none() {
                return;
            }
            Some(choice.key.clone())
        };
        let (id, title) = owner.current.lock().unwrap().clone();
        owner.load(
            &app,
            id,
            title,
            Start {
                new_video: false,
                quality,
                subtitle: selected_subtitle(&owner),
                position: state.get_player_position(),
                paused: state.get_player_paused(),
                refresh: false,
                restore: false,
                recovery: resolve::Mode::Normal,
            },
        );
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_select_subtitle(move |index| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let state = app.global::<AppState>();
        if !state.get_player_open()
            || state.get_player_loading()
            || state.get_player_subtitles_loading()
            || !state.get_player_error().is_empty()
            || index < 0
        {
            return;
        }
        owner.load_subtitle(&app, index, owner.epoch.load(Ordering::Acquire));
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_preview(move |seconds| {
        if let Some(app) = weak.upgrade() {
            let update = owner.preview.lock().unwrap().hover(seconds);
            owner.apply_preview(&app, update);
        }
    });
    let owner = player.clone();
    state.on_player_preview_end(move || owner.preview.lock().unwrap().leave());
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_close(move || {
        owner.cancel();
        // Closing during extraction aborts the task before it can refill the slot.
        owner.prepare_lookup();
        owner.forget_preview();
        owner.preview.lock().unwrap().leave();
        if let Some(app) = weak.upgrade() {
            Playback::reset_preview(&app);
            let state = app.global::<AppState>();
            if state.get_player_pip() {
                state.invoke_player_toggle_pip();
            }
            state.invoke_player_set_stats(false);
            state.set_player_open(false);
            state.set_player_minimized(false);
            state.set_queue_panel_open(false);
            state.set_player_playlist_index(-1);
            *owner.queue.lock().unwrap() = queue::Queue::default();
            owner.sync_queue(&app);
            state.set_player_fullscreen(false);
            app.window().set_fullscreen(false);
            media_keys::refresh(&app);
            sleep_inhibitor::refresh(&app);
        } else {
            owner.inhibitor.release();
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_toggle(move || {
        if let (Some(app), Some(commands)) = (weak.upgrade(), &owner.commands) {
            let state = app.global::<AppState>();
            if state.get_player_loading() || !state.get_player_error().is_empty() {
                return;
            }
            let _ = commands.send(Command::Toggle(
                owner.epoch.load(Ordering::Acquire),
                state.get_player_ended(),
            ));
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_play_comment_timestamp(move |link| {
        let Some(seconds) = link
            .strip_prefix("comment-time:")
            .and_then(|s| s.parse::<u32>().ok())
        else {
            return;
        };
        let (Some(app), Some(commands)) = (weak.upgrade(), &owner.commands) else {
            return;
        };
        let state = app.global::<AppState>();
        if !state.get_player_open()
            || state.get_player_loading()
            || !state.get_player_error().is_empty()
        {
            return;
        }
        let seconds = if state.get_player_duration() > 0. {
            (seconds as f32).min(state.get_player_duration())
        } else {
            seconds as f32
        };
        let _ = commands.send(Command::SeekAndPlay(
            owner.epoch.load(Ordering::Acquire),
            seconds,
        ));
        state.set_scroll_reset(state.get_scroll_reset() + 1);
    });
    let owner = player.clone();
    let weak = app.as_weak();
    state.on_player_seek(move |seconds| {
        if seconds.is_finite()
            && let Some(commands) = &owner.commands
        {
            if let Some(app) = weak.upgrade() {
                app.global::<AppState>().set_chat_follow(true);
            }
            let _ = commands.send(Command::Seek(
                owner.epoch.load(Ordering::Acquire),
                seconds.max(0.),
            ));
        }
    });
    let (weak, owner) = (app.as_weak(), player.clone());
    state.on_player_volume_changed(move |volume| {
        if volume.is_finite()
            && let Some(commands) = &owner.commands
        {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let ui = app.global::<AppState>();
            let volume = volume.clamp(
                0.,
                if ui.get_player_volume_boost() {
                    150.
                } else {
                    100.
                },
            );
            ui.set_player_volume(volume);
            if volume > 0. && ui.get_player_muted() {
                ui.set_player_muted(false);
                let _ = commands.send(Command::Mute(owner.epoch.load(Ordering::Acquire), false));
            }
            let _ = commands.send(Command::Volume(owner.epoch.load(Ordering::Acquire), volume));
        }
    });
    let weak = app.as_weak();
    state.on_player_toggle_fullscreen(move || {
        if let Some(app) = weak.upgrade() {
            let state = app.global::<AppState>();
            let fullscreen = !app.window().is_fullscreen();
            app.window().set_fullscreen(fullscreen);
            state.set_player_fullscreen(fullscreen);
        }
    });
    player
}

fn register_renderer(
    app: &AppWindow,
    engine: Arc<Mpv>,
    ready: Arc<AtomicBool>,
    inhibitor: Arc<sleep_inhibitor::SleepInhibitor>,
    commands: Option<std::sync::mpsc::Sender<Command>>,
    epoch: Arc<AtomicU64>,
) {
    let weak = app.as_weak();
    let mut renderer: Option<render::Renderer> = None;
    let result = app
        .window()
        .set_rendering_notifier(move |state, api| match state {
            slint::RenderingState::RenderingSetup => {
                inhibitor.on_surface_ready();
                let slint::GraphicsAPI::NativeOpenGL { get_proc_address } = api else {
                    return;
                };
                let redraw = weak.clone();
                match render::Renderer::new(engine.clone(), get_proc_address, move || {
                    let _ = redraw.upgrade_in_event_loop(|app| app.window().request_redraw());
                }) {
                    Ok(value) => {
                        renderer = Some(value);
                        ready.store(true, Ordering::Release);
                    }
                    Err(_) => {
                        let _ = weak.upgrade_in_event_loop(|app| {
                            fail(&app, "Could not initialize OpenGL video rendering.")
                        });
                    }
                }
            }
            slint::RenderingState::BeforeRendering => {
                let (Some(renderer), Some(app)) = (renderer.as_mut(), weak.upgrade()) else {
                    return;
                };
                let state = app.global::<AppState>();
                if !state.get_player_open() || !state.get_player_error().is_empty() {
                    return;
                }
                let scale = app.window().scale_factor();
                let width = state.get_player_width() * scale;
                let height = state.get_player_height() * scale;
                // Layout can still be settling. Do not publish a 1px texture
                // stretched across the player while its size is unavailable.
                if !width.is_finite() || !height.is_finite() || width < 1. || height < 1. {
                    return;
                }
                match renderer.render(width as u32, height as u32) {
                    Ok(Some(image)) => state.set_player_texture(image),
                    Ok(None) => {}
                    Err(_) => {
                        if state.get_player_error().is_empty() {
                            let next = epoch.fetch_add(1, Ordering::AcqRel) + 1;
                            if let Some(commands) = &commands {
                                let _ = commands.send(Command::Stop(next));
                            }
                            fail(&app, "Could not render the video. Please retry.");
                        }
                    }
                }
            }
            slint::RenderingState::RenderingTeardown => {
                // Release the Wayland idle inhibitor synchronously before winit
                // destroys wl_surface / wl_display.
                inhibitor.on_surface_teardown();
                ready.store(false, Ordering::Release);
                // Slint holds its window state mutably during teardown. Clear
                // the UI image later; setting it here requests a reentrant draw.
                let ready = ready.clone();
                let _ = weak.upgrade_in_event_loop(move |app| {
                    if !ready.load(Ordering::Acquire) {
                        app.global::<AppState>()
                            .set_player_texture(slint::Image::default());
                    }
                });
                renderer = None;
            }
            _ => {}
        });
    if result.is_err() {
        fail(app, "The OpenGL video renderer is unavailable.");
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[test]
    fn prefetch_waits_until_two_minutes_remain_at_the_current_speed() {
        assert!(!prefetch_due(0., 600., 1.));
        assert!(!prefetch_due(479., 600., 1.));
        assert!(prefetch_due(480., 600., 1.));
        assert!(prefetch_due(0., 90., 1.));
        assert!(!prefetch_due(480., 600., 0.25));
        assert!(prefetch_due(570., 600., 0.25));
        assert!(prefetch_due(360., 600., 2.));
        for (position, duration, speed) in [
            (0., 0., 1.),
            (600., 600., 1.),
            (601., 600., 1.),
            (-1., 90., 1.),
            (0., f32::INFINITY, 1.),
            (f32::NAN, 90., 1.),
            (0., 90., 0.),
        ] {
            assert!(!prefetch_due(position, duration, speed));
        }
    }

    #[tokio::test]
    async fn playback_without_resume_does_not_wait_for_metadata() {
        let mut metadata = std::pin::pin!(std::future::pending::<Option<u32>>());
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            startup(async { "stream" }, metadata.as_mut(), false),
        )
        .await
        .unwrap();
        assert_eq!(result, ("stream", None, true));
    }

    #[tokio::test]
    async fn resume_waits_for_metadata_and_retains_the_server_position() {
        let (send, receive) = tokio::sync::oneshot::channel();
        let mut metadata = std::pin::pin!(async { receive.await.ok() });
        let mut startup = Box::pin(startup(async { "stream" }, metadata.as_mut(), true));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut startup)
                .await
                .is_err()
        );
        send.send(42).unwrap();
        assert_eq!(startup.await, ("stream", Some(42), false));
    }

    #[tokio::test]
    async fn early_metadata_is_kept_while_streams_load() {
        let (send, receive) = tokio::sync::oneshot::channel();
        let mut metadata = std::pin::pin!(async { Some(42) });
        let mut startup = Box::pin(startup(
            async { receive.await.unwrap() },
            metadata.as_mut(),
            false,
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut startup)
                .await
                .is_err()
        );
        send.send("stream").unwrap();
        assert_eq!(startup.await, ("stream", Some(42), false));
    }
}
