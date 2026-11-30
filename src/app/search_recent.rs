//! Persists recent YouTube searches and fetches debounced live search suggestions.
use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

const MAX_RECENT: usize = 15;

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct RecentSearches {
    pub queries: Vec<String>,
}

impl RecentSearches {
    pub fn load(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn add(&mut self, query: &str) {
        let query = query.trim();
        if query.is_empty() {
            return;
        }
        self.queries.retain(|q| !q.eq_ignore_ascii_case(query));
        self.queries.insert(0, query.to_owned());
        self.queries.truncate(MAX_RECENT);
    }

    pub fn remove(&mut self, query: &str) {
        self.queries.retain(|q| !q.eq_ignore_ascii_case(query));
    }

    pub fn clear(&mut self) {
        self.queries.clear();
    }

    pub fn matching(&self, prefix: &str) -> Vec<String> {
        let needle = prefix.trim().to_lowercase();
        if needle.is_empty() {
            return self.queries.clone();
        }
        self.queries
            .iter()
            .filter(|q| q.to_lowercase().contains(&needle))
            .cloned()
            .collect()
    }
}

pub fn default_path() -> Option<PathBuf> {
    Store::new()
        .ok()
        .map(|s| s.directory().join("youtube-recent.json"))
}

pub(super) struct SearchState {
    path: Option<PathBuf>,
    recent: Mutex<RecentSearches>,
    suggestion_gen: Arc<AtomicU64>,
}

impl SearchState {
    pub fn new() -> Arc<Self> {
        let path = default_path();
        let recent = path
            .as_deref()
            .map(RecentSearches::load)
            .unwrap_or_default();
        Arc::new(Self {
            path,
            recent: Mutex::new(recent),
            suggestion_gen: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn record(&self, app: &AppWindow, query: &str) {
        let matching = {
            let mut recent = self.recent.lock().unwrap();
            recent.add(query);
            if let Some(path) = &self.path {
                let _ = recent.save(path);
            }
            recent.matching(query)
        };
        publish_recent(app, matching);
    }

    pub fn refresh_matching(&self, app: &AppWindow, prefix: &str) -> Vec<String> {
        let matching = self.recent.lock().unwrap().matching(prefix);
        publish_recent(app, matching.clone());
        matching
    }

    pub fn remove(&self, app: &AppWindow, query: &str) {
        let prefix = app.global::<AppState>().get_search_text().to_string();
        let matching = {
            let mut recent = self.recent.lock().unwrap();
            recent.remove(query);
            if let Some(path) = &self.path {
                let _ = recent.save(path);
            }
            recent.matching(&prefix)
        };
        publish_recent(app, matching);
    }

    pub fn clear(&self, app: &AppWindow) {
        {
            let mut recent = self.recent.lock().unwrap();
            recent.clear();
            if let Some(path) = &self.path {
                let _ = recent.save(path);
            }
        }
        publish_recent(app, Vec::new());
    }
}

fn publish_recent(app: &AppWindow, items: Vec<String>) {
    let rows: Vec<slint::SharedString> = items.into_iter().map(Into::into).collect();
    app.global::<AppState>()
        .set_search_recent_items(ModelRc::new(VecModel::from(rows)));
}

pub(super) fn wire(
    app: &AppWindow,
    runtime: tokio::runtime::Handle,
    sessions: actions::SessionSlot,
) -> Arc<SearchState> {
    let search_state = SearchState::new();
    search_state.refresh_matching(app, "");
    let ui = app.global::<AppState>();

    let (weak, state, rt, slot) = (app.as_weak(), search_state.clone(), runtime, sessions);
    ui.on_search_input_changed(move |query| {
        let Some(app) = weak.upgrade() else { return };
        let query_str = query.to_string();
        let recents = state.refresh_matching(&app, &query_str);
        let generation = state.suggestion_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let trimmed = query_str.trim().to_owned();
        if trimmed.is_empty() {
            app.global::<AppState>()
                .set_search_suggestion_items(ModelRc::default());
            return;
        }
        let session = slot.read().unwrap().clone();
        let Some(session) = session else {
            app.global::<AppState>()
                .set_search_suggestion_items(ModelRc::default());
            return;
        };
        let weak = weak.clone();
        let generation_ref = state.suggestion_gen.clone();
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if generation_ref.load(Ordering::Acquire) != generation {
                return;
            }
            let result = tokio::time::timeout(
                Duration::from_secs(3),
                session.client().query().search_suggestion(&trimmed),
            )
            .await;
            if generation_ref.load(Ordering::Acquire) != generation {
                return;
            }
            if let Ok(Ok(suggestions)) = result {
                let filtered: Vec<slint::SharedString> = suggestions
                    .into_iter()
                    .filter(|s| !recents.iter().any(|r| r.eq_ignore_ascii_case(s)))
                    .take(8)
                    .map(Into::into)
                    .collect();
                update(&weak, move |app| {
                    if generation_ref.load(Ordering::Acquire) == generation {
                        app.global::<AppState>()
                            .set_search_suggestion_items(ModelRc::new(VecModel::from(filtered)));
                    }
                });
            }
        });
    });

    let (weak, state) = (app.as_weak(), search_state.clone());
    ui.on_search_recent_remove(move |query| {
        if let Some(app) = weak.upgrade() {
            state.remove(&app, query.as_str());
        }
    });

    let (weak, state) = (app.as_weak(), search_state.clone());
    ui.on_search_recent_clear(move || {
        if let Some(app) = weak.upgrade() {
            state.clear(&app);
        }
    });

    search_state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_searches_persist_dedup_limit_and_filter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("youtube-recent.json");

        let mut recent = RecentSearches::default();
        for i in 1..=18 {
            recent.add(&format!("query {i}"));
        }
        assert_eq!(recent.queries.len(), MAX_RECENT);
        assert_eq!(recent.queries[0], "query 18");
        assert_eq!(recent.queries[MAX_RECENT - 1], "query 4");

        // Dedup case-insensitively moves existing query to front.
        recent.add("  QUERY 10  ");
        assert_eq!(recent.queries.len(), MAX_RECENT);
        assert_eq!(recent.queries[0], "QUERY 10");

        recent.save(&path).unwrap();
        let mut loaded = RecentSearches::load(&path);
        assert_eq!(loaded, recent);

        assert_eq!(loaded.matching("query 10"), vec!["QUERY 10"]);
        loaded.remove("query 10");
        assert!(loaded.matching("query 10").is_empty());

        loaded.clear();
        assert!(loaded.queries.is_empty());
    }
}
