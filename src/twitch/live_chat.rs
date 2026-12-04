//! Anonymous read-only Twitch live chat over WebSocket IRC.
//!
//! Connects to `wss://irc-ws.chat.twitch.tv:443` as `justinfan<5_digits>`,
//! parses IRCv3 tags (`PRIVMSG`, badges, native emotes, `/me` actions),
//! augments messages with optional third-party emotes, and reconnects with
//! exponential backoff (1s..30s) until aborted.
use super::{
    Client,
    emotes::{self, EmoteSet},
};
use futures_util::{SinkExt, StreamExt};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, mpsc},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_tungstenite::tungstenite::Message;

const IRC_WS_URL: &str = "wss://irc-ws.chat.twitch.tv:443";
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveEmote {
    pub label: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveBadge {
    pub set_id: String,
    #[allow(dead_code)]
    pub version: String,
    pub image_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveMessage {
    pub id: String,
    pub author: String,
    pub color: Option<String>,
    pub time: String,
    pub text: String,
    pub is_action: bool,
    pub badges: Vec<LiveBadge>,
    pub emotes: Vec<LiveEmote>,
}

#[derive(Clone, Debug)]
pub enum LiveEvent {
    Connected,
    Message(LiveMessage),
    Error(String),
}

/// Runs the live WebSocket IRC reader until the task is aborted or the receiver drops.
pub async fn run(
    client: Arc<Client>,
    login: String,
    third_party_enabled: bool,
    send: mpsc::Sender<LiveEvent>,
) {
    let channel = login.to_lowercase();
    let badges_fut = async {
        tokio::time::timeout(Duration::from_secs(5), client.channel_badges(&channel))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    };
    let emotes_fut = async {
        if !third_party_enabled {
            return None;
        }
        let user_id =
            tokio::time::timeout(Duration::from_secs(5), client.channel_user_id(&channel))
                .await
                .ok()
                .and_then(Result::ok);
        Some(emotes::fetch_channel_emotes(user_id.as_deref()).await)
    };
    let (badges, third_party) = tokio::join!(badges_fut, emotes_fut);

    let mut backoff = MIN_BACKOFF;
    loop {
        match connect_and_read(&channel, &badges, third_party.as_ref(), &send).await {
            SessionOutcome::Stopped => return,
            SessionOutcome::ReconnectNow => {
                backoff = MIN_BACKOFF;
            }
            SessionOutcome::Disconnected(had_connected, reason) => {
                if had_connected {
                    backoff = MIN_BACKOFF;
                } else if let Some(msg) = reason
                    && send.send(LiveEvent::Error(msg)).is_err()
                {
                    return;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

enum SessionOutcome {
    Stopped,
    ReconnectNow,
    Disconnected(bool, Option<String>),
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(15);

async fn connect_and_read(
    channel: &str,
    badges: &BTreeMap<String, String>,
    third_party: Option<&EmoteSet>,
    send: &mpsc::Sender<LiveEvent>,
) -> SessionOutcome {
    let Ok(Ok((mut ws, _))) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async(IRC_WS_URL),
    )
    .await
    else {
        return SessionOutcome::Disconnected(
            false,
            Some("Could not connect to Twitch live chat. Retrying…".into()),
        );
    };
    let nick = justinfan_nick();
    let handshake = [
        "CAP REQ :twitch.tv/tags twitch.tv/commands\r\n".to_owned(),
        "PASS SCHMOOPIIE\r\n".to_owned(),
        format!("NICK {nick}\r\n"),
        format!("JOIN #{channel}\r\n"),
    ];
    for cmd in handshake {
        if tokio::time::timeout(CONNECT_TIMEOUT, ws.send(Message::text(cmd)))
            .await
            .map_or(true, |r| r.is_err())
        {
            return SessionOutcome::Disconnected(
                false,
                Some("Lost connection while joining Twitch live chat. Retrying…".into()),
            );
        }
    }

    let mut joined = false;
    let mut awaiting_pong = false;
    let join_deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    let disconnect = |joined: bool| {
        SessionOutcome::Disconnected(
            joined,
            (!joined).then(|| "Could not join Twitch live chat. Retrying…".into()),
        )
    };
    loop {
        let timeout = if !joined {
            let Some(remaining) = join_deadline.checked_duration_since(tokio::time::Instant::now())
            else {
                return SessionOutcome::Disconnected(
                    false,
                    Some("Twitch live chat timed out. Retrying…".into()),
                );
            };
            remaining
        } else if awaiting_pong {
            KEEPALIVE_TIMEOUT
        } else {
            READ_IDLE_TIMEOUT
        };
        let frame = match tokio::time::timeout(timeout, ws.next()).await {
            Ok(Some(frame)) => {
                awaiting_pong = false;
                frame
            }
            Ok(None) => return disconnect(joined),
            Err(_) if !joined => {
                return SessionOutcome::Disconnected(
                    false,
                    Some("Twitch live chat timed out. Retrying…".into()),
                );
            }
            Err(_) if !awaiting_pong => {
                if tokio::time::timeout(
                    KEEPALIVE_TIMEOUT,
                    ws.send(Message::text("PING :keepalive\r\n")),
                )
                .await
                .map_or(true, |r| r.is_err())
                {
                    return disconnect(joined);
                }
                awaiting_pong = true;
                continue;
            }
            Err(_) => {
                return SessionOutcome::Disconnected(true, None);
            }
        };

        match frame {
            Ok(Message::Text(text)) => {
                for raw in text.as_str().split('\n') {
                    let line = raw.trim_end_matches('\r');
                    if line.is_empty() {
                        continue;
                    }
                    if let Some(rest) = line.strip_prefix("PING") {
                        let pong = format!("PONG{rest}\r\n");
                        if tokio::time::timeout(KEEPALIVE_TIMEOUT, ws.send(Message::text(pong)))
                            .await
                            .map_or(true, |r| r.is_err())
                        {
                            return disconnect(joined);
                        }
                        continue;
                    }
                    if is_reconnect_notice(line) {
                        return SessionOutcome::ReconnectNow;
                    }
                    if !joined && is_join_confirmed(line) {
                        joined = true;
                        if send.send(LiveEvent::Connected).is_err() {
                            return SessionOutcome::Stopped;
                        }
                    }
                    if let Some(msg) = parse_irc_line(line, badges, third_party) {
                        if !joined {
                            joined = true;
                            if send.send(LiveEvent::Connected).is_err() {
                                return SessionOutcome::Stopped;
                            }
                        }
                        if send.send(LiveEvent::Message(msg)).is_err() {
                            return SessionOutcome::Stopped;
                        }
                    }
                }
            }
            Ok(Message::Ping(payload)) => {
                if tokio::time::timeout(KEEPALIVE_TIMEOUT, ws.send(Message::Pong(payload)))
                    .await
                    .map_or(true, |r| r.is_err())
                {
                    return disconnect(joined);
                }
            }
            Ok(Message::Pong(_)) => {}
            Ok(Message::Close(_)) | Err(_) => {
                return disconnect(joined);
            }
            _ => {}
        }
    }
}

fn is_join_confirmed(line: &str) -> bool {
    let rest = if let Some(after_tags) = line.strip_prefix('@') {
        after_tags.split_once(' ').map_or("", |(_, tail)| tail)
    } else {
        line
    };
    let rest = if let Some(after_prefix) = rest.strip_prefix(':') {
        after_prefix.split_once(' ').map_or("", |(_, tail)| tail)
    } else {
        rest
    };
    let cmd = rest.split_whitespace().next().unwrap_or("");
    matches!(cmd, "JOIN" | "366" | "ROOMSTATE")
}

fn justinfan_nick() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(12345, |d| d.subsec_nanos());
    format!("justinfan{:05}", (nanos % 90_000) + 10_000)
}

fn is_reconnect_notice(line: &str) -> bool {
    let rest = if let Some(after_tags) = line.strip_prefix('@') {
        after_tags.split_once(' ').map_or("", |(_, tail)| tail)
    } else {
        line
    };
    let rest = if let Some(after_prefix) = rest.strip_prefix(':') {
        after_prefix.split_once(' ').map_or("", |(_, tail)| tail)
    } else {
        rest
    };
    rest == "RECONNECT" || rest.starts_with("RECONNECT ")
}

/// Parses a single IRCv3 line into a `LiveMessage` if it is a `PRIVMSG`.
pub fn parse_irc_line(
    line: &str,
    badge_urls: &BTreeMap<String, String>,
    third_party: Option<&EmoteSet>,
) -> Option<LiveMessage> {
    let mut rest = line.trim_end_matches(['\r', '\n']);
    let mut tags = HashMap::new();
    if let Some(after_at) = rest.strip_prefix('@') {
        let (tag_str, tail) = after_at.split_once(' ')?;
        for entry in tag_str.split(';') {
            if let Some((k, v)) = entry.split_once('=') {
                tags.insert(k, unescape_tag(v));
            }
        }
        rest = tail;
    }

    let mut nick = "";
    if let Some(after_colon) = rest.strip_prefix(':') {
        let (prefix, tail) = after_colon.split_once(' ')?;
        nick = prefix.split('!').next().unwrap_or("");
        rest = tail;
    }

    let after_cmd = rest.strip_prefix("PRIVMSG ")?;
    let (_, raw_text) = after_cmd.split_once(" :")?;

    let (text, is_action) = if let Some(inner) = raw_text
        .strip_prefix("\x01ACTION ")
        .and_then(|s| s.strip_suffix('\x01'))
    {
        (inner.to_owned(), true)
    } else {
        (raw_text.to_owned(), false)
    };

    let author = tags
        .get("display-name")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| {
            if nick.is_empty() {
                "Unknown user".into()
            } else {
                nick.to_owned()
            }
        });

    let color = tags
        .get("color")
        .filter(|c| c.starts_with('#') && c.len() == 7)
        .cloned();

    let ts_ms = tags
        .get("tmi-sent-ts")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let time = if ts_ms > 0 {
        let secs = ts_ms / 1000;
        format!("{:02}:{:02}", (secs / 3600) % 24, (secs / 60) % 60)
    } else {
        String::new()
    };

    let id = tags
        .get("id")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| format!("live-{ts_ms}-{author}"));

    let badges = tags
        .get("badges")
        .map(|raw| parse_badges(raw, badge_urls))
        .unwrap_or_default();

    let mut emotes = tags
        .get("emotes")
        .map(|raw| parse_native_emotes(raw, &text))
        .unwrap_or_default();

    if let Some(set) = third_party {
        let native_labels: HashSet<String> = emotes.iter().map(|e| e.label.clone()).collect();
        for (label, url) in set.scan_text(&text, &native_labels) {
            emotes.push(LiveEmote { label, url });
        }
    }

    Some(LiveMessage {
        id,
        author,
        color,
        time,
        text,
        is_action,
        badges,
        emotes,
    })
}

fn unescape_tag(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some(':') => out.push(';'),
                Some('s') => out.push(' '),
                Some('\\') => out.push('\\'),
                Some('r') => out.push('\r'),
                Some('n') => out.push('\n'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn parse_badges(raw: &str, badge_urls: &BTreeMap<String, String>) -> Vec<LiveBadge> {
    if raw.is_empty() {
        return Vec::new();
    }
    raw.split(',')
        .filter_map(|pair| {
            let (set_id, version) = pair.split_once('/')?;
            if set_id.is_empty() {
                return None;
            }
            let image_url = badge_urls
                .get(&format!("{set_id}:{version}"))
                .cloned()
                .unwrap_or_default();
            Some(LiveBadge {
                set_id: set_id.to_owned(),
                version: version.to_owned(),
                image_url,
            })
        })
        .collect()
}

fn parse_native_emotes(raw: &str, text: &str) -> Vec<LiveEmote> {
    if raw.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for entry in raw.split('/') {
        let Some((emote_id, ranges)) = entry.split_once(':') else {
            continue;
        };
        if emote_id.is_empty()
            || !emote_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            continue;
        }
        let label = ranges
            .split(',')
            .next()
            .and_then(|span| span.split_once('-'))
            .and_then(|(s, e)| Some((s.parse::<usize>().ok()?, e.parse::<usize>().ok()?)))
            .and_then(|(s, e)| {
                if s <= e && e < chars.len() {
                    Some(chars[s..=e].iter().collect::<String>())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "Emote".into());
        if seen.insert(label.clone()) {
            result.push(LiveEmote {
                label,
                url: format!(
                    "https://static-cdn.jtvnw.net/emoticons/v2/{emote_id}/static/dark/2.0"
                ),
            });
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ircv3_privmsg_with_badges_and_emotes() {
        let badges = BTreeMap::from([(
            "moderator:1".to_owned(),
            "https://static-cdn.jtvnw.net/badges/v1/mod/2".to_owned(),
        )]);
        let mut third_party = EmoteSet::default();
        third_party.emotes.insert(
            "KEKW".into(),
            "https://cdn.7tv.app/emote/01KEKW/2x.webp".into(),
        );
        third_party.emotes.insert(
            "Kappa".into(),
            "https://cdn.7tv.app/emote/duplicate/2x.webp".into(),
        );
        let line = "@badge-info=;badges=moderator/1,subscriber/12;color=#FF4500;display-name=Speed\\sRunner;emotes=25:6-10;id=msg-123;tmi-sent-ts=1730721600000 :speedrunner!speedrunner@speedrunner.tmi.twitch.tv PRIVMSG #gdq :Hello Kappa KEKW";
        let msg = parse_irc_line(line, &badges, Some(&third_party)).unwrap();
        assert_eq!(msg.id, "msg-123");
        assert_eq!(msg.author, "Speed Runner");
        assert_eq!(msg.color.as_deref(), Some("#FF4500"));
        assert_eq!(msg.time, "12:00");
        assert_eq!(msg.text, "Hello Kappa KEKW");
        assert!(!msg.is_action);
        assert_eq!(msg.badges.len(), 2);
        assert_eq!(
            msg.badges[0].image_url,
            "https://static-cdn.jtvnw.net/badges/v1/mod/2"
        );
        assert_eq!(msg.badges[1].set_id, "subscriber");
        assert!(msg.badges[1].image_url.is_empty());
        assert_eq!(msg.emotes.len(), 2);
        assert_eq!(msg.emotes[0].label, "Kappa");
        assert_eq!(
            msg.emotes[0].url,
            "https://static-cdn.jtvnw.net/emoticons/v2/25/static/dark/2.0"
        );
        assert_eq!(msg.emotes[1].label, "KEKW");
        assert_eq!(
            msg.emotes[1].url,
            "https://cdn.7tv.app/emote/01KEKW/2x.webp"
        );
    }

    #[test]
    fn parses_action_messages_and_ignores_non_privmsg() {
        let line = "@id=act-1;display-name=Alice;color=;tmi-sent-ts=0 :alice!alice@alice.tmi.twitch.tv PRIVMSG #chan :\x01ACTION waves hello\x01";
        let msg = parse_irc_line(line, &BTreeMap::new(), None).unwrap();
        assert!(msg.is_action);
        assert_eq!(msg.text, "waves hello");
        assert_eq!(msg.color, None);
        assert!(parse_irc_line("PING :tmi.twitch.tv", &BTreeMap::new(), None).is_none());
        assert!(is_reconnect_notice(":tmi.twitch.tv RECONNECT"));
        assert!(is_reconnect_notice("RECONNECT"));
        assert!(!is_reconnect_notice("PRIVMSG #a :RECONNECT"));
    }
}
