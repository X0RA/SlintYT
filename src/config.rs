use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
};

use anyhow::{Context, Result};
use directories::BaseDirs;
use serde::{Deserialize, Serialize};

use crate::browser::Selection;

static SETTINGS_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountProfile {
    pub name: String,
    pub avatar: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SavedProfile {
    #[serde(flatten)]
    pub selection: Selection,
    #[serde(default)]
    pub youtube: AccountProfile,
    /// Optional name given to pasted cookies, shown in place of the browser label.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

impl SavedProfile {
    pub fn label(&self) -> String {
        if self.name.is_empty() {
            self.selection.label()
        } else {
            format!("{} · {}", self.selection.label(), self.name)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SegmentAction {
    Off,
    Highlight,
    ManualSkip,
    AutoSkip,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SponsorBlockSettings {
    pub enabled: bool,
    pub sponsor: SegmentAction,
    pub selfpromo: SegmentAction,
    pub interaction: SegmentAction,
    pub intro: SegmentAction,
    pub outro: SegmentAction,
    pub preview: SegmentAction,
    pub filler: SegmentAction,
    pub music_offtopic: SegmentAction,
}

impl Default for SponsorBlockSettings {
    fn default() -> Self {
        use SegmentAction::*;
        Self {
            enabled: false,
            sponsor: AutoSkip,
            selfpromo: ManualSkip,
            interaction: ManualSkip,
            intro: ManualSkip,
            outro: ManualSkip,
            preview: Off,
            filler: Off,
            music_offtopic: Off,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedChannel {
    pub id: String,
    pub name: String,
}

#[derive(Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub sponsorblock: SponsorBlockSettings,
    #[serde(default)]
    pub show_shorts: bool,
    #[serde(default)]
    pub playback: crate::playback_settings::Preferences,
    #[serde(default)]
    pub bookmarks_enabled: bool,
    #[serde(default)]
    pub twitch_enabled: bool,
    #[serde(default = "default_true")]
    pub twitch_third_party_emotes: bool,
    #[serde(default)]
    pub blocked_channels: Vec<BlockedChannel>,
    #[serde(default)]
    pub blocked_keywords: Vec<String>,
    /// `browser` was the sole field before saved profiles were introduced.
    #[serde(default, alias = "browser")]
    pub current_profile: Option<Selection>,
    #[serde(default)]
    pub profiles: Vec<SavedProfile>,
    #[serde(default)]
    pub engine: EngineSettings,
    #[serde(default)]
    pub interface: InterfaceSettings,
    #[serde(default)]
    pub watch: WatchSettings,
    #[serde(default)]
    pub feed: FeedSettings,
    #[serde(default)]
    pub account: AccountSettings,
}

/// mpv's `hwdec` choices, in the order Settings → Video engine lists them.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Hwdec {
    #[default]
    AutoSafe,
    Vaapi,
    Nvdec,
    Vulkan,
    No,
}
pub const HWDECS: [Hwdec; 5] = [
    Hwdec::AutoSafe,
    Hwdec::Vaapi,
    Hwdec::Nvdec,
    Hwdec::Vulkan,
    Hwdec::No,
];

impl Hwdec {
    pub fn mpv(self) -> &'static str {
        match self {
            Self::AutoSafe => "auto-safe",
            Self::Vaapi => "vaapi",
            Self::Nvdec => "nvdec",
            Self::Vulkan => "vulkan",
            Self::No => "no",
        }
    }
}

/// Stream buffer sizes in MB, in Settings order.
pub const BUFFERS_MB: [u32; 3] = [150, 50, 500];

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogLevel {
    #[default]
    Warn,
    Error,
    Info,
    Debug,
}
pub const LOG_LEVELS: [LogLevel; 4] = [
    LogLevel::Warn,
    LogLevel::Error,
    LogLevel::Info,
    LogLevel::Debug,
];

impl LogLevel {
    pub fn mpv(self) -> &'static str {
        match self {
            Self::Warn => "warn",
            Self::Error => "error",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineSettings {
    pub hwdec: Hwdec,
    pub buffer_mb: u32,
    pub load_mpv_conf: bool,
    pub extra_mpv_options: String,
    pub log_level: LogLevel,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            hwdec: Hwdec::AutoSafe,
            buffer_mb: BUFFERS_MB[0],
            load_mpv_conf: false,
            extra_mpv_options: String::new(),
            log_level: LogLevel::Warn,
        }
    }
}

/// Options SlintYT relies on, which extra options may never override.
const RESERVED_MPV_OPTIONS: [&str; 4] = ["vo", "ytdl", "terminal", "load-scripts"];

impl EngineSettings {
    pub fn normalize(&mut self) {
        if !BUFFERS_MB.contains(&self.buffer_mb) {
            self.buffer_mb = BUFFERS_MB[0];
        }
        self.extra_mpv_options = self.extra_mpv_options.chars().take(2000).collect();
    }

    /// Parses extra options as shell-quoted `key=value` pairs. Malformed
    /// pairs and options SlintYT depends on are skipped.
    pub fn extra_options(&self) -> Vec<(String, String)> {
        let Some(words) = shlex::split(&self.extra_mpv_options) else {
            return Vec::new();
        };
        words
            .into_iter()
            .filter_map(|word| {
                let word = word.strip_prefix("--").unwrap_or(&word).to_owned();
                let (key, value) = word.split_once('=')?;
                let key = key.trim();
                let valid = !key.is_empty()
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'/');
                (valid && !RESERVED_MPV_OPTIONS.contains(&key))
                    .then(|| (key.to_owned(), value.to_owned()))
            })
            .collect()
    }
}

pub const SCALES: [Option<f32>; 5] = [None, Some(1.0), Some(1.25), Some(1.5), Some(2.0)];
pub const CONTROLS_HIDE: [Option<u32>; 4] = [Some(3000), Some(2000), Some(5000), None];
pub const ACCENTS: [&str; 5] = ["#ff5a3c", "#3b82f6", "#8b5cf6", "#10b981", "#f43f5e"];

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}
pub const THEME_MODES: [ThemeMode; 3] = [ThemeMode::Dark, ThemeMode::Light, ThemeMode::System];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InterfaceSettings {
    pub scale_override: Option<f32>,
    pub controls_hide_ms: Option<u32>,
    pub theme_mode: ThemeMode,
    pub accent_index: usize,
}

impl Default for InterfaceSettings {
    fn default() -> Self {
        Self {
            scale_override: None,
            controls_hide_ms: Some(3000),
            theme_mode: ThemeMode::Dark,
            accent_index: 0,
        }
    }
}

impl InterfaceSettings {
    pub fn normalize(&mut self) {
        if !SCALES.contains(&self.scale_override) {
            self.scale_override = None;
        }
        if !CONTROLS_HIDE.contains(&self.controls_hide_ms) {
            self.controls_hide_ms = Some(3000);
        }
        if self.accent_index >= ACCENTS.len() {
            self.accent_index = 0;
        }
    }
}

pub const WATCHED_THRESHOLDS: [u8; 4] = [90, 50, 75, 100];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchSettings {
    pub watched_threshold: u8,
    pub sync_progress: bool,
    pub hide_watched: bool,
}

impl Default for WatchSettings {
    fn default() -> Self {
        Self {
            watched_threshold: 90,
            sync_progress: true,
            hide_watched: false,
        }
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedSettings {
    pub hide_live_and_premieres: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountSettings {
    pub refresh_on_launch: bool,
}

impl Default for AccountSettings {
    fn default() -> Self {
        Self {
            refresh_on_launch: true,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            sponsorblock: SponsorBlockSettings::default(),
            show_shorts: false,
            playback: crate::playback_settings::Preferences::default(),
            engine: EngineSettings::default(),
            interface: InterfaceSettings::default(),
            watch: WatchSettings::default(),
            feed: FeedSettings::default(),
            account: AccountSettings::default(),
            bookmarks_enabled: false,
            twitch_enabled: false,
            twitch_third_party_emotes: true,
            blocked_channels: Vec::new(),
            blocked_keywords: Vec::new(),
            current_profile: None,
            profiles: Vec::new(),
        }
    }
}

impl Settings {
    fn remember(&mut self, selection: &Selection) {
        if let Some(profile) = self.profiles.iter_mut().find(|p| {
            p.selection.browser == selection.browser && p.selection.profile == selection.profile
        }) {
            profile.selection = selection.clone();
        } else {
            self.profiles.push(SavedProfile {
                selection: selection.clone(),
                youtube: AccountProfile::default(),
                name: String::new(),
            });
        }
        self.current_profile = Some(selection.clone());
    }
}

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new() -> Result<Self> {
        let dirs = BaseDirs::new().context("Could not locate your config folder.")?;
        Ok(Self {
            root: dirs.config_dir().join("slintyt"),
        })
    }

    pub fn load(&self) -> Result<Option<Selection>> {
        Ok(self.load_settings()?.current_profile)
    }

    pub fn directory(&self) -> &std::path::Path {
        &self.root
    }

    pub fn load_settings(&self) -> Result<Settings> {
        let path = self.root.join("settings.json");
        match fs::read(path) {
            Ok(data) => {
                let mut settings: Settings = serde_json::from_slice(&data).context(
                    "Saved browser settings are invalid. Please choose your browser again.",
                )?;
                settings.playback.normalize();
                settings.engine.normalize();
                settings.interface.normalize();
                if !WATCHED_THRESHOLDS.contains(&settings.watch.watched_threshold) {
                    settings.watch.watched_threshold = WatchSettings::default().watched_threshold;
                }
                if let Some(current) = settings.current_profile.clone()
                    && !settings.profiles.iter().any(|p| p.selection == current)
                {
                    settings.remember(&current);
                }
                Ok(settings)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => Err(e).context("Could not read the saved browser selection."),
        }
    }

    /// Loads settings for a write operation. If `settings.json` exists but is
    /// corrupt, backs it up once and starts from defaults so the user can recover
    /// by choosing a browser again instead of being permanently locked out.
    fn load_settings_for_save(&self) -> Result<Settings> {
        match self.load_settings() {
            Ok(settings) => Ok(settings),
            Err(err) if err.chain().any(|cause| cause.is::<serde_json::Error>()) => {
                let path = self.root.join("settings.json");
                let backup = self.root.join("settings.json.corrupt");
                if !backup.exists() {
                    fs::copy(&path, &backup)
                        .context("Could not back up the unreadable settings file.")?;
                }
                Ok(Settings::default())
            }
            Err(err) => Err(err),
        }
    }

    pub fn save(&self, browser: &Selection) -> Result<()> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        settings.remember(browser);
        self.write(&settings)
    }

    /// Updating display metadata must never change the active browser selection.
    pub fn save_account(&self, selection: &Selection, account: AccountProfile) -> Result<()> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        if let Some(profile) = settings
            .profiles
            .iter_mut()
            .find(|p| &p.selection == selection)
        {
            profile.youtube = account;
            self.write(&settings)?;
        }
        Ok(())
    }

    /// Remembers a pasted-cookie profile as current, with its optional name.
    pub fn save_named(&self, selection: &Selection, name: &str) -> Result<()> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        settings.remember(selection);
        if let Some(profile) = settings
            .profiles
            .iter_mut()
            .find(|p| &p.selection == selection)
        {
            profile.name = name.trim().into();
        }
        self.write(&settings)
    }

    /// Forgets a saved profile. Returns whether it was the current one.
    pub fn remove_profile(&self, selection: &Selection) -> Result<bool> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        settings.profiles.retain(|p| &p.selection != selection);
        let current = settings.current_profile.as_ref() == Some(selection);
        if current {
            settings.current_profile = None;
        }
        self.write(&settings)?;
        Ok(current)
    }

    /// Swaps in new cookies for a saved profile, keeping its name, account
    /// and position, and makes it current.
    pub fn replace_selection(&self, old: &Selection, new: &Selection) -> Result<()> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        let profile = settings
            .profiles
            .iter_mut()
            .find(|p| &p.selection == old)
            .context("This profile is no longer saved.")?;
        profile.selection = new.clone();
        settings.current_profile = Some(new.clone());
        self.write(&settings)
    }

    pub fn save_bookmarks_enabled(&self, enabled: bool) -> Result<()> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        settings.bookmarks_enabled = enabled;
        self.write(&settings)
    }

    pub fn save_twitch_enabled(&self, enabled: bool) -> Result<()> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        settings.twitch_enabled = enabled;
        self.write(&settings)
    }

    pub fn save_sponsorblock(&self, preferences: &SponsorBlockSettings) -> Result<()> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        settings.sponsorblock = preferences.clone();
        self.write(&settings)
    }

    pub fn save_twitch_third_party_emotes(&self, enabled: bool) -> Result<()> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        settings.twitch_third_party_emotes = enabled;
        self.write(&settings)
    }

    pub fn save_show_shorts(&self, show: bool) -> Result<()> {
        let _lock = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        settings.show_shorts = show;
        self.write(&settings)
    }

    pub fn save_playback(&self, playback: &crate::playback_settings::Preferences) -> Result<()> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        settings.playback = playback.clone();
        settings.playback.normalize();
        self.write(&settings)
    }

    pub fn add_blocked_channel(&self, channel: BlockedChannel) -> Result<Vec<BlockedChannel>> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        if !channel.id.is_empty() && !settings.blocked_channels.iter().any(|c| c.id == channel.id) {
            settings.blocked_channels.push(channel);
            self.write(&settings)?;
        }
        Ok(settings.blocked_channels)
    }

    pub fn remove_blocked_channel(&self, id: &str) -> Result<Vec<BlockedChannel>> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        settings.blocked_channels.retain(|c| c.id != id);
        self.write(&settings)?;
        Ok(settings.blocked_channels)
    }

    pub fn add_blocked_keyword(&self, keyword: &str) -> Result<Vec<String>> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let keyword = keyword.trim();
        let mut settings = self.load_settings_for_save()?;
        if !keyword.is_empty()
            && !settings
                .blocked_keywords
                .iter()
                .any(|k| k.eq_ignore_ascii_case(keyword))
        {
            settings.blocked_keywords.push(keyword.to_owned());
            self.write(&settings)?;
        }
        Ok(settings.blocked_keywords)
    }

    pub fn remove_blocked_keyword(&self, keyword: &str) -> Result<Vec<String>> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        settings
            .blocked_keywords
            .retain(|k| !k.eq_ignore_ascii_case(keyword));
        self.write(&settings)?;
        Ok(settings.blocked_keywords)
    }

    /// Reads, changes and saves the settings under the write lock, so
    /// concurrent saves of other fields are never lost.
    pub fn modify(&self, change: impl FnOnce(&mut Settings)) -> Result<()> {
        let _guard = SETTINGS_WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut settings = self.load_settings_for_save()?;
        change(&mut settings);
        settings.engine.normalize();
        settings.interface.normalize();
        self.write(&settings)
    }

    fn write(&self, settings: &Settings) -> Result<()> {
        fs::create_dir_all(&self.root).context("Could not create the SlintYT config folder.")?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let n = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temporary = self
            .root
            .join(format!("settings.{}.{n}.json.tmp", std::process::id()));
        let mut file = options
            .open(&temporary)
            .context("Could not save the browser selection.")?;
        let written = (|| -> Result<()> {
            file.write_all(&serde_json::to_vec_pretty(settings)?)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(error) = written {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        if let Err(error) = fs::rename(&temporary, self.root.join("settings.json")) {
            let _ = fs::remove_file(&temporary);
            return Err(error).context("Could not finish saving the browser selection.");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorts_preference_defaults_to_hidden_and_survives_other_writes() {
        let root = tempfile::tempdir().unwrap();
        let store = Store {
            root: root.path().into(),
        };
        assert!(!store.load_settings().unwrap().show_shorts);
        store.save_show_shorts(true).unwrap();
        store
            .save_playback(&crate::playback_settings::Preferences::default())
            .unwrap();
        assert!(store.load_settings().unwrap().show_shorts);
        store.save_show_shorts(false).unwrap();
        assert!(!store.load_settings().unwrap().show_shorts);
    }

    #[test]
    fn twitch_third_party_emotes_defaults_true_and_round_trips() {
        let root = tempfile::tempdir().unwrap();
        let store = Store {
            root: root.path().into(),
        };
        assert!(store.load_settings().unwrap().twitch_third_party_emotes);
        fs::write(
            store.root.join("settings.json"),
            "{\"twitch_enabled\":true}",
        )
        .unwrap();
        assert!(store.load_settings().unwrap().twitch_third_party_emotes);
        store.save_twitch_third_party_emotes(false).unwrap();
        assert!(!store.load_settings().unwrap().twitch_third_party_emotes);
        store.save_twitch_third_party_emotes(true).unwrap();
        assert!(store.load_settings().unwrap().twitch_third_party_emotes);
    }

    #[test]
    fn playback_defaults_migrate_and_preferences_survive_other_settings_writes() {
        use crate::playback_settings::{Codec, Preferences, PreviewQuality, Subtitles};
        let root = tempfile::tempdir().unwrap();
        let store = Store {
            root: root.path().into(),
        };
        fs::write(
            store.root.join("settings.json"),
            "{\"bookmarks_enabled\":true}",
        )
        .unwrap();
        assert_eq!(
            store.load_settings().unwrap().playback,
            Preferences::default()
        );
        let preferences = Preferences {
            max_height: None,
            codec: Codec::H264,
            speed: 1.5,
            subtitles: Subtitles::English,
            resume: false,
            autoplay: true,
            prefetch: true,
            previews: false,
            preview_quality: PreviewQuality::Low,
            twitch_preview_quality: crate::playback_settings::TwitchPreviewQuality::High,
            media_key_next: crate::playback_settings::MediaKeyNext::NextChapter,
        };
        store.save_playback(&preferences).unwrap();
        assert!(store.load_settings().unwrap().bookmarks_enabled);
        store
            .save(&Selection {
                browser: "firefox".into(),
                profile: root.path().join("profile"),
                keyring: None,
            })
            .unwrap();
        store.save_bookmarks_enabled(false).unwrap();
        assert_eq!(store.load_settings().unwrap().playback, preferences);
        let invalid = Preferences {
            max_height: Some(9999),
            speed: -1.,
            ..preferences
        };
        store.save_playback(&invalid).unwrap();
        let saved = store.load_settings().unwrap();
        assert_eq!(saved.playback.max_height, Some(1080));
        assert_eq!(saved.playback.speed, 1.);
        assert_eq!(saved.profiles.len(), 1);
        assert!(!saved.playback.resume);
        assert!(saved.playback.autoplay);
    }

    #[test]
    fn account_metadata_survives_switches_without_changing_current_selection() {
        let root = tempfile::tempdir().unwrap();
        let store = Store {
            root: root.path().into(),
        };
        let a = Selection {
            browser: "chromium".into(),
            profile: root.path().join("Default"),
            keyring: None,
        };
        let b = Selection {
            profile: root.path().join("Profile 2"),
            ..a.clone()
        };
        store.save(&a).unwrap();
        store.save(&b).unwrap();
        let account = AccountProfile {
            name: "Example creator".into(),
            avatar: "https://yt3.ggpht.com/example".into(),
        };
        store.save_account(&a, account.clone()).unwrap();
        let settings = store.load_settings().unwrap();
        assert_eq!(settings.current_profile, Some(b.clone()));
        assert_eq!(settings.profiles[0].youtube, account);
        store.save(&a).unwrap();
        assert_eq!(store.load_settings().unwrap().profiles[0].youtube, account);
        assert_eq!(store.load().unwrap(), Some(a));
        // Delayed metadata is not authorization to add an unverified profile.
        let unknown = Selection {
            profile: root.path().join("Unknown"),
            ..b
        };
        store
            .save_account(&unknown, AccountProfile::default())
            .unwrap();
        assert_eq!(store.load_settings().unwrap().profiles.len(), 2);
    }

    #[test]
    fn legacy_selection_is_preserved_and_successful_profiles_are_deduplicated() {
        let root = tempfile::tempdir().unwrap();
        let store = Store {
            root: root.path().into(),
        };
        let first = Selection {
            browser: "firefox".into(),
            profile: root.path().join("personal"),
            keyring: None,
        };
        fs::write(
            store.root.join("settings.json"),
            serde_json::to_vec(&serde_json::json!({"browser": first})).unwrap(),
        )
        .unwrap();
        assert_eq!(store.load().unwrap(), Some(first.clone()));
        assert_eq!(store.load_settings().unwrap().profiles[0].selection, first);
        let second = Selection {
            profile: root.path().join("work"),
            ..first.clone()
        };
        store.save(&second).unwrap();
        let updated = Selection {
            keyring: Some("GNOMEKEYRING".into()),
            ..first.clone()
        };
        store.save(&updated).unwrap();
        store.save(&updated).unwrap();
        let settings = store.load_settings().unwrap();
        assert_eq!(settings.current_profile, Some(updated.clone()));
        assert_eq!(
            settings
                .profiles
                .iter()
                .map(|p| &p.selection)
                .collect::<Vec<_>>(),
            vec![&updated, &second]
        );
        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(store.root.join("settings.json")).unwrap()).unwrap();
        assert!(raw.get("browser").is_none());
        assert!(raw.get("current_profile").is_some());
    }

    #[test]
    fn settings_round_trip_and_corrupt_file_error() {
        let root = tempfile::tempdir().unwrap();
        let store = Store {
            root: root.path().join("slintyt"),
        };
        assert!(store.load().unwrap().is_none());
        let selection = Selection {
            browser: "firefox".into(),
            profile: root.path().join("Personal profile"),
            keyring: Some("GNOMEKEYRING".into()),
        };
        store.save(&selection).unwrap();
        assert_eq!(store.load().unwrap(), Some(selection));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(store.root.join("settings.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        fs::write(store.root.join("settings.json"), "broken").unwrap();
        assert!(store.load().is_err());
    }

    #[test]
    fn profiles_can_be_named_replaced_and_removed() {
        let root = tempfile::tempdir().unwrap();
        let store = Store {
            root: root.path().into(),
        };
        let browser = Selection {
            browser: "firefox".into(),
            profile: root.path().join("personal"),
            keyring: None,
        };
        let pasted = Selection::pasted_file(root.path().join("cookies/a.bin"));
        store.save(&browser).unwrap();
        store.save_named(&pasted, "  Work  ").unwrap();
        let account = AccountProfile {
            name: "Work channel".into(),
            avatar: String::new(),
        };
        store.save_account(&pasted, account.clone()).unwrap();
        let settings = store.load_settings().unwrap();
        assert_eq!(settings.profiles[1].name, "Work");
        assert_eq!(settings.profiles[1].label(), "Pasted cookies · Work");
        assert_eq!(settings.profiles[0].label(), browser.label());

        let replaced = Selection::pasted_file(root.path().join("cookies/b.bin"));
        store.save(&browser).unwrap();
        store.replace_selection(&pasted, &replaced).unwrap();
        let settings = store.load_settings().unwrap();
        assert_eq!(settings.current_profile, Some(replaced.clone()));
        assert_eq!(settings.profiles[1].selection, replaced);
        assert_eq!(settings.profiles[1].name, "Work");
        assert_eq!(settings.profiles[1].youtube, account);
        assert!(store.replace_selection(&pasted, &replaced).is_err());

        // Removing another profile keeps the current one.
        assert!(!store.remove_profile(&browser).unwrap());
        let settings = store.load_settings().unwrap();
        assert_eq!(settings.profiles.len(), 1);
        assert_eq!(settings.current_profile, Some(replaced.clone()));
        // Removing the current one clears it.
        assert!(store.remove_profile(&replaced).unwrap());
        let settings = store.load_settings().unwrap();
        assert!(settings.profiles.is_empty());
        assert_eq!(settings.current_profile, None);
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn blocklist_channels_and_keywords_round_trip_and_deduplicate() {
        let root = tempfile::tempdir().unwrap();
        let store = Store {
            root: root.path().into(),
        };
        let ch = BlockedChannel {
            id: "UCabc123".into(),
            name: "Noisy Channel".into(),
        };
        assert_eq!(
            store.add_blocked_channel(ch.clone()).unwrap(),
            vec![ch.clone()]
        );
        assert_eq!(store.add_blocked_channel(ch.clone()).unwrap().len(), 1);
        assert_eq!(
            store.add_blocked_keyword("  Spoiler ").unwrap(),
            vec!["Spoiler".to_string()]
        );
        assert_eq!(store.add_blocked_keyword("spoiler").unwrap().len(), 1);

        let loaded = store.load_settings().unwrap();
        assert_eq!(loaded.blocked_channels, vec![ch]);
        assert_eq!(loaded.blocked_keywords, vec!["Spoiler".to_string()]);

        assert!(store.remove_blocked_channel("UCabc123").unwrap().is_empty());
        assert!(store.remove_blocked_keyword("SPOILER").unwrap().is_empty());
    }

    #[test]
    fn nested_settings_default_for_old_files_and_survive_other_writes() {
        let root = tempfile::tempdir().unwrap();
        let store = Store {
            root: root.path().into(),
        };
        fs::write(store.root.join("settings.json"), "{\"show_shorts\":true}").unwrap();
        let settings = store.load_settings().unwrap();
        assert_eq!(settings.engine, EngineSettings::default());
        assert_eq!(settings.interface, InterfaceSettings::default());
        assert_eq!(settings.watch, WatchSettings::default());
        assert!(settings.watch.sync_progress && !settings.watch.hide_watched);
        assert!(settings.account.refresh_on_launch);
        assert!(!settings.feed.hide_live_and_premieres);
        store
            .modify(|s| {
                s.engine.hwdec = Hwdec::Vaapi;
                s.engine.buffer_mb = 999;
                s.interface.scale_override = Some(1.5);
                s.interface.accent_index = 99;
                s.watch.watched_threshold = 75;
                s.feed.hide_live_and_premieres = true;
                s.account.refresh_on_launch = false;
            })
            .unwrap();
        store.save_show_shorts(false).unwrap();
        let saved = store.load_settings().unwrap();
        assert_eq!(saved.engine.hwdec, Hwdec::Vaapi);
        assert_eq!(saved.engine.buffer_mb, 150);
        assert_eq!(saved.interface.scale_override, Some(1.5));
        assert_eq!(saved.interface.accent_index, 0);
        assert_eq!(saved.watch.watched_threshold, 75);
        assert!(saved.feed.hide_live_and_premieres);
        assert!(!saved.account.refresh_on_launch);
        assert!(!saved.show_shorts);
    }

    #[test]
    fn extra_mpv_options_are_parsed_safely() {
        let engine = EngineSettings {
            extra_mpv_options:
                "--deband=yes vo=gpu 'sub-font=Noto Sans' broken ytdl=yes =x load-scripts=yes"
                    .into(),
            ..Default::default()
        };
        assert_eq!(
            engine.extra_options(),
            vec![
                ("deband".to_owned(), "yes".to_owned()),
                ("sub-font".to_owned(), "Noto Sans".to_owned()),
            ]
        );
        let unbalanced = EngineSettings {
            extra_mpv_options: "a=\"b".into(),
            ..Default::default()
        };
        assert!(unbalanced.extra_options().is_empty());
    }
}
