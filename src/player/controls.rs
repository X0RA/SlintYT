//! UI-thread callbacks for navigation and optional playback controls.
use super::{Command, Playback, quality::Chapter};
use crate::{AppState, AppWindow, ChapterData};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::sync::{Arc, atomic::Ordering};

pub(super) fn show_chapters(app: &AppWindow, chapters: &[Chapter]) {
    let rows = chapters
        .iter()
        .map(|c| {
            let s = c.start as u32;
            let label = if s >= 3600 {
                format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
            } else {
                format!("{}:{:02}", s / 60, s % 60)
            };
            ChapterData {
                start: c.start,
                end: c.end,
                title: c.title.as_str().into(),
                label: label.into(),
            }
        })
        .collect::<Vec<_>>();
    app.global::<AppState>()
        .set_player_chapters(ModelRc::new(VecModel::from(rows)));
}

pub(super) fn wire(owner: &Arc<Playback>, app: &AppWindow) {
    let ui = app.global::<AppState>();
    let weak = app.as_weak();
    ui.on_chapter_at(move |pos| {
        weak.upgrade()
            .and_then(|app| {
                app.global::<AppState>()
                    .get_player_chapters()
                    .iter()
                    .find(|c| c.start <= pos && pos < c.end)
            })
            .map(|c| c.title)
            .unwrap_or_default()
    });
    let weak = app.as_weak();
    ui.on_player_chapter_step(move |direction| {
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<AppState>();
        let chapters = ui.get_player_chapters();
        let pos = ui.get_player_position();
        if chapters.row_count() == 0 {
            let duration = ui.get_player_duration();
            let mut target = (pos + 10. * direction.signum() as f32).max(0.);
            if duration > 0. {
                target = target.min(duration);
            }
            ui.invoke_player_seek(target);
            ui.invoke_player_feedback(if direction > 0 { "+10s" } else { "-10s" }.into());
            return;
        }
        let started = chapters.iter().take_while(|c| c.start <= pos).count();
        let current = started.saturating_sub(1);
        let index = if direction > 0 {
            started
        } else if chapters
            .row_data(current)
            .is_some_and(|c| pos - c.start > 3.)
        {
            current
        } else {
            current.saturating_sub(1)
        };
        if let Some(chapter) = chapters.row_data(index) {
            ui.invoke_player_seek(chapter.start);
            ui.invoke_player_feedback(chapter.title);
        }
    });
    let (weak, player) = (app.as_weak(), owner.clone());
    ui.on_player_set_loop(move |enabled| {
        if let Some(app) = weak.upgrade() {
            app.global::<AppState>().set_player_loop(enabled);
        }
        if let Some(tx) = &player.commands {
            let _ = tx.send(Command::LoopFile(
                player.epoch.load(Ordering::Acquire),
                enabled,
            ));
        }
    });
    let (weak, player) = (app.as_weak(), owner.clone());
    ui.on_player_set_normalize(move |enabled| {
        if let Some(app) = weak.upgrade() {
            app.global::<AppState>().set_player_normalize(enabled);
        }
        if let Some(tx) = &player.commands {
            let _ = tx.send(Command::AudioNormalize(
                player.epoch.load(Ordering::Acquire),
                enabled,
            ));
        }
    });
    let (weak, player) = (app.as_weak(), owner.clone());
    ui.on_player_set_stats(move |enabled| {
        if let Some(app) = weak.upgrade() {
            app.global::<AppState>().set_player_stats_enabled(enabled);
        }
        if let Some(tx) = &player.commands {
            let _ = tx.send(Command::SetStatsEnabled(enabled));
        }
    });
}
