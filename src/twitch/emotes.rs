//! Third-party Twitch emotes (7TV, BetterTTV, FrankerFaceZ).
//!
//! Fetches global and per-channel emote maps over cookie-less HTTPS with a
//! short timeout, caching results for 6 hours. Every provider is non-fatal so
//! an outage in one never breaks chat or the other providers.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

const CACHE_SCOPE: &str = "twitch-emotes";
const CACHE_TTL: u64 = 6 * 60 * 60;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const RESPONSE_LIMIT: usize = 4 * 1024 * 1024;

const SEVEN_TV_GLOBAL: &str = "https://7tv.io/v3/emote-sets/global";
const BTTV_GLOBAL: &str = "https://api.betterttv.net/3/cached/emotes/global";
const FFZ_GLOBAL: &str = "https://api.frankerfacez.com/v1/set/global";

/// Merged emote map (`code` -> HTTPS CDN URL). Channel emotes override global ones.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmoteSet {
    pub emotes: HashMap<String, String>,
}

impl EmoteSet {
    pub fn is_empty(&self) -> bool {
        self.emotes.is_empty()
    }

    #[cfg(test)]
    pub fn get(&self, code: &str) -> Option<&str> {
        self.emotes.get(code).map(String::as_str)
    }

    /// Merges `other` on top of `self`, overriding duplicate codes.
    pub fn extend_override(&mut self, other: EmoteSet) {
        self.emotes.extend(other.emotes);
    }

    /// Scans plain-text words in a chat message and returns `(label, url)` pairs
    /// for matched third-party emotes, skipping codes already present in
    /// `existing_labels` (such as native Twitch emotes) and deduplicating repeats.
    pub fn scan_text(
        &self,
        text: &str,
        existing_labels: &HashSet<String>,
    ) -> Vec<(String, String)> {
        if self.emotes.is_empty() || text.is_empty() {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        for word in text.split_whitespace() {
            if existing_labels.contains(word) || !seen.insert(word) {
                continue;
            }
            if let Some(url) = self.emotes.get(word) {
                found.push((word.to_owned(), url.clone()));
            }
        }
        found
    }
}

/// Fetches merged global + channel third-party emotes for a Twitch `user_id`
/// (if known). Failures per provider are ignored so chat always works.
pub async fn fetch_channel_emotes(user_id: Option<&str>) -> EmoteSet {
    let valid_user = user_id.filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
    let cache = crate::cache::Cache::new(CACHE_SCOPE);
    let Ok(http) = reqwest::Client::builder()
        .https_only(true)
        .user_agent(crate::github::user_agent())
        .connect_timeout(REQUEST_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
    else {
        return EmoteSet::default();
    };

    let global_fut = fetch_global(&http, cache.as_ref());
    let channel_fut = async {
        match valid_user {
            Some(uid) => fetch_channel(&http, cache.as_ref(), uid).await,
            None => EmoteSet::default(),
        }
    };
    let (mut merged, channel) = tokio::join!(global_fut, channel_fut);
    merged.extend_override(channel);
    merged
}

async fn fetch_global(http: &reqwest::Client, cache: Option<&crate::cache::Cache>) -> EmoteSet {
    if let Some(cache) = cache
        && let Some(cached) = cache.get::<EmoteSet>("global-v1", "all").await
    {
        return cached;
    }
    let (stv, bttv, ffz) = tokio::join!(
        get_json(http, SEVEN_TV_GLOBAL),
        get_json(http, BTTV_GLOBAL),
        get_json(http, FFZ_GLOBAL),
    );
    let mut set = EmoteSet::default();
    if let Some(v) = ffz {
        set.extend_override(parse_ffz_global(&v));
    }
    if let Some(v) = bttv {
        set.extend_override(parse_bttv_global(&v));
    }
    if let Some(v) = stv {
        set.extend_override(parse_7tv_global(&v));
    }
    if let Some(cache) = cache
        && !set.is_empty()
    {
        cache.put("global-v1", "all", &set, CACHE_TTL);
    }
    set
}

async fn fetch_channel(
    http: &reqwest::Client,
    cache: Option<&crate::cache::Cache>,
    user_id: &str,
) -> EmoteSet {
    if let Some(cache) = cache
        && let Some(cached) = cache.get::<EmoteSet>("channel-v1", user_id).await
    {
        return cached;
    }
    let stv_url = format!("https://7tv.io/v3/users/twitch/{user_id}");
    let bttv_url = format!("https://api.betterttv.net/3/cached/users/twitch/{user_id}");
    let ffz_url = format!("https://api.frankerfacez.com/v1/room/id/{user_id}");
    let (stv, bttv, ffz) = tokio::join!(
        get_json(http, &stv_url),
        get_json(http, &bttv_url),
        get_json(http, &ffz_url),
    );
    let mut set = EmoteSet::default();
    if let Some(v) = ffz {
        set.extend_override(parse_ffz_channel(&v));
    }
    if let Some(v) = bttv {
        set.extend_override(parse_bttv_channel(&v));
    }
    if let Some(v) = stv {
        set.extend_override(parse_7tv_channel(&v));
    }
    if let Some(cache) = cache
        && !set.is_empty()
    {
        cache.put("channel-v1", user_id, &set, CACHE_TTL);
    }
    set
}

async fn get_json(http: &reqwest::Client, url: &str) -> Option<Value> {
    let response = http.get(url).send().await.ok()?.error_for_status().ok()?;
    let bytes = crate::github::read_limited(response, RESPONSE_LIMIT)
        .await
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn valid_emote_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn parse_7tv_global(value: &Value) -> EmoteSet {
    let mut emotes = HashMap::new();
    if let Some(list) = value["emotes"].as_array() {
        for item in list {
            if let (Some(id), Some(name)) = (item["id"].as_str(), item["name"].as_str())
                && valid_emote_id(id)
                && !name.is_empty()
            {
                emotes.insert(
                    name.to_owned(),
                    format!("https://cdn.7tv.app/emote/{id}/2x.webp"),
                );
            }
        }
    }
    EmoteSet { emotes }
}

pub fn parse_7tv_channel(value: &Value) -> EmoteSet {
    parse_7tv_global(&value["emote_set"])
}

pub fn parse_bttv_global(value: &Value) -> EmoteSet {
    let mut emotes = HashMap::new();
    if let Some(list) = value.as_array() {
        insert_bttv_list(&mut emotes, list);
    }
    EmoteSet { emotes }
}

pub fn parse_bttv_channel(value: &Value) -> EmoteSet {
    let mut emotes = HashMap::new();
    for field in ["channelEmotes", "sharedEmotes"] {
        if let Some(list) = value[field].as_array() {
            insert_bttv_list(&mut emotes, list);
        }
    }
    EmoteSet { emotes }
}

fn insert_bttv_list(emotes: &mut HashMap<String, String>, list: &[Value]) {
    for item in list {
        if let (Some(id), Some(code)) = (item["id"].as_str(), item["code"].as_str())
            && valid_emote_id(id)
            && !code.is_empty()
        {
            emotes.insert(
                code.to_owned(),
                format!("https://cdn.betterttv.net/emote/{id}/2x.webp"),
            );
        }
    }
}

pub fn parse_ffz_global(value: &Value) -> EmoteSet {
    let mut emotes = HashMap::new();
    let Some(sets) = value["sets"].as_object() else {
        return EmoteSet { emotes };
    };
    if let Some(defaults) = value["default_sets"].as_array() {
        for set_id in defaults {
            let key = set_id
                .as_u64()
                .map(|n| n.to_string())
                .or_else(|| set_id.as_str().map(str::to_owned));
            if let Some(key) = key
                && let Some(set) = sets.get(&key)
            {
                insert_ffz_set(&mut emotes, set);
            }
        }
    } else {
        for set in sets.values() {
            insert_ffz_set(&mut emotes, set);
        }
    }
    EmoteSet { emotes }
}

pub fn parse_ffz_channel(value: &Value) -> EmoteSet {
    let mut emotes = HashMap::new();
    if let Some(sets) = value["sets"].as_object() {
        for set in sets.values() {
            insert_ffz_set(&mut emotes, set);
        }
    }
    EmoteSet { emotes }
}

fn insert_ffz_set(emotes: &mut HashMap<String, String>, set: &Value) {
    if let Some(list) = set["emoticons"].as_array() {
        for item in list {
            if let (Some(id), Some(name)) = (item["id"].as_u64(), item["name"].as_str())
                && !name.is_empty()
            {
                emotes.insert(
                    name.to_owned(),
                    format!("https://cdn.frankerfacez.com/emote/{id}/2"),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_7tv_global_and_channel() {
        let global = parse_7tv_global(&json!({
            "emotes": [
                { "id": "01F6ME9Z1G0005525995284592", "name": "KEKW" },
                { "id": "../bad", "name": "Bad" }
            ]
        }));
        assert_eq!(
            global.get("KEKW"),
            Some("https://cdn.7tv.app/emote/01F6ME9Z1G0005525995284592/2x.webp")
        );
        assert_eq!(global.get("Bad"), None);

        let channel = parse_7tv_channel(&json!({
            "emote_set": {
                "emotes": [
                    { "id": "01CUSTOM", "name": "KEKW" },
                    { "id": "01GIGA", "name": "GIGACHAD" }
                ]
            }
        }));
        let mut merged = global;
        merged.extend_override(channel);
        assert_eq!(
            merged.get("KEKW"),
            Some("https://cdn.7tv.app/emote/01CUSTOM/2x.webp")
        );
        assert_eq!(
            merged.get("GIGACHAD"),
            Some("https://cdn.7tv.app/emote/01GIGA/2x.webp")
        );
    }

    #[test]
    fn parses_bttv_global_and_channel() {
        let global = parse_bttv_global(&json!([
            { "id": "5f1b0186cf6d2144653d2970", "code": "catJAM" }
        ]));
        assert_eq!(
            global.get("catJAM"),
            Some("https://cdn.betterttv.net/emote/5f1b0186cf6d2144653d2970/2x.webp")
        );
        let channel = parse_bttv_channel(&json!({
            "channelEmotes": [{ "id": "111", "code": "myEmote" }],
            "sharedEmotes": [{ "id": "222", "code": "KEKWait" }]
        }));
        assert_eq!(
            channel.get("myEmote"),
            Some("https://cdn.betterttv.net/emote/111/2x.webp")
        );
        assert_eq!(
            channel.get("KEKWait"),
            Some("https://cdn.betterttv.net/emote/222/2x.webp")
        );
    }

    #[test]
    fn parses_ffz_global_and_channel() {
        let global = parse_ffz_global(&json!({
            "default_sets": [3],
            "sets": {
                "3": { "emoticons": [{ "id": 25927, "name": "BeanieHipster" }] },
                "99": { "emoticons": [{ "id": 1, "name": "Ignored" }] }
            }
        }));
        assert_eq!(
            global.get("BeanieHipster"),
            Some("https://cdn.frankerfacez.com/emote/25927/2")
        );
        assert_eq!(global.get("Ignored"), None);

        let channel = parse_ffz_channel(&json!({
            "sets": {
                "1234": { "emoticons": [{ "id": 381875, "name": "KEKW" }] }
            }
        }));
        assert_eq!(
            channel.get("KEKW"),
            Some("https://cdn.frankerfacez.com/emote/381875/2")
        );
    }

    #[test]
    fn scans_text_without_duplicating_native_or_repeated_emotes() {
        let mut set = EmoteSet::default();
        set.emotes
            .insert("KEKW".into(), "https://cdn.7tv.app/emote/1/2x.webp".into());
        set.emotes
            .insert("Kappa".into(), "https://cdn.7tv.app/emote/2/2x.webp".into());
        let native = HashSet::from(["Kappa".to_owned()]);
        let matched = set.scan_text("Kappa KEKW hello KEKW", &native);
        assert_eq!(
            matched,
            vec![("KEKW".into(), "https://cdn.7tv.app/emote/1/2x.webp".into())]
        );
    }
}
