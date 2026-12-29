use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::search::SearchResult;

/// Fraction of duration past which the saved resume HWM is cleared.
/// Above this threshold, we assume the user has effectively reached the end
/// (credits or otherwise) and they don't want to auto-resume there next play.
///
/// This is NOT a cleanup threshold — cast_health_monitor relies on the
/// Chromecast's own IDLE signal (real EOF) and the Reaper's duration-aware
/// grace period to tear streams down. Apr 19, 2026: raised from 0.92 after
/// Send Help (113 min) had its stream killed at 1:43:54 with 8:42 of climax
/// remaining. 92% was too early for modern films whose credits start at 96-99%.
pub const HWM_CLEAR_FRACTION: f64 = 0.96;

/// Absolute tail window: within this many seconds of the end, clear the HWM
/// too (covers short-form content where a percentage threshold lands only a
/// few seconds from EOF).
pub const HWM_CLEAR_TAIL_SECS: f64 = 300.0;

/// Fraction at which the RESUME POINT is discarded, as distinct from the fraction at
/// which a title counts as WATCHED.
///
/// These were one decision and should always have been two. Completion was evaluated as
/// a CONDITION on every position report, and each firing both recorded the watch and
/// deleted the resume point plus the Continue row — so during the whole last five minutes
/// of anything, pausing meant losing your place entirely (observed live on The Diplomat
/// S03E01, 2026-08-27: the branch fired every ~17s from 2200s of 2487s).
///
/// "You have effectively seen this" is generous by design and stays at
/// HWM_CLEAR_FRACTION / HWM_CLEAR_TAIL_SECS. "You are finished and want your place
/// forgotten" is a much stronger claim and needs to be nearly the actual end. Raising
/// this threshold moves in the SAME direction as the Apr 19 2026 Send Help incident,
/// which established 0.96 as a LOWER bound precisely because discarding a place too
/// early amputates the climax of a long film.
pub const PLACE_CLEAR_FRACTION: f64 = 0.995;
/// Or within this many seconds of the end — the credits-roll case.
pub const PLACE_CLEAR_TAIL_SECS: f64 = 30.0;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppState {
    /// Keys whose completion has already been recorded for the CURRENT watch, so the
    /// ledger write fires once per playback instead of on every position report. In
    /// memory only: it describes this playback, not durable state, and persisting it
    /// would suppress the mark on a later rewatch after a restart.
    #[serde(skip)]
    pub completion_latched: std::collections::HashSet<String>,
    pub current: Option<CurrentStream>,
    #[serde(default)]
    pub history: Vec<HistoryEntry>,
    #[serde(default)]
    pub preferences: Preferences,
    /// Apr 29, 2026: items queued to auto-fire when the current stream
    /// reaches natural EOF (HWM past HWM_CLEAR_FRACTION). FIFO. The
    /// cast_health_monitor pops the front entry after `do_cleanup` and
    /// spawns a self-call to `/play` with its fields.
    #[serde(default)]
    pub queue: Vec<QueuedItem>,
    /// Resume positions by IMDB ID (seconds). Used by Custom Cast Receiver.
    #[serde(default)]
    pub resume_positions: HashMap<String, f64>,
    /// Apr 30, 2026: source-file paths flagged as corrupt by
    /// `transcode::inspect_ffmpeg_log_for_corruption` (Hijack S02E05
    /// MeGusta-class incident). `do_cleanup` populates; Local Bypass
    /// skips matches that are in this set. Set, not Vec, so dedup is
    /// free and lookup is O(1).
    #[serde(default)]
    pub corrupt_files: std::collections::HashSet<String>,
    /// 2026-11-09: info hashes whose served file ffprobed as Dolby Vision with no
    /// ordinary picture underneath (profile 5). The release NAME cannot tell
    /// (`search::dolby_vision_without_fallback`'s doc), so once the bytes have said
    /// it, every later search marks that release before ranking. Lower-case hex.
    #[serde(default)]
    pub dolby_vision_p5_infohashes: std::collections::HashSet<String>,
    /// 2026-07-13: spela-native watch tracker (roadmap slice 2). Episodes/movies
    /// auto-marked "watched" when a play reaches completion (~HWM_CLEAR_FRACTION),
    /// keyed like `resume_positions`. Newest-first, deduped by key, capped. Feeds
    /// the recommender's seen-check + a future "watched / up-next" view.
    #[serde(default)]
    pub watched: Vec<WatchedEntry>,
    /// 2026-07-13 (slice 5): sessions DETECTED on a house Chromecast (incl.
    /// non-spela apps) that reached completion but are NOT yet confirmed as
    /// Fredrik's — other people in the household watch these TVs too. Surfaced on his next web-UI
    /// load; only a "Yes, I watched it" promotes one into `watched`. Deduped by
    /// key; newest-first; capped.
    #[serde(default)]
    pub pending_watched: Vec<PendingWatch>,
    /// Keys Fredrik answered "No (someone else)" to — so someone else's binge
    /// doesn't re-nag every poll. A genuinely new episode is a new key, so it
    /// still surfaces. Capped.
    #[serde(default)]
    pub dismissed_watched: std::collections::HashSet<String>,
    /// 2026-08-03 (slice 7 unified queue): plays in progress (started, not yet
    /// finished) → the queue's "Continue" section. Keyed like `resume_positions`;
    /// upserted in `save_position_smart`'s HWM branch (metadata from the live
    /// `CurrentStream`), cleared on completion / `reset_position`.
    #[serde(default)]
    pub in_progress: HashMap<String, InProgressEntry>,
}

/// A Chromecast-detected completion awaiting Fredrik's confirmation (slice 5).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingWatch {
    pub key: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode: Option<u32>,
    pub device: String,
    pub detected_at: DateTime<Utc>,
}

/// Apr 29, 2026: a queued play request for auto-firing when the current
/// stream reaches natural EOF. Subset of PlayRequest fields — sufficient
/// for `do_play` to reconstruct everything via last_search auto-fill OR
/// directly from the magnet + metadata captured here at queue-time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedItem {
    pub magnet: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imdb_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cast_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(default)]
    pub smooth: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurrentStream {
    pub magnet: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imdb_id: Option<String>,
    pub target: String,
    pub url: String,
    pub started_at: DateTime<Utc>,
    pub pid: u32,
    #[serde(default)]
    pub has_subtitles: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle_lang: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    /// Apr 28, 2026: TMDB poster URL (full, prefixed with image base) for
    /// the currently-playing show/movie. Plumbed through to `cast.rs`
    /// `CastMetadata` so the receiver renders the rich-UI player. Persists
    /// across server restarts so a recast (cast_health_monitor's auto-recover
    /// path) can re-issue LOAD with the same metadata. Optional + serde
    /// default for forward compat with state.json files written before this
    /// field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    /// The `-ss` seek offset passed to ffmpeg at transcode-start, in seconds
    /// of source-media timeline. Defaults to 0 for a normal play, becomes
    /// `N` when the user runs `spela play X --seek N` or when auto-resume
    /// picks up a saved baseline. Load-bearing for the smart resume feature:
    /// the Chromecast's `current_time` is relative to the transcoded stream
    /// (which starts at 0 no matter what `-ss` was), so to compute the
    /// absolute position in the source episode we need
    /// `absolute = chromecast_time + ss_offset`. Added Apr 15, 2026 to
    /// complete the "resume from where I stopped" feature for the Default
    /// Media Receiver path.
    #[serde(default)]
    pub ss_offset: f64,
    #[serde(default)]
    pub smooth: bool,
    #[serde(default)]
    pub prepared_hls: bool,
    /// May 13, 2026 (v3.5.0 HLS cache): the cache key for this play, computed
    /// at `do_play` start time from `imdb_id + season + episode + subtitle_lang
    /// + has_intro`. Present when caching is enabled AND the play has enough
    /// metadata to identify the episode (raw-magnet plays leave this `None`).
    ///
    /// Two purposes:
    ///   1. **Cache-fill on cleanup**: `do_cleanup` reads this back from
    ///      `current` to know where to rename `transcoded_hls/` when
    ///      `ss_offset == 0.0` and ffmpeg completed naturally (manifest has
    ///      `#EXT-X-ENDLIST`).
    ///   2. **Cache-hit observability**: `spela status` reflects whether the
    ///      active play is hitting the cache (`cache_key` set + ffmpeg_alive
    ///      false) vs miss (`cache_key` set + ffmpeg_alive true) vs disabled
    ///      / un-cachable (`cache_key` None).
    #[serde(default)]
    pub cache_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub title: String,
    pub watched_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imdb_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// A completed play in the spela-native watch-ledger (roadmap slice 2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchedEntry {
    /// Same key as `resume_positions` (imdb+SxxExx suffix, or slug) — the
    /// dedup + "have I seen this?" identity.
    pub key: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imdb_id: Option<String>,
    pub watched_at: DateTime<Utc>,
    /// True for baseline entries written by the following.json→ledger migration
    /// (a pre-spela TVTime high-water mark), not a real spela completion. Kept out
    /// of "recently watched"-style displays; still counts for progress + seen-check.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seed: bool,
    /// How it landed: `1` loved · `0` fine · `-1` no. `None` = unrated, which is the
    /// honest default and must stay distinguishable from "fine" — an unrated entry is
    /// a title nobody has judged, not a lukewarm one. Deliberately three states rather
    /// than stars: the question the shelf actually asks is "would I put this on again",
    /// and one tap answers it. Positive ratings curate the Rewatch shelf; negative ones
    /// are the more valuable recommender signal (a lane to stop suggesting).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<i8>,
}

/// A play in progress (started, not finished) — the "Continue" surface of the
/// unified queue (roadmap slice 7). Keyed like `resume_positions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InProgressEntry {
    pub key: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imdb_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode: Option<u32>,
    /// Furthest-watched position (seconds) — the resume HWM.
    pub position: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preferences {
    #[serde(default = "default_target")]
    pub default_target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chromecast_name: Option<String>,
    #[serde(default = "default_quality")]
    pub preferred_quality: String,
}

fn default_target() -> String {
    "chromecast".into()
}
fn default_quality() -> String {
    "1080p".into()
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            default_target: default_target(),
            chromecast_name: None,
            preferred_quality: default_quality(),
        }
    }
}

/// Does this ledger row belong to the show? By IMDb id when both sides carry one,
/// else by cleaned title. `title` may name an episode.
fn ledger_row_is_show(w: &WatchedEntry, imdb_id: Option<&str>, title: &str) -> bool {
    match (
        imdb_id.filter(|s| !s.is_empty()),
        w.imdb_id.as_deref().filter(|s| !s.is_empty()),
    ) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => {
            let row = w
                .show
                .clone()
                .unwrap_or_else(|| crate::search::clean_title_for_tmdb(&w.title));
            crate::following::clean_title(&row)
                == crate::following::clean_title(&crate::search::clean_title_for_tmdb(title))
        }
    }
}

/// The (season, episode) a ledger row names; `None` for a film or a whole-show mark.
fn ledger_episode(w: &WatchedEntry) -> Option<(u32, u32)> {
    match crate::search::parse_episode_markers(&w.title) {
        (_, Some(s), Some(e)) => Some((s, e)),
        _ => None,
    }
}

impl AppState {
    pub fn load(state_dir: &PathBuf) -> Self {
        let path = state_dir.join("state.json");
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, state_dir: &PathBuf) -> Result<()> {
        std::fs::create_dir_all(state_dir)?;
        let path = state_dir.join("state.json");
        std::fs::write(path, serde_json::to_string_pretty(self)?)?;
        Ok(())
    }

    /// Save last search results to a separate file for play-by-id.
    pub fn save_last_search(state_dir: &Path, result: &SearchResult) {
        let path = state_dir.join("last_search.json");
        let _ = serde_json::to_string_pretty(result).map(|s| std::fs::write(path, s));
    }

    /// Load last search results.
    pub fn load_last_search(state_dir: &Path) -> Option<SearchResult> {
        let path = state_dir.join("last_search.json");
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn stop_current(&mut self) {
        if let Some(current) = self.current.take() {
            self.history.insert(
                0,
                HistoryEntry {
                    title: current.title,
                    watched_at: Utc::now(),
                    show: current.show,
                    season: current.season,
                    episode: current.episode,
                    imdb_id: current.imdb_id,
                    target: Some(current.target),
                },
            );
            self.history.truncate(50);
        }
    }

    /// Update resume position for a movie/show using High-Water Mark logic.
    /// Returns (key, reset_or_saved).
    /// If duration is provided and t is near the end (>= HWM_CLEAR_FRACTION or within
    /// HWM_CLEAR_TAIL_SECS of the end), clears the saved position so next play starts
    /// fresh instead of auto-resuming from the credits.
    pub fn save_position_smart(
        &mut self,
        imdb_id: Option<String>,
        title: Option<String>,
        t: f64,
        duration: Option<f64>,
    ) -> (String, bool) {
        let key = match resume_position_key(imdb_id.as_deref(), title.as_deref()) {
            Some(k) => k,
            None => return ("unknown".into(), false),
        };

        // Metadata for the "Continue" queue row, pulled from the live stream.
        let (cur_show, cur_season, cur_episode, cur_poster) = match &self.current {
            Some(c) => (c.show.clone(), c.season, c.episode, c.poster_url.clone()),
            None => (None, None, None, None),
        };
        // Open-in-VLC plays are tracked via the watcher's POST /position and never
        // set `current`, so recover show + SxxExx from the title spela itself
        // encoded into it — making season/episode correct AT THE SOURCE for every
        // consumer (the Continue/New-Episodes fold, the row display, …).
        let (cur_show, cur_season, cur_episode) = if cur_season.is_none() {
            let (ps, s, e) = title
                .as_deref()
                .map(crate::search::parse_episode_markers)
                .unwrap_or_default();
            let show = cur_show.or_else(|| (s.is_some() && !ps.is_empty()).then_some(ps));
            (show, s, e)
        } else {
            (cur_show, cur_season, cur_episode)
        };

        // --- Completion Logic ---
        // Clear the HWM when the user has effectively watched to the end.
        if let Some(dur) = duration {
            let watched = t >= dur * HWM_CLEAR_FRACTION || t >= (dur - HWM_CLEAR_TAIL_SECS);
            if dur > 0.0 && watched {
                // Record the watch ONCE. This used to re-fire on every position report,
                // which re-inserted the ledger row at index 0 every ~17s (churning the
                // Rewatch shelf's newest-first order and resetting its timestamp) and
                // rewrote state on each tick.
                if self.completion_latched.insert(key.clone()) {
                    tracing::info!(
                        "Playback completion detected for '{}' at {}s (of {}s)",
                        key,
                        t,
                        dur
                    );
                    // Progress derives from the ledger now (the single source of truth),
                    // so recording the completion here is all that's needed — the
                    // followed-shows tracker recomputes `watched_through` from this write
                    // (see `derive_watched_through`). No separate follow-store update.
                    self.mark_watched(&key, imdb_id.clone(), title.clone());
                }
                // Discarding the resume point is a SEPARATE, stronger claim, and only
                // near the true end. Between the two thresholds the position keeps being
                // tracked below, so pausing minutes from the end no longer erases where
                // you were.
                if t >= dur * PLACE_CLEAR_FRACTION || t >= (dur - PLACE_CLEAR_TAIL_SECS) {
                    self.reset_position(imdb_id, title);
                    return (key, true);
                }
            } else if dur > 0.0 && t < dur * 0.5 {
                // Restarted from near the beginning — a genuine rewatch, so the next
                // completion should record again. Self-healing, so no play path has to
                // remember to reset this.
                self.completion_latched.remove(&key);
            }
        }

        let current = self.resume_positions.get(&key).copied().unwrap_or(0.0);

        // --- High-Water Mark Logic ---
        // Only update if we've moved further than before.
        if t > current {
            self.resume_positions.insert(key.clone(), t);
            self.in_progress.insert(
                key.clone(),
                InProgressEntry {
                    key: key.clone(),
                    title: title.clone().unwrap_or_default(),
                    show: cur_show,
                    imdb_id: imdb_id.clone(),
                    season: cur_season,
                    episode: cur_episode,
                    position: t,
                    duration,
                    poster_url: cur_poster,
                    updated_at: Utc::now(),
                },
            );
            (key, true)
        } else {
            (key, false)
        }
    }

    /// Load resume position by IMDb ID or Title.
    pub fn get_position(&self, imdb_id: Option<String>, title: Option<String>) -> f64 {
        if let Some(key) = resume_position_key(imdb_id.as_deref(), title.as_deref()) {
            return self.resume_positions.get(&key).copied().unwrap_or(0.0);
        }
        0.0
    }

    /// Force reset a resume position (bypasses High-Water Mark).
    pub fn reset_position(&mut self, imdb_id: Option<String>, title: Option<String>) -> String {
        let key = match resume_position_key(imdb_id.as_deref(), title.as_deref()) {
            Some(k) => k,
            None => return "unknown".into(),
        };
        self.resume_positions.remove(&key);
        self.in_progress.remove(&key);
        key
    }

    /// Dismiss a Continue-rail entry by its exact key (the SPA has it) — removes
    /// the in-progress row AND its resume high-water-mark. Returns whether it
    /// existed. Used by `POST /continue/remove` so a stray/mislabelled watch can
    /// be cleared from the UI (no manual state-file edit).
    pub fn remove_in_progress(&mut self, key: &str) -> bool {
        let had = self.in_progress.remove(key).is_some();
        self.resume_positions.remove(key);
        had
    }

    /// Record a completed play in the watch-ledger (dedup by key, newest-first,
    /// capped at 500). Called from `save_position_smart`'s completion branch, so
    /// it rides spela's existing "watched to the end" detection.
    pub fn mark_watched(&mut self, key: &str, imdb_id: Option<String>, title: Option<String>) {
        let title = title.unwrap_or_default();
        let show = if title.is_empty() {
            None
        } else {
            Some(crate::search::clean_title_for_tmdb(&title))
        };
        // Re-marking a title (a replay, a corrected mark) must PRESERVE its rating —
        // the row is replaced wholesale below, so carry the judgement across.
        let prior_rating = self
            .watched
            .iter()
            .find(|w| w.key == key)
            .and_then(|w| w.rating);
        self.watched.retain(|w| w.key != key);
        self.watched.insert(
            0,
            WatchedEntry {
                key: key.to_string(),
                title,
                show,
                imdb_id,
                watched_at: Utc::now(),
                seed: false,
                rating: prior_rating,
            },
        );
        self.watched.truncate(500);
    }

    /// Mark a title watched by (imdb_id, title) — builds the resume-position
    /// key itself (per-episode when the title carries SxxExx, else show/movie
    /// level). Used by the web-remote "Mark watched" button. Returns false only
    /// when neither imdb_id nor title is usable.
    pub fn mark_watched_auto(&mut self, imdb_id: Option<String>, title: String) -> bool {
        let Some(key) = resume_position_key(imdb_id.as_deref(), Some(&title)) else {
            return false;
        };
        self.mark_watched(&key, imdb_id, Some(title));
        true
    }

    /// Distinct episodes of a SERIES that must sit in the ledger before the
    /// To-Watch list treats the whole series as watched and hides it.
    ///
    /// Why a threshold at all (2026-08-25): the hide-check used to key on the show
    /// NAME alone, so a single sampled episode erased a 50-episode series from the
    /// to-watch list — four minutes of `Search Party S01E01` hid a 96% show he had
    /// never really started. Three is deliberately forgiving: a to-watch list is a
    /// list of CANDIDATES, so leaving a half-abandoned show visible costs one row,
    /// while hiding a barely-sampled one costs the whole recommendation.
    pub const SERIES_WATCHED_EPISODE_THRESHOLD: usize = 3;

    /// Lowercased show/film names the To-Watch list should hide as already-watched.
    ///
    /// Two ledger shapes, two rules:
    /// * an entry with NO `SxxExx` marker is a film, or an explicit whole-show
    ///   "mark watched" — one is enough, it states intent;
    /// * a `seed` entry is a migrated "watched through here" high-water mark, so it
    ///   also stands for the whole show even though it names one episode;
    /// * everything else is a per-episode completion, and a series hides only once
    ///   `SERIES_WATCHED_EPISODE_THRESHOLD` DISTINCT episodes have accumulated.
    pub fn hidden_watched_shows(&self) -> std::collections::HashSet<String> {
        let mut hidden: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut episodes: HashMap<String, std::collections::HashSet<String>> = HashMap::new();
        for w in &self.watched {
            let Some(show) = w.show.as_ref().map(|s| s.to_lowercase()) else {
                continue;
            };
            match extract_se_suffix(&w.title) {
                // A seeded baseline names one episode but means "everything up to
                // here" — treat it like a whole-show mark, not a single sample.
                Some(_) if w.seed => {
                    hidden.insert(show);
                }
                Some(se) => {
                    episodes.entry(show).or_default().insert(se);
                }
                None => {
                    hidden.insert(show);
                }
            }
        }
        for (show, seen) in episodes {
            if seen.len() >= Self::SERIES_WATCHED_EPISODE_THRESHOLD {
                hidden.insert(show);
            }
        }
        hidden
    }

    /// Rate a watched title: `1` loved · `0` fine · `-1` no · `None` clears.
    /// Matches the same way the seen-check does (cleaned title or show), so a rating
    /// given on a show row applies to the show, not to one episode. Returns how many
    /// ledger rows were touched.
    pub fn rate_watched(&mut self, title: &str, rating: Option<i8>) -> usize {
        let target = crate::search::clean_title_for_tmdb(title).to_lowercase();
        let mut n = 0;
        for w in self.watched.iter_mut() {
            let show = w.show.as_deref().map(|s| s.to_lowercase());
            let cleaned = crate::search::clean_title_for_tmdb(&w.title).to_lowercase();
            if show.as_deref() == Some(target.as_str()) || cleaned == target {
                w.rating = rating.filter(|r| (-1..=1).contains(r));
                n += 1;
            }
        }
        n
    }

    /// Undo a mark. A title naming an episode drops that episode alone; a bare show
    /// or film title drops every entry it has. Returns how many were removed.
    ///
    /// Cleaning strips the `SxxExx`, so before the episode branch existed, undoing
    /// "Ahsoka S01E04" would have erased every episode of the show.
    pub fn unmark_watched(&mut self, imdb_id: Option<&str>, title: &str) -> usize {
        let before = self.watched.len();
        if let (_, Some(s), Some(e)) = crate::search::parse_episode_markers(title) {
            self.watched.retain(|w| {
                !(ledger_row_is_show(w, imdb_id, title) && ledger_episode(w) == Some((s, e)))
            });
            return before - self.watched.len();
        }
        let target = crate::search::clean_title_for_tmdb(title).to_lowercase();
        self.watched.retain(|w| {
            let show = w.show.as_deref().map(|s| s.to_lowercase());
            let cleaned = crate::search::clean_title_for_tmdb(&w.title).to_lowercase();
            show.as_deref() != Some(target.as_str()) && cleaned != target
        });
        before - self.watched.len()
    }

    /// When the viewer last watched anything of this show: an episode finished or marked,
    /// or a play still under way. The baseline rows written at migration carry the day of
    /// the migration, not a viewing, so they do not count.
    pub fn last_watched_at(&self, imdb_id: Option<&str>, show: &str) -> Option<DateTime<Utc>> {
        let done = self
            .watched
            .iter()
            .filter(|w| !w.seed && ledger_row_is_show(w, imdb_id, show))
            .map(|w| w.watched_at);
        let clean =
            |t: &str| crate::following::clean_title(&crate::search::clean_title_for_tmdb(t));
        let under_way = self
            .in_progress
            .values()
            .filter(|e| {
                match (
                    imdb_id.filter(|s| !s.is_empty()),
                    e.imdb_id.as_deref().filter(|s| !s.is_empty()),
                ) {
                    (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                    _ => clean(e.show.as_deref().unwrap_or(&e.title)) == clean(show),
                }
            })
            .map(|e| e.updated_at);
        done.chain(under_way).max()
    }

    /// Is THIS episode of this show in the ledger?
    pub fn has_watched_episode(&self, imdb_id: Option<&str>, show: &str, se: (u32, u32)) -> bool {
        self.watched
            .iter()
            .any(|w| ledger_episode(w) == Some(se) && ledger_row_is_show(w, imdb_id, show))
    }

    /// Is the show marked watched as a whole, by an entry that names no episode?
    /// Such an entry hides the show from To Watch and says nothing about progress.
    pub fn has_whole_show_mark(&self, imdb_id: Option<&str>, show: &str) -> bool {
        self.watched
            .iter()
            .any(|w| ledger_episode(w).is_none() && ledger_row_is_show(w, imdb_id, show))
    }

    /// Drop the whole-show mark and keep every episode.
    pub fn unmark_whole_show(&mut self, imdb_id: Option<&str>, show: &str) -> usize {
        let before = self.watched.len();
        self.watched
            .retain(|w| ledger_episode(w).is_some() || !ledger_row_is_show(w, imdb_id, show));
        before - self.watched.len()
    }

    /// True if this title/imdb already appears in the watch-ledger (any episode or
    /// the movie). Excludes already-seen titles from recommendations.
    pub fn has_seen(&self, imdb_id: Option<&str>, title: &str) -> bool {
        // clean_title_for_tmdb preserves case, so lowercase both sides — a harness
        // pick ("poor things") must still match a watched title ("Poor Things").
        let clean = crate::search::clean_title_for_tmdb(title).to_lowercase();
        self.watched.iter().any(|w| {
            (imdb_id.is_some() && w.imdb_id.as_deref() == imdb_id)
                || w.show.as_deref().map(str::to_lowercase) == Some(clean.clone())
                || crate::search::clean_title_for_tmdb(&w.title).to_lowercase() == clean
        })
    }

    /// Has THIS title been watched: the episode named, or the film. `has_seen`
    /// answers a different question (is this show a discovery?) and says yes to
    /// any episode of a show with one watched episode, which is right for the
    /// recommender and wrong for anything per-episode: the seeding stop read
    /// VisionQuest S01E06 as watched one minute into it, five earlier episodes
    /// being in the ledger (2026-11-09).
    pub fn has_watched_exactly(&self, title: &str) -> bool {
        let (_, season, episode) = crate::search::parse_episode_markers(title);
        let (Some(s), Some(e)) = (season, episode) else {
            return self.has_seen(None, title);
        };
        let show = crate::search::clean_title_for_tmdb(title).to_lowercase();
        self.watched.iter().any(|w| {
            let (_, ws, we) = crate::search::parse_episode_markers(&w.title);
            ws == Some(s)
                && we == Some(e)
                && (w.show.as_deref().map(str::to_lowercase) == Some(show.clone())
                    || crate::search::clean_title_for_tmdb(&w.title).to_lowercase() == show)
        })
    }

    /// In-progress plays, most-recently-advanced first — the queue's Continue
    /// section.
    pub fn in_progress_list(&self) -> Vec<InProgressEntry> {
        let mut v: Vec<InProgressEntry> = self.in_progress.values().cloned().collect();
        v.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        v
    }

    /// Write a baseline (seed) ledger entry from the following.json→ledger
    /// migration: a pre-spela high-water mark ("<show> S03E02"). Deduped — never
    /// overwrites a real completion already at that key. Returns true if inserted.
    pub fn mark_watched_seed(&mut self, imdb_id: Option<String>, title: String) -> bool {
        let Some(key) = resume_position_key(imdb_id.as_deref(), Some(&title)) else {
            return false;
        };
        if self.watched.iter().any(|w| w.key == key) {
            return false;
        }
        let show = Some(crate::search::clean_title_for_tmdb(&title));
        self.watched.insert(
            0,
            WatchedEntry {
                key,
                title,
                show,
                imdb_id,
                watched_at: Utc::now(),
                seed: true,
                rating: None,
            },
        );
        self.watched.truncate(500);
        true
    }

    /// Derive how far a followed show has been watched, FROM THE LEDGER (the single
    /// source of truth for progress). Matches ledger entries to the show by IMDb id
    /// when both carry one (exact), else by cleaned title; parses the SxxExx from
    /// each matched entry and returns the highest (season, episode). None = nothing
    /// watched yet. Replaces the old `following.json` `watched_through` field, so
    /// unfollowing a show can't lose progress (the ledger survives unfollow).
    pub fn derive_watched_through(
        &self,
        follow_imdb: Option<&str>,
        follow_title: &str,
    ) -> Option<(u32, u32)> {
        self.watched
            .iter()
            .filter(|w| ledger_row_is_show(w, follow_imdb, follow_title))
            .filter_map(ledger_episode)
            .max()
    }

    /// Stage a Chromecast-detected completion for Fredrik to confirm (slice 5).
    /// No-op if it's already confirmed-watched, already dismissed, or already
    /// pending (dedup by key). Returns true if a NEW pending item was added.
    pub fn stage_pending_watch(
        &mut self,
        title: String,
        series: Option<String>,
        season: Option<u32>,
        episode: Option<u32>,
        device: String,
    ) -> bool {
        let Some(key) = resume_position_key(None, Some(&title)) else {
            return false;
        };
        if self.watched.iter().any(|w| w.key == key)
            || self.dismissed_watched.contains(&key)
            || self.pending_watched.iter().any(|p| p.key == key)
        {
            return false;
        }
        self.pending_watched.insert(
            0,
            PendingWatch {
                key,
                title,
                series,
                season,
                episode,
                device,
                detected_at: Utc::now(),
            },
        );
        self.pending_watched.truncate(100);
        true
    }

    /// Resolve a pending Chromecast detection. `watched=true` → promote into the
    /// watched-ledger (it WAS Fredrik); `false` → drop it + remember the "no"
    /// so someone else's binge of the same episode doesn't re-nag. Returns true
    /// if the key was found pending.
    pub fn resolve_pending(&mut self, key: &str, watched: bool) -> bool {
        let Some(pos) = self.pending_watched.iter().position(|p| p.key == key) else {
            return false;
        };
        let item = self.pending_watched.remove(pos);
        if watched {
            self.mark_watched(&item.key, None, Some(item.title));
        } else {
            self.dismissed_watched.insert(item.key);
            // keep the dismissed set bounded (drop oldest arbitrary once large)
            if self.dismissed_watched.len() > 500 {
                if let Some(k) = self.dismissed_watched.iter().next().cloned() {
                    self.dismissed_watched.remove(&k);
                }
            }
        }
        true
    }
}

/// Build the resume-position key for a movie or TV episode.
///
/// Apr 15, 2026 fix: TV episodes share the SHOW's imdb_id (e.g. `tt1190634`
/// is The Boys as a whole, not S05E03 specifically). Keying resume_positions
/// by raw imdb_id made every episode of the same show collide: finishing
/// S05E02 near its 92% threshold wrote 3437s under `tt1190634`, and the next
/// night's S05E03 auto-resume picked up that stale HWM → started the new
/// episode at minute 57. This helper parses an `SxxExx` marker out of the
/// title whenever present and appends it to the imdb_id so each episode
/// gets its own bucket. Movies (no S/E marker) keep the raw imdb_id.
///
/// Order of preference:
///   1. `imdb_id + "_sXXeYY"` when title contains a parseable SxxExx marker
///   2. `imdb_id` alone when the title has no S/E marker (movie)
///   3. `slugify(title)` when no imdb_id is available
///   4. `None` when neither imdb_id nor title is usable
fn resume_position_key(imdb_id: Option<&str>, title: Option<&str>) -> Option<String> {
    if let Some(id) = imdb_id.filter(|s| !s.is_empty()) {
        let suffix = title.and_then(extract_se_suffix).unwrap_or_default();
        return Some(format!("{}{}", id, suffix));
    }
    if let Some(t) = title.filter(|s| !s.is_empty()) {
        return Some(slugify(t));
    }
    None
}

/// Extract `_sXXeYY` suffix from a TV release title, or `None` if the
/// title doesn't contain a recognizable SxxExx pattern.
///
/// Accepts both zero-padded and unpadded forms (`S05E03`, `S5E3`, `s5e03`).
/// Returns a canonical zero-padded suffix for consistent keying across
/// different release-name conventions.
fn extract_se_suffix(title: &str) -> Option<String> {
    let lower = title.to_lowercase();
    let bytes = lower.as_bytes();
    let n = bytes.len();
    // Walk the string scanning for `s<digits>e<digits>` patterns. We want
    // the FIRST occurrence — scene release names sometimes have a year that
    // includes digits, but the SxxExx marker comes after the show name in
    // torrent naming conventions and is unambiguous once we anchor on 's'.
    let mut i = 0;
    while i + 3 < n {
        if bytes[i] == b's' && bytes[i + 1].is_ascii_digit() {
            // Require a word boundary before the 's' to avoid matching the
            // 's' at the end of a show name like "Lost".
            let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if boundary_ok {
                let mut j = i + 1;
                while j < n && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j < n && bytes[j] == b'e' && j + 1 < n && bytes[j + 1].is_ascii_digit() {
                    let mut k = j + 1;
                    while k < n && bytes[k].is_ascii_digit() {
                        k += 1;
                    }
                    let season: u32 = lower[i + 1..j].parse().ok()?;
                    let episode: u32 = lower[j + 1..k].parse().ok()?;
                    return Some(format!("_s{:02}e{:02}", season, episode));
                }
            }
        }
        i += 1;
    }
    None
}

/// Simple slugify for title-based keys.
fn slugify(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_save_position_smart_completion_threshold() {
        let mut state = AppState::default();
        let imdb_id = Some("tt10548174".to_string());
        let title = Some("28 Years Later".to_string());

        // 1. Regular save (50 mins in) — well below HWM_CLEAR_FRACTION
        let (key, saved) =
            state.save_position_smart(imdb_id.clone(), title.clone(), 3000.0, Some(6907.0));
        assert!(saved);
        assert_eq!(state.resume_positions.get(&key), Some(&3000.0));

        // 2. Apr 19, 2026 regression pin: at 95.5% (6600s / 6907s = 0.9555),
        //    below the 0.96 HWM_CLEAR_FRACTION threshold, the HWM must SURVIVE
        //    — the Send Help incident was caused by killing streams past 92%
        //    when the user was still mid-climax. This case must save, not clear.
        let (key2, saved2) =
            state.save_position_smart(imdb_id.clone(), title.clone(), 6600.0, Some(6907.0));
        assert!(saved2);
        assert_eq!(
            state.resume_positions.get(&key2),
            Some(&6600.0),
            "HWM must survive at 95.5% — below HWM_CLEAR_FRACTION (0.96)"
        );

        // 3. SUPERSEDED 2026-08-27. This used to assert that 97.1% CLEARS the resume
        //    point, because marking-watched and forgetting-your-place were one decision.
        //    They are now separate: 97.1% is past HWM_CLEAR_FRACTION so it counts as
        //    WATCHED, but the place survives until PLACE_CLEAR_FRACTION. This change
        //    moves in the same direction as the Send Help incident that set the 0.96
        //    lower bound — it discards a place LATER, never earlier.
        let (key3, saved3) =
            state.save_position_smart(imdb_id.clone(), title.clone(), 6708.0, Some(6907.0));
        assert!(saved3);
        assert_eq!(
            state.resume_positions.get(&key3),
            Some(&6708.0),
            "at 97.1% the title counts as watched but the PLACE must survive — pausing \
             near the end must not erase where you were"
        );
        assert!(
            state.watched.iter().any(|w| w.key == key3),
            "97.1% is past HWM_CLEAR_FRACTION, so it must be recorded as watched"
        );

        // 4. Near the true end, the place IS discarded — a finished title must not
        //    linger in the Continue rail.
        let (key4, _) =
            state.save_position_smart(imdb_id.clone(), title.clone(), 6890.0, Some(6907.0));
        assert_eq!(
            state.resume_positions.get(&key4),
            None,
            "within PLACE_CLEAR_TAIL_SECS of the end the place must be discarded"
        );
    }

    /// The ledger write fires ONCE per playback. It used to re-fire on every position
    /// report — `mark_watched` removes the row and re-inserts it at index 0, so a
    /// 17-second cadence churned the Rewatch shelf's newest-first ordering and reset the
    /// entry's timestamp for the whole last five minutes of every episode.
    #[test]
    fn completion_is_recorded_once_per_playback() {
        let mut state = AppState::default();
        let title = Some("The Diplomat S03E01".to_string());
        let imdb = Some("tt17491088".to_string());
        let dur = Some(2487.0);
        // The real observed cadence: repeated reports inside the last five minutes.
        for t in [2200.0, 2217.0, 2235.0, 2252.0, 2270.0] {
            state.save_position_smart(imdb.clone(), title.clone(), t, dur);
        }
        let key = resume_position_key(imdb.as_deref(), title.as_deref()).unwrap();
        assert_eq!(
            state.watched.iter().filter(|w| w.key == key).count(),
            1,
            "one playback must leave exactly one ledger row"
        );
        assert_eq!(
            state.resume_positions.get(&key),
            Some(&2270.0),
            "and the place must keep advancing rather than being erased each tick"
        );
    }

    /// Restarting from the beginning is a genuine rewatch, so the next completion must
    /// record again rather than being suppressed by a stale latch.
    #[test]
    fn a_rewatch_from_the_start_can_complete_again() {
        let mut state = AppState::default();
        let title = Some("Some Film".to_string());
        let dur = Some(1000.0);
        state.save_position_smart(None, title.clone(), 995.0, dur); // watched + place cleared
        let key = resume_position_key(None, title.as_deref()).unwrap();
        assert!(state.completion_latched.contains(&key));
        state.save_position_smart(None, title.clone(), 60.0, dur); // started over
        assert!(
            !state.completion_latched.contains(&key),
            "watching from the start again must re-arm completion"
        );
    }

    #[test]
    fn test_derive_watched_through() {
        let mut state = AppState::default();
        // Real spela completions (title carries SxxExx; imdb = the show's id).
        state.mark_watched(
            "tt14688458_s03e01",
            Some("tt14688458".into()),
            Some("Silo S03E01".into()),
        );
        state.mark_watched(
            "tt14688458_s03e03",
            Some("tt14688458".into()),
            Some("Silo S03E03".into()),
        );
        state.mark_watched(
            "tt14688458_s03e02",
            Some("tt14688458".into()),
            Some("Silo S03E02".into()),
        );
        // A different show must not leak into Silo's progress.
        state.mark_watched(
            "tt0000001_s09e09",
            Some("tt0000001".into()),
            Some("Rick and Morty S09E09".into()),
        );

        // Exact IMDb join → highest episode across entries (order-independent).
        assert_eq!(
            state.derive_watched_through(Some("tt14688458"), "Silo"),
            Some((3, 3))
        );
        // Title fallback (no imdb on the follow side) still resolves.
        assert_eq!(state.derive_watched_through(None, "Silo"), Some((3, 3)));
        // The other show resolves independently — no cross-contamination.
        assert_eq!(
            state.derive_watched_through(Some("tt0000001"), "Rick and Morty"),
            Some((9, 9))
        );

        // A migration seed (imdb unknown, title-keyed) counts as progress too.
        let mut seeded = AppState::default();
        assert!(seeded.mark_watched_seed(None, "Foundation S03E10".into()));
        assert_eq!(
            seeded.derive_watched_through(None, "Foundation"),
            Some((3, 10))
        );
        // Nothing watched → None (all aired episodes count as new).
        assert_eq!(seeded.derive_watched_through(None, "Severance"), None);
    }

    /// Apr 19, 2026: the HWM clear threshold must be at least 0.96. Lower values
    /// kill real content — Send Help (113 min) would have its HWM cleared at
    /// 1:43:54, with 8:42 of climax remaining, making it impossible to finish.
    /// The 0.96 lower bound is load-bearing UX policy — don't regress it.
    #[test]
    fn test_hwm_clear_fraction_invariant() {
        assert!(
            HWM_CLEAR_FRACTION >= 0.96,
            "HWM_CLEAR_FRACTION must not drop below 0.96 — see Send Help incident \
                 Apr 19, 2026. Lower values amputate climax scenes of modern films."
        );
        assert!(
            HWM_CLEAR_FRACTION < 1.0,
            "HWM_CLEAR_FRACTION must be < 1.0 or the HWM never clears."
        );
    }

    #[test]
    fn test_save_position_smart_completion_last_5_mins() {
        let mut state = AppState::default();
        let title = Some("Short Film".to_string());
        let duration = 600.0; // 10 mins

        // 8 mins in — 80%, inside the last five minutes, so it counts as WATCHED.
        // SUPERSEDED 2026-08-27: this used to assert the place was cleared here too.
        // On a 10-minute item the five-minute tail is HALF the runtime, which made
        // "watched" and "forget where I was" the same event at the 80% mark.
        let (key, saved) = state.save_position_smart(None, title.clone(), 480.0, Some(duration));
        assert!(saved);
        assert!(
            state.watched.iter().any(|w| w.key == key),
            "inside the five-minute tail it counts as watched"
        );
        assert_eq!(
            state.resume_positions.get(&key),
            Some(&480.0),
            "but at 80% the place must survive — two minutes of runtime remain"
        );
    }

    /// Apr 15, 2026 regression pin: TV episodes of the SAME show (sharing an
    /// imdb_id) must not collide in resume_positions. This is the bug that
    /// made S05E03 auto-resume at minute 57 because S05E02's final save
    /// used the same `tt1190634` key. Fixed by appending `_sXXeYY` suffix
    /// parsed from the release title.
    #[test]
    fn test_tv_episodes_do_not_collide_on_shared_imdb_id() {
        let mut state = AppState::default();
        let show_id = Some("tt1190634".to_string()); // The Boys

        // Save S05E02 at minute 57 (close to end but not yet 92%)
        let dur = 3753.0; // ~63 min episode
        let (s02_key, _) = state.save_position_smart(
            show_id.clone(),
            Some("The Boys S05E02".to_string()),
            3437.0,
            Some(dur),
        );

        // Save S05E03 at minute 2 of a 66-min episode
        let (s03_key, _) = state.save_position_smart(
            show_id.clone(),
            Some("The Boys S05E03".to_string()),
            120.0,
            Some(3947.0),
        );

        // Keys MUST be different — otherwise one save overwrites the other.
        assert_ne!(s02_key, s03_key);
        assert!(
            s02_key.contains("s05e02"),
            "S02 key missing suffix: {s02_key}"
        );
        assert!(
            s03_key.contains("s05e03"),
            "S03 key missing suffix: {s03_key}"
        );

        // Both positions must be independently retrievable
        let s02_pos = state.get_position(show_id.clone(), Some("The Boys S05E02".to_string()));
        let s03_pos = state.get_position(show_id.clone(), Some("The Boys S05E03".to_string()));
        assert_eq!(s02_pos, 3437.0);
        assert_eq!(s03_pos, 120.0);

        // Resetting one must NOT affect the other
        state.reset_position(show_id.clone(), Some("The Boys S05E02".to_string()));
        let s02_after = state.get_position(show_id.clone(), Some("The Boys S05E02".to_string()));
        let s03_after = state.get_position(show_id.clone(), Some("The Boys S05E03".to_string()));
        assert_eq!(s02_after, 0.0, "S02 should be cleared");
        assert_eq!(s03_after, 120.0, "S03 must survive S02's reset");
    }

    /// Movies (no SxxExx in title) keep using the raw imdb_id as key, so
    /// the bug fix for TV shows doesn't regress movie behavior.
    #[test]
    fn test_movies_use_raw_imdb_id_key() {
        let key = resume_position_key(Some("tt10548174"), Some("28 Years Later (2025)")).unwrap();
        assert_eq!(key, "tt10548174");

        // Same id + different marketing titles → same key (correct for movies)
        let key_alt =
            resume_position_key(Some("tt10548174"), Some("28 Years Later — Extended")).unwrap();
        assert_eq!(key, key_alt);
    }

    /// extract_se_suffix test corpus — handle all the real naming conventions
    /// spela encounters from Torrentio (playWEB, FLUX, etc.) plus edge cases.
    #[test]
    fn test_extract_se_suffix_variants() {
        // Zero-padded forms (most common)
        assert_eq!(
            extract_se_suffix("The Boys S05E03 Every One of You Sons of Bitches"),
            Some("_s05e03".to_string())
        );
        assert_eq!(
            extract_se_suffix("The.Boys.S05E02.Teenage.Kix.1080p"),
            Some("_s05e02".to_string())
        );
        // Case-insensitive
        assert_eq!(
            extract_se_suffix("the.boys.s05e03.flux"),
            Some("_s05e03".to_string())
        );
        // Unpadded single-digit forms — normalize to 2-digit
        assert_eq!(
            extract_se_suffix("Lost S1E1 Pilot"),
            Some("_s01e01".to_string())
        );
        // Double-digit episodes
        assert_eq!(
            extract_se_suffix("Show S1E12 Finale"),
            Some("_s01e12".to_string())
        );
        // Space-separated (playWEB-style release names)
        assert_eq!(
            extract_se_suffix("The Boys S05E03 Every One"),
            Some("_s05e03".to_string())
        );
        // No SxxExx marker → None
        assert_eq!(extract_se_suffix("28 Years Later (2025)"), None);
        assert_eq!(extract_se_suffix("The Matrix 1999 1080p"), None);
        // Empty string
        assert_eq!(extract_se_suffix(""), None);
        // Word-boundary guard: "ses" should NOT trigger on the trailing 's'
        // (this was a real pitfall in earlier drafts — "Loses"/"Dragons" etc).
        assert_eq!(
            extract_se_suffix("Dragons S05E01"),
            Some("_s05e01".to_string())
        );
        assert_eq!(extract_se_suffix("NoSeOrEHere"), None);
    }

    /// CurrentStream.ss_offset must round-trip through JSON without loss.
    /// This is load-bearing for smart resume across server restarts: the
    /// cast_health_monitor snapshots ss_offset at startup, but if the server
    /// restarts mid-stream, the monitor re-reads state.json and must recover
    /// the same value to keep computing correct absolute positions. Apr 15,
    /// 2026 regression guard for the new field.
    #[test]
    fn test_current_stream_ss_offset_roundtrip() {
        let stream = CurrentStream {
            magnet: "magnet:?xt=urn:btih:abc".into(),
            title: "The Boys S05E01".into(),
            show: Some("The Boys".into()),
            season: Some(5),
            episode: Some(1),
            imdb_id: Some("tt1190634".into()),
            target: "chromecast:Bedroom TV".into(),
            url: "http://media-server.lan:7890/hls/master.m3u8".into(),
            started_at: chrono::Utc::now(),
            pid: 0,
            has_subtitles: true,
            subtitle_lang: Some("eng".into()),
            duration: Some(3823.6),
            quality: Some("1080p".into()),
            size: Some("4.5 GB".into()),
            poster_url: None,
            ss_offset: 1800.0,
            smooth: false,
            prepared_hls: false,
            cache_key: None,
        };
        let serialized = serde_json::to_string(&stream).expect("serialize");
        assert!(
            serialized.contains("\"ss_offset\":1800"),
            "ss_offset not in serialized form: {serialized}"
        );
        let restored: CurrentStream = serde_json::from_str(&serialized).expect("deserialize");
        assert_eq!(restored.ss_offset, 1800.0);
    }

    /// Backwards compatibility: old state.json files from before Apr 15, 2026
    /// don't have `ss_offset`. They must still deserialize cleanly with
    /// the default value (0.0) instead of erroring out. Without the
    /// `#[serde(default)]` attribute on the field, spela's server would
    /// refuse to start on any host with a pre-upgrade state.json and the
    /// user would lose their watch history during the migration.
    #[test]
    fn test_current_stream_deserializes_without_ss_offset() {
        let legacy_json = r#"{
            "magnet": "magnet:?xt=urn:btih:abc",
            "title": "Old Movie",
            "target": "chromecast:TV",
            "url": "http://x/y",
            "started_at": "2026-04-14T12:00:00Z",
            "pid": 0
        }"#;
        let restored: CurrentStream = serde_json::from_str(legacy_json)
            .expect("legacy CurrentStream without ss_offset must deserialize");
        assert_eq!(restored.ss_offset, 0.0);
        assert_eq!(restored.title, "Old Movie");
    }

    /// Smoke test: the math for absolute position translation.
    /// chromecast's current_time is relative to the transcoded stream (which
    /// starts at 0 no matter what `-ss` was passed to ffmpeg). Absolute
    /// source-timeline position = chromecast_time + ss_offset.
    #[test]
    fn test_absolute_position_translation() {
        // Scenario: user ran `spela play 1 --seek 1800`, so ss_offset=1800.
        // Chromecast has been playing the transcoded stream for 845 seconds.
        // Absolute position in the original episode = 1800 + 845 = 2645s.
        let ss_offset = 1800.0_f64;
        let chromecast_time = 845.0_f64;
        let absolute = chromecast_time + ss_offset;
        assert_eq!(absolute, 2645.0);

        // The HWM_CLEAR_FRACTION threshold on a 3823.6s episode is ~3670s.
        let duration = 3823.6_f64;
        assert!(absolute < duration * HWM_CLEAR_FRACTION);
        // At 3700s absolute (~96.8%), we should be past the threshold.
        let near_end = 3700.0_f64;
        assert!(near_end >= duration * HWM_CLEAR_FRACTION);
    }

    #[test]
    fn test_has_seen_excludes_watched() {
        let mut app = AppState::default();
        app.mark_watched_auto(Some("tt1234567".into()), "Silo S03E04".into());
        app.mark_watched_auto(None, "Poor Things".into());

        // imdb match (any episode of the show → seen).
        assert!(app.has_seen(Some("tt1234567"), "Silo"));
        // cleaned-title match, no imdb (case-insensitive via clean_title_for_tmdb).
        assert!(app.has_seen(None, "Poor Things"));
        assert!(app.has_seen(None, "poor things"));
        // Not in the ledger → not seen (a fresh recommendation stays).
        assert!(!app.has_seen(Some("tt9999999"), "Andor"));
        assert!(!app.has_seen(None, "Dune Part Two"));
    }

    #[test]
    fn has_watched_exactly_is_per_episode_where_has_seen_is_per_show() {
        let mut app = AppState::default();
        for ep in 1..=5 {
            app.mark_watched_auto(
                Some("tt23112594".into()),
                format!("VisionQuest S01E{ep:02}"),
            );
        }
        app.mark_watched_auto(None, "Poor Things".into());
        // The show is seen (five episodes), the sixth episode is not watched.
        assert!(app.has_seen(None, "VisionQuest S01E06"));
        assert!(!app.has_watched_exactly("VisionQuest S01E06"));
        assert!(app.has_watched_exactly("VisionQuest S01E05"));
        assert!(app.has_watched_exactly("visionquest s01e03"));
        // A film has no episode, so the two agree.
        assert!(app.has_watched_exactly("Poor Things"));
        assert!(!app.has_watched_exactly("Dune Part Two"));
    }

    #[test]
    fn test_in_progress_written_and_cleared() {
        let mut app = AppState::default();
        app.current = Some(CurrentStream {
            magnet: "m".into(),
            title: "Dune Part Two".into(),
            show: None,
            season: None,
            episode: None,
            imdb_id: Some("tt15239678".into()),
            target: "vlc".into(),
            url: "u".into(),
            started_at: Utc::now(),
            pid: 0,
            has_subtitles: false,
            subtitle_lang: None,
            duration: Some(9000.0),
            quality: None,
            size: None,
            poster_url: Some("p".into()),
            ss_offset: 0.0,
            smooth: false,
            prepared_hls: false,
            cache_key: None,
        });
        // Mid-play HWM advance → an in-progress entry appears.
        app.save_position_smart(
            Some("tt15239678".into()),
            Some("Dune Part Two".into()),
            1200.0,
            Some(9000.0),
        );
        assert_eq!(app.in_progress_list().len(), 1);
        assert_eq!(app.in_progress_list()[0].position, 1200.0);
        // SUPERSEDED 2026-08-27: 8900/9000 is 98.9%, which used to clear the row. Under
        // the split thresholds that is "watched" but not "finished" — 1:40 of film
        // remains, which is real content — so the Continue row SURVIVES and can be
        // resumed.
        app.save_position_smart(
            Some("tt15239678".into()),
            Some("Dune Part Two".into()),
            8900.0,
            Some(9000.0),
        );
        assert_eq!(
            app.in_progress_list().len(),
            1,
            "with 1:40 left the row must survive so the ending can be finished"
        );
        // Reaching the ACTUAL end clears it.
        app.save_position_smart(
            Some("tt15239678".into()),
            Some("Dune Part Two".into()),
            8990.0,
            Some(9000.0),
        );
        assert!(app.in_progress_list().is_empty());
    }

    #[test]
    fn test_in_progress_recovers_se_from_title_when_no_stream() {
        // An Open-in-VLC play never sets `current`, so season/episode must be
        // recovered from the title spela encoded (the source-fix).
        let mut app = AppState::default();
        app.current = None;
        app.save_position_smart(
            Some("tt0944947".into()),
            Some("House of the Dragon S03E07".into()),
            3000.0,
            Some(4000.0),
        );
        let e = app.in_progress_list();
        assert_eq!(e[0].season, Some(3));
        assert_eq!(e[0].episode, Some(7));
        assert_eq!(e[0].show.as_deref(), Some("House of the Dragon"));
    }
}

#[cfg(test)]
mod watched_threshold_tests {
    use super::*;

    /// Ledger rows copied verbatim from the live the server ledger on 2026-08-25 —
    /// title strings exactly as spela wrote them, so the test exercises the real
    /// shapes (`Show SxxExx` for a completion, a bare title for a whole-show mark).
    fn ledger(rows: &[(&str, bool)]) -> AppState {
        let mut app = AppState::default();
        for (title, seed) in rows {
            let show = Some(crate::search::clean_title_for_tmdb(title));
            app.watched.push(WatchedEntry {
                key: title.to_lowercase().replace(' ', "_"),
                title: (*title).to_string(),
                show,
                imdb_id: None,
                watched_at: Utc::now(),
                seed: *seed,
                rating: None,
            });
        }
        app
    }

    #[test]
    fn one_sampled_episode_does_not_hide_a_series() {
        // The anchoring case: four minutes of S01E01 hid a 96% show for weeks.
        let app = ledger(&[("Search Party S01E01", false)]);
        assert!(!app.hidden_watched_shows().contains("search party"));
    }

    #[test]
    fn two_episodes_still_below_the_bar() {
        let app = ledger(&[
            ("Search Party S01E01", false),
            ("Search Party S01E02", false),
        ]);
        assert!(!app.hidden_watched_shows().contains("search party"));
    }

    #[test]
    fn three_distinct_episodes_hide_the_series() {
        let app = ledger(&[
            ("House of the Dragon S03E06", false),
            ("House of the Dragon S03E07", false),
            ("House of the Dragon S03E08", false),
        ]);
        assert!(app.hidden_watched_shows().contains("house of the dragon"));
    }

    #[test]
    fn replays_of_one_episode_do_not_stack_toward_the_threshold() {
        // Distinct episodes, not row count — three plays of the pilot is still one.
        let app = ledger(&[
            ("Search Party S01E01", false),
            ("Search Party S01E01", false),
            ("Search Party S01E01", false),
        ]);
        assert!(!app.hidden_watched_shows().contains("search party"));
    }

    #[test]
    fn a_film_hides_on_a_single_entry() {
        let app = ledger(&[("Poor Things", false)]);
        assert!(app.hidden_watched_shows().contains("poor things"));
    }

    #[test]
    fn an_explicit_whole_show_mark_hides_immediately() {
        // The rec-row ✓ writes a bare show title with no SxxExx — that states intent.
        let app = ledger(&[("Halo", false)]);
        assert!(app.hidden_watched_shows().contains("halo"));
    }

    #[test]
    fn a_migrated_seed_baseline_stands_for_the_whole_show() {
        // A seed names one episode but means "watched through here".
        let app = ledger(&[("Foundation S03E10", true)]);
        assert!(app.hidden_watched_shows().contains("foundation"));
    }

    #[test]
    fn unmark_removes_every_entry_for_a_title_and_unhides_it() {
        let mut app = ledger(&[
            ("Fargo S01E08", false),
            ("Fargo S01E09", false),
            ("Fargo S01E10", false),
            ("Silo S03E08", false),
        ]);
        assert!(app.hidden_watched_shows().contains("fargo"));
        assert_eq!(app.unmark_watched(None, "Fargo"), 3);
        assert!(!app.hidden_watched_shows().contains("fargo"));
        // Untouched neighbours survive.
        assert_eq!(app.watched.len(), 1);
    }

    #[test]
    fn unmark_is_case_insensitive_and_reports_zero_for_a_miss() {
        let mut app = ledger(&[("Poor Things", false)]);
        assert_eq!(app.unmark_watched(None, "poor things"), 1);
        assert_eq!(app.unmark_watched(None, "Poor Things"), 0);
    }

    #[test]
    fn undoing_one_episode_keeps_the_rest_of_the_show() {
        let mut app = ledger(&[
            ("Ahsoka S01E03", false),
            ("Ahsoka S01E04", false),
            ("Silo S01E04", false),
        ]);
        assert_eq!(app.unmark_watched(None, "ahsoka S01E04"), 1);
        assert_eq!(app.derive_watched_through(None, "Ahsoka"), Some((1, 3)));
        assert!(app.has_watched_episode(None, "Silo", (1, 4)));
        // Nothing left at that episode: a second undo takes nothing else.
        assert_eq!(app.unmark_watched(None, "Ahsoka S01E04"), 0);
        assert_eq!(app.watched.len(), 2);
    }

    #[test]
    fn a_whole_show_mark_is_separate_from_the_episodes() {
        // What the search card's button wrote on a series before 2026-12-29.
        let mut app = AppState::default();
        let id = Some("tt13622776".to_string());
        app.mark_watched_auto(id.clone(), "Ahsoka S01E03".into());
        app.mark_watched_auto(id.clone(), "Ahsoka".into());
        assert!(app.has_whole_show_mark(id.as_deref(), "Ahsoka"));
        // It moves no progress, which is why the button seemed to do nothing.
        assert_eq!(
            app.derive_watched_through(id.as_deref(), "Ahsoka"),
            Some((1, 3))
        );
        // A film of the same name, under its own id, is not this show.
        app.mark_watched_auto(Some("tt0000001".into()), "Ahsoka".into());
        assert_eq!(app.unmark_whole_show(id.as_deref(), "Ahsoka"), 1);
        assert!(!app.has_whole_show_mark(id.as_deref(), "Ahsoka"));
        assert!(app.has_watched_episode(id.as_deref(), "Ahsoka", (1, 3)));
        assert_eq!(app.watched.len(), 2);
    }
}

#[cfg(test)]
mod rating_tests {
    use super::*;

    fn app_with(rows: &[(&str, Option<&str>)]) -> AppState {
        let mut a = AppState::default();
        for (title, show) in rows {
            a.watched.push(WatchedEntry {
                key: title.to_lowercase().replace(' ', "_"),
                title: (*title).to_string(),
                show: show.map(|s| s.to_string()),
                imdb_id: None,
                watched_at: Utc::now(),
                seed: false,
                rating: None,
            });
        }
        a
    }

    #[test]
    fn rating_a_show_applies_to_every_episode_row() {
        let mut a = app_with(&[
            ("Widow's Bay S01E01", Some("Widow's Bay")),
            ("Widow's Bay S01E02", Some("Widow's Bay")),
            ("The Matrix", None),
        ]);
        assert_eq!(a.rate_watched("Widow's Bay", Some(1)), 2);
        assert!(a
            .watched
            .iter()
            .filter(|w| w.show.is_some())
            .all(|w| w.rating == Some(1)));
        // the unrelated film is untouched
        assert_eq!(
            a.watched
                .iter()
                .find(|w| w.title == "The Matrix")
                .unwrap()
                .rating,
            None
        );
    }

    #[test]
    fn unrated_stays_distinguishable_from_fine() {
        let mut a = app_with(&[("Moon", None)]);
        assert_eq!(a.watched[0].rating, None); // unrated
        a.rate_watched("Moon", Some(0)); // explicitly "fine"
        assert_eq!(a.watched[0].rating, Some(0));
        a.rate_watched("Moon", None); // cleared again
        assert_eq!(a.watched[0].rating, None);
    }

    #[test]
    fn out_of_range_ratings_are_refused_not_stored() {
        let mut a = app_with(&[("Moon", None)]);
        a.rate_watched("Moon", Some(7));
        assert_eq!(
            a.watched[0].rating, None,
            "7 is not a rating this scale defines"
        );
    }

    #[test]
    fn re_marking_a_watched_title_preserves_its_rating() {
        // A replay or a corrected mark must not silently erase the judgement.
        let mut a = app_with(&[("Moon", None)]);
        a.rate_watched("Moon", Some(1));
        let key = a.watched[0].key.clone();
        a.mark_watched(&key, None, Some("Moon".into()));
        assert_eq!(a.watched[0].rating, Some(1));
    }
}
