//! What the household streams in other apps (SVT Play, Netflix, …) on an Apple
//! TV. A helper (`helpers/appletv.py`) reports what is playing; a programme is
//! added once it has played for a few minutes. Optional: off unless
//! `appletv_helper` is configured.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A gap between reports longer than this counts as not watched.
const MAX_GAP_SECS: u64 = 90;
const KEEP: usize = 200;

/// One report of what the Apple TV is playing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NowPlaying {
    pub title: String,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub app_name: String,
    #[serde(default)]
    pub season: Option<u32>,
    #[serde(default)]
    pub episode: Option<u32>,
    #[serde(default)]
    pub position: Option<u64>,
    #[serde(default)]
    pub duration: Option<u64>,
    #[serde(default)]
    pub playing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    #[serde(flatten)]
    pub now: NowPlaying,
    /// Unix seconds.
    pub last_seen: u64,
}

#[derive(Debug, Default)]
pub struct Tracker {
    file: PathBuf,
    pub items: Vec<Item>,
    current: String,
    watched_secs: u64,
    last_report: u64,
}

fn key(title: &str) -> String {
    title.trim().to_lowercase()
}

impl Tracker {
    pub fn load(state_dir: &Path) -> Self {
        let file = state_dir.join("streaming.json");
        let items = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            file,
            items,
            ..Self::default()
        }
    }

    fn save(&self) {
        let written = serde_json::to_vec_pretty(&self.items)
            .ok()
            .map(|b| std::fs::write(&self.file, b));
        if let Some(Err(e)) = written {
            tracing::warn!("Could not save {}: {e}", self.file.display());
        }
    }

    /// Take in one report. A programme not on the list is added after `min_secs`
    /// of playing; one already on it is updated at once.
    pub fn report(&mut self, now: NowPlaying, at: u64, min_secs: u64) {
        let id = key(&now.title);
        if id.is_empty() {
            return;
        }
        let gap = at.saturating_sub(self.last_report);
        if id != self.current {
            self.current = id.clone();
            self.watched_secs = 0;
        } else if now.playing && gap <= MAX_GAP_SECS {
            self.watched_secs += gap;
        }
        self.last_report = at;
        let known = self.items.iter().position(|i| key(&i.now.title) == id);
        if !now.playing || (known.is_none() && self.watched_secs < min_secs) {
            return;
        }
        if let Some(i) = known {
            self.items.remove(i);
        }
        self.items.insert(0, Item { now, last_seen: at });
        self.items.truncate(KEEP);
        self.save();
    }

    pub fn find(&self, title: &str) -> Option<&Item> {
        self.items.iter().find(|i| key(&i.now.title) == key(title))
    }

    pub fn remove(&mut self, title: &str) {
        self.items.retain(|i| key(&i.now.title) != key(title));
        self.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playing(title: &str) -> NowPlaying {
        NowPlaying {
            title: title.into(),
            app: "se.svtplay".into(),
            playing: true,
            ..Default::default()
        }
    }

    #[test]
    fn added_after_enough_playing_then_kept_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = Tracker::load(dir.path());
        for at in (1000..=1270).step_by(30) {
            t.report(playing("Rapport"), at, 300);
        }
        assert!(t.items.is_empty());
        t.report(playing("Rapport"), 1300, 300);
        assert_eq!(t.items.len(), 1);
        assert_eq!(Tracker::load(dir.path()).items[0].now.title, "Rapport");
    }

    #[test]
    fn a_listed_programme_is_updated_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = Tracker::load(dir.path());
        for at in (0..=60).step_by(30) {
            t.report(playing("Vera"), at, 60);
        }
        t.report(playing("Bron"), 90, 0);
        let mut next = playing("Vera");
        next.episode = Some(2);
        t.report(next, 120, 60);
        assert_eq!(t.items[0].now.episode, Some(2));
        assert_eq!(t.items.len(), 2);
    }

    #[test]
    fn a_long_silence_or_a_pause_does_not_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = Tracker::load(dir.path());
        t.report(playing("Vera"), 1000, 60);
        t.report(playing("Vera"), 9000, 60);
        let mut paused = playing("Vera");
        paused.playing = false;
        t.report(paused, 9030, 60);
        assert!(t.items.is_empty());
    }
}
