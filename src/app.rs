use crate::{
    AppState, AppWindow, BrowserProfile, VideoData,
    browser::{self, Selection},
    config::Store,
    feed::{FeedPage, PageCache, ThumbnailCache},
    youtube::{self, Session, Video, View},
};
use slint::{ComponentHandle, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, watch};

mod actions;
mod avatars;
mod blocklist;
mod bookmarks;
mod folders;
mod open;
mod search_recent;
mod settings;
mod shorts;
mod twitch;
mod twitch_chat;

enum Command {
    SessionRecovered {
        from: Arc<Session>,
        to: Arc<Session>,
        adopted: tokio::sync::oneshot::Sender<bool>,
    },
    /// Carries a link from the command line, opened once connected.
    Start(Option<crate::url_open::Target>),
    Scan,
    ConnectIndex(usize, i32),
    ConnectSaved(usize),
    Connect(Selection),
    /// Pasted cookies for a new profile, or to replace a saved one's cookies.
    ConnectPasted {
        text: String,
        name: String,
        /// Vault path of the saved profile being replaced.
        replace: Option<std::path::PathBuf>,
    },
    /// A saved pasted profile picked by its vault path, which stays valid
    /// when the saved list changes.
    ConnectSavedPath(std::path::PathBuf),
    RemoveProfile(Selection),
    /// Try the last connection attempt again from the start-up splash.
    Retry,
    /// Leave the splash (cancelling any connection) and open the profile picker.
    ChangeBrowser,
    ProfileDetails {
        selection: Selection,
        account: crate::config::AccountProfile,
        origin: Option<Arc<Session>>,
    },
    PlaylistChanged {
        bookmarks_current: bool,
        playlist: String,
        session: Arc<Session>,
    },
    Load {
        view: Option<View>,
        more: bool,
        epoch: u64,
    },
    /// Settings → Storage: drop the in-memory thumbnails.
    ClearThumbnails,
    /// Settings → Storage: forget the loaded videos' watch progress.
    ClearWatchProgress,
    /// The watched threshold changed, so loaded videos are labelled again.
    Reannotate,
}

/// `initial` is a link from the command line, opened once connected.
pub fn wire(
    app: &AppWindow,
    initial: Option<crate::url_open::Target>,
) -> (tokio::runtime::Runtime, Arc<crate::player::Playback>) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Could not start the background worker");
    let (sender, receiver) = mpsc::unbounded_channel();
    #[cfg(target_os = "macos")]
    crate::macos_tools::wire(app, runtime.handle().clone());
    crate::updates::wire(app, runtime.handle().clone());
    let player = crate::player::install(app, runtime.handle().clone());
    let generation = Arc::new(AtomicU64::new(0));
    let session_slot = Arc::new(std::sync::RwLock::new(None));
    avatars::wire(app, runtime.handle().clone());
    folders::wire(app, runtime.handle().clone());
    let shared_blocklist = blocklist::wire(app);
    let search_state = search_recent::wire(app, runtime.handle().clone(), session_slot.clone());
    actions::wire(
        app,
        runtime.handle().clone(),
        session_slot.clone(),
        sender.clone(),
        shared_blocklist.clone(),
    );
    bookmarks::wire(
        app,
        runtime.handle().clone(),
        session_slot.clone(),
        sender.clone(),
        generation.clone(),
    );
    twitch::wire(app, runtime.handle().clone());
    twitch_chat::wire(app, runtime.handle().clone());
    settings::wire(
        app,
        runtime.handle().clone(),
        player.clone(),
        sender.clone(),
        session_slot.clone(),
    );
    let ui = app.global::<AppState>();
    if let Ok(settings) = Store::new().and_then(|s| s.load_settings()) {
        ui.set_hide_shorts(!settings.show_shorts);
    }
    let weak = app.as_weak();
    ui.on_hide_shorts_changed(move |hide| {
        if let Some(app) = weak.upgrade() {
            let state = app.global::<AppState>();
            if let Err(error) = Store::new().and_then(|s| s.save_show_shorts(!hide)) {
                state.set_hide_shorts(!hide);
                state.set_error(format!("Could not save Shorts setting: {error}").into());
            }
            reflow(&app, state.get_feed_columns());
        }
    });
    let (send, weak) = (sender.clone(), app.as_weak());
    ui.on_switch_profile(move |index| {
        if index >= 0 && begin(&weak, "Connecting saved profile…") {
            if let Some(app) = weak.upgrade() {
                let state = app.global::<AppState>();
                state.set_account_menu_open(false);
                state.set_sync_menu_open(false);
                state.invoke_player_close();
            }
            let _ = send.send(Command::ConnectSaved(index as usize));
        }
    });
    let (send, weak) = (sender.clone(), app.as_weak());
    ui.on_connect_pasted(move |text, name, replace| {
        if begin(&weak, "Checking the pasted cookies…") {
            if let Some(app) = weak.upgrade() {
                app.global::<AppState>().set_paste_error("".into());
            }
            let _ = send.send(Command::ConnectPasted {
                text: text.to_string(),
                name: name.trim().chars().take(60).collect(),
                replace: (!replace.is_empty()).then(|| replace.as_str().into()),
            });
        }
    });
    let (send, weak) = (sender.clone(), app.as_weak());
    ui.on_connect_saved_path(move |path| {
        if !path.is_empty() && begin(&weak, "Connecting saved profile…") {
            let _ = send.send(Command::ConnectSavedPath(path.as_str().into()));
        }
    });
    let (send, weak) = (sender.clone(), app.as_weak());
    ui.on_remove_profile(move |index| {
        if let Some(app) = weak.upgrade() {
            let state = app.global::<AppState>();
            // Capture the identity from the displayed model before queuing.
            // The worker's list may change before it receives this command.
            if let Some(selection) = removal_selection(&state.get_saved_profiles(), index) {
                state.set_account_menu_open(false);
                let _ = send.send(Command::RemoveProfile(selection));
            }
        }
    });
    ui.on_format_comment(|text| crate::comment_timestamps::format(&text));
    ui.on_matches(|name, query| name.to_lowercase().contains(&query.to_lowercase()));
    ui.on_channel_count(|rows, query, subscribed_only| {
        let query = query.to_lowercase();
        rows.iter()
            .filter(|row| {
                (!subscribed_only || row.subscribed) && row.title.to_lowercase().contains(&query)
            })
            .count() as i32
    });
    let weak = app.as_weak();
    ui.on_reflow_feed(move |columns| {
        if let Some(app) = weak.upgrade() {
            reflow(&app, columns);
        }
    });
    let (send, weak, epoch) = (sender.clone(), app.as_weak(), generation.clone());
    ui.on_open_subscriptions(move |channels| {
        navigate(
            &weak,
            &send,
            &epoch,
            if channels {
                View::Channels
            } else {
                View::Subscriptions
            },
        )
    });
    let (send, weak, epoch) = (sender.clone(), app.as_weak(), generation.clone());
    ui.on_open_channel(move |id, tab, sort, query| {
        navigate(
            &weak,
            &send,
            &epoch,
            View::Channel {
                id: id.to_string(),
                tab: tab.clamp(0, 2),
                sort: sort.clamp(0, 2),
                query: query.trim().chars().take(500).collect(),
            },
        );
    });
    let (send, weak) = (sender.clone(), app.as_weak());
    ui.on_retry_startup(move || {
        if !begin(&weak, "Retrying connection…") {
            return;
        }
        if let Some(app) = weak.upgrade() {
            app.global::<AppState>().set_startup_failed(false);
        }
        let _ = send.send(Command::Retry);
    });
    // Connecting runs on the worker, so cancel it directly before queuing the picker.
    let (cancel_connect, cancel) = tokio::sync::watch::channel(0u64);
    let (send, weak, epoch) = (sender.clone(), app.as_weak(), generation.clone());
    ui.on_change_browser(move || {
        cancel_connect.send_modify(|n| *n += 1);
        epoch.fetch_add(1, Ordering::Relaxed);
        if let Some(app) = weak.upgrade() {
            let state = app.global::<AppState>();
            state.invoke_player_close();
            state.set_initializing(false);
            state.set_startup_failed(false);
            state.set_account_menu_open(false);
            state.set_sync_menu_open(false);
            state.set_settings_open(false);
            state.set_twitch_open(false);
            state.set_setup_open(true);
            state.set_busy(true);
            state.set_error("".into());
            state.set_manual_profile_path("".into());
        }
        let _ = send.send(Command::ChangeBrowser);
    });
    let (weak, handle) = (app.as_weak(), runtime.handle().clone());
    ui.on_browse_profile_folder(move || {
        let Some(app) = weak.upgrade() else { return };
        let state = app.global::<AppState>();
        if state.get_busy() || state.get_profile_dialog_open() {
            return;
        }
        state.set_profile_dialog_open(true);
        // Create on the UI thread for macOS, await off-thread on every platform.
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Choose your browser profile folder")
            .pick_folder();
        let weak = weak.clone();
        handle.spawn(async move {
            let folder = dialog.await;
            update(&weak, move |app| {
                let state = app.global::<AppState>();
                state.set_profile_dialog_open(false);
                if state.get_setup_open()
                    && !state.get_initializing()
                    && let Some(folder) = folder
                {
                    state.set_manual_profile_path(folder.path().display().to_string().into());
                    state.set_selected_profile(-1);
                    state.set_error("".into());
                }
            });
        });
    });
    let (send, weak) = (sender.clone(), app.as_weak());
    ui.on_scan_profiles(move || {
        if begin(&weak, "Looking for browser profiles…") {
            let _ = send.send(Command::Scan);
        }
    });
    let (send, weak) = (sender.clone(), app.as_weak());
    ui.on_connect_profile(move |index, keyring| {
        if index >= 0 && begin(&weak, "Reading cookies and checking your YouTube sign-in…") {
            let _ = send.send(Command::ConnectIndex(index as usize, keyring));
        }
    });
    let (send, weak) = (sender.clone(), app.as_weak());
    ui.on_connect_manual(move |browser, profile, keyring| {
        let profile = match browser::profile_path(&profile) {
            Ok(path) => path,
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.global::<AppState>().set_error(error.to_string().into());
                }
                return;
            }
        };
        if begin(&weak, "Reading cookies and checking your YouTube sign-in…") {
            // The picker only asks for a folder; guess its browser when none is given.
            let browser = match browser.as_str() {
                "" => browser::infer(&profile).to_owned(),
                browser => browser.to_owned(),
            };
            let _ = send.send(Command::Connect(Selection {
                browser,
                profile,
                keyring: keyring_value(keyring),
            }));
        }
    });
    let (send, weak) = (sender.clone(), app.as_weak());
    let epoch = generation.clone();
    ui.on_load_feed(move |history| {
        navigate(
            &weak,
            &send,
            &epoch,
            if history { View::History } else { View::Home },
        )
    });
    let (send, weak) = (sender.clone(), app.as_weak());
    let epoch = generation.clone();
    let search_rec = search_state.clone();
    let (link_player, link_sessions, link_runtime) = (
        player.clone(),
        session_slot.clone(),
        runtime.handle().clone(),
    );
    ui.on_search(move |query| {
        let query = query.trim();
        if query.is_empty() {
            return;
        }
        // A pasted link opens directly instead of being searched for.
        if let Some(target) = crate::url_open::parse(query) {
            if let Some(app) = weak.upgrade() {
                open::open(&app, &link_player, &link_sessions, &link_runtime, target);
            }
            return;
        }
        if query.chars().count() > 500 {
            if let Some(app) = weak.upgrade() {
                app.global::<AppState>()
                    .set_error("Keep your search under 500 characters.".into());
            }
            return;
        }
        let filter = if let Some(app) = weak.upgrade() {
            search_rec.record(&app, query);
            let ui = app.global::<AppState>();
            youtube::SearchFilterSpec {
                sort: ui.get_search_sort().clamp(0, 3) as u8,
                date: ui.get_search_date().clamp(0, 5) as u8,
                duration: ui.get_search_duration().clamp(0, 3) as u8,
                kind: ui.get_search_type().clamp(0, 3) as u8,
            }
        } else {
            youtube::SearchFilterSpec::default()
        };
        navigate(
            &weak,
            &send,
            &epoch,
            View::Search {
                query: query.to_owned(),
                filter,
            },
        );
    });
    let weak = app.as_weak();
    ui.on_search_filters_changed(move || {
        if let Some(app) = weak.upgrade() {
            let ui = app.global::<AppState>();
            if ui.get_view_kind() == 2 && !ui.get_search_text().trim().is_empty() {
                ui.invoke_search(ui.get_search_text());
            }
        }
    });
    let weak = app.as_weak();
    ui.on_search_filters_reset(move || {
        if let Some(app) = weak.upgrade() {
            let ui = app.global::<AppState>();
            ui.set_search_sort(0);
            ui.set_search_date(0);
            ui.set_search_duration(0);
            ui.set_search_type(0);
            if ui.get_view_kind() == 2 && !ui.get_search_text().trim().is_empty() {
                ui.invoke_search(ui.get_search_text());
            }
        }
    });
    let weak = app.as_weak();
    ui.on_open_card_menu(move |video, x, y| {
        if let Some(app) = weak.upgrade() {
            let ui = app.global::<AppState>();
            let is_twitch = video.id.starts_with("twitch:");
            ui.set_card_menu_video(video);
            ui.set_card_menu_x(x);
            ui.set_card_menu_y(y);
            ui.set_card_menu_twitch(is_twitch);
            ui.set_card_menu_open(true);
        }
    });
    let weak = app.as_weak();
    ui.on_history_filter_changed(move |text| {
        if let Some(app) = weak.upgrade() {
            let ui = app.global::<AppState>();
            ui.set_history_filter(text);
            reflow(&app, ui.get_feed_columns());
        }
    });
    let (send, weak, epoch) = (sender.clone(), app.as_weak(), generation.clone());
    ui.on_history_search_submit(move |query| {
        let query = query.trim();
        if query.is_empty() {
            if let Some(app) = weak.upgrade() {
                app.global::<AppState>().invoke_history_search_clear();
            }
            return;
        }
        if let Some(app) = weak.upgrade() {
            app.global::<AppState>()
                .set_history_remote_query(query.into());
        }
        navigate(&weak, &send, &epoch, View::HistorySearch(query.to_owned()));
    });
    let (send, weak, epoch) = (sender.clone(), app.as_weak(), generation.clone());
    ui.on_history_search_clear(move || {
        if let Some(app) = weak.upgrade() {
            let ui = app.global::<AppState>();
            let had_remote = !ui.get_history_remote_query().is_empty();
            ui.set_history_filter("".into());
            ui.set_history_remote_query("".into());
            if had_remote {
                navigate(&weak, &send, &epoch, View::History);
            } else {
                reflow(&app, ui.get_feed_columns());
            }
        }
    });
    let (send, weak) = (sender.clone(), app.as_weak());
    let epoch = generation.clone();
    ui.on_open_playlists(move || navigate(&weak, &send, &epoch, View::Playlists));
    let (send, weak) = (sender.clone(), app.as_weak());
    let epoch = generation.clone();
    ui.on_open_playlist(move |input| match youtube::playlist_id(input.as_str()) {
        Ok(id) => navigate(&weak, &send, &epoch, View::Playlist(id)),
        Err(error) => {
            if let Some(app) = weak.upgrade() {
                app.global::<AppState>().set_error(error.to_string().into());
            }
        }
    });
    let (send, weak) = (sender.clone(), app.as_weak());
    let epoch = generation.clone();
    ui.on_reload(move |more| {
        if begin(&weak, "Loading from YouTube…") {
            let _ = send.send(Command::Load {
                view: None,
                more,
                epoch: epoch.fetch_add(1, Ordering::Relaxed) + 1,
            });
        }
    });
    ui.set_busy(true);
    ui.set_status("Looking for your saved browser…".into());
    runtime.spawn(crate::cookies::vault::retry_pending());
    runtime.spawn(worker(
        receiver,
        sender.clone(),
        app.as_weak(),
        generation,
        player.clone(),
        session_slot,
        cancel,
    ));
    let _ = sender.send(Command::Start(initial));
    (runtime, player)
}

fn prepare(app: &AppWindow, view: &View) {
    let state = app.global::<AppState>();
    if state.get_player_open() {
        state.invoke_player_minimize();
    }
    state.set_card_menu_open(false);
    state.set_settings_open(false);
    state.set_twitch_open(false);
    state.set_scroll_reset(state.get_scroll_reset() + 1);
    state.set_sections(ModelRc::default());
    state.set_channel_filter("".into());
    if !matches!(view, View::History | View::HistorySearch(_)) {
        state.set_history_filter("".into());
        state.set_history_remote_query("".into());
    } else if matches!(view, View::History) {
        state.set_history_remote_query("".into());
    }
    if let View::Playlist(id) = view {
        state.set_current_playlist(id.into());
    } else {
        state.set_current_playlist("".into());
    }
    if let View::Channel {
        id,
        tab,
        sort,
        query,
    } = view
    {
        if state.get_channel_id() != id {
            state.set_channel_name("".into());
            state.set_channel_banner(slint::Image::default());
            state.set_channel_avatar("".into());
        }
        state.set_channel_id(id.into());
        state.set_channel_tab(*tab);
        state.set_channel_sort(*sort);
        state.set_channel_query(query.into());
    }
    state.set_view_kind(view.kind());
    state.set_page_title(view.title().into());
    state.set_page_subtitle(view.subtitle().into());
    state.set_videos(ModelRc::default());
    state.set_has_more(false);
    state.set_refreshing(false);
}

fn navigate(
    weak: &slint::Weak<AppWindow>,
    sender: &mpsc::UnboundedSender<Command>,
    generation: &Arc<AtomicU64>,
    view: View,
) {
    if let Some(app) = weak.upgrade()
        && app.global::<AppState>().get_connected()
    {
        app.global::<AppState>().set_busy(false);
    }
    if begin(weak, "Loading from YouTube…") {
        if let Some(app) = weak.upgrade() {
            prepare(&app, &view);
        }
        let _ = sender.send(Command::Load {
            view: Some(view),
            more: false,
            epoch: generation.fetch_add(1, Ordering::Relaxed) + 1,
        });
    }
}

fn begin(weak: &slint::Weak<AppWindow>, status: &str) -> bool {
    let Some(app) = weak.upgrade() else {
        return false;
    };
    let state = app.global::<AppState>();
    if state.get_busy() {
        return false;
    }
    state.set_busy(true);
    state.set_error("".into());
    state.set_status(status.into());
    true
}

fn keyring_value(index: i32) -> Option<String> {
    match index {
        1 => Some("GNOMEKEYRING"),
        2 => Some("KWALLET6"),
        3 => Some("KWALLET5"),
        4 => Some("KWALLET"),
        5 => Some("BASICTEXT"),
        _ => None,
    }
    .map(str::to_owned)
}

fn update(weak: &slint::Weak<AppWindow>, f: impl FnOnce(AppWindow) + Send + 'static) {
    let _ = weak.upgrade_in_event_loop(f);
}

// A cancelled connection can already have UI updates queued on the event loop.
// Keep its receiver version so those updates cannot reopen the splash or feed.
fn update_startup(
    weak: &slint::Weak<AppWindow>,
    cancel: &watch::Receiver<u64>,
    f: impl FnOnce(AppWindow) + Send + 'static,
) {
    let cancel = cancel.clone();
    update(weak, move |app| {
        if !cancel.has_changed().unwrap_or(true) {
            f(app);
        }
    });
}

fn publish_profiles(weak: &slint::Weak<AppWindow>, discovery: browser::Discovery) {
    let current = Store::new().and_then(|s| s.load()).ok().flatten();
    let (rows, selected) = picker_rows(&discovery.profiles, current.as_ref());
    let temporary = rows.iter().filter(|r| r.temporary).count() as i32;
    update(weak, move |app| {
        let state = app.global::<AppState>();
        state.set_profiles(ModelRc::new(VecModel::from(rows)));
        state.set_selected_profile(selected);
        state.set_temporary_profiles(temporary);
        state.set_scan_warning(discovery.warning.into());
        state.set_status("".into());
        state.set_busy(false);
        state.set_initializing(false);
    });
}

/// Display group for a discovered profile: browser name and its data folder.
/// Temporary automation profiles share one group.
fn profile_group(profile: &Selection) -> (String, std::path::PathBuf) {
    if profile.temporary() {
        return ("Temporary profiles".into(), std::path::PathBuf::new());
    }
    let label = profile.label();
    let name = label.split_once(" · ").map_or(label.as_str(), |(n, _)| n);
    (name.to_owned(), profile.root())
}

/// Orders profiles group by group, keeping discovery order inside each group and
/// moving temporary profiles last. Connecting uses indices into this order.
fn group_profiles(profiles: &mut [Selection]) {
    let mut seen: Vec<(String, std::path::PathBuf)> = Vec::new();
    for profile in profiles.iter() {
        let group = profile_group(profile);
        if !seen.contains(&group) {
            seen.push(group);
        }
    }
    profiles.sort_by_key(|p| {
        let group = profile_group(p);
        (p.temporary(), seen.iter().position(|g| *g == group))
    });
}

/// Picker rows for already grouped profiles, plus the row in use (or -1).
fn picker_rows(profiles: &[Selection], current: Option<&Selection>) -> (Vec<BrowserProfile>, i32) {
    let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf());
    let tidy = |path: &std::path::Path| match home.as_ref().and_then(|h| path.strip_prefix(h).ok())
    {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    };
    let mut previous = None;
    let rows = profiles
        .iter()
        .map(|profile| {
            let group = profile_group(profile);
            let first = previous.as_ref() != Some(&group);
            let temporary = profile.temporary();
            let file = profile
                .profile
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            // Automation tools nest a Default profile inside a uniquely named folder.
            let name = match profile.profile.parent().and_then(|p| p.file_name()) {
                Some(parent) if temporary && file == "Default" => {
                    parent.to_string_lossy().into_owned()
                }
                _ => file.into_owned(),
            };
            let row = BrowserProfile {
                label: profile.label().into(),
                path: profile.profile.display().to_string().into(),
                name: name.into(),
                root: if temporary {
                    "made by automation and test tools".into()
                } else {
                    tidy(&group.1).into()
                },
                initials: initials(&group.0).into(),
                tone: tone(&group.0),
                group: group.0.as_str().into(),
                first,
                temporary,
                ..Default::default()
            };
            previous = Some(group);
            row
        })
        .collect();
    let selected = current
        .and_then(|c| {
            profiles
                .iter()
                .position(|p| p.browser == c.browser && p.profile == c.profile)
        })
        .map_or(-1, |i| i as i32);
    (rows, selected)
}

fn apply_sync_status(app: &AppWindow, status: crate::watch::SyncStatus) {
    let state = app.global::<AppState>();
    state.set_sync_running(status.running);
    state.set_sync_complete(status.complete);
    state.set_sync_failed(status.failed);
    state.set_sync_count(status.count.to_string().into());
    state.set_sync_title(status.title.into());
    state.set_sync_detail(status.detail.into());
    state.set_sync_warning(status.warning.into());
}

fn publish_watch(weak: &slint::Weak<AppWindow>, session: &Session, videos: &mut [Video]) {
    session.annotate(videos);
    let flags: std::collections::HashMap<_, _> = videos
        .iter()
        .map(|v| {
            (
                (slint::SharedString::from(v.id.as_str()), v.playlist),
                (v.watched, v.watch_progress.map(i32::from).unwrap_or(-1)),
            )
        })
        .collect();
    let note = session.watch_note();
    let sync = session.sync_status();
    update(weak, move |app| {
        apply_sync_status(&app, sync);
        let state = app.global::<AppState>();
        state.set_watch_note(note.into());
        let model = state.get_videos();
        let mut changed = false;
        for (index, mut row) in model.iter().enumerate() {
            if let Some(&(watched, progress)) = flags.get(&(row.id.clone(), row.playlist))
                && (row.watched != watched || row.watch_progress != progress)
            {
                row.watched = watched;
                row.watch_progress = progress;
                model.set_row_data(index, row);
                changed = true;
            }
        }
        if changed && state.get_hide_watched() {
            reflow(&app, state.get_feed_columns());
        }
    });
}

fn removal_selection(rows: &ModelRc<BrowserProfile>, index: i32) -> Option<Selection> {
    let row = rows.row_data(usize::try_from(index).ok()?)?;
    serde_json::from_str(&row.selection_key).ok()
}

fn publish_saved_profiles(
    weak: &slint::Weak<AppWindow>,
    settings: &crate::config::Settings,
) -> Vec<Selection> {
    let profiles = settings
        .profiles
        .iter()
        .map(|p| p.selection.clone())
        .collect::<Vec<_>>();
    let active = profiles
        .iter()
        .position(|p| Some(p) == settings.current_profile.as_ref())
        .map_or(-1, |i| i as i32);
    let rows = settings
        .profiles
        .iter()
        .map(|p| BrowserProfile {
            selection_key: serde_json::to_string(&p.selection)
                .unwrap_or_default()
                .into(),
            label: p.label().into(),
            pasted: p.selection.pasted(),
            path: p.selection.profile.to_string_lossy().into_owned().into(),
            name: if p.youtube.name.is_empty() {
                "YouTube profile".into()
            } else {
                p.youtube.name.as_str().into()
            },
            initials: initials(&p.youtube.name).into(),
            avatar: p.youtube.avatar.as_str().into(),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    update(weak, move |app| {
        let ui = app.global::<AppState>();
        if let Some(current) = rows.get(active as usize) {
            ui.set_account_name(current.name.clone());
            ui.set_account_initial(current.initials.clone());
            ui.set_account_avatar(current.avatar.clone());
            ui.set_account_label(current.label.clone());
        }
        ui.set_pasted_profile_count(rows.iter().filter(|r| r.pasted).count() as i32);
        ui.set_saved_profiles(ModelRc::new(VecModel::from(rows)));
        ui.set_active_profile(active);
    });
    profiles
}

fn progress_recoverer(
    session: &Arc<Session>,
    sender: &mpsc::UnboundedSender<Command>,
) -> crate::player::progress::Recover {
    let session = Arc::downgrade(session);
    let sender = sender.clone();
    Arc::new(move || {
        let session = session.clone();
        let sender = sender.clone();
        Box::pin(async move {
            let from = session
                .upgrade()
                .ok_or(youtube::recovery::Failure::Browser)?;
            let to = from.recover().await?;
            let (adopted, wait) = tokio::sync::oneshot::channel();
            sender
                .send(Command::SessionRecovered { from, to, adopted })
                .map_err(|_| youtube::recovery::Failure::Browser)?;
            match tokio::time::timeout(Duration::from_secs(5), wait).await {
                Ok(Ok(true)) => Ok(()),
                _ => Err(youtube::recovery::Failure::Browser),
            }
        })
    })
}

fn replace_current<T>(
    current: &mut Option<Arc<T>>,
    from: &Arc<T>,
    to: Arc<T>,
    adopted: impl FnOnce(),
) -> bool {
    if current
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, &to))
    {
        return true;
    }
    if !current
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, from))
    {
        return false;
    }
    adopted();
    *current = Some(to);
    true
}

/// The app worker is the only publisher. Navigation does not invalidate a
/// same-account refresh; replacing or removing the session always does.
fn adopt_refreshed(
    session: &mut Option<Arc<Session>>,
    from: &Arc<Session>,
    to: Arc<Session>,
    player: &crate::player::Playback,
    session_slot: &actions::SessionSlot,
    sender: &mpsc::UnboundedSender<Command>,
    watch_changes: &mut watch::Receiver<u64>,
) -> bool {
    let accepted = replace_current(session, from, to.clone(), || {
        from.suspend();
        *watch_changes = to.watch_updates();
        player.refresh_session(&to, progress_recoverer(&to, sender));
        *session_slot.write().unwrap() = Some(to.clone());
    });
    if !accepted {
        to.suspend();
    }
    accepted
}

async fn worker(
    mut receiver: mpsc::UnboundedReceiver<Command>,
    sender: mpsc::UnboundedSender<Command>,
    weak: slint::Weak<AppWindow>,
    generation: Arc<AtomicU64>,
    player: Arc<crate::player::Playback>,
    session_slot: actions::SessionSlot,
    mut cancel: tokio::sync::watch::Receiver<u64>,
) {
    let mut initial = None;
    // Settings → Account → Refresh on launch only affects the first feed.
    let mut launching = true;
    let mut cached_only = false;
    let mut profiles = Vec::<Selection>::new();
    let mut saved_profiles = Vec::<Selection>::new();
    let mut last_attempt: Option<Selection> = None;
    // Set while a freshly saved pasted profile is being tried. Its vault file
    // is deleted again unless the connection succeeds.
    let mut pending_paste: Option<PendingPaste> = None;
    let mut session: Option<Arc<Session>> = None;
    let mut current_view = View::Home;
    let mut feed = FeedPage::default();
    let mut pages = PageCache::default();
    let images = ThumbnailCache::default();
    type LoadResult = (
        u64,
        View,
        Arc<Session>,
        Option<Arc<Session>>,
        anyhow::Result<FeedPage>,
    );
    let mut active: Option<tokio::task::JoinHandle<LoadResult>> = None;
    let mut initial_feed = true;
    let mut active_epoch = 0;
    let mut view_epoch = 0;
    let (idle_updates, mut watch_changes) = watch::channel(0_u64);
    loop {
        let command = tokio::select! {
            next = receiver.recv() => { let Some(command) = next else { break; }; command },
            result = async {
                match active.as_mut() { Some(task) => task.await, None => std::future::pending().await }
            } => {
                active = None;
                if result.is_err() { fail_page(&weak, "YouTube request could not finish. Please retry.".into(), generation.clone(), active_epoch); continue; }
                if let Ok((epoch, view, from, refreshed, result)) = result {
                    if let Some(refreshed) = refreshed
                        && !adopt_refreshed(&mut session, &from, refreshed, &player, &session_slot, &sender, &mut watch_changes) { continue; }
                    if generation.load(Ordering::Relaxed) != epoch { continue; }
                    match result {
                        Ok(page) => {
                            initial_feed = false;
                            let shown = feed.videos.len();
                            feed = page;
                            if let Some(session) = session.as_ref() { session.annotate(&mut feed.videos); }
                            pages.put(&view, &feed);
                            let note = session.as_ref().map(|s| s.watch_note()).unwrap_or_default();
                            publish_feed(&weak, &feed, &images, &generation, epoch, (false, false), note);
                            // Rows added by scrolling are on screen, so fetch them before the rest.
                            let mut order = feed.videos.clone().into_iter().enumerate().collect::<Vec<_>>();
                            if shown < order.len() { order.rotate_left(shown); }
                            thumbnails(&weak, order, generation.clone(), epoch, images.clone());
                            if let Some(session) = session.as_ref() { shorts::lookup(&weak, session.clone(), &feed.videos); }
                            if let Some(session) = session.as_ref() { session.cache_feed(&view, &feed); }
                        }
                        Err(error) => fail_page(&weak, error.to_string(), generation.clone(), epoch),
                    }
                }
                continue;
            },
            result = watch_changes.changed() => {
                if let Some(session) = session.as_ref() { publish_watch(&weak, session, &mut feed.videos); }
                if result.is_err() { watch_changes = idle_updates.subscribe(); }
                continue;
            }
        };
        let mut connect = None;
        let mut load = None;
        let mut scan = false;
        let mut refresh_history = false;
        let mut reload_pages = None;
        match command {
            Command::SessionRecovered { from, to, adopted } => {
                let accepted = adopt_refreshed(
                    &mut session,
                    &from,
                    to,
                    &player,
                    &session_slot,
                    &sender,
                    &mut watch_changes,
                );
                let _ = adopted.send(accepted);
                continue;
            }

            Command::Start(link) => match Store::new().and_then(|store| {
                initial = link;
                let settings = store.load_settings()?;
                saved_profiles = publish_saved_profiles(&weak, &settings);
                let missing = settings
                    .profiles
                    .iter()
                    .filter(|p| {
                        p.youtube.name.is_empty()
                            && Some(&p.selection) != settings.current_profile.as_ref()
                    })
                    .map(|p| p.selection.clone())
                    .collect::<Vec<_>>();
                let sender = sender.clone();
                tokio::spawn(async move {
                    for selection in missing {
                        if let Ok(Some(account)) = tokio::time::timeout(
                            Duration::from_secs(30),
                            actions::saved_profile_account(&selection),
                        )
                        .await
                        {
                            let _ = sender.send(Command::ProfileDetails {
                                selection,
                                account,
                                origin: None,
                            });
                        }
                    }
                });
                store.load()
            }) {
                Ok(Some(selection)) => connect = Some(selection),
                Ok(None) => scan = true,
                Err(error) => {
                    let message = error.to_string();
                    update(&weak, move |app| {
                        app.global::<AppState>().set_error(message.into())
                    });
                    scan = true;
                }
            },
            Command::ProfileDetails {
                selection,
                account,
                origin,
            } => {
                if let Ok(store) = Store::new()
                    && let Ok(settings) = store.load_settings()
                {
                    // A delayed request must not replace a newly connected account's identity.
                    let stale = match origin {
                        Some(origin) => !session.as_ref().is_some_and(|s| Arc::ptr_eq(s, &origin)),
                        None => settings.current_profile.as_ref() == Some(&selection),
                    };
                    if !stale
                        && store.save_account(&selection, account).is_ok()
                        && let Ok(settings) = store.load_settings()
                    {
                        saved_profiles = publish_saved_profiles(&weak, &settings);
                    }
                }
                continue;
            }
            Command::ClearThumbnails => {
                images.clear();
                continue;
            }
            Command::ClearWatchProgress => {
                pages.clear();
                for video in &mut feed.videos {
                    video.watch_progress = None;
                }
                if let Some(session) = session.as_ref() {
                    publish_watch(&weak, session, &mut feed.videos);
                }
                continue;
            }
            Command::Reannotate => {
                if let Some(session) = session.as_ref() {
                    publish_watch(&weak, session, &mut feed.videos);
                }
                continue;
            }
            Command::Scan => scan = true,
            Command::Retry => match last_attempt.clone() {
                Some(selection) => connect = Some(selection),
                None => scan = true,
            },
            Command::ChangeBrowser => {
                cancel.borrow_and_update();
                generation.fetch_add(1, Ordering::Relaxed);
                if let Some(task) = active.take() {
                    task.abort();
                }
                update(&weak, |app| {
                    let state = app.global::<AppState>();
                    state.set_initializing(false);
                    state.set_startup_failed(false);
                    state.set_error("".into());
                    state.set_settings_open(false);
                    state.set_twitch_open(false);
                    state.set_setup_open(true);
                    state.set_busy(true);
                    state.set_status("Looking for browser profiles…".into());
                });
                scan = true;
            }
            Command::ConnectSaved(index) => connect = saved_profiles.get(index).cloned(),
            Command::ConnectIndex(index, keyring) => {
                connect = profiles.get(index).cloned().map(|mut p| {
                    p.keyring = keyring_value(keyring);
                    p
                })
            }
            Command::Connect(selection) => connect = Some(selection),
            Command::ConnectPasted {
                text,
                name,
                replace,
            } => {
                let text = zeroize::Zeroizing::new(text);
                let pending = match replace {
                    Some(path) => match saved_pasted(&saved_profiles, &path) {
                        Some(old) => PendingPaste::Replace(old),
                        None => {
                            paste_failed(&weak, "This profile is no longer saved.".into());
                            continue;
                        }
                    },
                    None => PendingPaste::New(name),
                };
                let (clean, path) = match crate::cookies::parse_pasted(&text).and_then(|clean| {
                    Ok((
                        zeroize::Zeroizing::new(clean),
                        crate::cookies::vault::reserve()?,
                    ))
                }) {
                    Ok(value) => value,
                    Err(error) => {
                        paste_failed(&weak, error.to_string());
                        continue;
                    }
                };
                // A keyring unlock prompt can wait forever, so saving is bounded
                // and cancellable like connecting; anything half-written is removed.
                let mut cancelled = cancel.clone();
                let saved = tokio::select! {
                    biased;
                    _ = cancelled.changed() => None,
                    result = tokio::time::timeout(VAULT_TIMEOUT, crate::cookies::vault::save(&path, &clean)) => Some(result),
                };
                match saved {
                    Some(Ok(Ok(()))) => {
                        pending_paste = Some(pending);
                        connect = Some(Selection::pasted_file(path));
                    }
                    Some(Ok(Err(error))) => {
                        paste_failed(&weak, error.to_string());
                        continue;
                    }
                    Some(Err(_)) => {
                        forget_vault(&weak, path, None);
                        paste_failed(
                            &weak,
                            "Saving the cookies timed out. Unlock your system keyring, then retry."
                                .into(),
                        );
                        continue;
                    }
                    // Cancelled: the queued ChangeBrowser command follows.
                    None => {
                        forget_vault(&weak, path, None);
                        continue;
                    }
                }
            }
            Command::ConnectSavedPath(path) => match saved_pasted(&saved_profiles, &path) {
                Some(selection) => connect = Some(selection),
                None => {
                    fail(&weak, "This profile is no longer saved.".into());
                    continue;
                }
            },
            Command::RemoveProfile(removed) => {
                if !saved_profiles.contains(&removed) {
                    continue;
                }
                let result = Store::new().and_then(|store| {
                    let name = store
                        .load_settings()?
                        .profiles
                        .iter()
                        .find(|p| p.selection == removed)
                        .map(|p| match p.youtube.name.as_str() {
                            "" => p.label(),
                            name => name.to_owned(),
                        })
                        .unwrap_or_else(|| removed.label());
                    let current = store.remove_profile(&removed)?;
                    Ok((current, name, store.load_settings()?))
                });
                let (current, name, settings) = match result {
                    Ok(value) => value,
                    Err(error) => {
                        let message = format!("Could not remove the profile: {error}");
                        update(&weak, move |app| {
                            app.global::<AppState>().set_toast(message.into())
                        });
                        continue;
                    }
                };
                saved_profiles = publish_saved_profiles(&weak, &settings);
                // A pending replace of the removed profile must not linger.
                let path = removed.profile.to_string_lossy().into_owned();
                update(&weak, move |app| {
                    let state = app.global::<AppState>();
                    if state.get_replace_target() == path.as_str() {
                        state.set_replace_target("".into());
                        state.set_replace_name("".into());
                    }
                });
                if removed.pasted() {
                    forget_vault(&weak, removed.profile.clone(), Some(name));
                } else {
                    let message = format!("Removed {name}");
                    update(&weak, move |app| {
                        app.global::<AppState>().set_toast(message.into())
                    });
                }
                if last_attempt.as_ref() == Some(&removed) {
                    last_attempt = None;
                }
                if !current {
                    continue;
                }
                // The account in use is gone: drop it and choose another profile.
                cancel.borrow_and_update();
                if let Some(task) = active.take() {
                    task.abort();
                }
                if let Some(old) = session.take() {
                    old.suspend();
                }
                *session_slot.write().unwrap() = None;
                player.clear_session();
                pages.clear();
                images.clear();
                feed = FeedPage::default();
                update(&weak, |app| {
                    let state = app.global::<AppState>();
                    state.invoke_player_close();
                    state.set_connected(false);
                    state.set_videos(ModelRc::default());
                    state.set_sections(ModelRc::default());
                    state.set_initializing(false);
                    state.set_startup_failed(false);
                    state.set_settings_open(false);
                    state.set_twitch_open(false);
                    state.set_setup_open(true);
                    state.set_busy(true);
                    state.set_error("".into());
                    state.set_status("Looking for browser profiles…".into());
                });
                scan = true;
            }
            Command::PlaylistChanged {
                bookmarks_current,
                playlist,
                session: origin,
            } => {
                if !session.as_ref().is_some_and(|s| Arc::ptr_eq(s, &origin)) {
                    continue;
                }
                if !bookmarks_current && let Some(cache) = &origin.cache {
                    cache.invalidate("pages-v1").await;
                }
                if !bookmarks_current
                    && let Some(bookmarks) = origin.bookmarks.clone()
                    && bookmarks.snapshot().enabled
                    && bookmarks.snapshot().preferences.id() == playlist
                {
                    tokio::spawn(async move {
                        let _ = bookmarks.refresh().await;
                    });
                }
                reload_pages = pages.invalidate_playlist(&playlist, &current_view, &mut feed);
                let Some(_) = reload_pages else { continue };
                // Navigation may already have changed on the event loop while
                // its Load command is still queued. Never supersede that command.
                let Ok(previous) = generation.compare_exchange(
                    view_epoch,
                    view_epoch + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) else {
                    continue;
                };
                view_epoch = previous + 1;
                load = Some((false, view_epoch));
            }
            Command::Load { view, more, epoch } => {
                if generation.load(Ordering::Relaxed) != epoch {
                    continue;
                }
                refresh_history = view.is_none() && !more;
                view_epoch = epoch;
                if let Some(view) = view {
                    current_view = view;
                    feed = match pages.get(&current_view) {
                        Some(page) => page,
                        None => match &session {
                            Some(session) => {
                                session.cached_feed(&current_view).await.unwrap_or_default()
                            }
                            None => FeedPage::default(),
                        },
                    };
                }
                load = Some((more, epoch));
            }
        }
        if scan || connect.is_some() {
            if let Some(task) = active.take() {
                task.abort();
            }
            generation.fetch_add(1, Ordering::Relaxed);
        }
        if scan {
            match tokio::task::spawn_blocking(browser::discover).await {
                Ok(Ok(mut found)) => {
                    group_profiles(&mut found.profiles);
                    profiles = found.profiles.clone();
                    publish_profiles(&weak, found);
                }
                result => {
                    let message = match result {
                        Ok(Err(e)) => e.to_string(),
                        _ => "Browser discovery could not finish. Enter a profile manually.".into(),
                    };
                    fail(&weak, message);
                }
            }
            continue;
        }
        if let Some(selection) = connect {
            last_attempt = Some(selection.clone());
            let label = selection.label();
            // Only a saved pasted profile can have its cookies replaced from the splash.
            let (pasted_path, pasted_name) = match saved_pasted(&saved_profiles, &selection.profile)
            {
                Some(_) => (
                    selection.profile.to_string_lossy().into_owned(),
                    Store::new()
                        .and_then(|s| s.load_settings())
                        .ok()
                        .and_then(|s| s.profiles.into_iter().find(|p| p.selection == selection))
                        .map(|p| {
                            if p.youtube.name.is_empty() {
                                p.label()
                            } else {
                                p.youtube.name
                            }
                        })
                        .unwrap_or_else(|| "this profile".into()),
                ),
                None => (String::new(), String::new()),
            };
            update_startup(&weak, &cancel, move |app| {
                let state = app.global::<AppState>();
                state.set_startup_pasted_path(pasted_path.into());
                state.set_startup_pasted_name(pasted_name.into());
                let initial = label.chars().next().map(|c| c.to_uppercase().to_string());
                state.set_startup_initial(initial.unwrap_or_default().into());
                state.set_startup_label(label.into());
                state.set_startup_step(0);
                state.set_startup_failed(false);
                state.set_error("".into());
                state.set_initializing(true);
            });
            let step = weak.clone();
            let step_cancel = cancel.clone();
            let attempt = tokio::time::timeout(
                Duration::from_secs(120),
                Session::connect(&selection, move || {
                    update_startup(&step, &step_cancel, |app| {
                        app.global::<AppState>().set_startup_step(1)
                    });
                }),
            );
            let mut cancelled = cancel.clone();
            let result = tokio::select! {
                biased;
                _ = cancelled.changed() => None,
                result = attempt => Some(result),
            };
            // Cancelled from the splash: the queued ChangeBrowser command follows.
            let Some(result) = result else {
                if pending_paste.take().is_some() {
                    forget_vault(&weak, selection.profile.clone(), None);
                    last_attempt = None;
                }
                continue;
            };
            match result {
                Ok(Ok(new_session)) => {
                    let pending = pending_paste.take();
                    let saved = Store::new().and_then(|s| match &pending {
                        Some(PendingPaste::New(name)) => s.save_named(&selection, name),
                        Some(PendingPaste::Replace(old)) => s.replace_selection(old, &selection),
                        None => s.save(&selection),
                    });
                    if let Err(error) = saved {
                        if pending.is_some() {
                            forget_vault(&weak, selection.profile.clone(), None);
                            last_attempt = None;
                        }
                        fail(
                            &weak,
                            format!(
                                "The profile connected, but its setting could not be saved: {error}"
                            ),
                        );
                        continue;
                    }
                    // The replaced cookies are only removed once the new ones are saved.
                    if let Some(PendingPaste::Replace(old)) = &pending {
                        forget_vault(&weak, old.profile.clone(), None);
                    }
                    let mut saved_label = selection.label();
                    if let Ok(settings) = Store::new().and_then(|s| s.load_settings()) {
                        if let Some(profile) =
                            settings.profiles.iter().find(|p| p.selection == selection)
                        {
                            saved_label = profile.label();
                        }
                        saved_profiles = publish_saved_profiles(&weak, &settings);
                    }
                    let epoch = generation.fetch_add(1, Ordering::Relaxed) + 1;
                    watch_changes = new_session.watch_updates();
                    let note = new_session.watch_note();
                    let sync = new_session.sync_status();
                    let new_session = Arc::new(new_session);
                    player.set_session(&new_session, progress_recoverer(&new_session, &sender));
                    if let Some(old) = &session {
                        old.suspend();
                    }
                    session = Some(new_session);
                    *session_slot.write().unwrap() = session.clone();
                    if let Some(session) = session.clone() {
                        let send = sender.clone();
                        let selection = selection.clone();
                        tokio::spawn(async move {
                            if let Some(account) = actions::account_profile(&session).await {
                                let _ = send.send(Command::ProfileDetails {
                                    selection,
                                    account,
                                    origin: Some(session),
                                });
                            }
                        });
                    }
                    pages.clear();
                    images.clear();
                    let label = saved_label;
                    update_startup(&weak, &cancel, move |app| {
                        apply_sync_status(&app, sync);
                        let state = app.global::<AppState>();
                        state.set_paste_open(false);
                        state.set_paste_text("".into());
                        state.set_paste_name("".into());
                        state.set_paste_error("".into());
                        state.set_replace_target("".into());
                        state.set_replace_name("".into());
                        prepare(&app, &View::Home);
                        let state = app.global::<AppState>();
                        state.set_comments(ModelRc::default());
                        state.set_comments_total("".into());
                        state.set_recommendations(ModelRc::default());
                        state.set_save_playlists(ModelRc::default());
                        let (browser, profile) =
                            label.split_once(" · ").unwrap_or((label.as_str(), ""));
                        state.set_account_browser(browser.into());
                        state.set_account_profile(profile.into());
                        state.set_account_label(label.clone().into());
                        state.set_connected(true);
                        state.set_setup_open(false);
                        state.set_error("".into());
                        state.set_watch_note(note.into());
                        state.set_startup_step(2);
                        state.set_status("Loading recommendations…".into());
                    });
                    current_view = View::Home;
                    feed = session
                        .as_ref()
                        .unwrap()
                        .cached_feed(&current_view)
                        .await
                        .unwrap_or_default();
                    initial_feed = feed.pages == 0;
                    // With Refresh on launch off, the saved feed is shown as is.
                    cached_only = std::mem::take(&mut launching)
                        && feed.pages > 0
                        && !Store::new()
                            .and_then(|s| s.load_settings())
                            .map(|s| s.account.refresh_on_launch)
                            .unwrap_or(true);
                    load = Some((false, epoch));
                    view_epoch = epoch;
                    if let Some(target) = initial.take() {
                        let (player, sessions, runtime) = (
                            player.clone(),
                            session_slot.clone(),
                            tokio::runtime::Handle::current(),
                        );
                        update(&weak, move |app| {
                            open::open(&app, &player, &sessions, &runtime, target);
                        });
                    }
                }
                result => {
                    let message = match result { Ok(Err(e)) => e.to_string(), _ => "Connecting timed out. Unlock your keyring and check your internet connection, then retry.".into() };
                    // Cookies that never connected are not kept; the paste stays in the box.
                    if pending_paste.take().is_some() {
                        forget_vault(&weak, selection.profile.clone(), None);
                        last_attempt = None;
                        paste_failed(&weak, message);
                        continue;
                    }
                    fail(&weak, message);
                    continue;
                }
            }
        }
        if let Some((more, epoch)) = load {
            let Some(session) = session.as_ref() else {
                fail(&weak, "Choose a browser profile first.".into());
                continue;
            };
            if refresh_history {
                session.refresh_watch_history();
            }
            if let Some(task) = active.take() {
                task.abort();
            }
            let append = more && feed.continuation.is_some();
            let starting_page = if append {
                feed.clone()
            } else {
                FeedPage::default()
            };
            // History changes at the front. Publish its newest page promptly instead
            // of waiting to replay every page from a previous visit.
            let count = reload_pages.unwrap_or_else(|| {
                if append || current_view == View::History {
                    1
                } else {
                    feed.pages.max(1)
                }
            });
            session.annotate(&mut feed.videos);
            let saved_only = std::mem::take(&mut cached_only);
            let foreground = feed.pages == 0 || append;
            publish_feed(
                &weak,
                &feed,
                &images,
                &generation,
                epoch,
                (foreground, !foreground && !saved_only),
                session.watch_note(),
            );
            thumbnails(
                &weak,
                feed.videos.clone().into_iter().enumerate().collect(),
                generation.clone(),
                epoch,
                images.clone(),
            );
            if saved_only {
                continue;
            }
            let (session, view, warm_images) =
                (session.clone(), current_view.clone(), images.clone());
            let warm = initial_feed;
            active_epoch = epoch;
            active = Some(tokio::spawn(async move {
                let (refreshed, result) = youtube::recovery::retry_once(
                    session.clone(),
                    |session: Arc<Session>| {
                        let view = view.clone();
                        let starting_page = starting_page.clone();
                        async move { fetch_pages(&session, &view, starting_page, count).await }
                    },
                    || async { session.recover().await.map_err(anyhow::Error::from) },
                )
                .await;
                if warm && let Ok(feed) = &result {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(3),
                        warm_thumbnails(&feed.videos, warm_images),
                    )
                    .await;
                }
                (epoch, view, session, refreshed, result)
            }));
        } else {
            fail(
                &weak,
                "That browser profile is no longer available. Scan again.".into(),
            );
        }
    }
    if let Some(task) = active {
        task.abort();
    }
}

async fn fetch_pages(
    session: &Session,
    view: &View,
    mut feed: FeedPage,
    count: usize,
) -> anyhow::Result<FeedPage> {
    for _ in 0..count {
        let token = feed.continuation.clone();
        let page = match tokio::time::timeout(
            Duration::from_secs(60),
            session.page(view, token.as_deref(), feed.visitor.as_deref()),
        )
        .await
        {
            Ok(Ok(page)) => page,
            Ok(Err(error)) => return Err(error),
            Err(_) => anyhow::bail!("YouTube took too long to respond. Please retry."),
        };
        feed.accept(view, token.as_deref(), page)?;
        if feed.continuation.is_none() {
            break;
        }
    }
    Ok(feed)
}

fn publish_feed(
    weak: &slint::Weak<AppWindow>,
    feed: &FeedPage,
    images: &ThumbnailCache,
    generation: &Arc<AtomicU64>,
    epoch: u64,
    activity: (bool, bool),
    note: String,
) {
    let (busy, refreshing) = activity;
    let mut display: Vec<_> = feed
        .videos
        .iter()
        .map(|video| (video.clone(), images.get(&video.thumbnail)))
        .collect();
    let has_more = feed.continuation.is_some();
    let title = feed.title.clone();
    let channel = feed.channel_info.clone();
    if let Some(info) = &channel {
        let (url, id, weak) = (info.banner.clone(), info.id.clone(), weak.clone());
        tokio::spawn(async move {
            if let Ok(http) = thumbnail_client()
                && let Ok(pixels) = youtube::download_thumbnail(&http, &url).await
            {
                update(&weak, move |app| {
                    if app.global::<AppState>().get_channel_id() == id {
                        app.global::<AppState>()
                            .set_channel_banner(thumbnail_image(&pixels));
                    }
                });
            }
        });
    }
    let generation = generation.clone();
    update(weak, move |app| {
        if generation.load(Ordering::Relaxed) != epoch {
            return;
        }
        let state = app.global::<AppState>();
        if state.get_view_kind() == 5 {
            // Regroup the entire loaded feed, including cached and continuation pages.
            for (video, _) in &mut display {
                video.group = youtube::subscriptions::group(video).1;
            }
            display.sort_by_cached_key(|(video, _)| youtube::subscriptions::group(video).0);
        }
        let old: std::collections::HashMap<_, _> = state
            .get_videos()
            .iter()
            .map(|v| ((v.id.to_string(), v.playlist), v.thumbnail))
            .collect();
        state.set_videos(ModelRc::new(VecModel::from(
            display
                .into_iter()
                .map(|(video, pixels)| {
                    let previous = old.get(&(video.id.clone(), video.playlist)).cloned();
                    let mut row = video_data(video);
                    row.thumbnail = pixels
                        .map(|p| thumbnail_image(&p))
                        .or(previous)
                        .unwrap_or_default();
                    row
                })
                .collect::<Vec<_>>(),
        )));
        reflow(&app, state.get_feed_columns());
        if let Some(channel) = channel {
            state.set_channel_name(channel.name.clone().into());
            state.set_channel_initials(initials(&channel.name).into());
            state.set_channel_tone(tone(&channel.name));
            state.set_channel_avatar(avatars::channel_avatar(&channel.id, channel.avatar).into());
            state.set_channel_meta(channel.metadata.into());
            state.set_channel_description(channel.description.into());
            state.set_channel_has_live(channel.has_live);
            state.set_channel_subscribed(channel.subscribed);
            state.set_channel_links(ModelRc::new(VecModel::from(
                channel
                    .links
                    .into_iter()
                    .take(4)
                    .map(|(title, url)| crate::LinkData {
                        title: title.into(),
                        url: url.into(),
                    })
                    .collect::<Vec<_>>(),
            )));
        }
        state.set_has_more(has_more);
        state.set_busy(busy);
        if !busy {
            state.set_initializing(false);
        }
        state.set_refreshing(refreshing);
        state.set_status(if refreshing {
            "Refreshing…".into()
        } else if busy {
            "Loading from YouTube…".into()
        } else {
            "".into()
        });
        state.set_watch_note(note.into());
        if !busy && !refreshing && state.get_view_kind() == 4 {
            state.invoke_playlist_page_finished(true);
        }
        if !title.is_empty() {
            state.set_page_title(title.into());
        }
    });
}

fn fail_page(
    weak: &slint::Weak<AppWindow>,
    message: String,
    generation: Arc<AtomicU64>,
    epoch: u64,
) {
    update(weak, move |app| {
        if generation.load(Ordering::Relaxed) != epoch {
            return;
        }
        let state = app.global::<AppState>();
        state.set_error(message.into());
        // During start-up the splash shows the failure with retry options.
        state.set_startup_failed(state.get_initializing());
        state.set_busy(false);
        state.set_refreshing(false);
        state.set_status("".into());
        if state.get_view_kind() == 4 {
            state.invoke_playlist_page_finished(false);
        }
    });
}

/// Upper bound for one vault operation, which may wait on a keyring prompt.
const VAULT_TIMEOUT: Duration = Duration::from_secs(60);

fn saved_pasted(saved: &[Selection], path: &std::path::Path) -> Option<Selection> {
    saved
        .iter()
        .find(|p| p.pasted() && p.profile == path)
        .cloned()
}

/// Deletes saved cookies off the worker, bounded, so a stalled keyring never
/// blocks other commands. With `removed`, reports the result in a toast.
fn forget_vault(weak: &slint::Weak<AppWindow>, path: std::path::PathBuf, removed: Option<String>) {
    // Erase the local cookies and persist the cleanup request before spawning.
    // Shutdown may abort the task, but the next launch retries its marker.
    if let Err(error) = crate::cookies::vault::prepare_delete(&path) {
        let message = format!("Could not delete saved cookies: {error}");
        update(weak, move |app| {
            app.global::<AppState>().set_toast(message.into())
        });
        return;
    }
    let weak = weak.clone();
    tokio::spawn(async move {
        let result = tokio::time::timeout(VAULT_TIMEOUT, crate::cookies::vault::delete(&path))
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the system keyring did not respond")));
        if let Some(name) = removed {
            let message = match result {
                Ok(()) => format!("Removed {name}"),
                Err(error) => {
                    format!("Removed {name}, but its saved cookies could not be deleted: {error}")
                }
            };
            update(&weak, move |app| {
                app.global::<AppState>().set_toast(message.into())
            });
        }
    });
}

enum PendingPaste {
    New(String),
    Replace(Selection),
}

/// Paste problems stay in the picker next to the paste box, not the splash.
fn paste_failed(weak: &slint::Weak<AppWindow>, message: String) {
    update(weak, move |app| {
        let state = app.global::<AppState>();
        state.set_initializing(false);
        state.set_startup_failed(false);
        state.set_setup_open(true);
        state.set_paste_open(true);
        state.set_paste_error(message.into());
        state.set_status("".into());
        state.set_busy(false);
    });
}

fn fail(weak: &slint::Weak<AppWindow>, message: String) {
    update(weak, move |app| {
        let state = app.global::<AppState>();
        state.set_error(message.into());
        state.set_startup_failed(state.get_initializing());
        state.set_refreshing(false);
        state.set_status("".into());
        state.set_busy(false);
    });
}

pub(crate) fn video_data(mut video: Video) -> VideoData {
    shorts::apply(&mut video);
    let identity = if video.channel.is_empty() {
        &video.title
    } else {
        &video.channel
    };
    let initials = initials(identity);
    let tone = tone(identity);
    VideoData {
        id: video.id.into(),
        title: video.title.into(),
        channel: video.channel.into(),
        metadata: video.metadata.into(),
        duration: video.duration.into(),
        thumbnail: slint::Image::default(),
        playlist: video.playlist,
        watched: video.watched,
        watch_progress: video.watch_progress.map(i32::from).unwrap_or(-1),
        avatar: avatars::channel_avatar(&video.channel_id, video.avatar).into(),
        channel_id: video.channel_id.into(),
        initials: initials.into(),
        tone,
        group: video.group.into(),
        set_id: video.set_id.into(),
        subscribed: video.subscribed,
    }
}

fn thumbnails(
    weak: &slint::Weak<AppWindow>,
    videos: Vec<(usize, Video)>,
    generation: Arc<AtomicU64>,
    epoch: u64,
    images: ThumbnailCache,
) {
    let weak = weak.clone();
    tokio::spawn(async move {
        let Ok(http) = thumbnail_client() else {
            return;
        };
        let semaphore = Arc::new(tokio::sync::Semaphore::new(6));
        let mut jobs = tokio::task::JoinSet::new();
        for (index, video) in videos {
            if generation.load(Ordering::Relaxed) != epoch {
                break;
            }
            let permit = semaphore.clone().acquire_owned().await;
            let Ok(permit) = permit else {
                break;
            };
            let (http, weak, generation, images) = (
                http.clone(),
                weak.clone(),
                generation.clone(),
                images.clone(),
            );
            jobs.spawn(async move {
                let _permit = permit;
                if generation.load(Ordering::Relaxed) != epoch {
                    return;
                }
                let pixels = if let Some(pixels) = images.get(&video.thumbnail) {
                    Some(pixels)
                } else {
                    youtube::download_thumbnail(&http, &video.thumbnail)
                        .await
                        .ok()
                        .map(|pixels| {
                            let pixels = Arc::new(pixels);
                            images.put(video.thumbnail.clone(), pixels.clone());
                            pixels
                        })
                };
                if let Some(pixels) = pixels {
                    update(&weak, move |app| {
                        if generation.load(Ordering::Relaxed) != epoch {
                            return;
                        }
                        let model = app.global::<AppState>().get_videos();
                        let targets = thumbnail_rows(&model, index, &video.id, video.playlist);
                        if !targets.is_empty() {
                            let image = thumbnail_image(&pixels);
                            for (index, mut row) in targets {
                                row.thumbnail = image.clone();
                                model.set_row_data(index, row);
                            }
                        }
                    });
                }
            });
        }
        while jobs.join_next().await.is_some() {}
    });
}

fn thumbnail_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

fn thumbnail_rows(
    model: &ModelRc<VideoData>,
    index: usize,
    id: &str,
    playlist: bool,
) -> Vec<(usize, VideoData)> {
    let matches = |row: &VideoData| row.id == id && row.playlist == playlist;
    if let Some(row) = model.row_data(index).filter(matches) {
        return vec![(index, row)];
    }
    model
        .iter()
        .enumerate()
        .filter(|(_, row)| matches(row))
        .collect()
}

#[cfg(test)]
#[test]
fn thumbnails_follow_reordered_rows_and_preserve_duplicate_playlist_entries() {
    let rows = [
        ("other", false),
        ("video", true),
        ("video", false),
        ("video", false),
    ]
    .map(|(id, playlist)| VideoData {
        id: id.into(),
        playlist,
        ..Default::default()
    });
    let model = ModelRc::new(VecModel::from(rows.to_vec()));
    let moved: Vec<_> = thumbnail_rows(&model, 0, "video", false)
        .into_iter()
        .map(|(i, _)| i)
        .collect();
    assert_eq!(moved, vec![2, 3]);
    let exact: Vec<_> = thumbnail_rows(&model, 3, "video", false)
        .into_iter()
        .map(|(i, _)| i)
        .collect();
    assert_eq!(exact, vec![3]);
    assert!(thumbnail_rows(&model, 0, "missing", false).is_empty());
}

pub(crate) fn thumbnail_image(pixels: &youtube::Pixels) -> slint::Image {
    let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &pixels.bytes,
        pixels.width,
        pixels.height,
    );
    slint::Image::from_rgba8(pixels)
}

async fn warm_thumbnails(videos: &[Video], images: ThumbnailCache) {
    let Ok(http) = thumbnail_client() else {
        return;
    };
    let mut jobs = tokio::task::JoinSet::new();
    for video in videos.iter().take(6) {
        let (http, images, url) = (http.clone(), images.clone(), video.thumbnail.clone());
        jobs.spawn(async move {
            if images.get(&url).is_none()
                && let Ok(pixels) = youtube::download_thumbnail(&http, &url).await
            {
                images.put(url, Arc::new(pixels));
            }
        });
    }
    while jobs.join_next().await.is_some() {}
}

pub(crate) fn initials(name: &str) -> String {
    let result: String = name
        .split_whitespace()
        .take(2)
        .filter_map(|s| s.chars().find(|c| c.is_alphanumeric()))
        .flat_map(char::to_uppercase)
        .collect();
    if result.is_empty() {
        "?".into()
    } else {
        result
    }
}
pub(crate) fn tone(name: &str) -> slint::Color {
    let palette = [
        0x3b4a63, 0x5e4a35, 0x3e5a4c, 0x4a4f2e, 0x4a3a3a, 0x5a3f5e, 0x2e414e,
    ];
    let hash = name
        .bytes()
        .fold(0usize, |h, c| h.wrapping_mul(31).wrapping_add(c as usize));
    slint::Color::from_rgb_u8(
        (palette[hash % palette.len()] >> 16) as u8,
        (palette[hash % palette.len()] >> 8) as u8,
        palette[hash % palette.len()] as u8,
    )
}

pub(crate) fn reflow(app: &AppWindow, columns: i32) {
    let state = app.global::<AppState>();
    let blocklist = blocklist::Blocklist {
        channels: state
            .get_blocked_channels()
            .iter()
            .map(|c| crate::config::BlockedChannel {
                id: c.id.to_string(),
                name: c.name.to_string(),
            })
            .collect(),
        keywords: state
            .get_blocked_keywords()
            .iter()
            .map(|k| k.to_string())
            .collect(),
    };
    let history_filter = state.get_history_filter().to_string();
    let rows = feed_sections(
        state.get_videos(),
        state.get_sections(),
        state.get_view_kind(),
        state.get_hide_shorts(),
        columns,
        &history_filter,
        &blocklist,
        FeedFilter {
            hide_watched: state.get_hide_watched(),
            hide_live: state.get_hide_live(),
        },
    );
    state.set_sections(ModelRc::new(VecModel::from(rows)));
}

/// Settings that leave videos out of Home and Subscriptions.
#[derive(Clone, Copy, Default)]
struct FeedFilter {
    hide_watched: bool,
    hide_live: bool,
}

impl FeedFilter {
    fn hides(self, view_kind: i32, video: &VideoData) -> bool {
        // Home and Subscriptions only; other pages always list everything.
        if !matches!(view_kind, 0 | 5) {
            return false;
        }
        (self.hide_watched && video.watched == crate::watch::WATCHED)
            || (self.hide_live
                && ["LIVE", "UPCOMING", "PREMIERE"]
                    .iter()
                    .any(|badge| video.duration.eq_ignore_ascii_case(badge)))
    }
}

#[allow(clippy::too_many_arguments)]
fn feed_sections(
    model: ModelRc<VideoData>,
    sections: ModelRc<crate::FeedSection>,
    view_kind: i32,
    hide_shorts: bool,
    columns: i32,
    history_filter: &str,
    blocklist: &blocklist::Blocklist,
    filter: FeedFilter,
) -> Vec<crate::FeedSection> {
    let mut rows = Vec::new();
    let columns = columns.clamp(1, 6) as usize;
    let grouped = matches!(view_kind, 1 | 5);
    // Preserve choices across pagination, metadata updates and resize.
    let previous: std::collections::HashMap<_, _> = sections
        .iter()
        .filter(|s| !s.label.is_empty())
        .map(|s| ((s.label.to_string(), s.shorts), s.collapsed))
        .collect();
    let history = view_kind == 1;
    let history_needle = if history {
        history_filter.trim().to_lowercase()
    } else {
        String::new()
    };
    let apply_blocklist = blocklist::Blocklist::should_block_view(view_kind);
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, video) in model.iter().enumerate() {
        if (!history && hide_shorts && video.duration == "SHORT") || filter.hides(view_kind, &video)
        {
            continue;
        }
        if !history_needle.is_empty()
            && !video.title.to_lowercase().contains(&history_needle)
            && !video.channel.to_lowercase().contains(&history_needle)
        {
            continue;
        }
        if apply_blocklist
            && !video.playlist
            && blocklist.is_blocked(
                video.channel_id.as_str(),
                video.channel.as_str(),
                video.title.as_str(),
            )
        {
            continue;
        }
        let group = if grouped {
            video.group.to_string()
        } else {
            String::new()
        };
        if let Some((_, indices)) = groups.iter_mut().find(|(name, _)| *name == group) {
            indices.push(index);
        } else {
            groups.push((group, vec![index]));
        }
    }
    for (group, indices) in groups {
        // The API supplies newest-first watch order, not watch timestamps.
        // Stable partitioning keeps that order within each day's video/Shorts list.
        for shorts in [false, true] {
            if shorts && !history {
                continue;
            }
            let indices: Vec<_> = indices
                .iter()
                .copied()
                .filter(|&i| {
                    !history
                        || model
                            .row_data(i)
                            .is_some_and(|v| (v.duration == "SHORT") == shorts)
                })
                .collect();
            let label = if shorts {
                format!(
                    "{} · Shorts",
                    if group.is_empty() { "History" } else { &group }
                )
            } else {
                group.clone()
            };
            let header_index = rows.len() as i32;
            for (chunk_index, chunk) in indices.chunks(columns).enumerate() {
                let first = chunk_index == 0;
                rows.push(crate::FeedSection {
                    label: if first {
                        label.clone().into()
                    } else {
                        "".into()
                    },
                    detail: if first {
                        format!(
                            "{} {}",
                            indices.len(),
                            if shorts {
                                "Shorts"
                            } else if indices.len() == 1 {
                                "video"
                            } else {
                                "videos"
                            }
                        )
                        .into()
                    } else {
                        "".into()
                    },
                    start: chunk[0] as i32,
                    count: chunk.len() as i32,
                    indices: ModelRc::new(VecModel::from(
                        chunk.iter().map(|i| *i as i32).collect::<Vec<_>>(),
                    )),
                    header_index,
                    shorts,
                    collapsed: first
                        && previous
                            .get(&(label.clone(), shorts))
                            .copied()
                            .unwrap_or(shorts),
                });
            }
        }
    }
    rows
}

#[cfg(test)]
mod profile_removal_tests {
    use super::*;

    #[test]
    fn history_sections_keep_watch_order_and_shorts_choices() {
        let model = ModelRc::new(VecModel::from(
            [
                ("Today", "SHORT"),
                ("Today", "10:00"),
                ("Today", "20:00"),
                ("Today", "SHORT"),
                ("Yesterday", "SHORT"),
            ]
            .into_iter()
            .map(|(group, duration)| VideoData {
                group: group.into(),
                duration: duration.into(),
                ..Default::default()
            })
            .collect::<Vec<_>>(),
        ));
        let empty = blocklist::Blocklist::default();
        let mut rows = feed_sections(
            model.clone(),
            ModelRc::default(),
            1,
            true,
            2,
            "",
            &empty,
            FeedFilter::default(),
        );
        assert_eq!(rows[0].indices.iter().collect::<Vec<_>>(), [1, 2]);
        assert_eq!(rows[1].indices.iter().collect::<Vec<_>>(), [0, 3]);
        assert!(rows[1].collapsed && rows[2].collapsed);
        rows[1].collapsed = false;
        let resized = feed_sections(
            model.clone(),
            ModelRc::new(VecModel::from(rows)),
            1,
            true,
            1,
            "",
            &empty,
            FeedFilter::default(),
        );
        assert!(!resized[2].collapsed);
        assert_eq!(resized[3].header_index, 2);
        assert!(resized[4].collapsed);
        let hidden = feed_sections(
            model.clone(),
            ModelRc::default(),
            0,
            true,
            3,
            "",
            &empty,
            FeedFilter::default(),
        );
        assert_eq!(hidden[0].indices.iter().collect::<Vec<_>>(), [1, 2]);
        let shown = feed_sections(
            model,
            ModelRc::default(),
            0,
            false,
            6,
            "",
            &empty,
            FeedFilter::default(),
        );
        assert_eq!(shown[0].count, 5);
    }

    #[test]
    fn history_local_filter_and_blocklist_respect_view_kinds() {
        let model = ModelRc::new(VecModel::from(vec![
            VideoData {
                id: "1".into(),
                title: "Rust Async Guide".into(),
                channel: "Good Channel".into(),
                channel_id: "UCgood".into(),
                group: "Today".into(),
                ..Default::default()
            },
            VideoData {
                id: "2".into(),
                title: "Spoiler Review".into(),
                channel: "Blocked Channel".into(),
                channel_id: "UCblocked".into(),
                group: "Today".into(),
                ..Default::default()
            },
        ]));
        let bl = blocklist::Blocklist {
            channels: vec![crate::config::BlockedChannel {
                id: "UCblocked".into(),
                name: "Blocked Channel".into(),
            }],
            keywords: vec!["spoiler".into()],
        };
        let nf = FeedFilter::default();
        // Home (0) and Search (2) filter blocked items.
        let home = feed_sections(model.clone(), ModelRc::default(), 0, true, 3, "", &bl, nf);
        assert_eq!(home[0].indices.iter().collect::<Vec<_>>(), [0]);
        let search = feed_sections(model.clone(), ModelRc::default(), 2, true, 3, "", &bl, nf);
        assert_eq!(search[0].indices.iter().collect::<Vec<_>>(), [0]);
        // History (1) never blocks, and local filter matches title/channel case-insensitively.
        let hist_all = feed_sections(model.clone(), ModelRc::default(), 1, true, 3, "", &bl, nf);
        assert_eq!(hist_all[0].indices.iter().collect::<Vec<_>>(), [0, 1]);
        let hist_filtered = feed_sections(
            model.clone(),
            ModelRc::default(),
            1,
            true,
            3,
            "rust",
            &bl,
            nf,
        );
        assert_eq!(hist_filtered[0].indices.iter().collect::<Vec<_>>(), [0]);
        // Channel (8) never blocks.
        let channel = feed_sections(model, ModelRc::default(), 8, true, 3, "", &bl, nf);
        assert_eq!(channel[0].indices.iter().collect::<Vec<_>>(), [0, 1]);
    }

    #[test]
    fn watched_and_live_videos_leave_home_and_subscriptions_only() {
        let model = ModelRc::new(VecModel::from(
            [
                ("10:00", crate::watch::WATCHED),
                ("LIVE", 0),
                ("UPCOMING", 0),
                ("PREMIERE", 0),
                ("20:00", crate::watch::UNWATCHED),
            ]
            .into_iter()
            .map(|(duration, watched)| VideoData {
                duration: duration.into(),
                watched,
                ..Default::default()
            })
            .collect::<Vec<_>>(),
        ));
        let empty = blocklist::Blocklist::default();
        let filter = FeedFilter {
            hide_watched: true,
            hide_live: true,
        };
        for kind in [0, 5] {
            let rows = feed_sections(
                model.clone(),
                ModelRc::default(),
                kind,
                true,
                6,
                "",
                &empty,
                filter,
            );
            let shown: Vec<_> = rows.iter().flat_map(|r| r.indices.iter()).collect();
            assert_eq!(shown, [4], "view {kind}");
        }
        let watched_only = FeedFilter {
            hide_watched: true,
            hide_live: false,
        };
        let rows = feed_sections(
            model.clone(),
            ModelRc::default(),
            0,
            true,
            6,
            "",
            &empty,
            watched_only,
        );
        assert_eq!(rows[0].count, 4);
        // Search, playlists and history keep everything.
        let rows = feed_sections(model, ModelRc::default(), 2, true, 6, "", &empty, filter);
        assert_eq!(rows[0].count, 5);
    }

    #[test]
    fn queued_removals_keep_the_displayed_identity_after_indices_shift() {
        let a = Selection::pasted_file("/cookies/a.bin".into());
        let b = Selection::pasted_file("/cookies/b.bin".into());
        let c = Selection::pasted_file("/cookies/c.bin".into());
        let rows = ModelRc::new(VecModel::from(
            [&a, &b, &c]
                .into_iter()
                .map(|selection| BrowserProfile {
                    selection_key: serde_json::to_string(selection).unwrap().into(),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        ));
        let queued = [
            removal_selection(&rows, 0).unwrap(),
            removal_selection(&rows, 1).unwrap(),
        ];
        let mut saved = vec![a.clone(), b, c.clone()];
        for removed in queued {
            saved.retain(|p| p != &removed);
        }
        assert_eq!(saved, [c]);
        // A repeat of an already removed identity cannot remove its successor.
        saved.retain(|p| p != &a);
        assert_eq!(saved.len(), 1);
        assert!(removal_selection(&rows, -1).is_none());
        assert!(removal_selection(&rows, 3).is_none());
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::replace_current;
    use std::{cell::Cell, sync::Arc};

    #[test]
    fn recovery_adoption_is_idempotent_and_ignores_removed_or_switched_profiles() {
        let original = Arc::new(42);
        let replacement = Arc::new(42);
        let mut current = Some(original.clone());
        let publications = Cell::new(0);
        let published = || publications.set(publications.get() + 1);
        assert!(replace_current(
            &mut current,
            &original,
            replacement.clone(),
            published
        ));
        assert!(Arc::ptr_eq(current.as_ref().unwrap(), &replacement));
        assert!(replace_current(
            &mut current,
            &original,
            replacement.clone(),
            published
        ));
        assert_eq!(publications.get(), 1);
        let switched = Arc::new(42);
        current = Some(switched.clone());
        assert!(!replace_current(
            &mut current,
            &original,
            replacement.clone(),
            published
        ));
        assert!(Arc::ptr_eq(current.as_ref().unwrap(), &switched));
        current = None;
        assert!(!replace_current(
            &mut current,
            &original,
            replacement,
            published
        ));
        assert!(current.is_none());
        assert_eq!(publications.get(), 1);
    }
}
