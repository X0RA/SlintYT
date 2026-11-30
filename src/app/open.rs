//! Opens a pasted YouTube or Twitch link, from the search bar or the command
//! line, instead of searching for its text.
use super::*;
use crate::url_open::Target;

/// Shown until the video's details arrive with its real title.
pub(super) const LINK_TITLE: &str = "Opening link…";

/// Must be called on the UI thread.
pub(super) fn open(
    app: &AppWindow,
    player: &Arc<crate::player::Playback>,
    sessions: &actions::SessionSlot,
    runtime: &tokio::runtime::Handle,
    target: Target,
) {
    let state = app.global::<AppState>();
    state.set_error("".into());
    if target.is_twitch() && !state.get_twitch_enabled() {
        state.set_toast("Turn on Twitch in Settings to open Twitch links".into());
        return;
    }
    match target {
        Target::YouTubeVideo { id, start, list } => {
            // A link from a playlist opens that playlist behind the player,
            // so closing the video lands on it.
            if let Some(list) = list
                && state.get_connected()
            {
                state.invoke_open_playlist(list.into());
            }
            state.set_settings_open(false);
            player.play_at(app, id, LINK_TITLE.into(), start.unwrap_or(0) as f32);
        }
        Target::YouTubePlaylist(id) => state.invoke_open_playlist(id.into()),
        Target::YouTubeChannel(id) => state.invoke_open_channel(id.into(), 0, 0, "".into()),
        Target::YouTubeChannelLookup(url) => {
            let Some(session) = sessions.read().unwrap().clone() else {
                state.set_error("Connect your browser profile before opening channels.".into());
                return;
            };
            state.set_toast("Looking up the channel…".into());
            let weak = app.as_weak();
            runtime.spawn(async move {
                let result =
                    tokio::time::timeout(Duration::from_secs(20), session.resolve_channel(&url))
                        .await;
                update(&weak, move |app| {
                    let state = app.global::<AppState>();
                    match result {
                        Ok(Ok(id)) => state.invoke_open_channel(id.into(), 0, 0, "".into()),
                        _ => state.set_toast("Could not find that YouTube channel".into()),
                    }
                });
            });
        }
        Target::TwitchVideo { id, start } => {
            player.set_pending_start(&format!("twitch:{id}"), start.unwrap_or(0) as f32);
            state.set_settings_open(false);
            state.invoke_twitch_play(id.into(), "Twitch video".into(), "".into());
        }
        Target::TwitchChannel(login) => {
            if state.get_player_open() {
                state.invoke_player_close();
            }
            state.set_settings_open(false);
            state.set_twitch_open(true);
            state.invoke_twitch_open_user(crate::TwitchResult {
                id: login.as_str().into(),
                title: login.as_str().into(),
                initials: initials(&login).into(),
                tone: tone(&login),
                ..Default::default()
            });
        }
        Target::TwitchClip(slug) => {
            state.set_settings_open(false);
            state.invoke_twitch_play(
                format!("twitch-clip:{slug}").into(),
                "Twitch clip".into(),
                "".into(),
            );
        }
    }
}
