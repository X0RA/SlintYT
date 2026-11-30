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

#[derive(Default, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub show_shorts: bool,
    #[serde(default)]
    pub playback: crate::playback_settings::Preferences,
    #[serde(default)]
    pub bookmarks_enabled: bool,
    #[serde(default)]
    pub twitch_enabled: bool,
    /// `browser` was the sole field before saved profiles were introduced.
    #[serde(default, alias = "browser")]
    pub current_profile: Option<Selection>,
    #[serde(default)]
    pub profiles: Vec<SavedProfile>,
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

    pub fn save(&self, browser: &Selection) -> Result<()> {
        let _guard = SETTINGS_WRITE.lock().unwrap();
        let mut settings = self.load_settings()?;
        settings.remember(browser);
        self.write(&settings)
    }

    /// Updating display metadata must never change the active browser selection.
    pub fn save_account(&self, selection: &Selection, account: AccountProfile) -> Result<()> {
        let _guard = SETTINGS_WRITE.lock().unwrap();
        let mut settings = self.load_settings()?;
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
        let _guard = SETTINGS_WRITE.lock().unwrap();
        let mut settings = self.load_settings()?;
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
        let _guard = SETTINGS_WRITE.lock().unwrap();
        let mut settings = self.load_settings()?;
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
        let _guard = SETTINGS_WRITE.lock().unwrap();
        let mut settings = self.load_settings()?;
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
        let _guard = SETTINGS_WRITE.lock().unwrap();
        let mut settings = self.load_settings()?;
        settings.bookmarks_enabled = enabled;
        self.write(&settings)
    }

    pub fn save_twitch_enabled(&self, enabled: bool) -> Result<()> {
        let _guard = SETTINGS_WRITE.lock().unwrap();
        let mut settings = self.load_settings()?;
        settings.twitch_enabled = enabled;
        self.write(&settings)
    }

    pub fn save_show_shorts(&self, show: bool) -> Result<()> {
        let _lock = SETTINGS_WRITE.lock().unwrap();
        let mut settings = self.load_settings()?;
        settings.show_shorts = show;
        self.write(&settings)
    }

    pub fn save_playback(&self, playback: &crate::playback_settings::Preferences) -> Result<()> {
        let _guard = SETTINGS_WRITE.lock().unwrap();
        let mut settings = self.load_settings()?;
        settings.playback = playback.clone();
        settings.playback.normalize();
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
}
