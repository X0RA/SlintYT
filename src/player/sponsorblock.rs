//! Anonymous hash-prefix lookup. Only the matching video's public segments are cached.
use super::{Playback, resolve};
use crate::{
    AppState, AppWindow, TimelineSegment,
    cache::Cache,
    config::{SegmentAction, SponsorBlockSettings, Store},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{
    collections::HashSet,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

const CATEGORIES: [(&str, u32); 8] = [
    ("sponsor", 0x00d400),
    ("selfpromo", 0xffff00),
    ("interaction", 0xcc00ff),
    ("intro", 0x00ffff),
    ("outro", 0x3b82f6),
    ("preview", 0x008fd6),
    ("filler", 0x7300ff),
    ("music_offtopic", 0xff9900),
];

impl SponsorBlockSettings {
    fn actions(&self) -> [SegmentAction; 8] {
        [
            self.sponsor,
            self.selfpromo,
            self.interaction,
            self.intro,
            self.outro,
            self.preview,
            self.filler,
            self.music_offtopic,
        ]
    }

    fn change(&mut self, index: i32, value: i32) -> Option<()> {
        if index == -1 {
            self.enabled = value != 0;
            return Some(());
        }
        let field = match index {
            0 => &mut self.sponsor,
            1 => &mut self.selfpromo,
            2 => &mut self.interaction,
            3 => &mut self.intro,
            4 => &mut self.outro,
            5 => &mut self.preview,
            6 => &mut self.filler,
            7 => &mut self.music_offtopic,
            _ => return None,
        };
        *field = *[
            SegmentAction::Off,
            SegmentAction::Highlight,
            SegmentAction::ManualSkip,
            SegmentAction::AutoSkip,
        ]
        .get(value as usize)?;
        Some(())
    }

    fn publish(&self, app: &AppWindow) {
        let ui = app.global::<AppState>();
        ui.set_sponsorblock_enabled(self.enabled);
        ui.set_sponsorblock_actions(ModelRc::new(VecModel::from(
            self.actions().map(|a| a as i32).to_vec(),
        )));
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Segment {
    #[serde(rename = "UUID")]
    uuid: String,
    category: String,
    segment: [f32; 2],
}

impl Segment {
    fn index(&self) -> Option<usize> {
        CATEGORIES.iter().position(|c| c.0 == self.category)
    }
    fn contains(&self, pos: f32) -> bool {
        (self.segment[0]..self.segment[1]).contains(&pos)
    }
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "videoID")]
    id: String,
    segments: Vec<Segment>,
}

fn matching(entries: Vec<Entry>, id: &str) -> Vec<Segment> {
    entries
        .into_iter()
        .filter(|e| e.id == id)
        .flat_map(|e| e.segments)
        .filter(|s| {
            s.index().is_some()
                && !s.uuid.is_empty()
                && s.segment[0] >= 0.
                && s.segment[1] > s.segment[0]
        })
        .collect()
}

async fn fetch(id: &str, settings: &SponsorBlockSettings) -> anyhow::Result<Vec<Segment>> {
    if !settings.enabled || !resolve::valid_id(id) {
        return Ok(Vec::new());
    }
    let cache = Cache::new("sponsorblock");
    if let Some(cache) = &cache
        && let Some(rows) = cache.get("segments-v1", id).await
    {
        return Ok(rows);
    }
    let hash = Sha256::digest(id.as_bytes());
    let url = format!(
        "https://sponsor.ajay.app/api/skipSegments/{:02x}{:02x}",
        hash[0], hash[1]
    );
    let categories = serde_json::to_string(&CATEGORIES.map(|c| c.0))?;
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .user_agent(crate::github::user_agent())
        .build()?
        .get(url)
        .query(&[("categories", categories)])
        .send()
        .await?;
    let rows = if response.status() == reqwest::StatusCode::NOT_FOUND {
        Vec::new()
    } else {
        matching(
            serde_json::from_slice(&response.error_for_status()?.bytes().await?)?,
            id,
        )
    };
    if let Some(cache) = cache {
        cache.put("segments-v1", id, &rows, 3600);
    }
    Ok(rows)
}

#[derive(Default)]
pub(super) struct Session {
    segments: Vec<Segment>,
    skipped_uuids: HashSet<String>,
    undo: Option<Segment>,
    revision: u64,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Session {
    pub(super) fn reset_epoch(&mut self) {
        self.cancel();
        self.skipped_uuids.clear();
    }

    fn cancel(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.revision += 1;
        self.segments.clear();
        self.undo = None;
    }
}

pub(super) fn refresh(owner: &Arc<Playback>, app: &AppWindow) {
    let ui = app.global::<AppState>();
    let id = owner.current.lock().unwrap().0.clone();
    let settings = owner.sponsor_settings.lock().unwrap().clone();
    let mut session = owner.sponsor.lock().unwrap();
    session.cancel();
    ui.set_player_segments(Default::default());
    ui.set_player_skip_label("".into());
    ui.set_player_undo_label("".into());
    if !ui.get_player_open() || !settings.enabled || !resolve::valid_id(&id) {
        return;
    }
    let revision = session.revision;
    let epoch = owner.epoch.load(Ordering::Acquire);
    let weak = app.as_weak();
    let player = Arc::downgrade(owner);
    session.task = Some(owner.runtime.spawn(async move {
        let Ok(rows) = fetch(&id, &settings).await else {
            return;
        };
        let _ = weak.upgrade_in_event_loop(move |app| {
            let Some(owner) = player.upgrade() else {
                return;
            };
            let mut session = owner.sponsor.lock().unwrap();
            if session.revision != revision || owner.epoch.load(Ordering::Acquire) != epoch {
                return;
            }
            let actions = settings.actions();
            session.segments = rows
                .into_iter()
                .filter(|s| s.index().is_some_and(|i| actions[i] != SegmentAction::Off))
                .collect();
            let bars = session
                .segments
                .iter()
                .map(|s| TimelineSegment {
                    start: s.segment[0],
                    end: s.segment[1],
                    label: s.category.as_str().into(),
                    color: slint::Color::from_argb_encoded(
                        0xff000000 | CATEGORIES[s.index().unwrap()].1,
                    ),
                })
                .collect::<Vec<_>>();
            drop(session);
            let ui = app.global::<AppState>();
            ui.set_player_segments(ModelRc::new(VecModel::from(bars)));
            tick(&owner, &app);
        });
    }));
}

fn tick(owner: &Playback, app: &AppWindow) {
    let ui = app.global::<AppState>();
    if ui.get_player_loading() {
        return;
    }
    let pos = ui.get_player_position();
    let actions = owner.sponsor_settings.lock().unwrap().actions();
    let mut session = owner.sponsor.lock().unwrap();
    let active = |s: &&Segment| s.contains(pos) && !session.skipped_uuids.contains(&s.uuid);
    let automatic = session
        .segments
        .iter()
        .filter(active)
        .find(|s| actions[s.index().unwrap()] == SegmentAction::AutoSkip)
        .cloned();
    if let Some(s) = automatic {
        session.skipped_uuids.insert(s.uuid.clone());
        session.undo = Some(s.clone());
        drop(session);
        ui.set_player_skip_label("".into());
        ui.set_player_undo_label(format!("Skipped {}", s.category).into());
        ui.set_player_undo_serial(ui.get_player_undo_serial().wrapping_add(1));
        ui.invoke_player_seek(s.segment[1]);
    } else {
        let label = session
            .segments
            .iter()
            .filter(active)
            .find(|s| actions[s.index().unwrap()] == SegmentAction::ManualSkip)
            .map(|s| format!("Skip {}", s.category))
            .unwrap_or_default();
        ui.set_player_skip_label(label.into());
    }
}

pub(super) fn wire(owner: &Arc<Playback>, app: &AppWindow) {
    owner.sponsor_settings.lock().unwrap().publish(app);
    let ui = app.global::<AppState>();
    let (weak, player) = (app.as_weak(), owner.clone());
    ui.on_sponsorblock_change(move |index, value| {
        let Some(app) = weak.upgrade() else { return };
        let mut saved = player.sponsor_settings.lock().unwrap();
        let mut next = saved.clone();
        if next.change(index, value).is_none() {
            return;
        }
        if Store::new()
            .and_then(|s| s.save_sponsorblock(&next))
            .is_err()
        {
            saved.publish(&app);
            app.global::<AppState>()
                .set_toast("Could not save SponsorBlock settings".into());
            return;
        }
        next.publish(&app);
        *saved = next;
        drop(saved);
        refresh(&player, &app);
    });
    let (weak, player) = (app.as_weak(), owner.clone());
    ui.on_player_segment_tick(move || {
        if let Some(app) = weak.upgrade() {
            tick(&player, &app);
        }
    });
    let (weak, player) = (app.as_weak(), owner.clone());
    ui.on_player_segment_skip(move |undo| {
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<AppState>();
        let actions = player.sponsor_settings.lock().unwrap().actions();
        let mut session = player.sponsor.lock().unwrap();
        let target = if undo {
            ui.set_player_undo_label("".into());
            session.undo.take().map(|s| s.segment[0])
        } else {
            ui.set_player_skip_label("".into());
            session
                .segments
                .iter()
                .find(|s| {
                    s.contains(ui.get_player_position())
                        && actions[s.index().unwrap()] == SegmentAction::ManualSkip
                })
                .map(|s| s.segment[1])
        };
        drop(session);
        if let Some(pos) = target {
            ui.invoke_player_seek(pos);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_exact_id_valid_range_and_supported_category() {
        let rows = serde_json::from_str(r#"[{"videoID":"other","segments":[{"UUID":"1","category":"sponsor","segment":[0,2]}]},{"videoID":"wanted","segments":[{"UUID":"2","category":"sponsor","segment":[2,5]},{"UUID":"3","category":"sponsor","segment":[5,2]},{"UUID":"4","category":"unknown","segment":[1,2]}]}]"#).unwrap();
        let rows = matching(rows, "wanted");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].contains(2.) && !rows[0].contains(5.));
    }

    #[test]
    fn partial_and_legacy_settings_stay_opt_in() {
        let settings: crate::config::Settings = serde_json::from_str("{}").unwrap();
        assert!(!settings.sponsorblock.enabled);
        assert_eq!(settings.sponsorblock.sponsor, SegmentAction::AutoSkip);
        let partial: SponsorBlockSettings = serde_json::from_str(r#"{"intro":"Off"}"#).unwrap();
        assert_eq!(partial.interaction, SegmentAction::ManualSkip);
        assert!(!partial.enabled);
    }
}
