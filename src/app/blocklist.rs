//! Channel and keyword blocklist for Home, Search, and recommendations.
use super::*;
use crate::{
    BlockedChannelData,
    config::{BlockedChannel, Store},
};
use std::sync::{Mutex, RwLock};

pub(super) type SharedBlocklist = Arc<RwLock<Blocklist>>;

#[derive(Clone, Default, Debug)]
pub(super) struct Blocklist {
    pub channels: Vec<BlockedChannel>,
    pub keywords: Vec<String>,
}

impl Blocklist {
    pub fn should_block_view(view_kind: i32) -> bool {
        matches!(view_kind, 0 | 2)
    }

    pub fn is_blocked(&self, channel_id: &str, channel_name: &str, title: &str) -> bool {
        if !channel_id.is_empty() && self.channels.iter().any(|c| c.id == channel_id) {
            return true;
        }
        if !channel_name.is_empty()
            && self
                .channels
                .iter()
                .any(|c| c.id.is_empty() && c.name.eq_ignore_ascii_case(channel_name))
        {
            return true;
        }
        if self.keywords.is_empty() {
            return false;
        }
        let title_lower = title.to_lowercase();
        let channel_lower = channel_name.to_lowercase();
        self.keywords.iter().any(|kw| {
            let kw = kw.trim().to_lowercase();
            !kw.is_empty() && (title_lower.contains(&kw) || channel_lower.contains(&kw))
        })
    }

    pub fn filter_videos(&self, videos: &mut Vec<Video>) {
        if self.channels.is_empty() && self.keywords.is_empty() {
            return;
        }
        videos.retain(|v| !self.is_blocked(&v.channel_id, &v.channel, &v.title));
    }
}

fn publish(app: &AppWindow, list: &Blocklist) {
    let ui = app.global::<AppState>();
    let channels: Vec<BlockedChannelData> = list
        .channels
        .iter()
        .map(|c| BlockedChannelData {
            id: c.id.as_str().into(),
            name: c.name.as_str().into(),
        })
        .collect();
    let keywords: Vec<slint::SharedString> =
        list.keywords.iter().map(|k| k.as_str().into()).collect();
    ui.set_blocked_channels(ModelRc::new(VecModel::from(channels)));
    ui.set_blocked_keywords(ModelRc::new(VecModel::from(keywords)));
}

pub(super) fn wire(app: &AppWindow) -> SharedBlocklist {
    let initial = Store::new()
        .and_then(|s| s.load_settings())
        .map(|s| Blocklist {
            channels: s.blocked_channels,
            keywords: s.blocked_keywords,
        })
        .unwrap_or_default();
    publish(app, &initial);
    let shared = Arc::new(RwLock::new(initial));
    let last_hidden: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let ui = app.global::<AppState>();

    let (weak, list, undo_slot) = (app.as_weak(), shared.clone(), last_hidden.clone());
    ui.on_block_channel(move |id, name| {
        let Some(app) = weak.upgrade() else { return };
        let id = id.trim().to_owned();
        let name = name.trim().to_owned();
        if id.is_empty() {
            return;
        }
        let display = if name.is_empty() {
            id.clone()
        } else {
            name.clone()
        };
        let entry = BlockedChannel {
            id: id.clone(),
            name: display.clone(),
        };
        match Store::new().and_then(|s| s.add_blocked_channel(entry)) {
            Ok(channels) => {
                {
                    let mut guard = list.write().unwrap();
                    guard.channels = channels;
                    publish(&app, &guard);
                }
                *undo_slot.lock().unwrap() = Some(id);
                let state = app.global::<AppState>();
                reflow(&app, state.get_feed_columns());
                state.set_toast_action_label("Undo".into());
                state.set_toast(format!("Hidden {display}").into());
            }
            Err(error) => {
                app.global::<AppState>()
                    .set_toast(format!("Could not hide channel: {error}").into());
            }
        }
    });

    let (weak, list) = (app.as_weak(), shared.clone());
    ui.on_unblock_channel(move |id| {
        let Some(app) = weak.upgrade() else { return };
        match Store::new().and_then(|s| s.remove_blocked_channel(id.as_str())) {
            Ok(channels) => {
                {
                    let mut guard = list.write().unwrap();
                    guard.channels = channels;
                    publish(&app, &guard);
                }
                let state = app.global::<AppState>();
                reflow(&app, state.get_feed_columns());
            }
            Err(error) => {
                app.global::<AppState>()
                    .set_toast(format!("Could not unblock channel: {error}").into());
            }
        }
    });

    let (weak, list) = (app.as_weak(), shared.clone());
    ui.on_add_blocked_keyword(move |keyword| {
        let Some(app) = weak.upgrade() else { return };
        let kw = keyword.trim();
        if kw.is_empty() {
            return;
        }
        match Store::new().and_then(|s| s.add_blocked_keyword(kw)) {
            Ok(keywords) => {
                {
                    let mut guard = list.write().unwrap();
                    guard.keywords = keywords;
                    publish(&app, &guard);
                }
                let state = app.global::<AppState>();
                reflow(&app, state.get_feed_columns());
            }
            Err(error) => {
                app.global::<AppState>()
                    .set_toast(format!("Could not add keyword: {error}").into());
            }
        }
    });

    let (weak, list) = (app.as_weak(), shared.clone());
    ui.on_remove_blocked_keyword(move |keyword| {
        let Some(app) = weak.upgrade() else { return };
        match Store::new().and_then(|s| s.remove_blocked_keyword(keyword.as_str())) {
            Ok(keywords) => {
                {
                    let mut guard = list.write().unwrap();
                    guard.keywords = keywords;
                    publish(&app, &guard);
                }
                let state = app.global::<AppState>();
                reflow(&app, state.get_feed_columns());
            }
            Err(error) => {
                app.global::<AppState>()
                    .set_toast(format!("Could not remove keyword: {error}").into());
            }
        }
    });

    let (weak, undo_slot) = (app.as_weak(), last_hidden);
    ui.on_toast_action(move || {
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<AppState>();
        ui.set_toast("".into());
        ui.set_toast_action_label("".into());
        if let Some(id) = undo_slot.lock().unwrap().take() {
            ui.invoke_unblock_channel(id.into());
        }
    });

    shared
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocklist_matches_channels_and_keywords_case_insensitively() {
        let list = Blocklist {
            channels: vec![BlockedChannel {
                id: "UCblocked123".into(),
                name: "Spam Channel".into(),
            }],
            keywords: vec!["spoiler".into(), "clickbait".into()],
        };
        assert!(list.is_blocked("UCblocked123", "Any Name", "Normal title"));
        assert!(list.is_blocked("UCother", "Normal", "HUGE SPOILER ALERT"));
        assert!(list.is_blocked("UCother", "ClickBait TV", "Normal title"));
        assert!(!list.is_blocked("UCother", "Workshop", "Building with Rust"));
    }

    #[test]
    fn blocklist_only_applies_to_home_and_search_views() {
        assert!(Blocklist::should_block_view(0)); // Home
        assert!(Blocklist::should_block_view(2)); // Search
        assert!(!Blocklist::should_block_view(1)); // History
        assert!(!Blocklist::should_block_view(4)); // Playlist
        assert!(!Blocklist::should_block_view(8)); // Channel
        assert!(!Blocklist::should_block_view(9)); // Bookmarks
    }
}
