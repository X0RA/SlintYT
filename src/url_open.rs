//! Recognises pasted YouTube and Twitch links, so the search bar and the
//! command line can open them directly instead of searching for the text.

use reqwest::Url;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// An 11 character video ID, an optional start in seconds and the
    /// playlist the link was opened from.
    YouTubeVideo {
        id: String,
        start: Option<u32>,
        list: Option<String>,
    },
    YouTubePlaylist(String),
    /// A `UC…` channel ID.
    YouTubeChannel(String),
    /// A channel known by its handle or a custom URL, which YouTube has to
    /// resolve first. Holds the normalised link.
    YouTubeChannelLookup(String),
    /// A past broadcast, highlight or upload, by its numeric ID.
    TwitchVideo {
        id: String,
        start: Option<u32>,
    },
    TwitchClip(String),
    /// A channel login, which also shows a live stream when there is one.
    TwitchChannel(String),
}

impl Target {
    pub fn is_twitch(&self) -> bool {
        matches!(
            self,
            Self::TwitchVideo { .. } | Self::TwitchClip(_) | Self::TwitchChannel(_)
        )
    }
}

/// Twitch paths that are pages of the site rather than channels.
const TWITCH_RESERVED: [&str; 24] = [
    "directory",
    "downloads",
    "settings",
    "search",
    "jobs",
    "p",
    "store",
    "turbo",
    "subscriptions",
    "inventory",
    "wallet",
    "drops",
    "friends",
    "messages",
    "login",
    "signup",
    "videos",
    "popout",
    "moderator",
    "prime",
    "bits",
    "partners",
    "following",
    "embed",
];

/// Returns what a pasted link points to, or None for anything that should
/// be searched as text.
pub fn parse(input: &str) -> Option<Target> {
    let input = input.trim();
    if input.is_empty() || input.len() > 2000 || input.chars().any(char::is_whitespace) {
        return None;
    }
    let url = if input.contains("://") {
        Url::parse(input).ok()?
    } else {
        // Without a scheme, only accept something that starts like a host.
        let host = input.split(['/', '?', '#']).next()?;
        if !host.contains('.') {
            return None;
        }
        Url::parse(&format!("https://{input}")).ok()?
    };
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    match host {
        "youtu.be" => youtu_be(&url),
        "youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtube-nocookie.com" => {
            youtube(&url)
        }
        "clips.twitch.tv" => {
            let slug = segments(&url).next()?;
            valid_slug(slug).then(|| Target::TwitchClip(slug.to_owned()))
        }
        "twitch.tv" | "m.twitch.tv" => twitch(&url),
        _ => None,
    }
}

fn segments(url: &Url) -> impl Iterator<Item = &str> {
    url.path_segments()
        .into_iter()
        .flatten()
        .filter(|segment| !segment.is_empty())
}

fn query<'a>(url: &'a Url, key: &str) -> Option<std::borrow::Cow<'a, str>> {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, value)| value)
}

/// The `t=` or `start=` parameter, also accepted in the fragment.
fn start(url: &Url) -> Option<u32> {
    query(url, "t")
        .or_else(|| query(url, "start"))
        .and_then(|value| timestamp(&value))
        .or_else(|| {
            url.fragment()
                .and_then(|fragment| fragment.strip_prefix("t="))
                .and_then(timestamp)
        })
        .filter(|seconds| *seconds > 0)
}

/// Reads `90`, `90s`, `1m30s` or `1h2m3s` as seconds.
pub fn timestamp(value: &str) -> Option<u32> {
    let value = value.trim();
    if value.is_empty() || value.len() > 16 {
        return None;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().ok();
    }
    let mut total: u32 = 0;
    let mut number = String::new();
    let mut last_unit = 0;
    for c in value.chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let (rank, factor) = match c.to_ascii_lowercase() {
            'h' => (1, 3600),
            'm' => (2, 60),
            's' => (3, 1),
            _ => return None,
        };
        // Units must be in h, m, s order, each with a number before it.
        if number.is_empty() || rank <= last_unit {
            return None;
        }
        last_unit = rank;
        total = total.checked_add(number.parse::<u32>().ok()?.checked_mul(factor)?)?;
        number.clear();
    }
    number.is_empty().then_some(total)
}

fn video(id: &str, url: &Url) -> Option<Target> {
    crate::player::resolve::valid_id(id).then(|| Target::YouTubeVideo {
        id: id.to_owned(),
        start: start(url),
        list: query(url, "list").and_then(|list| crate::youtube::playlist_id(&list).ok()),
    })
}

fn youtu_be(url: &Url) -> Option<Target> {
    video(segments(url).next()?, url)
}

fn youtube(url: &Url) -> Option<Target> {
    let mut parts = segments(url);
    let first = parts.next()?;
    match first {
        "watch" => match query(url, "v") {
            Some(id) => video(&id, url),
            None => playlist(url),
        },
        "shorts" | "live" | "embed" | "v" => video(parts.next()?, url),
        "playlist" => playlist(url),
        "channel" => {
            let id = parts.next()?;
            (id.starts_with("UC")
                && id.len() == 24
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
            .then(|| Target::YouTubeChannel(id.to_owned()))
        }
        "c" | "user" => {
            let name = parts.next()?;
            valid_name(name).then(|| {
                Target::YouTubeChannelLookup(format!("https://www.youtube.com/{first}/{name}"))
            })
        }
        handle if handle.starts_with('@') && valid_name(&handle[1..]) => Some(
            Target::YouTubeChannelLookup(format!("https://www.youtube.com/{handle}")),
        ),
        _ => None,
    }
}

fn playlist(url: &Url) -> Option<Target> {
    let list = query(url, "list")?;
    crate::youtube::playlist_id(&list)
        .ok()
        .map(Target::YouTubePlaylist)
}

fn twitch(url: &Url) -> Option<Target> {
    let mut parts = segments(url);
    let first = parts.next()?;
    if first == "videos" {
        let id = parts.next()?;
        return (!id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())).then(
            || Target::TwitchVideo {
                id: id.to_owned(),
                start: start(url),
            },
        );
    }
    let login = first.to_ascii_lowercase();
    if TWITCH_RESERVED.contains(&login.as_str()) || !valid_login(&login) {
        return None;
    }
    match (parts.next(), parts.next()) {
        (Some("clip"), Some(slug)) if valid_slug(slug) => Some(Target::TwitchClip(slug.to_owned())),
        (Some("clip"), _) => None,
        _ => Some(Target::TwitchChannel(login)),
    }
}

/// Twitch logins are 1 to 25 letters, digits or underscores.
fn valid_login(login: &str) -> bool {
    (1..=25).contains(&login.len())
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn valid_slug(slug: &str) -> bool {
    (1..=100).contains(&slug.len())
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// YouTube handles and custom URLs: letters, digits, `.`, `-` and `_`.
fn valid_name(name: &str) -> bool {
    (1..=100).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(id: &str, start: Option<u32>, list: Option<&str>) -> Option<Target> {
        Some(Target::YouTubeVideo {
            id: id.into(),
            start,
            list: list.map(Into::into),
        })
    }

    #[test]
    fn timestamps_accept_seconds_and_hms() {
        assert_eq!(timestamp("90"), Some(90));
        assert_eq!(timestamp("90s"), Some(90));
        assert_eq!(timestamp("1m30s"), Some(90));
        assert_eq!(timestamp("1h2m3s"), Some(3723));
        assert_eq!(timestamp("2h"), Some(7200));
        assert_eq!(timestamp("1H5M"), Some(3900));
        for bad in [
            "",
            "1x",
            "m30s",
            "30s1m",
            "1m1m",
            "1h2",
            "-5",
            "99999999999999999",
        ] {
            assert_eq!(timestamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn youtube_video_links_in_every_form() {
        let id = "dQw4w9WgXcQ";
        for link in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "youtube.com/watch?v=dQw4w9WgXcQ",
            "www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ",
            "youtu.be/dQw4w9WgXcQ?si=abc",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ?feature=share",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
            "  https://youtu.be/dQw4w9WgXcQ  ",
        ] {
            assert_eq!(parse(link), video(id, None, None), "{link}");
        }
        assert_eq!(
            parse("https://youtu.be/dQw4w9WgXcQ?t=90"),
            video(id, Some(90), None)
        );
        assert_eq!(
            parse("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=1m30s"),
            video(id, Some(90), None)
        );
        assert_eq!(
            parse("https://www.youtube.com/embed/dQw4w9WgXcQ?start=45"),
            video(id, Some(45), None)
        );
        assert_eq!(
            parse("https://www.youtube.com/watch?v=dQw4w9WgXcQ#t=1h2m3s"),
            video(id, Some(3723), None)
        );
        assert_eq!(
            parse("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLabc_123-x&index=2"),
            video(id, None, Some("PLabc_123-x"))
        );
        // A zero or broken timestamp just starts from the beginning.
        assert_eq!(
            parse("https://youtu.be/dQw4w9WgXcQ?t=0"),
            video(id, None, None)
        );
        assert_eq!(
            parse("https://youtu.be/dQw4w9WgXcQ?t=soon"),
            video(id, None, None)
        );
    }

    #[test]
    fn invalid_youtube_ids_are_not_links() {
        for link in [
            "https://www.youtube.com/watch?v=short",
            "https://youtu.be/dQw4w9WgXcQextra",
            "https://www.youtube.com/shorts/",
            "https://www.youtube.com/watch?v=dQw4w9WgX%21Q",
            "https://www.youtube.com/",
            "https://www.youtube.com/feed/subscriptions",
        ] {
            assert_eq!(parse(link), None, "{link}");
        }
    }

    #[test]
    fn youtube_playlists_and_channels() {
        assert_eq!(
            parse("https://www.youtube.com/playlist?list=PLabc_123-x"),
            Some(Target::YouTubePlaylist("PLabc_123-x".into()))
        );
        assert_eq!(
            parse("youtube.com/watch?list=PLabc"),
            Some(Target::YouTubePlaylist("PLabc".into()))
        );
        assert_eq!(
            parse("https://www.youtube.com/playlist?list=bad%20id"),
            None
        );
        assert_eq!(
            parse("https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw/videos"),
            Some(Target::YouTubeChannel("UCuAXFkgsw1L7xaCfnd5JJOw".into()))
        );
        assert_eq!(parse("https://www.youtube.com/channel/UCshort"), None);
        assert_eq!(
            parse("https://www.youtube.com/@Some.Creator_1/videos"),
            Some(Target::YouTubeChannelLookup(
                "https://www.youtube.com/@Some.Creator_1".into()
            ))
        );
        assert_eq!(
            parse("youtube.com/c/SomeName"),
            Some(Target::YouTubeChannelLookup(
                "https://www.youtube.com/c/SomeName".into()
            ))
        );
        assert_eq!(parse("https://www.youtube.com/@"), None);
    }

    #[test]
    fn twitch_videos_clips_and_channels() {
        assert_eq!(
            parse("https://www.twitch.tv/videos/2245678901"),
            Some(Target::TwitchVideo {
                id: "2245678901".into(),
                start: None
            })
        );
        assert_eq!(
            parse("twitch.tv/videos/2245678901?t=1h2m3s"),
            Some(Target::TwitchVideo {
                id: "2245678901".into(),
                start: Some(3723)
            })
        );
        assert_eq!(parse("https://www.twitch.tv/videos/abc"), None);
        assert_eq!(
            parse("https://clips.twitch.tv/FunnyClip-AbC_12"),
            Some(Target::TwitchClip("FunnyClip-AbC_12".into()))
        );
        assert_eq!(
            parse("https://www.twitch.tv/shroud/clip/FunnyClip-AbC_12?filter=clips"),
            Some(Target::TwitchClip("FunnyClip-AbC_12".into()))
        );
        assert_eq!(
            parse("https://www.twitch.tv/Shroud"),
            Some(Target::TwitchChannel("shroud".into()))
        );
        assert_eq!(
            parse("m.twitch.tv/some_streamer/videos?filter=archives"),
            Some(Target::TwitchChannel("some_streamer".into()))
        );
        for reserved in [
            "https://www.twitch.tv/directory/game/Chess",
            "https://www.twitch.tv/downloads",
            "https://www.twitch.tv/settings/profile",
            "https://www.twitch.tv/search?term=x",
            "https://www.twitch.tv/jobs",
            "https://www.twitch.tv/",
            "https://www.twitch.tv/bad-login",
        ] {
            assert_eq!(parse(reserved), None, "{reserved}");
        }
        assert!(parse("twitch.tv/shroud").unwrap().is_twitch());
    }

    #[test]
    fn plain_searches_and_other_sites_are_left_alone() {
        for text in [
            "",
            "rust tutorial",
            "dQw4w9WgXcQ",
            "shroud",
            "node.js",
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://notyoutube.com/watch?v=dQw4w9WgXcQ",
            "ftp://youtube.com/watch?v=dQw4w9WgXcQ",
            "javascript:alert(1)",
            "youtube.com/watch?v=dQw4w9WgXcQ and more",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
}
