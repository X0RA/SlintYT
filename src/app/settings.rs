//! Settings → Video engine, Interface, Watch status, Feed, Account and
//! Storage. Each row saves straight away and applies what it can live.
use super::*;
use crate::config::{
    ACCENTS, BUFFERS_MB, CONTROLS_HIDE, HWDECS, LOG_LEVELS, SCALES, Settings, THEME_MODES,
    WATCHED_THRESHOLDS,
};

fn position<T: PartialEq>(list: &[T], value: &T) -> i32 {
    list.iter().position(|v| v == value).unwrap_or(0) as i32
}

fn pick<T: Copy>(list: &[T], index: i32) -> Option<T> {
    list.get(usize::try_from(index).ok()?).copied()
}

fn publish(state: &AppState, settings: &Settings) {
    let engine = &settings.engine;
    state.set_engine_hwdec(position(&HWDECS, &engine.hwdec));
    state.set_engine_buffer(position(&BUFFERS_MB, &engine.buffer_mb));
    state.set_engine_load_conf(engine.load_mpv_conf);
    state.set_engine_extra_options(engine.extra_mpv_options.as_str().into());
    state.set_engine_log_level(position(&LOG_LEVELS, &engine.log_level));
    let interface = &settings.interface;
    state.set_interface_scale(position(&SCALES, &interface.scale_override));
    state.set_interface_controls_hide(position(&CONTROLS_HIDE, &interface.controls_hide_ms));
    state.set_controls_hide_ms(interface.controls_hide_ms.unwrap_or(0) as i32);
    state.set_theme_mode(position(&THEME_MODES, &interface.theme_mode));
    state.set_accent_index(interface.accent_index.min(ACCENTS.len() - 1) as i32);
    state.set_watch_threshold(position(
        &WATCHED_THRESHOLDS,
        &settings.watch.watched_threshold,
    ));
    state.set_sync_progress(settings.watch.sync_progress);
    state.set_hide_watched(settings.watch.hide_watched);
    state.set_hide_live(settings.feed.hide_live_and_premieres);
    state.set_refresh_on_launch(settings.account.refresh_on_launch);
}

/// Saves one change. On failure the rows go back to what is on disk.
fn save(app: &AppWindow, change: impl FnOnce(&mut Settings)) -> Option<Settings> {
    let state = app.global::<AppState>();
    let result = Store::new().and_then(|store| {
        store.modify(change)?;
        store.load_settings()
    });
    match result {
        Ok(settings) => {
            publish(&state, &settings);
            Some(settings)
        }
        Err(error) => {
            if let Ok(settings) = Store::new().and_then(|s| s.load_settings()) {
                publish(&state, &settings);
            }
            state.set_toast(format!("Could not save the setting: {error}").into());
            None
        }
    }
}

pub(super) fn wire(
    app: &AppWindow,
    runtime: tokio::runtime::Handle,
    player: Arc<crate::player::Playback>,
    sender: mpsc::UnboundedSender<Command>,
    sessions: actions::SessionSlot,
) {
    let state = app.global::<AppState>();
    let startup = Store::new()
        .and_then(|s| s.load_settings())
        .unwrap_or_default();
    publish(&state, &startup);
    state.set_interface_scale_startup(position(&SCALES, &startup.interface.scale_override));
    crate::watch::set_threshold(startup.watch.watched_threshold);
    // mpv.conf and extra options are only read when mpv starts.
    let restart = Arc::new((
        startup.engine.load_mpv_conf,
        startup.engine.extra_mpv_options.clone(),
    ));
    let restart_needed = move |settings: &Settings| {
        settings.engine.load_mpv_conf != restart.0 || settings.engine.extra_mpv_options != restart.1
    };

    let (weak, owner, needed) = (app.as_weak(), player.clone(), restart_needed.clone());
    state.on_engine_setting_changed(move |field, value| {
        let Some(app) = weak.upgrade() else { return };
        let saved = match field {
            0 => pick(&HWDECS, value).and_then(|v| save(&app, |s| s.engine.hwdec = v)),
            1 => pick(&BUFFERS_MB, value).and_then(|v| save(&app, |s| s.engine.buffer_mb = v)),
            2 => save(&app, |s| s.engine.load_mpv_conf = value == 1),
            3 => pick(&LOG_LEVELS, value).and_then(|v| save(&app, |s| s.engine.log_level = v)),
            _ => None,
        };
        if let Some(settings) = saved {
            owner.apply_engine(&settings.engine);
            app.global::<AppState>()
                .set_engine_restart_needed(needed(&settings));
        }
    });
    let (weak, needed) = (app.as_weak(), restart_needed);
    state.on_engine_extra_options_changed(move |text| {
        let Some(app) = weak.upgrade() else { return };
        let text: String = text.trim().chars().take(2000).collect();
        if let Some(settings) = save(&app, |s| s.engine.extra_mpv_options = text) {
            let state = app.global::<AppState>();
            state.set_engine_restart_needed(needed(&settings));
            let skipped = !settings.engine.extra_mpv_options.is_empty()
                && settings.engine.extra_options().is_empty();
            state.set_toast(
                if skipped {
                    "No valid key=value options found"
                } else {
                    "Extra mpv options saved"
                }
                .into(),
            );
        }
    });

    let weak = app.as_weak();
    state.on_interface_setting_changed(move |field, value| {
        let Some(app) = weak.upgrade() else { return };
        // `publish` applies each saved value, including the controls timer
        // and the theme, which ThemeSync picks up.
        let _ = match field {
            0 => pick(&SCALES, value).and_then(|v| save(&app, |s| s.interface.scale_override = v)),
            1 => pick(&CONTROLS_HIDE, value)
                .and_then(|v| save(&app, |s| s.interface.controls_hide_ms = v)),
            2 => pick(&THEME_MODES, value).and_then(|v| save(&app, |s| s.interface.theme_mode = v)),
            3 => pick(&ACCENTS, value)
                .and_then(|_| save(&app, |s| s.interface.accent_index = value as usize)),
            _ => None,
        };
    });

    let (weak, send) = (app.as_weak(), sender.clone());
    state.on_watch_setting_changed(move |field, value| {
        let Some(app) = weak.upgrade() else { return };
        let saved = match field {
            0 => pick(&WATCHED_THRESHOLDS, value)
                .and_then(|v| save(&app, |s| s.watch.watched_threshold = v)),
            1 => save(&app, |s| s.watch.sync_progress = value == 1),
            2 => save(&app, |s| s.watch.hide_watched = value == 1),
            _ => None,
        };
        let Some(settings) = saved else { return };
        match field {
            0 => {
                crate::watch::set_threshold(settings.watch.watched_threshold);
                let _ = send.send(Command::Reannotate);
            }
            // Videos already playing keep reporting until they change.
            1 => crate::player::set_sync_progress(settings.watch.sync_progress),
            _ => {}
        }
        let state = app.global::<AppState>();
        reflow(&app, state.get_feed_columns());
    });

    let weak = app.as_weak();
    state.on_hide_live_changed(move |hide| {
        let Some(app) = weak.upgrade() else { return };
        save(&app, |s| s.feed.hide_live_and_premieres = hide);
        let state = app.global::<AppState>();
        reflow(&app, state.get_feed_columns());
    });

    let weak = app.as_weak();
    state.on_refresh_on_launch_changed(move |refresh| {
        if let Some(app) = weak.upgrade() {
            save(&app, |s| s.account.refresh_on_launch = refresh);
        }
    });

    let (weak, send, rt) = (app.as_weak(), sender.clone(), runtime.clone());
    state.on_clear_thumbnail_cache(move || {
        let Some(app) = weak.upgrade() else { return };
        let _ = send.send(Command::ClearThumbnails);
        avatars::clear();
        let weak = weak.clone();
        rt.spawn(async move {
            if let Some(cache) = crate::cache::Cache::new("public-images") {
                cache.invalidate("images-v1").await;
            }
            update(&weak, |app| {
                app.global::<AppState>()
                    .set_toast("Thumbnail cache cleared".into());
            });
        });
        let state = app.global::<AppState>();
        state.set_avatar_epoch(state.get_avatar_epoch().wrapping_add(1));
    });

    let (weak, send, rt) = (app.as_weak(), sender, runtime);
    state.on_clear_watch_progress(move || {
        let Some(app) = weak.upgrade() else { return };
        let state = app.global::<AppState>();
        let twitch_saved = {
            let mut library = crate::twitch_library::shared();
            !library.clear_progress() || library.save().is_ok()
        };
        state.set_twitch_library_epoch(state.get_twitch_library_epoch().wrapping_add(1));
        let _ = send.send(Command::ClearWatchProgress);
        for model in [state.get_videos(), state.get_recommendations()] {
            for (index, mut row) in model.iter().enumerate() {
                if row.watch_progress >= 0 {
                    row.watch_progress = -1;
                    model.set_row_data(index, row);
                }
            }
        }
        let session = sessions.read().unwrap().clone();
        let weak = weak.clone();
        rt.spawn(async move {
            let history_cleared = match session {
                Some(session) => tokio::task::spawn_blocking(move || session.clear_local_history())
                    .await
                    .is_ok_and(|result| result.is_ok()),
                None => true,
            };
            let message = if history_cleared && twitch_saved {
                "Watch progress cleared".to_owned()
            } else {
                "Some watch progress could not be cleared".to_owned()
            };
            update(&weak, move |app| {
                app.global::<AppState>().set_toast(message.into());
            });
        });
    });
}
