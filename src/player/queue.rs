//! A playlist/queue cursor refers to an entry, never to the first matching video ID.
use std::{cell::RefCell, collections::HashMap};

thread_local! {
    // Slint `Image` handles are !Send; keep queue thumbnails on the UI thread.
    static THUMBNAILS: RefCell<HashMap<String, slint::Image>> = RefCell::default();
}

#[derive(Clone, Default)]
pub(super) struct Entry {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub duration: String,
}

impl Entry {
    pub fn to_video_data(&self) -> crate::VideoData {
        let thumbnail = THUMBNAILS.with(|m| m.borrow().get(&self.id).cloned().unwrap_or_default());
        crate::VideoData {
            id: self.id.as_str().into(),
            title: self.title.as_str().into(),
            channel: self.channel.as_str().into(),
            duration: self.duration.as_str().into(),
            thumbnail,
            ..Default::default()
        }
    }
}

impl From<crate::VideoData> for Entry {
    fn from(row: crate::VideoData) -> Self {
        let id = row.id.to_string();
        if row.thumbnail.size().width > 0 {
            THUMBNAILS.with(|m| {
                let mut map = m.borrow_mut();
                if map.len() > 512 {
                    map.clear();
                }
                map.insert(id.clone(), row.thumbnail);
            });
        }
        Self {
            id,
            title: row.title.to_string(),
            channel: row.channel.to_string(),
            duration: row.duration.to_string(),
        }
    }
}

#[derive(Default)]
pub(super) struct Queue {
    pub entries: Vec<Entry>,
    pub waiting_for_page: bool,
    pub current: Option<usize>,
}

impl Queue {
    pub fn append_page(&mut self, rows: impl Iterator<Item = Entry>) {
        self.entries.extend(rows.skip(self.entries.len()));
    }

    pub fn next(&self, shuffle: bool, random: usize) -> Option<usize> {
        let current = self.current?;
        let count = self.entries.len();
        if current >= count {
            return None;
        }
        if shuffle && count > 1 {
            Some((current + 1 + random % (count - 1)) % count)
        } else {
            (current + 1 < count).then_some(current + 1)
        }
    }

    pub fn prev(&self) -> Option<usize> {
        let current = self.current?;
        (current > 0 && current <= self.entries.len()).then(|| current - 1)
    }

    /// Inserts right after the current item if playing, or starts at the new item if idle.
    /// Returns `Some(index)` when playback should start immediately on that entry.
    pub fn play_next(&mut self, entry: Entry) -> Option<usize> {
        if let Some(cur) = self.current
            && cur < self.entries.len()
        {
            self.entries.insert(cur + 1, entry);
            None
        } else {
            let idx = self.entries.len();
            self.entries.push(entry);
            self.current = Some(idx);
            Some(idx)
        }
    }

    /// Appends an entry to the end of the queue.
    pub fn enqueue(&mut self, entry: Entry) -> usize {
        let idx = self.entries.len();
        self.entries.push(entry);
        idx
    }

    /// Removes the entry at `index` while keeping `current` accurate.
    pub fn remove(&mut self, index: usize) -> Option<Entry> {
        if index >= self.entries.len() {
            return None;
        }
        let removed = self.entries.remove(index);
        if let Some(cur) = self.current {
            if index < cur {
                self.current = Some(cur - 1);
            } else if index == cur {
                self.current = if self.entries.is_empty() {
                    None
                } else {
                    Some(cur.min(self.entries.len() - 1))
                };
            }
        }
        Some(removed)
    }

    /// Moves an entry from `from` to `to` while keeping `current` pointing at the same item.
    pub fn move_item(&mut self, from: usize, to: usize) -> bool {
        if from >= self.entries.len() || to >= self.entries.len() || from == to {
            return false;
        }
        let item = self.entries.remove(from);
        self.entries.insert(to, item);
        if let Some(cur) = self.current {
            if cur == from {
                self.current = Some(to);
            } else if from < cur && cur <= to {
                self.current = Some(cur - 1);
            } else if to <= cur && cur < from {
                self.current = Some(cur + 1);
            }
        }
        true
    }

    /// Clears all upcoming entries after `current` (or all entries if idle).
    pub fn clear_upcoming(&mut self) {
        if let Some(cur) = self.current {
            if cur + 1 < self.entries.len() {
                self.entries.truncate(cur + 1);
            }
        } else {
            self.entries.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str) -> Entry {
        Entry {
            id: id.into(),
            title: format!("Title {id}"),
            channel: "Channel".into(),
            duration: "10:00".into(),
        }
    }

    #[test]
    fn repeated_videos_advance_through_each_entry_and_stop_at_the_end() {
        let mut queue = Queue {
            entries: ["a", "b", "a", "c"].into_iter().map(entry).collect(),
            current: Some(0),
            ..Default::default()
        };
        let mut played = vec![queue.entries[0].id.clone()];
        while let Some(next) = queue.next(false, 0) {
            played.push(queue.entries[next].id.clone());
            queue.current = Some(next);
        }
        assert_eq!(played, ["a", "b", "a", "c"]);
        queue.current = Some(2);
        assert_eq!(queue.next(false, 0), Some(3));
        queue.current = None;
        assert_eq!(queue.next(false, 0), None);
    }

    #[test]
    fn continuation_keeps_cursor_and_includes_repeated_ids() {
        let page = || ["a", "a", "b"].into_iter().map(entry);
        let mut queue = Queue {
            current: Some(0),
            ..Default::default()
        };
        queue.append_page(page().take(1));
        assert_eq!(queue.next(false, 0), None);
        queue.append_page(page());
        queue.append_page(page());
        assert_eq!(queue.entries.len(), 3);
        assert_eq!(queue.next(false, 0), Some(1));
        assert_eq!(queue.next(true, 1), Some(2));
    }

    #[test]
    fn shuffle_selects_other_entries_and_handles_empty_or_single_entry_queues() {
        let mut queue = Queue::default();
        assert_eq!(queue.next(true, usize::MAX), None);
        queue.entries.push(entry("a"));
        queue.current = Some(0);
        assert_eq!(queue.next(true, 0), None);
        queue.entries.push(entry("a"));
        assert_eq!(queue.next(true, usize::MAX), Some(1));
        queue.current = Some(1);
        assert_eq!(queue.next(true, usize::MAX), Some(0));
    }

    #[test]
    fn play_next_and_enqueue_insert_in_expected_positions() {
        let mut queue = Queue::default();
        assert_eq!(queue.play_next(entry("a")), Some(0));
        assert_eq!(queue.current, Some(0));
        assert_eq!(queue.enqueue(entry("c")), 1);
        assert_eq!(queue.play_next(entry("b")), None);
        let ids: Vec<_> = queue.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(queue.current, Some(0));
        assert_eq!(queue.prev(), None);
        queue.current = Some(1);
        assert_eq!(queue.prev(), Some(0));
    }

    #[test]
    fn remove_and_move_keep_current_cursor_accurate() {
        let mut queue = Queue {
            entries: ["a", "b", "c", "d"].into_iter().map(entry).collect(),
            current: Some(2), // "c"
            ..Default::default()
        };
        assert_eq!(queue.remove(0).unwrap().id, "a");
        assert_eq!(queue.current, Some(1)); // still "c"
        assert_eq!(queue.entries[queue.current.unwrap()].id, "c");

        assert!(queue.move_item(2, 0)); // move "d" before "b" -> ["d", "b", "c"]
        assert_eq!(queue.current, Some(2)); // still "c"
        assert_eq!(queue.entries[queue.current.unwrap()].id, "c");

        assert!(queue.move_item(2, 1)); // move "c" to index 1 -> ["d", "c", "b"]
        assert_eq!(queue.current, Some(1));
        assert_eq!(queue.entries[queue.current.unwrap()].id, "c");

        assert!(!queue.move_item(1, 1));
        assert!(!queue.move_item(0, 99));
        assert!(queue.remove(99).is_none());
    }

    #[test]
    fn clear_upcoming_keeps_current_and_earlier_entries() {
        let mut queue = Queue {
            entries: ["a", "b", "c", "d"].into_iter().map(entry).collect(),
            current: Some(1),
            ..Default::default()
        };
        queue.clear_upcoming();
        let ids: Vec<_> = queue.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(queue.current, Some(1));

        queue.current = None;
        queue.clear_upcoming();
        assert!(queue.entries.is_empty());
    }
}
